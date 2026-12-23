//! What a turn, and a whole session, cost.
//!
//! Rates live on the model. Turning them into a bill happens here: the
//! wall-clock schedules that scale them, and how a stored session's total comes
//! back. The rule everything else leans on is that a turn is priced once, when
//! it runs, and that number is what gets stored, summed and shown. History is
//! never re-priced, because rates move.

use std::collections::HashMap;
use std::fmt;

use jiff::Timestamp;
use jiff::civil::Weekday;
use jiff::tz::Offset;
use maki_storage::sessions::StoredTokenUsage;
use serde::{Deserialize, Serialize};

use crate::model::{Model, TokenUsage};

const HOURS_PER_DAY: u8 = 24;
/// Multiplier of a provider that bills the same rate around the clock.
pub(crate) const FLAT_RATE: f64 = 1.0;

/// Rates that move with the wall clock. DeepSeek doubles everything during its
/// peak UTC hours, so model tables quote the off-peak rates and the provider's
/// schedule scales the bill inside its windows. It lives in the provider
/// plugin as plain data, so a price change never needs new code.
///
/// One multiplier is enough while providers move all four rates together.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(try_from = "DeclaredSchedule", into = "DeclaredSchedule")]
pub struct PricingSchedule {
    windows: Vec<PricingWindow>,
    weekdays_only: bool,
    multiplier: f64,
}

/// What a plugin writes. Decoding goes through here so every schedule gets
/// checked by `try_from` before it can bill anything.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct DeclaredSchedule {
    windows: Vec<(u8, u8)>,
    multiplier: f64,
    #[serde(default)]
    weekdays_only: bool,
}

/// Half-open `[start, end)` in whole UTC hours. `start > end` wraps past
/// midnight, so a window never needs splitting in two.
#[derive(Debug, Clone, Copy)]
struct PricingWindow {
    start: u8,
    end: u8,
}

impl PricingWindow {
    fn hours(start: u8, end: u8) -> Result<Self, String> {
        if start >= HOURS_PER_DAY {
            return Err(format!("window {start}-{end} starts after the day ends"));
        }
        if end > HOURS_PER_DAY {
            return Err(format!("window {start}-{end} ends after the day ends"));
        }
        if start == end {
            return Err(format!("window {start}-{end} covers no time at all"));
        }
        Ok(Self { start, end })
    }

    fn contains(&self, hour: u8) -> bool {
        if self.start < self.end {
            hour >= self.start && hour < self.end
        } else {
            hour >= self.start || hour < self.end
        }
    }
}

/// `01:00-04:00`, the shape provider docs quote peak hours in.
impl fmt::Display for PricingWindow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:02}:00-{:02}:00", self.start, self.end)
    }
}

impl TryFrom<DeclaredSchedule> for PricingSchedule {
    type Error = String;

    fn try_from(declared: DeclaredSchedule) -> Result<Self, String> {
        if declared.windows.is_empty() {
            return Err("a schedule with no windows never applies; drop it instead".into());
        }
        if declared.multiplier <= FLAT_RATE {
            return Err(
                "model tables quote the off-peak rates, so a schedule only ever adds a surcharge"
                    .into(),
            );
        }
        let windows = declared
            .windows
            .into_iter()
            .map(|(start, end)| PricingWindow::hours(start, end))
            .collect::<Result<Vec<_>, _>>()?;
        if declared.weekdays_only && windows.iter().any(|w| w.start > w.end) {
            return Err(
                "a wrapping window leaves its tail on the next day, which no run of weekdays can bill"
                    .into(),
            );
        }
        Ok(Self {
            windows,
            weekdays_only: declared.weekdays_only,
            multiplier: declared.multiplier,
        })
    }
}

impl From<PricingSchedule> for DeclaredSchedule {
    fn from(schedule: PricingSchedule) -> Self {
        Self {
            windows: schedule.windows.iter().map(|w| (w.start, w.end)).collect(),
            multiplier: schedule.multiplier,
            weekdays_only: schedule.weekdays_only,
        }
    }
}

impl PricingSchedule {
    /// DeepSeek publishes the days in UTC next to the hours, so the UTC weekday
    /// is the rule itself and not an approximation. Their Chinese page words it
    /// as Monday to Friday 09:00-18:00 Beijing, the same instants on the same
    /// days, because the windows sit inside one Beijing date.
    pub(crate) fn multiplier_at(&self, at: Timestamp) -> f64 {
        let at = Offset::UTC.to_datetime(at);
        if self.weekdays_only && matches!(at.weekday(), Weekday::Saturday | Weekday::Sunday) {
            return FLAT_RATE;
        }
        if self.windows.iter().any(|w| w.contains(at.hour() as u8)) {
            self.multiplier
        } else {
            FLAT_RATE
        }
    }
}

/// `2x during 01:00-04:00, 06:00-10:00 UTC, Mon-Fri`. Docs and hints render
/// this rather than restate the hours in prose that drifts.
impl fmt::Display for PricingSchedule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}x during ", self.multiplier)?;
        for (i, window) in self.windows.iter().enumerate() {
            if i > 0 {
                f.write_str(", ")?;
            }
            write!(f, "{window}")?;
        }
        f.write_str(" UTC")?;
        if self.weekdays_only {
            f.write_str(", Mon-Fri")?;
        }
        Ok(())
    }
}

/// The bill a stored session ran up. Status bar, `/usage`, ACP and headless all
/// come here, so they cannot disagree about the same session.
///
/// Turns record what they paid, so summing those is the truth. What was written
/// before that kept counters only, and its estimate against today's table is
/// settled into the entry here, once: after a later turn merges its own cost in,
/// the counters no longer say which of them was already paid for, so estimating
/// again would drop everything the entry had before. Counters with no breakdown
/// get one seeded, so there is always somewhere to settle into.
///
/// `None` when nothing here is priced (oauth, local models), so callers show no
/// cost instead of a made up "$0.000".
pub fn settle_session(
    total: &TokenUsage,
    by_model: &mut HashMap<String, StoredTokenUsage>,
    current: &Model,
    fast: bool,
) -> Option<f64> {
    if by_model.is_empty() && *total != TokenUsage::default() {
        by_model.insert(current.spec(), total.billed(None));
    }
    for (id, usage) in by_model.iter_mut() {
        usage.cost = model_cost(id, usage, current, fast);
    }
    by_model
        .values()
        .filter_map(|usage| usage.cost)
        .reduce(|total, cost| total + cost)
}

/// One model's slice of [`settle_session`], as `/usage` breaks it down per row.
/// Rows are keyed by the `provider/id` spec; rows written before spec keys
/// were re-keyed at session load, so pricing never sees a bare id except one
/// equal to the current model's.
pub fn model_cost(id: &str, usage: &StoredTokenUsage, current: &Model, fast: bool) -> Option<f64> {
    if let Some(cost) = usage.cost {
        return Some(cost);
    }
    // The row the session runs on now prices off the live model, so its tier
    // overrides and `fast` flag apply; `from_spec` would miss both. A row
    // under another provider resolves through the registry.
    if id == current.spec() || id == current.id {
        return current.list_cost(&(*usage).into(), fast);
    }
    Model::from_spec(id).ok()?.list_cost(&(*usage).into(), fast)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{FactSources, FastPricing, ModelFamily, ModelPricing, ModelTier};
    use crate::spec::ProviderRegistry;
    use std::sync::Arc;
    use test_case::test_case;

    const SECONDS_PER_MINUTE: i64 = 60;
    const SECONDS_PER_HOUR: i64 = 60 * SECONDS_PER_MINUTE;
    const SECONDS_PER_DAY: i64 = HOURS_PER_DAY as i64 * SECONDS_PER_HOUR;
    const PEAK: f64 = 2.0;
    const DAYS_SINCE_EPOCH: i64 = 20_000;
    const PEAK_WINDOWS: &[(u8, u8)] = &[(1, 4), (6, 10)];
    const WRAPPING_WINDOW: &[(u8, u8)] = &[(22, 2)];
    const UNTIL_MIDNIGHT_WINDOW: &[(u8, u8)] = &[(22, HOURS_PER_DAY)];
    const WHOLE_DAY_WINDOW: &[(u8, u8)] = &[(0, HOURS_PER_DAY)];
    const LAST_MINUTE: i64 = 59;
    const LAST_SECOND: i64 = 59;

    const CURRENT: &str = "current";
    const INPUT_RATE: f64 = 3.0;
    const UNPRICED: f64 = 0.0;
    const ONE_MILLION: u64 = 1_000_000;
    /// [`ONE_MILLION`] input tokens at [`INPUT_RATE`].
    const LIST_PRICE: f64 = 3.0;
    const RECORDED: f64 = 0.5;
    const UNRESOLVABLE: &str = "a-model-no-table-has-ever-heard-of";
    const ALSO_UNRESOLVABLE: &str = "another-model-no-table-has-ever-heard-of";
    const FAST_INPUT_RATE: f64 = 12.0;
    /// [`ONE_MILLION`] input tokens at [`FAST_INPUT_RATE`].
    const FAST_LIST_PRICE: f64 = 12.0;
    /// A real spec, so the bare-id fallback runs against the real tables.
    const CURATED_SPEC: &str = "anthropic/claude-sonnet-4-5";

    fn schedule(windows: &[(u8, u8)], weekdays_only: bool) -> Result<PricingSchedule, String> {
        DeclaredSchedule {
            windows: windows.to_vec(),
            multiplier: PEAK,
            weekdays_only,
        }
        .try_into()
    }

    fn utc(day: i64, hour: i64, minute: i64, second: i64) -> Timestamp {
        Timestamp::from_second(
            day * SECONDS_PER_DAY + hour * SECONDS_PER_HOUR + minute * SECONDS_PER_MINUTE + second,
        )
        .expect("timestamp in range")
    }

    fn model(id: &str, input_rate: f64) -> Model {
        Model {
            id: id.into(),
            provider: Arc::from("anthropic"),
            tier: ModelTier::Medium,
            family: ModelFamily::Claude,
            supports_tool_examples_override: None,
            thinking_override: None,
            supports_vision_override: None,
            supports_fast_override: None,
            pricing: ModelPricing {
                input: input_rate,
                ..ModelPricing::ZERO
            },
            subsidised_by: None,
            discovered_free: false,
            max_output_tokens: None,
            omit_output_cap: false,
            turn_output_tokens: None,
            sources: FactSources::default(),
            context_window: 0,
            thinking_fields: None,
        }
    }

    fn stored(cost: Option<f64>) -> StoredTokenUsage {
        StoredTokenUsage {
            input: ONE_MILLION,
            cost,
            ..Default::default()
        }
    }

    fn breakdown(entries: &[(&str, Option<f64>)]) -> HashMap<String, StoredTokenUsage> {
        entries
            .iter()
            .map(|(id, cost)| ((*id).to_owned(), stored(*cost)))
            .collect()
    }

    /// Windows are half-open down to the second, since an off-by-one bills a
    /// whole hour at the wrong rate. Every case also runs on a day before the
    /// epoch, where the timestamp is negative and must not wrap into another
    /// window.
    #[test_case(PEAK_WINDOWS, 0, LAST_MINUTE, LAST_SECOND, FLAT_RATE ; "last_second_before_the_start")]
    #[test_case(PEAK_WINDOWS, 1, 0, 0, PEAK                          ; "first_second_of_a_window")]
    #[test_case(PEAK_WINDOWS, 3, LAST_MINUTE, LAST_SECOND, PEAK      ; "last_second_inside")]
    #[test_case(PEAK_WINDOWS, 4, 0, 0, FLAT_RATE                     ; "first_second_after_the_end")]
    #[test_case(PEAK_WINDOWS, 7, 15, 0, PEAK                         ; "second_window")]
    #[test_case(PEAK_WINDOWS, 23, 0, 0, FLAT_RATE                    ; "after_the_last_window")]
    #[test_case(WRAPPING_WINDOW, 23, 0, 0, PEAK                      ; "wrapping_before_midnight")]
    #[test_case(WRAPPING_WINDOW, 0, 0, 0, PEAK                       ; "wrapping_across_midnight")]
    #[test_case(WRAPPING_WINDOW, 21, LAST_MINUTE, LAST_SECOND, FLAT_RATE ; "wrapping_start_is_half_open")]
    #[test_case(WRAPPING_WINDOW, 2, 0, 0, FLAT_RATE                  ; "wrapping_end_is_half_open")]
    #[test_case(UNTIL_MIDNIGHT_WINDOW, 23, LAST_MINUTE, LAST_SECOND, PEAK ; "ends_at_midnight")]
    #[test_case(UNTIL_MIDNIGHT_WINDOW, 0, 0, 0, FLAT_RATE            ; "ending_at_midnight_does_not_wrap")]
    #[test_case(WHOLE_DAY_WINDOW, 0, 0, 0, PEAK                      ; "whole_day_starts_at_midnight")]
    #[test_case(WHOLE_DAY_WINDOW, 23, LAST_MINUTE, LAST_SECOND, PEAK ; "whole_day_never_leaves_peak")]
    fn windows_price_by_the_utc_clock(
        windows: &[(u8, u8)],
        hour: i64,
        minute: i64,
        second: i64,
        expected: f64,
    ) {
        let schedule = schedule(windows, false).unwrap();
        for day in [DAYS_SINCE_EPOCH, -DAYS_SINCE_EPOCH] {
            assert_eq!(
                schedule.multiplier_at(utc(day, hour, minute, second)),
                expected,
                "day {day}"
            );
        }
    }

    /// The weekend bills the very same hour a second way, so the day has to be
    /// read before the clock. `07:00` sits inside [`PEAK_WINDOWS`], `12:00`
    /// outside every one of them.
    #[test_case("2024-01-01T07:00:00Z", PEAK      ; "monday_inside_a_window")]
    #[test_case("2024-01-06T07:00:00Z", FLAT_RATE ; "saturday_inside_the_same_window")]
    #[test_case("2024-01-07T07:00:00Z", FLAT_RATE ; "sunday_inside_the_same_window")]
    #[test_case("2024-01-01T12:00:00Z", FLAT_RATE ; "monday_outside_every_window")]
    fn a_weekdays_only_schedule_leaves_the_weekend_alone(at: &str, expected: f64) {
        let schedule = schedule(PEAK_WINDOWS, true).unwrap();
        let at = at.parse().expect("a valid timestamp");
        assert_eq!(schedule.multiplier_at(at), expected);
    }

    #[test]
    fn schedules_render_the_hours_and_days_they_bill() {
        assert_eq!(
            schedule(PEAK_WINDOWS, false).unwrap().to_string(),
            "2x during 01:00-04:00, 06:00-10:00 UTC"
        );
        assert_eq!(
            schedule(PEAK_WINDOWS, true).unwrap().to_string(),
            "2x during 01:00-04:00, 06:00-10:00 UTC, Mon-Fri"
        );
        assert_eq!(
            schedule(WRAPPING_WINDOW, false).unwrap().to_string(),
            "2x during 22:00-02:00 UTC"
        );
    }

    /// Schedules arrive from plugins at runtime, so a typo has to fail the
    /// registration loudly. Otherwise it would quietly misprice turns.
    #[test_case(&[], false            ; "no_windows")]
    #[test_case(&[(24, 2)], false     ; "starts_after_the_day")]
    #[test_case(&[(1, 25)], false     ; "ends_after_the_day")]
    #[test_case(&[(3, 3)], false      ; "empty_window")]
    #[test_case(WRAPPING_WINDOW, true ; "wrapping_window_on_weekdays")]
    fn an_impossible_schedule_is_refused(windows: &[(u8, u8)], weekdays_only: bool) {
        assert!(schedule(windows, weekdays_only).is_err());
    }

    /// Each entry bills [`ONE_MILLION`] input tokens, so a row worth
    /// [`LIST_PRICE`] came from the price table and [`RECORDED`] came from the
    /// turn itself. A breakdown nothing can price is not a free session:
    /// `Some(0.0)` would put a confident "$0.000" on screen.
    #[test_case(&[(UNRESOLVABLE, Some(RECORDED)), (ALSO_UNRESOLVABLE, Some(RECORDED))], INPUT_RATE, Some(2.0 * RECORDED) ; "recorded_costs_win_over_the_price_table")]
    #[test_case(&[(CURRENT, None), (UNRESOLVABLE, None)], INPUT_RATE, Some(LIST_PRICE)                                   ; "legacy_counters_use_each_models_own_rates")]
    #[test_case(&[(UNRESOLVABLE, Some(RECORDED)), (CURRENT, None), (ALSO_UNRESOLVABLE, None)], INPUT_RATE, Some(RECORDED + LIST_PRICE) ; "mixed_eras_sum_recorded_and_listed")]
    #[test_case(&[(UNRESOLVABLE, None)], INPUT_RATE, None                                                               ; "a_breakdown_that_prices_to_nothing")]
    #[test_case(&[(CURRENT, None)], UNPRICED, None                                                                      ; "unpriced_model_with_a_breakdown")]
    #[test_case(&[], INPUT_RATE, Some(LIST_PRICE)                                                                       ; "no_breakdown_prices_the_total")]
    #[test_case(&[], UNPRICED, None                                                                                     ; "no_breakdown_on_an_unpriced_model")]
    fn session_cost_bills_every_breakdown(
        entries: &[(&str, Option<f64>)],
        input_rate: f64,
        expected: Option<f64>,
    ) {
        let current = model(CURRENT, input_rate);
        let mut by_model = breakdown(entries);
        let counted = entries.len().max(1) as u64 * ONE_MILLION;

        // With a breakdown the stored running total says nothing about the
        // bill, so the two drifting apart (compaction, a resume) must not
        // change the answer.
        let totals = if entries.is_empty() {
            vec![counted]
        } else {
            vec![counted, 0, 999 * ONE_MILLION]
        };
        for input in totals {
            let total = TokenUsage {
                input,
                ..Default::default()
            };
            assert_eq!(
                settle_session(&total, &mut by_model, &current, false),
                expected,
                "total of {input} input tokens"
            );
        }
    }

    /// An entry written before turns recorded their cost used to keep only the
    /// cost of the next turn that touched it, so every later load reported the
    /// session as costing whatever it last did.
    #[test_case(&[]                ; "counters_with_no_breakdown")]
    #[test_case(&[(CURRENT, None)] ; "a_breakdown_written_before_costs")]
    fn a_settled_estimate_survives_the_next_turn(entries: &[(&str, Option<f64>)]) {
        let current = model(CURRENT, INPUT_RATE);
        let mut by_model = breakdown(entries);
        let total = TokenUsage {
            input: ONE_MILLION,
            ..Default::default()
        };

        assert_eq!(
            settle_session(&total, &mut by_model, &current, false),
            Some(LIST_PRICE)
        );

        *by_model.entry(CURRENT.to_owned()).or_default() += stored(Some(RECORDED));

        assert_eq!(
            settle_session(&total, &mut by_model, &current, false),
            Some(LIST_PRICE + RECORDED)
        );
    }

    /// The sibling is priced differently on purpose, so passing here cannot be
    /// `current`'s rates leaking through. A row under another spec resolves
    /// through the registry, not the live model.
    #[test]
    fn other_specs_resolve_through_the_registry() {
        let current = Model::from_spec(CURATED_SPEC).unwrap();
        let sibling_id = ProviderRegistry::for_slug(&current.provider)
            .expect("a builtin provider")
            .models()
            .iter()
            .find_map(|e| {
                (e.pricing.as_ref()?.input != current.pricing.input)
                    .then_some(e.prefixes[0].as_str())
            })
            .expect("a sibling model the table prices differently");
        let sibling_spec = format!("{}/{}", current.provider, sibling_id);
        let sibling = Model::from_spec(&sibling_spec).unwrap();
        let usage = stored(None);

        let cost = model_cost(&sibling_spec, &usage, &current, false);
        assert_eq!(cost, sibling.list_cost(&usage.into(), false));
        assert_ne!(cost, current.list_cost(&usage.into(), false));
    }

    /// What was paid is what was paid, even for an id the table prices
    /// differently, and even for a model that prices to nothing today.
    #[test_case(INPUT_RATE ; "priced_model")]
    #[test_case(UNPRICED   ; "unpriced_model")]
    fn a_recorded_cost_short_circuits_the_price_table(input_rate: f64) {
        let current = model(CURRENT, input_rate);
        assert_eq!(
            model_cost(CURRENT, &stored(Some(RECORDED)), &current, false),
            Some(RECORDED)
        );
    }

    #[test_case(true, &[]                => Some(FAST_LIST_PRICE) ; "fast_seeded_from_the_counters")]
    #[test_case(true, &[(CURRENT, None)] => Some(FAST_LIST_PRICE) ; "fast_from_a_breakdown")]
    #[test_case(false, &[(CURRENT, None)] => Some(LIST_PRICE)     ; "standard_from_a_breakdown")]
    fn fast_rates_reach_the_session_total(
        fast: bool,
        entries: &[(&str, Option<f64>)],
    ) -> Option<f64> {
        let mut current = model(CURRENT, INPUT_RATE);
        current.pricing.fast = Some(FastPricing {
            input: FAST_INPUT_RATE,
            output: 0.0,
        });
        let total = TokenUsage {
            input: ONE_MILLION,
            ..Default::default()
        };

        settle_session(&total, &mut breakdown(entries), &current, fast)
    }
}
