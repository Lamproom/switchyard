//! Probes: checks that something is up (a web page, a port, a host, a
//! command), run on their own clock. They record only changes, so a check
//! every minute costs History nothing while all is well. See "Probes" in
//! docs/design.md.

use crate::manifest::{parse_span, valid_id};
use crate::{paths, Problem};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// How often a probe is checked when it does not say.
pub const EVERY: f64 = 60.0;
/// The shortest `every`: anything faster is a load test, not a check.
pub const EVERY_MIN: f64 = 10.0;
/// How long one check may take when it does not say.
pub const TIMEOUT: f64 = 10.0;
/// Failures in a row before a probe is down when it does not say: one blip
/// (a router's firmware update, a dropped packet) is not news.
pub const FAILS: u32 = 2;

/// What a probe checks.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase", tag = "kind")]
pub enum Check {
    /// A status under 400, the `keyword` in the body when given, and a
    /// certificate with more than `cert_days` left when given.
    Http { url: String, keyword: Option<String>, cert_days: Option<u32> },
    /// A TCP connection to `host:port`.
    Tcp { addr: String },
    /// One echo reply.
    Ping { host: String },
    /// A command through the configured shell; its exit code is the verdict
    /// and its last line the reason.
    Cmd { cmd: String },
}

impl Check {
    pub fn kind(&self) -> &'static str {
        match self {
            Check::Http { .. } => "http",
            Check::Tcp { .. } => "tcp",
            Check::Ping { .. } => "ping",
            Check::Cmd { .. } => "cmd",
        }
    }

    /// What it is pointed at, for a line of text.
    pub fn target(&self) -> &str {
        match self {
            Check::Http { url, .. } => url,
            Check::Tcp { addr } => addr,
            Check::Ping { host } => host,
            Check::Cmd { cmd } => cmd,
        }
    }
}

/// A probe as its file says, resolved.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ProbeDef {
    pub id: String,
    pub label: String,
    pub check: Check,
    /// Seconds between checks.
    pub every: f64,
    /// Seconds one check may take.
    pub timeout: f64,
    /// Failures in a row before it is down.
    pub fails: u32,
    /// The probe this one depends on: while that one is down, this one's
    /// failures are held rather than reported, so a proxy that is down is one
    /// alert and not one per app behind it.
    pub after: Option<String>,
    pub tags: Vec<String>,
    pub source: PathBuf,
}

/// `[probe.<id>]` in a file in `tasks.d`.
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct RawProbe {
    label: Option<String>,
    http: Option<String>,
    tcp: Option<String>,
    ping: Option<String>,
    cmd: Option<String>,
    keyword: Option<String>,
    cert_days: Option<u32>,
    every: Option<String>,
    timeout: Option<String>,
    fails: Option<u32>,
    after: Option<String>,
    tags: Option<Vec<String>>,
}

/// Resolves one probe; what is wrong with it goes to `problems`, and a probe
/// that cannot be checked is left out.
pub fn resolve(id: &str, raw: RawProbe, source: &Path, problems: &mut Vec<Problem>) -> Option<ProbeDef> {
    let file = paths::tilde(source);
    let mut bad = |m: String| problems.push(Problem { file: file.clone(), message: format!("probe \"{id}\": {m}") });
    if !valid_id(id) {
        bad("an id is letters, digits, '-', '_' and '.'".into());
        return None;
    }
    let given = [&raw.http, &raw.tcp, &raw.ping, &raw.cmd].iter().filter(|v| v.is_some()).count();
    if given != 1 {
        bad("needs exactly one of http, tcp, ping or cmd".into());
        return None;
    }
    if (raw.keyword.is_some() || raw.cert_days.is_some()) && raw.http.is_none() {
        bad("keyword and cert_days are for http probes".into());
    }
    let check = if let Some(url) = raw.http {
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            bad(format!("http \"{url}\" is not an http:// or https:// address"));
            return None;
        }
        if raw.cert_days.is_some() && !url.starts_with("https://") {
            bad("cert_days needs an https:// address".into());
        }
        Check::Http { url, keyword: raw.keyword, cert_days: raw.cert_days }
    } else if let Some(addr) = raw.tcp {
        match addr.rsplit_once(':') {
            Some((h, p)) if !h.is_empty() && p.parse::<u16>().is_ok() => Check::Tcp { addr },
            _ => {
                bad(format!("tcp \"{addr}\" is not host:port"));
                return None;
            }
        }
    } else if let Some(host) = raw.ping {
        if host.is_empty() || host.contains(char::is_whitespace) {
            bad(format!("ping \"{host}\" is not a host"));
            return None;
        }
        Check::Ping { host }
    } else {
        Check::Cmd { cmd: raw.cmd.unwrap_or_default() }
    };
    let span = |what: &str, v: &Option<String>, default: f64, bad: &mut dyn FnMut(String)| match v {
        Some(s) => match parse_span(s) {
            Some(secs) if secs > 0.0 => secs,
            _ => {
                bad(format!("{what} \"{s}\" is not a time like \"30s\" or \"5m\""));
                default
            }
        },
        None => default,
    };
    let mut every = span("every", &raw.every, EVERY, &mut bad);
    if every < EVERY_MIN {
        bad(format!("every is at least {}s", EVERY_MIN));
        every = EVERY_MIN;
    }
    let timeout = span("timeout", &raw.timeout, TIMEOUT.min(every), &mut bad).min(every);
    Some(ProbeDef {
        id: id.to_string(),
        label: raw.label.unwrap_or_else(|| id.to_string()),
        check,
        every,
        timeout,
        fails: raw.fails.unwrap_or(FAILS).max(1),
        after: raw.after,
        tags: raw.tags.unwrap_or_default(),
        source: source.to_path_buf(),
    })
}

/// Drops `after` links to probes that do not exist or that lead round in a
/// circle, saying so.
pub fn check_after(probes: &mut [ProbeDef], problems: &mut Vec<Problem>) {
    let idx: std::collections::HashMap<String, usize> = probes.iter().enumerate().map(|(i, p)| (p.id.clone(), i)).collect();
    let afters: Vec<Option<usize>> = probes.iter().map(|p| p.after.as_deref().and_then(|a| idx.get(a).copied())).collect();
    for i in 0..probes.len() {
        let Some(first_name) = probes[i].after.as_deref() else { continue };
        let file = paths::tilde(&probes[i].source);
        let Some(first) = afters[i] else {
            problems.push(Problem { file, message: format!("probe \"{}\": after \"{first_name}\" names no probe", probes[i].id) });
            probes[i].after = None;
            continue;
        };
        let mut seen = vec![false; probes.len()];
        seen[i] = true;
        let mut at = Some(first);
        while let Some(a) = at {
            if a == i {
                problems
                    .push(Problem { file: file.clone(), message: format!("probe \"{}\": after leads round in a circle", probes[i].id) });
                probes[i].after = None;
                break;
            }
            // A circle further on is its members' problem, not this one's.
            if seen[a] {
                break;
            }
            seen[a] = true;
            at = afters[a];
        }
    }
}

/// Where a probe stands.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    /// Not checked yet.
    #[default]
    Unknown,
    Up,
    /// Failed `fails` times in a row, and said so.
    Down,
    /// Failing while the probe it is `after` is down: not reported.
    Held,
}

/// One change, as `probes.jsonl` keeps it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct Change {
    pub at: f64,
    pub probe: String,
    pub label: String,
    pub status: Status,
    /// What it stood at before; absent in records from before 0.8.0.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<Status>,
    /// Why it is down; on the way up, why it was.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub reason: String,
    /// On the way up: how long it was down.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub down_secs: Option<f64>,
}

/// The certificate's end from curl's verbose output ("*  expire date: Mar  1
/// 15:14:01 2027 GMT"), in unix seconds.
pub fn cert_expiry(verbose: &str) -> Option<f64> {
    let line = verbose.lines().find(|l| l.contains("expire date:"))?;
    let text = line.split_once("expire date:")?.1.trim();
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let t = chrono::NaiveDateTime::parse_from_str(&text, "%b %d %H:%M:%S %Y GMT").ok()?;
    Some(t.and_utc().timestamp() as f64)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(text: &str) -> RawProbe {
        toml::from_str(text).unwrap()
    }

    #[test]
    fn resolving() {
        let mut problems = vec![];
        let src = Path::new("/x/probes.toml");
        let p = resolve("plex", raw("http = \"https://plex.frosty.house/identity\"\nafter = \"npm\"\ncert_days = 14"), src, &mut problems)
            .unwrap();
        assert_eq!(p.check.kind(), "http");
        assert_eq!((p.every, p.timeout, p.fails), (EVERY, TIMEOUT, FAILS));
        assert_eq!(p.after.as_deref(), Some("npm"));
        assert!(problems.is_empty(), "{problems:?}");

        let p = resolve("internet", raw("ping = \"1.1.1.1\"\nevery = \"5s\"\nfails = 3"), src, &mut problems).unwrap();
        assert_eq!(p.every, EVERY_MIN);
        assert_eq!(p.fails, 3);
        assert!(problems[0].message.contains("at least 10s"), "{problems:?}");

        problems.clear();
        assert!(resolve("two", raw("ping = \"a\"\ntcp = \"a:1\""), src, &mut problems).is_none());
        assert!(resolve("port", raw("tcp = \"host\""), src, &mut problems).is_none());
        assert!(resolve("web", raw("http = \"plex.frosty.house\""), src, &mut problems).is_none());
        assert_eq!(problems.len(), 3, "{problems:?}");
    }

    #[test]
    fn after_links_that_lead_nowhere_are_dropped() {
        let mut problems = vec![];
        let src = Path::new("/x/p.toml");
        let mut ps: Vec<ProbeDef> = [("a", "b"), ("b", "a"), ("c", "nope"), ("d", "a")]
            .iter()
            .map(|(id, after)| resolve(id, raw(&format!("ping = \"h\"\nafter = \"{after}\"")), src, &mut problems).unwrap())
            .collect();
        ps.push(resolve("e", raw("ping = \"h\"\nafter = \"d\""), src, &mut problems).unwrap());
        check_after(&mut ps, &mut problems);
        let after: Vec<Option<&str>> = ps.iter().map(|p| p.after.as_deref()).collect();
        // a and b point at each other; c at nothing. d and e lead into that
        // circle without being in it, so they keep their links.
        assert_eq!(after, [None, None, None, Some("a"), Some("d")]);
        assert_eq!(problems.len(), 3, "{problems:?}");
    }

    #[test]
    fn certificate_end() {
        let v = "*  start date: Dec  1 15:14:02 2026 GMT\n*  expire date: Mar  1 15:14:01 2027 GMT\n";
        let t = cert_expiry(v).unwrap();
        assert_eq!(chrono::DateTime::from_timestamp(t as i64, 0).unwrap().to_rfc3339(), "2027-03-01T15:14:01+00:00");
        assert_eq!(cert_expiry("nothing"), None);
    }
}
