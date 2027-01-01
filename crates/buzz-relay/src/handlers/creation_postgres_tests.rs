//! LOCAL DIVERGENCE (sumit-m/buzz): Postgres-backed tests for who may create
//! channels, groups and repositories ([`super::creation`]).

use std::sync::Arc;

use buzz_core::community::{ChannelCreationPolicy, CommunityGrant};
use buzz_core::kind::{
    KIND_GIT_REPO_ANNOUNCEMENT, KIND_NIP29_CREATE_GROUP, KIND_NIP29_EDIT_METADATA,
    KIND_NIP29_PUT_USER, KIND_NIP29_REMOVE_USER, RELAY_ADMIN_SET_COMMUNITY_SETTINGS,
};
use buzz_core::TenantContext;
use buzz_db::relay_members::GrantResult;
use buzz_db::Scope;
use nostr::{Event, Keys};
use uuid::Uuid;

use super::community_grants_postgres_tests::{seed, sign, strs};
use super::creation::{may_create, policy};
use super::group_state_postgres_tests::{community, http_auth, state};
use super::ingest::{ingest_event, IngestAuth, IngestError};
use crate::state::AppState;

pub(super) struct Fixture {
    pub(super) state: Arc<AppState>,
    pub(super) tenant: TenantContext,
    pub(super) owner: Keys,
    pub(super) maintainer: Keys,
    pub(super) member: Keys,
    pub(super) agent: Keys,
}

impl Fixture {
    pub(super) async fn new(label: &str) -> Self {
        let state = state().await;
        let tenant = community(&state, label).await;
        let [owner, maintainer, member, agent] = std::array::from_fn(|_| Keys::generate());
        for (who, role) in [
            (&owner, "owner"),
            (&maintainer, "member"),
            (&member, "member"),
        ] {
            seed(&state, &tenant, who, role).await;
        }
        let granted = state
            .db
            .set_relay_member_grant(
                tenant.community(),
                &owner.public_key().to_hex(),
                &maintainer.public_key().to_hex(),
                CommunityGrant::Maintainer,
                true,
                &state.relay_keypair,
            )
            .await
            .expect("a maintainer");
        assert!(matches!(granted.outcome, GrantResult::Changed));
        let community = Scope::Home(tenant.community());
        for who in [&owner, &agent] {
            state
                .db
                .ensure_user(community.clone(), who.public_key().as_bytes())
                .await
                .expect("a user");
        }
        state
            .db
            .set_agent_owner(
                community,
                agent.public_key().as_bytes(),
                owner.public_key().as_bytes(),
            )
            .await
            .expect("the owner's agent");
        let f = Self {
            state,
            tenant,
            owner,
            maintainer,
            member,
            agent,
        };
        f.set("maintainers", &f.owner).await.expect("the setting");
        f
    }

    pub(super) async fn set(&self, value: &str, who: &Keys) -> Result<(), IngestError> {
        let tags = vec![strs(&["channel_creation", value])];
        self.send(who, RELAY_ADMIN_SET_COMMUNITY_SETTINGS, tags)
            .await
    }

    pub(super) async fn send(
        &self,
        who: &Keys,
        kind: u32,
        tags: Vec<Vec<String>>,
    ) -> Result<(), IngestError> {
        self.send_signed(who, sign(who, kind, tags)).await
    }

    pub(super) async fn send_signed(&self, who: &Keys, event: Event) -> Result<(), IngestError> {
        let mut auth = http_auth(who);
        if let IngestAuth::Http { scopes, .. } = &mut auth {
            scopes.extend([buzz_auth::Scope::ReposWrite, buzz_auth::Scope::AdminUsers]);
        }
        let result = ingest_event(&self.state, &self.tenant, event, auth).await?;
        if result.accepted {
            Ok(())
        } else {
            Err(IngestError::Rejected(result.message))
        }
    }

    pub(super) async fn create(&self, who: &Keys, extra: &[&[&str]]) -> Result<Uuid, IngestError> {
        let id = Uuid::new_v4();
        let mut tags = vec![
            strs(&["h", &id.to_string()]),
            strs(&["name", &format!("made {id}")]),
        ];
        tags.extend(extra.iter().map(|tag| strs(tag)));
        self.send(who, KIND_NIP29_CREATE_GROUP, tags).await?;
        Ok(id)
    }

    pub(super) async fn edit(
        &self,
        who: &Keys,
        channel: Uuid,
        tag: &[&str],
    ) -> Result<(), IngestError> {
        let tags = vec![strs(&["h", &channel.to_string()]), strs(tag)];
        self.send(who, KIND_NIP29_EDIT_METADATA, tags).await
    }

    pub(super) async fn announce(&self, who: &Keys, name: &str) -> Result<(), IngestError> {
        let tags = vec![strs(&["d", name]), strs(&["name", name])];
        self.send(who, KIND_GIT_REPO_ANNOUNCEMENT, tags).await
    }

    pub(super) async fn announce_in(
        &self,
        who: &Keys,
        name: &str,
        channel: Uuid,
    ) -> Result<(), IngestError> {
        let channel = strs(&["buzz-channel", &channel.to_string()]);
        let tags = vec![strs(&["d", name]), strs(&["name", name]), channel];
        self.send(who, KIND_GIT_REPO_ANNOUNCEMENT, tags).await
    }

    /// Gives `who` the channel role, or takes them out for `None`.
    pub(super) async fn put(&self, channel: Uuid, who: &Keys, role: Option<&str>) {
        let mut tags = vec![
            strs(&["h", &channel.to_string()]),
            strs(&["p", &who.public_key().to_hex()]),
            // Or doing it again within a second would be the same event.
            strs(&["nonce", &Uuid::new_v4().to_string()]),
        ];
        let kind = match role {
            Some(role) => {
                tags.push(strs(&["role", role]));
                KIND_NIP29_PUT_USER
            }
            None => KIND_NIP29_REMOVE_USER,
        };
        self.send(&self.owner, kind, tags)
            .await
            .unwrap_or_else(|error| panic!("as {role:?}: {error:?}"));
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_agent_is_a_channels_admin_at_most() {
    let f = Fixture::new("agent-roles").await;
    let channel = f.create(&f.owner, &[]).await.expect("a channel");
    for (role, may) in [("admin", true), ("owner", false), ("guest", true)] {
        let tags = vec![
            strs(&["h", &channel.to_string()]),
            strs(&["p", &f.agent.public_key().to_hex()]),
            strs(&["role", role]),
        ];
        let put = f.send(&f.owner, KIND_NIP29_PUT_USER, tags).await;
        assert_eq!(put.is_ok(), may, "{role}: {put:?}");
    }
}

pub(super) fn is_refused<T>(result: Result<T, IngestError>) -> bool {
    matches!(result, Err(IngestError::AuthFailed(reason)) if reason.starts_with("restricted:"))
}

const SOLO: &[&[&str]] = &[&["visibility", "private"], &["t", "buzz.solo"]];

#[tokio::test]
#[ignore = "requires Postgres"]
async fn channels_groups_and_repositories_are_made_by_people_with_a_role() {
    let f = Fixture::new("creates").await;
    let shapes: [&[&[&str]]; 5] = [
        &[],
        &[&["visibility", "private"]],
        &[&["channel_type", "group"]],
        &[&["t", "buzz.solo"]],
        &[&["channel_type", "system"], &["visibility", "open"]],
    ];
    for shape in shapes {
        for who in [&f.owner, &f.maintainer] {
            f.create(who, shape).await.expect("a role creates");
        }
        for who in [&f.member, &f.agent] {
            assert!(is_refused(f.create(who, shape).await), "{shape:?}");
        }
    }
    f.announce(&f.maintainer, "site")
        .await
        .expect("a repository");
    for who in [&f.member, &f.agent] {
        assert!(is_refused(f.announce(who, "tools").await));
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_repository_goes_only_where_its_creator_takes_part() {
    let f = Fixture::new("repo-channel").await;
    let channel = f
        .create(&f.owner, &[&["visibility", "private"]])
        .await
        .expect("a channel");
    for role in [None, Some("guest")] {
        if role.is_some() {
            f.put(channel, &f.maintainer, role).await;
        }
        let made = f.announce_in(&f.maintainer, "site", channel).await;
        assert!(is_refused(made), "as {role:?}");
    }
    f.announce(&f.maintainer, "site")
        .await
        .expect("one without a channel");
    let put = f.announce_in(&f.maintainer, "site", channel).await;
    assert!(is_refused(put), "nor is it put there later");
    f.put(channel, &f.maintainer, Some("member")).await;
    f.announce_in(&f.maintainer, "site", channel)
        .await
        .expect("as a member");
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn everyone_starts_conversations_but_makes_no_channel_of_them() {
    let f = Fixture::new("conversations").await;
    let room = format!("Buzz Huddle (buzz.huddles/v1)\nparent:{}", Uuid::new_v4());
    for who in [&f.member, &f.agent] {
        f.create(who, &[&["visibility", "private"], &["about", &room]])
            .await
            .expect("a huddle's room");
        f.create(who, &[&["channel_type", "system"]])
            .await
            .expect("an app's storage");
        let solo = f.create(who, SOLO).await.expect("a Solo chat");
        f.edit(who, solo, &["name", "renamed"])
            .await
            .expect("a new name");
        for tag in [["visibility", "open"], ["t", "design"]] {
            assert!(is_refused(f.edit(who, solo, &tag).await), "{tag:?}");
        }
    }
    let solo = f.create(&f.maintainer, SOLO).await.expect("a Solo chat");
    f.edit(&f.maintainer, solo, &["t", "design"])
        .await
        .expect("a maintainer makes it a channel");
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn members_create_where_the_community_lets_them_and_agents_never() {
    let f = Fixture::new("setting").await;
    for who in [&f.member, &f.maintainer, &f.agent] {
        f.set("members", who).await.expect_err("not theirs to set");
    }
    f.set("everyone", &f.owner)
        .await
        .expect_err("no such value");

    f.set("members", &f.owner).await.expect("the owner sets it");
    assert_eq!(
        policy(&f.state, &f.tenant).await.expect("read"),
        ChannelCreationPolicy::Members
    );
    f.create(&f.member, &[]).await.expect("a member creates");
    f.announce(&f.member, "mine").await.expect("a repository");
    for (who, may) in [(&f.member, true), (&f.agent, false)] {
        let answer = may_create(&f.state, &f.tenant, &who.public_key()).await;
        assert_eq!(answer.expect("read"), may);
    }
    assert!(is_refused(f.create(&f.agent, &[]).await));
    assert!(is_refused(f.announce(&f.agent, "its").await));

    f.set("maintainers", &f.owner).await.expect("back");
    f.announce(&f.member, "mine")
        .await
        .expect("what one has is still changed");
    assert!(is_refused(f.announce(&f.member, "another").await));
}
