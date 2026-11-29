//! Home and config dirs. On Windows `dirs` asks the shell for the profile and
//! ignores `USERPROFILE`/`APPDATA`, so a sandboxed profile would leak.

use std::path::PathBuf;

#[cfg(windows)]
pub fn home_dir() -> Option<PathBuf> {
    std::env::home_dir()
}

#[cfg(not(windows))]
#[allow(clippy::disallowed_methods)]
pub fn home_dir() -> Option<PathBuf> {
    dirs::home_dir()
}

#[allow(clippy::disallowed_methods)]
pub fn config_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    if let Some(appdata) = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
    {
        return Some(appdata);
    }
    dirs::config_dir()
}
