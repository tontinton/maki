//! What a session paid, by run and by subagent.

use std::ops::AddAssign;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use maki_providers::{TokenUsage, add_cost};
use maki_storage::eprintln;
use maki_storage::usage::UsageLog;
use serde::Serialize;
use tracing::warn;

const UNPRICED_UNDER_CAP: &str =
    "maki has no price for this model, so --max-budget-usd does not count its turns";

/// What one run spent, itself and everything it spawned.
#[derive(Debug, Clone, Copy, Default, Serialize)]
pub struct RunTotals {
    pub usage: TokenUsage,
    pub cost: Option<f64>,
    /// Un-subsidised list price, banked for metered and subsidised models
    /// alike so the total is never a partial sum of whichever turns happened
    /// to be subsidised.
    pub list_cost: Option<f64>,
}

impl RunTotals {
    /// What `self` holds beyond `earlier`, a smaller total of the same spend.
    /// Every paid round carries tokens, so when none moved nothing was spent,
    /// whatever residue two float sums of the same rounds leave in the costs.
    pub fn since(&self, earlier: &Self) -> Self {
        let usage = TokenUsage {
            input: self.usage.input.saturating_sub(earlier.usage.input),
            output: self.usage.output.saturating_sub(earlier.usage.output),
            cache_creation: self
                .usage
                .cache_creation
                .saturating_sub(earlier.usage.cache_creation),
            cache_read: self
                .usage
                .cache_read
                .saturating_sub(earlier.usage.cache_read),
            cost: None,
        };
        if usage == TokenUsage::default() {
            return Self::default();
        }
        Self {
            usage,
            cost: cost_since(self.cost, earlier.cost),
            list_cost: cost_since(self.list_cost, earlier.list_cost),
        }
    }
}

impl AddAssign for RunTotals {
    fn add_assign(&mut self, rhs: Self) {
        self.usage += rhs.usage;
        add_cost(&mut self.cost, rhs.cost);
        add_cost(&mut self.list_cost, rhs.list_cost);
    }
}

fn cost_since(now: Option<f64>, earlier: Option<f64>) -> Option<f64> {
    now.map(|now| now - earlier.unwrap_or_default())
        .filter(|spent| *spent > 0.0)
}

/// Spend accumulator for one run, chained to the run that spawned it.
///
/// A round is added where it was paid for and walks up the chain, so every
/// ledger holds its own subtree: a subagent reports its own spend, and the
/// turn that spawned it still gets billed for the whole fan-out. Several
/// subagents run at once, hence the lock.
#[derive(Debug, Default)]
pub struct RunLedger {
    totals: Mutex<RunTotals>,
    parent: Option<Arc<RunLedger>>,
    /// The session's dollar cap. Only a root ledger has one: children pass
    /// their spend up, so the root sees every run, subagent and compaction.
    cap: Option<f64>,
    warned_unpriced: AtomicBool,
    /// The session's usage ledger, where every round is written as it is
    /// billed. `None` where a run records nothing, which is what [`Default`]
    /// gives.
    usage: Option<Arc<UsageLog>>,
}

impl RunLedger {
    /// A root ledger that stops the session once `limit_usd` is spent.
    pub fn capped(limit_usd: f64) -> Self {
        Self {
            cap: Some(limit_usd),
            ..Self::default()
        }
    }

    /// Attach the session's usage ledger, or `None` to record nothing.
    pub fn with_usage(self, log: Option<Arc<UsageLog>>) -> Self {
        Self { usage: log, ..self }
    }

    /// Whether this ledger or one above it has spent its cap. Spend is booked
    /// after the fact, so the check sits before each request.
    pub fn exhausted(&self) -> bool {
        self.cap
            .is_some_and(|cap| self.totals().cost.is_some_and(|spent| spent >= cap))
            || self
                .parent
                .as_ref()
                .is_some_and(|parent| parent.exhausted())
    }

    pub fn child(parent: &Arc<Self>) -> Arc<Self> {
        Self::carrying(parent, RunTotals::default())
    }

    /// A child that opens with `carried` on it: spend `parent` already holds,
    /// which this one reports again but never passes up.
    pub fn carrying(parent: &Arc<Self>, carried: RunTotals) -> Arc<Self> {
        Arc::new(Self {
            totals: Mutex::new(carried),
            parent: Some(Arc::clone(parent)),
            // A subagent bills the session it works for, so its rounds go to
            // the same ledger the run that spawned it writes to.
            usage: parent.usage.clone(),
            ..Self::default()
        })
    }

    /// Write one billed round to the session's usage ledger, for reports that
    /// price a round by the model it ran on. Separate from [`add`](Self::add),
    /// which carries no model.
    pub fn record(
        &self,
        model: &str,
        usage: TokenUsage,
        cost: Option<f64>,
        subsidised_list_cost: Option<f64>,
    ) {
        if let Some(log) = &self.usage {
            log.record(
                model,
                usage.billed_with_subsidised_list_cost(cost, subsidised_list_cost),
            );
        }
    }

    pub fn add(&self, usage: TokenUsage, cost: Option<f64>, list_cost: Option<f64>) {
        *self.locked() += RunTotals {
            usage,
            cost,
            list_cost,
        };
        if self.first_unpriced_turn_under_cap(cost) {
            warn!(
                cap_usd = self.cap,
                "unpriced turn, budget cap cannot count it"
            );
            eprintln!("warning: {UNPRICED_UNDER_CAP}");
        }
        if let Some(parent) = &self.parent {
            parent.add(usage, cost, list_cost);
        }
    }

    pub fn totals(&self) -> RunTotals {
        *self.locked()
    }

    fn first_unpriced_turn_under_cap(&self, cost: Option<f64>) -> bool {
        self.cap.is_some() && cost.is_none() && !self.warned_unpriced.swap(true, Ordering::Relaxed)
    }

    /// A poisoned lock only means another run panicked mid-update. The totals
    /// are still sound, and dropping a session's accounting over it is worse.
    fn locked(&self) -> MutexGuard<'_, RunTotals> {
        self.totals.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// What a session spends in this process: its runs, and apart from them the
/// sessions plugins open by its id. No run's bill holds what those spend and
/// no budget cap stops them, but the session's totals and its file count it.
#[derive(Debug, Clone, Default)]
pub struct SessionSpend {
    pub runs: Arc<RunLedger>,
    pub apart: Arc<RunLedger>,
}

impl SessionSpend {
    /// `cap` is the runs' own, while the rounds of both go to `usage`.
    pub fn recorded(cap: Option<f64>, usage: Option<Arc<UsageLog>>) -> Self {
        let runs = cap.map_or_else(RunLedger::default, RunLedger::capped);
        Self {
            runs: Arc::new(runs.with_usage(usage.clone())),
            apart: Arc::new(RunLedger::default().with_usage(usage)),
        }
    }

    pub fn totals(&self) -> RunTotals {
        let mut totals = self.runs.totals();
        totals += self.apart.totals();
        totals
    }
}

#[cfg(test)]
mod tests {
    use arc_swap::ArcSwap;
    use maki_storage::id::MakiId;
    use maki_storage::usage::{flush, usage_scan};
    use tempfile::TempDir;
    use test_case::test_case;

    use super::*;

    const FIRST_COST: f64 = 0.5;

    const SECOND_COST: f64 = 0.25;

    const FIRST_INPUT: u64 = 10;

    const SECOND_INPUT: u64 = 5;

    const OWN_SUBTREE_MSG: &str = "a child ledger reports only what it spent itself";

    const ROLLUP_MSG: &str = "a child's spend has to land in the parent's totals";

    const CARRIED_ONCE_MSG: &str =
        "a carried balance shows on the child and stays counted once on the parent";

    const FLOAT_RESIDUE: f64 = 1e-12;

    const LEDGER_MODEL: &str = "anthropic/claude-sonnet-4";

    const LEDGER_PROJECT: &str = "/home/dev/maki";

    const SUBSIDISED_COST: f64 = 1.5;

    const ROUNDS_PER_SESSION: usize = 2;

    const LEDGER_ROWS_MSG: &str = "every recorded round lands in the session ledger";

    const ROW_MODEL_MSG: &str = "every recorded round names the model it ran on";

    const ROW_TOKENS_MSG: &str = "recorded rounds carry the tokens the run billed";

    const ROW_SUBSIDISED_MSG: &str = "a recorded round keeps the subsidised list price";

    fn usage(input: u64) -> TokenUsage {
        TokenUsage {
            input,
            ..Default::default()
        }
    }

    #[test_case(Some(FIRST_COST), Some(SECOND_COST), Some(FIRST_COST + SECOND_COST) ; "priced_rounds_add_up")]
    #[test_case(None, None, None ; "unpriced_rounds_stay_unpriced")]
    fn ledger_folds_usage_and_cost_across_adds(
        first: Option<f64>,
        second: Option<f64>,
        expected: Option<f64>,
    ) {
        let ledger = RunLedger::default();
        ledger.add(usage(FIRST_INPUT), first, first);
        ledger.add(usage(SECOND_INPUT), second, second);

        let totals = ledger.totals();
        assert_eq!(totals.usage.input, FIRST_INPUT + SECOND_INPUT);
        assert_eq!(totals.cost, expected);
        assert_eq!(totals.list_cost, expected);
    }

    #[test]
    fn ledger_child_spend_rolls_up_into_parent() {
        let parent = Arc::new(RunLedger::default());
        parent.add(usage(FIRST_INPUT), Some(FIRST_COST), Some(FIRST_COST));
        let child = RunLedger::child(&parent);
        child.add(usage(SECOND_INPUT), Some(SECOND_COST), Some(SECOND_COST));

        let own = child.totals();
        assert_eq!(own.usage.input, SECOND_INPUT, "{OWN_SUBTREE_MSG}");
        assert_eq!(own.cost, Some(SECOND_COST), "{OWN_SUBTREE_MSG}");

        let rolled_up = parent.totals();
        assert_eq!(
            rolled_up.usage.input,
            FIRST_INPUT + SECOND_INPUT,
            "{ROLLUP_MSG}"
        );
        assert_eq!(
            rolled_up.cost,
            Some(FIRST_COST + SECOND_COST),
            "{ROLLUP_MSG}"
        );
    }

    #[test_case(false, Some(ROUNDS_PER_SESSION) ; "attached")]
    #[test_case(true, None ; "unattached")]
    #[tokio::test]
    async fn recorded_rounds_reach_the_session_ledger(unattached: bool, expected: Option<usize>) {
        let tmp = TempDir::new().unwrap();
        let id = MakiId::generate();
        let ledger = if unattached {
            RunLedger::default()
        } else {
            RunLedger::default().with_usage(Some(Arc::new(UsageLog::new(
                tmp.path().to_path_buf(),
                id,
                Arc::new(ArcSwap::from_pointee(LEDGER_PROJECT.to_owned())),
            ))))
        };
        ledger.record(
            LEDGER_MODEL,
            usage(FIRST_INPUT),
            Some(FIRST_COST),
            Some(SUBSIDISED_COST),
        );
        // A subagent bills the session it works for, so its rounds land in the
        // same ledger as the run that spawned it.
        RunLedger::child(&Arc::new(ledger)).record(LEDGER_MODEL, usage(SECOND_INPUT), None, None);
        flush().await;

        let rows = usage_scan(tmp.path()).unwrap();
        let recorded = rows.get(&id);
        assert_eq!(recorded.map(Vec::len), expected, "{LEDGER_ROWS_MSG}");
        let Some(recorded) = recorded else {
            return;
        };
        assert!(
            recorded.iter().all(|row| row.model == LEDGER_MODEL),
            "{ROW_MODEL_MSG}"
        );
        assert_eq!(
            recorded.iter().map(|row| row.usage.input).sum::<u64>(),
            FIRST_INPUT + SECOND_INPUT,
            "{ROW_TOKENS_MSG}"
        );
        assert!(
            recorded
                .iter()
                .any(|row| row.usage.subsidised_list_cost == Some(SUBSIDISED_COST)),
            "{ROW_SUBSIDISED_MSG}"
        );
    }

    #[test]
    fn carried_spend_is_reported_by_the_child_but_not_passed_up() {
        let parent = Arc::new(RunLedger::default());
        parent.add(usage(FIRST_INPUT), Some(FIRST_COST), None);
        let child = RunLedger::carrying(&parent, parent.totals());
        child.add(usage(SECOND_INPUT), Some(SECOND_COST), None);

        for totals in [child.totals(), parent.totals()] {
            assert_eq!(
                totals.usage.input,
                FIRST_INPUT + SECOND_INPUT,
                "{CARRIED_ONCE_MSG}"
            );
            assert_eq!(
                totals.cost,
                Some(FIRST_COST + SECOND_COST),
                "{CARRIED_ONCE_MSG}"
            );
        }
    }

    #[test_case(SECOND_INPUT, Some(SECOND_COST) ; "spent_rounds_are_the_difference")]
    #[test_case(0, None ; "no_tokens_means_no_spend_despite_cost_residue")]
    fn totals_since_an_earlier_reading(input: u64, expected_cost: Option<f64>) {
        let earlier = RunTotals {
            usage: usage(FIRST_INPUT),
            cost: Some(FIRST_COST),
            list_cost: None,
        };
        let now = RunTotals {
            usage: usage(FIRST_INPUT + input),
            cost: Some(FIRST_COST + expected_cost.unwrap_or(FLOAT_RESIDUE)),
            list_cost: None,
        };

        let spent = now.since(&earlier);
        assert_eq!(spent.usage.input, input);
        assert_eq!(spent.cost, expected_cost);
    }

    #[test]
    fn capped_ledger_sees_spend_from_every_child() {
        let root = Arc::new(RunLedger::capped(0.01));
        let run = RunLedger::child(&root);
        let subagent = RunLedger::child(&run);

        subagent.add(TokenUsage::default(), Some(0.004), None);
        assert!(!run.exhausted());
        subagent.add(TokenUsage::default(), Some(0.007), None);
        assert!(run.exhausted() && subagent.exhausted() && root.exhausted());
        assert!(!RunLedger::child(&Arc::default()).exhausted());
    }

    #[test]
    fn unpriced_turns_never_exhaust_the_cap_and_warn_once() {
        let root = Arc::new(RunLedger::capped(0.01));
        let subagent = RunLedger::child(&root);
        subagent.add(usage(FIRST_INPUT), None, None);

        assert!(!root.exhausted());
        assert!(root.warned_unpriced.load(Ordering::Relaxed));
        assert!(!root.first_unpriced_turn_under_cap(None));
    }

    #[test_case(None, None ; "uncapped")]
    #[test_case(Some(0.01), Some(FIRST_COST) ; "priced")]
    fn only_an_unpriced_turn_under_a_cap_warns(cap: Option<f64>, cost: Option<f64>) {
        let ledger = cap.map_or_else(RunLedger::default, RunLedger::capped);
        assert!(!ledger.first_unpriced_turn_under_cap(cost));
    }
}
