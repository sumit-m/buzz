//! LOCAL DIVERGENCE (sumit-m/buzz): `buzz repos ls` and `buzz repos cat`, a
//! repository's files without a checkout. They ask the web client's file
//! server beside the relay (buzz-web, `server/files`), which hands the
//! caller's proof to the relay, so the relay decides who may read.

use std::collections::BTreeMap;
use std::io::Write;

use serde::Deserialize;

use super::local::parse_repo_ref;
use super::*;
use crate::commands::folders::encoded;

/// Which repository, and at which branch or tag.
#[derive(clap::Args)]
pub struct RepoFilesArgs {
    /// Repository identifier (d-tag), or the coordinate `repos list` printed
    #[arg(long)]
    id: String,
    /// Owner pubkey (64-char hex), when several repositories have this id
    #[arg(long)]
    owner: Option<String>,
    /// Branch or tag. Defaults to the default branch.
    #[arg(long = "ref")]
    git_ref: Option<String>,
}

#[derive(Deserialize)]
struct Snapshot {
    files: Vec<File>,
    file: Option<Content>,
}

#[derive(Deserialize)]
struct File {
    hash: String,
    path: String,
    size: u64,
}

#[derive(Deserialize)]
struct Content {
    /// Missing for a file that is large or isn't text.
    content: Option<String>,
}

struct Repository {
    owner: String,
    id: String,
}

impl Repository {
    async fn find(client: &BuzzClient, args: &RepoFilesArgs) -> Result<Self, CliError> {
        let (id, coordinate_owner) = parse_repo_ref(&args.id);
        validate_repo_id(&id)?;
        if let Some(owner) = args.owner.clone().or(coordinate_owner) {
            crate::validate::validate_hex64(&owner)?;
            return Ok(Self {
                owner: owner.to_lowercase(),
                id,
            });
        }
        let filter = serde_json::json!({ "kinds": [KIND_GIT_REPO_ANNOUNCEMENT], "#d": [id] });
        let owners = parse_events(&client.query(&filter).await?)?
            .iter()
            .map(|event| event.pubkey.to_hex())
            .collect();
        let owner = one_owner(owners, &client.public_key().to_hex(), &id)?;
        Ok(Self { owner, id })
    }

    /// The file server's answer to `route`, asked with a proof for this
    /// repository's git address, which is what the relay checks.
    async fn read(
        &self,
        client: &BuzzClient,
        route: &str,
        query: &[(&str, &str)],
    ) -> Result<bytes::Bytes, CliError> {
        let Self { owner, id } = self;
        let mut path = format!("/buzz-files/{route}?owner={owner}&dtag={}", encoded(id));
        for (name, value) in query {
            path.push_str(&format!("&{name}={}", encoded(value)));
        }
        client
            .get_repository_files(&path, &format!("/git/{owner}/{id}.git"))
            .await
    }

    async fn snapshot(
        &self,
        client: &BuzzClient,
        git_ref: Option<&str>,
        path: Option<&str>,
    ) -> Result<Snapshot, CliError> {
        let query: Vec<(&str, &str)> = [("ref", git_ref), ("path", path)]
            .into_iter()
            .filter_map(|(name, value)| Some((name, value?)))
            .collect();
        serde_json::from_slice(&self.read(client, "snapshot", &query).await?)
            .map_err(|e| CliError::Protocol(format!("the file server's answer is unreadable: {e}")))
    }
}

/// The caller's own repository of this id, else the only one there is.
fn one_owner(mut owners: Vec<String>, me: &str, id: &str) -> Result<String, CliError> {
    owners.sort();
    owners.dedup();
    if owners.iter().any(|owner| owner == me) {
        return Ok(me.to_string());
    }
    match owners.as_slice() {
        [owner] => Ok(owner.clone()),
        [] => Err(CliError::NotFound(format!(
            "no repository {id:?} here, or you are not in its channel"
        ))),
        _ => Err(CliError::Usage(format!(
            "several repositories are named {id:?}; pass --owner with one of: {}",
            owners.join(", ")
        ))),
    }
}

/// The files and folders directly in `folder` (the top one when empty),
/// folders first and ending in `/`.
fn entries_in(files: &[File], folder: &str) -> Vec<serde_json::Value> {
    let prefix = match folder.trim_matches('/') {
        "" => String::new(),
        folder => format!("{folder}/"),
    };
    let mut folders = BTreeMap::new();
    let mut here = BTreeMap::new();
    for file in files {
        let Some(rest) = file.path.strip_prefix(&prefix) else {
            continue;
        };
        match rest.split_once('/') {
            Some((name, _)) => *folders.entry(format!("{prefix}{name}/")).or_insert(0) += 1,
            None => {
                here.insert(&file.path, file.size);
            }
        }
    }
    folders
        .iter()
        .map(|(path, files)| serde_json::json!({ "path": path, "files": files }))
        .chain(
            here.iter()
                .map(|(path, size)| serde_json::json!({ "path": path, "size": size })),
        )
        .collect()
}

pub async fn cmd_ls(
    client: &BuzzClient,
    args: &RepoFilesArgs,
    folder: Option<&str>,
) -> Result<(), CliError> {
    let repository = Repository::find(client, args).await?;
    let snapshot = repository
        .snapshot(client, args.git_ref.as_deref(), None)
        .await?;
    let folder = folder.unwrap_or_default();
    let entries = entries_in(&snapshot.files, folder);
    if entries.is_empty() && !folder.trim_matches('/').is_empty() {
        return Err(CliError::NotFound(format!(
            "there is no folder {folder:?} in this repository"
        )));
    }
    println!("{}", serde_json::Value::from(entries));
    Ok(())
}

pub async fn cmd_cat(
    client: &BuzzClient,
    args: &RepoFilesArgs,
    path: &str,
) -> Result<(), CliError> {
    let path = path.trim_start_matches('/');
    let repository = Repository::find(client, args).await?;
    let snapshot = repository
        .snapshot(client, args.git_ref.as_deref(), Some(path))
        .await?;
    let bytes = match snapshot.file.and_then(|file| file.content) {
        Some(text) => text.into(),
        None => {
            let file = snapshot
                .files
                .iter()
                .find(|file| file.path == path)
                .ok_or_else(|| {
                    CliError::NotFound(format!("there is no file {path:?} in this repository"))
                })?;
            repository
                .read(client, "blob", &[("oid", &file.hash)])
                .await?
        }
    };
    std::io::stdout()
        .write_all(&bytes)
        .map_err(|e| CliError::Other(format!("could not write the file out: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(path: &str) -> File {
        File {
            hash: String::new(),
            path: path.into(),
            size: 7,
        }
    }

    #[test]
    fn ls_shows_one_level_with_folders_first() {
        let files = [
            file("README.md"),
            file("docs/a.md"),
            file("docs/img/b.png"),
            file("docs2/c.md"),
        ];
        assert_eq!(
            serde_json::Value::from(entries_in(&files, "")),
            serde_json::json!([
                { "path": "docs/", "files": 2 },
                { "path": "docs2/", "files": 1 },
                { "path": "README.md", "size": 7 },
            ])
        );
        assert_eq!(
            serde_json::Value::from(entries_in(&files, "/docs/")),
            serde_json::json!([
                { "path": "docs/img/", "files": 1 },
                { "path": "docs/a.md", "size": 7 },
            ])
        );
    }

    #[test]
    fn an_id_alone_means_your_own_repository_or_the_only_one() {
        let owners = |names: &[&str]| names.iter().map(|name| name.to_string()).collect();
        assert_eq!(one_owner(owners(&["a", "me"]), "me", "x").unwrap(), "me");
        assert_eq!(one_owner(owners(&["a", "a"]), "me", "x").unwrap(), "a");
        assert!(matches!(
            one_owner(owners(&["a", "b"]), "me", "x"),
            Err(CliError::Usage(_))
        ));
        assert!(matches!(
            one_owner(owners(&[]), "me", "x"),
            Err(CliError::NotFound(_))
        ));
    }
}
