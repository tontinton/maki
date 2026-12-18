use std::borrow::Cow;
use std::collections::{HashSet, VecDeque};
use std::env;
use std::path::Path;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, sync_channel};
use std::time::{Duration, Instant};

use super::{RetryInfo, Status};

use crate::animation::spinner_frame;
use crate::theme;

use maki_config::StatusBarSegment;
use maki_providers::format_tokens;
use notify::{Config, Error, Event, EventKindMask, RecommendedWatcher, RecursiveMode, Watcher};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use tracing::warn;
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
    pub restoring: bool,
    pub retry: Option<&'a RetryInfo>,
}

pub struct StatusBarContext<'a> {
    pub status: &'a Status,
    pub motion: Motion<'a>,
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
    cwd_branch: String,
    pub flash_duration: Duration,
    hidden: HashSet<StatusBarSegment>,
    branch_update_rx: Option<Receiver<()>>,
    /// Nobody reads this. It is here so it dies with the bar, and dropping it
    /// stops notify's event thread and closes the inotify fd. Every session
    /// builds its own bar, so a watcher that outlives it leaks a thread.
    _branch_watcher: Option<RecommendedWatcher>,
}

impl StatusBar {
    #[cfg(test)]
    pub fn new(flash_duration: Duration) -> Self {
        Self::with_hidden(flash_duration, HashSet::new())
    }

    pub fn with_hidden(flash_duration: Duration, hidden: HashSet<StatusBarSegment>) -> Self {
        let (branch_update_rx, branch_watcher) = watch_branch().unzip();
        Self {
            flash: None,
            queued: VecDeque::new(),
            started_at: Instant::now(),
            cwd_branch: cwd_branch_label(),
            flash_duration,
            hidden,
            branch_update_rx,
            _branch_watcher: branch_watcher,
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

    #[cfg(test)]
    pub fn flash_text(&self) -> Option<&str> {
        self.flash.as_ref().map(|(s, _)| s.as_str())
    }

    pub fn refresh_cwd(&mut self) {
        self.cwd_branch = cwd_branch_label();
        (self.branch_update_rx, self._branch_watcher) = watch_branch().unzip();
    }

    pub fn poll_branch_update(&mut self) -> Dirty {
        let Some(rx) = &self.branch_update_rx else {
            return Dirty::NO;
        };
        if rx.try_iter().next().is_none() {
            return Dirty::NO;
        }
        let branch = cwd_branch_label();
        let changed = branch != self.cwd_branch;
        self.cwd_branch = branch;
        Dirty::from(changed)
    }

    /// Takes down what is showing and hands the line to the next waiting
    /// message. The queue is kept on purpose: a turn ending makes a hint like
    /// "press esc again" stale, but not a startup warning nobody read yet.
    pub fn clear_flash(&mut self) {
        self.show_next();
    }

    pub fn clear_expired_hint(&mut self) -> Dirty {
        if self
            .flash
            .as_ref()
            .is_none_or(|(_, t)| t.elapsed() < self.flash_duration)
        {
            return Dirty::NO;
        }
        self.show_next();
        Dirty::YES
    }

    /// The one way a message leaves the line, so none can leave it without
    /// handing it to the next.
    fn show_next(&mut self) {
        self.flash = self.queued.pop_front().map(|msg| (msg, Instant::now()));
    }

    /// A queue claims frames too. Startup fills it and then the UI sits idle,
    /// so without frames the next message would never get its turn.
    pub fn cadence(&self, motion: &Motion) -> Cadence {
        Cadence::when(
            motion.working || motion.restoring || motion.retry.is_some() || !self.queued.is_empty(),
            Cadence::SPINNER,
        )
    }

    pub fn view(&self, frame: &mut Frame, area: Rect, ctx: &StatusBarContext) {
        let mut left_spans = Vec::new();

        if ctx.motion.working {
            let ch = spinner_frame(self.started_at.elapsed().as_millis());
            left_spans.push(Span::styled(format!(" {ch}"), theme::current().spinner));
        }

        if ctx.motion.restoring {
            let ch = spinner_frame(self.started_at.elapsed().as_millis());
            left_spans.push(Span::styled(
                format!(" {ch}"),
                theme::current().status_notice,
            ));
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

        let mut right_spans = Vec::new();

        // A flash answers what the user just did, while the path and the
        // model sit there all day. So they shrink to make room for it, one
        // space away, or a cut path reads like the end of the message.
        let flash_span = self
            .flash
            .as_ref()
            .map(|(msg, _)| Span::styled(format!(" {msg} "), theme::current().status_notice));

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
                let left_width: usize = left_spans
                    .iter()
                    .chain(flash_span.iter())
                    .map(Span::width)
                    .sum();
                right_spans = self.render_right_segments(ctx, yolo_span, area.width, left_width);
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

    fn render_right_segments<'a>(
        &'a self,
        ctx: &'a StatusBarContext<'a>,
        yolo_span: Option<Span<'static>>,
        area_width: u16,
        left_width: usize,
    ) -> Vec<Span<'a>> {
        let show = |seg| !self.hidden.contains(&seg);
        let dim = theme::current().status_dim;
        let fg = Style::new().fg(theme::current().foreground);

        let mut rest_spans = Vec::new();

        if show(StatusBarSegment::Thinking)
            && let Some(ref label) = ctx.thinking_label
        {
            rest_spans.push(Span::styled(format!(" [{label}]"), dim));
        }
        if show(StatusBarSegment::Fast) && ctx.fast {
            rest_spans.push(Span::styled(FAST_LABEL, dim));
        }
        if show(StatusBarSegment::Workflow) && ctx.workflow {
            rest_spans.push(Span::styled(WORKFLOW_LABEL, dim));
        }
        if ctx.restricted {
            rest_spans.push(Span::styled(RESTRICTED_LABEL, dim));
        }
        if show(StatusBarSegment::Plugins) {
            for (text, style) in &ctx.plugin_segments {
                rest_spans.push(Span::styled(
                    format!(" [{text}]"),
                    theme::style_by_name(style),
                ));
            }
        }
        rest_spans.extend(yolo_span);

        let mut metrics = String::new();
        if show(StatusBarSegment::Context) {
            let pct = if ctx.stats.context_window > 0 {
                (ctx.stats.context_size as f64 / ctx.stats.context_window as f64 * 100.0) as u32
            } else {
                0
            };
            metrics.push_str(&format!(
                "  {}/{} ({}%)",
                format_tokens(ctx.stats.context_size),
                format_tokens(ctx.stats.context_window),
                pct,
            ));
        }
        if show(StatusBarSegment::Cost)
            && let Some(cost) = ctx.stats.cost
        {
            metrics.push_str(&format!(" ${cost:.3}"));
            if show(StatusBarSegment::Subsidy)
                && let (Some(list), Some(source)) = (ctx.stats.list_cost, &ctx.stats.subsidy_source)
                && list > 0.0
            {
                metrics.push_str(&format!(" (~${list:.3} {source})"));
            }
        }
        if !metrics.is_empty() {
            metrics.push(' ');
            rest_spans.push(Span::styled(metrics, fg));
        }

        if show(StatusBarSegment::GlobalCost)
            && let Some(global) = ctx.stats.global_cost.filter(|_| ctx.stats.show_global)
        {
            let prefix = if rest_spans.last().is_some_and(|s| s.content.ends_with(' ')) {
                " "
            } else {
                "  "
            };
            rest_spans.push(Span::styled(format!("{prefix}\u{03a3}${global:.3} "), fg));
        }

        let show_cwd = show(StatusBarSegment::Cwd);
        let show_model = show(StatusBarSegment::Model);
        let has_cwd_model_sep = show_cwd && show_model;
        let has_trailing_space = (show_cwd || show_model || !rest_spans.is_empty())
            && !rest_spans.last().is_some_and(|s| s.content.ends_with(' '));

        let reserved = left_width
            + rest_spans.iter().map(Span::width).sum::<usize>()
            + if has_cwd_model_sep {
                CWD_MODEL_SEPARATOR.width()
            } else {
                0
            }
            + usize::from(has_trailing_space);
        let available = (area_width as usize).saturating_sub(reserved);

        let mut spans = Vec::new();
        match (show_cwd, show_model) {
            (true, true) => {
                let model = truncate_tail(ctx.model_id, available / 2);
                let cwd = truncate_tail(&self.cwd_branch, available.saturating_sub(model.width()));
                spans.push(Span::styled(cwd, dim));
                spans.push(Span::raw(CWD_MODEL_SEPARATOR));
                spans.push(Span::styled(model, dim));
            }
            (true, false) => {
                let cwd = truncate_tail(&self.cwd_branch, available);
                spans.push(Span::styled(cwd, dim));
            }
            (false, true) => {
                let model = truncate_tail(ctx.model_id, available);
                spans.push(Span::styled(model, dim));
            }
            (false, false) => {}
        }
        spans.append(&mut rest_spans);
        if has_trailing_space {
            spans.push(Span::raw(" "));
        }
        spans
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

fn collapse_home(path: &str) -> String {
    let Some(home) = maki_storage::paths::home() else {
        return path.to_string();
    };
    collapse_home_with(path, &home.to_string_lossy())
}

fn collapse_home_with(path: &str, home: &str) -> String {
    path.strip_prefix(home)
        .map(|rest| format!("~{rest}"))
        .unwrap_or_else(|| path.to_string())
}

fn cwd_branch_label() -> String {
    let cwd = env::current_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| ".".into());
    let label = collapse_home(&cwd);
    match detect_branch(&cwd) {
        Some(branch) => format!("{label}:{branch}"),
        None => label,
    }
}

fn detect_branch(cwd: &str) -> Option<String> {
    let head = std::fs::read_to_string(find_git_dir(Path::new(cwd))?.join("HEAD")).ok()?;
    let head = head.trim();
    head.strip_prefix("ref: refs/heads/")
        .map(str::to_string)
        .or_else(|| Some(head.get(..7)?.to_string()))
}

fn find_git_dir(cwd: &Path) -> Option<std::path::PathBuf> {
    let mut dir = cwd;
    loop {
        let git = dir.join(".git");
        if git.is_dir() {
            return Some(git);
        }
        if let Ok(contents) = std::fs::read_to_string(&git) {
            let path = contents.trim().strip_prefix("gitdir: ")?.trim_start();
            let path = Path::new(path);
            return Some(if path.is_absolute() {
                path.to_path_buf()
            } else {
                dir.join(path)
            });
        }
        dir = dir.parent()?;
    }
}

/// Access events are left out. Reading `HEAD` is one, so a watcher that
/// took them would wake the poll that reads it, and that read would wake
/// it again, every tick for as long as the app runs.
fn watch_branch() -> Option<(Receiver<()>, RecommendedWatcher)> {
    let cwd = env::current_dir().ok()?;
    let git_dir = find_git_dir(&cwd)?;
    let (tx, rx) = sync_channel(1);
    let on_event = move |res: Result<Event, _>| {
        if res.is_ok_and(|e| e.paths.iter().any(|p| p.ends_with("HEAD"))) {
            let _ = tx.try_send(());
        }
    };
    let config = Config::default().with_event_kinds(EventKindMask::CORE);
    let unavailable = |e: &Error| {
        warn!(error = %e, git_dir = %git_dir.display(), "git branch watcher unavailable");
    };
    let mut watcher = RecommendedWatcher::new(on_event, config)
        .inspect_err(unavailable)
        .ok()?;
    watcher
        .watch(&git_dir, RecursiveMode::NonRecursive)
        .inspect_err(unavailable)
        .ok()?;
    Some((rx, watcher))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::repaint::expect::QUIET;
    use tempfile::TempDir;
    use test_case::test_case;

    const FLASH_TTL: Duration = Duration::from_secs(3600);
    const FLASH_MSG: &str = "Copied";
    const EXPECT_FLASH: &str = "a queued message has to reach the bar";
    const EXPECT_EVERY_MESSAGE: &str = "every flashed message has to be shown, in order";
    const EXPECT_DRAINS: &str = "the bar has to end up empty";
    const EXPECT_IDLE: &str = "nothing waiting means no frames to claim";
    const EXPECT_TICKING: &str = "a waiting message has to claim the frames that advance it";
    const EXPECT_NEWEST: &str = "a flash answers the user's last action, not an earlier one";
    const STALE_BRANCH: &str = "/nowhere:gone";
    const LONG_CWD: &str = "~/projects/a/rather/deep/folder/for/this/repository:feature/branch";
    const LONG_FLASH: &str =
        "a plugin wrote part of this shell line: retype it yourself in a fresh input";
    const SHORT_CWD: &str = "~/repo:main";
    const LONG_MODEL: &str =
        "a-very-long-model-identifier-that-would-otherwise-be-truncated-in-half";
    const THINKING_LABEL: &str = "high";
    const THINKING_BADGE: &str = "[high]";
    const PLUGIN_TEXT: &str = "p1";
    const PLUGIN_BADGE: &str = "[p1]";
    const SUBSIDY_COST: f64 = 0.5;
    const SUBSIDY_SOURCE: &str = "Max";
    const CONTEXT_TEXT: &str = "12.0k/200.0k (6%)";
    const WIDE_BAR_WIDTH: u16 = 160;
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
        restoring: false,
        retry: None,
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
        bar.cwd_branch = LONG_CWD.into();
        bar.flash(LONG_FLASH.into());

        let text = draw_bar(&bar, &context(&Status::Idle, None, false, false));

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

    #[test_case("/home/user/projects/app", "/home/user", "~/projects/app" ; "inside_home")]
    #[test_case("/tmp/other", "/home/user", "/tmp/other"                  ; "outside_home")]
    #[test_case("/home/user", "/home/user", "~"                           ; "exact_home")]
    fn collapse_home_cases(path: &str, home: &str, expected: &str) {
        assert_eq!(collapse_home_with(path, home), expected);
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

    fn tmp_with_head(content: Option<&str>) -> (TempDir, String) {
        let dir = TempDir::new().unwrap();
        if let Some(head) = content {
            let git = dir.path().join(".git");
            fs::create_dir(&git).unwrap();
            fs::write(git.join("HEAD"), head).unwrap();
        }
        let path = dir.path().to_string_lossy().into_owned();
        (dir, path)
    }

    #[test]
    fn detect_branch_from_worktree() {
        let dir = TempDir::new().unwrap();
        let wt_head = dir.path().join("main/.git/worktrees/wt");
        fs::create_dir_all(&wt_head).unwrap();
        fs::write(dir.path().join("main/.git/HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::write(wt_head.join("HEAD"), "ref: refs/heads/db/worktree-branch\n").unwrap();
        let wt = dir.path().join("wt");
        fs::create_dir(&wt).unwrap();
        fs::write(wt.join(".git"), format!("gitdir: {}\n", wt_head.display())).unwrap();
        assert_eq!(
            detect_branch(&wt.to_string_lossy()),
            Some("db/worktree-branch".to_string())
        );
    }

    #[test_case(Some("ref: refs/heads/feature/foo\n"), Some("feature/foo") ; "regular_ref")]
    #[test_case(Some("abc1234deadbeef\n"),            Some("abc1234")      ; "detached_head")]
    #[test_case(None,                                 None                 ; "no_git_dir")]
    fn detect_branch_cases(head: Option<&str>, expected: Option<&str>) {
        let (_dir, path) = tmp_with_head(head);
        assert_eq!(detect_branch(&path), expected.map(String::from));
    }

    #[test]
    fn detect_branch_from_subdirectory() {
        let (_dir, path) = tmp_with_head(Some("ref: refs/heads/main\n"));
        let sub = Path::new(&path).join("sub");
        fs::create_dir(&sub).unwrap();
        assert_eq!(
            detect_branch(&sub.to_string_lossy()),
            Some("main".to_string())
        );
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

    /// The watcher fires for any write near `.git/HEAD`, most of which leave
    /// the branch alone, so repainting on each one means a repaint per commit,
    /// stash and index refresh while a build touches the repo. Either way the
    /// poll has to leave the bounded channel empty, or the watcher's
    /// `try_send` drops the next real switch.
    #[test_case(false => Dirty::NO  ; "unchanged_branch")]
    #[test_case(true  => Dirty::YES ; "switched_branch")]
    fn poll_branch_update_reports_only_real_changes(stale: bool) -> Dirty {
        let label = cwd_branch_label();
        let (tx, rx) = sync_channel(1);
        let mut bar = StatusBar::new(FLASH_TTL);
        bar.cwd_branch = if stale {
            STALE_BRANCH.into()
        } else {
            label.clone()
        };
        bar.branch_update_rx = Some(rx);
        tx.send(()).unwrap();

        let dirty = bar.poll_branch_update();
        assert_eq!(bar.cwd_branch, label);
        assert!(
            tx.try_send(()).is_ok(),
            "a full channel makes the watcher drop the next switch"
        );
        dirty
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

    #[test_case(false, false ; "still")]
    #[test_case(true,  false ; "working")]
    #[test_case(false, true  ; "restoring")]
    fn a_spinner_is_drawn_exactly_while_the_bar_claims_frames(working: bool, restoring: bool) {
        let bar = StatusBar::new(FLASH_TTL);
        let still = context(&Status::Idle, None, false, false);
        let mut ctx = context(&Status::Idle, None, false, false);
        ctx.motion = Motion {
            working,
            restoring,
            retry: None,
        };
        let drawn = draw_bar(&bar, &ctx) != draw_bar(&bar, &still);
        let ticking = bar.cadence(&ctx.motion) == Cadence::SPINNER;
        let moving = working || restoring;
        assert_eq!((drawn, ticking), (moving, moving));
    }

    #[test]
    fn clear_flash_removes_flash() {
        let mut bar = StatusBar::new(Duration::from_secs(999));
        bar.flash("Copied".into());
        bar.clear_flash();
        assert!(bar.flash.is_none());
    }

    fn draw_bar_width(bar: &StatusBar, ctx: &StatusBarContext<'_>, width: u16) -> String {
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, 1)).unwrap();
        terminal.draw(|f| bar.view(f, f.area(), ctx)).unwrap();
        crate::components::buffer_text(terminal.backend().buffer())
    }

    fn full_context<'a>(status: &'a Status) -> StatusBarContext<'a> {
        let mut ctx = context(status, Some(SESSION_COST), true, true);
        ctx.thinking_label = Some(THINKING_LABEL.into());
        ctx.fast = true;
        ctx.workflow = true;
        ctx.restricted = true;
        ctx.plugin_segments = vec![(PLUGIN_TEXT.into(), "status_dim".into())];
        ctx.stats.list_cost = Some(SUBSIDY_COST);
        ctx.stats.subsidy_source = Some(Arc::from(SUBSIDY_SOURCE));
        ctx
    }

    #[test_case(
        &[],
        &[SHORT_CWD, MODEL_ID, THINKING_BADGE, FAST_LABEL, WORKFLOW_LABEL, RESTRICTED_LABEL, PLUGIN_BADGE, YOLO_LABEL, CONTEXT_TEXT, CHAT_COST_TEXT, SUBSIDY_SOURCE, SESSION_COST_TEXT],
        &[]
        ; "default_shows_every_segment"
    )]
    #[test_case(
        &[StatusBarSegment::Subsidy, StatusBarSegment::GlobalCost],
        &[SHORT_CWD, MODEL_ID, RESTRICTED_LABEL, YOLO_LABEL, CONTEXT_TEXT, CHAT_COST_TEXT],
        &[SUBSIDY_SOURCE, SESSION_COST_TEXT]
        ; "hides_subsidy_and_global_cost"
    )]
    #[test_case(
        &[StatusBarSegment::Cwd, StatusBarSegment::Thinking, StatusBarSegment::Fast, StatusBarSegment::Workflow, StatusBarSegment::Plugins],
        &[MODEL_ID, RESTRICTED_LABEL, YOLO_LABEL, CONTEXT_TEXT, CHAT_COST_TEXT],
        &[SHORT_CWD, THINKING_BADGE, FAST_LABEL, WORKFLOW_LABEL, PLUGIN_BADGE]
        ; "hides_cwd_and_optional_badges_while_keeping_safety_badges"
    )]
    #[test_case(
        &[StatusBarSegment::Context, StatusBarSegment::Cost],
        &[SHORT_CWD, MODEL_ID, RESTRICTED_LABEL, YOLO_LABEL, SESSION_COST_TEXT],
        &[CONTEXT_TEXT, CHAT_COST_TEXT, SUBSIDY_SOURCE]
        ; "hiding_cost_also_hides_subsidy"
    )]
    #[test_case(
        StatusBarSegment::ALL,
        &[RESTRICTED_LABEL, YOLO_LABEL],
        &[SHORT_CWD, MODEL_ID, CONTEXT_TEXT, CHAT_COST_TEXT, SUBSIDY_SOURCE, SESSION_COST_TEXT]
        ; "hiding_all_segments_keeps_safety_badges"
    )]
    fn status_bar_hide_filters_segments(
        hidden: &[StatusBarSegment],
        present: &[&str],
        absent: &[&str],
    ) {
        let mut bar = StatusBar::with_hidden(FLASH_TTL, hidden.iter().copied().collect());
        bar.cwd_branch = SHORT_CWD.into();
        let ctx = full_context(&Status::Idle);

        let text = draw_bar_width(&bar, &ctx, WIDE_BAR_WIDTH);
        for needle in present {
            assert!(text.contains(needle), "expected {needle:?} in {text:?}");
        }
        for needle in absent {
            assert!(
                !text.contains(needle),
                "did not expect {needle:?} in {text:?}"
            );
        }
    }

    #[test]
    fn default_spacing_matches_expected_layout() {
        let mut bar = StatusBar::new(FLASH_TTL);
        bar.cwd_branch = SHORT_CWD.into();
        let ctx = full_context(&Status::Idle);

        let text = draw_bar_width(&bar, &ctx, WIDE_BAR_WIDTH);
        let expected_right = format!(
            "{SHORT_CWD}{CWD_MODEL_SEPARATOR}{MODEL_ID} {THINKING_BADGE}{FAST_LABEL}{WORKFLOW_LABEL}{RESTRICTED_LABEL} {PLUGIN_BADGE}{YOLO_LABEL}  {CONTEXT_TEXT} {CHAT_COST_TEXT} (~${SUBSIDY_COST:.3} {SUBSIDY_SOURCE})  {SESSION_COST_TEXT} "
        );
        assert!(
            text.ends_with(&expected_right),
            "expected suffix:\n{expected_right:?}\ngot:\n{text:?}"
        );
    }

    #[test_case(&[]                       => false ; "with_cwd_truncates_model")]
    #[test_case(&[StatusBarSegment::Cwd]  => true  ; "hiding_cwd_gives_full_budget_to_model")]
    fn hiding_cwd_expands_model_budget(hidden: &[StatusBarSegment]) -> bool {
        let mut bar = StatusBar::with_hidden(FLASH_TTL, hidden.iter().copied().collect());
        bar.cwd_branch = LONG_CWD.into();
        let mut ctx = context(&Status::Idle, None, false, false);
        ctx.model_id = LONG_MODEL;
        draw_bar(&bar, &ctx).contains(LONG_MODEL)
    }
}
