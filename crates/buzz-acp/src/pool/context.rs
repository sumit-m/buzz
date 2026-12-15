//! Conversation context for a prompt: the channel, thread or DM history,
//! the channel's info, huddle instructions and canvas, fetched from the relay
//! (with one retry) and parsed into what the prompt shows.

use super::*;

/// Retry wrapper for context fetches: one retry with `CONTEXT_FETCH_RETRY_DELAY`
/// on any `None` result. The closure is called twice at most.
///
/// Using a closure (not a `Future`) so the retry can construct a fresh `Future`
/// each attempt without requiring `Clone` or re-boxing.
pub(super) async fn fetch_with_retry<F, Fut, T>(f: F) -> Option<T>
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = Option<T>>,
{
    if let Some(result) = f().await {
        return Some(result);
    }
    tokio::time::sleep(CONTEXT_FETCH_RETRY_DELAY).await;
    f().await
}

/// Lazy-fetch channel metadata for a channel not in the startup discovery cache.
///
/// Handles channels added dynamically via membership notifications after startup.
/// Uses `CONTEXT_FETCH_TIMEOUT` with one retry on failure. Returns `None` on
/// persistent failure (graceful degradation — prompt will lack channel name and
/// DM detection).
pub(crate) async fn fetch_channel_info(
    channel_id: Uuid,
    rest: &RestClient,
) -> Option<PromptChannelInfo> {
    fetch_with_retry(|| fetch_channel_info_once(channel_id, rest)).await
}

/// Fetch the current kind-39000 metadata with one bounded request.
///
/// Used by prompt-turn refreshes when cached metadata is already available as
/// a graceful fallback. First-time resolution uses [`fetch_channel_info`] so
/// unknown channels still receive the established retry behavior.
pub(super) async fn fetch_channel_info_once(
    channel_id: Uuid,
    rest: &RestClient,
) -> Option<PromptChannelInfo> {
    use nostr::{Alphabet, SingleLetterTag};

    let d_tag = SingleLetterTag::lowercase(Alphabet::D);
    let filter = nostr::Filter::new()
        .kind(nostr::Kind::Custom(
            buzz_core::kind::KIND_NIP29_GROUP_METADATA as u16,
        ))
        .custom_tags(d_tag, [channel_id.to_string()]);

    match timeout(
        CONTEXT_FETCH_TIMEOUT,
        rest.query(std::slice::from_ref(&filter)),
    )
    .await
    {
        Ok(Ok(json)) => {
            let events = json.as_array()?;
            let ev = events.first()?;
            let tags = ev.get("tags")?.as_array()?;
            let mut name = None;
            let mut description = None;
            for tag in tags {
                if let Some(arr) = tag.as_array() {
                    match arr.first().and_then(|v| v.as_str()) {
                        Some("name") => name = arr.get(1).and_then(|v| v.as_str()),
                        Some("about") => description = arr.get(1).and_then(|v| v.as_str()),
                        _ => {}
                    }
                }
            }
            let channel_type = crate::relay::channel_type_from_tags(tags);
            let description = description
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            Some(PromptChannelInfo {
                name: name.unwrap_or(UNKNOWN_CHANNEL_NAME).to_string(),
                channel_type,
                description,
                project: None,
            })
        }
        Ok(Err(e)) => {
            tracing::debug!(channel_id = %channel_id, "channel info fetch failed: {e}");
            None
        }
        Err(_) => {
            tracing::debug!(channel_id = %channel_id, "channel info fetch timed out");
            None
        }
    }
}

/// Resolve the listed NIP-MP project whose home channel is `channel_id`.
pub(crate) async fn fetch_project_home_for_channel(
    channel_id: Uuid,
    rest: &RestClient,
) -> Result<Option<PromptProjectInfo>, ProjectLookupError> {
    let channel = channel_id.to_string();
    let filters = [
        serde_json::json!({
            "kinds": [buzz_core::kind::KIND_PROJECT],
            "#buzz-channel": [channel],
        }),
        serde_json::json!({
            "kinds": [buzz_core::kind::KIND_GIT_REPO_ANNOUNCEMENT],
            "#buzz-channel": [channel],
        }),
    ];

    let mut events = Vec::new();
    for filter in filters {
        let mut page_events = fetch_with_retry(|| async {
            match timeout(CONTEXT_FETCH_TIMEOUT, rest.query_raw_all(filter.clone())).await {
                Ok(Ok(events)) => Some(events),
                Ok(Err(e)) => {
                    tracing::debug!(
                        channel_id = %channel_id,
                        "project home fetch failed: {e} — will retry"
                    );
                    None
                }
                Err(_) => {
                    tracing::debug!(
                        channel_id = %channel_id,
                        "project home fetch timed out — will retry"
                    );
                    None
                }
            }
        })
        .await
        .ok_or_else(|| ProjectLookupError("relay query failed or timed out after retry".into()))?;
        events.append(&mut page_events);
    }
    let (projects, repos): (Vec<_>, Vec<_>) = events.into_iter().partition(|event| {
        event.get("kind").and_then(serde_json::Value::as_u64)
            == Some(buzz_core::kind::KIND_PROJECT as u64)
    });
    Ok(pick_authoritative_project_home(
        &projects,
        &repos,
        &channel_id.to_string(),
    ))
}

/// Fetch owner-signed huddle instructions for a new channel session.
///
/// The event is promoted into the system role, so accepting any channel member's
/// event would be a privilege escalation. Only the configured agent owner's
/// valid signature is accepted; absence or failure simply yields no section.
pub(super) async fn fetch_huddle_instructions(
    channel_id: Uuid,
    owner: &nostr::PublicKey,
    rest: &RestClient,
) -> Option<String> {
    use nostr::{Alphabet, SingleLetterTag};

    let h_tag = SingleLetterTag::lowercase(Alphabet::H);
    let filter = nostr::Filter::new()
        .kind(nostr::Kind::Custom(
            buzz_core::kind::KIND_HUDDLE_GUIDELINES as u16,
        ))
        .author(*owner)
        .custom_tags(h_tag, [channel_id.to_string()])
        .limit(1);
    let json = match timeout(
        CONTEXT_FETCH_TIMEOUT,
        rest.query(std::slice::from_ref(&filter)),
    )
    .await
    {
        Ok(Ok(json)) => json,
        Ok(Err(error)) => {
            tracing::warn!(channel = %channel_id, "huddle instructions query failed: {error}");
            return None;
        }
        Err(_) => {
            tracing::warn!(channel = %channel_id, "huddle instructions query timed out");
            return None;
        }
    };
    huddle_instructions_from_query_response(json.as_array()?, channel_id, owner)
}

pub(super) fn huddle_instructions_from_query_response(
    events: &[serde_json::Value],
    channel_id: Uuid,
    owner: &nostr::PublicKey,
) -> Option<String> {
    let raw = events.first()?;
    let event = serde_json::from_value::<nostr::Event>(raw.clone()).ok()?;
    event.verify().ok()?;
    let channel_id = channel_id.to_string();
    if event.pubkey != *owner
        || event.kind.as_u16() as u32 != buzz_core::kind::KIND_HUDDLE_GUIDELINES
        || !event
            .tags
            .iter()
            .any(|tag| tag.kind().to_string() == "h" && tag.content() == Some(channel_id.as_str()))
    {
        return None;
    }
    let content = event.content.trim();
    (!content.is_empty()).then(|| content.to_owned())
}

/// Fetch the latest canvas event for `channel_id` and return a rendered
/// `<channel-canvas>` metadata section, or `None` if absent/blank/error.
///
/// Failure modes (all fail open — no crash, no block):
/// * relay returns no event → `None`
/// * latest event's content is blank → `None` (cleared canvas; older revisions
///   are NOT resurrected)
/// * malformed JSON array, missing fields, bad event ID, bad timestamp →
///   logged at `warn`; returns `None`
/// * REST error or timeout → returns `None`
///
/// Called at most once per new channel session; the result is cached in
/// `SessionState::canvas_sections` and cleared on session invalidation.
pub(super) async fn fetch_canvas_section(
    channel_id: Uuid,
    rest: &RestClient,
    mode: CanvasRender,
) -> Result<Option<String>, crate::facts_fetch::Unreachable> {
    use nostr::{Alphabet, SingleLetterTag};

    let h_tag = SingleLetterTag::lowercase(Alphabet::H);
    let filter = nostr::Filter::new()
        .kind(nostr::Kind::Custom(buzz_core::kind::KIND_CANVAS as u16))
        .custom_tags(h_tag, [channel_id.to_string()])
        .limit(1);

    const CANVAS_FETCH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);
    let json = match tokio::time::timeout(
        CANVAS_FETCH_TIMEOUT,
        rest.query(std::slice::from_ref(&filter)),
    )
    .await
    {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => {
            tracing::warn!(
                target: "canvas::fetch",
                channel = %channel_id,
                "canvas query failed: {e} — emitting no section"
            );
            return Err(crate::facts_fetch::Unreachable);
        }
        Err(_) => {
            tracing::warn!(
                target: "canvas::fetch",
                channel = %channel_id,
                timeout_ms = CANVAS_FETCH_TIMEOUT.as_millis() as u64,
                "canvas fetch timed out — emitting no section"
            );
            return Err(crate::facts_fetch::Unreachable);
        }
    };

    let events = match json.as_array() {
        Some(arr) => arr,
        None => {
            tracing::warn!(
                target: "canvas::fetch",
                channel = %channel_id,
                "canvas query response is not a JSON array — emitting no section"
            );
            return Ok(None);
        }
    };

    Ok(canvas_section_from_query_response(
        events,
        &channel_id.to_string(),
        mode,
    ))
}

/// Parse a canvas query response array and render a `<channel-canvas>` section.
///
/// Extracted as a pure function so tests can exercise the parsing/validation
/// logic without async machinery or relay connectivity.
///
/// Returns `None` on: empty array, blank content, malformed/partial event JSON
/// (requires a complete, structurally valid Nostr event), or an out-of-range
/// `created_at` timestamp. Never falls back to epoch or raw integers.
pub(crate) fn canvas_section_from_query_response(
    events: &[serde_json::Value],
    channel_uuid: &str,
    mode: CanvasRender,
) -> Option<String> {
    // No canvas event at all is a confirmed empty canvas, not a failure — the
    // query succeeded and the channel simply has none. A refresh has nothing to
    // announce (the agent was never given a revision to supersede).
    let Some(raw) = events.first() else {
        return match mode {
            CanvasRender::Birth => Some(render_canvas_empty_section(channel_uuid)),
            CanvasRender::Refresh => None,
        };
    };

    // Deserialise as a complete Nostr Event. Partial objects (missing pubkey,
    // sig, kind, or tags) are rejected here rather than trusted implicitly.
    let event = match serde_json::from_value::<nostr::Event>(raw.clone()) {
        Ok(ev) => ev,
        Err(err) => {
            tracing::warn!(
                target: "canvas::fetch",
                channel = %channel_uuid,
                %err,
                "canvas query returned a malformed event — emitting no section",
            );
            return None;
        }
    };

    // Verify the event's id and signature agree with its content.
    // A structurally complete but tampered event must not supply trusted metadata.
    if let Err(err) = event.verify() {
        tracing::warn!(
            target: "canvas::fetch",
            channel = %channel_uuid,
            %err,
            "canvas event failed signature verification — emitting no section",
        );
        return None;
    }

    // Validate kind: must be KIND_CANVAS (40100).
    if event.kind != nostr::Kind::Custom(buzz_core::kind::KIND_CANVAS as u16) {
        tracing::warn!(
            target: "canvas::fetch",
            channel = %channel_uuid,
            kind = %event.kind.as_u16(),
            "canvas event has unexpected kind — emitting no section",
        );
        return None;
    }

    // Validate h-tag: must carry the channel UUID we queried.
    // The REST boundary filters by #h, but we verify here to prevent a
    // misbehaving relay from injecting a different channel's canvas.
    let h_tag_matches = event.tags.iter().any(|tag| {
        let v = tag.as_slice();
        v.len() >= 2 && v[0] == "h" && v[1] == channel_uuid
    });
    if !h_tag_matches {
        tracing::warn!(
            target: "canvas::fetch",
            channel = %channel_uuid,
            "canvas event is missing expected h-tag — emitting no section",
        );
        return None;
    }

    // Blank content means the canvas was cleared; do not fall back to older
    // events. At birth that is silence — a channel with no canvas and a channel
    // whose canvas was emptied look the same, and neither has anything to read.
    // Mid-session it is news: the agent may be holding content that was
    // deliberately removed.
    if event.content.trim().is_empty() {
        tracing::debug!(
            target: "canvas::fetch",
            channel = %channel_uuid,
            ?mode,
            "latest canvas event has blank content"
        );
        return match mode {
            CanvasRender::Birth => Some(render_canvas_empty_section(channel_uuid)),
            CanvasRender::Refresh => Some(render_canvas_cleared_section()),
        };
    }

    let id = event.id.to_hex();

    // Convert the Nostr timestamp to a UTC RFC3339 string with Z suffix.
    // Use checked conversion: a u64 that exceeds i64::MAX (e.g. Timestamp::max())
    // wraps silently with `as i64`, producing a negative value that chrono would
    // accept as a date in 1969. Reject out-of-range values explicitly instead.
    let ts_secs = match i64::try_from(event.created_at.as_secs()) {
        Ok(s) => s,
        Err(_) => {
            tracing::warn!(
                target: "canvas::fetch",
                channel = %channel_uuid,
                "canvas event created_at overflows i64 — emitting no section",
            );
            return None;
        }
    };
    let timestamp = match chrono::DateTime::from_timestamp(ts_secs, 0) {
        Some(dt) => dt.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        None => {
            tracing::warn!(
                target: "canvas::fetch",
                channel = %channel_uuid,
                ts_secs,
                "canvas event has out-of-range created_at — emitting no section",
            );
            return None;
        }
    };

    tracing::info!(
        target: "canvas::fetch",
        channel = %channel_uuid,
        event_id = %id,
        "injected channel canvas metadata section into system prompt"
    );
    Some(render_canvas_section(&id, &timestamp, channel_uuid, mode))
}

/// Which delivery a rendered canvas section is bound for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum CanvasRender {
    /// Session birth. Rides in the system prompt for the session's life.
    Birth,
    /// A mid-session notice that the canvas moved. The canvas content is never
    /// inlined — it is an unbounded document — so this is the only way an agent
    /// learns to re-read one it may already have fetched.
    Refresh,
}

/// Render the `<channel-canvas>` metadata section string.
///
/// Pure function — kept separate so unit tests can exercise rendering
/// without async machinery or relay connectivity.
///
/// The refresh form deliberately does not ask the agent to compare revisions:
/// the harness emits it only because the canvas changed, so a comparison is
/// redundant, and asking a model to diff two 64-char hex strings and branch on
/// the result buys nothing. The revision rides along as a *label*, so an agent
/// that already fetched this one can skip a second call.
pub(crate) fn render_canvas_section(
    event_id: &str,
    timestamp: &str,
    channel_uuid: &str,
    mode: CanvasRender,
) -> String {
    match mode {
        CanvasRender::Birth => crate::prompt_framing::semantic_section(
            "channel-canvas",
            &format!(
                "Canvas revision (event ID): {event_id}\n\
                 Last modified: {timestamp}\n\
                 Fetch current content with: buzz canvas get --channel {channel_uuid}"
            ),
        ),
        CanvasRender::Refresh => crate::prompt_framing::semantic_section_with_attributes(
            "channel-canvas",
            &[("state", "updated")],
            &format!(
                "The canvas changed since your session started. Revision {event_id} · \
                 modified {timestamp}\n\
                 Re-read it before relying on it: buzz canvas get --channel {channel_uuid}"
            ),
        ),
    }
}

/// Rendered when a channel has no canvas, or its canvas is blank.
///
/// Without this a channel with an empty canvas produced no section at all, so
/// an agent never learned the facility existed — precisely when it most needed
/// telling, since there was nothing else to reveal it. Mirrors
/// [`crate::facts_fetch`]'s onboarding nudge, which exists for the same reason
/// on an empty facts list.
///
/// Shown only on a **confirmed** empty canvas. A failed or timed-out fetch
/// emits nothing, so a relay outage never reads as "this channel has no
/// canvas" and invites an agent to write over one it simply could not read.
pub(crate) fn render_canvas_empty_section(channel_uuid: &str) -> String {
    format!(
        "[Channel Canvas]\n\
         No canvas set for this channel yet.\n\
         \n\
         The canvas is a single shared document the channel keeps — what this \
         channel is for, how it works, whatever standing context outlives a \
         conversation. Every agent in the channel reads the same one.\n\
         \n\
         - Read it with `buzz canvas get --channel {channel_uuid}` when a turn \
         depends on it. It is fetched on demand, never carried in this prompt.\n\
         - It is empty right now, so there is nothing to read until someone \
         writes one."
    )
}

/// Render the notice for a canvas that was cleared mid-session.
///
/// A cleared canvas emits no section at birth, so without this a deliberate
/// clear is indistinguishable from silence — and an agent that already fetched
/// the old content would keep answering from text its channel removed.
pub(crate) fn render_canvas_cleared_section() -> String {
    crate::prompt_framing::semantic_section_with_attributes(
        "channel-canvas",
        &[("state", "cleared")],
        "The canvas was cleared and now has no content.",
    )
}

pub(super) fn conversation_context_event_ids(
    context: Option<&ConversationContext>,
) -> HashSet<String> {
    match context {
        Some(ConversationContext::Thread { messages, .. })
        | Some(ConversationContext::Dm { messages, .. })
        | Some(ConversationContext::Channel { messages, .. }) => messages
            .iter()
            .filter(|message| !message.event_id.is_empty())
            .map(|message| message.event_id.clone())
            .collect(),
        None => HashSet::new(),
    }
}

/// Remove events already delivered to this live ACP session. Triggering events
/// are also excluded because they are rendered separately in `[Event]`.
/// IDs are compared in Buzz's canonical 64-character lowercase hex form: relay
/// context JSON supplies the same form emitted by `EventId::to_hex()`. A
/// non-canonical or missing ID deliberately fails open and may be re-sent.
pub(super) fn conversation_context_delta(
    context: Option<ConversationContext>,
    delivered: &HashSet<String>,
    triggering: &HashSet<String>,
) -> Option<ConversationContext> {
    let filter = |messages: Vec<ContextMessage>| {
        let omitted_from_prior_session = messages
            .iter()
            .any(|message| !message.event_id.is_empty() && delivered.contains(&message.event_id));
        let messages = messages
            .into_iter()
            .filter(|message| {
                message.event_id.is_empty()
                    || (!delivered.contains(&message.event_id)
                        && !triggering.contains(&message.event_id))
            })
            .collect::<Vec<_>>();
        (messages, omitted_from_prior_session)
    };

    match context? {
        ConversationContext::Thread {
            messages,
            total,
            root_present,
            truncated,
        } => {
            let (messages, omitted_from_prior_session) = filter(messages);
            (!messages.is_empty()).then_some(ConversationContext::Thread {
                messages,
                total,
                root_present,
                truncated: truncated || omitted_from_prior_session,
            })
        }
        ConversationContext::Dm {
            messages,
            total,
            truncated,
        } => {
            let (messages, omitted_from_prior_session) = filter(messages);
            (!messages.is_empty()).then_some(ConversationContext::Dm {
                messages,
                total,
                truncated: truncated || omitted_from_prior_session,
            })
        }
        ConversationContext::Channel {
            messages,
            total,
            truncated,
        } => {
            let (messages, omitted_from_prior_session) = filter(messages);
            (!messages.is_empty()).then_some(ConversationContext::Channel {
                messages,
                total,
                truncated: truncated || omitted_from_prior_session,
            })
        }
    }
}

/// Fetch conversation context (thread, DM, or channel) for a batch before
/// prompting.
///
/// Returns `None` if:
/// - The REST fetch fails or times out (graceful degradation)
/// - The relevant limit is 0
/// - The channel has no messages at all
///
/// Context is scoped by the batch's resolved [`SessionScope`], never inferred
/// from whichever event happens to be last:
///
/// - **Thread scope** → fetch only that canonical thread's history (all
///   messages under the root, including intervening non-mention human
///   messages). A brand-new thread (root == the triggering event, first turn)
///   has no prior history, so this returns `None`, which is correct: the
///   trigger itself is delivered as the `[Event]` block.
/// - **Conversation scope** (DMs always; channels under the `channel` policy)
///   → preserve legacy behavior: a threaded reply fetches its reply chain;
///   a DM non-reply fetches recent conversation history.
///
/// The delivery-delta filter (`conversation_context_delta`) then removes any
/// events this scope's live session already received, so subsequent turns
/// deliver only intervening same-thread messages plus the trigger.
pub(super) async fn fetch_conversation_context_for_target(
    channel_id: Uuid,
    target: &ContextTarget,
    ctx: &PromptContext,
    overfetch_session_delta: bool,
    delivered_ids: &HashSet<String>,
) -> Option<ConversationContext> {
    let limit = ctx.context_message_limit;
    match target {
        ContextTarget::Thread(_) | ContextTarget::Dm if limit == 0 => None,
        ContextTarget::Thread(root_id) => {
            fetch_thread_context(
                channel_id,
                root_id,
                limit,
                ctx.agent_keys.public_key(),
                &ctx.rest_client,
                overfetch_session_delta,
                delivered_ids,
            )
            .await
        }
        ContextTarget::Dm => fetch_dm_context(channel_id, limit, &ctx.rest_client).await,
        ContextTarget::Channel => {
            let channel_limit = ctx.channel_context_message_limit;
            if channel_limit == 0 {
                return None;
            }
            // The exact total only for the session's first window: later
            // windows carry what is new since, so a `/count` per turn buys a
            // number the agent already has.
            fetch_channel_context(
                channel_id,
                channel_limit,
                ctx.agent_keys.public_key(),
                &ctx.rest_client,
                delivered_ids.is_empty(),
            )
            .await
        }
        ContextTarget::None => None,
    }
}

/// Which history to fetch for a batch's context section.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum ContextTarget {
    /// Fetch the canonical thread rooted at this event id.
    Thread(String),
    /// Fetch recent DM conversation history.
    Dm,
    /// Fetch recent channel history for a plain mention.
    ///
    /// LOCAL DIVERGENCE: upstream returns `None` here, so the most common way
    /// an agent is addressed was the one that arrived with no surrounding
    /// conversation at all. Its own limit, because a channel window is built
    /// from nothing while a thread is already scoped.
    Channel,
    /// No supplementary context (new thread's first turn).
    None,
}

/// Decide which history to gather, driven by the batch's resolved
/// [`SessionScope`] — never by inferring scope from the last event.
///
/// - Thread scope: the canonical root is authoritative.
/// - Conversation scope (DMs always; channels under `channel` policy): a
///   threaded reply fetches its reply chain; a DM non-reply fetches recent
///   conversation history; a plain top-level channel message has none.
pub(super) fn resolve_context_target(batch: &FlushBatch, is_dm: bool) -> ContextTarget {
    if let Some(root_id) = batch.scope.root_event_id() {
        return ContextTarget::Thread(root_id.to_ascii_lowercase());
    }
    let Some(last_event) = batch.events.last() else {
        return ContextTarget::None;
    };
    // Routing tags, not raw tags: an edit's history is its original's thread.
    if let Some(root_id) = last_event.routing_thread_tags().root_event_id {
        return ContextTarget::Thread(root_id.to_ascii_lowercase());
    }
    if is_dm {
        return ContextTarget::Dm;
    }
    ContextTarget::Channel
}

/// Return the one canonical thread whose history this prompt successfully
/// fetched. This is deliberately narrower than the set of events rendered in
/// a merged channel-policy batch: only fetched context proves that a provider
/// session can use bounded overfetch for exact event-ID delta filtering later.
pub(super) fn fetched_thread_root_to_hydrate(
    target: &ContextTarget,
    context: Option<&ConversationContext>,
    is_dm: bool,
) -> Option<String> {
    if is_dm || !matches!(context, Some(ConversationContext::Thread { .. })) {
        return None;
    }
    match target {
        ContextTarget::Thread(root) => Some(root.clone()),
        ContextTarget::Dm | ContextTarget::Channel | ContextTarget::None => None,
    }
}

/// Normalize AND validate a pubkey for the batch profile API request.
/// Returns `None` for malformed input — only valid 64-char hex passes.
/// See also: `normalize_lookup_key` in queue.rs (normalize-only, no validation).
pub(super) fn normalize_prompt_pubkey(pubkey: &str) -> Option<String> {
    let normalized = pubkey.trim().to_ascii_lowercase();
    if normalized.len() == 64 && normalized.chars().all(|c| c.is_ascii_hexdigit()) {
        Some(normalized)
    } else {
        None
    }
}

pub(super) fn collect_prompt_pubkeys(
    batch: &FlushBatch,
    conversation_context: Option<&ConversationContext>,
) -> Vec<String> {
    let mut pubkeys = HashSet::new();

    for event in &batch.events {
        pubkeys.insert(event.event.pubkey.to_hex().to_ascii_lowercase());

        for mentioned in crate::queue::parse_thread_tags(&event.event).mentioned_pubkeys {
            if let Some(normalized) = normalize_prompt_pubkey(&mentioned) {
                pubkeys.insert(normalized);
            }
        }
    }

    let context_messages = match conversation_context {
        Some(ConversationContext::Thread { messages, .. })
        | Some(ConversationContext::Dm { messages, .. })
        | Some(ConversationContext::Channel { messages, .. }) => Some(messages),
        None => None,
    };

    if let Some(messages) = context_messages {
        for message in messages {
            if let Some(normalized) = normalize_prompt_pubkey(&message.pubkey) {
                pubkeys.insert(normalized);
            }
        }
    }

    let mut pubkeys: Vec<String> = pubkeys.into_iter().collect();
    pubkeys.sort();
    pubkeys
}

/// Detect whether a kind:0 profile event belongs to an owned agent.
///
/// Agents carry a NIP-OA `["auth", owner_pk, conditions, sig]` tag in their
/// profile; humans do not. This checks for the tag's presence/shape only — a
/// cheap routing heuristic for reply anchoring, not a verified security gate
/// (the signing path in `lib.rs::check_sibling_via_profile` does full
/// verification where it matters).
pub(super) fn profile_event_is_agent(ev: &serde_json::Value) -> bool {
    ev.get("tags")
        .and_then(|t| t.as_array())
        .is_some_and(|tags| {
            tags.iter().any(|tag| {
                tag.as_array()
                    .is_some_and(|parts| parts.len() == 4 && parts[0].as_str() == Some("auth"))
            })
        })
}

/// Parse kind:0 profile events into a `PromptProfileLookup`.
///
/// Each kind:0 event has `pubkey` and JSON `content` with optional fields:
/// `display_name` (or `name`), `nip05`.
pub(super) fn parse_kind0_profile_lookup(json: serde_json::Value) -> Option<PromptProfileLookup> {
    let events = json.as_array()?;
    let mut lookup = PromptProfileLookup::new();

    for ev in events {
        let pubkey = ev.get("pubkey").and_then(|v| v.as_str());
        let content_str = ev.get("content").and_then(|v| v.as_str());
        if let (Some(pk), Some(content)) = (pubkey, content_str) {
            if let Ok(profile) = serde_json::from_str::<serde_json::Value>(content) {
                let display_name = profile
                    .get("display_name")
                    .or_else(|| profile.get("name"))
                    .and_then(|v| v.as_str())
                    .map(str::to_string);
                let nip05_handle = profile
                    .get("nip05")
                    .and_then(|v| v.as_str())
                    .map(str::to_string);
                let is_agent = profile_event_is_agent(ev);
                lookup.insert(
                    pk.to_ascii_lowercase(),
                    PromptProfile {
                        display_name,
                        nip05_handle,
                        is_agent,
                    },
                );
            }
        }
    }

    if lookup.is_empty() {
        None
    } else {
        Some(lookup)
    }
}

pub(super) async fn fetch_prompt_profile_lookup(
    batch: &FlushBatch,
    conversation_context: Option<&ConversationContext>,
    rest: &RestClient,
) -> Option<PromptProfileLookup> {
    let pubkeys = collect_prompt_pubkeys(batch, conversation_context);
    if pubkeys.is_empty() {
        return None;
    }

    // Query kind:0 (NIP-01 profile metadata) for all pubkeys.
    let authors: Vec<nostr::PublicKey> = pubkeys
        .iter()
        .filter_map(|s| nostr::PublicKey::from_hex(s).ok())
        .collect();
    if authors.is_empty() {
        return None;
    }
    let filter = nostr::Filter::new()
        .kind(nostr::Kind::Metadata)
        .authors(authors);

    fetch_with_retry(|| async {
        match timeout(
            CONTEXT_FETCH_TIMEOUT,
            rest.query(std::slice::from_ref(&filter)),
        )
        .await
        {
            Ok(Ok(json)) => parse_kind0_profile_lookup(json),
            Ok(Err(e)) => {
                tracing::debug!("prompt profile lookup failed: {e} — will retry");
                None
            }
            Err(_) => {
                tracing::debug!("prompt profile lookup timed out — will retry");
                None
            }
        }
    })
    .await
}

/// Fetch thread context via Nostr query: root event by ID + replies by `#e` tag.
///
/// The reply query intentionally requests one more reply than the configured
/// display window. That sentinel event lets the prompt say `N of M, truncated`
/// when the relay has more thread history, instead of reporting the capped page
/// as the total. When the window is full, a best-effort `/count` attempts to
/// improve that lower-bound total; because it is a separate racy request, the
/// result is clamped to the sentinel-proven minimum. The query also asks for
/// the agent's newest reply separately so it survives a busy recent-message
/// window. A hydrated session overfetches a bounded 2x window so removing exact
/// event IDs already delivered to that session does not unnecessarily displace
/// new context. Author identity alone is never delivery evidence because
/// independent provider sessions can share one signing key.
pub(super) async fn fetch_thread_context(
    channel_id: Uuid,
    root_event_id: &str,
    limit: u32,
    agent_pubkey: nostr::PublicKey,
    rest: &RestClient,
    overfetch_session_delta: bool,
    delivered_ids: &HashSet<String>,
) -> Option<ConversationContext> {
    fetch_thread_context_with(
        channel_id,
        root_event_id,
        limit,
        agent_pubkey,
        |filters| async move { rest.query(&filters).await },
        |filters| async move { rest.count(&filters).await },
        ThreadContextSessionDelta {
            overfetch: overfetch_session_delta,
            delivered_ids,
        },
    )
    .await
}

#[derive(Clone, Copy)]
pub(super) struct ThreadContextSessionDelta<'a> {
    pub(super) overfetch: bool,
    pub(super) delivered_ids: &'a HashSet<String>,
}

pub(super) async fn fetch_thread_context_with<Query, QueryFut, Count, CountFut>(
    channel_id: Uuid,
    root_event_id: &str,
    limit: u32,
    agent_pubkey: nostr::PublicKey,
    query: Query,
    count: Count,
    session_delta: ThreadContextSessionDelta<'_>,
) -> Option<ConversationContext>
where
    Query: Fn(Vec<nostr::Filter>) -> QueryFut,
    QueryFut: std::future::Future<Output = Result<serde_json::Value, crate::relay::RelayError>>,
    Count: Fn(Vec<nostr::Filter>) -> CountFut,
    CountFut: std::future::Future<Output = Result<serde_json::Value, crate::relay::RelayError>>,
{
    use nostr::{Alphabet, SingleLetterTag};

    // Defense-in-depth: validate hex event ID.
    if root_event_id.is_empty()
        || root_event_id.len() != 64
        || !root_event_id.chars().all(|c| c.is_ascii_hexdigit())
    {
        tracing::warn!(
            channel_id = %channel_id,
            "invalid root_event_id (expected 64 hex chars) — skipping thread context fetch"
        );
        return None;
    }

    let e_tag = SingleLetterTag::lowercase(Alphabet::E);
    let h_tag = SingleLetterTag::lowercase(Alphabet::H);
    let ch_str = channel_id.to_string();

    // Three filters: (1) root event by ID, (2) recent replies with #e=root +
    // #h=channel plus a sentinel, and (3) the agent's newest reply for pinning.
    let root_filter = nostr::Filter::new().id(nostr::EventId::from_hex(root_event_id).ok()?);
    let reply_fetch_limit = thread_reply_fetch_limit(limit, session_delta.overfetch);
    let replies_filter = nostr::Filter::new()
        .kinds([
            nostr::Kind::Custom(buzz_core::kind::KIND_STREAM_MESSAGE as u16),
            nostr::Kind::Custom(buzz_core::kind::KIND_STREAM_MESSAGE_V2 as u16),
        ])
        .custom_tags(e_tag, [root_event_id])
        .custom_tags(h_tag, [ch_str.as_str()])
        .limit(reply_fetch_limit.saturating_add(1) as usize);
    let agent_reply_filter = replies_filter.clone().author(agent_pubkey).limit(1);

    let context = fetch_with_retry(|| async {
        let mut filters = vec![root_filter.clone(), replies_filter.clone()];
        filters.push(agent_reply_filter.clone());
        match timeout(CONTEXT_FETCH_TIMEOUT, query(filters)).await {
            Ok(Ok(json)) => parse_nostr_thread_response_with_meta(
                json,
                root_event_id,
                limit,
                &agent_pubkey,
                session_delta.overfetch,
                reply_fetch_limit,
                session_delta.delivered_ids,
            ),
            Ok(Err(e)) => {
                tracing::warn!(
                    channel_id = %channel_id,
                    root = root_event_id,
                    "thread context fetch failed: {e} — will retry"
                );
                None
            }
            Err(_) => {
                tracing::warn!(
                    channel_id = %channel_id,
                    root = root_event_id,
                    "thread context fetch timed out — will retry"
                );
                None
            }
        }
    })
    .await;

    let mut parsed = context?;

    if parsed.needs_exact_count {
        let replies_count_filter = replies_filter.clone().limit(0);
        if let Some(total) = fetch_thread_total(
            channel_id,
            &replies_count_filter,
            parsed.root_present,
            &count,
        )
        .await
        {
            if let ConversationContext::Thread {
                total: context_total,
                ..
            } = &mut parsed.context
            {
                let sentinel_minimum = *context_total;
                // `/count` is a separate best-effort request after the message
                // query. If replies are deleted between the two, the exact count
                // can fall below the already-proven sentinel minimum; never
                // render impossible labels like `13 of 12 messages, truncated`.
                *context_total = total.max(sentinel_minimum);
            }
        }
    }

    Some(parsed.context)
}

/// Best-effort exact thread size for truncated context labels.
pub(super) async fn fetch_thread_total<Count, CountFut>(
    channel_id: Uuid,
    replies_filter: &nostr::Filter,
    root_present: bool,
    count: &Count,
) -> Option<usize>
where
    Count: Fn(Vec<nostr::Filter>) -> CountFut,
    CountFut: std::future::Future<Output = Result<serde_json::Value, crate::relay::RelayError>>,
{
    let replies_count = fetch_exact_count(channel_id, replies_filter, count).await?;
    Some(replies_count + usize::from(root_present))
}

/// Best-effort `/count` for a filter. `None` on failure or timeout — callers
/// fall back to the sentinel-proven minimum rather than rendering an
/// unsupported total.
pub(super) async fn fetch_exact_count<Count, CountFut>(
    channel_id: Uuid,
    filter: &nostr::Filter,
    count: &Count,
) -> Option<usize>
where
    Count: Fn(Vec<nostr::Filter>) -> CountFut,
    CountFut: std::future::Future<Output = Result<serde_json::Value, crate::relay::RelayError>>,
{
    match timeout(CONTEXT_COUNT_TIMEOUT, count(vec![filter.clone()])).await {
        Ok(Ok(json)) => Some(json.get("count").and_then(|v| v.as_u64())? as usize),
        Ok(Err(e)) => {
            tracing::debug!(
                channel_id = %channel_id,
                "context count failed; using sentinel minimum: {e}"
            );
            None
        }
        Err(_) => {
            tracing::debug!(
                channel_id = %channel_id,
                "context count timed out; using sentinel minimum"
            );
            None
        }
    }
}

/// Fetch recent channel history for a plain (non-thread, non-DM) mention.
pub(super) async fn fetch_channel_context(
    channel_id: Uuid,
    limit: u32,
    agent_pubkey: nostr::PublicKey,
    rest: &RestClient,
    exact_total: bool,
) -> Option<ConversationContext> {
    fetch_channel_context_with(
        channel_id,
        limit,
        agent_pubkey,
        |filters| async move { rest.query(&filters).await },
        |filters| async move { rest.count(&filters).await },
        exact_total,
    )
    .await
}

/// Testable core of [`fetch_channel_context`], with `query`/`count` injected.
///
/// Mirrors [`fetch_thread_context_with`]: fetch `limit + 1` messages so an
/// extra one *proves* truncation without trusting a boundary equality, pin the
/// agent's own newest message when it falls outside the window, then upgrade
/// the total with a best-effort `/count` when `exact_total` asks for it.
pub(super) async fn fetch_channel_context_with<Query, QueryFut, Count, CountFut>(
    channel_id: Uuid,
    limit: u32,
    agent_pubkey: nostr::PublicKey,
    query: Query,
    count: Count,
    exact_total: bool,
) -> Option<ConversationContext>
where
    Query: Fn(Vec<nostr::Filter>) -> QueryFut,
    QueryFut: std::future::Future<Output = Result<serde_json::Value, crate::relay::RelayError>>,
    Count: Fn(Vec<nostr::Filter>) -> CountFut,
    CountFut: std::future::Future<Output = Result<serde_json::Value, crate::relay::RelayError>>,
{
    use nostr::{Alphabet, SingleLetterTag};

    let h_tag = SingleLetterTag::lowercase(Alphabet::H);
    let ch_str = channel_id.to_string();
    let messages_filter = nostr::Filter::new()
        .kinds([
            nostr::Kind::Custom(buzz_core::kind::KIND_STREAM_MESSAGE as u16),
            nostr::Kind::Custom(buzz_core::kind::KIND_STREAM_MESSAGE_V2 as u16),
        ])
        .custom_tags(h_tag, [ch_str.as_str()])
        .limit(limit.saturating_add(1) as usize);
    let agent_message_filter = messages_filter.clone().author(agent_pubkey).limit(1);

    let context = fetch_with_retry(|| async {
        match timeout(
            CONTEXT_FETCH_TIMEOUT,
            query(vec![messages_filter.clone(), agent_message_filter.clone()]),
        )
        .await
        {
            Ok(Ok(json)) => parse_nostr_channel_response(json, limit, &agent_pubkey),
            Ok(Err(e)) => {
                tracing::warn!(
                    channel_id = %channel_id,
                    "channel context fetch failed: {e} — will retry"
                );
                None
            }
            Err(_) => {
                tracing::warn!(
                    channel_id = %channel_id,
                    "channel context fetch timed out — will retry"
                );
                None
            }
        }
    })
    .await;

    let mut context = context?;

    if let ConversationContext::Channel {
        total, truncated, ..
    } = &mut context
    {
        if *truncated && exact_total {
            let count_filter = messages_filter.clone().limit(0);
            if let Some(exact) = fetch_exact_count(channel_id, &count_filter, &count).await {
                // Never render an impossible label like `51 of 50 messages`:
                // messages deleted between the query and the count can push the
                // exact total below the minimum the sentinel already proved.
                *total = exact.max(*total);
            }
        }
    }

    Some(context)
}

/// Fetch DM context via Nostr query: recent messages in channel by `#h` tag.
pub(super) async fn fetch_dm_context(
    channel_id: Uuid,
    limit: u32,
    rest: &RestClient,
) -> Option<ConversationContext> {
    fetch_dm_context_with(channel_id, limit, |filters| async move {
        rest.query(&filters).await
    })
    .await
}

pub(super) async fn fetch_dm_context_with<Query, QueryFut>(
    channel_id: Uuid,
    limit: u32,
    query: Query,
) -> Option<ConversationContext>
where
    Query: Fn(Vec<nostr::Filter>) -> QueryFut,
    QueryFut: std::future::Future<Output = Result<serde_json::Value, crate::relay::RelayError>>,
{
    use nostr::{Alphabet, SingleLetterTag};

    let h_tag = SingleLetterTag::lowercase(Alphabet::H);
    let ch_str = channel_id.to_string();
    let filter = nostr::Filter::new()
        .kinds([
            nostr::Kind::Custom(buzz_core::kind::KIND_STREAM_MESSAGE as u16),
            nostr::Kind::Custom(buzz_core::kind::KIND_STREAM_MESSAGE_V2 as u16),
        ])
        .custom_tags(h_tag, [ch_str.as_str()])
        .limit(limit as usize);

    fetch_with_retry(|| async {
        match timeout(CONTEXT_FETCH_TIMEOUT, query(vec![filter.clone()])).await {
            Ok(Ok(json)) => parse_nostr_dm_response(json, limit),
            Ok(Err(e)) => {
                tracing::warn!(
                    channel_id = %channel_id,
                    "DM context fetch failed: {e} — will retry"
                );
                None
            }
            Err(_) => {
                tracing::warn!(
                    channel_id = %channel_id,
                    "DM context fetch timed out — will retry"
                );
                None
            }
        }
    })
    .await
}

/// Parse the legacy REST thread response (used in tests only).
#[cfg(test)]
pub(super) fn parse_thread_response(json: serde_json::Value) -> Option<ConversationContext> {
    let mut messages = Vec::new();

    // Root message.
    if let Some(root) = json.get("root") {
        if let Some(msg) = json_to_context_message(root) {
            messages.push(msg);
        }
    }

    // Replies.
    if let Some(replies) = json.get("replies").and_then(|v| v.as_array()) {
        for reply in replies {
            if let Some(msg) = json_to_context_message(reply) {
                messages.push(msg);
            }
        }
    }

    let total_replies = json
        .get("total_replies")
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as usize;
    let total = total_replies + 1; // +1 for root
    let truncated = total > messages.len();

    if messages.is_empty() {
        return None;
    }

    Some(ConversationContext::Thread {
        messages,
        total,
        root_present: json.get("root").and_then(json_to_context_message).is_some(),
        truncated,
    })
}

/// Parse the DM messages REST response into a `ConversationContext::Dm`.
///
/// Parse the legacy REST DM response (used in tests only).
#[cfg(test)]
pub(super) fn parse_dm_response(
    json: serde_json::Value,
    limit: u32,
) -> Option<ConversationContext> {
    let arr = json.get("messages").and_then(|v| v.as_array())?;

    let mut messages: Vec<ContextMessage> =
        arr.iter().filter_map(json_to_context_message).collect();

    // API returns newest-first; reverse to chronological for the prompt.
    messages.reverse();

    // The relay's next_cursor is always set when the page is non-empty (not
    // just when more pages exist), so we can't use it for truncation detection.
    // Instead, compare returned count against the requested limit.
    let truncated = messages.len() >= limit as usize;
    let total = if truncated {
        messages.len() + 1 // indicate there are more
    } else {
        messages.len()
    };

    if messages.is_empty() {
        return None;
    }

    Some(ConversationContext::Dm {
        messages,
        total,
        truncated,
    })
}

/// Extract a `ContextMessage` from a JSON message object.
///
/// Works with both thread reply objects and channel message objects.
pub(super) fn json_to_context_message(obj: &serde_json::Value) -> Option<ContextMessage> {
    let content = obj.get("content").and_then(|v| v.as_str())?;
    let pubkey = obj
        .get("pubkey")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown");
    let timestamp = obj
        .get("created_at")
        .and_then(|v| {
            // Handle both string timestamps and integer timestamps.
            v.as_str().map(|s| s.to_string()).or_else(|| {
                v.as_i64().map(|ts| {
                    chrono::DateTime::from_timestamp(ts, 0)
                        .map(|dt| dt.to_rfc3339())
                        .unwrap_or_else(|| ts.to_string())
                })
            })
        })
        .unwrap_or_else(|| "unknown".to_string());

    let event_id = obj
        .get("id")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();

    Some(ContextMessage {
        event_id,
        pubkey: pubkey.to_string(),
        timestamp,
        content: content.to_string(),
    })
}

/// Parse a Nostr query response (array of events) into thread context.
///
/// Separates the root event (matching `root_event_id`) from replies, then sorts
/// the selected window chronologically for the prompt. Fresh sessions pin the
/// agent's newest reply inside the `limit`; hydrated sessions reserve the full
/// limit for events not yet delivered to this provider session and retain
/// already-delivered events only until the session delta accounts for them.
#[cfg(test)]
pub(super) fn parse_nostr_thread_response(
    json: serde_json::Value,
    root_event_id: &str,
    limit: u32,
    agent_pubkey: &nostr::PublicKey,
) -> Option<ConversationContext> {
    parse_nostr_thread_response_with_meta(
        json,
        root_event_id,
        limit,
        agent_pubkey,
        false,
        thread_reply_fetch_limit(limit, false),
        &HashSet::new(),
    )
    .map(|parsed| parsed.context)
}

pub(super) struct ParsedThreadContext {
    context: ConversationContext,
    root_present: bool,
    needs_exact_count: bool,
}

pub(super) fn thread_reply_fetch_limit(limit: u32, overfetch_session_delta: bool) -> u32 {
    if overfetch_session_delta {
        limit.saturating_mul(2)
    } else {
        limit
    }
}

pub(super) fn parse_nostr_thread_response_with_meta(
    json: serde_json::Value,
    root_event_id: &str,
    limit: u32,
    agent_pubkey: &nostr::PublicKey,
    overfetch_session_delta: bool,
    reply_fetch_limit: u32,
    delivered_ids: &HashSet<String>,
) -> Option<ParsedThreadContext> {
    let events = json.as_array()?;
    let agent_pubkey_hex = agent_pubkey.to_hex();
    let mut root_msg = None;
    let mut reply_msgs = Vec::new();
    let mut seen_reply_ids = HashSet::new();

    for ev in events {
        let ev_id = ev.get("id").and_then(|v| v.as_str()).unwrap_or("");
        if let Some(msg) = json_to_context_message(ev) {
            if ev_id == root_event_id {
                root_msg = Some(msg);
            } else if seen_reply_ids.insert(ev_id.to_string()) {
                let is_agent = msg.pubkey.eq_ignore_ascii_case(&agent_pubkey_hex);
                let was_delivered = delivered_ids.contains(ev_id);
                reply_msgs.push((
                    ev_id.to_string(),
                    ev.get("created_at").and_then(|v| v.as_u64()).unwrap_or(0),
                    is_agent,
                    was_delivered,
                    msg,
                ));
            }
        }
    }

    let root_present = root_msg.is_some();
    let fetched_reply_count = reply_msgs.len();
    let fetched_total = fetched_reply_count + usize::from(root_present);
    let newest_agent_reply = reply_msgs
        .iter()
        .filter(|(_, _, is_agent, _, _)| *is_agent)
        .max_by_key(|(_, ts, _, _, _)| *ts)
        .cloned();

    let relay_window_truncated = fetched_reply_count > reply_fetch_limit as usize;
    let new_reply_count = reply_msgs
        .iter()
        .filter(|(_, _, _, was_delivered, _)| !was_delivered)
        .count();
    let truncated = relay_window_truncated || new_reply_count > limit as usize;

    if !overfetch_session_delta && truncated {
        // The relay returns limited REQ results newest-first. Sort explicitly so
        // the sentinel we drop is the oldest reply in the fetched window, not an
        // arbitrary last element if the HTTP bridge ever changes iteration order.
        reply_msgs.sort_by_key(|(_, ts, _, _, _)| Reverse(*ts));
        reply_msgs.truncate(limit as usize);
    } else if overfetch_session_delta {
        // Keep delivered replies until `conversation_context_delta` records
        // that context was omitted, but count only new replies against the
        // display budget. An unseen reply signed by this same agent remains new:
        // it may have come from an independent heartbeat/provider session.
        reply_msgs.sort_by_key(|(_, ts, _, _, _)| Reverse(*ts));
        let mut retained_new = 0usize;
        reply_msgs.retain(|(_, _, _, was_delivered, _)| {
            if *was_delivered {
                true
            } else if retained_new < limit as usize {
                retained_new += 1;
                true
            } else {
                false
            }
        });
    }

    if let Some(agent_reply) = newest_agent_reply.filter(|reply| !reply.3) {
        let agent_reply_already_displayed = reply_msgs
            .iter()
            .any(|(id, _, _, _, _)| *id == agent_reply.0);
        if !agent_reply_already_displayed {
            reply_msgs.sort_by_key(|(_, ts, _, _, _)| *ts);
            if let Some(oldest) = reply_msgs
                .iter_mut()
                .find(|(_, _, _, was_delivered, _)| !was_delivered)
            {
                *oldest = agent_reply;
            }
        }
    }

    // Sort displayed replies chronologically.
    reply_msgs.sort_by_key(|(_, ts, _, _, _)| *ts);

    let mut messages = Vec::new();
    if let Some(root) = root_msg {
        messages.push(root);
    }
    messages.extend(reply_msgs.into_iter().map(|(_, _, _, _, msg)| msg));

    if messages.is_empty() {
        return None;
    }

    // Preserve the canonical fetched count even when session-delta filtering
    // intentionally omits exact replies already delivered to this session.
    let total = fetched_total;

    Some(ParsedThreadContext {
        context: ConversationContext::Thread {
            messages,
            total,
            root_present,
            truncated,
        },
        root_present,
        needs_exact_count: relay_window_truncated,
    })
}

/// Parse a Nostr query response (array of events) into channel context.
///
/// Keeps the newest `limit` messages the sentinel query returned, then sorts
/// them chronologically for the prompt. If the agent's own newest message falls
/// outside that window it replaces the oldest displayed message, so an agent is
/// never shown a channel without its own most recent commitment in it.
pub(super) fn parse_nostr_channel_response(
    json: serde_json::Value,
    limit: u32,
    agent_pubkey: &nostr::PublicKey,
) -> Option<ConversationContext> {
    let events = json.as_array()?;
    let agent_pubkey_hex = agent_pubkey.to_hex();
    let mut msgs = Vec::new();
    let mut seen_ids = HashSet::new();

    for ev in events {
        let ev_id = ev.get("id").and_then(|v| v.as_str()).unwrap_or("");
        // The agent's pinning filter overlaps the window filter, so the same
        // event can arrive twice.
        if !seen_ids.insert(ev_id.to_string()) {
            continue;
        }
        if let Some(msg) = json_to_context_message(ev) {
            let is_agent = msg.pubkey.eq_ignore_ascii_case(&agent_pubkey_hex);
            msgs.push((
                ev_id.to_string(),
                ev.get("created_at").and_then(|v| v.as_u64()).unwrap_or(0),
                is_agent,
                msg,
            ));
        }
    }

    if msgs.is_empty() {
        return None;
    }

    let fetched_total = msgs.len();
    let newest_agent_msg = msgs
        .iter()
        .filter(|(_, _, is_agent, _)| *is_agent)
        .max_by_key(|(_, ts, _, _)| *ts)
        .cloned();

    let truncated = msgs.len() > limit as usize;
    if truncated {
        // Relay REQ results come back newest-first, but sort explicitly so the
        // sentinel dropped here is the oldest message, not whatever the HTTP
        // bridge happened to return last.
        msgs.sort_by_key(|(_, ts, _, _)| Reverse(*ts));
        msgs.truncate(limit as usize);
    }

    if let Some(agent_msg) = newest_agent_msg {
        let already_displayed = msgs.iter().any(|(id, _, _, _)| *id == agent_msg.0);
        if !already_displayed {
            msgs.sort_by_key(|(_, ts, _, _)| *ts);
            if let Some(oldest) = msgs.first_mut() {
                *oldest = agent_msg;
            }
        }
    }

    msgs.sort_by_key(|(_, ts, _, _)| *ts);
    let messages: Vec<ContextMessage> = msgs.into_iter().map(|(_, _, _, msg)| msg).collect();

    let total = if truncated {
        // Every distinct message the query returned is proven history; `/count`
        // may raise this afterwards, never lower it.
        fetched_total
    } else {
        messages.len()
    };

    Some(ConversationContext::Channel {
        messages,
        total,
        truncated,
    })
}

/// Parse a Nostr query response (array of events) into DM context.
///
/// Events arrive in relay order (newest first); reversed to chronological.
pub(super) fn parse_nostr_dm_response(
    json: serde_json::Value,
    limit: u32,
) -> Option<ConversationContext> {
    let events = json.as_array()?;

    let mut messages: Vec<(u64, ContextMessage)> = events
        .iter()
        .filter_map(|ev| {
            let ts = ev.get("created_at").and_then(|v| v.as_u64()).unwrap_or(0);
            json_to_context_message(ev).map(|msg| (ts, msg))
        })
        .collect();

    // Sort chronologically (oldest first).
    messages.sort_by_key(|(ts, _)| *ts);

    let messages: Vec<ContextMessage> = messages.into_iter().map(|(_, msg)| msg).collect();
    let truncated = messages.len() >= limit as usize;
    let total = if truncated {
        messages.len() + 1
    } else {
        messages.len()
    };

    if messages.is_empty() {
        return None;
    }

    Some(ConversationContext::Dm {
        messages,
        total,
        truncated,
    })
}
