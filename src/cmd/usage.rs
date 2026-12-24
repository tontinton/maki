use std::collections::HashMap;
use std::env;
use std::path::Path;

use color_eyre::Result;
use color_eyre::eyre::{Context, bail};

use jiff::Timestamp;
use jiff::civil::Date;
use jiff::tz::TimeZone;
use unicode_width::UnicodeWidthStr;

use crate::cli::UsagePeriod;
use maki_providers::{Model, model_cost, settle_session};
use maki_storage::StateDir;
use maki_storage::paths::canonicalize_strict;
use maki_storage::sessions::{SessionUsage, StoredTokenUsage, usage_all};

const HEADERS: [&str; 8] = [
    "PERIOD",
    "MODEL",
    "INPUT",
    "OUTPUT",
    "CACHE_READ",
    "CACHE_CREATE",
    "TOTAL",
    "COST",
];
const COLUMN_GAP: &str = "  ";
const TOTAL_ROW_LABEL: &str = "TOTAL";
const NO_USAGE: &str = "No usage found";
const COST_PREFIX: &str = "$";
const NO_COST: &str = "-";

const NOTE_BUCKETING: &str = "Sessions are bucketed by their start date, so one counts entirely toward the period it began in.";

/// Unpriced rows estimate at standard list rates. Recorded turns keep the cost
/// they were billed, and the fast flag is a live setting, so pricing history
/// with it would reprice turns the user did not run fast.
const STANDARD_RATES: bool = false;

const DAY_FORMAT: &str = "%Y-%m-%d";
const WEEK_FORMAT: &str = "%G-W%V";
const MONTH_FORMAT: &str = "%Y-%m";
const YEAR_FORMAT: &str = "%Y";

pub struct Options {
    pub period: UsagePeriod,
    pub global: bool,
    pub project: Option<String>,
    pub model: Option<String>,
    pub provider: Option<String>,
    pub since: Option<String>,
    pub before: Option<String>,
    pub json: bool,
}

pub fn run(opts: Options, storage: &StateDir) -> Result<()> {
    let sessions = usage_all(storage).context("scan sessions for usage")?;
    let tz = TimeZone::system();
    let cwd = scope_cwd(&opts)?;
    let range = DateRange::parse(&opts, &tz)?;
    let mut usage = Accumulator::default();
    for session in sessions.iter().filter(|s| keep(s, cwd.as_deref(), &range)) {
        attribute(session, &opts, &tz, &mut usage);
    }
    if opts.json {
        println!(
            "{}",
            serde_json::to_string(&report(&usage, &opts)).context("serialize usage report")?
        );
    } else {
        render_table(&usage);
    }
    Ok(())
}

/// The project directory the report is scoped to, `None` for all projects. The
/// session store keeps physical paths, so the flag resolves to one too.
fn scope_cwd(opts: &Options) -> Result<Option<String>> {
    if opts.global {
        return Ok(None);
    }
    let dir = match &opts.project {
        Some(project) => canonicalize_strict(Path::new(project))
            .with_context(|| format!("resolve project directory {project:?}"))?
            .to_string_lossy()
            .into_owned(),
        None => env::current_dir()
            .context("resolve the current directory")?
            .to_string_lossy()
            .into_owned(),
    };
    Ok(Some(dir))
}

fn keep(s: &SessionUsage, cwd: Option<&str>, range: &DateRange) -> bool {
    cwd.is_none_or(|cwd| s.cwd == cwd) && range.keeps(s.created_at)
}

/// An inclusive start and an exclusive end, as epoch seconds. A session is kept
/// when it started inside the range and counts whole toward its start period.
struct DateRange {
    since: Option<u64>,
    before: Option<u64>,
}

impl DateRange {
    fn parse(opts: &Options, tz: &TimeZone) -> Result<Self> {
        let since = opts
            .since
            .as_deref()
            .map(|date| parse_date(date, "--since", tz))
            .transpose()?;
        let before = opts
            .before
            .as_deref()
            .map(|date| parse_date(date, "--before", tz))
            .transpose()?;
        if let (Some(since), Some(before)) = (since, before)
            && since >= before
        {
            bail!("--before must be after --since");
        }
        Ok(Self { since, before })
    }

    fn keeps(&self, created_at: u64) -> bool {
        self.since.is_none_or(|since| created_at >= since)
            && self.before.is_none_or(|before| created_at < before)
    }
}

/// A period bound at midnight in `tz`, as epoch seconds. The bound names a
/// period in `YYYY`, `YYYY-MM` or `YYYY-MM-DD` form and resolves to its start.
fn parse_date(value: &str, flag: &str, tz: &TimeZone) -> Result<u64> {
    let date = parse_bound(value)
        .with_context(|| format!("parse {flag} date (expected YYYY, YYYY-MM or YYYY-MM-DD)"))?
        .to_zoned_datetime(tz.clone())
        .context("resolve the date in the local timezone")?;
    u64::try_from(date.timestamp().as_second()).context("the date is before the epoch")
}

/// A `YYYY`, `YYYY-MM` or `YYYY-MM-DD` period bound, resolved to the start of
/// the named period.
fn parse_bound(value: &str) -> Result<Date> {
    let mut parts = value.split('-');
    let year = digits(parts.next(), 4)?.parse()?;
    let month = match parts.next() {
        None => 1,
        Some(month) => digits(Some(month), 2)?.parse()?,
    };
    let day = match parts.next() {
        None => 1,
        Some(day) => digits(Some(day), 2)?.parse()?,
    };
    if parts.next().is_some() {
        bail!("{value:?} has more than three date parts");
    }
    Date::new(year, month, day).context("the date is not valid")
}

/// Exactly `width` ASCII digits from one split part.
fn digits(part: Option<&str>, width: usize) -> Result<&str> {
    let part = part.unwrap_or_default();
    if part.len() != width || !part.bytes().all(|b| b.is_ascii_digit()) {
        bail!("expected {width} digits, got {part:?}");
    }
    Ok(part)
}

/// The period key for an epoch second, rendered in `tz`.
fn period_of(epoch: u64, period: UsagePeriod, tz: &TimeZone) -> Option<String> {
    let fmt = match period {
        UsagePeriod::Day => DAY_FORMAT,
        UsagePeriod::Week => WEEK_FORMAT,
        UsagePeriod::Month => MONTH_FORMAT,
        UsagePeriod::Year => YEAR_FORMAT,
    };
    let ts = Timestamp::from_second(epoch as i64).ok()?;
    Some(ts.to_zoned_datetime(tz.clone()).strftime(fmt).to_string())
}

/// Attributes a session's whole usage to the period it started in. Headless
/// turns of older builds grew only the session total, never the per-model
/// breakdown, so the tokens past the breakdown sum land under the model the
/// session recorded.
fn attribute(session: &SessionUsage, opts: &Options, tz: &TimeZone, usage: &mut Accumulator) {
    let Some(period) = period_of(session.created_at, opts.period, tz) else {
        return;
    };
    let filters = Filters::new(opts);
    let mut by_model = session.usage_by_spec.clone();
    let gap = breakdown_gap(&session.total, &session.usage_by_spec);
    let model = Model::from_spec(&session.model).ok();
    if !is_zero(&gap) {
        let mut priced_gap = gap;
        // Price the gap before merging: a row that already stores a cost would
        // otherwise keep it and hide the gap's price.
        if let Some(model) = &model {
            priced_gap.cost = model_cost(&session.model, &gap, model, STANDARD_RATES);
        }
        *by_model.entry(session.model.clone()).or_default() += priced_gap;
    }
    if let Some(model) = &model {
        settle_session(&session.total.into(), &mut by_model, model, STANDARD_RATES);
    }
    for (spec, entry) in by_model {
        usage.add_model(&period, &spec, entry, &filters);
    }
}

/// The session total past the per-model breakdown sum, in tokens. A breakdown
/// never exceeds the total, so this saturates at zero.
fn breakdown_gap(
    total: &StoredTokenUsage,
    specs: &HashMap<String, StoredTokenUsage>,
) -> StoredTokenUsage {
    let sum = sum_specs(specs);
    StoredTokenUsage {
        input: total.input.saturating_sub(sum.input),
        output: total.output.saturating_sub(sum.output),
        cache_creation: total.cache_creation.saturating_sub(sum.cache_creation),
        cache_read: total.cache_read.saturating_sub(sum.cache_read),
        cost: None,
        subsidised_list_cost: None,
    }
}

struct Filters {
    model: Option<String>,
    provider: Option<String>,
}

impl Filters {
    fn new(opts: &Options) -> Self {
        Self {
            model: opts.model.as_deref().map(str::to_ascii_lowercase),
            provider: opts.provider.as_deref().map(str::to_ascii_lowercase),
        }
    }

    fn keeps(&self, spec: &str) -> bool {
        let lowered = spec.to_ascii_lowercase();
        if let Some(model) = &self.model
            && !lowered.contains(model)
        {
            return false;
        }
        if let Some(provider) = &self.provider
            && lowered.split_once('/').is_none_or(|(p, _)| p != provider)
        {
            return false;
        }
        true
    }
}

fn is_zero(usage: &StoredTokenUsage) -> bool {
    usage.input == 0 && usage.output == 0 && usage.cache_creation == 0 && usage.cache_read == 0
}

/// period -> spec -> usage.
#[derive(Default)]
struct Accumulator {
    rows: HashMap<String, HashMap<String, StoredTokenUsage>>,
}

impl Accumulator {
    /// A filtered-out spec contributes nothing, and so does an all-zero entry.
    fn add_model(&mut self, period: &str, spec: &str, entry: StoredTokenUsage, filters: &Filters) {
        if is_zero(&entry) || !filters.keeps(spec) {
            return;
        }
        let bucket = self
            .rows
            .entry(period.to_owned())
            .or_default()
            .entry(spec.to_owned())
            .or_default();
        *bucket += entry;
    }

    fn total_row(&self) -> StoredTokenUsage {
        let mut total = StoredTokenUsage::default();
        for specs in self.rows.values() {
            total += sum_specs(specs);
        }
        total
    }
}

#[derive(serde::Serialize)]
struct Report {
    granularity: String,
    rows: Vec<Row>,
    subtotals: Vec<PeriodTotal>,
    notes: Vec<String>,
}

#[derive(serde::Serialize)]
struct Row {
    period: String,
    model: String,
    input: u64,
    output: u64,
    cache_read: u64,
    cache_creation: u64,
    total: u64,
    cost: Option<f64>,
}

#[derive(serde::Serialize)]
struct PeriodTotal {
    period: String,
    input: u64,
    output: u64,
    cache_read: u64,
    cache_creation: u64,
    total: u64,
    cost: Option<f64>,
}

fn report(usage: &Accumulator, opts: &Options) -> Report {
    Report {
        granularity: granularity(opts.period),
        rows: sorted_entries(usage)
            .into_iter()
            .map(|(period, spec, entry)| row(period, spec, entry))
            .collect(),
        subtotals: period_totals(usage),
        notes: notes(),
    }
}

/// The summed usage of each period, ascending.
fn period_totals(usage: &Accumulator) -> Vec<PeriodTotal> {
    let mut periods: Vec<(&str, StoredTokenUsage)> = usage
        .rows
        .iter()
        .map(|(period, specs)| (period.as_str(), sum_specs(specs)))
        .collect();
    periods.sort_by(|a, b| a.0.cmp(b.0));
    periods
        .into_iter()
        .map(|(period, usage)| PeriodTotal {
            period: period.to_owned(),
            input: usage.input,
            output: usage.output,
            cache_read: usage.cache_read,
            cache_creation: usage.cache_creation,
            total: usage.total(),
            cost: usage.cost,
        })
        .collect()
}

fn sum_specs(specs: &HashMap<String, StoredTokenUsage>) -> StoredTokenUsage {
    let mut total = StoredTokenUsage::default();
    for entry in specs.values() {
        total += *entry;
    }
    total
}

/// Period ascending, then total descending, with the spec name breaking ties.
fn sorted_entries(usage: &Accumulator) -> Vec<(&str, &str, StoredTokenUsage)> {
    let mut entries: Vec<(&str, &str, StoredTokenUsage)> = usage
        .rows
        .iter()
        .flat_map(|(period, specs)| {
            specs
                .iter()
                .map(move |(spec, entry)| (period.as_str(), spec.as_str(), *entry))
        })
        .collect();
    entries.sort_by(|a, b| {
        a.0.cmp(b.0)
            .then(b.2.total().cmp(&a.2.total()))
            .then(a.1.cmp(b.1))
    });
    entries
}

fn row(period: &str, spec: &str, usage: StoredTokenUsage) -> Row {
    Row {
        period: period.to_owned(),
        model: spec.to_owned(),
        input: usage.input,
        output: usage.output,
        cache_read: usage.cache_read,
        cache_creation: usage.cache_creation,
        total: usage.total(),
        cost: usage.cost,
    }
}

fn granularity(period: UsagePeriod) -> String {
    match period {
        UsagePeriod::Day => "day".to_owned(),
        UsagePeriod::Week => "week".to_owned(),
        UsagePeriod::Month => "month".to_owned(),
        UsagePeriod::Year => "year".to_owned(),
    }
}

fn notes() -> Vec<String> {
    vec![NOTE_BUCKETING.to_owned()]
}

fn render_table(usage: &Accumulator) {
    let mut rows: Vec<[String; 8]> = Vec::new();
    let mut period: Option<&str> = None;
    let mut subtotal = StoredTokenUsage::default();
    for (entry_period, spec, entry) in sorted_entries(usage) {
        if period != Some(entry_period) {
            if let Some(period) = period {
                rows.push(cells(period, TOTAL_ROW_LABEL, subtotal));
            }
            period = Some(entry_period);
            subtotal = StoredTokenUsage::default();
        }
        rows.push(cells(entry_period, spec, entry));
        subtotal += entry;
    }
    if let Some(period) = period {
        rows.push(cells(period, TOTAL_ROW_LABEL, subtotal));
    }
    let total = usage.total_row();
    if !rows.is_empty() && (total.total() > 0 || total.cost.is_some()) {
        rows.push(cells(TOTAL_ROW_LABEL, "", total));
    }
    let mut out = String::new();
    if rows.is_empty() {
        out.push_str(NO_USAGE);
    } else {
        let mut widths = HEADERS.map(UnicodeWidthStr::width);
        for row in &rows {
            for (w, cell) in widths.iter_mut().zip(row) {
                *w = (*w).max(cell.width());
            }
        }
        out.push_str(&format_row(&HEADERS, &widths));
        for row in &rows {
            let cells: [&str; 8] = std::array::from_fn(|i| row[i].as_str());
            out.push('\n');
            out.push_str(&format_row(&cells, &widths));
        }
    }
    for note in notes() {
        out.push('\n');
        out.push_str(&note);
    }
    println!("{out}");
}

fn cells(period: &str, model: &str, usage: StoredTokenUsage) -> [String; 8] {
    [
        period.to_owned(),
        model.to_owned(),
        fmt_tokens(usage.input),
        fmt_tokens(usage.output),
        fmt_tokens(usage.cache_read),
        fmt_tokens(usage.cache_creation),
        fmt_tokens(usage.total()),
        fmt_cost(usage.cost),
    ]
}

fn fmt_tokens(n: u64) -> String {
    let digits = n.to_string();
    let mut grouped = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, d) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(d);
    }
    grouped
}

fn fmt_cost(cost: Option<f64>) -> String {
    cost.map_or(NO_COST.to_owned(), |c| format!("{COST_PREFIX}{c:.2}"))
}

fn format_row(cells: &[&str; 8], widths: &[usize; 8]) -> String {
    let mut line = String::new();
    for (i, (cell, w)) in cells.iter().zip(widths).enumerate() {
        if i > 0 {
            line.push_str(COLUMN_GAP);
        }
        line.push_str(cell);
        for _ in cell.width()..*w {
            line.push(' ');
        }
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;
    use maki_storage::id::MakiId;
    use test_case::test_case;

    const EPOCH: u64 = 1_767_312_000;
    const PROJECT: &str = "/home/dev/maki";
    const SONNET: &str = "anthropic/claude-sonnet-4";
    const GLM: &str = "zai/glm-4.7";
    type Tokens = (u64, u64, u64, u64);
    type SpecTokens<'a> = (&'a str, Tokens);
    const USAGE_DAY_A: Tokens = (10, 20, 5, 2);
    const USAGE_DAY_B: Tokens = (30, 40, 15, 8);
    const USAGE_SUM: Tokens = (40, 60, 20, 10);
    const RECORDED_COST: f64 = 1.25;

    #[test_case(UsagePeriod::Day, EPOCH, "2026-01-02" ; "day")]
    #[test_case(UsagePeriod::Week, EPOCH, "2026-W01" ; "week")]
    #[test_case(UsagePeriod::Month, EPOCH, "2026-01" ; "month")]
    #[test_case(UsagePeriod::Year, EPOCH, "2026" ; "year")]
    fn period_of_formats_the_epoch_second(period: UsagePeriod, epoch: u64, expected: &str) {
        assert_eq!(
            period_of(epoch, period, &TimeZone::UTC).as_deref(),
            Some(expected)
        );
    }

    fn filters(model: Option<&str>, provider: Option<&str>) -> Filters {
        Filters::new(&Options {
            period: UsagePeriod::Month,
            global: true,
            project: None,
            model: model.map(str::to_owned),
            provider: provider.map(str::to_owned),
            since: None,
            before: None,
            json: false,
        })
    }

    fn session(
        created_at: u64,
        model: &str,
        usage_by_spec: &[SpecTokens<'_>],
        total: Tokens,
    ) -> SessionUsage {
        let (input, output, cache_creation, cache_read) = total;
        SessionUsage {
            id: MakiId::generate(),
            cwd: PROJECT.to_owned(),
            created_at,
            model: model.to_owned(),
            usage_by_spec: usage_by_spec
                .iter()
                .map(|(spec, (input, output, cache_creation, cache_read))| {
                    (
                        (*spec).to_owned(),
                        StoredTokenUsage {
                            input: *input,
                            output: *output,
                            cache_creation: *cache_creation,
                            cache_read: *cache_read,
                            cost: None,
                            subsidised_list_cost: None,
                        },
                    )
                })
                .collect(),
            total: StoredTokenUsage {
                input,
                output,
                cache_creation,
                cache_read,
                cost: None,
                subsidised_list_cost: None,
            },
        }
    }

    fn spec(usage: &Accumulator, period: &str, model: &str) -> StoredTokenUsage {
        usage
            .rows
            .get(period)
            .and_then(|specs| specs.get(model))
            .copied()
            .unwrap_or_default()
    }

    fn tokens(usage: &StoredTokenUsage) -> Tokens {
        (
            usage.input,
            usage.output,
            usage.cache_creation,
            usage.cache_read,
        )
    }

    fn default_opts() -> Options {
        Options {
            period: UsagePeriod::Day,
            global: true,
            project: None,
            model: None,
            provider: None,
            since: None,
            before: None,
            json: false,
        }
    }

    #[test]
    fn a_session_lands_in_its_start_period_under_its_breakdown_or_its_recorded_model() {
        let mut usage = Accumulator::default();
        let per_model = session(EPOCH, SONNET, &[(SONNET, USAGE_DAY_A)], USAGE_DAY_A);
        let breakdownless = session(EPOCH, GLM, &[], USAGE_DAY_B);
        let empty = session(EPOCH, GLM, &[], (0, 0, 0, 0));
        let opts = default_opts();
        attribute(&per_model, &opts, &TimeZone::UTC, &mut usage);
        attribute(&breakdownless, &opts, &TimeZone::UTC, &mut usage);
        attribute(&empty, &opts, &TimeZone::UTC, &mut usage);

        assert_eq!(spec(&usage, "2026-01-02", SONNET).input, USAGE_DAY_A.0);
        assert_eq!(spec(&usage, "2026-01-02", GLM).input, USAGE_DAY_B.0);
        assert_eq!(usage.rows.get("2026-01-02").unwrap().len(), 2);
    }

    #[test_case(Some("sonnet"), None, true ; "model_filter_matches")]
    #[test_case(Some("glm"), None, false ; "model_filter_misses")]
    #[test_case(None, Some("ANTHROPIC"), true ; "provider_filter_matches")]
    #[test_case(None, Some("ZAI"), false ; "provider_filter_misses")]
    fn a_filter_applies_to_a_breakdownless_session_by_its_recorded_model(
        model: Option<&str>,
        provider: Option<&str>,
        kept: bool,
    ) {
        let mut usage = Accumulator::default();
        let opts = Options {
            model: model.map(str::to_owned),
            provider: provider.map(str::to_owned),
            ..default_opts()
        };
        let breakdownless = session(EPOCH, SONNET, &[], USAGE_DAY_A);
        attribute(&breakdownless, &opts, &TimeZone::UTC, &mut usage);

        assert_eq!(usage.rows.is_empty(), !kept);
    }

    #[test]
    fn a_model_the_registry_does_not_know_still_shows_its_tokens() {
        let mut usage = Accumulator::default();
        let removed = session(EPOCH, "retired/model", &[], USAGE_DAY_A);
        attribute(&removed, &default_opts(), &TimeZone::UTC, &mut usage);

        let row = spec(&usage, "2026-01-02", "retired/model");
        assert_eq!(tokens(&row), USAGE_DAY_A);
        assert_eq!(row.cost, None);
    }

    #[test]
    fn a_breakdownless_session_gets_a_cost_for_a_priced_model() {
        let mut usage = Accumulator::default();
        let headless = session(EPOCH, SONNET, &[], USAGE_DAY_A);
        attribute(&headless, &default_opts(), &TimeZone::UTC, &mut usage);

        assert!(spec(&usage, "2026-01-02", SONNET).cost.is_some());
    }

    #[test]
    fn headless_turns_on_a_breakdown_session_add_their_gap_under_its_model() {
        let mut usage = Accumulator::default();
        // The TUI part left a breakdown; later headless turns only grew the
        // total, so the difference is usage with no breakdown row.
        let continued = session(EPOCH, GLM, &[(SONNET, USAGE_DAY_A)], USAGE_SUM);
        attribute(&continued, &default_opts(), &TimeZone::UTC, &mut usage);

        assert_eq!(spec(&usage, "2026-01-02", SONNET).input, USAGE_DAY_A.0);
        assert_eq!(tokens(&spec(&usage, "2026-01-02", GLM)), USAGE_DAY_B);
    }

    #[test]
    fn a_headless_gap_prices_on_top_of_a_same_model_recorded_cost() {
        let mut usage = Accumulator::default();
        // The TUI part ran on SONNET and stored a cost; headless turns
        // continued on the same model and only grew the total.
        let mut continued = session(EPOCH, SONNET, &[(SONNET, USAGE_DAY_A)], USAGE_SUM);
        continued.usage_by_spec.get_mut(SONNET).unwrap().cost = Some(RECORDED_COST);
        attribute(&continued, &default_opts(), &TimeZone::UTC, &mut usage);

        let row = spec(&usage, "2026-01-02", SONNET);
        assert_eq!(tokens(&row), USAGE_SUM);
        // The gap is priced at list rates and added to the recorded cost, not
        // hidden behind it.
        let gap = breakdown_gap(&continued.total, &continued.usage_by_spec);
        let list = Model::from_spec(SONNET)
            .unwrap()
            .list_cost(&gap.into(), STANDARD_RATES)
            .unwrap();
        assert_eq!(row.cost, Some(RECORDED_COST + list));
    }

    #[test_case(Some("SONNET"), None ; "model_substring_is_case_insensitive")]
    #[test_case(None, Some("zai") ; "provider_prefix_matches")]
    fn a_filter_keeps_only_the_matching_specs(model: Option<&str>, provider: Option<&str>) {
        let mut usage = Accumulator::default();
        let opts = Options {
            model: model.map(str::to_owned),
            provider: provider.map(str::to_owned),
            ..default_opts()
        };
        let s = session(
            EPOCH,
            SONNET,
            &[(SONNET, USAGE_DAY_A), (GLM, USAGE_DAY_B)],
            USAGE_SUM,
        );
        attribute(&s, &opts, &TimeZone::UTC, &mut usage);

        let kept = [SONNET, GLM]
            .into_iter()
            .filter(|spec| filters(model, provider).keeps(spec))
            .count();
        assert_eq!(kept, 1);
        assert_eq!(usage.rows.get("2026-01-02").unwrap().len(), kept);
    }

    #[test]
    fn rows_reconcile_with_the_session_totals() {
        let mut usage = Accumulator::default();
        let opts = default_opts();
        let per_model = session(
            EPOCH,
            SONNET,
            &[(SONNET, USAGE_DAY_A), (GLM, USAGE_DAY_B)],
            USAGE_SUM,
        );
        let breakdownless = session(EPOCH, GLM, &[], USAGE_DAY_A);
        let empty = session(EPOCH, GLM, &[], (0, 0, 0, 0));
        for s in [&per_model, &breakdownless, &empty] {
            attribute(s, &opts, &TimeZone::UTC, &mut usage);
        }

        // The rows add up to the sessions' own totals. Cost is not compared:
        // the scan reads tokens only, and settling prices rows no scan stored.
        let expected = sum_usage([per_model.total, breakdownless.total, empty.total]);
        assert_eq!(tokens(&usage.total_row()), tokens(&expected));

        let entries = sorted_entries(&usage);
        let report = report(&usage, &opts);
        assert_eq!(report.rows.len(), entries.len());
        assert!(
            report
                .rows
                .windows(2)
                .all(|pair| pair[0].period <= pair[1].period)
        );
    }

    #[test]
    fn period_subtotals_sum_the_rows_of_each_period() {
        let mut usage = Accumulator::default();
        let opts = default_opts();
        let first = session(EPOCH, SONNET, &[(SONNET, USAGE_DAY_A)], USAGE_DAY_A);
        let second = session(EPOCH + 86_400, GLM, &[(GLM, USAGE_DAY_B)], USAGE_DAY_B);
        for s in [&first, &second] {
            attribute(s, &opts, &TimeZone::UTC, &mut usage);
        }

        let report = report(&usage, &opts);
        assert_eq!(report.subtotals.len(), 2);
        assert_eq!(report.subtotals[0].period, "2026-01-02");
        assert_eq!(report.subtotals[0].input, USAGE_DAY_A.0);
        assert_eq!(report.subtotals[1].period, "2026-01-03");
        assert_eq!(report.subtotals[1].input, USAGE_DAY_B.0);
        let row_total: u64 = report.rows.iter().map(|row| row.total).sum();
        let subtotal_total: u64 = report.subtotals.iter().map(|subtotal| subtotal.total).sum();
        assert_eq!(row_total, subtotal_total);
        assert_eq!(subtotal_total, usage.total_row().total());
    }

    fn sum_usage(usage: [StoredTokenUsage; 3]) -> StoredTokenUsage {
        let mut total = StoredTokenUsage::default();
        for entry in usage {
            total += entry;
        }
        total
    }

    #[test_case("2026", 1_767_225_600 ; "bare_year")]
    #[test_case("2026-12", 1_796_083_200 ; "year_month")]
    #[test_case("2026-12-01", 1_796_083_200 ; "december_first")]
    #[test_case("2027-01-01", 1_798_761_600 ; "next_year")]
    fn parse_date_reads_a_calendar_date_in_utc(value: &str, expected: u64) {
        assert_eq!(
            parse_date(value, "--since", &TimeZone::UTC).unwrap(),
            expected
        );
    }

    #[test_case("not-a-date" ; "words")]
    #[test_case("26" ; "two_digit_year")]
    #[test_case("2026-1" ; "unpadded_month")]
    #[test_case("2026-13" ; "month_13")]
    #[test_case("2026-02-30" ; "february_30")]
    #[test_case("2026-12-01-01" ; "four_parts")]
    fn a_bad_date_is_an_error(value: &str) {
        let opts = Options {
            since: Some(value.to_owned()),
            ..default_opts()
        };
        assert!(DateRange::parse(&opts, &TimeZone::UTC).is_err());
    }

    #[test]
    fn a_year_bound_excludes_the_year_it_names() {
        let opts = Options {
            since: Some("2025".to_owned()),
            before: Some("2026".to_owned()),
            ..default_opts()
        };
        let range = DateRange::parse(&opts, &TimeZone::UTC).unwrap();
        let tz = TimeZone::UTC;
        assert!(range.keeps(parse_date("2025-12-31", "--since", &tz).unwrap()));
        assert!(!range.keeps(parse_date("2026-01-01", "--since", &tz).unwrap()));
    }

    #[test]
    fn a_range_ending_before_it_starts_is_an_error() {
        let opts = Options {
            since: Some("2027-01-01".to_owned()),
            before: Some("2026-12-01".to_owned()),
            ..default_opts()
        };
        assert!(DateRange::parse(&opts, &TimeZone::UTC).is_err());
    }

    #[test]
    fn a_date_range_keeps_the_starts_inside_it() {
        let start = parse_date("2026-12-01", "--since", &TimeZone::UTC).unwrap();
        let end = parse_date("2027-01-01", "--before", &TimeZone::UTC).unwrap();
        let range = DateRange {
            since: Some(start),
            before: Some(end),
        };
        assert!(range.keeps(start));
        assert!(!range.keeps(start - 1));
        assert!(range.keeps(end - 1));
        assert!(!range.keeps(end));
        assert!(
            DateRange {
                since: None,
                before: None,
            }
            .keeps(0)
        );
    }

    #[test]
    fn scope_cwd_resolves_the_project_flag() {
        let dir = env::current_dir().unwrap();
        let opts = Options {
            global: false,
            project: Some(dir.to_string_lossy().into_owned()),
            ..default_opts()
        };
        assert_eq!(
            scope_cwd(&opts).unwrap(),
            Some(dir.to_string_lossy().into_owned())
        );
    }

    #[test]
    fn scope_cwd_rejects_a_project_that_cannot_be_resolved() {
        let opts = Options {
            global: false,
            project: Some("definitely/not/a/real/dir".to_owned()),
            ..default_opts()
        };
        assert!(scope_cwd(&opts).is_err());
    }

    #[test]
    fn the_global_scope_has_no_project() {
        assert_eq!(scope_cwd(&default_opts()).unwrap(), None);
    }

    #[test]
    fn keep_needs_a_matching_cwd_and_a_start_inside_the_range() {
        let s = session(EPOCH, SONNET, &[(SONNET, USAGE_DAY_A)], USAGE_DAY_A);
        let open = DateRange {
            since: None,
            before: None,
        };
        assert!(keep(&s, Some(PROJECT), &open));
        assert!(!keep(&s, Some("/other/project"), &open));
        assert!(keep(&s, None, &open));
        let excluded = DateRange {
            since: Some(EPOCH + 1),
            before: None,
        };
        assert!(!keep(&s, Some(PROJECT), &excluded));
    }
}
