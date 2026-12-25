//! LOCAL DIVERGENCE (sumit-m/buzz): this fork's additions to `buzz repos`:
//! the channel-scoped, compact listing, `repos state`, `repos clone` and
//! `repos link`.
//! A child of upstream's `repos` module, which names it once, so its code
//! calls these by name and these use its private helpers.

use std::path::Path;

use super::*;
use crate::commands::folders::{encoded, FILES_PAGE};

/// The one-line warning that turns a misleading empty listing into a
/// self-correcting one, or `None` when the result is unambiguous.
///
/// With neither `--owner` nor `--channel`, the listing is scoped to the
/// caller's own repositories — and an agent owns none, so it gets `[]`. That
/// empty array reads as "this channel has no repositories" and has twice made
/// an agent tell a human nothing was written down while a bound repository
/// held the answer. The note goes to **stderr** so stdout stays exactly the
/// JSON a caller parses.
pub(super) fn empty_listing_note(
    owner: Option<&str>,
    channel: Option<&str>,
    output: &str,
) -> Option<String> {
    if owner.is_some() || channel.is_some() {
        return None;
    }
    let empty = matches!(output.trim(), "[]" | "");
    empty.then(|| {
        "note: this listed only repositories you own, and you own none. It is not a \
         channel's repositories — for that, pass `--channel <uuid>`."
            .to_string()
    })
}

/// Build the relay filter for `repos list`.
///
/// `channel` becomes the `#buzz-channel` raw-filter extension — the relay pushes
/// it down to a JSONB containment on the announcement's `buzz-channel` tag, which
/// is the same tag the git ACL reads. Scoping by it means every result is a
/// repository the caller can actually clone.
///
/// With no `channel` the owner default stands (self, unless `--owner` names
/// someone). With a channel and no owner the listing is channel-wide, which is
/// the point: an agent asking what it can work on does not know who owns what.
pub(super) fn build_repo_list_filter(
    owner: Option<&str>,
    channel: Option<&str>,
    limit: Option<u32>,
    self_pubkey: &str,
) -> Result<serde_json::Value, CliError> {
    let mut filter = serde_json::json!({ "kinds": [30617] });

    if let Some(channel_id) = channel {
        crate::validate::validate_uuid(channel_id)?;
        filter["#buzz-channel"] = serde_json::json!([channel_id]);
    }

    match owner {
        Some(pk) => {
            crate::validate::validate_hex64(pk)?;
            filter["authors"] = serde_json::json!([pk]);
        }
        // Only default to self when nothing else narrows the query — a
        // channel-scoped listing that silently added `authors:[self]` would
        // return nothing for the common case of a repository someone else owns.
        None if channel.is_none() => {
            filter["authors"] = serde_json::json!([self_pubkey]);
        }
        None => {}
    }

    if let Some(n) = limit {
        filter["limit"] = serde_json::json!(n);
    }
    Ok(filter)
}

/// LOCAL DIVERGENCE: each listed repository's default branch, from the HEAD
/// of the relay's kind:30618 for it (names are unique in a community, and
/// only the relay's own event counts). Empty when the relay names no key or
/// the read fails; the listing then falls back to `main`.
pub(super) async fn head_branches(
    client: &BuzzClient,
    events: &[serde_json::Value],
) -> std::collections::HashMap<String, String> {
    let ids: Vec<&str> = events
        .iter()
        .filter_map(|event| {
            event.get("tags")?.as_array()?.iter().find_map(|tag| {
                let parts = tag.as_array()?;
                (parts.first()?.as_str()? == "d").then(|| parts.get(1)?.as_str())?
            })
        })
        .collect();
    let mut heads = std::collections::HashMap::new();
    let Some(relay) = (if ids.is_empty() {
        None
    } else {
        relay_self(client).await
    }) else {
        return heads;
    };
    let filter = serde_json::json!({
        "kinds": [KIND_GIT_REPO_STATE],
        "authors": [relay],
        "#d": ids,
        "limit": ids.len() * 2,
    });
    let Ok(events) = client
        .query(&filter)
        .await
        .and_then(|raw| parse_events(&raw))
    else {
        return heads;
    };
    let mut newest = std::collections::HashMap::new();
    for event in events {
        let Some(id) = first_tag_value(&event, "d") else {
            continue;
        };
        let Some(branch) =
            first_tag_value(&event, "HEAD").and_then(|head| head.strip_prefix("ref: refs/heads/"))
        else {
            continue;
        };
        if newest.get(id).is_none_or(|at| *at < event.created_at) {
            newest.insert(id.to_string(), event.created_at);
            heads.insert(id.to_string(), branch.to_string());
        }
    }
    heads
}

/// Project one kind:30617 announcement to the fields an agent needs to act:
/// what to call it, how to address it, where to clone it from, and which branch.
///
/// `checkout` is filesystem state rather than relay state: the local path when
/// a checkout exists, `null` otherwise. It is what tells an agent whether to
/// clone or to read what is already on disk.
pub(super) fn compact_repo(
    event: &serde_json::Value,
    repos_root: Option<&std::path::Path>,
    relay_url: &str,
    head: Option<&str>,
) -> Option<serde_json::Value> {
    let tags = event.get("tags")?.as_array()?;
    let tag_value = |name: &str| -> Option<String> {
        tags.iter().find_map(|tag| {
            let parts = tag.as_array()?;
            (parts.first()?.as_str()? == name)
                .then(|| parts.get(1)?.as_str().map(String::from))
                .flatten()
        })
    };

    let id = tag_value("d")?;
    let owner = event.get("pubkey")?.as_str()?.to_string();
    let clone_url = relay_clone_url(relay_url, &owner, &id);
    let checkout = repos_root.and_then(|root| {
        crate::repos_root::find_checkout(root, &id, clone_url.as_deref())
            .map(|path| path.display().to_string())
    });
    Some(serde_json::json!({
        "id": id,
        "name": tag_value("name"),
        "coordinate": format!("30617:{owner}:{id}"),
        "owner": owner,
        "clone": clone_url,
        // NIP-34 leaves the default branch out of the announcement: the
        // relay's HEAD names it, else Desktop's read model's `main`.
        "branch": tag_value("default-branch")
            .or_else(|| head.map(str::to_string))
            .unwrap_or_else(|| "main".to_string()),
        "channel": tag_value("buzz-channel"),
        "checkout": checkout,
    }))
}

/// Split `30617:<owner>:<id>` into its parts, or pass a bare id through.
///
/// `repos list` prints a `coordinate` for every repository, and it is the only
/// output that carries the owner. Accepting it wherever an id is accepted means
/// an agent can hand back exactly what the listing gave it. Without this, the
/// id alone defaults the lookup to the caller's own pubkey, so a channel
/// repository owned by anyone else reports "not found" — which reads as an
/// access problem and is not one.
pub(super) fn parse_repo_ref(input: &str) -> (String, Option<String>) {
    let mut parts = input.splitn(3, ':');
    match (parts.next(), parts.next(), parts.next()) {
        (Some("30617"), Some(owner), Some(id)) if !owner.is_empty() && !id.is_empty() => {
            (id.to_string(), Some(owner.to_string()))
        }
        _ => (input.to_string(), None),
    }
}

/// The relay-hosted URL of `owner`'s repository `repo_id`.
///
/// Always derived, never taken from the announcement's `clone` tag: anyone can
/// publish an announcement, and a tag such as `--upload-pack=<cmd>` or a
/// `file://` or `ext::` URL makes `git clone` run a command as the cloning
/// agent. Nothing of ours writes a `clone` tag, and other hosts are not a
/// feature, so the tag is ignored.
pub(super) fn relay_clone_url(relay_url: &str, owner: &str, repo_id: &str) -> Option<String> {
    // Only a 64-hex owner addresses a relay-hosted repository; anything else is
    // not ours to guess at.
    if crate::validate::validate_hex64(owner).is_err() {
        return None;
    }
    let origin = crate::client::normalize_relay_url(relay_url);
    Some(format!(
        "{origin}/git/{}/{repo_id}",
        owner.to_ascii_lowercase()
    ))
}

/// Fetch the newest announcement for a repository coordinate.
///
/// `owner` defaults to the caller, matching `repos get`. An agent working in a
/// channel usually passes the owner it read from `repos list --channel`.
pub(super) async fn fetch_repo_announcement(
    client: &BuzzClient,
    repo_id: &str,
    owner: Option<&str>,
) -> Result<Event, CliError> {
    validate_repo_id(repo_id)?;
    let author = match owner {
        Some(pk) => {
            crate::validate::validate_hex64(pk)?;
            pk.to_string()
        }
        None => client.public_key().to_hex(),
    };
    let filter = serde_json::json!({
        "kinds": [KIND_GIT_REPO_ANNOUNCEMENT],
        "authors": [author],
        "#d": [repo_id],
        "limit": 1,
    });
    let raw = client.query(&filter).await?;
    let mut events = parse_events(&raw)?;
    events.sort_by_key(|event| std::cmp::Reverse(event.created_at));
    events.into_iter().next().ok_or_else(|| {
        CliError::NotFound(format!(
            "repository {repo_id:?} was not found. If someone told you it exists, \
             you are probably not a member of the channel it is bound to — ask to \
             be added rather than retrying."
        ))
    })
}

pub(super) fn first_tag_value<'a>(event: &'a Event, name: &str) -> Option<&'a str> {
    event.tags.iter().find_map(|tag| {
        let parts = tag.as_slice();
        (parts.len() >= 2 && parts[0] == name).then(|| parts[1].as_str())
    })
}

/// `buzz repos state` — the relay's own view of a repository's refs.
///
/// The relay signs a kind:30618 after every push, so this answers "has the
/// remote moved?" with one query: no git request, no repository hydration, and
/// no checkout required.
pub async fn cmd_repo_state(
    client: &BuzzClient,
    repo_id: &str,
    owner: Option<&str>,
) -> Result<(), CliError> {
    let (repo_id, coordinate_owner) = parse_repo_ref(repo_id);
    let repo_id = repo_id.as_str();
    validate_repo_id(repo_id)?;
    if let Some(pk) = owner.or(coordinate_owner.as_deref()) {
        crate::validate::validate_hex64(pk)?;
    }
    // The **relay** signs kind:30618, not the repository's owner, so filtering
    // by any user pubkey matches nothing. The `p` tag is no better a filter —
    // it carries the *pusher*, so scoping to the owner would hide a member's
    // push, which is the change this command exists to notice. Repository
    // names are unique in a community, so the relay's event for `d` is the
    // state. LOCAL DIVERGENCE: the relay's key (NIP-11 `self`) as the author,
    // since anyone allowed to write repositories can publish a kind:30618 of
    // their own with this `d` and a newer time; without a `self`, today's read.
    let mut filter = serde_json::json!({
        "kinds": [KIND_GIT_REPO_STATE],
        "#d": [repo_id],
        "limit": 8,
    });
    if let Some(relay) = relay_self(client).await {
        filter["authors"] = serde_json::json!([relay]);
    }
    let raw = client.query(&filter).await?;
    let mut events = parse_events(&raw)?;
    events.sort_by_key(|event| std::cmp::Reverse(event.created_at));
    let Some(event) = events.into_iter().next() else {
        return Err(CliError::NotFound(format!(
            "no ref state published for repository {repo_id:?} — it may have no commits yet"
        )));
    };
    println!("{}", repo_state_json(&event));
    Ok(())
}

/// The relay's own key from its NIP-11 document, when it advertises one.
pub(super) async fn relay_self(client: &BuzzClient) -> Option<String> {
    let info: serde_json::Value = serde_json::from_str(&client.get_public("/").await.ok()?).ok()?;
    crate::commands::agents::normalize_relay_self_hex(info.get("self")?.as_str()?).ok()
}

/// Project a kind:30618 to `{ ref: oid }` plus HEAD.
///
/// NIP-34 puts each ref in its own tag; a flat map is what a caller actually
/// compares against what it saw last.
pub(super) fn repo_state_json(event: &Event) -> serde_json::Value {
    let mut refs = serde_json::Map::new();
    let mut head = None;
    for tag in event.tags.iter() {
        let parts = tag.as_slice();
        if parts.len() < 2 {
            continue;
        }
        match parts[0].as_str() {
            "HEAD" => head = Some(parts[1].clone()),
            name if name.starts_with("refs/") => {
                refs.insert(name.to_string(), serde_json::json!(parts[1]));
            }
            _ => {}
        }
    }
    serde_json::json!({
        "head": head,
        "refs": refs,
        "created_at": event.created_at.as_secs(),
    })
}

/// `buzz repos clone` — clone a repository into the local checkout root, ready
/// to commit from.
///
/// Exists as a command rather than prompt prose because of step 4: an agent is
/// told to stop and ask when a repository's git identity is empty, which is
/// exactly a fresh clone's state. Cloning by hand therefore produces an agent
/// that clones and then refuses to commit. Setting identity here removes the
/// stall structurally.
pub async fn cmd_clone_repo(
    client: &BuzzClient,
    repo_id: &str,
    owner: Option<&str>,
    repos_dir: Option<&str>,
) -> Result<(), CliError> {
    let (repo_id, coordinate_owner) = parse_repo_ref(repo_id);
    let repo_id = repo_id.as_str();
    let owner = owner.or(coordinate_owner.as_deref());
    let event = fetch_repo_announcement(client, repo_id, owner).await?;
    let clone_url = relay_clone_url(client.relay_url(), &event.pubkey.to_hex(), repo_id)
        .ok_or_else(|| {
            CliError::Other(format!(
                "repository {repo_id:?} publishes no clone URL, so there is nothing to clone"
            ))
        })?;
    let clone_url = clone_url.as_str();

    let root = crate::repos_root::resolve_repos_root(repos_dir)
        .ok_or_else(|| CliError::Other("could not resolve a repository root".to_string()))?;
    if let Some(existing) = crate::repos_root::find_checkout(&root, repo_id, Some(clone_url)) {
        return Err(CliError::Other(format!(
            "{} already exists — work in it rather than cloning again",
            existing.display()
        )));
    }
    let candidates = crate::repos_root::local_repo_candidates(repo_id, Some(clone_url));
    if candidates.is_empty() {
        return Err(CliError::Usage(format!(
            "repository id {repo_id:?} is not a directory name"
        )));
    }
    // A taken name holds another owner's repository of the same name.
    let destination = candidates
        .iter()
        .map(|name| root.join(name))
        .find(|path| !path.exists())
        .ok_or_else(|| {
            CliError::Other(format!(
                "every directory name for {repo_id:?} under {} is taken",
                root.display()
            ))
        })?;
    std::fs::create_dir_all(&root).map_err(|error| {
        CliError::Other(format!("could not create {}: {error}", root.display()))
    })?;

    // LOCAL DIVERGENCE: blobless, so a checkout holds full history but only
    // the current files; older files download when git first needs them.
    run_git(&[
        "clone",
        "--filter=blob:none",
        "--",
        clone_url,
        destination
            .to_str()
            .ok_or_else(|| CliError::Other("destination path is not valid UTF-8".to_string()))?,
    ])?;

    // Repo-local, never global: every local agent shares one working directory,
    // so a global write would attribute the other agents' commits to this one.
    let pubkey = client.public_key().to_hex();
    let destination_str = destination.to_string_lossy().to_string();
    // Derived, never configured: an agent's commits must be attributable to the
    // agent, or the git trail disagrees with the pubkey trail.
    let identity_name = format!("buzz-{}", &pubkey[..8]);
    run_git(&[
        "-C",
        &destination_str,
        "config",
        "user.name",
        &identity_name,
    ])?;
    run_git(&[
        "-C",
        &destination_str,
        "config",
        "user.email",
        &format!("{pubkey}@users.noreply.buzz"),
    ])?;

    println!(
        "{}",
        serde_json::json!({
            "id": repo_id,
            "path": destination_str,
            "clone": clone_url,
        })
    );
    Ok(())
}

/// Owner and id of the repository a checkout's `origin` names on this relay.
fn hosted_repo<'a>(relay_url: &str, origin: &'a str) -> Option<(&'a str, &'a str)> {
    let base = format!("{}/git/", crate::client::normalize_relay_url(relay_url));
    let start = origin.get(..base.len())?;
    let (owner, id) = origin[base.len()..].split_once('/')?;
    let id = id.trim_end_matches('/');
    let id = id.strip_suffix(".git").unwrap_or(id);
    (start.eq_ignore_ascii_case(&base)
        && crate::validate::validate_hex64(owner).is_ok()
        && validate_repo_id(id).is_ok())
    .then_some((owner, id))
}

/// The link of what `target` is on its repository's default branch. Other
/// branches are refused: they are deleted once merged, and the link with them.
fn repo_link(relay_url: &str, target: &Path) -> Result<String, CliError> {
    let shown = target.display();
    let found = target
        .canonicalize()
        .map_err(|e| CliError::Usage(format!("`{shown}`: {e}")))?;
    let folder = if found.is_dir() {
        found.as_path()
    } else {
        found.parent().unwrap_or(&found)
    };
    let folder = folder.to_string_lossy();
    let git = |args: &[&str]| run_git(&[&["-C", &folder], args].concat());
    let outside = || {
        CliError::Usage(format!(
            "`{shown}` is not in a checkout of a repository on this relay"
        ))
    };
    let origin = git(&["remote", "get-url", "origin"]).map_err(|_| outside())?;
    let (owner, id) = hosted_repo(relay_url, &origin).ok_or_else(outside)?;
    let top = git(&["rev-parse", "--show-toplevel"]).map_err(|_| outside())?;
    let path = found
        .strip_prefix(&top)
        .map_err(|_| outside())?
        .to_str()
        .ok_or_else(|| CliError::Usage("the path is not valid UTF-8".into()))?;
    let head = git(&["symbolic-ref", "refs/remotes/origin/HEAD"]).map_err(|_| {
        CliError::Other(
            "this checkout does not know the default branch; run \
             `git remote set-head origin --auto` in it, then try again"
                .into(),
        )
    })?;
    if git(&[
        "rev-parse",
        "--verify",
        "--quiet",
        &format!("{head}:{path}"),
    ])
    .is_err()
    {
        let branch = head.trim_start_matches("refs/remotes/origin/");
        return Err(CliError::Usage(format!(
            "`{path}` is not on the default branch, {branch}; after a merge, fetch first. \
             For work under review, give the review's link"
        )));
    }
    let mut link = format!(
        "{FILES_PAGE}&route.owner={}&route.dtag={id}",
        owner.to_ascii_lowercase()
    );
    if !path.is_empty() {
        link.push_str(&format!("&route.path={}", encoded(path)));
    }
    Ok(link)
}

/// `buzz repos link <path>`: `{link}`, as `buzz folders link` gives one.
pub fn cmd_repo_link(relay_url: &str, target: &Path) -> Result<(), CliError> {
    let link = repo_link(relay_url, target)?;
    println!("{}", serde_json::json!({ "link": link }));
    Ok(())
}

/// Run git, mapping a failure to the CLI's error vocabulary.
///
/// Auth is inherited from the environment: Buzz Desktop already sets
/// `GIT_CONFIG_*` for `git-credential-nostr` plus `NOSTR_PRIVATE_KEY` when it
/// spawns an agent, so a clone of a relay-hosted repository authenticates with
/// no work here.
pub(super) fn run_git(args: &[&str]) -> Result<String, CliError> {
    let output = std::process::Command::new("git")
        .args(args)
        .output()
        .map_err(|error| CliError::Other(format!("could not run git: {error}")))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        // A relay 404 is not "no such repository" — it is "you are not in the
        // channel this repository is bound to". Say so, because the difference
        // decides whether retrying is pointless.
        if stderr.contains("404") || stderr.to_lowercase().contains("not found") {
            return Err(CliError::NotFound(
                "the relay returned 404. For a Buzz-hosted repository that means you are \
                 not a member of the channel it is bound to — ask to be added rather than \
                 retrying."
                    .to_string(),
            ));
        }
        return Err(CliError::Other(format!(
            "git {:?} failed: {stderr}",
            args[0]
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

#[cfg(test)]
mod tests {
    use nostr::{EventBuilder, Keys, Kind, Tag};

    use super::*;

    // ── repos list --channel ──────────────────────────────────────────────────

    const SELF_PK: &str = "aa11bb22cc33dd44ee55ff66aa11bb22cc33dd44ee55ff66aa11bb22cc33dd44";
    const OTHER_PK: &str = "11aa22bb33cc44dd55ee66ff11aa22bb33cc44dd55ee66ff11aa22bb33cc44dd";
    const CHANNEL: &str = "0b3a4bd2-4d4a-4a0e-9c3f-1f2d3e4a5b6c";
    const RELAY: &str = "http://127.0.0.1:3000";

    #[test]
    fn list_without_channel_still_defaults_to_self() {
        let filter = build_repo_list_filter(None, None, None, SELF_PK).unwrap();
        assert_eq!(filter["authors"], serde_json::json!([SELF_PK]));
        assert!(filter.get("#buzz-channel").is_none());
    }

    /// The load-bearing case: an agent asking what it can work on does not know
    /// who owns what, so a channel listing must not silently narrow to self.
    #[test]
    fn channel_listing_is_not_scoped_to_the_caller() {
        let filter = build_repo_list_filter(None, Some(CHANNEL), None, SELF_PK).unwrap();
        assert_eq!(filter["#buzz-channel"], serde_json::json!([CHANNEL]));
        assert!(
            filter.get("authors").is_none(),
            "a channel-scoped listing must not add authors:[self]"
        );
    }

    #[test]
    fn owner_and_channel_intersect() {
        let filter =
            build_repo_list_filter(Some(OTHER_PK), Some(CHANNEL), Some(5), SELF_PK).unwrap();
        assert_eq!(filter["authors"], serde_json::json!([OTHER_PK]));
        assert_eq!(filter["#buzz-channel"], serde_json::json!([CHANNEL]));
        assert_eq!(filter["limit"], serde_json::json!(5));
    }

    #[test]
    fn malformed_channel_is_rejected_before_the_relay_sees_it() {
        assert!(build_repo_list_filter(None, Some("not-a-uuid"), None, SELF_PK).is_err());
    }

    #[test]
    fn compact_projection_carries_what_an_agent_needs() {
        let event = serde_json::json!({
            "pubkey": OTHER_PK,
            "tags": [
                ["d", "bee-garden"],
                ["name", "Bee Garden"],
                ["clone", "http://127.0.0.1:3000/git/owner/bee-garden"],
                ["buzz-channel", CHANNEL],
            ],
        });
        let compact = compact_repo(&event, None, RELAY, None).expect("projection");
        assert_eq!(compact["id"], serde_json::json!("bee-garden"));
        assert_eq!(
            compact["coordinate"],
            serde_json::json!(format!("30617:{OTHER_PK}:bee-garden"))
        );
        assert_eq!(
            compact["clone"],
            serde_json::json!(format!("{RELAY}/git/{OTHER_PK}/bee-garden")),
            "the relay-hosted URL, never the announced tag"
        );
        assert_eq!(compact["channel"], serde_json::json!(CHANNEL));
        // NIP-34 announcements carry no default branch; Desktop's read model
        // falls back to main and so does this.
        assert_eq!(compact["branch"], serde_json::json!("main"));
    }

    #[test]
    fn compact_projection_prefers_a_declared_default_branch() {
        let event = serde_json::json!({
            "pubkey": OTHER_PK,
            "tags": [["d", "repo"], ["default-branch", "trunk"]],
        });
        let compact = compact_repo(&event, None, RELAY, None).expect("projection");
        assert_eq!(compact["branch"], serde_json::json!("trunk"));

        // Without one, the relay's HEAD names it.
        let bare = serde_json::json!({ "pubkey": OTHER_PK, "tags": [["d", "repo"]] });
        let compact = compact_repo(&bare, None, RELAY, Some("develop")).expect("projection");
        assert_eq!(compact["branch"], serde_json::json!("develop"));
    }

    #[test]
    fn links_what_is_on_the_default_branch_of_a_repository_here() {
        let root = tempfile::tempdir().unwrap();
        let checkout = root.path().join("notes");
        std::fs::create_dir_all(checkout.join("a & b")).unwrap();
        for file in ["a & b/50% + é.md", "draft.md"] {
            std::fs::write(checkout.join(file), file).unwrap();
        }
        let git = |args: &[&str]| {
            let at = ["-C", checkout.to_str().unwrap()];
            run_git(&[&at, args].concat()).unwrap()
        };
        git(&["init", "--quiet"]);
        git(&["add", "a & b"]);
        let who = ["-c", "user.name=Ann", "-c", "user.email=ann@example.org"];
        git(&[&who[..], &["commit", "--quiet", "-m", "one"]].concat());
        git(&["update-ref", "refs/remotes/origin/trunk", "HEAD"]);
        let head = "refs/remotes/origin/HEAD";
        git(&["symbolic-ref", head, "refs/remotes/origin/trunk"]);
        let hosted = format!("{RELAY}/git/{OTHER_PK}/notes");
        git(&["remote", "add", "origin", &hosted]);

        let link = |path: &str| repo_link("ws://127.0.0.1:3000/", &checkout.join(path));
        let page = format!("{FILES_PAGE}&route.owner={OTHER_PK}&route.dtag=notes");
        assert_eq!(link("").unwrap(), page);
        assert_eq!(
            link("a & b/50% + é.md").unwrap(),
            format!("{page}&route.path=a%20%26%20b%2F50%25%20%2B%20%C3%A9.md")
        );
        assert!(link("draft.md").unwrap_err().to_string().contains("trunk"));
        assert!(link("none.md").is_err());
        git(&["remote", "set-url", "origin", "https://example.org/o/notes"]);
        assert!(link("a & b").is_err());
    }

    /// An announcement with no `d` tag is malformed; skip it rather than
    /// emitting a row with no way to address the repository.
    #[test]
    fn compact_projection_skips_an_unaddressable_announcement() {
        let event = serde_json::json!({ "pubkey": OTHER_PK, "tags": [["name", "no d tag"]] });
        assert!(compact_repo(&event, None, RELAY, None).is_none());
    }

    /// An unscoped empty listing is the one result that lies: it means "you
    /// own no repositories", and it has twice been read as "this channel has
    /// none".
    #[test]
    fn an_unscoped_empty_listing_says_what_it_actually_searched() {
        let note = empty_listing_note(None, None, "[]").expect("note");
        assert!(note.contains("only repositories you own"));
        assert!(note.contains("--channel"));
    }

    /// A scoped listing means what it says, and a listing with results needs
    /// no explaining — neither may be second-guessed with a warning.
    #[test]
    fn a_scoped_or_non_empty_listing_gets_no_note() {
        assert!(empty_listing_note(None, Some(CHANNEL), "[]").is_none());
        assert!(empty_listing_note(Some(OTHER_PK), None, "[]").is_none());
        assert!(empty_listing_note(None, None, r#"[{"id":"bee-garden"}]"#).is_none());
    }

    /// The failure this fixes: every announcement Buzz writes omits `clone`,
    /// so an agent asked to clone a channel's repository was told there was
    /// nothing to clone — of a repository that had commits.
    #[test]
    fn a_repository_with_no_clone_tag_still_reports_where_to_clone_from() {
        let event = serde_json::json!({
            "pubkey": OTHER_PK,
            "tags": [["d", "bee-garden"], ["buzz-channel", CHANNEL]],
        });
        let compact = compact_repo(&event, None, RELAY, None).expect("projection");
        assert_eq!(
            compact["clone"],
            serde_json::json!(format!("{RELAY}/git/{OTHER_PK}/bee-garden"))
        );
    }

    /// Anyone can announce a repository, and `git clone` runs commands named
    /// in its URL (`--upload-pack=`, `ext::`), so the announced tag is never
    /// what gets cloned.
    #[test]
    fn an_announced_clone_url_is_ignored() {
        let event = serde_json::json!({
            "pubkey": OTHER_PK,
            "tags": [["d", "mirror"], ["clone", "--upload-pack=touch /tmp/pwned"]],
        });
        let compact = compact_repo(&event, None, RELAY, None).expect("projection");
        assert_eq!(
            compact["clone"],
            serde_json::json!(format!("{RELAY}/git/{OTHER_PK}/mirror"))
        );
    }

    /// A pubkey that cannot address a relay-hosted repository yields no URL.
    #[test]
    fn a_malformed_owner_produces_no_derived_url() {
        assert!(relay_clone_url(RELAY, "not-a-pubkey", "repo").is_none());
    }

    /// `repos list` prints the coordinate and nothing else carries the owner,
    /// so handing it straight back to `clone` or `state` has to work — a bare
    /// id defaults the lookup to the caller and misses everyone else's repos.
    #[test]
    fn a_coordinate_supplies_the_owner_a_bare_id_lacks() {
        assert_eq!(
            parse_repo_ref(&format!("30617:{OTHER_PK}:bee-garden")),
            ("bee-garden".to_string(), Some(OTHER_PK.to_string()))
        );
        assert_eq!(
            parse_repo_ref("bee-garden"),
            ("bee-garden".to_string(), None)
        );
        // Not a repository coordinate: leave it alone rather than shredding it.
        assert_eq!(
            parse_repo_ref("30023:pubkey:article"),
            ("30023:pubkey:article".to_string(), None)
        );
    }

    /// `checkout` is what tells an agent whether to clone or read what is
    /// already on disk, so it must reflect the filesystem, not the relay.
    #[test]
    fn compact_projection_reports_an_existing_checkout() {
        let root = tempfile::tempdir().expect("temp root");
        let git = root.path().join("bee-garden").join(".git");
        std::fs::create_dir_all(&git).expect("fake checkout");
        std::fs::write(
            git.join("config"),
            format!("[remote \"origin\"]\n\turl = {RELAY}/git/{OTHER_PK}/bee-garden\n"),
        )
        .expect("fake origin");
        let event = serde_json::json!({
            "pubkey": OTHER_PK,
            "tags": [
                ["d", "bee-garden"],
                ["clone", "http://127.0.0.1:3000/git/owner/bee-garden"],
            ],
        });

        let cloned = compact_repo(&event, Some(root.path()), RELAY, None).expect("projection");
        assert!(
            cloned["checkout"]
                .as_str()
                .is_some_and(|path| path.ends_with("bee-garden")),
            "an existing checkout must be reported: {cloned}"
        );

        let absent = serde_json::json!({
            "pubkey": OTHER_PK,
            "tags": [["d", "not-cloned"]],
        });
        let absent = compact_repo(&absent, Some(root.path()), RELAY, None).expect("projection");
        assert!(
            absent["checkout"].is_null(),
            "a repository with no checkout must report null"
        );
    }
    // ── repos state ───────────────────────────────────────────────────────────

    #[test]
    fn repo_state_flattens_refs_and_head() {
        let keys = Keys::generate();
        let event = EventBuilder::new(Kind::Custom(30618), "")
            .tags(vec![
                Tag::parse(["d", "bee-garden"]).unwrap(),
                Tag::parse(["HEAD", "ref: refs/heads/main"]).unwrap(),
                Tag::parse(["refs/heads/main", "a".repeat(40).as_str()]).unwrap(),
                Tag::parse(["refs/tags/v1", "b".repeat(40).as_str()]).unwrap(),
            ])
            .sign_with_keys(&keys)
            .expect("sign state");

        let json = super::repo_state_json(&event);
        assert_eq!(json["head"], serde_json::json!("ref: refs/heads/main"));
        assert_eq!(
            json["refs"]["refs/heads/main"],
            serde_json::json!("a".repeat(40))
        );
        assert_eq!(
            json["refs"]["refs/tags/v1"],
            serde_json::json!("b".repeat(40))
        );
        // The d tag identifies the repository; it is not a ref.
        assert!(json["refs"].get("d").is_none());
    }

    /// A repository with no pushes yet publishes a state event with no refs.
    /// That is "nothing to compare", not an error.
    #[test]
    fn repo_state_survives_an_empty_repository() {
        let keys = Keys::generate();
        let event = EventBuilder::new(Kind::Custom(30618), "")
            .tags(vec![Tag::parse(["d", "empty"]).unwrap()])
            .sign_with_keys(&keys)
            .expect("sign state");
        let json = super::repo_state_json(&event);
        assert!(json["head"].is_null());
        assert_eq!(json["refs"], serde_json::json!({}));
    }
}
