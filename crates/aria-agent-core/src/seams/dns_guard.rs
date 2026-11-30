//! Resolution-time SSRF gate (`dns-guard` feature).
//!
//! [`super::web::is_public_url`] decides on what a host *spells*. This module
//! decides on what it *resolves to*. A `reqwest` client built with
//! [`PublicResolver`] only ever dials an address the gate accepted, and because
//! the resolver's answer **is** the address hyper connects to, there is no
//! second lookup between the check and the connection — the DNS-rebinding window
//! a resolve-then-check helper would leave open.
//!
//! Used by the `web` provider (`aria-agent-tools`, feature `web`) and by the A2A
//! push notifier (`aria-agent-cloud`). A deployment may name hosts it is allowed
//! to reach with a predicate ([`PublicResolver::allowing`]) so
//! `A2A_PUSH_ALLOW_HOSTS` keeps working; the predicate sees the **host only** —
//! ports stay a lexical check in `PushTargets::validate`, and both layers
//! together preserve the documented semantics.
//!
//! A literal-IP URL never reaches a resolver (hyper parses it directly), so the
//! address rules in [`super::web::is_public_ip`] still apply to it through
//! [`super::web::is_public_url`].

use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;

use reqwest::dns::{Addrs, Name, Resolve, Resolving};

use super::web::is_public_ip;

/// A host predicate: may this name reach non-public addresses?
type Allow = Arc<dyn Fn(&str) -> bool + Send + Sync>;

/// A boxed address lookup, so tests answer without touching DNS.
pub type Lookup = Arc<
    dyn Fn(String) -> Pin<Box<dyn Future<Output = std::io::Result<Vec<SocketAddr>>> + Send>>
        + Send
        + Sync,
>;

type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// A `reqwest` resolver that refuses to hand a non-public address to the socket
/// layer.
pub struct PublicResolver {
    allow: Allow,
    lookup: Lookup,
}

impl PublicResolver {
    /// Public addresses only — the default for the `web` provider.
    pub fn public_only() -> Self {
        Self::with_lookup(Arc::new(|_| false), system_lookup())
    }

    /// Also allow every name `allow` accepts — the A2A push allow-list.
    ///
    /// The predicate is asked about the host, never the port: an
    /// `A2A_PUSH_ALLOW_HOSTS` entry with a port still restricts the port in
    /// `PushTargets::validate`, which runs before any request is built.
    pub fn allowing(allow: impl Fn(&str) -> bool + Send + Sync + 'static) -> Self {
        Self::with_lookup(Arc::new(allow), system_lookup())
    }

    /// Injection point for the lookup (and the predicate). Production code uses
    /// [`PublicResolver::public_only`] / [`PublicResolver::allowing`]; tests use
    /// this to answer without DNS.
    #[doc(hidden)]
    pub fn with_lookup(allow: Allow, lookup: Lookup) -> Self {
        Self { allow, lookup }
    }

    /// Keep the addresses a request may be sent to.
    ///
    /// `Ok` may hold several public addresses (any of which is fine to dial). A
    /// name whose every answer is non-public is an **error**, not an empty list:
    /// otherwise the caller would see a confusing "no addresses" instead of the
    /// gate's reason.
    pub fn filter(&self, name: &str, addrs: Vec<SocketAddr>) -> Result<Vec<SocketAddr>, String> {
        filter_addrs(self.allow.as_ref(), name, addrs)
    }
}

/// The address decision itself, shared by [`PublicResolver::filter`] and
/// [`Resolve::resolve`] so the two can never disagree.
fn filter_addrs(
    allow: &(dyn Fn(&str) -> bool + Send + Sync),
    name: &str,
    addrs: Vec<SocketAddr>,
) -> Result<Vec<SocketAddr>, String> {
    if allow(name) {
        return Ok(addrs);
    }
    let public: Vec<SocketAddr> = addrs
        .into_iter()
        .filter(|addr| is_public_ip(addr.ip()))
        .collect();
    if public.is_empty() {
        return Err(format!(
            "`{name}` resolves only to non-public addresses; refusing to request it"
        ));
    }
    Ok(public)
}

impl Resolve for PublicResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_owned();
        let lookup = self.lookup.clone();
        let allow = self.allow.clone();
        Box::pin(async move {
            let addrs = lookup(host.clone())
                .await
                .map_err(|e| Box::new(e) as BoxError)?;
            let kept = filter_addrs(allow.as_ref(), &host, addrs)
                .map_err(|message| Box::new(std::io::Error::other(message)) as BoxError)?;
            Ok(Box::new(kept.into_iter()) as Addrs)
        })
    }
}

/// The process-wide resolver (`getaddrinfo`), wrapped so it is a [`Lookup`].
fn system_lookup() -> Lookup {
    Arc::new(|host: String| {
        Box::pin(async move {
            let addrs: Vec<SocketAddr> =
                tokio::net::lookup_host((host.as_str(), 0)).await?.collect();
            Ok(addrs)
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addr(text: &str) -> SocketAddr {
        text.parse().expect("socket address")
    }

    fn denying() -> Allow {
        Arc::new(|_| false)
    }

    fn unreachable_lookup() -> Lookup {
        Arc::new(|host| {
            Box::pin(async move { Err(std::io::Error::other(format!("no lookup for {host}"))) })
        })
    }

    fn fixed_lookup(addrs: Vec<SocketAddr>) -> Lookup {
        Arc::new(move |_host| {
            let addrs = addrs.clone();
            Box::pin(async move { Ok(addrs) })
        })
    }

    #[test]
    fn only_public_answers_survive_the_filter() {
        let resolver = PublicResolver::with_lookup(denying(), unreachable_lookup());
        let kept = resolver
            .filter(
                "hooks.example",
                vec![addr("1.1.1.1:80"), addr("10.1.2.3:80"), addr("[::1]:80")],
            )
            .expect("one public answer is enough");
        assert_eq!(kept, vec![addr("1.1.1.1:80")]);
    }

    #[test]
    fn an_allow_listed_name_keeps_every_answer() {
        let resolver = PublicResolver::with_lookup(
            Arc::new(|host: &str| host == "jenkins.corp"),
            unreachable_lookup(),
        );
        let all = vec![addr("10.1.2.3:8443"), addr("127.0.0.1:8443")];
        assert_eq!(
            resolver
                .filter("jenkins.corp", all.clone())
                .expect("allowed"),
            all
        );
        // The predicate is asked about the name as it arrives; a different
        // spelling of an internal host is not the entry that was listed.
        assert!(resolver.filter("Jenkins.Corp", all).is_err());
    }

    #[test]
    fn a_name_that_resolves_only_internally_is_refused() {
        let resolver = PublicResolver::with_lookup(denying(), unreachable_lookup());
        let error = resolver
            .filter("localtest.me", vec![addr("127.0.0.1:80")])
            .expect_err("loopback is not public");
        assert!(error.contains("localtest.me"), "{error}");
        assert!(error.contains("non-public"), "{error}");
    }

    #[test]
    fn an_empty_answer_is_refused() {
        let resolver = PublicResolver::with_lookup(denying(), unreachable_lookup());
        let error = resolver
            .filter("nowhere.example", Vec::new())
            .expect_err("no addresses is not a pass");
        assert!(error.contains("nowhere.example"), "{error}");
    }

    #[tokio::test]
    async fn resolve_returns_the_public_answers() {
        let resolver = PublicResolver::with_lookup(
            denying(),
            fixed_lookup(vec![addr("1.1.1.1:0"), addr("127.0.0.1:0")]),
        );
        let name: Name = "hooks.example".parse().expect("dns name");
        let addrs: Vec<SocketAddr> = resolver
            .resolve(name)
            .await
            .expect("the public answer passes")
            .collect();
        assert_eq!(addrs, vec![addr("1.1.1.1:0")]);
    }

    #[tokio::test]
    async fn a_failed_lookup_is_reported() {
        let resolver = PublicResolver::with_lookup(denying(), unreachable_lookup());
        let name: Name = "hooks.example".parse().expect("dns name");
        let error = resolver.resolve(name).await.err().expect("lookup failure");
        assert!(error.to_string().contains("no lookup"), "{error}");
    }

    #[tokio::test]
    async fn a_resolved_internal_answer_is_refused_with_a_reason() {
        let resolver =
            PublicResolver::with_lookup(denying(), fixed_lookup(vec![addr("127.0.0.1:0")]));
        let name: Name = "localtest.me".parse().expect("dns name");
        let error = resolver
            .resolve(name)
            .await
            .err()
            .expect("a public name resolving to loopback is refused");
        assert!(error.to_string().contains("non-public"), "{error}");
    }

    #[tokio::test]
    async fn an_allow_listed_name_resolves_to_its_internal_address() {
        let resolver = PublicResolver::with_lookup(
            Arc::new(|_: &str| true),
            fixed_lookup(vec![addr("127.0.0.1:0")]),
        );
        let name: Name = "jenkins.corp".parse().expect("dns name");
        let addrs: Vec<SocketAddr> = resolver
            .resolve(name)
            .await
            .expect("an allow-listed name keeps its answer")
            .collect();
        assert_eq!(addrs, vec![addr("127.0.0.1:0")]);
    }

    #[tokio::test]
    async fn public_only_uses_the_system_lookup_and_refuses_loopback() {
        let resolver = PublicResolver::public_only();
        // A literal address is answered by `lookup_host` without a DNS query, so
        // this exercises the real lookup hermetically; the gate then refuses it.
        let name: Name = "127.0.0.1".parse().expect("literal name");
        let error = resolver
            .resolve(name)
            .await
            .err()
            .expect("loopback is not public");
        assert!(error.to_string().contains("non-public"), "{error}");
    }

    #[test]
    fn allowing_lets_a_listed_host_through() {
        let resolver = PublicResolver::allowing(|host: &str| host == "jenkins.corp");
        let kept = resolver
            .filter("jenkins.corp", vec![addr("10.1.2.3:8443")])
            .expect("the allow-list wins");
        assert_eq!(kept, vec![addr("10.1.2.3:8443")]);
        assert!(resolver.filter("other.corp", kept).is_err());
    }
}
