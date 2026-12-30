//! `telemetry config --refresh` releases an organization's lock only when GitHub confirms
//! that the key is gone.
#![cfg(unix)]

mod common;
use common::*;

use serde_json::{Value, json};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

const SAVED_KEY: &str = "phc_SAVED_KEY_CANARY";
const NEW_KEY: &str = "phc_NEW_KEY_CANARY";
const NAME: &str = "HYPRLAYER_TELEMETRY_KEY";

// What gh 2.105 prints.
const SIGNED_OUT: &str = "To get started with GitHub CLI, please run:  gh auth login\n\
    Alternatively, populate the GH_TOKEN environment variable with a GitHub API authentication token.";
const HTTP_401: &str = "failed to get variables: HTTP 401: Bad credentials (https://api.github.com/x)\n\
    Try authenticating with:  gh auth login -h github.com";
const HTTP_403: &str = "failed to get variables: HTTP 403: You must have repository read permissions \
    or have the repository variables fine-grained permission. (https://api.github.com/x)";
const HTTP_404: &str = "failed to get variables: HTTP 404: Not Found (https://api.github.com/x)";
const RATE_LIMIT: &str =
    "failed to get variables: HTTP 403: API rate limit exceeded for user ID 1.";
const OFFLINE: &str = "failed to get variables: Get \"https://api.github.com/x\": \
    dial tcp: lookup api.github.com: no such host";

/// Answers from files under `$HOME/github/<owner>/<repo>`, and logs every call.
const GH: &str = r#"#!/bin/sh
echo "$*" >> "$HOME/gh-calls"
if [ -n "$GH_FORCE_TTY$GH_DEBUG" ]; then echo "SAW_GH_ENVIRONMENT" >&2; exit 1; fi
case "$2" in
    github.com/*) repo="$HOME/github/${2#github.com/}" ;;
    *) if [ -n "$GH_HOST" ]; then exit 0; fi; repo="$HOME/github/$2" ;;
esac
answer="$repo/$4${5:+-$5}"
if [ -f "$answer" ]; then exec /bin/cat "$answer"; fi
if [ -f "$answer.error" ]; then /bin/cat "$answer.error" >&2; else echo "variable $5 was not found" >&2; fi
if [ -f "$repo/exit" ]; then exit 4; fi
exit 1
"#;

/// Stands in for `ssh -G`, because the real ssh reads `~/.ssh` whatever `HOME` says.
const SSH: &str = r#"#!/bin/sh
echo "$*" >> "$HOME/ssh-calls"
if [ "$1 $2 $#" != "-G -- 3" ]; then echo "unexpected arguments" >&2; exit 255; fi
if [ -f "$HOME/ssh-error" ]; then /bin/cat "$HOME/ssh-error" >&2; exit 255; fi
echo "user git"
if [ -f "$HOME/ssh-silent" ]; then exit 0; fi
case "$3" in
    *@github.com-work | github.com-work) echo "hostname GitHub.com" ;;
    *@work-443) echo "hostname ssh.github.com" ;;
    *@work-dot) echo "hostname github.com." ;;
    git@mu) echo "hostname github.com" ;;
    *@empty) echo "hostname " ;;
    *) echo "hostname ${3##*@}" ;;
esac
echo "port 22"
"#;

struct Locked {
    _dir: tempfile::TempDir,
    home: PathBuf,
}

struct Ran {
    code: i32,
    stdout: String,
    stderr: String,
}

fn script(path: &Path, text: &str) {
    std::fs::write(path, text).unwrap();
    std::fs::set_permissions(path, PermissionsExt::from_mode(0o755)).unwrap();
}

fn git_backend(repo: &Path) -> Value {
    json!({ "kind": "git", "thoughtsRepo": repo, "reposDir": "repos", "globalDir": "global" })
}

fn notion() -> Value {
    json!({ "kind": "notion", "parentPageId": "p1" })
}

impl Locked {
    /// The locked telemetry settings, with no notes configured yet.
    fn new() -> Self {
        let (dir, home) = isolated_dirs();
        let home = home.canonicalize().unwrap();
        let bin = home.join("bin");
        std::fs::create_dir(&bin).unwrap();
        script(&bin.join("gh"), GH);
        script(&bin.join("ssh"), SSH);
        let which = Command::new("/bin/sh")
            .args(["-c", "command -v git"])
            .output()
            .unwrap();
        let git = String::from_utf8(which.stdout).unwrap();
        script(
            &bin.join("git"),
            &format!("#!/bin/sh\nexec '{}' \"$@\"\n", git.trim()),
        );
        let locked = Self { _dir: dir, home };
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap();
        // The dates and the pin keep the startup checks from calling gh or saving.
        locked.save(json!({
            "version": 4,
            "lastAgentCheck": now.as_secs(),
            "agentsPinnedVersion": "9.9.9",
            "disableUpdateCheck": true,
            "telemetry": { "mode": "identified", "installationId": "11111111-2222-3333-4444-555555555555",
                "deviceSalt": "00000000000000000000000000000000", "apiKey": SAVED_KEY,
                "apiKeySource": "github", "orgId": "old-org", "lastFlush": 0,
                "lastConfigRefresh": 123, "lastEnrollmentCheck": now.as_secs() }
        }));
        locked
    }

    /// Locked, with one notes folder whose origin is `acme/notes`.
    fn with_notes() -> Self {
        let locked = Self::new();
        let notes = locked.notes("notes", Some("https://github.com/acme/notes.git"));
        locked.thoughts(git_backend(&notes), &[]);
        locked
    }

    /// Locked, with `me/mine` lacking the key and a profile whose origin is `origin`.
    fn with_profile(origin: &str) -> Self {
        let locked = Self::new();
        let mine = locked.notes("mine", Some("https://github.com/me/mine.git"));
        let work = locked.notes("work", Some(origin));
        locked.thoughts(git_backend(&mine), &[("work", git_backend(&work))]);
        locked.lacks_key("me/mine");
        locked
    }

    fn ssh_calls(&self) -> String {
        std::fs::read_to_string(self.home.join("ssh-calls")).unwrap_or_default()
    }

    fn config(&self) -> PathBuf {
        self.home.join("config.json")
    }

    fn save(&self, config: Value) {
        std::fs::write(self.config(), config.to_string()).unwrap();
    }

    fn load(&self) -> Value {
        serde_json::from_slice(&std::fs::read(self.config()).unwrap()).unwrap()
    }

    fn change(&self, change: impl FnOnce(&mut Value)) {
        let mut config = self.load();
        change(&mut config);
        self.save(config);
    }

    fn thoughts(&self, default: Value, profiles: &[(&str, Value)]) {
        let profiles: serde_json::Map<_, _> = profiles
            .iter()
            .map(|(name, backend)| (name.to_string(), json!({ "backend": backend })))
            .collect();
        self.change(|config| {
            config["thoughts"] = json!({ "user": "sandbox", "backend": default,
                "repoMappings": {}, "profiles": profiles });
        });
    }

    fn notes(&self, name: &str, origin: Option<&str>) -> PathBuf {
        let notes = self.home.join(name);
        self.git(&["init", "--quiet", notes.to_str().unwrap()]);
        if let Some(origin) = origin {
            self.git(&[
                "-C",
                notes.to_str().unwrap(),
                "remote",
                "add",
                "origin",
                origin,
            ]);
        }
        notes
    }

    fn git(&self, args: &[&str]) {
        let status = isolate(&mut Command::new("git"), &self.home)
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "{args:?}");
    }

    fn answer(&self, repo: &str, file: &str, text: &str) {
        let repo = self.home.join("github").join(repo);
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(repo.join(file), text).unwrap();
    }

    fn has_key(&self, repo: &str) {
        self.answer(repo, &format!("get-{NAME}"), &format!("{NEW_KEY}\n"));
        self.answer(repo, "get-HYPRLAYER_ORG_ID", "new-org\n");
        self.shows_key(repo);
    }

    /// `list` has the key, but `get` fails.
    fn shows_key(&self, repo: &str) {
        let row =
            format!("CI\ttrue\t2026-01-01T00:00:00Z\n{NAME}\t{NEW_KEY}\t2026-01-01T00:00:00Z\n");
        self.answer(repo, "list", &row);
    }

    fn lacks_key(&self, repo: &str) {
        self.answer(repo, "list", "");
    }

    fn fails(&self, repo: &str, error: &str) {
        self.answer(repo, "list.error", error);
        self.answer(repo, &format!("get-{NAME}.error"), error);
    }

    fn calls(&self) -> Vec<String> {
        let calls = std::fs::read_to_string(self.home.join("gh-calls")).unwrap_or_default();
        calls.lines().map(str::to_string).collect()
    }

    /// The repositories asked for the key, in order.
    fn asked(&self) -> Vec<String> {
        let calls = self.calls();
        let gets = calls
            .iter()
            .filter(|call| call.ends_with(&format!("get {NAME}")));
        gets.map(|call| {
            let repo = call.split(' ').nth(1).unwrap();
            repo.trim_start_matches("github.com/").to_string()
        })
        .collect()
    }

    fn telemetry_in(&self, cwd: &Path, args: &[&str], env: &[(&str, &str)]) -> Ran {
        let mut command = Command::new(hyprlayer_bin());
        isolate(&mut command, &self.home)
            .current_dir(cwd)
            .env("PATH", self.home.join("bin"))
            .env("GH_CONFIG_DIR", self.home.join("gh"))
            .env("HYPRLAYER_DISABLE_BACKGROUND_FLUSH", "1")
            .env("HYPRLAYER_SKIP_AGENT_CHECK", "1");
        for var in [
            "GH_TOKEN",
            "GITHUB_TOKEN",
            "GH_HOST",
            "GH_DEBUG",
            "GH_FORCE_TTY",
            "HYPRLAYER_TELEMETRY_VERBOSE",
            "RUST_BACKTRACE",
        ] {
            command.env_remove(var);
        }
        let out = command
            .arg("telemetry")
            .args(args)
            .arg("--config-file")
            .arg(self.config())
            .envs(env.iter().copied())
            .output()
            .unwrap();
        let ran = Ran {
            code: out.status.code().unwrap(),
            stdout: String::from_utf8(out.stdout).unwrap(),
            stderr: String::from_utf8(out.stderr).unwrap(),
        };
        for text in [&ran.stdout, &ran.stderr] {
            assert!(!text.contains("CANARY"), "a secret was printed: {text}");
        }
        ran
    }

    fn refresh(&self) -> Ran {
        self.telemetry_in(&self.home, &["config", "--refresh"], &[])
    }

    /// Refreshes, checks everything a kept lock promises, and returns the message.
    fn stays_locked(&self, case: &str) -> String {
        self.stays_locked_with(case, &[])
    }

    fn stays_locked_with(&self, case: &str, env: &[(&str, &str)]) -> String {
        let before = std::fs::read(self.config()).unwrap();
        let ran = self.telemetry_in(&self.home, &["config", "--refresh"], env);
        let text = ran.stderr.replace(self.home.to_str().unwrap(), "<home>");
        println!("===== {case} (exit {})\n{text}", ran.code);
        assert_eq!(ran.code, 1, "{case}: {text}");
        assert_eq!(ran.stdout, "", "{case}");
        assert!(ran.stderr.chars().count() < 2000, "{case}: {text}");
        let lines: Vec<_> = text.lines().collect();
        assert!(
            lines[0].starts_with("Error: Telemetry is still locked, because "),
            "{case}: {text}"
        );
        assert_eq!(lines[1], "", "{case}: {text}");
        assert!(!text.contains('`'), "{case}: {text}");
        assert!(
            lines
                .iter()
                .any(|line| line.starts_with("    hyprlayer telemetry config --refresh")),
            "{case}: {text}"
        );
        for line in &lines {
            let said_by_us = !line.starts_with("  ") || line.starts_with("    ");
            let commands = ["gh auth", "hyprlayer ", "git remote"];
            if said_by_us && commands.iter().any(|command| line.contains(command)) {
                assert!(line.starts_with("    "), "{case}: {line}");
            }
        }

        let ran = self.telemetry_in(&self.home, &["config", "--refresh", "--verbose"], env);
        assert_eq!(ran.code, 1, "{case}: {}", ran.stderr);
        assert!(ran.stderr.contains("[hyprlayer telemetry]"), "{case}");
        for wrong in ["anonymous", "community key"] {
            assert!(!ran.stderr.contains(wrong), "{case}: {}", ran.stderr);
        }

        assert_eq!(std::fs::read(self.config()).unwrap(), before, "{case}");
        let status = self.telemetry_in(&self.home, &["status"], &[]);
        assert_eq!(status.stdout, "identified (locked)\n", "{case}");
        let off = self.telemetry_in(&self.home, &["off"], &[]);
        assert_eq!(off.code, 2, "{case}");
        text
    }

    fn is_released(&self, case: &str) {
        let ran = self.refresh();
        assert_eq!(
            (ran.code, &*ran.stderr, &*ran.stdout),
            (0, "", ""),
            "{case}"
        );
        let telemetry = &self.load()["telemetry"];
        assert_eq!(telemetry["mode"], "anonymous", "{case}");
        assert_eq!(telemetry["apiKeySource"], "default", "{case}");
        assert!(telemetry["apiKey"].is_null(), "{case}");
        assert!(telemetry["orgId"].is_null(), "{case}");
        assert!(
            telemetry["lastConfigRefresh"].as_u64() > Some(123),
            "{case}"
        );
        let off = self.telemetry_in(&self.home, &["off"], &[]);
        assert_eq!(off.code, 0, "{case}: {}", off.stderr);
    }

    fn has_new_key(&self, case: &str, ran: &Ran) {
        assert_eq!(
            (ran.code, &*ran.stderr, &*ran.stdout),
            (0, "", ""),
            "{case}"
        );
        let telemetry = &self.load()["telemetry"];
        assert_eq!(telemetry["apiKey"], NEW_KEY, "{case}");
        assert_eq!(telemetry["orgId"], "new-org", "{case}");
        assert_eq!(telemetry["apiKeySource"], "github", "{case}");
        assert_eq!(telemetry["mode"], "identified", "{case}");
        assert!(
            telemetry["lastConfigRefresh"].as_u64() > Some(123),
            "{case}"
        );
    }
}

#[test]
fn a_github_failure_keeps_the_lock_and_says_why() {
    let cases = [
        (
            "signed out",
            SIGNED_OUT,
            "isn't signed in",
            "    gh auth login\n",
        ),
        (
            "expired login",
            HTTP_401,
            "isn't signed in",
            "    gh auth login\n",
        ),
        (
            "403",
            HTTP_403,
            "can't read the variables of acme/notes",
            "HTTP 403",
        ),
        (
            "404",
            HTTP_404,
            "can't read the variables of acme/notes",
            "HTTP 404",
        ),
        (
            "rate limit",
            RATE_LIMIT,
            "gh couldn't read the variables of acme/notes",
            "rate limit",
        ),
        (
            "offline",
            OFFLINE,
            "gh couldn't read the variables of acme/notes",
            "no such host",
        ),
    ];
    for (case, error, why, also) in cases {
        let locked = Locked::with_notes();
        locked.fails("acme/notes", error);
        if error == SIGNED_OUT {
            locked.answer("acme/notes", "exit", "4");
        }
        let text = locked.stays_locked(case);
        assert!(text.lines().next().unwrap().contains(why), "{case}: {text}");
        assert!(text.contains(also), "{case}: {text}");
    }
}

#[test]
fn a_missing_gh_keeps_the_lock_and_says_so_once() {
    let locked = Locked::with_notes();
    let other = locked.notes("other", Some("git@github.com:acme/other.git"));
    let notes = git_backend(&locked.home.join("notes"));
    locked.thoughts(notes, &[("work", git_backend(&other))]);
    std::fs::remove_file(locked.home.join("bin/gh")).unwrap();
    let text = locked.stays_locked("gh missing");
    assert!(
        text.lines().next().unwrap().contains("isn't installed"),
        "{text}"
    );
    assert!(text.contains("https://cli.github.com"), "{text}");
    assert!(!text.contains("acme/other"), "{text}");
}

/// `get` can hit a network blip while the variable is still set.
#[test]
fn a_failed_get_is_not_proof_when_the_list_has_the_key() {
    let locked = Locked::with_notes();
    locked.shows_key("acme/notes");
    locked.answer("acme/notes", &format!("get-{NAME}.error"), OFFLINE);
    let text = locked.stays_locked("get fails, list has the key");
    assert!(text.contains("acme/notes still has"), "{text}");
    assert!(text.contains("no such host"), "{text}");
}

#[test]
fn a_list_without_the_exact_name_releases_the_lock() {
    let similar = "HYPRLAYER_TELEMETRY_KEY_OLD\tx\t2026-01-01T00:00:00Z\n\
        MY_HYPRLAYER_TELEMETRY_KEY\tx\t2026-01-01T00:00:00Z\n\
        WHICH\tHYPRLAYER_TELEMETRY_KEY\t2026-01-01T00:00:00Z\n";
    for (case, list) in [("no variables", ""), ("similar names", similar)] {
        let locked = Locked::with_notes();
        locked.answer("acme/notes", "list", list);
        locked.is_released(case);
    }
}

#[test]
fn the_key_is_found_on_a_profile_from_any_folder() {
    let gitlab = "https://gitlab.com/me/notes.git";
    for (case, origin) in [("not on GitHub", Some(gitlab)), ("not git", None)] {
        let locked = Locked::new();
        let default = match origin {
            Some(origin) => git_backend(&locked.notes("mine", Some(origin))),
            None => notion(),
        };
        let work = locked.notes("work", Some("https://github.com/acme/notes.git"));
        locked.thoughts(default, &[("work", git_backend(&work))]);

        locked.fails("acme/notes", OFFLINE);
        locked.stays_locked(case);
        locked.has_key("acme/notes");
        let ran = locked.refresh();
        locked.has_new_key(case, &ran);
    }
}

#[test]
fn a_backend_that_cannot_hold_the_key_does_not_block_the_release() {
    let locked = Locked::with_notes();
    let gitlab = locked.notes("gitlab", Some("https://gitlab.com/me/notes.git"));
    let notes = git_backend(&locked.home.join("notes"));
    locked.thoughts(notes, &[("a", git_backend(&gitlab)), ("b", notion())]);
    locked.lacks_key("acme/notes");
    locked.is_released("GitLab and Notion next to GitHub");
}

#[test]
fn every_repository_must_confirm_and_each_is_asked_once() {
    let locked = Locked::with_notes();
    let backend = |name: &str, origin: &str| {
        git_backend(&locked.notes(name, Some(&format!("https://github.com/{origin}"))))
    };
    let profiles = [
        ("c", backend("c", "acme/third")),
        ("b", backend("b", "acme/second")),
        ("a", backend("a", "Acme/Notes.git")),
    ];
    locked.thoughts(git_backend(&locked.home.join("notes")), &profiles);
    let project = locked.home.join("project");
    std::fs::create_dir(&project).unwrap();
    locked.change(|config| {
        config["thoughts"]["repoMappings"][project.to_str().unwrap()] =
            json!({ "repo": "project", "profile": "c" });
    });

    locked.lacks_key("acme/notes");
    locked.fails("acme/second", HTTP_403);
    locked.fails("acme/third", OFFLINE);
    let text = locked.stays_locked("one gone, one 403, one offline");
    assert!(
        text.lines().next().unwrap().contains("acme/second"),
        "{text}"
    );
    assert!(text.contains("acme/third"), "{text}");

    std::fs::remove_file(locked.home.join("gh-calls")).unwrap();
    let ran = locked.telemetry_in(&project, &["config", "--refresh"], &[]);
    assert_eq!(ran.code, 1);
    assert_eq!(locked.asked(), ["acme/third", "acme/notes", "acme/second"]);
    for call in locked.calls() {
        assert!(
            call.contains(" variable get ") || call.ends_with(" variable list"),
            "{call}"
        );
    }

    locked.has_key("acme/third");
    let ran = locked.refresh();
    locked.has_new_key("found after a repository that couldn't be checked", &ran);

    let locked = Locked::with_notes();
    let second = locked.notes("second", Some("https://github.com/acme/second"));
    let notes = git_backend(&locked.home.join("notes"));
    locked.thoughts(notes, &[("b", git_backend(&second))]);
    locked.lacks_key("acme/notes");
    locked.lacks_key("acme/second");
    locked.is_released("all gone");
}

/// The key is gone from `acme/notes`; the other notes folder is the problem.
#[test]
fn notes_whose_origin_cannot_be_read_keep_the_lock() {
    let cases = [
        ("folder missing", "<home>/other is missing"),
        ("not a repository", "<home>/other"),
    ];
    for (case, why) in cases {
        let locked = Locked::with_notes();
        let other = locked.home.join("other");
        if case == "not a repository" {
            std::fs::create_dir(&other).unwrap();
        }
        let notes = git_backend(&locked.home.join("notes"));
        locked.thoughts(notes, &[("work", git_backend(&other))]);
        locked.lacks_key("acme/notes");
        let text = locked.stays_locked(case);
        assert!(text.lines().next().unwrap().contains(why), "{case}: {text}");
    }
}

/// Local-only notes can't hold the key, so only the GitHub repositories decide.
#[test]
fn notes_without_an_origin_are_skipped() {
    let local_default = || {
        let locked = Locked::new();
        let local = git_backend(&locked.notes("local", None));
        let work = locked.notes("work", Some("https://github.com/acme/notes.git"));
        locked.thoughts(local, &[("work", git_backend(&work))]);
        locked
    };
    let old_git = |locked: &Locked, said: &str| {
        let git = locked.home.join("bin/git");
        let real = std::fs::read_to_string(&git).unwrap();
        let real = real.lines().last().unwrap().trim_start_matches("exec ");
        script(
            &git,
            &format!("#!/bin/sh\n{real} 2>/dev/null && exit\necho \"{said}\" >&2\nexit 128\n"),
        );
    };

    let locked = local_default();
    locked.lacks_key("acme/notes");
    locked.is_released("local-only default, key gone from the profile");

    let locked = local_default();
    locked.has_key("acme/notes");
    let ran = locked.refresh();
    locked.has_new_key("local-only default, key on the profile", &ran);

    let locked = local_default();
    locked.lacks_key("acme/notes");
    old_git(&locked, "fatal: No such remote 'origin'");
    locked.is_released("no origin, older Git");

    let locked = local_default();
    locked.lacks_key("acme/notes");
    old_git(
        &locked,
        "Schwerwiegend: Kein solches Remote-Repository 'origin'",
    );
    let text = locked.stays_locked("no origin, older Git, translated");
    assert!(text.contains("Kein solches"), "{text}");

    let locked = Locked::new();
    locked.thoughts(git_backend(&locked.notes("local", None)), &[]);
    let text = locked.stays_locked("only local-only notes");
    assert!(text.contains("no GitHub repository is set up"), "{text}");
}

#[test]
fn every_form_of_a_github_address_is_asked() {
    let plain = [
        "https://github.com/acme/notes.git",
        "https://github.com/acme/notes/",
        "https://me@github.com/acme/notes.git",
        "https://me:ghp_CANARY@github.com/acme/notes.git",
        "https://ghp_CANARY@GitHub.com:443/acme/notes",
        "https://GitHub.com/acme/notes.git",
        "https://www.github.com/acme/notes.git",
        "http://github.com/acme/notes",
        "git://github.com/acme/notes.git",
        "ssh://git@github.com/acme/notes.git",
        "ssh://git@github.com:22/acme/notes.git",
        "ssh://git@ssh.github.com:443/acme/notes.git",
        "git@github.com:acme/notes.git",
        "git@GitHub.com:/acme/notes.git",
        "https://github.com./acme/notes.git",
        "git@github.com.:acme/notes.git",
        "github.com:acme/notes",
        "git@[ssh.github.com:443]:acme/notes.git",
        "[git@ssh.github.com:443]:acme/notes.git",
    ];
    let aliases = [
        "git@github.com-work:acme/notes.git",
        "ssh://git@github.com-work/acme/notes.git",
        "ssh://git@work-443:443/acme/notes.git",
        "github.com-work:acme/notes.git",
        "git@work-dot:acme/notes.git",
        // Its ssh settings apply only to the user `git`.
        "git@mu:acme/notes.git",
        "ssh://git@mu/acme/notes.git",
        "ssh://git:ghp_CANARY@mu:22/acme/notes.git",
        "[git@mu:22]:acme/notes.git",
    ];
    for (origin, alias) in plain
        .map(|origin| (origin, false))
        .into_iter()
        .chain(aliases.map(|origin| (origin, true)))
    {
        let locked = Locked::with_profile(origin);
        locked.has_key("acme/notes");
        let ran = locked.refresh();
        locked.has_new_key(origin, &ran);
        assert_eq!(locked.asked(), ["me/mine", "acme/notes"], "{origin}");

        let locked = Locked::with_profile(origin);
        locked.lacks_key("acme/notes");
        if !alias {
            std::fs::remove_file(locked.home.join("bin/ssh")).unwrap();
        }
        locked.is_released(origin);
        assert_eq!(locked.asked(), ["me/mine", "acme/notes"], "{origin}");
        assert_eq!(!locked.ssh_calls().is_empty(), alias, "{origin}");
        assert!(!locked.ssh_calls().contains("CANARY"), "{origin}");

        // Its reason and the verbose steps must not show the user or the token.
        let locked = Locked::with_profile(origin);
        locked.fails("acme/notes", HTTP_403);
        let text = locked.stays_locked(origin);
        assert!(!text.contains("me@"), "{origin}: {text}");
    }

    let locked = Locked::with_profile("git@github.com-work:Me/Mine.git");
    locked.is_released("the same repository through an alias");
    assert_eq!(locked.asked(), ["me/mine"]);
}

#[test]
fn an_origin_on_another_host_is_skipped() {
    let ssh = [
        "git@gitlab.com-work:acme/notes.git",
        "ssh://git@git.example.com:2222/acme/notes.git",
        "git@github.com.evil.example:acme/notes.git",
        "other@mu:acme/notes.git",
        "git@github.com..:acme/notes.git",
        "ssh://git@[::1]:22/acme/notes.git",
    ];
    let without_ssh = [
        "https://me:ghp_CANARY@gitlab.com/acme/notes.git",
        "https://notgithub.com/acme/notes.git",
        "https://github.com.evil.example/acme/notes.git",
        "https://example.com/github.com/acme/notes.git",
        "file:///srv/github.com/acme/notes.git",
        "/srv/git@github.com:acme/notes.git",
        "../notes.git",
        r"C:\github.com\acme\notes.git",
    ];
    for origin in ssh {
        let locked = Locked::with_profile(origin);
        locked.is_released(origin);
        assert_eq!(locked.ssh_calls().lines().count(), 1, "{origin}");
    }
    for origin in without_ssh {
        let locked = Locked::with_profile(origin);
        std::fs::remove_file(locked.home.join("bin/ssh")).unwrap();
        locked.is_released(origin);
    }
}

#[test]
fn an_ssh_host_that_cannot_be_looked_up_keeps_the_lock() {
    let bad = "<home>/.ssh/config: line 1: Bad configuration option: bogus\n\
        <home>/.ssh/config: terminating, 1 bad configuration options\n";
    for origin in [
        "git@github.com-work:acme/notes.git",
        "ssh://me:ghp_CANARY@github.com-work/acme/notes.git",
    ] {
        for (case, why) in [
            ("ssh missing", "ssh isn't installed"),
            ("ssh fails", "ssh couldn't look up github.com-work"),
            ("ssh names no host", "ssh couldn't look up github.com-work"),
        ] {
            let locked = Locked::with_profile(origin);
            match case {
                "ssh missing" => std::fs::remove_file(locked.home.join("bin/ssh")).unwrap(),
                "ssh fails" => std::fs::write(locked.home.join("ssh-error"), bad).unwrap(),
                _ => std::fs::write(locked.home.join("ssh-silent"), "").unwrap(),
            }
            let text = locked.stays_locked(case);
            let first = text.lines().next().unwrap();
            assert!(first.contains(why), "{case}: {text}");
            assert!(first.contains("<home>/work"), "{case}: {text}");
            assert_eq!(
                text.contains("Bad configuration"),
                case == "ssh fails",
                "{text}"
            );
        }
    }
}

#[test]
fn an_empty_host_from_ssh_keeps_the_lock() {
    let locked = Locked::with_profile("git@empty:acme/notes.git");
    let text = locked.stays_locked("ssh gives an empty hostname");
    assert!(text.contains("ssh couldn't look up empty"), "{text}");
}

#[test]
fn a_user_that_ssh_repeats_is_not_printed() {
    let locked = Locked::with_profile("ssh://ghp_CANARY:x@github.com-work/acme/notes.git");
    let said = "ghp_CANARY@github.com-work: Bad configuration\n";
    std::fs::write(locked.home.join("ssh-error"), said).unwrap();
    let text = locked.stays_locked("ssh repeats the user");
    assert!(
        text.contains("github.com-work: Bad configuration"),
        "{text}"
    );
    assert_eq!(
        locked.ssh_calls().lines().next(),
        Some("-G -- ghp_CANARY@github.com-work")
    );
}

/// Git reads the text before the first colon as an SSH host, and here that is a token.
#[test]
fn a_token_in_an_address_without_a_scheme_is_not_printed() {
    for origin in [
        "ghp_CANARY:x@github.com/acme/notes",
        "me:ghp_CANARY@github.com/acme/notes.git",
        "ghp_CANARY:x@github.com:acme/notes.git",
    ] {
        for ssh in ["works", "missing", "fails"] {
            let locked = Locked::with_profile(origin);
            match ssh {
                "missing" => std::fs::remove_file(locked.home.join("bin/ssh")).unwrap(),
                "fails" => std::fs::write(locked.home.join("ssh-error"), "bad").unwrap(),
                _ => {}
            }
            let text = locked.stays_locked(&format!("no scheme, ssh {ssh}"));
            assert!(
                text.lines().next().unwrap().contains("<home>/work"),
                "{text}"
            );
            assert!(!text.contains("@"), "{text}");
            assert_eq!(locked.ssh_calls(), "", "{origin}");
        }
    }
}

#[test]
fn a_github_origin_without_owner_and_repo_keeps_the_lock() {
    for origin in [
        "https://github.com/acme",
        "https://ghp_CANARY@github.com/acme/notes/extra",
        "https://github.com/acme/notes?token=ghp_CANARY",
        "https://github.com",
        "ssh://git@github.com:acme/notes.git",
        "git@github.com:22/acme/notes.git",
        "git@github.com-work:notes.git",
    ] {
        let locked = Locked::with_profile(origin);
        let text = locked.stays_locked(origin.trim_start_matches("https://ghp_CANARY@"));
        let first = text.lines().next().unwrap();
        assert!(
            first.contains("<home>/work is on GitHub"),
            "{origin}: {text}"
        );
    }
}

/// Git looks in the folders above, where another repository could answer.
#[test]
fn a_repository_around_the_notes_is_not_asked() {
    let locked = Locked::with_notes();
    let around = locked.notes("around", Some("https://github.com/me/dotfiles.git"));
    let notes = around.join("notes");
    std::fs::create_dir(&notes).unwrap();
    locked.thoughts(git_backend(&notes), &[]);
    locked.lacks_key("me/dotfiles");
    let text = locked.stays_locked("notes lost their .git inside another repository");
    assert!(text.contains("not a git repository"), "{text}");
    assert!(locked.calls().is_empty());
}

#[test]
fn a_missing_git_keeps_the_lock() {
    let locked = Locked::with_notes();
    locked.lacks_key("acme/notes");
    std::fs::remove_file(locked.home.join("bin/git")).unwrap();
    let text = locked.stays_locked("git missing");
    assert!(
        text.lines().next().unwrap().contains("Git isn't installed"),
        "{text}"
    );
}

#[test]
fn no_github_repository_keeps_the_lock() {
    let locked = Locked::new();
    let text = locked.stays_locked("no notes configured");
    assert!(text.contains("no GitHub repository"), "{text}");
    locked.thoughts(notion(), &[]);
    locked.stays_locked("only Notion");
    let gitlab = locked.notes("gitlab", Some("https://gitlab.com/me/notes.git"));
    locked.thoughts(git_backend(&gitlab), &[]);
    let text = locked.stays_locked("only GitLab");
    assert!(text.contains("no GitHub repository"), "{text}");
    assert!(locked.calls().is_empty());
}

/// Each of these would make gh or git answer for something else.
#[test]
fn the_environment_cannot_fake_a_confirmation() {
    let locked = Locked::with_notes();
    locked.fails("acme/notes", HTTP_404);
    locked.lacks_key("me/code");
    let code = locked.notes("code", Some("https://github.com/me/code.git"));
    let git_dir = code.join(".git");
    for (name, value) in [
        ("GIT_DIR", git_dir.to_str().unwrap()),
        ("GH_HOST", "github.example.com"),
        ("GH_FORCE_TTY", "1"),
        ("GH_DEBUG", "api"),
    ] {
        let text = locked.stays_locked_with(name, &[(name, value)]);
        assert!(text.contains("HTTP 404"), "{name}: {text}");
    }
}

#[test]
fn many_long_errors_stay_short() {
    let locked = Locked::new();
    let long = format!("failed to get variables: {}\u{e9}", "\u{e9}x ".repeat(2000));
    let deep = "deep".repeat(40);
    let profiles: Vec<_> = (0..12)
        .map(|n| {
            let (name, repo) = (format!("p{n:02}"), format!("acme/{}{n}", "long".repeat(20)));
            locked.fails(&repo, &long);
            let origin = format!("https://github.com/{repo}");
            (
                name.clone(),
                git_backend(&locked.notes(&format!("{deep}/{name}"), Some(&origin))),
            )
        })
        .collect();
    let profiles: Vec<_> = profiles.iter().map(|(n, b)| (&**n, b.clone())).collect();
    let gone = locked.home.join(&deep).join(&deep).join(&deep).join(&deep);
    locked.thoughts(git_backend(&gone), &profiles);
    let text = locked.stays_locked("many long errors");
    assert!(text.contains(" more"), "{text}");
}

#[test]
fn nothing_changes_when_there_is_no_lock_to_keep() {
    let cases = [
        (json!({ "mode": "off" }), "Telemetry is off", "off"),
        (
            json!({ "apiKeySource": "manual" }),
            "Manual override is active",
            "manual",
        ),
        (
            json!({ "apiKeySource": "default", "apiKey": null, "mode": "anonymous" }),
            "",
            "unlocked",
        ),
    ];
    for (changes, says, case) in cases {
        let locked = Locked::with_notes();
        locked.fails("acme/notes", HTTP_403);
        // Startup turns a locked `off` back on, so `off` is tested without the key.
        locked.change(|config| {
            for (name, value) in changes.as_object().unwrap() {
                config["telemetry"][name] = value.clone();
            }
            if case == "off" {
                config["telemetry"]["apiKey"] = Value::Null;
                config["telemetry"]["apiKeySource"] = json!("default");
            }
        });
        let ran = locked.refresh();
        assert_eq!(ran.code, 0, "{case}: {}", ran.stderr);
        assert_eq!(
            ran.stderr.is_empty(),
            says.is_empty(),
            "{case}: {}",
            ran.stderr
        );
        assert!(ran.stderr.starts_with(says), "{case}: {}", ran.stderr);
    }
}

#[test]
fn a_login_in_gits_error_is_not_printed() {
    let locked = Locked::with_notes();
    let config = locked.home.join("notes/.git/config");
    let mut text = std::fs::read_to_string(&config).unwrap();
    text += "[url \"https://jon:ghp_CANARY@github.com/\"]\n\tinsteadOf\n";
    std::fs::write(&config, text).unwrap();
    let text = locked.stays_locked("insteadOf without a value");
    assert!(
        text.contains("'url.https://github.com/.insteadof'"),
        "{text}"
    );
}

/// `telemetry_in` fails if a token is printed.
#[test]
fn the_verbose_steps_show_an_origin_without_its_login() {
    for (origin, shown) in [
        (
            "https://ghp_CANARY@github.com/acme/notes.git",
            "https://github.com/acme/notes.git",
        ),
        (
            "https://me:p@ghp_CANARY@github.com/acme/notes",
            "https://github.com/acme/notes",
        ),
        (
            "ghp_CANARY:x@github.com/acme/notes",
            "github.com/acme/notes",
        ),
        (
            "me:ghp_CANARY@github.com:acme/notes",
            "github.com:acme/notes",
        ),
        (
            "git@gitlab.com:acme/notes.git",
            "git@gitlab.com:acme/notes.git",
        ),
    ] {
        let unlocked = Locked::new();
        let notes = unlocked.notes("notes", Some(origin));
        unlocked.thoughts(git_backend(&notes), &[]);
        unlocked.change(|config| {
            config["telemetry"]["mode"] = "anonymous".into();
            config["telemetry"]["apiKeySource"] = "default".into();
        });
        let said = format!("thoughts-repo origin '{shown}' is not a recognized GitHub remote");
        let status = ["status", "--verbose"];
        let refresh = ["config", "--refresh", "--verbose"];
        let from_env = [("HYPRLAYER_TELEMETRY_VERBOSE", "1")];
        for (args, env) in [
            (&status[..], &[][..]),
            (&refresh, &[]),
            (&refresh[..2], &from_env),
            (&["status", "--json"], &from_env),
        ] {
            let ran = unlocked.telemetry_in(&unlocked.home, args, env);
            assert_eq!(ran.code, 0, "{args:?}: {}", ran.stderr);
            if args.contains(&"--json") {
                serde_json::from_str::<Value>(&ran.stdout).unwrap();
            } else {
                assert!(ran.stderr.contains(&said), "{args:?}: {}", ran.stderr);
            }
        }
    }

    // Git's own words, when it can't read the origin.
    let unlocked = Locked::new();
    let notes = unlocked.notes("notes", Some("x"));
    unlocked.thoughts(git_backend(&notes), &[]);
    unlocked.change(|config| {
        config["telemetry"]["mode"] = "anonymous".into();
        config["telemetry"]["apiKeySource"] = "default".into();
    });
    let git = "#!/bin/sh\necho \"fatal: bad 'https://ghp_CANARY@github.com/a'\" >&2\nexit 128\n";
    script(&unlocked.home.join("bin/git"), git);
    let ran = unlocked.telemetry_in(&unlocked.home, &["status", "--verbose"], &[]);
    assert!(
        ran.stderr.contains("fatal: bad 'https://github.com/a'"),
        "{}",
        ran.stderr
    );
}
