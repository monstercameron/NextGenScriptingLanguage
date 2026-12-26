use anyhow::{anyhow, bail, Context, Result};
use chrono::{DateTime, Datelike, Local, LocalResult, TimeZone, Timelike, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// A parsed five-field Unix cron schedule using numeric fields only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CronSchedule {
    minute: CronField,
    hour: CronField,
    day_of_month: CronField,
    month: CronField,
    day_of_week: CronField,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CronField {
    // Cron's largest field is minute (0..=59), so a u64 represents every
    // value without allocating a tree or doing a logarithmic lookup.
    values: u64,
    /// True when the source field begins with `*`, including stepped wildcards.
    wildcard: bool,
}

impl CronSchedule {
    /// Parse a strict, numeric five-field Unix cron expression.
    ///
    /// Supported field expressions are `*`, comma-separated values, ranges,
    /// and `/step` suffixes on any of those bases (for example `*/5`, `1-10/2`,
    /// or `5/10`). Weekday 0 and 7 both represent Sunday.
    pub fn parse(expression: &str) -> Result<Self> {
        let mut fields = expression.split_ascii_whitespace();
        let (Some(minute), Some(hour), Some(day_of_month), Some(month), Some(day_of_week)) = (
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
        ) else {
            bail!("cron expression must contain exactly five fields");
        };
        if fields.next().is_some() {
            bail!("cron expression must contain exactly five fields");
        }
        Ok(Self {
            minute: CronField::parse(minute, 0, 59, false, "minute")?,
            hour: CronField::parse(hour, 0, 23, false, "hour")?,
            day_of_month: CronField::parse(day_of_month, 1, 31, false, "day of month")?,
            month: CronField::parse(month, 1, 12, false, "month")?,
            day_of_week: CronField::parse(day_of_week, 0, 7, true, "day of week")?,
        })
    }

    /// Return whether a local datetime matches this schedule.
    ///
    /// Spring-forward wall-clock minutes that do not exist in the local time zone
    /// have no matching Unix epoch minute and are skipped naturally.
    pub fn matches(&self, datetime: &DateTime<Local>) -> bool {
        self.matches_parts(
            datetime.minute(),
            datetime.hour(),
            datetime.day(),
            datetime.month(),
            datetime.weekday().num_days_from_sunday(),
        )
    }

    /// Return whether a UTC datetime matches this schedule.
    pub fn matches_utc(&self, datetime: &DateTime<Utc>) -> bool {
        self.matches_parts(
            datetime.minute(),
            datetime.hour(),
            datetime.day(),
            datetime.month(),
            datetime.weekday().num_days_from_sunday(),
        )
    }

    /// Return whether broken-down calendar fields match this schedule.
    /// `sunday_weekday` uses `0 = Sunday ..= 6 = Saturday`.
    pub fn matches_parts(
        &self,
        minute: u32,
        hour: u32,
        day: u32,
        month: u32,
        sunday_weekday: u32,
    ) -> bool {
        if !self.minute.contains(minute) || !self.hour.contains(hour) || !self.month.contains(month)
        {
            return false;
        }
        let dom_matches = self.day_of_month.contains(day);
        let dow_matches = self.day_of_week.contains(sunday_weekday);

        // Cron ORs day-of-month and weekday only when both fields are restricted.
        // Otherwise both field predicates apply; this preserves stepped wildcards.
        if self.day_of_month.wildcard || self.day_of_week.wildcard {
            dom_matches && dow_matches
        } else {
            dom_matches || dow_matches
        }
    }
}

impl CronField {
    fn parse(raw: &str, min: u32, max: u32, sunday_alias: bool, label: &str) -> Result<Self> {
        if raw.is_empty() {
            bail!("cron {label} field is empty");
        }
        let wildcard = raw.starts_with('*');
        let mut values = 0u64;
        for item in raw.split(',') {
            if item.is_empty() {
                bail!("cron {label} field contains an empty list item");
            }
            let mut step_parts = item.split('/');
            let base = step_parts.next().unwrap();
            let step = match step_parts.next() {
                Some(step) => {
                    if step_parts.next().is_some() || step.is_empty() {
                        bail!("invalid step in cron {label} field item {item:?}");
                    }
                    let step = parse_number(step, label)?;
                    if step == 0 {
                        bail!("cron {label} step must be greater than zero");
                    }
                    step
                }
                None => 1,
            };

            let (start, end) = if base == "*" {
                (min, max)
            } else if let Some((from, to)) = base.split_once('-') {
                if to.contains('-') || from.is_empty() || to.is_empty() {
                    bail!("invalid range {base:?} in cron {label} field");
                }
                let from = parse_number(from, label)?;
                let to = parse_number(to, label)?;
                validate_bound(from, min, max, label)?;
                validate_bound(to, min, max, label)?;
                if from > to {
                    bail!("reversed range {base:?} in cron {label} field");
                }
                (from, to)
            } else {
                let value = parse_number(base, label)?;
                validate_bound(value, min, max, label)?;
                // A stepped single value expands from that value through the field maximum.
                (value, if item.contains('/') { max } else { value })
            };

            let mut value = start;
            while value <= end {
                let selected = if sunday_alias && value == 7 { 0 } else { value };
                values |= 1u64 << selected;
                match value.checked_add(step) {
                    Some(next) => value = next,
                    None => break,
                }
            }
        }
        if values == 0 {
            bail!("cron {label} field selects no values");
        }
        Ok(Self { values, wildcard })
    }

    fn contains(&self, value: u32) -> bool {
        value < u64::BITS && self.values & (1u64 << value) != 0
    }
}

fn parse_number(value: &str, label: &str) -> Result<u32> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        bail!("invalid number {value:?} in cron {label} field");
    }
    value
        .parse()
        .map_err(|_| anyhow!("number {value:?} is too large in cron {label} field"))
}

fn validate_bound(value: u32, min: u32, max: u32, label: &str) -> Result<()> {
    if !(min..=max).contains(&value) {
        bail!("cron {label} value {value} is outside {min}..={max}");
    }
    Ok(())
}

/// Advances a cron minute high-water mark for the wall clock reading `now_unix`
/// (seconds since the epoch). Returns the new mark and whether the observed minute
/// is newly reached, that is strictly later than `mark`. A clock observed earlier
/// than `mark` (an NTP step back) lowers the mark to the observed minute, so the
/// schedule resumes at the next minute instead of waiting for the old mark.
pub(crate) fn advance_cron_minute(mark: i64, now_unix: i64) -> (i64, bool) {
    let observed = now_unix.div_euclid(60);
    (observed, observed > mark)
}

/// Format version for checksummed durable [`ScheduleState`] files.
/// Distinct from legacy v1 cron progress files written by `write_cron_progress`.
pub const SCHEDULE_STATE_VERSION: u32 = 2;

/// Upper bound on catch-up runs emitted in one evaluation to prevent runaway work
/// after long downtime.
pub const MAX_SCHEDULE_CATCH_UP_RUNS: usize = 64;

const CRON_PROGRESS_VERSION: u64 = 1;
const MAX_SCHEDULE_STATE_BYTES: usize = 1024 * 1024;
const MAX_CRON_LOOKBACK_MINUTES: i64 = 7 * 24 * 60;
const MAX_CRON_FORWARD_SEARCH_MINUTES: i64 = 4 * 366 * 24 * 60;

/// Policy controlling how overdue scheduled ticks missed during downtime are handled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MissedRunPolicy {
    /// Drop all missed due runs and advance directly to the next future tick.
    Skip,
    /// Coalesce any missed due runs into a single immediate run (default).
    RunOnce,
    /// Fire up to `max_runs` missed due runs in chronological order, then advance.
    CatchUp { max_runs: usize },
}

impl Default for MissedRunPolicy {
    fn default() -> Self {
        Self::RunOnce
    }
}

/// A parsed durable schedule specification supporting five-field Unix cron
/// expressions and fixed whole-second intervals (`every:<N>[s|m|h|d]`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScheduleSpec {
    Cron(CronSchedule),
    IntervalSecs(u64),
}

impl ScheduleSpec {
    /// Parse a cron expression (optionally prefixed with `cron:`) or a fixed
    /// interval specification (`every:<duration>` or `interval:<duration>`).
    ///
    /// Intervals must resolve to at least 1 whole second and fit within `i64`.
    pub fn parse(spec: &str) -> Result<Self> {
        let trimmed = spec.trim();
        if trimmed.is_empty() {
            bail!("schedule specification must not be empty");
        }
        if let Some(expr) = trimmed.strip_prefix("cron:") {
            return Ok(Self::Cron(CronSchedule::parse(expr.trim())?));
        }
        if let Some(raw) = trimmed
            .strip_prefix("every:")
            .or_else(|| trimmed.strip_prefix("interval:"))
        {
            return Ok(Self::IntervalSecs(parse_interval_secs(raw.trim())?));
        }
        Ok(Self::Cron(CronSchedule::parse(trimmed)?))
    }
}

fn parse_interval_secs(raw: &str) -> Result<u64> {
    if raw.is_empty() {
        bail!("interval duration must not be empty");
    }
    let digit_end = raw
        .bytes()
        .position(|byte| !byte.is_ascii_digit())
        .unwrap_or(raw.len());
    if digit_end == 0 {
        bail!("invalid interval duration {raw:?}");
    }
    let amount: u64 = raw[..digit_end]
        .parse()
        .map_err(|_| anyhow!("interval duration {raw:?} is out of range"))?;
    if amount == 0 {
        bail!("interval duration must be greater than zero");
    }
    let unit = raw[digit_end..].trim();
    let secs = match unit {
        "" | "s" | "sec" | "secs" | "second" | "seconds" => amount,
        "m" | "min" | "mins" | "minute" | "minutes" => amount
            .checked_mul(60)
            .ok_or_else(|| anyhow!("interval duration {raw:?} overflows"))?,
        "h" | "hr" | "hrs" | "hour" | "hours" => amount
            .checked_mul(3600)
            .ok_or_else(|| anyhow!("interval duration {raw:?} overflows"))?,
        "d" | "day" | "days" => amount
            .checked_mul(86_400)
            .ok_or_else(|| anyhow!("interval duration {raw:?} overflows"))?,
        "ms" | "millis" | "millisecond" | "milliseconds" => {
            if amount % 1000 != 0 {
                bail!("durable interval duration {raw:?} must be a whole number of seconds");
            }
            amount / 1000
        }
        _ => bail!("unsupported interval unit {unit:?} in {raw:?}"),
    };
    if secs == 0 || i64::try_from(secs).is_err() {
        bail!("interval duration {raw:?} is out of range");
    }
    Ok(secs)
}

/// Durable persisted state for a cron or interval schedule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScheduleState {
    pub version: u32,
    pub schedule_spec: String,
    pub last_fired_epoch_secs: Option<i64>,
    pub next_due_epoch_secs: Option<i64>,
    pub missed_count: u64,
    pub total_runs: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ScheduleStateEnvelope {
    version: u32,
    checksum: String,
    state: ScheduleState,
}

impl ScheduleState {
    /// Construct a fresh schedule state for `schedule_spec`.
    pub fn new(schedule_spec: impl Into<String>) -> Self {
        Self {
            version: SCHEDULE_STATE_VERSION,
            schedule_spec: schedule_spec.into(),
            last_fired_epoch_secs: None,
            next_due_epoch_secs: None,
            missed_count: 0,
            total_runs: 0,
        }
    }

    /// Return true when this persisted state belongs to `spec`.
    pub fn matches_spec(&self, spec: &str) -> bool {
        self.schedule_spec == spec
    }

    /// Record a completed scheduled run and advance `next_due_epoch_secs`.
    pub fn record_run(&mut self, fired_epoch_secs: i64, next_due_epoch_secs: Option<i64>) {
        self.last_fired_epoch_secs = Some(fired_epoch_secs);
        self.next_due_epoch_secs = next_due_epoch_secs;
        self.total_runs = self.total_runs.saturating_add(1);
    }

    /// Atomically persist this state to a private file (`0o600` on Unix) using a
    /// unique sibling temporary file, `sync_all`, and rename. Refuses symlinks
    /// and non-regular targets.
    pub fn save_atomic(&self, path: &Path) -> Result<()> {
        if self.version != SCHEDULE_STATE_VERSION {
            bail!(
                "unsupported schedule state version {} (expected {SCHEDULE_STATE_VERSION})",
                self.version
            );
        }
        if self.schedule_spec.trim().is_empty() {
            bail!("schedule state schedule_spec must not be empty");
        }
        let state_bytes =
            serde_json::to_vec(self).context("serializing schedule state for checksum")?;
        let envelope = ScheduleStateEnvelope {
            version: SCHEDULE_STATE_VERSION,
            checksum: sha256_hex(&state_bytes),
            state: self.clone(),
        };
        let bytes = serde_json::to_vec(&envelope).context("serializing schedule state envelope")?;
        atomic_replace_private(path, &bytes)
    }

    /// Load and verify a persisted schedule state file. Refuses symlinks,
    /// non-regular files, oversized files, version mismatches, malformed JSON,
    /// and checksum mismatches.
    pub fn load(path: &Path) -> Result<Self> {
        let bytes = read_regular_no_follow(path, MAX_SCHEDULE_STATE_BYTES)
            .with_context(|| format!("reading schedule state {}", path.display()))?;
        let envelope: ScheduleStateEnvelope = serde_json::from_slice(&bytes)
            .with_context(|| format!("parsing schedule state {}", path.display()))?;
        if envelope.version != SCHEDULE_STATE_VERSION
            || envelope.state.version != SCHEDULE_STATE_VERSION
        {
            bail!(
                "unsupported schedule state version in {} (expected {SCHEDULE_STATE_VERSION})",
                path.display()
            );
        }
        if envelope.checksum.len() != 64
            || !envelope.checksum.bytes().all(|b| b.is_ascii_hexdigit())
        {
            bail!(
                "invalid schedule state checksum format in {}",
                path.display()
            );
        }
        let state_bytes = serde_json::to_vec(&envelope.state)
            .context("re-serializing schedule state for checksum verification")?;
        let expected = sha256_hex(&state_bytes);
        if !constant_time_eq(expected.as_bytes(), envelope.checksum.as_bytes()) {
            bail!("schedule state checksum mismatch in {}", path.display());
        }
        if envelope.state.schedule_spec.trim().is_empty() {
            bail!("schedule state {} has empty schedule_spec", path.display());
        }
        Ok(envelope.state)
    }

    /// Load a persisted schedule state file if present. Returns `Ok(None)` only
    /// when `path` does not exist; dangling symlinks, non-regular targets, and
    /// corrupt or tampered files still return `Err`.
    pub fn load_optional(path: &Path) -> Result<Option<Self>> {
        match std::fs::symlink_metadata(path) {
            Ok(_) => Self::load(path).map(Some),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => {
                Err(error).with_context(|| format!("inspecting schedule state {}", path.display()))
            }
        }
    }
}

/// Result of evaluating a schedule against persisted [`ScheduleState`] and a
/// wall-clock observation `now_epoch_secs`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DueRuns {
    /// Scheduled epoch timestamps (seconds) to execute now, in chronological order.
    pub runs_to_fire: Vec<i64>,
    /// Total number of scheduled ticks found to be due in this evaluation window.
    pub due_count: u64,
    /// Number of due ticks dropped/coalesced by policy in this evaluation.
    pub missed_count: u64,
    /// Next future scheduled epoch timestamp strictly after `now_epoch_secs`.
    pub next_due_epoch_secs: Option<i64>,
    /// Updated state reflecting deduplication, policy advancement, and totals.
    pub next_state: ScheduleState,
    /// True when the observed clock jumped backwards relative to persisted state.
    pub clock_stepped_back: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct LocalMinuteKey {
    year: i32,
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
}

impl LocalMinuteKey {
    fn from_datetime(dt: &DateTime<Local>) -> Self {
        Self {
            year: dt.year(),
            month: dt.month(),
            day: dt.day(),
            hour: dt.hour(),
            minute: dt.minute(),
        }
    }
}

fn local_datetime(epoch_secs: i64) -> Option<DateTime<Local>> {
    match Local.timestamp_opt(epoch_secs, 0) {
        LocalResult::Single(dt) => Some(dt),
        LocalResult::Ambiguous(earliest, _latest) => Some(earliest),
        LocalResult::None => None,
    }
}

/// Find the next local epoch timestamp (second-aligned to a minute boundary)
/// strictly after `after_minute` matching `schedule`.
///
/// Uses bounded forward search and conservative step sizes that cannot skip
/// DST boundaries or loop indefinitely on impossible dates (e.g. Feb 31).
/// Non-existent spring-forward wall times are skipped naturally; if
/// `exclude_local_key` is supplied, a repeated fall-back wall-clock minute
/// matching it is skipped as well.
pub(crate) fn next_cron_match_after(
    schedule: &CronSchedule,
    after_minute: i64,
    exclude_local_key: Option<LocalMinuteKey>,
) -> Option<i64> {
    let mut minute = after_minute.checked_add(1)?;
    let limit = after_minute.saturating_add(MAX_CRON_FORWARD_SEARCH_MINUTES);
    while minute <= limit {
        let ts = minute.checked_mul(60)?;
        let Some(dt) = local_datetime(ts) else {
            minute = minute.checked_add(1)?;
            continue;
        };
        let month_ok = schedule.month.contains(dt.month());
        let dom_ok = schedule.day_of_month.contains(dt.day());
        let dow_ok = schedule
            .day_of_week
            .contains(dt.weekday().num_days_from_sunday());
        let day_ok = if schedule.day_of_month.wildcard || schedule.day_of_week.wildcard {
            dom_ok && dow_ok
        } else {
            dom_ok || dow_ok
        };
        if !month_ok || !day_ok {
            // Leave a 2-hour margin before local midnight so DST transitions never
            // cause a jump to overshoot the start of the following day.
            let remaining_in_day =
                i64::from(23u32.saturating_sub(dt.hour())) * 60 + i64::from(60 - dt.minute());
            let step = remaining_in_day.saturating_sub(120).max(1);
            minute = minute.checked_add(step)?;
            continue;
        }
        if !schedule.hour.contains(dt.hour()) {
            // Cap jumps at 30 minutes to remain safe across half-hour DST shifts.
            let step = i64::from(60 - dt.minute()).min(30).max(1);
            minute = minute.checked_add(step)?;
            continue;
        }
        if schedule.minute.contains(dt.minute()) {
            let key = LocalMinuteKey::from_datetime(&dt);
            if exclude_local_key != Some(key) {
                return Some(ts);
            }
        }
        minute = minute.checked_add(1)?;
    }
    None
}

/// Pure, deterministic schedule evaluation over persisted [`ScheduleState`].
///
/// Handles:
/// - **Downtime catch-up**: `Skip` drops missed ticks and advances to the next
///   future tick; `RunOnce` emits at most one coalesced run (the latest due
///   tick); `CatchUp { max_runs }` emits up to `max_runs` (capped at
///   [`MAX_SCHEDULE_CATCH_UP_RUNS`]) earliest due ticks in chronological order.
/// - **Double-fire prevention**: deduplicates ticks at or before
///   `state.last_fired_epoch_secs` (same cron minute or interval window).
/// - **Clock jumps & DST**: a backward wall-clock step lowers the high-water
///   mark and emits zero runs so scheduling resumes cleanly instead of looping
///   or stalling; spring-forward non-existent wall times are skipped naturally;
///   fall-back repeated local wall-clock minutes are deduplicated so each local
///   tick fires at most once.
pub fn compute_due_runs(
    spec: &str,
    state: &ScheduleState,
    now_epoch_secs: i64,
    policy: MissedRunPolicy,
) -> Result<DueRuns> {
    let parsed = ScheduleSpec::parse(spec)?;
    match parsed {
        ScheduleSpec::IntervalSecs(interval_secs) => {
            compute_due_interval_runs(spec, interval_secs, state, now_epoch_secs, policy)
        }
        ScheduleSpec::Cron(schedule) => {
            compute_due_cron_runs(spec, &schedule, state, now_epoch_secs, policy)
        }
    }
}

fn compute_due_interval_runs(
    spec: &str,
    interval_secs: u64,
    state: &ScheduleState,
    now_epoch_secs: i64,
    policy: MissedRunPolicy,
) -> Result<DueRuns> {
    let interval = i64::try_from(interval_secs)
        .map_err(|_| anyhow!("interval duration {interval_secs}s is out of range"))?;
    let mut next_state = state.clone();
    next_state.version = SCHEDULE_STATE_VERSION;

    // Spec change or brand-new schedule starts fresh from `now + interval`.
    if !state.matches_spec(spec)
        || (state.last_fired_epoch_secs.is_none() && state.next_due_epoch_secs.is_none())
    {
        let next_due = now_epoch_secs.checked_add(interval);
        next_state.schedule_spec = spec.to_owned();
        next_state.last_fired_epoch_secs = None;
        next_state.next_due_epoch_secs = next_due;
        next_state.missed_count = if state.matches_spec(spec) {
            state.missed_count
        } else {
            0
        };
        next_state.total_runs = if state.matches_spec(spec) {
            state.total_runs
        } else {
            0
        };
        return Ok(DueRuns {
            runs_to_fire: Vec::new(),
            due_count: 0,
            missed_count: 0,
            next_due_epoch_secs: next_due,
            next_state,
            clock_stepped_back: false,
        });
    }

    // Backward clock jump: lower high-water mark and re-anchor next_due without firing.
    let stepped_back_from_fired = state
        .last_fired_epoch_secs
        .is_some_and(|lf| now_epoch_secs < lf);
    let stepped_back_from_next = state
        .next_due_epoch_secs
        .is_some_and(|nd| now_epoch_secs.saturating_add(interval) < nd);
    if stepped_back_from_fired || stepped_back_from_next {
        let next_due = now_epoch_secs.checked_add(interval);
        if stepped_back_from_fired {
            next_state.last_fired_epoch_secs = Some(now_epoch_secs);
        }
        next_state.next_due_epoch_secs = next_due;
        return Ok(DueRuns {
            runs_to_fire: Vec::new(),
            due_count: 0,
            missed_count: 0,
            next_due_epoch_secs: next_due,
            next_state,
            clock_stepped_back: true,
        });
    }

    let mut first_due = state
        .next_due_epoch_secs
        .or_else(|| {
            state
                .last_fired_epoch_secs
                .and_then(|lf| lf.checked_add(interval))
        })
        .unwrap_or_else(|| now_epoch_secs.saturating_add(interval));

    // Prevent double-firing within the same interval window even if next_due is stale.
    if let Some(lf) = state.last_fired_epoch_secs {
        let min_next = lf.saturating_add(interval);
        if first_due < min_next {
            first_due = min_next;
        }
    }

    if first_due > now_epoch_secs {
        next_state.next_due_epoch_secs = Some(first_due);
        return Ok(DueRuns {
            runs_to_fire: Vec::new(),
            due_count: 0,
            missed_count: 0,
            next_due_epoch_secs: Some(first_due),
            next_state,
            clock_stepped_back: false,
        });
    }

    let elapsed = (now_epoch_secs as i128) - (first_due as i128);
    let interval_128 = interval as i128;
    let total_due_128 = (elapsed / interval_128) + 1;
    let last_due = (first_due as i128 + (total_due_128 - 1) * interval_128) as i64;
    let next_due = last_due.checked_add(interval);

    let (runs_to_fire, missed_128) = match policy {
        MissedRunPolicy::Skip => (Vec::new(), total_due_128),
        MissedRunPolicy::RunOnce => (vec![last_due], total_due_128 - 1),
        MissedRunPolicy::CatchUp { max_runs } => {
            let cap = max_runs.min(MAX_SCHEDULE_CATCH_UP_RUNS) as i128;
            let take_count = total_due_128.min(cap);
            let mut runs = Vec::with_capacity(take_count as usize);
            for i in 0..take_count {
                runs.push((first_due as i128 + i * interval_128) as i64);
            }
            (runs, total_due_128 - take_count)
        }
    };

    let due_count = u64::try_from(total_due_128).unwrap_or(u64::MAX);
    let missed_count = u64::try_from(missed_128).unwrap_or(u64::MAX);

    next_state.next_due_epoch_secs = next_due;
    next_state.missed_count = next_state.missed_count.saturating_add(missed_count);
    if let Some(&last_fired) = runs_to_fire.last() {
        next_state.last_fired_epoch_secs = Some(last_fired);
        next_state.total_runs = next_state
            .total_runs
            .saturating_add(runs_to_fire.len() as u64);
    }

    Ok(DueRuns {
        runs_to_fire,
        due_count,
        missed_count,
        next_due_epoch_secs: next_due,
        next_state,
        clock_stepped_back: false,
    })
}

fn compute_due_cron_runs(
    spec: &str,
    schedule: &CronSchedule,
    state: &ScheduleState,
    now_epoch_secs: i64,
    policy: MissedRunPolicy,
) -> Result<DueRuns> {
    let now_minute = now_epoch_secs.div_euclid(60);
    let mut next_state = state.clone();
    next_state.version = SCHEDULE_STATE_VERSION;

    // Spec change or brand-new schedule begins at the next future matching minute.
    if !state.matches_spec(spec)
        || (state.last_fired_epoch_secs.is_none() && state.next_due_epoch_secs.is_none())
    {
        let next_due = next_cron_match_after(schedule, now_minute, None);
        next_state.schedule_spec = spec.to_owned();
        next_state.last_fired_epoch_secs = None;
        next_state.next_due_epoch_secs = next_due;
        next_state.missed_count = if state.matches_spec(spec) {
            state.missed_count
        } else {
            0
        };
        next_state.total_runs = if state.matches_spec(spec) {
            state.total_runs
        } else {
            0
        };
        return Ok(DueRuns {
            runs_to_fire: Vec::new(),
            due_count: 0,
            missed_count: 0,
            next_due_epoch_secs: next_due,
            next_state,
            clock_stepped_back: false,
        });
    }

    let last_fired_minute = state.last_fired_epoch_secs.map(|s| s.div_euclid(60));
    let last_fired_local = state
        .last_fired_epoch_secs
        .and_then(local_datetime)
        .map(|dt| LocalMinuteKey::from_datetime(&dt));

    // Backward clock jump across minutes: lower high-water mark and re-anchor next_due.
    if let Some(lm) = last_fired_minute {
        if now_minute < lm {
            let next_due = next_cron_match_after(schedule, now_minute, None);
            next_state.last_fired_epoch_secs = Some(now_minute.saturating_mul(60));
            next_state.next_due_epoch_secs = next_due;
            return Ok(DueRuns {
                runs_to_fire: Vec::new(),
                due_count: 0,
                missed_count: 0,
                next_due_epoch_secs: next_due,
                next_state,
                clock_stepped_back: true,
            });
        }
    }

    // Determine earliest candidate minute, strictly after `last_fired_minute` to
    // prevent double-firing on immediate restart within the same cron minute.
    let raw_start = match (state.next_due_epoch_secs, last_fired_minute) {
        (Some(nd), Some(lm)) => nd.div_euclid(60).max(lm.saturating_add(1)),
        (Some(nd), None) => nd.div_euclid(60),
        (None, Some(lm)) => lm.saturating_add(1),
        (None, None) => now_minute.saturating_add(1),
    };

    if raw_start > now_minute {
        let next_due = state
            .next_due_epoch_secs
            .filter(|&nd| nd.div_euclid(60) > now_minute)
            .or_else(|| next_cron_match_after(schedule, now_minute, last_fired_local));
        next_state.next_due_epoch_secs = next_due;
        return Ok(DueRuns {
            runs_to_fire: Vec::new(),
            due_count: 0,
            missed_count: 0,
            next_due_epoch_secs: next_due,
            next_state,
            clock_stepped_back: false,
        });
    }

    let lookback_floor = now_minute.saturating_sub(MAX_CRON_LOOKBACK_MINUTES - 1);
    let scan_start = raw_start.max(lookback_floor);

    let mut seen_local = BTreeSet::new();
    if let Some(key) = last_fired_local {
        seen_local.insert(key);
    }

    let mut matched = Vec::new();
    let mut candidate_minute = scan_start;
    while candidate_minute <= now_minute {
        let Some(ts) = candidate_minute.checked_mul(60) else {
            break;
        };
        if let Some(dt) = local_datetime(ts) {
            let key = LocalMinuteKey::from_datetime(&dt);
            if schedule.matches(&dt) && seen_local.insert(key) {
                matched.push(ts);
            }
        }
        match candidate_minute.checked_add(1) {
            Some(next) => candidate_minute = next,
            None => break,
        }
    }

    let total_due = matched.len() as u64;
    let (runs_to_fire, missed_count) = match policy {
        MissedRunPolicy::Skip => (Vec::new(), total_due),
        MissedRunPolicy::RunOnce => {
            if let Some(last) = matched.into_iter().last() {
                (vec![last], total_due.saturating_sub(1))
            } else {
                (Vec::new(), 0)
            }
        }
        MissedRunPolicy::CatchUp { max_runs } => {
            let cap = max_runs.min(MAX_SCHEDULE_CATCH_UP_RUNS);
            let runs: Vec<i64> = matched.into_iter().take(cap).collect();
            let missed = total_due.saturating_sub(runs.len() as u64);
            (runs, missed)
        }
    };

    let exclude_key = runs_to_fire
        .last()
        .and_then(|&ts| local_datetime(ts))
        .map(|dt| LocalMinuteKey::from_datetime(&dt))
        .or(last_fired_local);
    let next_due = next_cron_match_after(schedule, now_minute, exclude_key);

    next_state.next_due_epoch_secs = next_due;
    next_state.missed_count = next_state.missed_count.saturating_add(missed_count);
    if let Some(&last_fired) = runs_to_fire.last() {
        next_state.last_fired_epoch_secs = Some(last_fired);
        next_state.total_runs = next_state
            .total_runs
            .saturating_add(runs_to_fire.len() as u64);
    }

    Ok(DueRuns {
        runs_to_fire,
        due_count: total_due,
        missed_count,
        next_due_epoch_secs: next_due,
        next_state,
        clock_stepped_back: false,
    })
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

pub(crate) fn refuse_if_symlink(path: &Path) -> Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            bail!(
                "refusing to follow symlink schedule state {}",
                path.display()
            );
        }
        Ok(meta) if !meta.file_type().is_file() => {
            bail!("refusing non-regular schedule state {}", path.display());
        }
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => {
            Err(error).with_context(|| format!("inspecting schedule state {}", path.display()))
        }
    }
}

fn read_regular_no_follow(path: &Path, max_bytes: usize) -> std::io::Result<Vec<u8>> {
    let meta = std::fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("refusing to follow symlink: {}", path.display()),
        ));
    }
    if !meta.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("refusing non-regular file: {}", path.display()),
        ));
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC);
    }
    let file = options.open(path)?;
    if !file.metadata()?.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("refusing non-regular file: {}", path.display()),
        ));
    }
    let cap = max_bytes.saturating_add(1) as u64;
    let mut bytes = Vec::new();
    file.take(cap).read_to_end(&mut bytes)?;
    if bytes.len() > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("file exceeds maximum size of {max_bytes} bytes"),
        ));
    }
    Ok(bytes)
}

fn write_sibling_temp_private(path: &Path, bytes: &[u8]) -> Result<PathBuf> {
    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .ok_or_else(|| anyhow!("schedule state path has no file name"))?;

    for _ in 0..16 {
        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let mut temporary_name = file_name.to_os_string();
        temporary_name.push(format!(".{pid}.{seq}.tmp"));
        let temporary = parent.join(temporary_name);

        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
            options.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
        }
        let mut file = match options.open(&temporary) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("creating schedule state {}", temporary.display()));
            }
        };
        if let Err(error) = file.write_all(bytes).and_then(|()| file.sync_all()) {
            drop(file);
            let _ = std::fs::remove_file(&temporary);
            return Err(error)
                .with_context(|| format!("writing schedule state {}", temporary.display()));
        }
        drop(file);
        return Ok(temporary);
    }
    bail!(
        "could not allocate unique temporary file for schedule state {}",
        path.display()
    );
}

fn atomic_replace_private(path: &Path, bytes: &[u8]) -> Result<()> {
    refuse_if_symlink(path)?;
    let temporary = write_sibling_temp_private(path, bytes)?;
    if let Err(error) = refuse_if_symlink(path) {
        let _ = std::fs::remove_file(&temporary);
        return Err(error);
    }
    if let Err(error) = std::fs::rename(&temporary, path) {
        let _ = std::fs::remove_file(&temporary);
        return Err(error).with_context(|| format!("replacing schedule state {}", path.display()));
    }
    #[cfg(unix)]
    {
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        if let Ok(dir) = std::fs::File::open(parent) {
            let _ = dir.sync_all();
        }
    }
    Ok(())
}

/// Read the saved cron minute for `expression` from a legacy v1 `--schedule-state` file.
/// A missing, unreadable, symlinked, corrupt, foreign or differently-versioned file yields
/// `None`, so the caller starts as if nothing had fired.
pub(crate) fn read_cron_progress(path: &Path, expression: &str) -> Option<i64> {
    let bytes = read_regular_no_follow(path, MAX_SCHEDULE_STATE_BYTES).ok()?;
    let value: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    if value.get("version")?.as_u64()? != CRON_PROGRESS_VERSION {
        return None;
    }
    if value.get("expression")?.as_str()? != expression {
        return None;
    }
    value.get("last_minute")?.as_i64()
}

/// Atomically replace the saved legacy v1 cron minute: write a private temporary
/// sibling, sync it, then rename it over `path`, so a crash leaves either the old
/// or the new file.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn write_cron_progress(path: &Path, expression: &str, last_minute: i64) -> Result<()> {
    let body = serde_json::json!({
        "version": CRON_PROGRESS_VERSION,
        "expression": expression,
        "last_minute": last_minute,
    })
    .to_string();
    atomic_replace_private(path, body.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn cron_mark_advances_on_forward_and_holds_within_a_minute() {
        let now = 1_700_000_040; // Minute-aligned, so +5 and +59 stay in this minute.
        let mark = now / 60;
        assert_eq!(advance_cron_minute(mark, now + 60), (mark + 1, true));
        assert_eq!(advance_cron_minute(mark, now + 5), (mark, false));
        assert_eq!(advance_cron_minute(mark, now + 59), (mark, false));
    }

    #[test]
    fn cron_mark_resets_when_the_clock_steps_back_an_hour() {
        let now = 1_700_000_040;
        let mark = now / 60;
        let stepped_back = now - 3600;
        // The mark follows the earlier clock, so the held minute is not reported as fresh.
        assert_eq!(advance_cron_minute(mark, stepped_back), (mark - 60, false));
        // Scheduling continues: the next real minute after the step fires.
        assert_eq!(
            advance_cron_minute(mark - 60, stepped_back + 60),
            (mark - 59, true)
        );
    }

    fn local(year: i32, month: u32, day: u32, hour: u32, minute: u32) -> DateTime<Local> {
        Local
            .with_ymd_and_hms(year, month, day, hour, minute, 0)
            .single()
            .expect("valid local timestamp")
    }

    #[test]
    fn matches_lists_ranges_steps_and_sunday_aliases() {
        let schedule = CronSchedule::parse("0,30 9-17/2 1-31/2 1,3,12 0,7").unwrap();
        assert!(schedule.matches(&local(2024, 1, 7, 9, 30))); // Sunday
        assert!(schedule.matches(&local(2024, 3, 3, 11, 0))); // Sunday, stepped hour
        assert!(!schedule.matches(&local(2024, 2, 4, 9, 0))); // Month not selected
        assert!(!schedule.matches(&local(2024, 1, 7, 10, 0))); // Minute not selected
    }

    #[test]
    fn matches_highest_minute_bit_and_both_sunday_spellings() {
        let sunday_zero = CronSchedule::parse("59 23 31 12 0").unwrap();
        let sunday_seven = CronSchedule::parse("59 23 31 12 7").unwrap();
        for schedule in [&sunday_zero, &sunday_seven] {
            assert!(schedule.matches(&local(2024, 12, 29, 23, 59))); // Sunday
            assert!(!schedule.matches(&local(2024, 12, 30, 23, 59)));
            assert!(schedule.matches(&local(2024, 12, 31, 23, 59))); // DOM matches
            assert!(!schedule.matches(&local(2024, 12, 29, 23, 58)));
        }
    }

    #[test]
    fn restricted_day_fields_use_or_and_wildcard_fields_keep_and_semantics() {
        let restricted = CronSchedule::parse("0 12 1 * 1").unwrap();
        assert!(restricted.matches(&local(2024, 1, 1, 12, 0))); // Both match
        assert!(restricted.matches(&local(2024, 1, 8, 12, 0))); // Monday only
        assert!(restricted.matches(&local(2024, 2, 1, 12, 0))); // First day only
        assert!(!restricted.matches(&local(2024, 1, 2, 12, 0)));

        let wildcard_steps = CronSchedule::parse("0 12 */2 * */2").unwrap();
        assert!(wildcard_steps.matches(&local(2024, 1, 7, 12, 0))); // DOM 7 and Sunday
        assert!(!wildcard_steps.matches(&local(2024, 1, 1, 12, 0))); // DOM only
        assert!(!wildcard_steps.matches(&local(2024, 1, 2, 12, 0))); // DOW only
    }

    #[test]
    fn rejects_bad_field_count_steps_bounds_and_ranges() {
        for expression in [
            "* * * *",
            "* * * * * *",
            "*/0 * * * *",
            "60 * * * *",
            "0 24 * * *",
            "0 0 0 * *",
            "0 0 * 13 *",
            "0 0 * * 8",
            "0 0 10-2 * *",
            "0 0 1--2 * *",
            "0 0 1,,2 * *",
            "0 0 1/ * *",
            "0 0 1/2/3 * *",
            "-1 0 * * *",
            "JAN * * * *",
        ] {
            assert!(
                CronSchedule::parse(expression).is_err(),
                "accepted {expression:?}"
            );
        }
    }

    #[test]
    fn cron_progress_round_trips_and_ignores_unusable_files() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("schedule.json");
        assert_eq!(read_cron_progress(&path, "0 3 * * *"), None);

        write_cron_progress(&path, "0 3 * * *", 28_000_000).unwrap();
        assert_eq!(read_cron_progress(&path, "0 3 * * *"), Some(28_000_000));
        // A saved minute belongs to one expression; a changed expression starts fresh.
        assert_eq!(read_cron_progress(&path, "0 4 * * *"), None);
        // The temporary sibling is renamed away, not left behind.
        assert!(!directory.path().join("schedule.json.tmp").exists());

        write_cron_progress(&path, "0 3 * * *", 28_000_060).unwrap();
        assert_eq!(read_cron_progress(&path, "0 3 * * *"), Some(28_000_060));

        std::fs::write(&path, "{not json").unwrap();
        assert_eq!(read_cron_progress(&path, "0 3 * * *"), None);
        std::fs::write(
            &path,
            r#"{"version":2,"expression":"0 3 * * *","last_minute":1}"#,
        )
        .unwrap();
        assert_eq!(read_cron_progress(&path, "0 3 * * *"), None);
        std::fs::write(&path, r#"{"version":1,"expression":"0 3 * * *"}"#).unwrap();
        assert_eq!(read_cron_progress(&path, "0 3 * * *"), None);
    }
}
