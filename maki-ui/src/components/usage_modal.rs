use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use arc_swap::ArcSwapOption;

use crossterm::event::{KeyCode, KeyEvent};
use jiff::Timestamp;
use jiff::tz::TimeZone;
use maki_config::ClockFormat;
use maki_providers::{Model, ModelUsageRow, ProviderUsage, TokenUsage, format_tokens, model_cost};
use maki_storage::sessions::StoredTokenUsage;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use crate::components::ModalScroll;
use crate::components::keybindings::key;
use crate::components::modal::{BORDER, Modal};
use crate::components::scrollbar::{ScrollOwner, render_vertical_scrollbar};
use crate::repaint::{Dirty, Watch};
use crate::theme;

const TITLE: &str = " Token usage ";
const PREFIX: &str = "  ";
const QUOTA_LABEL: &str = "quota";
const TODAY_LABEL: &str = "today";
const SESSION_LABEL: &str = "this session";
/// Marks the provider the session runs on now, so the bare-id fallback and
/// the selected model's pricing in its section are legible.
const ACTIVE_MARK: &str = " (active)";
const SUB_LABEL_GAP: &str = "   ";
/// Continuation indent aligning quota lines under the value after `quota`.
const QUOTA_CONT: &str = "          ";
const MODEL_COL_MIN: usize = 16;
const NUM_COL: usize = 7;
const COL_GAP: usize = 2;
/// Space between a quota line's columns: label, share, detail, reset.
const QUOTA_GAP: usize = 4;
const NO_USAGE_ENDPOINT: &str = "no usage endpoint";
const HIT_LABEL: &str = "hit";
const NO_RATE: &str = "-";
const PERCENT: f64 = 100.0;
const HOUR: i64 = 3600;
const DAY: i64 = 24 * HOUR;
const WEEK: i64 = 7 * DAY;

/// Live provider quota fetch, shared from the event loop. A detached task
/// drops the answer into the slot, and [`UsageModal::poll`] is what notices.
#[derive(Clone)]
pub enum UsageFetchState {
    Loading,
    Ready(ProviderUsage),
    Unsupported,
    Error(String),
}

/// One provider's quota, keyed by slug, so `/usage` can show a balance for every
/// provider a session billed, not just the active one.
#[derive(Clone)]
pub struct ProviderQuota {
    pub slug: Arc<str>,
    /// What another host calls its provider. `None` for one of this machine, which
    /// [`provider_display`] names.
    pub name: Option<String>,
    pub state: UsageFetchState,
}

pub struct UsageModalContext<'a> {
    pub total: &'a TokenUsage,
    /// What the session billed, from [`maki_providers::session_cost`]. `None`
    /// means nothing here is priced, so the modal shows tokens only.
    pub total_cost: Option<f64>,
    /// What the session would have billed at the provider's published list
    /// price, shown next to `total_cost` only when `model` is subsidised.
    pub total_list_cost: Option<f64>,
    pub by_model: &'a HashMap<String, StoredTokenUsage>,
    pub model: &'a Model,
    pub fast: bool,
    pub clock_format: ClockFormat,
}

pub struct UsageModal {
    open: bool,
    scroll: ModalScroll,
    quota: Watch<Vec<ProviderQuota>>,
}

impl UsageModal {
    pub fn new() -> Self {
        Self {
            open: false,
            scroll: ModalScroll::new_top(),
            quota: Watch::default(),
        }
    }

    /// Picks up a finished quota fetch. Nothing wakes the loop when the task
    /// stores its result, so an unpolled modal sits on `Loading` until the
    /// user happens to press a key.
    pub fn poll(&mut self, slot: &ArcSwapOption<Vec<ProviderQuota>>) -> Dirty {
        if !self.open {
            return Dirty::NO;
        }
        self.quota.poll(slot.load_full())
    }

    pub fn is_open(&self) -> bool {
        self.open
    }

    pub fn toggle(&mut self) {
        self.open = !self.open;
        self.scroll.reset();
    }

    /// Keeps the last answer: `/usage` refetches on every open, and until that
    /// lands it beats a blank panel.
    pub fn close(&mut self) {
        self.open = false;
        self.scroll.reset();
    }

    pub fn scroll(&mut self, delta: i32) {
        self.scroll.scroll(delta);
    }

    pub fn scroll_to(&mut self, offset: u16) {
        self.scroll.scroll_to(offset);
    }

    pub fn handle_key(&mut self, key_event: KeyEvent) {
        if key_event.code == KeyCode::Esc || key::QUIT.matches(key_event) {
            self.close();
        }
        self.scroll.handle_key(key_event);
    }

    pub fn view(&mut self, frame: &mut Frame, area: Rect, ctx: &UsageModalContext) -> Rect {
        if !self.open {
            return Rect::default();
        }

        let theme = theme::current();
        let lines = build_lines(ctx, self.quota.get(), &theme);

        let total = lines.len() as u16;
        let content_cols = lines.iter().map(Line::width).max().unwrap_or(0) as u16;
        let modal = Modal {
            title: TITLE,
            width_percent: 60,
            min_width: content_cols + BORDER,
            max_height_percent: 70,
        };
        let (popup, inner) = modal.render(frame, area, total);
        let viewport_h = inner.height;
        self.scroll.update_dimensions(total, viewport_h);
        let scroll = self.scroll.offset();

        frame.render_widget(Paragraph::new(lines).scroll((scroll, 0)), inner);

        if total > viewport_h {
            render_vertical_scrollbar(
                frame,
                inner,
                ScrollOwner::Usage,
                u32::from(total),
                u32::from(scroll),
            );
        }

        let hint = Line::from(vec![
            Span::raw(" "),
            Span::styled("Ctrl+R", theme.keybind_key),
            Span::styled(" reload ", theme.tool_dim),
        ]);
        let hint_w = hint.width() as u16;
        let hint_area = Rect {
            x: popup.x + popup.width.saturating_sub(hint_w + 1),
            y: popup.y + popup.height.saturating_sub(1),
            width: hint_w,
            height: 1,
        };
        frame.render_widget(Paragraph::new(hint), hint_area);

        popup
    }
}

fn build_lines(
    ctx: &UsageModalContext,
    quotas: Option<&Vec<ProviderQuota>>,
    theme: &crate::theme::Theme,
) -> Vec<Line<'static>> {
    let mut lines: Vec<Line> = Vec::new();
    let fg = Style::new().fg(theme.foreground);

    lines.push(Line::from(Span::styled(
        format!("{PREFIX}Session total"),
        theme.keybind_section,
    )));

    lines.push(Line::from(totals_row(
        ctx.total,
        ctx.total_cost,
        ctx.total_list_cost,
        ctx.model.subsidy_source(),
        theme,
    )));

    let current = ctx.model.provider.as_ref();

    // One section per provider: the `quota` sub-section lives under the
    // provider name, the model table follows after a blank line. The provider
    // comes from the `provider/id` row key; only a provider-less
    // `add_model_usage` (never a real turn) can leave a slash-less key, which
    // reads as the current provider's.
    let mut groups: BTreeMap<&str, Vec<(&String, &StoredTokenUsage)>> = BTreeMap::new();
    for (id, usage) in ctx.by_model {
        let provider = id.split_once('/').map_or(current, |(p, _)| p);
        groups.entry(provider).or_default().push((id, usage));
    }

    let mut order: Vec<(&str, String)> = Vec::new();
    if let Some(quotas) = quotas {
        for q in quotas {
            let slug: &str = &q.slug;
            if !order.iter().any(|(known, _)| *known == slug) {
                let name = q.name.clone();
                order.push((slug, name.unwrap_or_else(|| provider_display(slug))));
            }
        }
    }
    for provider in groups.keys().copied() {
        if !order.iter().any(|(known, _)| *known == provider) {
            order.push((provider, provider_display(provider)));
        }
    }
    order.sort_by(|a, b| a.1.cmp(&b.1));

    for (provider, name) in order {
        let quota = quotas.and_then(|qs| qs.iter().find(|q| &*q.slug == provider));
        let rows = groups.get_mut(provider).filter(|rows| !rows.is_empty());
        if quota.is_none() && rows.is_none() {
            continue;
        }
        let active = provider == current;
        lines.push(Line::default());
        lines.push(Line::from(Span::styled(
            format!("{PREFIX}{}{}", name, if active { ACTIVE_MARK } else { "" }),
            theme.keybind_section,
        )));

        if let Some(q) = quota {
            lines.extend(quota_block(&q.state, theme, ctx.clock_format));
            if let UsageFetchState::Ready(ready) = &q.state
                && !ready.by_model_today.is_empty()
            {
                let model_w = model_col_width(ready.by_model_today.iter().map(|row| &row.model));
                lines.push(Line::default());
                lines.push(sublabel(TODAY_LABEL, theme));
                lines.push(Line::from(provider_by_model_header(model_w, theme)));
                for row in &ready.by_model_today {
                    lines.push(Line::from(provider_by_model_row(row, model_w, fg)));
                }
            }
        }

        let Some(rows) = rows else { continue };
        rows.sort_by_key(|(_, usage)| Reverse(usage.total()));
        let model_w = model_col_width(rows.iter().map(|(id, _)| model_display(id)));
        lines.push(Line::default());
        lines.push(sublabel(SESSION_LABEL, theme));
        lines.push(Line::from(header_row(model_w, theme)));
        for (id, usage) in rows.iter() {
            let cost = model_cost(id, usage, ctx.model, ctx.fast);
            lines.push(Line::from(model_row(
                model_display(id),
                usage,
                cost,
                model_w,
                fg,
                theme.status_dim,
            )));
        }
    }

    lines
}

/// The provider's quota under its `quota` sub-label: the label rides the
/// first line, later lines align under the value column.
fn quota_block(
    state: &UsageFetchState,
    theme: &crate::theme::Theme,
    clock: ClockFormat,
) -> Vec<Line<'static>> {
    let mut block = quota_lines(state, theme, clock);
    if let Some(first) = block.first_mut() {
        let spans = std::mem::take(&mut first.spans);
        if let Some(head) = spans.first() {
            let mut labelled = vec![
                Span::styled(format!("{PREFIX}{QUOTA_LABEL}"), theme.status_dim),
                Span::styled(format!("{SUB_LABEL_GAP}{}", head.content), head.style),
            ];
            labelled.extend(spans.into_iter().skip(1));
            *first = Line::from(labelled);
        }
        for line in block.iter_mut().skip(1) {
            line.spans.insert(0, Span::raw(QUOTA_CONT));
        }
    }
    block
}

fn sublabel(name: &str, theme: &crate::theme::Theme) -> Line<'static> {
    Line::from(Span::styled(format!("{PREFIX}{name}"), theme.status_dim))
}

fn totals_row(
    total: &TokenUsage,
    cost: Option<f64>,
    list_cost: Option<f64>,
    subsidy_source: Option<&str>,
    theme: &crate::theme::Theme,
) -> Vec<Span<'static>> {
    let mut spans = vec![
        Span::raw(PREFIX),
        Span::styled(
            format!(
                "in {:<7} out {:<7} cache read {:<7} cache write {:<7} total {:<7}",
                format_tokens(total.input),
                format_tokens(total.output),
                format_tokens(total.cache_read),
                format_tokens(total.cache_creation),
                format_tokens(total.context_tokens()),
            ),
            Style::new().fg(theme.foreground),
        ),
    ];
    spans.push(Span::raw(" "));
    match hit_text(total.input, total.cache_creation, total.cache_read) {
        Some(hit) => spans.push(Span::styled(
            format!("{HIT_LABEL} {hit}"),
            Style::new().fg(theme.foreground),
        )),
        None => spans.push(Span::styled(
            format!("{HIT_LABEL} {NO_RATE}"),
            theme.status_dim,
        )),
    }
    match (cost, list_cost, subsidy_source) {
        (Some(c), Some(list), Some(source)) if list > 0.0 => {
            spans.push(Span::styled(
                format!("  ${c:.3} (~${list:.3} {source})"),
                theme.accent,
            ));
        }
        (Some(c), _, _) => spans.push(Span::styled(format!("  ${c:.3}"), theme.accent)),
        (None, _, _) => {}
    }
    spans
}

fn model_col_width(names: impl IntoIterator<Item = impl AsRef<str>>) -> usize {
    names
        .into_iter()
        .map(|name| name.as_ref().chars().count())
        .max()
        .unwrap_or(0)
        .max(MODEL_COL_MIN)
}

/// Share of input tokens served from cache. Cache writes count as misses:
/// they cost more than uncached input, so counting them as hits would flatter
/// the rate. `None` when nothing was spent on input yet.
fn cache_hit_rate(input: u64, cache_creation: u64, cache_read: u64) -> Option<f64> {
    let total_input = input + cache_creation + cache_read;
    (total_input > 0).then_some(cache_read as f64 * PERCENT / total_input as f64)
}

fn hit_text(input: u64, cache_creation: u64, cache_read: u64) -> Option<String> {
    cache_hit_rate(input, cache_creation, cache_read).map(|rate| format!("{rate:.1}%"))
}

fn header_row(model_w: usize, theme: &crate::theme::Theme) -> Vec<Span<'static>> {
    let h = |label: &str| Span::styled(format!("{label:>NUM_COL$}"), theme.status_dim);
    let gap = || Span::raw(" ".repeat(COL_GAP));
    vec![
        Span::raw(PREFIX),
        Span::styled(
            format!("{:width$}", "model", width = model_w),
            theme.status_dim,
        ),
        gap(),
        h("in"),
        gap(),
        h("out"),
        gap(),
        h("cache"),
        gap(),
        h(HIT_LABEL),
        gap(),
        h("total"),
        gap(),
        Span::styled(format!("{:>6}", "cost"), theme.status_dim),
    ]
}

/// The section header names the provider the way the rest of the UI does: the
/// entry's `display_name`, the compiled or plugin spec's, models.dev's for a
/// catalog-backed row, the slug. The base spec a custom entry borrows names
/// its wire protocol, not its endpoint, so routing the name through it would
/// show every OpenAI-compatible gateway as "OpenAI".
fn provider_display(slug: &str) -> String {
    maki_providers::spec::ProviderRegistry::display_name_or_slug(slug)
}

/// A row key is a `provider/id` spec; the section heading already names the
/// provider, so the row shows just the model half. A legacy bare id shows whole.
fn model_display(key: &str) -> &str {
    key.split_once('/').map_or(key, |(_, model)| model)
}

fn provider_by_model_header(model_w: usize, theme: &crate::theme::Theme) -> Vec<Span<'static>> {
    let h = |label: &str| Span::styled(format!("{label:>NUM_COL$}"), theme.status_dim);
    let gap = || Span::raw(" ".repeat(COL_GAP));
    vec![
        Span::raw(PREFIX),
        Span::styled(
            format!("{:width$}", "model", width = model_w),
            theme.status_dim,
        ),
        gap(),
        h("in"),
        gap(),
        h("out"),
        gap(),
        h("total"),
        gap(),
        Span::styled(format!("{:>7}", "spend"), theme.status_dim),
    ]
}

fn provider_by_model_row(row: &ModelUsageRow, model_w: usize, fg: Style) -> Vec<Span<'static>> {
    let num = |v: u64| Span::styled(format!("{:>NUM_COL$}", format_tokens(v)), fg);
    let gap = || Span::raw(" ".repeat(COL_GAP));
    let dollars = row.spend_microdollars as f64 / 1_000_000.0;
    vec![
        Span::raw(PREFIX),
        Span::styled(format!("{:<width$}", row.model, width = model_w), fg),
        gap(),
        num(row.input_tokens),
        gap(),
        num(row.output_tokens),
        gap(),
        num(row.total_tokens),
        gap(),
        Span::styled(format!("{dollars:>7.4}"), fg),
    ]
}

fn model_row(
    id: &str,
    usage: &StoredTokenUsage,
    cost: Option<f64>,
    model_w: usize,
    fg: Style,
    dim: Style,
) -> Vec<Span<'static>> {
    let num = |v: u64| Span::styled(format!("{:>NUM_COL$}", format_tokens(v)), fg);
    let gap = || Span::raw(" ".repeat(COL_GAP));
    vec![
        Span::raw(PREFIX),
        Span::styled(format!("{id:<model_w$}"), fg),
        gap(),
        num(usage.input),
        gap(),
        num(usage.output),
        gap(),
        num(usage.cache_read),
        gap(),
        match hit_text(usage.input, usage.cache_creation, usage.cache_read) {
            Some(text) => Span::styled(format!("{text:>NUM_COL$}"), fg),
            None => Span::styled(format!("{NO_RATE:>NUM_COL$}"), dim),
        },
        gap(),
        num(usage.total()),
        gap(),
        match cost {
            Some(c) => Span::styled(format!("{c:>6.3}"), fg),
            None => Span::styled(format!("{:>6}", "-"), dim),
        },
    ]
}

impl crate::components::Overlay for UsageModal {
    fn is_prompting(&self) -> bool {
        self.is_open()
    }

    fn is_open(&self) -> bool {
        self.is_open()
    }

    fn close(&mut self) {
        self.close()
    }
}

fn quota_lines(
    state: &UsageFetchState,
    theme: &crate::theme::Theme,
    clock: ClockFormat,
) -> Vec<Line<'static>> {
    let fg = Style::new().fg(theme.foreground);
    let dim = theme.status_dim;
    match state {
        UsageFetchState::Loading => {
            vec![Line::from(Span::styled("loading…", dim))]
        }
        UsageFetchState::Unsupported => vec![Line::from(Span::styled(NO_USAGE_ENDPOINT, dim))],
        UsageFetchState::Error(msg) => {
            vec![Line::from(Span::styled(msg.clone(), dim))]
        }
        UsageFetchState::Ready(usage) => {
            let mut out = Vec::with_capacity(usage.limits.len() + 1);
            if let Some(plan) = &usage.plan {
                out.push(Line::from(Span::styled(format!("plan: {plan}"), fg)));
            }
            let tz = TimeZone::system();
            let label_w = usage
                .limits
                .iter()
                .map(|l| l.label.chars().count())
                .max()
                .unwrap_or(0);
            // The share column is as wide as the widest share any row of the
            // list renders, and rows without one pad across it: a quota line
            // that only carries a detail (credits with no percentage, say)
            // still reads its detail under the rows that share a percentage.
            // The share number keeps its {pct:>3} padding so "used" stays a
            // column of its own down the list, whatever the digit count.
            let share_w = usage
                .limits
                .iter()
                .filter_map(|l| {
                    l.percentage
                        .map(|p| format!("{p:>3}% used").chars().count())
                })
                .max()
                .unwrap_or(0);
            let pad = |n: usize| Span::raw(" ".repeat(n));
            for limit in &usage.limits {
                let mut spans = vec![Span::styled(format!("{:<label_w$}", limit.label), fg)];
                if let Some(pct) = limit.percentage {
                    spans.push(pad(QUOTA_GAP));
                    spans.push(Span::styled(format!("{pct:>3}%"), theme.accent));
                    spans.push(Span::styled(" used", dim));
                }
                let share_pad = limit
                    .percentage
                    .map(|p| QUOTA_GAP + share_w - format!("{p:>3}% used").chars().count())
                    .unwrap_or(if share_w > 0 {
                        QUOTA_GAP + share_w + QUOTA_GAP
                    } else {
                        QUOTA_GAP
                    });
                // Only rows that continue past the share column carry the
                // pad, so a share-only line ends at "used" without trailing
                // spaces widening the modal.
                if limit.detail.is_some() || limit.reset_at.is_some() {
                    spans.push(pad(share_pad));
                }
                if let Some(detail) = &limit.detail {
                    spans.push(Span::styled(detail.clone(), dim));
                }
                if let Some(ms) = limit.reset_at {
                    // A row without a detail is already parked in the detail
                    // column by the share pad; the reset rides there rather
                    // than taking a second gap past it.
                    if limit.detail.is_some() {
                        spans.push(pad(QUOTA_GAP));
                    }
                    spans.push(Span::styled(
                        format!("Resets {}", format_reset(ms, &tz, clock)),
                        dim,
                    ));
                }
                out.push(Line::from(spans));
            }
            out
        }
    }
}

fn format_reset(epoch_ms: u64, tz: &TimeZone, clock: ClockFormat) -> String {
    let secs = (epoch_ms / 1000) as i64;
    let Ok(ts) = Timestamp::from_second(secs) else {
        return epoch_ms.to_string();
    };
    let delta = secs - Timestamp::now().as_second();
    if (1..DAY).contains(&delta) {
        return relative(delta);
    }
    let zoned = ts.to_zoned_datetime(tz.clone());
    let clock = crate::clock::hm(clock);
    let fmt = if delta < WEEK {
        format!("%a {clock}")
    } else {
        format!("%b %-d, {clock}")
    };
    zoned.strftime(&fmt).to_string()
}

fn relative(seconds: i64) -> String {
    let hrs = seconds / HOUR;
    let mins = (seconds % HOUR) / 60;
    if hrs > 0 {
        format!("in {hrs} hr {mins} min")
    } else {
        format!("in {mins} min")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::components::{buffer_text, test_model};
    use crate::repaint::expect::{OWED, QUIET};
    use crossterm::event::KeyModifiers;
    use maki_config::providers::{ProviderDef, ProvidersConfig};
    use maki_providers::UsageLimit;
    use maki_providers::test_support::{isolated_home, register_bundled};
    use serde_json::json;
    use std::sync::Arc;
    use test_case::test_case;

    const RECORDED_COST: f64 = 0.123;
    const RECORDED_TEXT: &str = "0.123";
    /// 1M input tokens at the test model's $3/1M: what the modal would print if
    /// it re-priced the counters.
    const REPRICED_TEXT: &str = "3.000";
    const ONE_MILLION: u64 = 1_000_000;
    const ONE_MILLION_TEXT: &str = "1.0m";
    const UNKNOWN_MODEL: &str = "a-model-no-table-has-ever-heard-of";
    const NO_COST_TEXT: &str = "-";
    const CACHED_INPUT: u64 = 100;
    const CACHED_READ: u64 = 300;
    /// [`CACHED_READ`] of [`CACHED_INPUT`] + [`CACHED_READ`].
    const CACHE_HIT_TEXT: &str = "75.0%";

    fn line_texts(lines: &[Line<'static>]) -> Vec<String> {
        lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect()
    }

    fn key(code: KeyCode, mods: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, mods)
    }

    #[test_case(key(KeyCode::Esc, KeyModifiers::NONE) ; "esc_closes")]
    #[test_case(key(KeyCode::Char('c'), KeyModifiers::CONTROL) ; "ctrl_c_closes")]
    fn handle_key_closes(k: KeyEvent) {
        let mut modal = UsageModal::new();
        modal.toggle();
        assert!(modal.is_open());
        modal.handle_key(k);
        assert!(!modal.is_open());
    }

    #[test]
    fn toggle_open_close() {
        let mut modal = UsageModal::new();
        assert!(!modal.is_open());
        modal.toggle();
        assert!(modal.is_open());
        modal.toggle();
        assert!(!modal.is_open());
    }

    #[test]
    fn handle_key_ignores_arbitrary() {
        let mut modal = UsageModal::new();
        modal.toggle();
        modal.handle_key(key(KeyCode::Char('a'), KeyModifiers::NONE));
        assert!(modal.is_open());
    }

    #[test]
    fn quota_ready_lines_include_labels_and_percentages() {
        let theme = crate::theme::current();
        let usage = ProviderUsage {
            plan: Some("lite".into()),
            limits: vec![
                UsageLimit {
                    label: "Current session".into(),
                    percentage: Some(16),
                    reset_at: Some(0),
                    detail: None,
                },
                UsageLimit {
                    label: "Usage credits".into(),
                    percentage: Some(4),
                    reset_at: None,
                    detail: Some("$2.33 spent".into()),
                },
            ],
            by_model_today: vec![],
        };
        let lines = quota_lines(&UsageFetchState::Ready(usage), &theme, ClockFormat::Hour24);
        assert_eq!(lines.len(), 3);
        assert!(
            lines[0]
                .spans
                .iter()
                .any(|s| s.content.contains("plan: lite"))
        );
        assert!(
            lines[1]
                .spans
                .iter()
                .any(|s| s.content.contains("Current session"))
        );
        assert!(lines[1].spans.iter().any(|s| s.content.contains("16%")));
        assert!(lines[1].spans.iter().any(|s| s.content.contains("used")));
        assert!(
            lines[2]
                .spans
                .iter()
                .any(|s| s.content.contains("Usage credits"))
        );
        assert!(lines[2].spans.iter().any(|s| s.content.contains("4%")));
        assert!(
            lines[2]
                .spans
                .iter()
                .any(|s| s.content.contains("$2.33 spent"))
        );
    }

    /// The detail column is shared by every row of one provider's quota: a
    /// row without a percentage pads across the share column, so its detail
    /// lands under the rows that carry one, right of the widest label. A row
    /// that ends at its share leaves no trailing pad behind, which would
    /// widen the modal for nothing.
    #[test]
    fn quota_rows_share_their_detail_column_with_or_without_a_percentage() {
        let theme = crate::theme::current();
        let usage = ProviderUsage {
            plan: None,
            limits: vec![
                UsageLimit {
                    label: "Monthly allowance".into(),
                    percentage: Some(63),
                    reset_at: None,
                    detail: Some("$9.50 spent of $15.00".into()),
                },
                UsageLimit {
                    label: "Credit packs".into(),
                    percentage: None,
                    reset_at: None,
                    detail: Some("$0.00 spent this cycle, $10.50 left".into()),
                },
                UsageLimit {
                    label: "Window".into(),
                    percentage: Some(100),
                    reset_at: None,
                    detail: None,
                },
            ],
            by_model_today: vec![],
        };
        let lines = quota_lines(&UsageFetchState::Ready(usage), &theme, ClockFormat::Hour24);
        let rows = line_texts(&lines);

        assert!(rows[1].starts_with("Credit packs"), "{rows:?}");
        let detail_a = rows[0].find("$9.50 spent of $15.00").unwrap();
        let detail_b = rows[1].find("$0.00 spent this cycle").unwrap();
        assert_eq!(detail_a, detail_b, "{rows:?}");
        // The share keeps its {pct:>3} padding, so the number reads one cell
        // into the column: a visible gap plus one before the digits.
        assert_eq!(
            rows[0].find("Monthly allowance     63%"),
            Some(0),
            "{rows:?}"
        );
        assert!(rows[1].ends_with("$10.50 left"), "{rows:?}");
        assert!(rows[2].ends_with("100% used"), "{rows:?}");
    }

    /// The quota block aligns its rows under the `quota` sub-label: the rows
    /// of [`quota_lines`] carry no indent, and `quota_block` labels the
    /// first as `quota` while indenting the rest by [`QUOTA_CONT`], whose
    /// width already counts the label cell - or a later label and its detail
    /// along with it lands right of the first row's columns.
    #[test]
    fn quota_block_indents_continuation_rows_under_the_first_row() {
        let theme = crate::theme::current();
        let usage = ProviderUsage {
            plan: None,
            limits: vec![
                UsageLimit {
                    label: "Monthly allowance".into(),
                    percentage: Some(64),
                    reset_at: Some(0),
                    detail: Some("$9.62 spent of $15.00".into()),
                },
                UsageLimit {
                    label: "Credit packs".into(),
                    percentage: None,
                    reset_at: None,
                    detail: Some("$0.00 spent this cycle, $10.50 left".into()),
                },
            ],
            by_model_today: vec![],
        };
        let rows = line_texts(&quota_block(
            &UsageFetchState::Ready(usage),
            &theme,
            ClockFormat::Hour24,
        ));

        assert!(rows[0].starts_with("  quota   "), "{rows:?}");
        assert_eq!(
            rows[0].find("Monthly allowance"),
            rows[1].find("Credit packs"),
            "{rows:?}"
        );
        assert_eq!(
            rows[0].find("$9.62 spent of $15.00"),
            rows[1].find("$0.00 spent this cycle"),
            "{rows:?}"
        );
    }

    /// A reset with nothing after the share sits in the detail column: the
    /// share pad already parked it there, so session-and-week style rows line
    /// their Resets up with the credits row's detail instead of overshooting
    /// the whole column by a gap.
    #[test]
    fn quota_resets_of_detail_less_rows_own_the_detail_column() {
        let theme = crate::theme::current();
        let usage = ProviderUsage {
            plan: None,
            limits: vec![
                UsageLimit {
                    label: "Current session".into(),
                    percentage: Some(14),
                    reset_at: Some(0),
                    detail: None,
                },
                UsageLimit {
                    label: "Usage credits".into(),
                    percentage: Some(2),
                    reset_at: None,
                    detail: Some("$2.33 spent".into()),
                },
            ],
            by_model_today: vec![],
        };
        let rows = line_texts(&quota_block(
            &UsageFetchState::Ready(usage),
            &theme,
            ClockFormat::Hour24,
        ));

        assert_eq!(
            rows[0].find("Resets"),
            rows[1].find("$2.33 spent"),
            "{rows:?}"
        );
    }

    /// The plan line is a row like any other: `quota_block` indents whatever
    /// quota_lines hands it, so `plan: …` starts where the limit rows' labels
    /// start - with a prefix left in the rows, the drift this PR set out to
    /// fix would simply move up a line to the one above them.
    #[test]
    fn quota_block_indents_the_plan_line_with_the_limit_rows() {
        let theme = crate::theme::current();
        let usage = ProviderUsage {
            plan: Some("member".into()),
            limits: vec![UsageLimit {
                label: "Monthly allowance".into(),
                percentage: Some(64),
                reset_at: None,
                detail: None,
            }],
            by_model_today: vec![],
        };
        let rows = line_texts(&quota_block(
            &UsageFetchState::Ready(usage),
            &theme,
            ClockFormat::Hour24,
        ));

        assert!(rows[0].starts_with("  quota   "), "{rows:?}");
        assert_eq!(
            rows[0].find("plan: member"),
            rows[1].find("Monthly allowance"),
            "{rows:?}"
        );
    }

    #[test]
    fn quota_non_terminal_states_render_single_line() {
        let theme = crate::theme::current();
        let clock = ClockFormat::Hour24;
        assert_eq!(
            quota_lines(&UsageFetchState::Loading, &theme, clock).len(),
            1
        );
        let unsupported = quota_lines(&UsageFetchState::Unsupported, &theme, clock);
        assert_eq!(unsupported.len(), 1);
        assert!(
            unsupported[0]
                .spans
                .iter()
                .any(|s| s.content.contains(NO_USAGE_ENDPOINT))
        );
        let err = quota_lines(&UsageFetchState::Error("nope".into()), &theme, clock);
        assert_eq!(err.len(), 1);
        assert!(err[0].spans.iter().any(|s| s.content.contains("nope")));
    }

    fn stored(cost: Option<f64>) -> StoredTokenUsage {
        StoredTokenUsage {
            input: ONE_MILLION,
            cost,
            ..Default::default()
        }
    }

    fn modal_rows(
        total: &TokenUsage,
        total_cost: Option<f64>,
        by_model: &HashMap<String, StoredTokenUsage>,
        model: &Model,
    ) -> Vec<String> {
        let ctx = UsageModalContext {
            total,
            total_cost,
            total_list_cost: None,
            by_model,
            model,
            fast: false,
            clock_format: ClockFormat::Hour24,
        };
        line_texts(&build_lines(&ctx, None, &crate::theme::current()))
    }

    /// A recorded cost is what the turn was billed, and re-pricing its tokens
    /// restates the bill every time a provider moves its rates (DeepSeek moves
    /// them twice a day). A model the tables cannot resolve shows nothing,
    /// since charging it the selected model's rates invents a bill.
    #[test]
    fn model_rows_show_what_was_recorded_and_never_todays_price() {
        let model = test_model();
        let total = TokenUsage {
            input: 2 * ONE_MILLION,
            ..Default::default()
        };
        let by_model = HashMap::from([
            (model.id.clone(), stored(Some(RECORDED_COST))),
            (UNKNOWN_MODEL.to_string(), stored(None)),
        ]);

        let rows = modal_rows(&total, Some(RECORDED_COST), &by_model, &model);
        let row = |id: &str| {
            rows.iter()
                .find(|t| t.contains(id))
                .unwrap_or_else(|| panic!("no row for {id}: {rows:?}"))
                .clone()
        };

        let recorded_row = row(&model.id);
        assert!(recorded_row.contains(RECORDED_TEXT), "{recorded_row}");
        assert!(!recorded_row.contains(REPRICED_TEXT), "{recorded_row}");

        let unknown_row = row(UNKNOWN_MODEL);
        assert!(unknown_row.contains(NO_COST_TEXT), "{unknown_row}");
        assert!(!unknown_row.contains(REPRICED_TEXT), "{unknown_row}");
    }

    /// The session's bill arrives already computed, from the turns that paid it.
    /// These counters would price to [`REPRICED_TEXT`] against the selected
    /// model, so a modal doing its own arithmetic prints a different number,
    /// and "$0.000" for a session nothing priced.
    #[test_case(Some(RECORDED_COST) => Some(RECORDED_TEXT.to_string()) ; "prints_the_bill_it_was_handed")]
    #[test_case(None                => None                            ; "unpriced_session_shows_tokens_only")]
    fn totals_row_never_re_prices_the_counters(total_cost: Option<f64>) -> Option<String> {
        let model = test_model();
        assert!(!model.pricing.is_zero(), "the fallback must be tempting");
        let total = TokenUsage {
            input: ONE_MILLION,
            ..Default::default()
        };

        let rows = modal_rows(&total, total_cost, &HashMap::new(), &model);
        // With no breakdown, the totals row is the only one carrying counters.
        let totals = rows
            .iter()
            .find(|t| t.contains(ONE_MILLION_TEXT))
            .unwrap_or_else(|| panic!("no totals row: {rows:?}"));
        totals
            .split_once('$')
            .map(|(_, cost)| cost.trim().to_string())
    }

    #[test_case(100, 300, 0, Some(75.0) ; "reads_are_hits")]
    #[test_case(100, 300, 100, Some(60.0) ; "writes_are_misses")]
    #[test_case(100, 0, 0, Some(0.0) ; "no_hits")]
    #[test_case(0, 0, 0, None ; "nothing_reported")]
    fn cache_hit_rate_counts_writes_as_misses(
        input: u64,
        cache_read: u64,
        cache_creation: u64,
        expected: Option<f64>,
    ) {
        assert_eq!(cache_hit_rate(input, cache_creation, cache_read), expected);
    }

    #[test]
    fn hit_rate_shows_per_model_and_in_the_session_total() {
        let model = test_model();
        let cached = TokenUsage {
            input: CACHED_INPUT,
            cache_read: CACHED_READ,
            ..Default::default()
        };
        let usage = StoredTokenUsage {
            input: CACHED_INPUT,
            cache_read: CACHED_READ,
            ..Default::default()
        };
        let by_model = HashMap::from([(model.id.clone(), usage)]);
        let rows = modal_rows(&cached, None, &by_model, &model);

        let totals = rows
            .iter()
            .find(|line| line.contains("cache write"))
            .unwrap_or_else(|| panic!("no totals row: {rows:?}"));
        assert!(
            totals.contains(&format!("hit {CACHE_HIT_TEXT}")),
            "{totals}"
        );

        let model_row = rows
            .iter()
            .find(|line| line.contains(&model.id))
            .unwrap_or_else(|| panic!("no model row: {rows:?}"));
        assert!(model_row.contains(CACHE_HIT_TEXT), "{model_row}");
    }

    /// Rows are keyed by `provider/id`, so the same model served by two
    /// providers stays in two sections, and a slash-less row (written by a
    /// provider-less `add_model_usage`, never a real turn) falls back to the
    /// provider the session runs now.
    #[test]
    fn models_group_under_the_provider_that_billed_them() {
        let model = test_model(); // provider: "anthropic"
        let by_model = HashMap::from([
            (
                "anthropic/current-model".to_string(),
                stored(Some(RECORDED_COST)),
            ),
            (
                "provider-a/m_alpha".to_string(),
                stored(Some(RECORDED_COST)),
            ),
            ("provider-b/m_beta".to_string(), stored(Some(RECORDED_COST))),
            ("legacy-model".to_string(), stored(Some(RECORDED_COST))),
        ]);
        let ctx = UsageModalContext {
            total: &TokenUsage::default(),
            total_cost: None,
            total_list_cost: None,
            by_model: &by_model,
            model: &model,
            fast: false,
            clock_format: ClockFormat::Hour24,
        };
        let rows = line_texts(&build_lines(&ctx, None, &crate::theme::current()));

        let header = |p: &str| {
            format!(
                "{PREFIX}{}{}",
                provider_display(p),
                if p == "anthropic" { ACTIVE_MARK } else { "" },
            )
        };
        let headers: Vec<String> = ["anthropic", "provider-a", "provider-b"]
            .iter()
            .map(|p| header(p))
            .collect();
        let sections: Vec<&String> = rows.iter().filter(|l| headers.contains(l)).collect();
        assert_eq!(sections.len(), 3, "one section per provider: {rows:?}");
        assert_eq!(
            rows.iter()
                .filter(|l| l.contains(ACTIVE_MARK.trim_start()))
                .count(),
            1,
            "only the current provider is marked active: {rows:?}"
        );
        assert_eq!(
            rows.iter().filter(|l| l.ends_with(SESSION_LABEL)).count(),
            3,
            "each section's table is labelled with its scope: {rows:?}"
        );

        let ids = ["current-model", "m_alpha", "m_beta", "legacy-model"];
        let mut section = String::new();
        let mut group_of: HashMap<&str, String> = HashMap::new();
        for line in &rows {
            if headers.contains(line) {
                section = line.clone();
            } else if let Some(id) = ids.iter().copied().find(|id| line.contains(id)) {
                group_of.insert(id, section.clone());
            }
        }

        assert_eq!(group_of.len(), 4, "every row placed: {group_of:?}");
        assert!(group_of["m_alpha"].contains("provider-a"), "{group_of:?}");
        assert!(
            !group_of["m_alpha"].contains("provider-b"),
            "a row never joins another provider's section: {group_of:?}"
        );
        assert!(group_of["m_beta"].contains("provider-b"), "{group_of:?}");
        assert_eq!(
            group_of["current-model"],
            header("anthropic"),
            "{group_of:?}"
        );
        assert_eq!(
            group_of["legacy-model"],
            header("anthropic"),
            "a bare-id row joins the current provider: {group_of:?}",
        );
    }

    const GATEWAY_SLUG: &str = "rail-gateway";
    const GATEWAY_NAME: &str = "Rail Gateway";
    const GATEWAY_HOST: &str = "rail-gateway.example";
    const GATEWAY_MODEL: &str = "rail-fast";

    /// A custom entry names its own section out of `providers.toml`: its
    /// `display_name`, or the slug when it names nothing. Its base spec names
    /// the wire protocol instead, so the label cannot come from it.
    #[test_case(true ; "named_entry_shows_its_label")]
    #[test_case(false ; "unnamed_entry_shows_its_slug")]
    fn a_custom_entry_names_its_section(labelled: bool) {
        let _home = isolated_home();
        let config = ProvidersConfig {
            providers: HashMap::from([(
                GATEWAY_SLUG.to_string(),
                ProviderDef {
                    display_name: labelled.then(|| GATEWAY_NAME.to_string()),
                    ..Default::default()
                },
            )]),
        };
        config.save().expect("write providers.toml");

        let model = test_model();
        let by_model = HashMap::from([(
            format!("{GATEWAY_SLUG}/{GATEWAY_MODEL}"),
            stored(Some(RECORDED_COST)),
        )]);
        let expected = if labelled { GATEWAY_NAME } else { GATEWAY_SLUG };
        let header = format!("{PREFIX}{expected}");

        let rows = modal_rows(&TokenUsage::default(), None, &by_model, &model);
        assert!(
            rows.contains(&header),
            "section headed by {expected:?}: {rows:?}"
        );
    }

    /// A plugin provider spells its section out of its declaration, like a
    /// compiled-in one. Its name rides the spec, not a login row, so the chain
    /// has to reach the registry.
    #[test]
    fn a_plugin_entry_names_its_section() {
        let _home = isolated_home();
        register_bundled(
            json!({
                "slug": GATEWAY_SLUG,
                "display_name": GATEWAY_NAME,
                "codec": "openai",
            }),
            GATEWAY_HOST,
        );

        let model = test_model();
        let by_model = HashMap::from([(
            format!("{GATEWAY_SLUG}/{GATEWAY_MODEL}"),
            stored(Some(RECORDED_COST)),
        )]);
        let header = format!("{PREFIX}{GATEWAY_NAME}");

        let rows = modal_rows(&TokenUsage::default(), None, &by_model, &model);
        assert!(rows.contains(&header), "plugin section: {rows:?}");
    }

    fn slot(state: UsageFetchState) -> ArcSwapOption<Vec<ProviderQuota>> {
        ArcSwapOption::from_pointee(vec![ProviderQuota {
            slug: Arc::from("test"),
            name: None,
            state,
        }])
    }

    fn render(modal: &mut UsageModal) -> String {
        render_rows(modal, &HashMap::new())
    }

    fn render_rows(modal: &mut UsageModal, by_model: &HashMap<String, StoredTokenUsage>) -> String {
        let backend = ratatui::backend::TestBackend::new(120, 30);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        let model = test_model();
        let ctx = UsageModalContext {
            total: &TokenUsage::default(),
            total_cost: None,
            total_list_cost: None,
            by_model,
            model: &model,
            fast: false,
            clock_format: ClockFormat::Hour24,
        };
        terminal
            .draw(|f| {
                modal.view(f, f.area(), &ctx);
            })
            .unwrap();
        buffer_text(terminal.backend().buffer())
    }

    /// The hit column made rows wider than the 70 inner columns a 60% popup
    /// leaves on a 120-column terminal, so the last column was cut off. The
    /// popup has to grow to the widest line instead of clipping it.
    #[test]
    fn a_wide_row_still_reaches_the_last_column() {
        let mut modal = UsageModal::new();
        modal.toggle();
        let model = test_model();
        let by_model = HashMap::from([(model.id.clone(), stored(Some(RECORDED_COST)))]);

        let text = render_rows(&mut modal, &by_model);
        assert!(text.contains(RECORDED_TEXT), "cost column clipped: {text}");
    }

    /// Nothing wakes the loop when the fetch stores its answer, so the modal
    /// has to notice on its own, and exactly once: the slot keeps holding the
    /// same `Arc` for as long as the modal stays open, and a poll that cannot
    /// tell "still there" from "just arrived" repaints on every tick. A closed
    /// modal is not on screen, so it must not pick anything up.
    #[test]
    fn poll_owes_a_frame_only_for_a_value_the_open_modal_has_not_seen() {
        let slot = slot(UsageFetchState::Loading);
        let mut modal = UsageModal::new();

        assert_eq!(
            modal.poll(&slot),
            Dirty::NO,
            "a closed modal ignores the slot"
        );
        assert!(modal.quota.get().is_none());

        modal.toggle();
        assert_eq!(modal.poll(&slot), Dirty::YES, "{OWED}");
        assert_eq!(modal.poll(&slot), Dirty::NO, "{QUIET}");

        slot.store(Some(Arc::new(vec![ProviderQuota {
            slug: Arc::from("test"),
            name: None,
            state: UsageFetchState::Unsupported,
        }])));
        assert_eq!(
            modal.poll(&slot),
            Dirty::YES,
            "a refetch owes a frame, whatever it holds"
        );
    }

    /// `view` renders what the modal owns, never the shared slot. Reading the
    /// slot mid render is what forced the old loop to paint constantly. Closing
    /// keeps the last answer, so a reopen has something to show while the
    /// refetch is on its way, and owes no frame for what is already drawn.
    #[test]
    fn quota_reaches_the_screen_only_after_a_poll_and_survives_a_reopen() {
        let slot = slot(UsageFetchState::Unsupported);
        let mut modal = UsageModal::new();
        modal.toggle();

        assert!(
            !render(&mut modal).contains(NO_USAGE_ENDPOINT),
            "an unpolled quota must not appear on screen"
        );
        assert_eq!(modal.poll(&slot), Dirty::YES, "{OWED}");
        assert!(render(&mut modal).contains(NO_USAGE_ENDPOINT));

        modal.close();
        modal.toggle();
        assert_eq!(modal.poll(&slot), Dirty::NO, "{QUIET}");
        assert!(
            render(&mut modal).contains(NO_USAGE_ENDPOINT),
            "a reopened modal still shows the last answer it saw"
        );
    }

    #[test]
    fn relative_formats_future_windows() {
        assert_eq!(relative(30), "in 0 min");
        assert_eq!(relative(120), "in 2 min");
        assert_eq!(relative(3 * HOUR + 36 * 60), "in 3 hr 36 min");
        assert_eq!(relative(5 * HOUR), "in 5 hr 0 min");
    }
}
