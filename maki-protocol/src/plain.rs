//! What another program or host said, as a terminal or a line of text can take it.

const ESC: char = '\x1b';
const CSI_START: char = '[';
const KEPT_CONTROLS: [char; 2] = ['\n', '\t'];
/// [`KEPT_CONTROLS`], and the line breaks that are no control characters.
const GAPS: [char; 4] = ['\n', '\t', '\u{2028}', '\u{2029}'];

/// Drops CSI escape sequences, the only kind an eyre report or a log uses,
/// and every other control character but a newline and a tab. A child's or
/// a host's output reaches a terminal or an editor through it, so it can
/// never drive them.
pub fn plain_text(text: &str) -> String {
    let mut plain = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c != ESC {
            if !c.is_control() || KEPT_CONTROLS.contains(&c) {
                plain.push(c);
            }
            continue;
        }
        if chars.next() == Some(CSI_START) {
            for c in chars.by_ref() {
                if ('@'..='~').contains(&c) {
                    break;
                }
            }
        }
    }
    plain
}

/// [`plain_text`] for one line, as beside a command that a person may copy. No part of it can
/// stand on a line of its own, or be read as something else than it is.
pub fn plain_line(text: &str) -> String {
    let mut line = plain_text(text).replace(GAPS, " ");
    line.retain(|c| !reorders(c));
    line
}

/// Characters that put the text around them in another order than it has.
fn reorders(c: char) -> bool {
    matches!(
        c,
        '\u{61c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
    )
}

#[cfg(test)]
mod tests {
    use test_case::test_case;

    use super::{plain_line, plain_text};

    #[test_case("plain", "plain" ; "no_escapes")]
    #[test_case("\x1b[1;31merror\x1b[0m: bad", "error: bad" ; "colors")]
    #[test_case("\x1b[2Kcleared", "cleared" ; "erase_line")]
    #[test_case("\x1b]0;owned\x07title", "0;ownedtitle" ; "osc_loses_its_escape_and_bell")]
    #[test_case("over\rwrite\x08", "overwrite" ; "carriage_return_and_backspace")]
    #[test_case("\u{9b}31mred", "31mred" ; "c1_csi")]
    #[test_case("a\tb\n", "a\tb\n" ; "tab_and_newline_kept")]
    fn plain_text_keeps_only_text(line: &str, expected: &str) {
        assert_eq!(plain_text(line), expected);
    }

    #[test_case("a\r\nb\tc", "a b c" ; "line_breaks_and_tabs")]
    #[test_case("a\u{2028}b\u{2029}c", "a b c" ; "line_breaks_of_unicode")]
    #[test_case("\u{202e}a\u{2067}b\u{200f}", "ab" ; "marks_that_reorder")]
    #[test_case("\x1b[2Ja\u{9b}", "a" ; "controls")]
    fn plain_line_is_one_line_in_its_own_order(text: &str, expected: &str) {
        assert_eq!(plain_line(text), expected);
    }
}
