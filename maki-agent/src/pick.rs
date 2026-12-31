//! A list a plugin has the user pick from. The plugin says what is in it and which keys do
//! something. Whoever draws it filters the rows, moves the cursor and asks before a key acts,
//! all without a word to the plugin, so a slow link shows only once a key acts.

use serde::{Deserialize, Serialize};

use crate::SnapshotSpan;

const ENTER: &str = "<CR>";

/// A list as it opens, and as every [`PickPatch`] since left it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PickList {
    pub title: String,
    /// Key and label pairs for the bottom border, as a window has them.
    pub footer: Vec<(String, String)>,
    /// A line for what is no row, like "Loading sessions". Empty for none.
    pub notice: String,
    /// What the filter line has as the list opens. From then on it is the user's.
    pub query: String,
    /// The row to start on, the first one without it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<RowId>,
    /// They win over what a key does in the list, but not over `<Esc>` and `<C-c>`, which
    /// close it. They never change. `<CR>` is [`Then::Pick`] if it is not here.
    pub keys: Vec<PickKey>,
    /// Whether the plugin wants to hear which row the cursor rests on.
    pub says_moves: bool,
    pub rows: Vec<PickRow>,
}

impl PickList {
    /// What becomes of the list once `pressed` acted.
    pub fn then(&self, pressed: &str) -> Then {
        match self.keys.iter().find(|bound| bound.key == pressed) {
            Some(bound) => bound.then,
            None if pressed == ENTER => Then::Pick,
            None => Then::Stay,
        }
    }
}

/// Names a row for as long as its list is open, whatever rows come and go around it. A press
/// that crossed new rows thus finds its own row or none, and never a neighbour.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RowId {
    pub key: String,
    /// Which of the rows with this key, as a list by tags has one row for each tag.
    #[serde(default, skip_serializing_if = "is_default")]
    pub nth: u16,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PickRow {
    pub id: RowId,
    pub label: String,
    /// In front of the label. A `spinner:` style spins, as in a window.
    #[serde(default, skip_serializing_if = "is_default")]
    pub icon: Vec<SnapshotSpan>,
    /// At the right end of the row.
    #[serde(default, skip_serializing_if = "is_default")]
    pub detail: Vec<SnapshotSpan>,
    /// Which part of `detail` a narrow row cuts, so the ones behind it stay whole.
    #[serde(default, skip_serializing_if = "is_default")]
    pub elastic: Option<u8>,
    /// The header it stands under, drawn where it differs from the row above.
    #[serde(default, skip_serializing_if = "is_default")]
    pub section: Option<String>,
    /// At the end of that header, read from the first row under it.
    #[serde(default, skip_serializing_if = "is_default")]
    pub section_detail: Vec<SnapshotSpan>,
    /// The row belongs to the last one above it with a smaller depth, which a match keeps.
    #[serde(default, skip_serializing_if = "is_default")]
    pub depth: u8,
    /// Why it cannot be picked. A key that does not pick still acts on it.
    #[serde(default, skip_serializing_if = "is_default")]
    pub locked: Option<String>,
    /// What this row asks before a key acts on it, by the key, ahead of `PickKey::confirm`.
    #[serde(default, skip_serializing_if = "is_default")]
    pub confirm: Vec<(String, String)>,
}

/// A key that does something. One that asks needs a row to ask it about.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PickKey {
    /// In `maki.keymap` notation like `<C-d>`.
    pub key: String,
    pub then: Then,
    /// Asked on every row that has no question of its own. The same key again is the yes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirm: Option<String>,
    /// Stands before a field with the label of the row to edit, in place of the filter line.
    /// Enter sends what is in the field, and `<Esc>` goes back to the list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
}

/// What becomes of the list once a key acted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Then {
    Stay,
    /// Closes with any row, a locked one too, or none.
    Close,
    /// Closes like Enter, with a row that can be picked. Without one the key does nothing.
    Pick,
}

/// What the plugin changed. `None` leaves a part as it is, and at least one is set.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PickPatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub footer: Option<Vec<(String, String)>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notice: Option<String>,
    /// Counts only while the user has neither moved nor typed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<RowId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rows: Option<RowSplice>,
}

/// Rows `start..end` of the list as it was, 0-based, make way for `rows`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RowSplice {
    pub start: u32,
    pub end: u32,
    pub rows: Vec<PickRow>,
}

/// What the user did that the plugin has to hear of.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PickDid {
    /// A key of [`PickList::keys`] or Enter acts, with every question about it answered.
    Key {
        key: String,
        /// The row under the cursor, `None` when the filter leaves none.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        row: Option<RowId>,
        /// The filter line, for a plugin that opens the list again.
        query: String,
        /// What the user made of the label, for a key with a `prompt`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
    },
    /// The cursor rests on another row, for a list that `says_moves`.
    Moved { row: RowId },
}

fn is_default<T: Default + PartialEq>(value: &T) -> bool {
    *value == T::default()
}

#[cfg(test)]
mod tests {
    use test_case::test_case;

    use super::*;

    const DELETE: &str = "<C-d>";

    #[test_case(&[], ENTER => Then::Pick ; "enter_picks_unbound")]
    #[test_case(&[(ENTER, Then::Stay)], ENTER => Then::Stay ; "enter_as_it_is_bound")]
    #[test_case(&[(DELETE, Then::Close)], DELETE => Then::Close ; "a_key_as_it_is_bound")]
    #[test_case(&[], DELETE => Then::Stay ; "a_key_nobody_bound")]
    fn what_becomes_of_a_list(bound: &[(&str, Then)], pressed: &str) -> Then {
        let keys = bound.iter().map(|&(key, then)| PickKey {
            key: key.into(),
            then,
            confirm: None,
            prompt: None,
        });
        let list = PickList {
            keys: keys.collect(),
            ..PickList::default()
        };
        list.then(pressed)
    }
}
