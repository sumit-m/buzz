//! LOCAL DIVERGENCE (sumit-m/buzz): who adds people to a channel, and as what.
//!
//! In a channel only its owners and admins add people and change roles. Two
//! ways in stay open to anyone: joining a public channel, and bringing one's
//! own agent. [`Admission::decide`] narrows what
//! [`buzz_core::channel::decide_member_put`] allows, never widens it. An agent
//! has a role of its own, whatever its owner's, but never owns a channel. Solo
//! chats, huddle rooms and groups keep Buzz's rules for adding people.

use std::collections::{HashMap, HashSet};

use buzz_core::channel::{ChannelJoinRole, MemberPutDenial};
use buzz_core::CommunityId;

use super::channel::{ChannelRecord, MemberRole};
use crate::Result;

const SOLO_LABEL: &str = "buzz.solo";
/// How the description of a huddle's room starts; its parent's id follows.
const HUDDLE_ROOM: &str = "Buzz Huddle (buzz.huddles/v1)\nparent:";

/// Whether this is what people call a channel: not a Solo chat, a huddle's
/// room, a direct message, a group or an app's own storage.
pub fn is_channel(channel_type: &str, labels: &[String], description: Option<&str>) -> bool {
    matches!(channel_type, "stream" | "forum")
        && !labels.iter().any(|label| label == SOLO_LABEL)
        && !description.is_some_and(|text| text.starts_with(HUDDLE_ROOM))
}

/// What the decisions about one channel read besides its roles.
pub(crate) struct Admission {
    is_channel: bool,
    joining_gives_member: bool,
    guests: HashSet<Vec<u8>>,
    /// Agents, with their recorded owners.
    owners: HashMap<Vec<u8>, Vec<u8>>,
}

/// One person to put into the channel.
pub(crate) struct Candidate<'a> {
    pub(crate) key: &'a [u8],
    pub(crate) actor: &'a [u8],
    pub(crate) actor_role: Option<MemberRole>,
    pub(crate) current: Option<&'a str>,
    pub(crate) requested: Option<MemberRole>,
}

impl Admission {
    pub(crate) async fn load(
        conn: &mut sqlx::PgConnection,
        community: CommunityId,
        channel: &ChannelRecord,
        targets: &[Vec<u8>],
    ) -> Result<Self> {
        let owners: Vec<(Vec<u8>, Vec<u8>)> = sqlx::query_as(
            "SELECT pubkey, agent_owner_pubkey FROM users \
             WHERE community_id = $1 AND pubkey = ANY($2) AND agent_owner_pubkey IS NOT NULL",
        )
        .bind(community.as_uuid())
        .bind(targets)
        .fetch_all(&mut *conn)
        .await?;
        Ok(Self {
            is_channel: is_channel(
                &channel.channel_type,
                &channel.labels,
                channel.description.as_deref(),
            ),
            joining_gives_member: channel.visibility == "open"
                && ChannelJoinRole::parse_fail_closed(&channel.join_role)
                    == ChannelJoinRole::Member,
            guests: super::guests::guests_among(conn, community, targets).await?,
            owners: owners.into_iter().collect(),
        })
    }

    /// The role to store for `put`, which Buzz's own rules allow as `role`.
    pub(crate) fn decide(
        &self,
        put: &Candidate<'_>,
        role: MemberRole,
    ) -> std::result::Result<MemberRole, MemberPutDenial> {
        let becomes_owner = role == MemberRole::Owner && put.current != Some(role.as_str());
        if self.is_channel && becomes_owner && self.owners.contains_key(put.key) {
            return Err(MemberPutDenial::AgentOwner);
        }
        let elevated = put.actor_role.is_some_and(|actor| actor.is_elevated());
        if let Some(current) = put.current {
            return if elevated || current == role.as_str() {
                Ok(role)
            } else {
                Err(MemberPutDenial::RoleChange)
            };
        }
        if elevated && put.requested.is_some() {
            return Ok(role);
        }
        let joins = put.key == put.actor;
        if self.is_channel && !elevated && !joins && !self.owns(put.actor, put.key) {
            return Err(MemberPutDenial::AdminOnlyAdds);
        }
        if self.guests.contains(put.key) {
            return Ok(MemberRole::Guest);
        }
        if joins || put.requested.is_some() {
            return Ok(role);
        }
        Ok(self.starting_role(put.key).unwrap_or(role))
    }

    /// The role of someone added without naming one, or `None` where Buzz's
    /// own applies.
    pub(crate) fn starting_role(&self, key: &[u8]) -> Option<MemberRole> {
        if self.guests.contains(key) {
            Some(MemberRole::Guest)
        } else if !self.is_channel {
            None
        } else if self.owners.contains_key(key) {
            Some(MemberRole::Bot)
        } else if self.joining_gives_member {
            Some(MemberRole::Member)
        } else {
            Some(MemberRole::Guest)
        }
    }

    fn owns(&self, owner: &[u8], agent: &[u8]) -> bool {
        self.owners
            .get(agent)
            .is_some_and(|recorded| recorded == owner)
    }
}
