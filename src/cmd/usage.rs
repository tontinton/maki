use std::collections::HashMap;
use std::collections::HashSet;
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
use maki_storage::id::MakiId;
use maki_storage::paths::canonicalize_strict;
use maki_storage::sessions::{SESSIONS_DIR, SessionUsage, StoredTokenUsage, usage_all};
use maki_storage::usage::{TurnUsage, usage_scan};
use maki_storage::{StateDir, println};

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

const NOTE_BUCKETING: &str = "Each recorded round counts toward the period it was billed in. A session with no recorded rounds counts toward the period it began in.";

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
    let ledgers = usage_scan(&storage.path().join(SESSIONS_DIR)).context("scan usage ledgers")?;
    let tz = TimeZone::system();
    let cwd = scope_cwd(&opts)?;
    let range = DateRange::parse(&opts, &tz)?;
    let mut usage = Accumulator::default();
    let live: HashSet<MakiId> = sessions.iter().map(|s| s.id).collect();
    for session in sessions.iter() {
        match ledgers.get(&session.id) {
            Some(rows) => attribute_rounds(
                session,
                rows,
                &opts,
                &tz,
                &range,
                cwd.as_deref(),
                &mut usage,
            ),
            None => {
                if in_project(session, cwd.as_deref()) && range.keeps(session.created_at) {
                    attribute(session, &opts, &tz, &mut usage);
                }
            }
        }
    }
    // A ledger outlives the session it bills for, so a deleted chat still
    // counts toward the month it ran in.
    for rows in ledgers.iter().filter(|(id, _)| !live.contains(id)) {
        attribute_orphan(rows.1, &opts, &tz, cwd.as_deref(), &range, &mut usage);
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

fn in_project(s: &SessionUsage, cwd: Option<&str>) -> bool {
    cwd.is_none_or(|cwd| s.cwd == cwd)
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

/// Attribute one session's recorded rounds. A round keeps the model it ran on
/// and lands in the period it was billed in, which a session file cannot answer
/// because it keeps one start date and one model for the whole session. Each
/// round is filtered by the project it was billed in, because a session that
/// moved directories does not keep all its rounds in one place.
fn attribute_rounds(
    session: &SessionUsage,
    rows: &[TurnUsage],
    opts: &Options,
    tz: &TimeZone,
    range: &DateRange,
    cwd: Option<&str>,
    usage: &mut Accumulator,
) {
    let filters = Filters::new(opts);
    let model = Model::from_spec(&session.model).ok();
    for row in rows {
        if !cwd.is_none_or(|cwd| row.cwd == cwd) || !range.keeps(row.at) {
            continue;
        }
        let Some(period) = period_of(row.at, opts.period, tz) else {
            continue;
        };
        let mut priced = row.usage;
        if let Some(model) = &model {
            priced.cost = model_cost(&row.model, &priced, model, STANDARD_RATES);
        }
        usage.add_model(&period, &row.model, priced, &filters);
    }
    // The leftover has no round to read a project from, so it follows the
    // session's own directory.
    if !in_project(session, cwd) || !range.keeps(session.created_at) {
        return;
    }
    // A session records totals its rounds need not cover, a compaction round
    // for one and every round written before the ledger existed. Nothing says
    // when those were billed, so they land in the period it started in.
    let Some(period) = period_of(session.created_at, opts.period, tz) else {
        return;
    };
    for (spec, gap) in leftover(session, rows) {
        let mut priced = gap;
        if let Some(model) = &model {
            priced.cost = model_cost(&spec, &gap, model, STANDARD_RATES);
        }
        usage.add_model(&period, &spec, priced, &filters);
    }
}

/// `total` past what the rounds claimed, in tokens and in what was paid. The
/// stored price goes with the tokens, because a subscription session recorded
/// what it actually paid and re-estimating it at list rates would invent a
/// bill. A claim never exceeds the total, so both saturate.
fn past_paid(total: &StoredTokenUsage, claimed: &StoredTokenUsage) -> StoredTokenUsage {
    let mut gap = past(total, claimed);
    gap.cost = match (total.cost, claimed.cost) {
        (Some(paid), Some(billed)) => Some((paid - billed).max(0.0)),
        (Some(paid), None) => Some(paid),
        (None, _) => None,
    };
    gap
}

/// What the session recorded that no round claimed, per model. Splitting it per
/// model keeps a session that moved models from pricing its whole remainder
/// against the last one. The part past the breakdown that a headless run never
/// splits lands under the model it recorded.
///
/// The session can name another model for a round than the log does, and then
/// that model seems to have spent more than its rounds. So all shares together
/// get no more than what the session spent beyond the log, unless the file lost
/// a round the log has, which hides how much that is. The session's own model
/// comes last, since rounds of an unknown model are recorded under it.
fn leftover(session: &SessionUsage, rows: &[TurnUsage]) -> HashMap<String, StoredTokenUsage> {
    let mut claimed: HashMap<String, StoredTokenUsage> = HashMap::new();
    for row in rows {
        *claimed.entry(row.model.clone()).or_default() += row.usage;
    }
    let mut recorded = sum_specs(&session.usage_by_spec);
    recorded += breakdown_gap(&session.total, &session.usage_by_spec);
    let logged = sum_specs(&claimed);
    let lost_none = is_zero(&past(&logged, &recorded));
    let mut room = past_paid(&recorded, &logged);
    let mut left: HashMap<String, StoredTokenUsage> = HashMap::new();
    let mut specs: Vec<_> = session.usage_by_spec.iter().collect();
    specs.sort_unstable_by_key(|&(spec, _)| (*spec == session.model, spec));
    for (spec, recorded) in specs {
        let mut share = past_paid(recorded, &claimed.get(spec).copied().unwrap_or_default());
        let mut excess = past_paid(&share, &room);
        // A share that fits keeps its price, since tokens in no breakdown make the
        // price of `room` too low.
        if lost_none && !is_zero(&excess) {
            // Rounds without a price say nothing of it, so the cut takes a part as
            // large as that of the tokens. A share left with no price would be
            // billed at list rates, which a subscription never paid.
            if logged.cost.is_none() {
                let part = excess.total() as f64 / share.total() as f64;
                excess.cost = share.cost.map(|cost| cost * part);
            }
            share = past_paid(&share, &excess);
        }
        room = past_paid(&room, &share);
        if !is_zero(&share) {
            left.insert(spec.clone(), share);
        }
    }
    // No model of the breakdown has these tokens, so none has their price.
    let rest = StoredTokenUsage { cost: None, ..room };
    if !is_zero(&rest) {
        *left.entry(session.model.clone()).or_default() += rest;
    }
    left
}

/// The rounds of a session that no longer exists. They carry their own project,
/// since the session file that named it is gone.
fn attribute_orphan(
    rows: &[TurnUsage],
    opts: &Options,
    tz: &TimeZone,
    cwd: Option<&str>,
    range: &DateRange,
    usage: &mut Accumulator,
) {
    let filters = Filters::new(opts);
    for row in rows {
        if !cwd.is_none_or(|cwd| row.cwd == cwd) || !range.keeps(row.at) {
            continue;
        }
        let Some(period) = period_of(row.at, opts.period, tz) else {
            continue;
        };
        let mut priced = row.usage;
        if let Ok(model) = Model::from_spec(&row.model) {
            priced.cost = model_cost(&row.model, &priced, &model, STANDARD_RATES);
        }
        usage.add_model(&period, &row.model, priced, &filters);
    }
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

/// The session total past the per-model breakdown sum, in tokens.
fn breakdown_gap(
    total: &StoredTokenUsage,
    specs: &HashMap<String, StoredTokenUsage>,
) -> StoredTokenUsage {
    past(total, &sum_specs(specs))
}

/// `total` past what the rounds claimed, in tokens. A claim never exceeds the
/// total, so this saturates at zero.
fn past(total: &StoredTokenUsage, claimed: &StoredTokenUsage) -> StoredTokenUsage {
    StoredTokenUsage {
        input: total.input.saturating_sub(claimed.input),
        output: total.output.saturating_sub(claimed.output),
        cache_creation: total.cache_creation.saturating_sub(claimed.cache_creation),
        cache_read: total.cache_read.saturating_sub(claimed.cache_read),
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
    notes: [&'static str; 1],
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
        notes: [NOTE_BUCKETING],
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
    println!("{out}\n{NOTE_BUCKETING}");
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
    const NO_TOKENS: Tokens = (0, 0, 0, 0);
    const HALF_OF_SUM: Tokens = (20, 30, 10, 5);
    const RECORDED_COST: f64 = 1.25;
    const RECORDED_PAID: f64 = 0.75;
    const DAY: u64 = 86_400;
    const HAIKU: &str = "anthropic/claude-haiku-4-5";
    const USAGE_BEFORE_THE_LOG: Tokens = (100, 200, 50, 20);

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

    fn round(at: u64, model: &str, total: Tokens) -> TurnUsage {
        let (input, output, cache_creation, cache_read) = total;
        TurnUsage {
            at,
            cwd: PROJECT.to_owned(),
            model: model.to_owned(),
            usage: StoredTokenUsage {
                input,
                output,
                cache_creation,
                cache_read,
                cost: None,
                subsidised_list_cost: None,
            },
        }
    }

    fn round_in(cwd: &str, at: u64, model: &str, total: Tokens) -> TurnUsage {
        TurnUsage {
            cwd: cwd.to_owned(),
            ..round(at, model, total)
        }
    }

    fn open_range() -> DateRange {
        DateRange {
            since: None,
            before: None,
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
    fn in_project_needs_a_matching_cwd() {
        let s = session(EPOCH, SONNET, &[(SONNET, USAGE_DAY_A)], USAGE_DAY_A);
        assert!(in_project(&s, Some(PROJECT)));
        assert!(!in_project(&s, Some("/other/project")));
        assert!(in_project(&s, None));
    }

    #[test]
    fn a_round_lands_in_the_period_and_under_the_model_it_billed_on() {
        let mut usage = Accumulator::default();
        let s = session(EPOCH, SONNET, &[], USAGE_SUM);
        attribute_rounds(
            &s,
            &[
                round(EPOCH, SONNET, USAGE_DAY_A),
                round(EPOCH + DAY, GLM, USAGE_DAY_B),
            ],
            &default_opts(),
            &TimeZone::UTC,
            &open_range(),
            None,
            &mut usage,
        );
        assert_eq!(tokens(&spec(&usage, "2026-01-02", SONNET)), USAGE_DAY_A);
        assert_eq!(tokens(&spec(&usage, "2026-01-03", GLM)), USAGE_DAY_B);
    }

    #[test]
    fn what_no_round_claimed_lands_under_the_recorded_model() {
        let mut usage = Accumulator::default();
        let s = session(EPOCH, GLM, &[], USAGE_SUM);
        attribute_rounds(
            &s,
            &[round(EPOCH, SONNET, USAGE_DAY_A)],
            &default_opts(),
            &TimeZone::UTC,
            &open_range(),
            None,
            &mut usage,
        );
        assert_eq!(tokens(&spec(&usage, "2026-01-02", SONNET)), USAGE_DAY_A);
        assert_eq!(tokens(&spec(&usage, "2026-01-02", GLM)), USAGE_DAY_B);
    }

    #[test]
    fn a_range_keeps_the_rounds_billed_inside_it() {
        let mut usage = Accumulator::default();
        let s = session(EPOCH, SONNET, &[], USAGE_SUM);
        attribute_rounds(
            &s,
            &[
                round(EPOCH, SONNET, USAGE_DAY_A),
                round(EPOCH + DAY, GLM, USAGE_DAY_B),
            ],
            &default_opts(),
            &TimeZone::UTC,
            &DateRange {
                since: Some(EPOCH + DAY),
                before: None,
            },
            None,
            &mut usage,
        );
        assert_eq!(tokens(&spec(&usage, "2026-01-02", SONNET)), NO_TOKENS);
        assert_eq!(tokens(&spec(&usage, "2026-01-03", GLM)), USAGE_DAY_B);
    }

    #[test]
    fn a_round_outside_the_range_does_not_read_as_unclaimed() {
        let mut usage = Accumulator::default();
        let s = session(EPOCH, SONNET, &[], USAGE_SUM);
        attribute_rounds(
            &s,
            &[
                round(EPOCH, SONNET, USAGE_DAY_A),
                round(EPOCH + DAY, GLM, USAGE_DAY_B),
            ],
            &default_opts(),
            &TimeZone::UTC,
            &DateRange {
                since: Some(EPOCH),
                before: Some(EPOCH + DAY),
            },
            None,
            &mut usage,
        );
        assert_eq!(tokens(&spec(&usage, "2026-01-02", SONNET)), USAGE_DAY_A);
        assert_eq!(tokens(&spec(&usage, "2026-01-03", GLM)), NO_TOKENS);
    }

    /// Sonnet spent [`USAGE_DAY_A`] and GLM [`USAGE_DAY_B`] in every case.
    /// "Seeded" is a headless session the TUI opened on Sonnet, so the breakdown
    /// says Sonnet spent it all.
    #[test_case(&[(SONNET, USAGE_DAY_A), (GLM, USAGE_DAY_B)], &[(GLM, USAGE_DAY_B)] ; "moved_models")]
    #[test_case(&[(SONNET, USAGE_SUM)], &[(SONNET, USAGE_DAY_A), (GLM, USAGE_DAY_B)] ; "seeded_and_all_claimed")]
    #[test_case(&[(SONNET, USAGE_SUM)], &[(GLM, USAGE_DAY_B)] ; "seeded_and_partly_claimed")]
    fn a_session_on_two_models_reports_each_models_own_spend(
        breakdown: &[SpecTokens<'_>],
        billed: &[SpecTokens<'_>],
    ) {
        let mut usage = Accumulator::default();
        let s = session(EPOCH, GLM, breakdown, USAGE_SUM);
        let rows: Vec<TurnUsage> = billed
            .iter()
            .map(|(model, tokens)| round(EPOCH, model, *tokens))
            .collect();
        attribute_rounds(
            &s,
            &rows,
            &default_opts(),
            &TimeZone::UTC,
            &open_range(),
            None,
            &mut usage,
        );
        assert_eq!(tokens(&spec(&usage, "2026-01-02", GLM)), USAGE_DAY_B);
        assert_eq!(tokens(&spec(&usage, "2026-01-02", SONNET)), USAGE_DAY_A);
    }

    fn reported(session: &SessionUsage, rounds: &[TurnUsage]) -> Accumulator {
        let mut usage = Accumulator::default();
        attribute_rounds(
            session,
            rounds,
            &default_opts(),
            &TimeZone::UTC,
            &open_range(),
            None,
            &mut usage,
        );
        usage
    }

    fn plus(one: Tokens, other: Tokens) -> Tokens {
        (
            one.0 + other.0,
            one.1 + other.1,
            one.2 + other.2,
            one.3 + other.3,
        )
    }

    /// The session file can name another model for a round than the log does,
    /// since what it did not hear of went to the model it ran on.
    #[test_case(SONNET, GLM, NO_TOKENS ; "sonnet_as_glm")]
    #[test_case(GLM, SONNET, NO_TOKENS ; "glm_as_sonnet")]
    #[test_case(SONNET, GLM, USAGE_BEFORE_THE_LOG ; "sonnet_as_glm_in_an_older_session")]
    #[test_case(GLM, SONNET, USAGE_BEFORE_THE_LOG ; "glm_as_sonnet_in_an_older_session")]
    fn a_round_filed_under_another_model_counts_once(ran_on: &str, filed: &str, older: Tokens) {
        let is_older = older != NO_TOKENS;
        let older_paid = if is_older { RECORDED_COST } else { 0.0 };
        let total = plus(older, USAGE_SUM);
        let mut s = session(EPOCH, filed, &[(filed, total)], total);
        s.usage_by_spec.get_mut(filed).unwrap().cost = Some(older_paid + 3.0 * RECORDED_PAID);
        let mut rounds = [
            round(EPOCH + DAY, filed, USAGE_DAY_A),
            round(EPOCH + DAY, ran_on, USAGE_DAY_B),
        ];
        rounds[0].usage.cost = Some(RECORDED_PAID);
        rounds[1].usage.cost = Some(2.0 * RECORDED_PAID);

        let usage = reported(&s, &rounds);
        let left = spec(&usage, "2026-01-02", filed);
        assert_eq!(tokens(&left), older);
        assert_eq!(left.cost, is_older.then_some(older_paid));
        assert_eq!(tokens(&spec(&usage, "2026-01-03", ran_on)), USAGE_DAY_B);
        assert_eq!(tokens(&usage.total_row()), total);
    }

    /// Only the session's own model gets rounds it did not run, so what older
    /// builds recorded of the others stays.
    #[test]
    fn a_misfiled_round_leaves_the_other_models_their_share() {
        let rows = [(SONNET, USAGE_DAY_A), (GLM, USAGE_DAY_B)];
        let s = session(EPOCH, GLM, &rows, USAGE_SUM);
        let usage = reported(&s, &[round(EPOCH + DAY, HAIKU, USAGE_DAY_B)]);

        assert_eq!(tokens(&spec(&usage, "2026-01-02", SONNET)), USAGE_DAY_A);
        assert_eq!(tokens(&spec(&usage, "2026-01-02", GLM)), NO_TOKENS);
        assert_eq!(tokens(&usage.total_row()), USAGE_SUM);
    }

    /// The log can have a round the file lost, like one a tab was cut in as it
    /// left the session. It takes nothing off what the session spent before.
    #[test]
    fn a_round_the_file_lost_leaves_what_the_session_spent_before() {
        let older = USAGE_BEFORE_THE_LOG;
        let mut s = session(EPOCH, SONNET, &[(SONNET, older)], older);
        s.usage_by_spec.get_mut(SONNET).unwrap().cost = Some(RECORDED_COST);
        let lost = plus(older, USAGE_SUM);

        let usage = reported(&s, &[round(EPOCH + DAY, HAIKU, lost)]);
        let left = spec(&usage, "2026-01-02", SONNET);
        assert_eq!((tokens(&left), left.cost), (older, Some(RECORDED_COST)));
        assert_eq!(tokens(&usage.total_row()), plus(older, lost));
    }

    /// An older build's `-p` logs its rounds and adds them to the total, but no
    /// model of the file has them. The price a tab stored before stays whole.
    #[test]
    fn rounds_no_model_of_the_file_has_cost_the_others_nothing() {
        let mut s = session(EPOCH, GLM, &[(SONNET, USAGE_DAY_A)], USAGE_SUM);
        s.usage_by_spec.get_mut(SONNET).unwrap().cost = Some(RECORDED_PAID);
        let mut logged = round(EPOCH + DAY, GLM, USAGE_DAY_B);
        logged.usage.cost = Some(RECORDED_COST);

        let usage = reported(&s, &[logged]);
        let tab = spec(&usage, "2026-01-02", SONNET);
        assert_eq!((tokens(&tab), tab.cost), (USAGE_DAY_A, Some(RECORDED_PAID)));
        assert_eq!(tokens(&usage.total_row()), USAGE_SUM);
    }

    #[test]
    fn a_deleted_sessions_rounds_answer_to_the_project_they_carry() {
        let rows = [round(EPOCH, SONNET, USAGE_DAY_A)];
        let mut same = Accumulator::default();
        attribute_orphan(
            &rows,
            &default_opts(),
            &TimeZone::UTC,
            Some(PROJECT),
            &open_range(),
            &mut same,
        );
        assert_eq!(tokens(&spec(&same, "2026-01-02", SONNET)), USAGE_DAY_A);

        let mut other = Accumulator::default();
        attribute_orphan(
            &rows,
            &default_opts(),
            &TimeZone::UTC,
            Some("/other/project"),
            &open_range(),
            &mut other,
        );
        assert_eq!(
            tokens(&spec(&other, "2026-01-02", SONNET)),
            NO_TOKENS,
            "another project's rounds do not report here"
        );
    }

    #[test]
    fn a_live_sessions_rounds_answer_to_the_project_they_carry() {
        // A session that moved directories keeps its spend where each round was
        // billed, the same rule a deleted session's rounds follow.
        let rows = [
            round_in(PROJECT, EPOCH, SONNET, USAGE_DAY_A),
            round_in("/other/project", EPOCH + DAY, GLM, USAGE_DAY_B),
        ];
        let s = session(EPOCH, SONNET, &[], USAGE_SUM);

        let mut here = Accumulator::default();
        attribute_rounds(
            &s,
            &rows,
            &default_opts(),
            &TimeZone::UTC,
            &open_range(),
            Some(PROJECT),
            &mut here,
        );
        assert_eq!(tokens(&spec(&here, "2026-01-02", SONNET)), USAGE_DAY_A);
        assert_eq!(
            tokens(&spec(&here, "2026-01-03", GLM)),
            NO_TOKENS,
            "the moved round bills to its own project"
        );

        let mut there = Accumulator::default();
        attribute_rounds(
            &s,
            &rows,
            &default_opts(),
            &TimeZone::UTC,
            &open_range(),
            Some("/other/project"),
            &mut there,
        );
        assert_eq!(tokens(&spec(&there, "2026-01-02", SONNET)), NO_TOKENS);
        assert_eq!(tokens(&spec(&there, "2026-01-03", GLM)), USAGE_DAY_B);
    }

    #[test_case(NO_TOKENS, RECORDED_PAID ; "whole_share")]
    #[test_case(HALF_OF_SUM, RECORDED_PAID / 2.0 ; "share_cut_by_a_round_on_another_model")]
    fn the_unclaimed_spend_keeps_what_it_was_recorded_to_cost(claimed: Tokens, paid: f64) {
        // A subscription session stored what it actually paid. Repricing its
        // unclaimed share at list rates would invent a bill for that month.
        let mut s = session(EPOCH, GLM, &[(SONNET, USAGE_SUM)], USAGE_SUM);
        s.usage_by_spec.get_mut(SONNET).unwrap().cost = Some(RECORDED_PAID);

        let left = leftover(&s, &[round(EPOCH, GLM, claimed)]);
        assert_eq!(
            left.get(SONNET).and_then(|usage| usage.cost),
            Some(paid),
            "the recorded price survives instead of a list-rate guess"
        );
    }
}
