//! Watches local Roundhouse (`rh.sock`) for compact lamp updates (`kind: "lamp"`)
//! so Switchyard can surface machine health in its snapshot, peer links and
//! summary HTTP endpoint, and fire `hooks.on_health` on `act` transitions.

use super::*;
use serde_json::Value;
use std::sync::{Arc, Condvar, Mutex};

/// Resolves the local Roundhouse socket path from `[roundhouse].socket` or the
/// standard runtime directory env vars.
pub fn socket_path(cfg: &Config) -> Option<PathBuf> {
    if let Some(s) = cfg.roundhouse.socket.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        return Some(paths::expand(s));
    }
    #[cfg(unix)]
    {
        if let Some(dir) = std::env::var_os("ROUNDHOUSE_RUNTIME_DIR").filter(|d| !d.is_empty()) {
            return Some(PathBuf::from(dir).join("rh.sock"));
        }
        // Isolated test/demo daemons never connect to the real desktop socket.
        if std::env::var_os("SWITCHYARD_RUNTIME_DIR").is_none_or(|d| d.is_empty()) {
            if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR").filter(|d| !d.is_empty()) {
                return Some(PathBuf::from(dir).join("roundhouse").join("rh.sock"));
            }
        }
    }
    None
}

/// Zero-allocation comparison of two JSON values ignoring top-level `"now"`
/// and `"host.uptime"`.
pub(super) fn value_eq_ignore_clock(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Object(oa), Value::Object(ob)) => {
            for (k, va) in oa {
                if k == "now" {
                    continue;
                }
                let Some(vb) = ob.get(k) else { return false };
                if k == "host" {
                    if !obj_eq_ignore_key(va, vb, "uptime") {
                        return false;
                    }
                } else if va != vb {
                    return false;
                }
            }
            for k in ob.keys() {
                if k != "now" && !oa.contains_key(k) {
                    return false;
                }
            }
            true
        }
        _ => a == b,
    }
}

fn obj_eq_ignore_key(a: &Value, b: &Value, skip: &str) -> bool {
    match (a, b) {
        (Value::Object(oa), Value::Object(ob)) => {
            for (k, va) in oa {
                if k == skip {
                    continue;
                }
                let Some(vb) = ob.get(k) else { return false };
                if va != vb {
                    return false;
                }
            }
            for k in ob.keys() {
                if k != skip && !oa.contains_key(k) {
                    return false;
                }
            }
            true
        }
        _ => a == b,
    }
}

/// Removes top-level `"now"` and `"host.uptime"` so clock and uptime ticks do
/// not look like state changes.
#[cfg(test)]
pub(super) fn strip_now(v: &Value) -> Value {
    let mut out = v.clone();
    if let Some(obj) = out.as_object_mut() {
        obj.remove("now");
        if let Some(host) = obj.get_mut("host").and_then(Value::as_object_mut) {
            host.remove("uptime");
        }
    }
    out
}

#[cfg(any(unix, test))]
fn health_level(v: Option<&Value>) -> &str {
    v.and_then(|v| v.pointer("/lamp/level")).and_then(Value::as_str).unwrap_or("")
}

#[cfg(any(unix, test))]
fn act_reason_keys(v: Option<&Value>) -> Vec<String> {
    let mut keys: Vec<String> = v
        .and_then(|v| v.pointer("/lamp/reasons"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|r| r.get("level").and_then(Value::as_str) == Some("act"))
        .map(|r| {
            let k = r.get("key").and_then(Value::as_str).unwrap_or("");
            if k.is_empty() {
                r.get("text").and_then(Value::as_str).unwrap_or("").to_string()
            } else {
                k.to_string()
            }
        })
        .collect();
    keys.sort();
    keys.dedup();
    keys
}

#[cfg(any(unix, test))]
fn act_reason_texts(v: Option<&Value>) -> Vec<String> {
    v.and_then(|v| v.pointer("/lamp/reasons"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|r| r.get("level").and_then(Value::as_str) == Some("act"))
        .filter_map(|r| r.get("text").and_then(Value::as_str).map(String::from))
        .collect()
}

/// Returns `(level, prev, act_keys, act_texts)` when health enters `act`,
/// changes which `act` reasons are lit, or recovers from `act`.
/// Losing the socket (`next == None`) never fires a false recovery.
#[cfg(any(unix, test))]
pub(super) fn health_transition(prev: Option<&Value>, next: Option<&Value>) -> Option<(String, String, Vec<String>, Vec<String>)> {
    let next_val = next?;
    let prev_level = health_level(prev);
    let next_level = health_level(Some(next_val));
    if next_level == "act" {
        let prev_keys = act_reason_keys(prev);
        let next_keys = act_reason_keys(Some(next_val));
        if prev_level != "act" || prev_keys != next_keys {
            return Some(("act".into(), prev_level.into(), next_keys, act_reason_texts(Some(next_val))));
        }
    } else if prev_level == "act" {
        return Some((next_level.into(), "act".into(), vec![], vec![]));
    }
    None
}

/// Shared handle to update the watched Roundhouse socket path on reload.
#[derive(Clone, Default)]
pub(super) struct RhWatch(Arc<(Mutex<(Option<PathBuf>, u64)>, Condvar)>);

impl RhWatch {
    pub(super) fn start(&self, tx: Sender<Msg>) {
        #[cfg(unix)]
        {
            let shared = self.0.clone();
            std::thread::spawn(move || watch_loop(shared, tx));
        }
        #[cfg(not(unix))]
        let _ = tx;
    }

    pub(super) fn set_path(&self, path: Option<PathBuf>) {
        if let Ok(mut g) = self.0 .0.lock() {
            if g.0 != path {
                g.0 = path;
                g.1 = g.1.wrapping_add(1);
                self.0 .1.notify_all();
            }
        }
    }
}

#[cfg(unix)]
fn watch_loop(shared: Arc<(Mutex<(Option<PathBuf>, u64)>, Condvar)>, tx: Sender<Msg>) {
    use std::os::unix::net::UnixStream;
    let (lock, cv) = &*shared;
    let mut had_health = false;
    loop {
        let (path, gen) = {
            let mut g = lock.lock().unwrap();
            loop {
                if let Some(p) = g.0.clone() {
                    break (p, g.1);
                }
                if had_health {
                    had_health = false;
                    let _ = tx.send(Msg::Health(None));
                    let _ = tx.send(Msg::Wake);
                }
                g = cv.wait(g).unwrap();
            }
        };
        let connected = UnixStream::connect(&path).and_then(|mut s| {
            s.set_write_timeout(Some(Duration::from_secs(5)))?;
            s.set_read_timeout(Some(Duration::from_secs(5)))?;
            s.write_all(br#"{"cmd":"subscribe","kind":"lamp"}"#)?;
            s.write_all(b"\n")?;
            s.flush()?;
            Ok(s)
        });
        let stream = match connected {
            Ok(s) => s,
            Err(_) => {
                if had_health {
                    had_health = false;
                    let _ = tx.send(Msg::Health(None));
                    let _ = tx.send(Msg::Wake);
                }
                let g = lock.lock().unwrap();
                let _ = cv.wait_timeout_while(g, Duration::from_secs(15), |s| s.1 == gen);
                continue;
            }
        };
        let mut reader = BufReader::new(stream);
        let mut buf = String::new();
        loop {
            if lock.lock().is_ok_and(|g| g.1 != gen) {
                break;
            }
            buf.clear();
            match reader.read_line(&mut buf) {
                Ok(0) => {
                    if had_health {
                        had_health = false;
                        let _ = tx.send(Msg::Health(None));
                        let _ = tx.send(Msg::Wake);
                    }
                    let g = lock.lock().unwrap();
                    let _ = cv.wait_timeout_while(g, Duration::from_secs(5), |s| s.1 == gen);
                    break;
                }
                Ok(_) => {
                    if let Ok(mut v) = serde_json::from_str::<Value>(&buf) {
                        if v.get("event").and_then(Value::as_str) == Some("lamp") {
                            if let Some(view) = v.as_object_mut().and_then(|o| o.remove("view")) {
                                had_health = true;
                                let _ = tx.send(Msg::Health(Some(view)));
                                let _ = tx.send(Msg::Wake);
                            }
                        }
                    }
                }
                Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {
                    continue;
                }
                Err(_) => {
                    if had_health {
                        had_health = false;
                        let _ = tx.send(Msg::Health(None));
                        let _ = tx.send(Msg::Wake);
                    }
                    let g = lock.lock().unwrap();
                    let _ = cv.wait_timeout_while(g, Duration::from_secs(5), |s| s.1 == gen);
                    break;
                }
            }
        }
    }
}

impl Daemon {
    pub(super) fn reload_roundhouse(&mut self) {
        self.rh_watch.set_path(socket_path(&self.cfg));
    }

    #[cfg(unix)]
    pub(super) fn health_event(&mut self, next: Option<Value>) {
        let same = match (&self.health, &next) {
            (Some(a), Some(b)) => value_eq_ignore_clock(a, b),
            (None, None) => true,
            _ => false,
        };
        if same {
            self.health = next;
            return;
        }
        let transition = health_transition(self.health.as_ref(), next.as_ref());
        self.health = next;
        self.dirty = true;
        if let Some((level, prev, keys, reasons)) = transition {
            self.health_hook(&level, &prev, &keys, &reasons);
        }
    }

    #[cfg(unix)]
    fn health_hook(&self, level: &str, prev: &str, keys: &[String], reasons: &[String]) {
        let Some(cmd) = self.cfg.hooks.on_health.clone().filter(|c| !c.trim().is_empty()) else { return };
        let mut env = self.base_env.clone();
        for (k, v) in [
            ("YARD_HEALTH_LEVEL", level.to_string()),
            ("YARD_HEALTH_PREV", prev.to_string()),
            ("YARD_HEALTH_REASONS", reasons.join("; ")),
            ("YARD_HEALTH_KEYS", keys.join(",")),
            ("YARD_MACHINE", self.machine.clone()),
        ] {
            env.insert(k.to_string(), v);
        }
        let hook = Hook {
            name: "on_health",
            shell: self.shell.clone(),
            cmd,
            env,
            dir: paths::home(),
            log: paths::state_dir().join("hooks.log"),
            head: format!("===== {} · health {prev} -> {level} =====\n", local_time(now())),
            limit: Duration::from_secs(60),
        };
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let problem = run_hook_command(&hook);
            let _ = tx.send(Msg::Hook("on_health", problem));
            let _ = tx.send(Msg::Wake);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn strip_now_ignores_clock_and_uptime_ticks() {
        let a = json!({"now": 1.0, "host": {"uptime": 100, "load": 0.5}, "lamp": {"level": "calm"}});
        let b = json!({"now": 2.0, "host": {"uptime": 105, "load": 0.5}, "lamp": {"level": "calm"}});
        let c = json!({"now": 2.0, "host": {"uptime": 105, "load": 1.5}, "lamp": {"level": "calm"}});
        assert_eq!(strip_now(&a), strip_now(&b));
        assert_ne!(strip_now(&a), strip_now(&c));
    }

    #[test]
    fn health_transitions_fire_only_on_act_and_recovery() {
        let calm = json!({"lamp": {"level": "calm", "reasons": []}});
        let warn = json!({"lamp": {"level": "heads-up", "reasons": [{"level": "heads-up", "key": "cpu.temp", "text": "warm"}]}});
        let act_disk = json!({"lamp": {"level": "act", "reasons": [{"level": "act", "key": "fs:/", "text": "/ full"}]}});
        let act_both = json!({"lamp": {"level": "act", "reasons": [
            {"level": "act", "key": "fs:/", "text": "/ full"},
            {"level": "act", "key": "array:Iceberg", "text": "degraded"}
        ]}});

        assert_eq!(health_transition(None, Some(&calm)), None);
        assert_eq!(health_transition(Some(&calm), Some(&warn)), None);
        assert_eq!(
            health_transition(Some(&warn), Some(&act_disk)),
            Some(("act".into(), "heads-up".into(), vec!["fs:/".into()], vec!["/ full".into()]))
        );
        assert_eq!(health_transition(Some(&act_disk), Some(&act_disk)), None);
        assert_eq!(
            health_transition(Some(&act_disk), Some(&act_both)),
            Some(("act".into(), "act".into(), vec!["array:Iceberg".into(), "fs:/".into()], vec!["/ full".into(), "degraded".into()],))
        );
        // Socket drop never sends a false recovery.
        assert_eq!(health_transition(Some(&act_disk), None), None);
        assert_eq!(health_transition(Some(&act_disk), Some(&calm)), Some(("calm".into(), "act".into(), vec![], vec![])));
    }
}
