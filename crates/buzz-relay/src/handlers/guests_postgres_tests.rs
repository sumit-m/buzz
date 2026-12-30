//! LOCAL DIVERGENCE (sumit-m/buzz): Postgres-backed tests for guests of a
//! community ([`super::guests`], [`buzz_db::guests`]).

use std::sync::Arc;

use buzz_core::kind::{
    KIND_DM_OPEN, KIND_NIP29_CREATE_GROUP, KIND_NIP29_PUT_USER, KIND_NIP43_LEAVE_REQUEST,
    KIND_PRESENCE_UPDATE, KIND_PROFILE, KIND_REACTION, KIND_READ_STATE, KIND_STREAM_MESSAGE,
    RELAY_ADMIN_ADD_MEMBER, RELAY_ADMIN_CHANGE_ROLE, RELAY_ADMIN_REMOVE_MEMBER,
};
use buzz_core::TenantContext;
use buzz_db::Scope;
use nostr::Keys;
use uuid::Uuid;

use super::community_grants_postgres_tests::{seed, sign, strs};
use super::group_state_postgres_tests::{
    community, create_channel, edit_channel, group_state_tags, http_auth, state,
};
use super::ingest::{ingest_event, IngestError};
use super::relay_admin::handle_relay_admin_event;
use crate::api::relay_members::{check_relay_membership_authoritative, MembershipDecision};
use crate::state::AppState;

struct Fixture {
    state: Arc<AppState>,
    tenant: TenantContext,
    owner: Keys,
}

impl Fixture {
    async fn new(label: &str) -> Self {
        let state = state().await;
        let tenant = community(&state, label).await;
        let owner = Keys::generate();
        seed(&state, &tenant, &owner, "owner").await;
        Self {
            state,
            tenant,
            owner,
        }
    }

    async fn command(&self, kind: u32, target: &Keys, role: Option<&str>) -> Result<(), String> {
        let mut tags = vec![strs(&["p", &target.public_key().to_hex()])];
        tags.extend(role.map(|role| strs(&["role", role])));
        handle_relay_admin_event(&self.tenant, &self.state, &sign(&self.owner, kind, tags))
            .await
            .map_err(|error| format!("{error:?}"))
    }

    async fn guest(&self) -> Keys {
        let guest = Keys::generate();
        self.command(RELAY_ADMIN_ADD_MEMBER, &guest, Some("guest"))
            .await
            .expect("add a guest");
        guest
    }

    async fn channel(&self, extra: &[&[&str]]) -> Uuid {
        create_channel(&self.state, &self.tenant, &self.owner, extra).await
    }

    async fn role(&self, channel: Uuid, who: &Keys) -> Option<String> {
        self.state
            .db
            .get_member_role(
                Scope::Channel(self.tenant.community(), channel),
                who.public_key().as_bytes(),
            )
            .await
            .expect("read channel role")
    }

    async fn put(&self, channel: Uuid, who: &Keys, role: Option<&str>) -> Result<(), String> {
        let mut tags = vec![
            strs(&["h", &channel.to_string()]),
            strs(&["p", &who.public_key().to_hex()]),
        ];
        tags.extend(role.map(|role| strs(&["role", role])));
        self.send(&self.owner, KIND_NIP29_PUT_USER, tags)
            .await
            .map_err(|error| format!("{error:?}"))
    }

    async fn send(&self, who: &Keys, kind: u32, tags: Vec<Vec<String>>) -> Result<(), IngestError> {
        ingest_event(
            &self.state,
            &self.tenant,
            sign(who, kind, tags),
            http_auth(who),
        )
        .await
        .and_then(|result| {
            if result.accepted {
                Ok(())
            } else {
                Err(IngestError::Rejected(result.message))
            }
        })
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_guest_is_a_guest_in_every_public_channel_old_and_new() {
    let f = Fixture::new("guest-channels").await;
    let before = f.channel(&[]).await;
    let private = f.channel(&[&["visibility", "private"]]).await;
    let guest = f.guest().await;
    let after = f.channel(&[]).await;

    assert_eq!(f.role(before, &guest).await.as_deref(), Some("guest"));
    assert_eq!(f.role(after, &guest).await.as_deref(), Some("guest"));
    assert_eq!(f.role(private, &guest).await, None);

    let listed = group_state_tags(&f.state, &f.tenant, before, 39002).await;
    let key = guest.public_key().to_hex();
    assert!(listed.contains(&strs(&["p", &key, "", "guest"])));

    edit_channel(
        &f.state,
        &f.tenant,
        &f.owner,
        private,
        &[&["visibility", "open"]],
    )
    .await
    .expect("make it public");
    assert_eq!(f.role(private, &guest).await.as_deref(), Some("guest"));
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn no_channel_gives_a_guest_more_than_the_guest_role() {
    let f = Fixture::new("guest-roles").await;
    let public = f.channel(&[]).await;
    let private = f.channel(&[&["visibility", "private"]]).await;
    let guest = f.guest().await;

    f.put(private, &guest, Some("member"))
        .await
        .expect("an owner adds a guest to a private channel");
    assert_eq!(f.role(private, &guest).await.as_deref(), Some("guest"));

    // `member` in the private channel would repeat the event above.
    for (channel, roles) in [
        (public, &["member", "admin", "owner"][..]),
        (private, &["admin", "owner"]),
    ] {
        for role in roles {
            let refused = f.put(channel, &guest, Some(*role)).await.unwrap_err();
            assert!(refused.contains("guests can only read"), "{refused}");
            assert_eq!(f.role(channel, &guest).await.as_deref(), Some("guest"));
        }
    }

    f.send(
        &f.owner,
        KIND_DM_OPEN,
        vec![strs(&["p", &guest.public_key().to_hex()])],
    )
    .await
    .expect("open a direct message");
    let channels = f
        .state
        .db
        .list_channels_of(Scope::User(f.tenant.community(), guest.public_key()))
        .await
        .expect("channels of the guest");
    assert_eq!(channels.len(), 3);
    for channel in channels {
        assert_eq!(f.role(channel, &guest).await.as_deref(), Some("guest"));
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_guest_sends_nothing_into_the_community() {
    let f = Fixture::new("guest-writes").await;
    let channel = f.channel(&[]).await.to_string();
    let guest = f.guest().await;
    let owner = f.owner.public_key().to_hex();
    let h = || strs(&["h", &channel]);

    let refused = [
        (KIND_STREAM_MESSAGE, vec![h()]),
        (KIND_REACTION, vec![strs(&["e", &"0".repeat(64)])]),
        (KIND_DM_OPEN, vec![strs(&["p", &owner])]),
        (
            KIND_NIP29_CREATE_GROUP,
            vec![
                strs(&["h", &Uuid::new_v4().to_string()]),
                strs(&["name", "guest-made"]),
            ],
        ),
        (9021, vec![h()]),
        (9022, vec![h()]),
        (30620, vec![h(), strs(&["d", "flow"])]),
        (1984, vec![strs(&["p", &owner, "spam"])]),
    ];
    for (kind, tags) in refused {
        match f.send(&guest, kind, tags).await {
            Err(IngestError::AuthFailed(message)) => {
                assert_eq!(message, super::guests::READ_ONLY, "kind {kind}")
            }
            other => panic!("kind {kind}: {other:?}"),
        }
    }
    for kind in [
        KIND_PROFILE,
        KIND_READ_STATE,
        KIND_PRESENCE_UPDATE,
        KIND_NIP43_LEAVE_REQUEST,
    ] {
        super::guests::enforce_guest_writes(&f.state, &f.tenant, kind, &guest.public_key())
            .await
            .unwrap_or_else(|error| panic!("kind {kind}: {error:?}"));
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn channel_roles_follow_a_change_of_community_role() {
    let f = Fixture::new("guest-changes").await;
    let public = f.channel(&[]).await;
    let announce = f.channel(&[]).await;
    edit_channel(
        &f.state,
        &f.tenant,
        &f.owner,
        announce,
        &[&["join_role", "guest"]],
    )
    .await
    .expect("an announce channel");
    let private = f.channel(&[&["visibility", "private"]]).await;
    let person = f.guest().await;
    f.put(private, &person, None).await.expect("add to private");

    f.command(RELAY_ADMIN_CHANGE_ROLE, &person, Some("member"))
        .await
        .expect("make a member");
    assert_eq!(f.role(public, &person).await.as_deref(), Some("member"));
    assert_eq!(f.role(announce, &person).await.as_deref(), Some("guest"));
    assert_eq!(f.role(private, &person).await.as_deref(), Some("guest"));
    let h = vec![strs(&["h", &public.to_string()])];
    super::guests::enforce_guest_writes(
        &f.state,
        &f.tenant,
        KIND_STREAM_MESSAGE,
        &person.public_key(),
    )
    .await
    .expect("a member writes");

    f.put(private, &person, Some("admin"))
        .await
        .expect("a member can be promoted");
    f.command(RELAY_ADMIN_CHANGE_ROLE, &person, Some("guest"))
        .await
        .expect("make a guest");
    for channel in [public, announce, private] {
        assert_eq!(f.role(channel, &person).await.as_deref(), Some("guest"));
    }
    assert!(f.send(&person, KIND_STREAM_MESSAGE, h).await.is_err());
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_member_who_returns_as_a_guest_keeps_channels_and_only_reads() {
    let f = Fixture::new("guest-returns").await;
    let private = f.channel(&[&["visibility", "private"]]).await;
    let person = Keys::generate();
    f.command(RELAY_ADMIN_ADD_MEMBER, &person, None)
        .await
        .expect("add a member");
    f.put(private, &person, Some("member"))
        .await
        .expect("add to private");
    f.command(RELAY_ADMIN_REMOVE_MEMBER, &person, None)
        .await
        .expect("remove");
    f.command(RELAY_ADMIN_ADD_MEMBER, &person, Some("guest"))
        .await
        .expect("return as a guest");
    assert_eq!(f.role(private, &person).await.as_deref(), Some("guest"));
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_invite_carries_its_role() {
    let f = Fixture::new("guest-invites").await;
    let public = f.channel(&[]).await;
    for (role, in_channel) in [("guest", Some("guest")), ("member", None)] {
        let invite = f
            .state
            .db
            .mint_relay_invite_as_admin(
                Scope::Home(f.tenant.community()),
                &f.owner.public_key().to_hex(),
                buzz_db::relay_invite::InviteExpiry::After(3600),
                Some(1),
                role,
            )
            .await
            .expect("mint");
        let person = Keys::generate();
        let key = person.public_key().to_hex();
        f.state
            .db
            .claim_relay_invite_with_owner(
                Scope::Home(f.tenant.community()),
                &buzz_core::invite::hash_v2_code(&invite.code),
                &key,
                None,
                None,
                &f.state.relay_keypair,
            )
            .await
            .map(|write| write.outcome)
            .expect("claim");
        f.state.invalidate_restrictions(&f.tenant);
        super::side_effects::auto_join_default_channels(&f.tenant, &f.state, &key, None).await;
        let member = f
            .state
            .db
            .get_relay_member(Scope::Home(f.tenant.community()), &key)
            .await
            .expect("read role")
            .expect("joined");
        assert_eq!(member.role, role);
        assert_eq!(f.role(public, &person).await.as_deref(), in_channel);
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_guest_brings_no_agents() {
    let mut f = Fixture::new("guest-agents").await;
    let mut state = (*f.state).clone();
    let mut config = (*state.config).clone();
    config.allow_nip_oa_auth = true;
    state.config = Arc::new(config);
    f.state = Arc::new(state);
    sqlx::query("UPDATE communities SET require_relay_membership = true WHERE id = $1")
        .bind(f.tenant.community().as_uuid())
        .execute(f.state.db.pool())
        .await
        .expect("members only");
    let member = Keys::generate();
    seed(&f.state, &f.tenant, &member, "member").await;
    let guest = f.guest().await;
    for (owner, admitted) in [(&member, true), (&guest, false)] {
        let agent = Keys::generate();
        let tag = buzz_sdk::nip_oa::compute_auth_tag(owner, &agent.public_key(), "")
            .expect("owner's tag");
        let decision = check_relay_membership_authoritative(
            &f.state,
            f.tenant.community(),
            agent.public_key().as_bytes(),
            Some(&tag),
            Some(nostr::Timestamp::now().as_secs()),
            None,
        )
        .await
        .expect("decide");
        assert_eq!(
            matches!(decision, MembershipDecision::ViaOwner(_)),
            admitted
        );
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_guest_who_was_removed_from_a_public_channel_still_only_reads() {
    let f = Fixture::new("guest-removed").await;
    let public = f.channel(&[]).await;
    let guest = f.guest().await;
    let member = Keys::generate();
    seed(&f.state, &f.tenant, &member, "member").await;
    f.send(
        &f.owner,
        buzz_core::kind::KIND_NIP29_REMOVE_USER,
        vec![
            strs(&["h", &public.to_string()]),
            strs(&["p", &guest.public_key().to_hex()]),
        ],
    )
    .await
    .expect("remove the guest");
    let channel = f
        .state
        .db
        .get_channel(Scope::Channel(f.tenant.community(), public))
        .await
        .expect("channel");
    for (person, may) in [(&member, true), (&guest, false)] {
        let posts = super::ingest::may_post(
            &f.state,
            f.tenant.community(),
            public,
            person.public_key().as_bytes(),
            &channel,
            false,
            super::ingest::ChannelWrite::Post,
        )
        .await
        .expect("decide");
        assert_eq!(posts, may);
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_admin_removes_guests_and_members_but_no_admin() {
    let f = Fixture::new("guest-removal").await;
    let (admin, other_admin, member) = (Keys::generate(), Keys::generate(), Keys::generate());
    seed(&f.state, &f.tenant, &admin, "admin").await;
    seed(&f.state, &f.tenant, &other_admin, "admin").await;
    seed(&f.state, &f.tenant, &member, "member").await;
    let guest = f.guest().await;
    for (target, removed) in [(&guest, true), (&member, true), (&other_admin, false)] {
        let tags = vec![strs(&["p", &target.public_key().to_hex()])];
        let event = sign(&admin, RELAY_ADMIN_REMOVE_MEMBER, tags);
        let result = handle_relay_admin_event(&f.tenant, &f.state, &event).await;
        assert_eq!(result.is_ok(), removed, "{result:?}");
    }
}
