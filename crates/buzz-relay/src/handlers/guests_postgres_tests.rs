//! LOCAL DIVERGENCE (sumit-m/buzz): Postgres-backed tests for guests of a
//! community ([`super::guests`], [`buzz_db::guests`]).

use std::sync::Arc;

use buzz_core::kind::{
    KIND_DELETION, KIND_DM_ADD_MEMBER, KIND_DM_HIDE, KIND_DM_OPEN, KIND_GIT_PULL_REQUEST,
    KIND_GIT_STATUS_CLOSED, KIND_NIP29_CREATE_GROUP, KIND_NIP29_JOIN_REQUEST,
    KIND_NIP29_LEAVE_REQUEST, KIND_NIP29_PUT_USER, KIND_NIP43_LEAVE_REQUEST, KIND_PRESENCE_UPDATE,
    KIND_PROFILE, KIND_REACTION, KIND_READ_STATE, KIND_STREAM_MESSAGE, KIND_TEXT_NOTE,
    KIND_WORKFLOW_DEF, RELAY_ADMIN_ADD_MEMBER, RELAY_ADMIN_CHANGE_ROLE, RELAY_ADMIN_REMOVE_MEMBER,
};
use buzz_core::TenantContext;
use buzz_db::Scope;
use nostr::Keys;
use uuid::Uuid;

use super::community_grants_postgres_tests::{seed, sign, strs};
use super::group_state_postgres_tests::{
    community, create_channel, edit_channel, http_auth, state,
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

    async fn starter_channel(&self) -> Uuid {
        let channel = self.channel(&[]).await;
        let starter: &[&[&str]] = &[&["auto_join", "true"]];
        edit_channel(&self.state, &self.tenant, &self.owner, channel, starter)
            .await
            .expect("a starter channel");
        channel
    }

    /// One between the community's owner and `who`.
    async fn direct_message(&self, who: &Keys) -> Uuid {
        let p = vec![strs(&["p", &who.public_key().to_hex()])];
        let opened = ingest_event(
            &self.state,
            &self.tenant,
            sign(&self.owner, KIND_DM_OPEN, p),
            http_auth(&self.owner),
        )
        .await
        .expect("open a direct message");
        let answer = opened.message.trim_start_matches("response:");
        let answer: serde_json::Value = serde_json::from_str(answer).expect("an answer");
        answer["channel_id"]
            .as_str()
            .and_then(|id| id.parse().ok())
            .expect("its channel")
    }

    async fn join(&self, channel: Uuid, who: &Keys) -> Result<(), IngestError> {
        let h = vec![strs(&["h", &channel.to_string()])];
        self.send(who, KIND_NIP29_JOIN_REQUEST, h).await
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
        self.put_as(&self.owner, channel, who, role).await
    }

    async fn put_as(
        &self,
        actor: &Keys,
        channel: Uuid,
        who: &Keys,
        role: Option<&str>,
    ) -> Result<(), String> {
        let mut tags = vec![
            strs(&["h", &channel.to_string()]),
            strs(&["p", &who.public_key().to_hex()]),
        ];
        tags.extend(role.map(|role| strs(&["role", role])));
        self.send(actor, KIND_NIP29_PUT_USER, tags)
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
async fn a_guest_starts_in_the_starter_channels_and_joins_and_leaves_others() {
    let f = Fixture::new("guest-channels").await;
    let starter = f.starter_channel().await;
    let public = f.channel(&[]).await;
    let private = f.channel(&[&["visibility", "private"]]).await;
    let group = f.channel(&[&["channel_type", "group"]]).await;
    let guest = f.guest().await;

    assert_eq!(f.role(starter, &guest).await.as_deref(), Some("guest"));
    for channel in [public, private, group] {
        assert_eq!(f.role(channel, &guest).await, None);
    }

    f.join(public, &guest).await.expect("join a public channel");
    assert_eq!(f.role(public, &guest).await.as_deref(), Some("guest"));
    for closed in [private, group] {
        f.join(closed, &guest).await.expect_err("not for guests");
        assert_eq!(f.role(closed, &guest).await, None);
    }

    f.put(private, &guest, None).await.expect("add to private");
    for channel in [starter, public, private] {
        let h = vec![strs(&["h", &channel.to_string()])];
        f.send(&guest, KIND_NIP29_LEAVE_REQUEST, h)
            .await
            .expect("leave");
        assert_eq!(f.role(channel, &guest).await, None);
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_guest_starts_as_one_and_is_raised_by_the_channels_owner() {
    let f = Fixture::new("guest-roles").await;
    let public = f.channel(&[]).await;
    let private = f.channel(&[&["visibility", "private"]]).await;
    let guest = f.guest().await;
    let member = Keys::generate();
    seed(&f.state, &f.tenant, &member, "member").await;
    f.put(public, &member, Some("member")).await.expect("add");
    f.join(public, &guest).await.expect("join");

    f.put(private, &guest, None)
        .await
        .expect("an owner adds a guest to a private channel");
    assert_eq!(f.role(private, &guest).await.as_deref(), Some("guest"));

    f.put_as(&member, public, &guest, Some("member"))
        .await
        .expect_err("only owners and admins raise a guest of the community");
    assert_eq!(f.role(public, &guest).await.as_deref(), Some("guest"));
    for role in ["member", "admin", "guest"] {
        f.put(public, &guest, Some(role)).await.expect("raise");
        assert_eq!(f.role(public, &guest).await.as_deref(), Some(role));
    }
    assert_eq!(f.role(private, &guest).await.as_deref(), Some("guest"));
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn owners_and_admins_add_people_who_start_by_the_channels_access() {
    let f = Fixture::new("channel-adds").await;
    let public = f.channel(&[]).await;
    let view_only = f.channel(&[]).await;
    let join_as_guest: &[&[&str]] = &[&["join_role", "guest"]];
    edit_channel(&f.state, &f.tenant, &f.owner, view_only, join_as_guest)
        .await
        .expect("view only");
    let private = f.channel(&[&["visibility", "private"]]).await;
    let (member, admin) = (Keys::generate(), Keys::generate());
    for person in [&member, &admin] {
        seed(&f.state, &f.tenant, person, "member").await;
    }
    let agent_of = |owner: &Keys| {
        let (agent, owner) = (Keys::generate(), owner.public_key());
        let home = Scope::Home(f.tenant.community());
        let db = &f.state.db;
        async move {
            let key = agent.public_key().to_bytes();
            db.ensure_user(home.clone(), &key).await.expect("user");
            db.set_agent_owner(home, &key, owner.as_bytes())
                .await
                .expect("owner of the agent");
            agent
        }
    };
    let (own, others) = (agent_of(&member).await, agent_of(&f.owner).await);

    for (channel, starts_as) in [(public, "member"), (view_only, "guest"), (private, "guest")] {
        f.put(channel, &member, Some("member")).await.expect("add");
        f.put(channel, &admin, Some("admin")).await.expect("add");
        let (person, guest) = (Keys::generate(), f.guest().await);

        for refused in [&person, &others] {
            for role in [None, Some("member"), Some("bot"), Some("guest")] {
                f.put_as(&member, channel, refused, role)
                    .await
                    .expect_err("a member adds only their own agents");
            }
        }
        f.put_as(&member, channel, &own, None).await.expect("own");
        assert_eq!(f.role(channel, &own).await.as_deref(), Some("bot"));

        for (added, role) in [(&person, starts_as), (&guest, "guest"), (&others, "bot")] {
            f.put_as(&admin, channel, added, None).await.expect("add");
            assert_eq!(f.role(channel, added).await.as_deref(), Some(role));
        }
        let chosen = f.guest().await;
        f.put_as(&admin, channel, &chosen, Some("member"))
            .await
            .expect("an admin picks another role");
        assert_eq!(f.role(channel, &chosen).await.as_deref(), Some("member"));
        f.put_as(&member, channel, &person, Some("admin"))
            .await
            .expect_err("a member changes no role");
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn solo_chats_and_huddle_rooms_keep_their_own_rules() {
    let f = Fixture::new("special-adds").await;
    let (member, person) = (Keys::generate(), Keys::generate());
    seed(&f.state, &f.tenant, &member, "member").await;
    let room = format!("Buzz Huddle (buzz.huddles/v1)\nparent:{}", Uuid::new_v4());
    for special in [["t", "buzz.solo"], ["about", room.as_str()]] {
        let channel = f.channel(&[&["visibility", "private"], &special]).await;
        f.put(channel, &member, None).await.expect("the owner adds");
        f.put_as(&member, channel, &person, None)
            .await
            .expect("someone in it adds");
        for who in [&member, &person] {
            assert_eq!(f.role(channel, who).await.as_deref(), Some("member"));
        }
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_raised_guest_sends_in_that_channel_only() {
    let f = Fixture::new("guest-raised").await;
    let raised = f.channel(&[]).await;
    let other = f.channel(&[]).await;
    let guest = f.guest().await;
    f.join(raised, &guest).await.expect("join");
    f.put(raised, &guest, Some("member")).await.expect("raise");

    let message = |channel: Uuid| {
        sign(
            &guest,
            KIND_STREAM_MESSAGE,
            vec![strs(&["h", &channel.to_string()])],
        )
    };
    let first = message(raised);
    let ingest = |event| ingest_event(&f.state, &f.tenant, event, http_auth(&guest));
    assert!(ingest(first.clone()).await.expect("posts").accepted);
    for kind in [KIND_REACTION, KIND_DELETION] {
        let about = vec![strs(&["e", &first.id.to_hex()])];
        f.send(&guest, kind, about)
            .await
            .unwrap_or_else(|error| panic!("kind {kind}: {error:?}"));
    }

    let h = |channel: Uuid| strs(&["h", &channel.to_string()]);
    let elsewhere = f
        .state
        .db
        .insert_event(
            Scope::Channel(f.tenant.community(), other),
            &sign(&f.owner, KIND_STREAM_MESSAGE, vec![h(other)]),
        )
        .await
        .expect("a message elsewhere")
        .0;
    for (kind, tags) in [
        (KIND_STREAM_MESSAGE, vec![h(other)]),
        (
            KIND_REACTION,
            vec![h(raised), strs(&["e", &elsewhere.event.id.to_hex()])],
        ),
        (KIND_WORKFLOW_DEF, vec![h(raised), strs(&["d", "flow"])]),
    ] {
        match f.send(&guest, kind, tags).await {
            Err(IngestError::AuthFailed(message)) => {
                assert_eq!(message, super::guests::READ_ONLY, "kind {kind}")
            }
            other => panic!("kind {kind}: {other:?}"),
        }
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn reviews_follow_the_role_in_the_repositorys_channel() {
    let f = Fixture::new("guest-reviews").await;
    let channel = f.channel(&[]).await;
    let guest = f.guest().await;
    let member = Keys::generate();
    seed(&f.state, &f.tenant, &member, "member").await;
    f.put(channel, &member, Some("guest")).await.expect("add");
    let owner = f.owner.public_key().to_hex();
    sqlx::query(
        "INSERT INTO git_repo_names (community_id, repo_id, owner_pubkey, channel_id) \
         VALUES ($1, 'site', $2, $3)",
    )
    .bind(f.tenant.community().as_uuid())
    .bind(&owner)
    .bind(channel)
    .execute(f.state.db.pool())
    .await
    .expect("a repository of the channel");
    let repo = strs(&["a", &format!("30617:{owner}:site")]);
    let review = |who: &Keys| sign(who, KIND_GIT_PULL_REQUEST, vec![repo.clone()]);
    for (who, role, may) in [
        (&guest, "guest", false),
        (&guest, "member", true),
        (&member, "guest", false),
        (&member, "member", true),
    ] {
        f.put(channel, who, Some(role)).await.expect("set the role");
        let verdict = super::guests::enforce_guest_writes(
            &f.state,
            &f.tenant,
            &review(who),
            &who.public_key(),
        )
        .await;
        assert_eq!(verdict.is_ok(), may, "{role}: {verdict:?}");
    }

    let filed = review(&member);
    f.state
        .db
        .insert_event(Scope::Home(f.tenant.community()), &filed)
        .await
        .expect("a review to answer");
    let outsider = Keys::generate();
    seed(&f.state, &f.tenant, &outsider, "member").await;
    let theirs = strs(&["a", &format!("30617:{}:mine", outsider.public_key())]);
    let answer = strs(&["e", &filed.id.to_hex(), "", "root"]);
    for (kind, tags) in [
        (KIND_GIT_PULL_REQUEST, vec![repo.clone()]),
        (KIND_GIT_STATUS_CLOSED, vec![answer.clone()]),
        (KIND_TEXT_NOTE, vec![theirs, answer]),
    ] {
        for (who, may) in [(&outsider, false), (&member, true)] {
            let verdict = super::guests::enforce_guest_writes(
                &f.state,
                &f.tenant,
                &sign(who, kind, tags.clone()),
                &who.public_key(),
            )
            .await;
            assert_eq!(verdict.is_ok(), may, "{kind}: {verdict:?}");
        }
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn who_sees_the_people_of_a_channel() {
    let f = Fixture::new("guest-people").await;
    let channel = f.channel(&[]).await;
    let guest = f.guest().await;
    let (inside, outside) = (Keys::generate(), Keys::generate());
    for person in [&inside, &outside] {
        seed(&f.state, &f.tenant, person, "member").await;
    }
    let community = f.tenant.community();
    let sees = |who: &Keys| {
        let key = who.public_key().to_bytes().to_vec();
        let db = &f.state.db;
        async move {
            let scope = Scope::Channels(community, vec![channel]);
            let seen = db.readers_seeing_people(scope, std::slice::from_ref(&key));
            !seen.await.expect("roles").is_empty()
        }
    };
    assert!(sees(&f.owner).await);
    assert!(!sees(&outside).await);
    for person in [&guest, &inside] {
        for (role, shown) in [("guest", false), ("member", true)] {
            f.put(channel, person, Some(role)).await.expect("role");
            assert_eq!(sees(person).await, shown, "{role}");
        }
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
        super::guests::enforce_guest_writes(
            &f.state,
            &f.tenant,
            &sign(&guest, kind, vec![]),
            &guest.public_key(),
        )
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
    for channel in [public, announce] {
        f.join(channel, &person).await.expect("join");
    }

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
        &sign(&person, KIND_STREAM_MESSAGE, h.clone()),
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
async fn whoever_is_in_a_direct_message_writes_there() {
    let f = Fixture::new("guest-dm").await;
    let person = f.guest().await;
    let dm = f.direct_message(&person).await;
    let h = || vec![strs(&["h", &dm.to_string()])];
    for role in [None, Some("member"), Some("guest")] {
        if role.is_some() {
            f.command(RELAY_ADMIN_CHANGE_ROLE, &person, role)
                .await
                .expect("change the community role");
        }
        assert_eq!(f.role(dm, &person).await.as_deref(), Some("member"));
        f.send(&person, KIND_STREAM_MESSAGE, h())
            .await
            .unwrap_or_else(|error| panic!("as {role:?}: {error:?}"));
    }
    let another = Keys::generate();
    seed(&f.state, &f.tenant, &another, "member").await;
    let add = vec![
        strs(&["h", &dm.to_string()]),
        strs(&["p", &another.public_key().to_hex()]),
    ];
    assert!(f.send(&person, KIND_DM_ADD_MEMBER, add).await.is_err());
    f.send(&person, KIND_DM_HIDE, h())
        .await
        .expect("out of their list");
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_new_guest_leaves_no_channel_without_an_owner() {
    let f = Fixture::new("guest-owner").await;
    let person = Keys::generate();
    f.command(RELAY_ADMIN_ADD_MEMBER, &person, None)
        .await
        .expect("add a member");
    let private: &[&[&str]] = &[&["visibility", "private"]];
    let solo: &[&[&str]] = &[&["visibility", "private"], &["t", "buzz.solo"]];
    let alone = create_channel(&f.state, &f.tenant, &person, private).await;
    let own_solo = create_channel(&f.state, &f.tenant, &person, solo).await;
    let shared = f.channel(private).await;
    f.put(shared, &person, None).await.expect("add");
    f.put(shared, &person, Some("owner"))
        .await
        .expect("a second owner");

    f.command(RELAY_ADMIN_CHANGE_ROLE, &person, Some("guest"))
        .await
        .expect("make a guest");
    assert_eq!(f.role(alone, &person).await.as_deref(), Some("owner"));
    assert_eq!(f.role(shared, &person).await.as_deref(), Some("guest"));
    assert_eq!(f.role(own_solo, &person).await.as_deref(), Some("guest"));

    f.command(RELAY_ADMIN_CHANGE_ROLE, &person, Some("member"))
        .await
        .expect("make a member");
    assert_eq!(f.role(own_solo, &person).await.as_deref(), Some("owner"));
    assert_eq!(f.role(shared, &person).await.as_deref(), Some("guest"));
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
    let starter = f.starter_channel().await;
    for role in ["guest", "member"] {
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
        assert_eq!(f.role(starter, &person).await.as_deref(), Some(role));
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
async fn a_guest_outside_a_public_channel_only_reads() {
    let f = Fixture::new("guest-outside").await;
    let public = f.channel(&[]).await;
    let guest = f.guest().await;
    let member = Keys::generate();
    seed(&f.state, &f.tenant, &member, "member").await;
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
