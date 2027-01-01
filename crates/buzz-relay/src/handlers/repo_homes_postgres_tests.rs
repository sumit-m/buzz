//! LOCAL DIVERGENCE (sumit-m/buzz): Postgres-backed tests for who moves and
//! deletes repositories ([`buzz_db::repo_homes`]).

use buzz_core::governance::{command_builder, DocumentId, ExpectedHead};
use buzz_core::kind::{KIND_DELETION, KIND_GIT_REPO_ANNOUNCEMENT, KIND_NIP29_DELETE_GROUP};
use buzz_db::repo_homes::Rehomed;
use buzz_db::{EventQuery, Scope};
use nostr::Keys;
use uuid::Uuid;

use super::community_grants_postgres_tests::strs;
use super::creation_postgres_tests::{is_refused, Fixture};
use super::ingest::IngestError;

const SITE: &str = "site";

impl Fixture {
    async fn private_channel(&self) -> Uuid {
        self.create(&self.owner, &[&["visibility", "private"]])
            .await
            .expect("a channel")
    }

    /// Moves the repository `SITE` that `creator` made, after the move `head`.
    async fn move_site(
        &self,
        who: &Keys,
        creator: &Keys,
        channel: Uuid,
        head: Option<&str>,
    ) -> Result<(), IngestError> {
        let document: DocumentId = format!("bind:30617:{}:{SITE}", creator.public_key())
            .parse()
            .expect("a document");
        let before = head.map_or(ExpectedHead::Absent, |id| ExpectedHead::Event(id.into()));
        let body = serde_json::json!({
            "version": 1,
            "body": {"type": "bind", "channel": channel},
        });
        let command = command_builder(
            *self.tenant.community().as_uuid(),
            &document,
            &before,
            &body.to_string(),
        )
        .expect("a command")
        .sign_with_keys(who)
        .expect("signed");
        self.send_signed(who, command).await
    }

    async fn delete_site(&self, who: &Keys, creator: &Keys) -> Result<(), IngestError> {
        let coordinate = format!("30617:{}:{SITE}", creator.public_key());
        let tags = vec![strs(&["a", &coordinate]), strs(&["k", "30617"])];
        self.send(who, KIND_DELETION, tags).await
    }

    async fn delete_channel(&self, channel: Uuid) {
        let h = vec![strs(&["h", &channel.to_string()])];
        self.send(&self.owner, KIND_NIP29_DELETE_GROUP, h)
            .await
            .expect("delete the channel");
    }

    async fn rehomed(&self, who: &Keys) -> Vec<Rehomed> {
        self.state
            .db
            .repos_rehomed(Scope::User(self.tenant.community(), who.public_key()))
            .await
            .expect("read")
    }

    /// How many repositories a search by `channel` finds.
    async fn found_in(&self, channel: Uuid) -> usize {
        let community = self.tenant.community();
        let mut query = EventQuery::for_community(community);
        query.kinds = Some(vec![KIND_GIT_REPO_ANNOUNCEMENT as i32]);
        query.custom_tag = Some(("buzz-channel".into(), channel.to_string()));
        self.state
            .db
            .query_events(Scope::Community(community), &query)
            .await
            .expect("search")
            .len()
    }

    async fn is_there(&self, name: &str) -> bool {
        self.state
            .db
            .repo_name_owner(Scope::Home(self.tenant.community()), name)
            .await
            .expect("read")
            .is_some()
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn its_creator_and_the_communitys_people_in_charge_take_a_repository_away() {
    let f = Fixture::new("take-away").await;
    f.set("members", &f.owner).await.expect("members create");
    let (from, to) = (f.private_channel().await, f.private_channel().await);
    let creator = &f.member;
    f.put(from, creator, Some("member")).await;
    f.announce_in(creator, SITE, from)
        .await
        .expect("a repository");
    let bystander = &Keys::generate();
    super::community_grants_postgres_tests::seed(&f.state, &f.tenant, bystander, "member").await;

    for (who, here, there, deletes) in [
        (creator, Some("guest"), Some("member"), false),
        (creator, None, Some("admin"), false),
        (creator, Some("admin"), Some("guest"), true),
        (bystander, Some("admin"), Some("admin"), false),
        (&f.maintainer, Some("guest"), Some("member"), false),
        (&f.maintainer, None, Some("member"), false),
        (&f.maintainer, Some("member"), None, true),
    ] {
        let roles = format!("{here:?} here, {there:?} there");
        for (channel, role) in [(from, here), (to, there)] {
            f.put(channel, who, Some("member")).await;
            if role != Some("member") {
                f.put(channel, who, role).await;
            }
        }
        let moved = f.move_site(who, creator, to, None).await;
        assert!(is_refused(moved), "{roles}");
        if !deletes {
            f.delete_site(who, creator).await.expect_err(&roles);
        }
    }

    for who in [creator, &f.maintainer] {
        f.put(from, who, Some("member")).await;
        f.put(to, who, Some("member")).await;
    }
    f.move_site(creator, creator, to, None)
        .await
        .expect("its creator moves it");
    let [moved] = &f.rehomed(creator).await[..] else {
        panic!("its announcement still names the old channel");
    };
    assert_eq!((moved.channel, moved.name.as_str()), (Some(to), SITE));
    assert!(f.rehomed(&f.agent).await.is_empty(), "not in the channel");
    assert_eq!((f.found_in(from).await, f.found_in(to).await), (0, 1));
    f.move_site(&f.maintainer, creator, from, moved.head.as_deref())
        .await
        .expect("a maintainer moves it back");
    assert!(f.rehomed(creator).await.is_empty());
    f.delete_site(&f.maintainer, creator)
        .await
        .expect("a maintainer deletes it");
    assert!(!f.is_there(SITE).await);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_repository_outlives_its_channel() {
    let f = Fixture::new("outlives").await;
    let (from, to) = (f.private_channel().await, f.private_channel().await);
    f.announce_in(&f.owner, SITE, from)
        .await
        .expect("a repository");
    f.put(to, &f.member, Some("admin")).await;
    f.delete_channel(from).await;

    assert!(f.rehomed(&f.member).await.is_empty());
    for who in [&f.owner, &f.maintainer] {
        let [left] = &f.rehomed(who).await[..] else {
            panic!("the repository is listed");
        };
        assert_eq!(left.channel, None);
    }
    for who in [&f.member, &f.maintainer] {
        let moved = f.move_site(who, &f.owner, to, None).await;
        assert!(
            is_refused(moved),
            "not in charge, or not in the new channel"
        );
    }
    f.put(to, &f.maintainer, Some("member")).await;
    f.move_site(&f.maintainer, &f.owner, to, None)
        .await
        .expect("a maintainer moves it");
    assert_eq!(f.rehomed(&f.member).await[0].channel, Some(to));

    f.delete_channel(to).await;
    f.delete_site(&f.member, &f.owner)
        .await
        .expect_err("not theirs to delete");
    f.delete_site(&f.maintainer, &f.owner)
        .await
        .expect("a maintainer deletes it");
    assert!(!f.is_there(SITE).await);
}
