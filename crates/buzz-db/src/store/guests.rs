//! LOCAL DIVERGENCE (sumit-m/buzz): guests of a community.
//!
//! `relay_members.role = 'guest'` is the lowest community role. A guest is in
//! every public channel and only reads: the channel role of a guest is
//! `guest` in every channel, whatever was asked for. Someone who needs more
//! becomes a member of the community first.

use std::collections::HashSet;

use buzz_core::CommunityId;
use buzz_datastore_tracing::datastore_span;
use uuid::Uuid;

use crate::{observability, Db, ReadAt, Result, Scope};

/// The community role of a guest.
pub const GUEST: &str = "guest";

/// Why a guest's role in a channel can't be raised.
pub(crate) const PROMOTION_REFUSAL: &str =
    "guests can only read; make them a member of the community first";

/// SQL for the channel role of a person who would be a member: `guest` for a
/// guest of the community. `$1` is the community, `$key` the person's bytes.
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
/// made a member gets, in public channels, the role that joining gives.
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

    /// The channels every guest is in: public, listed, not archived.
    ///
    /// Scope: [`Scope::Home`].
    #[datastore_span(name = "list_guest_channels", system = "postgresql")]
    pub async fn list_guest_channels(&self, scope: Scope) -> Result<Vec<Uuid>> {
        let community = scope.home_key()?;
        let mut conn = observability::acquire_writer(
            &self.pool,
            observability::WriterOperation::Authorization,
        )
        .await?;
        Ok(sqlx::query_scalar(
            "SELECT id FROM channels \
             WHERE community_id = $1 AND visibility = 'open' AND NOT unlisted \
               AND channel_type IN ('stream', 'forum') \
               AND archived_at IS NULL AND deleted_at IS NULL \
             ORDER BY created_at",
        )
        .bind(community.as_uuid())
        .fetch_all(&mut *conn)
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

    /// Put the community's guests, or only `pubkey`, into a public channel,
    /// and return those who were not in it. Does nothing in a channel that
    /// [`Db::list_guest_channels`] leaves out.
    ///
    /// Scope: [`Scope::Channel`].
    #[datastore_span(name = "add_guests_to_channel", system = "postgresql")]
    pub async fn add_guests_to_channel(
        &self,
        scope: Scope,
        pubkey: Option<&[u8]>,
    ) -> Result<Vec<Vec<u8>>> {
        let (community, channel) = scope.channel_key()?;
        let mut tx = crate::begin_community_write_transaction(
            &self.pool,
            community,
            observability::WriterOperation::EventWrite,
        )
        .await?;
        crate::channel_members::lock_channel_for_member_put(&mut tx, channel).await?;
        // scope-lint: roster: guests are in every public channel
        let added = sqlx::query_scalar(
            "INSERT INTO channel_members (community_id, channel_id, pubkey, role) \
             SELECT c.community_id, c.id, decode(g.pubkey, 'hex'), 'guest' \
             FROM channels c JOIN relay_members g ON g.community_id = c.community_id \
             WHERE c.community_id = $1 AND c.id = $2 AND g.role = 'guest' \
               AND ($3::text IS NULL OR g.pubkey = $3) \
               AND c.visibility = 'open' AND NOT c.unlisted \
               AND c.channel_type IN ('stream', 'forum') \
               AND c.archived_at IS NULL AND c.deleted_at IS NULL \
             ON CONFLICT (community_id, channel_id, pubkey) DO UPDATE SET \
               role = 'guest', removed_at = NULL, removed_by = NULL, \
               sync_modified_at = clock_timestamp(), member_since = clock_timestamp() \
             WHERE channel_members.removed_at IS NOT NULL \
             RETURNING pubkey",
        )
        .bind(community.as_uuid())
        .bind(channel)
        .bind(pubkey.map(hex::encode))
        .fetch_all(tx.conn())
        .await?;
        tx.commit().await?;
        Ok(added)
    }
}
