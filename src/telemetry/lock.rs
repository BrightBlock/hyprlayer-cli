//! Asks GitHub whether an organization's telemetry lock still holds.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use anyhow::Result;

use super::lifecycle::{active_thoughts_repo_path, git_backend_paths};
use super::org_config::{VariableAccess, classify_list_failure};
use super::verbose::vlog;
use crate::backends::notes_guard;
use crate::config::ThoughtsConfig;
use crate::deletions;
use crate::redact::redact;

const KEY: &str = "HYPRLAYER_TELEMETRY_KEY";

pub enum Lock {
    Found {
        owner_repo: String,
        key: String,
        org_id: Option<String>,
    },
    /// Every GitHub repo was asked, and none has the key.
    Gone,
}

enum Origin {
    Github(String),
    Elsewhere,
}

enum Problem {
    GhMissing,
    SignedOut,
    NoAccess,
    KeyUnread,
    GhFailed,
    GitMissing,
    NotesMissing,
    GitFailed,
    SshMissing,
    SshFailed,
    NotARepo,
    UnclearOrigin,
}

/// Why one repo or notes folder left the question open.
struct Doubt {
    problem: Problem,
    /// The `owner/repo`, the notes folder, or the SSH host.
    about: String,
    /// What gh, git or ssh printed.
    said: String,
}

impl Doubt {
    fn new(problem: Problem, about: &str, said: &str) -> Self {
        vlog!("couldn't tell whether {about} has {KEY}: {said}");
        Self {
            problem,
            about: clip(about, 300),
            said: clip(reason_line(said), 300),
        }
    }
}

/// Fails when the lock must stay because GitHub gave no clear answer. `config_flag` is
/// repeated in the commands of that message.
pub fn check(thoughts: Option<&ThoughtsConfig>, config_flag: &str) -> Result<Lock> {
    let cwd = std::env::current_dir().ok();
    let folders: Vec<PathBuf> = thoughts
        .map(|thoughts| {
            let active = active_thoughts_repo_path(thoughts, cwd.as_deref());
            active
                .into_iter()
                .chain(git_backend_paths(thoughts))
                .collect()
        })
        .unwrap_or_default();

    let mut read = Vec::new();
    let mut asked = Vec::new();
    let mut doubts = Vec::new();
    for folder in &folders {
        if read.contains(&folder) {
            continue;
        }
        read.push(folder);
        let owner_repo = match read_origin(folder) {
            Ok(Origin::Github(owner_repo)) => owner_repo,
            Ok(Origin::Elsewhere) => continue,
            Err(doubt) => {
                doubts.push(doubt);
                continue;
            }
        };
        // GitHub ignores case in these names.
        let id = owner_repo.to_lowercase();
        if asked.contains(&id) {
            continue;
        }
        asked.push(id);
        match find_key(&owner_repo) {
            Ok(Some(key)) => {
                let org_id = gh(&owner_repo, &["get", "HYPRLAYER_ORG_ID"])
                    .ok()
                    .and_then(|output| printed_value(&output));
                return Ok(Lock::Found {
                    owner_repo,
                    key,
                    org_id,
                });
            }
            Ok(None) => vlog!("{KEY} is not set on {owner_repo}"),
            Err(doubt) => {
                let gh_missing = matches!(doubt.problem, Problem::GhMissing);
                doubts.push(doubt);
                if gh_missing {
                    break;
                }
            }
        }
    }
    if doubts.is_empty() && !asked.is_empty() {
        return Ok(Lock::Gone);
    }
    vlog!("telemetry stays locked");
    anyhow::bail!(still_locked(&doubts, config_flag))
}

fn read_origin(folder: &Path) -> Result<Origin, Doubt> {
    let about = folder.display().to_string();
    if !folder.is_dir() {
        return Err(Doubt::new(Problem::NotesMissing, &about, ""));
    }
    let output = notes_guard::git(folder)
        // Named, or git would look for a repository in the folders above too.
        .args(["--git-dir=.git", "remote", "get-url", "origin"])
        .output()
        .map_err(|error| match error.kind() {
            ErrorKind::NotFound => Doubt::new(Problem::GitMissing, &about, ""),
            _ => Doubt::new(Problem::GitFailed, &about, &error.to_string()),
        })?;
    if !output.status.success() {
        let said = redact(&String::from_utf8_lossy(&output.stderr));
        // Older Git exits 128 here, as for any other failure.
        if output.status.code() == Some(2) || said.contains("No such remote") {
            vlog!("{about} has no origin, so it can't hold {KEY}");
            return Ok(Origin::Elsewhere);
        }
        return Err(Doubt::new(Problem::GitFailed, &about, &said));
    }
    let url = String::from_utf8_lossy(&output.stdout);
    // The URL itself is never shown, because it can hold a token.
    let address = Address::parse(url.trim());
    // Without `https://`, a token can end up where Git expects the host.
    if !url.contains("://") && address.as_ref().is_some_and(Address::has_user_in_path) {
        return Err(Doubt::new(Problem::UnclearOrigin, &about, ""));
    }
    let on_github = match address {
        Some(address) if is_github(&address.host) || address.leads_to_github(&about)? => address,
        _ => {
            vlog!("the origin of {about} is not on GitHub, so it can't hold {KEY}");
            return Ok(Origin::Elsewhere);
        }
    };
    let owner_repo = on_github
        .owner_repo()
        .ok_or_else(|| Doubt::new(Problem::NotARepo, &about, ""))?;
    vlog!("{about} has the GitHub origin {owner_repo}");
    Ok(Origin::Github(owner_repo))
}

/// Where a remote URL points, without its password and port.
struct Address {
    /// Can be a token, so it is never shown.
    user: String,
    host: String,
    path: String,
    ssh: bool,
}

impl Address {
    /// `None` for a local path.
    fn parse(url: &str) -> Option<Self> {
        if let Some((scheme, rest)) = url.split_once("://") {
            let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
            let ssh = match scheme.to_ascii_lowercase().as_str() {
                "http" | "https" | "git" => false,
                "ssh" | "git+ssh" | "ssh+git" => true,
                _ => return None,
            };
            return Some(Self::new(authority, path, ssh));
        }
        // Git also takes `[host:port]:path`.
        let (authority, path) = match url.split_once("]:") {
            Some((authority, path)) if authority.contains('[') => (authority, path),
            _ => url.split_once(':')?,
        };
        let drive = authority.len() == 1 && (cfg!(windows) || path.starts_with('\\'));
        if drive || authority.contains('/') {
            return None;
        }
        Some(Self::new(authority, path, true))
    }

    fn new(authority: &str, path: &str, ssh: bool) -> Self {
        let authority = authority.trim_start_matches('[');
        let (login, server) = authority.rsplit_once('@').unwrap_or(("", authority));
        let server = server.trim_start_matches('[');
        let host = match server.split_once(']') {
            Some((host, _)) => host,
            // Only an IPv6 address has more than one colon.
            None if server.matches(':').count() > 1 => server,
            None => server.split(':').next().unwrap_or_default(),
        };
        Self {
            user: login.split(':').next().unwrap_or_default().to_string(),
            host: host.to_string(),
            path: path.to_string(),
            ssh,
        }
    }

    fn has_user_in_path(&self) -> bool {
        let first = self.path.split('/').next();
        first.is_some_and(|part| part.contains('@'))
    }

    /// Asks ssh for the real host, which `~/.ssh/config` can set, also for one user only.
    fn leads_to_github(&self, folder: &str) -> Result<bool, Doubt> {
        if !self.ssh {
            return Ok(false);
        }
        let host = &self.host;
        let login = match self.user.as_str() {
            "" => String::new(),
            user => format!("{user}@"),
        };
        let about = format!("{host}, the host in the origin of {folder}");
        let output = Command::new("ssh")
            .args(["-G", "--", &format!("{login}{host}")])
            .output()
            .map_err(|error| match error.kind() {
                ErrorKind::NotFound => Doubt::new(Problem::SshMissing, &about, ""),
                _ => Doubt::new(Problem::SshFailed, &about, &error.to_string()),
            })?;
        let settings = String::from_utf8_lossy(&output.stdout);
        let real = settings
            .lines()
            .find_map(|line| line.strip_prefix("hostname "))
            .map(str::trim)
            .filter(|real| !real.is_empty());
        match real {
            Some(real) if output.status.success() => Ok(is_github(real)),
            _ => {
                let mut said = String::from_utf8_lossy(&output.stderr).into_owned();
                if !login.is_empty() {
                    said = said.replace(&login, "");
                }
                Err(Doubt::new(Problem::SshFailed, &about, &said))
            }
        }
    }

    fn owner_repo(&self) -> Option<String> {
        let path = self.path.trim_matches('/');
        let (owner, repo) = path.strip_suffix(".git").unwrap_or(path).split_once('/')?;
        let is_name = |name: &str| {
            let allowed = |c: char| c.is_ascii_alphanumeric() || "-_.".contains(c);
            !name.is_empty() && name.chars().all(allowed)
        };
        (is_name(owner) && is_name(repo)).then(|| format!("{owner}/{repo}"))
    }
}

fn is_github(host: &str) -> bool {
    let host = host.strip_suffix('.').unwrap_or(host);
    ["github.com", "www.github.com", "ssh.github.com"]
        .iter()
        .any(|github| host.eq_ignore_ascii_case(github))
}

/// `None` only when GitHub listed the repo's variables and the key isn't one of them.
fn find_key(owner_repo: &str) -> Result<Option<String>, Doubt> {
    let run = |args: &[&str]| {
        gh(owner_repo, args).map_err(|error| match error.kind() {
            ErrorKind::NotFound => Doubt::new(Problem::GhMissing, owner_repo, ""),
            _ => Doubt::new(Problem::GhFailed, owner_repo, &error.to_string()),
        })
    };
    let get = run(&["get", KEY])?;
    if let Some(key) = printed_value(&get) {
        return Ok(Some(key));
    }
    let list = run(&["list"])?;
    if !list.status.success() {
        let said = String::from_utf8_lossy(&list.stderr);
        return Err(Doubt::new(list_problem(&said), owner_repo, &said));
    }
    // Each row is `NAME<tab>value<tab>date`. Older gh has no `--json` here.
    let rows = String::from_utf8_lossy(&list.stdout);
    if rows
        .lines()
        .any(|row| row.split_whitespace().next() == Some(KEY))
    {
        let said = String::from_utf8_lossy(&get.stderr);
        return Err(Doubt::new(Problem::KeyUnread, owner_repo, &said));
    }
    Ok(None)
}

fn list_problem(said: &str) -> Problem {
    if said.contains("gh auth login") || said.contains("HTTP 401") {
        return Problem::SignedOut;
    }
    match classify_list_failure(said) {
        // GitHub also answers 403 when an account asks too often.
        VariableAccess::PermissionDenied(_) if said.contains("rate limit") => Problem::GhFailed,
        VariableAccess::PermissionDenied(_) | VariableAccess::NotFound(_) => Problem::NoAccess,
        _ => Problem::GhFailed,
    }
}

fn gh(owner_repo: &str, args: &[&str]) -> std::io::Result<Output> {
    Command::new("gh")
        // The host is named because GH_HOST can point gh at another server.
        .args(["-R", &format!("github.com/{owner_repo}"), "variable"])
        .args(args)
        // It turns the rows into a table that cuts long names.
        .env_remove("GH_FORCE_TTY")
        // These print GitHub's answers, with the key in them, to stderr.
        .env_remove("GH_DEBUG")
        .env_remove("DEBUG")
        .output()
}

fn printed_value(output: &Output) -> Option<String> {
    let value = std::str::from_utf8(&output.stdout).ok()?.trim();
    (output.status.success() && !value.is_empty()).then(|| value.to_string())
}

fn reason_line(said: &str) -> &str {
    let mut lines = said.lines().map(str::trim).filter(|line| !line.is_empty());
    let is_error = |line: &&str| line.starts_with("fatal:") || line.starts_with("error:");
    let first = lines.clone().next().unwrap_or_default();
    lines.find(is_error).unwrap_or(first)
}

fn clip(text: &str, most: usize) -> String {
    match text.char_indices().nth(most) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_string(),
    }
}

fn still_locked(doubts: &[Doubt], config_flag: &str) -> String {
    let refresh = format!("    hyprlayer telemetry config --refresh{config_flag}");
    let Some((first, others)) = doubts.split_first() else {
        return format!(
            "Telemetry is still locked, because no GitHub repository is set up for your notes, \
             so GitHub can't confirm that the organization's key is gone.\n\n\
             If your organization's notes are on GitHub, add them as a profile:\n    \
             hyprlayer thoughts profile create <name>{config_flag}\n\n\
             Then check again:\n{refresh}"
        );
    };
    let about = &first.about;
    let (why, steps) = match first.problem {
        Problem::GhMissing => (
            format!("the GitHub CLI (gh) isn't installed, so {about} couldn't be checked."),
            format!(
                "Install it from https://cli.github.com, then run:\n    gh auth login\n{refresh}"
            ),
        ),
        Problem::SignedOut => (
            format!("the GitHub CLI (gh) isn't signed in, so {about} couldn't be checked."),
            format!("To sign in and check again, run:\n    gh auth login\n{refresh}"),
        ),
        Problem::NoAccess => (
            format!("your GitHub account can't read the variables of {about}."),
            format!(
                "Ask an owner of {about} for access to its variables.\n\
                 If another account of yours has access, sign in with that one:\n    \
                 gh auth login\n\n\
                 Then check again:\n{refresh}"
            ),
        ),
        Problem::KeyUnread => (
            format!("{about} still has the organization's key, but gh couldn't read it."),
            format!("To try again, run:\n{refresh}"),
        ),
        Problem::GhFailed => (
            format!("gh couldn't read the variables of {about}."),
            format!("Check your internet connection and the reason below, then run:\n{refresh}"),
        ),
        Problem::GitMissing => (
            format!("Git isn't installed, so the origin of {about} couldn't be read."),
            format!("Install Git from https://git-scm.com, then run:\n{refresh}"),
        ),
        Problem::NotesMissing => (
            format!("the notes folder {about} is missing."),
            format!("Put the folder back, or reconnect its drive, then run:\n{refresh}"),
        ),
        Problem::GitFailed => (
            format!("Git couldn't read the origin of {about}."),
            format!("Fix the problem below, then run:\n{refresh}"),
        ),
        Problem::SshMissing => (
            format!("ssh isn't installed, so it couldn't look up {about}."),
            format!("Install OpenSSH, then run:\n{refresh}"),
        ),
        Problem::SshFailed => (
            format!("ssh couldn't look up {about}."),
            format!("Fix that host in your SSH settings (~/.ssh/config), then run:\n{refresh}"),
        ),
        Problem::NotARepo => (
            format!(
                "the origin of {about} is on GitHub, but doesn't name an owner and a repository."
            ),
            format!(
                "Correct it by running this in that folder:\n    \
                 git remote set-url origin https://github.com/<owner>/<repo>.git\n\n\
                 Then check again:\n{refresh}"
            ),
        ),
        Problem::UnclearOrigin => (
            format!("the origin of {about} isn't a complete address."),
            format!(
                "If it's on GitHub, correct it by running this in that folder:\n    \
                 git remote set-url origin https://github.com/<owner>/<repo>.git\n\n\
                 Then check again:\n{refresh}"
            ),
        ),
    };
    let mut message = format!("Telemetry is still locked, because {why}\n\n{steps}");
    if !first.said.is_empty() {
        let tool = match first.problem {
            Problem::GitFailed => "Git",
            Problem::SshFailed => "ssh",
            _ => "gh",
        };
        message += &format!("\n\n{tool} said:\n  {}", first.said);
    }
    if !others.is_empty() {
        let others: Vec<_> = others
            .iter()
            .map(|other| {
                clip(
                    format!("{}: {}", other.about, other.said).trim_end_matches(": "),
                    160,
                )
            })
            .collect();
        message += &format!(
            "\n\nThese couldn't be checked either:\n{}",
            deletions::list_some(&others)
        );
    }
    message
}
