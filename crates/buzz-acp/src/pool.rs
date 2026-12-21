//! Agent pool — owns N AcpClient instances and dispatches prompt tasks.
//!
//! # Mental model
//!
//! ```text
//!   AgentPool
//!   ├── agents: Vec<Option<OwnedAgent>>   ← idle agents sit here
//!   ├── join_set: JoinSet<()>             ← in-flight tasks
//!   ├── task_map: HashMap<Id, TaskMeta>   ← panic recovery metadata
//!   └── result_tx/rx: mpsc channel        ← tasks return agents here
//!
//!   Dispatch:
//!     try_claim() → OwnedAgent (removed from slot)
//!     spawn run_prompt_task(agent, ...) into join_set
//!     task sends PromptResult { agent, outcome } via result_tx
//!     rx_and_join_set() → poll result_rx for PromptResult
//!     return_agent(agent) → puts agent back in slot
//! ```
//!
//! `AcpClient` is NOT Clone — ownership moves out on claim and back on return.

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::mpsc;
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::timeout;
use uuid::Uuid;

use crate::acp::{
    extract_model_config_options, extract_model_state, extract_thought_level_config_id,
    model_in_catalog, resolve_model_switch_method, AcpClient, AcpError, EnvVar, McpServer,
    ModelSwitchMethod, StopReason, SystemPromptTransport, BUZZ_PI_ACP_NAME,
};
use crate::config::{compose_scoped_session_title, DedupMode, PermissionMode};
use crate::observer;
use crate::prompt_project::{pick_authoritative_project_home, PromptProjectInfo};
use crate::queue::{
    CancelReason, ContextMessage, ConversationContext, FlushBatch, PromptChannelInfo,
    PromptProfile, PromptProfileLookup, ThreadTags,
};
use crate::relay::{ChannelInfo, RestClient};
use crate::scope::SessionScope;

/// Window within which agent activity before a hard-cap death qualifies
/// the turn as "recently active" (eligible for requeue instead of dead-letter).
const RECENT_ACTIVITY_WINDOW: Duration = Duration::from_secs(60);

/// Maximum canonical thread roots remembered by one live ACP session.
///
/// Evicting the oldest root only causes a future prompt to include redundant
/// context again; it cannot drop user-authored context, so bounded fail-open
/// behavior is preferable to an ever-growing channel-policy session ledger.
const MAX_HYDRATED_THREAD_ROOTS_PER_SCOPE: usize = 1024;

// FlushBatch and BatchEvent derive Clone (added in queue.rs) so we can store
// a recoverable copy in TaskMeta for panic recovery in Queue mode.

/// Metadata stored per in-flight task for panic recovery.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct SuccessfulSteerDelivery {
    pub event_id: String,
    pub session_id: String,
}

pub struct TaskMeta {
    pub agent_index: usize,
    pub channel_id: Option<Uuid>,
    /// Session scope of the in-flight turn (mid-turn steer/signal routing and
    /// scope-to-worker affinity target this). `None` for heartbeat tasks.
    /// Invariant when `Some`: `scope.channel_id() == channel_id.unwrap()`.
    pub scope: Option<SessionScope>,
    /// Identifies terminal events when the task panics before returning a result.
    pub turn_id: String,
    /// Clone of batch for Queue mode panic recovery.
    pub recoverable_batch: Option<FlushBatch>,
    /// Control signal for the in-flight prompt task.
    /// `None` for heartbeat tasks (not controllable) and after signal is consumed.
    pub control_tx: Option<tokio::sync::oneshot::Sender<ControlSignal>>,
    /// Steer request channel for non-cancelling mid-turn delivery.
    /// Capacity-1; `try_send` from the main loop fails on `Full`/`Closed`,
    /// in which case the caller must fall back to the universal
    /// `ControlSignal::Steer` cancel+merge path. `None` for heartbeat
    /// tasks only — all prompt tasks install a steer channel regardless
    /// of the agent's name.
    pub steer_tx: Option<tokio::sync::mpsc::Sender<SteerRequest>>,
    /// Successful non-cancelling steers acknowledged while this task owned the
    /// live session. The session ID prevents a late ack from contaminating a
    /// replacement session after task return.
    pub successful_steer_deliveries: HashSet<SuccessfulSteerDelivery>,
}

/// Agent-level model capabilities. Populated on first session creation.
/// The catalog is the same across all sessions for a given agent process.
/// Fields are read by the desktop's `get_agent_models` Tauri command (Phase 3).
#[allow(dead_code)] // Scaffolding for desktop integration — fields read via serde.
pub struct AgentModelCapabilities {
    /// Stable: configOptions with category "model" from session/new.
    pub config_options_raw: Vec<serde_json::Value>,
    /// Unstable: SessionModelState from session/new.
    pub available_models_raw: Option<serde_json::Value>,
    /// B5: configId for the `thought_level` category option, if the adapter
    /// advertised one in session/new. Resolved at session time so the
    /// spawn-scoped effort application forwards the adapter's real configId
    /// instead of hardcoding it. `None` when the adapter advertises no
    /// `thought_level` option.
    pub thought_level_config_id: Option<String>,
}

/// Successful deliveries associated with one live channel session.
#[derive(Default)]
pub struct ChannelDeliveryState {
    /// Whether a legacy user message has successfully carried standing context.
    pub standing_context_sent: bool,
    /// Buzz event IDs already delivered to this ACP session, either as trigger
    /// events or conversation context.
    pub delivered_event_ids: HashSet<String>,
    /// Canonical thread roots that have completed a successful context fetch in
    /// this ACP session. Hydrated threads use bounded overfetch so exact event-ID
    /// deduplication does not unnecessarily shrink the new-context window.
    pub hydrated_thread_roots: VecDeque<String>,
}

/// Per-channel session IDs, turn counters, and delivery state.
///
/// Separated from `OwnedAgent` so the state machine is testable without
/// spawning a real agent subprocess.
#[derive(Default)]
pub struct SessionState {
    /// session scope → session_id
    pub sessions: HashMap<SessionScope, String>,
    pub heartbeat_session: Option<String>,
    /// Per-scope turn counters for proactive session rotation.
    /// Incremented on each successful prompt; reset when the session is rotated.
    pub turn_counts: HashMap<SessionScope, u32>,
    /// Turn counter for the heartbeat session.
    pub heartbeat_turn_count: u32,
    /// Whether the live heartbeat session has successfully received `<base>`.
    pub heartbeat_standing_context_sent: bool,
    /// session scope → rendered NIP-AE core prompt section, populated once at
    /// session creation per Tyler's spec (no mid-session refresh).
    pub core_sections: HashMap<SessionScope, String>,
    /// session scope → rendered `<channel-canvas>` metadata section.
    ///
    /// Populated once before session creation (same lifecycle as `core_sections`).
    /// Absent when the channel has no canvas, the canvas content is blank, or the
    /// fetch fails — all fail open. Cleared on session invalidation alongside
    /// `core_sections` so the next session picks up any canvas change.
    pub canvas_sections: HashMap<SessionScope, String>,
    /// Per-scope successful-delivery state. Created with the ACP session and
    /// cleared atomically with every invalidation path.
    pub deliveries: HashMap<SessionScope, ChannelDeliveryState>,
    /// Pool-assigned ownership generation for each scope. A worker returning
    /// after another worker forked the scope carries an older generation; the
    /// pool uses this fence to discard that stale provider session before the
    /// worker becomes claimable again.
    scope_owner_generations: HashMap<SessionScope, u64>,
    /// Rendered `<channel-facts>` section per session scope.
    ///
    /// Same lifecycle as `canvas_sections`: populated once before session
    /// creation, absent when the channel has no facts or the fetch fails (both
    /// fail open), cleared on session invalidation so the next session picks up
    /// any curation that happened since.
    pub facts_sections: HashMap<SessionScope, String>,
    /// Rendered `<repositories>` section per session scope.
    ///
    /// Same lifecycle as `facts_sections`, but the content is a constant: the
    /// probe behind it answers only "are there any", so nothing here can go
    /// stale except in the one direction that matters least (a repository bound
    /// mid-session is not announced until the next session). See `repos_probe`.
    pub repos_sections: HashMap<SessionScope, String>,
    /// Sessions whose channel's facts changed since they last saw them.
    ///
    /// Set for every live session of a channel when a kind:40101 event
    /// arrives; cleared by that session's next successful turn, which carries
    /// the replacement. Keyed by scope, not channel: under the thread policy
    /// a channel has a session per thread, and each needs the news.
    pub facts_refresh_pending: HashSet<SessionScope>,
    /// Sessions whose channel's canvas changed since they last saw it.
    ///
    /// Same shape as `facts_refresh_pending`, but the turn carries a notice
    /// rather than the content: a canvas is an unbounded document, so the agent
    /// re-reads it with `buzz canvas get` if it decides the change matters.
    pub canvas_refresh_pending: HashSet<SessionScope>,
    /// When each session last fetched its channel's facts, at its birth or for
    /// a mid-session refresh. Compared with the pool's change times when the
    /// agent comes back from a turn: a change that landed while it was
    /// checked out never reached it.
    pub facts_fetched_at: HashMap<SessionScope, Instant>,
    /// Same as `facts_fetched_at`, for the canvas.
    pub canvas_fetched_at: HashMap<SessionScope, Instant>,
}

impl SessionState {
    pub(crate) fn set_scope_owner_generation(&mut self, scope: SessionScope, generation: u64) {
        self.scope_owner_generations.insert(scope, generation);
    }

    /// Invalidate the session (and turn counter) for a specific prompt source.
    pub fn invalidate(&mut self, source: &PromptSource) {
        match source {
            PromptSource::Channel(scope) => {
                self.invalidate_scope(scope);
            }
            PromptSource::Heartbeat => {
                self.heartbeat_session = None;
                self.heartbeat_turn_count = 0;
                self.heartbeat_standing_context_sent = false;
            }
        }
    }

    /// Invalidate a single session scope's session and turn counter.
    /// Returns `true` if the scope had an active session.
    pub fn invalidate_scope(&mut self, scope: &SessionScope) -> bool {
        self.turn_counts.remove(scope);
        self.core_sections.remove(scope);
        self.canvas_sections.remove(scope);
        self.deliveries.remove(scope);
        self.scope_owner_generations.remove(scope);
        self.facts_sections.remove(scope);
        self.repos_sections.remove(scope);
        self.facts_refresh_pending.remove(scope);
        self.canvas_refresh_pending.remove(scope);
        self.facts_fetched_at.remove(scope);
        self.canvas_fetched_at.remove(scope);
        self.sessions.remove(scope).is_some()
    }

    /// Invalidate every session scope belonging to `channel_id` (channel-wide
    /// cleanup, e.g. when the agent is removed from a channel). Returns the
    /// number of scopes that had an active session.
    pub fn invalidate_channel(&mut self, channel_id: &Uuid) -> usize {
        let scopes: Vec<SessionScope> = self
            .sessions
            .keys()
            .chain(self.turn_counts.keys())
            .chain(self.core_sections.keys())
            .chain(self.canvas_sections.keys())
            .chain(self.deliveries.keys())
            .chain(self.scope_owner_generations.keys())
            .chain(self.facts_sections.keys())
            .chain(self.repos_sections.keys())
            .filter(|s| s.channel_id() == *channel_id)
            .cloned()
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        let mut count = 0;
        for scope in scopes {
            if self.invalidate_scope(&scope) {
                count += 1;
            }
        }
        count
    }

    /// Invalidate all sessions and turn counters (e.g. after agent exit).
    pub fn invalidate_all(&mut self) {
        self.sessions.clear();
        self.turn_counts.clear();
        self.heartbeat_session = None;
        self.heartbeat_turn_count = 0;
        self.heartbeat_standing_context_sent = false;
        self.core_sections.clear();
        self.canvas_sections.clear();
        self.deliveries.clear();
        self.scope_owner_generations.clear();
        self.facts_sections.clear();
        self.repos_sections.clear();
        self.facts_refresh_pending.clear();
        self.canvas_refresh_pending.clear();
        self.facts_fetched_at.clear();
        self.canvas_fetched_at.clear();
    }

    /// Flag the facts and canvas changes this agent missed while checked out:
    /// for each live session, those newer than its own last fetch.
    fn catch_up_changes(
        &mut self,
        facts_changed_at: &HashMap<Uuid, Instant>,
        canvas_changed_at: &HashMap<Uuid, Instant>,
    ) {
        let missed = |fetched: &HashMap<SessionScope, Instant>,
                      changes: &HashMap<Uuid, Instant>,
                      scope: &SessionScope| {
            changes
                .get(&scope.channel_id())
                .is_some_and(|changed| fetched.get(scope).is_none_or(|at| at < changed))
        };
        let scopes: Vec<SessionScope> = self.sessions.keys().cloned().collect();
        for scope in scopes {
            if missed(&self.facts_fetched_at, facts_changed_at, &scope) {
                self.facts_sections.remove(&scope);
                self.facts_refresh_pending.insert(scope.clone());
            }
            if missed(&self.canvas_fetched_at, canvas_changed_at, &scope) {
                self.canvas_sections.remove(&scope);
                self.canvas_refresh_pending.insert(scope);
            }
        }
    }

    /// Record that a channel's facts changed under a live session.
    ///
    /// Only a session that has already been handed a facts section needs the
    /// replacement: a channel with no session fetches current facts at birth
    /// anyway, and flagging it would deliver the same list twice on the first
    /// turn. Returns `true` if a refresh is now pending.
    pub fn mark_facts_changed(&mut self, channel_id: &Uuid) -> bool {
        let scopes: Vec<SessionScope> = self
            .sessions
            .keys()
            .filter(|scope| scope.channel_id() == *channel_id)
            .cloned()
            .collect();
        if scopes.is_empty() {
            return false;
        }
        for scope in scopes {
            self.facts_sections.remove(&scope);
            self.facts_refresh_pending.insert(scope);
        }
        true
    }

    pub(crate) fn mark_scope_delivery_success(
        &mut self,
        scope: SessionScope,
        standing_context_sent: bool,
        event_ids: impl IntoIterator<Item = String>,
        hydrated_thread_roots: impl IntoIterator<Item = String>,
    ) {
        let delivery = self.deliveries.entry(scope).or_default();
        delivery.standing_context_sent |= standing_context_sent;
        delivery.delivered_event_ids.extend(event_ids);
        for root in hydrated_thread_roots {
            if delivery.hydrated_thread_roots.contains(&root) {
                continue;
            }
            if delivery.hydrated_thread_roots.len() >= MAX_HYDRATED_THREAD_ROOTS_PER_SCOPE {
                delivery.hydrated_thread_roots.pop_front();
            }
            delivery.hydrated_thread_roots.push_back(root);
        }
    }

    /// Clear the mid-session refresh notices this turn actually delivered.
    ///
    /// Separate from [`Self::mark_channel_delivery_success`] rather than folded
    /// into it: that method is upstream's, and keeping its signature untouched
    /// keeps the next rebase small. Both are called from the same two success
    /// sites, and for the same reason — a notice consumed while composing a
    /// prompt has not reached the agent until the turn returns. Draining on
    /// read, which is what this replaces, lost the news entirely when a turn
    /// failed, timed out or was cancelled: the flag was already gone, so the
    /// agent went on answering from a facts list its channel had changed.
    pub(crate) fn mark_refresh_delivered(
        &mut self,
        scope: &SessionScope,
        facts: bool,
        canvas: bool,
    ) {
        if facts {
            self.facts_refresh_pending.remove(scope);
        }
        if canvas {
            self.canvas_refresh_pending.remove(scope);
        }
    }

    /// Record that a channel's canvas changed under a live session.
    ///
    /// Mirrors [`Self::mark_facts_changed`]: a channel with no session fetches
    /// the current revision at birth anyway, so flagging it would hand the
    /// agent the same news twice. Drops the cached section so the next birth
    /// re-fetches rather than seeding a revision that has already moved.
    pub fn mark_canvas_changed(&mut self, channel_id: &Uuid) -> bool {
        let scopes: Vec<SessionScope> = self
            .sessions
            .keys()
            .filter(|scope| scope.channel_id() == *channel_id)
            .cloned()
            .collect();
        if scopes.is_empty() {
            return false;
        }
        for scope in scopes {
            self.canvas_sections.remove(&scope);
            self.canvas_refresh_pending.insert(scope);
        }
        true
    }

    #[cfg(test)]
    fn has_channel_state(&self, channel_id: &Uuid) -> bool {
        let matches = |s: &SessionScope| s.channel_id() == *channel_id;
        self.sessions.keys().any(matches)
            || self.turn_counts.keys().any(matches)
            || self.core_sections.keys().any(matches)
            || self.canvas_sections.keys().any(matches)
            || self.deliveries.keys().any(matches)
            || self.facts_sections.keys().any(matches)
            || self.facts_refresh_pending.iter().any(matches)
            || self.canvas_refresh_pending.iter().any(matches)
    }
}

/// An agent with its session state, owned by the pool or a running task.
pub struct OwnedAgent {
    pub index: usize,
    pub acp: AcpClient,
    pub state: SessionState,
    /// Model catalog from first session/new. None until first session created.
    pub model_capabilities: Option<AgentModelCapabilities>,
    /// Desired model ID (from `Config.model`). Applied after every `session_new_full()`.
    pub desired_model: Option<String>,
    /// Whether `desired_model` was set by a live `SwitchModel` control signal
    /// (as opposed to being derived from config/persona at spawn). Used by the
    /// desktop reader to distinguish a genuine runtime override from a stale
    /// session whose persona model was edited. Reset on spawn/restart.
    pub model_overridden: bool,
    /// Opaque per-pick `request_id` from the live `SwitchModel` that set
    /// `desired_model`, echoed on the late `control_result` frame so the
    /// Desktop ModelPicker can correlate it to the pick that fired the switch.
    /// `None` for config/persona-derived models (no live pick to correlate).
    pub desired_model_request_id: Option<String>,
    /// True when a busy-path live switch is awaiting its deferred apply: the
    /// switch was delivered to an in-flight turn (`sent` ack), the turn was
    /// cancelled+requeued, and the real apply runs at the next session. On that
    /// apply, `create_session_and_apply_model` emits a positive terminal
    /// `control_result` (success) so the Desktop learns the outcome instead of
    /// inferring it from timeout silence. The idle path never sets this — it
    /// already emits its terminal immediately — so this gate prevents a
    /// double-emit there. Consumed (reset) at apply time.
    pub desired_model_pending_ack: bool,
    /// Persisted startup effort value from `BUZZ_ACP_EFFORT_LEVEL` (carried from
    /// the Desktop record via `Config.effort_level`). Held per-worker and applied
    /// once, at the first session creation, by pairing with the adapter's
    /// advertised `thought_level` configId. This is spawn-scoped only — there is
    /// no pool-level effort state and no live mid-conversation effort switching.
    /// Non-fatal when absent or when the adapter does not advertise
    /// `thought_level`.
    pub startup_effort: Option<String>,
    /// Normalized agent name from initialize (`agentInfo.name`/`serverInfo.name`).
    pub agent_name: String,
    /// Whether Goose accepted its custom system-prompt method. `None` probes on
    /// the first session; method-not-found is cached as `Some(false)` so legacy
    /// user-message framing is used for this process thereafter.
    pub goose_system_prompt_supported: Option<bool>,
    /// Protocol version reported by the agent in its initialize response.
    pub protocol_version: u32,
}

/// Package name reported by `claude-agent-acp` in its `initialize` response.
/// Any adapter reporting this name supports `_meta.systemPrompt: {append: ...}`
/// on `session/new` — the feature landed in v0.6.0 (Oct 2025), before the
/// `@zed-industries/claude-code-acp` → `@agentclientprotocol/claude-agent-acp`
/// rename, so the new name is a reliable capability gate.
const CLAUDE_AGENT_ACP_NAME: &str = "@agentclientprotocol/claude-agent-acp";

fn has_system_prompt_support(
    protocol_version: u32,
    agent_name: &str,
    goose_system_prompt_supported: Option<bool>,
) -> bool {
    if agent_name == "goose" {
        goose_system_prompt_supported == Some(true)
    } else if agent_name == BUZZ_PI_ACP_NAME || agent_name == CLAUDE_AGENT_ACP_NAME {
        true
    } else {
        protocol_version >= 2
    }
}

fn session_new_system_prompt<'a>(
    is_goose: bool,
    protocol_version: u32,
    agent_name: &str,
    prompt: Option<&'a str>,
) -> Option<SystemPromptTransport<'a>> {
    if is_goose {
        None
    } else if agent_name == BUZZ_PI_ACP_NAME {
        prompt.map(SystemPromptTransport::PiMeta)
    } else if protocol_version < 2 && agent_name != CLAUDE_AGENT_ACP_NAME {
        None
    } else if agent_name == CLAUDE_AGENT_ACP_NAME {
        prompt.map(SystemPromptTransport::ClaudeMeta)
    } else {
        prompt.map(SystemPromptTransport::Field)
    }
}

impl OwnedAgent {
    pub(crate) fn has_system_prompt_support(&self) -> bool {
        has_system_prompt_support(
            self.protocol_version,
            &self.agent_name,
            self.goose_system_prompt_supported,
        )
    }
}

/// Pool of agents with take-and-return ownership semantics.
///
/// Agents are either idle (sitting in `agents[i]`) or checked out
/// (running inside a spawned task). The `task_map` tracks in-flight
/// tasks for panic recovery.
pub struct AgentPool {
    agents: Vec<Option<OwnedAgent>>,
    result_tx: mpsc::UnboundedSender<PromptResult>,
    result_rx: mpsc::UnboundedReceiver<PromptResult>,
    pub join_set: JoinSet<()>,
    task_map: HashMap<tokio::task::Id, TaskMeta>,
    /// Authoritative directory of which worker most recently owned each session
    /// scope's provider session. Survives while a worker is checked out (its
    /// `SessionState` is invisible to the pool then), so a busy owner does not
    /// cause another worker to open a duplicate session for the same thread.
    /// Best-effort: stale entries (rotation, crash/respawn) self-heal on the
    /// next dispatch and are pruned on channel-wide session invalidation.
    session_owners: HashMap<SessionScope, SessionOwner>,
    /// Monotonic validity fence assigned whenever a scope is dispatched. The
    /// generation distinguishes a newly forked owner from every older copy of
    /// that scope's provider session.
    next_scope_owner_generation: u64,
    /// First time each scope was held for a busy owner, so the bounded hold can
    /// expire and fork rather than starve behind an unbounded turn. Derived
    /// state: cleared on every dispatch/invalidation path, and only ever holds
    /// `Thread` scopes (the sole variant [`hold_decision`](Self::hold_decision)
    /// stamps).
    held_since: HashMap<SessionScope, tokio::time::Instant>,
    /// When each channel's facts last changed. Checked-out agents miss the
    /// change event; [`return_agent`](Self::return_agent) catches them up.
    facts_changed_at: HashMap<Uuid, Instant>,
    /// Same as `facts_changed_at`, for the canvas.
    canvas_changed_at: HashMap<Uuid, Instant>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct SessionOwner {
    agent_index: usize,
    generation: u64,
}

/// Result returned by a completed prompt task.
pub struct PromptResult {
    pub agent: OwnedAgent,
    pub source: PromptSource,
    /// Identifies the completed turn for observer terminal events.
    pub turn_id: String,
    pub outcome: PromptOutcome,
    /// Present on failure in Queue mode, for requeue.
    pub batch: Option<FlushBatch>,
}

/// Whether the prompt came from a channel event or a heartbeat.
///
/// The channel variant carries the full [`SessionScope`] resolved at admission
/// (conversation or thread), not just the channel id, so completion and
/// invalidation target the exact session. Use [`channel_id`](PromptSource::channel_id)
/// where only the channel is needed.
#[derive(Debug)]
pub enum PromptSource {
    Channel(SessionScope),
    Heartbeat,
}

impl PromptSource {
    /// The channel this prompt belongs to, or `None` for heartbeats.
    pub fn channel_id(&self) -> Option<Uuid> {
        match self {
            Self::Channel(scope) => Some(scope.channel_id()),
            Self::Heartbeat => None,
        }
    }

    /// The exact session scope this prompt belongs to, or `None` for
    /// heartbeats. Callers that must target the precise thread (e.g. clearing a
    /// typing indicator on completion) use this rather than [`channel_id`], so a
    /// finishing turn never disturbs a sibling thread in the same channel.
    ///
    /// [`channel_id`]: PromptSource::channel_id
    pub fn scope(&self) -> Option<&SessionScope> {
        match self {
            Self::Channel(scope) => Some(scope),
            Self::Heartbeat => None,
        }
    }
}

/// Apply state effects for Race 1, where a control signal arrives just after the
/// prompt completed naturally. The prompt result has already been consumed by
/// `select!`, so the harness must synthesize a successful result while still
/// honoring any load-bearing control signal semantics.
fn apply_completed_before_control_signal(
    state: &mut SessionState,
    source: &PromptSource,
    control_signal: &ControlSignal,
) {
    // Rotate and SwitchModel both invalidate so the next turn creates a fresh
    // session. For SwitchModel the caller has already set `desired_model`, so
    // the fresh session applies the new model on its next creation.
    if matches!(
        control_signal,
        ControlSignal::Rotate | ControlSignal::SwitchModel { .. }
    ) {
        state.invalidate(source);
    }
}

/// Control signal for an in-flight channel turn.
///
/// Not `Copy`: `SwitchModel` carries owned `String`s. Callers must clone when
/// a value is needed after a move, or match by reference.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ControlSignal {
    /// Stop the current turn and drop its triggering batch.
    Cancel,
    /// Stop the current turn and requeue its triggering batch for a merged
    /// re-prompt framed as a **supersede**: the new request replaces the old.
    Interrupt,
    /// Stop the current turn and requeue its triggering batch for a merged
    /// re-prompt framed as a **steer**: a message arrived while the agent was
    /// working; it should continue its work and incorporate the message if
    /// relevant, not treat it as a replacement task. This is the default
    /// mid-turn delivery path (see [`MultipleEventHandling::Steer`]).
    Steer,
    /// Stop the current turn and drop its triggering batch. The session is
    /// invalidated just like cancel; the next turn creates a fresh session.
    Rotate,
    /// Switch the agent's model, then requeue the triggering batch so it
    /// re-runs on a fresh session under the new model. The model lands by
    /// setting `OwnedAgent::desired_model` before invalidation; the requeued
    /// turn re-creates the session and re-applies `desired_model`. Runtime-only
    /// — never persisted, gone on restart/respawn.
    ///
    /// Carries `(model_id, request_id)`: the opaque per-pick `request_id`
    /// originates in the Desktop ModelPicker and is echoed on every
    /// `control_result` frame so a replayed result cannot settle a later pick.
    SwitchModel {
        model_id: String,
        request_id: Option<String>,
    },
}

/// Goose-native non-cancelling steer request, sent from the main loop to an
/// in-flight prompt task's read loop via a capacity-1 mpsc channel.
///
/// The read loop owns the `AcpClient`'s reader/writer for the duration of the
/// turn, so we cannot drive a steer write from the main thread directly. The
/// main loop carries the steer prompt body (already framed by
/// `queue::native_steer_framing()` + `queue::format_event_block`); the read
/// loop completes `sessionId` (lexical) and `expectedRunId`
/// (`AcpClient::active_run_id` at write time) when it actually emits the
/// JSON-RPC request. The main loop awaits a `SteerAck` on the `ack_tx`
/// oneshot.
///
/// ## Why the read loop fills params, not the main loop
///
/// `expectedRunId` is a *moving target*: the read loop updates
/// `self.active_run_id` as goose emits `session/update` notifications, and
/// the steer is rejected if the supplied id doesn't match the *current* run.
/// A snapshot taken at dispatch (or at mode-gate time) can be stale by the
/// time the read loop actually writes the steer line. Filling params at
/// write time uses the freshest possible run id and is correct-by-
/// construction on the one field whose freshness the protocol checks.
/// `sessionId` is in lexical scope inside the read loop's caller
/// (`session_prompt_blocks_with_idle_timeout`), so no plumbing is required
/// for that — only a function parameter pass-through.
///
/// If `active_run_id` is `None` at write time (no `session/update` seen yet
/// — e.g. agents that never emit run-id metadata), the goose-native method
/// cannot form a valid `expectedRunId`, and the read loop falls back to the
/// cross-adapter `_session/steering` method when the agent advertised
/// `_meta.steering.supported` at `initialize`. That method takes no run id, so
/// no freshness concern applies to it. When neither transport is available the
/// read loop acks [`SteerError::ExpectedRunIdMissing`]. The main loop maps that
/// to the "Err-before-pending" bucket: no withhold/mark was established at
/// `pool::send_steer` time because the request was rejected before any
/// write, so the watcher only needs to release nothing and fall back to the
/// universal `ControlSignal::Steer` cancel+merge path.
pub struct SteerRequest {
    /// Prompt body text blocks. Each entry becomes one `text` content
    /// block in `params.prompt`. Built by the main loop via
    /// `queue::native_steer_framing()` + `queue::format_event_block` so
    /// the wording cannot drift from the cancel+merge fallback path.
    pub prompt_blocks: Vec<String>,
    /// Oneshot for the read loop to report the outcome.
    pub ack_tx: tokio::sync::oneshot::Sender<SteerAck>,
}

/// Why a mid-turn steer failed, on either transport
/// (`_goose/unstable/session/steer` or `_session/steering`).
///
/// String and integer fields are intentionally `Debug`-only — read by
/// `tracing` macros in the main loop's `PoolEvent::SteerAck` arm via
/// `?ack`. The dead-code lint can't see that path because it doesn't
/// trace through `Debug` derives, hence the `#[allow]`.
#[allow(dead_code)]
#[derive(Debug)]
pub enum SteerError {
    /// The agent returned a JSON-RPC error response to the steer request.
    ///
    /// `code` is the JSON-RPC error code:
    /// - `-32601` (`method_not_found`): the agent does not implement the
    ///   steer extension. The main loop should fire the cancel+merge
    ///   fallback so the message still reaches the agent.
    /// - Any other code: the write landed and the agent rejected it at the
    ///   application level (e.g. wrong run id). Release the withheld event
    ///   for normal dispatch; do NOT fire the fallback — the turn is still
    ///   running or just ended.
    AgentError { code: i64, message: String },
    /// Transport-level failure: write error, read EOF, JSON-RPC framing
    /// violation, etc. For read-loop (post-admission) failures the string
    /// carries the underlying `AcpError`'s display. For admission refusals
    /// returned by [`AgentPool::send_steer`] it instead carries the fixed
    /// [`SteerAdmissionReason`] label so callers can log a structured
    /// reason without dumping request content.
    Transport(String),
    /// At steer-write time neither steer transport was available: no
    /// `expectedRunId` (`AcpClient::active_run_id` was `None`, so the
    /// goose-native method could not be formed) and the agent did not
    /// advertise the cross-adapter `_session/steering` extension. The read
    /// loop drops the request without writing anything; the main loop should
    /// release any withheld event and fall back to the universal cancel+merge
    /// `ControlSignal::Steer` path. This is in the same "Err-before-pending"
    /// bucket as `Transport` write failures: no in-process state was
    /// established, so no in-process cleanup is needed.
    ExpectedRunIdMissing,
    /// A `_session/steering` request returned a JSON-RPC *success* whose
    /// `outcome` was not one of the two recognized delivery outcomes
    /// (`injected`, `startedNewTurn`) — including `failed` (codex-acp) and a
    /// missing `outcome` entirely. `outcome` carries what the agent actually
    /// reported, for logs.
    ///
    /// The steer did NOT land, so the main loop must release the withheld
    /// event and fire the cancel+merge fallback — exactly like a write that
    /// never happened. Treating an unrecognized success as delivery would
    /// drop the user's message: codex-acp answers unrecognized extension
    /// methods with a bare `{}` success rather than `-32601`.
    OutcomeRejected { outcome: String },
    /// The read loop never got to dispatch the steer because the prompt
    /// completed first. Delivery state for the underlying message is
    /// unknown after prompt completion — the main loop must treat this as
    /// "release the withheld event so normal dispatch handles it" with no
    /// claims that the agent did or did not incorporate it.
    ///
    /// Returned synchronously by `send_steer` when no task is in flight
    /// for the channel. Never sent through the ack channel — the ack
    /// watcher is only spawned on `send_steer` success.
    PromptCompleted,
}

/// Fixed-vocabulary reason the stock admission owner
/// ([`AgentPool::send_steer`]) refused a native-steer request before any
/// wire write was attempted.
///
/// These are structured diagnostic labels only — never request content,
/// agent output, or tokens. They classify *admission* (getting the request
/// into the in-flight read loop's capacity-1 steer mailbox) and are
/// deliberately distinct from post-admission failures: a steer that was
/// admitted and then failed at the wire keeps [`SteerError::Transport`]
/// carrying the underlying `AcpError` display, and `AgentError` /
/// `ExpectedRunIdMissing` / `OutcomeRejected` keep their own variants (see
/// [`SteerError::admission_reason`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SteerAdmissionReason {
    /// No in-flight task owns the scope. Returned as
    /// [`SteerError::PromptCompleted`], which keeps its distinct
    /// release-and-normal-dispatch semantics — a separate branch, not a
    /// transport refusal.
    TaskAbsent,
    /// The in-flight task has no `steer_tx` sender installed.
    SenderAbsent,
    /// The capacity-1 steer mailbox already holds one in-flight steer.
    MailboxFull,
    /// The read loop's steer receiver has been torn down.
    MailboxClosed,
}

impl SteerAdmissionReason {
    /// Fixed, greppable label. Carried in the admission refusal's
    /// [`SteerError::Transport`] string and in the main loop's fallback
    /// log `reason` field; never contains request content.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::TaskAbsent => "task_absent",
            Self::SenderAbsent => "sender_absent",
            Self::MailboxFull => "mailbox_full",
            Self::MailboxClosed => "mailbox_closed",
        }
    }

    /// Wrap the reason as the transport-refusal error `send_steer` returns,
    /// preserving the historical `Err(SteerError::Transport(_))` return
    /// contract for these branches.
    fn transport_refusal(self) -> SteerError {
        SteerError::Transport(self.as_str().to_owned())
    }
}

impl SteerError {
    /// Structured admission-refusal classification for errors produced by
    /// the stock admission owner, [`AgentPool::send_steer`]. Returns `None`
    /// for every post-admission error — ack-native steer write failures
    /// (`Transport` carrying an `AcpError` display), `AgentError`,
    /// `ExpectedRunIdMissing`, and `OutcomeRejected` — so admission
    /// refusals are never conflated with wire failures. The fixed labels
    /// mirror [`SteerAdmissionReason::as_str`] and are pinned together by
    /// unit tests.
    pub fn admission_reason(&self) -> Option<SteerAdmissionReason> {
        match self {
            Self::PromptCompleted => Some(SteerAdmissionReason::TaskAbsent),
            Self::Transport(msg) => match msg.as_str() {
                "sender_absent" => Some(SteerAdmissionReason::SenderAbsent),
                "mailbox_full" => Some(SteerAdmissionReason::MailboxFull),
                "mailbox_closed" => Some(SteerAdmissionReason::MailboxClosed),
                // Any other Transport string is a post-admission wire
                // failure (an AcpError display from the read loop), not an
                // admission refusal.
                _ => None,
            },
            _ => None,
        }
    }
}

/// Outcome of a mid-turn steer, sent from the read loop back to the
/// main loop's ack watcher.
#[derive(Debug)]
pub enum SteerAck {
    /// The agent returned a successful response to the steer request.
    /// The main loop must drop the withheld event (`remove_event`) — it
    /// has been delivered via the non-cancelling path.
    Success { session_id: String },
    /// The steer was attempted but failed. Delivery state for the
    /// underlying message is unknown after prompt completion; the main
    /// loop must release the withheld event and fall back to the
    /// universal `Steer` cancel+merge path so the message still reaches
    /// the agent.
    Err(SteerError),
    /// The prompt completed before the read loop selected the steer arm.
    /// Treated as a benign no-op: release the withheld event for normal
    /// dispatch. Do not fire the fallback `Steer` signal — there is no
    /// in-flight turn to signal, and normal dispatch handles delivery.
    PromptCompletedNeutral,
}

/// Whether a turn was cut by the idle clock or the hard wall-clock cap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeoutKind {
    /// No ACP wire activity for `idle_timeout` seconds.
    Idle,
    /// Turn ran for `max_turn_duration` seconds of wall-clock time.
    /// `recently_active` is true when the agent produced output within
    /// `RECENT_ACTIVITY_WINDOW` of the hard-cap firing.
    Hard { recently_active: bool },
}

/// Outcome of a prompt task.
#[allow(dead_code)]
pub enum PromptOutcome {
    Ok(StopReason),
    Error(AcpError),
    /// Local relay state could not establish project authority. The ACP
    /// process is healthy; preserve the batch for bounded retry.
    ProjectContextIndeterminate(String),
    AgentExited,
    Timeout(TimeoutKind),
    /// Intentional cancel via `!cancel` command or interrupt mode.
    /// Agent is healthy — no respawn, no retry penalty.
    Cancelled,
    /// The agent did not stop within `grace` after `session/cancel` was sent
    /// for a control-signal cancellation (steer fallback, interrupt, or
    /// explicit stop). Distinct from [`TimeoutKind::Hard`]: this is a bounded
    /// cleanup deadline, not the turn's configured max-turn wall clock, so it
    /// must never be reported or dead-lettered as a hard-cap breach. The
    /// agent process is uncertain — treated as poisoned and respawned, same
    /// as a hard timeout, but the triggering batch's fate follows the
    /// `CancelReason` on the batch (steer/interrupt requeue, explicit cancel
    /// drops) rather than the hard-cap's unconditional dead-letter.
    CancelDrainTimeout(Duration),
}

/// Immutable config subset shared (via `Arc`) by all spawned prompt tasks.
///
/// Built once from `Config` at startup. Avoids cloning the full config
/// into every task.
/// Shared channel-metadata resolver for startup-known and dynamically joined channels.
///
/// Successful lazy lookups are cached for fail-closed classification and as a
/// fallback during relay degradation. Prompt turns refresh metadata through
/// [`ChannelInfoResolver::resolve`] so edits reach a running harness. Unknown
/// metadata is never cached as a non-DM: callers can fail closed and a later
/// event retries resolution.
#[derive(Debug, Clone)]
struct CachedProjectInfo {
    fetched_at: std::time::Instant,
    value: Option<PromptProjectInfo>,
}

#[derive(Debug)]
pub(crate) struct ProjectLookupError(String);

const PROJECT_INFO_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(30);

#[derive(Debug, Clone)]
pub struct ChannelInfoResolver {
    cache: std::sync::Arc<std::sync::RwLock<std::collections::HashMap<Uuid, PromptChannelInfo>>>,
    projects: std::sync::Arc<std::sync::RwLock<std::collections::HashMap<Uuid, CachedProjectInfo>>>,
    rest_client: RestClient,
}

impl ChannelInfoResolver {
    pub fn new(
        startup: std::collections::HashMap<Uuid, ChannelInfo>,
        rest_client: RestClient,
    ) -> Self {
        let cache = startup
            .into_iter()
            .filter_map(|(id, info)| {
                (info.channel_type != "unknown").then_some((
                    id,
                    PromptChannelInfo {
                        name: info.name,
                        channel_type: info.channel_type,
                        description: info.description,
                        project: None,
                    },
                ))
            })
            .collect();
        Self {
            cache: std::sync::Arc::new(std::sync::RwLock::new(cache)),
            projects: std::sync::Arc::new(std::sync::RwLock::new(std::collections::HashMap::new())),
            rest_client,
        }
    }

    /// The channel's type (`"dm"`, `"stream"`, ...) if its metadata is
    /// already known, without fetching it.
    pub fn cached_channel_type(&self, channel_id: Uuid) -> Option<String> {
        self.cache
            .read()
            .ok()?
            .get(&channel_id)
            .map(|info| info.channel_type.clone())
    }

    pub async fn resolve_channel_metadata(&self, channel_id: Uuid) -> Option<PromptChannelInfo> {
        if let Some(info) = self
            .cache
            .read()
            .ok()
            .and_then(|cache| cache.get(&channel_id).cloned())
        {
            return Some(info);
        }
        let info = fetch_channel_info(channel_id, &self.rest_client).await?;
        if let Ok(mut cache) = self.cache.write() {
            cache.insert(channel_id, info.clone());
        }
        Some(info)
    }

    /// Resolve channel context for a prompt turn.
    ///
    /// Prompt-visible metadata is refreshed on every turn rather than served
    /// indefinitely from startup discovery. Channel descriptions and names can
    /// be edited while the harness is running; the next prompt must use the
    /// relay's current kind-39000 event. On a transient refresh failure, retain
    /// the last known metadata so an otherwise healthy turn can still proceed.
    pub async fn resolve(
        &self,
        channel_id: Uuid,
    ) -> Result<Option<PromptChannelInfo>, ProjectLookupError> {
        let cached = self
            .cache
            .read()
            .ok()
            .and_then(|cache| cache.get(&channel_id).cloned());
        // A cached value makes this a refresh, not first-time discovery: use
        // one bounded attempt so relay degradation cannot add the full retry
        // window to every prompt. Unknown channels still use the retrying lazy
        // fetch below because callers must fail closed without metadata.
        let refreshed = if cached.is_some() {
            fetch_channel_info_once(channel_id, &self.rest_client).await
        } else {
            fetch_channel_info(channel_id, &self.rest_client).await
        };
        let mut info = match refreshed {
            Some(fresh) => {
                if let Ok(mut cache) = self.cache.write() {
                    cache.insert(channel_id, fresh.clone());
                }
                fresh
            }
            None => match cached {
                Some(cached) => cached,
                None => return Ok(None),
            },
        };
        info.project = self.lookup_project(channel_id).await?;
        Ok(Some(info))
    }

    async fn lookup_project(
        &self,
        channel_id: Uuid,
    ) -> Result<Option<PromptProjectInfo>, ProjectLookupError> {
        let cached = self
            .projects
            .read()
            .ok()
            .and_then(|cache| cache.get(&channel_id).cloned());
        if let Some(fresh) = cached
            .as_ref()
            .filter(|cached| cached.fetched_at.elapsed() < PROJECT_INFO_CACHE_TTL)
        {
            return Ok(fresh.value.clone());
        }
        let fetched = match fetch_project_home_for_channel(channel_id, &self.rest_client).await {
            Ok(fetched) => fetched,
            Err(error) => {
                if let Some(project) = cached.and_then(|stale| stale.value) {
                    tracing::warn!(
                        channel_id = %channel_id,
                        "project context refresh failed; retaining stale project: {}",
                        error.0
                    );
                    return Ok(Some(project));
                }
                return Err(error);
            }
        };
        if let Ok(mut cache) = self.projects.write() {
            cache.insert(
                channel_id,
                CachedProjectInfo {
                    fetched_at: std::time::Instant::now(),
                    value: fetched.clone(),
                },
            );
        }
        Ok(fetched)
    }
}

pub struct PromptContext {
    pub mcp_servers: Vec<McpServer>,
    pub initial_message: Option<String>,
    pub idle_timeout: Duration,
    pub max_turn_duration: Duration,
    /// Interval between per-turn `turn_liveness` observer pings. `Duration::ZERO`
    /// disables emission. This is the desktop crash-backstop signal — distinct
    /// from `heartbeat_prompt` (agent self-prompting).
    pub turn_liveness_interval: Duration,
    pub dedup_mode: DedupMode,
    pub system_prompt: Option<String>,
    /// Sanitized agent name used to compose `_meta.sessionTitle` on session/new.
    /// Channel sessions add the channel name; thread sessions also add the root
    /// ID prefix. Never part of the prompt.
    pub session_title: Option<String>,
    pub team_instructions: Option<String>,
    pub heartbeat_prompt: Option<String>,
    /// Base instructions with the configured policy's Session Model appended,
    /// assembled once and shared by modern and legacy ACP standing context.
    /// `None` when `--no-base-prompt` was passed.
    pub base_prompt: Option<String>,
    pub cwd: String,
    /// REST client for pre-prompt context fetches (thread/DM history).
    pub rest_client: RestClient,
    /// Shared channel metadata for startup-known and dynamically joined channels.
    pub channel_info: ChannelInfoResolver,
    /// Max messages to include in thread/DM context. 0 = disabled.
    pub context_message_limit: u32,
    /// Max messages to include for a plain channel mention. 0 = disabled.
    /// Its own knob — a channel window is built from nothing, a thread is
    /// already scoped.
    pub channel_context_message_limit: u32,
    /// Max turns per session before proactive rotation. 0 = disabled.
    pub max_turns_per_session: u32,
    /// Permission mode to apply after session creation. `Default` = skip.
    pub permission_mode: PermissionMode,
    /// Agent identity — used to derive the NIP-AE conversation key at
    /// session creation for core injection.
    pub agent_keys: nostr::Keys,
    /// Owner pubkey (hex), if resolved at startup. When unset, NIP-AE core
    /// injection is skipped entirely (no owner = no `(agent, owner)` pair).
    pub agent_owner_pubkey: Option<nostr::PublicKey>,
    /// Whether NIP-AE agent core memory injection is enabled. When false,
    /// the per-session core engram fetch is skipped and `core_sections`
    /// remains empty for every channel, so `format_prompt` renders no
    /// `<core-memory>` section. On by default; disabled via
    /// `--no-memory` / `BUZZ_ACP_NO_MEMORY`.
    pub memory_enabled: bool,
    /// Harness identity string for NIP-AM `harness` field. Derived from the
    /// configured `agent_command` at startup (e.g. `"goose"`, `"buzz-agent"`).
    pub harness_name: String,
    /// Relay URL this harness is connected to. Rides in observer payloads that
    /// the desktop keys per (agent, relay) pair, e.g. `session_config_captured`,
    /// mirroring the `managed_agent_runtime_lifecycle` frames.
    pub relay_url: String,
}

impl AgentPool {
    /// Create a pool from pre-indexed slots (may contain None for failed startups).
    ///
    /// Slot positions are preserved so that `agent.index` always matches the
    /// index into `self.agents`. Use this instead of `new()` when the startup
    /// loop skips failed agents — `new()` would pack agents densely and break
    /// the index invariant.
    pub fn from_slots(slots: Vec<Option<OwnedAgent>>) -> Self {
        #[expect(
            clippy::disallowed_methods,
            reason = "at most one result per agent slot is in flight"
        )]
        let (result_tx, result_rx) = mpsc::unbounded_channel();
        Self {
            agents: slots,
            result_tx,
            result_rx,
            join_set: JoinSet::new(),
            task_map: HashMap::new(),
            session_owners: HashMap::new(),
            next_scope_owner_generation: 1,
            held_since: HashMap::new(),
            facts_changed_at: HashMap::new(),
            canvas_changed_at: HashMap::new(),
        }
    }

    /// Record `agent_index` as the newest owner of `scope`, returning the
    /// generation that the caller must install on the checked-out worker.
    /// Returning workers are accepted only while this exact
    /// `(worker, generation)` pair remains authoritative.
    pub fn record_scope_owner(&mut self, scope: SessionScope, agent_index: usize) -> u64 {
        let generation = self.next_scope_owner_generation;
        self.next_scope_owner_generation = self.next_scope_owner_generation.wrapping_add(1);
        if self.next_scope_owner_generation == 0 {
            // Preserve zero as an unassigned sentinel. Reaching this requires
            // 2^64 dispatches in one process, but resetting safely is cheap:
            // every previously tagged session becomes stale on return/claim.
            self.next_scope_owner_generation = 1;
            self.session_owners.clear();
        }
        self.session_owners.insert(
            scope,
            SessionOwner {
                agent_index,
                generation,
            },
        );
        generation
    }

    /// True when this scope should be **held** (left queued) rather than
    /// dispatched to a fresh worker, because the worker that owns its provider
    /// session is currently checked out (busy on another turn).
    ///
    /// Only holds when no idle worker already holds the session
    /// ([`has_session_for`](Self::has_session_for) is false): if an idle owner
    /// exists, [`try_claim`](Self::try_claim) reuses it directly. Holding waits
    /// for the busy owner to return so its exact session (and tool/turn
    /// context) is reused, instead of forking a second session for the thread.
    pub fn should_hold_for_busy_owner(&self, scope: &SessionScope) -> bool {
        if self.has_session_for(scope) {
            return false;
        }
        match self.session_owners.get(scope) {
            Some(owner) => self
                .task_map
                .values()
                .any(|m| m.agent_index == owner.agent_index),
            None => false,
        }
    }

    /// Decide whether to hold `scope`'s batch for its busy session owner, fork it
    /// after a bounded hold, or dispatch immediately. Stamps the first-held time
    /// so the bounded window survives across dispatch cycles; `now` and
    /// `timeout` are injected for testability. An expired
    /// stamp remains sticky until [`clear_hold`](Self::clear_hold) confirms a
    /// worker was successfully claimed, so pool exhaustion cannot restart the
    /// bounded window.
    ///
    /// Gated on the scope variant, not the session policy: `Conversation` scopes
    /// (channel-policy channels and all DMs) never hold — a busy owner there means
    /// fork onto another idle worker, the pre-thread-sessions behavior. Only
    /// `Thread` scopes hold, so a momentarily busy owner does not cause a
    /// duplicate provider session for the same thread.
    pub fn hold_decision(
        &mut self,
        scope: &SessionScope,
        now: tokio::time::Instant,
        timeout: Duration,
    ) -> HoldDecision {
        if !scope.is_thread() || !self.should_hold_for_busy_owner(scope) {
            self.held_since.remove(scope);
            return HoldDecision::Dispatch;
        }
        let owner_index = self
            .session_owners
            .get(scope)
            .map(|owner| owner.agent_index)
            .unwrap_or_default();
        let first = *self.held_since.entry(scope.clone()).or_insert(now);
        let held_for = now.saturating_duration_since(first);
        if held_for >= timeout {
            HoldDecision::ForkAfterHold {
                held_for,
                owner_index,
            }
        } else {
            HoldDecision::Hold {
                held_for,
                owner_index,
            }
        }
    }

    /// Try to claim an idle agent for the given session scope (or heartbeat if
    /// `None`).
    ///
    /// Pass 1: prefer an agent that already has a session for this exact scope
    /// (thread affinity — repeated activity in a thread reuses that thread's
    /// provider session).
    /// Pass 2: any idle agent.
    ///
    /// Returns `None` if all agents are checked out.
    pub fn try_claim(&mut self, scope: Option<&SessionScope>) -> Option<OwnedAgent> {
        // Pass 1: prefer agent with existing session for this scope.
        if let Some(scope) = scope {
            let idx = self.agents.iter().position(|slot| {
                slot.as_ref()
                    .map(|a| self.agent_owns_scope(a, scope))
                    .unwrap_or(false)
            });
            if let Some(i) = idx {
                return self.agents[i].take();
            }
        }

        // Pass 2: first idle agent.
        let idx = self.agents.iter().position(|slot| slot.is_some());
        idx.map(|i| self.agents[i].take().unwrap())
    }

    /// Return an agent to its slot after a task completes.
    pub fn return_agent(&mut self, mut agent: OwnedAgent) {
        let stale_scopes: Vec<SessionScope> = agent
            .state
            .sessions
            .keys()
            .filter(|scope| !self.agent_owns_scope(&agent, scope))
            .cloned()
            .collect();
        for scope in stale_scopes {
            tracing::info!(
                agent = agent.index,
                scope = %scope.telemetry_label(),
                "discarding stale session after ownership changed"
            );
            agent.state.invalidate_scope(&scope);
        }
        let live_scopes: HashSet<SessionScope> = agent.state.sessions.keys().cloned().collect();
        agent
            .state
            .scope_owner_generations
            .retain(|scope, _| live_scopes.contains(scope));
        agent
            .state
            .catch_up_changes(&self.facts_changed_at, &self.canvas_changed_at);
        let idx = agent.index;
        if self.agents[idx].is_some() {
            // This is a bug: two tasks returned the same agent index. Log it
            // loudly so it shows up in production logs, then overwrite — the
            // alternative (dropping the incoming agent) would permanently leak
            // the slot.
            tracing::error!(
                idx,
                "BUG: return_agent called for slot {idx} which is already occupied — overwriting"
            );
        }
        self.agents[idx] = Some(agent);
    }

    /// Whether any agent is currently idle (sitting in its slot).
    pub fn any_idle(&self) -> bool {
        self.agents.iter().any(|slot| slot.is_some())
    }

    /// Confirm that pending work for `scope` successfully claimed a worker.
    ///
    /// In particular, an expired busy-owner hold must not be consumed until
    /// this point: `try_claim` can fail while every worker remains checked out.
    pub(crate) fn clear_hold(&mut self, scope: &SessionScope) {
        self.held_since.remove(scope);
    }

    /// Remove derived hold stamps for scopes that no longer have pending work.
    pub(crate) fn retain_held_scopes(
        &mut self,
        mut has_pending_work: impl FnMut(&SessionScope) -> bool,
    ) {
        self.held_since.retain(|scope, _| has_pending_work(scope));
    }

    /// Whether any idle agent already has a session for `scope`.
    /// Used to compute `affinity_hit` before calling `try_claim`.
    pub fn has_session_for(&self, scope: &SessionScope) -> bool {
        self.agents.iter().any(|slot| {
            slot.as_ref()
                .map(|a| self.agent_owns_scope(a, scope))
                .unwrap_or(false)
        })
    }

    fn agent_owns_scope(&self, agent: &OwnedAgent, scope: &SessionScope) -> bool {
        let Some(owner) = self.session_owners.get(scope) else {
            return false;
        };
        owner.agent_index == agent.index
            && agent.state.scope_owner_generations.get(scope) == Some(&owner.generation)
            && agent.state.sessions.contains_key(scope)
    }

    /// Earliest scheduled wake for a currently held scope that can claim a
    /// worker. A worker return wakes the main loop independently, so arming an
    /// already-expired timer while every slot is checked out would only spin.
    pub(crate) fn next_hold_deadline(&self, timeout: Duration) -> Option<tokio::time::Instant> {
        if !self.any_idle() {
            return None;
        }
        self.held_since
            .values()
            .map(|held_since| *held_since + timeout)
            .min()
    }

    /// Sleep until a held scope's scheduled wake, or remain pending when no
    /// scope is held. This is the future polled directly by the main
    /// `select!`, kept here so paused-time tests exercise the production seam.
    pub(crate) async fn wait_for_hold_deadline(deadline: Option<tokio::time::Instant>) {
        match deadline {
            Some(deadline) => tokio::time::sleep_until(deadline).await,
            None => std::future::pending().await,
        }
    }

    /// Count of agents that are alive: idle OR checked out (have a task_map entry).
    ///
    /// Used to detect when all agents have exited so the caller can respawn.
    pub fn live_count(&self) -> usize {
        let idle = self.agents.iter().filter(|s| s.is_some()).count();
        let checked_out = self.task_map.len();
        idle + checked_out
    }

    pub fn task_map(&self) -> &HashMap<tokio::task::Id, TaskMeta> {
        &self.task_map
    }

    pub fn task_map_mut(&mut self) -> &mut HashMap<tokio::task::Id, TaskMeta> {
        &mut self.task_map
    }

    /// Whether a first-held stamp is currently recorded for `scope`. Test seam
    /// for [`hold_decision`](Self::hold_decision) callers outside this module.
    #[cfg(test)]
    pub(crate) fn held_since_contains(&self, scope: &SessionScope) -> bool {
        self.held_since.contains_key(scope)
    }

    /// Try to send a goose-native steer request to the in-flight task for
    /// `channel_id`.
    ///
    /// Returns `Ok(())` if the request was accepted by the read loop's
    /// receiver (capacity-1 mpsc; one slot is the single in-flight steer
    /// write). Returns `Err(SteerError::Transport(_))` on `Full`/`Closed`
    /// (already-in-flight write, or read loop torn down); the `Transport`
    /// string is the fixed [`SteerAdmissionReason`] label
    /// (`sender_absent`/`mailbox_full`/`mailbox_closed`), never request
    /// content. Callers must fall back to the universal
    /// `ControlSignal::Steer` cancel+merge path on `Err`.
    ///
    /// This does **not** spawn the ack watcher — the caller owns the
    /// oneshot `ack_tx` inside `SteerRequest` and is responsible for
    /// awaiting it and applying the locked Success / Err / PromptCompletedNeutral
    /// semantics. Caller is also responsible for the synchronous
    /// `queue.mark_native_steer_pending(...)` *before* spawning the
    /// watcher, to close the result-vs-ack race.
    ///
    /// Returns `Err(SteerError::PromptCompleted)` if no task is in flight
    /// for `channel_id` (the prompt completed between the mode-gate check
    /// and this call, or the channel was never in flight). This is
    /// semantically a soft no-op — the caller should release any withheld
    /// event and let normal dispatch handle delivery.
    pub fn send_steer(
        &mut self,
        scope: &SessionScope,
        request: SteerRequest,
    ) -> Result<(), SteerError> {
        let meta = self
            .task_map
            .values_mut()
            .find(|m| m.scope.as_ref() == Some(scope))
            .ok_or(SteerError::PromptCompleted)?;
        let tx = meta
            .steer_tx
            .as_ref()
            .ok_or_else(|| SteerAdmissionReason::SenderAbsent.transport_refusal())?;
        match tx.try_send(request) {
            Ok(()) => Ok(()),
            // Capacity-1 mailbox already holds one in-flight steer write.
            // The refused request (including its oneshot ack) comes back
            // inside the error and is dropped here, exactly as before.
            Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
                Err(SteerAdmissionReason::MailboxFull.transport_refusal())
            }
            // Read loop receiver torn down before this request arrived.
            Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                Err(SteerAdmissionReason::MailboxClosed.transport_refusal())
            }
        }
    }

    /// Durably associate a successful steer with the exact ACP session that
    /// accepted it. Acks may arrive before or after the prompt result: while
    /// the task is in flight we stage the delivery in `TaskMeta`; after return
    /// we write directly to the idle agent's matching live-session ledger.
    pub fn record_successful_steer(
        &mut self,
        scope: &SessionScope,
        event_id: String,
        session_id: String,
    ) -> bool {
        if let Some(meta) = self
            .task_map
            .values_mut()
            .find(|meta| meta.scope.as_ref() == Some(scope))
        {
            meta.successful_steer_deliveries
                .insert(SuccessfulSteerDelivery {
                    event_id,
                    session_id,
                });
            return true;
        }

        let Some(agent) = self.agents.iter_mut().flatten().find(|agent| {
            agent.state.sessions.get(scope).map(String::as_str) == Some(session_id.as_str())
        }) else {
            return false;
        };
        agent
            .state
            .mark_scope_delivery_success(scope.clone(), false, [event_id], []);
        true
    }

    pub fn result_tx(&self) -> mpsc::UnboundedSender<PromptResult> {
        self.result_tx.clone()
    }

    /// Split-borrow: returns mutable refs to `result_rx` and `join_set`
    /// simultaneously. This lets callers poll both in a single `select!`
    /// without a double-borrow error on `&mut AgentPool`.
    pub fn rx_and_join_set(
        &mut self,
    ) -> (&mut mpsc::UnboundedReceiver<PromptResult>, &mut JoinSet<()>) {
        (&mut self.result_rx, &mut self.join_set)
    }

    /// Non-blocking drain of the result channel. Used during shutdown to
    /// collect agents that completed while join_set was being drained.
    pub fn result_rx_try_recv(&mut self) -> Result<PromptResult, mpsc::error::TryRecvError> {
        self.result_rx.try_recv()
    }

    /// Check whether a slot is alive: either idle in the pool or checked out
    /// for an in-flight task. Returns `false` only when the slot is truly
    /// empty and available for refill.
    pub fn slot_alive(&self, index: usize) -> bool {
        let idle = self.agents.get(index).is_some_and(|s| s.is_some());
        if idle {
            return true;
        }
        // Check if the agent is checked out (in-flight on a task).
        self.task_map.values().any(|m| m.agent_index == index)
    }

    pub fn agents_mut(&mut self) -> &mut Vec<Option<OwnedAgent>> {
        &mut self.agents
    }

    /// Remove the session for `channel_id` from all idle agents.
    ///
    /// Called when the agent is removed from a channel — stale sessions
    /// should not be reused. Checked-out agents (in-flight) are not
    /// modified; their sessions will fail naturally on the next prompt
    /// if the relay rejects the request.
    ///
    /// Returns the number of sessions invalidated.
    pub fn invalidate_channel_sessions(&mut self, channel_id: Uuid) -> usize {
        let mut count = 0;
        for slot in &mut self.agents {
            if let Some(agent) = slot.as_mut() {
                // Channel-wide: clears every child thread scope for the channel.
                count += agent.state.invalidate_channel(&channel_id);
            }
        }
        // Drop every scope-owner entry for this channel so the directory does
        // not grow without bound and cannot strand a held batch behind a stale
        // owner after the channel's sessions are gone.
        self.session_owners
            .retain(|scope, _| scope.channel_id() != channel_id);
        // Prune held-since stamps for the same channel so an expiring hold cannot
        // reference a scope whose sessions are gone.
        self.held_since
            .retain(|scope, _| scope.channel_id() != channel_id);
        count
    }

    /// Invalidate the session for one exact scope across every worker, and drop
    /// its scope-owner entry. The scope-precise counterpart of
    /// [`invalidate_channel_sessions`](Self::invalidate_channel_sessions): under
    /// thread policy an idle `!rotate` in thread A must rotate only thread A's
    /// session, leaving sibling threads in the same channel untouched. Under the
    /// default channel policy the scope is `Conversation(channel_id)` — the sole
    /// scope for the channel — so this matches the channel-wide behavior.
    /// Returns the number of workers that held a session for the scope.
    pub fn invalidate_scope_session(&mut self, scope: &SessionScope) -> usize {
        let mut count = 0;
        for slot in &mut self.agents {
            if let Some(agent) = slot.as_mut() {
                if agent.state.invalidate_scope(scope) {
                    count += 1;
                }
            }
        }
        self.session_owners.remove(scope);
        self.held_since.remove(scope);
        count
    }

    /// Whether a channel-only control could name more than one session scope.
    ///
    /// Include idle and checked-out sessions, not just active turns: selecting
    /// the first worker for an idle model switch is equally ambiguous. Stale
    /// ownership entries may conservatively reject a control until reconciled.
    pub fn channel_control_is_ambiguous(&self, channel_id: Uuid) -> bool {
        let mut scopes = self
            .session_owners
            .keys()
            .chain(
                self.agents
                    .iter()
                    .flatten()
                    .flat_map(|a| a.state.sessions.keys()),
            )
            .chain(self.task_map.values().filter_map(|m| m.scope.as_ref()))
            // LOCAL DIVERGENCE: a Files chat's session is never what a
            // channel-only control names (files_chat.rs).
            .filter(|scope| scope.channel_id() == channel_id && !crate::files_chat::is_chat(scope));
        let Some(first) = scopes.next() else {
            return false;
        };
        scopes.any(|scope| scope != first)
    }

    /// Mark a channel's facts as changed on every agent holding a live session
    /// for it, so each carries the replacement into its next turn.
    ///
    /// Returns the number of sessions flagged.
    pub fn mark_facts_changed(&mut self, channel_id: Uuid) -> usize {
        self.facts_changed_at.insert(channel_id, Instant::now());
        let mut count = 0;
        for slot in &mut self.agents {
            if let Some(agent) = slot.as_mut() {
                if agent.state.mark_facts_changed(&channel_id) {
                    count += 1;
                }
            }
        }
        count
    }

    /// Mark a channel's canvas as changed on every agent holding a live session
    /// for it, so each carries the notice into its next turn.
    ///
    /// Returns the number of sessions flagged.
    pub fn mark_canvas_changed(&mut self, channel_id: Uuid) -> usize {
        self.canvas_changed_at.insert(channel_id, Instant::now());
        let mut count = 0;
        for slot in &mut self.agents {
            if let Some(agent) = slot.as_mut() {
                if agent.state.mark_canvas_changed(&channel_id) {
                    count += 1;
                }
            }
        }
        count
    }

    /// Idle-path model switch: set `desired_model` on the idle agent for
    /// `channel_id` and invalidate its exact session scope so the next turn
    /// re-creates that session under the new model.
    ///
    /// Pre-cancel guard: the desired model is validated against the agent's
    /// cached catalog *before* the session is invalidated, so an unsupported
    /// pick is rejected without disturbing the existing session.
    ///
    /// Returns [`IdleSwitchResult`] describing what happened. The model does not
    /// take effect — and the panel does not reflect it — until the agent next
    /// runs a turn (no live session exists to re-emit `session_config_captured`
    /// from an idle agent). This lag is intentional: faking the emit would
    /// surface an override the session has not actually applied.
    pub fn switch_idle_agent_model(
        &mut self,
        channel_id: Uuid,
        model_id: &str,
        request_id: Option<String>,
    ) -> IdleSwitchResult {
        if self.channel_control_is_ambiguous(channel_id) {
            return IdleSwitchResult::AmbiguousTarget;
        }
        let Some((agent_index, scope)) =
            self.agents.iter().enumerate().find_map(|(index, slot)| {
                slot.as_ref().and_then(|agent| {
                    agent
                        .state
                        .sessions
                        .keys()
                        // LOCAL DIVERGENCE: not a Files chat's (files_chat.rs).
                        .find(|scope| {
                            scope.channel_id() == channel_id && !crate::files_chat::is_chat(scope)
                        })
                        .cloned()
                        .map(|scope| (index, scope))
                })
            })
        else {
            return IdleSwitchResult::NoIdleAgent;
        };
        let Some(agent) = self.agents.get_mut(agent_index).and_then(Option::as_mut) else {
            return IdleSwitchResult::NoIdleAgent;
        };

        // Pre-cancel guard against the cached catalog. None = catalog not yet
        // populated (no session ever created); defer validation to apply time.
        if let Some(caps) = agent.model_capabilities.as_ref() {
            if !model_in_catalog(
                &caps.config_options_raw,
                caps.available_models_raw.as_ref(),
                model_id,
            ) {
                return IdleSwitchResult::UnsupportedModel;
            }
        }

        agent.desired_model = Some(model_id.to_string());
        agent.model_overridden = true;
        // Carry the pick's correlator so a deferred-validation miss on the next
        // turn's session creation emits a late frame the Desktop can match.
        agent.desired_model_request_id = request_id;
        agent.state.invalidate_scope(&scope);
        self.session_owners.remove(&scope);
        self.held_since.remove(&scope);
        IdleSwitchResult::Switched
    }
}

/// Outcome of [`AgentPool::hold_decision`] for one queued batch.
#[derive(Debug, PartialEq, Eq)]
pub enum HoldDecision {
    /// Dispatch now: never-hold scope (conversation), idle owner holds the
    /// session, or no busy owner is recorded.
    Dispatch,
    /// Leave queued this cycle: the thread's session owner is busy and the
    /// bounded hold window has not elapsed.
    Hold {
        held_for: Duration,
        owner_index: usize,
    },
    /// Bounded hold expired — dispatch anyway, forking a fresh session on an
    /// idle worker.
    ForkAfterHold {
        held_for: Duration,
        owner_index: usize,
    },
}

/// Outcome of [`AgentPool::switch_idle_agent_model`].
#[derive(Debug, PartialEq, Eq)]
pub enum IdleSwitchResult {
    /// More than one session scope belongs to this channel; nothing changed.
    AmbiguousTarget,
    /// `desired_model` set and the selected session invalidated.
    Switched,
    /// Desired model is not in the agent's cached catalog — pick rejected,
    /// session untouched.
    UnsupportedModel,
    /// No idle agent available (all checked out / none spawned).
    NoIdleAgent,
}

/// Timeout for a single pre-prompt context fetch attempt (thread/DM history).
/// Each call gets this budget; with one retry the total worst-case is
/// 2 × CONTEXT_FETCH_TIMEOUT + CONTEXT_FETCH_RETRY_DELAY ≈ 6.5 s.
const CONTEXT_FETCH_TIMEOUT: Duration = Duration::from_millis(3_000);

/// Short, single-attempt timeout for best-effort exact truncated-thread counts.
const CONTEXT_COUNT_TIMEOUT: Duration = Duration::from_millis(500);

/// Delay between the first failed context fetch and the single retry.
const CONTEXT_FETCH_RETRY_DELAY: Duration = Duration::from_millis(500);

/// Timeout for model-switch requests (`session/set_config_option`, `session/set_model`).
const MODEL_SWITCH_TIMEOUT: Duration = Duration::from_secs(5);

/// Bounded grace window for the post-cancel drain after a control-signal
/// cancellation (steer fallback, interrupt, or explicit stop). This is a
/// cleanup deadline, not the turn's configured max-turn wall clock — see
/// [`AcpClient::cancel_with_cleanup_grace`] and
/// [`classify_control_cancel_failure`].
const CONTROL_CANCEL_GRACE: Duration = Duration::from_secs(5);

/// Timeout for permission-mode requests (`session/set_config_option` with `configId: "mode"`).
const PERMISSION_MODE_TIMEOUT: Duration = Duration::from_secs(5);

/// Bounded window a `Thread` batch waits for its busy session-owner before we
/// stop holding and fork a fresh session on an idle worker. Kept below the 30s
/// maintenance tick so even a silent system re-evaluates a held batch shortly
/// after expiry, versus the max-turn deadline it could starve behind today.
pub(crate) const HOLD_BUSY_OWNER_TIMEOUT: Duration = Duration::from_secs(10);

/// Placeholder [`fetch_channel_info`] substitutes when a channel's metadata
/// event carries no `name` tag. Not a real channel name — consumers that need
/// an identifying name must treat it as absent.
const UNKNOWN_CHANNEL_NAME: &str = "unknown";

/// Channel-derived inputs for a new session — `(is_dm, title_channel)` — from
/// **one** metadata resolve.
///
/// Both new-session consumers need the same lookup: the canvas block skips DMs
/// (and fails closed when the channel type can't be determined), and the
/// session title is qualified with the channel name. Resolving once is
/// load-bearing rather than tidy: [`ChannelInfoResolver`] caches only `Some`,
/// so two calls against an unresolvable channel pay the whole
/// [`fetch_channel_info`] retry sequence twice — two `CONTEXT_FETCH_TIMEOUT`
/// attempts plus `CONTEXT_FETCH_RETRY_DELAY` each, in front of `session/new`,
/// precisely when the relay is already degraded.
///
/// `title_channel` is `None` whenever the channel can't usefully identify the
/// session: an unresolved channel, a DM (no meaningful name), or the literal
/// `"unknown"` that [`fetch_channel_info`] substitutes for a metadata event
/// with no `name` tag. Composing that sentinel would title every unnamed
/// channel identically (`Agent · #unknown`) — reintroducing the collision the
/// suffix exists to remove, while naming a channel something it isn't. The
/// startup cache already refuses `channel_type == "unknown"` for the same
/// reason.
///
/// Renames do not retitle an already-live session. Prompt-turn resolution does
/// refresh channel metadata, so a later session spawn uses the current channel
/// name without requiring a harness restart. An agent rename lands on the next
/// spawn (the desktop restart badge covers it — see `spawn_config_hash`).
async fn resolve_new_session_channel_context(
    channel_info: Option<&PromptChannelInfo>,
) -> (bool, Option<String>, Option<String>) {
    let Some(info) = channel_info else {
        return (true, None, None);
    };
    let is_dm = info.channel_type == "dm";
    let title_channel = (!is_dm && info.name != UNKNOWN_CHANNEL_NAME).then(|| info.name.clone());
    (is_dm, title_channel, Some(info.channel_type.clone()))
}

/// Create a new ACP session via `session_new_full()`, populate model capabilities
/// on the agent (first session only), and apply `desired_model` if set.
///
/// On error from `session_new_full()`, returns the `AcpError` — caller handles
/// error reporting. Model-switch failures are logged and gracefully ignored
/// (the agent proceeds with its default model).
struct NewSessionChannelContext<'a> {
    huddle_instructions: Option<&'a str>,
    canvas: Option<&'a str>,
    facts: Option<&'a str>,
    repositories: Option<&'a str>,
    name: Option<&'a str>,
    scope: Option<&'a SessionScope>,
    channel_type: Option<&'a str>,
}

async fn create_session_and_apply_model(
    agent: &mut OwnedAgent,
    ctx: &PromptContext,
    agent_core: Option<&str>,
    channel: NewSessionChannelContext<'_>,
) -> Result<String, AcpError> {
    // Build base_prompt + system_prompt + agent core + canvas metadata into a
    // single prompt. Standard protocol-v2 agents receive it in `session/new`;
    // Goose receives it through the custom request below. Legacy agents receive
    // the same content as user-message sections via `format_prompt`. Core carries
    // its own `<core-memory>` boundary, and canvas carries its own
    // `<channel-canvas>` boundary; both are appended with a blank-line separator.
    let is_goose = agent.agent_name == "goose";
    let combined_system_prompt = with_facts(
        with_canvas(
            with_repos(
                with_huddle_instructions(
                    with_core(
                        with_team(
                            framed_system_prompt(
                                &ctx.cwd,
                                ctx.base_prompt.as_deref(),
                                ctx.system_prompt.as_deref(),
                            ),
                            ctx.team_instructions.as_deref(),
                        ),
                        agent_core,
                    ),
                    channel.huddle_instructions,
                ),
                channel.repositories,
            ),
            channel.canvas,
        ),
        channel.facts,
    );

    let session_title = ctx.session_title.as_deref().map(|agent_name| {
        compose_scoped_session_title(
            agent_name,
            channel.name,
            channel.scope.and_then(SessionScope::root_event_id),
        )
    });
    let mcp_servers = mcp_servers_with_git_origin(
        &ctx.mcp_servers,
        channel.scope.map(SessionScope::channel_id),
        channel.channel_type,
        ctx.session_title.as_deref(),
    );

    let resp = agent
        .acp
        .session_new_full(
            &ctx.cwd,
            mcp_servers,
            session_new_system_prompt(
                is_goose,
                agent.protocol_version,
                &agent.agent_name,
                combined_system_prompt.as_deref(),
            ),
            session_title.as_deref(),
        )
        .await?;

    if is_goose && agent.goose_system_prompt_supported != Some(false) {
        if let Some(prompt) = combined_system_prompt.as_deref() {
            match agent
                .acp
                .session_set_goose_system_prompt(&resp.session_id, prompt)
                .await
            {
                Ok(_) => agent.goose_system_prompt_supported = Some(true),
                Err(AcpError::AgentError { code: -32601, .. }) => {
                    agent.goose_system_prompt_supported = Some(false);
                    tracing::warn!(
                        target: "pool::session",
                        "Goose does not support its system-prompt extension; using user-message framing"
                    );
                }
                Err(error) => return Err(error),
            }
        }
    }

    // Populate model capabilities on first session creation.
    if agent.model_capabilities.is_none() {
        agent.model_capabilities = Some(AgentModelCapabilities {
            config_options_raw: extract_model_config_options(&resp.raw),
            available_models_raw: extract_model_state(&resp.raw),
            thought_level_config_id: extract_thought_level_config_id(&resp.raw),
        });
    }

    // Apply desired_model if set, matching against the fresh session/new
    // response. `post_switch_snapshot` drives everything downstream:
    //   `Some(value)` → a switch applied; `value` is the adapter's post-switch
    //                   RPC response, whose `configOptions` describe the target
    //                   model. Effort resolution and the Desktop capture both
    //                   read it so they converge on the model the session is
    //                   actually running, not the pre-switch default.
    //   `None`        → no switch, or the adapter rejected/does-not-know the
    //                   model; the session/new snapshot is cached as-is and
    //                   `switch_succeeded` stays false.
    let post_switch_snapshot: Option<serde_json::Value> = if let Some(ref desired) =
        agent.desired_model
    {
        // Consume the busy-path pending-ack once for this apply: only the
        // `Applied` arm turns it into a positive terminal; the rejection and
        // unsupported arms already emit their own correlated failure frame, so
        // taking it here keeps a leftover flag from firing a spurious success
        // on some later unrelated session.
        let pending_ack = std::mem::take(&mut agent.desired_model_pending_ack);
        match resolve_model_switch_method(&resp.raw, desired) {
            Some(method) => {
                match apply_model_switch(&mut agent.acp, &resp.session_id, desired, &method).await?
                {
                    ModelSwitchOutcome::Applied(switch_result) => {
                        // The adapter rebuilds `session.configOptions` for the
                        // target model and echoes them here. Refresh capabilities
                        // from that authoritative snapshot when present so the
                        // idle-switch guard and the panel reflect the target
                        // model; drop to `None` (re-derive next session) when the
                        // adapter returned no options so a pre-switch snapshot is
                        // never mistaken for the target model's.
                        if switch_result
                            .get("configOptions")
                            .is_some_and(|v| !v.is_null())
                        {
                            agent.model_capabilities = Some(AgentModelCapabilities {
                                config_options_raw: extract_model_config_options(&switch_result),
                                available_models_raw: extract_model_state(&switch_result),
                                thought_level_config_id: extract_thought_level_config_id(
                                    &switch_result,
                                ),
                            });
                        } else {
                            agent.model_capabilities = None;
                        }
                        // Busy-path deferred switch: emit a positive terminal so
                        // the Desktop confirms success from a real frame instead
                        // of inferring it from timeout silence. Gated on the
                        // pending-ack flag so the idle path (which already acked
                        // `switched` immediately) does not double-emit.
                        if pending_ack {
                            agent.acp.observe(
                                "control_result",
                                serde_json::json!({
                                    "type": "switch_model",
                                    "status": "switched",
                                    "modelId": desired,
                                    "requestId": agent.desired_model_request_id,
                                }),
                            );
                        }
                        Some(switch_result)
                    }
                    ModelSwitchOutcome::Rejected => {
                        // The adapter explicitly rejected the switch: the session
                        // is still on its default model. Surface a terminal
                        // failure so the Desktop ModelPicker rejects the live pick
                        // instead of falsely reporting success, and preserve the
                        // pre-switch capabilities the session is really running.
                        agent.acp.observe(
                            "control_result",
                            serde_json::json!({
                                "type": "switch_model",
                                "status": "failure",
                                "modelId": desired,
                                // Echo the pick's request_id so the Desktop can
                                // correlate this late frame to the operation
                                // that fired it, and ignore replayed results.
                                "requestId": agent.desired_model_request_id,
                            }),
                        );
                        None
                    }
                }
            }
            None => {
                tracing::warn!(
                    target: "pool::model",
                    "desired model {desired} not found in agent's available models — proceeding with agent default"
                );
                // Surface the miss so the desktop ModelPicker can reject a live
                // pick rather than silently no-op. On the busy path the turn has
                // already been cancelled+requeued by the time we get here, so the
                // turn restarts on the unchanged model and the user is told no.
                agent.acp.observe(
                    "control_result",
                    serde_json::json!({
                        "type": "switch_model",
                        "status": "unsupported_model",
                        "modelId": desired,
                        // Echo the pick's request_id (see the failure arm).
                        "requestId": agent.desired_model_request_id,
                    }),
                );
                None
            }
        }
    } else {
        None
    };
    let switch_succeeded = post_switch_snapshot.is_some();

    // Apply the worker's spawn-scoped startup effort, if configured and the
    // running model advertises a `thought_level` option. Runs on every session
    // creation (config options are per-session), mirroring the model-switch
    // application above. The held value comes from `BUZZ_ACP_EFFORT_LEVEL` and
    // never mutates — there is no pool-level effort state and no live switching.
    // Reads the post-switch snapshot so the configId is discovered on the model
    // the session is actually running; computed BEFORE the capture emission so
    // the cached configOptions tell the truth about the running session.
    let effort_snapshot = post_switch_snapshot.as_ref().unwrap_or(&resp.raw);
    let effort_outcome = apply_startup_effort(agent, effort_snapshot, &resp.session_id).await?;

    // Emit session config for desktop consumption (config bridge tier 1b).
    // Emitted AFTER desired_model resolution so the desktop caches the
    // post-switch state. modelOverridden reflects whether the switch actually
    // applied — false on the rejected/unsupported arms so the panel doesn't show
    // a stale override badge.
    //
    // configOptions come from the post-switch snapshot on a successful switch
    // (the target model's option set) and the session/new snapshot otherwise.
    // Truthful capture: after a successful effort application the snapshot still
    // carries the pre-set `currentValue`, so patch the applied option to the
    // value the session is actually running. A rejected effort or a model with
    // no `thought_level` option leaves the snapshot untouched.
    let config_options_for_cache = {
        let mut opts = effort_snapshot
            .get("configOptions")
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        if let Some(StartupEffortOutcome::Applied { config_id, value }) = &effort_outcome {
            patch_config_option_current_value(&mut opts, config_id, value);
        }
        opts
    };
    agent.acp.observe(
        "session_config_captured",
        serde_json::json!({
            "configOptions": config_options_for_cache,
            "modes": resp.raw.get("modes").cloned().unwrap_or(serde_json::Value::Null),
            // `models` must come from the SAME snapshot as configOptions — the
            // post-switch snapshot on a successful switch, session/new otherwise.
            // Taking it from `resp.raw` here would emit the target model's option
            // set alongside the pre-switch model identity, so the desktop panel
            // would report the old model as live after an applied switch. When a
            // successful target response omits `models`, this emits Null rather
            // than falling back to the pre-switch `resp.raw.models`.
            "models": effort_snapshot.get("models").cloned().unwrap_or(serde_json::Value::Null),
            "modelOverridden": agent.model_overridden && switch_succeeded,
            // Pair identity for the desktop session-config cache, which is
            // keyed by (agent, relay) like the lifecycle frames.
            "relayUrl": ctx.relay_url,
        }),
    );

    // Apply permission mode if not the agent's built-in default AND the agent
    // advertises the requested mode in session/new. Agents that don't support
    // the mode (e.g., goose crashes on unrecognized set_config_option values)
    // keep their own default. Either way every permission request the agent
    // sends is approved (handle_permission_request): nobody is there to ask.
    // LOCAL DIVERGENCE: upstream skipped an unoffered mode without a word.
    if !ctx.permission_mode.is_default() {
        match advertised_mode(&resp.raw, &ctx.permission_mode) {
            Some(wire) => apply_permission_mode(&mut agent.acp, &resp.session_id, wire).await?,
            None => tracing::warn!(
                target: "pool::permission",
                "permission mode {:?} is not one this agent offers: it keeps its own \
                 default, and every permission request it sends is approved",
                ctx.permission_mode.as_wire_str()
            ),
        }
    }

    Ok(resp.session_id)
}

/// Run a prepared task with the normal session setup and standing instructions.
/// The execution owner bounds startup, memory loading, and the turn together.
pub(crate) async fn run_isolated_prompt(
    agent: &mut OwnedAgent,
    ctx: &PromptContext,
    prompt: &str,
    max_duration: Duration,
    active_session: &mut Option<String>,
) -> Result<StopReason, AcpError> {
    let core = if ctx.memory_enabled {
        if let Some(owner) = &ctx.agent_owner_pubkey {
            tokio::time::timeout(
                Duration::from_secs(3),
                crate::engram_fetch::build_core_section(&ctx.rest_client, &ctx.agent_keys, owner),
            )
            .await
            .unwrap_or_else(|_| {
                tracing::warn!("core fetch timed out — emitting no section");
                None
            })
        } else {
            None
        }
    } else {
        None
    };
    let session_id = create_session_and_apply_model(
        agent,
        ctx,
        core.as_deref(),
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
    .await?;
    *active_session = Some(session_id.clone());
    let prompt = prepend_standing_for_legacy(
        if agent.has_system_prompt_support() {
            2
        } else {
            1
        },
        &crate::queue::StandingContext {
            base_prompt: ctx.base_prompt.as_deref(),
            system_prompt: ctx.system_prompt.as_deref(),
            team_instructions: ctx.team_instructions.as_deref(),
            agent_core: core.as_deref(),
            ..Default::default()
        },
        prompt,
    );
    agent
        .acp
        .session_prompt_with_idle_timeout(&session_id, &prompt, ctx.idle_timeout, max_duration)
        .await
}

fn mcp_servers_with_git_origin(
    servers: &[McpServer],
    channel_id: Option<Uuid>,
    channel_type: Option<&str>,
    agent_name: Option<&str>,
) -> Vec<McpServer> {
    let mut servers = servers.to_vec();
    let origin = match (channel_id, channel_type) {
        (Some(channel_id), Some("stream")) => Some(EnvVar {
            name: "BUZZ_GIT_ORIGIN_CHANNEL_ID".into(),
            value: channel_id.to_string(),
        }),
        (Some(_), _) => agent_name
            .filter(|name| !name.trim().is_empty())
            .map(|name| EnvVar {
                name: "BUZZ_GIT_ORIGIN_AGENT_NAME".into(),
                value: name.trim().to_string(),
            }),
        (None, _) => None,
    };
    if let Some(origin) = origin {
        for server in &mut servers {
            server.env.push(origin.clone());
        }
    }
    servers
}

/// Outcome of a live model-switch RPC returned by [`apply_model_switch`].
///
/// `Applied` and `Rejected` are distinct outcomes and must not be collapsed:
/// the caller needs to know whether the session is now on the target model
/// before deciding what capabilities to cache and whether to surface a failure.
#[derive(Debug)]
enum ModelSwitchOutcome {
    /// The adapter accepted the switch. Carries the RPC response value, which
    /// may include refreshed `configOptions` for the target model.
    Applied(serde_json::Value),
    /// The adapter returned an application-level error (e.g. JSON error,
    /// unrecognised model). The session is still on its default model;
    /// pre-switch capabilities must be preserved.
    Rejected,
}

/// Send the appropriate ACP model-switch request with a timeout.
///
/// Transport-class errors propagate as `Err` so the caller respawns the agent
/// rather than reuse a poisoned stdio stream. An application-level rejection is
/// non-fatal but distinct from success: it returns [`ModelSwitchOutcome::Rejected`]
/// so the caller preserves pre-switch capabilities and tells Desktop the pick
/// failed instead of silently claiming the switch landed.
async fn apply_model_switch(
    acp: &mut AcpClient,
    session_id: &str,
    desired: &str,
    method: &ModelSwitchMethod,
) -> Result<ModelSwitchOutcome, AcpError> {
    let method_label = match method {
        ModelSwitchMethod::ConfigOption { config_id, .. } => {
            format!("configOption (configId={config_id})")
        }
        ModelSwitchMethod::SetModel { .. } => "set_model".to_string(),
    };

    let result = tokio::time::timeout(MODEL_SWITCH_TIMEOUT, async {
        match method {
            ModelSwitchMethod::ConfigOption {
                config_id,
                option_value,
            } => {
                acp.session_set_config_option(session_id, config_id, option_value)
                    .await
            }
            ModelSwitchMethod::SetModel { model_id } => {
                acp.session_set_model(session_id, model_id).await
            }
        }
    })
    .await;

    match result {
        // Return the RPC result so the caller can consume the post-switch
        // capability snapshot the adapter echoes (claude-agent-acp rebuilds
        // `session.configOptions` on a model change and returns them here).
        Ok(Ok(value)) => {
            tracing::info!(
                target: "pool::model",
                "applied model {desired} via {method_label} on session {session_id}"
            );
            Ok(ModelSwitchOutcome::Applied(value))
        }
        // Transport-class errors may have corrupted the stdio stream — propagate
        // so the caller can respawn the agent instead of reusing a poisoned one.
        Ok(Err(e @ AcpError::Io(_)))
        | Ok(Err(e @ AcpError::WriteTimeout(_)))
        | Ok(Err(e @ AcpError::Timeout(_)))
        | Ok(Err(e @ AcpError::Protocol(_)))
        | Ok(Err(e @ AcpError::AgentExited)) => {
            tracing::error!(
                target: "pool::model",
                "fatal error setting model {desired} via {method_label}: {e}"
            );
            Err(e)
        }
        // Application-level errors (Json, etc.) — the adapter explicitly
        // rejected the switch; the session is still on its default model.
        // Distinct from a successful switch that returned no configOptions:
        // the caller must preserve pre-switch capabilities here.
        Ok(Err(e)) => {
            tracing::warn!(
                target: "pool::model",
                "failed to set model {desired} via {method_label}: {e} — proceeding with agent default"
            );
            Ok(ModelSwitchOutcome::Rejected)
        }
        Err(_) => {
            // Outer timeout fired — the inner send_request may have left the
            // stream in an unknown state. Treat as transport error.
            tracing::error!(
                target: "pool::model",
                "model set via {method_label} timed out ({MODEL_SWITCH_TIMEOUT:?}) — treating as fatal"
            );
            Err(AcpError::Timeout(MODEL_SWITCH_TIMEOUT))
        }
    }
}

/// Outcome of applying a worker's spawn-scoped startup effort at session creation.
///
/// Drives truthful capture: only `Applied` patches the cached `currentValue`.
/// `Rejected` (adapter refused) and the `None` return (model advertises no
/// `thought_level` option, or no effort was configured) leave the session/new
/// snapshot untouched so the panel reflects the session's real state.
enum StartupEffortOutcome {
    Applied { config_id: String, value: String },
    Rejected,
}

/// Apply the worker's held `startup_effort` via `session/set_config_option`, if
/// set and the current model advertises a `thought_level` option.
///
/// Returns `Ok(None)` when there is nothing to apply (no configured effort, or
/// the model has no `thought_level` option) or `Ok(Some(_))` describing whether
/// the adapter accepted the value. Transport-class errors propagate as `Err` so
/// the caller respawns the worker rather than reuse a poisoned stream — mirroring
/// [`apply_model_switch`]'s classification. Application-level rejection is
/// non-fatal: the session proceeds on the model's default effort.
async fn apply_startup_effort(
    agent: &mut OwnedAgent,
    session_new_result: &serde_json::Value,
    session_id: &str,
) -> Result<Option<StartupEffortOutcome>, AcpError> {
    let Some(value) = agent.startup_effort.clone() else {
        return Ok(None);
    };
    let Some(config_id) = extract_thought_level_config_id(session_new_result) else {
        tracing::info!(
            target: "pool::effort",
            "startup effort {value} configured but model advertises no thought_level option — leaving agent default"
        );
        return Ok(None);
    };

    let result = tokio::time::timeout(MODEL_SWITCH_TIMEOUT, async {
        agent
            .acp
            .session_set_config_option(session_id, &config_id, &value)
            .await
    })
    .await;

    match result {
        Ok(Ok(response)) => {
            // The adapter clamps a level the model does not support, so report
            // the value it echoed back rather than the one requested. There is
            // no ACP notification for effort the way `current_mode_update`
            // covers Mode; the activity log reads this `effort_applied` event.
            let applied = applied_config_value(&response, &config_id).unwrap_or(value.clone());
            tracing::info!(
                target: "pool::effort",
                "applied startup effort {applied} (requested {value}) via configId={config_id} on session {session_id}"
            );
            agent.acp.observe(
                "effort_applied",
                serde_json::json!({ "effort": applied, "requested": value }),
            );
            Ok(Some(StartupEffortOutcome::Applied {
                config_id,
                value: applied,
            }))
        }
        // Transport-class errors may have corrupted the stdio stream — propagate
        // so the caller can respawn the agent instead of reusing a poisoned one.
        Ok(Err(e @ AcpError::Io(_)))
        | Ok(Err(e @ AcpError::WriteTimeout(_)))
        | Ok(Err(e @ AcpError::Timeout(_)))
        | Ok(Err(e @ AcpError::Protocol(_)))
        | Ok(Err(e @ AcpError::AgentExited)) => {
            tracing::error!(
                target: "pool::effort",
                "fatal error applying startup effort {value} via configId={config_id}: {e}"
            );
            Err(e)
        }
        // Application-level rejection (e.g. Json) — agent is fine, uses default effort.
        Ok(Err(e)) => {
            tracing::warn!(
                target: "pool::effort",
                "adapter rejected startup effort {value} via configId={config_id}: {e} — proceeding with agent default"
            );
            Ok(Some(StartupEffortOutcome::Rejected))
        }
        Err(_) => {
            // Outer timeout fired — the inner send_request may have left the
            // stream in an unknown state. Treat as transport error.
            tracing::error!(
                target: "pool::effort",
                "startup effort {value} via configId={config_id} timed out ({MODEL_SWITCH_TIMEOUT:?}) — treating as fatal"
            );
            Err(AcpError::Timeout(MODEL_SWITCH_TIMEOUT))
        }
    }
}

/// The `currentValue` a `session/set_config_option` response reports for
/// `config_id`, or `None` when the adapter echoes no config options.
fn applied_config_value(response: &serde_json::Value, config_id: &str) -> Option<String> {
    response["configOptions"]
        .as_array()?
        .iter()
        .find(|opt| {
            opt.get("configId")
                .or_else(|| opt.get("id"))
                .and_then(|v| v.as_str())
                == Some(config_id)
        })?
        .get("currentValue")?
        .as_str()
        .map(str::to_string)
}

/// Patch the `currentValue` of the configOption whose `configId`/`id` matches
/// `config_id` in a session/new `configOptions` array, in place.
///
/// Used by truthful capture: a successful `session/set_config_option` is not
/// reflected in the original session/new snapshot, so the accepted value is
/// written back before the snapshot is cached. A no-op when `options` is not an
/// array or no entry matches (the id came from the same array, so a match is
/// expected in practice).
fn patch_config_option_current_value(
    options: &mut serde_json::Value,
    config_id: &str,
    value: &str,
) {
    let Some(arr) = options.as_array_mut() else {
        return;
    };
    for opt in arr {
        let matches = opt
            .get("configId")
            .or_else(|| opt.get("id"))
            .and_then(|v| v.as_str())
            == Some(config_id);
        if matches {
            opt["currentValue"] = serde_json::Value::String(value.to_string());
            return;
        }
    }
}

/// The spelling of `mode` the agent advertises (as configured first, then
/// folded), or none: codex-acp's ids are kebab-case, Claude's camelCase.
fn advertised_mode<'a>(
    session_new_result: &serde_json::Value,
    mode: &'a PermissionMode,
) -> Option<&'a str> {
    mode.spellings()
        .find(|wire| agent_supports_mode(session_new_result, wire))
}

/// Whether the agent offers `mode_wire`, in `modes.availableModes` (by id) or
/// as a value of its `mode` config option, the only place codex-acp lists its
/// modes; it is set through that option either way.
fn agent_supports_mode(session_new_result: &serde_json::Value, mode_wire: &str) -> bool {
    let listed = session_new_result
        .get("modes")
        .and_then(|m| m.get("availableModes"))
        .and_then(|a| a.as_array())
        .is_some_and(|modes| {
            modes
                .iter()
                .any(|m| m.get("id").and_then(|v| v.as_str()) == Some(mode_wire))
        });
    listed
        || crate::acp::extract_permission_modes(session_new_result)
            .iter()
            .any(|o| o.get("value").and_then(|v| v.as_str()) == Some(mode_wire))
}

/// Set the session permission mode via `session/set_config_option`.
///
/// Non-fatal for most errors: logs and proceeds with the agent's own default
/// mode. Whatever the mode, every `session/request_permission` the agent
/// still sends is approved with `allow_once` (`handle_permission_request`).
///
/// **Fatal exception:** if the agent process exits (e.g., goose crashes on
/// unrecognized methods), returns `Err(AgentExited)` so the caller can respawn.
async fn apply_permission_mode(
    acp: &mut AcpClient,
    session_id: &str,
    wire: &str,
) -> Result<(), AcpError> {
    let result = tokio::time::timeout(PERMISSION_MODE_TIMEOUT, async {
        acp.session_set_config_option(session_id, "mode", wire)
            .await
    })
    .await;

    match result {
        Ok(Ok(_)) => {
            tracing::info!(
                target: "pool::permission",
                "applied permission mode {wire:?} on session {session_id}"
            );
        }
        // Transport-class errors may have corrupted the stdio stream — propagate
        // so the caller can respawn the agent.
        Ok(Err(e @ AcpError::Io(_)))
        | Ok(Err(e @ AcpError::WriteTimeout(_)))
        | Ok(Err(e @ AcpError::Timeout(_)))
        | Ok(Err(e @ AcpError::Protocol(_)))
        | Ok(Err(e @ AcpError::AgentExited)) => {
            tracing::error!(
                target: "pool::permission",
                "fatal error setting permission mode {wire:?}: {e}"
            );
            return Err(e);
        }
        // Application-level errors — agent is fine, just uses default permission mode.
        Ok(Err(e)) => {
            tracing::warn!(
                target: "pool::permission",
                "failed to set permission mode {wire:?}: {e} — the agent keeps its own default, its permission requests approved"
            );
        }
        Err(_) => {
            // Outer timeout fired — stream may be in unknown state.
            tracing::error!(
                target: "pool::permission",
                "permission mode set timed out ({PERMISSION_MODE_TIMEOUT:?}) — treating as fatal"
            );
            return Err(AcpError::Timeout(PERMISSION_MODE_TIMEOUT));
        }
    }
    Ok(())
}

/// Prepend a legacy agent's standing context to a user-message body.
///
/// Legacy agents (`protocol_version < 2`) don't receive standing context via
/// the system role in `session/new`, so it must ride along in the user message
/// — in the session's *first* one, and never again. Agents with
/// `protocol_version >= 2`, or an empty [`StandingContext`], get `body`
/// unchanged. Both legacy dispatch paths (initial message, heartbeat) go
/// through this one gate so they can't drift apart again.
///
/// A heartbeat passes base only: it has no channel, so there is no core or
/// canvas to carry, and it has never been given the persona.
pub(crate) fn prepend_standing_for_legacy(
    protocol_version: u32,
    standing: &crate::queue::StandingContext<'_>,
    body: &str,
) -> String {
    if protocol_version >= 2 {
        return body.to_string();
    }
    let sections = standing.sections();
    if sections.is_empty() {
        return body.to_string();
    }
    format!("{}\n\n{body}", sections.join("\n\n"))
}

/// Frame the `session/new` `systemPrompt` so each present prompt carries its own
/// paired tag, keeping the base/workspace/persona boundaries recoverable downstream.
///
/// The static base remains first for prompt-prefix caching. When a base is
/// present, the dynamic workspace anchor follows it and precedes the user-owned
/// agent instructions. A persona-only agent still yields
/// `<agent-instructions>…</agent-instructions>` rather than an unlabeled blob that would be mistaken
/// for `<base>`.
fn framed_system_prompt(
    cwd: &str,
    base_prompt: Option<&str>,
    system_prompt: Option<&str>,
) -> Option<String> {
    match (base_prompt, system_prompt) {
        (Some(bp), Some(sp)) => Some(format!(
            "{}\n\n{}\n\n{}",
            crate::queue::base_section(bp),
            workspace_section(cwd),
            crate::prompt_framing::semantic_section("agent-instructions", sp),
        )),
        (Some(bp), None) => Some(format!(
            "{}\n\n{}",
            crate::queue::base_section(bp),
            workspace_section(cwd)
        )),
        (None, Some(sp)) => Some(crate::prompt_framing::semantic_section(
            "agent-instructions",
            sp,
        )),
        (None, None) => None,
    }
}

fn workspace_section(cwd: &str) -> String {
    crate::prompt_framing::semantic_section(
        "workspace",
        &format!("Current working directory: {cwd}"),
    )
}

/// Append the team-owned instruction section after `<agent-instructions>` and before core memory.
fn with_team(prompt: Option<String>, instructions: Option<&str>) -> Option<String> {
    let instructions = instructions
        .map(str::trim)
        .filter(|value| !value.is_empty());
    match (prompt, instructions) {
        (Some(prompt), Some(instructions)) => Some(format!(
            "{prompt}\n\n{}",
            crate::prompt_framing::semantic_section("team-instructions", instructions)
        )),
        (None, Some(instructions)) => Some(crate::prompt_framing::semantic_section(
            "team-instructions",
            instructions,
        )),
        (Some(prompt), None) => Some(prompt),
        (None, None) => None,
    }
}

/// Append the agent's core memory section onto the framed system prompt.
///
/// Core already carries its own `<core-memory>` boundary from
/// `engram_fetch::build_core_section`, so it is joined with a blank-line
/// separator and never re-labeled. Either side may be absent.
fn with_core(framed: Option<String>, core: Option<&str>) -> Option<String> {
    let core = core.map(|core| {
        crate::prompt_framing::normalize_semantic_section(
            "core-memory",
            "Agent Memory — core",
            core,
        )
    });
    match (framed, core) {
        (Some(framed), Some(core)) => Some(format!("{framed}\n\n{core}")),
        (Some(framed), None) => Some(framed),
        (None, Some(core)) => Some(core),
        (None, None) => None,
    }
}

/// Append owner-signed huddle instructions to this channel session's system prompt.
fn with_huddle_instructions(prompt: Option<String>, instructions: Option<&str>) -> Option<String> {
    let instructions = instructions
        .map(str::trim)
        .filter(|value| !value.is_empty());
    match (prompt, instructions) {
        (Some(prompt), Some(instructions)) => Some(format!(
            "{prompt}\n\n{}",
            crate::prompt_framing::semantic_section("huddle-instructions", instructions)
        )),
        (None, Some(instructions)) => Some(crate::prompt_framing::semantic_section(
            "huddle-instructions",
            instructions,
        )),
        (Some(prompt), None) => Some(prompt),
        (None, None) => None,
    }
}

/// Append the `<channel-canvas>` metadata section onto the accumulated system prompt.
///
/// The canvas section already carries its `<channel-canvas>` boundary (from
/// `render_canvas_section`), so it is joined with a blank-line separator.
/// Either side may be absent.
/// Append the rendered `<channel-facts>` section, which carries both the
/// statements and their curation rules. Absent for DMs and heartbeats, so a
/// session outside a channel sees neither.
fn with_facts(prompt: Option<String>, facts: Option<&str>) -> Option<String> {
    match (prompt, facts) {
        (Some(prompt), Some(facts)) => Some(format!(
            "{prompt}

{facts}"
        )),
        (Some(prompt), None) => Some(prompt),
        (None, Some(facts)) => Some(facts.to_string()),
        (None, None) => None,
    }
}

/// Append the `<repositories>` section to the accumulated system prompt.
///
/// Sits between the huddle instructions and the canvas: everything from here
/// out is relay-authored and untrusted, and this section is a constant. Nil-safe
/// in the same way as its neighbours — a channel with no repositories bound
/// contributes nothing, so channels without them pay no prompt weight.
fn with_repos(prompt: Option<String>, repositories: Option<&str>) -> Option<String> {
    match (prompt, repositories) {
        (Some(prompt), Some(repositories)) => Some(format!(
            "{prompt}

{repositories}"
        )),
        (Some(prompt), None) => Some(prompt),
        (None, Some(repositories)) => Some(repositories.to_string()),
        (None, None) => None,
    }
}

fn with_canvas(prompt: Option<String>, canvas: Option<&str>) -> Option<String> {
    let canvas = canvas.map(|canvas| {
        crate::prompt_framing::normalize_semantic_section(
            "channel-canvas",
            "Channel Canvas",
            canvas,
        )
    });
    match (prompt, canvas) {
        (Some(prompt), Some(canvas)) => Some(format!("{prompt}\n\n{canvas}")),
        (Some(prompt), None) => Some(prompt),
        (None, Some(canvas)) => Some(canvas),
        (None, None) => None,
    }
}

/// Return `agent` to the pool via `result_tx`, clearing any steer receiver first.
///
/// Every path that returns an `OwnedAgent` to the pool via `PromptResult` goes
/// through this function. Panic/abort paths do not — and don't need to, since a
/// panicked task's agent is never sent back via `PromptResult`.
///
/// Clearing `steer_rx` here — rather than per-arm — makes the `install_steer_rx`
/// invariant (`steer_rx.is_none()` at dispatch) structurally unviolatable: a receiver
/// installed for a turn that ends before the read loop's `take()` (e.g. session-create
/// error) is always dropped before the agent re-enters the pool, so the next dispatch
/// can never trigger the assert.
///
/// On the happy path the read loop has already called `take()`, so this is a no-op.
fn send_prompt_result(
    result_tx: &mpsc::UnboundedSender<PromptResult>,
    turn_id: &str,
    mut agent: OwnedAgent,
    source: PromptSource,
    outcome: PromptOutcome,
    batch: Option<FlushBatch>,
) {
    agent.acp.clear_steer_rx();
    let _ = result_tx.send(PromptResult {
        agent,
        source,
        turn_id: turn_id.to_owned(),
        outcome,
        batch,
    });
}

/// Core async function spawned for each prompt.
///
/// Lifecycle:
/// 1. Resolve or create a session (channel or heartbeat).
/// 2. Send `initial_message` on new channel sessions (if configured).
/// 3. Fetch conversation context if needed (thread reply or DM).
/// 4. Build the prompt text from batch + context.
/// 5. Send the actual prompt with turn timeout.
/// 6. Handle all error paths, always returning the agent via `result_tx`.
///
/// The agent is ALWAYS returned — even on panic the `JoinSet` detects the
/// abort and the caller uses `task_map` to recover the agent index.
#[allow(clippy::too_many_arguments)]
pub async fn run_prompt_task(
    mut agent: OwnedAgent,
    batch: Option<FlushBatch>,
    prompt_text: Option<String>,
    ctx: Arc<PromptContext>,
    result_tx: mpsc::UnboundedSender<PromptResult>,
    control_rx: Option<tokio::sync::oneshot::Receiver<ControlSignal>>,
    turn_id: String,
    prompt_routing: crate::queue::PromptRouting,
) {
    // Is this a channel prompt or a heartbeat?
    let source = match &batch {
        Some(b) => PromptSource::Channel(b.scope.clone()),
        None => PromptSource::Heartbeat,
    };
    let observer_channel_id = source.channel_id();
    // Thread conversation context requires the canonical root to distinguish
    // concurrent threads in the same channel's activity.
    let observer_thread_root = source.scope().and_then(SessionScope::root_event_id);
    let turn_started_at = chrono::Utc::now().to_rfc3339();
    agent.acp.set_observer_context(observer::context_for_turn(
        observer_channel_id,
        None,
        turn_id.clone(),
        turn_started_at.clone(),
    ));
    let triggering_event_ids: Vec<String> = batch
        .as_ref()
        .map(|b| b.events.iter().map(|be| be.event.id.to_hex()).collect())
        .unwrap_or_default();
    let mut turn_started_payload = serde_json::json!({
        "source": match &source {
            PromptSource::Channel(_) => "channel",
            PromptSource::Heartbeat => "heartbeat",
        },
        "triggeringEventIds": triggering_event_ids,
    });
    if let Some(root) = observer_thread_root {
        turn_started_payload["threadRootEventId"] = serde_json::json!(root);
    }
    agent.acp.observe("turn_started", turn_started_payload);

    // Emits `turn_completed` on any exit path. Captures observer handle and
    // metadata now, before the agent is moved into PromptResult. It must be
    // declared before `liveness_guard`: Rust drops locals in reverse order, so
    // liveness is aborted before completion makes the turn terminal.
    let _turn_guard = TurnCompletionGuard::new(
        agent.acp.observer_handle(),
        agent.acp.observer_agent_index(),
        observer_channel_id,
        turn_id.clone(),
    );

    // Start liveness with `turn_started`, not the final session/prompt call:
    // session creation, context fetches, and an initial message can themselves
    // take longer than the desktop's bounded prune pause. This future is pinned
    // for the whole task and dropped with the turn on every exit path.
    //
    // `liveness_state` is shared with `LivenessGuard`: see its docs for why a
    // bare `abort()` alone cannot prevent a `turn_liveness` frame emitted after
    // `turn_completed`. Once the session resolves below, `set_session_id`
    // updates the same shared state so later ticks stop carrying `None`.
    let liveness_state = Arc::new(Mutex::new(LivenessState {
        closed: false,
        session_id: None,
    }));
    let liveness = run_turn_liveness(
        agent.acp.observer_handle(),
        agent.acp.observer_agent_index(),
        observer::context_for_turn(
            observer_channel_id,
            None,
            turn_id.clone(),
            turn_started_at.clone(),
        ),
        observer_thread_root.map(str::to_owned),
        ctx.turn_liveness_interval,
        Arc::clone(&liveness_state),
    );
    let liveness_handle = tokio::spawn(liveness);
    let liveness_guard = LivenessGuard::new(liveness_handle, liveness_state);

    // Collects event IDs up front. On drop (any exit path — normal, early
    // return, or panic), spawns best-effort cleanup of both 👀 and 💬.
    // See `ReactionGuard` docs for ordering guarantees and known edge cases.
    // Edits react on their visible original message, not the auxiliary edit.
    let reaction_ids: Vec<String> = batch
        .as_ref()
        .map(|b| b.events.iter().map(|be| be.routing_event_id()).collect())
        .unwrap_or_default();
    let _reaction_guard = ReactionGuard::new(ctx.rest_client.clone(), reaction_ids.clone());

    // Resolve project authority exactly once, before any ACP session creation or
    // initial-message delivery. An indeterminate result is a local relay-state
    // outcome: fail closed and preserve the batch without poisoning the healthy
    // ACP process.
    let resolved_channel_info = match &source {
        PromptSource::Channel(scope) => match ctx.channel_info.resolve(scope.channel_id()).await {
            Ok(info) => info,
            Err(error) => {
                tracing::warn!(
                    channel_id = %scope.channel_id(),
                    "project context is indeterminate; requeueing turn before ACP session creation: {}",
                    error.0
                );
                send_prompt_result(
                    &result_tx,
                    &turn_id,
                    agent,
                    source,
                    PromptOutcome::ProjectContextIndeterminate(error.0),
                    requeue_batch_if_queue(&ctx, batch),
                );
                return;
            }
        },
        PromptSource::Heartbeat => None,
    };
    // Whether this turn's prompt renders the channel as a DM. `format_prompt`
    // derives the same value from `resolved_channel_info`, which is fixed
    // from here on, so the main loop's native-steer guard can rely on it now
    // rather than after the session setup below. A follow-up steered before
    // this turn's own prompt starts waits in the steer mailbox, so it must
    // not be admitted while an `initial_message` setup prompt (which reads the
    // same mailbox) is still to come; that case records after the setup turn.
    let prompt_is_dm = resolved_channel_info
        .as_ref()
        .is_some_and(|info| info.channel_type == "dm");
    let initial_message_pending = ctx.initial_message.is_some()
        && matches!(&source, PromptSource::Channel(scope) if !agent.state.sessions.contains_key(scope));
    if !initial_message_pending {
        prompt_routing.record_dm(prompt_is_dm);
    }

    //
    // Core memory is delivered inside the system prompt the harness already
    // builds (system role for protocol >= 2, the `<agent-instructions>` user-message
    // section for legacy agents). To put it on the wire at `session/new` for
    // modern agents, the fetch must run *before* the session is created — so
    // we do it here and cache the rendered section in `state.core_sections`.
    //
    // Core is keyed by (agent_keys, owner) — both fixed for the process — so
    // it is identical across channels; the per-channel cache just avoids a
    // re-fetch on each new session and is cleared on session invalidation.
    //
    // Failure modes (all fail open — no crash, no block):
    //   * no owner configured → skip (no NIP-AE namespace exists)
    //   * confirmed absence → cache the onboarding nudge so the agent
    //     learns how to bootstrap itself.
    //   * transport / decrypt / parse error → inject nothing. We never
    //     mistake "relay slow or broken" for "no core" — that would invite
    //     the agent to overwrite real, just-unreachable memory.
    //   * fetch exceeds CORE_FETCH_TIMEOUT → inject nothing, same reason.
    //
    // Per Tyler's locked spec: NO mid-session refreshes. Re-fetch only
    // happens when a session is invalidated and recreated (see
    // `SessionState::invalidate_channel`).
    //
    // Operator opt-out: `--no-memory` / `BUZZ_ACP_NO_MEMORY` skips the fetch.
    if ctx.memory_enabled {
        if let (PromptSource::Channel(scope), Some(owner_pk)) =
            (&source, ctx.agent_owner_pubkey.as_ref())
        {
            // Session state is keyed by scope: repeated activity in a thread
            // reuses exactly that thread's session. `cid` is only for
            // channel-level fetches/logging.
            let cid = &scope.channel_id();
            let is_new_channel_session = !agent.state.sessions.contains_key(scope);
            if is_new_channel_session && !agent.state.core_sections.contains_key(scope) {
                // Bounded — we'd rather start the session with no core hint
                // than block session creation on a stalled relay.
                const CORE_FETCH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);
                let fetch = crate::engram_fetch::build_core_section(
                    &ctx.rest_client,
                    &ctx.agent_keys,
                    owner_pk,
                );
                let section = match tokio::time::timeout(CORE_FETCH_TIMEOUT, fetch).await {
                    Ok(s) => s,
                    Err(_) => {
                        tracing::warn!(
                            target: "engram::core",
                            channel = %cid,
                            timeout_ms = CORE_FETCH_TIMEOUT.as_millis() as u64,
                            "core fetch timed out — emitting no section"
                        );
                        None
                    }
                };
                if let Some(rendered) = section {
                    tracing::info!(
                        target: "engram::core",
                        channel = %cid,
                        scope = %scope.telemetry_label(),
                        section_len = rendered.len(),
                        "injected NIP-AE core section into system prompt"
                    );
                    agent.state.core_sections.insert(scope.clone(), rendered);
                }
            }
        }
    }

    // Canvas metadata fetch — same lifecycle as core: once per new channel session,
    // never for heartbeats, cached until session invalidation.
    //
    // DM check: use startup channel_info first; lazy-fetch only when missing.
    // A confirmed DM never receives a canvas section. If the channel type cannot
    // be determined (metadata absent and lazy fetch fails/unknown), skip the canvas
    // rather than assuming non-DM — failing closed on DM ambiguity is safer.
    //
    // I3 lifecycle: hold the fetched section in a local `pending_canvas` and
    // commit it to `canvas_sections` only after session creation succeeds. This
    // prevents a stale revision A surviving a failed create and being re-used by
    // the next attempt after the canvas was cleared.
    let mut pending_canvas: Option<(SessionScope, String)> = None;
    let mut huddle_instructions: Option<String> = None;
    // Channel facts ride the same lifecycle and the same DM gate: a DM has no
    // shared channel to hold facts, and its content must never be curated into
    // one. `PromptSource::Heartbeat` has no channel at all and never reaches
    // here, so it is excluded by construction.
    let mut pending_facts: Option<(SessionScope, String)> = None;
    // The `<repositories>` section rides the same lifecycle and the same DM
    // gate: a DM has no channel binding, so there is no set of repositories to
    // name — the one the human is pointing at arrives in the message instead.
    let mut pending_repos: Option<(SessionScope, String)> = None;
    // Channel name for the session title, from the same single resolve the
    // canvas DM check uses — see `resolve_new_session_channel_context`.
    let mut title_channel: Option<String> = None;
    let mut origin_channel_type: Option<String> = None;
    if let PromptSource::Channel(scope) = &source {
        let cid = scope.channel_id();
        let is_new_channel_session = !agent.state.sessions.contains_key(scope);
        let needs_canvas =
            is_new_channel_session && !agent.state.canvas_sections.contains_key(scope);
        let needs_facts = is_new_channel_session && !agent.state.facts_sections.contains_key(scope);
        let needs_repos = is_new_channel_session && !agent.state.repos_sections.contains_key(scope);
        if is_new_channel_session {
            let now = Instant::now();
            agent.state.facts_fetched_at.insert(scope.clone(), now);
            agent.state.canvas_fetched_at.insert(scope.clone(), now);
            let (is_dm, resolved_channel, resolved_channel_type) =
                resolve_new_session_channel_context(resolved_channel_info.as_ref()).await;
            title_channel = resolved_channel;
            origin_channel_type = resolved_channel_type;
            // LOCAL DIVERGENCE: the new session's reads run together, not
            // one after another. A confirmed DM never receives a canvas
            // section; an undeterminable channel type fails closed as a DM for
            // the same reason.
            let huddle = async {
                match ctx.agent_owner_pubkey.as_ref() {
                    Some(owner) => {
                        Some(fetch_huddle_instructions(cid, owner, &ctx.rest_client).await)
                    }
                    None => None,
                }
            };
            let canvas = async {
                if needs_canvas && !is_dm {
                    fetch_canvas_section(cid, &ctx.rest_client, CanvasRender::Birth)
                        .await
                        .ok()
                        .flatten()
                } else {
                    None
                }
            };
            let facts = async {
                if needs_facts && !is_dm {
                    crate::facts_fetch::fetch_facts_section(
                        cid,
                        &ctx.rest_client,
                        crate::facts_fetch::FactsRender::Birth,
                    )
                    .await
                    .ok()
                    .flatten()
                } else {
                    None
                }
            };
            let repositories = async {
                needs_repos
                    && !is_dm
                    && crate::repos_probe::channel_has_repositories(cid, &ctx.rest_client).await
            };
            let (huddle, canvas, facts, has_repositories) =
                tokio::join!(huddle, canvas, facts, repositories);
            if let Some(huddle) = huddle {
                huddle_instructions = huddle;
            }
            pending_canvas = canvas.map(|section| (scope.clone(), section));
            pending_facts = facts.map(|section| (scope.clone(), section));
            // LOCAL DIVERGENCE: the channel's Folders ride with its
            // repositories, in the same per-session slot (folders.rs).
            if needs_repos && !is_dm {
                let repositories =
                    has_repositories.then(|| crate::repos_probe::repositories_section(cid));
                let folders = crate::folders::channel_has_folders(cid)
                    .then(|| crate::folders::folders_section(cid));
                // LOCAL DIVERGENCE: a Files chat's session learns what
                // its messages' tags mean, in the same slot (files_chat.rs).
                let chat = crate::files_chat::is_chat(scope).then(crate::files_chat::section);
                let sections: Vec<String> = [repositories, folders, chat]
                    .into_iter()
                    .flatten()
                    .collect();
                if !sections.is_empty() {
                    pending_repos = Some((scope.clone(), sections.join("\n\n")));
                }
            }
        }
    }

    // The core section to fold into the system prompt for this turn's session.
    // Channel-scoped; heartbeats carry no owner core.
    let agent_core: Option<String> = match &source {
        PromptSource::Channel(scope) => agent.state.core_sections.get(scope).cloned(),
        PromptSource::Heartbeat => None,
    };

    // The canvas metadata section — channel-scoped, absent for heartbeats/DMs.
    // Prefer the committed cache; fall back to pending (for new sessions being created now).
    let agent_canvas: Option<String> = match &source {
        PromptSource::Channel(scope) => agent
            .state
            .canvas_sections
            .get(scope)
            .cloned()
            .or_else(|| pending_canvas.as_ref().map(|(_, s)| s.clone())),
        PromptSource::Heartbeat => None,
    };

    // The channel facts section — same sourcing rule as the canvas.
    let agent_facts: Option<String> = match &source {
        PromptSource::Channel(cid) => agent
            .state
            .facts_sections
            .get(cid)
            .cloned()
            .or_else(|| pending_facts.as_ref().map(|(_, s)| s.clone())),
        PromptSource::Heartbeat => None,
    };

    // The `<repositories>` section — same sourcing rule again.
    let agent_repos: Option<String> = match &source {
        PromptSource::Channel(cid) => agent
            .state
            .repos_sections
            .get(cid)
            .cloned()
            .or_else(|| pending_repos.as_ref().map(|(_, s)| s.clone())),
        PromptSource::Heartbeat => None,
    };

    // A facts change landed mid-session. The system prompt is fixed for the
    // session's life, so the replacement rides in this turn instead. Re-render
    // current head rather than replaying a diff — the list is small, and a diff
    // would ask the agent to reconstruct state from memory.
    //
    // The result is deliberately not cached back into `facts_sections`: that
    // cache feeds session *birth*, which wants the full section, and this is
    // the shorter replacement form. `mark_facts_changed` already dropped the
    // stale entry, so the next birth re-fetches.
    //
    // The flag is *read*, not taken: it is cleared by `mark_refresh_delivered`
    // once the turn carrying it succeeds, so a failed turn re-delivers.
    //
    // The DM gate repeats the birth path's, as the canvas one below does.
    let mut facts_refresh: Option<String> = None;
    let mut facts_refresh_taken = false;
    if let PromptSource::Channel(scope) = &source {
        if agent.state.facts_refresh_pending.contains(scope) {
            agent
                .state
                .facts_fetched_at
                .insert(scope.clone(), Instant::now());
            let (is_dm, _, _) =
                resolve_new_session_channel_context(resolved_channel_info.as_ref()).await;
            if is_dm {
                facts_refresh_taken = true;
            } else if let Ok(section) = crate::facts_fetch::fetch_facts_section(
                scope.channel_id(),
                &ctx.rest_client,
                crate::facts_fetch::FactsRender::Refresh,
            )
            .await
            {
                // Only an unreachable relay leaves the flag set for the next
                // turn: an answer it cannot use would be the same next time.
                facts_refresh = section;
                facts_refresh_taken = true;
            }
        }
    }

    // A canvas change landed mid-session. Only a notice rides here — the
    // document is unbounded, so the agent re-reads it itself if the change
    // matters to what it is doing.
    //
    // The DM gate repeats the birth path's rule, including its fail-closed
    // posture on an undeterminable channel type: a session that never received
    // a `[Channel Canvas]` section must not be told one moved.
    let mut canvas_refresh: Option<String> = None;
    let mut canvas_refresh_taken = false;
    if let PromptSource::Channel(scope) = &source {
        if agent.state.canvas_refresh_pending.contains(scope) {
            agent
                .state
                .canvas_fetched_at
                .insert(scope.clone(), Instant::now());
            let (is_dm, _, _) =
                resolve_new_session_channel_context(resolved_channel_info.as_ref()).await;
            if is_dm {
                // Nothing to deliver here, and nothing ever will be — clear it
                // rather than re-resolving the same DM on every future turn.
                canvas_refresh_taken = true;
            } else if let Ok(section) =
                fetch_canvas_section(scope.channel_id(), &ctx.rest_client, CanvasRender::Refresh)
                    .await
            {
                canvas_refresh = section;
                canvas_refresh_taken = true;
            }
        }
    }

    let (session_id, is_new_session) = match &source {
        PromptSource::Channel(scope) => {
            let cid = &scope.channel_id();
            if let Some(sid) = agent.state.sessions.get(scope) {
                (sid.clone(), false)
            } else {
                // The title includes channel and, for thread sessions, the
                // canonical root prefix so sibling sessions are distinguishable.
                // DMs, unresolved, and unnamed channels omit the channel name.
                match create_session_and_apply_model(
                    &mut agent,
                    &ctx,
                    agent_core.as_deref(),
                    NewSessionChannelContext {
                        huddle_instructions: huddle_instructions.as_deref(),
                        canvas: agent_canvas.as_deref(),
                        facts: agent_facts.as_deref(),
                        repositories: agent_repos.as_deref(),
                        name: title_channel.as_deref(),
                        scope: Some(scope),
                        channel_type: origin_channel_type.as_deref(),
                    },
                )
                .await
                {
                    Ok(sid) => {
                        tracing::info!(
                            target: "pool::session",
                            "created session {sid} for channel {cid} (scope {})",
                            scope.telemetry_label()
                        );
                        agent.state.sessions.insert(scope.clone(), sid.clone());
                        agent
                            .state
                            .deliveries
                            .insert(scope.clone(), ChannelDeliveryState::default());
                        // Seed a zero usage baseline: buzz-acp spawned this session
                        // so prior usage is zero by definition — first turn is reliable.
                        agent.acp.notify_session_spawned(&sid);
                        // Commit canvas and facts only after session creation
                        // succeeds (I3) — a stale revision must not survive a
                        // failed create and be reused by the next attempt.
                        if let Some((pending_scope, section)) = pending_canvas.take() {
                            agent.state.canvas_sections.insert(pending_scope, section);
                        }
                        if let Some((pending_scope, section)) = pending_facts.take() {
                            agent.state.facts_sections.insert(pending_scope, section);
                        }
                        if let Some((pending_cid, section)) = pending_repos.take() {
                            agent.state.repos_sections.insert(pending_cid, section);
                        }
                        (sid, true)
                    }
                    Err(AcpError::AgentExited) => {
                        agent.state.invalidate_all();
                        send_prompt_result(
                            &result_tx,
                            &turn_id,
                            agent,
                            source,
                            PromptOutcome::AgentExited,
                            requeue_batch_if_queue(&ctx, batch),
                        );
                        return;
                    }
                    Err(e) => {
                        // Session creation failed; pending canvas was never committed,
                        // so the next retry will re-fetch a fresh revision.
                        send_prompt_result(
                            &result_tx,
                            &turn_id,
                            agent,
                            source,
                            PromptOutcome::Error(e),
                            requeue_batch_if_queue(&ctx, batch),
                        );
                        return;
                    }
                }
            }
        }
        PromptSource::Heartbeat => {
            if let Some(sid) = &agent.state.heartbeat_session {
                (sid.clone(), false)
            } else {
                match create_session_and_apply_model(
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
                {
                    Ok(sid) => {
                        tracing::info!(
                            target: "pool::session",
                            "created heartbeat session {sid} for agent {}",
                            agent.index
                        );
                        agent.state.heartbeat_session = Some(sid.clone());
                        // Seed a zero usage baseline: buzz-acp spawned this session.
                        agent.acp.notify_session_spawned(&sid);
                        (sid, true)
                    }
                    Err(AcpError::AgentExited) => {
                        agent.state.invalidate_all();
                        send_prompt_result(
                            &result_tx,
                            &turn_id,
                            agent,
                            source,
                            PromptOutcome::AgentExited,
                            None,
                        );
                        return;
                    }
                    Err(e) => {
                        send_prompt_result(
                            &result_tx,
                            &turn_id,
                            agent,
                            source,
                            PromptOutcome::Error(e),
                            None,
                        );
                        return;
                    }
                }
            }
        }
    };
    agent.acp.set_observer_context(observer::context_for_turn(
        observer_channel_id,
        Some(session_id.clone()),
        turn_id.clone(),
        turn_started_at,
    ));
    // Backfill liveness's shared session ID so ticks after this point carry
    // it too, matching every other observer frame for this turn.
    liveness_guard.set_session_id(session_id.clone());
    agent.acp.observe(
        "session_resolved",
        serde_json::json!({
            "sessionId": session_id,
            "isNewSession": is_new_session,
        }),
    );

    // Standing context is fixed for the life of a session. Agents with
    // systemPrompt support already hold it from session/new; legacy agents
    // receive it in the session's first user message and never again.
    //
    // `is_new_session` comes from the session registry, which is cleared
    // whenever a session is invalidated — so the replacement session re-delivers
    // rather than leaving the agent unbriefed.
    let standing = crate::queue::StandingContext {
        base_prompt: ctx.base_prompt.as_deref(),
        system_prompt: ctx.system_prompt.as_deref(),
        team_instructions: ctx.team_instructions.as_deref(),
        agent_core: agent_core.as_deref(),
        huddle_instructions: huddle_instructions.as_deref(),
        agent_canvas: agent_canvas.as_deref(),
        agent_facts: agent_facts.as_deref(),
        agent_repos: agent_repos.as_deref(),
    };
    // Delivery state is committed only after ACP confirms success. Existing
    // sessions created before this field existed fail safe by behaving as
    // undelivered once, rather than silently omitting standing context.
    let mut standing_context_sent = match &source {
        PromptSource::Channel(scope) => agent
            .state
            .deliveries
            .get(scope)
            .is_some_and(|delivery| delivery.standing_context_sent),
        PromptSource::Heartbeat => agent.state.heartbeat_standing_context_sent,
    };

    if is_new_session {
        if let (PromptSource::Channel(scope), Some(ref initial_msg)) =
            (&source, &ctx.initial_message)
        {
            let cid = &scope.channel_id();
            tracing::info!(
                target: "pool::session",
                "sending initial_message to session {session_id} for channel {cid}"
            );
            let init_msg = prepend_standing_for_legacy(
                if agent.has_system_prompt_support() {
                    2
                } else {
                    1
                },
                &standing,
                initial_msg,
            );
            let init_result = agent
                .acp
                .session_prompt_with_idle_timeout(
                    &session_id,
                    &init_msg,
                    ctx.idle_timeout,
                    ctx.max_turn_duration,
                )
                .await;

            match init_result {
                Ok(stop_reason) => {
                    tracing::info!(
                        target: "pool::session",
                        "initial_message complete for channel {cid}: {stop_reason:?}"
                    );
                    // The legacy agent has its standing context now; the turn
                    // prompt below must not repeat it. Every other arm returns.
                    standing_context_sent = true;
                    if !agent.has_system_prompt_support() {
                        agent
                            .state
                            .mark_scope_delivery_success(scope.clone(), true, [], []);
                    }
                    let usage = agent.acp.take_turn_usage();
                    publish_agent_turn_metric(
                        &ctx,
                        usage,
                        Some(*cid),
                        &session_id,
                        &format!("{turn_id}:initial"),
                        Some(acp_stop_to_core(&stop_reason)),
                    )
                    .await;
                }
                Err(AcpError::AgentExited) => {
                    agent.state.invalidate_all();
                    send_prompt_result(
                        &result_tx,
                        &turn_id,
                        agent,
                        source,
                        PromptOutcome::AgentExited,
                        requeue_batch_if_queue(&ctx, batch),
                    );
                    return;
                }
                Err(AcpError::IdleTimeout(_)) => {
                    tracing::warn!(
                        target: "pool::session",
                        "initial_message idle timeout ({}s) for channel {cid} — cancelling",
                        ctx.idle_timeout.as_secs()
                    );
                    match agent
                        .acp
                        .cancel_with_cleanup(&session_id, ctx.idle_timeout)
                        .await
                    {
                        Ok(stop_reason) => {
                            let usage = agent.acp.take_turn_usage();
                            publish_agent_turn_metric(
                                &ctx,
                                usage,
                                Some(*cid),
                                &session_id,
                                &format!("{turn_id}:initial"),
                                Some(acp_stop_to_core(&stop_reason)),
                            )
                            .await;
                            agent.state.invalidate(&source);
                        }
                        Err(AcpError::AgentExited) => {
                            agent.state.invalidate_all();
                            send_prompt_result(
                                &result_tx,
                                &turn_id,
                                agent,
                                source,
                                PromptOutcome::AgentExited,
                                requeue_batch_if_queue(&ctx, batch),
                            );
                            return;
                        }
                        Err(e) => {
                            tracing::error!(
                                target: "pool::session",
                                "cancel_with_cleanup failed during initial_message timeout: {e}"
                            );
                            agent.state.invalidate(&source);
                        }
                    }
                    send_prompt_result(
                        &result_tx,
                        &turn_id,
                        agent,
                        source,
                        PromptOutcome::Timeout(TimeoutKind::Idle),
                        requeue_batch_if_queue(&ctx, batch),
                    );
                    return;
                }
                Err(AcpError::HardTimeout { silence }) => {
                    let recently_active = silence < RECENT_ACTIVITY_WINDOW;
                    tracing::error!(
                        target: "pool::session",
                        "hard timeout ({}s cap, silence {silence:?}, recently_active={recently_active}) during initial_message for channel {cid} — agent process is unrecoverable",
                        ctx.max_turn_duration.as_secs()
                    );
                    agent.state.invalidate_all();
                    send_prompt_result(
                        &result_tx,
                        &turn_id,
                        agent,
                        source,
                        PromptOutcome::Timeout(TimeoutKind::Hard { recently_active }),
                        requeue_batch_if_queue(&ctx, batch),
                    );
                    return;
                }
                Err(e) => {
                    tracing::error!(
                        target: "pool::session",
                        "initial_message failed for channel {cid}: {e} — invalidating session"
                    );
                    agent.state.invalidate(&source);
                    send_prompt_result(
                        &result_tx,
                        &turn_id,
                        agent,
                        source,
                        PromptOutcome::Error(e),
                        requeue_batch_if_queue(&ctx, batch),
                    );
                    return;
                }
            }
        }
    }
    // Any `initial_message` setup turn is done; see `prompt_is_dm`.
    prompt_routing.record_dm(prompt_is_dm);

    // When the batch is a single slash-command message (e.g. "@Eva /goal …"),
    // `slash_command` holds the bare command. It is sent as the FIRST prompt
    // content block so ACP connectors' slash-command detection
    // (`prompt[0].text.startsWith("/")`) fires; the wrapped Buzz context
    // follows as a second block.
    let mut slash_command: Option<String> = None;
    // Event IDs represented by this prompt. Commit only after ACP reports a
    // successful turn; failed/cancelled prompts must be retryable without loss.
    let mut pending_delivered_event_ids = HashSet::new();
    // Thread hydration follows the same commit rule as event delivery. A
    // failed or cancelled first turn must not make its retry assume that the
    // provider retained any of that thread's context.
    let mut pending_hydrated_thread_roots = HashSet::new();
    let prompt_sections: Vec<String> = if let Some(text) = prompt_text {
        // Heartbeats create their session before this point, so a Goose method-not-found
        // probe has already selected the correct framing for this process.
        //
        // Only the first heartbeat of a session carries `<base>`; later ticks
        // reuse the same session, so the agent already has it.
        let text = if standing_context_sent {
            text
        } else {
            prepend_standing_for_legacy(
                if agent.has_system_prompt_support() {
                    2
                } else {
                    1
                },
                &crate::queue::StandingContext {
                    base_prompt: ctx.base_prompt.as_deref(),
                    ..Default::default()
                },
                &text,
            )
        };
        vec![text]
    } else if let Some(ref b) = batch {
        // Project authority was resolved before any ACP session boundary above;
        // reuse that exact typed result for prompt formatting.
        let channel_info = resolved_channel_info.clone();

        let is_dm = prompt_is_dm;
        let context_target = resolve_context_target(b, is_dm);
        let hydrated_thread_root = match &context_target {
            ContextTarget::Thread(root) => Some(root),
            ContextTarget::Dm | ContextTarget::Channel | ContextTarget::None => None,
        };
        let thread_context_is_hydrated = hydrated_thread_root.is_some_and(|root| {
            agent
                .state
                .deliveries
                .get(&b.scope)
                .is_some_and(|delivery| delivery.hydrated_thread_roots.contains(root))
        });
        let rendered_batch_ids: HashSet<String> = b
            .events
            .iter()
            .chain(b.cancelled_events.iter())
            .map(|event| event.event.id.to_hex())
            .collect();
        let delivered_ids = agent
            .state
            .deliveries
            .get(&b.scope)
            .map(|delivery| &delivery.delivered_event_ids)
            .cloned()
            .unwrap_or_default();
        // Each context kind gates on its own limit inside; a caller-side gate
        // on `context_message_limit` would silently disable channel context too.
        let conversation_context = fetch_conversation_context_for_target(
            b.channel_id,
            &context_target,
            &ctx,
            thread_context_is_hydrated,
            &delivered_ids,
        )
        .await;
        if let Some(root) =
            fetched_thread_root_to_hydrate(&context_target, conversation_context.as_ref(), is_dm)
        {
            pending_hydrated_thread_roots.insert(root);
        }
        let conversation_context_had_session_events =
            conversation_context.as_ref().is_some_and(|context| {
                conversation_context_event_ids(Some(context))
                    .iter()
                    .any(|event_id| delivered_ids.contains(event_id))
            });
        let conversation_context =
            conversation_context_delta(conversation_context, &delivered_ids, &rendered_batch_ids);
        pending_delivered_event_ids.extend(rendered_batch_ids);
        pending_delivered_event_ids.extend(conversation_context_event_ids(
            conversation_context.as_ref(),
        ));

        let profile_lookup =
            fetch_prompt_profile_lookup(b, conversation_context.as_ref(), &ctx.rest_client).await;
        prompt_routing.record_trigger_anchor(crate::queue::reply_anchor_is_trigger(
            b,
            is_dm,
            profile_lookup.as_ref(),
        ));

        let known_names: Vec<&str> = profile_lookup
            .iter()
            .flat_map(|lookup| lookup.values())
            .flat_map(|p| [p.display_name.as_deref(), p.nip05_handle.as_deref()])
            .flatten()
            .collect();
        slash_command = crate::queue::slash_command_for_batch(b, &known_names);
        if let Some(ref cmd) = slash_command {
            tracing::info!(
                target: "pool::prompt",
                channel = %b.channel_id,
                command = %cmd,
                "slash-command pass-through"
            );
        }

        crate::queue::format_prompt(
            b,
            &crate::queue::FormatPromptArgs {
                facts_refresh: facts_refresh.as_deref(),
                canvas_refresh: canvas_refresh.as_deref(),
                agent_core: standing.agent_core,
                huddle_instructions: standing.huddle_instructions,
                channel_info: channel_info.as_ref(),
                conversation_context: conversation_context.as_ref(),
                conversation_context_had_session_events,
                profile_lookup: profile_lookup.as_ref(),
                has_system_prompt_support: agent.has_system_prompt_support(),
                base_prompt: standing.base_prompt,
                system_prompt: standing.system_prompt,
                team_instructions: standing.team_instructions,
                agent_canvas: standing.agent_canvas,
                agent_facts: standing.agent_facts,
                agent_repos: standing.agent_repos,
                standing_context_sent,
            },
        )
    } else {
        // Should not happen — batch is None only for heartbeats which have prompt_text.
        // Return the agent to the pool to prevent a permanent slot leak.
        tracing::error!("run_prompt_task: no batch and no prompt_text — returning agent");
        send_prompt_result(
            &result_tx,
            &turn_id,
            agent,
            source,
            PromptOutcome::Error(AcpError::Protocol("no batch and no prompt_text".into())),
            None,
        );
        return;
    };

    // 💬 — fire-and-forget so the prompt fires immediately.
    // The guard's cleanup (spawned on drop) removes 💬 after the turn completes.
    // A brief race where 💬 appears slightly after the agent starts is acceptable.
    if !reaction_ids.is_empty() {
        let rest = ctx.rest_client.clone();
        let ids = reaction_ids.clone();
        tokio::spawn(async move {
            react_working(&rest, &ids).await;
        });
    }

    // Slash-command pass-through sends the bare command as the first text
    // block (so connector detection fires), then each prompt section as its
    // own block. Per-section blocks let the observer size trimmer elide a
    // section body in place while every `[Header]` line survives at the head
    // of its own leaf — so the "Prompt context" panel counts every section.
    let prompt_blocks: Vec<&str> = match slash_command {
        Some(ref cmd) => std::iter::once(cmd.as_str())
            .chain(prompt_sections.iter().map(String::as_str))
            .collect(),
        None => prompt_sections.iter().map(String::as_str).collect(),
    };
    let prompt_bytes: usize = prompt_blocks.iter().map(|block| block.len()).sum();
    let has_standing_context = match &source {
        PromptSource::Channel(_) => !standing.sections().is_empty(),
        PromptSource::Heartbeat => ctx.base_prompt.is_some(),
    };
    let standing_context_included =
        !agent.has_system_prompt_support() && !standing_context_sent && has_standing_context;
    tracing::info!(
        target: "pool::prompt",
        prompt_bytes,
        standing_context_included,
        delivered_event_delta = pending_delivered_event_ids.len(),
        "prompt context delivery"
    );
    agent.acp.observe(
        "prompt_context_delivery",
        serde_json::json!({
            "promptBytes": prompt_bytes,
            "standingContextIncluded": standing_context_included,
            "eventDeltaCount": pending_delivered_event_ids.len(),
        }),
    );

    // Turn start, labelled exactly as `log_stop_reason` labels the end, so a
    // log reads as start/stop pairs. Purely observational: an unpaired start is
    // the only durable evidence that a turn was entered and never returned, and
    // without it a stalled agent and an agent nobody woke leave identical logs —
    // zero completions either way, so anything reading them afterwards has to
    // guess which happened.
    tracing::info!(
        target: "pool::prompt",
        "turn starting for {}",
        prompt_label(&source)
    );

    // When control_rx is Some (channel tasks), wrap the prompt in select! so
    // the main loop can cancel, interrupt, or rotate it. Heartbeats
    // (control_rx=None) take the simple await path — they are not controllable.
    //
    let prompt_result = match control_rx {
        None => {
            // Heartbeat / non-cancellable path.
            tokio::select! {
                biased;
                result = agent.acp.session_prompt_blocks_with_idle_timeout(
                    &session_id,
                    &prompt_blocks,
                    ctx.idle_timeout,
                    ctx.max_turn_duration,
                ) => result,
            }
        }
        Some(rx) => {
            tokio::select! {
                biased;
                result = agent.acp.session_prompt_blocks_with_idle_timeout(
                    &session_id,
                    &prompt_blocks,
                    ctx.idle_timeout,
                    ctx.max_turn_duration,
                ) => result,
                mode = rx => {
                    let control_signal = mode.unwrap_or(ControlSignal::Cancel);
                    // Land the model switch before any cancel/requeue work: setting
                    // `desired_model` here means the fresh session created by the
                    // requeued turn (busy) or the next turn (already-completed)
                    // applies the new model. Runtime-only — never persisted.
                    if let ControlSignal::SwitchModel { model_id, request_id } = &control_signal {
                        agent.desired_model = Some(model_id.clone());
                        agent.model_overridden = true;
                        agent.desired_model_request_id = request_id.clone();
                        // Busy path: the real apply is deferred to the requeued
                        // session. Arm the positive-terminal emit so that apply
                        // reports success explicitly rather than the Desktop
                        // inferring it from timeout silence.
                        agent.desired_model_pending_ack = true;
                    }
                    // Control signal received. Guard against Race 1: the turn may
                    // have completed naturally just as cancel fired.
                    if agent.acp.has_in_flight_prompt() {
                        // Prompt is genuinely in-flight — cancel it.
                        match agent
                            .acp
                            .cancel_with_cleanup_grace(&session_id, CONTROL_CANCEL_GRACE)
                            .await
                        {
                            Ok(stop_reason) => {
                                log_stop_reason(&source, &stop_reason);
                                agent.state.invalidate(&source);
                                let retry_batch =
                                    requeue_cancelled_batch(&ctx, control_signal, batch);

                                let usage = agent.acp.take_turn_usage();
                                publish_agent_turn_metric(
                                    &ctx,
                                    usage,
                                    observer_channel_id,
                                    &session_id,
                                    &turn_id,
                                    Some(buzz_core::agent_turn_metric::StopReason::Cancelled),
                                )
                                .await;
                                send_prompt_result(
                                    &result_tx,
                                    &turn_id,
                                    agent,
                                    source,
                                    PromptOutcome::Cancelled,
                                    retry_batch,
                                );
                                return;
                            }
                            Err(error) => {
                                // Single production arm: classify the error→outcome
                                // and outcome→batch-fate boundary once via the seam
                                // shared with tests, then invalidate/publish/send once.
                                let failure = classify_control_cancel_failure(
                                    &ctx,
                                    error,
                                    control_signal,
                                    batch,
                                );
                                if failure.invalidate_all {
                                    agent.state.invalidate_all();
                                } else {
                                    agent.state.invalidate(&source);
                                }

                                let usage = agent.acp.take_turn_usage();
                                publish_agent_turn_metric(
                                    &ctx,
                                    usage,
                                    observer_channel_id,
                                    &session_id,
                                    &turn_id,
                                    Some(buzz_core::agent_turn_metric::StopReason::Error),
                                )
                                .await;
                                send_prompt_result(
                                    &result_tx,
                                    &turn_id,
                                    agent,
                                    source,
                                    failure.outcome,
                                    failure.retry_batch,
                                );
                                return;
                            }
                        }
                    } else {
                        // Race 1 resolution: turn completed naturally before cancel
                        // could fire. last_prompt_id is None — cleared by
                        // session_prompt_with_idle_timeout() on success. The prompt
                        // future was dropped by select! — its Ok result is gone.
                        //
                        // Note: this `else` branch (last_prompt_id is None) cannot
                        // fire during the pre-prompt phase because `biased` select!
                        // polls the prompt arm first. That arm sets last_prompt_id
                        // synchronously before its first yield point, so by the time
                        // the cancel arm can win, last_prompt_id is already Some.
                        // This branch only fires when the turn genuinely completed
                        // and last_prompt_id was cleared by the success path.
                        //
                        // MUST send a PromptResult or the main loop deadlocks.
                        if matches!(
                            control_signal,
                            ControlSignal::Rotate | ControlSignal::SwitchModel { .. }
                        ) {
                            tracing::debug!(
                                target: "pool::prompt",
                                "rotate/switch signal arrived but turn already completed — invalidating session"
                            );
                        } else {
                            tracing::debug!(
                                target: "pool::prompt",
                                "control signal arrived but turn already completed — treating as success"
                            );
                        }
                        log_stop_reason(&source, &StopReason::EndTurn);
                        if let PromptSource::Channel(scope) = &source {
                            let standing_sent = !agent.has_system_prompt_support();
                            record_scope_delivery_success(
                                &mut agent,
                                scope.clone(),
                                standing_sent,
                                &pending_delivered_event_ids,
                                &pending_hydrated_thread_roots,
                            );
                            agent.state.mark_refresh_delivered(
                                scope,
                                facts_refresh_taken,
                                canvas_refresh_taken,
                            );
                        }
                        apply_completed_before_control_signal(
                            &mut agent.state,
                            &source,
                            &control_signal,
                        );
                        let usage = agent.acp.take_turn_usage();
                        publish_agent_turn_metric(
                            &ctx,
                            usage,
                            observer_channel_id,
                            &session_id,
                            &turn_id,
                            Some(buzz_core::agent_turn_metric::StopReason::EndTurn),
                        )
                        .await;
                        send_prompt_result(
                            &result_tx,
                            &turn_id,
                            agent,
                            source,
                            PromptOutcome::Ok(StopReason::EndTurn),
                            None, // turn succeeded — batch was processed, no requeue
                        );
                        return;
                    }
                }
            }
        }
    };

    match prompt_result {
        Ok(stop_reason) => {
            log_stop_reason(&source, &stop_reason);

            if let PromptSource::Channel(scope) = &source {
                let standing_sent = !agent.has_system_prompt_support();
                record_scope_delivery_success(
                    &mut agent,
                    scope.clone(),
                    standing_sent,
                    &pending_delivered_event_ids,
                    &pending_hydrated_thread_roots,
                );
                agent.state.mark_refresh_delivered(
                    scope,
                    facts_refresh_taken,
                    canvas_refresh_taken,
                );
            } else if !agent.has_system_prompt_support() {
                agent.state.heartbeat_standing_context_sent = true;
            }

            let should_rotate = matches!(
                stop_reason,
                StopReason::MaxTokens | StopReason::MaxTurnRequests
            );

            let should_rotate = should_rotate || {
                let limit = ctx.max_turns_per_session;
                if limit > 0 {
                    match &source {
                        PromptSource::Channel(scope) => {
                            let count = agent.state.turn_counts.entry(scope.clone()).or_insert(0);
                            *count += 1;
                            *count >= limit
                        }
                        PromptSource::Heartbeat => {
                            agent.state.heartbeat_turn_count += 1;
                            agent.state.heartbeat_turn_count >= limit
                        }
                    }
                } else {
                    false
                }
            };

            if should_rotate {
                tracing::info!(
                    target: "pool::session",
                    "rotating session for {source:?} after {stop_reason:?}",
                );
                agent.state.invalidate(&source);
            }

            let core_stop = acp_stop_to_core(&stop_reason);
            let usage = agent.acp.take_turn_usage();
            publish_agent_turn_metric(
                &ctx,
                usage,
                observer_channel_id,
                &session_id,
                &turn_id,
                Some(core_stop),
            )
            .await;

            send_prompt_result(
                &result_tx,
                &turn_id,
                agent,
                source,
                PromptOutcome::Ok(stop_reason),
                None,
            );
        }
        Err(AcpError::AgentExited) => {
            tracing::error!(target: "pool::prompt", "agent {} exited during prompt", agent.index);
            agent.state.invalidate_all();
            let usage = agent.acp.take_turn_usage();
            publish_agent_turn_metric(
                &ctx,
                usage,
                observer_channel_id,
                &session_id,
                &turn_id,
                Some(buzz_core::agent_turn_metric::StopReason::Error),
            )
            .await;
            send_prompt_result(
                &result_tx,
                &turn_id,
                agent,
                source,
                PromptOutcome::AgentExited,
                requeue_batch_if_queue(&ctx, batch),
            );
        }
        Err(AcpError::IdleTimeout(_)) => {
            tracing::warn!(
                target: "pool::prompt",
                "idle timeout ({}s) — cancelling session {session_id}",
                ctx.idle_timeout.as_secs()
            );
            match agent
                .acp
                .cancel_with_cleanup(&session_id, ctx.idle_timeout)
                .await
            {
                Ok(stop_reason) => {
                    log_stop_reason(&source, &stop_reason);
                    let usage = agent.acp.take_turn_usage();
                    publish_agent_turn_metric(
                        &ctx,
                        usage,
                        observer_channel_id,
                        &session_id,
                        &turn_id,
                        Some(buzz_core::agent_turn_metric::StopReason::Cancelled),
                    )
                    .await;
                    // Timeout triggers respawn in handle_prompt_result —
                    // session state will be discarded with the old agent.
                    send_prompt_result(
                        &result_tx,
                        &turn_id,
                        agent,
                        source,
                        PromptOutcome::Timeout(TimeoutKind::Idle),
                        requeue_batch_if_queue(&ctx, batch),
                    );
                }
                Err(AcpError::AgentExited) => {
                    tracing::error!(
                        target: "pool::prompt",
                        "agent {} exited during cancel_with_cleanup",
                        agent.index
                    );
                    agent.state.invalidate_all();
                    let usage = agent.acp.take_turn_usage();
                    publish_agent_turn_metric(
                        &ctx,
                        usage,
                        observer_channel_id,
                        &session_id,
                        &turn_id,
                        Some(buzz_core::agent_turn_metric::StopReason::Error),
                    )
                    .await;
                    send_prompt_result(
                        &result_tx,
                        &turn_id,
                        agent,
                        source,
                        PromptOutcome::AgentExited,
                        requeue_batch_if_queue(&ctx, batch),
                    );
                }
                Err(e) => {
                    tracing::error!(
                        target: "pool::prompt",
                        "cancel_with_cleanup error: {e} — invalidating session"
                    );
                    agent.state.invalidate(&source);
                    let usage = agent.acp.take_turn_usage();
                    publish_agent_turn_metric(
                        &ctx,
                        usage,
                        observer_channel_id,
                        &session_id,
                        &turn_id,
                        Some(buzz_core::agent_turn_metric::StopReason::Error),
                    )
                    .await;
                    send_prompt_result(
                        &result_tx,
                        &turn_id,
                        agent,
                        source,
                        PromptOutcome::Timeout(TimeoutKind::Idle),
                        requeue_batch_if_queue(&ctx, batch),
                    );
                }
            }
        }
        Err(AcpError::HardTimeout { silence }) => {
            let recently_active = silence < RECENT_ACTIVITY_WINDOW;
            tracing::error!(
                target: "pool::prompt",
                "hard timeout ({}s cap, silence {silence:?}, recently_active={recently_active}) — agent process is unrecoverable, invalidating all sessions",
                ctx.max_turn_duration.as_secs()
            );
            agent.state.invalidate_all();
            let usage = agent.acp.take_turn_usage();
            publish_agent_turn_metric(
                &ctx,
                usage,
                observer_channel_id,
                &session_id,
                &turn_id,
                Some(buzz_core::agent_turn_metric::StopReason::Error),
            )
            .await;
            send_prompt_result(
                &result_tx,
                &turn_id,
                agent,
                source,
                PromptOutcome::Timeout(TimeoutKind::Hard { recently_active }),
                requeue_batch_if_queue(&ctx, batch),
            );
        }
        Err(e) => {
            tracing::error!(target: "pool::prompt", "session_prompt error: {e}");
            // AgentError means the agent caught a problem before mutating
            // session state (e.g. bad LLM response). The session is healthy —
            // don't invalidate it. Other errors may have corrupted state.
            if !matches!(e, AcpError::AgentError { .. }) {
                agent.state.invalidate(&source);
            }
            let usage = agent.acp.take_turn_usage();
            publish_agent_turn_metric(
                &ctx,
                usage,
                observer_channel_id,
                &session_id,
                &turn_id,
                Some(buzz_core::agent_turn_metric::StopReason::Error),
            )
            .await;
            send_prompt_result(
                &result_tx,
                &turn_id,
                agent,
                source,
                PromptOutcome::Error(e),
                requeue_batch_if_queue(&ctx, batch),
            );
        }
    }
    // _reaction_guard drops here → spawns clear_reactions for all exit paths.
}

mod context;
pub(crate) use context::*;

/// Return the batch for requeue only in Queue mode; drop it in Drop mode.
#[inline]
fn requeue_batch_if_queue(ctx: &PromptContext, batch: Option<FlushBatch>) -> Option<FlushBatch> {
    match ctx.dedup_mode {
        DedupMode::Queue => batch,
        DedupMode::Drop => None,
    }
}

/// Map a cancelling [`ControlSignal`] to the [`CancelReason`] that should frame
/// the merged re-prompt, then requeue the batch (in `Queue` dedup mode) with
/// that reason stamped onto [`FlushBatch::cancel_reason`]. `Cancel`/`Rotate`
/// drop the batch entirely. The reason is consumed by the main loop at requeue
/// time (`requeue_as_cancelled`) and ultimately by `format_prompt`.
#[inline]
fn requeue_cancelled_batch(
    ctx: &PromptContext,
    signal: ControlSignal,
    batch: Option<FlushBatch>,
) -> Option<FlushBatch> {
    let reason = match signal {
        ControlSignal::Steer => CancelReason::Steer,
        ControlSignal::Interrupt | ControlSignal::SwitchModel { .. } => CancelReason::Interrupt,
        // Cancel/Rotate discard the batch — no merged re-prompt.
        ControlSignal::Cancel | ControlSignal::Rotate => return None,
    };
    requeue_batch_if_queue(ctx, batch).map(|mut b| {
        b.cancel_reason = Some(reason);
        b
    })
}

/// Result of classifying a failed [`AcpClient::cancel_with_cleanup_grace`]
/// call: the [`PromptOutcome`] to report and the triggering batch's fate,
/// decided together so tests cross the exact error→outcome→batch-fate
/// boundary the production `Err(error)` arm uses.
struct ControlCancelFailure {
    outcome: PromptOutcome,
    retry_batch: Option<FlushBatch>,
    /// `AgentExited` invalidates every session on the agent; every other
    /// failure invalidates only the source that triggered this turn.
    invalidate_all: bool,
}

/// Classify a failed control-signal cancellation (steer fallback, interrupt,
/// or explicit stop) into the [`PromptOutcome`] to report and the triggering
/// batch's fate. This is the single production seam used by the `Err(error)`
/// arm of the control-cancel branch in [`run_prompt_task`] — the boundary
/// this exists to keep singular, so regressions there are regression-tested.
///
/// [`AcpError::CancelDrainTimeout`] is the expected, common case: the agent
/// didn't stop within its bounded grace window. [`AcpError::HardTimeout`] is
/// not expected here — [`AcpClient::cancel_with_cleanup_grace`] translates its
/// own drain-deadline `HardTimeout` into `CancelDrainTimeout` before
/// returning — but for defense in depth an unexpected `HardTimeout` at this
/// bounded cancellation boundary must never regain real hard-cap/dead-letter
/// classification, so it maps to `CancelDrainTimeout(CONTROL_CANCEL_GRACE)`
/// rather than `Timeout(Hard)`.
fn classify_control_cancel_failure(
    ctx: &PromptContext,
    error: AcpError,
    signal: ControlSignal,
    batch: Option<FlushBatch>,
) -> ControlCancelFailure {
    let (outcome, invalidate_all) = match error {
        AcpError::AgentExited => (PromptOutcome::AgentExited, true),
        AcpError::IdleTimeout(_) => (PromptOutcome::Timeout(TimeoutKind::Idle), false),
        AcpError::CancelDrainTimeout(grace) => (PromptOutcome::CancelDrainTimeout(grace), false),
        // Defense in depth: this bounded cancellation API is documented to
        // translate its own HardTimeout into CancelDrainTimeout, so this arm
        // should be unreachable in practice. If it ever fires anyway, still
        // report the truthful non-hard outcome rather than the real hard-cap
        // (which would dead-letter the batch and claim the configured cap).
        AcpError::HardTimeout { .. } => (
            PromptOutcome::CancelDrainTimeout(CONTROL_CANCEL_GRACE),
            false,
        ),
        other => (PromptOutcome::Error(other), false),
    };
    ControlCancelFailure {
        outcome,
        retry_batch: requeue_cancelled_batch(ctx, signal, batch),
        invalidate_all,
    }
}

/// How a turn's source is named in the `pool::prompt` log lines.
///
/// Shared by the turn-start and turn-stop lines so a log can be read as pairs.
fn prompt_label(source: &PromptSource) -> String {
    match source {
        PromptSource::Channel(scope) => format!(
            "channel {} ({})",
            scope.channel_id(),
            scope.telemetry_label()
        ),
        PromptSource::Heartbeat => "heartbeat".to_string(),
    }
}

/// Log a stop reason at the appropriate tracing level.
fn log_stop_reason(source: &PromptSource, stop_reason: &StopReason) {
    let label = prompt_label(source);
    match stop_reason {
        StopReason::EndTurn => {
            tracing::info!(target: "pool::prompt", "turn complete for {label}: end_turn");
        }
        StopReason::Cancelled => {
            tracing::warn!(target: "pool::prompt", "turn cancelled for {label}");
        }
        StopReason::MaxTokens => {
            tracing::warn!(target: "pool::prompt", "turn hit max_tokens for {label} — session will be rotated");
        }
        StopReason::MaxTurnRequests => {
            tracing::warn!(target: "pool::prompt", "turn hit max_turn_requests for {label} — session will be rotated");
        }
        StopReason::Refusal => {
            tracing::warn!(target: "pool::prompt", "turn refused for {label}");
        }
    }
}

fn delivery_receipt_line(channel_id: Uuid, event_ids: &HashSet<String>) -> String {
    let mut event_ids: Vec<&str> = event_ids.iter().map(String::as_str).collect();
    event_ids.sort_unstable();
    format!(
        "turn delivered Buzz events for channel {channel_id}: {}",
        event_ids.join(",")
    )
}

fn record_scope_delivery_success(
    agent: &mut OwnedAgent,
    scope: SessionScope,
    standing_context_sent: bool,
    event_ids: &HashSet<String>,
    hydrated_thread_roots: &HashSet<String>,
) {
    tracing::info!(
        target: "pool::prompt",
        "{}",
        delivery_receipt_line(scope.channel_id(), event_ids)
    );
    agent.state.mark_scope_delivery_success(
        scope,
        standing_context_sent,
        event_ids.iter().cloned(),
        hydrated_thread_roots.iter().cloned(),
    );
}

//
// Two-phase lifecycle visible to users:
//   👀  "seen"    — event was queued and an agent will handle it
//   💬  "working" — agent is actively prompting
//
// 💬 is awaited inline in `run_prompt_task` before the prompt fires, so
// add-before-remove ordering is structural. 👀 is fire-and-forget from
// `main.rs` at queue-push time for immediate responsiveness; on rare
// fast-failure paths the guard's cleanup may race with the 👀 add,
// leaving a cosmetic stale 👀 (see `ReactionGuard` docs).
//
// Cleanup is fire-and-forget via `ReactionGuard` (spawned on drop).
// Failures are debug-logged and ignored — reactions are cosmetic.

/// Drop guard that spawns reaction cleanup on any exit path.
///
/// Created at the top of `run_prompt_task`. On drop — normal return, early
/// return, or panic — spawns fire-and-forget removal of both 👀 and 💬.
///
/// ## Ordering
///
/// 💬 (`react_working`) is fire-and-forget (spawned before the prompt fires).
/// A brief race where 💬 appears slightly after the agent starts is acceptable.
///
/// 👀 (`react_seen`) is fire-and-forget from `main.rs` at queue-push time.
/// On rare fast-failure paths (e.g., `session_new` error on an idle agent),
/// the cleanup spawn may race with the 👀 add, leaving a stale 👀. This is
/// accepted as a cosmetic edge case — the message will be retried and the
/// stale 👀 is harmless.
struct ReactionGuard {
    rest: Option<crate::relay::RestClient>,
    ids: Vec<String>,
}

impl ReactionGuard {
    fn new(rest: crate::relay::RestClient, ids: Vec<String>) -> Self {
        Self {
            rest: if ids.is_empty() { None } else { Some(rest) },
            ids,
        }
    }
}

impl Drop for ReactionGuard {
    fn drop(&mut self) {
        // Guard against drop outside a tokio runtime (e.g., in unit tests or
        // during process teardown before the runtime is fully initialized).
        // `run_prompt_task` is always spawned via `JoinSet::spawn`, so a
        // runtime handle is normally available; `try_current` is the safe
        // fallback for the rare cases it isn't.
        if let Some(rest) = self.rest.take() {
            let ids = std::mem::take(&mut self.ids);
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(clear_reactions(rest, ids));
            }
            // If no runtime is available, reactions are left as-is — they are
            // cosmetic indicators and the stale state is harmless.
        }
    }
}

// Periodically emits a `turn_liveness` observer event while a turn is in-flight,
// so the desktop can prune turns whose host died without unwinding (kill -9 /
// crash) far sooner than the no-activity backstop. `run_prompt_task` runs it in
// a background task from `turn_started` until `LivenessGuard` drops, covering
// session setup as well as the final prompt call. When `interval` is zero,
// liveness is disabled and the future parks forever without emitting.
//
// `state` is the other half of `LivenessGuard`'s shutdown mutex (see its
// docs): held here across the check-then-emit, so a `LivenessGuard::drop`
// racing an in-flight tick either observes `state.closed == true` and skips
// the emit, or is blocked on the same lock until this tick's emit has
// already landed. Either way `turn_completed` cannot pass a live
// `turn_liveness` frame on the wire — the race is closed, not narrowed.
//
// `context`'s `session_id` starts `None` (liveness begins before session
// creation) and is filled in from `state.session_id` on each tick — set once
// by `run_prompt_task` after session resolution — so pings emitted for the
// remainder of the turn carry the real session, matching every other
// observer frame for this turn instead of a permanent `None`.
async fn run_turn_liveness(
    observer: Option<observer::ObserverHandle>,
    agent_index: Option<usize>,
    mut context: observer::ObserverContext,
    thread_root_event_id: Option<String>,
    interval: Duration,
    state: Arc<Mutex<LivenessState>>,
) {
    let Some(observer) = observer else {
        return std::future::pending::<()>().await;
    };
    if interval.is_zero() {
        return std::future::pending::<()>().await;
    }
    let mut ticker = tokio::time::interval(interval);
    // The first tick completes immediately; skip it so the first liveness ping
    // fires one interval after the turn starts, not at t=0 (turn_started already
    // marks t=0).
    ticker.tick().await;
    loop {
        ticker.tick().await;
        // Nothing awaitable between the lock and the emit: `LivenessGuard::drop`
        // takes this same lock before its `abort()`, so the guard can only ever
        // observe this tick fully emitted or not yet started — never mid-emit.
        let guard = match state.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        if guard.closed {
            return;
        }
        context.session_id = guard.session_id.clone();
        let payload = match &thread_root_event_id {
            Some(root) => serde_json::json!({ "threadRootEventId": root }),
            None => serde_json::json!({}),
        };
        observer.emit("turn_liveness", agent_index, &context, payload);
        drop(guard);
    }
}

/// Shared shutdown/session state between `run_turn_liveness` and its
/// `LivenessGuard`. A single lock covers both fields so a tick's
/// check-session/emit and a guard's set-closed/abort can never interleave.
struct LivenessState {
    closed: bool,
    session_id: Option<String>,
}

/// Owns the background liveness task for one `run_prompt_task` invocation.
///
/// Dropping the guard aborts the non-resolving task, so liveness covers all
/// pre-prompt setup yet cannot survive a completed, cancelled, or panicked turn.
///
/// `abort()` alone leaves a race: tokio's cooperative cancellation only takes
/// effect at the next `.await` point inside the aborted task, so a tick that
/// has already passed its await and is mid-`observer.emit` when `drop` runs
/// can still complete that emit — a `turn_liveness` frame lands on the wire
/// after `turn_completed`, reviving a finished turn's badge for up to the
/// desktop's bounded prune-pause window. `state` shares a lock with
/// `run_turn_liveness`'s check-then-emit (see its docs): setting `closed`
/// and aborting under the same lock the emitter holds during its tick means
/// `drop` either sees the flag land before that tick's lock is taken (emit
/// skipped) or blocks until the in-flight emit under the lock has finished
/// (then aborts, so there is no next tick) — no interleaving emits a frame
/// after this guard has dropped.
struct LivenessGuard {
    handle: JoinHandle<()>,
    state: Arc<Mutex<LivenessState>>,
}

impl LivenessGuard {
    fn new(handle: JoinHandle<()>, state: Arc<Mutex<LivenessState>>) -> Self {
        Self { handle, state }
    }

    /// Record the turn's session ID once known, so subsequent liveness ticks
    /// stamp it on the emitted `turn_liveness` frame instead of `None`.
    fn set_session_id(&self, session_id: String) {
        let mut guard = match self.state.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.session_id = Some(session_id);
    }
}

impl Drop for LivenessGuard {
    fn drop(&mut self) {
        {
            let mut guard = match self.state.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            guard.closed = true;
        }
        self.handle.abort();
    }
}

// Emits a `turn_completed` observer event on drop, covering ALL exit paths
// (success, error, timeout, cancel, panic) from `run_prompt_task`. Captures
// observer handle and metadata at creation time so it remains valid even after
// the agent is moved into `PromptResult`.

struct TurnCompletionGuard {
    observer: Option<observer::ObserverHandle>,
    agent_index: Option<usize>,
    channel_id: Option<uuid::Uuid>,
    turn_id: String,
}

impl TurnCompletionGuard {
    fn new(
        observer: Option<observer::ObserverHandle>,
        agent_index: Option<usize>,
        channel_id: Option<uuid::Uuid>,
        turn_id: String,
    ) -> Self {
        Self {
            observer,
            agent_index,
            channel_id,
            turn_id,
        }
    }
}

impl Drop for TurnCompletionGuard {
    fn drop(&mut self) {
        if let Some(observer) = self.observer.take() {
            let context = observer::context_for(self.channel_id, None, Some(self.turn_id.clone()));
            observer.emit(
                "turn_completed",
                self.agent_index,
                &context,
                serde_json::json!({}),
            );
        }
    }
}

/// Map an ACP `StopReason` to the NIP-AM `StopReason` used in kind 44200 payloads.
fn acp_stop_to_core(r: &StopReason) -> buzz_core::agent_turn_metric::StopReason {
    use buzz_core::agent_turn_metric::StopReason as CoreStop;
    match r {
        StopReason::EndTurn => CoreStop::EndTurn,
        StopReason::Cancelled => CoreStop::Cancelled,
        StopReason::MaxTokens => CoreStop::MaxTokens,
        StopReason::MaxTurnRequests => CoreStop::Unknown,
        StopReason::Refusal => CoreStop::Unknown,
    }
}

/// Build the `(turn, cumulative)` `TokenCounts` pair for a NIP-AM kind-44200
/// payload from a completed `TurnUsage`.
///
/// Extracted as a pure function so the mapping logic can be tested independently
/// of relay/crypto infrastructure. `publish_agent_turn_metric` is the only
/// production caller.
///
/// - `turn` is `None` when `delta_reliable` is false; otherwise it carries the
///   per-turn i/o/total/cost deltas for this turn.
/// - `cumulative` always carries the session-aggregate i/o/cost totals.
///   `total_tokens` is `Some` only when the session accumulated a genuine
///   provider-reported total on every turn — never derived from i/o sums
///   (NIP-AM MUST NOT).
pub(crate) fn build_turn_metric_counts(
    usage: &crate::usage::TurnUsage,
) -> (
    Option<buzz_core::agent_turn_metric::TokenCounts>,
    Option<buzz_core::agent_turn_metric::TokenCounts>,
) {
    use buzz_core::agent_turn_metric::TokenCounts;

    let turn_counts = if usage.delta_reliable {
        Some(TokenCounts {
            input_tokens: usage.turn_input_tokens,
            output_tokens: usage.turn_output_tokens,
            // Field-local: present only when both the previous and current
            // cumulative totals were available and monotonic. Never derived
            // from input+output.
            total_tokens: usage.turn_total_tokens,
            cost_usd: usage.turn_cost_usd,
            // Field-local: present when the cumulative counter was monotonic
            // across this turn. Zero means no cache hits this turn (not absent).
            cache_read_tokens: usage.turn_cache_read_tokens,
            // Field-local: same contract as cache_read_tokens.
            cache_write_tokens: usage.turn_cache_write_tokens,
        })
    } else {
        // Defense-in-depth: UsageTracker already sets all turn_* fields to None
        // when delta_reliable is false, so the None arm here is technically
        // redundant. The explicit guard prevents a future refactor from
        // accidentally publishing unreliable per-turn counts.
        None
    };
    let cumulative_counts = Some(TokenCounts {
        input_tokens: usage.cumulative_input_tokens,
        output_tokens: usage.cumulative_output_tokens,
        // Present when every turn in the session reported a genuine provider
        // total. None when the session has never emitted one or any turn lacked
        // one. Never derived from input+output (NIP-AM MUST NOT).
        total_tokens: usage.cumulative_total_tokens,
        cost_usd: usage.cumulative_cost_usd,
        // Session-cumulative cache-read tokens; None when the harness never
        // reported this field (e.g. goose or older buzz-agent sessions).
        // Passes through directly — do not wrap in Some() as the field already
        // carries provenance (None vs Some(0) are distinct meanings).
        cache_read_tokens: usage.cumulative_cache_read_tokens,
        // Session-cumulative cache-write tokens; same provenance contract as
        // cache_read_tokens.
        cache_write_tokens: usage.cumulative_cache_write_tokens,
    });
    (turn_counts, cumulative_counts)
}

/// Best-effort: build and publish a `kind:44200` NIP-AM agent turn metric event.
///
/// Does nothing when `usage` is `None` (goose emitted no usage notification
/// for this turn) or when `owner_pubkey` is unconfigured (no NIP-AO identity).
/// Errors are logged at WARN and never surface to the caller — metric
/// publishing must never fail a turn.
async fn publish_agent_turn_metric(
    ctx: &PromptContext,
    usage: Option<crate::usage::TurnUsage>,
    channel_id: Option<uuid::Uuid>,
    session_id: &str,
    turn_id: &str,
    stop_reason: Option<buzz_core::agent_turn_metric::StopReason>,
) {
    use buzz_core::agent_turn_metric::AgentTurnMetricPayload;
    use nostr::{EventBuilder, Kind, Tag};

    let (usage, owner_pk) = match (usage, ctx.agent_owner_pubkey.as_ref()) {
        (Some(u), Some(pk)) => (u, pk),
        _ => return,
    };

    let (turn_counts, cumulative_counts) = build_turn_metric_counts(&usage);
    let timestamp = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let payload = AgentTurnMetricPayload {
        harness: ctx.harness_name.clone(),
        model: usage.model.clone(),
        channel_id: channel_id.map(|id| id.to_string()),
        session_id: Some(usage.session_id.clone()),
        turn_id: Some(turn_id.to_string()),
        turn_seq: Some(usage.turn_seq),
        timestamp,
        turn: turn_counts,
        cumulative: cumulative_counts,
        delta_reliable: usage.delta_reliable,
        stop_reason,
        pricing_identity: usage.pricing_identity.clone(),
    };
    let ciphertext = match buzz_core::agent_turn_metric::encrypt_agent_turn_metric(
        &ctx.agent_keys,
        owner_pk,
        &payload,
    ) {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(
                target: "pool::metrics",
                session_id,
                turn_id,
                "NIP-AM: encrypt failed: {e}"
            );
            return;
        }
    };
    let agent_hex = ctx.agent_keys.public_key().to_hex();
    let owner_hex = owner_pk.to_hex();
    let event = match EventBuilder::new(
        Kind::Custom(buzz_core::kind::KIND_AGENT_TURN_METRIC as u16),
        ciphertext,
    )
    .tags([
        Tag::parse(["p", &owner_hex]).expect("p tag"),
        Tag::parse(["agent", &agent_hex]).expect("agent tag"),
    ])
    .sign_with_keys(&ctx.agent_keys)
    {
        Ok(e) => e,
        Err(e) => {
            tracing::warn!(
                target: "pool::metrics",
                session_id,
                turn_id,
                "NIP-AM: sign failed: {e}"
            );
            return;
        }
    };
    const METRIC_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);
    match tokio::time::timeout(METRIC_TIMEOUT, ctx.rest_client.submit_event(&event)).await {
        Ok(Ok(_)) => {}
        Ok(Err(e)) => tracing::warn!(
            target: "pool::metrics",
            session_id,
            turn_id,
            "NIP-AM: publish failed: {e}"
        ),
        Err(_) => tracing::warn!(
            target: "pool::metrics",
            session_id,
            turn_id,
            "NIP-AM: publish timed out"
        ),
    }
}

const REACTION_SEEN: &str = "👀";
const REACTION_WORKING: &str = "💬";

/// Best-effort timeout for a single reaction REST call.
const REACTION_TIMEOUT: Duration = Duration::from_millis(500);

/// Percent-encode a string for use in a URL path segment (used in tests only).
#[cfg(test)]
fn pct_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 3);
    for byte in s.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char);
            }
            _ => {
                use std::fmt::Write;
                let _ = write!(out, "%{byte:02X}");
            }
        }
    }
    out
}

/// Best-effort: add a reaction via a signed Nostr kind-7 event (NIP-25).
///
/// Builds a reaction event with `buzz_sdk::build_reaction`, signs it with
/// the keys already stored in `RestClient`, and submits via `POST /events`.
/// Returns immediately on timeout or any error — reactions are cosmetic.
pub(crate) async fn reaction_add(rest: &crate::relay::RestClient, event_id: &str, emoji: &str) {
    let target_id = match nostr::EventId::from_hex(event_id) {
        Ok(id) => id,
        Err(e) => {
            tracing::debug!(event_id, emoji, "reaction add: invalid event ID: {e}");
            return;
        }
    };
    let builder = match buzz_sdk::build_reaction(target_id, emoji) {
        Ok(b) => b,
        Err(e) => {
            tracing::warn!(event_id, emoji, "reaction add: build failed: {e}");
            return;
        }
    };
    let event = match builder.sign_with_keys(&rest.keys) {
        Ok(e) => e,
        Err(e) => {
            tracing::warn!(event_id, emoji, "reaction add: sign failed: {e}");
            return;
        }
    };
    match tokio::time::timeout(REACTION_TIMEOUT, rest.submit_event(&event)).await {
        Ok(Ok(_)) => {}
        Ok(Err(e)) => tracing::debug!(event_id, emoji, "reaction add failed: {e}"),
        Err(_) => tracing::debug!(event_id, emoji, "reaction add timed out"),
    }
}

/// Best-effort: post a visible failure notice (kind:9) to a channel after a
/// batch is dead-lettered. Replies into the thread of `thread_tags` when the
/// triggering event was threaded. Errors are logged and swallowed — the
/// notice must never take down the main loop.
pub(crate) async fn post_failure_notice(
    rest: &crate::relay::RestClient,
    channel_id: Uuid,
    thread_tags: &ThreadTags,
    content: &str,
) {
    let Some(event) = build_failure_notice_event(&rest.keys, channel_id, thread_tags, content)
    else {
        return;
    };
    match tokio::time::timeout(Duration::from_secs(5), rest.submit_event(&event)).await {
        Ok(Ok(_)) => {}
        Ok(Err(e)) => tracing::warn!(channel = %channel_id, "failure notice failed: {e}"),
        Err(_) => tracing::warn!(channel = %channel_id, "failure notice timed out"),
    }
}

/// Build the signed failure-notice event published by [`post_failure_notice`].
pub(crate) fn build_failure_notice_event(
    keys: &nostr::Keys,
    channel_id: Uuid,
    thread_tags: &ThreadTags,
    content: &str,
) -> Option<nostr::Event> {
    let thread_ref = thread_tags.root_event_id.as_deref().and_then(|root| {
        let root_id = nostr::EventId::from_hex(root).ok()?;
        let parent_id = thread_tags
            .parent_event_id
            .as_deref()
            .and_then(|p| nostr::EventId::from_hex(p).ok())
            .unwrap_or(root_id);
        Some(buzz_sdk::ThreadRef {
            root_event_id: root_id,
            parent_event_id: parent_id,
        })
    });
    let builder = match buzz_sdk::build_message(
        channel_id,
        content,
        thread_ref.as_ref(),
        &[],
        false,
        &[],
        &[],
    ) {
        Ok(b) => b,
        Err(e) => {
            tracing::warn!(channel = %channel_id, "failure notice: build failed: {e}");
            return None;
        }
    };
    match builder.sign_with_keys(keys) {
        Ok(e) => Some(e),
        Err(e) => {
            tracing::warn!(channel = %channel_id, "failure notice: sign failed: {e}");
            None
        }
    }
}

/// Best-effort: remove a reaction via a signed kind:5 (NIP-09) deletion event.
///
/// Queries kind:7 reactions by our pubkey targeting the event, finds the matching
/// emoji, then submits a signed kind:5 deletion via `POST /events`.
/// Returns immediately on timeout or any error — reactions are cosmetic.
pub(crate) async fn reaction_remove(rest: &crate::relay::RestClient, event_id: &str, emoji: &str) {
    use nostr::{Alphabet, SingleLetterTag};

    // Step 1: query our kind:7 reactions targeting this event.
    let my_pubkey = rest.keys.public_key();
    let e_tag = SingleLetterTag::lowercase(Alphabet::E);
    let filter = nostr::Filter::new()
        .kind(nostr::Kind::Reaction)
        .author(my_pubkey)
        .custom_tags(e_tag, [event_id]);

    let resp = match tokio::time::timeout(Duration::from_millis(1_000), rest.query(&[filter])).await
    {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => {
            tracing::debug!(event_id, emoji, "reaction remove: query failed: {e}");
            return;
        }
        Err(_) => {
            tracing::debug!(event_id, emoji, "reaction remove: query timed out");
            return;
        }
    };

    // Find our reaction event with matching emoji content.
    let reid = resp.as_array().and_then(|events| {
        events.iter().find_map(|ev| {
            let content = ev.get("content")?.as_str()?;
            if content != emoji {
                return None;
            }
            ev.get("id")?.as_str().map(|s| s.to_string())
        })
    });

    let reid = match reid {
        Some(id) => id,
        None => {
            tracing::debug!(event_id, emoji, "reaction remove: no reaction event found");
            return;
        }
    };

    // Step 2: build and submit a signed kind:5 deletion for the reaction event.
    let target_id = match nostr::EventId::from_hex(&reid) {
        Ok(id) => id,
        Err(e) => {
            tracing::debug!(
                event_id,
                emoji,
                "reaction remove: invalid reaction event ID: {e}"
            );
            return;
        }
    };
    let builder = match buzz_sdk::build_remove_reaction(target_id) {
        Ok(b) => b,
        Err(e) => {
            tracing::warn!(event_id, emoji, "reaction remove: build failed: {e}");
            return;
        }
    };
    let event = match builder.sign_with_keys(&rest.keys) {
        Ok(e) => e,
        Err(e) => {
            tracing::warn!(event_id, emoji, "reaction remove: sign failed: {e}");
            return;
        }
    };
    match tokio::time::timeout(Duration::from_millis(1_000), rest.submit_event(&event)).await {
        Ok(Ok(_)) => {}
        Ok(Err(e)) => tracing::debug!(event_id, emoji, "reaction remove failed: {e}"),
        Err(_) => tracing::debug!(event_id, emoji, "reaction remove timed out"),
    }
}

/// Maximum concurrent reaction HTTP requests per fan-out call.
/// Prevents unbounded parallelism when a large batch of events arrives.
const REACTION_CONCURRENCY: usize = 10;

/// Add 💬 to all events, capped at `REACTION_CONCURRENCY` concurrent requests.
/// Awaited inline before the prompt fires.
async fn react_working(rest: &crate::relay::RestClient, event_ids: &[String]) {
    for chunk in event_ids.chunks(REACTION_CONCURRENCY) {
        futures_util::future::join_all(
            chunk
                .iter()
                .map(|eid| reaction_add(rest, eid, REACTION_WORKING)),
        )
        .await;
    }
}

/// Fire-and-forget: remove both 👀 and 💬 from all events. Spawned on turn complete.
/// Capped at `REACTION_CONCURRENCY` concurrent requests per chunk to avoid
/// unbounded HTTP fan-out on large batches.
async fn clear_reactions(rest: crate::relay::RestClient, event_ids: Vec<String>) {
    // Each event needs two removals (👀 and 💬); pair them and chunk by
    // REACTION_CONCURRENCY pairs so the total concurrent requests stay bounded.
    for chunk in event_ids.chunks(REACTION_CONCURRENCY) {
        futures_util::future::join_all(chunk.iter().flat_map(|eid| {
            [
                reaction_remove(&rest, eid, REACTION_SEEN),
                reaction_remove(&rest, eid, REACTION_WORKING),
            ]
        }))
        .await;
    }
}

#[cfg(test)]
#[path = "pool/tests.rs"]
pub(crate) mod tests;

#[cfg(test)]
#[path = "pool/startup_effort_tests.rs"]
mod startup_effort_tests;

#[cfg(test)]
#[path = "pool/model_switch_tests.rs"]
mod model_switch_tests;

#[cfg(all(test, unix))]
#[path = "pool/pi_prompt_tests.rs"]
mod pi_prompt_tests;
