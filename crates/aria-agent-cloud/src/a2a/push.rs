//! Outbound push notifications for A2A tasks.
//!
//! A caller registers a URL (`tasks/pushNotification/set` or the `configuration`
//! block of `message/send`) and gets a JSON body whenever a task reaches a
//! settled state. The rules are deliberately small:
//!
//! * `http` / `https` only, and no `user:pass@` in the authority — the URL is
//!   caller-supplied, so it must not become a place to smuggle credentials;
//! * the target must be a **public** address: loopback, private, link-local and
//!   cloud-metadata hosts are refused, because this process posts from its own
//!   network namespace and a tenant-chosen URL would otherwise be a blind SSRF
//!   probe. Two layers decide it: [`is_public_url`] on the spelling, and
//!   [`resolver_for`] on what the name resolves to — the client only dials an
//!   address the gate accepted, so a public name pointing at `127.0.0.1` never
//!   reaches the socket. A deployment that really pushes into its own network
//!   opts specific hosts in through `A2A_PUSH_ALLOW_HOSTS` ([`PushTargets`]);
//! * redirects are **not** followed (a redirect would move the target after the
//!   check);
//! * 5 s connect/overall budget and exactly one retry;
//! * a failure is logged and recorded (`push_last`), never rolled back into the
//!   task state.

use std::sync::Arc;
use std::time::Duration;

use agent_core::seams::dns_guard::PublicResolver;
use agent_core::seams::web::is_public_url;
use aria_agent_a2a::types::PushNotificationConfig;
use async_trait::async_trait;
use serde_json::Value;

/// One delivery attempt plus one retry.
pub const MAX_ATTEMPTS: u32 = 2;

/// Connect and overall budget for a single attempt.
pub const PUSH_TIMEOUT: Duration = Duration::from_secs(5);

/// Which targets a deployment is willing to POST to.
///
/// Empty (the default) means "public addresses only", decided by
/// [`is_public_url`]. Entries come from `A2A_PUSH_ALLOW_HOSTS` and are
/// authorities: `host` permits that host on any port, `host:port` permits one
/// port, `::1` / `[::1]` both spell the bare IPv6 address. A deployment that
/// pushes to an on-prem orchestrator lists it here instead of turning the gate
/// off.
#[derive(Debug, Clone, Default)]
pub struct PushTargets {
    allow: Vec<String>,
}

impl PushTargets {
    /// Parse a comma-separated list. Blanks are dropped, so `""` and `" , "`
    /// both mean "no allowance" rather than "allow everything". A hostless
    /// entry (`:80`) is dropped for the same reason: it would otherwise match a
    /// URL that carries no host either.
    pub fn from_csv(raw: &str) -> Self {
        let allow = raw
            .split(',')
            .map(|entry| entry.trim().to_ascii_lowercase())
            .map(|entry| {
                match entry
                    .strip_prefix('[')
                    .and_then(|rest| rest.strip_suffix(']'))
                {
                    Some(inner) => inner.to_string(),
                    None => entry,
                }
            })
            .filter(|entry| !entry.is_empty() && !is_bare_port(entry))
            .collect();
        Self { allow }
    }

    /// The SSRF gate: the structural rules first, then public-or-allow-listed.
    pub fn validate(&self, raw: &str) -> Result<(), String> {
        let trimmed = raw.trim();
        let lower = trimmed.to_ascii_lowercase();
        if !(lower.starts_with("http://") || lower.starts_with("https://")) {
            return Err("push url must be http(s)".to_string());
        }
        let authority = trimmed
            .split_once("://")
            .map(|(_, rest)| rest.split(['/', '?', '#']).next().unwrap_or(""))
            .unwrap_or("");
        if authority.is_empty() {
            return Err("push url has no host".to_string());
        }
        if authority.contains('@') {
            return Err("push url must not carry credentials".to_string());
        }
        if self.permits(authority) || is_public_url(trimmed) {
            return Ok(());
        }
        Err("push url must be a public address \
             (set A2A_PUSH_ALLOW_HOSTS to permit an internal target)"
            .to_string())
    }

    /// `authority` is `host[:port]` (IPv6 in brackets); an entry matches it
    /// exactly or, when the entry has no port, by host alone.
    fn permits(&self, authority: &str) -> bool {
        let authority = authority.to_ascii_lowercase();
        self.allow.iter().any(|entry| {
            if authority == *entry {
                return true;
            }
            match authority.strip_prefix('[') {
                Some(rest) => rest
                    .split_once(']')
                    .map(|(host, _)| host == entry)
                    .unwrap_or(false),
                None => authority.split(':').next() == Some(entry.as_str()),
            }
        })
    }

    /// Whether a **name** may resolve to non-public addresses.
    ///
    /// The resolution-time gate is asked about a host, never a port, so a
    /// `host:port` entry permits its host here and the port stays restricted by
    /// [`PushTargets::validate`] before any request is built. Together the two
    /// layers keep the documented "`host` = any port, `host:port` = exactly that
    /// port" semantics.
    pub fn permits_host(&self, host: &str) -> bool {
        let host = host.to_ascii_lowercase();
        self.allow.iter().any(|entry| entry_host(entry) == host)
    }
}

/// The host half of an allow-list entry.
///
/// [`PushTargets::from_csv`] lowercases entries and strips the brackets of a
/// bare IPv6 entry, so what arrives is `host`, `host:port`, `v6` or `[v6]:port`.
fn entry_host(entry: &str) -> &str {
    match entry.strip_prefix('[') {
        Some(rest) => rest.split_once(']').map(|(host, _)| host).unwrap_or(rest),
        // A bare IPv6 address (from `[::1]`) carries more than one colon; only a
        // single colon separates a port from a name or an IPv4 host.
        None if entry.matches(':').count() == 1 => {
            entry.split_once(':').map(|(host, _)| host).unwrap_or(entry)
        }
        None => entry,
    }
}

/// The resolver a notifier gets for `targets`.
///
/// An allow-listed name keeps every answer it resolves to (that is what the
/// operator asked for); everything else must resolve to public addresses.
pub(crate) fn resolver_for(targets: &PushTargets) -> PublicResolver {
    let targets = targets.clone();
    PublicResolver::allowing(move |host: &str| targets.permits_host(host))
}

/// Delivery of one state change.
#[async_trait]
pub trait PushNotifier: Send + Sync {
    async fn notify(&self, config: &PushNotificationConfig, body: &Value) -> Result<(), String>;
}

/// A bare `:port` entry carries no host, so it must never match — `:1` is a
/// typo, not an allowance. An IPv6 address also starts with `:`, so the digits
/// are what decides.
fn is_bare_port(entry: &str) -> bool {
    entry
        .strip_prefix(':')
        .map(|port| !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()))
        .unwrap_or(false)
}

/// Accepts everything, sends nothing (A2A disabled, or tests that do not care).
#[derive(Default)]
pub struct NoopPush;

#[async_trait]
impl PushNotifier for NoopPush {
    async fn notify(&self, _config: &PushNotificationConfig, _body: &Value) -> Result<(), String> {
        Ok(())
    }
}

/// HTTP(S) push over a client that refuses redirects.
pub struct HttpPushNotifier {
    client: reqwest::Client,
    targets: PushTargets,
}

/// The push client: no redirects (a redirect would move the target after the
/// check), one budget per attempt, and a resolver that only returns addresses
/// the gate accepted — the address hyper dials is the address that was checked,
/// so a public name pointing at an internal address never reaches the network.
///
/// `no_proxy()` is deliberate: an `HTTP(S)_PROXY` in the environment would send
/// the caller-supplied URL to the proxy instead, which resolves the name itself
/// and puts the target past both the address and the provenance check.
fn client_with(resolver: PublicResolver) -> reqwest::Result<reqwest::Client> {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .dns_resolver(Arc::new(resolver))
        .no_proxy()
        .connect_timeout(PUSH_TIMEOUT)
        .timeout(PUSH_TIMEOUT)
        .build()
}

impl HttpPushNotifier {
    /// Public targets only. A deployment that pushes into its own network uses
    /// [`HttpPushNotifier::with_targets`].
    pub fn new() -> Result<Self, String> {
        Self::with_targets(PushTargets::default())
    }

    pub fn with_targets(targets: PushTargets) -> Result<Self, String> {
        // Only an unusable TLS backend gets here. Booting without a client
        // would be worse: the caller must hear that its push target cannot be
        // served, so the failure is reported instead of swallowed.
        let resolver = resolver_for(&targets);
        Self::build(targets, move || client_with(resolver))
    }

    /// The same client and gate, with the resolver supplied by the caller.
    ///
    /// This is how "a public name that resolves to an internal address is
    /// refused before the socket" is pinned: the test answers the name itself,
    /// so the case needs no DNS (v8 N1).
    #[cfg(test)]
    pub(crate) fn with_resolver(
        targets: PushTargets,
        resolver: PublicResolver,
    ) -> Result<Self, String> {
        Self::build(targets, move || client_with(resolver))
    }

    /// Map the client result. Split out so the error arm is exercised by a
    /// test instead of being excluded: only the mapping is ours, the failure
    /// itself belongs to `reqwest`.
    pub(crate) fn build<E: std::fmt::Display>(
        targets: PushTargets,
        make: impl FnOnce() -> Result<reqwest::Client, E>,
    ) -> Result<Self, String> {
        let client = make().map_err(|e| format!("a2a push client: {e}"))?;
        Ok(Self { client, targets })
    }
}

/// A `reqwest` error plus its `source()` chain.
///
/// `Display` stops at "error sending request for url (...)", which would hide
/// the gate's reason from `push_last` — the only place an operator sees it.
fn describe(error: &reqwest::Error) -> String {
    let mut message = error.to_string();
    let mut source = std::error::Error::source(error);
    while let Some(inner) = source {
        message.push_str(": ");
        message.push_str(&inner.to_string());
        source = inner.source();
    }
    message
}

#[async_trait]
impl PushNotifier for HttpPushNotifier {
    async fn notify(&self, config: &PushNotificationConfig, body: &Value) -> Result<(), String> {
        // Re-checked here as well as at registration: a row written by an older
        // build, or a target the policy stopped permitting, must not be posted
        // to. Nothing reaches the network before this passes.
        self.targets.validate(&config.url)?;
        let mut attempt = 0;
        let mut last = String::new();
        while attempt < MAX_ATTEMPTS {
            attempt += 1;
            let mut request = self.client.post(&config.url).json(body);
            if let Some(token) = &config.token {
                request = request.bearer_auth(token);
            }
            match request.send().await {
                Ok(response) if response.status().is_success() => return Ok(()),
                Ok(response) => last = format!("push endpoint answered {}", response.status()),
                Err(e) => last = format!("push failed: {}", describe(&e)),
            }
        }
        Err(last)
    }
}
