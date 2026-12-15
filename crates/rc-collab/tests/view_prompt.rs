//! End-to-end: a host runtime and a remote client over real TCP. A prompt sent
//! from the client drives the host's agent; both sides observe the same
//! `UserPrompt` / `Text` / `Outcome` stream, and the host persists the turn with
//! the client's authorship.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use rc_collab::{connect, serve, CollabConfig, SessionMeta};
use rc_core::{
    AgentLoop, Author, EventSink, FinalizedToolCall, FinishReason, Model, ModelError, ModelRequest,
    ModelResponse, PermissionChecker, Session, ToolRegistry, Turn,
};
use rc_rt::{AgentEvent, EventStream, Runtime, RuntimeApi, UserAction};

struct MockModel {
    reply: String,
}

#[async_trait]
impl Model for MockModel {
    async fn complete(
        &self,
        _req: ModelRequest,
        sink: &dyn EventSink,
    ) -> Result<ModelResponse, ModelError> {
        sink.on_text(&self.reply);
        Ok(ModelResponse {
            retries: 0,
            text: self.reply.clone(),
            reasoning: None,
            tool_calls: Vec::<FinalizedToolCall>::new(),
            finish_reason: FinishReason::Stop,
            usage: None,
        })
    }
}

fn perm() -> Arc<dyn PermissionChecker> {
    Arc::new(rc_core::AllowAllChecker)
}

/// Drain events until `pred` matches, or panic after `secs`.
async fn wait_for(
    stream: &mut EventStream,
    label: &str,
    secs: u64,
    pred: impl Fn(&AgentEvent) -> bool,
) -> AgentEvent {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(secs);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        match tokio::time::timeout(remaining, stream.recv()).await {
            Ok(Some(Ok(event))) if pred(&event) => return event,
            Ok(Some(Ok(_))) | Ok(Some(Err(_))) => continue,
            Ok(None) => panic!("[{label}] event stream closed before the awaited event"),
            Err(_) => panic!("[{label}] timed out waiting for the awaited event"),
        }
    }
}

#[tokio::test]
async fn client_prompt_drives_host_and_both_streams_agree() {
    let dir = tempfile::tempdir().unwrap();
    let session_path = dir.path().join("session-test.jsonl");

    let session = Session::new(
        "session-test".into(),
        dir.path().to_path_buf(),
        "mock".into(),
    );
    let store = rc_rt::SessionStore::create_lazy(session_path.clone(), &session).unwrap();
    let agent: Arc<AgentLoop> = Arc::new(AgentLoop::new(
        Arc::new(MockModel {
            reply: "hi from host".into(),
        }),
        Arc::new(ToolRegistry::new(Vec::new())),
        perm(),
    ));
    let runtime = Runtime::new(agent, session, Some(store));
    let mut host_stream = runtime.subscribe();

    let meta = SessionMeta {
        session_id: "session-test".into(),
        model: "mock".into(),
        initial_mode: rc_core::AgentMode::Default,
        cwd: dir.path().display().to_string(),
        node: "host-node".into(),
        session_path: Some(session_path.clone()),
    };
    let server = serve(
        CollabConfig {
            bind: "127.0.0.1:0".into(),
            token: "secret".into(),
            node: "host-node".into(),
        },
        meta,
        runtime.control(),
    )
    .await
    .unwrap();

    let addr = format!("127.0.0.1:{}", server.local_addr.port());
    let client = connect(&addr, "secret", "client-node").await.unwrap();
    let mut client_stream = client.runtime.subscribe();

    // The client sends a prompt; the host runs the turn.
    let sent = client.runtime.try_action(UserAction::RemoteSubmit {
        prompt: "hello from the client".into(),
        author: Author {
            node: "client-node".into(),
            label: None,
        },
    });
    assert!(sent, "the client runtime accepted the action");

    // Both sides see the prompt echoed with the client's authorship.
    for (stream, label) in [(&mut host_stream, "host"), (&mut client_stream, "client")] {
        let ev = wait_for(stream, label, 5, |e| {
            matches!(e, AgentEvent::UserPrompt { author: Some(a), .. } if a.node == "client-node")
        })
        .await;
        assert!(
            matches!(&ev, AgentEvent::UserPrompt { content, .. } if &**content == "hello from the client")
        );
    }

    // Both sides see the host's streamed reply and a clean outcome.
    for (stream, label) in [(&mut host_stream, "host"), (&mut client_stream, "client")] {
        wait_for(
            stream,
            label,
            5,
            |e| matches!(e, AgentEvent::Text(t) if t.contains("hi from host")),
        )
        .await;
        wait_for(stream, label, 5, |e| {
            matches!(e, AgentEvent::Outcome(rc_core::LoopOutcome::Stop))
        })
        .await;
    }

    // The host persisted the prompt with authorship.
    let reloaded = rc_session::load(&session_path).unwrap();
    let authored = reloaded.messages.iter().any(|turn| {
        matches!(turn, Turn::User { author: Some(a), content, .. }
            if a.node == "client-node" && &**content == "hello from the client")
    });
    assert!(
        authored,
        "the persisted user turn carries the client's author"
    );

    server.abort();
}
