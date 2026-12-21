//! `HubMcp` must reach agenthub directly, never through a deployment-wide proxy.
//!
//! This is an integration test — its own process — because it sets `HTTP_PROXY`:
//! the variable is process-global, and a unit test inside the library would race
//! every other test that builds a client in that same process. `no_proxy()` is
//! what the A2A push client and the `web` provider already do; without it the
//! bridge hands the agenthub URL — and the MCP arguments it carries — to
//! whatever proxy the environment names, which also resolves the name itself,
//! so `host.docker.internal` becomes unreachable from the very deployment that
//! configured it.

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};

use agent_core::seams::PermissionPreset;
use aria_agent_cloud::hub_mcp::{HubMcp, HubMcpConfig};

const TOOLS: &str =
    r#"{"tools":[{"name":"graph_stats","description":"stats","inputSchema":{"type":"object"}}]}"#;

/// A loopback HTTP stub that records the request target of every request it
/// serves, so a proxy hit and a direct hit are told apart by which stub saw it.
struct Stub {
    base: String,
    targets: Arc<Mutex<Vec<String>>>,
}

fn stub() -> Stub {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind the stub");
    let addr = listener.local_addr().expect("stub address");
    let targets = Arc::new(Mutex::new(Vec::new()));
    let seen = targets.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { return };
            serve(stream, &seen);
        }
    });
    Stub {
        base: format!("http://{addr}"),
        targets,
    }
}

fn serve(stream: TcpStream, seen: &Mutex<Vec<String>>) {
    let mut writer = stream.try_clone().expect("clone the socket");
    let mut reader = BufReader::new(stream);
    let mut request = String::new();
    if reader.read_line(&mut request).unwrap_or(0) == 0 {
        return;
    }
    let target = request.split_whitespace().nth(1).unwrap_or_default();
    if let Ok(mut seen) = seen.lock() {
        seen.push(target.to_string());
    }
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header).unwrap_or(0) == 0 || header.trim().is_empty() {
            break;
        }
    }
    let response = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\
         connection: close\r\n\r\n{TOOLS}",
        TOOLS.len()
    );
    let _ = writer.write_all(response.as_bytes());
    let _ = writer.flush();
}

#[tokio::test]
async fn a_proxy_in_the_environment_does_not_capture_the_hub_client() {
    let direct = stub();
    let proxy = stub();
    std::env::set_var("HTTP_PROXY", &proxy.base);
    std::env::set_var("http_proxy", &proxy.base);
    std::env::set_var("ALL_PROXY", &proxy.base);
    std::env::remove_var("NO_PROXY");
    std::env::remove_var("no_proxy");

    let hub = HubMcp::new(HubMcpConfig {
        base_url: direct.base.clone(),
        timeout_ms: 5000,
        ..HubMcpConfig::default()
    });
    let (tools, _) = hub
        .specs(&["agentmem".into()], None, PermissionPreset::ReadOnly, "s1")
        .await;

    assert_eq!(
        tools.len(),
        1,
        "the bridge must still list agenthub's tools"
    );
    assert_eq!(
        direct.targets.lock().unwrap().clone(),
        vec![
            "/api/resources?kind=mcp".to_string(),
            "/api/resources/agentmem/mcp/tools".to_string(),
        ],
        "every agenthub request must go straight to agenthub"
    );
    let proxied = proxy.targets.lock().unwrap().clone();
    assert!(
        proxied.is_empty(),
        "a proxy must never see the agenthub URL: {proxied:?}"
    );
}
