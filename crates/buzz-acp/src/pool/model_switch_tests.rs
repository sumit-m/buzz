use super::*;
use crate::acp::AcpClient;
use tests::make_prompt_context_no_owner;

/// A protocol-v2 agent with a live `desired_model` override and no startup
/// effort. `model_overridden` is set so the capture's `modelOverridden`
/// reflects only whether the switch actually landed.
fn switching_agent(acp: AcpClient, desired_model: &str) -> OwnedAgent {
    OwnedAgent {
        index: 0,
        acp,
        state: SessionState::default(),
        model_capabilities: None,
        desired_model: Some(desired_model.to_string()),
        model_overridden: true,
        desired_model_request_id: None,
        desired_model_pending_ack: false,
        startup_effort: None,
        agent_name: "switch-test-agent".into(),
        goose_system_prompt_supported: None,
        protocol_version: 2,
    }
}

/// Scripted ACP: `session/new` (request #1) returns `session_new_options`,
/// then the model-switch `set_config_option` (request #2) replies with
/// `switch_reply` (a JSON-RPC `result`/`error` body minus the id). Any later
/// request gets `{"ok":true}`.
async fn spawn_switch_acp(session_new_options: &str, switch_reply: &str) -> AcpClient {
    let script = format!(
        r#"count=0
while IFS= read -r line; do
  count=$((count + 1))
  id=$((count - 1))
  if [ "$count" -eq 1 ]; then
    printf '%s\n' '{{"jsonrpc":"2.0","id":0,"result":{{"sessionId":"sess-1","configOptions":{session_new_options}}}}}'
  elif [ "$count" -eq 2 ]; then
    printf '%s\n' '{{"jsonrpc":"2.0","id":'"$id"',{switch_reply}}}'
  else
    printf '%s\n' '{{"jsonrpc":"2.0","id":'"$id"',"result":{{"ok":true}}}}'
  fi
done"#
    );
    AcpClient::spawn("bash", &["-c".to_string(), script], &[], false)
        .await
        .expect("spawn switch ACP script")
}

fn capture(obs: &observer::ObserverHandle) -> serde_json::Value {
    obs.snapshot()
        .into_iter()
        .find(|e| e.kind == "session_config_captured")
        .expect("session_config_captured emitted")
        .payload
}

fn control_results(obs: &observer::ObserverHandle) -> Vec<serde_json::Value> {
    obs.snapshot()
        .into_iter()
        .filter(|e| e.kind == "control_result")
        .map(|e| e.payload)
        .collect()
}

// A `model`-category option offering the default model plus the target the
// agent wants to switch to.
const OPTS_MODEL_A_AND_B: &str = r#"[{"configId":"model","category":"model","currentValue":"model-a","options":[{"value":"model-a"},{"value":"model-b"}]}]"#;

#[tokio::test]
async fn session_new_sends_policy_specific_base_and_scope_specific_title() {
    use crate::scope::SessionPolicy;

    let channel_id = Uuid::new_v4();
    let thread_a = SessionScope::Thread {
        channel_id,
        root_event_id: "abcdef01".repeat(8),
    };
    let thread_b = SessionScope::Thread {
        channel_id,
        root_event_id: "12345678".repeat(8),
    };
    let conversation = SessionScope::Conversation { channel_id };
    for (policy, scope, name, channel_type, title) in [
        (
            SessionPolicy::Channel,
            Some(&conversation),
            Some("engineering"),
            Some("stream"),
            "Fizz · #engineering",
        ),
        (
            SessionPolicy::Thread,
            Some(&thread_a),
            Some("engineering"),
            Some("stream"),
            "Fizz · #engineering · abcdef01",
        ),
        (
            SessionPolicy::Thread,
            Some(&thread_b),
            Some("engineering"),
            Some("stream"),
            "Fizz · #engineering · 12345678",
        ),
        (
            SessionPolicy::Thread,
            Some(&conversation),
            None,
            Some("dm"),
            "Fizz",
        ),
        (SessionPolicy::Thread, None, None, None, "Fizz"),
    ] {
        for (version, include_base) in [(1, true), (2, true), (1, false), (2, false)] {
            let acp = spawn_switch_acp("[]", r#""result":{}"#).await;
            let mut agent = switching_agent(acp, "unused");
            agent.desired_model = None;
            agent.protocol_version = version;
            let observer = observer::ObserverHandle::in_process();
            agent.acp.set_observer(Some(observer.clone()), 0);
            let mut ctx = make_prompt_context_no_owner();
            ctx.session_title = Some("Fizz".into());
            ctx.base_prompt =
                include_base.then(|| policy.append_session_model("Custom base instructions."));
            create_session_and_apply_model(
                &mut agent,
                &ctx,
                None,
                NewSessionChannelContext {
                    huddle_instructions: None,
                    canvas: None,
                    facts: None,
                    repositories: None,
                    name,
                    scope,
                    channel_type,
                },
            )
            .await
            .unwrap();
            let request = observer
                .snapshot()
                .into_iter()
                .find(|event| event.kind == "acp_write" && event.payload["method"] == "session/new")
                .unwrap()
                .payload;
            assert_eq!(request["params"]["_meta"]["sessionTitle"], title);
            let base = ctx
                .base_prompt
                .as_deref()
                .map(crate::queue::base_section)
                .unwrap_or_default();
            if !include_base {
                assert!(request["params"].get("systemPrompt").is_none());
            } else if version == 2 {
                let system = request["params"]["systemPrompt"].as_str().unwrap();
                assert!(system.starts_with(&base));
                assert_eq!(system.matches("## Session Model").count(), 1);
            } else {
                assert!(request["params"].get("systemPrompt").is_none());
                let legacy = prepend_standing_for_legacy(
                    version,
                    &crate::queue::StandingContext {
                        base_prompt: ctx.base_prompt.as_deref(),
                        ..Default::default()
                    },
                    "hello",
                );
                assert!(legacy.starts_with(&base));
                assert_eq!(legacy.matches("## Session Model").count(), 1);
            }
            agent.acp.shutdown().await;
        }
    }
}

#[tokio::test]
async fn idle_channel_switch_preserves_all_sibling_sessions_and_model() {
    let channel_id = Uuid::new_v4();
    let scopes = ["a", "b"].map(|root| SessionScope::Thread {
        channel_id,
        root_event_id: root.repeat(64),
    });
    let acp = spawn_switch_acp(OPTS_MODEL_A_AND_B, r#""result":{}"#).await;
    let mut agent = switching_agent(acp, "model-a");
    for scope in &scopes {
        agent
            .state
            .sessions
            .insert(scope.clone(), scope.telemetry_label());
    }
    let original_sessions = agent.state.sessions.clone();
    let mut pool = AgentPool::from_slots(vec![Some(agent)]);
    assert_eq!(
        pool.switch_idle_agent_model(channel_id, "model-b", Some("pick".into())),
        IdleSwitchResult::AmbiguousTarget,
    );
    let agent = pool.agents[0].as_ref().unwrap();
    assert_eq!(agent.desired_model.as_deref(), Some("model-a"));
    assert_eq!(agent.desired_model_request_id, None);
    assert_eq!(agent.state.sessions, original_sessions);

    // One remaining session is an unambiguous channel control again. The
    // selected scope and its owner are cleared without broad channel cleanup.
    pool.invalidate_scope_session(&scopes[1]);
    pool.record_scope_owner(scopes[0].clone(), 0);
    pool.held_since
        .insert(scopes[0].clone(), tokio::time::Instant::now());
    assert_eq!(
        pool.switch_idle_agent_model(channel_id, "model-b", Some("pick".into())),
        IdleSwitchResult::Switched,
    );
    let agent = pool.agents[0].as_ref().unwrap();
    assert_eq!(agent.desired_model.as_deref(), Some("model-b"));
    assert!(!agent.state.sessions.contains_key(&scopes[0]));
    assert!(!pool.session_owners.contains_key(&scopes[0]));
    assert!(
        !pool.held_since.contains_key(&scopes[0]),
        "switched scope's hold stamp cleared with its session"
    );
}

#[tokio::test]
async fn test_applied_switch_refreshes_capabilities_from_post_switch_snapshot() {
    // The adapter accepts the switch and echoes the target model's rebuilt
    // configOptions — including a thought_level option the default model
    // never advertised. Capabilities and the capture must reflect the target
    // model, not the pre-switch default.
    let switch_reply = r#""result":{"configOptions":[{"configId":"model","category":"model","currentValue":"model-b","options":[{"value":"model-a"},{"value":"model-b"}]},{"configId":"effort","category":"thought_level","currentValue":"medium","options":[{"value":"low"},{"value":"medium"}]}]}"#;
    let acp = spawn_switch_acp(OPTS_MODEL_A_AND_B, switch_reply).await;
    let mut agent = switching_agent(acp, "model-b");
    // Busy path: this switch was delivered to an in-flight turn and its apply
    // is deferred to this requeued session. Arm the pending-ack and carry the
    // pick's correlator so the Applied arm emits a correlated positive
    // terminal instead of leaving the Desktop to infer success from silence.
    agent.desired_model_pending_ack = true;
    agent.desired_model_request_id = Some("req-busy-1".into());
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

    let caps = agent
        .model_capabilities
        .as_ref()
        .expect("capabilities refreshed from the post-switch snapshot");
    assert_eq!(
        caps.thought_level_config_id.as_deref(),
        Some("effort"),
        "the target model's thought_level option must be discovered post-switch"
    );
    let cap = capture(&obs);
    assert_eq!(
        cap["modelOverridden"], true,
        "an applied switch must report modelOverridden true"
    );
    assert!(
        cap["configOptions"]
            .as_array()
            .is_some_and(|a| a.iter().any(|o| o["category"] == "thought_level")),
        "the cached configOptions must be the target model's post-switch set"
    );
    // The deferred apply must emit exactly one correlated positive terminal
    // so the Desktop learns success from a real frame, not timeout silence.
    let results = control_results(&obs);
    assert_eq!(
        results.len(),
        1,
        "a busy-path applied switch emits exactly one positive terminal"
    );
    assert_eq!(results[0]["status"], "switched");
    assert_eq!(results[0]["modelId"], "model-b");
    assert_eq!(
        results[0]["requestId"], "req-busy-1",
        "the positive terminal must carry the pick's correlator"
    );
    assert!(
        !agent.desired_model_pending_ack,
        "the pending-ack is consumed once so it cannot re-fire on a later session"
    );
}

#[tokio::test]
async fn test_rejected_switch_preserves_capabilities_and_emits_failure() {
    // The adapter refuses the switch with a JSON-RPC error. The session is
    // still on its default model: pre-switch capabilities survive, the
    // capture reports modelOverridden false, and a terminal `failure`
    // control_result tells Desktop the pick did not land.
    let acp = spawn_switch_acp(
        OPTS_MODEL_A_AND_B,
        r#""error":{"code":-32602,"message":"model not accepted"}"#,
    )
    .await;
    let mut agent = switching_agent(acp, "model-b");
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
    .expect("an application-level rejection is non-fatal");

    let caps = agent
        .model_capabilities
        .as_ref()
        .expect("pre-switch capabilities must be preserved on rejection");
    assert!(
        caps.config_options_raw
            .iter()
            .any(|o| o["currentValue"] == "model-a"),
        "capabilities must still describe the default model the session runs"
    );
    let cap = capture(&obs);
    assert_eq!(
        cap["modelOverridden"], false,
        "a rejected switch must not claim an override"
    );
    let results = control_results(&obs);
    assert_eq!(results.len(), 1, "exactly one control_result on rejection");
    assert_eq!(results[0]["status"], "failure");
    assert_eq!(results[0]["modelId"], "model-b");
}

#[tokio::test]
async fn test_busy_path_rejection_emits_only_failure_and_consumes_pending_ack() {
    // K1 delayed-rejection at the Rust seam: a busy-path switch is armed
    // (pending_ack), its apply is deferred to this requeued session, and the
    // adapter then refuses it. The rejection arm must emit exactly one
    // `failure` (no spurious positive `switched`) and consume the pending-ack
    // so no later session can fire a phantom success.
    let acp = spawn_switch_acp(
        OPTS_MODEL_A_AND_B,
        r#""error":{"code":-32602,"message":"model not accepted"}"#,
    )
    .await;
    let mut agent = switching_agent(acp, "model-b");
    agent.desired_model_pending_ack = true;
    agent.desired_model_request_id = Some("req-busy-reject".into());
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
    .expect("an application-level rejection is non-fatal");

    let results = control_results(&obs);
    assert_eq!(
        results.len(),
        1,
        "a busy-path rejection emits exactly one terminal — no phantom success"
    );
    assert_eq!(results[0]["status"], "failure");
    assert_eq!(results[0]["requestId"], "req-busy-reject");
    assert!(
        !agent.desired_model_pending_ack,
        "the pending-ack is consumed even on rejection so it cannot re-fire"
    );
}

#[tokio::test]
async fn test_applied_switch_without_options_drops_capabilities() {
    // A successful switch whose response carries no configOptions (older
    // adapter, or a model with no options): the pre-switch snapshot cannot
    // be trusted for the target model, so capabilities drop to None to be
    // re-derived on the next session — but the switch still counts as an
    // override with no failure surfaced.
    let acp = spawn_switch_acp(OPTS_MODEL_A_AND_B, r#""result":{"ok":true}"#).await;
    let mut agent = switching_agent(acp, "model-b");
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

    assert!(
        agent.model_capabilities.is_none(),
        "an optionless successful switch must drop stale capabilities"
    );
    let cap = capture(&obs);
    assert_eq!(
        cap["modelOverridden"], true,
        "the switch still applied even with no echoed options"
    );
    assert!(
        control_results(&obs).is_empty(),
        "a successful switch emits no failure control_result"
    );
}

#[tokio::test]
async fn test_unsupported_model_emits_unsupported_without_switch_rpc() {
    // The desired model is absent from the session/new catalog: no switch
    // RPC is sent, the capture reports no override, and an
    // `unsupported_model` control_result rejects the live pick.
    let acp = spawn_switch_acp(OPTS_MODEL_A_AND_B, r#""result":{"ok":true}"#).await;
    let mut agent = switching_agent(acp, "model-z");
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
    .expect("an unresolvable model is non-fatal");

    let cap = capture(&obs);
    assert_eq!(cap["modelOverridden"], false);
    let results = control_results(&obs);
    assert_eq!(results.len(), 1);
    assert_eq!(results[0]["status"], "unsupported_model");
    assert_eq!(results[0]["modelId"], "model-z");
}

/// Scripted ACP whose `session/new` (request #1) returns a full result body
/// `session_new_result` (a JSON object minus the outer envelope), and whose
/// model-switch `set_config_option` (request #2) replies with `switch_reply`
/// (a JSON-RPC `result`/`error` body minus the id). Lets a test control the
/// `models` block in both the pre-switch and post-switch snapshots.
async fn spawn_switch_acp_full(session_new_result: &str, switch_reply: &str) -> AcpClient {
    let script = format!(
        r#"count=0
while IFS= read -r line; do
  count=$((count + 1))
  id=$((count - 1))
  if [ "$count" -eq 1 ]; then
    printf '%s\n' '{{"jsonrpc":"2.0","id":0,"result":{session_new_result}}}'
  elif [ "$count" -eq 2 ]; then
    printf '%s\n' '{{"jsonrpc":"2.0","id":'"$id"',{switch_reply}}}'
  else
    printf '%s\n' '{{"jsonrpc":"2.0","id":'"$id"',"result":{{"ok":true}}}}'
  fi
done"#
    );
    AcpClient::spawn("bash", &["-c".to_string(), script], &[], false)
        .await
        .expect("spawn switch ACP script")
}

/// F3: an applied switch must cache `models` from the POST-switch snapshot,
/// not the pre-switch `session/new` response. The pre-switch snapshot reports
/// the default model as current; the target response reports the target as
/// current. The emitted capture must carry the target's models block. The
/// Desktop-parsing half of this contract lives in `agent_config_tests.rs`
/// (`live_switch_models_from_post_switch_snapshot_parses_target_current`).
#[tokio::test]
async fn test_applied_switch_caches_target_model_not_pre_switch() {
    // session/new: model-a is current. switch reply: model-b is current,
    // and it echoes rebuilt configOptions so capabilities refresh cleanly.
    let session_new = r#"{"sessionId":"sess-1","configOptions":[{"configId":"model","category":"model","currentValue":"model-a","options":[{"value":"model-a"},{"value":"model-b"}]}],"models":{"currentModelId":"model-a","availableModels":[{"modelId":"model-a"},{"modelId":"model-b"}]}}"#;
    let switch_reply = r#""result":{"configOptions":[{"configId":"model","category":"model","currentValue":"model-b","options":[{"value":"model-a"},{"value":"model-b"}]}],"models":{"currentModelId":"model-b","availableModels":[{"modelId":"model-a"},{"modelId":"model-b"}]}}"#;
    let acp = spawn_switch_acp_full(session_new, switch_reply).await;
    let mut agent = switching_agent(acp, "model-b");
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

    let cap = capture(&obs);
    assert_eq!(
        cap["models"]["currentModelId"], "model-b",
        "an applied switch must cache the target model, not the pre-switch model-a"
    );
}

/// F3: an applied switch whose target response omits `models` must cache
/// Null — never fall back to the pre-switch `resp.raw.models`. Otherwise the
/// panel would report the pre-switch model as live after a successful switch.
#[tokio::test]
async fn test_applied_switch_without_models_does_not_leak_pre_switch_model() {
    // session/new advertises model-a as current; the successful switch reply
    // echoes configOptions (so the switch is Applied) but NO models block.
    let session_new = r#"{"sessionId":"sess-1","configOptions":[{"configId":"model","category":"model","currentValue":"model-a","options":[{"value":"model-a"},{"value":"model-b"}]}],"models":{"currentModelId":"model-a","availableModels":[{"modelId":"model-a"},{"modelId":"model-b"}]}}"#;
    let switch_reply = r#""result":{"configOptions":[{"configId":"model","category":"model","currentValue":"model-b","options":[{"value":"model-a"},{"value":"model-b"}]}]}"#;
    let acp = spawn_switch_acp_full(session_new, switch_reply).await;
    let mut agent = switching_agent(acp, "model-b");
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

    let cap = capture(&obs);
    assert!(
        cap["models"].is_null(),
        "an optionless-models successful switch must emit Null, not the pre-switch models"
    );
}

/// Like `switching_agent` but also holds a spawn-scoped startup effort, so a
/// single session creation both switches the model AND applies startup
/// effort — the interaction F5.6 pins.
fn switching_agent_with_effort(
    acp: AcpClient,
    desired_model: &str,
    startup_effort: &str,
) -> OwnedAgent {
    OwnedAgent {
        index: 0,
        acp,
        state: SessionState::default(),
        model_capabilities: None,
        desired_model: Some(desired_model.to_string()),
        model_overridden: true,
        desired_model_request_id: None,
        desired_model_pending_ack: false,
        startup_effort: Some(startup_effort.to_string()),
        agent_name: "switch-effort-test-agent".into(),
        goose_system_prompt_supported: None,
        protocol_version: 2,
    }
}

fn effort_option_current_value(cap: &serde_json::Value) -> Option<String> {
    cap["configOptions"]
        .as_array()?
        .iter()
        .find(|o| o["category"] == "thought_level")
        .and_then(|o| o["currentValue"].as_str())
        .map(str::to_string)
}

/// F5.6: startup effort resolves against the TARGET model's option set. The
/// pre-switch model-a advertises no `thought_level`; only the post-switch
/// model-b does. `apply_startup_effort` reads the post-switch snapshot, so
/// the held `high` applies against model-b's option and the cached
/// configOptions show it at `high`. Had it read the pre-switch snapshot the
/// effort would find no option and silently no-op.
#[tokio::test]
async fn test_startup_effort_resolves_against_post_switch_target_options() {
    // session/new: model-a, model option only — NO thought_level.
    let session_new = r#"[{"configId":"model","category":"model","currentValue":"model-a","options":[{"value":"model-a"},{"value":"model-b"}]}]"#;
    // switch reply: model-b current AND a target-only thought_level option.
    let switch_reply = r#""result":{"configOptions":[{"configId":"model","category":"model","currentValue":"model-b","options":[{"value":"model-a"},{"value":"model-b"}]},{"configId":"effort","category":"thought_level","currentValue":"low","options":[{"value":"low"},{"value":"high"}]}]}"#;
    let acp = spawn_switch_acp(session_new, switch_reply).await;
    let mut agent = switching_agent_with_effort(acp, "model-b", "high");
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

    let cap = capture(&obs);
    assert_eq!(
        effort_option_current_value(&cap).as_deref(),
        Some("high"),
        "startup effort must apply against the target model's thought_level option"
    );
}

/// F5.6: an applied switch whose target response echoes NO options must not
/// apply the held startup effort against the STALE pre-switch options. The
/// pre-switch model-a advertised a `thought_level` option; the optionless
/// target response means the effort has no target option and must be
/// skipped — so the cached configOptions are Null, never the pre-switch
/// model-a options with a falsely patched `high`.
#[tokio::test]
async fn test_startup_effort_skips_stale_options_on_optionless_switch() {
    // session/new: model-a WITH a thought_level option.
    let session_new = r#"[{"configId":"model","category":"model","currentValue":"model-a","options":[{"value":"model-a"},{"value":"model-b"}]},{"configId":"effort","category":"thought_level","currentValue":"low","options":[{"value":"low"},{"value":"high"}]}]"#;
    // switch reply: applied, but NO echoed options.
    let switch_reply = r#""result":{"ok":true}"#;
    let acp = spawn_switch_acp(session_new, switch_reply).await;
    let mut agent = switching_agent_with_effort(acp, "model-b", "high");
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

    let cap = capture(&obs);
    assert_eq!(
        cap["modelOverridden"], true,
        "the switch still applied even with no echoed options"
    );
    assert!(
            cap["configOptions"].is_null(),
            "an optionless switch caches the target's (empty) options, never the pre-switch model-a options with a patched effort"
        );
}
