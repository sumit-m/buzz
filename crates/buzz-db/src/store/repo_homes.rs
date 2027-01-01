//! LOCAL DIVERGENCE (sumit-m/buzz): the channel a repository belongs to, and
//! who may take the repository elsewhere or delete it.
//!
//! Its creator and the community's owner, admins and maintainers may, when
//! they take part in its channel. A repository outlives its channel: once that
//! is deleted they may without being in any, except that a move needs the
//! channel it goes to. The server of the Folders, which belong to channels the
//! same way, asks for what it needs to do as much ([`Db::folder_standing`]).

use buzz_core::{community::CommunityAuthority, governance::RepoCoordinate, CommunityId};
use buzz_datastore_tracing::datastore_span;
use sqlx::{Postgres, QueryBuilder};
use uuid::Uuid;

use crate::{git_visibility::KINDS, observability, CommunityTx, Db, Result, Scope};

/// What someone is in the channel of a repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AtRepo {
    /// The repository isn't here, or belongs to no channel.
    NoChannel,
    /// They aren't in its channel, or that is deleted.
    Outside,
    /// Their role in its channel.
    In(String),
}

/// A repository whose announcement doesn't say where it is now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rehomed {
    /// Whoever announced it, in hex.
    pub owner: String,
    /// Its `d` tag.
    pub dtag: String,
    /// What it is called.
    pub name: String,
    /// Its channel, or `None` when that is deleted.
    pub channel: Option<Uuid>,
    /// The state its next move has to name as the one before.
    pub head: Option<String>,
}

/// What the server of the Folders goes by besides someone's channels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderStanding {
    /// Whether they are the community's owner, an admin or a maintainer.
    pub maintains: bool,
    /// The community's deleted channels.
    pub gone: Vec<Uuid>,
}

/// How many [`Db::repos_rehomed`] lists.
const LISTED: i64 = 500;

/// Whether a channel role takes part: writes, and doesn't only view or post.
fn takes_part(role: Option<&str>) -> bool {
    matches!(role, Some("owner" | "admin" | "member" | "bot"))
}

/// SQL joining `a`, the live announcement of repository `r`, and `home`, the
/// channel it belongs to: its pin, or what it was announced with until it has
/// one ([`crate::git_land::bind_channel`]).
macro_rules! home_sql {
    () => {
        "LEFT JOIN LATERAL (SELECT e.tags FROM events e \
           WHERE e.community_id = r.community_id AND e.kind = 30617 AND e.d_tag = r.repo_id \
             AND e.pubkey = decode(r.owner_pubkey, 'hex') AND e.deleted_at IS NULL \
           ORDER BY e.created_at DESC LIMIT 1) a ON TRUE \
         LEFT JOIN LATERAL (SELECT tag->>1 AS channel \
           FROM jsonb_array_elements(a.tags) WITH ORDINALITY AS named(tag, at) \
           WHERE tag->>0 = 'buzz-channel' ORDER BY at LIMIT 1) announced ON TRUE \
         CROSS JOIN LATERAL (SELECT COALESCE(r.channel_id, \
           CASE WHEN pg_input_is_valid(announced.channel, 'uuid') \
             THEN announced.channel::uuid END) AS channel_id) home \
         LEFT JOIN channels c ON c.community_id = r.community_id AND c.id = home.channel_id \
           AND c.deleted_at IS NULL \
         LEFT JOIN channel_members m ON m.community_id = r.community_id AND m.channel_id = c.id \
           AND m.pubkey = $2 AND m.removed_at IS NULL "
    };
}

/// SQL for whether the key `$2` made repository `r`, or owns the agent that did.
macro_rules! made_sql {
    () => {
        "(r.owner_pubkey = encode($2, 'hex') OR EXISTS (SELECT 1 FROM users u \
           WHERE u.community_id = r.community_id \
             AND u.pubkey = decode(r.owner_pubkey, 'hex') AND u.agent_owner_pubkey = $2))"
    };
}

/// SQL for whether the event whose columns `prefix` names announces a
/// repository that is in `channel`; NULL for any other event, and for a
/// repository that is where it was announced.
// scope-lint: manual: names of the event's own community
pub(crate) fn push_is_home(qb: &mut QueryBuilder<Postgres>, prefix: &str, channel: &str) {
    qb.push(format!(
        "(CASE WHEN {prefix}kind = 30617 THEN (SELECT r.home::text = "
    ))
    .push_bind(channel.to_owned())
    .push(format!(
        " FROM (SELECT community_id AS community, repo_id, owner_pubkey, channel_id AS home \
           FROM git_repo_names) r \
         WHERE r.community = {prefix}community_id AND r.repo_id = {prefix}d_tag \
           AND r.owner_pubkey = encode({prefix}pubkey, 'hex')) END)"
    ));
}

/// Whether `key` is the community's owner, an admin or a maintainer. An agent
/// is none of them.
async fn maintains(
    conn: &mut sqlx::PgConnection,
    community: CommunityId,
    key: &[u8],
) -> Result<bool> {
    let row: Option<(String, Vec<String>)> = sqlx::query_as(
        "SELECT m.role, m.grants FROM relay_members m \
         WHERE m.community_id = $1 AND m.pubkey = encode($2, 'hex') \
           AND NOT EXISTS (SELECT 1 FROM users u WHERE u.community_id = m.community_id \
             AND u.pubkey = $2 AND u.agent_owner_pubkey IS NOT NULL)",
    )
    .bind(community.as_uuid())
    .bind(key)
    .fetch_optional(conn)
    .await?;
    Ok(row.is_some_and(|(role, grants)| {
        CommunityAuthority::new(Some(&role), &grants).may_maintain_channels()
    }))
}

/// Whether `key` may put a repository in `channel`: they take part in it, and
/// it is neither archived nor a direct message, which hold none.
async fn may_put_in(
    conn: &mut sqlx::PgConnection,
    community: CommunityId,
    channel: Uuid,
    key: &[u8],
) -> Result<bool> {
    // scope-lint: roster: takes_part names the roles it accepts
    let role: Option<String> = sqlx::query_scalar(
        "SELECT m.role::text FROM channel_members m \
           JOIN channels c ON c.community_id = m.community_id AND c.id = m.channel_id \
         WHERE m.community_id = $1 AND m.channel_id = $2 AND m.pubkey = $3 \
           AND m.removed_at IS NULL AND c.deleted_at IS NULL AND c.archived_at IS NULL \
           AND c.channel_type <> 'dm'",
    )
    .bind(community.as_uuid())
    .bind(channel)
    .bind(key)
    .fetch_optional(conn)
    .await?;
    Ok(takes_part(role.as_deref()))
}

/// Whether `key` may take `repo` away from where it is, by moving or deleting
/// it.
async fn may_take_away(
    conn: &mut sqlx::PgConnection,
    community: CommunityId,
    repo: &RepoCoordinate,
    key: &[u8],
) -> Result<bool> {
    // scope-lint: manual: r is the community's, every join is on it; takes_part names the roles
    let row: Option<(bool, bool, Option<String>)> = sqlx::query_as(concat!(
        "SELECT ",
        made_sql!(),
        ", c.id IS NULL, m.role::text FROM git_repo_names r ",
        home_sql!(),
        "WHERE r.community_id = $1 AND r.repo_id = $3 AND r.owner_pubkey = $4",
    ))
    .bind(community.as_uuid())
    .bind(key)
    .bind(&repo.name)
    .bind(&repo.owner)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((made, homeless, role)) = row else {
        // Nothing to take away: what deletes it again does nothing.
        return Ok(repo.owner == hex::encode(key));
    };
    Ok((homeless || takes_part(role.as_deref()))
        && (made || maintains(conn, community, key).await?))
}

/// Whether `key` may move `repo` to the channel `next`, under the caller's
/// locks.
pub(crate) async fn may_move(
    tx: &mut CommunityTx,
    repo: &RepoCoordinate,
    key: &[u8],
    next: Uuid,
    open: bool,
) -> Result<bool> {
    let community = tx.community();
    let there = crate::git_land::key_facts(tx, next, key).await?;
    Ok(there.read_admitted(tx, key, open, true).await?
        && may_put_in(tx.conn(), community, next, key).await?
        && may_take_away(tx.conn(), community, repo, key).await?)
}

impl Db {
    /// What the scope's user is in the channel of `repo`.
    ///
    /// Scope: [`Scope::User`].
    #[datastore_span(name = "at_repo", system = "postgresql")]
    pub async fn at_repo(&self, scope: Scope, repo: &RepoCoordinate) -> Result<AtRepo> {
        let (community, pubkey) = scope.user_key()?;
        let mut conn = observability::acquire_writer(
            &self.pool,
            observability::WriterOperation::Authorization,
        )
        .await?;
        // scope-lint: manual: r is the community's, every join is on it; the caller goes by the role
        let row: Option<(Option<Uuid>, Option<String>)> = sqlx::query_as(concat!(
            "SELECT home.channel_id, m.role::text FROM git_repo_names r ",
            home_sql!(),
            "WHERE r.community_id = $1 AND r.repo_id = $3 AND r.owner_pubkey = $4",
        ))
        .bind(community.as_uuid())
        .bind(pubkey.to_bytes().as_slice())
        .bind(&repo.name)
        .bind(&repo.owner)
        .fetch_optional(&mut *conn)
        .await?;
        Ok(match row {
            None | Some((None, _)) => AtRepo::NoChannel,
            Some((Some(_), None)) => AtRepo::Outside,
            Some((Some(_), Some(role))) => AtRepo::In(role),
        })
    }

    /// Whether the scope's user may create a repository in `channel`.
    ///
    /// Scope: [`Scope::User`].
    #[datastore_span(name = "may_add_repo", system = "postgresql")]
    pub async fn may_add_repo(&self, scope: Scope, channel: Uuid) -> Result<bool> {
        let (community, pubkey) = scope.user_key()?;
        let mut conn = observability::acquire_writer(
            &self.pool,
            observability::WriterOperation::Authorization,
        )
        .await?;
        may_put_in(&mut conn, community, channel, &pubkey.to_bytes()).await
    }

    /// Whether the scope's user may delete `repo`.
    ///
    /// Scope: [`Scope::User`].
    #[datastore_span(name = "may_delete_repo", system = "postgresql")]
    pub async fn may_delete_repo(&self, scope: Scope, repo: &RepoCoordinate) -> Result<bool> {
        let (community, pubkey) = scope.user_key()?;
        let mut conn = observability::acquire_writer(
            &self.pool,
            observability::WriterOperation::Authorization,
        )
        .await?;
        may_take_away(&mut conn, community, repo, &pubkey.to_bytes()).await
    }

    /// What the server of the Folders goes by for the scope's user.
    ///
    /// Scope: [`Scope::User`].
    #[datastore_span(name = "folder_standing", system = "postgresql")]
    pub async fn folder_standing(&self, scope: Scope) -> Result<FolderStanding> {
        let (community, pubkey) = scope.user_key()?;
        let mut conn = observability::acquire_writer(
            &self.pool,
            observability::WriterOperation::Authorization,
        )
        .await?;
        let maintains = maintains(&mut conn, community, &pubkey.to_bytes()).await?;
        let gone = sqlx::query_scalar(
            "SELECT id FROM channels WHERE community_id = $1 AND deleted_at IS NOT NULL \
               AND channel_type IN ('stream', 'forum')",
        )
        .bind(community.as_uuid())
        .fetch_all(&mut *conn)
        .await?;
        Ok(FolderStanding { maintains, gone })
    }

    /// The repositories named by what is filed in them: the coordinates in
    /// those of the events `ids` that are repository metadata or comments.
    ///
    /// Scope: [`Scope::Home`].
    #[datastore_span(name = "repos_of_events", system = "postgresql")]
    pub async fn repos_of_events(&self, scope: Scope, ids: &[Vec<u8>]) -> Result<Vec<String>> {
        let community = scope.home_key()?;
        let mut conn = observability::acquire_writer(
            &self.pool,
            observability::WriterOperation::Authorization,
        )
        .await?;
        let kinds: Vec<i32> = KINDS
            .into_iter()
            .chain([crate::git_comments::COMMENT])
            .collect();
        Ok(sqlx::query_scalar(
            "SELECT DISTINCT tag->>1 FROM events e \
             CROSS JOIN LATERAL jsonb_array_elements(e.tags) AS named(tag) \
             WHERE e.community_id = $1 AND e.id = ANY($2) AND e.kind = ANY($3) \
               AND tag->>0 = 'a' AND tag->>1 IS NOT NULL",
        )
        .bind(community.as_uuid())
        .bind(ids)
        .bind(kinds)
        .fetch_all(&mut *conn)
        .await?)
    }

    /// The repositories whose announcements don't say where they are now:
    /// those moved by someone other than their creator, to a channel the
    /// scope's user reads, and those of a deleted channel that the user may
    /// move or delete.
    ///
    /// Scope: [`Scope::User`].
    #[datastore_span(name = "repos_rehomed", system = "postgresql")]
    pub async fn repos_rehomed(&self, scope: Scope) -> Result<Vec<Rehomed>> {
        let (community, pubkey) = scope.user_key()?;
        let key = pubkey.to_bytes();
        let mut conn = observability::acquire_writer(
            &self.pool,
            observability::WriterOperation::Authorization,
        )
        .await?;
        let maintains = maintains(&mut conn, community, &key).await?;
        // scope-lint: manual: r is the community's, every join is on it; every role but a writer's reads
        let rows: Vec<(String, String, Option<String>, Option<Uuid>, Option<String>)> =
            sqlx::query_as(concat!(
                "SELECT r.owner_pubkey, r.repo_id, \
                   (SELECT tag->>1 FROM jsonb_array_elements(a.tags) AS named(tag) \
                     WHERE tag->>0 = 'name' LIMIT 1), \
                   c.id, \
                   (SELECT detail->'state'->>'id' FROM audit_log l \
                     WHERE l.community_id = r.community_id AND l.action = 'governance_changed' \
                       AND l.detail->>'document' = \
                         'bind:30617:' || r.owner_pubkey || ':' || r.repo_id \
                     ORDER BY l.seq DESC LIMIT 1) \
                 FROM git_repo_names r ",
                home_sql!(),
                "WHERE r.community_id = $1 AND r.deleting_at IS NULL AND a.tags IS NOT NULL \
                   AND home.channel_id IS NOT NULL AND (CASE WHEN c.id IS NULL THEN $3 OR ",
                made_sql!(),
                " ELSE announced.channel IS DISTINCT FROM c.id::text \
                     AND (c.visibility = 'open' OR m.role::text <> 'writer') END) \
                 ORDER BY r.repo_id LIMIT $4",
            ))
            .bind(community.as_uuid())
            .bind(key.as_slice())
            .bind(maintains)
            .bind(LISTED)
            .fetch_all(&mut *conn)
            .await?;
        Ok(rows
            .into_iter()
            .map(|(owner, dtag, name, channel, head)| Rehomed {
                name: name
                    .filter(|name| !name.trim().is_empty())
                    .unwrap_or_else(|| dtag.clone()),
                owner,
                dtag,
                channel,
                head,
            })
            .collect())
    }
}
