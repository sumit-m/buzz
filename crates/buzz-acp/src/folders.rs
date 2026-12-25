//! Folders bound to the session's channel: shared, unversioned directories a
//! host lists in a registry (`BUZZ_FOLDERS`, JSON `{"folders": [{community,
//! name, channel}]}`) under a root (`BUZZ_FOLDERS_ROOT`), as
//! `<root>/<community>/<name>`. The community is the relay's host. Without
//! `BUZZ_FOLDERS` there are none.
//!
//! LOCAL DIVERGENCE. As with repositories (`repos_probe.rs`), a new channel
//! session whose channel has Folders gets a constant section saying so and
//! naming `buzz folders list`, which returns them; no names are listed, so
//! nothing goes stale and nothing per-turn is repeated.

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

/// Whether the channel has a Folder in this community.
fn has_folders(registry: &str, relay: &str, channel_id: Uuid) -> bool {
    let Ok(registry) = serde_json::from_str::<Registry>(registry) else {
        return false;
    };
    let Some(community) = community_of(relay) else {
        return false;
    };
    let channel = channel_id.to_string();
    registry
        .folders
        .iter()
        .any(|f| f.community == community && f.channel == channel && plain(&f.name))
}

/// Whether the channel has Folders, from the environment buzz-agents sets.
/// A local file read: it can't delay a reply.
pub(crate) fn channel_has_folders(channel_id: Uuid) -> bool {
    let (Some(registry), Ok(relay)) = (
        std::env::var_os("BUZZ_FOLDERS"),
        std::env::var("BUZZ_RELAY_URL"),
    ) else {
        return false;
    };
    std::fs::read_to_string(registry).is_ok_and(|text| has_folders(&text, &relay, channel_id))
}

/// The section for a channel that has Folders: when to look, and the
/// command that names them. A constant but for the channel id.
pub(crate) fn folders_section(channel_id: Uuid) -> String {
    let section = format!(
        "This channel has Folders bound to it. When saving, reading or looking for files \
         for this channel, or concluding that a file isn't here, look in them.\n\n\
         `buzz --format compact folders list --channel {channel_id}` names them and gives \
         each one's path. Use the paths it prints; don't guess them.\n\n\
         The first time you touch a Folder in this session, read its root AGENTS.md if it has \
         one. AGENTS.md is that Folder's own instructions to you — follow them. It may also \
         index procedures kept under `.agents/skills/`."
    );
    crate::prompt_framing::semantic_section("folders", &section)
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHANNEL: &str = "11111111-1111-1111-1111-111111111111";

    fn registry() -> String {
        format!(
            r#"{{"folders": [
                {{"community": "buzz.example.org", "name": "data", "channel": "{CHANNEL}"}},
                {{"community": "buzz.example.org", "name": "other", "channel": "22222222-2222-2222-2222-222222222222"}},
                {{"community": "elsewhere.org", "name": "theirs", "channel": "33333333-3333-3333-3333-333333333333"}}
            ]}}"#
        )
    }

    #[test]
    fn only_a_channel_with_folders_here_has_them() {
        let here = "wss://buzz.example.org";
        assert!(has_folders(&registry(), here, CHANNEL.parse().unwrap()));
        assert!(!has_folders(&registry(), here, Uuid::nil()));
        let theirs = "33333333-3333-3333-3333-333333333333".parse().unwrap();
        assert!(!has_folders(&registry(), here, theirs));
        assert!(!has_folders("not json", here, CHANNEL.parse().unwrap()));
    }

    #[test]
    fn the_section_names_the_command_for_this_channel() {
        let section = folders_section(CHANNEL.parse().unwrap());
        assert!(section.starts_with("<folders>"));
        assert!(section.contains(&format!("folders list --channel {CHANNEL}")));
    }
}
