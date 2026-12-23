//! LOCAL DIVERGENCE (sumit-m/buzz): comments in a private repository's
//! metadata. Used by [`crate::git_visibility`].
//!
//! A comment, approval or assignment on a review or task is an ordinary
//! kind:1 note, so it follows its repository only when it names the
//! repository or something filed there. Every other note stays as public as it
//! was ([`needs_check`]).

use buzz_core::kind::KIND_TEXT_NOTE;
use nostr::Event;

use crate::git_visibility::KINDS;

/// The kind review and task comments are published as.
pub(crate) const COMMENT: i32 = KIND_TEXT_NOTE as i32;

/// Whether a filter or search hit of this kind can be repository metadata.
pub fn may_be_metadata(kind: i32) -> bool {
    KINDS.contains(&kind) || kind == COMMENT
}

/// Whether `event` needs the visibility check: repository metadata, or a note
/// that names a repository or another event. A note that only replies to notes
/// passes the check itself, for everyone.
pub fn needs_check(event: &Event) -> bool {
    let kind = i32::from(event.kind.as_u16());
    KINDS.contains(&kind)
        || (kind == COMMENT
            && event
                .tags
                .iter()
                .any(|tag| matches!(tag.as_slice(), [name, ..] if name == "a" || name == "e")))
}

/// Whether the row whose columns `prefix` names is a note [`needs_check`] is
/// true of.
pub(crate) fn note_needs_check_sql(prefix: &str) -> String {
    format!(
        "({prefix}kind = {COMMENT} AND EXISTS (\
           SELECT 1 FROM jsonb_array_elements({prefix}tags) AS named(tag) \
           WHERE named.tag->>0 IN ('a', 'e')))"
    )
}
