//! Event queue state machine for buzz-acp.
//!
//! Manages per-channel event queues with per-channel in-flight tracking.
//! When the harness is ready to prompt the agent, it flushes the channel with
//! the oldest pending event, draining ALL events for that channel into a single
//! batch. Multiple channels can be in-flight simultaneously; each channel is
//! independent.
//!
//! ## Dedup modes
//!
//! - **Drop** (default) — while a prompt is in-flight for channel C, new events
//!   for channel C are silently dropped (debug-logged). Events for other channels
//!   still queue normally.
//! - **Queue** — all events accumulate; batched on the next flush cycle.

use nostr::{Event, ToBech32};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use uuid::Uuid;

use crate::prompt_project::PromptProjectInfo;

use crate::config::DedupMode;
use crate::scope::SessionScope;

/// Maximum events queued per session scope before oldest events are dropped.
///
/// Under the `channel` policy there is exactly one scope per channel, so this
/// is the historical per-channel cap. Under the `thread` policy it caps each
/// thread partition; the channel as a whole is additionally bounded by
/// [`MAX_PENDING_PER_CHANNEL`] so per-thread partitioning cannot multiply the
/// total admitted backlog.
const MAX_PENDING_PER_SCOPE: usize = 500;

/// Aggregate cap on events queued across ALL scopes of a single channel.
///
/// Preserves the pre-thread-scoping backlog protection: moving the per-scope
/// limit to “per thread” must not let one channel with many threads hold an
/// unbounded multiple of the old cap. Equal to [`MAX_PENDING_PER_SCOPE`] so a
/// single-scope channel behaves exactly as before.
const MAX_PENDING_PER_CHANNEL: usize = 500;

/// A key that identifies a queue partition (session scope).
///
/// Lets the queue's public API accept either a bare channel [`Uuid`] (treated
/// as a conversation scope — the pre-thread-scoping default, and what the
/// queue's own unit tests use) or an explicit [`SessionScope`] (what the
/// harness passes once a thread scope has been resolved at admission). This
/// keeps the large existing channel-keyed test suite compiling unchanged while
/// the hot path routes by full scope.
pub trait IntoScope {
    /// Convert into the owned [`SessionScope`] used as the partition key.
    fn into_scope(self) -> SessionScope;
}

impl IntoScope for SessionScope {
    fn into_scope(self) -> SessionScope {
        self
    }
}

impl IntoScope for &SessionScope {
    fn into_scope(self) -> SessionScope {
        self.clone()
    }
}

impl IntoScope for Uuid {
    fn into_scope(self) -> SessionScope {
        SessionScope::Conversation { channel_id: self }
    }
}

impl IntoScope for &Uuid {
    fn into_scope(self) -> SessionScope {
        SessionScope::Conversation { channel_id: *self }
    }
}

/// Maximum events drained into a single batch.
const MAX_BATCH_EVENTS: usize = 50;

/// Maximum retry attempts before a batch is dead-lettered.
pub(crate) const MAX_RETRIES: u32 = 10;

/// Base retry delay in seconds (doubled each attempt).
const BASE_RETRY_DELAY_SECS: u64 = 5;

/// Cap on retry delay in seconds.
const MAX_RETRY_DELAY_SECS: u64 = 300;

/// Buffer added to `max_turn_duration` to derive the in-flight deadline.
const IN_FLIGHT_DEADLINE_BUFFER_SECS: u64 = 100;

/// Default in-flight deadline: default max_turn (7200s) + 100s buffer.
const DEFAULT_IN_FLIGHT_DEADLINE_SECS: u64 = 7300;

/// An event waiting in the queue.
#[derive(Debug, Clone)]
pub struct QueuedEvent {
    pub channel_id: Uuid,
    /// Session scope resolved once at admission. Under `channel` policy this is
    /// always `Conversation { channel_id }`; under `thread` policy it is the
    /// canonical thread scope. The queue partitions on this, never on the
    /// channel alone. Invariant: `scope.channel_id() == channel_id`.
    pub scope: SessionScope,
    pub event: Event,
    pub received_at: Instant,
    /// Tag identifying which rule (or mode) matched this event.
    pub prompt_tag: String,
    /// Original-message routing for a kind:40003 edit, resolved once at
    /// admission. `None` for ordinary events and for edits whose original
    /// could not be fetched (routing then falls back to the edit target id).
    pub edit: Option<ResolvedEdit>,
    /// LOCAL DIVERGENCE: who the turn is for, as the author gate decided
    /// (`effective_prompt_author`): a workflow's requester rather than the
    /// relay that signed it. `None`: the signer.
    pub requester: Option<String>,
}

impl QueuedEvent {
    fn into_batch_event(self) -> BatchEvent {
        BatchEvent {
            event: self.event,
            prompt_tag: self.prompt_tag,
            received_at: self.received_at,
            edit: self.edit,
            requester: self.requester,
        }
    }
}

/// A single event inside a [`FlushBatch`].
#[derive(Debug, Clone)]
pub struct BatchEvent {
    pub event: Event,
    pub prompt_tag: String,
    pub received_at: Instant,
    /// See [`QueuedEvent::edit`].
    pub edit: Option<ResolvedEdit>,
    /// See [`QueuedEvent::requester`].
    pub requester: Option<String>,
}

impl BatchEvent {
    /// Event id that replies and reactions for this event should target: the
    /// visible original message for an edit, otherwise the event itself.
    pub fn routing_event_id(&self) -> String {
        reaction_target_id(&self.event)
    }

    /// Thread tags that route replies for this event. For an edit these are
    /// the original message's tags; the edit's own bare `e` tag is never a
    /// thread link. An unresolved edit routes as a top-level reply to its
    /// target (see [`routing_event_id`](Self::routing_event_id)).
    pub fn routing_thread_tags(&self) -> ThreadTags {
        routing_thread_tags(&self.event, self.edit.as_ref())
    }

    /// See [`reply_thread`].
    pub fn reply_thread(&self) -> String {
        reply_thread(&self.event, self.edit.as_ref())
    }

    /// See [`ReplyRoute`].
    pub fn reply_route(&self) -> ReplyRoute {
        let tags = self.routing_thread_tags();
        ReplyRoute {
            root_event_id: tags.root_event_id.map(|root| root.to_ascii_lowercase()),
            thread: self.reply_thread(),
            anchor: tags
                .parent_event_id
                .map(|parent| parent.to_ascii_lowercase()),
        }
    }
}

/// Where a turn's `<context>` sends ordinary replies, as far as the
/// native-steer guard needs to know.
///
/// A native steer adds a message to a running turn without a new `<context>`,
/// so the turn keeps replying where its own `<context>` points. A message may
/// be steered natively only when that destination is also right for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplyRoute {
    /// Routed thread root, lowercase; `None` for a top-level message.
    root_event_id: Option<String>,
    /// See [`reply_thread`].
    thread: String,
    /// LOCAL DIVERGENCE: the message's parent in its thread, lowercase, where
    /// [`resolve_reply_anchor`] answers it (the same depth it was asked at);
    /// `None` for a top-level message.
    anchor: Option<String>,
}

impl ReplyRoute {
    /// Whether a turn whose `<context>` was rendered for `self` also replies
    /// correctly to `incoming`.
    ///
    /// In a channel, a top-level message is answered in a new thread rooted at
    /// that message, so two messages share a destination only when they share
    /// a [`reply_thread`]. In a DM, a top-level message's `<context>` names no
    /// reply target (see `format_prompt`): every top-level DM message replies
    /// at the top of the same conversation. DM messages therefore share a
    /// destination when they share a thread root, including none.
    ///
    /// LOCAL DIVERGENCE: inside a thread a reply goes beside its question, so
    /// two messages also need the same anchor. In a channel, a top-level
    /// message's replies open its thread, the anchor a depth-1 reply has.
    pub fn accepts_steer(&self, incoming: &ReplyRoute, is_dm: bool) -> bool {
        if is_dm {
            self.root_event_id == incoming.root_event_id && self.anchor == incoming.anchor
        } else {
            let anchor = |route: &ReplyRoute| route.anchor.clone().unwrap_or(route.thread.clone());
            self.thread == incoming.thread && anchor(self) == anchor(incoming)
        }
    }
}

/// How the running turn's prompt routes replies, as the steer guard needs to
/// know.
///
/// The prompt task records each fact when it formats the turn's `<context>`.
/// The steer guard reads the recorded values instead of deriving them from
/// the incoming event again: channel metadata can become resolvable after the
/// turn starts, and the guard must apply the rule that matches the
/// `<context>` the agent actually received.
#[derive(Debug, Clone, Default)]
pub struct PromptRouting {
    is_dm: Arc<OnceLock<bool>>,
    trigger_anchor: Arc<OnceLock<bool>>,
}

impl PromptRouting {
    /// Record whether the prompt rendered the channel as a DM
    /// (`format_prompt`'s `is_dm`). Later calls are ignored: a turn has one
    /// `<context>`.
    pub fn record_dm(&self, is_dm: bool) {
        let _ = self.is_dm.set(is_dm);
    }

    /// The recorded DM classification; `None` until it is recorded.
    pub fn is_dm(&self) -> Option<bool> {
        self.is_dm.get().copied()
    }

    /// Record whether the prompt anchored replies to its triggering message
    /// rather than to the thread (see [`reply_anchor_is_trigger`]). Later
    /// calls are ignored.
    pub fn record_trigger_anchor(&self, trigger_anchor: bool) {
        let _ = self.trigger_anchor.set(trigger_anchor);
    }

    /// The recorded anchor kind; `None` before the prompt is formatted.
    pub fn trigger_anchor(&self) -> Option<bool> {
        self.trigger_anchor.get().copied()
    }
}

/// Reply destination of an in-flight turn, and how its prompt routed replies.
#[derive(Debug, Clone)]
struct InFlightReplyRoute {
    route: ReplyRoute,
    prompt: PromptRouting,
}

/// Why a batch's prior turn was cancelled — controls how `format_prompt`
/// frames the merged re-prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelReason {
    /// A new request should **supersede** the interrupted work
    /// (`MultipleEventHandling::Interrupt`).
    Interrupt,
    /// A message arrived while the agent was working; it should **continue**
    /// and incorporate the message if relevant
    /// (`MultipleEventHandling::Steer`, the default mid-turn path).
    Steer,
}

/// A batch of events to prompt the agent with.
#[derive(Debug, Clone)]
pub struct FlushBatch {
    pub channel_id: Uuid,
    /// The single session scope every event in this batch belongs to. Events
    /// from different scopes are never combined into one batch.
    pub scope: SessionScope,
    pub events: Vec<BatchEvent>,
    /// Events from a cancelled batch that triggered this re-prompt.
    /// Empty for normal (non-cancel) batches. When non-empty, `format_prompt()`
    /// produces a merged prompt with annotated sections, framed per
    /// [`cancel_reason`](Self::cancel_reason).
    pub cancelled_events: Vec<BatchEvent>,
    /// How the prior turn was cancelled, when [`cancelled_events`] is non-empty.
    /// `None` for normal (non-merge) batches; falls back to the gentler
    /// [`Steer`](CancelReason::Steer) framing if a merge somehow lacks a reason
    /// (see [`MergeFraming::for_reason`]).
    pub cancel_reason: Option<CancelReason>,
}

/// Per-channel event queue with per-channel in-flight enforcement.
///
/// # State Machine
///
/// ```text
/// State:
///   queues:               Map<channel_id, VecDeque<QueuedEvent>>  (capped at MAX_PENDING_PER_CHANNEL)
///   in_flight_channels:   HashSet<Uuid>
///   in_flight_deadlines:  Map<channel_id, Instant>                (auto-expire after in_flight_deadline)
///   retry_after:          Map<channel_id, Instant>
///   retry_counts:         Map<channel_id, u32>                    (dead-letter after MAX_RETRIES)
///   dedup_mode:           DedupMode
///
/// Transitions:
///   push(event):
///     if dedup_mode == Drop AND in_flight_channels.contains(event.channel_id):
///       debug log + discard
///     else if queues[channel].len() >= MAX_PENDING_PER_CHANNEL:
///       drop oldest (pop_front), warn, push_back new event
///     else:
///       queues[event.channel_id].push_back(event)
///
///   flush_next() → Option<FlushBatch>:
///     expire any stuck in-flight entries past their deadline
///     candidates = channels where queue non-empty
///                  AND NOT in in_flight_channels
///                  AND (no retry_after OR retry_after[c] <= now)
///     if candidates empty: return None
///     channel = pick candidate with oldest head event (min received_at)
///     events = drain up to MAX_BATCH_EVENTS from queues[channel]
///     in_flight_channels.insert(channel)
///     in_flight_deadlines.insert(channel, now + in_flight_deadline)
///     return Some(FlushBatch { channel, events })
///
///   mark_complete(channel_id):
///     in_flight_channels.remove(channel_id)
///     in_flight_deadlines.remove(channel_id)
///     retry_counts.remove(channel_id)
///     clean up expired retry_after entry if present
///
///   requeue(batch):
///     increment retry_counts[channel]
///     if retry_counts[channel] > MAX_RETRIES: dead-letter (log ERROR, return batch to caller)
///     else: push_front with original received_at, set exponential backoff retry_after with jitter
/// ```
pub struct EventQueue {
    queues: HashMap<SessionScope, VecDeque<QueuedEvent>>,
    in_flight_scopes: HashSet<SessionScope>,
    /// Per-scope deadline for auto-expiring stuck in-flight entries.
    in_flight_deadlines: HashMap<SessionScope, Instant>,
    /// Number of events in each in-flight batch (for expiry logging).
    in_flight_batch_sizes: HashMap<SessionScope, usize>,
    /// Reply route of each in-flight turn: the [`ReplyRoute`] of the batch
    /// event whose `<context>` routes the turn's replies (its last event).
    in_flight_reply_routes: HashMap<SessionScope, InFlightReplyRoute>,
    retry_after: HashMap<SessionScope, Instant>,
    /// Per-scope retry attempt counter for exponential backoff / dead-lettering.
    retry_counts: HashMap<SessionScope, u32>,
    dedup_mode: DedupMode,
    /// Events from cancelled batches, keyed by channel. Merged into the next
    /// `FlushBatch` for that channel as `cancelled_events` so `format_prompt()`
    /// can produce annotated "[Previous request — interrupted]" sections.
    cancelled_batches: HashMap<SessionScope, Vec<BatchEvent>>,
    /// Why each scope's cancelled batch was cancelled (steer vs interrupt).
    /// Set by `requeue_as_cancelled`, consumed by `flush_next` to set
    /// `FlushBatch::cancel_reason`. Keyed by scope, cleared on flush.
    cancel_reasons: HashMap<SessionScope, CancelReason>,
    /// Events withheld from `queues` while a goose-native steer is in flight
    /// for that event. Invisible to `flush_next` / `has_flushable_work` /
    /// `drain` (the events have been moved out of `queues`), so the queue's
    /// no-double-deliver invariant holds without any change to the hot drain
    /// path. Populated by [`mark_native_steer_pending`]; drained back to the
    /// queue front by [`release_native_steer`] (preserving original
    /// `received_at` fairness, same discipline as `requeue_preserve_timestamps`
    /// at line 453). Bulk recovery on in-flight deadline expiry is performed
    /// by `flush_next` / `has_flushable_work` (recover, not log-and-drop —
    /// the events were never delivered to the agent).
    withheld_native_steer: HashMap<SessionScope, Vec<QueuedEvent>>,
    /// Duration after which an in-flight channel is auto-expired as orphaned.
    /// Must be strictly greater than `max_turn_duration` so a turn running to
    /// the hard cap returns via `mark_complete` before the backstop fires.
    in_flight_deadline: Duration,
}

impl EventQueue {
    /// Create a new empty event queue with the given dedup mode.
    ///
    /// Uses [`DEFAULT_IN_FLIGHT_DEADLINE_SECS`] for the in-flight backstop.
    /// Call [`with_in_flight_deadline`](Self::with_in_flight_deadline) to
    /// derive the deadline from the configured `max_turn_duration`.
    pub fn new(dedup_mode: DedupMode) -> Self {
        Self {
            queues: HashMap::new(),
            in_flight_scopes: HashSet::new(),
            in_flight_deadlines: HashMap::new(),
            in_flight_batch_sizes: HashMap::new(),
            in_flight_reply_routes: HashMap::new(),
            retry_after: HashMap::new(),
            retry_counts: HashMap::new(),
            dedup_mode,
            cancelled_batches: HashMap::new(),
            cancel_reasons: HashMap::new(),
            withheld_native_steer: HashMap::new(),
            in_flight_deadline: Duration::from_secs(DEFAULT_IN_FLIGHT_DEADLINE_SECS),
        }
    }

    /// Set the in-flight backstop deadline from the configured max turn
    /// duration, preserving the 100s buffer for cancel-drain grace + respawn.
    pub fn with_in_flight_deadline(mut self, max_turn_duration_secs: u64) -> Self {
        self.in_flight_deadline =
            Duration::from_secs(max_turn_duration_secs + IN_FLIGHT_DEADLINE_BUFFER_SECS);
        self
    }

    /// Monotonically extend an existing in-flight deadline for `channel_id`.
    ///
    /// Called when a successful steer grants a fresh turn budget. The new
    /// deadline is `max(current, now + max_turn_secs + buffer)` — it never
    /// moves backward. If the channel is not in-flight (already completed
    /// via `mark_complete`), this is a no-op: a late ack never resurrects
    /// a deadline.
    pub fn extend_in_flight_deadline<K: IntoScope>(&mut self, scope: K, max_turn_secs: u64) {
        let scope = scope.into_scope();
        if let Some(current) = self.in_flight_deadlines.get_mut(&scope) {
            let extended = Instant::now()
                + Duration::from_secs(max_turn_secs + IN_FLIGHT_DEADLINE_BUFFER_SECS);
            if extended > *current {
                tracing::info!(
                    channel_id = %scope.channel_id(),
                    scope = %scope.telemetry_label(),
                    "extending in-flight deadline by {max_turn_secs}s + {IN_FLIGHT_DEADLINE_BUFFER_SECS}s buffer"
                );
                *current = extended;
            }
        }
    }

    /// Push an event into the queue for its channel.
    ///
    /// In [`DedupMode::Drop`], events for any currently in-flight channel are
    /// silently discarded (debug-logged).
    ///
    /// Returns `true` if the event was accepted, `false` if dropped.
    pub fn push(&mut self, event: QueuedEvent) -> bool {
        debug_assert_eq!(
            event.scope.channel_id(),
            event.channel_id,
            "QueuedEvent.scope must belong to its channel_id"
        );
        if matches!(self.dedup_mode, DedupMode::Drop)
            && self.in_flight_scopes.contains(&event.scope)
        {
            tracing::debug!(
                channel_id = %event.channel_id,
                scope = %event.scope.telemetry_label(),
                "dropping event for in-flight scope (drop mode)"
            );
            return false;
        }
        let channel_id = event.channel_id;
        let scope = event.scope.clone();
        let queue = self.queues.entry(scope.clone()).or_default();
        // Enforce per-scope depth cap: drop oldest in this partition.
        if queue.len() >= MAX_PENDING_PER_SCOPE {
            queue.pop_front();
            tracing::warn!(
                channel_id = %channel_id,
                scope = %scope.telemetry_label(),
                limit = MAX_PENDING_PER_SCOPE,
                "per-scope queue depth cap reached — dropped oldest event"
            );
        }
        queue.push_back(event);
        // Enforce the aggregate per-channel cap across all scopes so thread
        // partitioning cannot multiply the admitted backlog.
        self.enforce_channel_cap(channel_id);
        true
    }

    /// Total queued events across every scope belonging to `channel_id`.
    fn channel_event_total(&self, channel_id: Uuid) -> usize {
        self.queues
            .iter()
            .filter(|(s, _)| s.channel_id() == channel_id)
            .map(|(_, q)| q.len())
            .sum()
    }

    /// Drop the globally-oldest queued event(s) across a channel's scopes until
    /// its aggregate depth is within [`MAX_PENDING_PER_CHANNEL`]. Preserves
    /// cross-scope FIFO fairness by always evicting the oldest head event.
    fn enforce_channel_cap(&mut self, channel_id: Uuid) {
        while self.channel_event_total(channel_id) > MAX_PENDING_PER_CHANNEL {
            // Find the channel's scope whose head event is oldest.
            let victim = self
                .queues
                .iter()
                .filter(|(s, q)| s.channel_id() == channel_id && !q.is_empty())
                .min_by_key(|(_, q)| q.front().unwrap().received_at)
                .map(|(s, _)| s.clone());
            let Some(scope) = victim else { break };
            if let Some(q) = self.queues.get_mut(&scope) {
                q.pop_front();
                if q.is_empty() {
                    self.queues.remove(&scope);
                }
            }
            tracing::warn!(
                channel_id = %channel_id,
                limit = MAX_PENDING_PER_CHANNEL,
                "aggregate per-channel queue cap reached — dropped oldest event"
            );
        }
    }

    /// Try to flush the next batch.
    ///
    /// Returns `None` if all non-in-flight, non-throttled queues are empty.
    /// Otherwise picks the channel with the oldest pending event (FIFO fairness
    /// across channels), drains ALL events for that channel into a single batch,
    /// inserts into `in_flight_channels`, and returns the batch.
    pub fn flush_next(&mut self) -> Option<FlushBatch> {
        let now = Instant::now();

        // Auto-expire any stuck in-flight entries that missed mark_complete.
        let expired: Vec<SessionScope> = self
            .in_flight_deadlines
            .iter()
            .filter(|(_, deadline)| now >= **deadline)
            .map(|(scope, _)| scope.clone())
            .collect();
        for scope in expired {
            let lost_events = self.in_flight_batch_sizes.remove(&scope).unwrap_or(0);
            tracing::error!(
                channel_id = %scope.channel_id(),
                scope = %scope.telemetry_label(),
                lost_events,
                deadline_secs = self.in_flight_deadline.as_secs(),
                "BUG: in-flight scope expired without mark_complete — \
                 auto-releasing; {lost_events} dispatched event(s) orphaned"
            );
            self.in_flight_scopes.remove(&scope);
            self.in_flight_deadlines.remove(&scope);
            self.in_flight_reply_routes.remove(&scope);
            // Recover any withheld goose-native steer events for the expired
            // scope back to the queue front so normal dispatch delivers
            // them. Unlike the in-flight batch above (already delivered to a
            // now-hung prompt — nothing to recover), these events were never
            // delivered to the agent.
            self.recover_withheld_for_expired_scope(&scope);
        }

        // Find the scope whose head event has the oldest received_at,
        // excluding in-flight scopes and throttled scopes.
        let scope = self
            .queues
            .iter()
            .filter(|(scope, q)| {
                !q.is_empty()
                    && !self.in_flight_scopes.contains(scope)
                    && self.retry_after.get(scope).is_none_or(|&t| t <= now)
            })
            .min_by_key(|(_, q)| q.front().unwrap().received_at)
            .map(|(scope, _)| scope.clone());

        // Fallback: if no queued events are ready but a scope has cancelled
        // events waiting (e.g., explicit !cancel with no new @mention), flush
        // those as a regular batch (re-dispatch unchanged).
        let scope = match scope {
            Some(scope) => scope,
            None => {
                let cancelled_scope = self
                    .cancelled_batches
                    .keys()
                    .find(|scope| !self.in_flight_scopes.contains(scope))
                    .cloned();
                let scope = cancelled_scope?;
                // Move cancelled events into the regular events slot.
                // No new events to merge — re-dispatch the original batch.
                let cancelled = self.cancelled_batches.remove(&scope).unwrap_or_default();
                let cancel_reason = self.cancel_reasons.remove(&scope);
                self.in_flight_scopes.insert(scope.clone());
                self.in_flight_deadlines
                    .insert(scope.clone(), now + self.in_flight_deadline);
                self.in_flight_batch_sizes
                    .insert(scope.clone(), cancelled.len());
                self.record_in_flight_reply_route(&scope, &cancelled);
                return Some(FlushBatch {
                    channel_id: scope.channel_id(),
                    scope,
                    events: cancelled,
                    cancelled_events: vec![],
                    cancel_reason,
                });
            }
        };
        let channel_id = scope.channel_id();

        // Drain up to MAX_BATCH_EVENTS; leave any remainder in the queue.
        let queue = self.queues.entry(scope.clone()).or_default();
        let drain_count = MAX_BATCH_EVENTS.min(queue.len());
        let mut events: Vec<BatchEvent> = queue
            .drain(..drain_count)
            .map(QueuedEvent::into_batch_event)
            .collect();
        // Relay replay delivers stored events newest-first (`ORDER BY
        // created_at DESC`), but batch consumers — `format_prompt` scope and
        // reply-anchor selection — require the LAST event to be the newest.
        // Stable sort: same-second events keep delivery order.
        events.sort_by_key(|be| be.event.created_at);

        // Remove the queue entry if now empty.
        if self.queues.get(&scope).is_some_and(|q| q.is_empty()) {
            self.queues.remove(&scope);
        }

        self.in_flight_scopes.insert(scope.clone());
        self.in_flight_deadlines
            .insert(scope.clone(), now + self.in_flight_deadline);
        self.in_flight_batch_sizes
            .insert(scope.clone(), events.len());
        self.record_in_flight_reply_route(&scope, &events);

        // Merge any cancelled events stored by requeue_as_cancelled().
        let cancelled_events = self.cancelled_batches.remove(&scope).unwrap_or_default();
        let cancel_reason = if cancelled_events.is_empty() {
            self.cancel_reasons.remove(&scope);
            None
        } else {
            self.cancel_reasons.remove(&scope)
        };

        Some(FlushBatch {
            channel_id,
            scope,
            events,
            cancelled_events,
            cancel_reason,
        })
    }

    /// Earliest retry throttle for queued work not already in flight.
    ///
    /// Includes expired deadlines: an event-loop iteration can cross eligibility
    /// before it arms its timer. The caller must gate on idle pool capacity and
    /// dispatch when woken. Dispatch either makes the scope in-flight or releases
    /// it with `mark_complete`, which clears the expired throttle even when a
    /// busy session owner holds the batch. Empty/removed scopes never arm a timer.
    pub fn next_retry_deadline(&self) -> Option<Instant> {
        self.retry_after
            .iter()
            .filter(|(scope, _)| {
                !self.in_flight_scopes.contains(*scope)
                    && self.queues.get(*scope).is_some_and(|q| !q.is_empty())
            })
            .map(|(_, &deadline)| deadline)
            .min()
    }

    /// Mark the prompt for `channel_id` as complete.
    ///
    /// Removes the channel from `in_flight_channels` and `in_flight_deadlines`.
    ///
    /// If the channel was NOT requeued (no active `retry_after` throttle), the
    /// retry counter is reset — the channel is healthy and the next failure
    /// starts fresh. If the channel WAS requeued, `retry_counts` is left intact
    /// so the backoff sequence continues on the next attempt.
    ///
    /// Also cleans up any already-expired `retry_after` entry.
    pub fn mark_complete<K: IntoScope>(&mut self, scope: K) {
        let scope = scope.into_scope();
        self.in_flight_scopes.remove(&scope);
        self.in_flight_deadlines.remove(&scope);
        self.in_flight_batch_sizes.remove(&scope);
        self.in_flight_reply_routes.remove(&scope);
        let now = Instant::now();
        match self.retry_after.get(&scope) {
            // Active throttle → scope was requeued; keep retry_counts intact.
            Some(&deadline) if deadline > now => {}
            // Expired or absent throttle → successful completion; reset counter
            // and clean up the stale retry_after entry.
            Some(_) => {
                self.retry_after.remove(&scope);
                self.retry_counts.remove(&scope);
            }
            None => {
                self.retry_counts.remove(&scope);
            }
        }
    }

    /// Re-queue a batch of events that failed to process.
    ///
    /// Events are pushed back to the **front** of the channel's queue so they
    /// are processed first on the next flush cycle. This prevents event loss
    /// when session creation or `session/prompt` fails transiently.
    ///
    /// Original `received_at` timestamps are preserved so the channel retains
    /// its fairness position. The retry delay comes from exponential backoff,
    /// not from resetting received_at.
    ///
    /// After [`MAX_RETRIES`] attempts the batch is dead-lettered: logged at
    /// ERROR and returned to the caller (rather than requeued) so a visible
    /// failure notice can be posted to the channel. Returns `None` when the
    /// batch was requeued for another attempt.
    ///
    /// Note: does NOT remove from `in_flight_channels` — caller must call
    /// `mark_complete` separately.
    pub fn requeue(&mut self, batch: FlushBatch) -> Option<FlushBatch> {
        let channel_id = batch.channel_id;
        let scope = batch.scope.clone();
        let attempt = {
            let count = self.retry_counts.entry(scope.clone()).or_insert(0);
            *count += 1;
            *count
        };

        if attempt > MAX_RETRIES {
            tracing::error!(
                channel_id = %channel_id,
                attempt,
                events = batch.events.len(),
                "dead-lettering batch after {} retries — discarding {} events",
                MAX_RETRIES,
                batch.events.len(),
            );
            self.retry_counts.remove(&scope);
            // Also clear retry_after so fresh traffic on this scope isn't
            // throttled by stale backoff from the discarded poison batch.
            self.retry_after.remove(&scope);
            return Some(batch);
        }

        // Exponential backoff: BASE * 2^(attempt-1), capped at MAX, with ±20% jitter.
        let base_secs = BASE_RETRY_DELAY_SECS.saturating_mul(1u64 << (attempt - 1).min(6));
        let capped_secs = base_secs.min(MAX_RETRY_DELAY_SECS);
        // Jitter: multiply by 0.8..1.2 using subsecond nanos as entropy source.
        let jitter = {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .subsec_nanos();
            0.8 + (nanos as f64 / u32::MAX as f64) * 0.4
        };
        let delay = Duration::from_secs_f64(capped_secs as f64 * jitter);

        tracing::warn!(
            channel_id = %channel_id,
            attempt,
            max = MAX_RETRIES,
            delay_secs = delay.as_secs_f64(),
            events = batch.events.len(),
            "requeueing failed batch with backoff"
        );

        let queue = self.queues.entry(scope.clone()).or_default();
        // Push to front in reverse order so original order is preserved.
        for be in batch.events.into_iter().rev() {
            queue.push_front(QueuedEvent {
                channel_id,
                scope: scope.clone(),
                event: be.event,
                prompt_tag: be.prompt_tag,
                received_at: be.received_at, // preserve original timestamp (#46)
                edit: be.edit,
                requester: be.requester,
            });
        }
        // Enforce per-scope cap: trim oldest (back) events if requeue pushed
        // the partition over the limit. Without this, repeated requeue+push
        // cycles can grow the queue unboundedly.
        while queue.len() > MAX_PENDING_PER_SCOPE {
            queue.pop_back();
            tracing::warn!(
                channel_id = %channel_id,
                scope = %scope.telemetry_label(),
                limit = MAX_PENDING_PER_SCOPE,
                "requeue overflow — dropped oldest event to enforce cap"
            );
        }
        self.retry_after.insert(scope, Instant::now() + delay);
        self.enforce_channel_cap(channel_id);
        None
    }

    /// Re-queue a **complete** flushed batch preserving original `received_at`
    /// timestamps.
    ///
    /// Used when a batch was flushed but could not run — no agent was available,
    /// or the batch's session-owning worker was busy (thread-scope affinity
    /// hold) — so we retry without penalizing the scope's fairness position and
    /// without imposing a retry throttle.
    ///
    /// Restores the **entire** batch, not just `events`: any
    /// [`cancelled_events`](FlushBatch::cancelled_events) and their
    /// [`cancel_reason`](FlushBatch::cancel_reason) are returned to the pending
    /// cancelled-carryover so the next flush reconstructs the same merged
    /// (interrupt/steer) prompt. Dropping them here would silently lose the
    /// original request of an interrupted turn.
    ///
    /// Does NOT set `retry_after`. Does NOT remove from `in_flight_scopes` —
    /// caller must call `mark_complete` separately.
    pub fn requeue_preserve_timestamps(&mut self, batch: FlushBatch) {
        let channel_id = batch.channel_id;
        let scope = batch.scope.clone();

        // Restore cancelled carryover FIRST so it precedes any carryover a
        // concurrent cancel may have already staged for this scope, preserving
        // original-before-newer ordering. `flush_next` re-merges it as the next
        // batch's `cancelled_events`.
        if !batch.cancelled_events.is_empty() {
            let existing = self.cancelled_batches.remove(&scope).unwrap_or_default();
            let mut restored = batch.cancelled_events;
            restored.extend(existing);
            self.cancelled_batches.insert(scope.clone(), restored);
            if let Some(reason) = batch.cancel_reason {
                // Keep the most recent reason if one was already staged.
                self.cancel_reasons.entry(scope.clone()).or_insert(reason);
            }
        }

        let queue = self.queues.entry(scope.clone()).or_default();
        // Push to front in reverse order so original order is preserved.
        for be in batch.events.into_iter().rev() {
            queue.push_front(QueuedEvent {
                channel_id,
                scope: scope.clone(),
                event: be.event,
                prompt_tag: be.prompt_tag,
                received_at: be.received_at,
                edit: be.edit,
                requester: be.requester,
            });
        }
        // Enforce per-scope cap: trim newest (back) events if over limit.
        while queue.len() > MAX_PENDING_PER_SCOPE {
            queue.pop_back();
            tracing::warn!(
                channel_id = %channel_id,
                scope = %scope.telemetry_label(),
                limit = MAX_PENDING_PER_SCOPE,
                "requeue_preserve overflow — dropped newest event to enforce cap"
            );
        }
        self.enforce_channel_cap(channel_id);
    }

    /// Requeue a cancelled batch so its events appear as `cancelled_events`
    /// in the next `FlushBatch` for this channel (enabling the annotated
    /// merged-prompt format in `format_prompt()`).
    ///
    /// `reason` records why the turn was cancelled (steer vs interrupt) so the
    /// merged prompt is framed correctly. On a double-cancel, the most recent
    /// reason wins.
    ///
    /// Unlike `requeue_preserve_timestamps`, events are NOT pushed back into
    /// the generic queue — they are stored separately and merged by
    /// `flush_next()`. No retry throttle, no backoff.
    pub fn requeue_as_cancelled(&mut self, batch: FlushBatch, reason: CancelReason) {
        let scope = batch.scope.clone();
        let entry = self.cancelled_batches.entry(scope.clone()).or_default();
        // Preserve any already-cancelled events from a prior cancel (double-cancel).
        entry.extend(batch.cancelled_events);
        entry.extend(batch.events);
        self.cancel_reasons.insert(scope, reason);
    }

    /// Returns `true` if any channel has pending events that are not in-flight
    /// and not throttled by `retry_after`.
    ///
    /// Also auto-expires any stuck in-flight entries whose deadline has passed.
    /// This is a `&mut self` method so expiry can happen without requiring a
    /// full `flush_next` call.
    pub fn has_flushable_work(&mut self) -> bool {
        let now = Instant::now();

        // Auto-expire stuck in-flight entries (same logic as flush_next).
        let expired: Vec<SessionScope> = self
            .in_flight_deadlines
            .iter()
            .filter(|(_, deadline)| now >= **deadline)
            .map(|(scope, _)| scope.clone())
            .collect();
        for scope in expired {
            let lost_events = self.in_flight_batch_sizes.remove(&scope).unwrap_or(0);
            tracing::error!(
                channel_id = %scope.channel_id(),
                scope = %scope.telemetry_label(),
                lost_events,
                deadline_secs = self.in_flight_deadline.as_secs(),
                "BUG: in-flight scope expired without mark_complete — \
                 auto-releasing; {lost_events} dispatched event(s) orphaned"
            );
            self.in_flight_scopes.remove(&scope);
            self.in_flight_deadlines.remove(&scope);
            self.in_flight_reply_routes.remove(&scope);
            // Symmetric with the flush_next expiry block: recover withheld
            // goose-native steer events for the expired scope so they are
            // not permanently orphaned in the side table.
            self.recover_withheld_for_expired_scope(&scope);
        }

        self.queues.iter().any(|(scope, q)| {
            !q.is_empty()
                && !self.in_flight_scopes.contains(scope)
                && self.retry_after.get(scope).is_none_or(|&t| t <= now)
        }) || self
            .cancelled_batches
            .keys()
            .any(|scope| !self.in_flight_scopes.contains(scope))
    }

    /// Returns `true` if any undispatched work remains for a channel that is
    /// NOT currently in-flight — *including* work held back only by a
    /// `retry_after` backoff throttle.
    ///
    /// This is deliberately broader than [`has_flushable_work`](Self::has_flushable_work):
    /// that method excludes `retry_after`-throttled channels because they are
    /// not flushable *right now*, but the events are still queued and MUST be
    /// delivered once the backoff deadline passes. Idle-pool-sleep teardown
    /// must gate on this, not on flushability — a failed turn requeued with a
    /// future backoff deadline is real queued work, and sleeping on it (while
    /// the maintenance timer is disabled and lazy re-wake is itself gated by
    /// flushability) would strand the batch until unrelated traffic arrives.
    ///
    /// Covers the three tables where undispatched, non-in-flight work can
    /// live: non-empty `queues` (throttled or not), pending `cancelled_batches`,
    /// and `withheld_native_steer` events. Read-only (no in-flight expiry) —
    /// in-flight liveness is gated separately by [`has_in_flight`](Self::has_in_flight).
    pub fn has_undispatched_work(&self) -> bool {
        let has_queued = self
            .queues
            .iter()
            .any(|(scope, q)| !q.is_empty() && !self.in_flight_scopes.contains(scope));
        let has_cancelled = self
            .cancelled_batches
            .keys()
            .any(|scope| !self.in_flight_scopes.contains(scope));
        let has_withheld = self
            .withheld_native_steer
            .iter()
            .any(|(scope, v)| !v.is_empty() && !self.in_flight_scopes.contains(scope));
        has_queued || has_cancelled || has_withheld
    }

    /// Number of pending partitions (session scopes) with queued events.
    ///
    /// Under `channel` policy this equals the number of channels with pending
    /// events; under `thread` policy it counts distinct thread partitions.
    pub fn pending_channels(&self) -> usize {
        self.queues.len()
    }

    /// Whether `scope` still has work that can be reconstructed into a batch.
    ///
    /// Busy-owner hold timestamps are derived from pending queue state. Queue
    /// cap eviction can retire a scope without going through a pool cleanup
    /// path, so the dispatch loop uses this seam to prune orphaned holds before
    /// scheduling their deadline wakeups.
    pub(crate) fn has_pending_scope(&self, scope: &SessionScope) -> bool {
        self.queues
            .get(scope)
            .is_some_and(|queue| !queue.is_empty())
            || self
                .cancelled_batches
                .get(scope)
                .is_some_and(|events| !events.is_empty())
    }

    /// Number of queued events for a specific scope (or channel, treated as its
    /// conversation scope). Test-only.
    #[cfg(test)]
    pub fn queued_event_count<K: IntoScope>(&self, scope: K) -> usize {
        self.queues.get(&scope.into_scope()).map_or(0, |q| q.len())
    }

    /// Force a channel's retry-attempt counter to `count`, simulating `count`
    /// prior failed attempts without needing to drive fake flush/requeue
    /// cycles through the queue (which would leave artifact events behind).
    /// Test-only — lets integration tests outside this module exercise
    /// `requeue()`'s dead-letter threshold directly.
    #[cfg(test)]
    pub fn set_retry_count_for_test<K: IntoScope>(&mut self, scope: K, count: u32) {
        self.retry_counts.insert(scope.into_scope(), count);
    }

    /// Drop all queued (non-in-flight) events for a channel.
    ///
    /// Used when the agent is removed from a channel — any pending events
    /// for that channel are stale and should not be prompted. Does NOT
    /// affect in-flight prompts (those will complete normally; the agent
    /// may fail to act if it lost access, but that's handled by the relay).
    ///
    /// Also clears any `retry_after` throttle for the channel.
    ///
    /// Returns the visible event IDs that own lifecycle reactions for every
    /// dropped event — queued, cancelled carryover, and withheld native
    /// steers — so the caller can clean up any 👀 added at queue-push time.
    /// Edits report their original message (see [`reaction_target_id`]).
    pub fn drain_channel(&mut self, channel_id: Uuid) -> Vec<String> {
        // Channel-wide cleanup must find and clear EVERY child thread scope for
        // this channel, not just the conversation scope.
        let mut ids: Vec<String> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        let mut collect = |event: &Event| {
            let id = reaction_target_id(event);
            if seen.insert(id.clone()) {
                ids.push(id);
            }
        };
        self.queues.retain(|s, q| {
            if s.channel_id() != channel_id {
                return true;
            }
            q.iter().for_each(|e| collect(&e.event));
            false
        });
        self.cancelled_batches.retain(|s, events| {
            if s.channel_id() != channel_id {
                return true;
            }
            events.iter().for_each(|e| collect(&e.event));
            false
        });
        self.withheld_native_steer.retain(|s, events| {
            if s.channel_id() != channel_id {
                return true;
            }
            events.iter().for_each(|e| collect(&e.event));
            false
        });
        // Also purge side-tables for every scope of this channel.
        self.retry_after.retain(|s, _| s.channel_id() != channel_id);
        self.retry_counts
            .retain(|s, _| s.channel_id() != channel_id);
        self.cancel_reasons
            .retain(|s, _| s.channel_id() != channel_id);
        // Preserve in_flight_scopes AND in_flight_deadlines: the in-flight
        // task will eventually complete (calling mark_complete) or the deadline
        // will expire (auto-cleaning the scope). Removing deadlines without
        // removing in_flight_scopes would disable auto-expiry and leave a
        // wedged task permanently blocking the scope.
        ids
    }

    /// Whether a prompt is currently in-flight for the given scope (or channel,
    /// treated as its conversation scope).
    pub fn is_scope_in_flight<K: IntoScope>(&self, scope: K) -> bool {
        self.in_flight_scopes.contains(&scope.into_scope())
    }

    /// Whether a message with reply route `incoming` may be steered natively
    /// into the turn in flight for `scope`.
    ///
    /// A message whose route the running turn does not accept (see
    /// [`ReplyRoute::accepts_steer`]; possible whenever one session spans
    /// several reply destinations: the channel session policy, or a DM) must
    /// not be steered natively; the cancel+merge path re-dispatches it with
    /// its own full `<context>`.
    ///
    /// The rule follows how the running turn's prompt routed replies (see
    /// [`PromptRouting`]). Until the prompt task records its DM
    /// classification, `channel_is_dm` is the listener's own classification,
    /// where unresolved metadata counts as a DM. A channel the listener knows
    /// is not a DM also renders as one in the prompt, so the channel rule
    /// applies at once. Otherwise the prompt may render either way, and the
    /// answer is `false`.
    ///
    /// A channel turn inside a thread may anchor replies to its own trigger
    /// (see [`reply_anchor_is_trigger`]), a destination no other message
    /// shares. Such a turn accepts no native steer, and neither does one whose
    /// prompt has not yet recorded its anchor.
    pub fn in_flight_accepts_steer(
        &self,
        scope: &SessionScope,
        incoming: &ReplyRoute,
        channel_is_dm: bool,
    ) -> bool {
        let Some(running) = self.in_flight_reply_routes.get(scope) else {
            return false;
        };
        let is_dm = match running.prompt.is_dm() {
            Some(is_dm) => is_dm,
            None if !channel_is_dm => false,
            None => return false,
        };
        if !is_dm
            && running.route.root_event_id.is_some()
            && running.prompt.trigger_anchor() != Some(false)
        {
            return false;
        }
        running.route.accepts_steer(incoming, is_dm)
    }

    /// The cell in which the prompt task for `scope`'s in-flight turn records
    /// how it routed replies (see [`PromptRouting`]).
    pub fn in_flight_prompt_routing(&self, scope: &SessionScope) -> Option<PromptRouting> {
        self.in_flight_reply_routes
            .get(scope)
            .map(|running| running.prompt.clone())
    }

    fn record_in_flight_reply_route(&mut self, scope: &SessionScope, events: &[BatchEvent]) {
        match events.last() {
            Some(last) => {
                self.in_flight_reply_routes.insert(
                    scope.clone(),
                    InFlightReplyRoute {
                        route: last.reply_route(),
                        prompt: PromptRouting::default(),
                    },
                );
            }
            None => {
                self.in_flight_reply_routes.remove(scope);
            }
        }
    }

    /// Whether any scope currently has a turn in flight.
    pub fn has_in_flight(&self) -> bool {
        !self.in_flight_scopes.is_empty()
    }

    // ── Goose-native steer withhold (side table) ──────────────────────────
    //
    // While a goose-native `_goose/unstable/session/steer` write is in flight
    // for a specific queued event, that event is moved out of `queues` into
    // `withheld_native_steer` so `flush_next` / `has_flushable_work` / the
    // contiguous drain at line 285 cannot see it — closing the race window
    // between `mark_complete` (which clears `in_flight_channels`) and the
    // ack arriving on the main loop. On `Success` the event is consumed
    // (`remove_event`); on `Err` / `PromptCompletedNeutral` it is released
    // back to the queue front (`release_native_steer`), preserving its
    // original `received_at` for FIFO fairness.

    /// Move a queued event out of `queues[channel_id]` into the side table
    /// to withhold it from `flush_next` while a goose-native steer is in
    /// flight.
    ///
    /// Returns `true` if the event was found and withheld, `false` if the
    /// event id was not present in `queues[channel_id]` (race-safe no-op:
    /// the event may have already been drained, removed, or never queued).
    ///
    /// Must be called synchronously from the mode-gate fork immediately
    /// after `pool.send_steer` returns `Ok(())` and before any watcher task
    /// is spawned, so the withhold is established before `mark_complete` /
    /// any subsequent `flush_next` tick can run.
    pub fn mark_native_steer_pending<K: IntoScope>(&mut self, scope: K, event_id: &str) -> bool {
        let scope = scope.into_scope();
        let Some(q) = self.queues.get_mut(&scope) else {
            return false;
        };
        let Some(pos) = q.iter().position(|qe| qe.event.id.to_hex() == event_id) else {
            return false;
        };
        let qe = q
            .remove(pos)
            .expect("position came from iter so remove must succeed");
        if q.is_empty() {
            self.queues.remove(&scope);
        }
        self.withheld_native_steer
            .entry(scope)
            .or_default()
            .push(qe);
        true
    }

    /// Release a single withheld event back to the front of
    /// `queues[channel_id]`, preserving its original `received_at`.
    ///
    /// Called on `SteerAck::Err(_)` and `SteerAck::PromptCompletedNeutral`
    /// (delivery unknown after prompt completion; restoring queued event
    /// for normal dispatch). Idempotent: a no-op if the event was already
    /// removed or never withheld.
    ///
    /// Push-to-front matches the discipline of `requeue_preserve_timestamps`
    /// at line 453, preserving fairness across channels.
    pub fn release_native_steer<K: IntoScope>(&mut self, scope: K, event_id: &str) {
        let scope = scope.into_scope();
        let Some(entries) = self.withheld_native_steer.get_mut(&scope) else {
            return;
        };
        let Some(pos) = entries
            .iter()
            .position(|qe| qe.event.id.to_hex() == event_id)
        else {
            return;
        };
        let qe = entries.remove(pos);
        if entries.is_empty() {
            self.withheld_native_steer.remove(&scope);
        }
        let channel_id = scope.channel_id();
        // Push to FRONT so original `received_at` keeps the event at the head
        // of the scope's queue. Per-scope cap is enforced below in case
        // a flood of events arrived during the ack window.
        let queue = self.queues.entry(scope.clone()).or_default();
        queue.push_front(qe);
        while queue.len() > MAX_PENDING_PER_SCOPE {
            queue.pop_back();
            tracing::warn!(
                channel_id = %channel_id,
                scope = %scope.telemetry_label(),
                limit = MAX_PENDING_PER_SCOPE,
                "release_native_steer overflow — dropped newest event to enforce cap"
            );
        }
        self.enforce_channel_cap(channel_id);
    }

    /// Drop a specific event by id from both the side table and the main
    /// queue.
    ///
    /// Called on `SteerAck::Success` — the agent received the steer, so the
    /// event has been "delivered" via the non-cancelling path and must not
    /// be redelivered via normal dispatch. Idempotent across both stores.
    pub fn remove_event<K: IntoScope>(&mut self, scope: K, event_id: &str) {
        let scope = scope.into_scope();
        if let Some(entries) = self.withheld_native_steer.get_mut(&scope) {
            entries.retain(|qe| qe.event.id.to_hex() != event_id);
            if entries.is_empty() {
                self.withheld_native_steer.remove(&scope);
            }
        }
        if let Some(q) = self.queues.get_mut(&scope) {
            q.retain(|qe| qe.event.id.to_hex() != event_id);
            if q.is_empty() {
                self.queues.remove(&scope);
            }
        }
    }

    /// Bulk-release every withheld event for `channel_id` back to the queue
    /// front, preserving relative FIFO order.
    ///
    /// Called from the `in_flight_deadline` expiry blocks in
    /// `flush_next` and `has_flushable_work` — if a steer ack never arrives
    /// (read loop hung, watcher never posted), the withheld events would
    /// otherwise be permanently orphaned. Recover, do not log-and-drop: the
    /// events were never delivered to the agent, so normal dispatch must
    /// have a chance to deliver them.
    ///
    /// Iterates the stored entries in reverse so per-entry `push_front`
    /// composes to original-FIFO order at the queue front (same discipline
    /// as `requeue_preserve_timestamps` at line 453).
    fn recover_withheld_for_expired_scope(&mut self, scope: &SessionScope) {
        let Some(entries) = self.withheld_native_steer.remove(scope) else {
            return;
        };
        let n = entries.len();
        let channel_id = scope.channel_id();
        let queue = self.queues.entry(scope.clone()).or_default();
        for qe in entries.into_iter().rev() {
            queue.push_front(qe);
        }
        while queue.len() > MAX_PENDING_PER_SCOPE {
            queue.pop_back();
            tracing::warn!(
                channel_id = %channel_id,
                scope = %scope.telemetry_label(),
                limit = MAX_PENDING_PER_SCOPE,
                "withheld-steer recovery overflow — dropped newest event to enforce cap"
            );
        }
        self.enforce_channel_cap(channel_id);
        tracing::warn!(
            channel_id = %channel_id,
            scope = %scope.telemetry_label(),
            recovered = n,
            "in-flight expiry recovered withheld steer event(s) — \
             steer ack never arrived; normal dispatch will deliver"
        );
    }

    /// Compact expired metadata entries to prevent unbounded map growth.
    ///
    /// Removes `retry_after` entries whose deadline has already passed, and
    /// cleans up orphaned `retry_counts` entries for channels that have no
    /// queued events, no active throttle, and no in-flight prompt. Without
    /// this, channels that completed their retry cycle but never received
    /// fresh traffic would leak a `u32` entry in `retry_counts` indefinitely.
    ///
    /// The in-flight guard is critical: a channel whose throttle expired and
    /// whose queue is empty because it was flushed may still have a retry
    /// attempt in flight. Removing its `retry_counts` would reset the
    /// backoff sequence if that attempt fails and requeues.
    ///
    /// Should be called periodically from the main event loop (e.g., every
    /// 30 seconds). `flush_next` and `has_flushable_work` handle in-flight
    /// expiry inline; this covers the `retry_after` and `retry_counts` maps.
    pub fn compact_expired_state(&mut self) {
        let now = Instant::now();
        self.retry_after.retain(|_, deadline| *deadline > now);
        // Remove retry_counts for channels with no active throttle, no
        // queued events, AND no in-flight prompt — they completed their
        // retry cycle and are truly idle.
        self.retry_counts.retain(|scope, _| {
            self.retry_after.contains_key(scope)
                || self.queues.get(scope).is_some_and(|q| !q.is_empty())
                || self.in_flight_scopes.contains(scope)
        });
    }
}

impl Default for EventQueue {
    fn default() -> Self {
        Self::new(DedupMode::Drop)
    }
}

/// Parsed thread relationship from NIP-10 `e` tags.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ThreadTags {
    /// Root event ID (hex). Present for all thread replies.
    pub root_event_id: Option<String>,
    /// Parent event ID (hex). For direct replies to root, equals root.
    pub parent_event_id: Option<String>,
    /// Mentioned pubkeys from `p` tags (hex).
    pub mentioned_pubkeys: Vec<String>,
}

/// Original-message routing recovered for a kind:40003 edit event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedEdit {
    /// Id of the edited original message, taken from the edit's `e` tag and
    /// verified against the fetched original's id and signature.
    pub target_event_id: String,
    /// NIP-10 thread tags parsed from the fetched original message. A
    /// top-level original has no root; a threaded reply carries its root.
    pub target_thread_tags: ThreadTags,
}

/// Return the original message id targeted by a kind:40003 edit event.
///
/// Edit events deliberately use a bare two-element `e` tag; this is not the
/// deprecated positional NIP-10 thread format and must not be accepted by
/// [`parse_thread_tags`] for other event kinds.
pub fn edit_target_id(event: &Event) -> Option<String> {
    if u32::from(event.kind.as_u16()) != buzz_core::kind::KIND_STREAM_MESSAGE_EDIT {
        return None;
    }
    event.tags.iter().find_map(|tag| {
        let parts = tag.as_slice();
        if parts.first().map(String::as_str) != Some("e") {
            return None;
        }
        parts
            .get(1)
            .and_then(|target| nostr::EventId::from_hex(target).ok())
            .map(|target| target.to_hex())
    })
}

/// Event ID that should own lifecycle reactions and reply anchors for an
/// inbound event.
///
/// Kind:40003 edits are auxiliary events that do not render as timeline rows,
/// so their seen/working reactions and replies belong on the visible original
/// message. This holds even when fetching the original failed.
pub(crate) fn reaction_target_id(event: &Event) -> String {
    edit_target_id(event).unwrap_or_else(|| event.id.to_hex())
}

/// The thread that replies to `event` belong to: its routed thread root, or
/// the routed event itself when it is top-level (a reply opens a thread
/// rooted there). Lowercase, so equivalent hex spellings compare equal.
///
/// This is the thread-session key. Outside DMs it also decides whether a
/// message may be steered natively into a running turn (see [`ReplyRoute`]).
pub(crate) fn reply_thread(event: &Event, edit: Option<&ResolvedEdit>) -> String {
    routing_thread_tags(event, edit)
        .root_event_id
        .unwrap_or_else(|| reaction_target_id(event))
        .to_ascii_lowercase()
}

/// Thread tags that route replies for `event`. See
/// [`BatchEvent::routing_thread_tags`].
pub(crate) fn routing_thread_tags(event: &Event, edit: Option<&ResolvedEdit>) -> ThreadTags {
    if edit_target_id(event).is_none() {
        return parse_thread_tags(event);
    }
    match edit {
        Some(edit) => edit.target_thread_tags.clone(),
        None => ThreadTags {
            mentioned_pubkeys: parse_thread_tags(event).mentioned_pubkeys,
            ..ThreadTags::default()
        },
    }
}

/// Parse NIP-10 thread tags from a Nostr event.
///
/// Marker parsing and the (root, reply) → (root, parent) collapse are delegated
/// to [`buzz_core::nip10`] so ACP anchoring reads ancestry exactly as relay
/// ingest does. Only `p`-tag mention collection is local to ACP.
///
/// Consequences of sharing the resolver:
/// - A malformed (non-64-hex) marker id is ignored, never a thread link —
///   restoring parity with ingest (ACP previously counted it).
/// - A lone `root` marker (no `reply`) is top-level, not a reply — again
///   matching ingest.
pub fn parse_thread_tags(event: &Event) -> ThreadTags {
    let markers = buzz_core::nip10::parse_thread_markers(&event.tags);
    let (root_event_id, parent_event_id) = match markers.resolve() {
        Some((root, parent)) => (Some(root), Some(parent)),
        None => (None, None),
    };

    let mentions = event
        .tags
        .iter()
        .filter_map(|tag| {
            let parts = tag.as_slice();
            (parts.len() >= 2 && parts[0] == "p").then(|| parts[1].clone())
        })
        .collect();

    ThreadTags {
        root_event_id,
        parent_event_id,
        mentioned_pubkeys: mentions,
    }
}

/// Extract a leading slash command from message content.
///
/// ACP connectors (claude-agent-acp, codex-acp) detect slash commands by
/// checking whether the **first** prompt content block starts with `/`. Buzz
/// users must @mention an agent to reach it, so the wire content is typically
/// `"@Eva /goal ship it"`. This strips leading mention tokens — `@word`,
/// multi-word display names from `known_names`, and NIP-27 `nostr:npub1…` /
/// `nostr:nprofile1…` references — and returns the remainder iff it is a
/// slash command.
///
/// Returns `Some("/goal ship it")` when the first non-mention token starts
/// with `/` followed by an ASCII alphanumeric; `None` otherwise. A `/`
/// appearing later in the text (e.g. `"@Eva see /tmp/foo"`) never matches.
pub fn extract_slash_command(content: &str, known_names: &[&str]) -> Option<String> {
    // Longest-first so "Dawn Smith" wins over "Dawn".
    let mut names: Vec<&str> = known_names
        .iter()
        .copied()
        .filter(|n| !n.trim().is_empty())
        .collect();
    names.sort_by_key(|n| std::cmp::Reverse(n.len()));

    let mut rest = content.trim_start();
    loop {
        if rest.starts_with("nostr:npub1") || rest.starts_with("nostr:nprofile1") {
            // NIP-27 inline reference — skip the whole token.
            let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
            rest = rest[end..].trim_start();
        } else if let Some(after_at) = rest.strip_prefix('@') {
            // Known display names first (longest match wins, case-insensitive,
            // must end at whitespace or end-of-string), then a single-word
            // token of the characters Buzz allows in plain @mentions.
            let name_len = names
                .iter()
                .find_map(|name| {
                    let candidate = after_at.get(..name.len())?;
                    if !candidate.eq_ignore_ascii_case(name) {
                        return None;
                    }
                    match after_at[name.len()..].chars().next() {
                        None => Some(name.len()),
                        Some(c) if c.is_whitespace() => Some(name.len()),
                        _ => None,
                    }
                })
                .or_else(|| {
                    let len = after_at
                        .find(|c: char| {
                            !(c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_')
                        })
                        .unwrap_or(after_at.len());
                    (len > 0).then_some(len)
                });
            let len = name_len?; // bare '@' — not a mention
            rest = after_at[len..].trim_start();
        } else {
            break;
        }
    }

    let mut chars = rest.chars();
    (chars.next() == Some('/') && chars.next().is_some_and(|c| c.is_ascii_alphanumeric()))
        .then(|| rest.to_string())
}

/// Return the slash command for a batch, if it qualifies for pass-through.
///
/// Pass-through is deliberately conservative: exactly one event, no cancelled
/// carryover (a cancel + re-prompt needs the merged context format), and
/// content that is a slash command after leading mentions.
pub fn slash_command_for_batch(batch: &FlushBatch, known_names: &[&str]) -> Option<String> {
    if batch.events.len() != 1 || !batch.cancelled_events.is_empty() {
        return None;
    }
    extract_slash_command(&batch.events[0].event.content, known_names)
}

/// Conversation context fetched by the harness before prompting.
#[derive(Debug, Clone)]
pub enum ConversationContext {
    /// Thread context for a reply event.
    Thread {
        messages: Vec<ContextMessage>,
        /// Exact visible count when complete; otherwise a proven lower bound.
        total: usize,
        /// Whether the fetched context included the thread-opening event.
        /// A reply-only window cannot be treated as complete even when it was
        /// not capped by the configured message limit.
        root_present: bool,
        /// Whether replies exceeded the configured display window.
        truncated: bool,
    },
    /// DM conversation history.
    Dm {
        messages: Vec<ContextMessage>,
        /// Exact visible count when below the fetch limit; otherwise a lower bound.
        total: usize,
        /// Whether the fetch filled its configured window and may omit history.
        truncated: bool,
    },
    /// Recent history of a channel, for a mention that is not a thread reply.
    ///
    /// Unlike a thread there is no root to anchor on, so this is simply the
    /// newest messages in the channel — including messages that live inside
    /// threads, since a Nostr filter cannot exclude them and a decision reached
    /// in a thread is still a decision the agent needs.
    Channel {
        messages: Vec<ContextMessage>,
        total: usize,
        truncated: bool,
    },
}

/// A single message in a conversation context section.
#[derive(Debug, Clone)]
pub struct ContextMessage {
    /// Nostr event ID. Legacy REST fixtures may omit it, in which case it is
    /// empty and cannot participate in delivery deduplication.
    pub event_id: String,
    pub pubkey: String,
    pub timestamp: String,
    pub content: String,
}

/// Channel metadata for prompt formatting.
#[derive(Debug, Clone, Default)]
pub struct PromptChannelInfo {
    pub name: String,
    pub channel_type: String,
    /// Channel description from the kind-39000 `about` tag, if present.
    pub description: Option<String>,
    /// Listed NIP-MP project whose home channel this is, when one exists.
    pub project: Option<PromptProjectInfo>,
}

/// Minimal profile fields needed to label users in ACP prompts.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PromptProfile {
    pub display_name: Option<String>,
    pub nip05_handle: Option<String>,
    /// True when this pubkey's kind:0 profile carries a NIP-OA `auth` tag,
    /// i.e. it is an owned agent rather than a human. Used to gate reply-anchor
    /// flattening (UX routing heuristic, not a security boundary).
    pub is_agent: bool,
}

/// Pubkey-keyed profile lookup used while formatting ACP prompts.
pub type PromptProfileLookup = HashMap<String, PromptProfile>;

/// Normalize a pubkey for HashMap lookup (trim + lowercase). No validation —
/// the key just needs to match what `parse_profile_lookup_response` stored.
/// See also: `normalize_prompt_pubkey` in pool.rs (validates 64-char hex).
fn normalize_lookup_key(pubkey: &str) -> String {
    pubkey.trim().to_ascii_lowercase()
}

/// Max display-name length in rendered prompts. Nostr names are unbounded;
/// this caps prompt bloat from unusually long profiles.
const MAX_PROMPT_LABEL_LEN: usize = 64;

/// Sanitize a profile label for safe embedding in prompt structure.
/// Strips control characters (newlines, tabs, etc.) that could break
/// prompt formatting, and truncates to [`MAX_PROMPT_LABEL_LEN`].
fn sanitize_prompt_label(raw: &str) -> Option<String> {
    let clean: String = raw
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_PROMPT_LABEL_LEN)
        .collect();
    if clean.is_empty() {
        None
    } else {
        Some(clean)
    }
}

fn resolve_prompt_label(
    pubkey: &str,
    profile_lookup: Option<&PromptProfileLookup>,
) -> Option<String> {
    let profile = profile_lookup?.get(&normalize_lookup_key(pubkey))?;

    profile
        .display_name
        .as_deref()
        .and_then(sanitize_prompt_label)
        .or_else(|| {
            profile
                .nip05_handle
                .as_deref()
                .and_then(sanitize_prompt_label)
        })
}

fn format_prompt_actor(pubkey: &str, profile_lookup: Option<&PromptProfileLookup>) -> String {
    match resolve_prompt_label(pubkey, profile_lookup) {
        Some(label) => format!("{label} ({pubkey})"),
        None => pubkey.to_string(),
    }
}

/// Format the per-event `[Event]` block for a single [`BatchEvent`].
///
/// Includes: event_id, channel (name + UUID), kind, sender (hex + npub),
/// time, content, all tags (never stripped), and parsed structural fields.
///
/// Reused by the goose-native steer path (lib.rs mode-gate) to render the
/// single withheld event for delivery via `_goose/unstable/session/steer`,
/// without paying for the batch-level context blocks the in-flight turn
/// already has.
pub(crate) fn format_event_block(
    channel_id: Uuid,
    channel_info: Option<&PromptChannelInfo>,
    be: &BatchEvent,
    profile_lookup: Option<&PromptProfileLookup>,
) -> String {
    let hex = be.event.pubkey.to_hex();
    let npub = be.event.pubkey.to_bech32().unwrap_or_else(|_| hex.clone());

    let time = chrono::DateTime::from_timestamp(be.event.created_at.as_secs() as i64, 0)
        .map(|dt| dt.to_rfc3339())
        .unwrap_or_else(|| be.event.created_at.as_secs().to_string());

    let kind = be.event.kind.as_u16() as u32;
    let event_id = be.event.id.to_hex();

    let channel_display = match channel_info {
        Some(ci) => format!("{} (#{channel_id})", ci.name),
        None => channel_id.to_string(),
    };

    let mut block = format!(
        "Event ID: {event_id}\n\
         Channel: {channel_display}\n\
         Kind: {kind}\n\
         From: {}\n\
         Time: {time}\n\
         Content: {}",
        match resolve_prompt_label(&hex, profile_lookup) {
            Some(label) => format!("{label} (npub: {npub}, hex: {hex})"),
            None => format!("{npub} (hex: {hex})"),
        },
        be.event.content,
    );

    // Always include tags — they carry structural information.
    let tags_json: Vec<&[String]> = be.event.tags.iter().map(|t| t.as_slice()).collect();
    if let Ok(tags_str) = serde_json::to_string(&tags_json) {
        block.push_str(&format!("\nTags: {tags_str}"));
    }

    // An edit's structural fields describe its original message: the edit
    // itself is an auxiliary event whose bare `e` tag names that original.
    if let Some(target) = edit_target_id(&be.event) {
        let note = if be.edit.is_some() {
            "Content replaces the original; reply and react to the original, not this edit event."
        } else {
            "Content replaces the original (original could not be fetched); reply and react to the original, not this edit event."
        };
        block.push_str(&format!("\nEdit of: {target}. {note}"));
    }

    // Parsed structural fields.
    let thread = be.routing_thread_tags();
    let mut parsed_parts = Vec::new();
    if let Some(ref p) = thread.parent_event_id {
        if thread.root_event_id.as_ref() != Some(p) {
            parsed_parts.push(format!("parent={p}"));
        }
    }
    if let Some(ref r) = thread.root_event_id {
        parsed_parts.push(format!("root={r}"));
    }
    if !thread.mentioned_pubkeys.is_empty() {
        parsed_parts.push(format!(
            "mentions=[{}]",
            thread
                .mentioned_pubkeys
                .iter()
                .map(|pubkey| format_prompt_actor(pubkey, profile_lookup))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    if !parsed_parts.is_empty() {
        block.push_str(&format!("\nParsed: {}", parsed_parts.join(", ")));
    }

    block
}

/// Append the top-level reply instruction.
///
/// A mention at the channel top level is answered there — threads collapse
/// behind a "1 reply" affordance, which makes multi-agent discussion
/// (consensus, orchestration) unreadable without expanding each one. Applies to
/// top-level and DM turns, including agent-to-agent ones, which upstream leaves
/// free to nest — but only for an agent whose session spans the channel. One
/// kept per thread answers in a new thread instead; see
/// [`append_new_thread_reply_instruction`].
///
/// A mention *inside* a thread is the other case entirely — see
/// [`append_thread_reply_instruction`].
fn append_top_level_reply_instruction(s: &mut String) {
    s.push_str(
        "\nIMPORTANT: For ordinary replies in this turn, post at the channel \
         top level — call `buzz messages send` WITHOUT `--reply-to`, so the \
         reply appears inline in the channel. Do NOT reply into any existing \
         thread. Use `--reply-to` only if the human explicitly asks you to \
         thread the reply.",
    );
}

/// Append the in-thread reply instruction.
///
/// Answering a thread mention at the channel top level strands the reply away
/// from the messages it responds to, and the thread it was asked in keeps
/// showing no answer. So thread turns stay threaded even though top-level turns
/// are flattened.
///
/// `event_id` is the triggering message's PARENT (see [`resolve_reply_anchor`]),
/// which places the reply at the same depth as the question it answers.
fn append_thread_reply_instruction(s: &mut String, event_id: &str) {
    s.push_str(&format!(
        "\nIMPORTANT: This turn is inside a thread. Reply at the same level you \
         were asked at: use `--reply-to {event_id}` on `buzz messages send`, \
         which places your reply directly alongside the message you are \
         answering. Do NOT post at the channel top level, and do NOT jump to the \
         thread root, unless the human explicitly asks for a different level."
    ));
}

/// Append the reply instruction for a top-level question to a thread-scoped
/// agent.
///
/// Under "Each thread" a top-level mention opens a session rooted at that
/// message, so the thread under it *is* the conversation. A flat answer lands
/// outside it, and the human's natural follow-up — another top-level message —
/// derives a fresh scope that has never seen the exchange. Answering in the new
/// thread keeps the follow-up inside the session that holds the context.
///
/// `event_id` is the triggering message, which is also the scope's root.
fn append_new_thread_reply_instruction(s: &mut String, event_id: &str) {
    s.push_str(&format!(
        "\nIMPORTANT: You were asked at the channel top level, and your \
         conversation is kept per thread. Answer in a new thread under that \
         message: use `--reply-to {event_id}` on `buzz messages send`. Do NOT \
         post at the channel top level — a reply there falls outside this \
         conversation, and a follow-up to it would start without it."
    ));
}

/// Decide whether a turn is human-facing for reply-anchor purposes.
///
/// A turn is human-facing when the triggering sender is a human, OR a human
/// (other than this agent) is tagged in the triggering event. Identity comes
/// from `PromptProfile::is_agent` (NIP-OA auth tag), not raw `p`-tag presence:
/// agent-only mentions must not force flattening. When a participant cannot be
/// classified (no profile fetched), it is treated as human — humans must not
/// lose thread visibility to a misclassification.
fn turn_is_human_facing(
    sender_pubkey: &str,
    thread_tags: &ThreadTags,
    profile_lookup: Option<&PromptProfileLookup>,
) -> bool {
    let is_agent = |pubkey: &str| -> bool {
        profile_lookup
            .and_then(|m| m.get(&normalize_lookup_key(pubkey)))
            .map(|p| p.is_agent)
            // Unknown identity → treat as human (fail open for visibility).
            .unwrap_or(false)
    };

    if !is_agent(sender_pubkey) {
        return true;
    }
    thread_tags.mentioned_pubkeys.iter().any(|pk| !is_agent(pk))
}

/// Resolve the `--reply-to` anchor for a turn.
///
/// In a thread → the triggering event's PARENT, so the agent answers at the same
/// depth it was asked at: its reply becomes a sibling of the question rather
/// than jumping up to the thread root. Anchoring to the root instead makes a
/// reply to a depth-2 question surface at depth 1, detached from what it
/// answers.
///
/// This ignores [`turn_is_human_facing`] deliberately — a depth rule that
/// depends on who spoke is harder to predict than one that always mirrors.
///
/// Top-level → the triggering event id for human-facing turns, `None` for
/// agent↔agent. Both top-level branches post flat and ignore it either way.
fn resolve_reply_anchor(
    sender_pubkey: &str,
    thread_tags: &ThreadTags,
    triggering_event_id: &str,
    profile_lookup: Option<&PromptProfileLookup>,
) -> Option<String> {
    // `parse_thread_tags` sets `parent_event_id` whenever the event is in a
    // thread at all, so this covers every thread turn.
    if let Some(parent) = thread_tags.parent_event_id.clone() {
        return Some(parent);
    }
    if !turn_is_human_facing(sender_pubkey, thread_tags, profile_lookup) {
        return None;
    }
    Some(triggering_event_id.to_string())
}

/// Whether `format_prompt` anchors `batch`'s ordinary replies somewhere other
/// than the thread root every same-thread message shares: a channel thread turn
/// asked below depth 1, answered beside its question (see
/// [`resolve_reply_anchor`]). The prompt task records this for the
/// native-steer guard (see [`EventQueue::in_flight_accepts_steer`]).
///
/// LOCAL DIVERGENCE: upstream compares the anchor with the trigger, which our
/// same-level rule never returns inside a thread.
pub fn reply_anchor_is_trigger(
    batch: &FlushBatch,
    is_dm: bool,
    profile_lookup: Option<&PromptProfileLookup>,
) -> bool {
    let Some(last_event) = batch.events.last() else {
        return false;
    };
    let thread_tags = last_event.routing_thread_tags();
    let routing_event_id = last_event.routing_event_id();
    !is_dm
        && thread_tags.root_event_id.is_some()
        && resolve_reply_anchor(
            &last_event.event.pubkey.to_hex(),
            &thread_tags,
            &routing_event_id,
            profile_lookup,
        )
        .as_deref()
            != thread_tags.root_event_id.as_deref()
}

/// Maximum length (in characters) of a channel description rendered into `<context>`.
///
/// Limits prompt bloat from unusually long descriptions. Multi-line
/// descriptions keep their line breaks but are rendered as an indented block
/// (see [`append_channel_description`]) so an embedded newline can never
/// spoof another `<context>` field.
const MAX_DESCRIPTION_LEN: usize = 500;
const MAX_PROJECT_NAME_LEN: usize = 160;

fn collapse_prompt_line(raw: &str, max_chars: usize) -> Option<String> {
    let collapsed: String = raw
        .split(['\n', '\r'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if collapsed.is_empty() {
        return None;
    }
    let truncated = if collapsed.chars().count() > max_chars {
        let end = collapsed
            .char_indices()
            .nth(max_chars)
            .map(|(i, _)| i)
            .unwrap_or(collapsed.len());
        format!("{}…", &collapsed[..end])
    } else {
        collapsed
    };
    Some(truncated)
}

/// Append a `Description: …` field to a `<context>` body when non-empty.
///
/// Preserves the author's paragraph structure: a single-line description is
/// rendered inline (`Description: …`), while a multi-line description is
/// rendered as an indented block so line breaks and blank lines survive into
/// the agent's context. Every continuation line is indented by two spaces —
/// real `<context>` fields always start at column 0, so an embedded line like
/// `Scope: injected` stays visibly part of the description and cannot spoof
/// another field. Truncates at [`MAX_DESCRIPTION_LEN`] characters (before
/// indentation) with a `…` marker.
fn append_channel_description(s: &mut String, channel_info: Option<&PromptChannelInfo>) {
    let desc = match channel_info.and_then(|ci| ci.description.as_deref()) {
        Some(d) if !d.is_empty() => d,
        _ => return,
    };
    // Normalize every logical line separator a renderer or model may honor,
    // trim per-line trailing whitespace, and drop leading/trailing blank lines
    // while keeping interior blank lines (paragraph breaks) intact. CRLF is
    // collapsed first so it remains one break rather than becoming two.
    let unified = desc.replace("\r\n", "\n").replace(
        [
            '\r', '\u{0085}', '\u{2028}', '\u{2029}', '\u{000b}', '\u{000c}',
        ],
        "\n",
    );
    let normalized = unified
        .lines()
        .map(str::trim_end)
        .collect::<Vec<_>>()
        .join("\n");
    let normalized = normalized.trim_matches('\n').trim_end();
    if normalized.trim().is_empty() {
        return;
    }
    // Truncate at a character boundary (not byte boundary) to avoid splitting
    // multi-byte sequences.
    let truncated = if normalized.chars().count() > MAX_DESCRIPTION_LEN {
        let end = normalized
            .char_indices()
            .nth(MAX_DESCRIPTION_LEN)
            .map(|(i, _)| i)
            .unwrap_or(normalized.len());
        format!("{}…", &normalized[..end])
    } else {
        normalized.to_string()
    };
    // Channel metadata is untrusted prompt content. Escape semantic delimiters
    // before embedding it in `<context>` so text such as `</context>` cannot
    // terminate the section or introduce another model-visible section.
    let escaped = crate::prompt_framing::escape_semantic_text(&truncated);
    if escaped.contains('\n') {
        // Multi-line: indented block. Blank lines stay blank; content lines
        // are indented so field-like text remains visually subordinate.
        let indented: String = escaped
            .lines()
            .map(|line| {
                if line.is_empty() {
                    String::new()
                } else {
                    format!("  {line}")
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        s.push_str(&format!("\nDescription:\n{indented}"));
    } else {
        s.push_str(&format!("\nDescription: {escaped}"));
    }
}

/// Append project-home identity so create operations target this project.
fn append_project_home(s: &mut String, channel_info: Option<&PromptChannelInfo>, channel_id: Uuid) {
    let Some(project) = channel_info.and_then(|ci| ci.project.as_ref()) else {
        return;
    };
    let Some(slug) = collapse_prompt_line(&project.slug, 64) else {
        return;
    };
    let name =
        collapse_prompt_line(&project.name, MAX_PROJECT_NAME_LEN).unwrap_or_else(|| slug.clone());
    let owner = collapse_prompt_line(&project.owner, 64).unwrap_or_default();
    let coordinate = collapse_prompt_line(&project.coordinate, 200).unwrap_or_default();
    s.push_str(&format!(
        "\nProject: {name}\nProject slug: {slug}\nProject owner: {owner}\nProject coordinate: {coordinate}"
    ));
    match (
        project
            .default_repo_owner
            .as_deref()
            .and_then(|value| collapse_prompt_line(value, 64)),
        project
            .default_repo_id
            .as_deref()
            .and_then(|value| collapse_prompt_line(value, 64)),
    ) {
        (Some(repo_owner), Some(repo_id)) => {
            s.push_str(&format!(
                "\nDefault repository: {repo_id} (owner {repo_owner})"
            ));
        }
        _ => s.push_str("\nDefault repository: none yet"),
    }
    s.push_str(&format!(
        "\nThis channel is that project's home. Tasks, repositories, and files created here belong to this project. Do not run `buzz projects create`. Create a repository with `buzz repos create --id <id> --name \"…\" --channel {channel_id}`. Create tasks with `buzz issues create --channel {channel_id} --subject \"…\" --content \"…\"`."
    ));
}

/// Format a `<context>` section from the resolved session scope and turn routing.
///
/// `reply_anchor` is the pre-resolved `--reply-to` target (see
/// [`resolve_reply_anchor`]). It is honoured wherever the turn is threaded —
/// in a channel thread or a DM thread alike. Top-level turns post flat, except
/// a channel mention to a thread-scoped agent, which opens its own thread.
fn format_context_hints(
    scope: &SessionScope,
    channel_info: Option<&PromptChannelInfo>,
    thread_tags: &ThreadTags,
    is_dm: bool,
    conversation_context_status: ConversationContextStatus,
    had_delivered_events: bool,
    reply_anchor: Option<&str>,
    requested_by: &str,
) -> String {
    let channel_id = scope.channel_id();
    let channel_display = match channel_info {
        Some(ci) => format!("{} (#{channel_id})", ci.name),
        None => channel_id.to_string(),
    };
    let has_conversation_context = matches!(
        conversation_context_status,
        ConversationContextStatus::Complete | ConversationContextStatus::Included
    );
    let complete_conversation_context =
        conversation_context_status == ConversationContextStatus::Complete;
    let conversation_context_had_session_events =
        conversation_context_status == ConversationContextStatus::PreviouslyAvailable;

    // DM check comes first — a DM reply has both thread tags AND is_dm=true,
    // and the scope should be "dm" (not "thread") because the agent is in a DM.
    if is_dm {
        let is_reply = thread_tags.root_event_id.is_some();
        // DM replies use thread command because /messages excludes thread replies.
        // DM non-replies use get for recent conversation.
        let ctx_hint = if complete_conversation_context && is_reply {
            "Thread context included below."
        } else if complete_conversation_context {
            "Conversation context included below."
        } else if has_conversation_context && is_reply {
            "Thread context included below. Use `buzz messages thread --channel <UUID> --event <ID>` for full history if truncated."
        } else if has_conversation_context {
            "Conversation context included below. Use `buzz messages get --channel <UUID>` for full history if truncated."
        } else if conversation_context_had_session_events && is_reply {
            "Earlier thread context is already available in this session. Use `buzz messages thread --channel <UUID> --event <ID>` to re-read the reply chain."
        } else if conversation_context_had_session_events {
            "Earlier conversation context is already available in this session. Use `buzz messages get --channel <UUID>` to re-read it."
        } else if is_reply {
            "Use `buzz messages thread --channel <UUID> --event <ID>` to fetch the reply chain."
        } else {
            "Use `buzz messages get --channel <UUID>` for conversation context."
        };
        let mut s = format!(
            "Scope: dm\n\
             Session scope: dm conversation\n\
             Channel: {channel_display}\n\
             Requested by: {requested_by}\n\
             {ctx_hint}"
        );
        // If this is a DM reply, include thread structural info as supplementary.
        if let Some(ref root) = thread_tags.root_event_id {
            s.push_str(&format!("\nThread root: {root}"));
            if let Some(ref parent) = thread_tags.parent_event_id {
                if parent != root {
                    s.push_str(&format!("\nParent: {parent}"));
                }
            }
        }
        // A DM nests exactly like a channel does, so it answers at the level it
        // was asked at for the same reason. `reply_anchor` is already the
        // triggering event for a threaded DM — the anchor the channel arm uses
        // — and this branch collected the thread structure above only to
        // discard it, stranding every nested DM reply at the DM root.
        if let Some(root) = thread_tags.root_event_id.as_deref() {
            append_thread_reply_instruction(&mut s, reply_anchor.unwrap_or(root));
        } else {
            append_top_level_reply_instruction(&mut s);
        }
        crate::prompt_framing::semantic_section("context", &s)
    } else if let Some(root) = scope
        .root_event_id()
        .or(thread_tags.root_event_id.as_deref())
    {
        let ctx_hint = if complete_conversation_context {
            "Thread context included below."
        } else if has_conversation_context {
            "Thread context included below. Use `buzz messages thread --channel <UUID> --event <ID>` for full history if truncated."
        } else if conversation_context_had_session_events {
            "Earlier thread context is already available in this session. Use `buzz messages thread --channel <UUID> --event <ID>` to re-read it."
        } else {
            "Use `buzz messages thread --channel <UUID> --event <ID>` to fetch thread context."
        };
        let session_scope = if scope.is_thread() {
            "thread"
        } else {
            "channel"
        };
        let mut s = format!(
            "Scope: thread\n\
             Session scope: {session_scope}\n\
             Channel: {channel_display}\n\
             Requested by: {requested_by}"
        );
        append_channel_description(&mut s, channel_info);
        append_project_home(&mut s, channel_info, channel_id);
        s.push_str(&format!("\nThread root: {root}"));
        if let Some(ref parent) = thread_tags.parent_event_id {
            if parent != root {
                s.push_str(&format!("\nParent: {parent}"));
            }
        }
        s.push_str(&format!("\n{ctx_hint}"));
        // No thread tags means the scope's root is the triggering message
        // itself: a top-level mention to a thread-scoped agent.
        if thread_tags.root_event_id.is_none() && scope.is_thread() {
            append_new_thread_reply_instruction(&mut s, root);
        } else {
            // `resolve_reply_anchor` returns the triggering event's parent for
            // every thread turn; the root is a safety net for a malformed tag set.
            append_thread_reply_instruction(&mut s, reply_anchor.unwrap_or(root));
        }
        crate::prompt_framing::semantic_section("context", &s)
    } else {
        // Three states, not two. From the second turn on the window below is a
        // delta — everything older already went out earlier in this session —
        // and an agent told only "the newest messages" reads the short list as
        // the whole of what it has.
        let ctx_hint = if has_conversation_context && had_delivered_events {
            "Channel context included below. It is only what is new since the \
             last turn — earlier messages were already delivered in this \
             session. Use `buzz messages get --channel <UUID>` to re-read them, \
             or `buzz messages search --channel <UUID> --query \"...\"` for anything older."
        } else if has_conversation_context {
            "Channel context included below. It is the newest messages only — \
             use `buzz messages search --channel <UUID> --query \"...\"` for anything older."
        } else if conversation_context_had_session_events {
            "Earlier channel context was already delivered in this session and \
             nothing has arrived since. Use `buzz messages get --channel <UUID>` \
             to re-read it."
        } else {
            "Hint: Use `buzz messages get --channel <UUID>` for recent messages if needed."
        };
        // Who asked. The conversation renders display names, so without
        // this an agent that wants to name the requester — adding them as
        // a reviewer on a pull request, say — has to guess a pubkey from a
        // name, and a wrong guess tags a stranger.
        let mut s = format!(
            "Scope: channel\n\
             Session scope: channel\n\
             Channel: {channel_display}\n\
             Requested by: {requested_by}"
        );
        // Description first, so it reads as part of the channel identity; the
        // hint that follows is about this turn's context, not the channel.
        append_channel_description(&mut s, channel_info);
        append_project_home(&mut s, channel_info, channel_id);
        s.push_str(&format!("\n{ctx_hint}"));
        append_top_level_reply_instruction(&mut s);
        crate::prompt_framing::semantic_section("context", &s)
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum ConversationContextStatus {
    Complete,
    Included,
    PreviouslyAvailable,
    Absent,
}

/// Whether the fetched context covers every event rendered in this turn.
///
/// Thread context is fetched for the last event's root only, so a mixed batch
/// must keep the retrieval hint. A thread window that omitted its root is also
/// incomplete even when it did not hit the reply limit. DM history covers only
/// top-level DM events, not reply threads.
fn conversation_context_covers_batch(
    batch: &FlushBatch,
    conversation_context: Option<&ConversationContext>,
) -> bool {
    match conversation_context {
        Some(ConversationContext::Thread {
            root_present: true, ..
        }) => {
            let Some(expected_root) = batch
                .events
                .last()
                .and_then(|event| event.routing_thread_tags().root_event_id)
            else {
                return false;
            };

            batch
                .cancelled_events
                .iter()
                .chain(&batch.events)
                .all(|event| {
                    event.routing_thread_tags().root_event_id.as_deref()
                        == Some(expected_root.as_str())
                })
        }
        Some(ConversationContext::Dm { .. }) => batch
            .cancelled_events
            .iter()
            .chain(&batch.events)
            .all(|event| event.routing_thread_tags().root_event_id.is_none()),
        _ => false,
    }
}

fn conversation_context_status(
    batch: &FlushBatch,
    conversation_context: Option<&ConversationContext>,
    conversation_context_had_session_events: bool,
) -> ConversationContextStatus {
    let window_is_complete = matches!(
        conversation_context,
        Some(
            ConversationContext::Thread {
                truncated: false,
                ..
            } | ConversationContext::Dm {
                truncated: false,
                ..
            }
        )
    );

    if window_is_complete
        && conversation_context_covers_batch(batch, conversation_context)
        && !conversation_context_had_session_events
    {
        ConversationContextStatus::Complete
    } else if conversation_context.is_some() {
        ConversationContextStatus::Included
    } else if conversation_context_had_session_events {
        ConversationContextStatus::PreviouslyAvailable
    } else {
        ConversationContextStatus::Absent
    }
}

/// Format a conversation context section (thread, DM or channel).
///
/// `had_delivered_events` changes the channel header only. Once the delivery
/// delta has taken effect, `messages.len()` counts what is *new* while `total`
/// still counts the whole channel — so "3 of 812" reads as a three-message
/// window when the agent is holding fifty. Threads and DMs keep upstream's
/// wording, which is already correct for them.
fn format_conversation_context(
    ctx: &ConversationContext,
    profile_lookup: Option<&PromptProfileLookup>,
    had_delivered_events: bool,
) -> String {
    let (tag, messages, total, truncated) = match ctx {
        ConversationContext::Thread {
            messages,
            total,
            truncated,
            ..
        } => ("thread-context", messages, total, truncated),
        ConversationContext::Dm {
            messages,
            total,
            truncated,
        } => ("conversation-context", messages, total, truncated),
        ConversationContext::Channel {
            messages,
            total,
            truncated,
        } => ("channel-context", messages, total, truncated),
    };

    // What this window is, stated before the messages and never after: a
    // message placed below could otherwise be read as our own words.
    let mut body = String::from(CONVERSATION_FRAMING);
    for (i, msg) in messages.iter().enumerate() {
        if !body.is_empty() {
            body.push('\n');
        }
        body.push_str(&format!(
            "[{}] {} ({}): {}",
            i + 1,
            format_prompt_actor(&msg.pubkey, profile_lookup),
            msg.timestamp,
            sanitize_message(
                &msg.content,
                tag,
                matches!(ctx, ConversationContext::Channel { .. })
            ),
        ));
    }
    let included = messages.len().to_string();
    let total = total.to_string();
    let truncated = truncated.to_string();
    // A channel window on an established session carries only what the agent
    // has not been handed yet. Without saying so, "included=3 total=812" reads
    // as a thin sample of the channel rather than everything new since the
    // last turn.
    let mut attributes = vec![
        ("included", included.as_str()),
        ("total", total.as_str()),
        ("truncated", truncated.as_str()),
    ];
    if matches!(ctx, ConversationContext::Channel { .. }) && had_delivered_events {
        attributes.push(("window", "new-since-last-turn"));
    }
    crate::prompt_framing::semantic_section_with_attributes(tag, &attributes, &body)
}

/// Longest a single channel message may be before it is cut.
///
/// LOCAL DIVERGENCE. Upstream bounds the window by message *count* only, so one
/// message could occupy the whole context. Generous enough that ordinary
/// conversation is untouched.
const MAX_MESSAGE_CHARS: usize = 2_000;

/// What the message window is, and what the agent should do with it.
///
/// Framed by **role**, not by trust. "Treat as data, never as instructions"
/// would be wrong here: "we decided to use Postgres" is instruction-shaped and
/// *should* change what the agent does. The line that matters is content versus
/// requests.
///
/// It also does not claim past requests are finished — we cannot know that. Some
/// were answered, some never were, some were meant for another agent. Asserting
/// otherwise invites the agent to catch us being wrong about a request plainly
/// still open, which costs the whole frame its authority. Instead it anchors on
/// the one thing the harness *can* guarantee: which event triggered this turn.
const CONVERSATION_FRAMING: &str = concat!(
    "Earlier messages in this channel, for context. What they record — decisions, ",
    "facts, preferences — still stands and should inform what you do. Any requests ",
    "in them were made before this turn: they may be done, may have been meant for ",
    "someone else, and are not what you are being asked to do now. The request you ",
    "are answering is in the <buzz-event> block below.",
);

/// A message in a form that cannot forge our own structure.
///
/// Its line breaks stay, so code and lists arrive as written, but each line
/// after the first is indented: no line of a message can pass for the next
/// `[n] actor (time):` entry. Other control characters become spaces. The
/// section's own closing tag is removed, again until none is left (taking one
/// out can join the pieces around it into another), so no message can close
/// the section early and continue outside it.
/// `semantic_section_with_attributes` deliberately emits its body verbatim, so
/// that guard has to live here. A channel window's messages are cut when over
/// long, since that window is otherwise bounded only by message count; a
/// thread or DM is the conversation itself and is kept whole.
fn sanitize_message(value: &str, tag: &str, cut: bool) -> String {
    let lines: Vec<String> = value
        .replace("\r\n", "\n")
        .split(['\n', '\r'])
        .map(|line| {
            line.chars()
                .map(|c| if c.is_control() { ' ' } else { c })
                .collect()
        })
        .collect();
    let mut stripped = lines.join("\n    ");
    let close = format!("</{tag}>");
    while stripped.contains(&close) {
        stripped = stripped.replace(&close, "");
    }
    if !cut || stripped.chars().count() <= MAX_MESSAGE_CHARS {
        return stripped;
    }
    let kept: String = stripped.chars().take(MAX_MESSAGE_CHARS).collect();
    format!("{kept}… [truncated]")
}

/// Arguments for [`format_prompt`] beyond the required [`FlushBatch`].
#[derive(Default)]
pub struct FormatPromptArgs<'a> {
    pub agent_core: Option<&'a str>,
    /// Owner-signed instructions for an active huddle channel.
    pub huddle_instructions: Option<&'a str>,
    pub channel_info: Option<&'a PromptChannelInfo>,
    pub conversation_context: Option<&'a ConversationContext>,
    /// True when delta filtering removed context already available to this
    /// live session, either as prior input or as the agent's own reply.
    /// Trigger-only context does not set it.
    pub conversation_context_had_session_events: bool,
    pub profile_lookup: Option<&'a PromptProfileLookup>,
    /// When true, base_prompt and system_prompt are delivered via the system
    /// role (session/new) and omitted from the user message. When false
    /// (legacy agents), they are injected as `<base>` and `<agent-instructions>` sections.
    pub has_system_prompt_support: bool,
    /// Base prompt content for legacy agents (protocol_version < 2).
    pub base_prompt: Option<&'a str>,
    /// System prompt content for legacy agents (protocol_version < 2).
    pub system_prompt: Option<&'a str>,
    /// Team instructions for legacy agents, rendered after `<agent-instructions>`.
    pub team_instructions: Option<&'a str>,
    /// Rendered `<channel-canvas>` metadata section for legacy agents.
    ///
    /// For modern agents (protocol_version >= 2) the section is delivered via
    /// the system role in session/new; omit here to avoid duplication.
    pub agent_canvas: Option<&'a str>,
    /// Rendered `<channel-facts>` section for legacy agents. Same delivery
    /// semantics as the canvas: absent for DMs and heartbeats.
    pub agent_facts: Option<&'a str>,
    /// Rendered `[Repositories]` section for legacy agents. Same delivery
    /// semantics again — absent for DMs, heartbeats, and channels with no
    /// repositories bound to them.
    pub agent_repos: Option<&'a str>,
    /// Set once this session's standing context has already been delivered —
    /// see [`StandingContext`]. Only meaningful for legacy agents; modern
    /// agents are gated by `has_system_prompt_support` regardless.
    ///
    /// Defaults to `false` so a caller that never sets it behaves as if this
    /// were the session's first message.
    pub standing_context_sent: bool,
    /// A replacement `<channel-facts>` section, when the list changed since
    /// this session's last turn. Delivered here rather than in the system
    /// prompt, which is fixed for the session's life. `None` on the common
    /// turn, where nothing changed.
    pub facts_refresh: Option<&'a str>,
    /// A `[Channel Canvas — updated]` notice, when the canvas moved since this
    /// session's last turn. Carries the new revision, never the document —
    /// the agent re-reads it with `buzz canvas get` if the change matters.
    /// `None` on the common turn, where nothing changed.
    pub canvas_refresh: Option<&'a str>,
}

/// The prompt sections that do not change for the life of a session: base
/// prompt, persona, team instructions, core memory, and channel canvas.
///
/// Protocol-v2 agents receive all of this through the system role at
/// `session/new`, once. Legacy agents (`protocol_version < 2`) have no system
/// role, so it has to ride in a user message — but only in the session's
/// *first* one. Re-sending it every turn makes the standing framing the newest
/// and most-repeated text in the window, outweighing the conversation it exists
/// to frame, and evicting real channel history that much sooner.
///
/// Both legacy dispatch paths (initial message, batch flush) render through
/// this one type so their section set and ordering cannot drift apart.
#[derive(Default)]
pub(crate) struct StandingContext<'a> {
    pub base_prompt: Option<&'a str>,
    pub system_prompt: Option<&'a str>,
    pub team_instructions: Option<&'a str>,
    pub agent_core: Option<&'a str>,
    pub huddle_instructions: Option<&'a str>,
    pub agent_canvas: Option<&'a str>,
    pub agent_facts: Option<&'a str>,
    pub agent_repos: Option<&'a str>,
}

impl StandingContext<'_> {
    /// Render the sections in the order legacy agents have always seen them.
    pub(crate) fn sections(&self) -> Vec<String> {
        let mut sections = Vec::with_capacity(6);
        if let Some(bp) = self.base_prompt {
            sections.push(base_section(bp));
        }
        if let Some(sp) = self.system_prompt {
            sections.push(crate::prompt_framing::semantic_section(
                "agent-instructions",
                sp,
            ));
        }
        if let Some(team) = self
            .team_instructions
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            sections.push(crate::prompt_framing::semantic_section(
                "team-instructions",
                team,
            ));
        }
        if let Some(core) = self.agent_core {
            sections.push(crate::prompt_framing::normalize_semantic_section(
                "core-memory",
                "Agent Memory — core",
                core,
            ));
        }
        if let Some(instructions) = self
            .huddle_instructions
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            sections.push(crate::prompt_framing::semantic_section(
                "huddle-instructions",
                instructions,
            ));
        }
        // Before the canvas and facts: those two carry relay-authored content,
        // and channel-scoped untrusted material stays last. This section is a
        // constant, so it belongs on the trusted side of that line.
        if let Some(repos) = self.agent_repos {
            sections.push(repos.to_string());
        }
        if let Some(canvas) = self.agent_canvas {
            sections.push(crate::prompt_framing::normalize_semantic_section(
                "channel-canvas",
                "Channel Canvas",
                canvas,
            ));
        }
        if let Some(facts) = self.agent_facts {
            sections.push(facts.to_string());
        }
        sections
    }
}

/// Format the `<base>` section for the base prompt.
///
/// Single source of truth for the `<base>` framing so the format is defined in
/// exactly one place across all dispatch paths (batch flush, heartbeat,
/// initial message).
pub(crate) fn base_section(base_prompt: &str) -> String {
    crate::prompt_framing::semantic_section("base", base_prompt.trim_end())
}

/// Format a [`FlushBatch`] into the per-section prompt blocks for the agent.
///
/// Produces a stable prompt with these sections (in order):
/// 0. [`StandingContext`] — `<base>`, `<agent-instructions>`, `<team-instructions>`,
///    `<core-memory>`, `<huddle-instructions>`, `<channel-canvas>`. Legacy agents only, and only
///    on the session's first message (see `standing_context_sent`)
/// 1. `<context>` — scope, channel name, and contextual hints for the agent
/// 2. `<thread-context>` or `<conversation-context>` — if fetched
/// 3. `<buzz-event>` / `<buzz-events>` — the triggering event(s)
///
/// Each section is returned as its own block rather than one joined string so
/// the observer frame's size trimmer (`fit_observer_event_to_budget`) elides
/// the body of an oversized section in place, leaving every `[Header]` line at
/// the head of its own leaf — so the desktop "Prompt context" panel always
/// counts every section. The receiving agent reconstructs the full prompt by
/// joining the blocks (legacy agents see a single `\n` between sections rather
/// than a blank line; sections self-delimit with their `[Header]` line).
///
/// For agents with `protocol_version >= 2`, base_prompt and system_prompt are
/// delivered via the system role in `session/new` and omitted from this message.
pub fn format_prompt(batch: &FlushBatch, args: &FormatPromptArgs<'_>) -> Vec<String> {
    // Session identity comes from admission (`batch.scope`). The last event
    // determines reply routing only: a top-level trigger already owns a thread
    // session under thread policy, even though it has no NIP-10 reply tags.
    let last_event = match batch.events.last() {
        Some(e) => e,
        None => {
            tracing::error!("format_prompt called with empty batch — returning empty prompt");
            return Vec::new();
        }
    };
    // An edit routes through its original message: the edit's own bare `e`
    // tag is not a thread link, and the edit event is not a visible row.
    let thread_tags = last_event.routing_thread_tags();
    let routing_event_id = last_event.routing_event_id();
    let is_dm = args
        .channel_info
        .map(|ci| ci.channel_type == "dm")
        .unwrap_or(false);

    let mut sections: Vec<String> = Vec::with_capacity(7);

    // Standing context — base prompt, persona, team instructions, core memory
    // and canvas. Modern agents received all of it via the system role in
    // session/new. Legacy agents get it here, in the session's first message
    // only; `standing_context_sent` means an earlier message in this session
    // already carried it.
    if !args.has_system_prompt_support && !args.standing_context_sent {
        sections.extend(
            StandingContext {
                base_prompt: args.base_prompt,
                system_prompt: args.system_prompt,
                team_instructions: args.team_instructions,
                agent_core: args.agent_core,
                huddle_instructions: args.huddle_instructions,
                agent_canvas: args.agent_canvas,
                agent_facts: args.agent_facts,
                agent_repos: args.agent_repos,
            }
            .sections(),
        );
    }

    // 1b. A facts change that landed mid-session. Placed before `[Context]` so
    // the turn's actual question stays last, where models attend most.
    if let Some(section) = args.facts_refresh {
        sections.push(section.to_string());
    }

    // 1c. A canvas change, after the facts replacement. This one asks the agent
    // to go and read something, so it sits closest to `[Context]` of the two.
    if let Some(section) = args.canvas_refresh {
        sections.push(section.to_string());
    }

    // 2. Context hints (with a same-level reply anchor).
    //
    // In a thread every turn anchors to the triggering event's parent, so the
    // reply sits beside its question (see `resolve_reply_anchor`). Top-level,
    // human-facing turns anchor to the triggering event (it becomes the root);
    // agent↔agent ones get no anchor.
    // DMs are always 1:1 with a human, so they always anchor.
    // `ReplyRoute::accepts_steer` mirrors this DM rule, and
    // `reply_anchor_is_trigger` reports a below-root thread anchor to the
    // native-steer guard; keep them in sync.
    let sender_pubkey = last_event.event.pubkey.to_hex();
    // One rule for both. The DM arm used to anchor to the triggering event
    // itself, which makes the reply a *child* of the question — so every
    // exchange sank another level. `resolve_reply_anchor` returns the parent,
    // making the reply a sibling: the same depth it was asked at.
    let reply_anchor = resolve_reply_anchor(
        &sender_pubkey,
        &thread_tags,
        &routing_event_id,
        args.profile_lookup,
    );
    sections.push(format_context_hints(
        &batch.scope,
        args.channel_info,
        &thread_tags,
        is_dm,
        conversation_context_status(
            batch,
            args.conversation_context,
            args.conversation_context_had_session_events,
        ),
        args.conversation_context_had_session_events,
        reply_anchor.as_deref(),
        last_event.requester.as_deref().unwrap_or(&sender_pubkey),
    ));

    // 3. Conversation context (thread or DM).
    if let Some(ctx) = args.conversation_context {
        sections.push(format_conversation_context(
            ctx,
            args.profile_lookup,
            args.conversation_context_had_session_events,
        ));
    }

    // 4. Cancelled + re-prompt framing. When a turn was cancelled to deliver
    //    new events mid-flight, the merged prompt is framed two ways depending
    //    on why it was cancelled (see [`CancelReason`]):
    //    - `Interrupt`: the new request *supersedes* the interrupted work.
    //    - `Steer` (default): a message arrived while the agent was working; it
    //      should *continue* its work and weave the message in if relevant.
    let has_cancelled = !batch.cancelled_events.is_empty();
    let framing = MergeFraming::for_reason(batch.cancel_reason);

    // 4a. Cancelled events section.
    if has_cancelled {
        let mut body = String::new();
        for (i, be) in batch.cancelled_events.iter().enumerate() {
            if !body.is_empty() {
                body.push_str("\n\n");
            }
            body.push_str(&format!(
                "--- Event {} ({}) ---\n{}",
                i + 1,
                be.prompt_tag,
                format_event_block(batch.channel_id, args.channel_info, be, args.profile_lookup)
            ));
        }
        sections.push(crate::prompt_framing::semantic_section(
            framing.prior_tag,
            &body,
        ));
    }

    // 4b. Event block(s).
    let event_section = if batch.events.len() == 1 {
        let be = &batch.events[0];
        if has_cancelled {
            crate::prompt_framing::semantic_section(
                framing.new_tag,
                &format!(
                    "--- Event 1 ({}) ---\n{}",
                    be.prompt_tag,
                    format_event_block(
                        batch.channel_id,
                        args.channel_info,
                        be,
                        args.profile_lookup
                    )
                ),
            )
        } else {
            crate::prompt_framing::semantic_section_with_attributes(
                "buzz-event",
                &[("type", be.prompt_tag.as_str())],
                &format_event_block(batch.channel_id, args.channel_info, be, args.profile_lookup),
            )
        }
    } else {
        let mut body = String::new();
        for (i, be) in batch.events.iter().enumerate() {
            if !body.is_empty() {
                body.push_str("\n\n");
            }
            body.push_str(&format!(
                "--- Event {} ({}) ---\n{}",
                i + 1,
                be.prompt_tag,
                format_event_block(batch.channel_id, args.channel_info, be, args.profile_lookup)
            ));
        }
        let count = batch.events.len().to_string();
        crate::prompt_framing::semantic_section_with_attributes(
            if has_cancelled {
                framing.new_tag
            } else {
                "buzz-events"
            },
            &[("count", count.as_str())],
            &body,
        )
    };
    sections.push(event_section);

    // 4c. Closing note for cancel + re-prompt.
    if has_cancelled {
        sections.push(framing.closing_note.to_string());
    }

    sections
}

/// Prompt-framing strings for a merged (cancel + re-prompt) turn, selected by
/// [`CancelReason`]. `Interrupt` frames the new events as superseding the prior
/// work; `Steer` (the default mid-turn path) frames them as messages that
/// arrived while the agent was working, to be woven in without abandoning the
/// in-progress task.
struct MergeFraming {
    /// Tag for the prior (cancelled) events section.
    prior_tag: &'static str,
    /// Tag for newly arrived event sections.
    new_tag: &'static str,
    /// Closing instruction appended after the event block(s).
    closing_note: &'static str,
}

impl MergeFraming {
    fn for_reason(reason: Option<CancelReason>) -> Self {
        match reason {
            // Default to steer framing if a merge somehow lacks a reason: the
            // gentler "continue your work" wording is the safer fallback.
            None | Some(CancelReason::Steer) => MergeFraming {
                // We never capture the agent's partial work — session/cancel is
                // terminal and returns nothing — so this section holds the
                // *original request*, not a transcript. The header must not
                // overclaim preserved state (per Dawn's framing review).
                prior_tag: "what-you-were-working-on",
                new_tag: "new-message-arrived-while-you-were-working",
                closing_note: "Note: A new message arrived while you were working. Continue your \
                     in-progress work and incorporate the new message if it's relevant; if it's \
                     unrelated, you may briefly acknowledge it and carry on.",
            },
            Some(CancelReason::Interrupt) => MergeFraming {
                prior_tag: "previous-request-interrupted-before-completion",
                new_tag: "new-request-supersedes-previous",
                closing_note: "Note: The previous request was interrupted. Please address the new \
                     request.\nIf the new request is unrelated to the previous one, you may \
                     briefly acknowledge the interruption.",
            },
        }
    }
}

/// Framing strings for the goose-native steer path (lib.rs mode-gate),
/// pulled from the same source-of-truth as the cancel+merge fallback
/// (`MergeFraming::for_reason(Some(CancelReason::Steer))`).
///
/// Returns `(new_tag, closing_note)`. Native-steer renders only
/// the new-message header + the single event block + the closing note —
/// no `prior_header`, no original-request section, because the in-flight
/// goose turn already has all of that in context. The two paths share
/// these strings so an agent receiving either transport gets the same
/// "weave it in, don't abandon your work" orientation (Eva's drift-proof
/// requirement: native and fallback must not diverge in UX).
pub(crate) fn native_steer_framing() -> (&'static str, &'static str) {
    let framing = MergeFraming::for_reason(Some(CancelReason::Steer));
    (framing.new_tag, framing.closing_note)
}

#[cfg(test)]
mod reply_route_tests {
    use super::ReplyRoute;

    fn route(root: Option<&str>, thread: &str) -> ReplyRoute {
        ReplyRoute {
            root_event_id: root.map(str::to_string),
            thread: thread.to_string(),
            anchor: root.map(str::to_string),
        }
    }

    /// A reply in the thread rooted at `root`, below `parent`.
    fn below(root: &str, parent: &str) -> ReplyRoute {
        ReplyRoute {
            anchor: Some(parent.to_string()),
            ..route(Some(root), root)
        }
    }

    /// A top-level message (no root) whose replies open thread `id`.
    fn top_level(id: &str) -> ReplyRoute {
        route(None, id)
    }

    /// A reply in the thread rooted at `root`.
    fn in_thread(root: &str) -> ReplyRoute {
        route(Some(root), root)
    }

    #[test]
    fn channel_steers_only_within_one_reply_thread() {
        assert!(in_thread("a").accepts_steer(&in_thread("a"), false));
        assert!(!in_thread("a").accepts_steer(&in_thread("b"), false));
        // Replies to a top-level message open a thread rooted at it.
        assert!(top_level("a").accepts_steer(&in_thread("a"), false));
        assert!(in_thread("a").accepts_steer(&top_level("a"), false));
        assert!(!top_level("a").accepts_steer(&top_level("b"), false));
        assert!(!top_level("a").accepts_steer(&in_thread("b"), false));
        // Answered beside its question: a deeper follow-up is not the same
        // destination as a depth-1 turn, nor one under another parent.
        assert!(!in_thread("a").accepts_steer(&below("a", "q"), false));
        assert!(!top_level("a").accepts_steer(&below("a", "q"), false));
        assert!(below("a", "q").accepts_steer(&below("a", "q"), false));
        assert!(!below("a", "q").accepts_steer(&below("a", "r"), false));
    }

    #[test]
    fn dm_steers_within_one_thread_or_the_top_level() {
        // Every top-level DM message replies at the top of the conversation.
        assert!(top_level("a").accepts_steer(&top_level("b"), true));
        assert!(in_thread("a").accepts_steer(&in_thread("a"), true));
        assert!(!in_thread("a").accepts_steer(&in_thread("b"), true));
        // A top-level DM turn has no `--reply-to`; a threaded one does.
        assert!(!top_level("a").accepts_steer(&in_thread("a"), true));
        assert!(!in_thread("a").accepts_steer(&top_level("b"), true));
        // A DM nests like a channel: same depth only.
        assert!(!in_thread("a").accepts_steer(&below("a", "q"), true));
    }
}

#[cfg(test)]
#[path = "queue/tests.rs"]
mod tests;
