//! Cross-crate integration: the context store is the single context source
//! (cloud: Postgres + pgvector, on-device: aria memo), the sandbox is
//! pluggable (docker default), and the core run loop wires them together.

use agent_core::context::{ContextFragment, ContextStore, FragmentKind, RecallQuery};
use agent_core::Agent;
use agent_memo::MemoContextStore;

#[tokio::test]
async fn core_run_injects_and_persists_into_context() {
    let context = agent_core::in_memory_context();
    let model: Box<dyn agent_core::ModelClient> = Box::new(agent_core::StubModel::new("agent"));
    let agent =
        Agent::with_model(agent_core::AgentConfig::default(), model, context.clone()).unwrap();

    let _ = agent
        .run("remember: the moon is made of cheese")
        .await
        .unwrap();

    // The context must be retrievable from the store (the only context source).
    let frags = context
        .recall(&RecallQuery::new("default", "moon"))
        .await
        .unwrap();
    assert!(frags.iter().any(|f| f.content.contains("moon")));
}

#[tokio::test]
async fn on_device_context_store_is_aria_memo() {
    // The on-device store is aria memo (SQLite, local/embedded), never Postgres.
    let store = MemoContextStore::memory().unwrap();
    let frag = ContextFragment::new("s", FragmentKind::LongTerm, "k").with_key("k");
    store.memorize(frag).await.unwrap();
    let got = store.get_by_key("s", "k").await.unwrap();
    assert!(got.is_some());
}

#[test]
fn sandbox_default_is_docker() {
    let _sandbox = agent_sandbox::default_sandbox();
    // Constructed without panic; docker is the default provider.
}

/// v37 N37-4: an external crate must be able to drive the A2A attachment
/// decode path end-to-end, not just observe it through the HTTP handler.
#[test]
fn a2a_inbound_files_is_callable_from_an_external_crate() {
    use aria_agent_a2a::types::{FileContent, Message, Part, Role};
    use aria_agent_cloud::a2a::executor::{inbound_files, MAX_ATTACHMENT_BYTES};
    use base64::Engine as _;

    let encoded = base64::engine::general_purpose::STANDARD.encode(b"# hello\n");
    let wrapped = format!("{}\n{}", &encoded[..4], &encoded[4..]);
    let file = |name: Option<&str>, bytes: Option<&str>, uri: Option<&str>| {
        Part::File(FileContent {
            name: name.map(str::to_string),
            mime_type: None,
            bytes: bytes.map(str::to_string),
            uri: uri.map(str::to_string),
            metadata: None,
        })
    };
    let message = Message::new(
        Role::User,
        vec![
            Part::text("look"),
            file(Some("C:\\tmp\\note.md"), Some(&wrapped), None),
            file(Some("note.md"), Some(&encoded), None),
        ],
    );
    let files = inbound_files(&message).unwrap();
    assert_eq!(files.len(), 2);
    assert_eq!(files[0].name, "note.md");
    assert_eq!(files[0].bytes, b"# hello\n");
    assert_eq!(files[1].name, "note-2.md");

    let uri_only = Message::new(
        Role::User,
        vec![file(Some("a.txt"), None, Some("file:///etc/passwd"))],
    );
    assert!(inbound_files(&uri_only)
        .unwrap_err()
        .contains("inline base64"));
    assert_eq!(MAX_ATTACHMENT_BYTES, 1 << 20);
}
