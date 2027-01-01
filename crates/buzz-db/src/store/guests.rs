//! LOCAL DIVERGENCE (sumit-m/buzz): guests of a community.
//!
//! `relay_members.role = 'guest'` is the lowest community role. It matters to
//! channels in one case only, on arriving in one: its guests start with the
//! channel role `guest` ([`super::channel_admission`]), also where they already
//! are when they become guests ([`align_channel_roles`]). From there the
//! channel's role counts alone, and its guests are one class of people. Direct
//! messages have no guests: whoever is in one writes there.

use std::collections::HashSet;

use buzz_core::{governance::RepoCoordinate, CommunityId};
use buzz_datastore_tracing::datastore_span;
use uuid::Uuid;

use crate::{observability, Db, ReadAt, Result, Scope};

/// The community role of a guest.
pub const GUEST: &str = "guest";

/// Those of `keys` who are guests of the community, their rows held
/// `FOR SHARE` so that no role change commits under the caller's write.
pub(crate) async fn guests_among(
    conn: &mut sqlx::PgConnection,
    community: CommunityId,
    keys: &[Vec<u8>],
) -> Result<HashSet<Vec<u8>>> {
    let hex_keys: Vec<String> = keys.iter().map(hex::encode).collect();
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT pubkey, role FROM relay_members \
         WHERE community_id = $1 AND pubkey = ANY($2) ORDER BY pubkey FOR SHARE",
    )
    .bind(community.as_uuid())
    .bind(&hex_keys)
    .fetch_all(conn)
    .await?;
    Ok(rows
        .into_iter()
        .filter(|(_, role)| role == GUEST)
        .filter_map(|(key, _)| hex::decode(key).ok())
        .collect())
}

/// SQL for whether channel `c` has no owner besides its member `m`.
macro_rules! no_other_owner_sql {
    () => {
        "NOT EXISTS (SELECT 1 FROM channel_members o \
         WHERE o.community_id = m.community_id AND o.channel_id = m.channel_id \
           AND o.role = 'owner' AND o.removed_at IS NULL AND o.pubkey <> m.pubkey)"
    };
}

/// Has `pubkey` arrive again in the channels they are in, after a community
/// role just written on `conn`. A new guest views their channels, but for those
/// that would be left without an owner; their own Solo chats aren't spared, as
/// nobody else needs one. A guest made a member gets those back, and has in
/// public channels the role that joining gives. This happens once, at the
/// change; later the channel roles go their own way.
pub(crate) async fn align_channel_roles(
    conn: &mut sqlx::PgConnection,
    community: CommunityId,
    pubkey: &str,
    role: &str,
) -> Result<()> {
    let sql = if role == GUEST {
        // scope-lint: manual: m on community_id = $1, c and o join on it; any role, as it changes them
        concat!(
            "UPDATE channel_members m SET role = 'guest', sync_modified_at = clock_timestamp() \
             FROM channels c \
             WHERE m.community_id = $1 AND m.pubkey = decode($2, 'hex') AND m.role <> 'guest' \
               AND c.community_id = m.community_id AND c.id = m.channel_id \
               AND c.channel_type <> 'dm' \
               AND NOT (m.role = 'owner' AND m.removed_at IS NULL AND c.deleted_at IS NULL \
                        AND 'buzz.solo' <> ALL(c.labels) AND ",
            no_other_owner_sql!(),
            ")"
        )
    } else {
        // scope-lint: manual: as above
        concat!(
            "UPDATE channel_members m SET role = \
               (CASE WHEN 'buzz.solo' = ANY(c.labels) THEN 'owner' ELSE 'member' END)::member_role \
             FROM channels c \
             WHERE m.community_id = $1 AND m.pubkey = decode($2, 'hex') AND m.role = 'guest' \
               AND c.community_id = m.community_id AND c.id = m.channel_id \
               AND (('buzz.solo' = ANY(c.labels) AND c.created_by = m.pubkey AND ",
            no_other_owner_sql!(),
            ") \
                 OR ('buzz.solo' <> ALL(c.labels) AND c.visibility = 'open' \
                     AND c.join_role = 'member' AND NOT c.admin_adds))"
        )
    };
    // scope-lint: manual: one of the two above
    sqlx::query(sql)
        .bind(community.as_uuid())
        .bind(pubkey)
        .execute(conn)
        .await?;
    Ok(())
}

impl Db {
    /// Whether `pubkey` is a guest of the community, with when the read's
    /// connection was checked out, for caches that bound staleness from it.
    ///
    /// Scope: [`Scope::Home`].
    #[datastore_span(name = "is_community_guest", system = "postgresql")]
    pub async fn is_community_guest_read_at(
        &self,
        scope: Scope,
        pubkey: &[u8],
    ) -> Result<ReadAt<bool>> {
        let community = scope.home_key()?;
        let mut conn = observability::acquire_writer(
            &self.pool,
            observability::WriterOperation::Authorization,
        )
        .await?;
        let read_at = std::time::Instant::now();
        let value = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM relay_members \
             WHERE community_id = $1 AND pubkey = $2 AND role = 'guest')",
        )
        .bind(community.as_uuid())
        .bind(hex::encode(pubkey))
        .fetch_one(&mut *conn)
        .await?;
        Ok(ReadAt { value, read_at })
    }

    /// Which of `readers` see who else is in which of the scope's channels:
    /// those who are in the channel as more than a guest.
    ///
    /// Scope: [`Scope::Channels`].
    #[datastore_span(name = "readers_seeing_people", system = "postgresql")]
    pub async fn readers_seeing_people(
        &self,
        scope: Scope,
        readers: &[Vec<u8>],
    ) -> Result<HashSet<(Uuid, Vec<u8>)>> {
        let (community, channels) = scope.channels_key()?;
        if channels.is_empty() || readers.is_empty() {
            return Ok(HashSet::new());
        }
        let mut conn = observability::acquire_writer(
            &self.pool,
            observability::WriterOperation::Authorization,
        )
        .await?;
        let rows: Vec<(Uuid, Vec<u8>)> = sqlx::query_as(
            "SELECT channel_id, pubkey FROM channel_members \
             WHERE community_id = $1 AND channel_id = ANY($2) AND pubkey = ANY($3) \
               AND removed_at IS NULL AND role::text NOT IN ('guest', 'writer')",
        )
        .bind(community.as_uuid())
        .bind(channels)
        .bind(readers)
        .fetch_all(&mut *conn)
        .await?;
        Ok(rows.into_iter().collect())
    }

    /// The scope's user's role in the channel `repo` belongs to; `None` when
    /// they are not in it, or the repository has no channel.
    ///
    /// Scope: [`Scope::User`].
    #[datastore_span(name = "role_at_repo", system = "postgresql")]
    pub async fn role_at_repo(
        &self,
        scope: Scope,
        repo: &RepoCoordinate,
    ) -> Result<Option<String>> {
        let (community, pubkey) = scope.user_key()?;
        let mut conn = observability::acquire_writer(
            &self.pool,
            observability::WriterOperation::Authorization,
        )
        .await?;
        // scope-lint: roster: the caller goes by the role, a writer's included
        Ok(sqlx::query_scalar(
            "SELECT m.role::text FROM git_repo_names r JOIN channel_members m \
               ON m.community_id = r.community_id AND m.channel_id = r.channel_id \
             WHERE r.community_id = $1 AND r.repo_id = $2 AND r.owner_pubkey = $3 \
               AND m.pubkey = $4 AND m.removed_at IS NULL",
        )
        .bind(community.as_uuid())
        .bind(&repo.name)
        .bind(&repo.owner)
        .bind(pubkey.to_bytes().as_slice())
        .fetch_optional(&mut *conn)
        .await?)
    }

    /// The channels, of every type, that the scope's user is in.
    ///
    /// Scope: [`Scope::User`].
    #[datastore_span(name = "list_channels_of", system = "postgresql")]
    pub async fn list_channels_of(&self, scope: Scope) -> Result<Vec<Uuid>> {
        let (community, pubkey) = scope.user_key()?;
        let mut conn = observability::acquire_writer(
            &self.pool,
            observability::WriterOperation::Authorization,
        )
        .await?;
        // scope-lint: roster: a role change republishes every channel the person is in
        Ok(sqlx::query_scalar(
            "SELECT channel_id FROM channel_members \
             WHERE community_id = $1 AND pubkey = $2 AND removed_at IS NULL",
        )
        .bind(community.as_uuid())
        .bind(pubkey.to_bytes().as_slice())
        .fetch_all(&mut *conn)
        .await?)
    }
}
