//! LOCAL DIVERGENCE (sumit-m/buzz): guests of a community, the lowest
//! community role. A guest is in every public channel and only reads; see
//! [`buzz_db::guests`] for how that is stored.

use std::borrow::Cow;
use std::sync::Arc;

use axum::http::StatusCode;
use axum::Json;
use buzz_core::channel::channel_type_from_group_state_tags;
use buzz_core::filter::filters_match;
use buzz_core::kind::{
    event_kind_u32, KIND_AGENT_PRESENCE, KIND_AGENT_PROFILE, KIND_CHANNEL_PINS, KIND_DELETION,
    KIND_EMOJI_ENTRY, KIND_EMOJI_LIST, KIND_EMOJI_SET, KIND_HUDDLE_PARTICIPANT_JOINED,
    KIND_HUDDLE_PARTICIPANT_LEFT, KIND_MEMBER_ADDED_NOTIFICATION, KIND_MEMBER_REMOVED_NOTIFICATION,
    KIND_NIP29_GROUP_ADMINS, KIND_NIP29_GROUP_MEMBERS, KIND_NIP29_GROUP_METADATA,
    KIND_NIP29_GROUP_ROLES, KIND_NIP43_LEAVE_REQUEST, KIND_NIP43_MEMBERSHIP_LIST,
    KIND_PRESENCE_UPDATE, KIND_PROFILE, KIND_REACTION, KIND_READ_STATE, KIND_SYSTEM_MESSAGE,
    KIND_THREAD_SUMMARY, KIND_THREAD_WINDOW_BOUNDS, KIND_USER_STATUS, KIND_VERIFIED_PROFILE,
    KIND_WINDOW_BOUNDS,
};
use buzz_core::{StoredEvent, TenantContext};
use buzz_db::Scope;
use nostr::{Alphabet, Event, EventBuilder, Filter, Keys, PublicKey, SingleLetterTag};
use serde_json::Value;
use tracing::warn;
use uuid::Uuid;

use super::groups::is_group;
use super::ingest::IngestError;
use super::side_effects::{emit_group_discovery_events, emit_membership_notification};
use crate::state::AppState;

/// What a guest is told when they send something.
pub(crate) const READ_ONLY: &str = "restricted: guests can only read";

/// The kinds a guest may send: their profile, read marks and settings, online
/// state, and leaving. A kind added later is refused until it is named here.
fn guest_may_send(kind: u32) -> bool {
    matches!(
        kind,
        KIND_PROFILE | KIND_READ_STATE | KIND_PRESENCE_UPDATE | KIND_NIP43_LEAVE_REQUEST
    )
}

/// Refuse what a guest may not send. Fails closed on a database error.
pub(crate) async fn enforce_guest_writes(
    state: &AppState,
    tenant: &TenantContext,
    kind: u32,
    pubkey: &nostr::PublicKey,
) -> Result<(), IngestError> {
    if guest_may_send(kind) {
        return Ok(());
    }
    match state
        .is_guest_cached(tenant.community(), pubkey.as_bytes())
        .await
    {
        Ok(false) => Ok(()),
        Ok(true) => Err(IngestError::AuthFailed(READ_ONLY.into())),
        Err(e) => Err(IngestError::Internal(format!(
            "error: internal error checking community role: {e}"
        ))),
    }
}

/// What one guest gets to see of the events a read found. Channel access is
/// checked before this; it hides people, and what lies outside channels.
pub(crate) struct GuestView<'a> {
    guest: PublicKey,
    filters: &'a [Filter],
    relay: &'a Keys,
}

impl<'a> GuestView<'a> {
    pub(crate) fn new(guest: PublicKey, filters: &'a [Filter], relay: &'a Keys) -> Self {
        Self {
            guest,
            filters,
            relay,
        }
    }

    /// The event as the guest sees it, or `None` when it is hidden.
    pub(crate) fn show<'e>(&self, event: &'e Event) -> Option<Cow<'e, Event>> {
        let kind = event_kind_u32(event);
        if is_people_group(kind, event) {
            return None;
        }
        match kind {
            KIND_NIP29_GROUP_MEMBERS | KIND_NIP29_GROUP_ADMINS | KIND_NIP43_MEMBERSHIP_LIST => {
                self.own_line(event).map(Cow::Owned)
            }
            _ if event.pubkey == self.guest => Some(Cow::Borrowed(event)),
            _ if self.is_hidden(kind, event) => None,
            _ => Some(Cow::Borrowed(event)),
        }
    }

    /// A member list with nobody but the guest, signed again. It has to match
    /// the filters again, or `#p` would tell who else is on the list.
    fn own_line(&self, list: &Event) -> Option<Event> {
        let guest = self.guest.to_hex();
        let tags = list.tags.iter().filter(|tag| match tag.as_slice() {
            [name, key, ..] if matches!(name.as_str(), "p" | "member" | "grant") => *key == guest,
            _ => true,
        });
        let own = EventBuilder::new(list.kind, "")
            .tags(tags.cloned())
            .allow_self_tagging()
            .custom_created_at(list.created_at)
            .sign_with_keys(self.relay)
            .inspect_err(|error| warn!(%error, "a guest's member list was not signed"))
            .ok()?;
        let channel = channel_of(&own);
        let own = StoredEvent::new(own, channel);
        filters_match(self.filters, &own).then_some(own.event)
    }

    fn is_hidden(&self, kind: u32, event: &Event) -> bool {
        match kind {
            KIND_PROFILE | KIND_AGENT_PROFILE | KIND_USER_STATUS | KIND_PRESENCE_UPDATE
            | KIND_AGENT_PRESENCE => !self.names_author(event),
            KIND_VERIFIED_PROFILE => !self.names_subject(event),
            KIND_SYSTEM_MESSAGE => is_member_notice(event),
            KIND_HUDDLE_PARTICIPANT_JOINED | KIND_HUDDLE_PARTICIPANT_LEFT => true,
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

/// "Joined", "left" and the like, which name people of the channel.
fn is_member_notice(event: &Event) -> bool {
    serde_json::from_str::<Value>(&event.content)
        .ok()
        .and_then(|notice| Some(notice.get("type")?.as_str()?.starts_with("member_")))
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

/// A `POST /query` answer as a guest gets it.
pub(crate) fn limit_answer(
    state: &AppState,
    guest: PublicKey,
    body: &[u8],
    answer: Value,
) -> Result<Value, HttpRefusal> {
    let events = match answer {
        Value::Array(events) => events,
        Value::Object(fields) if WRAPPED_ANSWERS.iter().any(|key| fields.contains_key(*key)) => {
            return Ok(Value::Object(fields))
        }
        _ => return Err(read_only()),
    };
    let filters: Vec<Filter> = serde_json::from_slice(body).unwrap_or_default();
    let view = GuestView::new(guest, &filters, &state.relay_keypair);
    Ok(events
        .into_iter()
        .filter_map(|value| {
            let event: Event = serde_json::from_value(value).ok()?;
            serde_json::to_value(view.show(&event)?.as_ref()).ok()
        })
        .collect())
}

/// Put a guest into every public channel.
pub(crate) async fn join_public_channels(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    pubkey: &[u8],
) -> anyhow::Result<()> {
    let channels = state
        .db
        .list_guest_channels(Scope::Home(tenant.community()))
        .await?;
    for channel in channels {
        add_to_channel(tenant, state, channel, Some(pubkey)).await?;
    }
    Ok(())
}

/// Put the community's guests into `channel` when it is public. Called when a
/// channel is created and when its settings change; a failure is logged, as
/// the channel itself is already saved.
pub(crate) async fn fill_channel(tenant: &TenantContext, state: &Arc<AppState>, channel: Uuid) {
    if let Err(error) = add_to_channel(tenant, state, channel, None).await {
        warn!(%channel, %error, "guests were not added to the channel");
    }
}

/// No "joined" message goes to the channel: guests are everywhere, and don't
/// see each other.
async fn add_to_channel(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    channel: Uuid,
    only: Option<&[u8]>,
) -> anyhow::Result<()> {
    let added = state
        .db
        .add_guests_to_channel(Scope::Channel(tenant.community(), channel), only)
        .await?;
    if added.is_empty() {
        return Ok(());
    }
    for guest in &added {
        state.invalidate_membership(tenant, channel, guest);
    }
    emit_group_discovery_events(tenant, state, channel).await?;
    for guest in &added {
        emit_membership_notification(
            tenant,
            state,
            channel,
            guest,
            guest,
            KIND_MEMBER_ADDED_NOTIFICATION,
        )
        .await?;
    }
    Ok(())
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
    if state.is_guest_cached(tenant.community(), pubkey).await? {
        join_public_channels(tenant, state, pubkey).await?;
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
    fn a_guest_sends_four_kinds_and_nothing_else() {
        let allowed: Vec<u32> = (0..=65_535).filter(|kind| guest_may_send(*kind)).collect();
        assert_eq!(
            allowed,
            [
                KIND_PROFILE,
                KIND_PRESENCE_UPDATE,
                KIND_NIP43_LEAVE_REQUEST,
                KIND_READ_STATE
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
            GuestView::new(guest.public_key(), &filters, &relay)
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
        let own = GuestView::new(guest.public_key(), &filters, &relay)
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
                let view = GuestView::new(guest.public_key(), &filters, &relay);
                assert_eq!(view.show(&person).is_some(), shown, "{asked}");
            }
        }
    }

    #[test]
    fn channels_are_read_without_their_comings_and_goings() {
        let (relay, guest, other) = (Keys::generate(), Keys::generate(), Keys::generate());
        let filters = filter(serde_json::json!({}));
        let view = GuestView::new(guest.public_key(), &filters, &relay);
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
        let view = GuestView::new(guest.public_key(), &filters, &relay);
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
        let view = GuestView::new(guest.public_key(), &filters, &relay);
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
