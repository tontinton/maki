use crate::theme;

use maki_highlight::{StyledSegment, pool};
use ratatui::style::{Modifier, Style};
use ratatui::text::Span;

pub use maki_highlight::TAB_SPACES;

const TERMINAL_COLORS_THEME: &str = "system";
const TERMINAL_COLORS_LOADS: &str = "the bundled system theme must parse";

pub(crate) fn warmup() {
    refresh_syntax_theme();
    maki_highlight::warmup();
}

pub(crate) fn is_ready() -> bool {
    maki_highlight::is_ready()
}

/// Also publishes every named style to Lua, behind `maki.ui.theme_style`.
pub(crate) fn refresh_syntax_theme() {
    let theme = theme::current();
    maki_highlight::set_theme(theme.syntax.clone());
    maki_highlight::set_ui_styles(
        theme::STYLE_NAMES
            .iter()
            .map(|name| ((*name).to_owned(), ui_style(theme::style_by_name(name))))
            .collect(),
    );
}

/// For a host whose clients draw its spans in themes it does not know. So code
/// goes out by the names of its scopes. A style that a plugin mixed from it has
/// no name, and gets a color of the terminal's own palette, which can be read in
/// all themes.
///
/// Loads the languages in the background, or the first rows would go out without colors.
pub fn highlight_for_clients() {
    maki_highlight::name_scopes(theme::colored_structure());
    let theme = theme::bundled(TERMINAL_COLORS_THEME).expect(TERMINAL_COLORS_LOADS);
    maki_highlight::set_theme(theme.syntax);
    pool::spawn(maki_highlight::warmup);
}

fn ui_style(style: Style) -> maki_highlight::UiStyle {
    let has = |m: Modifier| style.add_modifier.contains(m);
    maki_highlight::UiStyle {
        fg: style.fg.map(theme::segment_color),
        bg: style.bg.map(theme::segment_color),
        bold: has(Modifier::BOLD),
        italic: has(Modifier::ITALIC),
        underline: has(Modifier::UNDERLINED),
        dim: has(Modifier::DIM),
        strikethrough: has(Modifier::CROSSED_OUT),
        reversed: has(Modifier::REVERSED),
    }
}

pub fn highlight_line(hl: &mut maki_highlight::Highlighter, text: &str) -> Vec<Span<'static>> {
    hl.highlight_line(text)
        .into_iter()
        .map(|seg| {
            let style = convert_segment(&seg);
            Span::styled(seg.text, style)
        })
        .collect()
}

pub fn fallback_span(text: &str) -> Span<'static> {
    Span::styled(
        maki_highlight::normalize_text(text),
        theme::current().code_block,
    )
}

pub fn highlight_ansi(lang: &str, code: &str) -> String {
    let theme = theme::current();
    maki_highlight::set_theme(theme.syntax.clone());
    maki_highlight::highlight_ansi(lang, code, theme::segment_color(theme.background))
}

pub(crate) fn convert_segment(seg: &StyledSegment) -> Style {
    let mut style = theme::segment_style(seg.fg);
    if seg.bold {
        style = style.add_modifier(Modifier::BOLD);
    }
    if seg.italic {
        style = style.add_modifier(Modifier::ITALIC);
    }
    if seg.underline {
        style = style.add_modifier(Modifier::UNDERLINED);
    }
    style
}

#[cfg(test)]
mod tests {
    use super::*;
    use maki_agent::types::{InlineStyle, SpanColor};
    use maki_agent::{SYNTAX_DIM, SpanStyle, syntax_style_name};
    use maki_highlight::pool::{Lane, run_async};
    use maki_highlight::{SegmentColor, highlight_code};
    use ratatui::style::Color;
    use test_case::test_case;

    use crate::components::tool_display::resolve_span_style;

    const DRACULA: &str = "dracula";
    const DIFF_OLD: &str = "diff_old";
    const NAMED: &str = "a host names the scopes of all code";

    #[test]
    fn convert_segment_modifiers() {
        let all_mods = StyledSegment {
            text: "x".into(),
            fg: SegmentColor::Rgb((255, 0, 128)),
            bold: true,
            italic: true,
            underline: true,
            scopes: None,
        };
        let style = convert_segment(&all_mods);
        assert_eq!(style.fg, Some(Color::Rgb(255, 0, 128)));
        assert!(style.add_modifier.contains(Modifier::BOLD));
        assert!(style.add_modifier.contains(Modifier::ITALIC));
        assert!(style.add_modifier.contains(Modifier::UNDERLINED));

        let no_mods = StyledSegment {
            text: "plain".into(),
            fg: SegmentColor::Rgb((100, 100, 100)),
            bold: false,
            italic: false,
            underline: false,
            scopes: None,
        };
        let style = convert_segment(&no_mods);
        assert_eq!(style.fg, Some(Color::Rgb(100, 100, 100)));
        assert!(style.add_modifier.is_empty());
    }

    /// The thread of the pool does one job after the other.
    #[tokio::test]
    async fn a_host_loads_the_languages_before_it_needs_them() {
        highlight_for_clients();
        run_async(Lane::Foreground, || ()).await;
        assert!(is_ready());
    }

    /// A color of its own could be the background of the client's theme.
    #[test]
    fn a_host_leaves_the_colors_to_the_terminal() {
        highlight_for_clients();
        let mut code = maki_highlight::Highlighter::for_token("rust");
        let segments = code.highlight_line("let answer = \"42\"; // why");
        let colors: Vec<_> = segments.iter().map(|segment| segment.fg).collect();
        assert!(colors.iter().any(|fg| matches!(fg, SegmentColor::Ansi(_))));
        assert!(!colors.iter().any(|fg| matches!(fg, SegmentColor::Rgb(_))));
    }

    /// The theme is set after the host named its scopes, so each segment has
    /// both: the style a local tab gives it, and the name a host sends.
    #[test_case("rust", "/// Doc\n#[derive(Debug)]\nfn a<T>(x: &str) -> Option<T> { b::c!(\"{x}\\n\", 'c', 1.5, true); x.len() }"; "rust")]
    #[test_case("python", "# why\n@cached\nclass A(B):\n    def f(self, x=1):\n        return f\"{x!r}\" + r'\\d+'"; "python")]
    #[test_case("js", "import a from 'b';\nconst f = async (x) => `${x.y}` ?? /re+/g; // why"; "javascript")]
    #[test_case("bash", "for f in \"$HOME\"/*; do echo \"${f%.rs}\" 2>&1 | grep -v x; done # why"; "bash")]
    #[test_case("html", "<!-- a --><p class=\"b\">c &amp; d</p><script>let e = 1;</script>"; "html")]
    #[test_case("markdown", "# Head\n**bold** *it* `code` [link](http://a.b)\n> quote\n- item"; "markdown")]
    #[test_case("toml", "[a.b]\nc = \"d\" # why\ne = 1"; "toml")]
    fn code_of_a_host_has_the_colors_of_the_theme(lang: &str, code: &str) {
        highlight_for_clients();
        for entry in theme::BUNDLED_THEMES {
            theme::set(theme::bundled(entry.name).unwrap());
            for segment in highlight_code(lang, code, "").iter().flatten() {
                let name = syntax_style_name(segment.scopes.as_deref().expect(NAMED), None);
                assert_eq!(
                    resolve_span_style(&SpanStyle::Named(name.clone())),
                    convert_segment(segment),
                    "{:?} as {name} in {}",
                    segment.text,
                    entry.name,
                );
            }
        }
    }

    #[test]
    fn a_name_leaves_out_what_no_theme_colors() {
        highlight_for_clients();
        let segments = highlight_code("rust", "fn main() { 1; }", "");
        let number = segments[0].iter().find(|segment| segment.text == "1");
        let scopes = number.unwrap().scopes.as_deref().expect(NAMED);
        assert!(scopes.starts_with("constant.numeric"), "{scopes}");
        assert!(!scopes.contains(' '), "{scopes}");
    }

    const KEYWORD: &str = "keyword.control.rust";

    fn code_with(look: &str) -> Style {
        let name = syntax_style_name(KEYWORD, Some(look));
        resolve_span_style(&SpanStyle::Named(name))
    }

    #[test]
    fn code_of_a_host_keeps_the_background_of_a_diff() {
        theme::set(theme::bundled(DRACULA).unwrap());
        let diff = theme::style_by_name(DIFF_OLD);
        let code = theme::style_by_name(&syntax_style_name(KEYWORD, None));
        assert!(diff.bg.is_some() && code.fg.is_some());
        assert_eq!(code_with(DIFF_OLD), code.bg(diff.bg.unwrap()));

        theme::set(theme::bundled(TERMINAL_COLORS_THEME).unwrap());
        assert_eq!(code_with(DIFF_OLD), theme::style_by_name(DIFF_OLD));
    }

    #[test]
    fn dim_code_of_a_host_fades_as_the_theme_says() {
        theme::set(theme::bundled(DRACULA).unwrap());
        let code = theme::style_by_name(&syntax_style_name(KEYWORD, None));
        let Some(Color::Rgb(..)) = code_with(SYNTAX_DIM).fg else {
            panic!("dracula has a color to blend");
        };
        assert_ne!(code_with(SYNTAX_DIM).fg, code.fg);

        theme::set(theme::bundled(TERMINAL_COLORS_THEME).unwrap());
        let local = SpanStyle::Inline(InlineStyle {
            fg: Some(SpanColor::Ansi(5)),
            dim: true,
            ..InlineStyle::default()
        });
        assert_eq!(code_with(SYNTAX_DIM), resolve_span_style(&local));
    }

    #[test]
    fn fallback_span_normalizes() {
        let span = fallback_span("\thello\n");
        let expected = format!("{TAB_SPACES}hello");
        assert_eq!(span.content.as_ref(), expected);
    }
}
