//! A repository's or a Folder's chat, opened beside its page in the web
//! client's Files.
//!
//! LOCAL DIVERGENCE. The Files page has a chat pane: a member asks an agent
//! about what they have open, in one thread of the bound channel, shown alone
//! so it reads as a DM. Its messages carry a marker ([`CHAT_TAGS`]) naming
//! the repository or the Folder, and what is in view as `buzz-repo-*` or
//! `buzz-folder-*` tags beside it.
//!
//! Three things follow from the marker, whatever the operator's session
//! policy:
//!
//! - The thread is its own session ([`claims`], read by
//!   [`crate::scope::SessionScope::derive_routed`]). The pane shows that
//!   thread and nothing else, so the agent's memory should be that thread's
//!   too, not the channel's. A top-level message whose session is a thread
//!   also gets the "answer in a new thread under that message" line, which is
//!   what keeps the first answer inside the pane.
//! - The session is told, once at its birth, what the tags mean ([`section`]).
//! - Controls that name a channel and not a thread (Stop, a model switch)
//!   keep meaning the channel's own session: a chat's session is not one of
//!   the scopes they choose between. A channel Stop reaches a chat's turn
//!   only when nothing of the channel's own runs, since the app names the
//!   channel until it knows a turn's thread. A Stop that names the chat's
//!   thread reaches the chat's turn.
//!
//! A reply typed into that thread from the channel's own view has no marker,
//! so the thread's root is remembered when a marked message is seen. After a
//! restart nothing is remembered until the next marked message arrives: an
//! unmarked reply before then goes to the channel's session, with the thread's
//! messages as its context.

use std::collections::{HashSet, VecDeque};
use std::sync::{Mutex, OnceLock};

use nostr::Event;

use crate::scope::SessionScope;

/// Mark a message as a chat's: a repository's, valued with its address, or a
/// Folder's, valued with its name. Nothing here reads the value.
pub(crate) const CHAT_TAGS: [&str; 2] = ["buzz-repo-chat", "buzz-folder-chat"];

/// One id per chat ever seen by this process; far more than run at once.
const REMEMBERED: usize = 1024;

#[derive(Default)]
struct Roots {
    known: HashSet<String>,
    order: VecDeque<String>,
}

fn roots() -> &'static Mutex<Roots> {
    static ROOTS: OnceLock<Mutex<Roots>> = OnceLock::new();
    ROOTS.get_or_init(Mutex::default)
}

fn remember(root: &str) {
    let mut roots = roots()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if !roots.known.insert(root.to_string()) {
        return;
    }
    roots.order.push_back(root.to_string());
    if roots.order.len() > REMEMBERED {
        if let Some(oldest) = roots.order.pop_front() {
            roots.known.remove(&oldest);
        }
    }
}

/// Whether `root` is a chat's thread.
pub(crate) fn is_chat_root(root: &str) -> bool {
    roots()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .known
        .contains(root)
}

/// Whether `event`, in the thread rooted at `root`, belongs to a chat: it
/// carries a marker, or an earlier message of its thread did.
pub(crate) fn claims(event: &Event, root: &str) -> bool {
    let tagged = event.tags.iter().any(|tag| {
        tag.as_slice()
            .first()
            .is_some_and(|name| CHAT_TAGS.contains(&name.as_str()))
    });
    if tagged {
        remember(root);
    }
    tagged || is_chat_root(root)
}

/// A chat's root as a tagged message leaves it, for tests elsewhere.
#[cfg(test)]
pub(crate) fn remember_for_test(root: &str) {
    remember(root);
}

/// Whether `scope` is a chat's thread.
pub(crate) fn is_chat(scope: &SessionScope) -> bool {
    scope.root_event_id().is_some_and(is_chat_root)
}

/// The `<files-chat>` section, a constant: nothing relay-authored
/// reaches the system prompt.
pub(crate) fn section() -> String {
    crate::prompt_framing::semantic_section("files-chat", include_str!("files_chat.md").trim_end())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scope::SessionPolicy;
    use nostr::{EventBuilder, Keys, Kind, Tag};
    use uuid::Uuid;

    fn message(tags: Vec<Vec<&str>>) -> Event {
        let tags = tags.into_iter().map(|tag| Tag::parse(tag).expect("tag"));
        EventBuilder::new(Kind::Custom(9), "hello")
            .tags(tags)
            .sign_with_keys(&Keys::generate())
            .expect("sign")
    }

    #[test]
    fn a_chat_is_its_own_session_under_the_channel_policy() {
        let channel = Uuid::new_v4();
        let derive =
            |event: &Event| SessionScope::derive(SessionPolicy::Channel, channel, false, event);

        // An ordinary channel message keeps the channel's session.
        let plain = message(vec![vec!["h", "c"]]);
        assert_eq!(
            derive(&plain),
            SessionScope::Conversation {
                channel_id: channel
            }
        );

        // The chat's first question opens a thread session rooted at itself.
        let opener = message(vec![vec![CHAT_TAGS[0], "30617:owner:repo"]]);
        let root = opener.id.to_hex();
        let scope = derive(&opener);
        assert_eq!(
            scope,
            SessionScope::Thread {
                channel_id: channel,
                root_event_id: root.clone()
            }
        );
        assert!(is_chat(&scope));

        // A reply in that thread without the tag, as one typed in the
        // channel's own view, joins it.
        let reply = message(vec![
            vec!["e", &root, "", "root"],
            vec!["e", &root, "", "reply"],
        ]);
        assert_eq!(derive(&reply), scope);

        // A Folder's chat is one too.
        let folder = message(vec![vec![CHAT_TAGS[1], "designs"]]);
        assert!(is_chat(&derive(&folder)));

        // A DM stays one conversation whatever it carries.
        assert_eq!(
            SessionScope::derive(SessionPolicy::Channel, channel, true, &opener),
            SessionScope::Conversation {
                channel_id: channel
            }
        );
    }
}
