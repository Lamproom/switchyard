//! The read-only summary: what a house dashboard needs to know about this
//! machine (its lamp, what failed, what is overdue, which probes are down,
//! what runs next) and nothing more. No logs, no commands, no control. See
//! "Summary" in docs/design.md.

use crate::model::{Phase, Snapshot};
use crate::probe::Status;
use serde::{Deserialize, Serialize};
use std::net::IpAddr;

/// How many upcoming runs the summary lists.
pub const NEXT: usize = 8;

/// `[summary]` in the config: serve the summary over HTTP.
#[derive(Debug, Clone, Deserialize, PartialEq, Default)]
#[serde(default, deny_unknown_fields)]
pub struct SummaryConfig {
    /// Address and port to listen on, e.g. "0.0.0.0:7377".
    pub listen: String,
    /// Addresses and networks that may ask ("192.168.1.0/24",
    /// "172.16.0.0/12"); everyone else is refused. This machine itself
    /// always may.
    pub allow: Vec<String>,
    /// What the summary calls this machine; its host name when not given.
    pub name: Option<String>,
}

/// An address or a network in CIDR form.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Net {
    pub addr: IpAddr,
    pub bits: u8,
}

impl Net {
    /// "192.168.1.0/24", "10.0.0.5" (one address) or "fd00::/8".
    pub fn parse(s: &str) -> Option<Net> {
        let (a, bits) = match s.trim().split_once('/') {
            Some((a, b)) => (a, Some(b.parse::<u8>().ok()?)),
            None => (s.trim(), None),
        };
        let addr: IpAddr = a.parse().ok()?;
        let max = if addr.is_ipv4() { 32 } else { 128 };
        let bits = bits.unwrap_or(max);
        (bits <= max).then_some(Net { addr, bits })
    }

    pub fn contains(&self, ip: IpAddr) -> bool {
        // An IPv4 peer on a dual-stack socket comes as ::ffff:a.b.c.d.
        let ip = match ip {
            IpAddr::V6(v6) => v6.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(ip),
            v4 => v4,
        };
        let (a, b, bits) = match (self.addr, ip) {
            (IpAddr::V4(n), IpAddr::V4(i)) => (u32::from(n) as u128, u32::from(i) as u128, 32 - self.bits as u32),
            (IpAddr::V6(n), IpAddr::V6(i)) => (u128::from(n), u128::from(i), 128 - self.bits as u32),
            _ => return false,
        };
        let mask = if bits >= 128 { 0 } else { u128::MAX << bits };
        a & mask == b & mask
    }
}

/// Whether `ip` may read the summary: this machine, or one of `allow`.
pub fn allowed(ip: IpAddr, allow: &[Net]) -> bool {
    let ip4 = match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(ip),
        v4 => v4,
    };
    ip4.is_loopback() || allow.iter().any(|n| n.contains(ip))
}

/// The whole summary.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct Summary {
    /// Bumped when a field changes meaning.
    pub version: u32,
    /// One per machine; today the one that answered.
    pub machines: Vec<MachineSummary>,
}

/// One machine.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct MachineSummary {
    pub name: String,
    /// Unix seconds on its clock.
    pub now: f64,
    /// "red" (a failure or a probe down), "amber" (overdue, held, or a
    /// problem with a file) or "green".
    pub lamp: String,
    pub tasks: usize,
    pub failing: Vec<Item>,
    pub overdue: Vec<Item>,
    pub running: Vec<Item>,
    /// The next runs, soonest first, at most [`NEXT`].
    pub next: Vec<Item>,
    pub probes: ProbeCounts,
    /// Probes down or held.
    pub probes_down: Vec<Item>,
    /// Files with something wrong in them.
    pub problems: usize,
    /// A peer whose link is down: since when, this summary being the last it
    /// sent. Its lamp is then "grey".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unreachable_since: Option<f64>,
}

/// A task or probe as a line: its id and name, since or at when, and why.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct Item {
    pub id: String,
    pub label: String,
    /// Since when (failing, running, down) or when (next, overdue's slot).
    pub at: f64,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub why: String,
    /// A probe's "down" or "held".
    #[serde(skip_serializing_if = "String::is_empty")]
    pub status: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct ProbeCounts {
    pub total: usize,
    pub up: usize,
    pub down: usize,
    pub held: usize,
}

impl MachineSummary {
    pub fn of(snap: &Snapshot, name: &str) -> MachineSummary {
        let mut m = MachineSummary { name: name.to_string(), now: snap.now, tasks: snap.tasks.len(), ..Default::default() };
        let item =
            |id: &str, label: &str, at: f64, why: String| Item { id: id.into(), label: label.into(), at, why, status: String::new() };
        for t in &snap.tasks {
            match t.phase {
                Phase::Failed => {
                    let why = t.message.clone().or_else(|| t.last.as_ref().and_then(|l| l.message.clone())).unwrap_or_default();
                    m.failing.push(item(&t.id, &t.label, t.since, why));
                }
                Phase::Building | Phase::Running => m.running.push(item(&t.id, &t.label, t.since, String::new())),
                _ => {}
            }
            if let Some(o) = crate::status::overdue(t) {
                m.overdue.push(item(&t.id, &t.label, o.at, o.why.clone()));
            }
            if let Some(at) = t.next_run {
                m.next.push(item(&t.id, &t.label, at, String::new()));
            }
        }
        m.next.sort_by(|a, b| a.at.total_cmp(&b.at));
        m.next.truncate(NEXT);
        for p in &snap.probes {
            m.probes.total += 1;
            let status = match p.status {
                Status::Up => {
                    m.probes.up += 1;
                    continue;
                }
                Status::Down => {
                    m.probes.down += 1;
                    "down"
                }
                Status::Held => {
                    m.probes.held += 1;
                    "held"
                }
                Status::Unknown => continue,
            };
            m.probes_down.push(Item { status: status.into(), ..item(&p.id, &p.label, p.since, p.reason.clone()) });
        }
        m.problems = snap.problems.len();
        m.lamp = if !m.failing.is_empty() || m.probes.down > 0 {
            "red"
        } else if !m.overdue.is_empty() || m.probes.held > 0 || m.problems > 0 {
            "amber"
        } else {
            "green"
        }
        .into();
        m
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn networks() {
        let lan = Net::parse("192.168.1.0/24").unwrap();
        assert!(lan.contains("192.168.1.51".parse().unwrap()));
        assert!(lan.contains("::ffff:192.168.1.14".parse().unwrap()));
        assert!(!lan.contains("192.168.2.1".parse().unwrap()));
        let one = Net::parse("10.0.0.5").unwrap();
        assert!(one.contains("10.0.0.5".parse().unwrap()) && !one.contains("10.0.0.6".parse().unwrap()));
        let all = Net::parse("0.0.0.0/0").unwrap();
        assert!(all.contains("8.8.8.8".parse().unwrap()));
        assert!(Net::parse("fd00::/8").unwrap().contains("fd12::1".parse().unwrap()));
        assert!(Net::parse("192.168.1.0/33").is_none() && Net::parse("lan").is_none());
        assert!(allowed("127.0.0.1".parse().unwrap(), &[]) && allowed("::1".parse().unwrap(), &[]));
        assert!(!allowed("192.168.1.9".parse().unwrap(), &[]));
    }
}
