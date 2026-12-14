//! XDG base directory paths (stage-2-make-the-application-exist.md S2-W4 §6.1, S2-g). Computed with `std::env`
//! directly rather than the `directories`/`dirs` crate: the application is
//! Linux-only (`REQUIREMENTS.md`), so this is three environment variables
//! with documented fallbacks — a few dozen lines, against a crate whose
//! value is cross-platform behavior this project does not need.

use std::env;
use std::io::Read;
use std::path::{Path, PathBuf};

const APP_DIR_NAME: &str = "radar-workstation";

/// `$XDG_CONFIG_HOME/radar-workstation`, falling back to
/// `$HOME/.config/radar-workstation`. `None` if neither can be resolved —
/// `HOME` unset is a real condition on service accounts, and callers must
/// degrade to running with defaults and persisting nothing, never panic.
pub fn config_dir() -> Option<PathBuf> {
    xdg_dir("XDG_CONFIG_HOME", ".config")
}

/// `$XDG_CACHE_HOME/radar-workstation`, falling back to
/// `$HOME/.cache/radar-workstation`. Reserved, no caller: the tile cache
/// (FR-MU-5) it was for is deferred with tiles (ADR-0027).
pub fn cache_dir() -> Option<PathBuf> {
    xdg_dir("XDG_CACHE_HOME", ".cache")
}

/// `$XDG_DATA_HOME/radar-workstation`, falling back to
/// `$HOME/.local/share/radar-workstation`. User colour tables
/// (FR-CT-3) and the operator's station table (ADR-0035 §4) live here.
pub fn data_dir() -> Option<PathBuf> {
    xdg_dir("XDG_DATA_HOME", ".local/share")
}

/// An optional operator file read as UTF-8 text, bounded at `max_bytes`:
/// the one "user override" read that palettes (FR-CT-3) and the station
/// table (ADR-0035 §4) share.
///
/// - missing: `Ok(None)` — the common case, not an error, not reported;
/// - readable: `Ok(Some((text, truncated)))`. Past `max_bytes` the text is
///   cut at the last complete line inside the bound and `truncated` is
///   `true` — the caller keeps the partial result and says so;
/// - anything else (permissions, a directory, invalid UTF-8): `Err`, which
///   the caller reports once and then falls back to its built-in default.
pub fn read_optional_text(path: &Path, max_bytes: u64) -> std::io::Result<Option<(String, bool)>> {
    let file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let mut bytes = Vec::new();
    file.take(max_bytes.saturating_add(1)).read_to_end(&mut bytes)?;
    let truncated = bytes.len() as u64 > max_bytes;
    if truncated {
        let keep = bytes[..max_bytes as usize].iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
        bytes.truncate(keep);
    }
    let text = String::from_utf8(bytes).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    Ok(Some((text, truncated)))
}

/// Resolves one XDG base directory: `$<xdg_var>/radar-workstation` if
/// `xdg_var` is set to a non-empty **absolute** path (the XDG Base
/// Directory spec requires an absolute path — a relative value is invalid
/// and must be ignored, not joined blindly onto an unknown base), else
/// `$HOME/<home_fallback>/radar-workstation`, else `None`.
fn xdg_dir(xdg_var: &str, home_fallback: &str) -> Option<PathBuf> {
    if let Some(value) = env::var_os(xdg_var) {
        let path = PathBuf::from(value);
        if !path.as_os_str().is_empty() && path.is_absolute() {
            return Some(path.join(APP_DIR_NAME));
        }
        // Set but empty or relative: invalid per spec. Fall through to the
        // $HOME-based default rather than treating it as usable.
    }
    let home = PathBuf::from(env::var_os("HOME")?);
    if !home.is_absolute() {
        return None;
    }
    Some(home.join(home_fallback).join(APP_DIR_NAME))
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    fn temp_file(name: &str, contents: &[u8]) -> PathBuf {
        let dir = env::temp_dir().join(format!("radar-workstation-paths-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name);
        std::fs::write(&path, contents).unwrap();
        path
    }

    #[test]
    fn read_optional_text_distinguishes_missing_readable_and_unreadable() {
        let missing = env::temp_dir().join("radar-workstation-definitely-missing-file");
        assert!(matches!(read_optional_text(&missing, 1024), Ok(None)));

        let ok = temp_file("ok.txt", b"a\nb\n");
        assert_eq!(read_optional_text(&ok, 1024).unwrap(), Some(("a\nb\n".to_string(), false)));

        let bad = temp_file("bad.txt", &[0xFF, 0xFE, b'\n']);
        assert!(read_optional_text(&bad, 1024).is_err(), "invalid UTF-8 is unreadable, not a panic");
        assert!(read_optional_text(&env::temp_dir(), 1024).is_err(), "a directory is unreadable");
    }

    #[test]
    fn read_optional_text_keeps_whole_lines_inside_the_bound() {
        let path = temp_file("big.txt", b"line one\nline two\nline three\n");
        assert_eq!(read_optional_text(&path, 12).unwrap(), Some(("line one\n".to_string(), true)));
        assert_eq!(read_optional_text(&path, 3).unwrap(), Some((String::new(), true)));
    }

    /// Every test in this module mutates process-wide environment
    /// variables (`std::env::set_var`), which is inherently a shared,
    /// racy resource across parallel test threads. Serializing through
    /// one lock — rather than relying on `cargo test`'s default thread
    /// count — is what makes these tests deterministic.
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    struct EnvGuard {
        vars: Vec<(&'static str, Option<std::ffi::OsString>)>,
    }

    impl EnvGuard {
        fn capture(names: &[&'static str]) -> Self {
            Self { vars: names.iter().map(|&n| (n, env::var_os(n))).collect() }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            for (name, value) in &self.vars {
                match value {
                    Some(v) => env::set_var(name, v),
                    None => env::remove_var(name),
                }
            }
        }
    }

    const VARS: &[&str] = &["XDG_CONFIG_HOME", "XDG_CACHE_HOME", "XDG_DATA_HOME", "HOME"];

    #[test]
    fn xdg_var_set_to_absolute_path_is_used() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = EnvGuard::capture(VARS);

        env::set_var("XDG_CONFIG_HOME", "/tmp/xdg-config-test");
        assert_eq!(config_dir(), Some(PathBuf::from("/tmp/xdg-config-test/radar-workstation")));
    }

    #[test]
    fn falls_back_to_home_when_xdg_var_unset() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = EnvGuard::capture(VARS);

        env::remove_var("XDG_CONFIG_HOME");
        env::set_var("HOME", "/home/testuser");
        assert_eq!(config_dir(), Some(PathBuf::from("/home/testuser/.config/radar-workstation")));

        env::remove_var("XDG_CACHE_HOME");
        assert_eq!(cache_dir(), Some(PathBuf::from("/home/testuser/.cache/radar-workstation")));

        env::remove_var("XDG_DATA_HOME");
        assert_eq!(data_dir(), Some(PathBuf::from("/home/testuser/.local/share/radar-workstation")));
    }

    #[test]
    fn relative_xdg_var_is_ignored_in_favor_of_home_fallback() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = EnvGuard::capture(VARS);

        env::set_var("XDG_CONFIG_HOME", "relative/path");
        env::set_var("HOME", "/home/testuser");
        assert_eq!(
            config_dir(),
            Some(PathBuf::from("/home/testuser/.config/radar-workstation")),
            "a relative XDG_CONFIG_HOME is invalid per spec and must not be joined blindly"
        );
    }

    #[test]
    fn empty_xdg_var_is_ignored_in_favor_of_home_fallback() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = EnvGuard::capture(VARS);

        env::set_var("XDG_CONFIG_HOME", "");
        env::set_var("HOME", "/home/testuser");
        assert_eq!(config_dir(), Some(PathBuf::from("/home/testuser/.config/radar-workstation")));
    }

    #[test]
    fn no_home_and_no_xdg_var_degrades_to_none_not_a_panic() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = EnvGuard::capture(VARS);

        env::remove_var("XDG_CONFIG_HOME");
        env::remove_var("XDG_CACHE_HOME");
        env::remove_var("XDG_DATA_HOME");
        env::remove_var("HOME");

        assert_eq!(config_dir(), None);
        assert_eq!(cache_dir(), None);
        assert_eq!(data_dir(), None);
    }

    #[test]
    fn relative_home_with_no_xdg_var_degrades_to_none() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = EnvGuard::capture(VARS);

        env::remove_var("XDG_CONFIG_HOME");
        env::set_var("HOME", "relative/home");
        assert_eq!(config_dir(), None);
    }
}
