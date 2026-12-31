//! LOCAL DIVERGENCE (sumit-m/buzz): guests of a community.
//!
//! `relay_members.role = 'guest'` is the lowest community role. A guest joins
//! channels with the channel role `guest`. From there the two roles are apart:
//! a channel's owners and admins may give a guest any role
//! ([`super::channel_admission`]), who then does there what it allows.

use std::collections::HashSet;

use buzz_core::{governance::RepoCoordinate, CommunityId};
use buzz_datastore_tracing::datastore_span;
use uuid::Uuid;

use crate::{observability, Db, ReadAt, Result, Scope};

/// The community role of a guest.
pub const GUEST: &str = "guest";

/// SQL for the role of a person in a direct message: `guest` for a guest of
/// the community. `$1` is the community, `$key` the person's bytes.
macro_rules! channel_role_sql {
    ($key:literal) => {
        concat!(
            "(CASE WHEN EXISTS (SELECT 1 FROM relay_members g \
             WHERE g.community_id = $1 AND g.pubkey = encode(",
            $key,
            ", 'hex') AND g.role = 'guest') THEN 'guest' ELSE 'member' END)::member_role"
        )
    };
}
pub(crate) use channel_role_sql;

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

/// Bring the channel roles of `pubkey` in line with a community role just
/// written on `conn`. A new guest keeps their channels at `guest`; a guest
/// made a member gets, in public channels, the role that joining gives. This
/// happens once, at the change; later the channel roles go their own way.
pub(crate) async fn align_channel_roles(
    conn: &mut sqlx::PgConnection,
    community: CommunityId,
    pubkey: &str,
    role: &str,
) -> Result<()> {
    // scope-lint: roster: a community role change reaches every channel the person is in
    let sql = if role == GUEST {
        "UPDATE channel_members SET role = 'guest', sync_modified_at = clock_timestamp() \
         WHERE community_id = $1 AND pubkey = decode($2, 'hex') AND role <> 'guest'"
    } else {
        "UPDATE channel_members m SET role = 'member' FROM channels c \
         WHERE m.community_id = $1 AND m.pubkey = decode($2, 'hex') AND m.role = 'guest' \
           AND c.community_id = m.community_id AND c.id = m.channel_id \
           AND c.visibility = 'open' AND c.join_role = 'member' AND NOT c.admin_adds"
    };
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

    /// Whether the scope's user may post in any channel.
    ///
    /// Scope: [`Scope::User`].
    #[datastore_span(name = "posts_in_some_channel", system = "postgresql")]
    pub async fn posts_in_some_channel(&self, scope: Scope) -> Result<bool> {
        let (community, pubkey) = scope.user_key()?;
        let mut conn = observability::acquire_writer(
            &self.pool,
            observability::WriterOperation::Authorization,
        )
        .await?;
        // scope-lint: roster: a file is uploaded before its channel is known
        Ok(sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM channel_members m JOIN channels c \
               ON c.community_id = m.community_id AND c.id = m.channel_id \
             WHERE m.community_id = $1 AND m.pubkey = $2 AND m.removed_at IS NULL \
               AND m.role <> 'guest' AND c.channel_type <> 'group' AND c.deleted_at IS NULL)",
        )
        .bind(community.as_uuid())
        .bind(pubkey.to_bytes().as_slice())
        .fetch_one(&mut *conn)
        .await?)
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
