use std::time::Duration;

use maki_config::{
    DEFAULT_MAX_RETRIES, DEFAULT_MAX_TIMEOUT_RETRIES, DEFAULT_QUOTA_WAIT_MAX_SECS,
    DEFAULT_RETRY_BASE_MS, DEFAULT_RETRY_MAX_MS, ProviderConfig,
};
use tokio::time::Instant;
use tracing::warn;

/// Replays of the real request after a quota refusal before a wait is
/// booked. Usage can lag a window that has reopened, so the replay is
/// what proves it; the bound is what stops a still-shut window being
/// retried in a tight loop.
pub(crate) const QUOTA_PROBE_LIMIT: u32 = 3;
/// Pause between quota replays, in seconds, multiplied by the replay
/// number: the first replay is immediate, the second waits this long.
const QUOTA_PROBE_PAUSE_SECS: u64 = 2;

/// Ceiling for a server sent `Retry-After`. Generous, because the whole point
/// of obeying the header is to sit out a window only the server knows the
/// length of, but `Retry-After: 86400` is a real thing servers send and parking
/// a headless or acp turn for a day with nobody around to press esc is not an
/// option.
const RETRY_AFTER_CAP: Duration = Duration::from_secs(60 * 60);

/// What kind of failure a retry is paying for. The ways out of here are not
/// the same: some errors say "the provider is having a bad day", one says "you
/// are out of money until next month", one says "we may already have billed
/// you for this", and one says "there may be nothing at that address at all".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryKind {
    /// 5xx and network failures on a connection that was made. Nothing came
    /// back, so trying again only costs time.
    Transient,
    /// A connection that was never established: refused, a host name that
    /// does not resolve, a handshake that failed, or a proxy that refused the
    /// tunnel.
    Connect,
    /// A 429. Whether the server sent a `Retry-After` decides which budget it
    /// draws from, so [`RetryState`] splits it further.
    RateLimit,
    /// A stream that went quiet. The request was accepted and output tokens may
    /// already be on the bill, so every retry costs real money.
    Timeout,
}

/// Which counter a failure draws from, and whether that counter has a ceiling.
#[derive(Debug, Clone, Copy)]
enum Budget {
    /// Unbounded: a provider outage can outlast any attempt count, and an agent
    /// left running overnight should still be there in the morning.
    Transient,
    /// Unbounded: the server named the moment to come back, so waiting it out
    /// is what it asked for. Anthropic's Claude Code workspace limits arrive
    /// this way and clear on their own.
    HintedRateLimit,
    /// Bounded: a 429 with no `Retry-After` is how a spend cap reads, and that
    /// one does not clear until the next billing period, so retrying is
    /// documented not to help.
    RateLimit,
    /// Bounded: see [`RetryKind::Timeout`].
    Timeout,
    /// Bounded, on the same limit as [`Self::RateLimit`] but its own counter.
    ///
    /// "Could not connect" is ambiguous: a cloud provider whose edge is down
    /// reads exactly like a local server nobody started. We bound it because
    /// nothing listening is by far the more common cause, and a typo in a
    /// `base_url` has to end in an error rather than a run that never stops
    /// trying.
    Connect,
}

const BUDGETS: usize = 5;

impl Budget {
    fn of(kind: RetryKind, hint: Option<Duration>) -> Self {
        match kind {
            RetryKind::Transient => Self::Transient,
            RetryKind::Connect => Self::Connect,
            RetryKind::RateLimit if hint.is_some() => Self::HintedRateLimit,
            RetryKind::RateLimit => Self::RateLimit,
            RetryKind::Timeout => Self::Timeout,
        }
    }

    fn limit(self, policy: &RetryPolicy) -> Option<u32> {
        match self {
            Self::Transient | Self::HintedRateLimit => (!policy.patient).then_some(0),
            Self::RateLimit | Self::Connect => Some(policy.max_retries),
            Self::Timeout => Some(policy.max_timeout_retries),
        }
    }
}

/// How patient a run is with a provider that keeps failing. Read from user
/// config, because a rate limited cloud endpoint and a local llama.cpp want
/// very different numbers.
#[derive(Debug, Clone, Copy)]
pub struct RetryPolicy {
    pub base_delay: Duration,
    pub max_delay: Duration,
    /// Budget for rate limits the server gave no `Retry-After` for, and,
    /// counted separately, for connections that were never established. `0`
    /// never retries either.
    pub max_retries: u32,
    pub max_timeout_retries: u32,
    /// Waits out a 5xx, or a 429 that named its wait, for as long as it
    /// takes. Without it neither is retried at all.
    pub patient: bool,
    /// Wait out a subscription quota window instead of failing on its 429.
    /// Off by default: parking a headless turn for hours has to be asked for.
    pub wait_for_quota_reset: bool,
    /// Longest total quota wait. A reset further out than this fails the turn
    /// at once, which is what stops a monthly cap from holding a run.
    pub quota_wait_max: Duration,
}

impl RetryPolicy {
    /// Retries nothing that waits, for a request with a cheaper way out than
    /// waiting, as a compaction fork has its summary. A key rotation costs no
    /// time, so it still happens.
    pub fn without_waits(self) -> Self {
        Self {
            max_retries: 0,
            max_timeout_retries: 0,
            patient: false,
            wait_for_quota_reset: false,
            ..self
        }
    }
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            base_delay: Duration::from_millis(DEFAULT_RETRY_BASE_MS),
            max_delay: Duration::from_millis(DEFAULT_RETRY_MAX_MS),
            max_retries: DEFAULT_MAX_RETRIES,
            max_timeout_retries: DEFAULT_MAX_TIMEOUT_RETRIES,
            patient: true,
            wait_for_quota_reset: false,
            quota_wait_max: Duration::from_secs(DEFAULT_QUOTA_WAIT_MAX_SECS),
        }
    }
}

impl From<&ProviderConfig> for RetryPolicy {
    fn from(config: &ProviderConfig) -> Self {
        Self {
            base_delay: Duration::from_millis(config.retry_base_ms),
            max_delay: Duration::from_millis(config.retry_max_ms),
            max_retries: config.max_retries,
            max_timeout_retries: config.max_timeout_retries,
            patient: true,
            wait_for_quota_reset: config.wait_for_quota_reset,
            quota_wait_max: config.quota_wait_max,
        }
    }
}

#[derive(Debug)]
pub struct RetryState {
    policy: RetryPolicy,
    spent: [u32; BUDGETS],
    /// When the quota waits started, taken from the first one. The total
    /// wait is what the user opted into, so it is not reset by a fresh 429
    /// after waking on a stale reset. Read on tokio's clock, the one the
    /// waits sleep on.
    quota_wait_started: Option<Instant>,
    /// Quota refusals replayed at once since the last booked wait. Usage
    /// can lag the window that refused — Codex still reports a saturated
    /// window while the next real request is accepted — so the replay is
    /// the only proof, but the count is what stops a still-shut window
    /// from becoming a tight loop of free refusals: once it is spent, the
    /// caller asks usage for the reset and books the wait.
    quota_probes_spent: u32,
    /// Keys left to try, which is not a budget: a fresh key cures a different
    /// problem than waiting does, so a rotation costs no time and no retry.
    ///
    /// Counted per request because `KeyPool`'s index is shared. Two turns
    /// rotating at once shove that index around, and neither could tell it had
    /// been all the way around the pool. A local count bounds the walk
    /// regardless: the worst a jumping index costs is a skipped key, never a
    /// spin.
    rotations_left: u32,
}

impl RetryState {
    /// `key_count` is how many keys the provider has; one means there is
    /// nowhere to rotate to.
    pub fn new(policy: RetryPolicy, key_count: usize) -> Self {
        Self {
            policy,
            spent: [0; BUDGETS],
            quota_wait_started: None,
            quota_probes_spent: 0,
            rotations_left: u32::try_from(key_count)
                .unwrap_or(u32::MAX)
                .saturating_sub(1),
        }
    }

    /// Books a step of the key walk, or `false` once every key has been tried.
    pub fn book_rotation(&mut self) -> bool {
        if self.rotations_left == 0 {
            return false;
        }
        self.rotations_left -= 1;
        true
    }

    /// Books the next retry and says how long to wait, or `None` once this
    /// failure's budget is spent.
    ///
    /// Budgets never touch: a flaky connection that burns its whole budget must
    /// not leave a later rate limit with nothing left to spend. `hint` is a
    /// `Retry-After` the server sent, and it knows its own window better than
    /// we do, within [`RetryPolicy::base_delay`] and [`RETRY_AFTER_CAP`].
    pub fn next_delay(&mut self, kind: RetryKind, hint: Option<Duration>) -> Option<Duration> {
        let budget = Budget::of(kind, hint);
        let spent = &mut self.spent[budget as usize];
        if budget
            .limit(&self.policy)
            .is_some_and(|limit| *spent >= limit)
        {
            return None;
        }
        *spent += 1;
        let attempt = *spent;

        // The hint is obeyed for any retryable error, not only a 429, so a 503
        // carrying `Retry-After: 3600` parks an unbounded retry for up to
        // `RETRY_AFTER_CAP`. The server named the moment to come back, and Esc
        // ends the wait, so we take it at its word.
        let Some(after) = hint else {
            return Some(self.backoff(attempt));
        };
        if after > RETRY_AFTER_CAP {
            warn!(
                retry_after_ms = after.as_millis() as u64,
                cap_ms = RETRY_AFTER_CAP.as_millis() as u64,
                "Retry-After above cap, trimming"
            );
        }
        // The floor matters as much as the cap: this budget is unbounded, and a
        // server answering `Retry-After: 1` forever would otherwise become a
        // one-request-per-second hammer on the rate limiter that is already
        // saying no.
        Some(after.clamp(self.policy.base_delay.min(RETRY_AFTER_CAP), RETRY_AFTER_CAP))
    }

    /// Books the wait until `reset_in` from now, or `None` when waiting
    /// is off, the reset is already past, or it lies beyond the total wait
    /// the user allowed. The caller reaches this only after the bounded
    /// probe burst has been refused, so the reset the provider announced
    /// is booked whole, in one wait.
    pub fn quota_delay(&mut self, reset_in: Option<Duration>) -> Option<Duration> {
        if !self.policy.wait_for_quota_reset {
            return None;
        }
        let reset_in = reset_in.filter(|wait| !wait.is_zero())?;
        let started = *self.quota_wait_started.get_or_insert_with(Instant::now);
        let remaining = self.policy.quota_wait_max.checked_sub(started.elapsed())?;
        if reset_in > remaining {
            return None;
        }
        self.quota_probes_spent = QUOTA_PROBE_LIMIT;
        Some(reset_in.min(remaining))
    }

    /// Rearms the quota probes after a booked wait, so the refusal that
    /// follows it is again replayed before another wait is booked.
    pub fn arm_quota_probe(&mut self) {
        self.quota_probes_spent = 0;
    }

    /// Books one immediate replay of the real request after a quota
    /// refusal, or `None` once the probes for this cycle are spent and
    /// the caller may wait. The first replay is immediate; later ones
    /// pause briefly and grow, so a window that is merely lagging in the
    /// usage answer is retested within seconds, never in a tight loop
    /// and never after an hour. It costs no ordinary retry budget.
    pub fn quota_probe(&mut self) -> Option<Duration> {
        if !self.policy.wait_for_quota_reset || self.quota_probes_spent >= QUOTA_PROBE_LIMIT {
            return None;
        }
        self.quota_probes_spent += 1;
        Some(match self.quota_probes_spent {
            1 => Duration::ZERO,
            spent => Duration::from_secs(u64::from(spent - 1) * QUOTA_PROBE_PAUSE_SECS),
        })
    }

    /// Half the backoff, plus jitter on top, so a fleet of clients knocked back
    /// by the same 429 does not all come back at the same moment.
    fn backoff(&self, attempt: u32) -> Duration {
        let half = self
            .policy
            .base_delay
            .saturating_mul(attempt)
            .min(self.policy.max_delay)
            / 2;
        let jitter = Duration::from_millis(fastrand::u64(0..=half.as_millis() as u64));
        half + jitter
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use test_case::test_case;

    const BASE: Duration = Duration::from_millis(100);
    const MAX: Duration = Duration::from_millis(250);
    /// Enough rounds that anything unbounded is obviously unbounded, cheap
    /// because nothing here sleeps.
    const MANY: u32 = 1_000;
    /// A pool with nowhere to rotate to, which is what every budget test wants.
    const ONE_KEY: usize = 1;
    /// A pool big enough that a walk over it is obviously more than one step.
    const KEYS: usize = 3;

    fn state(max_retries: u32, max_timeout_retries: u32) -> RetryState {
        RetryState::new(
            RetryPolicy {
                base_delay: BASE,
                max_delay: MAX,
                max_retries,
                max_timeout_retries,
                ..RetryPolicy::default()
            },
            ONE_KEY,
        )
    }

    /// Retries until the budget runs out or `MANY` rounds pass, checking on the
    /// way that every delay lands in the half-to-full band the backoff promises
    /// for that attempt.
    fn spend(state: &mut RetryState, kind: RetryKind) -> u32 {
        let mut retried = 0;
        while retried < MANY
            && let Some(delay) = state.next_delay(kind, None)
        {
            let want = BASE.saturating_mul(retried + 1).min(MAX) / 2;
            assert!((want..=want * 2).contains(&delay), "{delay:?}");
            retried += 1;
        }
        retried
    }

    #[test_case(0, RetryKind::RateLimit, 0    ; "zero_budget_never_retries_an_unhinted_rate_limit")]
    #[test_case(2, RetryKind::RateLimit, 2    ; "an_unhinted_rate_limit_stops_at_its_budget")]
    #[test_case(2, RetryKind::Timeout, 3      ; "timeouts_have_their_own_budget")]
    #[test_case(0, RetryKind::Transient, MANY ; "a_5xx_outlives_every_budget")]
    #[test_case(0, RetryKind::Connect, 0      ; "zero_budget_never_retries_a_refused_connection")]
    #[test_case(2, RetryKind::Connect, 2      ; "a_refused_connection_stops_at_its_budget")]
    fn budget_is_spent_then_exhausted(max_retries: u32, kind: RetryKind, expected: u32) {
        assert_eq!(spend(&mut state(max_retries, 3), kind), expected);
    }

    #[test]
    fn budgets_cannot_eat_each_other() {
        let mut state = state(2, 3);
        assert_eq!(spend(&mut state, RetryKind::Timeout), 3);
        assert_eq!(spend(&mut state, RetryKind::Connect), 2);
        assert_eq!(spend(&mut state, RetryKind::RateLimit), 2);
    }

    /// A hinted 429 is unbounded and must not spend the budget kept for the
    /// unhinted kind, which is the one that means "out of money".
    #[test]
    fn a_hinted_rate_limit_leaves_the_unhinted_budget_alone() {
        let mut state = state(2, 3);
        let hint = Some(Duration::from_secs(5));
        for _ in 0..MANY {
            assert!(state.next_delay(RetryKind::RateLimit, hint).is_some());
        }
        assert_eq!(spend(&mut state, RetryKind::RateLimit), 2);
    }

    #[test_case(Duration::from_secs(5), Duration::from_secs(5)  ; "sane_hint_beats_the_guess")]
    #[test_case(Duration::from_secs(86_400), RETRY_AFTER_CAP    ; "absurd_hint_is_trimmed")]
    // An unbounded budget plus a zero or near-zero hint is a tight loop against
    // a rate limiter, so the floor is load bearing, not decoration.
    #[test_case(Duration::ZERO, BASE                            ; "zero_hint_is_raised_to_the_base_delay")]
    #[test_case(Duration::from_millis(1), BASE                  ; "tiny_hint_is_raised_to_the_base_delay")]
    fn server_hint_is_honored_between_the_floor_and_the_cap(hint: Duration, expected: Duration) {
        assert_eq!(
            state(1, 1).next_delay(RetryKind::RateLimit, Some(hint)),
            Some(expected)
        );
    }

    /// A base delay above the cap must clamp, not panic on an inverted range.
    #[test]
    fn a_base_delay_above_the_cap_still_clamps() {
        let mut state = RetryState::new(
            RetryPolicy {
                base_delay: RETRY_AFTER_CAP * 2,
                ..RetryPolicy::default()
            },
            ONE_KEY,
        );
        let hint = Some(Duration::from_secs(1));
        assert_eq!(
            state.next_delay(RetryKind::RateLimit, hint),
            Some(RETRY_AFTER_CAP)
        );
    }

    /// The policy a state with quota waiting on is built from, so a test
    /// never has to restate the whole struct to flip one switch.
    fn quota_state(max: Duration) -> RetryState {
        RetryState::new(
            RetryPolicy {
                wait_for_quota_reset: true,
                quota_wait_max: max,
                ..RetryPolicy::default()
            },
            ONE_KEY,
        )
    }

    // The total bounds the wait, and the wait is the reset the provider
    // announced, whole.
    #[test_case(Duration::from_secs(300), Duration::from_secs(3_600), Some(Duration::from_secs(300)) ; "a_reset_inside_the_total_is_waited_out")]
    #[test_case(Duration::from_secs(7_200), Duration::from_secs(86_400), Some(Duration::from_secs(7_200)) ; "a_long_reset_is_waited_out_whole")]
    #[test_case(Duration::from_secs(90_000), Duration::from_secs(3_600), None ; "a_reset_beyond_the_total_fails_fast")]
    #[test_case(Duration::ZERO, Duration::from_secs(3_600), None ; "a_reset_already_past_waits_nothing")]
    fn a_quota_wait_is_bounded_by_the_total_the_user_allowed(
        wait: Duration,
        total: Duration,
        expected: Option<Duration>,
    ) {
        assert_eq!(quota_state(total).quota_delay(Some(wait)), expected);
    }

    /// A second wait is the fresh reset in full too: after a wake the
    /// caller probes again first, and only a still-refused burst books
    /// the newly announced reset, whole.
    #[test]
    fn a_second_quota_wait_books_the_fresh_reset_whole() {
        let mut state = quota_state(Duration::from_secs(86_400));
        assert_eq!(
            state.quota_delay(Some(Duration::from_secs(7_200))),
            Some(Duration::from_secs(7_200))
        );
        assert_eq!(
            state.quota_delay(Some(Duration::from_secs(3_600))),
            Some(Duration::from_secs(3_600))
        );
    }

    #[test]
    fn quota_waiting_is_off_unless_asked_for() {
        let mut state = RetryState::new(RetryPolicy::default(), ONE_KEY);
        assert_eq!(state.quota_delay(Some(Duration::from_secs(300))), None);
    }

    /// A quota wait must not spend the unhinted rate-limit budget: waking on
    /// a stale reset and being refused again is the same wait, not a new one.
    #[test]
    fn a_quota_wait_leaves_the_rate_limit_budget_alone() {
        let mut state = RetryState::new(
            RetryPolicy {
                base_delay: BASE,
                max_delay: MAX,
                wait_for_quota_reset: true,
                quota_wait_max: Duration::from_secs(3_600),
                max_retries: 2,
                ..RetryPolicy::default()
            },
            ONE_KEY,
        );
        assert!(state.quota_delay(Some(Duration::from_secs(300))).is_some());
        assert_eq!(spend(&mut state, RetryKind::RateLimit), 2);
    }

    /// A bounded burst of replays: the first is immediate, later ones
    /// pause briefly and grow, and once they are spent the caller books
    /// the wait, which re-arms the burst after it.
    #[test]
    fn quota_replays_are_bounded_before_a_wait_is_booked() {
        let mut state = quota_state(Duration::from_secs(3_600));
        assert_eq!(state.quota_probe(), Some(Duration::ZERO));
        assert_eq!(
            state.quota_probe(),
            Some(Duration::from_secs(QUOTA_PROBE_PAUSE_SECS))
        );
        assert_eq!(
            state.quota_probe(),
            Some(Duration::from_secs(2 * QUOTA_PROBE_PAUSE_SECS))
        );
        assert_eq!(state.quota_probe(), None, "the burst is spent");
        assert!(state.quota_delay(Some(Duration::from_secs(300))).is_some());
        assert_eq!(state.quota_probe(), None, "a booked wait spends the burst");
        state.arm_quota_probe();
        assert_eq!(state.quota_probe(), Some(Duration::ZERO));
    }

    /// A quota probe must not spend the unhinted rate-limit budget either:
    /// the wait that follows a refused replay is armed by the same refusal.
    #[test]
    fn a_quota_probe_leaves_the_rate_limit_budget_alone() {
        let mut state = RetryState::new(
            RetryPolicy {
                base_delay: BASE,
                max_delay: MAX,
                wait_for_quota_reset: true,
                quota_wait_max: Duration::from_secs(3_600),
                max_retries: 2,
                ..RetryPolicy::default()
            },
            ONE_KEY,
        );
        state.arm_quota_probe();
        assert!(state.quota_probe().is_some());
        assert_eq!(spend(&mut state, RetryKind::RateLimit), 2);
    }

    /// Walks the pool until `book_rotation` says stop, which must be once every
    /// key has been tried: the one the request started on, plus one per step.
    fn walk(state: &mut RetryState) -> u32 {
        let mut rotations = 0;
        while rotations < MANY && state.book_rotation() {
            rotations += 1;
        }
        rotations
    }

    #[test_case(1, 0  ; "a_single_key_has_nowhere_to_rotate_to")]
    #[test_case(2, 1  ; "a_pair_of_keys_rotates_once")]
    #[test_case(10, 9 ; "ten_keys_rotate_nine_times")]
    fn the_key_walk_visits_every_key_once(key_count: usize, expected: u32) {
        assert_eq!(
            walk(&mut RetryState::new(RetryPolicy::default(), key_count)),
            expected
        );
    }

    #[test_case(RetryKind::Transient, None                         ; "a_5xx")]
    #[test_case(RetryKind::RateLimit, Some(Duration::from_secs(5)) ; "a_hinted_rate_limit")]
    #[test_case(RetryKind::RateLimit, None                         ; "an_unhinted_rate_limit")]
    #[test_case(RetryKind::Timeout, None                           ; "a_timeout")]
    #[test_case(RetryKind::Connect, None                           ; "a_refused_connection")]
    fn a_policy_without_waits_retries_nothing(kind: RetryKind, hint: Option<Duration>) {
        let mut state = RetryState::new(RetryPolicy::default().without_waits(), KEYS);
        assert_eq!(state.next_delay(kind, hint), None);
        assert!(state.book_rotation(), "a rotation costs no wait");
    }

    /// Rotating is a different remedy than waiting, so a walked out pool has to
    /// leave the error every budget it started with.
    #[test]
    fn a_walked_pool_costs_no_budget() {
        const RETRIES: u32 = 2;
        let mut state = RetryState::new(
            RetryPolicy {
                base_delay: BASE,
                max_delay: MAX,
                max_retries: RETRIES,
                max_timeout_retries: RETRIES,
                ..RetryPolicy::default()
            },
            KEYS,
        );
        assert_eq!(walk(&mut state), KEYS as u32 - 1);
        assert_eq!(spend(&mut state, RetryKind::RateLimit), RETRIES);
        assert_eq!(spend(&mut state, RetryKind::Timeout), RETRIES);
    }
}
