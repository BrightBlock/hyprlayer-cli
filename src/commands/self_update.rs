//! `hyprlayer self-update` dispatch and direct binary replacement.

use anyhow::{Context, Result, anyhow, bail};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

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
                "If Scoop skipped hyprlayer because it is running, \
                 close it and run `scoop update hyprlayer`."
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
        anyhow!(
            "Could not reach GitHub to look for a new version ({e}). \
             Check your connection and try again. Behind a proxy, set HTTPS_PROXY."
        )
    })?;
    let latest = latest.ok_or_else(|| {
        anyhow!(
            "Unable to determine the latest installable version for this install method ({method:?}). \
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
        "No AUR helper found (looked for `paru`, `yay`). \
         Install via your AUR helper: `<helper> -S hyprlayer-bin`."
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
            "No precompiled binary is published for this target. \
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
    replace_current_exe(&bin_path)
}

#[cfg(not(windows))]
fn replace_current_exe(bin_path: &Path) -> Result<()> {
    self_replace::self_replace(bin_path)
        .context("Nothing changed: could not replace the hyprlayer binary")
}

#[cfg(windows)]
fn replace_current_exe(bin_path: &Path) -> Result<()> {
    const ERROR_SHARING_VIOLATION: i32 = 32;

    let shown = std::env::current_exe()?;
    let exe = shown.canonicalize()?;
    let dir = exe
        .parent()
        .ok_or_else(|| anyhow!("current executable has no parent directory"))?;
    let backup = dir.join(format!(
        ".hyprlayer-{}-old.exe",
        uuid::Uuid::new_v4().simple()
    ));
    let staged = dir.join(format!(
        ".hyprlayer-{}-new.exe",
        uuid::Uuid::new_v4().simple()
    ));

    // On disk first, so only two renames stand between the old binary and the new.
    let copied = std::fs::copy(bin_path, &staged).and_then(|_| {
        let file = std::fs::File::options().write(true).open(&staged)?;
        file.sync_all()
    });
    if let Err(e) = copied {
        let _ = std::fs::remove_file(&staged);
        return Err(e).with_context(|| {
            format!(
                "Nothing changed: could not write the new version beside `{}`",
                shown.display()
            )
        });
    }

    if let Err(e) = std::fs::rename(&exe, &backup) {
        let _ = std::fs::remove_file(&staged);
        if e.raw_os_error() == Some(ERROR_SHARING_VIOLATION) {
            bail!(
                "Nothing changed: `{}` is in use by another program. \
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

    if let Err(replace_err) = std::fs::rename(&staged, &exe) {
        let restored = restore(&backup, &exe);
        let _ = std::fs::remove_file(&staged);
        return match restored {
            Ok(()) => Err(replace_err).with_context(|| {
                format!(
                    "Nothing changed: could not move the new version into `{}`, so the old one was put back. \
                     Close other hyprlayer programs and try again",
                    shown.display()
                )
            }),
            Err(restore_err) => Err(anyhow!(
                "The update failed ({replace_err}) and the old version could not be put back ({restore_err}). \
                 To restore it, rename `{}` to `{}`.",
                backup.display(),
                shown.display()
            )),
        };
    }

    let _ = self_replace::self_delete_at(&backup);
    Ok(())
}

/// Retries because a virus scanner can briefly hold a file that just moved.
#[cfg(windows)]
fn restore(backup: &Path, exe: &Path) -> std::io::Result<()> {
    for _ in 0..20 {
        if std::fs::rename(backup, exe).is_ok() {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(100));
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
