//! LOCAL DIVERGENCE: finding uploads nothing uses any more, so the relay can
//! reclaim their storage. Upstream keeps every blob.
//!
//! "Uses" is deliberately broader than the media read gate: any live event in
//! the community whose tags or content mention the hash, a stored profile
//! avatar, or the community icon. A false "still used" only delays reclaiming;
//! a false "unused" destroys a file someone still shows.

use sqlx::PgConnection;
use uuid::Uuid;

use crate::{CommunityId, Db, Result};

/// Media hashes named by `imeta` tags of `ids`, read before those rows go,
/// each with the newest of those events' times (Unix s).
pub(crate) async fn media_hashes_of_events(
    conn: &mut PgConnection,
    community_id: CommunityId,
    ids: &[Vec<u8>],
) -> Result<Vec<(String, i64)>> {
    Ok(sqlx::query_as(
        "SELECT lower(m[1]), max(extract(epoch FROM e.created_at))::bigint FROM events e \
           CROSS JOIN LATERAL jsonb_array_elements(e.tags) AS t(tag) \
           CROSS JOIN LATERAL regexp_matches(t.tag::text, '([0-9A-Fa-f]{64})', 'g') AS m \
          WHERE e.community_id = $1 AND e.id = ANY($2) AND t.tag->>0 = 'imeta' \
          GROUP BY 1",
    )
    .bind(community_id.as_uuid())
    .bind(ids)
    .fetch_all(conn)
    .await?)
}

impl Db {
    /// The hashes among `hashes` that nothing in this community uses any more,
    /// in the order given. A hash an `imeta` tag names is found through the
    /// tags index; only the rest need the one pass over the community's text.
    pub async fn unused_media(
        &self,
        community_id: CommunityId,
        hashes: &[String],
    ) -> Result<Vec<String>> {
        let untagged: Vec<String> = sqlx::query_scalar(
            "SELECT h FROM unnest($2::text[]) WITH ORDINALITY AS u(h, n) \
              WHERE NOT EXISTS (SELECT 1 FROM events e \
                                 WHERE e.community_id = $1 AND e.deleted_at IS NULL \
                                   AND e.tags @> jsonb_build_array(jsonb_build_array('imeta', 'x ' || h))) \
              ORDER BY n",
        )
        .bind(community_id.as_uuid())
        .bind(hashes)
        .fetch_all(&self.pool)
        .await?;
        if untagged.is_empty() {
            return Ok(untagged);
        }
        // One scan of the community's events, each lowered once (`OFFSET 0`
        // keeps the subquery from being inlined into the per-hash test).
        Ok(sqlx::query_scalar(
            "WITH mentioned AS ( \
               SELECT DISTINCT h FROM \
                 (SELECT lower(e.tags::text) AS tags, lower(e.content) AS content FROM events e \
                   WHERE e.community_id = $1 AND e.deleted_at IS NULL OFFSET 0) AS e \
                 CROSS JOIN LATERAL unnest($2::text[]) AS h \
                WHERE strpos(e.tags, h) > 0 OR strpos(e.content, h) > 0) \
             SELECT h FROM unnest($2::text[]) WITH ORDINALITY AS u(h, n) \
              WHERE h NOT IN (SELECT h FROM mentioned) \
                AND NOT EXISTS (SELECT 1 FROM users u \
                                 WHERE u.community_id = $1 \
                                   AND strpos(lower(coalesce(u.avatar_url, '')), h) > 0) \
                AND NOT EXISTS (SELECT 1 FROM communities c \
                                 WHERE c.id = $1 \
                                   AND strpos(lower(coalesce(c.icon, '')), h) > 0) \
              ORDER BY n",
        )
        .bind(community_id.as_uuid())
        .bind(&untagged)
        .fetch_all(&self.pool)
        .await?)
    }

    /// Drop this community's upload and publication records for `sha256`,
    /// which exist only when media access checks are on.
    pub async fn forget_media(&self, community_id: CommunityId, sha256: &str) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        for statement in [
            "DELETE FROM media_uploaders WHERE community_id = $1 AND sha256 = $2",
            "DELETE FROM media_publications WHERE community_id = $1 AND sha256 = $2",
        ] {
            // scope-lint: manual: every statement in the list filters community_id = $1
            sqlx::query(statement)
                .bind(community_id.as_uuid())
                .bind(sha256)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Every community, for finding which of them keep a sidecar for a hash.
    pub async fn media_community_ids(&self) -> Result<Vec<CommunityId>> {
        let ids: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM communities")
            .fetch_all(&self.pool)
            .await?;
        Ok(ids.into_iter().map(CommunityId::from_uuid).collect())
    }
}
