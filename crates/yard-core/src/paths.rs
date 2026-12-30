//! Where Switchyard keeps things. Every location can be moved with an
//! environment variable, which the tests and the demo use to stay isolated.

use std::path::{Path, PathBuf};

pub fn home() -> PathBuf {
    let var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var_os(var).or_else(|| std::env::var_os("HOME")).map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/"))
}

/// Replaces `$VAR` and `${VAR}` with environment values (unset becomes empty).
pub fn expand_vars(s: &str) -> String {
    if !s.contains('$') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'$' && i + 1 < b.len() {
            let (name, next) = if b[i + 1] == b'{' {
                match b[i + 2..].iter().position(|&c| c == b'}') {
                    Some(end) => (&s[i + 2..i + 2 + end], i + 3 + end),
                    None => ("", i),
                }
            } else {
                let starts = b[i + 1].is_ascii_alphabetic() || b[i + 1] == b'_';
                let len = if starts { b[i + 1..].iter().take_while(|c| c.is_ascii_alphanumeric() || **c == b'_').count() } else { 0 };
                (&s[i + 1..i + 1 + len], i + 1 + len)
            };
            if !name.is_empty() {
                // $HOME means the home directory everywhere, Windows included.
                if name == "HOME" {
                    out.push_str(&home().to_string_lossy());
                } else if let Ok(val) = std::env::var(name) {
                    out.push_str(&val);
                }
                i = next;
                continue;
            }
        }
        let next = b[i..].iter().position(|&c| c == b'$').map_or(b.len() - i, |p| if p == 0 { 1 } else { p });
        out.push_str(&s[i..i + next]);
        i += next;
    }
    out
}

/// Expands a leading `~` and environment variables.
pub fn expand(s: &str) -> PathBuf {
    let s = s.trim();
    let replaced = if s.contains('$') { std::borrow::Cow::Owned(expand_vars(s)) } else { std::borrow::Cow::Borrowed(s) };
    let r = replaced.as_ref();
    if r == "~" {
        home()
    } else if let Some(rest) = r.strip_prefix("~/").or_else(|| r.strip_prefix("~\\")) {
        home().join(rest)
    } else {
        PathBuf::from(r)
    }
}

/// Like [`expand`], but relative paths resolve against `base`.
pub fn expand_in(s: &str, base: &Path) -> PathBuf {
    let p = expand(s);
    if p.is_absolute() {
        p
    } else {
        base.join(p)
    }
}

/// Shows a path with `~` in place of the home directory.
pub fn tilde(p: &Path) -> String {
    let h = home();
    match p.strip_prefix(&h) {
        Ok(rest) if rest.as_os_str().is_empty() => "~".into(),
        Ok(rest) => format!("~{}{}", std::path::MAIN_SEPARATOR, rest.display()),
        Err(_) => p.display().to_string(),
    }
}

fn env_dir(var: &str) -> Option<PathBuf> {
    std::env::var_os(var).filter(|v| !v.is_empty()).map(PathBuf::from)
}

pub fn config_dir() -> PathBuf {
    if let Some(d) = env_dir("SWITCHYARD_CONFIG_DIR") {
        return d;
    }
    if cfg!(windows) {
        return env_dir("APPDATA").unwrap_or_else(|| home().join("AppData/Roaming")).join("switchyard");
    }
    // XDG layout on macOS too: it is where developers keep dot-files.
    env_dir("XDG_CONFIG_HOME").unwrap_or_else(|| home().join(".config")).join("switchyard")
}

pub fn state_dir() -> PathBuf {
    if let Some(d) = env_dir("SWITCHYARD_STATE_DIR") {
        return d;
    }
    if cfg!(windows) {
        return local_app_data().join("switchyard").join("state");
    }
    env_dir("XDG_STATE_HOME").unwrap_or_else(|| home().join(".local/state")).join("switchyard")
}

#[cfg(windows)]
fn local_app_data() -> PathBuf {
    env_dir("LOCALAPPDATA").unwrap_or_else(|| home().join("AppData/Local"))
}

#[cfg(not(windows))]
#[allow(dead_code)]
fn local_app_data() -> PathBuf {
    home()
}

/// Whether this is an isolated setup (a demo, a test): one that leaves the
/// installed services and units alone.
pub fn isolated() -> bool {
    env_dir("SWITCHYARD_RUNTIME_DIR").is_some()
}

/// Per-user directory for the socket and run files.
pub fn runtime_dir() -> PathBuf {
    if let Some(d) = env_dir("SWITCHYARD_RUNTIME_DIR") {
        return d;
    }
    #[cfg(windows)]
    {
        local_app_data().join("switchyard").join("run")
    }
    #[cfg(unix)]
    {
        if let Some(d) = env_dir("XDG_RUNTIME_DIR") {
            return d.join("switchyard");
        }
        // macOS: $TMPDIR is already per-user.
        let base = env_dir("TMPDIR").unwrap_or_else(|| PathBuf::from("/tmp"));
        base.join(format!("switchyard-{}", unsafe { libc::getuid() }))
    }
}

pub fn socket_path() -> PathBuf {
    runtime_dir().join("yard.sock")
}

pub fn runs_dir() -> PathBuf {
    runtime_dir().join("runs")
}

pub fn config_file() -> PathBuf {
    config_dir().join("config.toml")
}

pub fn overlay_dir() -> PathBuf {
    config_dir().join("tasks.d")
}

pub fn style_file() -> PathBuf {
    config_dir().join("style.css")
}

pub fn state_file() -> PathBuf {
    state_dir().join("state.json")
}

pub fn default_log_dir() -> PathBuf {
    state_dir().join("logs")
}

pub fn agent_storage_report() -> PathBuf {
    state_dir().join("agent-storage.json")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expands_home() {
        let h = home();
        assert_eq!(expand("~"), h);
        assert_eq!(expand("~/x/y"), h.join("x/y"));
        assert_eq!(expand("$HOME/a"), h.join("a"));
        assert_eq!(expand("/abs"), PathBuf::from("/abs"));
        #[cfg(unix)]
        assert_eq!(expand_in("rel", Path::new("/base")), PathBuf::from("/base/rel"));
        assert_eq!(tilde(&h.join("code")), format!("~{}code", std::path::MAIN_SEPARATOR));
        std::env::set_var("YARD_TEST_VAR", "/v");
        assert_eq!(expand("${YARD_TEST_VAR}/a"), PathBuf::from("/v/a"));
        assert_eq!(expand("$YARD_TEST_VAR/b"), PathBuf::from("/v/b"));
        assert_eq!(expand_vars("cost $5"), "cost $5");
    }

    #[test]
    fn expand_vars_handles_suffixes_utf8_and_dollars() {
        let h = home().to_string_lossy().to_string();
        assert_eq!(expand_vars("$HOME/x"), format!("{h}/x"));
        assert_eq!(expand_vars("prefix/$HOME/suffix"), format!("prefix/{h}/suffix"));
        assert_eq!(expand_vars("${HOME}/x"), format!("{h}/x"));
        assert_eq!(expand_vars("$$"), "$$");
        assert_eq!(expand_vars("end$"), "end$");
        assert_eq!(expand_vars("é/$HOME/ñ"), format!("é/{h}/ñ"));
    }
}
