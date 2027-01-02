//! LOCAL DIVERGENCE (sumit-m/buzz): the two guest roles.
//!
//! A guest of the *community*, its lowest role, reads public channels and
//! joins them as a guest; see [`buzz_db::guests`]. Outside channels a guest
//! sends and sees next to nothing. Inside a channel only the *channel's* role
//! counts, whatever the community role: its guests read and don't see who else
//! is there, and neither do people who read a public channel without being in
//! it.

use std::borrow::Cow;
use std::collections::HashSet;
use std::sync::Arc;

use axum::http::StatusCode;
use axum::Json;
use buzz_core::channel::channel_type_from_group_state_tags;
use buzz_core::filter::filters_match;
use buzz_core::governance::RepoCoordinate;
use buzz_core::kind::{
    event_kind_u32, KIND_AGENT_PRESENCE, KIND_AGENT_PROFILE, KIND_CHANNEL_PINS, KIND_DELETION,
    KIND_DM_ADD_MEMBER, KIND_DM_HIDE, KIND_DM_VISIBILITY, KIND_EMOJI_ENTRY, KIND_EMOJI_LIST,
    KIND_EMOJI_SET, KIND_HUDDLE_PARTICIPANT_JOINED, KIND_HUDDLE_PARTICIPANT_LEFT,
    KIND_MEMBER_ADDED_NOTIFICATION, KIND_MEMBER_REMOVED_NOTIFICATION, KIND_NIP29_GROUP_ADMINS,
    KIND_NIP29_GROUP_MEMBERS, KIND_NIP29_GROUP_METADATA, KIND_NIP29_GROUP_ROLES,
    KIND_NIP29_JOIN_REQUEST, KIND_NIP29_LEAVE_REQUEST, KIND_NIP29_PUT_USER, KIND_NIP29_REMOVE_USER,
    KIND_NIP43_LEAVE_REQUEST, KIND_NIP43_MEMBERSHIP_LIST, KIND_PRESENCE_UPDATE, KIND_PROFILE,
    KIND_REACTION, KIND_READ_STATE, KIND_SCHEDULE_INSTRUCTION, KIND_SYSTEM_MESSAGE,
    KIND_THREAD_SUMMARY, KIND_THREAD_WINDOW_BOUNDS, KIND_USER_STATUS, KIND_VERIFIED_PROFILE,
    KIND_WINDOW_BOUNDS, KIND_WORKFLOW_DEF,
};
use buzz_core::{CommunityId, StoredEvent, TenantContext};
use buzz_db::repo_homes::AtRepo;
use buzz_db::Scope;
use nostr::{Alphabet, Event, EventBuilder, Filter, Keys, PublicKey, SingleLetterTag};
use serde::Deserialize as _;
use serde_json::Value;
use tracing::warn;
use uuid::Uuid;

use super::groups::is_group;
use super::ingest::{ChannelWrite, IngestError};
use super::side_effects::emit_group_discovery_events;
use crate::state::AppState;

/// What a guest is told when they send something.
pub(crate) const READ_ONLY: &str = "restricted: guests can only read";

/// What someone outside a repository's channel is told when they send a
/// review, a task or a comment there.
const NOT_IN_CHANNEL: &str = "restricted: only people in this repository's channel can do that";

/// The kinds a guest may send outside channels: their profile, read marks and
/// settings, online state, leaving a channel or the community, and putting a
/// direct message out of their list. A scheduled message is checked by itself,
/// when scheduled and when sent. A kind added later is refused until it is
/// named here.
fn guest_may_send(kind: u32) -> bool {
    matches!(
        kind,
        KIND_PROFILE
            | KIND_READ_STATE
            | KIND_PRESENCE_UPDATE
            | KIND_NIP29_LEAVE_REQUEST
            | KIND_NIP43_LEAVE_REQUEST
            | KIND_DM_HIDE
            | KIND_SCHEDULE_INSTRUCTION
    )
}

/// Where an event belongs, which decides whose role lets it in.
enum Place {
    Channel(Uuid),
    Repository(RepoCoordinate),
}

fn place_of(kind: u32, event: &Event) -> Option<Place> {
    if let Some(repo) = named_repository(event) {
        return Some(Place::Repository(repo));
    }
    if super::ingest::is_global_only_kind(kind) {
        return None;
    }
    super::ingest::extract_channel_id(event).map(Place::Channel)
}

/// The repository that a review, a task or a comment on one names.
fn named_repository(event: &Event) -> Option<RepoCoordinate> {
    named_repositories(event).next()
}

fn named_repositories(event: &Event) -> impl Iterator<Item = RepoCoordinate> + '_ {
    let filed = buzz_db::git_comments::needs_check(event);
    event
        .tags
        .iter()
        .filter(move |_| filed)
        .filter_map(|tag| match tag.as_slice() {
            [name, coordinate, ..] if name == "a" => coordinate.parse().ok(),
            _ => None,
        })
}

/// Every repository that a review, a task or a comment goes to: those it
/// names, and those of the events it answers.
async fn repositories_reached(
    state: &AppState,
    tenant: &TenantContext,
    event: &Event,
) -> buzz_db::Result<Vec<RepoCoordinate>> {
    let mut reached: Vec<RepoCoordinate> = named_repositories(event).collect();
    if buzz_db::git_comments::needs_check(event) {
        let answered = super::side_effects::extract_target_event_ids(event);
        if !answered.is_empty() {
            let scope = Scope::Home(tenant.community());
            let named = state.db.repos_of_events(scope, &answered).await?;
            reached.extend(named.iter().filter_map(|repo| repo.parse().ok()));
        }
    }
    reached.dedup();
    Ok(reached)
}

/// [`place_of`] what a reaction or a deletion is about.
async fn place_of_target(
    state: &AppState,
    tenant: &TenantContext,
    event: &Event,
) -> buzz_db::Result<Option<Place>> {
    let targets = super::side_effects::extract_target_event_ids(event);
    let Some(target) = targets.last() else {
        return Ok(None);
    };
    let target = state
        .db
        .get_event_by_id_including_deleted_for_event_write(
            Scope::Community(tenant.community()),
            target,
        )
        .await?;
    Ok(target.and_then(|stored| match stored.channel_id {
        Some(channel) => Some(Place::Channel(channel)),
        None => place_of(event_kind_u32(&stored.event), &stored.event),
    }))
}

/// Refuse what the sender may not send as a guest of the community, whatever
/// belongs to no channel they are more than a guest in; and reviews, tasks and
/// comments in a repository from whoever doesn't take part in its channel.
/// Other sends to a channel meet its roles in [`super::ingest::may_post`].
/// Fails closed on a database error.
pub(crate) async fn enforce_guest_writes(
    state: &AppState,
    tenant: &TenantContext,
    event: &Event,
    pubkey: &PublicKey,
) -> Result<(), IngestError> {
    let kind = event_kind_u32(event);
    if guest_may_send(kind) {
        return Ok(());
    }
    let community_guest = state
        .is_guest_cached(tenant.community(), pubkey.as_bytes())
        .await
        .map_err(role_unknown)?;
    let repositories = repositories_reached(state, tenant, event)
        .await
        .map_err(role_unknown)?;
    for repo in &repositories {
        refuse_at_repository(state, tenant, repo, pubkey, community_guest).await?;
    }
    if !community_guest || !repositories.is_empty() {
        return Ok(());
    }
    if may_send(state, tenant, kind, event, pubkey)
        .await
        .map_err(role_unknown)?
    {
        Ok(())
    } else {
        Err(IngestError::AuthFailed(READ_ONLY.into()))
    }
}

fn role_unknown(error: buzz_db::DbError) -> IngestError {
    IngestError::Internal(format!("error: internal error checking role: {error}"))
}

async fn refuse_at_repository(
    state: &AppState,
    tenant: &TenantContext,
    repo: &RepoCoordinate,
    pubkey: &PublicKey,
    community_guest: bool,
) -> Result<(), IngestError> {
    let scope = Scope::User(tenant.community(), *pubkey);
    let refused = match state.db.at_repo(scope, repo).await.map_err(role_unknown)? {
        AtRepo::NoChannel => community_guest.then_some(READ_ONLY),
        AtRepo::Outside => Some(NOT_IN_CHANNEL),
        AtRepo::In(role) => {
            (!super::ingest::role_may_post(Some(&role), ChannelWrite::Chat)).then_some(READ_ONLY)
        }
    };
    refused.map_or(Ok(()), |reason| Err(IngestError::AuthFailed(reason.into())))
}

/// Whether a guest of the community may send `event`, by their role where it
/// belongs.
async fn may_send(
    state: &AppState,
    tenant: &TenantContext,
    kind: u32,
    event: &Event,
    pubkey: &PublicKey,
) -> buzz_db::Result<bool> {
    let place = match kind {
        KIND_WORKFLOW_DEF | KIND_DM_ADD_MEMBER => None,
        KIND_REACTION | KIND_DELETION => place_of_target(state, tenant, event).await?,
        _ => place_of(kind, event),
    };
    let role = match &place {
        None => return Ok(false),
        // The join itself meets the channel's rules. Groups are not for guests.
        Some(Place::Channel(channel)) if kind == KIND_NIP29_JOIN_REQUEST => {
            let scope = Scope::Channel(tenant.community(), *channel);
            return match state.db.get_channel_for_event_write(scope).await {
                Ok(channel) => Ok(!is_group(&channel.channel_type)),
                Err(buzz_db::DbError::ChannelNotFound(_)) => Ok(false),
                Err(error) => Err(error),
            };
        }
        Some(Place::Channel(channel)) => {
            state
                .db
                .get_member_role(
                    Scope::Channel(tenant.community(), *channel),
                    pubkey.as_bytes(),
                )
                .await?
        }
        Some(Place::Repository(repo)) => {
            let scope = Scope::User(tenant.community(), *pubkey);
            match state.db.at_repo(scope, repo).await? {
                AtRepo::In(role) => Some(role),
                AtRepo::NoChannel | AtRepo::Outside => None,
            }
        }
    };
    Ok(role.is_some_and(|role| super::ingest::role_may_post(Some(&role), ChannelWrite::Chat)))
}

/// Kinds that say who is in a channel, or came and went. A system message
/// does so only by its content ([`names_people`]).
const KINDS_NAMING_PEOPLE: [u32; 9] = [
    KIND_NIP29_GROUP_MEMBERS,
    KIND_NIP29_GROUP_ADMINS,
    KIND_NIP29_PUT_USER,
    KIND_NIP29_REMOVE_USER,
    KIND_NIP29_JOIN_REQUEST,
    KIND_NIP29_LEAVE_REQUEST,
    KIND_HUDDLE_PARTICIPANT_JOINED,
    KIND_HUDDLE_PARTICIPANT_LEFT,
    KIND_SYSTEM_MESSAGE,
];

/// Whether `event` says who is in a channel. The lists of Buzz groups are for
/// the whole community, except its guests.
fn names_people(kind: u32, event: &Event) -> bool {
    KINDS_NAMING_PEOPLE.contains(&kind)
        && (kind != KIND_SYSTEM_MESSAGE || is_member_notice(event))
        && !is_people_group(kind, event)
}

fn channel_naming_people(event: &Event) -> Option<Uuid> {
    let kind = event_kind_u32(event);
    if !names_people(kind, event) {
        return None;
    }
    match kind {
        KIND_NIP29_GROUP_MEMBERS | KIND_NIP29_GROUP_ADMINS => channel_of(event),
        _ => super::ingest::extract_channel_id(event),
    }
}

/// Whether a count of this filter could tell who is in a channel, so that
/// each event has to pass [`ReaderView::show`]. How many joined is no secret.
pub(crate) fn count_can_name_people(filter: &Filter) -> bool {
    filter.kinds.as_ref().is_none_or(|kinds| {
        kinds
            .iter()
            .map(|kind| u32::from(kind.as_u16()))
            .any(|kind| kind != KIND_SYSTEM_MESSAGE && KINDS_NAMING_PEOPLE.contains(&kind))
    })
}

/// Those among `readers` who see the people that `event` names, or `None`
/// when it names nobody. Without an answer from the database, nobody does.
pub(crate) async fn readers_seeing(
    state: &AppState,
    community: CommunityId,
    event: &Event,
    readers: impl FnOnce() -> Vec<Vec<u8>>,
) -> Option<HashSet<Vec<u8>>> {
    let channel = channel_naming_people(event)?;
    let seen = seeing_people(state, community, vec![channel], &readers()).await;
    Some(seen.into_iter().map(|(_, reader)| reader).collect())
}

async fn seeing_people(
    state: &AppState,
    community: CommunityId,
    channels: Vec<Uuid>,
    readers: &[Vec<u8>],
) -> HashSet<(Uuid, Vec<u8>)> {
    state
        .db
        .readers_seeing_people(Scope::Channels(community, channels), readers)
        .await
        .inspect_err(|error| warn!(%error, "channel roles were not read; people are hidden"))
        .unwrap_or_default()
}

/// What one reader gets to see of the events a read found. Channel access is
/// checked before this. It hides who is in a channel from those who are no
/// more than its guests, and from a guest of the community also the
/// community's people and what lies outside channels.
pub(crate) struct ReaderView<'a> {
    reader: PublicKey,
    community_guest: bool,
    people_shown_in: HashSet<Uuid>,
    filters: &'a [Filter],
    relay: &'a Keys,
}

impl<'a> ReaderView<'a> {
    pub(crate) fn new(
        reader: PublicKey,
        community_guest: bool,
        people_shown_in: HashSet<Uuid>,
        filters: &'a [Filter],
        relay: &'a Keys,
    ) -> Self {
        Self {
            reader,
            community_guest,
            people_shown_in,
            filters,
            relay,
        }
    }

    /// The view for one live event, once [`readers_seeing`] has answered.
    pub(crate) fn live(
        reader: PublicKey,
        community_guest: bool,
        sees_people: bool,
        event: &Event,
        filters: &'a [Filter],
        relay: &'a Keys,
    ) -> Self {
        let shown = channel_naming_people(event).filter(|_| sees_people);
        Self::new(
            reader,
            community_guest,
            shown.into_iter().collect(),
            filters,
            relay,
        )
    }

    /// The view for `events`, with the reader's roles read where they matter.
    pub(crate) async fn load<'e>(
        state: &'a AppState,
        community: CommunityId,
        reader: PublicKey,
        community_guest: bool,
        filters: &'a [Filter],
        events: impl Iterator<Item = &'e Event>,
    ) -> Self {
        let channels: HashSet<Uuid> = events.filter_map(channel_naming_people).collect();
        let shown = if channels.is_empty() {
            HashSet::new()
        } else {
            let readers = [reader.to_bytes().to_vec()];
            seeing_people(state, community, channels.into_iter().collect(), &readers)
                .await
                .into_iter()
                .map(|(channel, _)| channel)
                .collect()
        };
        Self::new(
            reader,
            community_guest,
            shown,
            filters,
            &state.relay_keypair,
        )
    }

    /// The event as the reader sees it, or `None` when it is hidden.
    pub(crate) fn show<'e>(&self, event: &'e Event) -> Option<Cow<'e, Event>> {
        let kind = event_kind_u32(event);
        if self.community_guest && is_people_group(kind, event) {
            return None;
        }
        let people_hidden = names_people(kind, event)
            && !channel_naming_people(event)
                .is_some_and(|channel| self.people_shown_in.contains(&channel));
        match kind {
            KIND_NIP29_GROUP_MEMBERS | KIND_NIP29_GROUP_ADMINS if people_hidden => {
                self.own_line(event).map(Cow::Owned)
            }
            KIND_NIP43_MEMBERSHIP_LIST if self.community_guest => {
                self.own_line(event).map(Cow::Owned)
            }
            _ if event.pubkey == self.reader => Some(Cow::Borrowed(event)),
            _ if people_hidden => None,
            _ if self.community_guest && self.is_hidden(kind, event) => None,
            _ => Some(Cow::Borrowed(event)),
        }
    }

    /// A member list with nobody but the reader, signed again. It has to match
    /// the filters again, or `#p` would tell who else is on the list.
    fn own_line(&self, list: &Event) -> Option<Event> {
        let reader = self.reader.to_hex();
        let tags = list.tags.iter().filter(|tag| match tag.as_slice() {
            [name, key, ..] if matches!(name.as_str(), "p" | "member" | "grant") => *key == reader,
            _ => true,
        });
        let own = EventBuilder::new(list.kind, "")
            .tags(tags.cloned())
            .allow_self_tagging()
            .custom_created_at(list.created_at)
            .sign_with_keys(self.relay)
            .inspect_err(|error| warn!(%error, "a cut member list was not signed"))
            .ok()?;
        let channel = channel_of(&own);
        let own = StoredEvent::new(own, channel);
        filters_match(self.filters, &own).then_some(own.event)
    }

    /// Whether a guest of the community doesn't get to see this.
    fn is_hidden(&self, kind: u32, event: &Event) -> bool {
        match kind {
            KIND_PROFILE | KIND_AGENT_PROFILE | KIND_USER_STATUS | KIND_PRESENCE_UPDATE
            | KIND_AGENT_PRESENCE => !self.names_author(event),
            KIND_VERIFIED_PROFILE => !self.names_subject(event),
            KIND_NIP29_GROUP_MEMBERS | KIND_NIP29_GROUP_ADMINS => false,
            _ if buzz_db::git_comments::needs_check(event) => false,
            _ if in_channel(kind, event) => false,
            _ => !shown_outside_channels(kind),
        }
    }

    /// Whether the read asked for this very person. Names beside messages
    /// need that; a list of the community's people doesn't pass.
    fn names_author(&self, event: &Event) -> bool {
        self.filters.iter().any(|filter| {
            filter
                .authors
                .as_ref()
                .is_some_and(|authors| authors.contains(&event.pubkey))
        })
    }

    fn names_subject(&self, event: &Event) -> bool {
        let d = SingleLetterTag::lowercase(Alphabet::D);
        event.tags.identifier().is_some_and(|subject| {
            self.filters.iter().any(|filter| {
                filter
                    .generic_tags
                    .get(&d)
                    .is_some_and(|named| named.contains(subject))
            })
        })
    }
}

fn channel_of(event: &Event) -> Option<Uuid> {
    event.tags.identifier()?.parse().ok()
}

/// A named list of people, which the relay lets the whole community read.
fn is_people_group(kind: u32, event: &Event) -> bool {
    matches!(
        kind,
        KIND_NIP29_GROUP_METADATA
            | KIND_NIP29_GROUP_ADMINS
            | KIND_NIP29_GROUP_MEMBERS
            | KIND_NIP29_GROUP_ROLES
    ) && channel_type_from_group_state_tags(event.tags.iter()).is_some_and(is_group)
}

fn in_channel(kind: u32, event: &Event) -> bool {
    !super::ingest::is_global_only_kind(kind)
        && event
            .tags
            .iter()
            .any(|tag| matches!(tag.as_slice(), [name, _, ..] if name == "h"))
}

/// "Joined", "left", "made an owner" and the like, which name people of the
/// channel.
fn is_member_notice(event: &Event) -> bool {
    serde_json::from_str::<Value>(&event.content)
        .ok()
        .and_then(|notice| {
            let kind = notice.get("type")?.as_str()?;
            Some(kind.starts_with("member_") || kind == "owner_granted")
        })
        .unwrap_or(true)
}

/// Kinds without a channel tag that a guest may see: parts of messages, the
/// channels themselves, notices to the reader, and custom emoji. A kind added
/// later is hidden until it is named here.
fn shown_outside_channels(kind: u32) -> bool {
    matches!(
        kind,
        KIND_REACTION
            | KIND_DELETION
            | KIND_NIP29_GROUP_METADATA
            | KIND_NIP29_GROUP_ROLES
            | KIND_THREAD_SUMMARY
            | KIND_WINDOW_BOUNDS
            | KIND_THREAD_WINDOW_BOUNDS
            | KIND_CHANNEL_PINS
            | KIND_DM_VISIBILITY
            | KIND_MEMBER_ADDED_NOTIFICATION
            | KIND_MEMBER_REMOVED_NOTIFICATION
            | KIND_EMOJI_SET
            | KIND_EMOJI_LIST
            | KIND_EMOJI_ENTRY
    )
}

type HttpRefusal = (StatusCode, Json<Value>);

fn read_only() -> HttpRefusal {
    crate::api::api_error(StatusCode::FORBIDDEN, READ_ONLY)
}

/// Whether an HTTP caller is a guest.
pub(crate) async fn is_guest(
    state: &AppState,
    tenant: &TenantContext,
    pubkey: &PublicKey,
) -> Result<bool, HttpRefusal> {
    state
        .is_guest_cached(tenant.community(), pubkey.as_bytes())
        .await
        .map_err(|e| crate::api::internal_error(&format!("community role lookup: {e}")))
}

/// Refuse a guest on a route that is not for them.
pub(crate) async fn refuse_guest(
    state: &AppState,
    tenant: &TenantContext,
    pubkey: &PublicKey,
) -> Result<(), HttpRefusal> {
    if is_guest(state, tenant, pubkey).await? {
        return Err(read_only());
    }
    Ok(())
}

/// Answers of `POST /query` that are not a list of events, by a key they
/// carry, and are about the reader or one channel they read.
const WRAPPED_ANSWERS: [&str; 5] = [
    "event",
    "changes",
    "summaries",
    "effective_edit",
    "read_state_snapshot",
];

/// Whether a guest may ask `POST /query` this. Refused are the modes that
/// answer about other people or about the community's rules.
pub(crate) fn guest_may_query(raw_filters: &[Value]) -> bool {
    const REFUSED: [&str; 4] = [
        "membership_public",
        "governance",
        "git_grants",
        "git_receipts",
    ];
    !raw_filters.iter().any(|filter| {
        REFUSED.iter().any(|key| {
            filter
                .as_object()
                .is_some_and(|f| f.keys().any(|k| k.starts_with(key)))
        })
    })
}

/// A `POST /query` answer as the reader gets it.
pub(crate) async fn limit_answer(
    state: &AppState,
    tenant: &TenantContext,
    reader: PublicKey,
    community_guest: bool,
    body: &[u8],
    answer: Value,
) -> Result<Value, HttpRefusal> {
    let values = match answer {
        Value::Array(values) => values,
        Value::Object(fields)
            if !community_guest || WRAPPED_ANSWERS.iter().any(|key| fields.contains_key(*key)) =>
        {
            return Ok(Value::Object(fields))
        }
        answer if !community_guest => return Ok(answer),
        _ => return Err(read_only()),
    };
    let concerned = |value: &Value| {
        community_guest
            || value
                .get("kind")
                .and_then(Value::as_u64)
                .is_some_and(|kind| {
                    KINDS_NAMING_PEOPLE
                        .iter()
                        .any(|named| u64::from(*named) == kind)
                })
    };
    let events: Vec<(Value, Option<Event>)> = values
        .into_iter()
        .filter_map(|value| {
            if !concerned(&value) {
                return Some((value, None));
            }
            let event = Event::deserialize(&value).ok()?;
            Some((value, Some(event)))
        })
        .collect();
    let filters: Vec<Filter> = serde_json::from_slice(body).unwrap_or_default();
    let view = ReaderView::load(
        state,
        tenant.community(),
        reader,
        community_guest,
        &filters,
        events.iter().filter_map(|(_, event)| event.as_ref()),
    )
    .await;
    Ok(events
        .into_iter()
        .filter_map(|(value, event)| match event {
            None => Some(value),
            Some(event) => match view.show(&event)? {
                Cow::Borrowed(_) => Some(value),
                Cow::Owned(cut) => serde_json::to_value(cut).ok(),
            },
        })
        .collect())
}

/// What follows a role change into or out of `guest`: the person's channels
/// publish their new role, and every session of theirs and of their agents
/// starts over, as both what they read and whom they bring differ.
pub(crate) async fn after_role_change(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    pubkey: &[u8],
    event_id: &str,
) -> anyhow::Result<()> {
    let channels = state
        .db
        .list_channels_of(Scope::User(
            tenant.community(),
            nostr::PublicKey::from_slice(pubkey)?,
        ))
        .await?;
    for channel in channels {
        state.invalidate_membership(tenant, channel, pubkey);
        emit_group_discovery_events(tenant, state, channel).await?;
    }
    state
        .revoke_live_access(
            tenant,
            pubkey,
            event_id,
            "restricted: your role in this community changed",
        )
        .await
        .map_err(anyhow::Error::msg)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_guest_sends_these_kinds_and_nothing_else() {
        let allowed: Vec<u32> = (0..=65_535).filter(|kind| guest_may_send(*kind)).collect();
        assert_eq!(
            allowed,
            [
                KIND_PROFILE,
                KIND_NIP29_LEAVE_REQUEST,
                KIND_PRESENCE_UPDATE,
                KIND_NIP43_LEAVE_REQUEST,
                KIND_READ_STATE,
                KIND_SCHEDULE_INSTRUCTION,
                KIND_DM_HIDE
            ]
        );
    }

    fn event(by: &Keys, kind: u32, tags: &[&[&str]], content: &str) -> Event {
        EventBuilder::new(nostr::Kind::Custom(kind as u16), content)
            .tags(
                tags.iter()
                    .map(|tag| nostr::Tag::parse(tag.iter().copied()).expect("tag")),
            )
            .allow_self_tagging()
            .sign_with_keys(by)
            .expect("sign")
    }

    fn filter(json: Value) -> Vec<Filter> {
        vec![serde_json::from_value(json).expect("filter")]
    }

    const CHANNEL: &str = "4ecc1e7d-7049-4a87-a45b-c30935ba7a40";

    fn view<'a>(
        reader: &Keys,
        community_guest: bool,
        people_shown_in: &[&str],
        filters: &'a [Filter],
        relay: &'a Keys,
    ) -> ReaderView<'a> {
        let shown = people_shown_in.iter().map(|id| id.parse().expect("id"));
        ReaderView::new(
            reader.public_key(),
            community_guest,
            shown.collect(),
            filters,
            relay,
        )
    }

    fn community_guest<'a>(
        reader: &Keys,
        people_shown_in: &[&str],
        filters: &'a [Filter],
        relay: &'a Keys,
    ) -> ReaderView<'a> {
        view(reader, true, people_shown_in, filters, relay)
    }

    #[test]
    fn the_channel_role_alone_shows_who_is_in_a_channel() {
        let (relay, reader, other) = (Keys::generate(), Keys::generate(), Keys::generate());
        let them = other.public_key().to_hex();
        let joined = serde_json::json!({ "type": "member_joined", "actor": them }).to_string();
        let h: &[&str] = &["h", CHANNEL];
        let naming = [
            event(
                &relay,
                KIND_NIP29_GROUP_MEMBERS,
                &[&["d", CHANNEL], &["p", &them]],
                "",
            ),
            event(
                &relay,
                KIND_NIP29_GROUP_ADMINS,
                &[&["d", CHANNEL], &["p", &them]],
                "",
            ),
            event(&other, KIND_NIP29_PUT_USER, &[h, &["p", &them]], ""),
            event(&other, KIND_NIP29_REMOVE_USER, &[h, &["p", &them]], ""),
            event(&other, KIND_NIP29_LEAVE_REQUEST, &[h], ""),
            event(&relay, KIND_SYSTEM_MESSAGE, &[h], &joined),
        ];
        let filters = filter(serde_json::json!({}));
        for in_community in [true, false] {
            for (shown_in, sees) in [(&[CHANNEL][..], true), (&[][..], false)] {
                let view = view(&reader, in_community, shown_in, &filters, &relay);
                for event in &naming {
                    let told = view.show(event).is_some_and(|shown| {
                        serde_json::to_string(shown.as_ref())
                            .expect("json")
                            .contains(&them)
                    });
                    assert_eq!(told, sees, "guest {in_community}, kind {}", event.kind);
                }
            }
        }
    }

    #[test]
    fn a_member_of_the_community_keeps_everything_outside_channels() {
        let (relay, member, other) = (Keys::generate(), Keys::generate(), Keys::generate());
        let filters = filter(serde_json::json!({}));
        let view = view(&member, false, &[], &filters, &relay);
        for kind in [KIND_PROFILE, KIND_USER_STATUS, KIND_NIP43_MEMBERSHIP_LIST] {
            assert!(view.show(&event(&other, kind, &[], "{}")).is_some());
        }
        let group: &[&[&str]] = &[&["d", CHANNEL], &["t", "group"]];
        let list = event(&relay, KIND_NIP29_GROUP_MEMBERS, group, "");
        assert!(matches!(view.show(&list), Some(Cow::Borrowed(_))));
    }

    #[test]
    fn counts_that_could_name_people_are_checked_event_by_event() {
        for (asked, checked) in [
            (serde_json::json!({"kinds": [39002]}), true),
            (serde_json::json!({"kinds": [9, 9000]}), true),
            (serde_json::json!({}), true),
            (serde_json::json!({"kinds": [9, 40099]}), false),
        ] {
            assert_eq!(count_can_name_people(&filter(asked)[0]), checked);
        }
    }

    #[test]
    fn a_member_list_holds_only_the_guest_and_never_confirms_others() {
        let (relay, guest, other) = (Keys::generate(), Keys::generate(), Keys::generate());
        let (me, them) = (guest.public_key().to_hex(), other.public_key().to_hex());
        let list = event(
            &relay,
            KIND_NIP29_GROUP_MEMBERS,
            &[
                &["d", CHANNEL],
                &["p", &them, "", "owner"],
                &["p", &me, "", "guest"],
            ],
            "",
        );
        let show = |asked: Value| {
            let filters = filter(asked);
            community_guest(&guest, &[], &filters, &relay)
                .show(&list)
                .map(Cow::into_owned)
        };

        let own = show(serde_json::json!({"kinds": [39002], "#p": [me]})).expect("own line");
        assert!(own.verify().is_ok());
        assert_eq!(own.pubkey, relay.public_key());
        assert_eq!(own.created_at, list.created_at);
        assert!(!serde_json::to_string(&own).unwrap().contains(&them));
        assert!(serde_json::to_string(&own).unwrap().contains(&me));
        assert!(show(serde_json::json!({"kinds": [39002], "#p": [them]})).is_none());

        let community = event(
            &relay,
            KIND_NIP43_MEMBERSHIP_LIST,
            &[
                &["-"],
                &["member", &them, "owner"],
                &["member", &me, "guest"],
                &["grant", &them, "maintainer"],
            ],
            "",
        );
        let filters = filter(serde_json::json!({"kinds": [13534]}));
        let own = community_guest(&guest, &[], &filters, &relay)
            .show(&community)
            .expect("own line")
            .into_owned();
        let json = serde_json::to_string(&own).unwrap();
        assert!(json.contains(&me) && !json.contains(&them));
    }

    #[test]
    fn a_person_is_shown_only_when_asked_for_by_key() {
        let (relay, guest, other) = (Keys::generate(), Keys::generate(), Keys::generate());
        for kind in [
            KIND_PROFILE,
            KIND_AGENT_PROFILE,
            KIND_USER_STATUS,
            KIND_PRESENCE_UPDATE,
        ] {
            let person = event(&other, kind, &[], "{}");
            for (asked, shown) in [
                (
                    serde_json::json!({"kinds": [kind], "authors": [other.public_key()]}),
                    true,
                ),
                (serde_json::json!({"kinds": [kind]}), false),
                (serde_json::json!({"ids": [person.id]}), false),
                (serde_json::json!({"kinds": [kind], "search": "a"}), false),
            ] {
                let filters = filter(asked.clone());
                let view = community_guest(&guest, &[], &filters, &relay);
                assert_eq!(view.show(&person).is_some(), shown, "{asked}");
            }
        }
    }

    #[test]
    fn channels_are_read_without_their_comings_and_goings() {
        let (relay, guest, other) = (Keys::generate(), Keys::generate(), Keys::generate());
        let filters = filter(serde_json::json!({}));
        let view = community_guest(&guest, &[], &filters, &relay);
        let h: &[&[&str]] = &[&["h", CHANNEL]];
        assert!(view.show(&event(&other, 9, h, "hello")).is_some());
        let notice = |kind: &str| {
            let content = serde_json::json!({ "type": kind }).to_string();
            event(&relay, KIND_SYSTEM_MESSAGE, h, &content)
        };
        for hidden in [
            "member_joined",
            "member_left",
            "member_removed",
            "member_added",
            "owner_granted",
        ] {
            assert!(view.show(&notice(hidden)).is_none(), "{hidden}");
        }
        assert!(view.show(&notice("topic_changed")).is_some());
    }

    #[test]
    fn groups_of_people_are_hidden_and_channels_shown() {
        let (relay, guest) = (Keys::generate(), Keys::generate());
        let me = guest.public_key().to_hex();
        let filters = filter(serde_json::json!({}));
        let view = community_guest(&guest, &[], &filters, &relay);
        for kind in [
            KIND_NIP29_GROUP_METADATA,
            KIND_NIP29_GROUP_ADMINS,
            KIND_NIP29_GROUP_MEMBERS,
            KIND_NIP29_GROUP_ROLES,
        ] {
            for (channel_type, shown) in [("group", false), ("stream", true)] {
                let tags: &[&[&str]] = &[&["d", CHANNEL], &["t", channel_type], &["p", &me]];
                let state = event(&relay, kind, tags, "");
                assert_eq!(view.show(&state).is_some(), shown, "{kind} {channel_type}");
            }
        }
    }

    #[test]
    fn what_lies_outside_channels_is_hidden_unless_named() {
        let (relay, guest, other) = (Keys::generate(), Keys::generate(), Keys::generate());
        let filters = filter(serde_json::json!({}));
        let view = community_guest(&guest, &[], &filters, &relay);
        let shown: Vec<u32> = (0..=65_535)
            .filter(|kind| {
                !matches!(*kind, KIND_NIP29_GROUP_MEMBERS | KIND_NIP29_GROUP_ADMINS)
                    && *kind != KIND_NIP43_MEMBERSHIP_LIST
            })
            .filter(|kind| {
                let mut bare = event(&other, 1, &[], "");
                bare.kind = nostr::Kind::Custom(*kind as u16);
                view.show(&bare).is_some()
            })
            .collect();
        let mut expected: Vec<u32> = (0..=65_535)
            .filter(|k| shown_outside_channels(*k))
            .collect();
        expected.extend(buzz_db::git_visibility::KINDS.map(|kind| kind as u32));
        expected.sort_unstable();
        assert_eq!(shown, expected);
    }
}
