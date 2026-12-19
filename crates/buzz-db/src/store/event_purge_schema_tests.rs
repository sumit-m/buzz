//! LOCAL DIVERGENCE (sumit-m/buzz): the purges' table lists against the
//! schema, without Postgres, so a rebase that adds or renames a table fails
//! here instead of in a purge. Every table the purges name must exist, and
//! every table keyed by an event or a channel must be purged or listed in
//! [`KEPT`] with the reason it stays.

use std::collections::{BTreeMap, BTreeSet};

use super::{
    DELETED_CHANNEL_EVENT_DEPENDENTS, DELETED_CHANNEL_ROWS, DESTROYED_EVENT_DEPENDENTS,
    PURGED_EVENT_DEPENDENTS,
};

/// Tables a purge reaches outside the statement lists: the events
/// themselves, their mention rows and the per-user index those reconcile
/// (`retire_mentions`), and a deleted channel's workflows through upstream's
/// `delete_workflow_with_children`.
const PURGED_ELSEWHERE: [&str; 7] = [
    "events",
    "event_mentions",
    "user_mentions",
    "workflows",
    "workflow_runs",
    "workflow_approvals",
    "scheduled_workflow_fires",
];

/// Keyed by an event or a channel, and deliberately left by every purge.
const KEPT: [(&str, &str); 18] = [
    (
        "agent_grant_admissions",
        "a role grant's admission, not channel content; grants join the live event",
    ),
    (
        "archived_identities",
        "an identity archive request, not channel content",
    ),
    (
        "git_grants",
        "revoked with the repository, not with a message",
    ),
    (
        "git_repo_names",
        "a repository binding; the channel's row stays",
    ),
    (
        "moderation_actions",
        "moderation history holds no message text",
    ),
    (
        "moderation_reports",
        "moderation history holds no message text",
    ),
    (
        "operator_listener_outbox",
        "operator delivery queue, drained on its own",
    ),
    ("outbox", "relay delivery queue, drained on its own"),
    (
        "parameterized_event_watermarks",
        "addressable-event watermarks, not content",
    ),
    ("product_feedback", "feedback events, not channel messages"),
    (
        "push_gateway_delivery_auth_replays",
        "short-lived replay guard",
    ),
    ("nip_fi_virtual_replays", "short-lived replay guard"),
    ("push_leases", "short-lived delivery lease"),
    ("relay_admin_actions", "relay audit log"),
    (
        "scheduled_sends",
        "a scheduled send outlives a clear by design",
    ),
    (
        "search_backfill",
        "search index cursor; no search index in this stack",
    ),
    (
        "search_outbox",
        "search index queue; no search index in this stack",
    ),
    ("users", "a profile's metadata event"),
];

fn is_key_column(column: &str) -> bool {
    matches!(column, "channel_id" | "root_id" | "head_id" | "activity_id")
        || column == "event_id"
        || column.ends_with("_event_id")
}

/// Every table in `schema/tables/public`, with its columns.
fn schema() -> BTreeMap<String, BTreeSet<String>> {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../schema/tables/public");
    let mut tables = BTreeMap::new();
    for entry in std::fs::read_dir(&dir).expect("schema/tables/public") {
        let text =
            std::fs::read_to_string(entry.expect("schema entry").path()).expect("schema file");
        let mut current: Option<String> = None;
        for line in text.lines() {
            let trimmed = line.trim();
            if let Some(rest) = trimmed.strip_prefix("CREATE TABLE ") {
                let name = rest
                    .trim_start_matches("IF NOT EXISTS ")
                    .trim_start_matches("public.")
                    .split([' ', '('])
                    .next()
                    .unwrap_or_default()
                    .to_string();
                tables.entry(name.clone()).or_insert_with(BTreeSet::new);
                current = Some(name);
            } else if trimmed.starts_with(')') {
                current = None;
            } else if let Some(table) = &current {
                let column = trimmed.split_whitespace().next().unwrap_or_default();
                if column.chars().all(|c| c.is_ascii_lowercase() || c == '_') && !column.is_empty()
                {
                    tables
                        .get_mut(table)
                        .expect("open table")
                        .insert(column.to_string());
                }
            }
        }
    }
    tables
}

/// The tables a statement names after `FROM` or `UPDATE`.
fn tables_in(statement: &str) -> Vec<String> {
    let words: Vec<&str> = statement
        .split(|c: char| c.is_whitespace() || c == '(' || c == ')')
        .filter(|word| !word.is_empty())
        .collect();
    words
        .windows(2)
        .filter(|pair| pair[0] == "FROM" || pair[0] == "UPDATE")
        .map(|pair| pair[1].to_string())
        .collect()
}

fn purged() -> BTreeSet<String> {
    PURGED_EVENT_DEPENDENTS
        .iter()
        .chain(&DELETED_CHANNEL_EVENT_DEPENDENTS)
        .chain(&DELETED_CHANNEL_ROWS)
        .chain(&DESTROYED_EVENT_DEPENDENTS)
        .flat_map(|statement| tables_in(statement))
        .chain(PURGED_ELSEWHERE.iter().map(|table| table.to_string()))
        .collect()
}

#[test]
fn every_table_a_purge_names_exists() {
    let schema = schema();
    assert!(schema.len() > 20, "the schema was read");
    for table in purged() {
        assert!(
            schema.contains_key(&table),
            "a purge names `{table}`, which the schema lacks"
        );
    }
    for (table, _) in KEPT {
        assert!(
            schema.contains_key(table),
            "`{table}` is listed as kept but the schema lacks it"
        );
    }
}

#[test]
fn every_event_or_channel_keyed_table_is_purged_or_kept_on_purpose() {
    let purged = purged();
    let kept: BTreeSet<&str> = KEPT.iter().map(|(table, _)| *table).collect();
    let unclassified: Vec<String> = schema()
        .into_iter()
        .filter(|(table, columns)| {
            columns.iter().any(|column| is_key_column(column))
                && !purged.contains(table)
                && !kept.contains(table.as_str())
        })
        .map(|(table, _)| table)
        .collect();
    assert!(
        unclassified.is_empty(),
        "tables keyed by an event or a channel that no purge handles: {unclassified:?}. \
         Purge them in event.rs, or add them to KEPT with the reason they stay."
    );
}
