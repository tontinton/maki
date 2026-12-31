//! What changed between two versions of a buffer, which is all a tool body sends.

use std::ops::Range;

/// The lines of {old} that make way for lines of {new}, and those lines. The same
/// goes for the rows of a list. Both
/// start at the first line that differs, and are empty when none does. The
/// caller knows the first {same} lines to be equal, so they are not compared.
pub fn changed_lines<L: PartialEq>(
    old: &[L],
    new: &[L],
    same: usize,
) -> (Range<usize>, Range<usize>) {
    let same = same.min(old.len()).min(new.len());
    let equal = |(a, b): &(&L, &L)| a == b;
    let start = same
        + old[same..]
            .iter()
            .zip(&new[same..])
            .take_while(equal)
            .count();
    let kept = old[start..]
        .iter()
        .rev()
        .zip(new[start..].iter().rev())
        .take_while(equal)
        .count();
    (start..old.len() - kept, start..new.len() - kept)
}

#[cfg(test)]
mod tests {
    use maki_agent::SnapshotLine;
    use test_case::test_case;

    use super::*;

    fn line(text: &str) -> SnapshotLine {
        SnapshotLine::plain(text.into())
    }

    fn lines(texts: &[&str]) -> Vec<SnapshotLine> {
        texts.iter().copied().map(line).collect()
    }

    #[test_case(&["a", "b"], &["a", "b"], 2..2, 2..2 ; "unchanged")]
    #[test_case(&["a"], &["a", "b"], 1..1, 1..2 ; "append")]
    #[test_case(&["a", "b", "c"], &["a", "x", "c"], 1..2, 1..2 ; "middle_rewrite")]
    #[test_case(&["a", "b"], &[], 0..2, 0..0 ; "cleared")]
    #[test_case(&["a", "a"], &["a"], 1..2, 1..1 ; "repeated_lines_shrink_once")]
    #[test_case(&["a", "b", "c", "d"], &["a", "x", "y", "d", "e"], 1..4, 1..5 ; "two_runs_in_one_patch")]
    fn changed_lines_names_only_what_changed(
        old: &[&str],
        new: &[&str],
        gone: Range<usize>,
        added: Range<usize>,
    ) {
        let (old, new) = (lines(old), lines(new));
        let changed = changed_lines(&old, &new, 0);
        assert_eq!(changed, (gone.clone(), added.clone()));

        let mut applied = old;
        applied.splice(gone, new[added].iter().cloned());
        assert_eq!(applied, new, "the change turns old into new");
    }
}
