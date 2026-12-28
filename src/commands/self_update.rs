//! `hyprlayer self-update` dispatch and direct binary replacement.

use anyhow::{Context, Result, anyhow, bail};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;
use wait_timeout::ChildExt;

use crate::agents;
use crate::cli::SelfUpdateArgs;
use crate::http;
use crate::integrity;
use crate::release;
use crate::version::{self, InstallMethod, UpdateInfo};
use crate::version_source;

/// Hard ceiling on the downloaded binary. Real builds sit ~25–35 MB; 200 MB
/// is plenty of headroom and stops a hostile/misconfigured source from
/// streaming gigabytes into the temp dir before we verify the digest.
const MAX_BINARY_BYTES: u64 = 200 * 1024 * 1024;
/// Long, because a virus scan can delay a new program's first start.
const START_TIMEOUT: Duration = Duration::from_secs(30);
const LOCK_TRIES: u32 = 30;
const LOCK_PAUSE: Duration = Duration::from_millis(100);

pub fn run(args: SelfUpdateArgs) -> Result<()> {
    let method = InstallMethod::detect();

    if args.check {
        report_update_status(method, args.force)?;
        return Ok(());
    }

    match method {
        InstallMethod::Homebrew => dispatch_pm("brew", &["upgrade", "hyprlayer"]),
        InstallMethod::Cargo => {
            let Some(info) = preflight_update_info(method, args.force)? else {
                return Ok(());
            };
            run_cargo(&info)
        }
        InstallMethod::Winget => dispatch_pm("winget", &["upgrade", "BrightBlock.Hyprlayer"]),
        InstallMethod::Scoop => {
            dispatch_pm(version_source::SCOOP, &["update", "hyprlayer"])?;
            eprintln!(
                "If Scoop skipped hyprlayer because it is running, close it and run:\n    \
                 scoop update hyprlayer"
            );
            Ok(())
        }
        InstallMethod::Aur => dispatch_aur(),
        InstallMethod::WindowsInstaller | InstallMethod::Unknown => {
            let Some(info) = preflight_update_info(method, args.force)? else {
                return Ok(());
            };
            direct_update(&info, false)?;
            println!("hyprlayer updated to {}.", info.latest);
            Ok(())
        }
    }
}

/// Startup auto-update path; callers fall back to notification on failure.
/// `quiet = true` suppresses progress chatter so background updates don't
/// inject text into stderr mid-command (e.g. `hyprlayer thoughts sync --json`).
pub fn run_silent(info: &UpdateInfo) -> Result<()> {
    direct_update(info, true)
}

fn report_update_status(method: InstallMethod, force: bool) -> Result<()> {
    if let Some(info) = latest_update_info(method, force)? {
        println!(
            "Update available: {} → {} ({})",
            info.current,
            info.latest,
            method.upgrade_hint(&info.latest)
        );
    }
    Ok(())
}

fn latest_update_info(method: InstallMethod, force: bool) -> Result<Option<UpdateInfo>> {
    let current = env!("CARGO_PKG_VERSION").to_string();
    let latest = version_source::latest_available_for(&method).map_err(|e| {
        // The server answered, so advice about the connection or proxy would mislead.
        if e.is_refused_certificate() {
            return anyhow!("Could not reach GitHub to look for a new version: {e}");
        }
        anyhow!(
            "Could not reach GitHub to look for a new version: {e}\n\n\
             Check your connection and try again. Behind a proxy, set HTTPS_PROXY."
        )
    })?;
    let latest = latest.ok_or_else(|| {
        anyhow!(
            "Unable to determine the latest installable version for this install method ({method:?}).\n\
             The release source may be unreachable, or the package manager may not yet have this package."
        )
    })?;

    if !force && !version::is_newer_version(&latest, &current) {
        println!("hyprlayer is up to date ({}).", current);
        return Ok(None);
    }

    Ok(Some(UpdateInfo {
        current,
        latest,
        install_method: method,
    }))
}

fn preflight_update_info(method: InstallMethod, force: bool) -> Result<Option<UpdateInfo>> {
    debug_assert!(requires_release_preflight(method));
    latest_update_info(method, force)
}

fn requires_release_preflight(method: InstallMethod) -> bool {
    matches!(
        method,
        InstallMethod::Cargo | InstallMethod::WindowsInstaller | InstallMethod::Unknown
    )
}

fn run_cargo(info: &UpdateInfo) -> Result<()> {
    let tag = format!("v{}", info.latest);
    let repo_url = format!("https://github.com/{}", agents::REPO);
    let cmd = [
        "install",
        "--git",
        repo_url.as_str(),
        "--tag",
        tag.as_str(),
        "--force",
    ];
    dispatch_pm("cargo", &cmd)
}

fn dispatch_pm(program: &str, args: &[&str]) -> Result<()> {
    let status = Command::new(program)
        .args(args)
        .status()
        .with_context(|| format!("failed to launch `{program}`; is it on PATH?"))?;

    if !status.success() {
        let rendered = std::iter::once(program)
            .chain(args.iter().copied())
            .collect::<Vec<_>>()
            .join(" ");
        bail!("`{rendered}` exited with status {status}");
    }
    Ok(())
}

/// Try `paru` then `yay`; `pacman -U` would require building locally and is
/// the wrong fit for a "self-update" UX.
fn dispatch_aur() -> Result<()> {
    for helper in ["paru", "yay"] {
        if which(helper).is_some() {
            return dispatch_pm(helper, &["-S", "hyprlayer-bin"]);
        }
    }
    bail!(
        "No AUR helper found (looked for `paru`, `yay`).\n\n\
         Install it with your AUR helper:\n    \
         <helper> -S hyprlayer-bin"
    );
}

fn which(program: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(program);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn direct_update(info: &UpdateInfo, quiet: bool) -> Result<()> {
    let target = target_triple().ok_or_else(|| {
        anyhow!(
            "No precompiled binary is published for this target.\n\
             Build from source: https://github.com/{}",
            agents::REPO
        )
    })?;
    let asset = asset_name(target);
    let tag = format!("v{}", info.latest);
    let bin_url = format!("{}/{tag}/{asset}", agents::github_release_download_base());

    let digests = match release::checksum_file_digests(&tag)? {
        Some(digests) => digests,
        None => release::api_digests(&tag)
            .map_err(|e| anyhow!("Unable to fetch release metadata from GitHub: {e}"))?,
    };
    let expected = digests.get(&asset).ok_or_else(|| {
        anyhow!(
            "GitHub release `{tag}` exposes no SHA256 digest for asset `{asset}`. \
             Refusing to swap an unverified binary."
        )
    })?;

    let tmp = tempfile::Builder::new()
        .prefix("hyprlayer-update-")
        .tempdir()
        .context("failed to create temp dir for download")?;
    let bin_path = tmp.path().join(&asset);

    if !quiet {
        eprintln!("Downloading {asset}…");
    }
    http::download_file_capped(
        &bin_url,
        &bin_path,
        Duration::from_secs(120),
        Some(MAX_BINARY_BYTES),
    )
    .with_context(|| format!("Download failed: {bin_url}"))?;

    integrity::verify_sha256(&bin_path, expected)
        .with_context(|| format!("Integrity check failed for `{asset}`"))?;

    remove_leftovers();
    let shown = std::env::current_exe()?;
    let exe = shown.canonicalize()?;
    let staged = Staged::beside(&exe, &bin_path).with_context(|| {
        format!(
            "Nothing changed: could not write the new version beside `{}`",
            shown.display()
        )
    })?;
    if !starts(&staged.0) {
        return Err(WontStart(info.latest.clone()).into());
    }
    swap(&staged.0, &exe, &shown)
}

/// The checksum matched, but this computer can't run the result.
#[derive(Debug)]
pub struct WontStart(String);

impl std::fmt::Display for WontStart {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "hyprlayer {} does not start on this computer, so the current version was kept.",
            self.0
        )
    }
}

impl std::error::Error for WontStart {}

/// The new binary beside the old one, removed on drop unless it was moved into place.
struct Staged(PathBuf);

impl Staged {
    fn beside(exe: &Path, new: &Path) -> Result<Self> {
        let name = format!(".hyprlayer-{}-new.exe", uuid::Uuid::new_v4().simple());
        let staged = Self(exe.with_file_name(name));
        std::fs::copy(new, &staged.0)?;
        // On disk before the swap, so a power cut can't leave an empty file in place.
        std::fs::File::options()
            .write(true)
            .open(&staged.0)?
            .sync_all()?;
        #[cfg(unix)]
        std::fs::set_permissions(&staged.0, exe.metadata()?.permissions())?;
        Ok(staged)
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        // Windows can hold a program's file for a moment after it exits.
        for _ in 0..LOCK_TRIES {
            match std::fs::remove_file(&self.0) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                    std::thread::sleep(LOCK_PAUSE)
                }
                _ => return,
            }
        }
    }
}

/// `--version` exits while arguments are parsed, before any startup work.
fn starts(staged: &Path) -> bool {
    let mut command = Command::new(staged);
    command
        .arg("--version")
        .env(version::JUST_UPDATED_ENV, "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let Ok(mut child) = without_error_dialogs(|| command.spawn()) else {
        return false;
    };
    match child.wait_timeout(START_TIMEOUT) {
        Ok(Some(status)) => status.success(),
        _ => {
            let _ = child.kill();
            let _ = child.wait();
            false
        }
    }
}

#[cfg(not(windows))]
fn without_error_dialogs<T>(spawn: impl FnOnce() -> T) -> T {
    spawn()
}

/// A missing DLL would otherwise open a dialog and wait for someone to close it.
#[cfg(windows)]
fn without_error_dialogs<T>(spawn: impl FnOnce() -> T) -> T {
    use windows_sys::Win32::System::Diagnostics::Debug::{
        GetErrorMode, SEM_FAILCRITICALERRORS, SetErrorMode,
    };
    // SAFETY: both only read or set this process's own flags, which the child inherits.
    let before = unsafe { GetErrorMode() };
    unsafe { SetErrorMode(before | SEM_FAILCRITICALERRORS) };
    let spawned = spawn();
    unsafe { SetErrorMode(before) };
    spawned
}

#[cfg(not(windows))]
fn swap(staged: &Path, exe: &Path, shown: &Path) -> Result<()> {
    std::fs::rename(staged, exe)
        .with_context(|| format!("Nothing changed: could not replace `{}`", shown.display()))
}

#[cfg(windows)]
fn swap(staged: &Path, exe: &Path, shown: &Path) -> Result<()> {
    const ERROR_SHARING_VIOLATION: i32 = 32;

    // Checked while the old binary is still in place, because waiting later would leave none.
    wait_until_movable(staged).with_context(|| {
        format!(
            "Nothing changed: the new version of `{}` is locked, perhaps by a virus scanner.\n\
             Try again in a few minutes",
            shown.display()
        )
    })?;
    let name = format!(".hyprlayer-{}-old.exe", uuid::Uuid::new_v4().simple());
    let backup = exe.with_file_name(name);

    if let Err(e) = std::fs::rename(exe, &backup) {
        if e.raw_os_error() == Some(ERROR_SHARING_VIOLATION) {
            bail!(
                "Nothing changed: `{}` is in use by another program.\n\
                 Close other hyprlayer programs and try again.",
                shown.display()
            );
        }
        return Err(e).with_context(|| {
            format!(
                "Nothing changed: could not move the old version of `{}` aside",
                shown.display()
            )
        });
    }

    if let Err(replace_err) = std::fs::rename(staged, exe) {
        return match restore(&backup, exe) {
            Ok(()) => Err(replace_err).with_context(|| {
                format!(
                    "Nothing changed: could not move the new version into `{}`, so the old one was put back.\n\
                     Close other hyprlayer programs and try again",
                    shown.display()
                )
            }),
            Err(restore_err) => Err(anyhow!(
                "The update failed ({replace_err}) and the old version could not be put back ({restore_err}).\n\n\
                 To restore it, rename\n    {}\nto\n    {}",
                backup.display(),
                shown.display()
            )),
        };
    }

    let _ = self_replace::self_delete_at(&backup);
    Ok(())
}

/// Opens the file the way a rename does, until nothing forbids it.
#[cfg(windows)]
fn wait_until_movable(path: &Path) -> std::io::Result<()> {
    use std::os::windows::fs::OpenOptionsExt;
    const DELETE: u32 = 0x0001_0000;
    let open = || std::fs::File::options().access_mode(DELETE).open(path);
    for _ in 0..LOCK_TRIES {
        if open().is_ok() {
            return Ok(());
        }
        std::thread::sleep(LOCK_PAUSE);
    }
    open().map(|_| ())
}

/// Retries because a virus scanner can briefly hold a file that just moved.
#[cfg(windows)]
fn restore(backup: &Path, exe: &Path) -> std::io::Result<()> {
    for _ in 0..LOCK_TRIES {
        if std::fs::rename(backup, exe).is_ok() {
            return Ok(());
        }
        std::thread::sleep(LOCK_PAUSE);
    }
    std::fs::copy(backup, exe).map(|_| ())
}

/// Windows keeps an old binary while a program runs it, and self_replace never tries again.
fn remove_leftovers() {
    let exe = std::env::current_exe().and_then(|exe| exe.canonicalize());
    let beside = exe.ok().and_then(|exe| exe.parent().map(Path::to_path_buf));
    for dir in [Some(std::env::temp_dir()), beside.clone()]
        .into_iter()
        .flatten()
    {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            let ours = is_self_replace_leftover(name)
                || (Some(&dir) == beside.as_ref() && is_swap_leftover(name, &entry));
            if ours {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
}

fn is_self_replace_leftover(name: &str) -> bool {
    let id = name.strip_prefix(".hyprlayer.").and_then(|rest| {
        rest.strip_suffix(".__relocated__.exe")
            .or_else(|| rest.strip_suffix(".__selfdelete__.exe"))
    });
    id.is_some_and(|id| id.len() == 32 && id.bytes().all(|b| b.is_ascii_lowercase()))
}

fn is_swap_leftover(name: &str, entry: &std::fs::DirEntry) -> bool {
    let Some((id, kind)) = name
        .strip_prefix(".hyprlayer-")
        .and_then(|rest| rest.split_once('-'))
    else {
        return false;
    };
    // Another update may be about to move a fresh one into place.
    let stale = || {
        let age = entry.metadata().and_then(|m| m.modified()).ok();
        age.and_then(|at| at.elapsed().ok())
            .is_some_and(|age| age > Duration::from_secs(60 * 60))
    };
    id.len() == 32
        && id.bytes().all(|b| b.is_ascii_hexdigit())
        && (kind == "old.exe" || (kind == "new.exe" && stale()))
}

fn target_triple() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => Some("x86_64-unknown-linux-gnu"),
        ("linux", "aarch64") => Some("aarch64-unknown-linux-gnu"),
        ("macos", "aarch64") => Some("aarch64-apple-darwin"),
        ("windows", "x86_64") => Some("x86_64-pc-windows-msvc"),
        _ => None,
    }
}

fn asset_name(target: &str) -> String {
    if target.contains("windows") {
        format!("hyprlayer-{target}.exe")
    } else {
        format!("hyprlayer-{target}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asset_name_matches_release_yml_matrix() {
        assert_eq!(
            asset_name("x86_64-unknown-linux-gnu"),
            "hyprlayer-x86_64-unknown-linux-gnu"
        );
        assert_eq!(
            asset_name("aarch64-unknown-linux-gnu"),
            "hyprlayer-aarch64-unknown-linux-gnu"
        );
        assert_eq!(
            asset_name("aarch64-apple-darwin"),
            "hyprlayer-aarch64-apple-darwin"
        );
        assert_eq!(
            asset_name("x86_64-pc-windows-msvc"),
            "hyprlayer-x86_64-pc-windows-msvc.exe"
        );
    }

    #[test]
    fn target_triple_matches_host_target() {
        let got = target_triple();
        if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
            assert!(got.is_none(), "Intel macOS is unsupported");
        } else if cfg!(target_os = "linux")
            || cfg!(target_os = "macos")
            || cfg!(target_os = "windows")
        {
            assert!(got.is_some(), "must publish for this host's target");
        }
    }

    #[test]
    fn which_finds_a_known_binary() {
        #[cfg(unix)]
        {
            assert!(which("sh").is_some());
        }
        assert!(which("nonexistent-binary-that-no-one-installs-zzzz").is_none());
    }

    #[test]
    fn only_direct_release_methods_preflight_version_metadata() {
        assert!(requires_release_preflight(InstallMethod::Cargo));
        assert!(requires_release_preflight(InstallMethod::WindowsInstaller));
        assert!(requires_release_preflight(InstallMethod::Unknown));

        assert!(!requires_release_preflight(InstallMethod::Homebrew));
        assert!(!requires_release_preflight(InstallMethod::Winget));
        assert!(!requires_release_preflight(InstallMethod::Scoop));
        assert!(!requires_release_preflight(InstallMethod::Aur));
    }
}
