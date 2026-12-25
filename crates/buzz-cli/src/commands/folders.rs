//! LOCAL DIVERGENCE (sumit-m/buzz): `buzz folders list --channel <uuid>`, the
//! Folders bound to a channel. A Folder is a shared directory on the agents'
//! server, not a relay object: the server lists them in a file
//! (`BUZZ_FOLDERS`, JSON `{"folders": [{community, name, channel}]}`) and keeps
//! them under a root (`BUZZ_FOLDERS_ROOT`) as `<root>/<community>/<name>`,
//! the community being the relay's host. Local: no relay connection. Without
//! `BUZZ_FOLDERS` there are none. `buzz folders link <path>` gives the
//! `buzz://` link of a Folder or of anything inside one.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::CliError;

const DEFAULT_ROOT: &str = "/srv/buzz-folders";

/// The web client's Files page, which opens these links (buzz-web,
/// `plugins/files/page.ts`).
pub(super) const FILES_PAGE: &str = "buzz://plugin?id=buzz-web.files&page=files";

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
    pub link: String,
}

/// A value in such a link.
pub(super) fn encoded(text: &str) -> String {
    url::form_urlencoded::byte_serialize(text.as_bytes())
        .collect::<String>()
        .replace('+', "%20")
}

/// The Files page's address for the Folder and, inside it, a directory (`path`,
/// ending in `/`) or a file.
fn link_to(folder: &str, inside: Option<(&str, String)>) -> String {
    let mut link = format!("{FILES_PAGE}&route.folder={}", encoded(folder));
    if let Some((key, path)) = inside {
        link.push_str(&format!("&route.{key}={}", encoded(&path)));
    }
    link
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

/// What Files leaves out: names starting with a dot, but for the directory
/// that holds a Folder's skills (buzz-web, `plugins/files/paths.ts`).
fn is_hidden(name: &str) -> bool {
    name.starts_with('.') && name != ".agents"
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
            link: link_to(&f.name, None),
            name: f.name,
        })
        .collect();
    found.sort_by(|a, b| a.name.cmp(&b.name));
    found.dedup_by(|a, b| a.name == b.name);
    Ok(found)
}

/// The link of `target`, a Folder of this community or something inside one.
/// Both are resolved first, so a symlink out of the Folder is refused.
fn link_in(registry: &str, relay: &str, root: &Path, target: &Path) -> Result<String, CliError> {
    let outside = || {
        CliError::Usage(format!(
            "`{}` is not in a Folder; `buzz folders list` gives their paths",
            target.display()
        ))
    };
    let registry = serde_json::from_str::<Registry>(registry)
        .map_err(|e| CliError::Other(format!("the Folders list is not readable: {e}")))?;
    let community = community_of(relay).ok_or_else(outside)?;
    let found = target
        .canonicalize()
        .map_err(|e| CliError::Usage(format!("`{}`: {e}", target.display())))?;
    let home = root
        .join(&community)
        .canonicalize()
        .map_err(|_| outside())?;
    let inside = found.strip_prefix(&home).map_err(|_| outside())?;
    let parts = inside
        .iter()
        .map(|part| part.to_str())
        .collect::<Option<Vec<_>>>()
        .ok_or_else(|| CliError::Usage("the path is not valid UTF-8".into()))?;
    let (name, rest) = parts.split_first().ok_or_else(outside)?;
    if !plain(name)
        || !registry
            .folders
            .iter()
            .any(|f| f.community == community && f.name == *name)
    {
        return Err(outside());
    }
    if let Some(hidden) = rest.iter().find(|part| is_hidden(part)) {
        return Err(CliError::Usage(format!(
            "Buzz does not show `{hidden}` in Files, so it has no link"
        )));
    }
    let path = rest.join("/");
    Ok(link_to(
        name,
        match (path.is_empty(), found.is_dir()) {
            (true, _) => None,
            (false, true) => Some(("path", format!("{path}/"))),
            (false, false) => Some(("file", path)),
        },
    ))
}

fn folders_root() -> PathBuf {
    std::env::var_os("BUZZ_FOLDERS_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_ROOT))
}

/// The server's list of Folders; `None` when it keeps none.
fn read_registry() -> Result<Option<String>, CliError> {
    let Some(path) = std::env::var_os("BUZZ_FOLDERS") else {
        return Ok(None);
    };
    match std::fs::read_to_string(&path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(CliError::Other(format!(
            "reading the Folders list {}: {e}",
            Path::new(&path).display()
        ))),
    }
}

/// `buzz folders list --channel <uuid>`: a JSON array of `{name, path, link}`.
pub fn cmd_list(channel: &str, relay: Option<&str>) -> Result<(), CliError> {
    uuid::Uuid::parse_str(channel).map_err(|_| {
        CliError::Usage(format!("--channel must be a channel UUID, not `{channel}`"))
    })?;
    let folders = match (read_registry()?, relay) {
        (Some(registry), Some(relay)) => list_in(&registry, relay, &folders_root(), channel)
            .map_err(|e| CliError::Other(format!("the Folders list is not readable: {e}")))?,
        _ => Vec::new(),
    };
    println!(
        "{}",
        serde_json::to_string(&folders).map_err(|e| CliError::Other(e.to_string()))?
    );
    Ok(())
}

/// `buzz folders link <path>`: `{link}`.
pub fn cmd_link(target: &Path, relay: Option<&str>) -> Result<(), CliError> {
    let (Some(registry), Some(relay)) = (read_registry()?, relay) else {
        return Err(CliError::Other("this server has no Folders".into()));
    };
    let link = link_in(&registry, relay, &folders_root(), target)?;
    println!("{}", serde_json::json!({ "link": link }));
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
                    link: format!("{FILES_PAGE}&route.folder=art"),
                },
                Folder {
                    name: "data".into(),
                    path: root.join("buzz.example.org/data"),
                    link: format!("{FILES_PAGE}&route.folder=data"),
                },
            ]
        );
        assert!(list_in("not json", "wss://buzz.example.org", root, CHANNEL).is_err());
        assert_eq!(
            community_of("localhost:8443"),
            Some("localhost:8443".into())
        );
    }

    #[test]
    fn links_only_what_is_shown_inside_a_folder() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("buzz.example.org");
        let art = home.join("art");
        std::fs::create_dir_all(art.join("a & b")).unwrap();
        std::fs::create_dir_all(art.join(".agents/skills/titles")).unwrap();
        std::fs::create_dir_all(home.join("unlisted")).unwrap();
        for file in [
            "a & b/50% + (final) é.png",
            ".agents/skills/titles/SKILL.md",
            ".hidden",
        ] {
            std::fs::write(art.join(file), "").unwrap();
        }
        std::fs::write(root.path().join("secret"), "").unwrap();
        std::os::unix::fs::symlink(root.path().join("secret"), art.join("out")).unwrap();
        let registry = format!(
            r#"{{"folders":[{{"community":"buzz.example.org","name":"art","channel":"{CHANNEL}"}}]}}"#
        );
        let link = |path: PathBuf| {
            link_in(&registry, "wss://buzz.example.org", root.path(), &path)
                .ok()
                .map(|link| link.replace(FILES_PAGE, ""))
        };
        assert_eq!(link(art.clone()).unwrap(), "&route.folder=art");
        assert_eq!(
            link(art.join("a & b")).unwrap(),
            "&route.folder=art&route.path=a%20%26%20b%2F"
        );
        assert_eq!(
            link(art.join("a & b/50% + (final) é.png")).unwrap(),
            "&route.folder=art&route.file=a%20%26%20b%2F50%25%20%2B%20%28final%29%20%C3%A9.png"
        );
        assert_eq!(
            link(art.join(".agents/skills/titles/SKILL.md")).unwrap(),
            "&route.folder=art&route.file=.agents%2Fskills%2Ftitles%2FSKILL.md"
        );
        for refused in [
            art.join(".hidden"),
            art.join("out"),
            art.join("missing.png"),
            home.join("unlisted"),
            home.clone(),
        ] {
            assert_eq!(link(refused), None);
        }
    }
}
