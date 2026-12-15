//! LOCAL DIVERGENCE (sumit-m/buzz): `buzz folders list --channel <uuid>`, the
//! Folders bound to a channel. A Folder is a shared directory on the agents'
//! server, not a relay object: the server lists them in a file
//! (`BUZZ_FOLDERS`, JSON `{"folders": [{community, name, channel}]}`) and keeps
//! them under a root (`BUZZ_FOLDERS_ROOT`) as `<root>/<community>/<name>`,
//! the community being the relay's host. Local: no relay connection. Without
//! `BUZZ_FOLDERS` there are none.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::CliError;

const DEFAULT_ROOT: &str = "/srv/buzz-folders";

#[derive(Deserialize)]
struct Registry {
    folders: Vec<Entry>,
}

#[derive(Deserialize)]
struct Entry {
    community: String,
    name: String,
    channel: String,
}

#[derive(Debug, Serialize, PartialEq)]
pub struct Folder {
    pub name: String,
    pub path: PathBuf,
}

/// The relay URL's host (with its port), lowercase: the community's name on
/// disk. A bare host counts as one.
fn community_of(relay: &str) -> Option<String> {
    let rest = relay.split_once("://").map_or(relay, |(_, rest)| rest);
    let host = rest.split(['/', '?']).next()?;
    (!host.is_empty()).then(|| host.to_lowercase())
}

/// A Folder name the server would make: no path tricks reach the output.
fn plain(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

/// The channel's Folders in this community, by name. An unparsable list is
/// an error, not an empty one.
fn list_in(
    registry: &str,
    relay: &str,
    root: &Path,
    channel: &str,
) -> Result<Vec<Folder>, serde_json::Error> {
    let registry = serde_json::from_str::<Registry>(registry)?;
    let Some(community) = community_of(relay) else {
        return Ok(Vec::new());
    };
    let mut found: Vec<Folder> = registry
        .folders
        .into_iter()
        .filter(|f| {
            f.community == community && f.channel.eq_ignore_ascii_case(channel) && plain(&f.name)
        })
        .map(|f| Folder {
            path: root.join(&community).join(&f.name),
            name: f.name,
        })
        .collect();
    found.sort_by(|a, b| a.name.cmp(&b.name));
    found.dedup_by(|a, b| a.name == b.name);
    Ok(found)
}

/// `buzz folders list --channel <uuid>`: a JSON array of `{name, path}`.
pub fn cmd_list(channel: &str, relay: Option<&str>) -> Result<(), CliError> {
    uuid::Uuid::parse_str(channel).map_err(|_| {
        CliError::Usage(format!("--channel must be a channel UUID, not `{channel}`"))
    })?;
    let folders = match (std::env::var_os("BUZZ_FOLDERS"), relay) {
        (Some(registry), Some(relay)) => {
            let root = std::env::var_os("BUZZ_FOLDERS_ROOT")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(DEFAULT_ROOT));
            match std::fs::read_to_string(&registry) {
                Ok(text) => list_in(&text, relay, &root, channel).map_err(|e| {
                    CliError::Other(format!(
                        "the Folders list {} is not readable: {e}",
                        Path::new(&registry).display()
                    ))
                })?,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
                Err(e) => {
                    return Err(CliError::Other(format!(
                        "reading the Folders list {}: {e}",
                        Path::new(&registry).display()
                    )))
                }
            }
        }
        _ => Vec::new(),
    };
    println!(
        "{}",
        serde_json::to_string(&folders).map_err(|e| CliError::Other(e.to_string()))?
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHANNEL: &str = "11111111-1111-1111-1111-111111111111";

    #[test]
    fn lists_only_the_channel_folders_in_this_community() {
        let registry = format!(
            r#"{{"folders":[
              {{"community":"buzz.example.org","name":"data","channel":"{CHANNEL}"}},
              {{"community":"buzz.example.org","name":"art","channel":"{CHANNEL}"}},
              {{"community":"buzz.example.org","name":"other","channel":"22222222-2222-2222-2222-222222222222"}},
              {{"community":"elsewhere.example","name":"theirs","channel":"{CHANNEL}"}},
              {{"community":"buzz.example.org","name":"../escape","channel":"{CHANNEL}"}}
            ]}}"#
        );
        let root = Path::new("/srv/buzz-folders");
        let found = list_in(&registry, "wss://Buzz.Example.org/", root, CHANNEL).unwrap();
        assert_eq!(
            found,
            vec![
                Folder {
                    name: "art".into(),
                    path: root.join("buzz.example.org/art"),
                },
                Folder {
                    name: "data".into(),
                    path: root.join("buzz.example.org/data"),
                },
            ]
        );
        assert!(list_in("not json", "wss://buzz.example.org", root, CHANNEL).is_err());
        assert_eq!(
            community_of("localhost:8443"),
            Some("localhost:8443".into())
        );
    }
}
