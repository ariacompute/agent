//! The address rule exists **once** — as `docker/address-rules.json` — and this
//! file is the Rust half of the ratchet that keeps it there.
//!
//! `docker/runner.test.mjs` feeds the same `docker/address-corpus.json` to the
//! JavaScript matcher. Neither side can drift without a red test:
//!
//! * change `agent_core::seams::web::is_public_ip` without the table → the
//!   corpus no longer agrees with Rust here;
//! * change the table without Rust (a unilateral widening) → the corpus and the
//!   per-CIDR checks here fail;
//! * change the runner's matcher → `runner.test.mjs` fails on the same corpus.
//!
//! It is deliberately plain Rust, no `node` in the Rust gate.

use agent_core::seams::is_public_ip;
use serde::Deserialize;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

fn read(relative: &str) -> String {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(relative);
    std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("{} is unreadable: {e}", path.display()))
}

#[derive(Deserialize)]
struct CorpusEntry {
    addr: String,
    public: bool,
}

#[derive(Deserialize)]
struct Rules {
    version: u32,
    fold_ipv4_mapped: bool,
    deny_v4: Vec<String>,
    deny_v6: Vec<String>,
}

impl Rules {
    fn load() -> Self {
        let raw = read("docker/address-rules.json");
        serde_json::from_str(&raw).expect("address-rules.json is valid JSON")
    }

    /// The table's own verdict, implemented independently of the runner so the
    /// two are separate witnesses of the same corpus.
    fn is_public(&self, ip: IpAddr) -> bool {
        match ip {
            IpAddr::V4(v4) => !self
                .deny_v4
                .iter()
                .any(|cidr| parse_v4(cidr).is_some_and(|(net, prefix)| in_v4(net, prefix, v4))),
            IpAddr::V6(v6) => {
                if self.fold_ipv4_mapped {
                    if let Some(v4) = v6.to_ipv4() {
                        return self.is_public(IpAddr::V4(v4));
                    }
                }
                !self
                    .deny_v6
                    .iter()
                    .any(|cidr| parse_v6(cidr).is_some_and(|(net, prefix)| in_v6(net, prefix, v6)))
            }
        }
    }
}

fn split_prefix(text: &str) -> (&str, u8) {
    match text.rsplit_once('/') {
        Some((addr, prefix)) => (
            addr,
            prefix
                .parse()
                .unwrap_or_else(|e| panic!("{text} has a bad prefix: {e}")),
        ),
        None => panic!("{text} is not a CIDR"),
    }
}

fn parse_v4(cidr: &str) -> Option<(Ipv4Addr, u8)> {
    let (addr, prefix) = split_prefix(cidr);
    Some((addr.parse().ok()?, prefix))
}

fn parse_v6(cidr: &str) -> Option<(Ipv6Addr, u8)> {
    let (addr, prefix) = split_prefix(cidr);
    Some((addr.parse().ok()?, prefix))
}

fn in_v4(net: Ipv4Addr, prefix: u8, ip: Ipv4Addr) -> bool {
    let mask = if prefix == 0 {
        0
    } else {
        u32::MAX << (32 - u32::from(prefix))
    };
    (u32::from(net) & mask) == (u32::from(ip) & mask)
}

fn in_v6(net: Ipv6Addr, prefix: u8, ip: Ipv6Addr) -> bool {
    let mask = if prefix == 0 {
        0
    } else {
        u128::MAX << (128 - u32::from(prefix))
    };
    (u128::from(net) & mask) == (u128::from(ip) & mask)
}

fn host_mask_v4(prefix: u8) -> u32 {
    if prefix >= 32 {
        0
    } else {
        u32::MAX >> prefix
    }
}

fn host_mask_v6(prefix: u8) -> u128 {
    if prefix >= 128 {
        0
    } else {
        u128::MAX >> prefix
    }
}

fn corpus() -> Vec<CorpusEntry> {
    serde_json::from_str(&read("docker/address-corpus.json")).expect("corpus is valid JSON")
}

#[test]
fn the_shared_corpus_matches_the_rust_gate() {
    for entry in corpus() {
        let ip: IpAddr = entry
            .addr
            .parse()
            .unwrap_or_else(|e| panic!("corpus entry `{}` is not an address: {e}", entry.addr));
        assert_eq!(
            is_public_ip(ip),
            entry.public,
            "`{}` disagrees with core::seams::web::is_public_ip",
            entry.addr
        );
    }
}

#[test]
fn the_table_reproduces_the_rust_gate_on_the_corpus() {
    let rules = Rules::load();
    for entry in corpus() {
        let ip: IpAddr = entry.addr.parse().expect("corpus address");
        assert_eq!(
            rules.is_public(ip),
            entry.public,
            "address-rules.json says the opposite about `{}`",
            entry.addr
        );
    }
}

/// A CIDR must not cover public space: the network address, the last address
/// and a strided sample have to be refused by Rust as well. Without this, the
/// table could be widened (e.g. `127.0.0.0/4`) and every corpus entry would
/// still pass.
#[test]
fn no_table_entry_covers_public_addresses() {
    let rules = Rules::load();
    for cidr in &rules.deny_v4 {
        let (net, prefix) = parse_v4(cidr).expect("v4 CIDR");
        let check = |ip: Ipv4Addr| {
            assert!(
                !is_public_ip(IpAddr::V4(ip)),
                "{cidr} covers {ip}, which is_public_ip accepts"
            );
        };
        check(net);
        let block = 1u64 << (32 - u32::from(prefix)).min(31);
        let base = u32::from(net);
        for step in 0..8u64 {
            let offset = (block.saturating_sub(1)).saturating_mul(step) / 7;
            check(Ipv4Addr::from(base.wrapping_add(offset as u32)));
        }
        check(Ipv4Addr::from(base | host_mask_v4(prefix)));
    }
    for cidr in &rules.deny_v6 {
        let (net, prefix) = parse_v6(cidr).expect("v6 CIDR");
        let base = u128::from(net);
        let last = base | host_mask_v6(prefix);
        for ip in [Ipv6Addr::from(base), Ipv6Addr::from(last)] {
            assert!(
                !is_public_ip(IpAddr::V6(ip)),
                "{cidr} covers {ip}, which is_public_ip accepts"
            );
        }
    }
}

#[test]
fn the_fold_and_the_version_are_pinned() {
    let rules = Rules::load();
    assert!(
        rules.fold_ipv4_mapped,
        "Ipv6Addr::to_ipv4 folds mapped addresses"
    );
    assert_eq!(rules.version, 1, "bump the version with the schema");
    assert!(!rules.deny_v4.is_empty() && !rules.deny_v6.is_empty());
}

/// Two constants, one number: the runner writes it, the control plane accepts
/// anything `>= RUNNER_PROTOCOL_MIN`. A stale runner would be refused with a
/// confusing message if these drifted.
#[test]
fn the_runner_and_the_control_plane_agree_on_the_protocol() {
    let source = read("docker/runner.mjs");
    let expected = format!(
        "export const RUNNER_PROTOCOL = {};",
        agent_browser::RUNNER_PROTOCOL_MIN
    );
    assert!(
        source.contains(&expected),
        "runner.mjs must declare `{expected}`"
    );
}

/// The table is only the rule if the images actually carry it.
#[test]
fn every_browser_image_copies_the_rule_table() {
    for dockerfile in [
        "docker/Dockerfile.playwright",
        "docker/Dockerfile.obscura",
        "docker/Dockerfile.servo",
        "docker/Dockerfile.gosub",
    ] {
        let source = read(dockerfile);
        assert!(
            source.contains("COPY address-rules.json /runner/address-rules.json"),
            "{dockerfile} does not install address-rules.json next to runner.mjs"
        );
    }
}
