//! LOCAL DIVERGENCE (sumit-m/buzz): the repositories whose announcements
//! don't say where they are now ([`buzz_db::repo_homes`]). Only its creator
//! can sign a repository's announcement again, so after a move by someone else
//! and after its channel is deleted the apps ask here.

use axum::{http::StatusCode, Json};
use buzz_core::TenantContext;
use buzz_db::{repo_homes::Rehomed, Scope};
use serde_json::{json, Value};

use crate::{api::api_error, state::AppState};

pub(super) fn requested(filters: &[Value]) -> bool {
    filters.iter().any(|f| f.get("repository_homes").is_some())
}

pub(super) async fn query(
    state: &AppState,
    tenant: &TenantContext,
    viewer: &nostr::PublicKey,
    filters: &[Value],
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if filters != [json!({"repository_homes": 1})] {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "repository_homes requires one exact version-1 filter",
        ));
    }
    let repositories = state
        .db
        .repos_rehomed(Scope::User(tenant.community(), *viewer))
        .await
        .map_err(|error| {
            tracing::error!(%error, "where repositories are was not read");
            api_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "repository_homes unavailable",
            )
        })?;
    Ok(Json(json!({
        "repository_homes": 1,
        "community_id": tenant.community().as_uuid(),
        "repositories": repositories.iter().map(shown).collect::<Vec<_>>(),
    })))
}

fn shown(repo: &Rehomed) -> Value {
    json!({
        "owner": repo.owner,
        "dtag": repo.dtag,
        "name": repo.name,
        "channel": repo.channel,
        "head": repo.head,
    })
}
