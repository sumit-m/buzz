//! Permanently deleting a repository.
//!
//! A kind:5 naming a `30617:` coordinate used to soft-delete the announcement
//! row and stop. The git data, the relay-signed ref state, the patches and
//! issues, and the name reservation all survived — so "delete" meant "hide",
//! re-announcing the same slug brought the repository back with its commits,
//! and the name stayed spent against `BUZZ_GIT_MAX_REPOS_PER_PUBKEY` forever.
//!
//! This module is the rest of that operation. There is deliberately no second
//! "delete permanently" action: recovering a deleted repository is not a
//! feature we want, so none of the machinery that would preserve one exists,
//! and the confirmation dialog's existing "cannot be undone" becomes true.
//!
//! ## Authorization is already done
//!
//! `validate_standard_deletion_event` runs pre-store and requires the kind:5
//! signer to be the pubkey inside the coordinate, or that pubkey's registered
//! NIP-OA owner. An unauthorized tombstone is rejected at ingest and never
//! reaches any side-effect handler. Do not add a second check here — a
//! duplicate that drifts from the original is worse than none.
//!
//! ## Ordering
//!
//! 1. **One DB transaction** ([`buzz_db::Db::begin_repo_delete`]): lock the
//!    name row, soft-delete the announcement (at or before the tombstone, the
//!    NIP-09 rule, so a replayed tombstone matches nothing and destroys
//!    nothing), the relay-signed ref state and the patches, issues and
//!    statuses, revoke the grants, and mark the row. From its commit, lands
//!    and reads are refused (no announcement) and so are announcements (the
//!    mark), so nothing writes the prefix.
//! 2. **Objects**: the pointer first, then list and delete until a listing is
//!    empty.
//! 3. **The name**: delete the marked row. Only now can the name be claimed
//!    again, and a new claim starts from an empty prefix.
//!
//! If step 2 fails the row stays marked and the name stays held, so no new
//! repository can write into a prefix still holding the old one's objects,
//! and a stale pointer cannot come back under a free name. [`run_sweeper`]
//! retries such deletes, and so does a re-issued tombstone.

use std::sync::Arc;
use std::time::Duration;

use buzz_core::kind::{
    KIND_GIT_ISSUE, KIND_GIT_PATCH, KIND_GIT_PR_UPDATE, KIND_GIT_PULL_REQUEST,
    KIND_GIT_STATUS_CLOSED, KIND_GIT_STATUS_DRAFT, KIND_GIT_STATUS_MERGED, KIND_GIT_STATUS_OPEN,
};
use buzz_core::CommunityId;
use buzz_db::git_repo::RepoDeleteStart;
use tracing::{debug, info, warn};

use crate::api::git::manifest::RepoScope;
use crate::api::git::reclaim;
use crate::state::AppState;

/// Kinds that hang off a repo coordinate and die with it.
///
/// Not the announcement (deleted by the tombstone's coordinate) and not the
/// ref state (deleted by coordinate, since the relay signs it rather than
/// the repo owner).
const SATELLITE_KINDS: &[u32] = &[
    KIND_GIT_PATCH,
    KIND_GIT_PULL_REQUEST,
    KIND_GIT_PR_UPDATE,
    KIND_GIT_ISSUE,
    KIND_GIT_STATUS_OPEN,
    KIND_GIT_STATUS_MERGED,
    KIND_GIT_STATUS_CLOSED,
    KIND_GIT_STATUS_DRAFT,
];

/// How often the sweep looks, the first time at startup.
const SWEEP_INTERVAL: Duration = Duration::from_secs(60 * 60);
/// How long a delete stays marked before the sweep takes it.
const STUCK_AFTER: Duration = Duration::from_secs(10 * 60);
/// One relay of several sweeps at a time.
const SWEEP_LOCK_KEY: i64 = 0x4255_5A5A_5245_5044;

/// Delete the repository named by a kind:5's `30617:<owner>:<repo_id>`
/// coordinate, signed at `tombstone_at`.
///
/// `owner_hex` and `repo_id` come from the deletion's `a` tag. The owner is
/// lower-cased here, as names and prefixes store it; `RepoScope` re-validates
/// both rather than trusting them, because they have not passed through the
/// HTTP route that normally checks them and they become a prefix this
/// function deletes.
pub async fn delete_repository(
    state: &Arc<AppState>,
    community: CommunityId,
    owner_hex: &str,
    repo_id: &str,
    tombstone_at: i64,
) -> anyhow::Result<()> {
    let owner = owner_hex.to_ascii_lowercase();
    let relay = state.relay_keypair.public_key().to_bytes();
    let satellites: Vec<i32> = SATELLITE_KINDS.iter().map(|kind| *kind as i32).collect();
    let start = state
        .db
        .begin_repo_delete(
            community,
            &owner,
            repo_id,
            tombstone_at,
            &relay,
            &satellites,
        )
        .await
        .map_err(|e| anyhow::anyhow!("failed to delete repository {owner}/{repo_id}: {e}"))?;
    match start {
        RepoDeleteStart::Nothing => {
            debug!(repo_id = %repo_id, "repo deletion: no live announcement matched");
        }
        RepoDeleteStart::Unmarked => info!(
            repo_id = %repo_id,
            "deleted the repository's events; another owner holds the name, so it is left"
        ),
        RepoDeleteStart::Marked => {
            info!(repo_id = %repo_id, "deleted the repository's events");
            finish(state, community, &owner, repo_id).await;
        }
    }
    Ok(())
}

/// Delete the objects of a marked repository, then its name. A failure
/// leaves the row marked for [`run_sweeper`].
async fn finish(state: &AppState, community: CommunityId, owner: &str, repo_id: &str) {
    match RepoScope::new(community, owner, repo_id) {
        Some(scope) => match reclaim::delete_repo_objects(&state.git_store, &scope).await {
            Ok(reclaimed) => {
                metrics::counter!("buzz_git_reclaimed_objects_total")
                    .increment(reclaimed.objects as u64);
                metrics::counter!("buzz_git_reclaimed_bytes_total").increment(reclaimed.bytes);
                info!(
                    repo_id = %repo_id,
                    objects = reclaimed.objects,
                    bytes = reclaimed.bytes,
                    "deleted git objects for repository"
                );
            }
            Err(error) => {
                metrics::counter!("buzz_git_reclaim_failures_total").increment(1);
                warn!(
                    repo_id = %repo_id,
                    error = %error,
                    "failed to delete git objects for repository; the name stays held and the sweep retries"
                );
                return;
            }
        },
        // The announce path validates both components, so a name the relay
        // reserved always maps to a prefix. One that does not cannot have
        // objects to delete.
        None => warn!(
            owner = %owner,
            repo_id = %repo_id,
            "repo deletion: coordinate does not map to an object prefix; skipping objects"
        ),
    }
    match state.db.finish_repo_delete(community, owner, repo_id).await {
        Ok(0) => {}
        Ok(_) => info!(repo_id = %repo_id, "released git repo name reservation"),
        Err(error) => warn!(
            repo_id = %repo_id,
            error = %error,
            "failed to release git repo name reservation; the sweep retries"
        ),
    }
}

/// Finish deletes whose objects or name could not be removed: one pass at
/// startup, then hourly, by one relay at a time. The age guard leaves a
/// delete that is still running alone.
pub async fn run_sweeper(state: Arc<AppState>) {
    let mut ticks = tokio::time::interval(SWEEP_INTERVAL);
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        ticks.tick().await;
        let leader = match state.db.try_lock_session_leader(SWEEP_LOCK_KEY).await {
            Ok(Some(leader)) => leader,
            Ok(None) => continue,
            Err(e) => {
                warn!(error = %e, "repo delete sweep could not take its lock");
                continue;
            }
        };
        match state.db.stuck_repo_deletes(STUCK_AFTER).await {
            Ok(stuck) => {
                for (community, owner, repo_id) in stuck {
                    info!(repo_id = %repo_id, "retrying a stuck repository delete");
                    finish(&state, community, &owner, &repo_id).await;
                }
            }
            Err(e) => warn!(error = %e, "repo delete sweep failed"),
        }
        drop(leader);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use buzz_core::kind::{KIND_GIT_REPO_ANNOUNCEMENT, KIND_GIT_REPO_STATE};

    #[test]
    fn satellites_exclude_the_events_deleted_by_coordinate() {
        assert!(!SATELLITE_KINDS.contains(&KIND_GIT_REPO_ANNOUNCEMENT));
        assert!(!SATELLITE_KINDS.contains(&KIND_GIT_REPO_STATE));
    }

    /// Every NIP-34 kind that carries an `a` tag to a repo is either deleted by
    /// coordinate or listed here. A kind added to `buzz_core` and forgotten
    /// here would survive its repository.
    #[test]
    fn every_git_kind_is_accounted_for() {
        let by_coordinate = [KIND_GIT_REPO_ANNOUNCEMENT, KIND_GIT_REPO_STATE];
        for kind in [
            KIND_GIT_REPO_ANNOUNCEMENT,
            KIND_GIT_REPO_STATE,
            KIND_GIT_PATCH,
            KIND_GIT_PULL_REQUEST,
            KIND_GIT_PR_UPDATE,
            KIND_GIT_ISSUE,
            KIND_GIT_STATUS_OPEN,
            KIND_GIT_STATUS_MERGED,
            KIND_GIT_STATUS_CLOSED,
            KIND_GIT_STATUS_DRAFT,
        ] {
            assert!(
                by_coordinate.contains(&kind) || SATELLITE_KINDS.contains(&kind),
                "kind {kind} outlives its repository"
            );
        }
    }
}
