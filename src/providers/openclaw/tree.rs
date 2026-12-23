//! Which entries of a session OpenClaw would continue from.
//!
//! Entries form a tree through `id` and `parentId`, as Pi's do, but the last
//! entry is not always the current position: a `leaf` entry moves it, and an
//! entry can be added on the side without moving it. `/new` and `/reset` add a
//! `reset` entry. What comes before that is still in the session, but the model
//! no longer gets it.
//!
//! The rules are those of `scanSessionTranscriptNavigation` in OpenClaw's
//! `src/config/sessions/`, as of 2026.12.18.

use std::collections::{HashMap, HashSet};

use serde_json::Value;

/// The entries that can be a position in the conversation.
const POSITIONS: [&str; 10] = [
    "message",
    "thinking_level_change",
    "model_change",
    "compaction",
    "reset",
    "branch_summary",
    "custom",
    "custom_message",
    "label",
    "session_info",
];

/// What part of a session OpenClaw's model would get.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Live {
    /// The header and the conversation, by their place in the session.
    pub entries: Vec<usize>,
    /// Messages of the same branch from before the last reset.
    pub messages_before_reset: usize,
}

/// Find the live part of a session.
pub(super) fn live_entries(entries: &[Value]) -> Live {
    let mut tree = Tree::default();
    for (n, entry) in entries.iter().enumerate() {
        tree.add(n, entry);
    }
    let path = tree.path();

    // Without a tree there is only one branch. Entries without an ID are in no
    // tree, so nothing tells whether they belong to an abandoned branch.
    let on_path: HashSet<usize> = path.iter().copied().collect();
    let is_live =
        |n: &usize| path.is_empty() || on_path.contains(n) || !tree.parents.contains_key(n);

    let is_reset = |n: &usize| entries[*n]["type"] == "reset";
    let reset = (0..entries.len()).rfind(|n| is_reset(n) && is_live(n));
    // A reset can keep the last messages.
    let start = reset.map(|reset| {
        let kept = entries[reset]["firstKeptEntryId"].as_str();
        let kept = kept.and_then(|id| path.iter().find(|n| entries[**n]["id"] == id));
        kept.map_or(reset, |kept| *kept.min(&reset))
    });

    let mut live = Live::default();
    for (n, entry) in entries.iter().enumerate() {
        let is_header = entry["type"] == "session";
        if is_header || (is_live(&n) && start.is_none_or(|start| n >= start)) {
            live.entries.push(n);
        } else if is_live(&n) && entry["type"] == "message" {
            live.messages_before_reset += 1;
        }
    }
    live
}

/// Follows the position in the conversation from entry to entry. Entries are
/// known by their place in the session.
#[derive(Default)]
struct Tree<'a> {
    by_id: HashMap<&'a str, usize>,
    /// The entry each one follows. A `None` starts a conversation.
    parents: HashMap<usize, Option<usize>>,
    /// The `leaf` entries. They are part of no conversation themselves.
    leaves: HashSet<usize>,
    /// The `leaf` entries that name one OpenClaw doesn't know.
    invalid: HashSet<usize>,
    position: Option<usize>,
    /// Where the next entry is added. Only differs from `position` after an
    /// entry on the side.
    append_to: Option<usize>,
    /// The last reset, and all that follows it.
    window: Option<HashSet<usize>>,
}

impl<'a> Tree<'a> {
    fn add(&mut self, n: usize, entry: &'a Value) {
        let kind = entry["type"].as_str().unwrap_or_default();
        let Some(id) = text(&entry["id"]).filter(|_| kind != "session") else {
            return;
        };
        let named = match entry.get("parentId") {
            None => None,
            Some(Value::Null) => Some(None),
            Some(parent) => match text(parent) {
                Some(parent) => Some(Some(parent)),
                None => return,
            },
        };
        if kind == "leaf" {
            if let Some(parent) = named {
                self.add_leaf(n, id, parent, entry);
            }
            return;
        }

        let is_position = POSITIONS.contains(&kind);
        let known = |id: &str| self.by_id.get(id).copied();
        let mut parent = match named {
            Some(parent) => parent.and_then(known),
            None if is_position => self.position,
            None => return,
        };
        let moves = is_position && entry["appendMode"] != "side";
        if moves {
            let left_the_window = self
                .window
                .as_ref()
                .is_some_and(|window| parent.is_none_or(|parent| !window.contains(&parent)));
            let is_unknown = parent.is_none() && matches!(named, Some(Some(_)));
            let was_appended = named.is_some() && parent == self.append_to;
            if left_the_window || (is_unknown && self.position.is_some()) || was_appended {
                parent = self.position;
            }
        }
        if is_position {
            // An entry can follow a `leaf` entry, which then stands for the
            // one that it follows itself.
            while let Some(leaf) = parent.filter(|parent| self.leaves.contains(parent)) {
                parent = self.parents[&leaf];
            }
        }

        self.insert(n, id, parent);
        if kind == "reset" {
            self.window = Some(HashSet::from([n]));
        }
        self.append_to = Some(n);
        if moves {
            self.position = Some(n);
        }
    }

    fn add_leaf(&mut self, n: usize, id: &'a str, parent: Option<&str>, entry: &Value) {
        // `Some(None)` is the start of the conversation.
        let reference = |field: &str| match entry.get(field)? {
            Value::Null => Some(None),
            id => text(id).map(Some),
        };
        let Some(target) = reference("targetId") else {
            return;
        };
        let append_to = match entry.get("appendParentId") {
            None => Some(target),
            Some(_) => reference("appendParentId"),
        };
        let mode = entry.get("appendMode");
        let Some(append_to) = append_to.filter(|_| mode.is_none_or(|mode| mode == "side")) else {
            return;
        };

        let known = |id: &str| {
            let n = self.by_id.get(id).copied();
            n.filter(|n| !self.invalid.contains(n))
        };
        let new_position = target.and_then(known);
        let new_append_to = append_to.and_then(known);
        let parent = parent.and_then(|id| self.by_id.get(id).copied());

        // Nothing leads back to before a reset.
        if let (Some(window), Some(position)) = (&self.window, self.position)
            && new_position.is_none_or(|n| !window.contains(&n))
        {
            self.leaves.insert(n);
            self.insert(n, id, Some(position));
            self.append_to = Some(position);
            return;
        }

        self.leaves.insert(n);
        self.insert(n, id, parent);
        let is_known =
            |named: Option<&str>, found: Option<usize>| named.is_some() == found.is_some();
        if is_known(target, new_position) && is_known(append_to, new_append_to) {
            self.position = new_position;
            self.append_to = new_append_to;
        } else {
            self.invalid.insert(n);
        }
    }

    fn insert(&mut self, n: usize, id: &'a str, parent: Option<usize>) {
        self.by_id.insert(id, n);
        self.parents.insert(n, parent);
        if let Some(window) = &mut self.window
            && parent.is_some_and(|parent| window.contains(&parent))
        {
            window.insert(n);
        }
    }

    /// The entries from the start of the conversation to the position.
    fn path(&self) -> Vec<usize> {
        let mut path = Vec::new();
        let mut current = self.position;
        while let Some(n) = current {
            if !self.leaves.contains(&n) {
                path.push(n);
            }
            // An entry only ever follows an earlier one, so this ends.
            current = self.parents[&n];
        }
        path.reverse();
        path
    }
}

fn text(value: &Value) -> Option<&str> {
    value.as_str().filter(|text| !text.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A message whose text is its ID.
    fn message(id: &str, parent: Option<&str>) -> Value {
        json!({"type": "message", "id": id, "parentId": parent})
    }

    fn with(mut entry: Value, field: &str, value: impl Into<Value>) -> Value {
        entry[field] = value.into();
        entry
    }

    fn leaf(id: &str, parent: &str, target: Option<&str>) -> Value {
        json!({"type": "leaf", "id": id, "parentId": parent, "targetId": target})
    }

    fn reset(id: &str, parent: &str) -> Value {
        json!({"type": "reset", "id": id, "parentId": parent, "reason": "new"})
    }

    /// The IDs of the live messages.
    fn live(entries: &[Value]) -> String {
        let live = live_entries(entries).entries.into_iter();
        let messages = live.filter(|n| entries[*n]["type"] == "message");
        messages
            .map(|n| entries[n]["id"].as_str().unwrap_or("?"))
            .collect()
    }

    #[test]
    fn the_last_entry_decides_which_branch_is_live() {
        let mut entries = vec![
            json!({"type": "session", "id": "s"}),
            message("a", None),
            message("b", Some("a")),
            message("c", Some("b")),
            message("d", Some("a")),
        ];
        assert_eq!(live(&entries), "ad");
        // A `leaf` entry goes back, and what follows continues from there.
        entries.push(leaf("x", "d", Some("b")));
        assert_eq!(live(&entries), "ab");
        entries.push(message("e", Some("x")));
        assert_eq!(live(&entries), "ade", "after the entry the leaf follows");
        entries.push(message("f", Some("b")));
        assert_eq!(live(&entries), "abf");
    }

    #[test]
    fn leaf_entries_with_unknown_targets_change_nothing() {
        let entries = [
            message("a", None),
            message("b", Some("a")),
            leaf("x", "b", Some("nowhere")),
        ];
        assert_eq!(live(&entries), "ab");
        // The start of the conversation is a target too.
        let entries = [message("a", None), leaf("x", "a", None), message("b", None)];
        assert_eq!(live(&entries), "b");
    }

    #[test]
    fn entries_on_the_side_do_not_move_the_position() {
        let side = with(message("b", Some("a")), "appendMode", "side");
        let mut entries = vec![message("a", None), side];
        assert_eq!(live(&entries), "a");
        // The next entry names the last one, and still belongs to the branch.
        entries.push(message("c", Some("b")));
        assert_eq!(live(&entries), "ac");
    }

    #[test]
    fn entries_without_a_known_parent_follow_the_position() {
        let no_parent = json!({"type": "message", "id": "b"});
        let entries = [message("a", None), no_parent, message("c", Some("gone"))];
        assert_eq!(live(&entries), "abc");
    }

    #[test]
    fn a_reset_starts_over() {
        let mut entries = vec![
            json!({"type": "session", "id": "s"}),
            message("a", None),
            message("b", Some("a")),
            reset("r", "b"),
            message("c", Some("r")),
            message("d", Some("c")),
        ];
        assert_eq!(live(&entries), "cd");
        let found = live_entries(&entries);
        assert_eq!(found.messages_before_reset, 2);
        assert_eq!(found.entries[0], 0, "the header stays");

        // Neither a late entry nor a `leaf` entry leads back.
        entries.push(message("e", Some("a")));
        assert_eq!(live(&entries), "cde");
        entries.push(leaf("x", "e", Some("a")));
        assert_eq!(live(&entries), "cde");
        entries.push(leaf("y", "e", Some("c")));
        assert_eq!(live(&entries), "c");

        entries[3] = with(reset("r", "b"), "firstKeptEntryId", "b");
        assert_eq!(live(&entries), "bc");
    }

    #[test]
    fn entries_without_ids_are_one_branch() {
        let plain = |kind: &str| json!({"type": kind});
        let entries = [plain("session"), plain("message"), plain("message")];
        assert_eq!(live_entries(&entries).entries, [0, 1, 2]);
        let entries = [plain("message"), plain("reset"), plain("message")];
        let expected = Live {
            entries: vec![1, 2],
            messages_before_reset: 1,
        };
        assert_eq!(live_entries(&entries), expected);
        // They are kept next to a tree.
        let entries = [plain("model_change"), message("a", None)];
        assert_eq!(live_entries(&entries).entries, [0, 1]);
        assert_eq!(live_entries(&[]), Live::default());
    }
}
