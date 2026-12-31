//! Which rows the typed text leaves in a list, and where it is found in them.

use std::ops::Range;

use maki_agent::byte_highlights;
use nucleo_matcher::pattern::{Atom, AtomKind, CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config, Matcher, Utf32Str};

use super::PickerItem;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Filter {
    /// The letters of each word in their order, anywhere in the label.
    Fuzzy,
    /// Each word whole and in any order, in the label or the section. Rows are not ranked, so in
    /// a list of long titles the fuzzy match would find too much.
    Words,
}

/// The typed text, ready to match.
pub(super) struct Query {
    filter: Filter,
    atoms: Vec<Atom>,
    matcher: Matcher,
    chars: Vec<char>,
}

impl Query {
    pub(super) fn new(filter: Filter) -> Self {
        Self {
            filter,
            atoms: Vec::new(),
            matcher: Matcher::new(Config::DEFAULT),
            chars: Vec::new(),
        }
    }

    /// Takes {text} as the new query and returns the rows it leaves. A row stays with every row
    /// it is nested under.
    pub(super) fn apply<T: PickerItem>(&mut self, text: &str, items: &[T]) -> Vec<usize> {
        self.read(text);
        let mut rows = Vec::new();
        let mut nested = 0;
        for (idx, item) in items.iter().enumerate().rev() {
            let is_hit = match text.is_empty() {
                true => !item.is_hidden(),
                false => self.matches(item),
            };
            // On the way up, the next row with a smaller depth is the parent.
            if is_hit || item.depth() < nested {
                nested = item.depth();
                rows.push(idx);
            }
        }
        rows.reverse();
        rows
    }

    /// Where the cursor goes after typing, as a position in {rows}: on a match, not on a parent
    /// that is only there for one. `None` leaves it where it is.
    pub(super) fn first_hit<T: PickerItem>(
        &mut self,
        items: &[T],
        rows: &[usize],
    ) -> Option<usize> {
        if self.filter == Filter::Fuzzy {
            return None;
        }
        rows.iter().position(|&idx| self.matches(&items[idx]))
    }

    /// The byte ranges of {label} to highlight, ascending and apart.
    pub(super) fn hits(&mut self, label: &str) -> Vec<Range<usize>> {
        if self.atoms.is_empty() {
            return Vec::new();
        }
        let haystack = Utf32Str::new(label, &mut self.chars);
        let mut found = Vec::new();
        for atom in &self.atoms {
            let _ = atom.indices(haystack, &mut self.matcher, &mut found);
        }
        byte_highlights(label, haystack, &mut found)
            .into_iter()
            .map(|(from, to)| from as usize - 1..to as usize)
            .collect()
    }

    fn read(&mut self, text: &str) {
        self.atoms = match self.filter {
            Filter::Fuzzy => {
                Pattern::new(
                    text,
                    CaseMatching::Smart,
                    Normalization::Smart,
                    AtomKind::Fuzzy,
                )
                .atoms
            }
            Filter::Words => text
                .split_whitespace()
                .map(|word| {
                    Atom::new(
                        word,
                        CaseMatching::Ignore,
                        Normalization::Smart,
                        AtomKind::Substring,
                        false,
                    )
                })
                .collect(),
        };
    }

    fn matches<T: PickerItem>(&mut self, item: &T) -> bool {
        let Self {
            filter,
            atoms,
            matcher,
            chars,
        } = self;
        let section = item.section().filter(|_| *filter == Filter::Words);
        atoms.iter().all(|atom| {
            [Some(item.label()), section]
                .into_iter()
                .flatten()
                .any(|text| atom.score(Utf32Str::new(text, chars), matcher).is_some())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use test_case::test_case;

    struct Entry {
        label: &'static str,
        section: &'static str,
        depth: u8,
    }

    impl PickerItem for Entry {
        fn label(&self) -> &str {
            self.label
        }
        fn section(&self) -> Option<&str> {
            Some(self.section)
        }
        fn depth(&self) -> u8 {
            self.depth
        }
    }

    fn entry(label: &'static str, section: &'static str, depth: u8) -> Entry {
        Entry {
            label,
            section,
            depth,
        }
    }

    #[test_case(Filter::Words, "441 review", &[0]        ; "words_in_any_order")]
    #[test_case(Filter::Words, "REVIEW", &[0]            ; "without_case")]
    #[test_case(Filter::Words, "finished gh", &[0]       ; "label_and_section_together")]
    #[test_case(Filter::Words, "running", &[1]           ; "section_alone")]
    #[test_case(Filter::Words, "rvw", &[]                ; "words_are_whole")]
    #[test_case(Filter::Words, "  ", &[0, 1]             ; "blanks_are_no_word")]
    #[test_case(Filter::Fuzzy, "rvw", &[0]               ; "fuzzy_takes_letters")]
    #[test_case(Filter::Fuzzy, "finished", &[]           ; "fuzzy_reads_the_label_alone")]
    fn a_query_leaves(filter: Filter, text: &str, left: &[usize]) {
        let items = [
            entry("review gh pr 441", "Finished", 0),
            entry("cargo build", "Running", 0),
        ];
        assert_eq!(Query::new(filter).apply(text, &items), left);
    }

    #[test_case("leaf", &[0, 2, 3], 2   ; "all_the_way_up")]
    #[test_case("sibling", &[0, 1], 1   ; "one_level")]
    #[test_case("root", &[0], 0         ; "children_of_a_match_go")]
    #[test_case("other", &[4], 0        ; "no_parent_from_another_tree")]
    fn a_match_keeps_its_parents(text: &str, left: &[usize], cursor: usize) {
        let items = [
            entry("root", "", 0),
            entry("sibling", "", 1),
            entry("middle", "", 1),
            entry("leaf", "", 2),
            entry("other", "", 0),
        ];
        let mut query = Query::new(Filter::Words);
        let rows = query.apply(text, &items);
        assert_eq!(rows, left);
        assert_eq!(query.first_hit(&items, &rows), Some(cursor));
    }

    #[test_case(Filter::Words, "phab alpha", "alphabet", &["alphab"]   ; "overlapping_words_are_one")]
    #[test_case(Filter::Words, "b a", "a-b", &["a", "b"]               ; "in_the_order_of_the_label")]
    #[test_case(Filter::Words, "界", "e\u{301} 世界 x", &["界"]          ; "wide_after_a_combining_mark")]
    #[test_case(Filter::Fuzzy, "clu", "c-lu", &["c", "lu"]             ; "fuzzy_letters")]
    #[test_case(Filter::Fuzzy, "", "label", &[]                        ; "nothing_typed")]
    fn hits_are_ranges_of_the_label(filter: Filter, text: &str, label: &str, hits: &[&str]) {
        let mut query = Query::new(filter);
        query.read(text);
        let ranges = query.hits(label).into_iter();
        let found: Vec<&str> = ranges.map(|at| &label[at]).collect();
        assert_eq!(found, hits);
    }
}
