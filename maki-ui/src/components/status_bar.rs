use std::borrow::Cow;
use std::collections::VecDeque;
use std::iter::once;
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::{RetryInfo, Status};

use crate::animation::spinner_frame;
use crate::components::list_picker::truncate_label;
use crate::theme;

use maki_providers::format_tokens;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::repaint::{Cadence, Dirty};

const TRUNCATE_PREFIX: &str = "..";
const CWD_MODEL_SEPARATOR: &str = "  ";
const FAST_LABEL: &str = " [fast]";
const WORKFLOW_LABEL: &str = " [workflow]";
const RESTRICTED_LABEL: &str = " [restricted]";
const YOLO_LABEL: &str = " [yolo]";
const YOLO_DIM_FACTOR: f32 = 0.15;

pub struct UsageStats {
    /// The whole session's bill, drawn next to the focused chat's own once
    /// subagents make the two differ.
    pub global_cost: Option<f64>,
    pub context_size: u32,
    pub cost: Option<f64>,
    /// What this chat's turns would have cost at the provider's published list
    /// price, shown next to `cost` only when the model is subsidised.
    pub list_cost: Option<f64>,
    /// Name of the subscription covering the bill (e.g. `"Max"`). `None`
    /// on every non-subsidised model, which keeps the list-price figure hidden.
    pub subsidy_source: Option<Arc<str>>,
    pub context_window: u32,
    pub show_global: bool,
}

/// Everything on the bar that moves with the clock. The view draws from it and
/// the cadence asks for frames from it, so a spinner can't freeze and an idle
/// bar can't keep painting.
pub struct Motion<'a> {
    pub working: bool,
    pub retry: Option<&'a RetryInfo>,
    /// What is wrong with the way to the host of the session.
    pub trouble: Option<String>,
}

pub struct StatusBarContext<'a> {
    pub status: &'a Status,
    pub motion: Motion<'a>,
    /// Where the session works, by its host.
    pub folder: &'a str,
    pub branch: Option<&'a str>,
    pub mode_label: Cow<'static, str>,
    pub mode_style: Style,
    pub model_id: &'a str,
    pub stats: UsageStats,
    pub auto_scroll: bool,
    pub chat_name: Option<&'a str>,
    pub thinking_label: Option<Cow<'static, str>>,
    pub fast: bool,
    pub workflow: bool,
    /// The folder has a trust question nobody answered with a yes. Sourced from
    /// the question, not from `!is_trusted()`, which is true in every folder
    /// with no `.maki` at all.
    pub restricted: bool,
    pub yolo: bool,
    pub plugin_segments: Vec<(String, String)>,
}

pub struct StatusBar {
    flash: Option<(String, Instant)>,
    /// Messages waiting for the line, oldest first.
    queued: VecDeque<String>,
    started_at: Instant,
    pub flash_duration: Duration,
    host: Option<Arc<str>>,
}

impl StatusBar {
    pub fn new(flash_duration: Duration) -> Self {
        Self {
            flash: None,
            queued: VecDeque::new(),
            started_at: Instant::now(),
            flash_duration,
            host: None,
        }
    }

    /// Shows {msg} now, replacing whatever was showing. It answers something
    /// the user just did, and they want the latest state, not the one before.
    pub fn flash(&mut self, msg: String) {
        self.flash = Some((msg, Instant::now()));
    }

    /// Shows {msg} once the line is free, behind anything already waiting.
    /// Startup warnings come in a batch, and [`Self::flash`] would keep only
    /// the last of them.
    pub fn queue_flash(&mut self, msg: String) {
        if self.flash.is_some() {
            self.queued.push_back(msg);
            return;
        }
        self.flash = Some((msg, Instant::now()));
    }

    /// The session runs on another {host}, which goes ahead of its folder.
    pub fn name_host(&mut self, host: &Arc<str>) {
        self.host = Some(Arc::clone(host));
    }

    /// Takes down what is showing and hands the line to the next waiting
    /// message. It is the one way a message leaves the line, so none can leave
    /// it without handing it on. The queue is kept on purpose: a turn ending
    /// makes a hint like "press esc again" stale, but not a startup warning
    /// nobody read yet.
    pub fn clear_flash(&mut self) {
        self.flash = self.queued.pop_front().map(|msg| (msg, Instant::now()));
    }

    pub fn clear_expired_hint(&mut self) -> Dirty {
        if self
            .flash
            .as_ref()
            .is_none_or(|(_, t)| t.elapsed() < self.flash_duration)
        {
            return Dirty::NO;
        }
        self.clear_flash();
        Dirty::YES
    }

    /// A queue claims frames too. Startup fills it and then the UI sits idle,
    /// so without frames the next message would never get its turn.
    pub fn cadence(&self, motion: &Motion) -> Cadence {
        Cadence::when(
            motion.working
                || motion.retry.is_some()
                || motion.trouble.is_some()
                || !self.queued.is_empty(),
            Cadence::SPINNER,
        )
    }

    pub fn view(&self, frame: &mut Frame, area: Rect, ctx: &StatusBarContext) {
        let mut left_spans = Vec::new();

        if ctx.motion.working {
            let ch = spinner_frame(self.started_at.elapsed().as_millis());
            left_spans.push(Span::styled(format!(" {ch}"), theme::current().spinner));
        }

        left_spans.push(Span::styled(format!(" {}", ctx.mode_label), ctx.mode_style));

        if let Some(name) = ctx.chat_name {
            left_spans.push(Span::styled(
                format!(" [{name}]"),
                theme::current().status_dim,
            ));
        }

        if !ctx.auto_scroll {
            left_spans.push(Span::styled(
                " auto-scroll paused",
                theme::current().status_dim,
            ));
        }

        if let Some(retry) = ctx.motion.retry {
            left_spans.push(Span::styled(
                format!(" {}", retry.message),
                theme::current().status_retry_error,
            ));
            // A fresh API key, or a smaller ask, waits for nothing. With no
            // countdown to run, a frozen "in 0s" would only look stuck, so the
            // banner just stands until the next attempt says something.
            let secs = retry
                .deadline
                .saturating_duration_since(Instant::now())
                .as_secs();
            let countdown = if secs > 0 {
                format!(" in {secs}s")
            } else {
                String::new()
            };
            left_spans.push(Span::styled(
                format!(" · retrying{countdown} (#{})", retry.attempt),
                theme::current().status_retry_info,
            ));
        }

        // A flash answers what the user just did, while the path and the
        // model sit there all day. So they shrink to make room for it, one
        // space away, or a cut path reads like the end of the message.
        let flash_span = self
            .flash
            .as_ref()
            .map(|(msg, _)| Span::styled(format!(" {msg} "), theme::current().status_notice));

        // Ahead of the name of the host. A flash brings its own.
        let gap = usize::from(self.host.is_some() && flash_span.is_none());

        // Another machine words it, so it leaves half of the bar to the rest, and gives
        // way to a flash for as long as that is up.
        if let Some(trouble) = &ctx.motion.trouble {
            let flash = flash_span.as_ref().map_or(0, Span::width);
            let room = usize::from(area.width / 2).saturating_sub(flash + gap);
            let trouble = truncate_label(&format!(" {trouble}"), room);
            left_spans.push(Span::styled(trouble, theme::current().status_retry_error));
        }

        let mut right_spans = Vec::new();

        // An error takes the whole bar over. The label saying the agent
        // approves everything has to survive that, so it is built out here
        // and both arms place it.
        let yolo_span = ctx.yolo.then(|| {
            Span::styled(
                YOLO_LABEL,
                theme::dim_style(theme::current().error, YOLO_DIM_FACTOR),
            )
        });

        match ctx.status {
            Status::Error { message: e, .. } => {
                left_spans.push(Span::styled(format!(" {e}"), theme::current().error));
                right_spans.extend(yolo_span);
            }
            _ => {
                let pct = if ctx.stats.context_window > 0 {
                    (ctx.stats.context_size as f64 / ctx.stats.context_window as f64 * 100.0) as u32
                } else {
                    0
                };

                let mut rest_spans = Vec::new();

                if let Some(ref label) = ctx.thinking_label {
                    rest_spans.push(Span::styled(
                        format!(" [{label}]"),
                        theme::current().status_dim,
                    ));
                }

                if ctx.fast {
                    rest_spans.push(Span::styled(FAST_LABEL, theme::current().status_dim));
                }
                if ctx.workflow {
                    rest_spans.push(Span::styled(WORKFLOW_LABEL, theme::current().status_dim));
                }
                if ctx.restricted {
                    rest_spans.push(Span::styled(RESTRICTED_LABEL, theme::current().status_dim));
                }
                for (text, style) in &ctx.plugin_segments {
                    rest_spans.push(Span::styled(
                        format!(" [{text}]"),
                        theme::style_by_name(style),
                    ));
                }
                rest_spans.extend(yolo_span);

                let context_text = format!(
                    "  {}/{} ({}%)",
                    format_tokens(ctx.stats.context_size),
                    format_tokens(ctx.stats.context_window),
                    pct,
                );
                let rest_text = match (
                    ctx.stats.cost,
                    ctx.stats.list_cost,
                    &ctx.stats.subsidy_source,
                ) {
                    (Some(cost), Some(list), Some(source)) if list > 0.0 => {
                        format!("{context_text} ${cost:.3} (~${list:.3} {source}) ")
                    }
                    (Some(cost), _, _) => format!("{context_text} ${cost:.3} "),
                    (None, _, _) => format!("{context_text} "),
                };
                rest_spans.push(Span::styled(
                    rest_text,
                    Style::new().fg(theme::current().foreground),
                ));

                if let Some(global) = ctx.stats.global_cost.filter(|_| ctx.stats.show_global) {
                    let global_text = format!(" \u{03a3}${global:.3} ");
                    rest_spans.push(Span::styled(
                        global_text,
                        Style::new().fg(theme::current().foreground),
                    ));
                }

                let reserved = left_spans
                    .iter()
                    .chain(rest_spans.iter())
                    .chain(flash_span.iter())
                    .map(Span::width)
                    .sum::<usize>()
                    + CWD_MODEL_SEPARATOR.width();
                let available = (area.width as usize).saturating_sub(reserved + gap);
                // The model says more than the place, which keeps the names of its host and folder.
                let host = self.host.as_deref().map_or(0, |host| ahead(host).width());
                let least = host + TRUNCATE_PREFIX.width() + name_of(ctx.folder).width();
                let model = truncate_tail(ctx.model_id, available - least.min(available / 2));
                let room = available.saturating_sub(model.width());
                let place = place(self.host.as_deref(), ctx.folder, ctx.branch, room);

                right_spans.push(Span::styled(place, theme::current().status_dim));
                right_spans.push(Span::raw(CWD_MODEL_SEPARATOR));
                right_spans.push(Span::styled(model, theme::current().status_dim));
                right_spans.append(&mut rest_spans);
            }
        }

        left_spans.extend(flash_span);

        let [left_area, right_area] = Layout::horizontal([
            Constraint::Min(0),
            Constraint::Length(right_spans.iter().map(|s| s.width() as u16).sum()),
        ])
        .areas(area);

        frame.render_widget(Paragraph::new(Line::from(left_spans)), left_area);
        frame.render_widget(
            Paragraph::new(Line::from(right_spans)).right_aligned(),
            right_area,
        );
    }
}

fn truncate_tail(s: &str, max_width: usize) -> Cow<'_, str> {
    if s.width() <= max_width {
        return Cow::Borrowed(s);
    }
    let budget = max_width.saturating_sub(TRUNCATE_PREFIX.width());
    let mut used = 0;
    let mut start = s.len();
    for (i, c) in s.char_indices().rev() {
        let w = c.width().unwrap_or(0);
        if used + w > budget {
            break;
        }
        used += w;
        start = i;
    }
    Cow::Owned(format!("{TRUNCATE_PREFIX}{}", &s[start..]))
}

fn name_of(folder: &str) -> &str {
    folder.rsplit(['/', '\\']).next().unwrap_or(folder)
}

fn ahead(host: &str) -> String {
    format!("{host}:")
}

/// `host:folder:branch` cut to `room`, without what is not there. The host stays, since the
/// user has to know which machine he works on. The start of the folder goes first and then the
/// branch, which says little without the name of its folder.
fn place(host: Option<&str>, folder: &str, branch: Option<&str>, room: usize) -> String {
    let named = host.map(ahead).unwrap_or_default();
    let left = room.saturating_sub(named.width());
    if let Some(host) = host
        && left < TRUNCATE_PREFIX.width()
    {
        return truncate_label(host, room);
    }
    let cut = |branch: Option<&str>| {
        let parts = once(folder).chain(branch);
        truncate_tail(&parts.collect::<Vec<_>>().join(":"), left).into_owned()
    };
    let fits =
        |branch: &&str| cut(Some(branch)).ends_with(&format!("{}:{branch}", name_of(folder)));
    named + &cut(branch.filter(fits))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repaint::expect::QUIET;
    use test_case::test_case;

    const FLASH_TTL: Duration = Duration::from_secs(3600);
    const FLASH_MSG: &str = "Copied";
    const EXPECT_FLASH: &str = "a queued message has to reach the bar";
    const EXPECT_EVERY_MESSAGE: &str = "every flashed message has to be shown, in order";
    const EXPECT_DRAINS: &str = "the bar has to end up empty";
    const EXPECT_IDLE: &str = "nothing waiting means no frames to claim";
    const EXPECT_TICKING: &str = "a waiting message has to claim the frames that advance it";
    const EXPECT_NEWEST: &str = "a flash answers the user's last action, not an earlier one";
    const LONG_FOLDER: &str = "~/projects/a/rather/deep/folder/for/this/repository";
    const LONG_BRANCH: &str = "feature/branch";
    const LONG_FLASH: &str =
        "a plugin wrote part of this shell line: retype it yourself in a fresh input";
    const BAR_WIDTH: u16 = 120;
    const MODEL_ID: &str = "test-model";
    const CONTEXT_SIZE: u32 = 12_000;
    const CHAT_COST: f64 = 0.25;
    const CHAT_COST_TEXT: &str = "$0.250";
    const SESSION_COST: f64 = 1.5;
    const SESSION_COST_TEXT: &str = "\u{03a3}$1.500";
    const SIGMA: char = '\u{03a3}';
    const RETRY_MESSAGE: &str = "rate limited";
    const RETRY_ATTEMPT: u32 = 2;
    const COUNTDOWN: &str = "retrying in";
    const STILL: Motion = Motion {
        working: false,
        retry: None,
        trouble: None,
    };
    /// Long enough that the countdown cannot lapse mid-render.
    const RETRY_DELAY: Duration = Duration::from_secs(600);

    fn render(global_cost: Option<f64>, show_global: bool, yolo: bool) -> String {
        render_status(&Status::Idle, global_cost, show_global, yolo)
    }

    fn render_status(
        status: &Status,
        global_cost: Option<f64>,
        show_global: bool,
        yolo: bool,
    ) -> String {
        draw(&context(status, global_cost, show_global, yolo))
    }

    fn draw(ctx: &StatusBarContext<'_>) -> String {
        draw_bar(&StatusBar::new(FLASH_TTL), ctx)
    }

    fn draw_bar(bar: &StatusBar, ctx: &StatusBarContext<'_>) -> String {
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(BAR_WIDTH, 1)).unwrap();
        terminal.draw(|f| bar.view(f, f.area(), ctx)).unwrap();
        crate::components::buffer_text(terminal.backend().buffer())
    }

    fn context<'a>(
        status: &'a Status,
        global_cost: Option<f64>,
        show_global: bool,
        yolo: bool,
    ) -> StatusBarContext<'a> {
        StatusBarContext {
            status,
            motion: STILL,
            folder: "",
            branch: None,
            mode_label: "build".into(),
            mode_style: Style::new(),
            model_id: MODEL_ID,
            stats: UsageStats {
                global_cost,
                context_size: CONTEXT_SIZE,
                cost: Some(CHAT_COST),
                list_cost: None,
                subsidy_source: None,
                context_window: crate::components::TEST_CONTEXT_WINDOW,
                show_global,
            },
            auto_scroll: true,
            chat_name: None,
            thinking_label: None,
            fast: false,
            workflow: false,
            restricted: false,
            yolo,
            plugin_segments: Vec::new(),
        }
    }

    /// A restricted folder says so for the whole session: the startup card is
    /// long gone by the time the user wonders why their project config did
    /// nothing.
    #[test_case(true  => true  ; "a_restricted_folder_says_so")]
    #[test_case(false => false ; "a_trusted_folder_stays_quiet")]
    fn the_bar_advertises_restricted(restricted: bool) -> bool {
        let mut ctx = context(&Status::Idle, None, false, false);
        ctx.restricted = restricted;

        draw(&ctx).contains(RESTRICTED_LABEL.trim())
    }

    #[test]
    fn plugin_segments_render_with_their_style() {
        let mut ctx = context(&Status::Idle, None, false, false);
        ctx.plugin_segments = vec![("2 running".into(), "error".into())];

        let text = draw(&ctx);
        assert!(text.contains("[2 running]"), "{text}");
    }

    /// The sigma is the whole session's bill, and only the session can hand it
    /// over. Pricing the focused chat's counters instead (what the bar used to
    /// do) tells the user a paid session was free, or bills another chat's
    /// tokens at this model's rates. A lone chat has nothing extra to show.
    #[test_case(Some(SESSION_COST), true  => true  ; "subagents_add_the_session_total")]
    #[test_case(Some(SESSION_COST), false => false ; "single_chat_shows_its_own_cost_only")]
    #[test_case(None,               true  => false ; "unpriced_session_claims_nothing")]
    fn session_total_appears_only_when_there_is_one_to_show(
        global_cost: Option<f64>,
        show_global: bool,
    ) -> bool {
        let text = render(global_cost, show_global, false);
        assert_eq!(text.matches(CHAT_COST_TEXT).count(), 1, "{text}");
        let shown = text.matches(SESSION_COST_TEXT).count() == 1;
        assert_eq!(
            text.contains(SIGMA),
            shown,
            "a sigma carrying another number is a misrender: {text}"
        );
        shown
    }

    /// Yolo now outlives the process that turned it on, so the one-shot flash
    /// is no longer enough to tell the user their prompts are being skipped.
    #[test_case(true  => true  ; "a_bypassed_session_says_so")]
    #[test_case(false => false ; "a_prompting_session_stays_quiet")]
    fn the_bar_advertises_yolo(yolo: bool) -> bool {
        render(None, false, yolo).contains(YOLO_LABEL.trim())
    }

    /// The path and the model are there all day, so a message answering
    /// what the user just did is read in full before them.
    #[test]
    fn a_flash_pushes_the_path_and_model_aside() {
        let mut bar = StatusBar::new(FLASH_TTL);
        bar.flash(LONG_FLASH.into());
        let mut ctx = context(&Status::Idle, None, false, false);
        (ctx.folder, ctx.branch) = (LONG_FOLDER, Some(LONG_BRANCH));

        let text = draw_bar(&bar, &ctx);

        assert!(text.contains(&format!("{LONG_FLASH} ")), "{text}");
    }

    #[test]
    fn an_error_does_not_hide_yolo() {
        let status = Status::Error {
            message: "something went wrong".into(),
            since: Instant::now(),
        };
        let text = render_status(&status, None, false, true);
        assert!(text.contains(YOLO_LABEL.trim()), "{text}");
    }

    #[test_case(None, None, "~/app" ; "no_repository")]
    #[test_case(None, Some("main"), "~/app:main" ; "a_repository")]
    #[test_case(Some("box"), None, "box:~/app" ; "on_another_host")]
    #[test_case(Some("box"), Some("main"), "box:~/app:main" ; "a_repository_on_another_host")]
    fn the_bar_says_where_the_session_works(
        host: Option<&str>,
        branch: Option<&str>,
        expected: &str,
    ) {
        let mut bar = StatusBar::new(FLASH_TTL);
        if let Some(host) = host {
            bar.name_host(&host.into());
        }
        let mut ctx = context(&Status::Idle, None, false, false);
        (ctx.folder, ctx.branch) = ("~/app", branch);

        let text = draw_bar(&bar, &ctx);

        assert!(text.contains(&format!(" {expected} ")), "{text}");
    }

    #[test_case(Some("box"), 24, "box:~/work/app:main" ; "all_of_it")]
    #[test_case(Some("box"), 14, "box:..app:main" ; "without_the_start_of_the_folder")]
    #[test_case(Some("box"), 13, "box:..ork/app" ; "without_the_branch")]
    #[test_case(Some("box"), 9, "box:..app" ; "the_names_of_host_and_folder")]
    #[test_case(Some("box"), 5, "box" ; "the_name_of_the_host")]
    #[test_case(Some("box"), 2, "b\u{2026}" ; "the_start_of_that")]
    #[test_case(None, 10, "..app:main" ; "here_without_its_start")]
    #[test_case(None, 9, "..ork/app" ; "here_without_the_branch")]
    #[test_case(None, 5, "..app" ; "here_the_name_of_the_folder")]
    fn a_place_keeps_its_host_and_gives_up_the_start_of_the_rest(
        host: Option<&str>,
        room: usize,
        expected: &str,
    ) {
        let place = place(host, "~/work/app", Some("main"), room);
        assert_eq!(place, expected);
    }

    #[test]
    fn a_long_folder_leaves_the_name_of_the_host() {
        let mut bar = StatusBar::new(FLASH_TTL);
        bar.name_host(&"box".into());
        let folder = LONG_FOLDER.repeat(3);
        let mut ctx = context(&Status::Idle, None, false, false);
        ctx.auto_scroll = false;
        (ctx.folder, ctx.branch) = (folder.as_str(), Some(LONG_BRANCH));

        let text = draw_bar(&bar, &ctx);

        assert!(text.contains(" auto-scroll paused box:.."), "{text}");
        assert!(text.contains("repository:feature/branch "), "{text}");
    }

    /// The bar has room for either of them in full.
    #[test]
    fn a_long_model_goes_ahead_of_the_place() {
        let model = "provider/a-model-with-a-name-of-more-than-half-of-the-room-there-is";
        let mut ctx = context(&Status::Idle, None, false, false);
        (ctx.folder, ctx.branch) = (LONG_FOLDER, Some(LONG_BRANCH));
        ctx.model_id = model;

        let text = draw(&ctx);

        assert!(text.contains(model), "{text}");
        assert!(text.contains("repository "), "{text}");
    }

    #[test_case("~/projects/maki:main", 30, "~/projects/maki:main" ; "fits_untouched")]
    #[test_case("~/projects/maki:main", 10, "..aki:main"           ; "ascii_tail")]
    #[test_case("~/文档/proj:分支", 8, "..j:分支"                  ; "cjk_path_and_branch")]
    #[test_case("release/🚀-v2", 6, "..-v2"                        ; "emoji_branch")]
    #[test_case("abc", 2, ".."                                     ; "prefix_only")]
    #[test_case("", 0, ""                                          ; "empty")]
    fn truncate_tail_cases(input: &str, max_width: usize, expected: &str) {
        assert_eq!(truncate_tail(input, max_width), expected);
    }

    /// Once the flash is gone nothing clears the debt, so only the tick that
    /// removes it may report a change, or the loop never settles. The two
    /// lifetimes stand in for time passing: rewinding an `Instant` by an hour
    /// panics on a machine that booted less than an hour ago.
    #[test_case(false, FLASH_TTL      => Dirty::NO  ; "no_flash")]
    #[test_case(true,  FLASH_TTL      => Dirty::NO  ; "flash_still_visible")]
    #[test_case(true,  Duration::ZERO => Dirty::YES ; "flash_expired")]
    fn clear_expired_hint_owes_the_frame_only_once(flashing: bool, ttl: Duration) -> Dirty {
        let mut bar = StatusBar::new(ttl);
        if flashing {
            bar.flash(FLASH_MSG.into());
        }

        let first = bar.clear_expired_hint();
        assert_eq!(bar.clear_expired_hint(), Dirty::NO, "{QUIET}");
        first
    }

    /// A toggle says what just happened, and the user is looking when it
    /// does. Queuing these would answer the press before last.
    #[test]
    fn flashing_replaces_what_is_showing() {
        let mut bar = StatusBar::new(FLASH_TTL);

        bar.flash("enabled".into());
        bar.flash("disabled".into());

        assert_eq!(bar.flash_text(), Some("disabled"), "{EXPECT_NEWEST}");
        assert_eq!(bar.cadence(&STILL), Cadence::IDLE, "{EXPECT_IDLE}");
    }

    #[test]
    fn every_queued_message_gets_its_turn() {
        let mut bar = StatusBar::new(Duration::ZERO);
        let msgs = ["first", "second", "third"];

        for msg in msgs {
            bar.queue_flash((*msg).into());
        }

        let mut seen = Vec::new();
        for _ in 0..msgs.len() {
            seen.push(bar.flash_text().expect(EXPECT_FLASH).to_owned());
            let _ = bar.clear_expired_hint();
        }

        assert_eq!(seen, msgs, "{EXPECT_EVERY_MESSAGE}");
        assert_eq!(bar.flash_text(), None, "{EXPECT_DRAINS}");
    }

    #[test]
    fn a_queue_claims_frames() {
        let mut bar = StatusBar::new(FLASH_TTL);
        bar.queue_flash(FLASH_MSG.into());
        assert_eq!(bar.cadence(&STILL), Cadence::IDLE, "{EXPECT_IDLE}");

        bar.queue_flash(FLASH_MSG.into());

        assert_eq!(bar.cadence(&STILL), Cadence::SPINNER, "{EXPECT_TICKING}");
    }

    #[test]
    fn clearing_hands_the_line_to_what_is_waiting() {
        let mut bar = StatusBar::new(FLASH_TTL);
        bar.queue_flash("first".into());
        bar.queue_flash("second".into());

        bar.clear_flash();
        assert_eq!(bar.flash_text(), Some("second"), "{EXPECT_EVERY_MESSAGE}");

        bar.clear_flash();
        assert_eq!(bar.flash_text(), None, "{EXPECT_DRAINS}");
        assert_eq!(bar.cadence(&STILL), Cadence::IDLE, "{EXPECT_IDLE}");
    }

    /// A key rotation and a shrunk output budget both retry with no delay, so
    /// their banner has nothing to count down and must not freeze on "in 0s".
    #[test_case(Duration::ZERO => false ; "an_instant_retry_has_no_countdown")]
    #[test_case(RETRY_DELAY    => true  ; "a_delayed_retry_counts_down")]
    fn the_retry_banner_counts_down_only_when_there_is_a_wait(delay: Duration) -> bool {
        let retry = RetryInfo {
            attempt: RETRY_ATTEMPT,
            message: RETRY_MESSAGE.into(),
            deadline: Instant::now() + delay,
        };
        let mut ctx = context(&Status::Streaming, None, false, false);
        ctx.motion.retry = Some(&retry);

        let text = draw(&ctx);
        assert!(text.contains(RETRY_MESSAGE), "{text}");
        assert!(
            text.contains(&format!("(#{RETRY_ATTEMPT})")),
            "the attempt number survives either way: {text}"
        );
        text.contains(COUNTDOWN)
    }

    #[test_case(false ; "still")]
    #[test_case(true  ; "working")]
    fn a_spinner_is_drawn_exactly_while_the_bar_claims_frames(working: bool) {
        let bar = StatusBar::new(FLASH_TTL);
        let still = context(&Status::Idle, None, false, false);
        let mut ctx = context(&Status::Idle, None, false, false);
        ctx.motion = Motion {
            working,
            retry: None,
            trouble: None,
        };
        let drawn = draw_bar(&bar, &ctx) != draw_bar(&bar, &still);
        let ticking = bar.cadence(&ctx.motion) == Cadence::SPINNER;
        assert_eq!((drawn, ticking), (working, working));
    }

    impl StatusBar {
        pub fn flash_text(&self) -> Option<&str> {
            self.flash.as_ref().map(|(s, _)| s.as_str())
        }
    }
}
