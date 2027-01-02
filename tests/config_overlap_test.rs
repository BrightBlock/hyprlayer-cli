//! Commands that overlap keep each other's changes to `config.json`.
//! One command is held in a local stub until the other is done.

// The loopback override these need is compiled out of release builds.
#![cfg(debug_assertions)]

mod common;
use common::*;

use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const PATIENCE: Duration = Duration::from_secs(60);

#[derive(Default)]
struct Gate {
    /// (a request came in, it may be answered)
    state: Mutex<(bool, bool)>,
    changed: Condvar,
}

impl Gate {
    fn set(&self, change: impl FnOnce(&mut (bool, bool))) {
        change(&mut self.state.lock().unwrap());
        self.changed.notify_all();
    }

    fn wait(&self, ready: impl Fn(&(bool, bool)) -> bool) -> bool {
        let state = self.state.lock().unwrap();
        let waited = self
            .changed
            .wait_timeout_while(state, PATIENCE, |state| !ready(state));
        !waited.unwrap().1.timed_out()
    }
}

/// Stands in for GitHub: has the agent files, but no newer release.
struct GitHub {
    port: u16,
    gate: Arc<Gate>,
}

impl GitHub {
    fn holding() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let gate = Arc::new(Gate::default());
        let held = Arc::clone(&gate);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let _ = answer(stream, &held);
            }
        });
        Self { port, gate }
    }

    fn open() -> Self {
        let github = Self::holding();
        github.release();
        github
    }

    fn release(&self) {
        self.gate.set(|state| state.1 = true);
    }
}

fn answer(mut stream: TcpStream, gate: &Gate) -> std::io::Result<()> {
    let mut lines = BufReader::new(stream.try_clone()?).lines();
    let request = lines.next().unwrap_or(Ok(String::new()))?;
    for line in lines {
        if line?.is_empty() {
            break;
        }
    }
    gate.set(|state| state.0 = true);
    gate.wait(|state| state.1);
    let path = request.split(' ').nth(1).unwrap_or("");
    let name = path.rsplit('/').next().unwrap();
    let body = match name {
        "SHA256SUMS" => {
            Some(sums(bundles().iter().map(|(n, b)| (n.as_str(), b.as_slice()))).into_bytes())
        }
        _ => bundles()
            .iter()
            .find(|(asset, _)| asset == name)
            .map(|(_, bytes)| bytes.clone()),
    };
    let code = if body.is_some() { 200 } else { 404 };
    let body = body.unwrap_or_default();
    write!(
        stream,
        "HTTP/1.1 {code} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )?;
    stream.write_all(&body)
}

/// A command stopped halfway, after it loaded the config.
struct Held {
    child: Option<Child>,
    release: Box<dyn Fn()>,
    args: String,
}

impl Held {
    fn finish(mut self) -> Ran {
        (self.release)();
        let mut child = self.child.take().unwrap();
        let start = Instant::now();
        while child.try_wait().unwrap().is_none() {
            if start.elapsed() > PATIENCE {
                let _ = child.kill();
                panic!("{} never ended", self.args);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        Ran::new(&self.args, child.wait_with_output().unwrap())
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        (self.release)();
        if let Some(child) = &mut self.child {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

struct Ran {
    args: String,
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

impl Ran {
    fn new(args: &str, out: Output) -> Self {
        Self {
            args: args.to_string(),
            code: out.status.code(),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        }
    }

    #[track_caller]
    fn ok(self) -> Self {
        self.exits(0)
    }

    #[track_caller]
    fn exits(self, code: i32) -> Self {
        let Self {
            args,
            stdout,
            stderr,
            ..
        } = &self;
        assert_eq!(self.code, Some(code), "{args}\n{stdout}\n{stderr}");
        self
    }
}

fn now() -> u64 {
    std::time::UNIX_EPOCH.elapsed().unwrap().as_secs()
}

fn git_backend() -> Value {
    json!({ "kind": "git", "thoughtsRepo": "~/thoughts", "reposDir": "repos", "globalDir": "global" })
}

/// Nothing at startup asks GitHub for a key until a day has passed.
fn telemetry(mode: &str) -> Value {
    json!({ "mode": mode, "installationId": "11111111-2222-3333-4444-555555555555",
        "deviceSalt": "00000000000000000000000000000000", "apiKeySource": "default",
        "lastFlush": 0, "lastConfigRefresh": 0, "lastEnrollmentCheck": now() })
}

struct World {
    _dir: tempfile::TempDir,
    home: PathBuf,
    config: PathBuf,
    /// Answers the commands that aren't held.
    github: GitHub,
}

impl World {
    fn new() -> Self {
        let (dir, home) = isolated_dirs();
        #[cfg(unix)]
        let home = home.canonicalize().unwrap();
        std::fs::write(
            home.join(".gitconfig"),
            "[user]\n\tname = sandbox\n\temail = sandbox@example.com\n",
        )
        .unwrap();
        let world = Self {
            _dir: dir,
            config: home.join("config.json"),
            home,
            github: GitHub::open(),
        };
        let notes = world.repo("thoughts");
        // A half-made notes folder would stop the second of two first inits.
        for folder in ["repos", "global"] {
            std::fs::create_dir(notes.join(folder)).unwrap();
        }
        world.write(json!({
            "version": 4,
            "thoughts": { "user": "sam", "backend": git_backend(), "repoMappings": {}, "profiles": {} },
            "telemetry": telemetry("off"),
        }));
        world
    }

    fn repo(&self, name: &str) -> PathBuf {
        let out = isolate(&mut Command::new("git"), &self.home)
            .args(["init", "--quiet", name])
            .current_dir(&self.home)
            .output()
            .unwrap();
        assert!(out.status.success());
        self.home.join(name)
    }

    fn write(&self, config: Value) {
        std::fs::write(&self.config, config.to_string()).unwrap();
    }

    fn load(&self) -> Value {
        serde_json::from_slice(&std::fs::read(&self.config).unwrap()).unwrap()
    }

    fn change(&self, change: impl FnOnce(&mut Value)) {
        let mut config = self.load();
        change(&mut config);
        self.write(config);
    }

    fn lock_file(&self) -> PathBuf {
        self.home.join(".config.json.lock")
    }

    /// The projects in `repoMappings`.
    fn mapped(&self) -> BTreeSet<String> {
        let config = self.load();
        let mappings = config["thoughts"]["repoMappings"].as_object().unwrap();
        mappings
            .values()
            .map(|name| name.as_str().unwrap().to_string())
            .collect()
    }

    #[track_caller]
    fn assert_mapped(&self, names: &[&str]) {
        let names = names.iter().map(|name| name.to_string()).collect();
        assert_eq!(self.mapped(), names);
    }

    fn command(&self, repo: &str, args: &[&str], github: &GitHub) -> Command {
        let mut command = Command::new(hyprlayer_bin());
        isolate(&mut command, &self.home)
            .current_dir(self.home.join(repo))
            .args(args)
            .arg("--config-file")
            .arg(&self.config)
            .env("HYPRLAYER_TEST_GITHUB_PORT", github.port.to_string())
            // Its release check is the one that asks GitHub, on every system.
            .env("HYPRLAYER_INSTALL_METHOD", "cargo")
            .env("HYPRLAYER_DISABLE_BACKGROUND_FLUSH", "1")
            .env("HYPRLAYER_SKIP_AGENT_CHECK", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for var in [
            "HTTP_PROXY",
            "http_proxy",
            "ALL_PROXY",
            "all_proxy",
            "GH_TOKEN",
            "GITHUB_TOKEN",
            "RUST_BACKTRACE",
        ] {
            command.env_remove(var);
        }
        command
    }

    fn run(&self, repo: &str, args: &[&str]) -> Ran {
        let out = self.command(repo, args, &self.github).output().unwrap();
        Ran::new(&args.join(" "), out)
    }

    fn start(&self, repo: &str, args: &[&str]) -> Held {
        self.start_with(repo, args, |_| {})
    }

    fn start_with(&self, repo: &str, args: &[&str], set_up: impl Fn(&mut Command)) -> Held {
        let github = GitHub::holding();
        let mut command = self.command(repo, args, &github);
        set_up(&mut command);
        let child = command.spawn().unwrap();
        let gate = Arc::clone(&github.gate);
        let held = Held {
            child: Some(child),
            release: Box::new(move || github.release()),
            args: args.join(" "),
        };
        assert!(gate.wait(|state| state.0), "{} asked nothing", held.args);
        held
    }

    /// Held by the release check at startup, or by the download of `ai reinstall`.
    fn hold(&self, repo: &str, args: &[&str]) -> Held {
        self.change(|config| {
            config.as_object_mut().unwrap().remove("lastVersionCheck");
        });
        self.start(repo, args)
    }

    /// `ai reinstall`, past its startup checks and waiting for the download.
    fn hold_install(&self) -> Held {
        self.change(|config| config["lastVersionCheck"] = json!(now()));
        self.start(".", &["ai", "reinstall"])
    }

    fn init(&self, name: &str) -> Ran {
        self.repo(name);
        self.run(name, &init(name))
    }
}

fn init(name: &str) -> [&str; 5] {
    ["thoughts", "init", "--yes", "--directory", name]
}

/// Keeps what happened in `target/e2e/config-overlap/`.
fn record(case: &str, before: &str, after: &World, runs: &[&Ran]) {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/e2e/config-overlap");
    std::fs::create_dir_all(&dir).unwrap();
    let mut text = String::new();
    for run in runs {
        text += &format!(
            "$ hyprlayer {}\nexit {:?}\n{}{}\n",
            run.args, run.code, run.stdout, run.stderr
        );
    }
    let file = std::fs::read_to_string(&after.config).unwrap_or_default();
    let text = format!("{text}-- before the first ended\n{before}\n\n-- at the end\n{file}\n");
    std::fs::write(dir.join(format!("{case}.txt")), text).unwrap();
}

// --- repositories and profiles ---------------------------------------------

#[test]
fn a_repo_added_during_an_agent_install_stays_mapped() {
    let mut world = World::new();
    // The default place, where the other tests name the file.
    let folder = if cfg!(target_os = "macos") {
        "Library/Application Support/hyprlayer"
    } else {
        "hyprlayer"
    };
    let default = world.home.join(folder).join("config.json");
    std::fs::create_dir_all(default.parent().unwrap()).unwrap();
    std::fs::rename(&world.config, &default).unwrap();
    world.config = default;

    let install = world.hold_install();
    let added = world.init("demo").ok();
    world.assert_mapped(&["demo"]);
    let before = std::fs::read_to_string(&world.config).unwrap();
    let installed = install.finish().ok();
    record("install-and-init", &before, &world, &[&added, &installed]);

    world.assert_mapped(&["demo"]);
    assert_eq!(world.load()["agentsInstalledVersion"], VERSION);
    assert!(world.home.join(".claude/skills/commit").exists());
}

#[test]
fn two_repos_added_at_once_are_both_mapped() {
    let world = World::new();
    world.repo("one");
    let one = world.hold("one", &init("one"));
    world.init("two").ok();
    one.finish().ok();
    world.assert_mapped(&["one", "two"]);
    assert!(world.load()["lastVersionCheck"].is_number());
}

#[test]
fn ten_repos_added_at_once_are_all_mapped() {
    let world = World::new();
    // An old file, so they also meet while moving it to the new format.
    world.change(|config| config["version"] = json!(3));
    let names: Vec<String> = (0..10).map(|n| format!("repo{n}")).collect();
    let mut held = Vec::new();
    for name in &names {
        world.repo(name);
        held.push(world.start(name, &init(name)));
    }
    for init in &held {
        (init.release)();
    }
    for init in held {
        init.finish().ok();
    }
    assert_eq!(world.mapped(), names.into_iter().collect());
    assert_eq!(world.load()["version"], 4);
    let left: Vec<_> = std::fs::read_dir(&world.home)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name.contains(".tmp."))
        .collect();
    assert_eq!(left, [""; 0]);
}

#[test]
fn a_repo_removed_during_another_command_stays_removed() {
    let world = World::new();
    world.init("old").ok();
    world.init("other").ok();
    let install = world.hold_install();
    world.run("old", &["thoughts", "uninit"]).ok();
    install.finish().ok();
    world.assert_mapped(&["other"]);
}

#[test]
fn removing_a_repo_keeps_one_added_meanwhile() {
    let world = World::new();
    world.init("old").ok();
    let uninit = world.hold("old", &["thoughts", "uninit"]);
    world.init("new").ok();
    uninit.finish().ok();
    world.assert_mapped(&["new"]);
}

#[test]
fn profiles_changed_during_another_command_stay_changed() {
    let world = World::new();
    world.change(|config| {
        config["thoughts"]["profiles"] =
            json!({ "old": { "backend": git_backend() }, "same": { "backend": git_backend() } });
    });
    let install = world.hold_install();
    let create = ["thoughts", "profile", "create", "new", "--repo", "~/new"];
    let folders = ["--repos-dir", "r", "--global-dir", "g"];
    world.run(".", &[&create[..], &folders].concat()).ok();
    world
        .run(".", &["thoughts", "profile", "delete", "old"])
        .ok();
    install.finish().ok();

    let profiles = world.load()["thoughts"]["profiles"].clone();
    let names: Vec<_> = profiles.as_object().unwrap().keys().collect();
    assert_eq!(names, ["new", "same"]);
    assert_eq!(
        profiles["new"]["backend"],
        json!({ "kind": "git", "thoughtsRepo": "~/new", "reposDir": "r", "globalDir": "g" })
    );
}

#[test]
fn a_backend_switched_during_another_command_stays_whole() {
    let world = World::new();
    let install = world.hold_install();
    world.repo("pages");
    let switch = ["--backend", "notion", "--parent-page-id", "p1"];
    world
        .run("pages", &[&init("pages")[..], &switch].concat())
        .ok();
    install.finish().ok();
    assert_eq!(
        world.load()["thoughts"]["backend"],
        json!({ "kind": "notion", "parentPageId": "p1" })
    );
    world.assert_mapped(&["pages"]);
}

// --- the file itself -------------------------------------------------------

#[test]
fn a_config_deleted_during_another_command_is_written_in_full() {
    let world = World::new();
    world.init("demo").ok();
    let install = world.hold_install();
    std::fs::remove_file(&world.config).unwrap();
    install.finish().ok();
    world.assert_mapped(&["demo"]);
    let config = world.load();
    assert_eq!(config["thoughts"]["user"], "sam");
    assert_eq!(config["thoughts"]["backend"], git_backend());
    assert_eq!(config["agentsInstalledVersion"], VERSION);
}

#[test]
fn a_config_that_became_unreadable_is_left_alone() {
    for (body, advice) in [
        (
            "{ half a file",
            "Repair or remove that file, then run the command again.",
        ),
        (
            r#"{"version": 5, "new": true}"#,
            "It is from a newer version of Hyprlayer. To update, run:\n    hyprlayer self-update",
        ),
    ] {
        let world = World::new();
        let install = world.hold_install();
        std::fs::write(&world.config, body).unwrap();
        let ran = install.finish().exits(1);
        assert_eq!(std::fs::read_to_string(&world.config).unwrap(), body);
        let said = &ran.stderr;
        assert!(said.contains("was not changed, because"), "{said}");
        assert!(said.contains(&world.config.display().to_string()), "{said}");
        assert!(said.contains(&format!("\n\n{advice}")), "{said}");
    }
}

#[test]
fn commands_work_where_the_lock_cannot_be_made() {
    let world = World::new();
    std::fs::create_dir(world.lock_file()).unwrap();
    world.repo("one");
    let one = world.hold("one", &init("one"));
    world.init("two").ok();
    one.finish().ok();
    world.assert_mapped(&["one", "two"]);
    world.run("one", &["thoughts", "uninit"]).ok();
    world.assert_mapped(&["two"]);
}

#[test]
fn a_command_that_only_reads_needs_no_lock() {
    use fs2::FileExt;
    let world = World::new();
    let read = ["ai", "status", "--read-only", "--json"];
    world.run(".", &read).ok();
    assert!(!world.lock_file().exists());

    let lock = std::fs::File::create(world.lock_file()).unwrap();
    lock.lock_exclusive().unwrap();
    let mut reader = world.start_free(&read);
    let start = Instant::now();
    while reader.try_wait().unwrap().is_none() {
        if start.elapsed() > PATIENCE {
            let _ = reader.kill();
            panic!("it waits for the lock");
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(reader.wait().unwrap().success());
}

impl World {
    fn start_free(&self, args: &[&str]) -> Child {
        self.command(".", args, &self.github).spawn().unwrap()
    }
}

#[test]
#[cfg(unix)]
fn commands_work_in_a_folder_that_cannot_be_changed() {
    use std::os::unix::fs::PermissionsExt;
    let mut world = World::new();
    let folder = world.home.join("fixed");
    std::fs::create_dir(&folder).unwrap();
    world.config = folder.join("config.json");
    world.write(json!({
        "version": 4, "disableUpdateCheck": true,
        "thoughts": { "user": "sam", "backend": git_backend(), "repoMappings": {},
            "profiles": { "old": { "backend": git_backend() } } },
        "telemetry": telemetry("off"),
    }));
    let allow = |mode| {
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    allow(0o555);
    let listed = world.run(".", &["thoughts", "profile", "list"]);
    let deleted = world.run(".", &["thoughts", "profile", "delete", "old"]);
    allow(0o755);
    listed.ok();
    deleted.ok();
    assert_eq!(world.load()["thoughts"]["profiles"], Value::Null);
}

// --- telemetry -------------------------------------------------------------

const OPT_INS: [&[&str]; 2] = [
    &["telemetry", "init", "--mode", "identified"],
    &["telemetry", "on"],
];

impl World {
    /// Off, with the username in no stored event.
    #[track_caller]
    fn assert_opted_out(&self) {
        assert_eq!(self.load()["telemetry"]["mode"], "off");
        let spool = std::fs::read_to_string(locate_spool(&self.home)).unwrap_or_default();
        assert!(
            !spool.contains("identify") && !spool.contains("sam"),
            "{spool}"
        );
    }
}

#[test]
fn opting_out_during_a_release_check_or_download_wins() {
    for opt_in in OPT_INS {
        for downloads in [false, true] {
            let world = World::new();
            world.change(|config| config["telemetry"] = telemetry("anonymous"));
            let held = match downloads {
                false => world.hold(".", opt_in),
                true => {
                    world.change(|config| config["lastVersionCheck"] = json!(now()));
                    world.start_with(".", opt_in, |command| {
                        command.env_remove("HYPRLAYER_SKIP_AGENT_CHECK");
                    })
                }
            };
            world.run(".", &["telemetry", "off"]).ok();
            held.finish().ok();
            world.assert_opted_out();
        }
    }
}

/// Commands held in a stub `gh`, and an organization that can lock telemetry.
#[cfg(unix)]
mod organization {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// `$GH_HOLD` stops it until that file exists; `$GH_KEY` is the organization's key.
    const GH: &str = r#"#!/bin/sh
if [ -n "$GH_HOLD" ]; then
    : > "$GH_HOLD.reached"
    tries=0
    while [ ! -f "$GH_HOLD" ] && [ $tries -lt 3000 ]; do sleep 0.02; tries=$((tries + 1)); done
fi
case "$4 $5" in
    "get HYPRLAYER_TELEMETRY_KEY") if [ -n "$GH_KEY" ]; then echo "$GH_KEY"; exit 0; fi ;;
    "get HYPRLAYER_ORG_ID") if [ -n "$GH_KEY" ]; then echo "$GH_KEY-org"; exit 0; fi ;;
    "list ") exit 0 ;;
esac
echo "variable $5 was not found" >&2
exit 1
"#;

    const REFRESH: [&str; 3] = ["telemetry", "config", "--refresh"];

    fn locked(key: &str) -> Value {
        let mut telemetry = telemetry("identified");
        telemetry["apiKey"] = json!(key);
        telemetry["apiKeySource"] = json!("github");
        telemetry["orgId"] = json!(format!("{key}-org"));
        telemetry
    }

    fn world(telemetry: Value) -> World {
        let world = World::new();
        let bin = world.home.join("bin");
        std::fs::create_dir(&bin).unwrap();
        let gh = bin.join("gh");
        std::fs::write(&gh, GH).unwrap();
        std::fs::set_permissions(&gh, PermissionsExt::from_mode(0o755)).unwrap();
        let notes = world.home.join("thoughts");
        let origin = [
            "remote",
            "add",
            "origin",
            "https://github.com/acme/notes.git",
        ];
        let out = isolate(&mut Command::new("git"), &world.home)
            .args(origin)
            .current_dir(notes)
            .output()
            .unwrap();
        assert!(out.status.success());
        world.change(|config| {
            config["lastVersionCheck"] = json!(now());
            config["telemetry"] = telemetry;
        });
        world
    }

    impl World {
        fn with_gh(&self, repo: &str, args: &[&str], github: &GitHub, key: &str) -> Command {
            let mut command = self.command(repo, args, github);
            let path = std::env::var("PATH").unwrap();
            command
                .env(
                    "PATH",
                    format!("{}:{path}", self.home.join("bin").display()),
                )
                .env("GH_CONFIG_DIR", self.home.join("gh"))
                .env("GH_KEY", key)
                .env_remove("GH_HOLD");
            command
        }

        fn run_keyed(&self, repo: &str, args: &[&str], key: &str) -> Ran {
            let out = self.with_gh(repo, args, &self.github, key).output();
            Ran::new(&args.join(" "), out.unwrap())
        }

        fn hold_in_gh(&self, repo: &str, args: &[&str], key: &str) -> Held {
            let go = self.home.join("go");
            let reached = self.home.join("go.reached");
            let child = self
                .with_gh(repo, args, &self.github, key)
                .env("GH_HOLD", &go)
                .spawn()
                .unwrap();
            let held = Held {
                child: Some(child),
                release: Box::new(move || {
                    let _ = std::fs::write(&go, "");
                }),
                args: args.join(" "),
            };
            let start = Instant::now();
            while !reached.exists() {
                assert!(start.elapsed() < PATIENCE, "{} never ran gh", held.args);
                std::thread::sleep(Duration::from_millis(5));
            }
            held
        }

        /// The four values that belong together.
        fn policy(&self) -> Value {
            let telemetry = &self.load()["telemetry"];
            let names = ["mode", "apiKey", "apiKeySource", "orgId"];
            names.iter().map(|name| telemetry[*name].clone()).collect()
        }
    }

    fn locked_by(key: &str) -> Value {
        json!(["identified", key, "github", format!("{key}-org")])
    }

    /// Whether `pid` has the lock file open, which it does once it has loaded the config.
    fn is_saving(pid: u32) -> bool {
        let name = ".config.json.lock";
        if let Ok(files) = std::fs::read_dir(format!("/proc/{pid}/fd")) {
            let mut targets = files.flatten().filter_map(|f| f.path().read_link().ok());
            return targets.any(|target| target.ends_with(name));
        }
        let out = Command::new("lsof")
            .args(["-nP", "-w", "-p", &pid.to_string()])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).contains(name)
    }

    impl World {
        /// Held between loading the config and saving it.
        fn hold_save(&self, repo: &str, args: &[&str]) -> Held {
            use fs2::FileExt;
            let lock = std::fs::File::create(self.lock_file()).unwrap();
            lock.lock_exclusive().unwrap();
            let child = self.with_gh(repo, args, &self.github, "").spawn().unwrap();
            let pid = child.id();
            let held = Held {
                child: Some(child),
                release: Box::new(move || {
                    let _ = FileExt::unlock(&lock);
                }),
                args: args.join(" "),
            };
            let start = Instant::now();
            while !is_saving(pid) {
                assert!(start.elapsed() < PATIENCE, "{} never saved", held.args);
                std::thread::sleep(Duration::from_millis(5));
            }
            // The next command makes a lock file of its own, so only this one waits.
            std::fs::remove_file(self.lock_file()).unwrap();
            held
        }

        /// Repo `a`, mapped to the profile if there is one, and repo `b`, not added yet.
        fn with_backend(backend: &Value, profile: Option<&str>) -> Self {
            let world = world(telemetry("off"));
            // Setting up Anytype must not reach the real ones.
            for cli in ["claude", "codex"] {
                let path = world.home.join("bin").join(cli);
                std::fs::write(&path, "#!/bin/sh\nexit 0\n").unwrap();
                std::fs::set_permissions(&path, PermissionsExt::from_mode(0o755)).unwrap();
            }
            world.repo("b");
            let a = world.repo("a").display().to_string();
            world.change(|config| {
                let thoughts = &mut config["thoughts"];
                match profile {
                    Some(name) => {
                        thoughts["profiles"] = json!({ name: { "backend": backend } });
                        thoughts["repoMappings"] = json!({ a: { "repo": "a", "profile": name } });
                    }
                    None => {
                        thoughts["backend"] = backend.clone();
                        thoughts["repoMappings"] = json!({ a: "a" });
                    }
                }
            });
            world
        }

        fn backend(&self, profile: Option<&str>) -> Value {
            let thoughts = &self.load()["thoughts"];
            match profile {
                Some(name) => thoughts["profiles"][name]["backend"].clone(),
                None => thoughts["backend"].clone(),
            }
        }

        /// The username stays out of every stored event.
        fn assert_anonymous(&self) {
            let spool = std::fs::read_to_string(locate_spool(&self.home)).unwrap_or_default();
            assert!(
                !spool.contains("identify") && !spool.contains("sam"),
                "{spool}"
            );
        }
    }

    fn anytype() -> Value {
        json!({ "kind": "anytype", "spaceId": "s", "apiTokenEnv": "OLD" })
    }

    #[test]
    fn two_changes_to_one_backend_are_both_kept() {
        let cases = [
            (
                anytype(),
                ["storage", "set-type-id", "T"],
                ["--api-token-env", "NEW"],
                json!({ "kind": "anytype", "spaceId": "s", "typeId": "T", "apiTokenEnv": "NEW" }),
            ),
            (
                json!({ "kind": "notion", "parentPageId": "old" }),
                ["storage", "set-database-id", "D"],
                ["--parent-page-id", "new"],
                json!({ "kind": "notion", "parentPageId": "new", "databaseId": "D" }),
            ),
        ];
        for (backend, set_id, change, both) in &cases {
            for profile in [None, Some("work")] {
                let mut add = [&init("b")[..], change].concat();
                if let Some(name) = profile {
                    add.extend(["--profile", name]);
                }
                let (id, add) = (("a", &set_id[..]), ("b", &add[..]));
                for (first, last) in [(id, add), (add, id)] {
                    let world = World::with_backend(backend, profile);
                    let held = world.hold_save(last.0, last.1);
                    let ran = world.run_keyed(first.0, first.1, "").ok();
                    let before = std::fs::read_to_string(&world.config).unwrap();
                    let late = held.finish().ok();
                    record("one-backend", &before, &world, &[&ran, &late]);
                    assert_eq!(world.backend(profile), *both, "last: {}", late.args);
                }
            }
        }
    }

    #[test]
    fn a_backend_of_another_kind_is_never_mixed() {
        let notion = json!({ "kind": "notion", "parentPageId": "p" });
        let typed =
            json!({ "kind": "anytype", "spaceId": "s", "typeId": "T", "apiTokenEnv": "OLD" });
        let switch = ["--backend", "notion", "--parent-page-id", "p"];
        let switch = [&init("b")[..], &switch].concat();
        let (id, switch) = (
            ("a", &["storage", "set-type-id", "T"][..]),
            ("b", &switch[..]),
        );
        for (first, last, saved) in [(id, switch, &notion), (switch, id, &typed)] {
            let world = World::with_backend(&anytype(), None);
            let held = world.hold_save(last.0, last.1);
            world.run_keyed(first.0, first.1, "").ok();
            held.finish().ok();
            assert_eq!(world.backend(None), *saved);
        }
    }

    #[test]
    fn a_repo_added_to_a_profile_deleted_meanwhile_keeps_the_profile() {
        let world = World::with_backend(&git_backend(), Some("work"));
        world.change(|config| config["thoughts"]["repoMappings"] = json!({}));
        let add = [&init("b")[..], &["--profile", "work"]].concat();
        let held = world.hold_save("b", &add);
        let delete = ["thoughts", "profile", "delete", "work"];
        world.run_keyed(".", &delete, "").ok();
        assert_eq!(world.backend(Some("work")), Value::Null);
        held.finish().ok();
        assert_eq!(world.backend(Some("work")), git_backend());
        let b = world.home.join("b").display().to_string();
        assert_eq!(
            world.load()["thoughts"]["repoMappings"],
            json!({ b: { "repo": "b", "profile": "work" } })
        );
    }

    #[test]
    fn a_profile_deleted_by_force_stays_deleted() {
        let world = World::with_backend(&git_backend(), Some("work"));
        let held = world.hold_save("b", &init("b"));
        let delete = ["thoughts", "profile", "delete", "work", "--force"];
        world.run_keyed(".", &delete, "").ok();
        held.finish().ok();
        assert_eq!(world.backend(Some("work")), Value::Null);
    }

    #[test]
    fn opting_out_keeps_the_username_out_of_the_events() {
        let world = world(telemetry("anonymous"));
        let identified = ["telemetry", "init", "--mode", "identified"];
        let held = world.hold_in_gh(".", &identified, "");
        world.run_keyed(".", &["telemetry", "off"], "").ok();
        held.finish().ok();
        assert_eq!(world.policy(), json!(["off", null, "default", null]));
        world.assert_anonymous();
    }

    /// Startup looks for an organization's key before the command itself runs.
    fn looking_for_a_key(mut telemetry: Value) -> World {
        telemetry["lastEnrollmentCheck"] = json!(0);
        world(telemetry)
    }

    #[test]
    fn opting_out_before_or_after_the_command_loads_ends_the_same() {
        for opt_in in OPT_INS {
            let ends = [looking_for_a_key, world].map(|world| {
                let world = world(telemetry("anonymous"));
                let held = world.hold_in_gh(".", opt_in, "");
                let off = world.run_keyed(".", &["telemetry", "off"], "").ok();
                let before = std::fs::read_to_string(&world.config).unwrap();
                let ran = held.finish().ok();
                record("opt-out-at-startup", &before, &world, &[&off, &ran]);
                world.assert_opted_out();
                let hook = std::fs::read_to_string(world.home.join(".claude/settings.json"));
                assert!(!hook.unwrap_or_default().contains("record-from-hook"));
                (ran.stdout, ran.stderr)
            });
            assert_eq!(ends[0], ends[1], "{opt_in:?}");
        }
    }

    #[test]
    fn opting_out_during_a_first_opt_in_wins() {
        for opt_in in OPT_INS {
            let world = world(json!({}));
            let held = world.hold_in_gh(".", opt_in, "");
            world.run_keyed(".", &["telemetry", "off"], "").ok();
            held.finish().ok();
            world.assert_opted_out();
        }
    }

    #[test]
    fn telemetry_that_was_off_or_new_can_be_turned_on() {
        for (opt_in, mode) in OPT_INS.into_iter().zip(["identified", "anonymous"]) {
            for start in [telemetry("off"), json!({})] {
                let world = looking_for_a_key(start);
                let held = world.hold_in_gh(".", opt_in, "");
                world.repo("other");
                world.run_keyed("other", &init("other"), "").ok();
                held.finish().ok();
                assert_eq!(world.policy(), json!([mode, null, "default", null]));
                world.assert_mapped(&["other"]);
            }
        }
    }

    #[test]
    fn a_lock_found_at_startup_is_no_opt_out() {
        for opt_in in OPT_INS {
            for mode in ["off", "anonymous"] {
                let world = looking_for_a_key(telemetry(mode));
                world.run_keyed(".", opt_in, "phc_new").ok();
                assert_eq!(world.policy(), locked_by("phc_new"));
            }
        }
    }

    #[test]
    fn a_lock_released_meanwhile_is_not_announced() {
        let mut telemetry = locked("phc_old");
        telemetry["mode"] = json!("anonymous");
        telemetry["lastEnrollmentCheck"] = json!(0);
        let world = world(telemetry);
        let held = world.hold_in_gh(".", &["thoughts", "status"], "phc_old");
        world.run_keyed(".", &REFRESH, "").ok();
        let ran = held.finish().ok();
        assert_eq!(world.policy(), json!(["anonymous", null, "default", null]));
        assert!(!ran.stderr.contains("organization"), "{}", ran.stderr);
        world.assert_anonymous();
    }

    #[test]
    fn an_install_during_an_opt_out_stores_no_event() {
        let world = world(telemetry("anonymous"));
        let install = world.hold_install();
        world.run_keyed(".", &["telemetry", "off"], "").ok();
        install.finish().ok();
        let spool = std::fs::read_to_string(locate_spool(&world.home)).unwrap_or_default();
        assert!(!spool.contains("install\""), "{spool}");
    }

    #[test]
    fn a_repo_added_while_another_waits_for_gh_stays_mapped() {
        let world = world(telemetry("off"));
        world.repo("one");
        let one = world.hold_in_gh("one", &init("one"), "");
        world.assert_mapped(&["one"]);
        world.repo("two");
        world.run_keyed("two", &init("two"), "").ok();
        one.finish().ok();
        world.assert_mapped(&["one", "two"]);
    }

    #[test]
    fn turning_telemetry_off_does_not_undo_a_lock_made_meanwhile() {
        let world = world(telemetry("anonymous"));
        world.change(|config| {
            config.as_object_mut().unwrap().remove("lastVersionCheck");
        });
        let github = GitHub::holding();
        let off = ["telemetry", "off"];
        let child = world.with_gh(".", &off, &github, "").spawn().unwrap();
        let gate = Arc::clone(&github.gate);
        let held = Held {
            child: Some(child),
            release: Box::new(move || github.release()),
            args: off.join(" "),
        };
        assert!(gate.wait(|state| state.0));
        let refreshed = world.run_keyed(".", &REFRESH, "phc_new").ok();
        assert_eq!(world.policy(), locked_by("phc_new"));
        let before = std::fs::read_to_string(&world.config).unwrap();
        let refused = held.finish().exits(2);
        record("lock-and-off", &before, &world, &[&refreshed, &refused]);
        assert!(refused.stderr.contains("`phc_new-org`"));
        assert_eq!(world.policy(), locked_by("phc_new"));
    }

    #[test]
    fn a_weaker_mode_does_not_undo_a_lock_made_meanwhile() {
        let world = world(telemetry("off"));
        let weaker = ["telemetry", "init", "--mode", "anonymous"];
        let held = world.hold_in_gh(".", &weaker, "");
        world.repo("work");
        world.run_keyed("work", &init("work"), "phc_new").ok();
        let refused = held.finish().exits(2);
        assert!(refused.stderr.contains("`phc_new-org`"));
        assert_eq!(world.policy(), locked_by("phc_new"));
        world.assert_mapped(&["work"]);
    }

    #[test]
    fn turning_telemetry_on_does_not_undo_a_lock_made_meanwhile() {
        let world = world(telemetry("off"));
        let held = world.hold_in_gh(".", &["telemetry", "on"], "");
        world.repo("work");
        world.run_keyed("work", &init("work"), "phc_new").ok();
        held.finish().ok();
        assert_eq!(world.policy(), locked_by("phc_new"));
    }

    #[test]
    fn a_refresh_without_a_key_does_not_undo_a_lock_made_meanwhile() {
        let world = world(telemetry("identified"));
        let held = world.hold_in_gh(".", &REFRESH, "");
        world.repo("work");
        world.run_keyed("work", &init("work"), "phc_new").ok();
        held.finish().ok();
        assert_eq!(world.policy(), locked_by("phc_new"));
    }

    #[test]
    fn a_key_that_is_gone_releases_the_lock_and_keeps_a_new_repo() {
        let world = world(locked("phc_old"));
        let held = world.hold_in_gh(".", &REFRESH, "");
        world.repo("demo");
        world.run_keyed("demo", &init("demo"), "phc_old").ok();
        held.finish().ok();
        assert_eq!(world.policy(), json!(["anonymous", null, "default", null]));
        world.assert_mapped(&["demo"]);
    }

    #[test]
    fn a_key_that_is_gone_does_not_release_a_newer_one() {
        let world = world(locked("phc_old"));
        let held = world.hold_in_gh(".", &REFRESH, "");
        world.run_keyed(".", &REFRESH, "phc_new").ok();
        held.finish().ok();
        assert_eq!(world.policy(), locked_by("phc_new"));
    }

    #[test]
    fn a_first_run_keeps_the_choice_and_identity_saved_meanwhile() {
        let world = world(json!({}));
        let first = world.hold_in_gh(".", &["thoughts", "status"], "");
        world.run_keyed(".", &["telemetry", "off"], "").ok();
        let chosen = world.load()["telemetry"].clone();
        assert!(chosen["installationId"].is_string());
        first.finish().ok();
        let telemetry = world.load()["telemetry"].clone();
        assert_eq!(telemetry["mode"], "off");
        assert_eq!(telemetry["installationId"], chosen["installationId"]);
        assert_eq!(telemetry["deviceSalt"], chosen["deviceSalt"]);
    }
}
