//! LOCAL DIVERGENCE: finishes channel deletes whose purge failed.
//!
//! A channel delete soft-deletes the channel, announces it, then hard-deletes
//! it in a second transaction (`handle_delete_group`). If that purge fails the
//! channel stays soft-deleted for good, and a second delete is refused as
//! already done. This sweep purges such channels at startup and hourly. The
//! age guard leaves a delete that is still announcing alone.

use std::sync::Arc;
use std::time::Duration;

use tracing::{info, warn};

use crate::state::AppState;

/// How often the sweep looks, the first time at startup.
const SWEEP_INTERVAL: Duration = Duration::from_secs(60 * 60);
/// How long a channel stays soft-deleted before the sweep takes it.
const STUCK_AFTER: Duration = Duration::from_secs(10 * 60);
/// One relay of several sweeps at a time.
const SWEEP_LOCK_KEY: i64 = 0x4255_5A5A_4348_5047;

/// The sweep: one pass at startup, then hourly, by one relay at a time.
pub async fn run_sweeper(state: Arc<AppState>) {
    let mut ticks = tokio::time::interval(SWEEP_INTERVAL);
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        ticks.tick().await;
        let leader = match state.db.try_lock_session_leader(SWEEP_LOCK_KEY).await {
            Ok(Some(leader)) => leader,
            Ok(None) => continue,
            Err(e) => {
                warn!(error = %e, "channel purge sweep could not take its lock");
                continue;
            }
        };
        if let Err(e) = sweep(&state).await {
            warn!(error = %e, "channel purge sweep failed");
        }
        drop(leader);
    }
}

async fn sweep(state: &AppState) -> anyhow::Result<()> {
    for (community, channel) in state.db.stuck_channel_deletes(STUCK_AFTER).await? {
        match state
            .db
            .hard_delete_channel_events(community, channel)
            .await
        {
            Ok(purged) => {
                state.invalidate_channel_deleted_local(community);
                state
                    .workflow_engine
                    .invalidate_channel_workflows(community, channel);
                info!(%channel, purged_events = purged, "finished a stuck channel delete");
            }
            Err(e) => warn!(%channel, error = %e, "stuck channel delete still fails"),
        }
    }
    Ok(())
}
