//! LOCAL DIVERGENCE (sumit-m/buzz): who creates channels, groups and
//! repositories.
//!
//! The community decides between every member and its owners, admins and
//! maintainers ([`ChannelCreationPolicy`]). Agents never do: they work inside
//! what people made. Solo chats, direct messages, huddles' rooms and apps'
//! own private storage are nobody's channel and stay open to all, until an
//! edit would turn one into a channel. A repository goes only in a channel
//! its creator takes part in.

use buzz_core::community::ChannelCreationPolicy;
use buzz_core::governance::RepoCoordinate;
use buzz_core::kind::{
    event_kind_u32, KIND_GIT_REPO_ANNOUNCEMENT, KIND_NIP29_CREATE_GROUP, KIND_NIP29_EDIT_METADATA,
};
use buzz_core::TenantContext;
use buzz_db::creation::is_channel;
use buzz_db::repo_homes::AtRepo;
use buzz_db::Scope;
use nostr::{Event, PublicKey, TagKind};

use super::ingest::IngestError;
use crate::api::git::binding::{resolve_repo_binding, RepoBinding};
use crate::state::AppState;

const PEOPLE_WITH_A_ROLE: &str =
    "restricted: only the community's owners, admins and maintainers can create channels, groups \
     and repositories";
pub(crate) const NOT_AGENTS: &str =
    "restricted: agents can't create channels, groups or repositories; ask \
     one of the community's owners, admins or maintainers";
const NOT_THAT_CHANNEL: &str = "restricted: you cannot add repositories to that channel";

/// What the community has set, else what the relay is set to.
pub(crate) async fn policy(
    state: &AppState,
    tenant: &TenantContext,
) -> buzz_db::Result<ChannelCreationPolicy> {
    let set = state
        .db
        .channel_creation_policy(Scope::Home(tenant.community()))
        .await?;
    Ok(set.unwrap_or(state.config.channel_creation))
}

pub(crate) async fn may_create(
    state: &AppState,
    tenant: &TenantContext,
    who: &PublicKey,
) -> buzz_db::Result<bool> {
    Ok(refusal(state, tenant, who).await?.is_none())
}

async fn refusal(
    state: &AppState,
    tenant: &TenantContext,
    who: &PublicKey,
) -> buzz_db::Result<Option<&'static str>> {
    let creator = state
        .db
        .creator(Scope::User(tenant.community(), *who))
        .await?;
    let policy = creator.policy.unwrap_or(state.config.channel_creation);
    Ok(if creator.is_agent {
        Some(NOT_AGENTS)
    } else if creator.authority.may_create(policy) {
        None
    } else {
        Some(PEOPLE_WITH_A_ROLE)
    })
}

/// Refuse an event that would create something its sender may not create, or
/// put a repository in a channel they don't take part in. Fails closed on a
/// database error.
pub(crate) async fn enforce(
    state: &AppState,
    tenant: &TenantContext,
    event: &Event,
) -> Result<(), IngestError> {
    enforce_created(state, tenant, event).await?;
    if may_put_repository(state, tenant, event)
        .await
        .map_err(unknown)?
    {
        Ok(())
    } else {
        Err(IngestError::AuthFailed(NOT_THAT_CHANNEL.into()))
    }
}

/// Whether the sender may have the repository they announce in the channel it
/// names. Once it has one, only a move gives it another
/// ([`buzz_db::repo_homes`]).
async fn may_put_repository(
    state: &AppState,
    tenant: &TenantContext,
    event: &Event,
) -> buzz_db::Result<bool> {
    if event_kind_u32(event) != KIND_GIT_REPO_ANNOUNCEMENT {
        return Ok(true);
    }
    let RepoBinding::Bound(channel) = resolve_repo_binding(event) else {
        return Ok(true);
    };
    let repo = RepoCoordinate {
        owner: event.pubkey.to_hex(),
        name: buzz_db::event::extract_d_tag(event).unwrap_or_default(),
    };
    let sender = Scope::User(tenant.community(), event.pubkey);
    if state.db.at_repo(sender.clone(), &repo).await? != AtRepo::NoChannel {
        return Ok(true);
    }
    state.db.may_add_repo(sender, channel).await
}

async fn enforce_created(
    state: &AppState,
    tenant: &TenantContext,
    event: &Event,
) -> Result<(), IngestError> {
    if !creates(state, tenant, event).await.map_err(unknown)? {
        return Ok(());
    }
    match refusal(state, tenant, &event.pubkey)
        .await
        .map_err(unknown)?
    {
        None => Ok(()),
        Some(reason) => Err(IngestError::AuthFailed(reason.into())),
    }
}

fn unknown(error: buzz_db::DbError) -> IngestError {
    IngestError::Internal(format!(
        "error: internal error checking who may create: {error}"
    ))
}

async fn creates(state: &AppState, tenant: &TenantContext, event: &Event) -> buzz_db::Result<bool> {
    match event_kind_u32(event) {
        KIND_NIP29_CREATE_GROUP => Ok(Shape::made_by(event).is_some_and(|made| made.is_shared())),
        KIND_NIP29_EDIT_METADATA => becomes_shared(state, tenant, event).await,
        KIND_GIT_REPO_ANNOUNCEMENT => is_new_repository(state, tenant, event).await,
        _ => Ok(false),
    }
}

async fn becomes_shared(
    state: &AppState,
    tenant: &TenantContext,
    event: &Event,
) -> buzz_db::Result<bool> {
    let Some(channel) = super::ingest::extract_channel_id(event) else {
        return Ok(false);
    };
    let scope = Scope::Channel(tenant.community(), channel);
    let before = match state.db.get_channel_for_event_write(scope).await {
        Ok(channel) => Shape {
            channel_type: channel.channel_type,
            open: channel.visibility == "open",
            labels: channel.labels,
            description: channel.description,
        },
        Err(buzz_db::DbError::ChannelNotFound(_)) => return Ok(false),
        Err(error) => return Err(error),
    };
    Ok(!before.is_shared() && before.edited_by(event).is_shared())
}

/// Whether the announcement names a repository its sender doesn't have yet;
/// later ones change that repository.
async fn is_new_repository(
    state: &AppState,
    tenant: &TenantContext,
    event: &Event,
) -> buzz_db::Result<bool> {
    let name = buzz_db::event::extract_d_tag(event).unwrap_or_default();
    let owner = state
        .db
        .repo_name_owner(Scope::Home(tenant.community()), &name)
        .await?;
    Ok(owner.is_none_or(|owner| owner != event.pubkey.to_hex()))
}

/// What tells a channel from the conversations everyone may start.
struct Shape {
    channel_type: String,
    open: bool,
    labels: Vec<String>,
    description: Option<String>,
}

impl Shape {
    /// What a kind:9007 makes, or `None` when it is refused for its type. Of
    /// a repeated tag the first counts, as where the channel is made.
    fn made_by(event: &Event) -> Option<Self> {
        let channel_type = super::side_effects::create_channel_type(event).ok()?;
        let visibility = values(event, "visibility").next();
        Some(Self {
            open: visibility.unwrap_or(channel_type.default_visibility().as_str()) != "private",
            channel_type: channel_type.as_str().into(),
            labels: values(event, "t").map(str::to_owned).collect(),
            description: values(event, "about").next().map(str::to_owned),
        })
    }

    /// The channel after a kind:9002. Of a repeated tag the last counts, as
    /// where the edit is applied.
    fn edited_by(mut self, event: &Event) -> Self {
        if let Some(visibility) = values(event, "visibility").last() {
            self.open = visibility != "private";
        }
        if let Some(about) = values(event, "about").last() {
            self.description = Some(about.to_owned());
        }
        if event.tags.iter().any(|tag| tag.kind() == TagKind::t()) {
            self.labels = values(event, "t").map(str::to_owned).collect();
        }
        self
    }

    fn is_shared(&self) -> bool {
        self.open
            || matches!(self.channel_type.as_str(), "group" | "workflow")
            || is_channel(
                &self.channel_type,
                &self.labels,
                self.description.as_deref(),
            )
    }
}

fn values<'a>(event: &'a Event, name: &'a str) -> impl DoubleEndedIterator<Item = &'a str> {
    event
        .tags
        .iter()
        .filter_map(move |tag| match tag.as_slice() {
            [tag_name, value, ..] if tag_name == name => Some(value.as_str()),
            _ => None,
        })
}
