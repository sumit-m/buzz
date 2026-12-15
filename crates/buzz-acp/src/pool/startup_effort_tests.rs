use super::*;
use crate::acp::AcpClient;
use tests::make_prompt_context_no_owner;

/// Build a protocol-v2, non-goose agent whose only ACP requests will be
/// `session/new` (id 0) then the startup-effort `session/set_config_option`
/// (id 1). `startup_effort` is the held spawn-scoped value under test.
fn effort_agent(acp: AcpClient, startup_effort: Option<&str>) -> OwnedAgent {
    OwnedAgent {
        index: 0,
        acp,
        state: SessionState::default(),
        model_capabilities: None,
        desired_model: None,
        model_overridden: false,
        desired_model_request_id: None,
        desired_model_pending_ack: false,
        startup_effort: startup_effort.map(str::to_string),
        agent_name: "effort-test-agent".into(),
        goose_system_prompt_supported: None,
        protocol_version: 2,
    }
}

/// Spawn a scripted ACP that answers `session/new` (request #1) with the
/// given configOptions, then replies to the effort `set_config_option`
/// (request #2) with `effort_reply` (a JSON-RPC `result`/`error` body, minus
/// the id which is filled in). Any later request gets `{"ok":true}`.
async fn spawn_effort_acp(session_new_config_options: &str, effort_reply: &str) -> AcpClient {
    let script = format!(
        r#"count=0
while IFS= read -r line; do
  count=$((count + 1))
  id=$((count - 1))
  if [ "$count" -eq 1 ]; then
    printf '%s\n' '{{"jsonrpc":"2.0","id":0,"result":{{"sessionId":"sess-1","configOptions":{session_new_config_options}}}}}'
  elif [ "$count" -eq 2 ]; then
    printf '%s\n' '{{"jsonrpc":"2.0","id":'"$id"',{effort_reply}}}'
  else
    printf '%s\n' '{{"jsonrpc":"2.0","id":'"$id"',"result":{{"ok":true}}}}'
  fi
done"#
    );
    AcpClient::spawn("bash", &["-c".to_string(), script], &[], false)
        .await
        .expect("spawn effort ACP script")
}

fn captured_config_options(obs: &observer::ObserverHandle) -> serde_json::Value {
    obs.snapshot()
        .into_iter()
        .find(|e| e.kind == "session_config_captured")
        .expect("session_config_captured emitted")
        .payload["configOptions"]
        .clone()
}

fn effort_current_value(options: &serde_json::Value) -> Option<String> {
    options
        .as_array()?
        .iter()
        .find(|o| o["category"] == "thought_level")
        .and_then(|o| o["currentValue"].as_str())
        .map(str::to_string)
}

const OPTS_WITH_EFFORT_DEFAULT_LOW: &str = r#"[{"configId":"effort","category":"thought_level","currentValue":"low","options":[{"value":"low"},{"value":"high"}]}]"#;

#[tokio::test]
async fn test_applied_effort_patches_captured_current_value_to_high() {
    let acp = spawn_effort_acp(OPTS_WITH_EFFORT_DEFAULT_LOW, r#""result":{"ok":true}"#).await;
    let mut agent = effort_agent(acp, Some("high"));
    let obs = observer::ObserverHandle::in_process();
    agent.acp.set_observer(Some(obs.clone()), 0);

    let ctx = make_prompt_context_no_owner();
    create_session_and_apply_model(
        &mut agent,
        &ctx,
        None,
        NewSessionChannelContext {
            huddle_instructions: None,
            canvas: None,
            facts: None,
            repositories: None,
            name: None,
            scope: None,
            channel_type: None,
        },
    )
    .await
    .expect("session creation must succeed");

    let opts = captured_config_options(&obs);
    assert_eq!(
        effort_current_value(&opts).as_deref(),
        Some("high"),
        "applied effort must overwrite the pre-set currentValue in the capture"
    );
}

#[tokio::test]
async fn test_rejected_effort_retains_captured_current_value() {
    // Adapter answers the effort set with a JSON-RPC error → AgentError →
    // application-level rejection: non-fatal, capture keeps the default.
    let acp = spawn_effort_acp(
        OPTS_WITH_EFFORT_DEFAULT_LOW,
        r#""error":{"code":-32602,"message":"unsupported effort value"}"#,
    )
    .await;
    let mut agent = effort_agent(acp, Some("high"));
    let obs = observer::ObserverHandle::in_process();
    agent.acp.set_observer(Some(obs.clone()), 0);

    let ctx = make_prompt_context_no_owner();
    create_session_and_apply_model(
        &mut agent,
        &ctx,
        None,
        NewSessionChannelContext {
            huddle_instructions: None,
            canvas: None,
            facts: None,
            repositories: None,
            name: None,
            scope: None,
            channel_type: None,
        },
    )
    .await
    .expect("rejection is non-fatal; session creation still succeeds");

    let opts = captured_config_options(&obs);
    assert_eq!(
        effort_current_value(&opts).as_deref(),
        Some("low"),
        "a rejected effort must not falsify the capture — keep the running value"
    );
}

#[tokio::test]
async fn test_no_thought_level_model_leaves_capture_unpatched() {
    // Model advertises only a `model` option — no thought_level. The held
    // effort is silently ignored and no set_config_option is sent.
    let opts_no_effort = r#"[{"configId":"model","category":"model","currentValue":"m-a","options":[{"value":"m-a"}]}]"#;
    let acp = spawn_effort_acp(opts_no_effort, r#""result":{"ok":true}"#).await;
    let mut agent = effort_agent(acp, Some("high"));
    let obs = observer::ObserverHandle::in_process();
    agent.acp.set_observer(Some(obs.clone()), 0);

    let ctx = make_prompt_context_no_owner();
    create_session_and_apply_model(
        &mut agent,
        &ctx,
        None,
        NewSessionChannelContext {
            huddle_instructions: None,
            canvas: None,
            facts: None,
            repositories: None,
            name: None,
            scope: None,
            channel_type: None,
        },
    )
    .await
    .expect("session creation must succeed");

    let opts = captured_config_options(&obs);
    assert_eq!(
        opts,
        serde_json::from_str::<serde_json::Value>(opts_no_effort).unwrap(),
        "no thought_level option → capture is the untouched session/new snapshot"
    );
}

#[tokio::test]
async fn test_no_startup_effort_leaves_capture_unpatched() {
    // No held effort at all: the set_config_option is never sent and the
    // default currentValue survives into the capture.
    let acp = spawn_effort_acp(OPTS_WITH_EFFORT_DEFAULT_LOW, r#""result":{"ok":true}"#).await;
    let mut agent = effort_agent(acp, None);
    let obs = observer::ObserverHandle::in_process();
    agent.acp.set_observer(Some(obs.clone()), 0);

    let ctx = make_prompt_context_no_owner();
    create_session_and_apply_model(
        &mut agent,
        &ctx,
        None,
        NewSessionChannelContext {
            huddle_instructions: None,
            canvas: None,
            facts: None,
            repositories: None,
            name: None,
            scope: None,
            channel_type: None,
        },
    )
    .await
    .expect("session creation must succeed");

    let opts = captured_config_options(&obs);
    assert_eq!(
        effort_current_value(&opts).as_deref(),
        Some("low"),
        "with no configured effort the capture reflects the model default"
    );
}

#[tokio::test]
async fn test_transport_error_on_effort_propagates_for_respawn() {
    // Adapter exits after answering session/new but before the effort set →
    // AgentExited (transport class) → Err so the caller respawns the worker
    // instead of reusing a possibly-poisoned stream.
    let script = format!(
        r#"IFS= read -r _new
printf '%s\n' '{{"jsonrpc":"2.0","id":0,"result":{{"sessionId":"sess-1","configOptions":{OPTS_WITH_EFFORT_DEFAULT_LOW}}}}}'
IFS= read -r _effort
exit 0"#
    );
    let acp = AcpClient::spawn("bash", &["-c".to_string(), script], &[], false)
        .await
        .expect("spawn transport-exit ACP script");
    let mut agent = effort_agent(acp, Some("high"));

    let ctx = make_prompt_context_no_owner();
    let err = create_session_and_apply_model(
        &mut agent,
        &ctx,
        None,
        NewSessionChannelContext {
            huddle_instructions: None,
            canvas: None,
            facts: None,
            repositories: None,
            name: None,
            scope: None,
            channel_type: None,
        },
    )
    .await
    .expect_err("transport-class effort failure must propagate as Err");
    assert!(
        matches!(err, AcpError::AgentExited | AcpError::Io(_)),
        "process exit mid-effort is a transport error, got {err:?}"
    );
}

#[test]
fn test_patch_config_option_current_value_matches_by_id_key() {
    // The `id` key (claude-agent-acp) must also match, not just `configId`.
    let mut opts = serde_json::json!([
        { "id": "effort", "category": "thought_level", "currentValue": "low" }
    ]);
    patch_config_option_current_value(&mut opts, "effort", "high");
    assert_eq!(opts[0]["currentValue"], "high");
}

#[test]
fn test_patch_config_option_current_value_noop_on_non_array() {
    let mut opts = serde_json::Value::Null;
    patch_config_option_current_value(&mut opts, "effort", "high");
    assert!(opts.is_null(), "a null snapshot must stay null");
}
