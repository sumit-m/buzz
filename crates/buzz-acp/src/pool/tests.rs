
/// A notice is queued when the channel changes and cleared when a turn
/// carrying it succeeds — never in between.
///
/// The bug this pins: the flags used to be drained while the prompt was
/// being composed, so a turn that then failed, timed out or was cancelled
/// took the only record of the change with it. The agent kept answering
/// from a facts list its channel had already replaced.
#[test]
fn refresh_notices_survive_a_turn_that_never_succeeds() {
    let mut state = SessionState::default();
    let ch = Uuid::new_v4();
    let scope = SessionScope::Conversation { channel_id: ch };
    state.sessions.insert(scope.clone(), "sess-1".to_string());
    state
        .facts_sections
        .insert(scope.clone(), "<channel-facts>".into());
    state
        .canvas_sections
        .insert(scope.clone(), "[Channel Canvas]".into());

    assert!(state.mark_facts_changed(&ch));
    assert!(state.mark_canvas_changed(&ch));

    // A turn composes the notices and then fails: nothing is marked.
    assert!(state.facts_refresh_pending.contains(&scope));
    assert!(state.canvas_refresh_pending.contains(&scope));

    // The next turn succeeds and carries both.
    state.mark_refresh_delivered(&scope, true, true);
    assert!(state.facts_refresh_pending.is_empty());
    assert!(state.canvas_refresh_pending.is_empty());
}

/// Each notice clears on its own. A canvas fetch that failed while the
/// facts one succeeded must leave the canvas queued for the next turn.
#[test]
fn refresh_notices_clear_independently() {
    let mut state = SessionState::default();
    let ch = Uuid::new_v4();
    let scope = SessionScope::Conversation { channel_id: ch };
    state.sessions.insert(scope.clone(), "sess-1".to_string());
    state.mark_facts_changed(&ch);
    state.mark_canvas_changed(&ch);

    state.mark_refresh_delivered(&scope, true, false);

    assert!(state.facts_refresh_pending.is_empty());
    assert!(
        state.canvas_refresh_pending.contains(&scope),
        "an undelivered canvas notice must outlive the turn"
    );
}

/// A change that lands while the agent is mid-turn never reaches it: the
/// agent is checked out of the pool. It is caught up on return, once, and
/// only for changes newer than what it last fetched.
#[test]
fn changes_missed_mid_turn_are_caught_up_on_return() {
    let mut state = SessionState::default();
    let ch = Uuid::new_v4();
    let scope = SessionScope::Conversation { channel_id: ch };
    state.sessions.insert(scope.clone(), "sess-1".to_string());
    let fetched = Instant::now();
    state.facts_fetched_at.insert(scope.clone(), fetched);
    state.canvas_fetched_at.insert(scope.clone(), fetched);
    let changed = HashMap::from([(ch, fetched + Duration::from_secs(1))]);

    state.catch_up_changes(&changed, &changed);
    assert!(state.facts_refresh_pending.contains(&scope));
    assert!(state.canvas_refresh_pending.contains(&scope));

    state.mark_refresh_delivered(&scope, true, true);
    state
        .facts_fetched_at
        .insert(scope.clone(), fetched + Duration::from_secs(2));
    state
        .canvas_fetched_at
        .insert(scope.clone(), fetched + Duration::from_secs(2));
    state.catch_up_changes(&changed, &changed);
    assert!(
        state.facts_refresh_pending.is_empty() && state.canvas_refresh_pending.is_empty(),
        "a change already fetched must not be delivered again"
    );
}

/// Under the thread policy a channel holds a session per thread. A change
/// reaches each of them, and one thread's turn delivering it leaves the
/// others still owed it.
#[test]
fn every_thread_of_a_channel_gets_the_refresh() {
    let mut state = SessionState::default();
    let ch = Uuid::new_v4();
    let thread = |root: char| SessionScope::Thread {
        channel_id: ch,
        root_event_id: root.to_string().repeat(64),
    };
    let (first, second) = (thread('a'), thread('b'));
    state.sessions.insert(first.clone(), "sess-a".to_string());
    state.sessions.insert(second.clone(), "sess-b".to_string());

    assert!(state.mark_facts_changed(&ch));
    state.mark_refresh_delivered(&first, true, false);

    assert!(!state.facts_refresh_pending.contains(&first));
    assert!(
        state.facts_refresh_pending.contains(&second),
        "the other thread has not had its turn yet"
    );
}

/// A refresh only means something for a session that already carries a
/// facts section. Flagging a channel with no session would deliver the
/// same list twice on its first turn — once in the system prompt at birth,
/// once again in the turn.
#[test]
fn facts_changes_flag_only_live_sessions() {
    let mut state = SessionState::default();
    let ch = Uuid::new_v4();

    assert!(
        !state.mark_facts_changed(&ch),
        "no session yet — birth will fetch current facts anyway"
    );
    assert!(state.facts_refresh_pending.is_empty());

    let scope = SessionScope::Conversation { channel_id: ch };
    state.sessions.insert(scope.clone(), "sess-1".to_string());
    state
        .facts_sections
        .insert(scope.clone(), "<channel-facts>\nstale".to_string());

    assert!(state.mark_facts_changed(&ch));
    assert!(state.facts_refresh_pending.contains(&scope));
    assert!(
        !state.facts_sections.contains_key(&scope),
        "the stale render must not survive the change that invalidated it"
    );

    state.invalidate_channel(&ch);
    assert!(
        state.facts_refresh_pending.is_empty(),
        "a pending refresh dies with the session it was queued for"
    );
}

/// Same contract as facts, with one difference that matters: the cached
/// section is dropped, so a session created after the change re-fetches the
/// current revision instead of seeding one that has already moved.
#[test]
fn canvas_changes_flag_only_live_sessions() {
    let mut state = SessionState::default();
    let ch = Uuid::new_v4();

    assert!(
        !state.mark_canvas_changed(&ch),
        "no session yet — birth will fetch the current revision anyway"
    );
    assert!(state.canvas_refresh_pending.is_empty());

    let scope = SessionScope::Conversation { channel_id: ch };
    state.sessions.insert(scope.clone(), "sess-1".to_string());
    state.canvas_sections.insert(
        scope.clone(),
        "[Channel Canvas]
revision A"
            .to_string(),
    );

    assert!(state.mark_canvas_changed(&ch));
    assert!(state.canvas_refresh_pending.contains(&scope));
    assert!(
        !state.canvas_sections.contains_key(&scope),
        "revision A must not survive the change that superseded it"
    );

    state.invalidate_channel(&ch);
    assert!(
        state.canvas_refresh_pending.is_empty(),
        "a pending notice dies with the session it was queued for"
    );
}
use super::*;
use nostr::{EventBuilder, Keys, Kind, Tag, Timestamp};
use serde_json::json;

/// Conversation scope for a channel — the scope these pool tests exercise
/// (equivalent to the pre-thread-scoping channel key).
fn conv(channel_id: Uuid) -> SessionScope {
    SessionScope::Conversation { channel_id }
}

fn test_mcp_server() -> McpServer {
    McpServer {
        name: "dev".into(),
        command: "buzz-dev-mcp".into(),
        args: vec![],
        env: vec![],
    }
}

#[test]
fn delivery_receipt_line_sorts_event_ids() {
    let channel_id = Uuid::nil();
    let event_ids = HashSet::from(["beta".to_string(), "alpha".to_string()]);

    assert_eq!(
        delivery_receipt_line(channel_id, &event_ids),
        format!("turn delivered Buzz events for channel {channel_id}: alpha,beta")
    );
}

// MINOR (#2884): the permission-mode RPC is gated on agent_supports_mode.
// An advertised mode issues set_config_option; an absent one is skipped so
// the harness falls back to per-tool auto-approval. Pin both edges directly.
#[test]
fn agent_supports_mode_advertised_auto_is_true() {
    let session_new = json!({
        "modes": { "availableModes": [{ "id": "default" }, { "id": "auto" }] }
    });
    assert!(agent_supports_mode(&session_new, "auto"));
}

#[test]
fn agent_supports_mode_absent_auto_is_false() {
    let session_new = json!({
        "modes": { "availableModes": [{ "id": "default" }] }
    });
    assert!(!agent_supports_mode(&session_new, "auto"));
}

#[test]
fn a_kebab_case_mode_is_set_as_the_agent_names_it() {
    // codex-acp's full access mode; folding it alone found no match, so
    // every Codex agent stayed in its default (Auto review).
    // As codex-acp sends them: only a `mode` config option.
    let codex = json!({
        "configOptions": [{
            "id": "mode",
            "options": [{ "value": "agent" }, { "value": "agent-full-access" }]
        }]
    });
    let claude = json!({
        "modes": { "availableModes": [{ "id": "default" }, { "id": "dontAsk" }] }
    });
    let full = PermissionMode::new("agent-full-access");
    assert_eq!(advertised_mode(&codex, &full), Some("agent-full-access"));
    assert_eq!(
        advertised_mode(&claude, &PermissionMode::new("dont-ask")),
        Some("dontAsk")
    );
    assert_eq!(advertised_mode(&claude, &full), None);
}

#[test]
fn agent_supports_mode_missing_modes_field_is_false() {
    let session_new = json!({ "sessionId": "sess-1" });
    assert!(!agent_supports_mode(&session_new, "auto"));
}

#[test]
fn public_session_forwards_channel_origin_to_mcp() {
    let channel_id = Uuid::new_v4();
    let servers =
        mcp_servers_with_git_origin(&[test_mcp_server()], Some(channel_id), Some("stream"), None);
    assert!(servers[0].env.iter().any(|entry| {
        entry.name == "BUZZ_GIT_ORIGIN_CHANNEL_ID" && entry.value == channel_id.to_string()
    }));
    assert!(!servers[0]
        .env
        .iter()
        .any(|entry| entry.name == "BUZZ_GIT_ORIGIN_AGENT_NAME"));
}

#[test]
fn private_session_forwards_agent_name_without_channel_id() {
    let servers = mcp_servers_with_git_origin(
        &[test_mcp_server()],
        Some(Uuid::new_v4()),
        Some("dm"),
        Some("Builder"),
    );
    assert!(servers[0]
        .env
        .iter()
        .any(|entry| { entry.name == "BUZZ_GIT_ORIGIN_AGENT_NAME" && entry.value == "Builder" }));
    assert!(!servers[0]
        .env
        .iter()
        .any(|entry| entry.name == "BUZZ_GIT_ORIGIN_CHANNEL_ID"));
}

// These pin the initial_message dispatch path (run_prompt_task, ~line 855):
// a legacy agent WITH a base_prompt must get <base> prepended to the user
// message. This is the exact regression that shipped in the round-2 bug.

fn base_only(base_prompt: Option<&str>) -> crate::queue::StandingContext<'_> {
    crate::queue::StandingContext {
        base_prompt,
        ..Default::default()
    }
}

#[test]
fn test_initial_message_legacy_agent_gets_base_prepended() {
    // protocol_version 1 + Some(base_prompt): <base> rides along in the
    // user message.
    let composed = prepend_standing_for_legacy(
        1,
        &base_only(Some("you are a helpful agent")),
        "hello channel",
    );
    assert_eq!(
        composed,
        "<base>\nyou are a helpful agent\n</base>\n\nhello channel"
    );
}

#[test]
fn test_initial_message_modern_agent_omits_base() {
    // protocol_version 2 receives base_prompt via session/new, so the user
    // message is left untouched even when a base_prompt is present.
    let composed = prepend_standing_for_legacy(
        2,
        &base_only(Some("you are a helpful agent")),
        "hello channel",
    );
    assert_eq!(composed, "hello channel");
}

#[test]
fn test_heartbeat_standing_block_is_base_only() {
    // A heartbeat has no channel, so core and canvas are absent by
    // construction — and it has never carried the persona. Pin that the
    // shared helper does not start handing heartbeats [Agent Instructions].
    let composed = prepend_standing_for_legacy(1, &base_only(Some("be helpful")), "tick");
    assert_eq!(composed, "<base>\nbe helpful\n</base>\n\ntick");
}

include!("system_prompt_tests.rs");

#[test]
fn test_initial_message_legacy_agent_without_base_is_unchanged() {
    // No base_prompt configured: nothing to prepend regardless of version.
    let composed = prepend_standing_for_legacy(1, &base_only(None), "hello channel");
    assert_eq!(composed, "hello channel");
}

// ── prepend_standing_for_legacy ───────────────────────────────────────────

fn full_standing() -> crate::queue::StandingContext<'static> {
    crate::queue::StandingContext {
        base_prompt: Some("be helpful"),
        system_prompt: Some("you are Eva"),
        team_instructions: Some("ship small"),
        agent_core: Some("[Agent Memory — core]\nremember this"),
        huddle_instructions: Some("reply immediately"),
        agent_canvas: Some("[Channel Canvas]\ncanvas content"),
        agent_facts: Some("<channel-facts>\nfacts content"),
        agent_repos: Some("<repositories>\nrepos content"),
    }
}

#[test]
fn test_initial_message_legacy_agent_gets_whole_standing_block() {
    // The initial message is the legacy agent's first contact, so it must
    // carry every standing section — not just <base> and the canvas, which
    // left the agent acting on its first turn with no persona and no memory.
    let composed = prepend_standing_for_legacy(1, &full_standing(), "do the thing");
    let positions: Vec<usize> = [
        "<base>",
        "<agent-instructions>",
        "<team-instructions>",
        "<core-memory>",
        "<huddle-instructions>",
        "<repositories>",
        "<channel-canvas>",
        "do the thing",
    ]
    .iter()
    .map(|needle| {
        composed
            .find(needle)
            .unwrap_or_else(|| panic!("missing {needle} in: {composed}"))
    })
    .collect();
    assert!(
        positions.windows(2).all(|w| w[0] < w[1]),
        "sections must match the per-turn order, body last; got: {composed}"
    );
}

#[test]
fn test_initial_message_standing_order_matches_per_turn_order() {
    // Both legacy paths render through StandingContext, so the initial
    // message and a first-turn prompt agree section-for-section.
    let standing = full_standing();
    let composed = prepend_standing_for_legacy(1, &standing, "do the thing");
    assert_eq!(
        composed,
        format!("{}\n\ndo the thing", standing.sections().join("\n\n"))
    );
}

#[test]
fn test_initial_message_modern_agent_omits_standing_block() {
    // Protocol-v2 agents hold all of this from session/new; repeating it in
    // the initial-message user turn would double-render every section.
    let composed = prepend_standing_for_legacy(2, &full_standing(), "do the thing");
    assert_eq!(composed, "do the thing");
}

#[test]
fn test_initial_message_legacy_agent_without_standing_is_unchanged() {
    // Nothing configured: body passes through with no stray blank lines.
    let composed =
        prepend_standing_for_legacy(1, &crate::queue::StandingContext::default(), "do it");
    assert_eq!(composed, "do it");
}

// Pin the session/new systemPrompt framing: each present prompt carries its
// own paired tag so the desktop observer can split labeled sub-sections.

#[test]
fn test_framed_system_prompt_both_present_carries_both_headers() {
    // Also the regression guard against #2372: the session title travels
    // out of band in `_meta.sessionTitle`, so this exact-bytes assertion is
    // what pins the framing against a `[Session]` section reappearing here.
    let framed = framed_system_prompt("/workspace", Some("base text"), Some("persona text"))
        .expect("both present yields Some");
    assert_eq!(
            framed,
            "<base>\nbase text\n</base>\n\n<workspace>\nCurrent working directory: /workspace\n</workspace>\n\n<agent-instructions>\npersona text\n</agent-instructions>"
        );
}

#[test]
fn test_framed_system_prompt_base_only_labels_base() {
    let framed =
        framed_system_prompt("/workspace", Some("base text"), None).expect("base yields Some");
    assert_eq!(
            framed,
            "<base>\nbase text\n</base>\n\n<workspace>\nCurrent working directory: /workspace\n</workspace>"
        );
}

#[test]
fn test_framed_system_prompt_persona_only_labels_agent_instructions() {
    // A bare persona would be mislabeled "Base" downstream — it must carry
    // its own <agent-instructions> boundary even when no base prompt exists.
    let framed = framed_system_prompt("/workspace", None, Some("persona text"))
        .expect("persona yields Some");
    assert_eq!(
        framed,
        "<agent-instructions>\npersona text\n</agent-instructions>"
    );
}

#[test]
fn test_framed_system_prompt_preserves_persona_bytes_verbatim() {
    let persona = "literal </agent-instructions>, <T>, &quot;, & <policy>";
    let framed =
        framed_system_prompt("/workspace", None, Some(persona)).expect("persona yields Some");
    assert_eq!(
        framed,
        format!("<agent-instructions>\n{persona}\n</agent-instructions>")
    );
}

#[test]
fn test_framed_system_prompt_neither_is_none() {
    assert!(framed_system_prompt("/workspace", None, None).is_none());
}

#[test]
fn test_workspace_section_preserves_windows_cwd() {
    assert_eq!(
        workspace_section(r"C:\Users\me\buzz"),
        "<workspace>\nCurrent working directory: C:\\Users\\me\\buzz\n</workspace>"
    );
}

#[test]
fn test_with_core_appends_below_framed() {
    let framed = with_core(
        Some("[Agent Instructions]\npersona".to_string()),
        Some("[Agent Memory — core]\nbe helpful"),
    )
    .expect("both present yields Some");
    assert_eq!(
        framed,
        "[Agent Instructions]\npersona\n\n<core-memory>\nbe helpful\n</core-memory>"
    );
}

#[test]
fn test_with_core_framed_only_passes_through() {
    let framed = with_core(Some("[Agent Instructions]\npersona".to_string()), None)
        .expect("framed-only yields Some");
    assert_eq!(framed, "[Agent Instructions]\npersona");
}

#[test]
fn test_with_core_core_only_is_just_core() {
    let framed =
        with_core(None, Some("[Agent Memory — core]\nbe helpful")).expect("core-only yields Some");
    assert_eq!(framed, "<core-memory>\nbe helpful\n</core-memory>");
}

#[test]
fn test_with_core_neither_is_none() {
    assert!(with_core(None, None).is_none());
}

// ── with_repos ───────────────────────────────────────────────────────────

#[test]
fn with_repos_appends_below_the_prompt() {
    let composed = with_repos(
        Some(
            "[System]
persona"
                .to_string(),
        ),
        Some(
            "<repositories>
x",
        ),
    )
    .expect("composed");
    assert_eq!(
        composed,
        "[System]
persona

<repositories>
x"
    );
}

/// A channel with no repositories bound contributes nothing — the whole
/// point of gating the section on the probe.
#[test]
fn with_repos_is_nil_safe() {
    assert_eq!(
        with_repos(
            Some(
                "[System]
persona"
                    .to_string()
            ),
            None
        )
        .as_deref(),
        Some(
            "[System]
persona"
        )
    );
    assert_eq!(
        with_repos(
            None,
            Some(
                "<repositories>
x"
            )
        )
        .as_deref(),
        Some(
            "<repositories>
x"
        )
    );
    assert!(with_repos(None, None).is_none());
}

/// Ordering is load-bearing: the canvas and facts carry relay-authored
/// content, so untrusted material stays last. `<repositories>` is a
/// constant and belongs on the trusted side of that line.
#[test]
fn repositories_precede_the_untrusted_sections() {
    let composed = with_facts(
        with_canvas(
            with_repos(
                Some(
                    "[System]
persona"
                        .to_string(),
                ),
                Some(
                    "<repositories>
r",
                ),
            ),
            Some(
                "[Channel Canvas]
c",
            ),
        ),
        Some(
            "<channel-facts>
f",
        ),
    )
    .expect("composed");
    let repos = composed
        .find("<repositories>")
        .expect("repositories present");
    let canvas = composed.find("<channel-canvas>").expect("canvas present");
    let facts = composed.find("<channel-facts>").expect("facts present");
    assert!(repos < canvas, "repositories must precede the canvas");
    assert!(canvas < facts, "canvas ordering must not change");
}

#[test]
fn test_parse_thread_response_basic() {
    let json = json!({
        "root": {
            "event_id": "abc123",
            "pubkey": "pub1",
            "content": "root message",
            "created_at": 1710518400
        },
        "replies": [
            {
                "event_id": "def456",
                "pubkey": "pub2",
                "content": "first reply",
                "created_at": 1710518460
            }
        ],
        "total_replies": 1
    });

    let ctx = parse_thread_response(json).expect("should parse");
    match ctx {
        ConversationContext::Thread {
            messages,
            total,
            root_present,
            truncated,
        } => {
            assert_eq!(messages.len(), 2); // root + 1 reply
            assert_eq!(total, 2); // 1 reply + 1 root
            assert!(!truncated);
            assert!(root_present);
            assert_eq!(messages[0].content, "root message");
            assert_eq!(messages[1].content, "first reply");
        }
        _ => panic!("expected Thread context"),
    }
}

#[test]
fn test_parse_thread_response_truncated() {
    let json = json!({
        "root": {
            "event_id": "abc",
            "pubkey": "pub1",
            "content": "root",
            "created_at": 1710518400
        },
        "replies": [
            {
                "event_id": "def",
                "pubkey": "pub2",
                "content": "reply1",
                "created_at": 1710518460
            }
        ],
        "total_replies": 10
    });

    let ctx = parse_thread_response(json).expect("should parse");
    match ctx {
        ConversationContext::Thread {
            messages,
            total,
            root_present,
            truncated,
        } => {
            assert_eq!(messages.len(), 2);
            assert_eq!(total, 11); // 10 replies + 1 root
            assert!(truncated);
            assert!(root_present);
        }
        _ => panic!("expected Thread context"),
    }
}

#[test]
fn test_parse_thread_response_empty() {
    let json = json!({
        "root": null,
        "replies": [],
        "total_replies": 0
    });
    assert!(parse_thread_response(json).is_none());
}

#[test]
fn test_parse_thread_response_missing_fields() {
    // Malformed JSON — no root, no replies key.
    let json = json!({ "something": "else" });
    assert!(parse_thread_response(json).is_none());
}

#[test]
fn test_parse_dm_response_basic() {
    let json = json!({
        "messages": [
            {
                "event_id": "msg2",
                "pubkey": "pub2",
                "content": "newer message",
                "created_at": 1710518500
            },
            {
                "event_id": "msg1",
                "pubkey": "pub1",
                "content": "older message",
                "created_at": 1710518400
            }
        ],
        "next_cursor": null
    });

    // limit=12 > 2 messages → not truncated.
    let ctx = parse_dm_response(json, 12).expect("should parse");
    match ctx {
        ConversationContext::Dm {
            messages,
            total,
            truncated,
        } => {
            // Should be reversed to chronological order.
            assert_eq!(messages.len(), 2);
            assert_eq!(messages[0].content, "older message");
            assert_eq!(messages[1].content, "newer message");
            assert!(!truncated);
            assert_eq!(total, 2);
        }
        _ => panic!("expected Dm context"),
    }
}

#[test]
fn test_parse_dm_response_truncated() {
    let json = json!({
        "messages": [
            {
                "event_id": "msg1",
                "pubkey": "pub1",
                "content": "message",
                "created_at": 1710518400
            }
        ],
        "next_cursor": "00000000660f5a80"
    });

    // limit=1 == 1 message → truncated.
    let ctx = parse_dm_response(json, 1).expect("should parse");
    match ctx {
        ConversationContext::Dm {
            truncated, total, ..
        } => {
            assert!(truncated);
            assert_eq!(total, 2); // 1 message + indicator
        }
        _ => panic!("expected Dm context"),
    }
}

#[test]
fn test_parse_dm_response_not_truncated_despite_cursor() {
    // Relay always sets next_cursor when page is non-empty, but if
    // returned count < limit, the page is complete.
    let json = json!({
        "messages": [
            {
                "event_id": "msg1",
                "pubkey": "pub1",
                "content": "only message",
                "created_at": 1710518400
            }
        ],
        "next_cursor": "00000000660f5a80"
    });

    // limit=12 > 1 message → NOT truncated despite next_cursor being set.
    let ctx = parse_dm_response(json, 12).expect("should parse");
    match ctx {
        ConversationContext::Dm {
            truncated, total, ..
        } => {
            assert!(!truncated, "should not be truncated when count < limit");
            assert_eq!(total, 1);
        }
        _ => panic!("expected Dm context"),
    }
}

#[test]
fn test_parse_dm_response_empty() {
    let json = json!({
        "messages": [],
        "next_cursor": null
    });
    assert!(parse_dm_response(json, 12).is_none());
}

#[test]
fn test_parse_dm_response_missing_messages_key() {
    let json = json!({ "data": [] });
    assert!(parse_dm_response(json, 12).is_none());
}

#[test]
fn test_parse_nostr_thread_response_marks_query_window_truncated() {
    let agent = Keys::generate();
    let root_id = "1111111111111111111111111111111111111111111111111111111111111111";
    let agent_hex = agent.public_key().to_hex();
    let json = json!([
        {
            "id": root_id,
            "pubkey": "rootpub",
            "content": "root",
            "created_at": 1000
        },
        {
            "id": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "pubkey": agent_hex,
            "content": "newest agent reply",
            "created_at": 4000
        },
        {
            "id": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            "pubkey": "humanpub",
            "content": "middle reply",
            "created_at": 3000
        },
        {
            "id": "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc",
            "pubkey": "oldpub",
            "content": "sentinel omitted reply",
            "created_at": 2000
        }
    ]);

    let ctx =
        parse_nostr_thread_response(json, root_id, 2, &agent.public_key()).expect("should parse");
    match ctx {
        ConversationContext::Thread {
            messages,
            total,
            root_present,
            truncated,
        } => {
            assert_eq!(messages.len(), 3); // root + 2 displayed replies
            assert_eq!(total, 4); // root + displayed replies + sentinel
            assert!(truncated);
            assert!(root_present);
            assert_eq!(messages[0].content, "root");
            assert_eq!(messages[1].content, "middle reply");
            assert_eq!(messages[2].content, "newest agent reply");
            assert!(messages
                .iter()
                .all(|msg| msg.content != "sentinel omitted reply"));
        }
        _ => panic!("expected Thread context"),
    }
}

#[test]
fn test_parse_nostr_thread_response_not_truncated_below_limit() {
    let agent = Keys::generate();
    let root_id = "1111111111111111111111111111111111111111111111111111111111111111";
    let json = json!([
        {
            "id": root_id,
            "pubkey": "rootpub",
            "content": "root",
            "created_at": 1000
        },
        {
            "id": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "pubkey": "replypub",
            "content": "reply",
            "created_at": 2000
        }
    ]);

    let ctx =
        parse_nostr_thread_response(json, root_id, 2, &agent.public_key()).expect("should parse");
    match ctx {
        ConversationContext::Thread {
            messages,
            total,
            root_present,
            truncated,
        } => {
            assert_eq!(messages.len(), 2);
            assert_eq!(total, 2);
            assert!(!truncated);
            assert!(root_present);
        }
        _ => panic!("expected Thread context"),
    }
}

#[test]
fn test_parse_nostr_thread_response_marks_missing_root_incomplete() {
    let agent = Keys::generate();
    let root_id = "1111111111111111111111111111111111111111111111111111111111111111";
    let json = json!([
        {
            "id": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "pubkey": "replypub1",
            "content": "first reply",
            "created_at": 2000
        },
        {
            "id": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            "pubkey": "replypub2",
            "content": "second reply",
            "created_at": 3000
        }
    ]);

    let ctx = parse_nostr_thread_response(json, root_id, 12, &agent.public_key())
        .expect("reply context should still be available");
    match ctx {
        ConversationContext::Thread {
            messages,
            total,
            root_present,
            truncated,
        } => {
            assert_eq!(messages.len(), 2);
            assert_eq!(total, 2);
            assert!(!truncated);
            assert!(!root_present);
        }
        _ => panic!("expected Thread context"),
    }
}

#[test]
fn test_parse_nostr_thread_response_keeps_agent_reply_outside_recent_window() {
    let agent = Keys::generate();
    let root_id = "1111111111111111111111111111111111111111111111111111111111111111";
    let agent_hex = agent.public_key().to_hex();
    let json = json!([
        {
            "id": root_id,
            "pubkey": "rootpub",
            "content": "root",
            "created_at": 1000
        },
        {
            "id": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "pubkey": "humanpub",
            "content": "newer human reply",
            "created_at": 5000
        },
        {
            "id": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            "pubkey": "humanpub",
            "content": "middle human reply",
            "created_at": 4000
        },
        {
            "id": "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc",
            "pubkey": "humanpub",
            "content": "oldest displayed reply without agent pin",
            "created_at": 3000
        },
        {
            "id": "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd",
            "pubkey": agent_hex,
            "content": "agent reply outside recent window",
            "created_at": 2000
        }
    ]);

    let ctx =
        parse_nostr_thread_response(json, root_id, 2, &agent.public_key()).expect("should parse");
    match ctx {
        ConversationContext::Thread { messages, .. } => {
            assert_eq!(messages.len(), 3); // root + 2 displayed replies
            assert_eq!(messages[0].content, "root");
            assert!(messages
                .iter()
                .any(|msg| msg.content == "agent reply outside recent window"));
            assert!(messages
                .iter()
                .any(|msg| msg.content == "newer human reply"));
            assert!(messages
                .iter()
                .all(|msg| msg.content != "middle human reply"));
            assert!(messages
                .iter()
                .all(|msg| msg.content != "oldest displayed reply without agent pin"));
        }
        _ => panic!("expected Thread context"),
    }
}

#[tokio::test]
async fn test_fetch_thread_context_uses_exact_count_when_above_sentinel_minimum() {
    let agent = Keys::generate();
    let root_id = "1111111111111111111111111111111111111111111111111111111111111111";
    let channel_id = Uuid::new_v4();
    let agent_pubkey = agent.public_key();
    let json = json!([
        thread_event(root_id, "rootpub", "root", 1000),
        thread_event(
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "humanpub",
            "newest reply",
            4000
        ),
        thread_event(
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            "humanpub",
            "middle reply",
            3000
        ),
        thread_event(
            "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc",
            "humanpub",
            "sentinel reply",
            2000
        )
    ]);

    let ctx = fetch_thread_context_with(
        channel_id,
        root_id,
        2,
        agent_pubkey,
        move |filters| {
            assert_thread_query_filters(&filters, channel_id, root_id, agent_pubkey, 3);
            std::future::ready(Ok(json.clone()))
        },
        move |filters| {
            assert_thread_count_filter(&filters, channel_id, root_id);
            std::future::ready(Ok(json!({ "count": 6 })))
        },
        ThreadContextSessionDelta {
            overfetch: false,
            delivered_ids: &HashSet::new(),
        },
    )
    .await
    .expect("thread context");

    match ctx {
        ConversationContext::Thread {
            messages,
            total,
            truncated,
            ..
        } => {
            assert!(truncated);
            assert_eq!(messages.len(), 3);
            assert_eq!(total, 7); // 6 replies + root
        }
        _ => panic!("expected Thread context"),
    }
}

#[tokio::test]
async fn test_fetch_thread_context_does_not_add_missing_root_to_exact_count() {
    let agent = Keys::generate();
    let root_id = "1111111111111111111111111111111111111111111111111111111111111111";
    let channel_id = Uuid::new_v4();
    let json = json!([
        thread_event(
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "humanpub",
            "newest reply",
            4000
        ),
        thread_event(
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            "humanpub",
            "middle reply",
            3000
        ),
        thread_event(
            "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc",
            "humanpub",
            "sentinel reply",
            2000
        )
    ]);

    let ctx = fetch_thread_context_with(
        channel_id,
        root_id,
        2,
        agent.public_key(),
        move |_filters| std::future::ready(Ok(json.clone())),
        |_filters| std::future::ready(Ok(json!({ "count": 6 }))),
        ThreadContextSessionDelta {
            overfetch: false,
            delivered_ids: &HashSet::new(),
        },
    )
    .await
    .expect("thread context");

    match ctx {
        ConversationContext::Thread {
            messages,
            total,
            root_present,
            truncated,
        } => {
            assert!(truncated);
            assert_eq!(messages.len(), 2);
            assert_eq!(total, 6);
            assert!(!root_present);
        }
        _ => panic!("expected Thread context"),
    }
}

#[tokio::test]
async fn test_fetch_thread_context_clamps_count_below_sentinel_minimum() {
    let agent = Keys::generate();
    let root_id = "1111111111111111111111111111111111111111111111111111111111111111";
    let channel_id = Uuid::new_v4();
    let json = json!([
        thread_event(root_id, "rootpub", "root", 1000),
        thread_event(
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "humanpub",
            "newest reply",
            4000
        ),
        thread_event(
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            "humanpub",
            "middle reply",
            3000
        ),
        thread_event(
            "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc",
            "humanpub",
            "sentinel reply",
            2000
        )
    ]);

    let ctx = fetch_thread_context_with(
        channel_id,
        root_id,
        2,
        agent.public_key(),
        move |_filters| std::future::ready(Ok(json.clone())),
        |_filters| std::future::ready(Ok(json!({ "count": 1 }))),
        ThreadContextSessionDelta {
            overfetch: false,
            delivered_ids: &HashSet::new(),
        },
    )
    .await
    .expect("thread context");

    match ctx {
        ConversationContext::Thread {
            messages,
            total,
            truncated,
            ..
        } => {
            assert!(truncated);
            assert_eq!(messages.len(), 3);
            assert_eq!(total, 4); // root + displayed replies + sentinel minimum
        }
        _ => panic!("expected Thread context"),
    }
}

#[tokio::test]
async fn test_fetch_thread_context_preserves_sentinel_minimum_when_count_fails() {
    let agent = Keys::generate();
    let root_id = "1111111111111111111111111111111111111111111111111111111111111111";
    let channel_id = Uuid::new_v4();
    let json = json!([
        thread_event(root_id, "rootpub", "root", 1000),
        thread_event(
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "humanpub",
            "newest reply",
            4000
        ),
        thread_event(
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            "humanpub",
            "middle reply",
            3000
        ),
        thread_event(
            "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc",
            "humanpub",
            "sentinel reply",
            2000
        )
    ]);

    let ctx = fetch_thread_context_with(
        channel_id,
        root_id,
        2,
        agent.public_key(),
        move |_filters| std::future::ready(Ok(json.clone())),
        |_filters| std::future::ready(Err(crate::relay::RelayError::Http("boom".into()))),
        ThreadContextSessionDelta {
            overfetch: false,
            delivered_ids: &HashSet::new(),
        },
    )
    .await
    .expect("thread context");

    match ctx {
        ConversationContext::Thread {
            messages,
            total,
            truncated,
            ..
        } => {
            assert!(truncated);
            assert_eq!(messages.len(), 3);
            assert_eq!(total, 4); // count failure leaves parser's sentinel minimum intact
        }
        _ => panic!("expected Thread context"),
    }
}

#[tokio::test]
async fn test_fetch_thread_context_deduplicates_and_pins_agent_reply() {
    let agent = Keys::generate();
    let agent_hex = agent.public_key().to_hex();
    let root_id = "1111111111111111111111111111111111111111111111111111111111111111";
    let channel_id = Uuid::new_v4();
    let json = json!([
        thread_event(root_id, "rootpub", "root", 1000),
        thread_event(
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "humanpub",
            "newer human reply",
            5000
        ),
        thread_event(
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            "humanpub",
            "middle human reply",
            4000
        ),
        thread_event(
            "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc",
            &agent_hex,
            "agent reply outside recent window",
            2000
        ),
        // Same event as the separately fetched author-filtered result; the
        // parser should deduplicate it before pinning.
        thread_event(
            "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc",
            &agent_hex,
            "agent reply outside recent window",
            2000
        )
    ]);

    let ctx = fetch_thread_context_with(
        channel_id,
        root_id,
        2,
        agent.public_key(),
        move |_filters| std::future::ready(Ok(json.clone())),
        |_filters| std::future::ready(Ok(json!({ "count": 3 }))),
        ThreadContextSessionDelta {
            overfetch: false,
            delivered_ids: &HashSet::new(),
        },
    )
    .await
    .expect("thread context");

    match ctx {
        ConversationContext::Thread {
            messages,
            total,
            truncated,
            ..
        } => {
            assert!(truncated);
            assert_eq!(total, 4);
            assert_eq!(messages.len(), 3);
            assert_eq!(
                messages
                    .iter()
                    .filter(|msg| msg.content == "agent reply outside recent window")
                    .count(),
                1,
                "separate agent-reply query must not duplicate the same event"
            );
            assert!(messages
                .iter()
                .any(|msg| msg.content == "newer human reply"));
            assert!(messages
                .iter()
                .all(|msg| msg.content != "middle human reply"));
        }
        _ => panic!("expected Thread context"),
    }
}

#[tokio::test]
async fn hydrated_thread_retains_same_key_reply_from_another_session() {
    let agent = Keys::generate();
    let agent_hex = agent.public_key().to_hex();
    let root_id = "1111111111111111111111111111111111111111111111111111111111111111";
    let channel_id = Uuid::new_v4();
    let json = json!([
        thread_event(root_id, "rootpub", "root", 1000),
        thread_event(
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "humanpub",
            "newer human reply",
            5000
        ),
        thread_event(
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            "humanpub",
            "middle human reply",
            4000
        ),
        thread_event(
            "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc",
            &agent_hex,
            "recent agent reply already in provider history",
            6000
        ),
        thread_event(
            "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd",
            &agent_hex,
            "same-key reply from another provider session",
            5500
        )
    ]);
    let delivered = HashSet::from([
        "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc".to_string(),
    ]);

    let ctx = fetch_thread_context_with(
        channel_id,
        root_id,
        3,
        agent.public_key(),
        move |filters| {
            assert_eq!(
                filters.len(),
                3,
                "same-key replies still require the agent pin query"
            );
            let replies = serde_json::to_value(&filters[1]).expect("serialize replies filter");
            assert!(replies.get("authors").is_none());
            assert_eq!(replies.get("limit"), Some(&json!(7)));
            std::future::ready(Ok(json.clone()))
        },
        |_filters| -> std::future::Ready<Result<serde_json::Value, crate::relay::RelayError>> {
            panic!("session-delta omission alone must not issue /count")
        },
        ThreadContextSessionDelta {
            overfetch: true,
            delivered_ids: &delivered,
        },
    )
    .await
    .expect("thread context");

    let ctx = conversation_context_delta(Some(ctx), &delivered, &HashSet::new())
        .expect("human context remains after hydrated-session filtering");

    let ConversationContext::Thread {
        messages,
        total,
        truncated,
        ..
    } = ctx
    else {
        panic!("expected thread context");
    };
    assert_eq!(total, 5);
    assert!(
        truncated,
        "omitted session history must be represented as a truncated context window"
    );
    assert!(messages
        .iter()
        .any(|message| message.content == "newer human reply"));
    assert!(messages
        .iter()
        .any(|message| message.content == "middle human reply"));
    assert!(messages
        .iter()
        .all(|message| message.content != "recent agent reply already in provider history"));
    assert!(messages
        .iter()
        .any(|message| message.content == "same-key reply from another provider session"));
}

#[tokio::test]
async fn test_fetch_thread_context_uses_distinct_fetched_replies_as_minimum() {
    let agent = Keys::generate();
    let agent_hex = agent.public_key().to_hex();
    let root_id = "1111111111111111111111111111111111111111111111111111111111111111";
    let channel_id = Uuid::new_v4();
    let json = json!([
        thread_event(root_id, "rootpub", "root", 1000),
        thread_event(
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "humanpub",
            "newest human reply",
            5000
        ),
        thread_event(
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            "humanpub",
            "middle human reply",
            4000
        ),
        thread_event(
            "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc",
            "humanpub",
            "sentinel human reply",
            3000
        ),
        thread_event(
            "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd",
            &agent_hex,
            "older distinct agent reply",
            2000
        )
    ]);

    let ctx = fetch_thread_context_with(
        channel_id,
        root_id,
        2,
        agent.public_key(),
        move |_filters| std::future::ready(Ok(json.clone())),
        |_filters| std::future::ready(Err(crate::relay::RelayError::Http("boom".into()))),
        ThreadContextSessionDelta {
            overfetch: false,
            delivered_ids: &HashSet::new(),
        },
    )
    .await
    .expect("thread context");

    match ctx {
        ConversationContext::Thread {
            messages,
            total,
            truncated,
            ..
        } => {
            assert!(truncated);
            assert_eq!(messages.len(), 3);
            assert_eq!(
                total, 5,
                "root plus all four distinct fetched replies prove the lower bound"
            );
            assert!(messages
                .iter()
                .any(|msg| msg.content == "older distinct agent reply"));
            assert!(messages
                .iter()
                .any(|msg| msg.content == "newest human reply"));
            assert!(messages
                .iter()
                .all(|msg| msg.content != "middle human reply"));
            assert!(messages
                .iter()
                .all(|msg| msg.content != "sentinel human reply"));
        }
        _ => panic!("expected Thread context"),
    }
}

fn assert_thread_query_filters(
    filters: &[nostr::Filter],
    channel_id: Uuid,
    root_id: &str,
    agent_pubkey: nostr::PublicKey,
    reply_limit: u64,
) {
    assert_eq!(
        filters.len(),
        3,
        "root, recent replies, and agent reply filters"
    );

    let root = serde_json::to_value(&filters[0]).expect("serialize root filter");
    assert_eq!(root.get("ids"), Some(&json!([root_id])));
    assert!(root.get("limit").is_none());

    let replies = serde_json::to_value(&filters[1]).expect("serialize replies filter");
    assert_eq!(replies.get("kinds"), Some(&json!([9, 40002])));
    assert_eq!(replies.get("#e"), Some(&json!([root_id])));
    assert_eq!(replies.get("#h"), Some(&json!([channel_id.to_string()])));
    assert_eq!(replies.get("limit"), Some(&json!(reply_limit)));
    assert!(replies.get("authors").is_none());

    let agent = serde_json::to_value(&filters[2]).expect("serialize agent filter");
    assert_eq!(agent.get("kinds"), Some(&json!([9, 40002])));
    assert_eq!(agent.get("#e"), Some(&json!([root_id])));
    assert_eq!(agent.get("#h"), Some(&json!([channel_id.to_string()])));
    assert_eq!(agent.get("authors"), Some(&json!([agent_pubkey.to_hex()])));
    assert_eq!(agent.get("limit"), Some(&json!(1)));
}

fn assert_thread_count_filter(filters: &[nostr::Filter], channel_id: Uuid, root_id: &str) {
    assert_eq!(filters.len(), 1, "count should query only matching replies");

    let count = serde_json::to_value(&filters[0]).expect("serialize count filter");
    assert_eq!(count.get("kinds"), Some(&json!([9, 40002])));
    assert_eq!(count.get("#e"), Some(&json!([root_id])));
    assert_eq!(count.get("#h"), Some(&json!([channel_id.to_string()])));
    assert_eq!(count.get("limit"), Some(&json!(0)));
    assert!(count.get("ids").is_none());
    assert!(count.get("authors").is_none());
}

fn thread_event(id: &str, pubkey: &str, content: &str, created_at: u64) -> serde_json::Value {
    json!({
        "id": id,
        "pubkey": pubkey,
        "content": content,
        "created_at": created_at
    })
}

// ── channel context (S4) ──────────────────────────────────────────────────

fn hex_id(seed: char) -> String {
    std::iter::repeat_n(seed, 64).collect()
}

/// The window is the newest `limit` messages, rendered oldest-first, and the
/// extra message the sentinel query returns proves truncation rather than
/// being displayed.
#[test]
fn test_parse_channel_response_keeps_newest_window_in_chronological_order() {
    let agent = Keys::generate();
    let json = json!([
        thread_event(&hex_id('a'), "humanpub", "newest", 4000),
        thread_event(&hex_id('b'), "humanpub", "middle", 3000),
        thread_event(&hex_id('c'), "humanpub", "sentinel", 2000),
    ]);

    match parse_nostr_channel_response(json, 2, &agent.public_key()).expect("channel context") {
        ConversationContext::Channel {
            messages,
            total,
            truncated,
        } => {
            assert!(truncated);
            assert_eq!(
                messages
                    .iter()
                    .map(|m| m.content.as_str())
                    .collect::<Vec<_>>(),
                vec!["middle", "newest"]
            );
            // All three distinct messages are proven history.
            assert_eq!(total, 3);
        }
        other => panic!("expected Channel context, got {other:?}"),
    }
}

/// An agent that cannot see its own last message in a busy channel will
/// re-litigate decisions it already made. Its newest message displaces the
/// oldest message in the window rather than being dropped with the rest.
#[test]
fn test_parse_channel_response_pins_agents_own_newest_message() {
    let agent = Keys::generate();
    let agent_hex = agent.public_key().to_hex();
    let json = json!([
        thread_event(&hex_id('a'), "humanpub", "newest human", 5000),
        thread_event(&hex_id('b'), "humanpub", "second human", 4000),
        thread_event(&hex_id('c'), &agent_hex, "agent commitment", 2000),
        thread_event(&hex_id('d'), "humanpub", "oldest human", 1000),
    ]);

    match parse_nostr_channel_response(json, 2, &agent.public_key()).expect("channel context") {
        ConversationContext::Channel { messages, .. } => {
            let contents: Vec<&str> = messages.iter().map(|m| m.content.as_str()).collect();
            assert!(
                contents.contains(&"agent commitment"),
                "agent's own message must survive the window: {contents:?}"
            );
            assert!(contents.contains(&"newest human"), "got {contents:?}");
            assert!(!contents.contains(&"second human"), "got {contents:?}");
        }
        other => panic!("expected Channel context, got {other:?}"),
    }
}

/// The agent-pinning filter overlaps the window filter, so the relay can
/// return the same event twice. Counting it twice would inflate the total.
#[test]
fn test_parse_channel_response_dedups_overlapping_agent_filter() {
    let agent = Keys::generate();
    let agent_hex = agent.public_key().to_hex();
    let duplicate = thread_event(&hex_id('a'), &agent_hex, "only message", 1000);
    let json = json!([duplicate.clone(), duplicate]);

    match parse_nostr_channel_response(json, 50, &agent.public_key()).expect("channel context") {
        ConversationContext::Channel {
            messages,
            total,
            truncated,
        } => {
            assert_eq!(messages.len(), 1);
            assert_eq!(total, 1);
            assert!(!truncated);
        }
        other => panic!("expected Channel context, got {other:?}"),
    }
}

#[test]
fn test_parse_channel_response_empty_is_none() {
    let agent = Keys::generate();
    assert!(parse_nostr_channel_response(json!([]), 50, &agent.public_key()).is_none());
}

#[tokio::test]
async fn test_fetch_channel_context_queries_window_and_agent_pin() {
    let agent = Keys::generate();
    let agent_pubkey = agent.public_key();
    let channel_id = Uuid::new_v4();
    let json = json!([thread_event(&hex_id('a'), "humanpub", "hello", 1000)]);

    fetch_channel_context_with(
        channel_id,
        50,
        agent_pubkey,
        move |filters| {
            assert_eq!(filters.len(), 2, "window and agent-pin filters");
            let window = serde_json::to_value(&filters[0]).expect("serialize window filter");
            assert_eq!(window.get("kinds"), Some(&json!([9, 40002])));
            assert_eq!(window.get("#h"), Some(&json!([channel_id.to_string()])));
            // limit + 1: the sentinel that proves truncation.
            assert_eq!(window.get("limit"), Some(&json!(51)));
            assert!(window.get("authors").is_none());
            assert!(
                window.get("#e").is_none(),
                "channel scope, not thread scope"
            );

            let pin = serde_json::to_value(&filters[1]).expect("serialize pin filter");
            assert_eq!(pin.get("authors"), Some(&json!([agent_pubkey.to_hex()])));
            assert_eq!(pin.get("limit"), Some(&json!(1)));
            std::future::ready(Ok(json.clone()))
        },
        |_filters| std::future::ready(Ok(json!({ "count": 0 }))),
        true,
    )
    .await
    .expect("channel context");
}

#[tokio::test]
async fn test_fetch_channel_context_uses_exact_count_when_truncated() {
    let agent = Keys::generate();
    let channel_id = Uuid::new_v4();
    let json = json!([
        thread_event(&hex_id('a'), "humanpub", "newest", 3000),
        thread_event(&hex_id('b'), "humanpub", "middle", 2000),
        thread_event(&hex_id('c'), "humanpub", "sentinel", 1000),
    ]);

    let ctx = fetch_channel_context_with(
        channel_id,
        2,
        agent.public_key(),
        move |_filters| std::future::ready(Ok(json.clone())),
        move |filters| {
            assert_eq!(filters.len(), 1);
            let count = serde_json::to_value(&filters[0]).expect("serialize count filter");
            assert_eq!(count.get("#h"), Some(&json!([channel_id.to_string()])));
            assert_eq!(count.get("limit"), Some(&json!(0)));
            assert!(count.get("authors").is_none());
            std::future::ready(Ok(json!({ "count": 812 })))
        },
        true,
    )
    .await
    .expect("channel context");

    match ctx {
        ConversationContext::Channel {
            messages,
            total,
            truncated,
        } => {
            assert!(truncated);
            assert_eq!(messages.len(), 2);
            assert_eq!(total, 812);
        }
        other => panic!("expected Channel context, got {other:?}"),
    }
}

/// `/count` is a second request. If messages are deleted between the two, an
/// exact count below the already-proven sentinel minimum would render an
/// impossible label like `3 of 2 messages`.
#[tokio::test]
async fn test_fetch_channel_context_never_renders_count_below_sentinel_minimum() {
    let agent = Keys::generate();
    let json = json!([
        thread_event(&hex_id('a'), "humanpub", "newest", 3000),
        thread_event(&hex_id('b'), "humanpub", "middle", 2000),
        thread_event(&hex_id('c'), "humanpub", "sentinel", 1000),
    ]);

    let ctx = fetch_channel_context_with(
        Uuid::new_v4(),
        2,
        agent.public_key(),
        move |_filters| std::future::ready(Ok(json.clone())),
        |_filters| std::future::ready(Ok(json!({ "count": 1 }))),
        true,
    )
    .await
    .expect("channel context");

    match ctx {
        ConversationContext::Channel { total, .. } => assert_eq!(total, 3),
        other => panic!("expected Channel context, got {other:?}"),
    }
}

/// A failed `/count` must degrade to the sentinel-proven minimum, not drop
/// the context the agent already has.
#[tokio::test]
async fn test_fetch_channel_context_falls_back_when_count_fails() {
    let agent = Keys::generate();
    let json = json!([
        thread_event(&hex_id('a'), "humanpub", "newest", 3000),
        thread_event(&hex_id('b'), "humanpub", "middle", 2000),
        thread_event(&hex_id('c'), "humanpub", "sentinel", 1000),
    ]);

    let ctx = fetch_channel_context_with(
        Uuid::new_v4(),
        2,
        agent.public_key(),
        move |_filters| std::future::ready(Ok(json.clone())),
        |_filters| {
            std::future::ready(Err(crate::relay::RelayError::Http(
                "count unavailable".into(),
            )))
        },
        true,
    )
    .await
    .expect("channel context");

    match ctx {
        ConversationContext::Channel {
            total, truncated, ..
        } => {
            assert!(truncated);
            assert_eq!(total, 3);
        }
        other => panic!("expected Channel context, got {other:?}"),
    }
}

#[test]
fn test_json_to_context_message_integer_timestamp() {
    let obj = json!({
        "pubkey": "abc",
        "content": "hello",
        "created_at": 1710518400
    });
    let msg = json_to_context_message(&obj).expect("should parse");
    assert_eq!(msg.pubkey, "abc");
    assert_eq!(msg.content, "hello");
    assert!(msg.timestamp.contains("2024")); // 1710518400 = 2024-03-15
}

#[test]
fn test_json_to_context_message_string_timestamp() {
    let obj = json!({
        "pubkey": "abc",
        "content": "hello",
        "created_at": "2026-03-15T16:30:00+00:00"
    });
    let msg = json_to_context_message(&obj).expect("should parse");
    assert_eq!(msg.timestamp, "2026-03-15T16:30:00+00:00");
}

#[test]
fn test_json_to_context_message_missing_content() {
    let obj = json!({ "pubkey": "abc" });
    assert!(json_to_context_message(&obj).is_none());
}

#[test]
fn test_collect_prompt_pubkeys_includes_authors_mentions_and_context() {
    let keys = Keys::generate();
    let p_tag = Tag::parse([
        "p",
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    ])
    .unwrap();
    let event = EventBuilder::new(Kind::Custom(9), "hello")
        .tags([p_tag])
        .sign_with_keys(&keys)
        .unwrap();
    let author_hex = event.pubkey.to_hex();
    let channel_id = Uuid::new_v4();
    let batch = FlushBatch {
        channel_id,
        scope: SessionScope::Conversation { channel_id },
        events: vec![crate::queue::BatchEvent {
            edit: None,
            event,
            prompt_tag: "@mention".into(),
            received_at: std::time::Instant::now(),
            requester: None,
        }],
        cancelled_events: vec![],
        cancel_reason: None,
    };
    let context = ConversationContext::Thread {
        messages: vec![ContextMessage {
            event_id: String::new(),
            pubkey: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".into(),
            timestamp: "2026-03-25T05:51:25Z".into(),
            content: "follow up".into(),
        }],
        total: 1,
        root_present: true,
        truncated: false,
    };

    let pubkeys = collect_prompt_pubkeys(&batch, Some(&context));

    let mut expected = vec![
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string(),
        author_hex,
        "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_string(),
    ];
    expected.sort();

    assert_eq!(pubkeys, expected);
}

#[test]
fn test_parse_kind0_profile_lookup_extracts_display_name_and_nip05() {
    let lookup = parse_kind0_profile_lookup(json!([
            {
                "id": "0000000000000000000000000000000000000000000000000000000000000001",
                "pubkey": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "kind": 0,
                "content": "{\"display_name\":\"Wes\",\"nip05\":\"wes@example.com\"}",
                "created_at": 1000,
                "tags": [],
                "sig": "0000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000"
            }
        ]))
        .expect("lookup should parse");

    assert_eq!(
        lookup.get("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
        Some(&PromptProfile {
            display_name: Some("Wes".into()),
            nip05_handle: Some("wes@example.com".into()),
            is_agent: false,
        })
    );
}

#[test]
fn test_profile_event_is_agent_detects_nip_oa_auth_tag() {
    // Agent profile carries a 4-element NIP-OA ["auth", owner, cond, sig] tag.
    let agent_ev = json!({
        "pubkey": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        "tags": [["auth", "owner_pk", "conditions", "sig"]],
    });
    assert!(profile_event_is_agent(&agent_ev));

    // Human profile: no auth tag.
    let human_ev = json!({ "pubkey": "bbbb", "tags": [["t", "topic"]] });
    assert!(!profile_event_is_agent(&human_ev));

    // Empty / missing tags → not an agent.
    assert!(!profile_event_is_agent(&json!({ "tags": [] })));
    assert!(!profile_event_is_agent(&json!({})));

    // Malformed auth tag (wrong arity) → not treated as an agent.
    let malformed = json!({ "tags": [["auth", "owner_pk"]] });
    assert!(!profile_event_is_agent(&malformed));
}

#[test]
fn test_parse_kind0_profile_lookup_returns_none_for_empty() {
    assert!(parse_kind0_profile_lookup(json!([])).is_none());
    assert!(parse_kind0_profile_lookup(json!({})).is_none());
}

fn context_message(event_id: &str, content: &str) -> ContextMessage {
    ContextMessage {
        event_id: event_id.to_string(),
        pubkey: "author".into(),
        timestamp: "2026-08-09T00:00:00Z".into(),
        content: content.into(),
    }
}

#[tokio::test]
async fn run_prompt_task_observes_thread_root_only_for_thread_scope() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let channel_id = Uuid::new_v4();
    let root = "a".repeat(64);
    for (scope, expected_root) in [
        (thread_scope(channel_id, &root), Some(root.as_str())),
        (conv(channel_id), None),
    ] {
        let acp = AcpClient::spawn("bash", &["-c".into(), "exec sleep 30".into()], &[], false)
            .await
            .expect("spawn observer test ACP process");
        let mut agent = OwnedAgent {
            index: 0,
            acp,
            state: SessionState::default(),
            model_capabilities: None,
            desired_model: None,
            model_overridden: false,
            desired_model_request_id: None,
            desired_model_pending_ack: false,
            startup_effort: None,
            agent_name: "observer-test-agent".into(),
            goose_system_prompt_supported: None,
            protocol_version: 1,
        };
        let observer = observer::ObserverHandle::in_process();
        let mut observer_rx = observer.subscribe();
        agent.acp.set_observer(Some(observer.clone()), 0);
        let batch = FlushBatch {
            channel_id,
            scope,
            events: vec![],
            cancelled_events: vec![],
            cancel_reason: None,
        };
        let mut ctx = make_prompt_context_no_owner();
        ctx.turn_liveness_interval = Duration::from_millis(10);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind channel context server");
        ctx.rest_client.base_url = format!("http://{}", listener.local_addr().unwrap());
        let (request_tx, request_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0; 8192];
            assert!(socket.read(&mut request).await.unwrap() > 0);
            request_tx.send(()).unwrap();
            // Hold the real lookup open until a liveness frame is observed.
            let _ = release_rx.await;
            socket
                    .write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .await
                    .unwrap();
        });
        ctx.channel_info = ChannelInfoResolver::new(
            HashMap::from([(
                channel_id,
                crate::relay::ChannelInfo {
                    name: "test-channel".into(),
                    channel_type: "stream".into(),
                    description: None,
                },
            )]),
            ctx.rest_client.clone(),
        );
        let (result_tx, mut result_rx) = mpsc::unbounded_channel();
        let prompt = tokio::spawn(run_prompt_task(
            agent,
            Some(batch),
            None,
            Arc::new(ctx),
            result_tx,
            None,
            "observer-test-turn".into(),
            Default::default(),
        ));
        let liveness = tokio::time::timeout(Duration::from_secs(5), async {
            request_rx.await.expect("channel context lookup started");
            loop {
                let event = observer_rx.recv().await.expect("observer frame");
                if event.kind == "turn_liveness" {
                    return event;
                }
            }
        })
        .await;
        // Release the fixture and shut down ACP before asserting the frame.
        release_tx.send(()).unwrap();
        prompt.await.expect("prompt task completed");
        server.await.expect("channel context server completed");
        let mut result = result_rx.recv().await.expect("prompt result");
        assert!(matches!(
            result.outcome,
            PromptOutcome::ProjectContextIndeterminate(_)
        ));
        result.agent.acp.shutdown().await;
        let starts: Vec<_> = observer
            .snapshot()
            .into_iter()
            .filter(|event| event.kind == "turn_started")
            .collect();
        assert_eq!(starts.len(), 1);
        assert_eq!(
            starts[0].payload.get("threadRootEventId"),
            expected_root.map(serde_json::Value::from).as_ref(),
            "turn start must identify only the canonical thread scope"
        );
        let liveness = liveness.expect("liveness during channel context lookup");
        assert_eq!(
            liveness.payload.get("threadRootEventId"),
            expected_root.map(serde_json::Value::from).as_ref(),
            "production liveness wiring must identify only the canonical thread scope"
        );
    }
}

#[tokio::test]
async fn run_prompt_task_commits_standing_context_only_after_acp_success() {
    let capture = std::env::temp_dir().join(format!(
        "buzz-acp-standing-lifecycle-{}.ndjson",
        Uuid::new_v4()
    ));
    let quoted_capture = capture.to_string_lossy().replace('\'', "'\\''");
    let script = format!(
        r#"count=0
while IFS= read -r line; do
  printf '%s\n' "$line" >> '{quoted_capture}'
  count=$((count + 1))
  if [ "$count" -eq 1 ]; then
    printf '%s\n' '{{"jsonrpc":"2.0","id":0,"error":{{"code":-32000,"message":"retry me"}}}}'
  else
    printf '%s\n' "{{\"jsonrpc\":\"2.0\",\"id\":$((count - 1)),\"result\":{{\"stopReason\":\"end_turn\"}}}}"
  fi
done"#
    );
    let acp = AcpClient::spawn("bash", &["-c".to_string(), script], &[], false)
        .await
        .expect("spawn lifecycle ACP script");
    let mut agent = OwnedAgent {
        index: 0,
        acp,
        state: SessionState::default(),
        model_capabilities: None,
        desired_model: None,
        model_overridden: false,
        desired_model_request_id: None,
        desired_model_pending_ack: false,
        startup_effort: None,
        agent_name: "legacy-test-agent".into(),
        goose_system_prompt_supported: None,
        protocol_version: 1,
    };
    agent.state.heartbeat_session = Some("live-session".into());

    let mut ctx = make_prompt_context_no_owner();
    ctx.base_prompt = Some("standing-once".into());
    let ctx = Arc::new(ctx);
    let (result_tx, mut result_rx) = mpsc::unbounded_channel();

    for turn in 1..=3 {
        run_prompt_task(
            agent,
            None,
            Some(format!("heartbeat-{turn}")),
            Arc::clone(&ctx),
            result_tx.clone(),
            None,
            format!("turn-{turn}"),
            Default::default(),
        )
        .await;
        let result = result_rx.recv().await.expect("prompt result");
        match turn {
            1 => assert!(matches!(result.outcome, PromptOutcome::Error(_))),
            _ => assert!(matches!(
                result.outcome,
                PromptOutcome::Ok(StopReason::EndTurn)
            )),
        }
        assert_eq!(
            result.agent.state.heartbeat_standing_context_sent,
            turn >= 2,
            "failed first delivery must not commit; first success must commit"
        );
        agent = result.agent;
    }
    agent.acp.shutdown().await;

    let requests: Vec<serde_json::Value> = std::fs::read_to_string(&capture)
        .expect("read captured ACP requests")
        .lines()
        .map(|line| serde_json::from_str(line).expect("captured request is JSON"))
        .collect();
    std::fs::remove_file(&capture).expect("remove ACP capture");
    assert_eq!(requests.len(), 3);
    let prompt_text = |index: usize| {
        requests[index]["params"]["prompt"][0]["text"]
            .as_str()
            .expect("text prompt")
    };
    assert_eq!(
        prompt_text(0),
        "<base>\nstanding-once\n</base>\n\nheartbeat-1"
    );
    assert_eq!(
        prompt_text(1),
        "<base>\nstanding-once\n</base>\n\nheartbeat-2",
        "retry after ACP failure must resend standing context"
    );
    assert_eq!(
        prompt_text(2),
        "heartbeat-3",
        "turn after ACP success must omit standing context"
    );
}

#[tokio::test]
async fn channel_prompt_commits_delivery_state_only_after_acp_success() {
    let capture = std::env::temp_dir().join(format!(
        "buzz-acp-channel-delivery-lifecycle-{}.ndjson",
        Uuid::new_v4()
    ));
    let quoted_capture = capture.to_string_lossy().replace('\'', "'\\''");
    let script = format!(
        r#"count=0
while IFS= read -r line; do
  printf '%s\n' "$line" >> '{quoted_capture}'
  count=$((count + 1))
  if [ "$count" -eq 1 ]; then
    printf '%s\n' '{{"jsonrpc":"2.0","id":0,"error":{{"code":-32000,"message":"retry me"}}}}'
  else
    printf '%s\n' "{{\"jsonrpc\":\"2.0\",\"id\":$((count - 1)),\"result\":{{\"stopReason\":\"end_turn\"}}}}"
  fi
done"#
    );
    let acp = AcpClient::spawn("bash", &["-c".to_string(), script], &[], false)
        .await
        .expect("spawn channel lifecycle ACP script");
    let channel_id = Uuid::new_v4();
    let mut agent = OwnedAgent {
        index: 0,
        acp,
        state: SessionState::default(),
        model_capabilities: None,
        desired_model: None,
        model_overridden: false,
        desired_model_request_id: None,
        desired_model_pending_ack: false,
        startup_effort: None,
        agent_name: "legacy-test-agent".into(),
        goose_system_prompt_supported: None,
        protocol_version: 1,
    };
    agent
        .state
        .sessions
        .insert(conv(channel_id), "live-session".into());
    agent
        .state
        .deliveries
        .insert(conv(channel_id), ChannelDeliveryState::default());

    let mut ctx = make_prompt_context_no_owner();
    ctx.base_prompt = Some("standing-once".into());
    let ctx = Arc::new(ctx);
    let (result_tx, mut result_rx) = mpsc::unbounded_channel();

    for turn in 1..=3 {
        let event = EventBuilder::new(Kind::Custom(9), format!("channel-{turn}"))
            .sign_with_keys(&Keys::generate())
            .unwrap();
        let event_id = event.id.to_hex();
        let batch = FlushBatch {
            channel_id,
            scope: SessionScope::Conversation { channel_id },
            events: vec![crate::queue::BatchEvent {
                edit: None,
                event,
                prompt_tag: "test".into(),
                received_at: std::time::Instant::now(),
                requester: None,
            }],
            cancelled_events: vec![],
            cancel_reason: None,
        };
        run_prompt_task(
            agent,
            Some(batch),
            None,
            Arc::clone(&ctx),
            result_tx.clone(),
            None,
            format!("turn-{turn}"),
            Default::default(),
        )
        .await;
        let result = result_rx.recv().await.expect("prompt result");
        match turn {
            1 => assert!(matches!(result.outcome, PromptOutcome::Error(_))),
            _ => assert!(matches!(
                result.outcome,
                PromptOutcome::Ok(StopReason::EndTurn)
            )),
        }
        let delivery = &result.agent.state.deliveries[&conv(channel_id)];
        assert_eq!(
            delivery.standing_context_sent,
            turn >= 2,
            "failed channel delivery must not commit; first success must commit"
        );
        assert_eq!(
            delivery.delivered_event_ids.contains(&event_id),
            turn >= 2,
            "channel event IDs must commit only after ACP success"
        );
        assert!(
            delivery.hydrated_thread_roots.is_empty(),
            "a successful turn without fetched thread context must not hydrate a root"
        );
        agent = result.agent;
    }
    agent.acp.shutdown().await;

    let requests: Vec<serde_json::Value> = std::fs::read_to_string(&capture)
        .expect("read captured ACP requests")
        .lines()
        .map(|line| serde_json::from_str(line).expect("captured request is JSON"))
        .collect();
    std::fs::remove_file(&capture).expect("remove ACP capture");
    let prompt_text = |index: usize| {
        requests[index]["params"]["prompt"][0]["text"]
            .as_str()
            .expect("text prompt")
    };
    assert!(prompt_text(0).contains("<base>\nstanding-once\n</base>"));
    assert!(
        prompt_text(1).contains("<base>\nstanding-once\n</base>"),
        "retry after channel ACP failure must resend standing context"
    );
    assert!(
        !prompt_text(2).contains("<base>\nstanding-once\n</base>"),
        "turn after channel ACP success must omit standing context"
    );
}

#[tokio::test]
async fn hydrated_thread_prompt_omits_agent_reply_but_keeps_new_human_context() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let channel_id = Uuid::new_v4();
    let agent_keys = Keys::generate();
    let human_keys = Keys::generate();
    let h_tag = Tag::parse(["h", channel_id.to_string().as_str()]).unwrap();
    let root = EventBuilder::new(Kind::Custom(9), "original question")
        .tags([h_tag.clone()])
        .sign_with_keys(&human_keys)
        .unwrap();
    let root_id = root.id.to_hex();
    let reply_tag = Tag::parse(["e", root_id.as_str(), "", "reply"]).unwrap();
    let agent_reply = EventBuilder::new(
        Kind::Custom(9),
        "agent reply already retained in the provider session",
    )
    .tags([h_tag.clone(), reply_tag.clone()])
    .sign_with_keys(&agent_keys)
    .unwrap();
    let intervening_human = EventBuilder::new(Kind::Custom(9), "new human context")
        .tags([h_tag.clone(), reply_tag.clone()])
        .sign_with_keys(&human_keys)
        .unwrap();
    let trigger = EventBuilder::new(Kind::Custom(9), "follow-up mention")
        .tags([h_tag, reply_tag])
        .sign_with_keys(&human_keys)
        .unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind context server");
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let first_response_body = serde_json::to_string(&vec![root.clone(), agent_reply.clone()])
        .expect("serialize first context response");
    let response_body = serde_json::to_string(&vec![
        root.clone(),
        agent_reply,
        intervening_human,
        trigger.clone(),
    ])
    .unwrap();
    let server_root_id = root_id.clone();
    let server = tokio::spawn(async move {
        let mut served_first_context = false;
        while let Ok((mut socket, _)) = listener.accept().await {
            let mut request = vec![0; 16 * 1024];
            let read = socket.read(&mut request).await.unwrap_or(0);
            let request = String::from_utf8_lossy(&request[..read]);
            let body = if request.contains(&server_root_id) && !served_first_context {
                served_first_context = true;
                &first_response_body
            } else {
                &response_body
            };
            let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(), body
                );
            let _ = socket.write_all(response.as_bytes()).await;
        }
    });

    let capture = std::env::temp_dir().join(format!(
        "buzz-acp-hydrated-thread-wire-{}.ndjson",
        Uuid::new_v4()
    ));
    let quoted_capture = capture.to_string_lossy().replace('\'', "'\\''");
    let script = format!(
        r#"count=0
while IFS= read -r line; do
  printf '%s\n' "$line" >> '{quoted_capture}'
  printf '%s\n' "{{\"jsonrpc\":\"2.0\",\"id\":$count,\"result\":{{\"stopReason\":\"end_turn\"}}}}"
  count=$((count + 1))
done"#
    );
    let acp = AcpClient::spawn("bash", &["-c".into(), script], &[], false)
        .await
        .expect("spawn wire-capture ACP");
    let scope = SessionScope::Thread {
        channel_id,
        root_event_id: root_id.clone(),
    };
    let mut agent = OwnedAgent {
        index: 0,
        acp,
        state: SessionState::default(),
        model_capabilities: None,
        desired_model: None,
        model_overridden: false,
        desired_model_request_id: None,
        desired_model_pending_ack: false,
        startup_effort: None,
        agent_name: "legacy-test-agent".into(),
        goose_system_prompt_supported: None,
        protocol_version: 1,
    };
    agent
        .state
        .sessions
        .insert(scope.clone(), "live-session".into());
    agent
        .state
        .deliveries
        .insert(scope.clone(), ChannelDeliveryState::default());

    let make_context = |context_message_limit| {
        let mut ctx = make_prompt_context_impl(&agent_keys, None);
        ctx.context_message_limit = context_message_limit;
        ctx.rest_client.base_url = base_url.clone();
        ctx.channel_info = ChannelInfoResolver::new(
            HashMap::from([(
                channel_id,
                crate::relay::ChannelInfo {
                    name: "test-thread".into(),
                    channel_type: "stream".into(),
                    description: None,
                },
            )]),
            RestClient {
                http: reqwest::Client::new(),
                base_url: base_url.clone(),
                keys: agent_keys.clone(),
                auth_tag_json: None,
            },
        );
        ctx
    };
    let first_batch = FlushBatch {
        channel_id,
        scope: scope.clone(),
        events: vec![crate::queue::BatchEvent {
            edit: None,
            event: root,
            prompt_tag: "@mention".into(),
            received_at: std::time::Instant::now(),
            requester: None,
        }],
        cancelled_events: vec![],
        cancel_reason: None,
    };
    let follow_up_batch = FlushBatch {
        channel_id,
        scope: scope.clone(),
        events: vec![crate::queue::BatchEvent {
            edit: None,
            event: trigger,
            prompt_tag: "@mention".into(),
            received_at: std::time::Instant::now(),
            requester: None,
        }],
        cancelled_events: vec![],
        cancel_reason: None,
    };
    let (result_tx, mut result_rx) = mpsc::unbounded_channel();
    run_prompt_task(
        agent,
        Some(first_batch),
        None,
        Arc::new(make_context(10)),
        result_tx.clone(),
        None,
        "first-turn".into(),
        Default::default(),
    )
    .await;
    let first_result = result_rx.recv().await.expect("first prompt result");
    assert!(matches!(
        first_result.outcome,
        PromptOutcome::Ok(StopReason::EndTurn)
    ));
    assert!(first_result.agent.state.deliveries[&scope]
        .hydrated_thread_roots
        .contains(&root_id));

    run_prompt_task(
        first_result.agent,
        Some(follow_up_batch),
        None,
        Arc::new(make_context(10)),
        result_tx,
        None,
        "follow-up-turn".into(),
        Default::default(),
    )
    .await;
    let mut result = result_rx.recv().await.expect("prompt result");
    assert!(matches!(
        result.outcome,
        PromptOutcome::Ok(StopReason::EndTurn)
    ));
    assert!(result.agent.state.deliveries[&scope]
        .hydrated_thread_roots
        .contains(&root_id));
    result.agent.acp.shutdown().await;
    server.abort();

    let requests: Vec<serde_json::Value> = std::fs::read_to_string(&capture)
        .expect("read prompt capture")
        .lines()
        .map(|line| serde_json::from_str(line).expect("captured prompt JSON"))
        .collect();
    std::fs::remove_file(&capture).expect("remove prompt capture");
    assert_eq!(requests.len(), 2);
    let wire = requests[1]["params"]["prompt"]
        .as_array()
        .expect("prompt blocks")
        .iter()
        .filter_map(|block| block["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(wire.contains("new human context"));
    assert!(!wire.contains("agent reply already retained in the provider session"));
    assert!(wire.contains("follow-up mention"));
    assert!(wire.contains("truncated=\"true\""));
    assert!(wire.contains("buzz messages thread"));
}

#[tokio::test]
async fn merged_cancel_prompt_commits_and_deduplicates_all_rendered_event_ids() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let channel_id = Uuid::new_v4();
    let keys = Keys::generate();
    let carry_over = EventBuilder::new(Kind::Custom(9), "merged carry-over sentinel")
        .sign_with_keys(&keys)
        .unwrap();
    let carry_over_id = carry_over.id.to_hex();
    let new_event = EventBuilder::new(Kind::Custom(9), "merged new-event sentinel")
        .sign_with_keys(&keys)
        .unwrap();
    let new_event_id = new_event.id.to_hex();
    let next_event = EventBuilder::new(Kind::Custom(9), "ordinary next-turn sentinel")
        .sign_with_keys(&keys)
        .unwrap();
    let merged_batch = FlushBatch {
        channel_id,
        scope: SessionScope::Conversation { channel_id },
        events: vec![crate::queue::BatchEvent {
            edit: None,
            event: new_event.clone(),
            prompt_tag: "test".into(),
            received_at: std::time::Instant::now(),
            requester: None,
        }],
        cancelled_events: vec![crate::queue::BatchEvent {
            edit: None,
            event: carry_over.clone(),
            prompt_tag: "test".into(),
            received_at: std::time::Instant::now(),
            requester: None,
        }],
        cancel_reason: Some(crate::queue::CancelReason::Steer),
    };
    let next_batch = FlushBatch {
        channel_id,
        scope: SessionScope::Conversation { channel_id },
        events: vec![crate::queue::BatchEvent {
            edit: None,
            event: next_event,
            prompt_tag: "test".into(),
            received_at: std::time::Instant::now(),
            requester: None,
        }],
        cancelled_events: vec![],
        cancel_reason: None,
    };

    // Return both merged events as DM history. They must be excluded from
    // the merged prompt's context and, after success, from the next turn.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind context server");
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let response_body = serde_json::to_string(&vec![carry_over, new_event]).unwrap();
    let server = tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let mut request = vec![0; 16 * 1024];
            let _ = socket.read(&mut request).await;
            let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    response_body.len(), response_body
                );
            let _ = socket.write_all(response.as_bytes()).await;
        }
    });

    let capture = std::env::temp_dir().join(format!(
        "buzz-acp-merged-delivery-wire-{}.ndjson",
        Uuid::new_v4()
    ));
    let quoted_capture = capture.to_string_lossy().replace('\'', "'\\''");
    let script = format!(
        r#"count=0
while IFS= read -r line; do
  printf '%s\n' "$line" >> '{quoted_capture}'
  printf '%s\n' "{{\"jsonrpc\":\"2.0\",\"id\":$count,\"result\":{{\"stopReason\":\"end_turn\"}}}}"
  count=$((count + 1))
done"#
    );
    let acp = AcpClient::spawn("bash", &["-c".into(), script], &[], false)
        .await
        .expect("spawn wire-capture ACP");
    let mut agent = OwnedAgent {
        index: 0,
        acp,
        state: SessionState::default(),
        model_capabilities: None,
        desired_model: None,
        model_overridden: false,
        desired_model_request_id: None,
        desired_model_pending_ack: false,
        startup_effort: None,
        agent_name: "legacy-test-agent".into(),
        goose_system_prompt_supported: None,
        protocol_version: 1,
    };
    agent
        .state
        .sessions
        .insert(conv(channel_id), "live-session".into());
    agent
        .state
        .deliveries
        .insert(conv(channel_id), ChannelDeliveryState::default());

    let mut ctx = make_prompt_context_no_owner();
    ctx.context_message_limit = 10;
    ctx.rest_client.base_url = base_url.clone();
    ctx.channel_info = ChannelInfoResolver::new(
        HashMap::from([(
            channel_id,
            crate::relay::ChannelInfo {
                name: "test-dm".into(),
                channel_type: "dm".into(),
                description: None,
            },
        )]),
        RestClient {
            http: reqwest::Client::new(),
            base_url,
            keys: ctx.agent_keys.clone(),
            auth_tag_json: None,
        },
    );
    let ctx = Arc::new(ctx);
    let (result_tx, mut result_rx) = mpsc::unbounded_channel();

    for (turn_id, batch) in [("merged-turn", merged_batch), ("next-turn", next_batch)] {
        run_prompt_task(
            agent,
            Some(batch),
            None,
            Arc::clone(&ctx),
            result_tx.clone(),
            None,
            turn_id.into(),
            Default::default(),
        )
        .await;
        let result = result_rx.recv().await.expect("prompt result");
        assert!(matches!(
            result.outcome,
            PromptOutcome::Ok(StopReason::EndTurn)
        ));
        agent = result.agent;
    }
    let delivery = &agent.state.deliveries[&conv(channel_id)];
    assert!(delivery.delivered_event_ids.contains(&carry_over_id));
    assert!(delivery.delivered_event_ids.contains(&new_event_id));
    agent.acp.shutdown().await;
    server.abort();

    let requests: Vec<serde_json::Value> = std::fs::read_to_string(&capture)
        .expect("read captured prompts")
        .lines()
        .map(|line| serde_json::from_str(line).expect("captured prompt JSON"))
        .collect();
    std::fs::remove_file(&capture).expect("remove prompt capture");
    assert_eq!(requests.len(), 2);
    let wire = |index: usize| {
        requests[index]["params"]["prompt"]
            .as_array()
            .expect("prompt blocks")
            .iter()
            .filter_map(|block| block["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n")
    };
    let merged_wire = wire(0);
    assert_eq!(merged_wire.matches("merged carry-over sentinel").count(), 1);
    assert_eq!(merged_wire.matches("merged new-event sentinel").count(), 1);
    let next_wire = wire(1);
    assert!(next_wire.contains("ordinary next-turn sentinel"));
    assert!(!next_wire.contains("merged carry-over sentinel"));
    assert!(!next_wire.contains("merged new-event sentinel"));
    assert!(!next_wire.contains(&carry_over_id));
    assert!(!next_wire.contains(&new_event_id));
}

#[tokio::test]
async fn late_successful_steer_ack_excludes_event_from_next_channel_wire_prompt() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let channel_id = Uuid::new_v4();
    let keys = Keys::generate();
    let steered_event = EventBuilder::new(Kind::Custom(9), "steered context must not replay")
        .sign_with_keys(&keys)
        .unwrap();
    let steered_event_id = steered_event.id.to_hex();
    let trigger = EventBuilder::new(Kind::Custom(9), "ordinary next turn")
        .sign_with_keys(&keys)
        .unwrap();
    let batch = FlushBatch {
        channel_id,
        scope: SessionScope::Conversation { channel_id },
        events: vec![crate::queue::BatchEvent {
            edit: None,
            event: trigger,
            prompt_tag: "test".into(),
            received_at: std::time::Instant::now(),
            requester: None,
        }],
        cancelled_events: vec![],
        cancel_reason: None,
    };

    // The local REST bridge returns the already-delivered steer as DM
    // history. Profile/reaction requests may also arrive; the same valid
    // event array is harmless for those best-effort paths.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind context server");
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let response_body = serde_json::to_string(&vec![steered_event]).unwrap();
    let server = tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let mut request = vec![0; 16 * 1024];
            let _ = socket.read(&mut request).await;
            let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    response_body.len(), response_body
                );
            let _ = socket.write_all(response.as_bytes()).await;
        }
    });

    let capture = std::env::temp_dir().join(format!(
        "buzz-acp-late-steer-wire-{}.ndjson",
        Uuid::new_v4()
    ));
    let quoted_capture = capture.to_string_lossy().replace('\'', "'\\''");
    let script = format!(
        r#"IFS= read -r line
printf '%s\n' "$line" > '{quoted_capture}'
printf '%s\n' '{{"jsonrpc":"2.0","id":0,"result":{{"stopReason":"end_turn"}}}}'"#
    );
    let acp = AcpClient::spawn("bash", &["-c".into(), script], &[], false)
        .await
        .expect("spawn wire-capture ACP");
    let mut agent = OwnedAgent {
        index: 0,
        acp,
        state: SessionState::default(),
        model_capabilities: None,
        desired_model: None,
        model_overridden: false,
        desired_model_request_id: None,
        desired_model_pending_ack: false,
        startup_effort: None,
        agent_name: "legacy-test-agent".into(),
        goose_system_prompt_supported: None,
        protocol_version: 1,
    };
    agent
        .state
        .sessions
        .insert(conv(channel_id), "live-session".into());
    agent
        .state
        .deliveries
        .insert(conv(channel_id), ChannelDeliveryState::default());

    // Model the adversarial ordering: the task result has already retired
    // its TaskMeta and returned the agent before the successful ack arrives.
    let mut pool = AgentPool::from_slots(vec![Some(agent)]);
    assert!(pool.record_successful_steer(
        &conv(channel_id),
        steered_event_id.clone(),
        "live-session".into(),
    ));
    let agent = pool
        .try_claim(Some(&conv(channel_id)))
        .expect("claim returned agent");

    let mut ctx = make_prompt_context_no_owner();
    ctx.context_message_limit = 10;
    ctx.rest_client.base_url = base_url.clone();
    ctx.channel_info = ChannelInfoResolver::new(
        HashMap::from([(
            channel_id,
            crate::relay::ChannelInfo {
                name: "test-dm".into(),
                channel_type: "dm".into(),
                description: None,
            },
        )]),
        RestClient {
            http: reqwest::Client::new(),
            base_url,
            keys: ctx.agent_keys.clone(),
            auth_tag_json: None,
        },
    );
    let (result_tx, mut result_rx) = mpsc::unbounded_channel();
    run_prompt_task(
        agent,
        Some(batch),
        None,
        Arc::new(ctx),
        result_tx,
        None,
        "next-turn".into(),
        Default::default(),
    )
    .await;
    let mut result = result_rx.recv().await.expect("next prompt result");
    assert!(matches!(
        result.outcome,
        PromptOutcome::Ok(StopReason::EndTurn)
    ));
    result.agent.acp.shutdown().await;
    server.abort();

    let request: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&capture).expect("read captured prompt"))
            .expect("captured prompt JSON");
    std::fs::remove_file(&capture).expect("remove prompt capture");
    let wire = request["params"]["prompt"]
        .as_array()
        .expect("prompt blocks")
        .iter()
        .filter_map(|block| block["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(wire.contains("ordinary next turn"));
    assert!(!wire.contains("steered context must not replay"));
    assert!(!wire.contains(&steered_event_id));
}

#[test]
fn delivery_state_commits_only_when_explicitly_marked_successful() {
    let channel = Uuid::new_v4();
    let mut state = SessionState::default();
    state
        .deliveries
        .insert(conv(channel), ChannelDeliveryState::default());

    // Building or attempting a prompt does not mutate delivery state.
    let delivery = state.deliveries.get(&conv(channel)).unwrap();
    assert!(!delivery.standing_context_sent);
    assert!(delivery.delivered_event_ids.is_empty());
    assert!(delivery.hydrated_thread_roots.is_empty());

    state.mark_scope_delivery_success(
        conv(channel),
        true,
        ["trigger".to_string(), "context".to_string()],
        ["thread-root".to_string()],
    );
    let delivery = state.deliveries.get(&conv(channel)).unwrap();
    assert!(delivery.standing_context_sent);
    assert_eq!(delivery.delivered_event_ids.len(), 2);
    assert!(delivery
        .hydrated_thread_roots
        .iter()
        .any(|root| root == "thread-root"));
}

#[test]
fn delivery_state_bounds_hydrated_thread_roots() {
    let channel = Uuid::new_v4();
    let mut state = SessionState::default();
    let roots = (0..=MAX_HYDRATED_THREAD_ROOTS_PER_SCOPE)
        .map(|index| format!("root-{index}"))
        .collect::<Vec<_>>();

    state.mark_scope_delivery_success(conv(channel), false, [], roots);

    let hydrated = &state.deliveries[&conv(channel)].hydrated_thread_roots;
    assert_eq!(hydrated.len(), MAX_HYDRATED_THREAD_ROOTS_PER_SCOPE);
    assert!(!hydrated.contains(&"root-0".to_string()));
    assert!(hydrated.contains(&format!("root-{MAX_HYDRATED_THREAD_ROOTS_PER_SCOPE}")));
}

#[test]
fn delivery_state_is_cleared_on_rotation_and_restarts_empty() {
    let channel = Uuid::new_v4();
    let mut state = SessionState::default();
    state.sessions.insert(conv(channel), "old-session".into());
    state.mark_scope_delivery_success(
        conv(channel),
        true,
        ["old-event".to_string()],
        ["old-root".to_string()],
    );

    assert!(state.invalidate_channel(&channel) > 0);
    assert!(!state.deliveries.contains_key(&conv(channel)));

    state.sessions.insert(conv(channel), "new-session".into());
    state
        .deliveries
        .insert(conv(channel), ChannelDeliveryState::default());
    let delivery = state.deliveries.get(&conv(channel)).unwrap();
    assert!(!delivery.standing_context_sent);
    assert!(delivery.delivered_event_ids.is_empty());
    assert!(delivery.hydrated_thread_roots.is_empty());
}

#[test]
fn conversation_context_delta_omits_delivered_and_triggering_events() {
    let delivered = HashSet::from(["old".to_string()]);
    let triggering = HashSet::from(["trigger".to_string()]);
    let context = ConversationContext::Thread {
        messages: vec![
            context_message("old", "already sent"),
            context_message("trigger", "rendered as trigger"),
            context_message("new", "new context"),
        ],
        total: 3,
        root_present: true,
        truncated: false,
    };

    let delta = conversation_context_delta(Some(context), &delivered, &triggering)
        .expect("new context remains");
    match delta {
        ConversationContext::Thread {
            messages,
            total,
            root_present,
            truncated,
        } => {
            assert_eq!(messages.len(), 1);
            assert_eq!(messages[0].event_id, "new");
            assert_eq!(total, 3);
            assert!(truncated);
            assert!(root_present);
        }
        _ => panic!("expected thread context"),
    }
}

#[tokio::test]
async fn fresh_thread_trigger_dedup_preserves_complete_context_hint() {
    let channel_id = Uuid::new_v4();
    let agent = Keys::generate();
    let human = Keys::generate();
    let h_tag = Tag::parse(["h", channel_id.to_string().as_str()]).unwrap();
    let root = EventBuilder::new(Kind::Custom(9), "earlier thread root")
        .tags([h_tag.clone()])
        .sign_with_keys(&human)
        .unwrap();
    let root_id = root.id.to_hex();
    let reply_tag = Tag::parse(["e", root_id.as_str(), "", "reply"]).unwrap();
    let trigger = EventBuilder::new(Kind::Custom(9), "fresh thread trigger")
        .tags([h_tag, reply_tag])
        .sign_with_keys(&human)
        .unwrap();
    let trigger_id = trigger.id.to_hex();
    let response = serde_json::to_value(vec![root, trigger.clone()]).unwrap();

    let context = fetch_thread_context_with(
        channel_id,
        &root_id,
        10,
        agent.public_key(),
        move |_filters| std::future::ready(Ok(response.clone())),
        |_filters| -> std::future::Ready<Result<serde_json::Value, crate::relay::RelayError>> {
            panic!("a complete thread window must not issue /count")
        },
        ThreadContextSessionDelta {
            overfetch: false,
            delivered_ids: &HashSet::new(),
        },
    )
    .await
    .expect("thread context");
    let context =
        conversation_context_delta(Some(context), &HashSet::new(), &HashSet::from([trigger_id]))
            .expect("root remains after trigger deduplication");
    let batch = FlushBatch {
        channel_id,
        scope: SessionScope::Thread {
            channel_id,
            root_event_id: root_id,
        },
        events: vec![crate::queue::BatchEvent {
            edit: None,
            event: trigger,
            prompt_tag: "@mention".into(),
            received_at: std::time::Instant::now(),
            requester: None,
        }],
        cancelled_events: vec![],
        cancel_reason: None,
    };

    let wire = crate::queue::format_prompt(
        &batch,
        &crate::queue::FormatPromptArgs {
            conversation_context: Some(&context),
            ..Default::default()
        },
    )
    .join("\n");
    assert!(wire.contains("<thread-context included=\"1\" total=\"2\" truncated=\"false\">"));
    assert!(wire.contains("Thread context included below."));
    assert!(!wire.contains("for full history if truncated"));
    assert!(wire.contains("fresh thread trigger"));
}

#[tokio::test]
async fn fresh_dm_trigger_dedup_preserves_complete_context_hint() {
    let channel_id = Uuid::new_v4();
    let human = Keys::generate();
    let h_tag = Tag::parse(["h", channel_id.to_string().as_str()]).unwrap();
    let earlier = EventBuilder::new(Kind::Custom(9), "earlier DM message")
        .tags([h_tag.clone()])
        .sign_with_keys(&human)
        .unwrap();
    let trigger = EventBuilder::new(Kind::Custom(9), "fresh DM trigger")
        .tags([h_tag])
        .sign_with_keys(&human)
        .unwrap();
    let trigger_id = trigger.id.to_hex();
    let response = serde_json::to_value(vec![earlier, trigger.clone()]).unwrap();

    let context = fetch_dm_context_with(channel_id, 10, move |_filters| {
        std::future::ready(Ok(response.clone()))
    })
    .await
    .expect("DM context");
    let context =
        conversation_context_delta(Some(context), &HashSet::new(), &HashSet::from([trigger_id]))
            .expect("earlier DM remains after trigger deduplication");
    let batch = FlushBatch {
        channel_id,
        scope: SessionScope::Conversation { channel_id },
        events: vec![crate::queue::BatchEvent {
            edit: None,
            event: trigger,
            prompt_tag: "@mention".into(),
            received_at: std::time::Instant::now(),
            requester: None,
        }],
        cancelled_events: vec![],
        cancel_reason: None,
    };
    let channel_info = PromptChannelInfo {
        name: "test-dm".into(),
        channel_type: "dm".into(),
        ..Default::default()
    };

    let wire = crate::queue::format_prompt(
        &batch,
        &crate::queue::FormatPromptArgs {
            channel_info: Some(&channel_info),
            conversation_context: Some(&context),
            ..Default::default()
        },
    )
    .join("\n");
    assert!(wire.contains("<conversation-context included=\"1\" total=\"2\" truncated=\"false\">"));
    assert!(wire.contains("Conversation context included below."));
    assert!(!wire.contains("for full history if truncated"));
    assert!(wire.contains("fresh DM trigger"));
}

#[test]
fn conversation_context_delta_returns_none_when_no_new_events_remain() {
    let delivered = HashSet::from(["old".to_string()]);
    let context = ConversationContext::Dm {
        messages: vec![context_message("old", "already sent")],
        total: 1,
        truncated: false,
    };

    assert!(conversation_context_delta(Some(context), &delivered, &HashSet::new()).is_none());
}

#[test]
fn conversation_context_delta_preserves_unidentified_legacy_messages() {
    let context = ConversationContext::Dm {
        messages: vec![context_message("", "cannot safely deduplicate")],
        total: 1,
        truncated: false,
    };

    assert!(conversation_context_delta(Some(context), &HashSet::new(), &HashSet::new()).is_some());
}

#[test]
fn conversation_context_delta_preserves_same_author_message_not_delivered_to_session() {
    let agent = Keys::generate();
    let human = Keys::generate();
    let context = ConversationContext::Thread {
        messages: vec![
            ContextMessage {
                event_id: "session-event".into(),
                pubkey: agent.public_key().to_hex().to_ascii_uppercase(),
                timestamp: "2026-09-11T20:23:47Z".into(),
                content: "agent reply already retained by ACP".into(),
            },
            ContextMessage {
                event_id: "heartbeat-event".into(),
                pubkey: agent.public_key().to_hex(),
                timestamp: "2026-09-11T20:24:00Z".into(),
                content: "same-key reply from another session".into(),
            },
            ContextMessage {
                event_id: "human-event".into(),
                pubkey: human.public_key().to_hex(),
                timestamp: "2026-09-11T20:24:52Z".into(),
                content: "intervening human reply".into(),
            },
            ContextMessage {
                event_id: "legacy-event".into(),
                pubkey: "unknown".into(),
                timestamp: "2026-09-11T20:24:53Z".into(),
                content: "missing valid author metadata".into(),
            },
        ],
        total: 4,
        root_present: true,
        truncated: false,
    };

    let delivered = HashSet::from(["session-event".to_string()]);
    let delta = conversation_context_delta(Some(context), &delivered, &HashSet::new())
        .expect("human context remains");
    let ConversationContext::Thread { messages, .. } = delta else {
        panic!("expected thread context");
    };
    assert_eq!(messages.len(), 3);
    assert!(messages
        .iter()
        .all(|message| message.content != "agent reply already retained by ACP"));
    assert!(messages
        .iter()
        .any(|message| message.content == "intervening human reply"));
    assert!(messages
        .iter()
        .any(|message| message.content == "same-key reply from another session"));
    assert!(messages
        .iter()
        .any(|message| message.content == "missing valid author metadata"));
}

#[test]
fn test_json_to_context_message_missing_pubkey_uses_default() {
    let obj = json!({ "content": "hello" });
    let msg = json_to_context_message(&obj).expect("should parse");
    assert_eq!(msg.pubkey, "unknown");
}

#[test]
fn test_pct_encode_hex_passthrough() {
    let hex = "a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2";
    assert_eq!(pct_encode(hex), hex);
}

#[test]
fn test_pct_encode_emoji() {
    // 👀 = U+1F440 = F0 9F 91 80 in UTF-8
    assert_eq!(pct_encode("👀"), "%F0%9F%91%80");
}

#[test]
fn test_pct_encode_emoji_speech_balloon() {
    // 💬 = U+1F4AC = F0 9F 92 AC in UTF-8
    assert_eq!(pct_encode("💬"), "%F0%9F%92%AC");
}

#[test]
fn test_pct_encode_empty() {
    assert_eq!(pct_encode(""), "");
}

#[test]
fn test_pct_encode_unreserved_passthrough() {
    assert_eq!(pct_encode("AZaz09-_.~"), "AZaz09-_.~");
}

#[test]
fn test_pct_encode_reserved_chars() {
    assert_eq!(pct_encode("/"), "%2F");
    assert_eq!(pct_encode("+"), "%2B");
    assert_eq!(pct_encode(" "), "%20");
}

fn make_state() -> (SessionState, Uuid, Uuid) {
    let ch_a = Uuid::new_v4();
    let ch_b = Uuid::new_v4();
    let mut s = SessionState::default();
    s.sessions.insert(conv(ch_a), "sess-a".into());
    s.sessions.insert(conv(ch_b), "sess-b".into());
    s.turn_counts.insert(conv(ch_a), 5);
    s.turn_counts.insert(conv(ch_b), 3);
    s.core_sections.insert(conv(ch_a), "core-a".into());
    s.core_sections.insert(conv(ch_b), "core-b".into());
    s.deliveries.insert(
        conv(ch_a),
        ChannelDeliveryState {
            standing_context_sent: true,
            delivered_event_ids: HashSet::from(["event-a".into()]),
            hydrated_thread_roots: VecDeque::from(["root-a".into()]),
        },
    );
    s.deliveries.insert(
        conv(ch_b),
        ChannelDeliveryState {
            standing_context_sent: true,
            delivered_event_ids: HashSet::from(["event-b".into()]),
            hydrated_thread_roots: VecDeque::from(["root-b".into()]),
        },
    );
    s.heartbeat_session = Some("sess-hb".into());
    s.heartbeat_turn_count = 7;
    s.heartbeat_standing_context_sent = true;
    (s, ch_a, ch_b)
}

fn thread_scope(channel_id: Uuid, root: &str) -> SessionScope {
    SessionScope::Thread {
        channel_id,
        root_event_id: root.to_string(),
    }
}

#[test]
fn two_threads_in_one_channel_get_distinct_sessions() {
    let ch = Uuid::new_v4();
    let ta = thread_scope(ch, &"a".repeat(64));
    let tb = thread_scope(ch, &"b".repeat(64));
    let mut s = SessionState::default();
    s.sessions.insert(ta.clone(), "sess-thread-a".into());
    s.sessions.insert(tb.clone(), "sess-thread-b".into());
    // Distinct roots key distinct provider sessions.
    assert_eq!(
        s.sessions.get(&ta).map(String::as_str),
        Some("sess-thread-a")
    );
    assert_eq!(
        s.sessions.get(&tb).map(String::as_str),
        Some("sess-thread-b")
    );
    // Repeated activity under one root reuses that exact session.
    assert_eq!(
        s.sessions.get(&ta).map(String::as_str),
        Some("sess-thread-a")
    );
    // The conversation scope is a different key again (no accidental reuse).
    assert!(!s.sessions.contains_key(&conv(ch)));
}

#[test]
fn invalidate_scope_leaves_sibling_thread_untouched() {
    let ch = Uuid::new_v4();
    let ta = thread_scope(ch, &"a".repeat(64));
    let tb = thread_scope(ch, &"b".repeat(64));
    let mut s = SessionState::default();
    s.sessions.insert(ta.clone(), "a".into());
    s.sessions.insert(tb.clone(), "b".into());
    s.turn_counts.insert(ta.clone(), 2);
    assert!(s.invalidate_scope(&ta));
    assert!(!s.sessions.contains_key(&ta));
    assert!(!s.turn_counts.contains_key(&ta));
    // Sibling thread's session survives.
    assert_eq!(s.sessions.get(&tb).map(String::as_str), Some("b"));
}

fn batch_with_scope(scope: SessionScope, event: nostr::Event) -> FlushBatch {
    FlushBatch {
        channel_id: scope.channel_id(),
        scope,
        events: vec![crate::queue::BatchEvent {
            edit: None,
            event,
            prompt_tag: "test".into(),
            received_at: std::time::Instant::now(),
            requester: None,
        }],
        cancelled_events: vec![],
        cancel_reason: None,
    }
}

fn signed_event_with_tags(tags: Vec<Vec<String>>) -> nostr::Event {
    let keys = Keys::generate();
    let tags: Vec<Tag> = tags.into_iter().map(|t| Tag::parse(t).unwrap()).collect();
    EventBuilder::new(Kind::Custom(9), "hi")
        .tags(tags)
        .sign_with_keys(&keys)
        .unwrap()
}

#[test]
fn context_target_uses_thread_scope_root_not_last_event_tags() {
    let ch = Uuid::new_v4();
    let scope_root = "a".repeat(64);
    // Last event carries a DIFFERENT root tag than the scope; the scope
    // must win so context is gathered for the canonical thread.
    let ev = signed_event_with_tags(vec![vec![
        "e".into(),
        "b".repeat(64),
        String::new(),
        "root".into(),
    ]]);
    let batch = batch_with_scope(thread_scope(ch, &scope_root), ev);
    assert_eq!(
        resolve_context_target(&batch, false),
        ContextTarget::Thread(scope_root)
    );
}

#[test]
fn context_target_new_top_level_thread_has_no_history() {
    // A top-level mention opens a thread rooted at its own id; on the first
    // turn there is no prior thread history to fetch, but the scope still
    // resolves to that root (subsequent turns fetch it).
    let ch = Uuid::new_v4();
    let ev = signed_event_with_tags(vec![]);
    let root = ev.id.to_hex();
    let batch = batch_with_scope(thread_scope(ch, &root), ev);
    assert_eq!(
        resolve_context_target(&batch, false),
        ContextTarget::Thread(root)
    );
}

#[test]
fn context_target_conversation_channel_plain_is_channel_history() {
    // LOCAL DIVERGENCE: upstream injects nothing here. A plain mention is
    // the most common way an agent is addressed, and it arrived with no
    // surrounding conversation at all — see `ContextTarget::Channel`.
    let ch = Uuid::new_v4();
    let ev = signed_event_with_tags(vec![]);
    let batch = batch_with_scope(conv(ch), ev);
    assert_eq!(
        resolve_context_target(&batch, false),
        ContextTarget::Channel
    );
}

#[test]
fn merged_batch_hydrates_only_successfully_fetched_non_dm_target() {
    let channel = Uuid::new_v4();
    let cancelled_root = "a".repeat(64);
    let fetched_root = "b".repeat(64);
    let cancelled = signed_event_with_tags(vec![
        vec!["e".into(), cancelled_root, String::new(), "root".into()],
        vec!["e".into(), "c".repeat(64), String::new(), "reply".into()],
    ]);
    let current = signed_event_with_tags(vec![
        vec![
            "e".into(),
            fetched_root.clone(),
            String::new(),
            "root".into(),
        ],
        vec!["e".into(), "d".repeat(64), String::new(), "reply".into()],
    ]);
    let mut batch = batch_with_scope(conv(channel), current);
    batch.cancelled_events.push(crate::queue::BatchEvent {
        edit: None,
        event: cancelled,
        prompt_tag: "cancelled".into(),
        received_at: std::time::Instant::now(),
        requester: None,
    });
    let target = resolve_context_target(&batch, false);
    let context = ConversationContext::Thread {
        messages: vec![context_message(&fetched_root, "thread root")],
        total: 1,
        root_present: true,
        truncated: false,
    };

    assert_eq!(
        fetched_thread_root_to_hydrate(&target, Some(&context), false),
        Some(fetched_root)
    );
    assert_eq!(fetched_thread_root_to_hydrate(&target, None, false), None);
    assert_eq!(
        fetched_thread_root_to_hydrate(&target, Some(&context), true),
        None,
        "DM conversations do not use per-thread hydration"
    );
    assert_eq!(
        fetched_thread_root_to_hydrate(&ContextTarget::None, Some(&context), false),
        None
    );
}

#[test]
fn context_target_dm_nonreply_is_dm_history() {
    let ch = Uuid::new_v4();
    let ev = signed_event_with_tags(vec![]);
    let batch = batch_with_scope(conv(ch), ev);
    assert_eq!(resolve_context_target(&batch, true), ContextTarget::Dm);
}

#[test]
fn context_target_conversation_reply_uses_reply_chain() {
    // DM (or legacy channel-policy) reply: conversation scope but the last
    // event has thread tags => fetch that reply chain.
    let ch = Uuid::new_v4();
    let root = "c".repeat(64);
    let ev = signed_event_with_tags(vec![
        vec!["e".into(), root.clone(), String::new(), "root".into()],
        vec!["e".into(), "d".repeat(64), String::new(), "reply".into()],
    ]);
    let batch = batch_with_scope(conv(ch), ev);
    assert_eq!(
        resolve_context_target(&batch, true),
        ContextTarget::Thread(root)
    );
}

#[test]
fn invalidate_channel_clears_every_thread_scope() {
    let ch = Uuid::new_v4();
    let other = Uuid::new_v4();
    let mut s = SessionState::default();
    s.sessions
        .insert(thread_scope(ch, &"a".repeat(64)), "a".into());
    s.sessions
        .insert(thread_scope(ch, &"b".repeat(64)), "b".into());
    s.sessions.insert(conv(ch), "c".into());
    s.sessions
        .insert(thread_scope(other, &"d".repeat(64)), "d".into());
    let cleared = s.invalidate_channel(&ch);
    assert_eq!(cleared, 3, "all three ch scopes had sessions");
    assert!(s.sessions.keys().all(|k| k.channel_id() == other));
}

#[test]
fn prompt_source_scope_exposes_thread_scope_and_none_for_heartbeat() {
    let ch = Uuid::new_v4();
    let scope = thread_scope(ch, &"a".repeat(64));
    let channel = PromptSource::Channel(scope.clone());
    // The scope-precise accessor returns the exact thread so a completing
    // turn clears only its own typing indicator.
    assert_eq!(channel.scope(), Some(&scope));
    assert_eq!(channel.channel_id(), Some(ch));
    assert_eq!(PromptSource::Heartbeat.scope(), None);
}

#[tokio::test]
async fn invalidate_scope_session_targets_one_thread_and_drops_its_owner() {
    // The idle `!rotate` path: rotating thread A must invalidate only thread
    // A's session and drop its scope-owner entry, leaving a sibling thread
    // in the same channel fully intact.
    let ch = Uuid::new_v4();
    let ta = thread_scope(ch, &"a".repeat(64));
    let tb = thread_scope(ch, &"b".repeat(64));
    let acp = AcpClient::spawn("bash", &["-c".into(), "sleep 10".into()], &[], false)
        .await
        .expect("spawn dummy ACP");
    let mut agent = OwnedAgent {
        index: 0,
        acp,
        state: SessionState::default(),
        model_capabilities: None,
        desired_model: None,
        model_overridden: false,
        desired_model_request_id: None,
        desired_model_pending_ack: false,
        startup_effort: None,
        agent_name: "test".into(),
        goose_system_prompt_supported: None,
        protocol_version: 2,
    };
    agent.state.sessions.insert(ta.clone(), "sess-a".into());
    agent.state.sessions.insert(tb.clone(), "sess-b".into());
    let mut pool = AgentPool::from_slots(vec![Some(agent)]);
    let ta_generation = pool.record_scope_owner(ta.clone(), 0);
    let tb_generation = pool.record_scope_owner(tb.clone(), 0);
    let agent = pool.agents[0].as_mut().expect("idle test agent");
    agent
        .state
        .set_scope_owner_generation(ta.clone(), ta_generation);
    agent
        .state
        .set_scope_owner_generation(tb.clone(), tb_generation);
    let now = tokio::time::Instant::now();
    pool.held_since.insert(ta.clone(), now);
    pool.held_since.insert(tb.clone(), now);

    let cleared = pool.invalidate_scope_session(&ta);

    assert_eq!(cleared, 1, "exactly one worker held thread A's session");
    assert!(!pool.has_session_for(&ta), "thread A session invalidated");
    assert!(
        pool.has_session_for(&tb),
        "sibling thread B session survives"
    );
    assert!(
        !pool.session_owners.contains_key(&ta),
        "thread A owner dropped"
    );
    assert!(
        pool.session_owners.contains_key(&tb),
        "thread B owner retained"
    );
    assert!(
        !pool.held_since.contains_key(&ta),
        "thread A hold stamp dropped"
    );
    assert!(
        pool.held_since.contains_key(&tb),
        "thread B hold stamp retained"
    );
}

/// Insert a `task_map` entry so `agent_index` reads as checked-out (busy)
/// for the busy-owner predicate, mirroring an in-flight prompt task without
/// spawning a real one. `busy_scope` is the turn the worker is running.
fn mark_agent_busy(pool: &mut AgentPool, agent_index: usize, busy_scope: SessionScope) {
    let abort = pool.join_set.spawn(async {});
    pool.task_map_mut().insert(
        abort.id(),
        TaskMeta {
            agent_index,
            channel_id: Some(busy_scope.channel_id()),
            scope: Some(busy_scope),
            turn_id: "t".into(),
            recoverable_batch: None,
            control_tx: None,
            steer_tx: None,
            successful_steer_deliveries: HashSet::new(),
        },
    );
}

/// An idle agent (slot 0) holding a provider session for `scope`, so
/// `has_session_for(scope)` is true.
async fn idle_agent_with_session(index: usize, scope: SessionScope) -> OwnedAgent {
    let acp = AcpClient::spawn("bash", &["-c".into(), "sleep 10".into()], &[], false)
        .await
        .expect("spawn dummy ACP");
    let mut agent = OwnedAgent {
        index,
        acp,
        state: SessionState::default(),
        model_capabilities: None,
        desired_model: None,
        model_overridden: false,
        desired_model_request_id: None,
        desired_model_pending_ack: false,
        startup_effort: None,
        agent_name: "test".into(),
        goose_system_prompt_supported: None,
        protocol_version: 2,
    };
    agent.state.sessions.insert(scope, "sess".into());
    agent
}

// `hold_decision` is gated on the scope variant (not session policy),
// short-circuits when an idle worker already holds the session or no busy
// owner is recorded, and only a busy `Thread` owner holds — for a bounded
// window, after which it forks. The `Conversation` + busy row is the
// cross-channel head-of-line-blocking regression guard (PR #6732).
#[tokio::test]
async fn hold_decision_covers_variant_session_busy_and_timeout() {
    #[derive(Debug)]
    enum Expect {
        Dispatch,
        Hold,
        ForkAfterHold,
    }
    struct Row {
        name: &'static str,
        is_thread: bool,
        has_session: bool,
        owner_busy: bool,
        elapsed: Duration,
        expect: Expect,
    }
    let timeout = Duration::from_secs(10);
    let rows = [
        // Cross-channel regression guard: a conversation scope with a busy
        // recorded owner dispatches (forks) rather than starving a sibling.
        Row {
            name: "conversation + busy owner dispatches",
            is_thread: false,
            has_session: false,
            owner_busy: true,
            elapsed: Duration::ZERO,
            expect: Expect::Dispatch,
        },
        // An idle worker already holds the thread session — reuse it.
        Row {
            name: "thread + idle session dispatches",
            is_thread: true,
            has_session: true,
            owner_busy: true,
            elapsed: Duration::ZERO,
            expect: Expect::Dispatch,
        },
        // No busy owner recorded — nothing to wait for.
        Row {
            name: "thread + no busy owner dispatches",
            is_thread: true,
            has_session: false,
            owner_busy: false,
            elapsed: Duration::ZERO,
            expect: Expect::Dispatch,
        },
        // Busy thread owner within the window — hold.
        Row {
            name: "thread + busy owner within window holds",
            is_thread: true,
            has_session: false,
            owner_busy: true,
            elapsed: Duration::ZERO,
            expect: Expect::Hold,
        },
        // Busy thread owner past the window — fork onto an idle worker.
        Row {
            name: "thread + busy owner past window forks",
            is_thread: true,
            has_session: false,
            owner_busy: true,
            elapsed: timeout,
            expect: Expect::ForkAfterHold,
        },
    ];

    let base = tokio::time::Instant::now();
    for row in rows {
        let ch = Uuid::new_v4();
        let scope = if row.is_thread {
            thread_scope(ch, &"a".repeat(64))
        } else {
            conv(ch)
        };
        let slots = if row.has_session {
            vec![Some(idle_agent_with_session(0, scope.clone()).await)]
        } else {
            vec![]
        };
        let mut pool = AgentPool::from_slots(slots);
        if row.has_session {
            let generation = pool.record_scope_owner(scope.clone(), 0);
            pool.agents[0]
                .as_mut()
                .expect("idle test agent")
                .state
                .set_scope_owner_generation(scope.clone(), generation);
        } else if row.owner_busy {
            pool.record_scope_owner(scope.clone(), 1);
            mark_agent_busy(&mut pool, 1, thread_scope(ch, &"b".repeat(64)));
        }

        // A non-zero elapsed needs a first stamping call before the second
        // evaluates the window against the same base instant.
        if !row.elapsed.is_zero() {
            assert!(
                matches!(
                    pool.hold_decision(&scope, base, timeout),
                    HoldDecision::Hold { .. }
                ),
                "{}: first call stamps a hold",
                row.name
            );
        }
        let decision = pool.hold_decision(&scope, base + row.elapsed, timeout);

        match (&row.expect, &decision) {
            (Expect::Dispatch, HoldDecision::Dispatch)
            | (Expect::Hold, HoldDecision::Hold { .. })
            | (Expect::ForkAfterHold, HoldDecision::ForkAfterHold { .. }) => {}
            _ => panic!("{}: expected {:?}, got {decision:?}", row.name, row.expect),
        }

        // An expired hold remains sticky until a worker is successfully
        // claimed; only immediate dispatch clears it here.
        if matches!(
            decision,
            HoldDecision::Hold { .. } | HoldDecision::ForkAfterHold { .. }
        ) {
            assert!(
                pool.held_since.contains_key(&scope),
                "{}: hold stamps held_since",
                row.name
            );
        } else {
            assert!(
                !pool.held_since.contains_key(&scope),
                "{}: dispatch/fork clears held_since",
                row.name
            );
        }
    }
}

#[tokio::test(start_paused = true)]
async fn held_scope_deadline_wakes_a_quiet_dispatch_loop() {
    let channel_id = Uuid::new_v4();
    let scope = thread_scope(channel_id, &"a".repeat(64));
    let idle_scope = thread_scope(channel_id, &"c".repeat(64));
    let idle_agent = idle_agent_with_session(0, idle_scope).await;
    let mut pool = AgentPool::from_slots(vec![Some(idle_agent)]);
    pool.record_scope_owner(scope.clone(), 1);
    mark_agent_busy(&mut pool, 1, thread_scope(channel_id, &"b".repeat(64)));

    let started = tokio::time::Instant::now();
    assert!(matches!(
        pool.hold_decision(&scope, started, HOLD_BUSY_OWNER_TIMEOUT),
        HoldDecision::Hold { .. }
    ));
    let deadline = pool
        .next_hold_deadline(HOLD_BUSY_OWNER_TIMEOUT)
        .expect("held scope schedules an independent wake");
    let wake = AgentPool::wait_for_hold_deadline(Some(deadline));
    tokio::pin!(wake);

    tokio::time::advance(HOLD_BUSY_OWNER_TIMEOUT - Duration::from_millis(1)).await;
    assert!(
        tokio::time::timeout(Duration::ZERO, &mut wake)
            .await
            .is_err(),
        "quiet loop stays asleep before deadline"
    );
    tokio::time::advance(Duration::from_millis(1)).await;
    wake.await;

    assert!(matches!(
        pool.hold_decision(&scope, tokio::time::Instant::now(), HOLD_BUSY_OWNER_TIMEOUT),
        HoldDecision::ForkAfterHold { .. }
    ));
}

#[tokio::test]
async fn expired_hold_survives_pool_exhaustion_until_a_worker_is_claimable() {
    let channel_id = Uuid::new_v4();
    let scope = thread_scope(channel_id, &"a".repeat(64));
    let mut pool = AgentPool::from_slots(vec![None]);
    pool.record_scope_owner(scope.clone(), 1);
    mark_agent_busy(&mut pool, 1, thread_scope(channel_id, &"b".repeat(64)));

    let started = tokio::time::Instant::now();
    assert!(matches!(
        pool.hold_decision(&scope, started, HOLD_BUSY_OWNER_TIMEOUT),
        HoldDecision::Hold { .. }
    ));
    assert!(matches!(
        pool.hold_decision(
            &scope,
            started + HOLD_BUSY_OWNER_TIMEOUT,
            HOLD_BUSY_OWNER_TIMEOUT
        ),
        HoldDecision::ForkAfterHold { .. }
    ));
    assert!(
        pool.held_since.contains_key(&scope),
        "failed claim must not restart the timeout"
    );
    assert_eq!(
        pool.next_hold_deadline(HOLD_BUSY_OWNER_TIMEOUT),
        None,
        "an expired hold cannot spin while all workers are checked out"
    );

    let idle_scope = thread_scope(channel_id, &"c".repeat(64));
    pool.agents[0] = Some(idle_agent_with_session(0, idle_scope).await);
    assert_eq!(
        pool.next_hold_deadline(HOLD_BUSY_OWNER_TIMEOUT),
        Some(started + HOLD_BUSY_OWNER_TIMEOUT),
        "worker availability immediately re-arms the expired deadline"
    );
    assert!(matches!(
        pool.hold_decision(
            &scope,
            started + HOLD_BUSY_OWNER_TIMEOUT + Duration::from_secs(1),
            HOLD_BUSY_OWNER_TIMEOUT
        ),
        HoldDecision::ForkAfterHold { .. }
    ));
    pool.clear_hold(&scope);
    assert!(!pool.held_since.contains_key(&scope));
}

#[tokio::test]
async fn forked_scope_discards_stale_session_when_busy_owner_returns() {
    let channel_id = Uuid::new_v4();
    let scope = thread_scope(channel_id, &"a".repeat(64));
    let busy_scope = thread_scope(channel_id, &"b".repeat(64));
    let old_owner = idle_agent_with_session(0, scope.clone()).await;
    let replacement = idle_agent_with_session(1, busy_scope.clone()).await;
    let mut pool = AgentPool::from_slots(vec![Some(old_owner), Some(replacement)]);

    let mut old_owner = pool.try_claim(None).expect("claim worker 0");
    let old_generation = pool.record_scope_owner(scope.clone(), old_owner.index);
    old_owner
        .state
        .set_scope_owner_generation(scope.clone(), old_generation);
    mark_agent_busy(&mut pool, old_owner.index, busy_scope);

    let started = tokio::time::Instant::now();
    assert!(matches!(
        pool.hold_decision(&scope, started, HOLD_BUSY_OWNER_TIMEOUT),
        HoldDecision::Hold { .. }
    ));
    assert!(matches!(
        pool.hold_decision(
            &scope,
            started + HOLD_BUSY_OWNER_TIMEOUT,
            HOLD_BUSY_OWNER_TIMEOUT
        ),
        HoldDecision::ForkAfterHold { .. }
    ));

    let mut replacement = pool
        .try_claim(Some(&scope))
        .expect("idle worker receives forked scope");
    pool.clear_hold(&scope);
    assert_eq!(replacement.index, 1);
    replacement
        .state
        .sessions
        .insert(scope.clone(), "fresh-session".into());
    let fresh_generation = pool.record_scope_owner(scope.clone(), replacement.index);
    replacement
        .state
        .set_scope_owner_generation(scope.clone(), fresh_generation);

    // Both turns return. Slot order must not make worker 0's old provider
    // context claimable after worker 1 became the authoritative owner.
    pool.return_agent(replacement);
    pool.task_map
        .retain(|_, meta| meta.agent_index != old_owner.index);
    pool.return_agent(old_owner);
    assert!(
        !pool.agents[0]
            .as_ref()
            .expect("worker 0 returned")
            .state
            .sessions
            .contains_key(&scope),
        "return cleanup removes the old provider session"
    );

    let claimed = pool
        .try_claim(Some(&scope))
        .expect("authoritative owner remains claimable");
    assert_eq!(claimed.index, 1, "next turn resumes the forked session");
}

#[test]
fn test_rotate_after_natural_completion_invalidates_channel_state() {
    let (mut s, ch_a, ch_b) = make_state();

    apply_completed_before_control_signal(
        &mut s,
        &PromptSource::Channel(SessionScope::Conversation { channel_id: ch_a }),
        &ControlSignal::Rotate,
    );

    assert!(!s.sessions.contains_key(&conv(ch_a)));
    assert!(!s.turn_counts.contains_key(&conv(ch_a)));
    assert!(!s.core_sections.contains_key(&conv(ch_a)));
    assert!(!s.has_channel_state(&ch_a));
    assert_eq!(s.sessions.get(&conv(ch_b)).unwrap(), "sess-b");
    assert_eq!(*s.turn_counts.get(&conv(ch_b)).unwrap(), 3);
    assert_eq!(s.core_sections.get(&conv(ch_b)).unwrap(), "core-b");
    assert_eq!(s.heartbeat_session.as_deref(), Some("sess-hb"));
    assert_eq!(s.heartbeat_turn_count, 7);
}

#[test]
fn test_cancel_after_natural_completion_preserves_channel_state() {
    let (mut s, ch_a, ch_b) = make_state();

    apply_completed_before_control_signal(
        &mut s,
        &PromptSource::Channel(SessionScope::Conversation { channel_id: ch_a }),
        &ControlSignal::Cancel,
    );

    assert_eq!(s.sessions.get(&conv(ch_a)).unwrap(), "sess-a");
    assert_eq!(*s.turn_counts.get(&conv(ch_a)).unwrap(), 5);
    assert_eq!(s.core_sections.get(&conv(ch_a)).unwrap(), "core-a");
    assert_eq!(s.sessions.get(&conv(ch_b)).unwrap(), "sess-b");
}

#[test]
fn test_invalidate_channel_clears_session_and_turn_count() {
    let (mut s, ch_a, ch_b) = make_state();
    s.invalidate(&PromptSource::Channel(SessionScope::Conversation {
        channel_id: ch_a,
    }));

    assert!(!s.sessions.contains_key(&conv(ch_a)));
    assert!(!s.turn_counts.contains_key(&conv(ch_a)));
    assert!(!s.core_sections.contains_key(&conv(ch_a)));
    assert!(!s.has_channel_state(&ch_a));
    // ch_b untouched
    assert_eq!(s.sessions.get(&conv(ch_b)).unwrap(), "sess-b");
    assert_eq!(*s.turn_counts.get(&conv(ch_b)).unwrap(), 3);
    assert_eq!(s.core_sections.get(&conv(ch_b)).unwrap(), "core-b");
    // heartbeat untouched
    assert_eq!(s.heartbeat_session.as_deref(), Some("sess-hb"));
    assert_eq!(s.heartbeat_turn_count, 7);
}

#[test]
fn test_invalidate_heartbeat_clears_session_and_turn_count() {
    let (mut s, ch_a, ch_b) = make_state();
    s.invalidate(&PromptSource::Heartbeat);

    assert!(s.heartbeat_session.is_none());
    assert_eq!(s.heartbeat_turn_count, 0);
    assert!(!s.heartbeat_standing_context_sent);
    // channels untouched
    assert_eq!(s.sessions.len(), 2);
    assert_eq!(*s.turn_counts.get(&conv(ch_a)).unwrap(), 5);
    assert_eq!(*s.turn_counts.get(&conv(ch_b)).unwrap(), 3);
    assert_eq!(s.core_sections.get(&conv(ch_a)).unwrap(), "core-a");
    assert_eq!(s.core_sections.get(&conv(ch_b)).unwrap(), "core-b");
}

#[test]
fn test_invalidate_all_clears_everything() {
    let (mut s, _ch_a, _ch_b) = make_state();
    s.invalidate_all();

    assert!(s.sessions.is_empty());
    assert!(s.turn_counts.is_empty());
    assert!(s.core_sections.is_empty());
    assert!(s.heartbeat_session.is_none());
    assert_eq!(s.heartbeat_turn_count, 0);
    assert!(!s.heartbeat_standing_context_sent);
}

#[test]
fn test_invalidate_nonexistent_channel_is_noop() {
    let (mut s, ch_a, ch_b) = make_state();
    let ghost = Uuid::new_v4();
    s.invalidate(&PromptSource::Channel(SessionScope::Conversation {
        channel_id: ghost,
    }));

    // Everything still intact.
    assert_eq!(s.sessions.len(), 2);
    assert_eq!(s.turn_counts.len(), 2);
    assert_eq!(*s.turn_counts.get(&conv(ch_a)).unwrap(), 5);
    assert_eq!(*s.turn_counts.get(&conv(ch_b)).unwrap(), 3);
    assert_eq!(s.core_sections.get(&conv(ch_a)).unwrap(), "core-a");
    assert_eq!(s.core_sections.get(&conv(ch_b)).unwrap(), "core-b");
}

#[test]
fn test_invalidate_all_on_empty_state_is_noop() {
    let mut s = SessionState::default();
    s.invalidate_all(); // should not panic
    assert!(s.sessions.is_empty());
    assert!(s.turn_counts.is_empty());
    assert!(s.core_sections.is_empty());
}

#[test]
fn test_invalidate_channel_returns_true_when_session_existed() {
    let (mut s, ch_a, ch_b) = make_state();
    assert!(s.invalidate_channel(&ch_a) > 0);
    assert!(!s.sessions.contains_key(&conv(ch_a)));
    assert!(!s.turn_counts.contains_key(&conv(ch_a)));
    assert!(!s.core_sections.contains_key(&conv(ch_a)));
    assert!(!s.has_channel_state(&ch_a));
    // ch_b untouched
    assert_eq!(s.sessions.get(&conv(ch_b)).unwrap(), "sess-b");
    assert_eq!(*s.turn_counts.get(&conv(ch_b)).unwrap(), 3);
    assert_eq!(s.core_sections.get(&conv(ch_b)).unwrap(), "core-b");
    // heartbeat untouched
    assert_eq!(s.heartbeat_session.as_deref(), Some("sess-hb"));
    assert_eq!(s.heartbeat_turn_count, 7);
}

#[test]
fn test_invalidate_channel_returns_false_when_no_session() {
    let (mut s, _ch_a, _ch_b) = make_state();
    let ghost = Uuid::new_v4();
    assert_eq!(s.invalidate_channel(&ghost), 0);
    // Nothing changed.
    assert_eq!(s.sessions.len(), 2);
    assert_eq!(s.turn_counts.len(), 2);
}

#[test]
fn test_removed_channels_cleaned_via_invalidate_channel() {
    // Simulates handle_prompt_result: channels removed while agent
    // was checked out should have both sessions and turn_counts stripped.
    let (mut s, ch_a, ch_b) = make_state();
    let removed = vec![ch_a];
    for ch in &removed {
        s.invalidate_channel(ch);
    }
    assert!(!s.sessions.contains_key(&conv(ch_a)));
    assert!(!s.turn_counts.contains_key(&conv(ch_a)));
    assert!(!s.core_sections.contains_key(&conv(ch_a)));
    assert!(!s.has_channel_state(&ch_a));
    assert_eq!(s.sessions.get(&conv(ch_b)).unwrap(), "sess-b");
    assert_eq!(*s.turn_counts.get(&conv(ch_b)).unwrap(), 3);
    assert_eq!(s.core_sections.get(&conv(ch_b)).unwrap(), "core-b");
}

// ── ControlSignal::SwitchModel (Phase 3a, Option ii) ─────────────────────

#[test]
fn test_switch_model_after_natural_completion_invalidates_channel_state() {
    let (mut s, ch_a, ch_b) = make_state();

    // SwitchModel must invalidate just like Rotate so the requeued turn
    // re-creates a fresh session that re-applies the new desired_model.
    apply_completed_before_control_signal(
        &mut s,
        &PromptSource::Channel(SessionScope::Conversation { channel_id: ch_a }),
        &ControlSignal::SwitchModel {
            model_id: "gpt-5".into(),
            request_id: None,
        },
    );

    assert!(!s.has_channel_state(&ch_a));
    // ch_b untouched — the switch is channel-scoped.
    assert_eq!(s.sessions.get(&conv(ch_b)).unwrap(), "sess-b");
    assert_eq!(*s.turn_counts.get(&conv(ch_b)).unwrap(), 3);
}

// ── requeue_cancelled_batch ────────────────────────────────────────────
// Table-driven pin of the `ControlSignal` → `CancelReason` ownership that
// decides whether a cancel-drain-expiry batch is merged into the next
// flush or dropped outright. `Cancel`/`Rotate` must return `None` — a
// regression here would silently fall through to
// `unwrap_or(CancelReason::Steer)` at the requeue site and preserve a
// batch that should have been discarded.

fn one_event_batch(channel_id: Uuid) -> FlushBatch {
    let keys = Keys::generate();
    let event = EventBuilder::new(Kind::Custom(9), "test")
        .sign_with_keys(&keys)
        .unwrap();
    FlushBatch {
        channel_id,
        scope: SessionScope::Conversation { channel_id },
        events: vec![crate::queue::BatchEvent {
            edit: None,
            event,
            prompt_tag: "test".into(),
            received_at: std::time::Instant::now(),
            requester: None,
        }],
        cancelled_events: vec![],
        cancel_reason: None,
    }
}

#[test]
fn test_requeue_cancelled_batch_maps_control_signal_to_cancel_reason() {
    let cases = [
        (ControlSignal::Steer, Some(CancelReason::Steer)),
        (ControlSignal::Interrupt, Some(CancelReason::Interrupt)),
        (
            ControlSignal::SwitchModel {
                model_id: "gpt-5".into(),
                request_id: None,
            },
            Some(CancelReason::Interrupt),
        ),
        (ControlSignal::Cancel, None),
        (ControlSignal::Rotate, None),
    ];
    let mut ctx = make_prompt_context_no_owner();
    ctx.dedup_mode = DedupMode::Queue;

    for (signal, expected_reason) in cases {
        let channel_id = Uuid::new_v4();
        let batch = one_event_batch(channel_id);
        let result = requeue_cancelled_batch(&ctx, signal.clone(), Some(batch));
        match expected_reason {
            Some(reason) => {
                let batch = result
                    .unwrap_or_else(|| panic!("{signal:?} must preserve the batch, got None"));
                assert_eq!(
                    batch.cancel_reason,
                    Some(reason),
                    "{signal:?} must stamp {reason:?}"
                );
            }
            None => assert!(
                result.is_none(),
                "{signal:?} must drop the batch, got {result:?}"
            ),
        }
    }
}

// ── classify_control_cancel_failure ─────────────────────────────────────
// Table-driven pin of the single production seam used by the
// `Err(error)` arm in `run_prompt_task`'s control-cancel branch. Crosses
// the exact error→outcome AND outcome→batch-fate boundary in one call,
// so a regression to the old per-arm duplication (or to routing an
// unexpected HardTimeout back through the real hard-cap path) fails
// here rather than only in independently-manufactured unit tests.

/// Assert `outcome` is the expected `PromptOutcome` variant. `PromptOutcome`
/// has no `PartialEq` (it wraps `AcpError`, which isn't `PartialEq`), so
/// this matches by shape instead of deriving equality onto the whole enum.
fn assert_outcome_matches(outcome: &PromptOutcome, expected: &str) {
    let label = match outcome {
        PromptOutcome::AgentExited => "AgentExited",
        PromptOutcome::Timeout(TimeoutKind::Idle) => "Timeout(Idle)",
        PromptOutcome::Timeout(TimeoutKind::Hard { .. }) => "Timeout(Hard)",
        PromptOutcome::CancelDrainTimeout(_) => "CancelDrainTimeout",
        PromptOutcome::Error(_) => "Error",
        PromptOutcome::ProjectContextIndeterminate(_) => "ProjectContextIndeterminate",
        PromptOutcome::Cancelled => "Cancelled",
        PromptOutcome::Ok(_) => "Ok",
    };
    assert_eq!(
        label, expected,
        "got outcome shape {label}, want {expected}"
    );
}

#[test]
fn test_classify_control_cancel_failure_crosses_error_outcome_and_batch_fate() {
    let ctx = {
        let mut ctx = make_prompt_context_no_owner();
        ctx.dedup_mode = DedupMode::Queue;
        ctx
    };

    struct Case {
        name: &'static str,
        error: fn() -> AcpError,
        signal: ControlSignal,
        expected_outcome: &'static str,
        batch_preserved: bool,
        expected_reason: Option<CancelReason>,
        invalidate_all: bool,
    }

    let cases = [
        Case {
            name: "CancelDrainTimeout + Steer preserves batch with Steer reason",
            error: || AcpError::CancelDrainTimeout(CONTROL_CANCEL_GRACE),
            signal: ControlSignal::Steer,
            expected_outcome: "CancelDrainTimeout",
            batch_preserved: true,
            expected_reason: Some(CancelReason::Steer),
            invalidate_all: false,
        },
        Case {
            name: "CancelDrainTimeout + Cancel drops the batch",
            error: || AcpError::CancelDrainTimeout(CONTROL_CANCEL_GRACE),
            signal: ControlSignal::Cancel,
            expected_outcome: "CancelDrainTimeout",
            batch_preserved: false,
            expected_reason: None,
            invalidate_all: false,
        },
        Case {
            name: "CancelDrainTimeout + Interrupt preserves batch with Interrupt reason",
            error: || AcpError::CancelDrainTimeout(CONTROL_CANCEL_GRACE),
            signal: ControlSignal::Interrupt,
            expected_outcome: "CancelDrainTimeout",
            batch_preserved: true,
            expected_reason: Some(CancelReason::Interrupt),
            invalidate_all: false,
        },
        Case {
            name: "CancelDrainTimeout + Rotate drops the batch",
            error: || AcpError::CancelDrainTimeout(CONTROL_CANCEL_GRACE),
            signal: ControlSignal::Rotate,
            expected_outcome: "CancelDrainTimeout",
            batch_preserved: false,
            expected_reason: None,
            invalidate_all: false,
        },
        Case {
            name: "CancelDrainTimeout + SwitchModel preserves batch with Interrupt reason",
            error: || AcpError::CancelDrainTimeout(CONTROL_CANCEL_GRACE),
            signal: ControlSignal::SwitchModel {
                model_id: "gpt-5".to_string(),
                request_id: None,
            },
            expected_outcome: "CancelDrainTimeout",
            batch_preserved: true,
            expected_reason: Some(CancelReason::Interrupt),
            invalidate_all: false,
        },
        Case {
            name: "unexpected HardTimeout cannot become Timeout(Hard)",
            error: || AcpError::HardTimeout {
                silence: Duration::from_secs(300),
            },
            signal: ControlSignal::Steer,
            expected_outcome: "CancelDrainTimeout",
            batch_preserved: true,
            expected_reason: Some(CancelReason::Steer),
            invalidate_all: false,
        },
        Case {
            name: "AgentExited requests all-session invalidation and preserves via Steer",
            error: || AcpError::AgentExited,
            signal: ControlSignal::Steer,
            expected_outcome: "AgentExited",
            batch_preserved: true,
            expected_reason: Some(CancelReason::Steer),
            invalidate_all: true,
        },
        Case {
            name: "AgentExited + Cancel still drops the batch",
            error: || AcpError::AgentExited,
            signal: ControlSignal::Cancel,
            expected_outcome: "AgentExited",
            batch_preserved: false,
            expected_reason: None,
            invalidate_all: true,
        },
        Case {
            name: "IdleTimeout maps to Timeout(Idle)",
            error: || AcpError::IdleTimeout(Duration::from_secs(30)),
            signal: ControlSignal::Steer,
            expected_outcome: "Timeout(Idle)",
            batch_preserved: true,
            expected_reason: Some(CancelReason::Steer),
            invalidate_all: false,
        },
    ];

    for case in cases {
        let channel_id = Uuid::new_v4();
        let batch = one_event_batch(channel_id);
        let failure =
            classify_control_cancel_failure(&ctx, (case.error)(), case.signal.clone(), Some(batch));
        assert_outcome_matches(&failure.outcome, case.expected_outcome);
        assert_eq!(
            failure.invalidate_all, case.invalidate_all,
            "{}: invalidate_all mismatch",
            case.name
        );
        match case.expected_reason {
            Some(reason) => {
                let batch = failure
                    .retry_batch
                    .unwrap_or_else(|| panic!("{}: batch must be preserved", case.name));
                assert_eq!(
                    batch.cancel_reason,
                    Some(reason),
                    "{}: cancel_reason mismatch",
                    case.name
                );
            }
            None => assert!(
                failure.retry_batch.is_none(),
                "{}: batch must be dropped, got {:?}",
                case.name,
                failure.retry_batch
            ),
        }
        assert_eq!(
            case.batch_preserved,
            case.expected_reason.is_some(),
            "{}: test table internally inconsistent",
            case.name
        );
    }
}

// ── turn liveness emission ───────────────────────────────────────────────

fn liveness_count(handle: &observer::ObserverHandle) -> usize {
    handle
        .snapshot()
        .iter()
        .filter(|e| e.kind == "turn_liveness")
        .count()
}

fn open_liveness_state() -> Arc<Mutex<LivenessState>> {
    Arc::new(Mutex::new(LivenessState {
        closed: false,
        session_id: None,
    }))
}

#[tokio::test(start_paused = true)]
async fn test_liveness_stops_before_completion_frame() {
    let observer = observer::ObserverHandle::in_process();
    let context =
        observer::context_for_turn(None, None, "t-1".into(), "2026-07-14T21:00:00Z".into());
    let completion_context = observer::context_for(None, None, Some("t-1".into()));
    let completion_observer = observer.clone();
    let completion_handle = tokio::spawn(async move {
        let state = open_liveness_state();
        let _liveness_guard = LivenessGuard::new(
            tokio::spawn(run_turn_liveness(
                Some(observer.clone()),
                Some(0),
                context,
                None,
                Duration::from_secs(10),
                Arc::clone(&state),
            )),
            state,
        );
        tokio::time::sleep(Duration::from_secs(25)).await;
        observer.emit(
            "turn_completed",
            Some(0),
            &completion_context,
            serde_json::json!({}),
        );
    });
    tokio::task::yield_now().await;

    tokio::time::advance(Duration::from_secs(25)).await;
    completion_handle.await.unwrap();
    tokio::task::yield_now().await;

    let events = completion_observer.snapshot();
    let completion_index = events
        .iter()
        .position(|event| event.kind == "turn_completed")
        .expect("turn must complete");
    assert!(
        events[..completion_index]
            .iter()
            .all(|event| event.kind != "turn_liveness" || event.turn_id.as_deref() == Some("t-1")),
        "pre-completion liveness must belong to the active turn"
    );
    assert!(
        events[completion_index + 1..]
            .iter()
            .all(|event| event.kind != "turn_liveness"),
        "liveness must be aborted before a completion frame is emitted"
    );
}

#[tokio::test(start_paused = true)]
async fn test_liveness_fires_until_guard_drops() {
    let observer = observer::ObserverHandle::in_process();
    let started_at = "2026-07-14T21:00:00Z".to_string();
    let context = observer::context_for_turn(None, None, "t-1".into(), started_at.clone());
    let state = open_liveness_state();
    let guard = LivenessGuard::new(
        tokio::spawn(run_turn_liveness(
            Some(observer.clone()),
            Some(0),
            context,
            None,
            Duration::from_secs(10),
            Arc::clone(&state),
        )),
        state,
    );
    tokio::task::yield_now().await;

    // First liveness tick at 10s and the second at 20s.
    tokio::time::advance(Duration::from_secs(25)).await;
    tokio::task::yield_now().await;
    assert_eq!(liveness_count(&observer), 2);

    let pings: Vec<_> = observer
        .snapshot()
        .into_iter()
        .filter(|e| e.kind == "turn_liveness")
        .collect();
    assert!(pings
        .iter()
        .all(|event| event.turn_id.as_deref() == Some("t-1")));
    assert!(pings
        .iter()
        .all(|event| event.started_at.as_deref() == Some(&started_at)));
    assert!(pings
        .iter()
        .all(|event| event.payload == serde_json::json!({})));
    assert_eq!(
        serde_json::to_value(&pings[0]).unwrap()["startedAt"],
        started_at,
        "turn start must serialize in the observer envelope"
    );

    // The guard is owned by `run_prompt_task`; dropping it aborts liveness
    // so completed, cancelled, and errored turns cannot emit late pings.
    drop(guard);
    tokio::task::yield_now().await;
    tokio::time::advance(Duration::from_secs(60)).await;
    tokio::task::yield_now().await;
    assert_eq!(liveness_count(&observer), 2);
}

#[tokio::test(start_paused = true)]
async fn test_liveness_backfills_session_id_after_resolution() {
    let observer = observer::ObserverHandle::in_process();
    let context =
        observer::context_for_turn(None, None, "t-1".into(), "2026-07-14T21:00:00Z".into());
    let state = open_liveness_state();
    let guard = LivenessGuard::new(
        tokio::spawn(run_turn_liveness(
            Some(observer.clone()),
            Some(0),
            context,
            None,
            Duration::from_secs(10),
            Arc::clone(&state),
        )),
        state,
    );
    tokio::task::yield_now().await;

    // First tick at 10s fires before the session resolves — must carry
    // no session ID, matching every other pre-resolution observer frame.
    tokio::time::advance(Duration::from_secs(10)).await;
    tokio::task::yield_now().await;
    guard.set_session_id("sess-1".to_string());

    // Second tick at 20s fires after resolution — must carry it.
    tokio::time::advance(Duration::from_secs(10)).await;
    tokio::task::yield_now().await;

    let pings: Vec<_> = observer
        .snapshot()
        .into_iter()
        .filter(|e| e.kind == "turn_liveness")
        .collect();
    assert_eq!(pings.len(), 2);
    assert_eq!(
        pings[0].session_id, None,
        "pre-resolution ping must not carry a session ID"
    );
    assert_eq!(
        pings[1].session_id.as_deref(),
        Some("sess-1"),
        "post-resolution ping must carry the resolved session ID"
    );
}

#[tokio::test(start_paused = true)]
async fn test_liveness_disabled_when_interval_zero_emits_nothing() {
    let observer = observer::ObserverHandle::in_process();
    let context = observer::context_for(None, None, Some("t-1".into()));
    let liveness = run_turn_liveness(
        Some(observer.clone()),
        Some(0),
        context,
        None,
        Duration::ZERO,
        open_liveness_state(),
    );
    tokio::pin!(liveness);

    tokio::select! {
        biased;
        () = tokio::time::sleep(Duration::from_secs(120)) => {}
        _ = &mut liveness => unreachable!("disabled liveness future never resolves"),
    }

    assert_eq!(liveness_count(&observer), 0);
}

#[tokio::test(start_paused = true)]
async fn test_liveness_without_observer_emits_nothing() {
    // A turn that never started has no observer handle — the future must
    // park without emitting or panicking.
    let context = observer::context_for(None, None, Some("t-1".into()));
    let liveness = run_turn_liveness(
        None,
        None,
        context,
        None,
        Duration::from_secs(10),
        open_liveness_state(),
    );
    tokio::pin!(liveness);

    tokio::select! {
        biased;
        () = tokio::time::sleep(Duration::from_secs(120)) => {}
        _ = &mut liveness => unreachable!("handle-less liveness future never resolves"),
    }
    // No observer to assert against — reaching here without panic is the test.
}

// These two tests pin the shutdown mechanism itself (F1), not timing.
// The existing paused-clock tests above only prove liveness stops
// *eventually* after a guard drop — under `tokio::time::pause`, the
// scheduler never actually interleaves a drop with an in-flight emit, so
// they cannot catch a real cross-thread race between `LivenessGuard::drop`
// and `run_turn_liveness`'s tick. These assert the two halves of the
// contract directly: the check gates the emit with the flag pre-set (no
// `LivenessGuard` involved), and `drop` cannot return while the shared
// lock is held by an in-flight tick (real OS threads, no cooperative
// scheduling to serialize the race away).

#[tokio::test(start_paused = true)]
async fn test_liveness_emits_nothing_once_closed_flag_is_set() {
    let observer = observer::ObserverHandle::in_process();
    let context =
        observer::context_for_turn(None, None, "t-1".into(), "2026-07-14T21:00:00Z".into());
    // Set directly, bypassing `LivenessGuard` — isolates the read side of
    // the contract: the check under the lock must gate the emit on its own.
    let state = Arc::new(Mutex::new(LivenessState {
        closed: true,
        session_id: None,
    }));
    let liveness = run_turn_liveness(
        Some(observer.clone()),
        Some(0),
        context,
        None,
        Duration::from_secs(10),
        state,
    );
    tokio::time::timeout(Duration::from_secs(60), liveness)
        .await
        .expect("run_turn_liveness must return once closed, not park forever");

    assert_eq!(
        liveness_count(&observer),
        0,
        "the pre-set closed flag must suppress every tick's emit"
    );
}

#[test]
fn test_liveness_guard_drop_blocks_while_emit_lock_is_held() {
    // Standing in for a tick that has already entered its critical
    // section: hold the shared lock before the guard drops.
    let state = Arc::new(Mutex::new(LivenessState {
        closed: false,
        session_id: None,
    }));
    let held = state.lock().unwrap();

    let rt = tokio::runtime::Runtime::new().unwrap();
    let handle = rt.spawn(std::future::pending::<()>());
    let guard = LivenessGuard::new(handle, Arc::clone(&state));

    let (tx, rx) = std::sync::mpsc::channel();
    let drop_thread = std::thread::spawn(move || {
        drop(guard);
        tx.send(()).unwrap();
    });

    // While the emit lock is held, `drop` cannot have completed: it takes
    // the same lock before it sets the flag and aborts. A bounded timeout
    // proves non-completion by construction of the lock, not the clock —
    // `recv_timeout` returning `Timeout` here only holds because the
    // mutex is genuinely contended; it cannot pass by scheduling luck.
    assert_eq!(
        rx.recv_timeout(Duration::from_millis(200)),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout),
        "drop must block while the tick's emit lock is held"
    );

    // Release the lock — drop can now acquire it, set the flag, and abort.
    drop(held);
    rx.recv_timeout(Duration::from_secs(5))
        .expect("drop must complete once the emit lock is released");
    drop_thread.join().unwrap();
    assert!(
        state.lock().unwrap().closed,
        "closed flag must be set by the time drop has returned"
    );
}

// ── steer_rx invariant tests ──────────────────────────────────────────
//
// These pin the `send_prompt_result` invariant: `steer_rx` is always
// `None` on any agent returned to the pool, regardless of which exit
// path fired.
//
// Test 1 (session-create-error path): installs a receiver, then calls
// `send_prompt_result` without the read loop running `take()` — simulating
// any early-return arm (e.g. session-create failure). The receiver must be
// cleared and the next `install_steer_rx` must not panic.
//
// Test 2 (post-read-loop path): receiver is already `None` (the read loop
// already consumed it via `take()`). `send_prompt_result` is idempotent —
// `steer_rx` stays `None` and the next `install_steer_rx` still does not
// panic.

/// After an early-return path (receiver installed but read loop never ran),
/// the returned agent's `steer_rx` is `None` and a subsequent
/// `install_steer_rx` does not panic.
#[tokio::test]
async fn test_send_prompt_result_clears_steer_rx_on_early_return() {
    let acp = AcpClient::spawn(
        "bash",
        &["-c".to_string(), "sleep 10".to_string()],
        &[],
        false,
    )
    .await
    .expect("failed to spawn test agent");
    let mut agent = OwnedAgent {
        index: 0,
        acp,
        state: SessionState::default(),
        model_capabilities: None,
        desired_model: None,
        model_overridden: false,
        desired_model_request_id: None,
        desired_model_pending_ack: false,
        startup_effort: None,
        agent_name: "unknown".into(),
        goose_system_prompt_supported: None,
        protocol_version: 2,
    };

    // Simulate dispatch: install a steer receiver (normally done by
    // `dispatch_pending` before `run_prompt_task` is spawned).
    let (_steer_tx, steer_rx) = tokio::sync::mpsc::channel::<SteerRequest>(1);
    agent.acp.install_steer_rx(steer_rx);

    // Simulate session-create error: early-return path calls
    // `send_prompt_result` without the read loop ever running `take()`.
    let (result_tx, mut result_rx) = tokio::sync::mpsc::unbounded_channel::<PromptResult>();
    let source = PromptSource::Heartbeat;
    send_prompt_result(
        &result_tx,
        "test-turn-id",
        agent,
        source,
        PromptOutcome::Error(AcpError::Protocol("simulated session-create error".into())),
        None,
    );

    // Receive the PromptResult back from the channel.
    let mut result = result_rx.recv().await.expect("PromptResult must be sent");

    // steer_rx must be cleared even though the read loop never ran take().
    assert!(
        result.agent.acp.steer_rx_is_none(),
        "steer_rx must be None after send_prompt_result on error path"
    );

    // The next dispatch can now install a fresh receiver without panicking.
    let (_steer_tx2, steer_rx2) = tokio::sync::mpsc::channel::<SteerRequest>(1);
    result.agent.acp.install_steer_rx(steer_rx2);
    // Reaching here without a panic is the test.
}

/// After a successful prompt (read loop already consumed `steer_rx` via
/// `take()`), `send_prompt_result` is a no-op — `steer_rx` stays `None`
/// and the next `install_steer_rx` does not panic.
#[tokio::test]
async fn test_send_prompt_result_is_noop_when_steer_rx_already_consumed() {
    let acp = AcpClient::spawn(
        "bash",
        &["-c".to_string(), "sleep 10".to_string()],
        &[],
        false,
    )
    .await
    .expect("failed to spawn test agent");
    let agent = OwnedAgent {
        index: 0,
        acp,
        state: SessionState::default(),
        model_capabilities: None,
        desired_model: None,
        model_overridden: false,
        desired_model_request_id: None,
        desired_model_pending_ack: false,
        startup_effort: None,
        agent_name: "unknown".into(),
        goose_system_prompt_supported: None,
        protocol_version: 2,
    };

    // Simulate a completed turn: `steer_rx` was consumed by the read loop
    // (`take()` was called), so it is already `None` when the turn ends.
    assert!(
        agent.acp.steer_rx_is_none(),
        "precondition: steer_rx starts as None"
    );

    let (result_tx, mut result_rx) = tokio::sync::mpsc::unbounded_channel::<PromptResult>();
    let source = PromptSource::Heartbeat;
    send_prompt_result(
        &result_tx,
        "test-turn-id",
        agent,
        source,
        PromptOutcome::Ok(StopReason::EndTurn),
        None,
    );

    let mut result = result_rx.recv().await.expect("PromptResult must be sent");

    // Still None — clear_steer_rx on an already-None field is idempotent.
    assert!(
        result.agent.acp.steer_rx_is_none(),
        "steer_rx must remain None after send_prompt_result on happy path"
    );

    // The next dispatch can install a fresh receiver without panicking.
    let (_steer_tx, steer_rx) = tokio::sync::mpsc::channel::<SteerRequest>(1);
    result.agent.acp.install_steer_rx(steer_rx);
    // Reaching here without a panic is the test.
}

// ── send_steer admission-reason tests ─────────────────────────────────
//
// These pin the fixed structured admission-refusal labels the stock
// admission owner (`send_steer`) reports, and that the fallback log's
// `reason` classification (via `SteerError::admission_reason`) matches
// them branch for branch without touching request content.

/// Insert an in-flight task_map entry for `scope` carrying `steer_tx`,
/// mirroring `mark_agent_busy` — the existing seam for simulating an
/// in-flight prompt task without spawning a real agent turn.
fn mark_agent_busy_with_steer_tx(
    pool: &mut AgentPool,
    scope: SessionScope,
    steer_tx: Option<tokio::sync::mpsc::Sender<SteerRequest>>,
) {
    let abort = pool.join_set.spawn(async {});
    pool.task_map_mut().insert(
        abort.id(),
        TaskMeta {
            agent_index: 0,
            channel_id: Some(scope.channel_id()),
            scope: Some(scope),
            turn_id: "t".into(),
            recoverable_batch: None,
            control_tx: None,
            steer_tx,
            successful_steer_deliveries: HashSet::new(),
        },
    );
}

/// A minimal steer request; the ack oneshot is dropped with the request
/// when admission refuses it, exactly as in production.
fn steer_request() -> SteerRequest {
    let (ack_tx, _ack_rx) = tokio::sync::oneshot::channel::<SteerAck>();
    SteerRequest {
        prompt_blocks: vec!["steer block".into()],
        ack_tx,
    }
}

#[test]
fn send_steer_reports_task_absent_when_no_task_in_flight() {
    let mut pool = AgentPool::from_slots(vec![]);
    let scope = conv(Uuid::nil());
    let err = pool.send_steer(&scope, steer_request()).unwrap_err();
    // Unchanged return shape: the separate task-absent branch keeps
    // PromptCompleted's release-and-normal-dispatch semantics.
    assert!(matches!(err, SteerError::PromptCompleted));
    assert_eq!(
        err.admission_reason(),
        Some(SteerAdmissionReason::TaskAbsent)
    );
}

#[tokio::test]
async fn send_steer_reports_sender_absent_when_no_steer_sender_installed() {
    let mut pool = AgentPool::from_slots(vec![]);
    let scope = conv(Uuid::nil());
    // The existing seam inserts the in-flight task with steer_tx: None.
    mark_agent_busy(&mut pool, 0, scope.clone());
    let err = pool.send_steer(&scope, steer_request()).unwrap_err();
    assert!(matches!(&err, SteerError::Transport(msg) if msg == "sender_absent"));
    assert_eq!(
        err.admission_reason(),
        Some(SteerAdmissionReason::SenderAbsent)
    );
}

#[tokio::test]
async fn send_steer_reports_mailbox_full_when_one_steer_already_in_flight() {
    let mut pool = AgentPool::from_slots(vec![]);
    let scope = conv(Uuid::nil());
    let (tx, mut rx) = tokio::sync::mpsc::channel::<SteerRequest>(1);
    mark_agent_busy_with_steer_tx(&mut pool, scope.clone(), Some(tx.clone()));
    // Fill the capacity-1 mailbox: one steer write already in flight.
    tx.try_send(steer_request())
        .expect("capacity-1 mailbox accepts the first in-flight steer");
    let err = pool.send_steer(&scope, steer_request()).unwrap_err();
    assert!(matches!(&err, SteerError::Transport(msg) if msg == "mailbox_full"));
    assert_eq!(
        err.admission_reason(),
        Some(SteerAdmissionReason::MailboxFull)
    );
    // The already-admitted request is untouched by the refused second
    // attempt: send results are preserved.
    let admitted = rx.try_recv().expect("first in-flight steer still queued");
    assert_eq!(admitted.prompt_blocks, vec!["steer block".to_string()]);
}

#[tokio::test]
async fn send_steer_reports_mailbox_closed_after_receiver_dropped() {
    let mut pool = AgentPool::from_slots(vec![]);
    let scope = conv(Uuid::nil());
    let (tx, rx) = tokio::sync::mpsc::channel::<SteerRequest>(1);
    mark_agent_busy_with_steer_tx(&mut pool, scope.clone(), Some(tx));
    drop(rx); // read loop torn down before this request arrived
    let err = pool.send_steer(&scope, steer_request()).unwrap_err();
    assert!(matches!(&err, SteerError::Transport(msg) if msg == "mailbox_closed"));
    assert_eq!(
        err.admission_reason(),
        Some(SteerAdmissionReason::MailboxClosed)
    );
}

#[tokio::test]
async fn send_steer_ok_hands_request_to_read_loop_receiver() {
    let mut pool = AgentPool::from_slots(vec![]);
    let scope = conv(Uuid::nil());
    let (tx, mut rx) = tokio::sync::mpsc::channel::<SteerRequest>(1);
    mark_agent_busy_with_steer_tx(&mut pool, scope.clone(), Some(tx));
    let (ack_tx, mut ack_rx) = tokio::sync::oneshot::channel::<SteerAck>();
    pool.send_steer(
        &scope,
        SteerRequest {
            prompt_blocks: vec!["steer block".into()],
            ack_tx,
        },
    )
    .expect("admission succeeds with a live receiver");
    let admitted = rx
        .recv()
        .await
        .expect("request reaches the read loop mailbox");
    assert_eq!(admitted.prompt_blocks, vec!["steer block".to_string()]);
    admitted
        .ack_tx
        .send(SteerAck::PromptCompletedNeutral)
        .expect("ack oneshot survives admission");
    assert!(matches!(
        ack_rx.try_recv(),
        Ok(SteerAck::PromptCompletedNeutral)
    ));
}

#[test]
fn steer_admission_reason_labels_round_trip_with_send_steer_refusals() {
    // send_steer writes exactly these labels via transport_refusal;
    // admission_reason must classify them back without drift.
    for reason in [
        SteerAdmissionReason::SenderAbsent,
        SteerAdmissionReason::MailboxFull,
        SteerAdmissionReason::MailboxClosed,
    ] {
        assert_eq!(reason.transport_refusal().admission_reason(), Some(reason));
    }
    assert_eq!(
        SteerError::PromptCompleted.admission_reason(),
        Some(SteerAdmissionReason::TaskAbsent)
    );
    // Fixed vocabulary the fallback log reports.
    assert_eq!(SteerAdmissionReason::TaskAbsent.as_str(), "task_absent");
    assert_eq!(SteerAdmissionReason::SenderAbsent.as_str(), "sender_absent");
    assert_eq!(SteerAdmissionReason::MailboxFull.as_str(), "mailbox_full");
    assert_eq!(
        SteerAdmissionReason::MailboxClosed.as_str(),
        "mailbox_closed"
    );
}

#[test]
fn steer_admission_reason_excludes_post_admission_errors() {
    // Ack-native write failures are built in the read loop AFTER
    // admission (acp.rs carries the AcpError display); they and the
    // other ack outcomes must never classify as admission refusals.
    let post_admission = [
        SteerError::Transport("I/O error: broken pipe mid-write".into()),
        SteerError::AgentError {
            code: -32601,
            message: "method not found".into(),
        },
        SteerError::ExpectedRunIdMissing,
        SteerError::OutcomeRejected {
            outcome: "failed".into(),
        },
    ];
    for err in post_admission {
        assert_eq!(
            err.admission_reason(),
            None,
            "{err:?} is post-admission and must not classify as admission"
        );
    }
}

// ── NIP-AM emit-hook unit tests ────────────────────────────────────────

/// `acp_stop_to_core` maps all ACP stop reasons to the correct NIP-AM
/// variants without panicking on any input.
#[test]
fn test_acp_stop_to_core_maps_all_variants() {
    use buzz_core::agent_turn_metric::StopReason as CoreStop;
    assert_eq!(acp_stop_to_core(&StopReason::EndTurn), CoreStop::EndTurn);
    assert_eq!(
        acp_stop_to_core(&StopReason::Cancelled),
        CoreStop::Cancelled
    );
    assert_eq!(
        acp_stop_to_core(&StopReason::MaxTokens),
        CoreStop::MaxTokens
    );
    assert_eq!(
        acp_stop_to_core(&StopReason::MaxTurnRequests),
        CoreStop::Unknown
    );
    assert_eq!(acp_stop_to_core(&StopReason::Refusal), CoreStop::Unknown);
}

/// `publish_agent_turn_metric` is a no-op when `usage` is `None`.
#[tokio::test]
async fn test_publish_agent_turn_metric_noop_on_no_usage() {
    let ctx = make_prompt_context_no_owner();
    // usage = None → early return, no panic.
    publish_agent_turn_metric(
        &ctx,
        None,
        None,
        "sess-1",
        "turn-1",
        Some(buzz_core::agent_turn_metric::StopReason::EndTurn),
    )
    .await;
}

/// `publish_agent_turn_metric` is a no-op when `owner_pubkey` is absent.
#[tokio::test]
async fn test_publish_agent_turn_metric_noop_on_no_owner() {
    let ctx = make_prompt_context_no_owner();
    let usage = crate::usage::TurnUsage {
        session_id: "sess-1".to_string(),
        turn_seq: 1,
        delta_reliable: true,
        turn_input_tokens: Some(100),
        turn_output_tokens: Some(50),
        turn_total_tokens: None,
        turn_cost_usd: None,
        turn_cache_read_tokens: None,
        turn_cache_write_tokens: None,
        cumulative_input_tokens: Some(100),
        cumulative_output_tokens: Some(50),
        cumulative_total_tokens: None,
        cumulative_cost_usd: None,
        cumulative_cache_read_tokens: None,
        cumulative_cache_write_tokens: None,
        model: None,
        pricing_identity: None,
    };
    // owner_pubkey = None → early return, no panic.
    publish_agent_turn_metric(
        &ctx,
        Some(usage),
        None,
        "sess-1",
        "turn-1",
        Some(buzz_core::agent_turn_metric::StopReason::EndTurn),
    )
    .await;
}

/// `publish_agent_turn_metric` encrypts the payload when owner is present
/// (the HTTP submit will fail in tests, but we verify no panic and the
/// encrypt/sign path executes).
#[tokio::test]
async fn test_publish_agent_turn_metric_encrypts_with_owner() {
    let agent_keys = nostr::Keys::generate();
    let owner_keys = nostr::Keys::generate();
    let ctx = make_prompt_context_with_owner(&agent_keys, owner_keys.public_key());
    let usage = crate::usage::TurnUsage {
        session_id: "sess-1".to_string(),
        turn_seq: 1,
        delta_reliable: true,
        turn_input_tokens: Some(200),
        turn_output_tokens: Some(80),
        turn_total_tokens: None,
        turn_cost_usd: Some(0.001),
        turn_cache_read_tokens: None,
        turn_cache_write_tokens: None,
        cumulative_input_tokens: Some(200),
        cumulative_output_tokens: Some(80),
        cumulative_total_tokens: None,
        cumulative_cost_usd: Some(0.001),
        cumulative_cache_read_tokens: None,
        cumulative_cache_write_tokens: None,
        model: None,
        pricing_identity: None,
    };
    // Will try to publish and fail (no real relay) but must not panic.
    publish_agent_turn_metric(
        &ctx,
        Some(usage),
        Some(uuid::Uuid::new_v4()),
        "sess-1",
        "turn-1",
        Some(buzz_core::agent_turn_metric::StopReason::EndTurn),
    )
    .await;
}

/// Regression for the control-cancel drain: `publish_agent_turn_metric`
/// with a `Cancelled` stop reason and pending usage executes without panic
/// (encrypt+sign path). This mirrors the control-signal arm that previously
/// returned early without draining usage.
#[tokio::test]
async fn test_publish_agent_turn_metric_cancelled_stop_reason() {
    let agent_keys = nostr::Keys::generate();
    let owner_keys = nostr::Keys::generate();
    let ctx = make_prompt_context_with_owner(&agent_keys, owner_keys.public_key());
    let usage = crate::usage::TurnUsage {
        session_id: "sess-cancel".to_string(),
        turn_seq: 2,
        delta_reliable: true,
        turn_input_tokens: Some(50),
        turn_output_tokens: Some(20),
        turn_total_tokens: None,
        turn_cost_usd: None,
        turn_cache_read_tokens: None,
        turn_cache_write_tokens: None,
        cumulative_input_tokens: Some(150),
        cumulative_output_tokens: Some(70),
        cumulative_total_tokens: None,
        cumulative_cost_usd: None,
        cumulative_cache_read_tokens: None,
        cumulative_cache_write_tokens: None,
        model: None,
        pricing_identity: None,
    };
    // Must not panic; HTTP submit will fail (no real relay) — that's fine.
    publish_agent_turn_metric(
        &ctx,
        Some(usage),
        Some(uuid::Uuid::new_v4()),
        "sess-cancel",
        "turn-cancel",
        Some(buzz_core::agent_turn_metric::StopReason::Cancelled),
    )
    .await;
}

/// `publish_agent_turn_metric` uses `ctx.harness_name` in the payload.
/// A buzz-agent-commanded context must not panic — verifies the harness
/// field flows through encrypt/sign without error.
#[tokio::test]
async fn test_publish_agent_turn_metric_buzz_agent_harness_name() {
    let agent_keys = nostr::Keys::generate();
    let owner_keys = nostr::Keys::generate();
    let mut ctx = make_prompt_context_with_owner(&agent_keys, owner_keys.public_key());
    ctx.harness_name = "buzz-agent".to_string();
    let usage = crate::usage::TurnUsage {
        session_id: "sess-ba".to_string(),
        turn_seq: 1,
        delta_reliable: false, // first turn from buzz-agent
        turn_input_tokens: None,
        turn_output_tokens: None,
        turn_total_tokens: None,
        turn_cost_usd: None,
        turn_cache_read_tokens: None,
        turn_cache_write_tokens: None,
        cumulative_input_tokens: Some(400),
        cumulative_output_tokens: Some(100),
        cumulative_total_tokens: None,
        cumulative_cost_usd: None,
        cumulative_cache_read_tokens: None,
        cumulative_cache_write_tokens: None,
        model: None,
        pricing_identity: None,
    };
    // Will try to publish (encrypt succeeds) and fail HTTP (no relay) — must not panic.
    publish_agent_turn_metric(
        &ctx,
        Some(usage),
        Some(uuid::Uuid::new_v4()),
        "sess-ba",
        "turn-ba",
        Some(buzz_core::agent_turn_metric::StopReason::EndTurn),
    )
    .await;
}

/// `build_turn_metric_counts` maps exact turn and cumulative totals from
/// `TurnUsage` to the corresponding `TokenCounts.total_tokens` fields.
/// Reverting the production fields at the call site to `None` would break
/// this test; the test constrains the real code path.
#[test]
fn test_build_turn_metric_counts_exact_totals_map_through() {
    let usage = crate::usage::TurnUsage {
        session_id: "sess-total".to_string(),
        turn_seq: 2,
        delta_reliable: true,
        turn_input_tokens: Some(100),
        turn_output_tokens: Some(30),
        turn_total_tokens: Some(130), // genuine per-turn total
        turn_cost_usd: None,
        turn_cache_read_tokens: None,
        turn_cache_write_tokens: None,
        cumulative_input_tokens: Some(500),
        cumulative_output_tokens: Some(120),
        cumulative_total_tokens: Some(620), // genuine cumulative total
        cumulative_cost_usd: None,
        cumulative_cache_read_tokens: None,
        cumulative_cache_write_tokens: None,
        model: None,
        pricing_identity: None,
    };

    let (turn, cumulative) = crate::pool::build_turn_metric_counts(&usage);

    // Serialise to JSON — this is what ultimately goes on the wire.
    let turn_json = serde_json::to_value(turn.as_ref().expect("turn counts present")).unwrap();
    let cum_json =
        serde_json::to_value(cumulative.as_ref().expect("cumulative counts present")).unwrap();

    // Per-turn total must be the genuine provider-reported value.
    assert_eq!(
        turn_json["totalTokens"],
        serde_json::json!(130),
        "per-turn total must map to TokenCounts.totalTokens in wire JSON"
    );
    assert_eq!(turn_json["inputTokens"], serde_json::json!(100));
    assert_eq!(turn_json["outputTokens"], serde_json::json!(30));

    // Cumulative total must be the genuine session total.
    assert_eq!(
        cum_json["totalTokens"],
        serde_json::json!(620),
        "cumulative total must map to TokenCounts.totalTokens in wire JSON"
    );
    assert_eq!(cum_json["inputTokens"], serde_json::json!(500));
    assert_eq!(cum_json["outputTokens"], serde_json::json!(120));
}

/// When totals are absent, `build_turn_metric_counts` must produce null
/// `total_tokens` — never a derived input+output sum (NIP-AM MUST NOT).
/// Reverting the production fields to hardcoded `None` would leave this test
/// passing but input/output would disagree, making the null-path detectable.
#[test]
fn test_build_turn_metric_counts_null_totals_never_derived() {
    let usage = crate::usage::TurnUsage {
        session_id: "sess-nototal".to_string(),
        turn_seq: 1,
        delta_reliable: true,
        turn_input_tokens: Some(200),
        turn_output_tokens: Some(60),
        turn_total_tokens: None, // provider did not supply a total
        turn_cost_usd: None,
        turn_cache_read_tokens: None,
        turn_cache_write_tokens: None,
        cumulative_input_tokens: Some(200),
        cumulative_output_tokens: Some(60),
        cumulative_total_tokens: None, // session has no total
        cumulative_cost_usd: None,
        cumulative_cache_read_tokens: None,
        cumulative_cache_write_tokens: None,
        model: None,
        pricing_identity: None,
    };

    let (turn, cumulative) = crate::pool::build_turn_metric_counts(&usage);

    let turn_json = serde_json::to_value(turn.as_ref().expect("turn counts present")).unwrap();
    let cum_json =
        serde_json::to_value(cumulative.as_ref().expect("cumulative counts present")).unwrap();

    // total_tokens must be null in the wire JSON.
    assert!(
        turn_json["totalTokens"].is_null(),
        "absent turn total must serialize as null — not derived from in+out"
    );
    assert!(
        cum_json["totalTokens"].is_null(),
        "absent cumulative total must serialize as null — not derived from in+out"
    );

    // Input/output must still carry their real values.
    assert_eq!(
        turn_json["inputTokens"],
        serde_json::json!(200),
        "inputTokens must be present even when total is absent"
    );
    assert_eq!(
        turn_json["outputTokens"],
        serde_json::json!(60),
        "outputTokens must be present even when total is absent"
    );

    // The null total must not equal the input+output sum — it must be genuinely null.
    let derived_sum = serde_json::json!(200u64 + 60u64);
    assert_ne!(
        turn_json["totalTokens"], derived_sum,
        "total_tokens must never equal input+output when provider omitted it"
    );
}

/// A payload with nonzero `accumulatedCachedInputTokens` on the second turn
/// must produce a kind:44200 payload where `cumulative.cacheReadTokens` is
/// nonzero and `turn.cacheReadTokens` reflects the per-turn delta.
/// This is the acceptance-criterion test: it proves the threading is live,
/// not hardcoded to None.
#[test]
fn test_build_turn_metric_counts_cache_read_tokens_thread_through() {
    // Wire-parse a buzz-agent payload with cache, run it through the tracker,
    // and verify the published TokenCounts carry the cache field.
    let raw1 = serde_json::json!({
        "sessionId": "cache-sess",
        "update": {
            "sessionUpdate": "usage_update",
            "accumulatedInputTokens": 15_091,
            "accumulatedOutputTokens": 156,
            "accumulatedCachedInputTokens": 5_033,
        }
    });
    let raw2 = serde_json::json!({
        "sessionId": "cache-sess",
        "update": {
            "sessionUpdate": "usage_update",
            "accumulatedInputTokens": 28_500,
            "accumulatedOutputTokens": 310,
            "accumulatedCachedInputTokens": 11_000,
        }
    });

    let mut tracker = crate::usage::UsageTracker::default();

    // Turn 1 — establish baseline (delta unreliable, but cumulative still present).
    tracker.begin_turn("cache-sess");
    if let crate::usage::GooseSessionUpdateVariant::UsageUpdate(p) =
        serde_json::from_value::<crate::usage::GooseSessionUpdateNotification>(raw1)
            .unwrap()
            .update
    {
        tracker.record("cache-sess", &p);
    }
    let t1 = tracker.take().expect("turn 1");

    // Turn 1: cumulative must carry the cache count; turn delta is None (no baseline).
    let (turn1, cum1) = crate::pool::build_turn_metric_counts(&t1);
    // delta_reliable = false on first turn → no turn counts.
    assert!(turn1.is_none(), "first turn: no reliable turn counts");
    let cum1 = cum1.expect("cumulative always present");
    assert_eq!(
        cum1.cache_read_tokens,
        Some(5_033),
        "cumulative.cacheReadTokens must be 5033 after turn 1"
    );

    // Turn 2 — delta reliable.
    tracker.begin_turn("cache-sess");
    if let crate::usage::GooseSessionUpdateVariant::UsageUpdate(p) =
        serde_json::from_value::<crate::usage::GooseSessionUpdateNotification>(raw2)
            .unwrap()
            .update
    {
        tracker.record("cache-sess", &p);
    }
    let t2 = tracker.take().expect("turn 2");

    let (turn2, cum2) = crate::pool::build_turn_metric_counts(&t2);

    let turn2 = turn2.expect("reliable turn counts on turn 2");
    // Per-turn cache delta: 11_000 - 5_033 = 5_967.
    assert_eq!(
        turn2.cache_read_tokens,
        Some(5_967),
        "turn.cacheReadTokens must be the per-turn delta"
    );
    // cache_write_tokens: None in this test because the payloads don't
    // include accumulatedCacheWriteTokens (Anthropic cache-read only test).
    assert!(
        turn2.cache_write_tokens.is_none(),
        "cache_write_tokens must be None when harness omits the field"
    );

    let cum2 = cum2.expect("cumulative always present");
    assert_eq!(
        cum2.cache_read_tokens,
        Some(11_000),
        "cumulative.cacheReadTokens must be 11_000 after turn 2"
    );
    assert!(
        cum2.cache_write_tokens.is_none(),
        "cache_write_tokens must be None on cumulative too"
    );
}

pub(crate) fn make_prompt_context_no_owner() -> PromptContext {
    let agent_keys = nostr::Keys::generate();
    make_prompt_context_impl(&agent_keys, None)
}

fn make_prompt_context_with_owner(
    agent_keys: &nostr::Keys,
    owner_pubkey: nostr::PublicKey,
) -> PromptContext {
    make_prompt_context_impl(agent_keys, Some(owner_pubkey))
}

fn make_prompt_context_impl(
    agent_keys: &nostr::Keys,
    owner_pubkey: Option<nostr::PublicKey>,
) -> PromptContext {
    use crate::relay::RestClient;
    PromptContext {
        mcp_servers: vec![],
        initial_message: None,
        idle_timeout: Duration::from_secs(60),
        max_turn_duration: Duration::from_secs(120),
        turn_liveness_interval: Duration::ZERO,
        dedup_mode: DedupMode::Drop,
        system_prompt: None,
        session_title: None,
        team_instructions: None,
        heartbeat_prompt: None,
        base_prompt: None,
        cwd: ".".to_string(),
        rest_client: RestClient {
            http: reqwest::Client::new(),
            base_url: "http://127.0.0.1:0".to_string(),
            keys: agent_keys.clone(),
            auth_tag_json: None,
        },
        channel_info: ChannelInfoResolver::new(
            std::collections::HashMap::new(),
            RestClient {
                http: reqwest::Client::new(),
                base_url: "http://127.0.0.1:0".to_string(),
                keys: agent_keys.clone(),
                auth_tag_json: None,
            },
        ),
        context_message_limit: 0,
        channel_context_message_limit: 0,
        max_turns_per_session: 0,
        permission_mode: PermissionMode::new("default"),
        agent_keys: agent_keys.clone(),
        agent_owner_pubkey: owner_pubkey,
        memory_enabled: false,
        harness_name: "goose".to_string(),
        relay_url: "ws://127.0.0.1:3000".to_string(),
    }
}

// ── huddle instructions ─────────────────────────────────────────────────

#[test]
fn huddle_instructions_append_as_system_section() {
    assert_eq!(
        with_huddle_instructions(Some("base".into()), Some("  reply now  ")).as_deref(),
        Some("base\n\n<huddle-instructions>\nreply now\n</huddle-instructions>")
    );
}

#[test]
fn huddle_instructions_require_owner_signature_and_channel() {
    let owner = Keys::generate();
    let stranger = Keys::generate();
    let channel = Uuid::parse_str("00f1ccaf-1506-4dd7-9a0e-fa67e9e486ae").unwrap();
    let event = |keys: &Keys, channel_id: Uuid| {
        let channel_id = channel_id.to_string();
        let h_tag = Tag::parse(["h", channel_id.as_str()]).unwrap();
        serde_json::to_value(
            EventBuilder::new(
                Kind::Custom(buzz_core::kind::KIND_HUDDLE_GUIDELINES as u16),
                "reply immediately",
            )
            .tags([h_tag])
            .sign_with_keys(keys)
            .unwrap(),
        )
        .unwrap()
    };

    assert_eq!(
        huddle_instructions_from_query_response(
            &[event(&owner, channel)],
            channel,
            &owner.public_key(),
        )
        .as_deref(),
        Some("reply immediately")
    );
    assert!(huddle_instructions_from_query_response(
        &[event(&stranger, channel)],
        channel,
        &owner.public_key(),
    )
    .is_none());
    assert!(huddle_instructions_from_query_response(
        &[event(&owner, Uuid::new_v4())],
        channel,
        &owner.public_key(),
    )
    .is_none());
}

// ── render_canvas_section ────────────────────────────────────────────────

#[test]
fn test_render_canvas_section_produces_exact_shape() {
    let id = "a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2";
    let ts = "2024-01-15T10:30:00+00:00";
    let uuid = "00f1ccaf-1506-4dd7-9a0e-fa67e9e486ae";
    let section = render_canvas_section(id, ts, uuid, CanvasRender::Birth);
    assert_eq!(
            section,
            "<channel-canvas>\n\
             Canvas revision (event ID): a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2\n\
             Last modified: 2024-01-15T10:30:00+00:00\n\
             Fetch current content with: buzz canvas get --channel 00f1ccaf-1506-4dd7-9a0e-fa67e9e486ae\n\
             </channel-canvas>"
        );
}

#[test]
fn a_canvas_refresh_names_the_new_revision_and_asks_for_a_re_read() {
    let id = "a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2";
    let uuid = "00f1ccaf-1506-4dd7-9a0e-fa67e9e486ae";
    let section = render_canvas_section(id, "2024-01-15T10:30:00Z", uuid, CanvasRender::Refresh);

    assert!(section.starts_with("<channel-canvas state=\"updated\">"));
    assert!(section.contains(id), "the new revision is the label");
    assert!(
        section.contains(&format!("buzz canvas get --channel {uuid}")),
        "the notice repeats the command rather than relying on recall"
    );
    // The harness emits this only because the canvas moved, so asking the
    // model to diff revisions would be redundant work it can get wrong.
    assert!(
        !section.contains("system prompt") && !section.contains("differs"),
        "the notice must not ask for a revision comparison: {section}"
    );
}

/// A cleared canvas is onboarding at birth and news mid-session — an agent
/// that already fetched the old content has no other way to learn it went.
#[test]
fn a_cleared_canvas_nudges_at_birth_and_is_announced_on_refresh() {
    let ev = make_canvas_event_value("   ");
    assert_eq!(
        canvas_section_from_query_response(
            std::slice::from_ref(&ev),
            CHANNEL_UUID,
            CanvasRender::Birth
        ),
        Some(render_canvas_empty_section(CHANNEL_UUID))
    );

    let refreshed = canvas_section_from_query_response(&[ev], CHANNEL_UUID, CanvasRender::Refresh)
        .expect("a mid-session clear is news");
    assert_eq!(refreshed, render_canvas_cleared_section());
}

// ── with_canvas ──────────────────────────────────────────────────────────

#[test]
fn test_with_canvas_appends_to_existing_prompt() {
    let result = with_canvas(Some("base content".into()), Some("[Channel Canvas]\nstuff"));
    assert_eq!(
        result.unwrap(),
        "base content\n\n<channel-canvas>\nstuff\n</channel-canvas>"
    );
}

#[test]
fn test_with_canvas_returns_canvas_alone_when_no_prompt() {
    let result = with_canvas(None, Some("[Channel Canvas]\nstuff"));
    assert_eq!(
        result.unwrap(),
        "<channel-canvas>\nstuff\n</channel-canvas>"
    );
}

#[test]
fn test_with_canvas_returns_prompt_alone_when_no_canvas() {
    let result = with_canvas(Some("base content".into()), None);
    assert_eq!(result.unwrap(), "base content");
}

#[test]
fn test_with_canvas_returns_none_when_both_absent() {
    let result = with_canvas(None, None);
    assert!(result.is_none());
}

// ── canvas_sections cache invalidation ───────────────────────────────────

#[test]
fn test_invalidate_channel_clears_canvas_section() {
    let ch = Uuid::new_v4();
    let mut s = SessionState::default();
    s.sessions.insert(conv(ch), "sess".into());
    s.canvas_sections
        .insert(conv(ch), "[Channel Canvas]\nrev abc".into());

    s.invalidate_channel(&ch);

    assert!(!s.canvas_sections.contains_key(&conv(ch)));
    assert!(!s.sessions.contains_key(&conv(ch)));
}

#[test]
fn test_invalidate_all_clears_canvas_sections() {
    let ch_a = Uuid::new_v4();
    let ch_b = Uuid::new_v4();
    let mut s = SessionState::default();
    s.canvas_sections.insert(conv(ch_a), "canvas-a".into());
    s.canvas_sections.insert(conv(ch_b), "canvas-b".into());
    s.sessions.insert(conv(ch_a), "sess-a".into());

    s.invalidate_all();

    assert!(s.canvas_sections.is_empty());
    assert!(s.sessions.is_empty());
}

#[test]
fn test_invalidate_channel_leaves_other_channels_canvas_intact() {
    let ch_a = Uuid::new_v4();
    let ch_b = Uuid::new_v4();
    let mut s = SessionState::default();
    s.sessions.insert(conv(ch_a), "sess-a".into());
    s.sessions.insert(conv(ch_b), "sess-b".into());
    s.canvas_sections.insert(conv(ch_a), "canvas-a".into());
    s.canvas_sections.insert(conv(ch_b), "canvas-b".into());

    s.invalidate_channel(&ch_a);

    assert!(!s.canvas_sections.contains_key(&conv(ch_a)));
    assert_eq!(s.canvas_sections.get(&conv(ch_b)).unwrap(), "canvas-b");
}

#[test]
fn test_has_channel_state_true_when_only_canvas_section_present() {
    let ch = Uuid::new_v4();
    let mut s = SessionState::default();
    s.canvas_sections.insert(conv(ch), "canvas".into());
    assert!(s.has_channel_state(&ch));
}

// ── canvas_section_from_query_response ───────────────────────────────────

const CHANNEL_UUID: &str = "00f1ccaf-1506-4dd7-9a0e-fa67e9e486ae";

/// Build a real, cryptographically signed Nostr canvas event for tests.
///
/// Includes the correct kind (40100) and an `h` tag carrying `CHANNEL_UUID`
/// so all structural and content validations pass.
fn make_canvas_event_value(content: &str) -> serde_json::Value {
    let keys = Keys::generate();
    let h_tag = Tag::parse(["h", CHANNEL_UUID]).expect("h tag");
    let event = EventBuilder::new(Kind::Custom(buzz_core::kind::KIND_CANVAS as u16), content)
        .tags([h_tag])
        .sign_with_keys(&keys)
        .expect("sign");
    serde_json::to_value(&event).expect("serialise")
}

#[test]
fn test_canvas_section_from_query_response_happy_path() {
    let ev = make_canvas_event_value("# Team instructions\nBe helpful.");
    let id = ev["id"].as_str().unwrap().to_string();
    let result = canvas_section_from_query_response(&[ev], CHANNEL_UUID, CanvasRender::Birth);
    let section = result.expect("expected Some");
    assert!(section.contains(&id), "section must contain the event id");
    assert!(section.contains("buzz canvas get --channel"));
    assert!(section.contains(CHANNEL_UUID));
    assert!(section.starts_with("<channel-canvas>"));
    // Timestamp must use Z suffix, not +00:00
    assert!(section.contains('Z'), "timestamp must use Z suffix");
}

/// A channel with no canvas still gets told the facility exists — that is
/// the one moment an agent has no other way to discover it.
#[test]
fn test_canvas_section_from_query_response_empty_array_nudges_at_birth() {
    assert_eq!(
        canvas_section_from_query_response(&[], CHANNEL_UUID, CanvasRender::Birth),
        Some(render_canvas_empty_section(CHANNEL_UUID))
    );
    // A refresh has nothing to supersede: the session was never handed a
    // revision, so announcing "it changed" would be false.
    assert!(canvas_section_from_query_response(&[], CHANNEL_UUID, CanvasRender::Refresh).is_none());
}

#[test]
fn test_canvas_section_from_query_response_blank_content_nudges_at_birth() {
    let ev = make_canvas_event_value("   ");
    assert_eq!(
        canvas_section_from_query_response(&[ev], CHANNEL_UUID, CanvasRender::Birth),
        Some(render_canvas_empty_section(CHANNEL_UUID)),
        "a cleared canvas reads the same as one never written"
    );
}

#[test]
fn test_canvas_section_from_query_response_empty_content_nudges_at_birth() {
    let ev = make_canvas_event_value("");
    assert_eq!(
        canvas_section_from_query_response(&[ev], CHANNEL_UUID, CanvasRender::Birth),
        Some(render_canvas_empty_section(CHANNEL_UUID))
    );
}

/// A bare JSON object with a plausible-looking id but missing pubkey/sig/kind/tags
/// must be rejected — not silently accepted with partial metadata.
#[test]
fn test_canvas_section_from_query_response_partial_object_returns_none() {
    let partial = serde_json::json!({
        "id": "a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2",
        "created_at": 1705312200_i64,
        "content": "some instructions"
    });
    let result = canvas_section_from_query_response(&[partial], CHANNEL_UUID, CanvasRender::Birth);
    assert!(
        result.is_none(),
        "partial event object (missing pubkey/sig/kind/tags) must return None"
    );
}

/// A JSON object that looks like an event but has `created_at` as a string
/// must be rejected — the nostr::Event parser enforces integer type.
#[test]
fn test_canvas_section_from_query_response_string_timestamp_returns_none() {
    let keys = Keys::generate();
    let h_tag = Tag::parse(["h", CHANNEL_UUID]).expect("h tag");
    let mut ev = serde_json::to_value(
        EventBuilder::new(Kind::Custom(buzz_core::kind::KIND_CANVAS as u16), "content")
            .tags([h_tag])
            .sign_with_keys(&keys)
            .expect("sign"),
    )
    .expect("serialise");
    // Corrupt created_at to a string value.
    ev["created_at"] = serde_json::Value::String("2026-03-15T16:30:00+00:00".into());
    let result = canvas_section_from_query_response(&[ev], CHANNEL_UUID, CanvasRender::Birth);
    assert!(
        result.is_none(),
        "string created_at must be rejected by nostr::Event deserialiser"
    );
}

/// A JSON object that looks like an event but is missing `created_at`
/// must be rejected — nostr::Event requires the field.
#[test]
fn test_canvas_section_from_query_response_missing_timestamp_returns_none() {
    let keys = Keys::generate();
    let h_tag = Tag::parse(["h", CHANNEL_UUID]).expect("h tag");
    let mut ev = serde_json::to_value(
        EventBuilder::new(Kind::Custom(buzz_core::kind::KIND_CANVAS as u16), "content")
            .tags([h_tag])
            .sign_with_keys(&keys)
            .expect("sign"),
    )
    .expect("serialise");
    ev.as_object_mut().unwrap().remove("created_at");
    let result = canvas_section_from_query_response(&[ev], CHANNEL_UUID, CanvasRender::Birth);
    assert!(
        result.is_none(),
        "missing created_at must be rejected by nostr::Event deserialiser"
    );
}

/// An event with a timestamp at Timestamp::max() (u64::MAX) must return None.
///
/// `u64::MAX as i64` wraps to -1, which chrono silently accepts as
/// 1969-12-31T23:59:59Z. The checked i64::try_from must reject it first.
#[test]
fn test_canvas_section_from_query_response_timestamp_max_returns_none() {
    let keys = Keys::generate();
    let h_tag = Tag::parse(["h", CHANNEL_UUID]).expect("h tag");
    let ev = serde_json::to_value(
        EventBuilder::new(Kind::Custom(buzz_core::kind::KIND_CANVAS as u16), "content")
            .tags([h_tag])
            .custom_created_at(Timestamp::max())
            .sign_with_keys(&keys)
            .expect("sign"),
    )
    .expect("serialise");
    let result = canvas_section_from_query_response(&[ev], CHANNEL_UUID, CanvasRender::Birth);
    assert!(
        result.is_none(),
        "Timestamp::max() (u64::MAX) must return None — not wrap to 1969"
    );
}

/// A structurally complete but tampered event (content altered after signing)
/// must be rejected by event.verify().
#[test]
fn test_canvas_section_from_query_response_tampered_event_returns_none() {
    let keys = Keys::generate();
    let h_tag = Tag::parse(["h", CHANNEL_UUID]).expect("h tag");
    let mut ev = serde_json::to_value(
        EventBuilder::new(
            Kind::Custom(buzz_core::kind::KIND_CANVAS as u16),
            "original",
        )
        .tags([h_tag])
        .sign_with_keys(&keys)
        .expect("sign"),
    )
    .expect("serialise");
    // Tamper the content after signing — id and sig no longer agree.
    ev["content"] = serde_json::Value::String("injected instructions".into());
    let result = canvas_section_from_query_response(&[ev], CHANNEL_UUID, CanvasRender::Birth);
    assert!(
        result.is_none(),
        "tampered event must fail verify() and return None"
    );
}

/// An event with the wrong kind (not 40100) must be rejected.
#[test]
fn test_canvas_section_from_query_response_wrong_kind_returns_none() {
    let keys = Keys::generate();
    let h_tag = Tag::parse(["h", CHANNEL_UUID]).expect("h tag");
    let ev = serde_json::to_value(
        EventBuilder::new(Kind::Custom(9), "content")
            .tags([h_tag])
            .sign_with_keys(&keys)
            .expect("sign"),
    )
    .expect("serialise");
    let result = canvas_section_from_query_response(&[ev], CHANNEL_UUID, CanvasRender::Birth);
    assert!(result.is_none(), "wrong kind must return None");
}

/// An event missing the expected h-tag (or carrying a different channel UUID)
/// must be rejected.
#[test]
fn test_canvas_section_from_query_response_wrong_h_tag_returns_none() {
    let keys = Keys::generate();
    let wrong_h = Tag::parse(["h", "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee"]).expect("h tag");
    let ev = serde_json::to_value(
        EventBuilder::new(Kind::Custom(buzz_core::kind::KIND_CANVAS as u16), "content")
            .tags([wrong_h])
            .sign_with_keys(&keys)
            .expect("sign"),
    )
    .expect("serialise");
    let result = canvas_section_from_query_response(&[ev], CHANNEL_UUID, CanvasRender::Birth);
    assert!(result.is_none(), "mismatched h-tag must return None");
}

#[test]
fn test_canvas_section_from_query_response_timestamp_uses_z_suffix() {
    let ev = make_canvas_event_value("instructions");
    let result = canvas_section_from_query_response(&[ev], CHANNEL_UUID, CanvasRender::Birth);
    let section = result.expect("valid event must produce a section");
    assert!(
        section.contains('Z'),
        "RFC3339 timestamp must use Z suffix, not +00:00"
    );
    assert!(
        !section.contains("+00:00"),
        "timestamp must not use +00:00 offset"
    );
}

// ── new-session channel context (one resolve, two consumers) ─────────────

/// A [`ChannelInfoResolver`] whose lazy REST fallback is served by a local
/// HTTP server, plus a counter of the requests that actually reached it.
/// Counting real requests is the point: the composition tests are pure and
/// cannot see duplicated I/O.
async fn counting_resolver(
    response: serde_json::Value,
) -> (
    ChannelInfoResolver,
    std::sync::Arc<std::sync::atomic::AtomicUsize>,
    tokio::task::JoinHandle<()>,
) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind test HTTP server");
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let requests = std::sync::Arc::new(AtomicUsize::new(0));
    let server_requests = requests.clone();
    let body = response.to_string();
    let server = tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let mut buf = vec![0; 8192];
            let _ = socket.read(&mut buf).await;
            server_requests.fetch_add(1, Ordering::SeqCst);
            let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
            let _ = socket.write_all(response.as_bytes()).await;
        }
    });
    let rest = crate::relay::RestClient {
        http: reqwest::Client::new(),
        base_url,
        keys: nostr::Keys::generate(),
        auth_tag_json: None,
    };
    (
        ChannelInfoResolver::new(std::collections::HashMap::new(), rest),
        requests,
        server,
    )
}

fn channel_metadata_response(id: Uuid, tags: &[[&str; 2]]) -> serde_json::Value {
    let mut event_tags = vec![json!(["d", id.to_string()])];
    event_tags.extend(tags.iter().map(|[k, v]| json!([k, v])));
    json!([{ "tags": event_tags }])
}

#[tokio::test]
async fn expired_absence_refreshes_to_project_without_restart() {
    use std::sync::atomic::Ordering;

    let id = Uuid::new_v4();
    let channel = id.to_string();
    let owner = "a".repeat(64);
    let coordinate = format!("30617:{owner}:app");
    let responses = [
        json!([{
            "kind": 30621,
            "pubkey": owner,
            "tags": [["d", "app"], ["buzz-channel", channel], ["a", coordinate]]
        }]),
        json!([{
            "kind": 30617,
            "pubkey": "a".repeat(64),
            "tags": [["d", "app"], ["buzz-channel", id.to_string()]]
        }]),
    ];
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let requests = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let server_requests = requests.clone();
    let server = tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        while let Ok((mut socket, _)) = listener.accept().await {
            let mut buf = vec![0; 8192];
            let _ = socket.read(&mut buf).await;
            let index = server_requests.fetch_add(1, Ordering::SeqCst).min(1);
            let body = responses[index].to_string();
            let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(), body
                );
            let _ = socket.write_all(response.as_bytes()).await;
        }
    });
    let resolver = ChannelInfoResolver::new(
        std::collections::HashMap::new(),
        crate::relay::RestClient {
            http: reqwest::Client::new(),
            base_url,
            keys: nostr::Keys::generate(),
            auth_tag_json: None,
        },
    );
    resolver.projects.write().unwrap().insert(
        id,
        CachedProjectInfo {
            fetched_at: std::time::Instant::now() - PROJECT_INFO_CACHE_TTL,
            value: None,
        },
    );

    let project = resolver
        .lookup_project(id)
        .await
        .expect("project lookup succeeds")
        .expect("project refreshes");
    assert_eq!(project.slug, "app");
    assert_eq!(requests.load(Ordering::SeqCst), 2);
    server.abort();
}

#[tokio::test]
async fn failed_refresh_rejects_expired_absence_but_retains_expired_project() {
    use std::sync::atomic::Ordering;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let id = Uuid::new_v4();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let requests = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let server_requests = requests.clone();
    let server = tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let mut buf = vec![0; 8192];
            let _ = socket.read(&mut buf).await;
            server_requests.fetch_add(1, Ordering::SeqCst);
            let body = "not-json";
            let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(), body
                );
            let _ = socket.write_all(response.as_bytes()).await;
        }
    });
    let resolver = ChannelInfoResolver::new(
        std::collections::HashMap::from([(
            id,
            crate::relay::ChannelInfo {
                name: "ordinary-looking".into(),
                channel_type: "stream".into(),
                description: None,
            },
        )]),
        crate::relay::RestClient {
            http: reqwest::Client::new(),
            base_url,
            keys: nostr::Keys::generate(),
            auth_tag_json: None,
        },
    );

    resolver.projects.write().unwrap().insert(
        id,
        CachedProjectInfo {
            fetched_at: std::time::Instant::now() - PROJECT_INFO_CACHE_TTL,
            value: None,
        },
    );
    assert!(
        resolver.resolve(id).await.is_err(),
        "an expired absence plus failed refresh must remain indeterminate"
    );
    assert!(
        resolver
            .projects
            .read()
            .unwrap()
            .get(&id)
            .unwrap()
            .value
            .is_none(),
        "failed refresh must not renew the expired absence"
    );

    let stale_project = PromptProjectInfo {
        name: "Last known project".into(),
        slug: "last-known".into(),
        owner: "a".repeat(64),
        coordinate: format!("30621:{}:last-known", "a".repeat(64)),
        default_repo_owner: None,
        default_repo_id: None,
    };
    resolver.projects.write().unwrap().insert(
        id,
        CachedProjectInfo {
            fetched_at: std::time::Instant::now() - PROJECT_INFO_CACHE_TTL,
            value: Some(stale_project.clone()),
        },
    );
    let resolved = resolver
        .resolve(id)
        .await
        .expect("project lookup succeeds")
        .expect("stale project is retained");
    assert_eq!(resolved.project, Some(stale_project));
    assert_eq!(
        requests.load(Ordering::SeqCst),
        6,
        "each resolve makes one metadata refresh and retries project refresh once"
    );
    server.abort();
}

#[tokio::test]
async fn indeterminate_project_context_never_reaches_acp_prompt_boundary() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let channel_id = Uuid::new_v4();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let mut buf = vec![0; 8192];
            let _ = socket.read(&mut buf).await;
            let body = "not-json";
            let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(), body
                );
            let _ = socket.write_all(response.as_bytes()).await;
        }
    });

    let capture = std::env::temp_dir().join(format!(
        "buzz-acp-indeterminate-project-wire-{}.ndjson",
        Uuid::new_v4()
    ));
    let quoted_capture = capture.to_string_lossy().replace('\'', "'\\''");
    let script = format!(
        r#"while IFS= read -r line; do
  printf '%s\n' "$line" >> '{quoted_capture}'
  printf '%s\n' '{{"jsonrpc":"2.0","id":0,"result":{{"stopReason":"end_turn"}}}}'
done"#
    );
    let acp = AcpClient::spawn("bash", &["-c".into(), script], &[], false)
        .await
        .expect("spawn wire-capture ACP");
    let agent = OwnedAgent {
        index: 0,
        acp,
        state: SessionState::default(),
        model_capabilities: None,
        desired_model: None,
        model_overridden: false,
        desired_model_request_id: None,
        desired_model_pending_ack: false,
        startup_effort: None,
        agent_name: "boundary-test-agent".into(),
        goose_system_prompt_supported: None,
        protocol_version: 1,
    };

    let event = EventBuilder::new(Kind::Custom(9), "do project work")
        .sign_with_keys(&Keys::generate())
        .unwrap();
    let event_id = event.id.to_hex();
    let batch = FlushBatch {
        channel_id,
        scope: conv(channel_id),
        events: vec![crate::queue::BatchEvent {
            edit: None,
            event,
            prompt_tag: "test".into(),
            received_at: std::time::Instant::now(),
            requester: None,
        }],
        cancelled_events: vec![],
        cancel_reason: None,
    };

    let mut ctx = make_prompt_context_no_owner();
    ctx.dedup_mode = DedupMode::Queue;
    ctx.initial_message = Some("inspect this project before the triggering turn".into());
    ctx.rest_client.base_url = base_url.clone();
    ctx.channel_info = ChannelInfoResolver::new(
        HashMap::from([(
            channel_id,
            crate::relay::ChannelInfo {
                name: "ordinary-looking".into(),
                channel_type: "stream".into(),
                description: None,
            },
        )]),
        RestClient {
            http: reqwest::Client::new(),
            base_url,
            keys: ctx.agent_keys.clone(),
            auth_tag_json: None,
        },
    );
    ctx.channel_info.projects.write().unwrap().insert(
        channel_id,
        CachedProjectInfo {
            fetched_at: std::time::Instant::now() - PROJECT_INFO_CACHE_TTL,
            value: None,
        },
    );
    let (result_tx, mut result_rx) = mpsc::unbounded_channel();
    run_prompt_task(
        agent,
        Some(batch),
        None,
        Arc::new(ctx),
        result_tx,
        None,
        "indeterminate-project-turn".into(),
        Default::default(),
    )
    .await;

    let mut result = result_rx.recv().await.expect("prompt result");
    assert!(matches!(
        result.outcome,
        PromptOutcome::ProjectContextIndeterminate(_)
    ));
    let retry = result
        .batch
        .take()
        .expect("indeterminate turn must be requeued");
    assert_eq!(retry.events[0].event.id.to_hex(), event_id);
    result.agent.acp.shutdown().await;
    server.abort();
    assert!(
        !capture.exists(),
        "indeterminate project context must not send any ACP prompt, especially Scope: channel"
    );
}

#[tokio::test]
async fn resolve_finds_authoritative_project_beyond_first_bridge_page() {
    use std::sync::atomic::Ordering;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let id = Uuid::new_v4();
    let channel = id.to_string();
    let owner = "a".repeat(64);
    let coordinate = format!("30617:{owner}:app");
    let first_page: Vec<_> = (0..500)
        .map(|index| {
            json!({
                "id": format!("{index:064x}"),
                "created_at": 1_000 - index,
                "kind": 30621,
                "pubkey": "b".repeat(64),
                "tags": [["d", format!("decoy-{index}")], ["buzz-channel", channel]]
            })
        })
        .collect();
    let responses = [
        channel_metadata_response(id, &[["name", "project-home"], ["t", "stream"]]),
        serde_json::Value::Array(first_page),
        json!([{
            "id": "f".repeat(64), "created_at": 1, "kind": 30621, "pubkey": owner,
            "tags": [["d", "app"], ["buzz-channel", channel], ["a", coordinate]]
        }]),
        json!([{
            "id": "e".repeat(64), "created_at": 1, "kind": 30617, "pubkey": "a".repeat(64),
            "tags": [["d", "app"], ["buzz-channel", id.to_string()]]
        }]),
    ];
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let requests = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let server_requests = requests.clone();
    let server = tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let mut buf = vec![0; 65_536];
            let read = socket.read(&mut buf).await.unwrap_or(0);
            let request = String::from_utf8_lossy(&buf[..read]);
            let index = server_requests.fetch_add(1, Ordering::SeqCst);
            if index > 0 {
                assert!(request.contains("#buzz-channel"));
            }
            let body = responses[index].to_string();
            let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(), body
                );
            socket.write_all(response.as_bytes()).await.unwrap();
        }
    });
    let resolver = ChannelInfoResolver::new(
        std::collections::HashMap::from([(
            id,
            crate::relay::ChannelInfo {
                name: "project-home".into(),
                channel_type: "stream".into(),
                description: None,
            },
        )]),
        crate::relay::RestClient {
            http: reqwest::Client::new(),
            base_url,
            keys: nostr::Keys::generate(),
            auth_tag_json: None,
        },
    );

    let info = resolver
        .resolve(id)
        .await
        .expect("project lookup succeeds")
        .expect("context resolves");
    assert_eq!(info.project.expect("project context").slug, "app");
    assert_eq!(requests.load(Ordering::SeqCst), 4);
    server.abort();
}

/// A normal channel yields a non-DM (canvas allowed) and its name for the
/// title suffix. Prompt-visible channel metadata refreshes for each resolve;
/// project context remains cached independently.
#[tokio::test]
async fn test_new_session_channel_context_qualifies_a_normal_channel() {
    use std::sync::atomic::Ordering;

    let id = Uuid::new_v4();
    let response = channel_metadata_response(id, &[["name", "buzz-dev"], ["t", "stream"]]);
    let (resolver, requests, server) = counting_resolver(response).await;

    let info = resolver.resolve(id).await.expect("project lookup succeeds");
    let (is_dm, title_channel, channel_type) =
        resolve_new_session_channel_context(info.as_ref()).await;
    assert!(!is_dm, "a stream channel is not a DM");
    assert_eq!(title_channel.as_deref(), Some("buzz-dev"));
    assert_eq!(channel_type.as_deref(), Some("stream"));
    assert_eq!(requests.load(Ordering::SeqCst), 3);

    let again_info = resolver
        .resolve(id)
        .await
        .expect("refreshed lookup succeeds");
    let (_, again, _) = resolve_new_session_channel_context(again_info.as_ref()).await;
    assert_eq!(again.as_deref(), Some("buzz-dev"));
    assert_eq!(
        requests.load(Ordering::SeqCst),
        4,
        "channel metadata refreshes while project event classes remain cached"
    );
    server.abort();
}

/// Prompt turns refresh kind-39000 metadata so an edit made while the
/// harness is running reaches the next agent prompt without a restart.
#[tokio::test]
async fn test_channel_resolver_refreshes_edited_description() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let id = Uuid::new_v4();
    let responses = [
        channel_metadata_response(
            id,
            &[
                ["name", "team-chat"],
                ["t", "stream"],
                ["about", "First version"],
            ],
        ),
        json!([]),
        json!([]),
        channel_metadata_response(
            id,
            &[
                ["name", "team-chat"],
                ["t", "stream"],
                ["about", "First paragraph.\n\nUpdated second paragraph."],
            ],
        ),
    ];
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let requests = std::sync::Arc::new(AtomicUsize::new(0));
    let server_requests = requests.clone();
    let server = tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let mut buf = vec![0; 8192];
            let _ = socket.read(&mut buf).await;
            let index = server_requests.fetch_add(1, Ordering::SeqCst).min(3);
            let body = responses[index].to_string();
            let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(), body
                );
            let _ = socket.write_all(response.as_bytes()).await;
        }
    });
    let resolver = ChannelInfoResolver::new(
        std::collections::HashMap::new(),
        crate::relay::RestClient {
            http: reqwest::Client::new(),
            base_url,
            keys: nostr::Keys::generate(),
            auth_tag_json: None,
        },
    );

    let first = resolver
        .resolve(id)
        .await
        .expect("initial project lookup succeeds")
        .expect("initial metadata resolves");
    assert_eq!(first.description.as_deref(), Some("First version"));

    let updated = resolver
        .resolve(id)
        .await
        .expect("updated project lookup succeeds")
        .expect("updated metadata resolves");
    assert_eq!(
        updated.description.as_deref(),
        Some("First paragraph.\n\nUpdated second paragraph.")
    );
    assert_eq!(requests.load(Ordering::SeqCst), 4);
    server.abort();
}

/// A channel's `about` tag is parsed through the lazy-fetch path and
/// delivered as the resolved description.
#[tokio::test]
async fn test_channel_resolver_delivers_description() {
    let id = Uuid::new_v4();
    let response = channel_metadata_response(
        id,
        &[
            ["name", "team-chat"],
            ["t", "stream"],
            ["about", "Engineering discussions"],
        ],
    );
    let (resolver, _requests, server) = counting_resolver(response).await;

    let info = resolver
        .resolve(id)
        .await
        .expect("project lookup succeeds")
        .expect("should resolve");
    assert_eq!(info.description.as_deref(), Some("Engineering discussions"));
    server.abort();
}

/// A metadata event with no `about` tag yields no description.
#[tokio::test]
async fn test_channel_resolver_absent_description_when_no_about_tag() {
    let id = Uuid::new_v4();
    let response = channel_metadata_response(id, &[["name", "buzz-dev"], ["t", "stream"]]);
    let (resolver, _requests, server) = counting_resolver(response).await;

    let info = resolver
        .resolve(id)
        .await
        .expect("project lookup succeeds")
        .expect("should resolve");
    assert_eq!(info.description, None);
    server.abort();
}

/// A DM carries no useful name, so it gets the bare agent title (and no
/// canvas section).
#[tokio::test]
async fn test_new_session_channel_context_leaves_a_dm_unqualified() {
    let id = Uuid::new_v4();
    let response = channel_metadata_response(id, &[["name", "DM"], ["t", "dm"]]);
    let (resolver, _requests, server) = counting_resolver(response).await;

    let info = resolver.resolve(id).await.expect("project lookup succeeds");
    let (is_dm, title_channel, channel_type) =
        resolve_new_session_channel_context(info.as_ref()).await;
    assert!(is_dm);
    assert_eq!(channel_type.as_deref(), Some("dm"));
    assert_eq!(
        title_channel, None,
        "a DM name must never reach the session title"
    );
    server.abort();
}

/// The `"unknown"` placeholder `fetch_channel_info` substitutes for a
/// metadata event with no `name` tag is not a channel name: qualifying with
/// it would title every unnamed channel `Agent · #unknown`.
#[tokio::test]
async fn test_new_session_channel_context_treats_the_unknown_name_as_absent() {
    let id = Uuid::new_v4();
    let response = channel_metadata_response(id, &[["t", "stream"]]);
    let (resolver, _requests, server) = counting_resolver(response).await;

    let info = resolver.resolve(id).await.expect("project lookup succeeds");
    let (is_dm, title_channel, _) = resolve_new_session_channel_context(info.as_ref()).await;
    assert!(!is_dm, "a nameless stream channel is still not a DM");
    assert_eq!(
        title_channel, None,
        "the `unknown` placeholder must yield a bare title"
    );
    server.abort();
}

/// An unresolvable channel yields the bare title, fails closed as a DM, and
/// costs exactly ONE `fetch_channel_info` sequence — two attempts, because
/// `fetch_with_retry` retries once. `resolve()` caches only `Some`, so a
/// second resolve for the title would double this in front of `session/new`,
/// exactly when the relay is already degraded.
#[tokio::test]
async fn test_new_session_channel_context_attempts_an_unresolved_channel_once() {
    use std::sync::atomic::Ordering;

    let (resolver, requests, server) = counting_resolver(json!([])).await;

    let info = resolver
        .resolve(Uuid::new_v4())
        .await
        .expect("missing metadata is not a project lookup error");
    let (is_dm, title_channel, channel_type) =
        resolve_new_session_channel_context(info.as_ref()).await;
    assert!(is_dm, "an undeterminable channel type must fail closed");
    assert_eq!(title_channel, None, "unresolved channels get a bare title");
    assert_eq!(channel_type, None);
    assert_eq!(
        requests.load(Ordering::SeqCst),
        2,
        "one fetch_channel_info sequence (initial attempt + single retry)"
    );
    server.abort();
}
