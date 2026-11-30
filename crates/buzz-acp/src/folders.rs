//! Folders bound to the turn's channel: shared, unversioned directories a
//! host lists in a registry (`BUZZ_FOLDERS`, JSON `{"folders": [{community,
//! name, channel}]}`) under a root (`BUZZ_FOLDERS_ROOT`), as
//! `<root>/<community>/<name>`. The community is the relay's host. Without
//! `BUZZ_FOLDERS` there are none.

use std::path::Path;

use serde::Deserialize;
use uuid::Uuid;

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

/// The relay URL's host (with its port), lowercase.
fn community_of(relay: &str) -> Option<String> {
    let rest = relay
        .strip_prefix("wss://")
        .or_else(|| relay.strip_prefix("ws://"))?;
    let host = rest.split(['/', '?']).next()?;
    (!host.is_empty()).then(|| host.to_lowercase())
}

fn plain(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

/// `Folders: #channel · name = path; …` for the channel's Folders, sorted by
/// name; `None` when it has none.
fn render(
    registry: &str,
    relay: &str,
    root: &Path,
    channel_id: Uuid,
    channel_name: Option<&str>,
) -> Option<String> {
    let registry: Registry = serde_json::from_str(registry).ok()?;
    let community = community_of(relay)?;
    let channel = channel_id.to_string();
    let label = channel_name
        .map(|name| name.trim_start_matches('#').replace(['\n', '\r', ';', '='], " "))
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| channel.clone());
    let mut names: Vec<&str> = registry
        .folders
        .iter()
        .filter(|f| f.community == community && f.channel == channel && plain(&f.name))
        .map(|f| f.name.as_str())
        .collect();
    names.sort_unstable();
    names.dedup();
    if names.is_empty() {
        return None;
    }
    let listed: Vec<String> = names
        .iter()
        .map(|name| {
            format!(
                "#{label} · {name} = {}",
                root.join(&community).join(name).display()
            )
        })
        .collect();
    Some(format!("Folders: {}", listed.join("; ")))
}

/// The line for this turn's channel, from the environment buzz-agents sets.
pub fn context_line(channel_id: Uuid, channel_name: Option<&str>) -> Option<String> {
    let registry = std::env::var_os("BUZZ_FOLDERS")?;
    let text = std::fs::read_to_string(registry).ok()?;
    let relay = std::env::var("BUZZ_RELAY_URL").ok()?;
    let root = std::env::var_os("BUZZ_FOLDERS_ROOT").unwrap_or_else(|| "/srv/buzz-folders".into());
    render(&text, &relay, Path::new(&root), channel_id, channel_name)
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHANNEL: &str = "11111111-1111-1111-1111-111111111111";

    fn registry() -> String {
        format!(
            r#"{{"folders": [
                {{"community": "buzz.example.org", "name": "exports", "channel": "{CHANNEL}"}},
                {{"community": "buzz.example.org", "name": "data", "channel": "{CHANNEL}"}},
                {{"community": "buzz.example.org", "name": "other", "channel": "22222222-2222-2222-2222-222222222222"}},
                {{"community": "elsewhere.org", "name": "theirs", "channel": "{CHANNEL}"}}
            ]}}"#
        )
    }

    #[test]
    fn lists_this_channels_folders_channel_first() {
        let line = render(
            &registry(),
            "wss://buzz.example.org",
            Path::new("/srv/buzz-folders"),
            CHANNEL.parse().unwrap(),
            Some("research"),
        )
        .unwrap();
        assert_eq!(
            line,
            "Folders: #research · data = /srv/buzz-folders/buzz.example.org/data; \
             #research · exports = /srv/buzz-folders/buzz.example.org/exports"
        );
    }

    #[test]
    fn a_channel_without_folders_gets_no_line() {
        assert!(render(
            &registry(),
            "wss://buzz.example.org",
            Path::new("/srv/buzz-folders"),
            Uuid::nil(),
            Some("general"),
        )
        .is_none());
    }
}
