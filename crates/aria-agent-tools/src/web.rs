//! Web tool family (`web_*`).
//!
//! The seam is fail-closed (`NoWeb`). The SSRF gate has **two halves**, and a
//! provider must install both:
//!
//! 1. the *spelling* half, [`agent_core::seams::is_public_url`] — [`WebToolHandler`]
//!    runs it before calling any provider, and the provider runs it again before
//!    touching the network;
//! 2. the *resolution* half, `agent_core::seams::dns_guard::PublicResolver`
//!    (feature `dns-guard`) — it replaces the client's system lookup, so the
//!    address the socket dials is the address that was checked. The client also
//!    needs `no_proxy()`, because an `HTTP(S)_PROXY` would resolve the name
//!    itself and move the target past the gate.
//!
//! A provider that installs only the spelling half is back to v8 N1: a public
//! name that resolves to loopback reaches the network. A new provider registered
//! on this seam (for example in the dsh runtime) must carry the same two halves;
//! [`WebToolHandler`] alone judges only the spelling.
//!
//! The default build registers no provider (the family is not offered at all).
//! With `--features web` the [`HttpWeb`] provider is available: it fetches text
//! bodies through `reqwest` and answers `web_search` only when a search endpoint
//! is configured through `ARIA_WEB_SEARCH_URL` (a URL template containing
//! `{query}` / `{limit}` that returns either a JSON array of `{title,url,snippet}`
//! or an object with such an array under `results`).

use crate::{arg_str, arg_usize, family_handler, Family};
use agent_core::seams::{EgressDecision, EgressSeam, SeamError, WebSeam};
use agent_core::{Tool, ToolCall};
use serde_json::json;
use std::sync::Arc;

#[cfg(feature = "web")]
pub use http_web::HttpWeb;

pub struct WebToolHandler {
    web: Arc<dyn WebSeam>,
    /// When present, every fetch is decided **before** any request is made.
    egress: Option<Arc<dyn EgressSeam>>,
}

impl WebToolHandler {
    pub fn new(web: Arc<dyn WebSeam>) -> Self {
        Self { web, egress: None }
    }

    /// Gate fetches through the egress seam (deny-by-default policies refuse
    /// everything that was not named).
    pub fn with_egress(mut self, egress: Arc<dyn EgressSeam>) -> Self {
        self.egress = Some(egress);
        self
    }

    /// Decide one URL. A denial is fed back to the model with the policy revision
    /// so the fix ("add the host to the allowlist") is obvious.
    async fn gate(&self, url: &str) -> Result<(), SeamError> {
        let Some(egress) = &self.egress else {
            return Ok(());
        };
        let host =
            host_of(url).ok_or_else(|| SeamError::Invalid(format!("no host in URL: {url}")))?;
        let policy = egress.policy().await?;
        match policy.decide(&host) {
            EgressDecision::Allow => Ok(()),
            EgressDecision::Deny { reason } => Err(SeamError::Denied(reason)),
        }
    }
}

/// Extract the host from an `http(s)` URL without pulling in a URL crate.
pub fn host_of(url: &str) -> Option<String> {
    let (_, rest) = url.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    if authority.is_empty() {
        return None;
    }
    // Drop userinfo, then port; keep IPv6 literals as-is.
    let authority = authority
        .rsplit_once('@')
        .map(|(_, h)| h)
        .unwrap_or(authority);
    let host = if let Some(stripped) = authority.strip_prefix('[') {
        stripped.split_once(']')?.0
    } else {
        authority.split(':').next()?
    };
    if host.is_empty() {
        None
    } else {
        Some(host.to_ascii_lowercase())
    }
}

pub fn web_tools() -> Vec<Tool> {
    vec![
        Tool {
            name: "web_search".into(),
            description: "Search the public web and return ranked results.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 20 }
                },
                "required": ["query"],
                "additionalProperties": false
            }),
        },
        Tool {
            name: "web_fetch".into(),
            description: "Fetch a public http(s) URL and return its text body.".into(),
            parameters: json!({
                "type": "object",
                "properties": { "url": { "type": "string" } },
                "required": ["url"],
                "additionalProperties": false
            }),
        },
    ]
}

impl Family for WebToolHandler {
    fn prefix(&self) -> &'static str {
        "web_"
    }

    async fn dispatch(&self, call: &ToolCall, _session: &str) -> Result<String, SeamError> {
        match call.name.as_str() {
            "web_search" => {
                let query = arg_str(call, "query")?;
                let limit = arg_usize(call, "limit").unwrap_or(5).clamp(1, 20);
                let hits = self.web.search(&query, limit).await?;
                if hits.is_empty() {
                    return Ok("(no results)".into());
                }
                Ok(hits
                    .into_iter()
                    .map(|h| format!("{} — {}\n{}", h.title, h.url, h.snippet))
                    .collect::<Vec<_>>()
                    .join("\n\n"))
            }
            "web_fetch" => {
                let url = arg_str(call, "url")?;
                if !agent_core::seams::is_public_url(&url) {
                    return Err(SeamError::Denied(format!(
                        "refusing to fetch a non-public URL: {url}"
                    )));
                }
                self.gate(&url).await?;
                self.web.fetch(&url).await
            }
            other => Err(SeamError::Invalid(format!("unknown web tool: {other}"))),
        }
    }
}

family_handler!(WebToolHandler);

/// `reqwest`-backed provider (`--features web`).
///
/// Deliberately narrow: it only speaks plain HTTP(S), refuses non-public targets
/// twice (on the spelling and on what the name resolves to), re-checks every
/// redirect hop against the same gate, caps body size, and returns `Unavailable`
/// for `web_search` when no search endpoint is configured — the binary has no
/// built-in search provider, but the shipped `.env` opts into a public keyless
/// endpoint.
#[cfg(feature = "web")]
mod http_web {
    use super::*;
    use agent_core::seams::dns_guard::PublicResolver;
    use agent_core::seams::web::MAX_FETCH_BYTES;
    use agent_core::seams::{is_public_url, SeamResult, WebResult};
    use async_trait::async_trait;
    use std::time::Duration;

    /// Redirects are followed up to this many hops, with every hop re-checked.
    pub const MAX_REDIRECTS: usize = 5;
    /// Wall-clock cap for a single request.
    pub const REQUEST_TIMEOUT_SECS: u64 = 20;

    /// Environment variable holding the search URL template.
    pub const SEARCH_ENDPOINT_ENV: &str = "ARIA_WEB_SEARCH_URL";

    /// The public-target gate as a value: production passes [`is_public_url`],
    /// tests pass a stub so a loopback server can be reached (a literal address
    /// is parsed by hyper directly and never goes through the DNS resolver).
    type Gate = fn(&str) -> bool;

    /// A redirect hop that leaves the public address space. `reqwest` wraps this
    /// into its own error, which is why [`describe_error`] walks the source chain.
    #[derive(Debug)]
    struct NonPublicRedirect(reqwest::Url);

    impl std::fmt::Display for NonPublicRedirect {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(
                f,
                "refusing to follow a redirect to a non-public URL: {}",
                self.0
            )
        }
    }

    impl std::error::Error for NonPublicRedirect {}

    /// What to do with one redirect hop.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Hop {
        Follow,
        Stop,
        Refuse,
    }

    /// The budget comes first: once it is spent a hop stops the chain whether or
    /// not its target is public. Otherwise the hop is only followed while its own
    /// target passes the same gate the initial URL did — a redirect moves the
    /// target after that check.
    fn hop_decision(followed: usize, target: &str, gate: Gate) -> Hop {
        if followed >= MAX_REDIRECTS {
            Hop::Stop
        } else if gate(target) {
            Hop::Follow
        } else {
            Hop::Refuse
        }
    }

    fn redirect_policy(gate: Gate) -> reqwest::redirect::Policy {
        reqwest::redirect::Policy::custom(move |attempt| {
            // `previous()` starts with the URL that produced this redirect, so the
            // number of redirects already followed is one less than its length.
            let followed = attempt.previous().len().saturating_sub(1);
            let target = attempt.url().clone();
            match hop_decision(followed, target.as_str(), gate) {
                Hop::Follow => attempt.follow(),
                Hop::Stop => attempt.stop(),
                Hop::Refuse => attempt.error(NonPublicRedirect(target)),
            }
        })
    }

    /// A `reqwest` error plus its `source()` chain.
    ///
    /// `reqwest`'s `Display` prints the kind and the URL but never its source, so
    /// a refused redirect used to reach the model as "error following redirect
    /// for url (...)" with neither the reason nor the refused target. Every
    /// mapping site goes through this one helper (requirements §9.3).
    fn describe_error(error: &reqwest::Error) -> String {
        let mut message = error.to_string();
        let mut source = std::error::Error::source(error);
        while let Some(inner) = source {
            message.push_str(": ");
            message.push_str(&inner.to_string());
            source = inner.source();
        }
        message
    }

    /// The one mapping from a client-construction failure to a seam message.
    ///
    /// A builder only fails when the TLS backend cannot initialise, which no
    /// test can provoke; keeping the mapping in a named helper means the two
    /// constructors cannot drift and the message itself is unit-tested.
    fn client_error(error: impl std::fmt::Display) -> String {
        format!("http client: {error}")
    }

    /// Whether a `Content-Type` may be fed to the model as text.
    pub fn is_text_content_type(content_type: &str) -> bool {
        let base = content_type
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        base.starts_with("text/")
            || matches!(
                base.as_str(),
                "application/json"
                    | "application/ld+json"
                    | "application/xml"
                    | "application/xhtml+xml"
            )
    }

    /// Expand the configured template, percent-encoding the query.
    ///
    /// Returns `None` when the template lacks a `{query}` placeholder; a missing
    /// `{limit}` is fine (the endpoint keeps its own default).
    pub fn search_url(endpoint: &str, query: &str, limit: usize) -> Option<String> {
        if !endpoint.contains("{query}") {
            return None;
        }
        let encoded = percent_encode(query);
        Some(
            endpoint
                .replace("{query}", &encoded)
                .replace("{limit}", &limit.to_string()),
        )
    }

    /// Minimal RFC 3986 unreserved-set encoding (no extra dependency).
    fn percent_encode(raw: &str) -> String {
        let mut out = String::with_capacity(raw.len());
        for byte in raw.as_bytes() {
            let c = *byte as char;
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '~') {
                out.push(c);
            } else {
                out.push_str(&format!("%{byte:02X}"));
            }
        }
        out
    }

    /// Accept both the original top-level array and the common `{results:[...]}`
    /// envelope used by keyless public search APIs (the shipped Scaff default).
    fn parse_search_hits(body: &str) -> SeamResult<Vec<WebResult>> {
        let value: serde_json::Value = serde_json::from_str(body)
            .map_err(|e| SeamError::Invalid(format!("search response is not JSON: {e}")))?;
        let hits = match value {
            serde_json::Value::Array(hits) => hits,
            serde_json::Value::Object(mut object) => match object.remove("results") {
                Some(serde_json::Value::Array(hits)) => hits,
                _ => {
                    return Err(SeamError::Invalid(
                        "search response must be an array or an object with a `results` array"
                            .into(),
                    ))
                }
            },
            _ => {
                return Err(SeamError::Invalid(
                    "search response must be an array or an object with a `results` array".into(),
                ))
            }
        };
        hits.into_iter()
            .map(|hit| {
                serde_json::from_value(hit)
                    .map_err(|e| SeamError::Invalid(format!("invalid search hit: {e}")))
            })
            .collect()
    }

    /// HTTP provider used when the `web` feature is enabled.
    pub struct HttpWeb {
        client: reqwest::Client,
        search_endpoint: Option<String>,
        gate: Gate,
    }

    impl HttpWeb {
        /// Build from the environment ([`SEARCH_ENDPOINT_ENV`]).
        pub fn from_env() -> Result<Self, SeamError> {
            Self::new(std::env::var(SEARCH_ENDPOINT_ENV).ok())
        }

        pub fn new(search_endpoint: Option<String>) -> Result<Self, SeamError> {
            Self::build(search_endpoint, is_public_url, || {
                reqwest::Client::builder()
                    .redirect(redirect_policy(is_public_url))
                    // Resolution-time half of the gate: the address hyper dials is
                    // the one this resolver returned, so a public name pointing at
                    // an internal address never reaches the network.
                    .dns_resolver(Arc::new(PublicResolver::public_only()))
                    // An `HTTP(S)_PROXY` would hand the URL to the proxy to
                    // resolve, which is exactly the check being made here.
                    .no_proxy()
                    .timeout(Duration::from_secs(REQUEST_TIMEOUT_SECS))
                    .user_agent(concat!("aria-agent/", env!("CARGO_PKG_VERSION")))
                    .build()
                    .map_err(client_error)
            })
        }
        /// Build with an explicit gate and client constructor.
        ///
        /// Split out (like `HttpPushNotifier::build`) so the error mapping is one
        /// exercised line, and so a test can hand in a client that talks to a
        /// loopback stub the public gate would refuse.
        pub(crate) fn build(
            search_endpoint: Option<String>,
            gate: Gate,
            make: impl FnOnce() -> Result<reqwest::Client, String>,
        ) -> Result<Self, SeamError> {
            let client = make().map_err(SeamError::Io)?;
            let endpoint = search_endpoint
                .map(|e| e.trim().to_string())
                .filter(|e| !e.is_empty());
            Ok(Self {
                client,
                search_endpoint: endpoint,
                gate,
            })
        }

        /// A client that lets the test's loopback stub through. `#[cfg(test)]`
        /// only, so no public knob weakens the production gate.
        #[cfg(test)]
        fn for_tests(search_endpoint: Option<String>) -> Self {
            let gate: Gate = |_| true;
            Self::build(search_endpoint, gate, || {
                reqwest::Client::builder()
                    .redirect(redirect_policy(gate))
                    .timeout(Duration::from_secs(REQUEST_TIMEOUT_SECS))
                    .build()
                    .map_err(client_error)
            })
            .expect("test client")
        }

        pub fn search_endpoint(&self) -> Option<&str> {
            self.search_endpoint.as_deref()
        }

        /// Read at most [`MAX_FETCH_BYTES`], aborting as soon as the cap is hit.
        async fn read_capped(&self, mut resp: reqwest::Response, url: &str) -> SeamResult<String> {
            let mut body: Vec<u8> = Vec::new();
            while let Some(chunk) = resp
                .chunk()
                .await
                .map_err(|e| SeamError::Io(format!("fetch {url}: {}", describe_error(&e))))?
            {
                if body.len() + chunk.len() > MAX_FETCH_BYTES {
                    return Err(SeamError::Invalid(format!(
                        "response body exceeds {MAX_FETCH_BYTES} bytes: {url}"
                    )));
                }
                body.extend_from_slice(&chunk);
            }
            Ok(String::from_utf8_lossy(&body).to_string())
        }
    }

    #[async_trait]
    impl WebSeam for HttpWeb {
        async fn search(&self, query: &str, limit: usize) -> SeamResult<Vec<WebResult>> {
            let endpoint = self.search_endpoint.as_deref().ok_or_else(|| {
                SeamError::Unavailable(format!(
                    "no web search endpoint is configured (set {SEARCH_ENDPOINT_ENV})"
                ))
            })?;
            let url = search_url(endpoint, query, limit).ok_or_else(|| {
                SeamError::Invalid(format!(
                    "search endpoint must contain a `{{query}}` placeholder: {endpoint}"
                ))
            })?;
            if !(self.gate)(&url) {
                return Err(SeamError::Denied(format!(
                    "refusing to call a non-public search endpoint: {url}"
                )));
            }
            let resp =
                self.client.get(&url).send().await.map_err(|e| {
                    SeamError::Io(format!("search {query}: {}", describe_error(&e)))
                })?;
            if !resp.status().is_success() {
                return Err(SeamError::Io(format!(
                    "search {query}: HTTP {}",
                    resp.status()
                )));
            }
            let body = self.read_capped(resp, &url).await?;
            let hits = parse_search_hits(&body)?;
            Ok(hits.into_iter().take(limit.max(1)).collect())
        }

        async fn fetch(&self, url: &str) -> SeamResult<String> {
            if !(self.gate)(url) {
                return Err(SeamError::Denied(format!(
                    "refusing to fetch a non-public URL: {url}"
                )));
            }
            let resp = self
                .client
                .get(url)
                .send()
                .await
                .map_err(|e| SeamError::Io(format!("fetch {url}: {}", describe_error(&e))))?;
            if !resp.status().is_success() {
                return Err(SeamError::Io(format!(
                    "fetch {url}: HTTP {}",
                    resp.status()
                )));
            }
            let content_type = resp
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_string();
            if !is_text_content_type(&content_type) {
                return Err(SeamError::Unsupported(format!(
                    "refusing non-text content-type `{content_type}` from {url}"
                )));
            }
            self.read_capped(resp, url).await
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn text_content_types_are_whitelisted() {
            for ok in [
                "text/html",
                "text/plain; charset=utf-8",
                "application/json",
                "application/xhtml+xml",
            ] {
                assert!(is_text_content_type(ok), "{ok}");
            }
            for bad in [
                "image/png",
                "application/pdf",
                "application/octet-stream",
                "",
            ] {
                assert!(!is_text_content_type(bad), "{bad}");
            }
        }

        #[test]
        fn client_construction_failures_name_the_client() {
            assert_eq!(client_error("tls backend"), "http client: tls backend");
            assert_eq!(
                client_error(std::io::Error::other("boom")),
                "http client: boom"
            );
        }

        #[test]
        fn search_template_expands_and_encodes() {
            let url = search_url(
                "https://search.example.com/q?q={query}&n={limit}",
                "rust async",
                3,
            )
            .expect("template with placeholder");
            assert_eq!(url, "https://search.example.com/q?q=rust%20async&n=3");
            assert!(search_url("https://search.example.com/q", "x", 3).is_none());
        }

        #[test]
        fn search_accepts_arrays_and_results_envelopes() {
            let array = r#"[{"title":"a","url":"https://a.example","snippet":"s1"}]"#;
            let hits = parse_search_hits(array).expect("top-level array");
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0].title, "a");

            let wrapped = r#"{"query":"q","results":[{"title":"b","url":"https://b.example","snippet":"s2"}]}"#;
            let hits = parse_search_hits(wrapped).expect("results envelope");
            assert_eq!(hits[0].url, "https://b.example");
            assert_eq!(hits[0].snippet, "s2");
        }

        #[test]
        fn search_rejects_unusable_response_shapes() {
            for body in [
                "not json",
                "42",
                r#"{"query":"q"}"#,
                r#"{"results":{}}"#,
                r#"[{"title":"x"}]"#,
            ] {
                assert!(
                    matches!(parse_search_hits(body), Err(SeamError::Invalid(_))),
                    "{body}"
                );
            }
        }

        #[tokio::test]
        async fn search_without_endpoint_is_unavailable() {
            let web = HttpWeb::new(None).unwrap();
            assert!(web.search_endpoint().is_none());
            assert!(matches!(
                web.search("q", 3).await,
                Err(SeamError::Unavailable(_))
            ));
            let web = HttpWeb::new(Some("   ".into())).unwrap();
            assert!(web.search_endpoint().is_none(), "blank endpoint is unset");
        }

        #[tokio::test]
        async fn internal_targets_are_refused_before_any_request() {
            let web = HttpWeb::new(Some("https://127.0.0.1/search?q={query}".into())).unwrap();
            assert!(matches!(
                web.search("q", 1).await,
                Err(SeamError::Denied(_))
            ));
            assert!(matches!(
                web.fetch("http://169.254.169.254/latest").await,
                Err(SeamError::Denied(_))
            ));
        }

        #[test]
        fn redirects_are_rechecked_on_every_hop() {
            let gated: Gate = is_public_url;
            assert_eq!(hop_decision(0, "https://example.com/x", gated), Hop::Follow);
            assert_eq!(hop_decision(0, "http://127.0.0.1/", gated), Hop::Refuse);
            assert_eq!(
                hop_decision(0, "http://[::ffff:127.0.0.1]/", gated),
                Hop::Refuse
            );
            // The budget is decided first: a hop at the limit stops the chain
            // whether or not its target is public, and never follows it.
            assert_eq!(
                hop_decision(MAX_REDIRECTS, "https://example.com/x", gated),
                Hop::Stop
            );
            assert_eq!(
                hop_decision(MAX_REDIRECTS, "http://127.0.0.1/", gated),
                Hop::Stop
            );
            assert_eq!(
                hop_decision(MAX_REDIRECTS - 1, "http://10.0.0.1/", gated),
                Hop::Refuse
            );
            // The permissive gate is a test seam, not a production path.
            assert_eq!(hop_decision(0, "http://127.0.0.1/", |_| true), Hop::Follow);
        }

        #[tokio::test]
        async fn a_template_without_placeholder_is_invalid() {
            let web = HttpWeb::new(Some("https://search.example.com/q".into())).unwrap();
            assert!(matches!(
                web.search("q", 1).await,
                Err(SeamError::Invalid(_))
            ));
        }

        // ---- real requests against a loopback stub -------------------------
        //
        // A literal address is parsed by hyper and never reaches the resolver, so
        // a test client whose `gate` accepts everything can talk to this server
        // while production still refuses the same URL lexically.

        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        /// A loopback HTTP server that answers `requests` connections with the
        /// bytes `respond` produces for each, then stops.
        async fn stub_server(
            requests: usize,
            respond: impl Fn(usize) -> Vec<u8> + Send + Sync + 'static,
        ) -> String {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind");
            let base = format!("http://{}", listener.local_addr().expect("address"));
            tokio::spawn(async move {
                for index in 0..requests {
                    let (mut socket, _) = listener.accept().await.expect("accept");
                    let mut head = Vec::new();
                    let mut byte = [0u8; 1];
                    while !head.ends_with(b"\r\n\r\n") {
                        socket.read_exact(&mut byte).await.expect("request head");
                        head.push(byte[0]);
                    }
                    socket.write_all(&respond(index)).await.expect("response");
                    socket.shutdown().await.expect("close");
                }
            });
            base
        }

        fn http_response(head: &str, body: &[u8]) -> Vec<u8> {
            let mut out = format!(
                "HTTP/1.1 {head}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .into_bytes();
            out.extend_from_slice(body);
            out
        }

        /// An address nothing listens on: bind, read it, then drop the listener.
        fn closed_port() -> String {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
            let address = listener.local_addr().expect("address");
            drop(listener);
            format!("http://{address}")
        }

        #[tokio::test]
        async fn fetch_returns_a_text_body() {
            let base = stub_server(1, |_| {
                http_response("200 OK\r\nContent-Type: text/plain", b"hello web")
            })
            .await;
            let web = HttpWeb::for_tests(None);
            assert_eq!(
                web.fetch(&format!("{base}/page")).await.unwrap(),
                "hello web"
            );
        }

        #[tokio::test]
        async fn fetch_reports_a_non_success_status() {
            let base = stub_server(1, |_| {
                http_response(
                    "500 Internal Server Error\r\nContent-Type: text/plain",
                    b"nope",
                )
            })
            .await;
            let web = HttpWeb::for_tests(None);
            let error = web.fetch(&format!("{base}/boom")).await.unwrap_err();
            assert!(
                matches!(error, SeamError::Io(ref message) if message.contains("HTTP 500")),
                "{error:?}"
            );
        }

        #[tokio::test]
        async fn fetch_refuses_a_non_text_content_type() {
            let base = stub_server(1, |_| {
                http_response("200 OK\r\nContent-Type: image/png", b"\x89PNG")
            })
            .await;
            let web = HttpWeb::for_tests(None);
            let error = web.fetch(&format!("{base}/logo.png")).await.unwrap_err();
            assert!(matches!(error, SeamError::Unsupported(_)), "{error:?}");
        }

        #[tokio::test]
        async fn fetch_refuses_a_body_over_the_cap() {
            let oversized = vec![b'x'; MAX_FETCH_BYTES + 1];
            let base = stub_server(1, move |_| {
                http_response("200 OK\r\nContent-Type: text/plain", &oversized)
            })
            .await;
            let web = HttpWeb::for_tests(None);
            let error = web.fetch(&format!("{base}/big")).await.unwrap_err();
            assert!(matches!(error, SeamError::Invalid(_)), "{error:?}");
        }

        #[tokio::test]
        async fn fetch_reports_a_transport_failure() {
            let web = HttpWeb::for_tests(None);
            let error = web
                .fetch(&format!("{}/x", closed_port()))
                .await
                .unwrap_err();
            assert!(matches!(error, SeamError::Io(_)), "{error:?}");
        }

        #[tokio::test]
        async fn a_body_that_stops_mid_stream_is_reported() {
            let base = stub_server(1, |_| {
                b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 100\r\n\
                  Connection: close\r\n\r\nshort"
                    .to_vec()
            })
            .await;
            let web = HttpWeb::for_tests(None);
            let error = web.fetch(&format!("{base}/short")).await.unwrap_err();
            assert!(matches!(error, SeamError::Io(_)), "{error:?}");
        }

        /// The reason a redirect was refused has to reach the model: `reqwest`'s
        /// own `Display` prints the kind and the URL but never the source, which
        /// is what made this invisible in v8 (N2).
        #[tokio::test]
        async fn a_refused_redirect_names_the_reason_and_the_target() {
            let base = stub_server(1, |_| {
                http_response("302 Found\r\nLocation: http://127.0.0.1:9/secret", b"")
            })
            .await;
            let client = reqwest::Client::builder()
                .redirect(redirect_policy(is_public_url))
                .build()
                .expect("client");
            let error = client
                .get(format!("{base}/redirect"))
                .send()
                .await
                .expect_err("the hop is refused");
            let message = describe_error(&error);
            assert!(message.contains("non-public"), "{message}");
            assert!(message.contains("http://127.0.0.1:9/secret"), "{message}");
        }

        #[tokio::test]
        async fn redirects_to_a_public_target_are_followed() {
            let base = stub_server(2, |index| {
                if index == 0 {
                    http_response("302 Found\r\nLocation: /next", b"")
                } else {
                    http_response("200 OK\r\nContent-Type: text/plain", b"after")
                }
            })
            .await;
            let web = HttpWeb::for_tests(None);
            assert_eq!(web.fetch(&format!("{base}/start")).await.unwrap(), "after");
        }

        #[tokio::test]
        async fn the_redirect_budget_stops_the_chain() {
            // The entry request plus MAX_REDIRECTS followed hops; the next 302 is
            // returned as-is, so `fetch` reports the 3xx status instead of
            // following it.
            let base = stub_server(MAX_REDIRECTS + 1, |_| {
                http_response("302 Found\r\nLocation: /again", b"")
            })
            .await;
            let web = HttpWeb::for_tests(None);
            let error = web.fetch(&format!("{base}/loop")).await.unwrap_err();
            assert!(
                matches!(error, SeamError::Io(ref message) if message.contains("HTTP 302")),
                "{error:?}"
            );
        }

        #[tokio::test]
        async fn search_renders_the_configured_hits() {
            let base = stub_server(1, |_| {
                http_response(
                    "200 OK\r\nContent-Type: application/json",
                    br#"[{"title":"a","url":"https://a.example","snippet":"s1"},
                         {"title":"b","url":"https://b.example","snippet":"s2"}]"#,
                )
            })
            .await;
            let web = HttpWeb::for_tests(Some(format!("{base}/search?q={{query}}&n={{limit}}")));
            let hits = web.search("rust async", 1).await.unwrap();
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0].title, "a");
        }

        #[tokio::test]
        async fn search_renders_a_results_wrapped_response() {
            let base = stub_server(1, |_| {
                http_response(
                    "200 OK\r\nContent-Type: application/json",
                    br#"{"query":"rust async","count":1,"results":[
                         {"title":"wrapped","url":"https://wrapped.example","snippet":"s3"}]}"#,
                )
            })
            .await;
            let web = HttpWeb::for_tests(Some(format!("{base}/search?q={{query}}&num={{limit}}")));
            let hits = web.search("rust async", 3).await.unwrap();
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0].title, "wrapped");
            assert_eq!(hits[0].url, "https://wrapped.example");
            assert_eq!(hits[0].snippet, "s3");
        }

        #[tokio::test]
        async fn search_reports_a_wrapper_without_results() {
            let base = stub_server(1, |_| {
                http_response(
                    "200 OK\r\nContent-Type: application/json",
                    br#"{"query":"q","error":"rate limited"}"#,
                )
            })
            .await;
            let web = HttpWeb::for_tests(Some(format!("{base}/search?q={{query}}")));
            let error = web.search("q", 1).await.unwrap_err();
            assert!(matches!(error, SeamError::Invalid(_)), "{error:?}");
        }

        #[tokio::test]
        async fn search_reports_a_non_json_body() {
            let base = stub_server(1, |_| {
                http_response("200 OK\r\nContent-Type: text/plain", b"not json")
            })
            .await;
            let web = HttpWeb::for_tests(Some(format!("{base}/search?q={{query}}")));
            let error = web.search("q", 1).await.unwrap_err();
            assert!(matches!(error, SeamError::Invalid(_)), "{error:?}");
        }

        #[tokio::test]
        async fn search_reports_a_non_success_status() {
            let base = stub_server(1, |_| {
                http_response("503 Service Unavailable\r\nContent-Type: text/plain", b"")
            })
            .await;
            let web = HttpWeb::for_tests(Some(format!("{base}/search?q={{query}}")));
            let error = web.search("q", 1).await.unwrap_err();
            assert!(
                matches!(error, SeamError::Io(ref message) if message.contains("HTTP 503")),
                "{error:?}"
            );
        }

        #[tokio::test]
        async fn search_reports_a_transport_failure() {
            let web = HttpWeb::for_tests(Some(format!("{}/search?q={{query}}", closed_port())));
            let error = web.search("q", 1).await.unwrap_err();
            assert!(matches!(error, SeamError::Io(_)), "{error:?}");
        }

        #[test]
        fn a_client_that_cannot_be_built_is_reported() {
            let error = HttpWeb::build(None, is_public_url, || Err("no usable TLS backend".into()))
                .err()
                .expect("a failed build must be reported");
            assert!(
                matches!(error, SeamError::Io(ref message) if message == "no usable TLS backend"),
                "{error:?}"
            );
        }

        #[tokio::test]
        async fn from_env_reads_the_search_endpoint() {
            std::env::set_var(
                SEARCH_ENDPOINT_ENV,
                "https://search.example.com/q?q={query}",
            );
            let endpoint = HttpWeb::from_env()
                .expect("client")
                .search_endpoint()
                .map(str::to_string);
            // No global state survives the test, not even on the assertion path.
            std::env::remove_var(SEARCH_ENDPOINT_ENV);
            assert_eq!(
                endpoint.as_deref(),
                Some("https://search.example.com/q?q={query}")
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_core::seams::{NoWeb, WebResult};
    use agent_core::ToolHandler;
    use async_trait::async_trait;

    struct Fixed;

    #[async_trait]
    impl WebSeam for Fixed {
        async fn search(&self, query: &str, limit: usize) -> Result<Vec<WebResult>, SeamError> {
            Ok(vec![WebResult {
                title: format!("hit for {query} ({limit})"),
                url: "https://example.com".into(),
                snippet: "snippet".into(),
            }])
        }

        async fn fetch(&self, url: &str) -> Result<String, SeamError> {
            Ok(format!("body of {url}"))
        }
    }

    async fn run(
        h: &WebToolHandler,
        name: &str,
        args: serde_json::Value,
    ) -> agent_core::ToolResult {
        h.run(
            &ToolCall {
                id: "c".into(),
                name: name.into(),
                arguments: args,
            },
            &agent_core::in_memory_context(),
            "s",
        )
        .await
    }

    struct Empty;

    #[async_trait]
    impl WebSeam for Empty {
        async fn search(&self, _query: &str, _limit: usize) -> Result<Vec<WebResult>, SeamError> {
            Ok(Vec::new())
        }
        async fn fetch(&self, _url: &str) -> Result<String, SeamError> {
            Ok(String::new())
        }
    }

    #[test]
    fn hosts_are_extracted_without_a_url_crate() {
        assert_eq!(
            host_of("https://api.example.com/v1?q=1").as_deref(),
            Some("api.example.com")
        );
        assert_eq!(
            host_of("http://user@A.Example.com:8080/x").as_deref(),
            Some("a.example.com")
        );
        assert_eq!(host_of("http://[::1]:80/x").as_deref(), Some("::1"));
        assert_eq!(host_of("nonsense"), None);
        assert_eq!(host_of("https://"), None);
        // Userinfo followed by an empty host and a port: nothing is left to name.
        assert_eq!(host_of("http://user@:8080/x"), None);
    }

    struct FixedPolicy(agent_core::seams::EgressPolicy);

    #[async_trait]
    impl agent_core::seams::EgressSeam for FixedPolicy {
        async fn policy(&self) -> Result<agent_core::seams::EgressPolicy, SeamError> {
            Ok(self.0.clone())
        }
    }

    fn policy(
        mode: agent_core::seams::EgressMode,
        allow: &[&str],
    ) -> agent_core::seams::EgressPolicy {
        agent_core::seams::EgressPolicy::new(
            3,
            mode,
            allow
                .iter()
                .map(|h| agent_core::seams::HostPattern::parse(h).unwrap())
                .collect(),
            Vec::new(),
        )
    }

    #[tokio::test]
    async fn egress_denials_happen_before_the_provider_is_called() {
        let handler = WebToolHandler::new(Arc::new(Fixed)).with_egress(Arc::new(FixedPolicy(
            policy(agent_core::seams::EgressMode::DenyAll, &[]),
        )));
        let denied = run(
            &handler,
            "web_fetch",
            json!({"url": "https://example.com/x"}),
        )
        .await;
        assert!(denied.is_error);
        assert!(denied.content.contains("denied"), "{}", denied.content);
        assert!(
            denied.content.contains("deny-by-default"),
            "{}",
            denied.content
        );

        let allowed = WebToolHandler::new(Arc::new(Fixed)).with_egress(Arc::new(FixedPolicy(
            policy(agent_core::seams::EgressMode::Allowlist, &["example.com"]),
        )));
        let ok = run(
            &allowed,
            "web_fetch",
            json!({"url": "https://example.com/x"}),
        )
        .await;
        assert!(!ok.is_error, "{}", ok.content);
        assert!(ok.content.contains("body of"));

        // A host outside the allowlist is refused.
        let other = run(&allowed, "web_fetch", json!({"url": "https://other.com/x"})).await;
        assert!(other.is_error);
        assert!(
            other.content.contains("not on the egress allowlist"),
            "{}",
            other.content
        );
    }

    #[test]
    fn prefix_matches_the_web_family() {
        let h = WebToolHandler::new(Arc::new(Fixed));
        assert!(h.handles("web_search"));
        assert!(!h.handles("other"));
    }

    #[tokio::test]
    async fn no_provider_is_fail_closed() {
        let h = WebToolHandler::new(Arc::new(NoWeb));
        let res = run(&h, "web_search", json!({"query": "rust"})).await;
        assert!(res.is_error);
        assert!(res.content.contains("unavailable"), "{}", res.content);
    }

    #[tokio::test]
    async fn empty_search_results_are_reported_plainly() {
        let h = WebToolHandler::new(Arc::new(Empty));
        let res = run(&h, "web_search", json!({"query": "rust"})).await;
        assert!(!res.is_error);
        assert_eq!(res.content, "(no results)");
        assert_eq!(Empty.fetch("https://example.test").await.unwrap(), "");
    }

    #[tokio::test]
    async fn search_renders_and_fetch_guards_ssrf() {
        let h = WebToolHandler::new(Arc::new(Fixed));
        let listed = run(&h, "web_search", json!({"query": "rust", "limit": 3})).await;
        assert!(
            listed.content.contains("hit for rust (3)"),
            "{}",
            listed.content
        );
        assert!(listed.content.contains("https://example.com"));
        let fetched = run(&h, "web_fetch", json!({"url": "https://example.com/x"})).await;
        assert!(fetched.content.contains("body of"));
        for bad in ["http://169.254.169.254/latest", "file:///etc/passwd"] {
            let denied = run(&h, "web_fetch", json!({"url": bad})).await;
            assert!(denied.is_error, "{bad}");
            assert!(denied.content.contains("denied"), "{}", denied.content);
        }
        assert!(run(&h, "web_fetch", json!({})).await.is_error);
        assert!(run(&h, "web_nope", json!({})).await.is_error);
    }
}
