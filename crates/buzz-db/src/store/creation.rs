//! LOCAL DIVERGENCE (sumit-m/buzz): who may create channels, groups and
//! repositories in a community.

use buzz_core::community::{ChannelCreationPolicy, CommunityAuthority};
use buzz_datastore_tracing::datastore_span;

pub use super::channel_admission::is_channel;
use crate::{observability, Db, DbError, Result, Scope};

/// What decides whether someone may create.
pub struct Creator {
    /// Agents never create, whoever owns them.
    pub is_agent: bool,
    /// The person's role and grants in the community.
    pub authority: CommunityAuthority,
    /// What the community has set, if anything.
    pub policy: Option<ChannelCreationPolicy>,
}

fn stored_policy(value: Option<String>) -> Result<Option<ChannelCreationPolicy>> {
    value
        .map(|value| value.parse().map_err(DbError::InvalidData))
        .transpose()
}

impl Db {
    /// Reads what decides whether the scope's user may create.
    ///
    /// Scope: [`Scope::User`].
    #[datastore_span(name = "creator", system = "postgresql")]
    pub async fn creator(&self, scope: Scope) -> Result<Creator> {
        let (community, pubkey) = scope.user_key()?;
        let mut conn = observability::acquire_writer(
            &self.pool,
            observability::WriterOperation::Authorization,
        )
        .await?;
        let (policy, role, grants, is_agent): (
            Option<String>,
            Option<String>,
            Option<Vec<String>>,
            bool,
        ) = sqlx::query_as(
            "SELECT c.channel_creation, m.role, m.grants, u.agent_owner_pubkey IS NOT NULL \
             FROM communities c \
             LEFT JOIN relay_members m ON m.community_id = c.id AND m.pubkey = $2 \
             LEFT JOIN users u ON u.community_id = c.id AND u.pubkey = $3 \
             WHERE c.id = $1",
        )
        .bind(community.as_uuid())
        .bind(pubkey.to_hex())
        .bind(pubkey.to_bytes().as_slice())
        .fetch_one(&mut *conn)
        .await?;
        Ok(Creator {
            is_agent,
            authority: CommunityAuthority::new(role.as_deref(), &grants.unwrap_or_default()),
            policy: stored_policy(policy)?,
        })
    }

    /// What the community has set, or `None` when it follows the relay.
    ///
    /// Scope: [`Scope::Home`].
    #[datastore_span(name = "channel_creation_policy", system = "postgresql")]
    pub async fn channel_creation_policy(
        &self,
        scope: Scope,
    ) -> Result<Option<ChannelCreationPolicy>> {
        let community = scope.home_key()?;
        let value: Option<Option<String>> =
            sqlx::query_scalar("SELECT channel_creation FROM communities WHERE id = $1")
                .bind(community.as_uuid())
                .fetch_optional(&self.pool)
                .await?;
        stored_policy(value.flatten())
    }

    /// Scope: [`Scope::Home`].
    #[datastore_span(name = "set_channel_creation_policy", system = "postgresql")]
    pub async fn set_channel_creation_policy(
        &self,
        scope: Scope,
        policy: ChannelCreationPolicy,
    ) -> Result<()> {
        let community = scope.home_key()?;
        let mut conn =
            observability::acquire_writer(&self.pool, observability::WriterOperation::EventWrite)
                .await?;
        let changed = sqlx::query(
            "UPDATE communities SET channel_creation = $2 \
             WHERE id = $1 AND deletion_state = 'active' AND deleted_at IS NULL",
        )
        .bind(community.as_uuid())
        .bind(policy.as_str())
        .execute(&mut *conn)
        .await?
        .rows_affected();
        if changed != 1 {
            return Err(DbError::AccessDenied(format!(
                "community {community} is missing or write-fenced"
            )));
        }
        Ok(())
    }
}
