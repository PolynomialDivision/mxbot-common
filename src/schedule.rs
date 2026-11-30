//! Scheduled jobs: posts at wall-clock times (daily, weekly, monthly), each run once per slot.
//!
//! * [`Rule`]: when, in local wall-clock time; pure. Its occurrences become instants through
//!   [`Zone::at`], so DST changes are handled in one place.
//! * [`Slot`] / [`Period`]: one occurrence and the period it stands for. The period's key
//!   (`2026-10-30`, `2026-10-30 08:00`, `2026-W44`, `2026-10`) names the slot in the ledger and
//!   in transaction IDs; moving the time after a run does not run that period again.
//! * [`Ledger`]: which slot of a job was handled. [`JsonLedger`] keeps it in a JSON file (and
//!   reads calendar-bot's `posted.json`, where a slot is handled only on its own date: see
//!   [`JsonLedger::open_dated`]); a bot with a database or a state file of its own implements
//!   it on that.
//! * [`Job`] and [`run`]: the loop. It re-plans from UTC every round (at most
//!   [`MAX_SLEEP`] apart), ticks its [`Alive`], catches up a slot missed within the job's
//!   [`Window`] (a restart), and marks a slot only as [`Delivery`] says: before the work (at
//!   most once: games) or after the work reported it handled (at least once: posts). A job can
//!   wait while the bot is busy ([`Job::wait_while`]), run a slot until the end of its day
//!   ([`Job::until_day_end`]), and look again at a slot its ledger has as handled while the
//!   slot's window lasts ([`Job::look_again_every`]).
//! * [`Runner`]: one job's state between rounds, for a loop that is not [`run`]'s: a poll loop
//!   offers the job a round with its data ([`Runner::poll`]), and [`drive`] runs several
//!   runners in one task ([`Rounds`]).
//! * [`Every`]: work in a fixed rhythm (every six hours), not at wall-clock times; alone for
//!   the bot's life with [`Every::run`].
//! * [`Once`] and [`Book`]: one-time slots a bot keeps in its own state (a game scheduled by
//!   command): run at most once within their window, dropped when missed.
//! * [`Pending`] and [`Deliveries`]: a post on its way into several rooms, with the rooms
//!   that have it, tried again with [`backoff`] until every room has it or it expires.
//! * [`post`]: a slot's message into rooms with transaction IDs from the slot's key and a
//!   deadline, so a retry after a crash or an outage returns the event already sent instead
//!   of posting twice.
//!
//! No cron syntax: every schedule in the fleet is daily, weekly or monthly at `HH:MM`, once at
//! a time a bot names, or a fixed rhythm.

use std::{
    collections::{BTreeMap, BTreeSet},
    future::Future,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime},
};

use anyhow::Result;
use chrono::{
    DateTime, Datelike, NaiveDate, NaiveDateTime, NaiveTime, TimeDelta, Timelike, Utc, Weekday,
};
use matrix_sdk::{
    ruma::{events::MessageLikeEventContent, OwnedEventId, OwnedRoomId, RoomId},
    Room,
};
use serde::{Deserialize, Serialize};
use tokio::{
    sync::{watch, Notify},
    time::sleep,
};
use tracing::{info, warn};

use crate::{
    clock::{naive_time, Zone},
    config::TimeOfDay,
    persist,
    send::{classify_error, send_until, txn_for},
    supervise::Alive,
};

/// The longest a job sleeps before it plans again from the current UTC time: a clock step
/// or a DST change is noticed within this, and it is the job's tick for
/// [`crate::supervise::supervise_ticking`].
pub const MAX_SLEEP: Duration = Duration::from_secs(15 * 60);

// ── Rules ─────────────────────────────────────────────────────────────────────

/// When a job runs, in the zone's wall-clock time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Rule {
    /// Every day at each of these times (none: never).
    Daily { at: Vec<TimeOfDay> },
    /// Once a week.
    Weekly { day: Weekday, at: TimeOfDay },
    /// Once a month; days 29-31 fall on the last day of shorter months.
    Monthly { day: u32, at: TimeOfDay },
}

impl Rule {
    /// How often the rule runs at least, for the status file's expected interval
    /// ([`crate::supervise::Alive::expect_every`]): a day, a week, 31 days; `None` for a daily
    /// rule without times.
    pub fn interval(&self) -> Option<Duration> {
        const DAY: Duration = Duration::from_secs(24 * 60 * 60);
        match self {
            Rule::Daily { at } if at.is_empty() => None,
            Rule::Daily { .. } => Some(DAY),
            Rule::Weekly { .. } => Some(7 * DAY),
            Rule::Monthly { .. } => Some(31 * DAY),
        }
    }

    /// Every day at `at`.
    pub fn daily(at: TimeOfDay) -> Self {
        Rule::Daily { at: vec![at] }
    }

    /// The first occurrence strictly after the wall-clock time `after`.
    pub fn next_local(&self, after: NaiveDateTime) -> Option<NaiveDateTime> {
        let date = after.date();
        match self {
            Rule::Daily { at } => at
                .iter()
                .map(|t| {
                    let today = date.and_time(naive_time(*t));
                    if today > after {
                        today
                    } else {
                        today + TimeDelta::days(1)
                    }
                })
                .min(),
            Rule::Weekly { day, at } => {
                let ahead = (i64::from(day.num_days_from_monday())
                    - i64::from(date.weekday().num_days_from_monday()))
                .rem_euclid(7);
                let this_week = (date + TimeDelta::days(ahead)).and_time(naive_time(*at));
                Some(if this_week > after {
                    this_week
                } else {
                    this_week + TimeDelta::days(7)
                })
            }
            Rule::Monthly { day, at } => {
                let this_month =
                    month_day(date.year(), date.month(), *day).and_time(naive_time(*at));
                if this_month > after {
                    return Some(this_month);
                }
                let (year, month) = next_month(date.year(), date.month());
                Some(month_day(year, month, *day).and_time(naive_time(*at)))
            }
        }
    }

    /// The most recent occurrence at or before the wall-clock time `at`.
    pub fn latest_local(&self, at: NaiveDateTime) -> Option<NaiveDateTime> {
        let date = at.date();
        match self {
            Rule::Daily { at: times } => times
                .iter()
                .map(|t| {
                    let today = date.and_time(naive_time(*t));
                    if today <= at {
                        today
                    } else {
                        today - TimeDelta::days(1)
                    }
                })
                .max(),
            Rule::Weekly { day, at: time } => {
                let back = (i64::from(date.weekday().num_days_from_monday())
                    - i64::from(day.num_days_from_monday()))
                .rem_euclid(7);
                let this_week = (date - TimeDelta::days(back)).and_time(naive_time(*time));
                Some(if this_week <= at {
                    this_week
                } else {
                    this_week - TimeDelta::days(7)
                })
            }
            Rule::Monthly { day, at: time } => {
                let this_month =
                    month_day(date.year(), date.month(), *day).and_time(naive_time(*time));
                if this_month <= at {
                    return Some(this_month);
                }
                let (year, month) = previous_month(date.year(), date.month());
                Some(month_day(year, month, *day).and_time(naive_time(*time)))
            }
        }
    }

    /// The period an occurrence at the wall-clock time `local` stands for: its day (with
    /// the time when the rule has several a day), its ISO week or its month.
    pub fn period(&self, local: NaiveDateTime) -> Period {
        let date = local.date();
        match self {
            Rule::Daily { at } if at.iter().any(|t| *t != at[0]) => {
                Period::DayAt(date, TimeOfDay::new(local.hour(), local.minute()))
            }
            Rule::Daily { .. } => Period::Day(date),
            Rule::Weekly { .. } => {
                let week = date.iso_week();
                Period::Week {
                    year: week.year(),
                    week: week.week(),
                }
            }
            Rule::Monthly { .. } => Period::Month {
                year: date.year(),
                month: date.month(),
            },
        }
    }

    fn slot(&self, zone: Zone, local: NaiveDateTime) -> Slot {
        Slot {
            local,
            at: zone.at(local),
            period: self.period(local),
        }
    }

    /// The first slot strictly after `now`.
    pub fn next(&self, zone: Zone, now: DateTime<Utc>) -> Option<Slot> {
        // Start a little before the wall clock (an autumn change repeats an hour), then
        // step forward: `Zone::at` never goes backwards, so the first later instant wins.
        let mut local = self.next_local(zone.local(now) - DST_MARGIN)?;
        while zone.at(local) <= now {
            local = self.next_local(local)?;
        }
        Some(self.slot(zone, local))
    }

    /// The most recent slot at or before `now`.
    pub fn latest(&self, zone: Zone, now: DateTime<Utc>) -> Option<Slot> {
        let mut local = self.latest_local(zone.local(now) + DST_MARGIN)?;
        while zone.at(local) > now {
            local = self.latest_local(local - TimeDelta::seconds(1))?;
        }
        Some(self.slot(zone, local))
    }

    /// The most recent slot at or before `now` if it is at most `catch_up` old.
    pub fn due(&self, zone: Zone, now: DateTime<Utc>, catch_up: Duration) -> Option<Slot> {
        self.due_in(zone, now, Window::For(catch_up))
    }

    /// The most recent slot at or before `now` if `window` still lets it run.
    pub fn due_in(&self, zone: Zone, now: DateTime<Utc>, window: Window) -> Option<Slot> {
        let slot = self.latest(zone, now)?;
        window.open(zone, &slot, now).then_some(slot)
    }
}

/// How long after its time a slot may still run (the bot was down, busy, or the work asked to
/// be tried again).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Window {
    /// Up to this long after its time, the end included.
    For(Duration),
    /// Until the end of the slot's local day: the next midnight of the wall clock (on a DST
    /// change the day has 23 or 25 hours).
    DayEnd,
    /// Until the rule's next slot takes its place: a slot missed (the bot was down) still runs
    /// however late, but only the most recent one.
    UntilNext,
    /// Up to this long after its time, the end included, and only on the slot's own local day
    /// ("made up for six hours, but not after midnight").
    ForThatDay(Duration),
}

impl Window {
    /// Whether a slot at `slot.at` may still run at `now` (never before its time).
    pub fn open(self, zone: Zone, slot: &Slot, now: DateTime<Utc>) -> bool {
        if now < slot.at {
            return false;
        }
        match self {
            Window::For(catch_up) => (now - slot.at).to_std().unwrap_or_default() <= catch_up,
            Window::DayEnd => now < day_end(zone, slot.local.date()),
            // the most recent slot ([`Rule::due_in`]) is open until the next one is
            Window::UntilNext => true,
            Window::ForThatDay(catch_up) => {
                (now - slot.at).to_std().unwrap_or_default() <= catch_up
                    && now < day_end(zone, slot.local.date())
            }
        }
    }
}

/// The instant `date` ends here: the first instant of the next day.
fn day_end(zone: Zone, date: NaiveDate) -> DateTime<Utc> {
    zone.at((date + TimeDelta::days(1)).and_time(NaiveTime::MIN))
}

/// More than any change of a zone's UTC offset.
const DST_MARGIN: TimeDelta = TimeDelta::hours(3);

/// Day `day` (1-31) of a month, the month's last day when it is shorter.
pub fn month_day(year: i32, month: u32, day: u32) -> NaiveDate {
    let day = day.clamp(1, 31);
    NaiveDate::from_ymd_opt(year, month, day).unwrap_or_else(|| {
        let (year, month) = next_month(year, month);
        NaiveDate::from_ymd_opt(year, month, 1).expect("valid month") - TimeDelta::days(1)
    })
}

fn next_month(year: i32, month: u32) -> (i32, u32) {
    if month == 12 {
        (year + 1, 1)
    } else {
        (year, month + 1)
    }
}

fn previous_month(year: i32, month: u32) -> (i32, u32) {
    if month == 1 {
        (year - 1, 12)
    } else {
        (year, month - 1)
    }
}

// ── Slots ─────────────────────────────────────────────────────────────────────

/// The period a slot stands for. Its [`key`](Period::key) names the slot; a later run in
/// the same period (the time moved after the post) is the same slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Period {
    /// A day: `2026-10-30`.
    Day(NaiveDate),
    /// One of several times a day: `2026-10-30 08:00`.
    DayAt(NaiveDate, TimeOfDay),
    /// An ISO week: `2026-W44`.
    Week { year: i32, week: u32 },
    /// A month: `2026-10`.
    Month { year: i32, month: u32 },
}

impl Period {
    pub fn key(&self) -> String {
        match self {
            Period::Day(date) => date.format("%Y-%m-%d").to_string(),
            Period::DayAt(date, time) => format!("{} {time}", date.format("%Y-%m-%d")),
            Period::Week { year, week } => format!("{year:04}-W{week:02}"),
            Period::Month { year, month } => format!("{year:04}-{month:02}"),
        }
    }

    /// A key as [`Period::key`] writes it.
    pub fn parse(key: &str) -> Option<Self> {
        let key = key.trim();
        if let Some((date, time)) = key.split_once(' ') {
            return Some(Period::DayAt(date.parse().ok()?, time.parse().ok()?));
        }
        if let Some((year, week)) = key.split_once("-W") {
            let (year, week) = (year.parse().ok()?, week.parse().ok()?);
            NaiveDate::from_isoywd_opt(year, week, Weekday::Mon)?;
            return Some(Period::Week { year, week });
        }
        if let Ok(date) = key.parse() {
            return Some(Period::Day(date));
        }
        let (year, month) = key.split_once('-')?;
        let (year, month) = (year.parse().ok()?, month.parse().ok()?);
        NaiveDate::from_ymd_opt(year, month, 1)?;
        Some(Period::Month { year, month })
    }

    /// The period's first day.
    pub fn start(&self) -> NaiveDate {
        match *self {
            Period::Day(date) | Period::DayAt(date, _) => date,
            Period::Week { year, week } => {
                NaiveDate::from_isoywd_opt(year, week, Weekday::Mon).expect("valid ISO week")
            }
            Period::Month { year, month } => {
                NaiveDate::from_ymd_opt(year, month, 1).expect("valid month")
            }
        }
    }

    /// Whether a ledger that recorded `self` (a slot key) has handled `slot` too: the same
    /// period or a later one (a slot older than what was done is no longer worth running). A
    /// day (the rule changed from daily) counts for the week or month it lies in, and for
    /// every time of its day. Not for dated ledgers ([`JsonLedger::open_dated`]).
    pub fn covers(&self, slot: &Period) -> bool {
        match (self, slot) {
            (Period::DayAt(d1, t1), Period::DayAt(d2, t2)) => (d1, t1) >= (d2, t2),
            _ => self.start() >= slot.start(),
        }
    }
}

impl std::fmt::Display for Period {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.key())
    }
}

/// One occurrence of a rule.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Slot {
    /// The wall-clock time the rule names (in the spring gap: the time it names, not the
    /// minute it runs at).
    pub local: NaiveDateTime,
    /// When it is due.
    pub at: DateTime<Utc>,
    pub period: Period,
}

impl Slot {
    /// The slot's name in a ledger and in transaction-ID keys.
    pub fn key(&self) -> String {
        self.period.key()
    }
}

// ── Outcomes ──────────────────────────────────────────────────────────────────

/// What a job's work did with a slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Handled: recorded in the ledger.
    Done,
    /// Nothing to do this time (an empty day): recorded in the ledger as well.
    Skipped,
    /// Not handled (a source or the homeserver unreachable): tried again after this long,
    /// as long as the slot is within the job's catch-up window. Not recorded.
    RetryIn(Duration),
    /// Nothing to do yet, and that may change (an empty day whose source may still fill
    /// in): looked at again after this long while the window lasts. Not recorded, not a
    /// failure: the window ending on it gives nothing up. Planned, not late: meanwhile the
    /// status file shows the next slot as due, not this one.
    NothingYet(Duration),
}

/// When a slot counts as handled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Delivery {
    /// Recorded before the work starts: a crash or a failure in the middle never runs it
    /// again. For things that must not happen twice (a game round).
    AtMostOnce,
    /// Recorded after the work returned [`Outcome::Done`] or [`Outcome::Skipped`]: a crash
    /// in the middle runs it again, so its sends need stable transaction IDs ([`post`]).
    /// For posts that must not get lost.
    AtLeastOnce,
}

// ── Ledgers ───────────────────────────────────────────────────────────────────

/// Where a job's handled slots are remembered, under the job's entry name.
pub trait Ledger: Send + Sync {
    /// Whether `slot` (or a later one) was handled.
    fn is_done(&self, entry: &str, slot: &Slot) -> impl Future<Output = Result<bool>> + Send;
    /// Record `slot` as handled.
    fn mark_done(&self, entry: &str, slot: &Slot) -> impl Future<Output = Result<()>> + Send;
}

/// A JSON file `{entry: slot key}` in the store. Updates are serialised and each is saved
/// before the next starts, so two jobs marking at the same minute both stay recorded.
#[derive(Clone)]
pub struct JsonLedger(Arc<LedgerFile>);

struct LedgerFile {
    path: PathBuf,
    dated: bool,
    /// `null` entries are kept as they are (calendar-bot's `posted.json` has them).
    entries: Mutex<BTreeMap<String, Option<String>>>,
    writer: tokio::sync::Mutex<()>,
}

impl JsonLedger {
    /// Open `path`; a missing file is an empty ledger, one that does not parse is moved
    /// aside ([`persist::load_json_or_quarantine`]): at worst a slot within its catch-up
    /// window runs once more.
    pub async fn open(path: impl Into<PathBuf>) -> Result<Self> {
        Self::load(path.into(), false).await
    }

    /// [`JsonLedger::open`] recording each slot as its local date (`{"daily": "2026-10-30"}`):
    /// the shape of calendar-bot's `posted.json`, which older versions of a bot still read.
    /// For rules with one slot a day at most, since it marks the whole day.
    ///
    /// A slot is handled only when the recorded date is its own date (as the versions before
    /// the shared schedule had it): moving the time within the day does not run it again,
    /// but moving a weekly or monthly day runs it on the new day, also within the same
    /// week or month. That overlaps, where counting the date for its whole week would leave
    /// days without an overview (posted Monday, moved to Sunday: nothing until the Sunday
    /// after). Transaction keys of such a job's posts name the slot's date, not its period
    /// key, or the post on the new day would return the old one.
    pub async fn open_dated(path: impl Into<PathBuf>) -> Result<Self> {
        Self::load(path.into(), true).await
    }

    async fn load(path: PathBuf, dated: bool) -> Result<Self> {
        let entries = persist::load_json_or_quarantine(&path).await?;
        Ok(Self(Arc::new(LedgerFile {
            path,
            dated,
            entries: Mutex::new(entries),
            writer: tokio::sync::Mutex::new(()),
        })))
    }

    /// What is recorded for `entry`, as written.
    pub fn recorded(&self, entry: &str) -> Option<String> {
        lock(&self.0.entries).get(entry).cloned().flatten()
    }

    /// Record `value` for `entry` and save the file. It counts in memory even when the save
    /// fails (returned as the error): this process does not run the slot again.
    pub async fn record(&self, entry: &str, value: impl Into<String>) -> Result<()> {
        let _writing = self.0.writer.lock().await;
        let snapshot = {
            let mut entries = lock(&self.0.entries);
            entries.insert(entry.to_owned(), Some(value.into()));
            entries.clone()
        };
        persist::save_json_atomic(&self.0.path, &snapshot).await
    }
}

impl Ledger for JsonLedger {
    async fn is_done(&self, entry: &str, slot: &Slot) -> Result<bool> {
        let Some(recorded) = self.recorded(entry) else {
            return Ok(false);
        };
        Ok(if self.0.dated {
            recorded
                .trim()
                .parse::<NaiveDate>()
                .is_ok_and(|date| date == slot.local.date())
        } else {
            Period::parse(&recorded).is_some_and(|recorded| recorded.covers(&slot.period))
        })
    }

    async fn mark_done(&self, entry: &str, slot: &Slot) -> Result<()> {
        let value = if self.0.dated {
            slot.local.date().format("%Y-%m-%d").to_string()
        } else {
            slot.key()
        };
        self.record(entry, value).await
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

// ── Jobs ──────────────────────────────────────────────────────────────────────

/// Whether the bot is busy: a due slot waits instead of running ([`Job::wait_while`]).
type Busy = Box<dyn Fn() -> bool + Send + Sync>;

/// A scheduled job: its rule, zone, window and delivery.
pub struct Job {
    name: String,
    entry: String,
    zone: Zone,
    delivery: Delivery,
    window: Window,
    max_sleep: Duration,
    rule: Box<dyn Fn() -> Option<Rule> + Send + Sync>,
    changes: Option<watch::Receiver<u64>>,
    busy: Option<(Busy, Duration)>,
    look_again: Option<Duration>,
}

impl Job {
    /// `name` is logged and is the ledger entry (see [`Job::entry`]). `rule` is asked every
    /// round, so runtime settings apply at once; `None` means the job is off. A slot missed
    /// (the bot was down) still runs while it is at most `catch_up` old.
    pub fn new(
        name: impl Into<String>,
        zone: Zone,
        delivery: Delivery,
        catch_up: Duration,
        rule: impl Fn() -> Option<Rule> + Send + Sync + 'static,
    ) -> Self {
        let name = name.into();
        Self {
            entry: name.clone(),
            name,
            zone,
            delivery,
            window: Window::For(catch_up),
            max_sleep: MAX_SLEEP,
            rule: Box::new(rule),
            changes: None,
            busy: None,
            look_again: None,
        }
    }

    /// The ledger entry, when it differs from the name (`"daily"` for "daily summary").
    pub fn entry(mut self, entry: impl Into<String>) -> Self {
        self.entry = entry.into();
        self
    }

    /// A slot runs until the end of its local day instead of within the catch-up of
    /// [`Job::new`] ("from 18:00 on, once that day").
    pub fn until_day_end(mut self) -> Self {
        self.window = Window::DayEnd;
        self
    }

    /// The catch-up of [`Job::new`] ends with the slot's local day at the latest.
    pub fn within_its_day(mut self) -> Self {
        if let Window::For(catch_up) = self.window {
            self.window = Window::ForThatDay(catch_up);
        }
        self
    }

    /// A slot runs until the rule's next slot instead of within the catch-up of [`Job::new`]
    /// ("collect once after each of the times, however late, but not twice in a row").
    pub fn until_next(mut self) -> Self {
        self.window = Window::UntilNext;
        self
    }

    /// While `busy` says so (a game is running), a due slot waits: it is not recorded, asked
    /// again after `recheck`, and runs when the bot is free within its window; after the
    /// window it is not run. Meanwhile it stays due in the status file: it has not run, and a
    /// bot busy for longer than a short window is stuck.
    pub fn wait_while(
        mut self,
        busy: impl Fn() -> bool + Send + Sync + 'static,
        recheck: Duration,
    ) -> Self {
        self.busy = Some((Box::new(busy), recheck));
        self
    }

    /// A slot the ledger has as handled is asked about again every `every` while its window is
    /// open, and runs if it is not handled any more: work that comes up later in the window
    /// still runs then (a turn reopened, a group added after the slot's time). For a ledger
    /// that reads what is still to do from the bot's state rather than recording runs. The
    /// status file shows the next slot meanwhile, not this one.
    pub fn look_again_every(mut self, every: Duration) -> Self {
        self.look_again = Some(every);
        self
    }

    /// Plan again at least this often (default [`MAX_SLEEP`]).
    pub fn max_sleep(mut self, max_sleep: Duration) -> Self {
        self.max_sleep = max_sleep;
        self
    }

    /// Plan again at once when `changes` changes (a settings store's
    /// [`subscribe`](crate::settings::Settings::subscribe)).
    pub fn wake_on(mut self, changes: watch::Receiver<u64>) -> Self {
        self.changes = Some(changes);
        self
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// The zone the job plans in.
    pub fn zone(&self) -> Zone {
        self.zone
    }

    /// The job's ledger entry.
    pub fn ledger_entry(&self) -> &str {
        &self.entry
    }

    /// The most recent slot at or before `now` under the current rule; `None` while the job
    /// is off. For a bot that seeds its ledger (the version before recorded nothing).
    pub fn latest(&self, now: DateTime<Utc>) -> Option<Slot> {
        (self.rule)()?.latest(self.zone, now)
    }

    /// The `within` for [`crate::supervise::supervise_ticking`]: two pauses plus the
    /// longest a normal run of the work takes.
    pub fn stall_after(&self, longest_run: Duration) -> Duration {
        2 * self.max_sleep + longest_run
    }
}

/// A slot that is to be looked at again, and not before when.
#[derive(Clone, Copy, Debug)]
struct Again {
    period: Period,
    not_before: DateTime<Utc>,
    /// It failed ([`Outcome::RetryIn`]): the window ending on it gives it up.
    failed: bool,
}

/// A job's state between rounds. [`run`] drives it; a bot's own loop calls
/// [`Runner::round`] or [`Runner::poll`], tests with times of their choice.
pub struct Runner {
    job: Job,
    /// A slot whose work asked to be tried or looked at again.
    again: Option<Again>,
    /// The last slot this process knows to be handled (saves asking the ledger, and holds
    /// even when recording it failed). The slot, not its period: another slot in the same
    /// period (the day moved) is the ledger's to decide.
    handled: Option<Slot>,
    /// When `handled` was last run or found handled ([`Job::look_again_every`]).
    confirmed: Option<DateTime<Utc>>,
    /// The slot waiting for the bot to be free (logged once).
    waiting: Option<Period>,
    /// The next slot last logged.
    announced: Option<DateTime<Utc>>,
    disabled: bool,
    /// [`Runner::due`].
    due: Option<DateTime<Utc>>,
    /// What the work of the last round did, for [`Runner::poll`].
    ran: Option<(Slot, Outcome)>,
    /// Where rounds are reported for the status file ([`run`] sets the job's [`Alive`]).
    report: Option<Alive>,
}

/// What a [`Runner::poll`] did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Polled {
    /// The slot whose work ran in this poll, and what it returned.
    pub ran: Option<(Slot, Outcome)>,
    /// When the job wants its next round: the next slot, a retry, or now (a run happened and
    /// the job plans again); `None` while it is off.
    pub wake: Option<DateTime<Utc>>,
    /// When the next slot (or the one being retried) is due, for the status file
    /// ([`Runner::due`]).
    pub due: Option<DateTime<Utc>>,
}

impl Runner {
    pub fn new(job: Job) -> Self {
        Self {
            job,
            again: None,
            handled: None,
            confirmed: None,
            waiting: None,
            announced: None,
            disabled: false,
            due: None,
            ran: None,
            report: None,
        }
    }

    /// Report each slot's outcome to `alive` for the status file: done → [`Alive::ok`],
    /// skipped or nothing yet → [`Alive::idle`], not done → [`Alive::failed`], a slot given
    /// up → [`Alive::gave_up`]; with the rule's interval as the expected one and the next due
    /// slot. [`run`] does this with the job's own `Alive`.
    pub fn report_to(mut self, alive: Alive) -> Self {
        self.report = Some(alive);
        self
    }

    /// When the next slot is due, or the one being retried after a failure or waiting for the
    /// bot to be free ([`Job::wait_while`]); a slot looked at again because there was nothing
    /// yet ([`Outcome::NothingYet`]) or because it was handled ([`Job::look_again_every`])
    /// does not count. `None` while the job is off or before the first round.
    pub fn due(&self) -> Option<DateTime<Utc>> {
        self.due
    }

    fn report(&self, with: impl FnOnce(&Alive)) {
        if let Some(alive) = &self.report {
            with(alive);
        }
    }

    fn due_at(&mut self, at: DateTime<Utc>) {
        self.due = Some(at);
        self.report(|alive| {
            alive.next_due(Some(SystemTime::from(at)));
        });
    }

    /// A round for a job fed by a loop of the bot's own (a poll loop): the job's slot runs
    /// in the poll that finds it due, with what the poll brought (`work` captures it), and
    /// the poll learns what ran ([`Polled::ran`], for its own report) and when the next slot
    /// is due. The job's [`Window`] says how late a slot may still run (a poll every few
    /// minutes: [`Window::DayEnd`] or a catch-up longer than the poll interval).
    pub async fn poll<L, F, Fut>(&mut self, ledger: &L, now: DateTime<Utc>, work: &mut F) -> Polled
    where
        L: Ledger,
        F: FnMut(Slot) -> Fut,
        Fut: Future<Output = Outcome>,
    {
        self.ran = None;
        let wake = self.round(ledger, now, work).await;
        Polled {
            ran: self.ran.take(),
            wake,
            due: self.due,
        }
    }

    /// One round at `now`: run the due slot, if there is one that is not handled. Returns
    /// when to plan again: right away after a run, the retry or the next slot otherwise,
    /// `None` while the job is off.
    pub async fn round<L, F, Fut>(
        &mut self,
        ledger: &L,
        now: DateTime<Utc>,
        work: &mut F,
    ) -> Option<DateTime<Utc>>
    where
        L: Ledger,
        F: FnMut(Slot) -> Fut,
        Fut: Future<Output = Outcome>,
    {
        let Some(rule) = (self.job.rule)() else {
            self.due = None;
            self.report(|alive| {
                alive.set_expected(None);
                alive.next_due(None);
            });
            if !self.disabled {
                info!(job = %self.job.name, "Disabled");
                self.disabled = true;
                self.announced = None;
            }
            return None;
        };
        self.disabled = false;
        self.report(|alive| alive.set_expected(rule.interval()));
        let zone = self.job.zone;
        let next = rule.next(zone, now)?;
        let open = rule.due_in(zone, now, self.job.window);

        match open.clone() {
            Some(slot) if self.handled.as_ref() != Some(&slot) || self.looks_again(now) => {
                if let Some(again) = self.again {
                    if again.period == slot.period && again.not_before > now {
                        self.due_at(if again.failed { slot.at } else { next.at });
                        return Some(again.not_before.min(next.at));
                    }
                    if again.period != slot.period {
                        self.window_over(again);
                    }
                }
                match ledger.is_done(&self.job.entry, &slot).await {
                    Ok(true) => {
                        // done after all (the ledger could not be read before): that run of
                        // failures is over
                        if self.again.take().is_some_and(|again| again.failed) {
                            self.report(Alive::idle);
                        }
                        self.handled = Some(slot);
                        self.confirmed = Some(now);
                    }
                    Ok(false) => {
                        if let Some((busy, recheck)) = &self.job.busy {
                            if busy() {
                                if self.waiting != Some(slot.period) {
                                    warn!(job = %self.job.name, slot = %slot.period, "Due, but the bot is busy: waiting");
                                    self.waiting = Some(slot.period);
                                }
                                let recheck = TimeDelta::from_std(*recheck)
                                    .unwrap_or(TimeDelta::MAX)
                                    .max(TimeDelta::seconds(1));
                                self.due_at(slot.at);
                                return Some(
                                    now.checked_add_signed(recheck)
                                        .unwrap_or(next.at)
                                        .min(next.at),
                                );
                            }
                        }
                        self.waiting = None;
                        let at = slot.at;
                        self.execute(ledger, now, slot, work).await;
                        // failed, to be tried again: still due; handled, or nothing yet
                        // (planned, not late): the next slot is
                        let failed = self.again.is_some_and(|again| again.failed);
                        self.due_at(if failed { at } else { next.at });
                        return Some(now);
                    }
                    Err(error) => {
                        warn!(job = %self.job.name, "Could not read the ledger: {error:#}");
                        self.report(|alive| alive.failed("could not read the ledger"));
                        self.due_at(slot.at);
                        let again = now + TimeDelta::minutes(1);
                        self.again = Some(Again {
                            period: slot.period,
                            not_before: again,
                            failed: true,
                        });
                        return Some(again.min(next.at));
                    }
                }
            }
            Some(_) => {}
            None => {
                if let Some(again) = self.again {
                    self.window_over(again);
                }
            }
        }

        self.due_at(next.at);
        if self.announced != Some(next.at) {
            let secs = ((next.at - now).num_milliseconds().max(0) + 999) / 1000;
            info!(
                job = %self.job.name,
                "Next {} in {secs}s ({})",
                self.job.name,
                next.local.format("%a %d %b %H:%M")
            );
            self.announced = Some(next.at);
        }
        // a handled slot still open is looked at again
        let again = match (self.job.look_again, open, self.confirmed) {
            (Some(every), Some(slot), Some(at)) if self.handled.as_ref() == Some(&slot) => {
                at.checked_add_signed(TimeDelta::from_std(every).unwrap_or(TimeDelta::MAX))
            }
            _ => None,
        };
        Some(earliest([Some(next.at), again]).unwrap_or(next.at))
    }

    /// Whether the handled slot is to be asked about again ([`Job::look_again_every`]).
    fn looks_again(&self, now: DateTime<Utc>) -> bool {
        match (self.job.look_again, self.confirmed) {
            (Some(every), Some(at)) => {
                now.signed_duration_since(at).to_std().unwrap_or_default() >= every
            }
            _ => false,
        }
    }

    /// The window of a slot that was to be looked at again is over: a failed one is given up.
    fn window_over(&mut self, again: Again) {
        self.again = None;
        if !again.failed {
            return;
        }
        let period = again.period;
        warn!(job = %self.job.name, slot = %period, "Not retried any more: its catch-up window is over");
        self.report(|alive| {
            alive.gave_up(format!("slot {period} not done in its catch-up window"))
        });
    }

    fn look_again(&mut self, period: Period, now: DateTime<Utc>, after: Duration, failed: bool) {
        let after =
            TimeDelta::from_std(after.max(Duration::from_secs(1))).unwrap_or(TimeDelta::MAX);
        self.again = Some(Again {
            period,
            not_before: now.checked_add_signed(after).unwrap_or(now),
            failed,
        });
    }

    async fn execute<L, F, Fut>(&mut self, ledger: &L, now: DateTime<Utc>, slot: Slot, work: &mut F)
    where
        L: Ledger,
        F: FnMut(Slot) -> Fut,
        Fut: Future<Output = Outcome>,
    {
        let name = self.job.name.clone();
        let period = slot.period;
        let late = now - slot.at;
        if late > TimeDelta::minutes(1) && self.again.is_none() {
            info!(
                job = %name,
                "Catching up the {name} of {} ({}h {}m ago)",
                slot.local.format("%a %d %b %H:%M"),
                late.num_hours(),
                late.num_minutes() % 60
            );
        }
        match self.job.delivery {
            Delivery::AtMostOnce => {
                if let Err(error) = ledger.mark_done(&self.job.entry, &slot).await {
                    warn!(job = %name, slot = %period, "Not run, could not record it: {error:#}");
                    self.report(|alive| alive.failed("could not record the slot"));
                    self.look_again(period, now, Duration::from_secs(60), true);
                    return;
                }
                self.handled = Some(slot.clone());
                self.confirmed = Some(now);
                self.again = None;
                let outcome = work(slot.clone()).await;
                match outcome {
                    Outcome::Done => self.report(Alive::ok),
                    Outcome::Skipped | Outcome::NothingYet(_) => self.report(Alive::idle),
                    Outcome::RetryIn(_) => {
                        warn!(job = %name, slot = %period, "Failed; runs at most once, not retried");
                        self.report(|alive| {
                            alive.gave_up(format!("slot {period} failed; runs at most once"));
                        });
                    }
                }
                self.ran = Some((slot, outcome));
            }
            Delivery::AtLeastOnce => {
                let outcome = work(slot.clone()).await;
                match outcome {
                    Outcome::Done | Outcome::Skipped => {
                        self.report(if outcome == Outcome::Done {
                            Alive::ok
                        } else {
                            Alive::idle
                        });
                        if let Err(error) = ledger.mark_done(&self.job.entry, &slot).await {
                            warn!(job = %name, slot = %period, "Could not record the run: {error:#}");
                        }
                        self.handled = Some(slot.clone());
                        self.confirmed = Some(now);
                        self.again = None;
                    }
                    Outcome::NothingYet(after) => {
                        self.report(Alive::idle);
                        self.look_again(period, now, after, false);
                    }
                    Outcome::RetryIn(after) => {
                        let after = after.max(Duration::from_secs(1));
                        info!(job = %name, slot = %period, "Not done; trying again in {after:?}");
                        self.report(|alive| {
                            alive.failed(format!(
                                "slot {period} not done; trying again in {} s",
                                after.as_secs()
                            ));
                        });
                        self.look_again(period, now, after, true);
                    }
                }
                self.ran = Some((slot, outcome));
            }
        }
    }
}

/// Run `job` for the rest of the bot's life (spawn it with
/// [`crate::supervise::supervise_ticking`] and [`Job::stall_after`]): each round ticks
/// `alive`, runs `work` for a due slot that `ledger` does not have, and sleeps until the next
/// slot or retry, [`MAX_SLEEP`] at most, or until the job's settings change.
///
/// The status file shows the task as `scheduled`, each slot's outcome reported to `alive`
/// ([`Runner::report_to`]), the rule's interval as the expected one and the next due slot.
pub async fn run<L, F, Fut>(job: Job, ledger: L, alive: Alive, work: F)
where
    L: Ledger,
    F: FnMut(Slot) -> Fut,
    Fut: Future<Output = Outcome>,
{
    alive.mark_scheduled();
    run_with(job, ledger, Some(alive), work).await
}

async fn run_with<L, F, Fut>(mut job: Job, ledger: L, alive: Option<Alive>, work: F)
where
    L: Ledger,
    F: FnMut(Slot) -> Fut,
    Fut: Future<Output = Outcome>,
{
    let changes = job.changes.take();
    let max_sleep = job.max_sleep;
    let mut runner = Runner::new(job);
    if let Some(alive) = &alive {
        runner = runner.report_to(alive.clone());
    }
    let one = One {
        runner,
        ledger,
        work,
    };
    drive(one, alive, max_sleep, changes).await
}

/// One job as [`Rounds`] ([`run`]).
struct One<L, F> {
    runner: Runner,
    ledger: L,
    work: F,
}

impl<L, F, Fut> Rounds for One<L, F>
where
    L: Ledger,
    F: FnMut(Slot) -> Fut,
    Fut: Future<Output = Outcome>,
{
    async fn round(&mut self, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        self.runner.round(&self.ledger, now, &mut self.work).await
    }
}

/// What [`drive`] runs: one round at `now` of whatever a task schedules (several runners, a
/// [`Once`], [`Deliveries`]), returning when to plan again (the earliest of their wakes;
/// `None`: nothing planned).
pub trait Rounds {
    fn round(&mut self, now: DateTime<Utc>) -> impl Future<Output = Option<DateTime<Utc>>>;
}

/// The loop of a scheduled task, for the rest of the bot's life: each round ticks `alive`,
/// runs `rounds` at the current UTC time and sleeps until the time it returns, `max_sleep`
/// at most, or until `changes` changes. A bot reports its slots through the runners
/// (`report_to`); `alive` is shown as a scheduled task and ticked here.
pub async fn drive<R: Rounds>(
    rounds: R,
    alive: Option<Alive>,
    max_sleep: Duration,
    changes: Option<watch::Receiver<u64>>,
) {
    let wake = changes.map_or(Wake::Never, Wake::Changes);
    drive_with(rounds, alive, max_sleep, wake).await
}

/// [`drive`] woken by `wake` instead of a settings store: a handler that changed what the
/// rounds look at calls [`Notify::notify_one`] and the next round starts at once (a wake while a
/// round runs is kept for after it). For a task that is no wall-clock schedule (a clock that
/// reads its deadlines from a database), give no `alive` and tick it in the round: the status
/// file then shows the task as it was declared (ticking), not as scheduled.
pub async fn drive_notified<R: Rounds>(
    rounds: R,
    alive: Option<Alive>,
    max_sleep: Duration,
    wake: Arc<Notify>,
) {
    drive_with(rounds, alive, max_sleep, Wake::Notify(wake)).await
}

/// What ends a pause of [`drive`] early.
enum Wake {
    Never,
    Changes(watch::Receiver<u64>),
    Notify(Arc<Notify>),
}

async fn drive_with<R: Rounds>(
    mut rounds: R,
    alive: Option<Alive>,
    max_sleep: Duration,
    mut woken_by: Wake,
) {
    if let Some(alive) = &alive {
        alive.mark_scheduled();
    }
    loop {
        if let Some(alive) = &alive {
            alive.tick();
        }
        let wake = rounds.round(Utc::now()).await;
        let pause = wake
            .map_or(max_sleep, |at| {
                // Rounded up to whole milliseconds: never wake just short of the slot.
                let millis = (at - Utc::now()).num_milliseconds().max(0) as u64;
                Duration::from_millis(millis + u64::from(millis > 0))
            })
            .min(max_sleep);
        if pause.is_zero() {
            continue;
        }
        let closed = match &mut woken_by {
            Wake::Changes(changes) => tokio::select! {
                () = sleep(pause) => false,
                changed = changes.changed() => changed.is_err(),
            },
            Wake::Notify(notify) => {
                tokio::select! {
                    () = sleep(pause) => {}
                    () = notify.notified() => {}
                }
                false
            }
            Wake::Never => {
                sleep(pause).await;
                false
            }
        };
        if closed {
            woken_by = Wake::Never;
        }
    }
}

/// The earliest of several wakes (`None` for each that has nothing planned).
pub fn earliest(wakes: impl IntoIterator<Item = Option<DateTime<Utc>>>) -> Option<DateTime<Utc>> {
    wakes.into_iter().flatten().min()
}

// ── Work in a fixed rhythm ──────────────────────────────────────────────────

/// Work in a fixed rhythm rather than at wall-clock times (tidying up every six hours): at the
/// first round, then `every` after each run that did its work; a run that asked to be tried
/// again ([`Outcome::RetryIn`], [`Outcome::NothingYet`]) after that pause. Kept in memory
/// only: a restart runs it at once, as a loop of the bot's own would.
pub struct Every {
    name: String,
    every: Duration,
    next: Option<DateTime<Utc>>,
}

impl Every {
    /// `name` is logged.
    pub fn new(name: impl Into<String>, every: Duration) -> Self {
        Self {
            name: name.into(),
            every,
            next: None,
        }
    }

    /// One round at `now`: run `work` if it is due. Returns when it is due next.
    pub async fn round<F, Fut>(&mut self, now: DateTime<Utc>, work: &mut F) -> DateTime<Utc>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Outcome>,
    {
        if let Some(next) = self.next.filter(|next| *next > now) {
            return next;
        }
        let after = match work().await {
            Outcome::Done | Outcome::Skipped => self.every,
            Outcome::RetryIn(after) | Outcome::NothingYet(after) => {
                info!(job = %self.name, "Not done; again in {after:?}");
                after.max(Duration::from_secs(1))
            }
        };
        let next = now
            .checked_add_signed(TimeDelta::from_std(after).unwrap_or(TimeDelta::MAX))
            .unwrap_or(now);
        self.next = Some(next);
        next
    }

    /// The work in its rhythm for the rest of the bot's life ([`drive`] with this one
    /// [`Every`]): at once, then `every` after each start of a run that did its work. `alive`,
    /// if given, is ticked at each round and expects one every `every`; the work reports its
    /// own outcome to it. The task keeps the kind it was declared with (ticking, supervised,
    /// reported): work in a rhythm is no wall-clock schedule and has no due time.
    pub async fn run<F, Fut>(self, alive: Option<Alive>, work: F)
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Outcome>,
    {
        if let Some(alive) = &alive {
            alive.expect_every(self.every);
        }
        let max_sleep = self.every.max(Duration::from_secs(1));
        let alone = Alone {
            every: self,
            alive,
            work,
        };
        drive(alone, None, max_sleep, None).await
    }
}

/// One [`Every`] as [`Rounds`] ([`Every::run`]).
struct Alone<F> {
    every: Every,
    alive: Option<Alive>,
    work: F,
}

impl<F, Fut> Rounds for Alone<F>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Outcome>,
{
    async fn round(&mut self, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        if let Some(alive) = &self.alive {
            alive.tick();
        }
        Some(self.every.round(now, &mut self.work).await)
    }
}

// ── One-time slots ────────────────────────────────────────────────────────────

/// Where a bot keeps its one-time slots (games scheduled by command): its own state, in its
/// own format.
pub trait Book {
    type Entry;
    /// The slots on the book.
    fn entries(&self) -> impl Future<Output = Vec<Self::Entry>>;
    /// When `entry` runs (a wall-clock time made an instant with [`Zone::at`]); `None`: it
    /// names no time it can run at, and is dropped.
    fn at(&self, entry: &Self::Entry) -> Option<DateTime<Utc>>;
    /// Take `entry` off the book at `now`, before it runs (it runs at most once) or when it is
    /// dropped. An error keeps it on the book, and it does not run this round.
    fn take(&self, entry: &Self::Entry, now: DateTime<Utc>) -> impl Future<Output = Result<()>>;
    /// The instant from which `entry` no longer runs, however short its lateness (a follow-up
    /// that makes no sense once the morning has come): from then on it is dropped like a missed
    /// one. `None` (the default): only the window of [`Once::new`] says.
    fn until(&self, _entry: &Self::Entry) -> Option<DateTime<Utc>> {
        None
    }
}

/// One-time slots: each [`Book`] entry runs once, within `window` after its time (and before
/// its [`Book::until`]), taken off the book before it runs; one whose window is over (the bot
/// was down) is dropped unrun.
pub struct Once {
    name: String,
    window: Duration,
    report: Option<Alive>,
}

impl Once {
    /// `name` is logged. `window`: how late an entry may still run (`Duration::MAX`: however
    /// late).
    pub fn new(name: impl Into<String>, window: Duration) -> Self {
        Self {
            name: name.into(),
            window,
            report: None,
        }
    }

    /// Report each run's outcome to `alive` (done → ok, otherwise idle; a dropped entry is
    /// only logged).
    pub fn report_to(mut self, alive: Alive) -> Self {
        self.report = Some(alive);
        self
    }

    /// One round at `now`: run each entry that is due (in the order of their times), drop the
    /// missed and the unreadable ones. Returns the time of the next entry, `None` when the
    /// book has none ahead.
    pub async fn round<B, F, Fut>(
        &mut self,
        book: &B,
        now: DateTime<Utc>,
        work: &mut F,
    ) -> Option<DateTime<Utc>>
    where
        B: Book,
        F: FnMut(B::Entry) -> Fut,
        Fut: Future<Output = Outcome>,
    {
        let mut entries: Vec<_> = book
            .entries()
            .await
            .into_iter()
            .map(|entry| (book.at(&entry), entry))
            .collect();
        entries.sort_by_key(|(at, _)| *at);
        let mut next = None;
        for (at, entry) in entries {
            let Some(at) = at else {
                warn!(job = %self.name, "A one-time slot names no time it can run at: removed");
                if let Err(error) = book.take(&entry, now).await {
                    warn!(job = %self.name, "Could not remove it: {error:#}");
                }
                continue;
            };
            if at > now {
                next = earliest([next, Some(at)]);
                continue;
            }
            if let Err(error) = book.take(&entry, now).await {
                warn!(job = %self.name, %at, "Could not take a one-time slot off the book: {error:#}");
                continue;
            }
            let late = (now - at).to_std().unwrap_or_default();
            let over = book.until(&entry).is_some_and(|until| now >= until);
            if late > self.window || over {
                warn!(job = %self.name, %at, "A one-time slot was missed (the bot was down then): removed");
                continue;
            }
            info!(job = %self.name, %at, "One-time slot");
            match work(entry).await {
                Outcome::Done => self.report_with(Alive::ok),
                _ => self.report_with(Alive::idle),
            }
        }
        next
    }

    fn report_with(&self, with: impl FnOnce(&Alive)) {
        if let Some(alive) = &self.report {
            with(alive);
        }
    }
}

// ── Pending deliveries ────────────────────────────────────────────────────────

/// A post on its way into several rooms: what it is (`item`, the bot's), which rooms have it,
/// how often it was tried, and since when. The bot keeps it in its state; it serialises as
/// the item's own fields with `sent_room_ids`, `attempt` and `created_at` beside them.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Pending<T> {
    #[serde(flatten)]
    pub item: T,
    /// The rooms that have it: never sent to again, also after a restart.
    #[serde(default)]
    pub sent_room_ids: BTreeSet<String>,
    /// Rounds that left a room without it.
    #[serde(default)]
    pub attempt: u32,
    /// When it became due; a file without it (an older version) counts from now, a fresh
    /// grace period instead of an expiry at once.
    #[serde(default = "Utc::now")]
    pub created_at: DateTime<Utc>,
}

impl<T> Pending<T> {
    pub fn new(item: T, now: DateTime<Utc>) -> Self {
        Self {
            item,
            sent_room_ids: BTreeSet::new(),
            attempt: 0,
            created_at: now,
        }
    }

    /// The rooms of `rooms` that do not have it yet.
    pub fn missing(&self, rooms: &[String]) -> Vec<String> {
        rooms
            .iter()
            .filter(|room| !self.sent_room_ids.contains(*room))
            .cloned()
            .collect()
    }

    /// Whether every room of `rooms` has it: never with no room at all (nothing went out).
    pub fn delivered(&self, rooms: &[String]) -> bool {
        !rooms.is_empty() && rooms.iter().all(|room| self.sent_room_ids.contains(room))
    }

    /// Whether it is past being worth delivering at `now`: older than `max_age`, or at or
    /// after `ends`.
    pub fn expired(&self, now: DateTime<Utc>, max_age: TimeDelta, ends: DateTime<Utc>) -> bool {
        now >= ends || now.signed_duration_since(self.created_at) > max_age
    }
}

/// A pending post reads as its item (`pending.date`).
impl<T> std::ops::Deref for Pending<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.item
    }
}

impl<T> std::ops::DerefMut for Pending<T> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.item
    }
}

/// The pause before trying a pending post again after `attempt` failed rounds: 5 s, 10 s,
/// 20 s … at most 5 minutes. No limit in number: [`Pending::expired`] ends it in time.
pub fn backoff(attempt: u32) -> Duration {
    let secs = 5u64.saturating_mul(1u64 << attempt.min(6));
    Duration::from_secs(secs.min(300))
}

/// A bot's pending post as [`Deliveries`] delivers it.
pub trait Deliver {
    type Item;
    /// The pending post, if there is one.
    fn pending(&self) -> impl Future<Output = Option<Pending<Self::Item>>>;
    /// The rooms it goes into, as now joined.
    fn rooms(&self) -> Vec<OwnedRoomId>;
    /// Whether it is past being worth delivering at `now` ([`Pending::expired`]).
    fn expired(&self, pending: &Pending<Self::Item>, now: DateTime<Utc>) -> bool;
    /// Post it into `room` at `now` (with a transaction ID of its own per room) and record
    /// where it is; `Ok`: the room has it.
    fn send(
        &self,
        pending: &Pending<Self::Item>,
        room: &RoomId,
        now: DateTime<Utc>,
    ) -> impl Future<Output = Result<()>>;
    /// Keep what happened: still pending (with the rooms that have it), delivered everywhere,
    /// or expired.
    fn settle(&self, pending: Pending<Self::Item>, settled: Settled) -> impl Future<Output = ()>;
    /// "reminder for 2026-12-01", for the log and the status file.
    fn describe(&self, pending: &Pending<Self::Item>) -> String;
}

/// How a round of [`Deliveries`] left a pending post.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Settled {
    /// Some rooms still miss it: tried again after [`backoff`].
    Waiting,
    /// Every room has it.
    Delivered,
    /// Given up unsent in some rooms: too late to be of use.
    Expired,
}

/// Delivers a [`Deliver`]'s pending post: each round tries the rooms that miss it, until
/// every room has it or it expires.
pub struct Deliveries {
    name: String,
    report: Option<Alive>,
}

impl Deliveries {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            report: None,
        }
    }

    /// Report each round to `alive`: nothing pending → idle, delivered → ok, rooms still
    /// missing it → failed ("… not delivered everywhere yet"), expired → gave up ("… expired
    /// unsent").
    pub fn report_to(mut self, alive: Alive) -> Self {
        self.report = Some(alive);
        self
    }

    /// One round at `now`. Returns when to try again (after [`backoff`]), `None` when nothing
    /// is pending any more.
    pub async fn round<D: Deliver>(
        &mut self,
        deliver: &D,
        now: DateTime<Utc>,
    ) -> Option<DateTime<Utc>> {
        let Some(mut pending) = deliver.pending().await else {
            self.report_with(Alive::idle);
            return None;
        };
        let what = deliver.describe(&pending);
        if deliver.expired(&pending, now) {
            let late = now.signed_duration_since(pending.created_at);
            warn!(
                job = %self.name,
                "The {what} expired unsent: still pending after {}h{:02}m, {} room(s) have it, {} attempt(s); given up rather than deliver it late",
                late.num_minutes().max(0) / 60,
                late.num_minutes().max(0) % 60,
                pending.sent_room_ids.len(),
                pending.attempt,
            );
            deliver.settle(pending, Settled::Expired).await;
            self.report_with(|alive| alive.gave_up(format!("{what} expired unsent")));
            return None;
        }
        let rooms = deliver.rooms();
        let joined: Vec<String> = rooms.iter().map(ToString::to_string).collect();
        if joined.is_empty() {
            warn!(job = %self.name, "The {what} is pending, no joined rooms yet (attempt {})", pending.attempt + 1);
        }
        for room in &rooms {
            let id = room.to_string();
            if pending.sent_room_ids.contains(&id) {
                continue;
            }
            match deliver.send(&pending, room, now).await {
                Ok(()) => {
                    pending.sent_room_ids.insert(id);
                }
                Err(error) => warn!(
                    job = %self.name,
                    room = %id,
                    "The {what} was not sent (attempt {}): {error:#}",
                    pending.attempt + 1
                ),
            }
        }
        if pending.delivered(&joined) {
            info!(job = %self.name, "The {what} reached every room");
            deliver.settle(pending, Settled::Delivered).await;
            self.report_with(Alive::ok);
            return None;
        }
        pending.attempt += 1;
        let pause = backoff(pending.attempt);
        warn!(
            job = %self.name,
            "The {what} is not in every room yet, trying again in {}s (attempt {})",
            pause.as_secs(),
            pending.attempt
        );
        deliver.settle(pending, Settled::Waiting).await;
        self.report_with(|alive| alive.failed(format!("{what} not delivered everywhere yet")));
        Some(now + TimeDelta::from_std(pause).unwrap_or(TimeDelta::MAX))
    }

    fn report_with(&self, with: impl FnOnce(&Alive)) {
        if let Some(alive) = &self.report {
            with(alive);
        }
    }
}

// ── Posting ───────────────────────────────────────────────────────────────────

/// Where a [`post`] arrived.
#[derive(Debug, Default)]
pub struct Delivered {
    pub sent: Vec<(OwnedRoomId, OwnedEventId)>,
    pub failed: Vec<(OwnedRoomId, matrix_sdk::Error)>,
}

impl Delivered {
    /// [`Outcome::Done`] when every room has the post, or the rooms that failed did so for
    /// good (forbidden: trying again does not help) while others have it. Otherwise (a
    /// transient failure, or no room got it at all) [`Outcome::RetryIn`] `retry`: the next
    /// try sends with the same transaction IDs, so rooms that have it get no second copy.
    pub fn outcome(&self, retry: Duration) -> Outcome {
        let transient = self
            .failed
            .iter()
            .filter(|(_, error)| classify_error(error).0)
            .count();
        outcome_of(
            self.sent.len(),
            transient,
            self.failed.len() - transient,
            retry,
        )
    }
}

fn outcome_of(sent: usize, transient: usize, permanent: usize, retry: Duration) -> Outcome {
    if transient > 0 || (sent == 0 && permanent > 0) {
        Outcome::RetryIn(retry)
    } else {
        Outcome::Done
    }
}

/// Send `content` into each of `rooms`, with the transaction ID [`txn_for`]`("{key}:{room}")`
/// and transient failures retried until `deadline` ([`send_until`]). `key` names the
/// occurrence (bot, job, slot key, and the part of a slot's post), never only the content:
/// the homeserver answers a known transaction ID with the event it already has.
pub async fn post<C>(
    rooms: impl IntoIterator<Item = Room>,
    content: C,
    key: &str,
    deadline: Instant,
) -> Delivered
where
    C: MessageLikeEventContent + Clone,
{
    let mut delivered = Delivered::default();
    for room in rooms {
        let room_id = room.room_id().to_owned();
        let txn = txn_for(&format!("{key}:{room_id}"));
        match send_until(&room, content.clone(), &txn, deadline).await {
            Ok(event_id) => delivered.sent.push((room_id, event_id)),
            Err(error) => delivered.failed.push((room_id, error)),
        }
    }
    delivered
}

/// [`post`] for a [`crate::format::Message`]: the same transaction IDs
/// (`txn_for("{key}:{room}")`), retried until `deadline` ([`crate::send::Retry::until`]).
pub async fn post_message(
    rooms: impl IntoIterator<Item = Room>,
    message: &crate::format::Message,
    key: &str,
    deadline: Instant,
) -> Delivered {
    let key = crate::send::SendKey::slot(key);
    let mut delivered = Delivered::default();
    for room in rooms {
        let room_id = room.room_id().to_owned();
        let retry = crate::send::Retry::until(deadline);
        match crate::send::post_with(&room, message, &key, retry).await {
            Ok(event_id) => delivered.sent.push((room_id, event_id)),
            Err(error) => delivered.failed.push((room_id, error)),
        }
    }
    delivered
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    const BERLIN: Zone = Zone::DEFAULT;

    fn date(y: i32, m: u32, d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, d).unwrap()
    }

    fn local(y: i32, m: u32, d: u32, h: u32, min: u32) -> NaiveDateTime {
        date(y, m, d).and_hms_opt(h, min, 0).unwrap()
    }

    fn utc(s: &str) -> DateTime<Utc> {
        s.parse().unwrap()
    }

    fn hm(h: u32, m: u32) -> TimeOfDay {
        TimeOfDay::new(h, m)
    }

    const HOUR: Duration = Duration::from_secs(3600);
    const SECOND: Duration = Duration::from_secs(1);

    #[test]
    fn local_occurrences_of_each_rule() {
        let daily = Rule::daily(hm(7, 0));
        assert_eq!(
            daily.next_local(local(2026, 9, 25, 6, 59)),
            Some(local(2026, 9, 25, 7, 0))
        );
        assert_eq!(
            daily.next_local(local(2026, 9, 25, 7, 0)),
            Some(local(2026, 9, 26, 7, 0))
        );
        assert_eq!(
            daily.latest_local(local(2026, 9, 25, 7, 0)),
            Some(local(2026, 9, 25, 7, 0))
        );
        assert_eq!(
            daily.latest_local(local(2026, 9, 25, 6, 59)),
            Some(local(2026, 9, 24, 7, 0))
        );

        let twice = Rule::Daily {
            at: vec![hm(20, 0), hm(8, 0)],
        };
        assert_eq!(
            twice.next_local(local(2026, 9, 25, 9, 0)),
            Some(local(2026, 9, 25, 20, 0))
        );
        assert_eq!(
            twice.latest_local(local(2026, 9, 25, 7, 0)),
            Some(local(2026, 9, 24, 20, 0))
        );
        assert_eq!(
            Rule::Daily { at: vec![] }.next_local(local(2026, 9, 25, 9, 0)),
            None
        );

        // 2026-09-25 is a Friday.
        let monday = Rule::Weekly {
            day: Weekday::Mon,
            at: hm(7, 0),
        };
        assert_eq!(
            monday.next_local(local(2026, 9, 25, 12, 0)),
            Some(local(2026, 9, 28, 7, 0))
        );
        assert_eq!(
            monday.latest_local(local(2026, 9, 25, 12, 0)),
            Some(local(2026, 9, 21, 7, 0))
        );
        let friday = Rule::Weekly {
            day: Weekday::Fri,
            at: hm(7, 0),
        };
        assert_eq!(
            friday.next_local(local(2026, 9, 25, 6, 0)),
            Some(local(2026, 9, 25, 7, 0))
        );
        assert_eq!(
            friday.next_local(local(2026, 9, 25, 8, 0)),
            Some(local(2026, 10, 2, 7, 0))
        );
        assert_eq!(
            friday.latest_local(local(2026, 9, 25, 6, 0)),
            Some(local(2026, 9, 18, 7, 0))
        );

        let last = Rule::Monthly {
            day: 31,
            at: hm(7, 0),
        };
        assert_eq!(
            last.next_local(local(2026, 4, 2, 8, 0)),
            Some(local(2026, 4, 30, 7, 0))
        );
        assert_eq!(
            last.next_local(local(2026, 1, 31, 8, 0)),
            Some(local(2026, 2, 28, 7, 0))
        );
        assert_eq!(
            last.latest_local(local(2026, 3, 10, 6, 0)),
            Some(local(2026, 2, 28, 7, 0))
        );
        let first = Rule::Monthly {
            day: 1,
            at: hm(7, 0),
        };
        assert_eq!(
            first.next_local(local(2026, 12, 15, 8, 0)),
            Some(local(2027, 1, 1, 7, 0))
        );
        assert_eq!(
            first.latest_local(local(2026, 1, 1, 6, 0)),
            Some(local(2025, 12, 1, 7, 0))
        );
    }

    #[test]
    fn slots_are_instants_across_both_dst_changes() {
        let daily = Rule::daily(hm(7, 0));
        // Spring: from Saturday 23:00 CET the 07:00 post is 7 hours away.
        let slot = daily.next(BERLIN, utc("2026-03-28T22:00:00Z")).unwrap();
        assert_eq!(slot.at, utc("2026-03-29T05:00:00Z"));
        assert_eq!(slot.local, local(2026, 3, 29, 7, 0));
        assert_eq!(slot.key(), "2026-03-29");
        // Autumn: from Saturday midnight CEST it is 8 hours away.
        let slot = daily.next(BERLIN, utc("2026-10-24T22:00:00Z")).unwrap();
        assert_eq!(slot.at, utc("2026-10-25T06:00:00Z"));
        assert_eq!(
            daily
                .latest(BERLIN, utc("2026-10-25T05:59:00Z"))
                .unwrap()
                .at,
            utc("2026-10-24T05:00:00Z")
        );

        // A time in the gap runs at 03:00 CEST, once.
        let gap = Rule::Weekly {
            day: Weekday::Sun,
            at: hm(2, 30),
        };
        let slot = gap.next(BERLIN, utc("2026-03-28T12:00:00Z")).unwrap();
        assert_eq!(slot.at, utc("2026-03-29T01:00:00Z"));
        assert_eq!(slot.key(), "2026-W13");
        assert_eq!(
            gap.next(BERLIN, slot.at).unwrap().at,
            utc("2026-04-05T00:30:00Z")
        );

        // A time in the overlap runs at the first 02:30; at the second it is past.
        let overlap = Rule::daily(hm(2, 30));
        let first = utc("2026-10-25T00:30:00Z");
        assert_eq!(
            overlap
                .next(BERLIN, utc("2026-10-25T00:00:00Z"))
                .unwrap()
                .at,
            first
        );
        let second = utc("2026-10-25T01:10:00Z"); // 02:10 CET, after the first 02:30
        assert_eq!(overlap.latest(BERLIN, second).unwrap().at, first);
        assert_eq!(
            overlap.next(BERLIN, second).unwrap().at,
            utc("2026-10-26T01:30:00Z")
        );
    }

    #[test]
    fn a_slot_is_due_within_its_catch_up_window() {
        let daily = Rule::daily(hm(7, 0));
        let at = utc("2026-10-12T05:00:00Z");
        assert_eq!(daily.due(BERLIN, at, 12 * HOUR).unwrap().at, at);
        let restart = utc("2026-10-12T09:55:00Z");
        assert_eq!(daily.due(BERLIN, restart, 12 * HOUR).unwrap().at, at);
        assert_eq!(daily.due(BERLIN, restart, 4 * HOUR), None);
    }

    #[test]
    fn period_keys_parse_back_and_later_periods_cover_earlier_ones() {
        let periods = [
            Period::Day(date(2026, 10, 30)),
            Period::DayAt(date(2026, 10, 30), hm(8, 0)),
            Period::Week {
                year: 2026,
                week: 44,
            },
            Period::Month {
                year: 2026,
                month: 10,
            },
        ];
        let keys: Vec<_> = periods.iter().map(Period::key).collect();
        assert_eq!(
            keys,
            ["2026-10-30", "2026-10-30 08:00", "2026-W44", "2026-10"]
        );
        for period in periods {
            assert_eq!(Period::parse(&period.key()), Some(period));
        }
        assert_eq!(Period::parse("2026-W54"), None);
        assert_eq!(Period::parse("2026-13"), None);
        assert_eq!(Period::parse("soon"), None);

        let monday = Period::Day(date(2026, 10, 12));
        let week = |week| Period::Week { year: 2026, week };
        assert!(monday.covers(&week(42)), "a day in the week");
        assert!(monday.covers(&week(41)));
        assert!(!monday.covers(&week(43)));
        assert!(
            Period::Day(date(2026, 10, 18)).covers(&week(42)),
            "its Sunday"
        );
        let october = Period::Month {
            year: 2026,
            month: 10,
        };
        assert!(Period::Day(date(2026, 10, 31)).covers(&october));
        assert!(!Period::Day(date(2026, 9, 30)).covers(&october));
        let morning = Period::DayAt(date(2026, 10, 30), hm(8, 0));
        let evening = Period::DayAt(date(2026, 10, 30), hm(20, 0));
        assert!(!morning.covers(&evening));
        assert!(evening.covers(&morning));
    }

    /// A ledger file in a temporary directory, and the directory.
    async fn open_ledger(dated: bool, content: Option<&str>) -> (JsonLedger, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("posted.json");
        if let Some(content) = content {
            std::fs::write(&path, content).unwrap();
        }
        let ledger = if dated {
            JsonLedger::open_dated(&path).await.unwrap()
        } else {
            JsonLedger::open(&path).await.unwrap()
        };
        (ledger, dir)
    }

    fn job(rule: Rule, delivery: Delivery, catch_up: Duration) -> Job {
        Job::new("daily summary", BERLIN, delivery, catch_up, move || {
            Some(rule.clone())
        })
        .entry("daily")
    }

    /// Run rounds with `outcomes` given out in turn (then `Done`); the slots run.
    struct Work {
        outcomes: RefCell<Vec<Outcome>>,
        ran: RefCell<Vec<Slot>>,
    }

    impl Work {
        fn new(outcomes: &[Outcome]) -> Self {
            Self {
                outcomes: RefCell::new(outcomes.iter().rev().copied().collect()),
                ran: RefCell::new(Vec::new()),
            }
        }

        async fn round(
            &self,
            runner: &mut Runner,
            ledger: &JsonLedger,
            now: &str,
        ) -> Option<DateTime<Utc>> {
            let mut work = |slot: Slot| {
                self.ran.borrow_mut().push(slot);
                let outcome = self.outcomes.borrow_mut().pop().unwrap_or(Outcome::Done);
                async move { outcome }
            };
            runner.round(ledger, utc(now), &mut work).await
        }

        fn ran(&self) -> Vec<DateTime<Utc>> {
            self.ran.borrow().iter().map(|slot| slot.at).collect()
        }
    }

    #[tokio::test]
    async fn a_restart_catches_up_the_missed_slot_once() {
        let (ledger, _dir) =
            open_ledger(true, Some(r#"{"daily":"2026-10-11","weekly":null}"#)).await;
        let mut runner = Runner::new(job(Rule::daily(hm(7, 0)), Delivery::AtLeastOnce, 12 * HOUR));
        let work = Work::new(&[]);
        // Restarted at 11:55: the 07:00 post is caught up, then the next is tomorrow's.
        let wake = work
            .round(&mut runner, &ledger, "2026-10-12T09:55:00Z")
            .await;
        assert_eq!(wake, Some(utc("2026-10-12T09:55:00Z")));
        assert_eq!(work.ran(), [utc("2026-10-12T05:00:00Z")]);
        assert_eq!(ledger.recorded("daily").as_deref(), Some("2026-10-12"));
        let wake = work
            .round(&mut runner, &ledger, "2026-10-12T09:56:00Z")
            .await;
        assert_eq!(wake, Some(utc("2026-10-13T05:00:00Z")));
        assert_eq!(work.ran().len(), 1);
        // The file kept its shape (other entries, null included).
        let file = std::fs::read_to_string(_dir.path().join("posted.json")).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&file).unwrap();
        assert_eq!(
            parsed,
            serde_json::json!({"daily": "2026-10-12", "weekly": null})
        );

        // A new process with that file runs nothing more today.
        let mut fresh = Runner::new(job(Rule::daily(hm(7, 0)), Delivery::AtLeastOnce, 12 * HOUR));
        work.round(&mut fresh, &ledger, "2026-10-12T10:00:00Z")
            .await;
        assert_eq!(work.ran().len(), 1);
        // Nor one started too late for the window, even with nothing recorded.
        let (empty, _empty_dir) = open_ledger(false, None).await;
        let mut late = Runner::new(job(Rule::daily(hm(7, 0)), Delivery::AtLeastOnce, 12 * HOUR));
        work.round(&mut late, &empty, "2026-10-12T17:30:00Z").await;
        assert_eq!(work.ran().len(), 1);
    }

    #[tokio::test]
    async fn moving_the_time_after_the_run_does_not_run_the_day_again() {
        let (ledger, _dir) = open_ledger(true, Some(r#"{"daily":"2026-10-12"}"#)).await;
        let mut runner = Runner::new(job(
            Rule::daily(hm(9, 30)),
            Delivery::AtLeastOnce,
            12 * HOUR,
        ));
        let work = Work::new(&[]);
        work.round(&mut runner, &ledger, "2026-10-12T07:31:00Z")
            .await;
        assert!(work.ran().is_empty());
    }

    #[tokio::test]
    async fn a_dated_ledger_handles_a_slot_only_on_its_own_date() {
        // Weekly on Monday 07:00; posted Monday 2026-10-26 (the overview up to Sunday).
        let (ledger, _dir) = open_ledger(true, None).await;
        let rule = Arc::new(Mutex::new(Rule::Weekly {
            day: Weekday::Mon,
            at: hm(7, 0),
        }));
        let current = rule.clone();
        let mut runner = Runner::new(
            Job::new(
                "weekly",
                BERLIN,
                Delivery::AtLeastOnce,
                84 * HOUR,
                move || Some(lock(&current).clone()),
            )
            .entry("weekly"),
        );
        let work = Work::new(&[]);
        work.round(&mut runner, &ledger, "2026-10-26T06:00:00Z")
            .await;
        assert_eq!(ledger.recorded("weekly").as_deref(), Some("2026-10-26"));

        // Moved to 09:00 the same day: handled, also for a new process.
        *lock(&rule) = Rule::Weekly {
            day: Weekday::Mon,
            at: hm(9, 0),
        };
        work.round(&mut runner, &ledger, "2026-10-26T08:00:00Z")
            .await;
        let mut fresh = Runner::new(Job::new(
            "weekly",
            BERLIN,
            Delivery::AtLeastOnce,
            84 * HOUR,
            || {
                Some(Rule::Weekly {
                    day: Weekday::Mon,
                    at: hm(9, 0),
                })
            },
        ));
        work.round(&mut fresh, &ledger, "2026-10-26T08:00:00Z")
            .await;
        assert_eq!(work.ran().len(), 1);

        // Moved to Sunday on Tuesday: Sunday 2026-11-01 (same ISO week) is posted, or
        // 11-02..11-07 would get no overview. Sunday 10-25 is within the catch-up window
        // and not its own date's post, so it is caught up at once (an overlap, as the
        // versions before the shared schedule did it).
        *lock(&rule) = Rule::Weekly {
            day: Weekday::Sun,
            at: hm(7, 0),
        };
        let wake = work
            .round(&mut runner, &ledger, "2026-10-27T10:00:00Z")
            .await;
        assert_eq!(wake, Some(utc("2026-10-27T10:00:00Z")));
        assert_eq!(work.ran()[1..], [utc("2026-10-25T06:00:00Z")]);
        assert_eq!(ledger.recorded("weekly").as_deref(), Some("2026-10-25"));
        let wake = work
            .round(&mut runner, &ledger, "2026-10-27T10:00:01Z")
            .await;
        assert_eq!(wake, Some(utc("2026-11-01T06:00:00Z")));
        work.round(&mut runner, &ledger, "2026-11-01T06:00:00Z")
            .await;
        assert_eq!(work.ran()[2..], [utc("2026-11-01T06:00:00Z")]);
        assert_eq!(ledger.recorded("weekly").as_deref(), Some("2026-11-01"));
        work.round(&mut runner, &ledger, "2026-11-01T06:01:00Z")
            .await;
        assert_eq!(work.ran().len(), 3);

        // With a window too short for that catch-up, the process that posted Monday's (same
        // ISO week as Sunday 11-01) still posts on Sunday.
        let (ledger, _dir) = open_ledger(true, None).await;
        *lock(&rule) = Rule::Weekly {
            day: Weekday::Mon,
            at: hm(7, 0),
        };
        let current = rule.clone();
        let mut runner = Runner::new(Job::new(
            "weekly",
            BERLIN,
            Delivery::AtLeastOnce,
            12 * HOUR,
            move || Some(lock(&current).clone()),
        ));
        let work = Work::new(&[]);
        work.round(&mut runner, &ledger, "2026-10-26T06:00:00Z")
            .await;
        *lock(&rule) = Rule::Weekly {
            day: Weekday::Sun,
            at: hm(7, 0),
        };
        work.round(&mut runner, &ledger, "2026-10-27T10:00:00Z")
            .await;
        work.round(&mut runner, &ledger, "2026-11-01T06:00:00Z")
            .await;
        assert_eq!(
            work.ran(),
            [utc("2026-10-26T06:00:00Z"), utc("2026-11-01T06:00:00Z")]
        );
    }

    #[tokio::test]
    async fn a_failed_slot_is_retried_and_recorded_only_when_done() {
        let (ledger, _dir) = open_ledger(false, None).await;
        let mut runner = Runner::new(job(Rule::daily(hm(7, 0)), Delivery::AtLeastOnce, 12 * HOUR));
        let quarter = Duration::from_secs(15 * 60);
        let work = Work::new(&[Outcome::RetryIn(quarter), Outcome::RetryIn(quarter)]);
        work.round(&mut runner, &ledger, "2026-10-12T05:00:00Z")
            .await;
        assert_eq!(ledger.recorded("daily"), None);
        // Not before the retry time.
        let wake = work
            .round(&mut runner, &ledger, "2026-10-12T05:05:00Z")
            .await;
        assert_eq!(wake, Some(utc("2026-10-12T05:15:00Z")));
        assert_eq!(work.ran().len(), 1);
        work.round(&mut runner, &ledger, "2026-10-12T05:15:00Z")
            .await;
        assert_eq!(ledger.recorded("daily"), None);
        work.round(&mut runner, &ledger, "2026-10-12T05:30:00Z")
            .await;
        assert_eq!(ledger.recorded("daily").as_deref(), Some("2026-10-12"));
        assert_eq!(work.ran().len(), 3);
        work.round(&mut runner, &ledger, "2026-10-12T05:45:00Z")
            .await;
        assert_eq!(work.ran().len(), 3);
    }

    #[tokio::test]
    async fn retries_end_with_the_catch_up_window() {
        let (ledger, _dir) = open_ledger(false, None).await;
        let mut runner = Runner::new(job(Rule::daily(hm(7, 0)), Delivery::AtLeastOnce, HOUR));
        let work = Work::new(&[Outcome::RetryIn(2 * HOUR)]);
        work.round(&mut runner, &ledger, "2026-10-12T05:00:00Z")
            .await;
        let wake = work
            .round(&mut runner, &ledger, "2026-10-12T07:00:00Z")
            .await;
        assert_eq!(wake, Some(utc("2026-10-13T05:00:00Z")));
        assert_eq!(work.ran().len(), 1);
        assert_eq!(ledger.recorded("daily"), None);
    }

    #[tokio::test]
    async fn at_most_once_is_recorded_before_the_work_and_never_retried() {
        let (ledger, _dir) = open_ledger(false, None).await;
        let mut runner = Runner::new(job(
            Rule::Daily {
                at: vec![hm(8, 0), hm(20, 0)],
            },
            Delivery::AtMostOnce,
            Duration::from_secs(300),
        ));
        let work = Work::new(&[Outcome::RetryIn(Duration::from_secs(60))]);
        work.round(&mut runner, &ledger, "2026-10-12T06:00:00Z")
            .await;
        assert_eq!(
            ledger.recorded("daily").as_deref(),
            Some("2026-10-12 08:00")
        );
        work.round(&mut runner, &ledger, "2026-10-12T06:02:00Z")
            .await;
        assert_eq!(work.ran().len(), 1);
        // The evening slot is a slot of its own.
        work.round(&mut runner, &ledger, "2026-10-12T18:00:00Z")
            .await;
        assert_eq!(
            ledger.recorded("daily").as_deref(),
            Some("2026-10-12 20:00")
        );
        assert_eq!(work.ran().len(), 2);
    }

    #[tokio::test]
    async fn a_job_that_is_off_waits_for_its_settings() {
        let (ledger, _dir) = open_ledger(false, None).await;
        let mut runner = Runner::new(Job::new("off", BERLIN, Delivery::AtLeastOnce, HOUR, || {
            None
        }));
        let work = Work::new(&[]);
        let wake = work
            .round(&mut runner, &ledger, "2026-10-12T05:00:00Z")
            .await;
        assert_eq!(wake, None);
        assert!(work.ran().is_empty());
    }

    #[tokio::test]
    async fn two_jobs_marking_at_once_both_stay_recorded() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("posted.json");
        let ledger = JsonLedger::open_dated(&path).await.unwrap();
        let rule = Rule::daily(hm(7, 0));
        for day in 1..=28 {
            let slot = rule.slot(BERLIN, local(2026, 2, day, 7, 0));
            let (a, b) = tokio::join!(
                ledger.mark_done("daily", &slot),
                ledger.mark_done("weekly", &slot)
            );
            a.unwrap();
            b.unwrap();
            let reloaded = JsonLedger::open_dated(&path).await.unwrap();
            let expected = slot.key();
            assert_eq!(reloaded.recorded("daily"), Some(expected.clone()));
            assert_eq!(reloaded.recorded("weekly"), Some(expected));
        }
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[tokio::test]
    async fn a_corrupt_ledger_is_moved_aside() {
        let (ledger, dir) = open_ledger(false, Some("{ not json")).await;
        assert_eq!(ledger.recorded("daily"), None);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[tokio::test]
    async fn each_slot_is_reported_for_the_status_file() {
        use crate::supervise::{report, snapshot, Outcome as Round};
        let status = |name: &str| {
            snapshot()
                .into_iter()
                .find(|t| t.name == name)
                .expect("listed")
        };
        let (ledger, _dir) = open_ledger(false, None).await;
        let alive = report("schedule report under test");
        let mut runner = Runner::new(job(Rule::daily(hm(7, 0)), Delivery::AtLeastOnce, 2 * HOUR))
            .report_to(alive.clone());
        let quarter = Duration::from_secs(15 * 60);
        let work = Work::new(&[Outcome::RetryIn(quarter), Outcome::Skipped]);

        // Before the slot: the next due time is today's 07:00 (05:00 UTC), a day expected.
        work.round(&mut runner, &ledger, "2026-10-12T04:00:00Z")
            .await;
        let t = status("schedule report under test");
        assert_eq!(t.expected, Some(Duration::from_secs(86_400)));
        assert_eq!(t.next_due, Some(utc("2026-10-12T05:00:00Z").into()));
        assert_eq!(t.last_outcome, None);

        // Not done: failed, and the slot stays due.
        work.round(&mut runner, &ledger, "2026-10-12T05:00:00Z")
            .await;
        let t = status("schedule report under test");
        assert_eq!(t.last_outcome, Some(Round::Failed));
        assert_eq!(t.consecutive_failures, 1);
        assert_eq!(
            t.last_err_reason.as_deref(),
            Some("slot 2026-10-12 not done; trying again in 900 s")
        );
        assert_eq!(t.next_due, Some(utc("2026-10-12T05:00:00Z").into()));
        work.round(&mut runner, &ledger, "2026-10-12T05:05:00Z")
            .await;
        assert_eq!(
            status("schedule report under test").next_due,
            Some(utc("2026-10-12T05:00:00Z").into()),
            "waiting for the retry"
        );

        // Skipped (nothing to post): idle, healthy; the next due is tomorrow.
        work.round(&mut runner, &ledger, "2026-10-12T05:15:00Z")
            .await;
        work.round(&mut runner, &ledger, "2026-10-12T05:16:00Z")
            .await;
        let t = status("schedule report under test");
        assert_eq!(t.last_outcome, Some(Round::Idle));
        assert_eq!(
            (t.idle_total, t.failed_total, t.consecutive_failures),
            (1, 1, 0)
        );
        assert_eq!(t.next_due, Some(utc("2026-10-13T05:00:00Z").into()));

        // Tomorrow's slot keeps failing past its catch-up window: given up.
        let work = Work::new(&[Outcome::RetryIn(HOUR), Outcome::RetryIn(HOUR)]);
        work.round(&mut runner, &ledger, "2026-10-13T05:00:00Z")
            .await;
        work.round(&mut runner, &ledger, "2026-10-13T06:00:00Z")
            .await;
        work.round(&mut runner, &ledger, "2026-10-13T07:30:00Z")
            .await;
        let t = status("schedule report under test");
        assert_eq!(t.gave_up_total, 1);
        assert_eq!(t.last_outcome, Some(Round::GaveUp));
        assert_eq!(t.next_due, Some(utc("2026-10-14T05:00:00Z").into()));
    }

    #[tokio::test]
    async fn a_job_turned_off_expects_nothing() {
        let (ledger, _dir) = open_ledger(false, None).await;
        let alive = crate::supervise::report("schedule off under test");
        alive.expect_every(HOUR);
        let job = Job::new("off", BERLIN, Delivery::AtLeastOnce, HOUR, || None);
        let mut runner = Runner::new(job).report_to(alive);
        let work = Work::new(&[]);
        assert_eq!(
            work.round(&mut runner, &ledger, "2026-10-12T04:00:00Z")
                .await,
            None
        );
        let t = crate::supervise::snapshot()
            .into_iter()
            .find(|t| t.name == "schedule off under test")
            .unwrap();
        assert_eq!((t.expected, t.next_due), (None, None));
    }

    #[test]
    fn rule_intervals() {
        let day = Duration::from_secs(86_400);
        assert_eq!(Rule::daily(hm(7, 0)).interval(), Some(day));
        assert_eq!(Rule::Daily { at: vec![] }.interval(), None);
        assert_eq!(
            Rule::Weekly {
                day: Weekday::Mon,
                at: hm(7, 0)
            }
            .interval(),
            Some(7 * day)
        );
        assert_eq!(
            Rule::Monthly {
                day: 1,
                at: hm(7, 0)
            }
            .interval(),
            Some(31 * day)
        );
    }

    #[tokio::test]
    async fn run_runs_a_due_slot_right_away() {
        let (ledger, _dir) = open_ledger(false, None).await;
        let now = BERLIN.now().naive_local();
        let rule = Rule::daily(TimeOfDay::new(now.hour(), now.minute()));
        let job = Job::new("now", BERLIN, Delivery::AtLeastOnce, HOUR, move || {
            Some(rule.clone())
        });
        let (sent, mut ran) = tokio::sync::mpsc::unbounded_channel();
        let task = tokio::spawn(run_with(job, ledger.clone(), None, move |slot: Slot| {
            sent.send(slot).unwrap();
            async { Outcome::Done }
        }));
        let slot = tokio::time::timeout(Duration::from_secs(5), ran.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ledger.recorded("now"), Some(slot.key()));
        task.abort();
    }

    // ── Windows, waiting, polls ─────────────────────────────────────────────

    #[tokio::test]
    async fn a_slot_until_its_day_ends_runs_once_however_late_that_day_and_not_the_next() {
        let evening = || {
            Job::new("reminder", BERLIN, Delivery::AtLeastOnce, HOUR, || {
                Some(Rule::daily(hm(18, 0)))
            })
            .until_day_end()
        };
        // Down from before 18:00 until 23:59 (CET): caught up, once.
        let (ledger, _dir) = open_ledger(false, None).await;
        let work = Work::new(&[]);
        let mut runner = Runner::new(evening());
        work.round(&mut runner, &ledger, "2026-11-30T22:59:00Z")
            .await;
        work.round(&mut runner, &ledger, "2026-11-30T22:59:30Z")
            .await;
        assert_eq!(work.ran(), [utc("2026-11-30T17:00:00Z")]);
        // Up again at midnight: that day is over, nothing runs until 18:00.
        let (ledger, _dir) = open_ledger(false, None).await;
        let work = Work::new(&[]);
        let mut runner = Runner::new(evening());
        let wake = work
            .round(&mut runner, &ledger, "2026-11-30T23:00:00Z")
            .await;
        assert!(work.ran().is_empty());
        assert_eq!(wake, Some(utc("2026-12-01T17:00:00Z")));

        // The 25-hour day (back to CET on 2026-10-25): its end is midnight CET, 23:00 UTC.
        let window = Window::DayEnd;
        let slot = Rule::daily(hm(18, 0))
            .latest(BERLIN, utc("2026-10-25T18:00:00Z"))
            .unwrap();
        assert_eq!(slot.at, utc("2026-10-25T17:00:00Z"));
        assert!(window.open(BERLIN, &slot, utc("2026-10-25T22:59:59Z")));
        assert!(!window.open(BERLIN, &slot, utc("2026-10-25T23:00:00Z")));
        // The 23-hour day (to CEST on 2026-03-29): midnight CEST is 22:00 UTC.
        let slot = Rule::daily(hm(18, 0))
            .latest(BERLIN, utc("2026-03-29T17:00:00Z"))
            .unwrap();
        assert_eq!(slot.at, utc("2026-03-29T16:00:00Z"));
        assert!(window.open(BERLIN, &slot, utc("2026-03-29T21:59:59Z")));
        assert!(!window.open(BERLIN, &slot, utc("2026-03-29T22:00:00Z")));
        // Never before its time.
        assert!(!window.open(BERLIN, &slot, utc("2026-03-29T15:59:59Z")));
    }

    #[tokio::test]
    async fn nothing_yet_is_looked_at_again_in_the_window_and_gives_nothing_up() {
        use crate::supervise::{report, snapshot};
        let (ledger, _dir) = open_ledger(false, None).await;
        let alive = report("schedule nothing yet under test");
        let quarter = Duration::from_secs(15 * 60);
        let mut runner = Runner::new(
            Job::new("reminder", BERLIN, Delivery::AtLeastOnce, HOUR, || {
                Some(Rule::daily(hm(18, 0)))
            })
            .until_day_end(),
        )
        .report_to(alive);
        let work = Work::new(&[Outcome::NothingYet(quarter), Outcome::NothingYet(quarter)]);
        work.round(&mut runner, &ledger, "2026-11-30T17:00:00Z")
            .await;
        assert_eq!(ledger.recorded("reminder"), None, "not recorded");
        let wake = work
            .round(&mut runner, &ledger, "2026-11-30T17:05:00Z")
            .await;
        assert_eq!(wake, Some(utc("2026-11-30T17:15:00Z")));
        work.round(&mut runner, &ledger, "2026-11-30T17:15:00Z")
            .await;
        // The day ends with nothing: no failure, nothing given up.
        work.round(&mut runner, &ledger, "2026-11-30T23:00:00Z")
            .await;
        assert_eq!(work.ran().len(), 2);
        let task = snapshot()
            .into_iter()
            .find(|t| t.name == "schedule nothing yet under test")
            .unwrap();
        assert_eq!(
            (task.idle_total, task.failed_total, task.gave_up_total),
            (2, 0, 0)
        );
        // A third look within the window runs and records it.
        let (ledger, _dir) = open_ledger(false, None).await;
        let work = Work::new(&[Outcome::NothingYet(quarter)]);
        let mut runner = Runner::new(
            Job::new("reminder", BERLIN, Delivery::AtLeastOnce, HOUR, || {
                Some(Rule::daily(hm(18, 0)))
            })
            .until_day_end(),
        );
        work.round(&mut runner, &ledger, "2026-11-30T17:00:00Z")
            .await;
        work.round(&mut runner, &ledger, "2026-11-30T17:15:00Z")
            .await;
        work.round(&mut runner, &ledger, "2026-11-30T17:16:00Z")
            .await;
        assert_eq!(work.ran().len(), 2);
        assert_eq!(ledger.recorded("reminder").as_deref(), Some("2026-11-30"));
    }

    /// "Nothing yet" is planned, not late: the status file shows the next slot while such a
    /// slot is looked at again, the round counts as healthy, and the window ending on it is no
    /// give-up and no failure (a day without a collection the next day).
    #[tokio::test]
    async fn a_slot_with_nothing_yet_shows_the_next_slot_and_counts_as_healthy() {
        use crate::supervise::{report, snapshot, Outcome as Round};
        let name = "schedule nothing yet due under test";
        let status = || {
            snapshot()
                .into_iter()
                .find(|t| t.name == name)
                .expect("listed")
        };
        let (ledger, _dir) = open_ledger(false, None).await;
        let quarter = Duration::from_secs(15 * 60);
        let mut runner = Runner::new(
            Job::new("reminder", BERLIN, Delivery::AtLeastOnce, HOUR, || {
                Some(Rule::daily(hm(18, 0)))
            })
            .until_day_end(),
        )
        .report_to(report(name));
        let work = Work::new(&[Outcome::NothingYet(quarter); 3]);
        let tomorrow = Some(utc("2026-12-01T17:00:00Z"));

        // 18:00 (17:00 UTC): nothing yet. Tomorrow's slot shown, looked at again at 18:15.
        work.round(&mut runner, &ledger, "2026-11-30T17:00:00Z")
            .await;
        assert_eq!(runner.due(), tomorrow);
        let t = status();
        assert_eq!(t.next_due, tomorrow.map(Into::into));
        assert_eq!(
            (t.last_outcome, t.consecutive_failures),
            (Some(Round::Idle), 0)
        );
        // Between the looks, and at the next look: still tomorrow's.
        let wake = work
            .round(&mut runner, &ledger, "2026-11-30T17:05:00Z")
            .await;
        assert_eq!(wake, Some(utc("2026-11-30T17:15:00Z")));
        assert_eq!(status().next_due, tomorrow.map(Into::into));
        work.round(&mut runner, &ledger, "2026-11-30T17:15:00Z")
            .await;
        assert_eq!(status().next_due, tomorrow.map(Into::into));
        // A poll sees the same.
        let mut polled = Runner::new(
            Job::new("reminder", BERLIN, Delivery::AtLeastOnce, HOUR, || {
                Some(Rule::daily(hm(18, 0)))
            })
            .until_day_end(),
        );
        let mut nothing = |_: Slot| async { Outcome::NothingYet(SECOND) };
        let (empty, _empty_dir) = open_ledger(false, None).await;
        let poll = polled
            .poll(&empty, utc("2026-11-30T17:00:00Z"), &mut nothing)
            .await;
        assert_eq!(poll.due, tomorrow);

        // The day ends with nothing: no give-up, no failure; tomorrow's still shown.
        work.round(&mut runner, &ledger, "2026-11-30T23:00:00Z")
            .await;
        let t = status();
        assert_eq!(work.ran().len(), 2);
        assert_eq!((t.idle_total, t.failed_total, t.gave_up_total), (2, 0, 0));
        assert_eq!(t.last_outcome, Some(Round::Idle));
        assert_eq!(t.next_due, tomorrow.map(Into::into));
    }

    /// A slot that waits for the bot to be free has not run: it stays due (its window is
    /// minutes; a bot busy past it is stuck, and the alert says so).
    #[tokio::test]
    async fn a_slot_waiting_for_the_bot_stays_due() {
        let (ledger, _dir) = open_ledger(false, None).await;
        let mut runner = Runner::new(
            Job::new("game", BERLIN, Delivery::AtMostOnce, HOUR, || {
                Some(Rule::daily(hm(9, 0)))
            })
            .wait_while(|| true, Duration::from_secs(60)),
        );
        let work = Work::new(&[]);
        work.round(&mut runner, &ledger, "2026-11-30T08:10:00Z")
            .await;
        assert!(work.ran().is_empty());
        assert_eq!(runner.due(), Some(utc("2026-11-30T08:00:00Z")));
    }

    #[tokio::test]
    async fn a_slot_waits_while_the_bot_is_busy_and_runs_once_free_within_its_window() {
        let (ledger, _dir) = open_ledger(false, None).await;
        let busy = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let flag = busy.clone();
        let game = Job::new(
            "game",
            BERLIN,
            Delivery::AtMostOnce,
            5 * 60 * SECOND,
            || Some(Rule::daily(hm(9, 0))),
        )
        .wait_while(
            move || flag.load(std::sync::atomic::Ordering::SeqCst),
            Duration::from_secs(60),
        );
        let mut runner = Runner::new(game);
        let work = Work::new(&[]);
        let wake = work
            .round(&mut runner, &ledger, "2026-11-30T08:00:00Z")
            .await;
        assert_eq!(wake, Some(utc("2026-11-30T08:01:00Z")));
        assert!(work.ran().is_empty());
        assert_eq!(
            ledger.recorded("game"),
            None,
            "a waiting slot is not recorded"
        );
        busy.store(false, std::sync::atomic::Ordering::SeqCst);
        work.round(&mut runner, &ledger, "2026-11-30T08:04:00Z")
            .await;
        assert_eq!(work.ran(), [utc("2026-11-30T08:00:00Z")]);
        // Busy past the window: not run that day at all.
        let (ledger, _dir) = open_ledger(false, None).await;
        busy.store(true, std::sync::atomic::Ordering::SeqCst);
        let flag = busy.clone();
        let mut runner = Runner::new(
            Job::new(
                "game",
                BERLIN,
                Delivery::AtMostOnce,
                5 * 60 * SECOND,
                || Some(Rule::daily(hm(9, 0))),
            )
            .wait_while(
                move || flag.load(std::sync::atomic::Ordering::SeqCst),
                Duration::from_secs(60),
            ),
        );
        let work = Work::new(&[]);
        work.round(&mut runner, &ledger, "2026-11-30T08:00:00Z")
            .await;
        busy.store(false, std::sync::atomic::Ordering::SeqCst);
        let wake = work
            .round(&mut runner, &ledger, "2026-11-30T08:06:00Z")
            .await;
        assert!(work.ran().is_empty());
        assert_eq!(wake, Some(utc("2026-12-01T08:00:00Z")));
    }

    #[tokio::test]
    async fn a_poll_runs_the_due_slot_with_its_data_and_says_what_ran() {
        let (ledger, _dir) = open_ledger(false, None).await;
        let mut runner = Runner::new(
            Job::new("daily report", BERLIN, Delivery::AtLeastOnce, HOUR, || {
                Some(Rule::daily(hm(8, 0)))
            })
            .until_day_end(),
        );
        let snapshot = "disks fine";
        let reports = RefCell::new(Vec::new());
        let mut work = |slot: Slot| {
            reports.borrow_mut().push((slot.key(), snapshot));
            async { Outcome::Done }
        };
        // A poll before the time: nothing, the slot due at 08:00 (07:00 UTC).
        let polled = runner
            .poll(&ledger, utc("2026-11-30T06:58:00Z"), &mut work)
            .await;
        assert_eq!(polled.ran, None);
        assert_eq!(polled.due, Some(utc("2026-11-30T07:00:00Z")));
        // The poll after it (every five minutes) runs it; the next one does not again.
        let polled = runner
            .poll(&ledger, utc("2026-11-30T07:03:00Z"), &mut work)
            .await;
        assert_eq!(
            polled.ran.map(|(slot, outcome)| (slot.key(), outcome)),
            Some(("2026-11-30".to_owned(), Outcome::Done))
        );
        // Due next: tomorrow's, already in the poll that ran it (the status file's next_due).
        assert_eq!(polled.due, Some(utc("2026-12-01T07:00:00Z")));
        let polled = runner
            .poll(&ledger, utc("2026-11-30T07:08:00Z"), &mut work)
            .await;
        assert_eq!(polled.ran, None);
        assert_eq!(polled.due, Some(utc("2026-12-01T07:00:00Z")));
        assert_eq!(*reports.borrow(), [("2026-11-30".to_owned(), "disks fine")]);
        // A bot down over 08:00 sends it at its first poll that day, once (a new process).
        let mut fresh = Runner::new(
            Job::new("daily report", BERLIN, Delivery::AtLeastOnce, HOUR, || {
                Some(Rule::daily(hm(8, 0)))
            })
            .until_day_end(),
        );
        let (ledger, _dir) = open_ledger(false, None).await;
        let polled = fresh
            .poll(&ledger, utc("2026-11-30T21:00:00Z"), &mut work)
            .await;
        assert!(polled.ran.is_some());
        let polled = fresh
            .poll(&ledger, utc("2026-11-30T21:05:00Z"), &mut work)
            .await;
        assert!(polled.ran.is_none());
        let mut again = Runner::new(
            Job::new("daily report", BERLIN, Delivery::AtLeastOnce, HOUR, || {
                Some(Rule::daily(hm(8, 0)))
            })
            .until_day_end(),
        );
        assert!(again
            .poll(&ledger, utc("2026-11-30T21:10:00Z"), &mut work)
            .await
            .ran
            .is_none());
        assert_eq!(reports.borrow().len(), 2);
    }

    // ── One-time slots ───────────────────────────────────────────────────────

    /// A book of one-time slots: (name, when) in memory; taking one can fail.
    #[derive(Default)]
    struct Games {
        entries: Mutex<Vec<(String, Option<DateTime<Utc>>)>>,
        refuse: std::sync::atomic::AtomicBool,
        /// [`Book::until`] for every entry.
        until: Mutex<Option<DateTime<Utc>>>,
    }

    impl Games {
        fn add(&self, name: &str, at: Option<&str>) {
            lock(&self.entries).push((name.to_owned(), at.map(utc)));
        }

        fn left(&self) -> Vec<String> {
            lock(&self.entries).iter().map(|(n, _)| n.clone()).collect()
        }
    }

    impl Book for Games {
        type Entry = (String, Option<DateTime<Utc>>);

        async fn entries(&self) -> Vec<Self::Entry> {
            lock(&self.entries).clone()
        }

        fn at(&self, entry: &Self::Entry) -> Option<DateTime<Utc>> {
            entry.1
        }

        fn until(&self, _entry: &Self::Entry) -> Option<DateTime<Utc>> {
            *lock(&self.until)
        }

        async fn take(&self, entry: &Self::Entry, _now: DateTime<Utc>) -> Result<()> {
            if self.refuse.load(std::sync::atomic::Ordering::SeqCst) {
                anyhow::bail!("disk full");
            }
            lock(&self.entries).retain(|e| e != entry);
            Ok(())
        }
    }

    async fn once_round(
        once: &mut Once,
        games: &Games,
        now: &str,
        ran: &RefCell<Vec<String>>,
    ) -> Option<DateTime<Utc>> {
        let mut work = |(name, _): (String, Option<DateTime<Utc>>)| {
            ran.borrow_mut().push(name);
            async { Outcome::Done }
        };
        once.round(games, utc(now), &mut work).await
    }

    #[tokio::test]
    async fn a_one_time_slot_runs_once_in_its_window_and_a_missed_one_is_dropped() {
        let games = Games::default();
        games.add("afternoon", Some("2026-11-30T13:00:00Z"));
        games.add("morning", Some("2026-11-30T09:00:00Z"));
        games.add("broken", None);
        let ran = RefCell::new(Vec::new());
        let mut once = Once::new("one-time games", 5 * 60 * SECOND);
        // Before: the unreadable one goes, the next wake is the morning game.
        let wake = once_round(&mut once, &games, "2026-11-30T08:00:00Z", &ran).await;
        assert_eq!(wake, Some(utc("2026-11-30T09:00:00Z")));
        assert_eq!(games.left(), ["afternoon", "morning"]);
        // Four minutes late (a restart): it runs, taken off first; not again.
        once_round(&mut once, &games, "2026-11-30T09:04:00Z", &ran).await;
        once_round(&mut once, &games, "2026-11-30T09:04:30Z", &ran).await;
        assert_eq!(*ran.borrow(), ["morning"]);
        assert_eq!(games.left(), ["afternoon"]);
        // The bot was down over the afternoon game: dropped unrun.
        let wake = once_round(&mut once, &games, "2026-11-30T13:06:00Z", &ran).await;
        assert_eq!(wake, None);
        assert_eq!(*ran.borrow(), ["morning"]);
        assert!(games.left().is_empty());
        // One that cannot be taken off the book does not run (it would run again).
        games.add("evening", Some("2026-11-30T18:00:00Z"));
        games
            .refuse
            .store(true, std::sync::atomic::Ordering::SeqCst);
        once_round(&mut once, &games, "2026-11-30T18:00:00Z", &ran).await;
        assert_eq!(*ran.borrow(), ["morning"]);
        games
            .refuse
            .store(false, std::sync::atomic::Ordering::SeqCst);
        once_round(&mut once, &games, "2026-11-30T18:01:00Z", &ran).await;
        assert_eq!(*ran.borrow(), ["morning", "evening"]);
    }

    #[tokio::test]
    async fn a_one_time_slot_past_its_until_is_dropped_however_wide_its_window() {
        let games = Games::default();
        // A follow-up at 20:00, no use from 06:00 the next morning on; the window has no end.
        *lock(&games.until) = Some(utc("2026-12-01T05:00:00Z"));
        let ran = RefCell::new(Vec::new());
        let mut once = Once::new("follow-up", Duration::MAX);
        // Down overnight, up at 06:30: dropped unrun.
        games.add("follow-up", Some("2026-11-30T19:00:00Z"));
        once_round(&mut once, &games, "2026-12-01T05:30:00Z", &ran).await;
        assert!(ran.borrow().is_empty());
        assert!(games.left().is_empty());
        // Up at 05:59: however late, it runs.
        games.add("follow-up", Some("2026-11-30T19:00:00Z"));
        once_round(&mut once, &games, "2026-12-01T04:59:00Z", &ran).await;
        assert_eq!(*ran.borrow(), ["follow-up"]);
        assert!(games.left().is_empty());
    }

    #[tokio::test]
    async fn a_one_time_slot_in_the_dst_gap_runs_at_three_and_in_the_overlap_once() {
        let games = Games::default();
        // 02:30 on 2026-03-29 does not exist in Berlin: 03:00 CEST (01:00 UTC).
        let gap = BERLIN.at(local(2026, 3, 29, 2, 30));
        assert_eq!(gap, utc("2026-03-29T01:00:00Z"));
        lock(&games.entries).push(("gap".to_owned(), Some(gap)));
        // 02:30 on 2026-10-25 is there twice: the first (00:30 UTC).
        let overlap = BERLIN.at(local(2026, 10, 25, 2, 30));
        assert_eq!(overlap, utc("2026-10-25T00:30:00Z"));
        lock(&games.entries).push(("overlap".to_owned(), Some(overlap)));
        let ran = RefCell::new(Vec::new());
        let mut once = Once::new("one-time games", 5 * 60 * SECOND);
        assert_eq!(
            once_round(&mut once, &games, "2026-03-29T00:59:59Z", &ran).await,
            Some(gap)
        );
        once_round(&mut once, &games, "2026-03-29T01:00:00Z", &ran).await;
        once_round(&mut once, &games, "2026-10-25T00:30:00Z", &ran).await;
        // The second 02:30 (01:30 UTC): nothing more.
        once_round(&mut once, &games, "2026-10-25T01:30:00Z", &ran).await;
        assert_eq!(*ran.borrow(), ["gap", "overlap"]);
    }

    // ── Pending deliveries ───────────────────────────────────────────────────

    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    struct Note {
        date: NaiveDate,
        text: String,
    }

    /// A pending note in memory, rooms that refuse it, what was sent and how it settled.
    #[derive(Default)]
    struct Notes {
        stored: Mutex<Option<Pending<Note>>>,
        rooms: Vec<OwnedRoomId>,
        refusing: Mutex<BTreeSet<String>>,
        sent: Mutex<Vec<String>>,
        settled: Mutex<Vec<Settled>>,
    }

    impl Notes {
        fn new(rooms: &[&str]) -> Self {
            Self {
                rooms: rooms
                    .iter()
                    .map(|r| OwnedRoomId::try_from(*r).unwrap())
                    .collect(),
                ..Self::default()
            }
        }
    }

    impl Deliver for Notes {
        type Item = Note;

        async fn pending(&self) -> Option<Pending<Note>> {
            lock(&self.stored).clone()
        }

        fn rooms(&self) -> Vec<OwnedRoomId> {
            self.rooms.clone()
        }

        fn expired(&self, pending: &Pending<Note>, now: DateTime<Utc>) -> bool {
            pending.expired(
                now,
                TimeDelta::hours(12),
                day_end(BERLIN, pending.item.date - TimeDelta::days(1)),
            )
        }

        async fn send(
            &self,
            _pending: &Pending<Note>,
            room: &RoomId,
            _now: DateTime<Utc>,
        ) -> Result<()> {
            if lock(&self.refusing).contains(room.as_str()) {
                anyhow::bail!("away");
            }
            lock(&self.sent).push(room.to_string());
            Ok(())
        }

        async fn settle(&self, pending: Pending<Note>, settled: Settled) {
            lock(&self.settled).push(settled);
            *lock(&self.stored) = (settled == Settled::Waiting).then_some(pending);
        }

        fn describe(&self, pending: &Pending<Note>) -> String {
            format!("note for {}", pending.item.date)
        }
    }

    #[test]
    fn a_pending_post_keeps_its_fields_flat_and_reads_an_older_file() {
        let pending = Pending {
            item: Note {
                date: date(2026, 12, 1),
                text: "bins".to_owned(),
            },
            sent_room_ids: ["!a:x".to_owned()].into(),
            attempt: 2,
            created_at: utc("2026-11-30T17:00:00Z"),
        };
        let json = serde_json::to_value(&pending).unwrap();
        assert_eq!(
            json,
            serde_json::json!({"date": "2026-12-01", "text": "bins", "sent_room_ids": ["!a:x"], "attempt": 2, "created_at": "2026-11-30T17:00:00Z"})
        );
        assert_eq!(
            serde_json::from_value::<Pending<Note>>(json).unwrap(),
            pending
        );
        // Without the progress fields (an older file): nothing sent, a fresh grace period.
        let old: Pending<Note> =
            serde_json::from_str(r#"{"date":"2026-12-01","text":"bins"}"#).unwrap();
        assert!(old.sent_room_ids.is_empty());
        assert_eq!(old.attempt, 0);
        assert!(Utc::now() - old.created_at < TimeDelta::minutes(1));

        assert_eq!(pending.date, date(2026, 12, 1), "reads as its item");
        let rooms = ["!a:x".to_owned(), "!b:x".to_owned()];
        assert_eq!(pending.missing(&rooms), ["!b:x"]);
        assert!(!pending.delivered(&rooms));
        assert!(pending.delivered(&rooms[..1]));
        assert!(!pending.delivered(&[]), "no room: nothing went out");
        let ends = utc("2026-11-30T23:00:00Z");
        assert!(!pending.expired(utc("2026-11-30T22:59:00Z"), TimeDelta::hours(12), ends));
        assert!(pending.expired(ends, TimeDelta::hours(12), ends));
        assert!(pending.expired(utc("2026-11-30T19:01:00Z"), TimeDelta::hours(2), ends));
        assert_eq!(
            (0..8).map(|a| backoff(a).as_secs()).collect::<Vec<_>>(),
            [5, 10, 20, 40, 80, 160, 300, 300]
        );
    }

    #[tokio::test]
    async fn a_pending_post_reaches_each_room_once_across_failures_and_restarts() {
        let notes = Notes::new(&["!a:x", "!b:x"]);
        *lock(&notes.stored) = Some(Pending::new(
            Note {
                date: date(2026, 12, 1),
                text: "bins".to_owned(),
            },
            utc("2026-11-30T17:00:00Z"),
        ));
        lock(&notes.refusing).insert("!b:x".to_owned());
        let mut deliveries = Deliveries::new("reminder");
        let wake = deliveries.round(&notes, utc("2026-11-30T17:00:00Z")).await;
        assert_eq!(wake, Some(utc("2026-11-30T17:00:10Z")), "attempt 1: 10 s");
        assert_eq!(*lock(&notes.sent), ["!a:x"]);
        assert_eq!(lock(&notes.stored).as_ref().unwrap().attempt, 1);
        // A restart: a new process with what was stored sends only where it is missing.
        lock(&notes.refusing).clear();
        let mut restarted = Deliveries::new("reminder");
        assert_eq!(
            restarted.round(&notes, utc("2026-11-30T17:01:00Z")).await,
            None
        );
        assert_eq!(*lock(&notes.sent), ["!a:x", "!b:x"]);
        assert_eq!(
            *lock(&notes.settled),
            [Settled::Waiting, Settled::Delivered]
        );
        assert!(lock(&notes.stored).is_none());
        assert_eq!(
            restarted.round(&notes, utc("2026-11-30T17:02:00Z")).await,
            None
        );
        assert_eq!(lock(&notes.sent).len(), 2);
    }

    #[tokio::test]
    async fn a_pending_post_expires_unsent_rather_than_late_and_says_so() {
        use crate::supervise::{report, snapshot, Outcome as Round};
        let notes = Notes::new(&["!a:x"]);
        lock(&notes.refusing).insert("!a:x".to_owned());
        *lock(&notes.stored) = Some(Pending::new(
            Note {
                date: date(2026, 12, 1),
                text: "bins".to_owned(),
            },
            utc("2026-11-30T17:00:00Z"),
        ));
        let alive = report("schedule deliveries under test");
        let mut deliveries = Deliveries::new("reminder").report_to(alive);
        deliveries.round(&notes, utc("2026-11-30T22:00:00Z")).await;
        // Its day is over (midnight CET): given up, nothing sent.
        assert_eq!(
            deliveries.round(&notes, utc("2026-11-30T23:00:00Z")).await,
            None
        );
        assert!(lock(&notes.sent).is_empty());
        assert_eq!(*lock(&notes.settled), [Settled::Waiting, Settled::Expired]);
        let task = snapshot()
            .into_iter()
            .find(|t| t.name == "schedule deliveries under test")
            .unwrap();
        assert_eq!(
            (task.failed_total, task.gave_up_total),
            (2, 1),
            "a give-up is a failure too"
        );
        assert_eq!(task.last_outcome, Some(Round::GaveUp));
        assert_eq!(
            task.last_err_reason.as_deref(),
            Some("note for 2026-12-01 expired unsent")
        );
        // Nothing pending: an idle round.
        assert_eq!(
            deliveries.round(&notes, utc("2026-11-30T23:01:00Z")).await,
            None
        );
    }

    #[tokio::test]
    async fn a_slot_until_the_next_runs_once_however_late_and_only_the_latest() {
        let collect = || {
            Job::new(
                "collection",
                BERLIN,
                Delivery::AtLeastOnce,
                Duration::ZERO,
                || {
                    Some(Rule::Daily {
                        at: vec![hm(7, 0), hm(16, 0)],
                    })
                },
            )
            .until_next()
        };
        // Down from before 07:00 until 15:00 (CET): the 07:00 slot runs once, eight hours late.
        let (ledger, _dir) = open_ledger(false, None).await;
        let work = Work::new(&[]);
        let mut runner = Runner::new(collect());
        work.round(&mut runner, &ledger, "2026-11-30T14:00:00Z")
            .await;
        let wake = work
            .round(&mut runner, &ledger, "2026-11-30T14:30:00Z")
            .await;
        assert_eq!(work.ran(), [utc("2026-11-30T06:00:00Z")]);
        assert_eq!(wake, Some(utc("2026-11-30T15:00:00Z")));
        // A restart before 16:00 does not run it again (the ledger has it).
        let mut runner = Runner::new(collect());
        work.round(&mut runner, &ledger, "2026-11-30T14:45:00Z")
            .await;
        assert_eq!(work.ran().len(), 1);
        // 16:00 takes its place.
        work.round(&mut runner, &ledger, "2026-11-30T15:00:00Z")
            .await;
        assert_eq!(work.ran()[1], utc("2026-11-30T15:00:00Z"));
        // Down over both slots of a day: only the latest runs, once.
        let (ledger, _dir) = open_ledger(false, None).await;
        let work = Work::new(&[]);
        let mut runner = Runner::new(collect());
        work.round(&mut runner, &ledger, "2026-12-01T20:00:00Z")
            .await;
        work.round(&mut runner, &ledger, "2026-12-01T21:00:00Z")
            .await;
        assert_eq!(work.ran(), [utc("2026-12-01T15:00:00Z")]);
        // Down from 16:00 until the next morning's 06:59: yesterday's 16:00 still runs.
        let (ledger, _dir) = open_ledger(false, None).await;
        let work = Work::new(&[]);
        let mut runner = Runner::new(collect());
        work.round(&mut runner, &ledger, "2026-12-02T05:59:00Z")
            .await;
        assert_eq!(work.ran(), [utc("2026-12-01T15:00:00Z")]);
    }

    #[test]
    fn a_catch_up_within_its_day_ends_at_midnight_or_after_its_hours() {
        let window = Window::ForThatDay(6 * HOUR);
        // Sunday 18:00 (CET, UTC+1): until 23:59, not on Monday at 00:00.
        let evening = Rule::daily(hm(18, 0))
            .latest(BERLIN, utc("2026-12-06T17:00:00Z"))
            .unwrap();
        assert!(!window.open(BERLIN, &evening, utc("2026-12-06T16:59:59Z")));
        assert!(window.open(BERLIN, &evening, utc("2026-12-06T22:59:59Z")));
        assert!(!window.open(BERLIN, &evening, utc("2026-12-06T23:00:00Z")));
        assert!(Window::For(6 * HOUR).open(BERLIN, &evening, utc("2026-12-06T23:00:00Z")));
        // 09:00: six hours, the end included.
        let morning = Rule::daily(hm(9, 0))
            .latest(BERLIN, utc("2026-12-01T08:00:00Z"))
            .unwrap();
        assert!(window.open(BERLIN, &morning, utc("2026-12-01T14:00:00Z")));
        assert!(!window.open(BERLIN, &morning, utc("2026-12-01T14:00:01Z")));
        let job =
            Job::new("check-in", BERLIN, Delivery::AtMostOnce, 6 * HOUR, || None).within_its_day();
        assert_eq!(job.window, window);
    }

    /// A ledger that cannot be read once, then says the slot is done.
    struct Unreadable(std::sync::atomic::AtomicBool);

    impl Ledger for Unreadable {
        async fn is_done(&self, _entry: &str, _slot: &Slot) -> Result<bool> {
            if self.0.swap(false, std::sync::atomic::Ordering::SeqCst) {
                anyhow::bail!("database is locked");
            }
            Ok(true)
        }

        async fn mark_done(&self, _entry: &str, _slot: &Slot) -> Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn a_slot_found_done_after_an_unreadable_ledger_ends_the_failures() {
        let alive = crate::supervise::report("ledger unreadable under test");
        let mut runner = Runner::new(Job::new(
            "overview",
            BERLIN,
            Delivery::AtLeastOnce,
            HOUR,
            || Some(Rule::daily(hm(18, 0))),
        ))
        .report_to(alive.clone());
        let ledger = Unreadable(std::sync::atomic::AtomicBool::new(true));
        let mut work = |_: Slot| async { Outcome::Done };
        runner
            .round(&ledger, utc("2026-11-30T17:00:00Z"), &mut work)
            .await;
        let task = || {
            crate::supervise::snapshot()
                .into_iter()
                .find(|t| t.name == alive.name())
                .unwrap()
        };
        assert_eq!(task().consecutive_failures, 1);
        runner
            .round(&ledger, utc("2026-11-30T17:01:00Z"), &mut work)
            .await;
        assert_eq!(task().consecutive_failures, 0);
        assert_eq!(task().last_outcome, Some(crate::supervise::Outcome::Idle));
        assert_eq!(task().ok_total, 0, "nothing ran");
    }

    /// A ledger that reads what is still to do: `todo` says whether there is.
    struct Todo(std::sync::atomic::AtomicBool);

    impl Ledger for Todo {
        async fn is_done(&self, _entry: &str, _slot: &Slot) -> Result<bool> {
            Ok(!self.0.load(std::sync::atomic::Ordering::SeqCst))
        }

        async fn mark_done(&self, _entry: &str, _slot: &Slot) -> Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn a_slot_found_done_is_looked_at_again_while_its_window_lasts() {
        let mut runner = Runner::new(
            Job::new(
                "reminders",
                BERLIN,
                Delivery::AtLeastOnce,
                Duration::ZERO,
                || Some(Rule::daily(hm(9, 0))),
            )
            .until_day_end()
            .look_again_every(30 * 60 * SECOND),
        );
        let ledger = Todo(std::sync::atomic::AtomicBool::new(false));
        let runs = RefCell::new(0);
        let mut work = |_: Slot| {
            *runs.borrow_mut() += 1;
            ledger.0.store(false, std::sync::atomic::Ordering::SeqCst);
            async { Outcome::Done }
        };
        // 09:00, nothing to do: no run, the next slot shown, looked at again at 09:30
        let wake = runner
            .round(&ledger, utc("2026-12-01T08:00:00Z"), &mut work)
            .await;
        assert_eq!(*runs.borrow(), 0);
        assert_eq!(wake, Some(utc("2026-12-01T08:30:00Z")));
        assert_eq!(runner.due(), Some(utc("2026-12-02T08:00:00Z")));
        // something comes up at 09:10: not asked before 09:30, then run
        ledger.0.store(true, std::sync::atomic::Ordering::SeqCst);
        runner
            .round(&ledger, utc("2026-12-01T08:10:00Z"), &mut work)
            .await;
        assert_eq!(*runs.borrow(), 0);
        let wake = runner
            .round(&ledger, utc("2026-12-01T08:30:00Z"), &mut work)
            .await;
        assert_eq!(*runs.borrow(), 1);
        assert_eq!(wake, Some(utc("2026-12-01T08:30:00Z")), "plans again");
        assert_eq!(runner.due(), Some(utc("2026-12-02T08:00:00Z")));
        // handled: half an hour on nothing more; after the day's end not for that day
        let wake = runner
            .round(&ledger, utc("2026-12-01T08:30:00Z"), &mut work)
            .await;
        assert_eq!(wake, Some(utc("2026-12-01T09:00:00Z")));
        runner
            .round(&ledger, utc("2026-12-01T09:00:00Z"), &mut work)
            .await;
        assert_eq!(*runs.borrow(), 1);
        ledger.0.store(true, std::sync::atomic::Ordering::SeqCst);
        let wake = runner
            .round(&ledger, utc("2026-12-01T23:30:00Z"), &mut work)
            .await;
        assert_eq!(*runs.borrow(), 1);
        assert_eq!(wake, Some(utc("2026-12-02T08:00:00Z")));
    }

    #[tokio::test]
    async fn work_every_six_hours_runs_at_once_then_in_its_rhythm_and_again_after_a_failure() {
        let mut every = Every::new("housekeeping", 6 * HOUR);
        let runs = RefCell::new(0);
        let outcomes = RefCell::new(vec![Outcome::Done, Outcome::RetryIn(60 * SECOND)]);
        let mut work = || {
            *runs.borrow_mut() += 1;
            let outcome = outcomes.borrow_mut().pop().unwrap_or(Outcome::Done);
            async move { outcome }
        };
        // The first round runs it (a start); it failed: again a minute later.
        let next = every.round(utc("2026-11-30T10:00:00Z"), &mut work).await;
        assert_eq!((*runs.borrow(), next), (1, utc("2026-11-30T10:01:00Z")));
        let next = every.round(utc("2026-11-30T10:00:30Z"), &mut work).await;
        assert_eq!((*runs.borrow(), next), (1, utc("2026-11-30T10:01:00Z")));
        // Done: six hours on.
        let next = every.round(utc("2026-11-30T10:01:00Z"), &mut work).await;
        assert_eq!((*runs.borrow(), next), (2, utc("2026-11-30T16:01:00Z")));
        let next = every.round(utc("2026-11-30T16:00:59Z"), &mut work).await;
        assert_eq!((*runs.borrow(), next), (2, utc("2026-11-30T16:01:00Z")));
        let next = every.round(utc("2026-11-30T16:05:00Z"), &mut work).await;
        assert_eq!((*runs.borrow(), next), (3, utc("2026-11-30T22:05:00Z")));
    }

    /// [`Every::run`]: at once, then in its rhythm; the task's kind stays as declared, it
    /// expects a round every `every` and has no due time.
    #[tokio::test]
    async fn work_every_so_often_runs_at_once_then_in_its_rhythm_for_the_bot_s_life() {
        use crate::supervise::{report, snapshot, Kind};
        let name = "every run under test";
        let alive = report(name);
        let runs = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
        let counted = runs.clone();
        let task = tokio::spawn(Every::new(name, Duration::from_millis(300)).run(
            Some(alive.clone()),
            move || {
                counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async { Outcome::Done }
            },
        ));
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 1, "at once");
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(
            runs.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "a rhythm on"
        );
        task.abort();
        let t = snapshot().into_iter().find(|t| t.name == name).unwrap();
        assert_eq!(t.kind, Kind::Reported);
        assert_eq!(t.expected, Some(Duration::from_millis(300)));
        assert_eq!(t.next_due, None);
        assert!(t.last_tick.is_some());
    }

    #[tokio::test]
    async fn drive_notified_runs_a_round_when_woken_not_only_after_its_pause() {
        struct Count(std::sync::Arc<std::sync::atomic::AtomicU32>);
        impl Rounds for Count {
            async fn round(&mut self, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
                self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Some(now + TimeDelta::minutes(1))
            }
        }
        let count = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
        let wake = Arc::new(Notify::new());
        let alive = crate::supervise::report("drive notified under test");
        let task = tokio::spawn(drive_notified(
            Count(count.clone()),
            None,
            Duration::from_secs(60),
            wake.clone(),
        ));
        let rounds = || count.load(std::sync::atomic::Ordering::SeqCst);
        let settle = || tokio::time::sleep(Duration::from_millis(100));
        settle().await;
        assert_eq!(rounds(), 1, "the first round at the start");
        wake.notify_one();
        settle().await;
        assert_eq!(rounds(), 2, "woken: a round at once");
        // Woken twice at once: the first wake's round, then one for the wake kept meanwhile;
        // no more (wakes are kept, not counted).
        wake.notify_one();
        wake.notify_one();
        settle().await;
        assert_eq!(rounds(), 4);
        settle().await;
        assert_eq!(rounds(), 4);
        task.abort();
        // Without an `alive`, a task keeps the kind it was declared with.
        let kind = crate::supervise::snapshot()
            .into_iter()
            .find(|t| t.name == alive.name())
            .unwrap()
            .kind;
        assert_eq!(kind, crate::supervise::Kind::Reported);
    }

    #[tokio::test]
    async fn drive_runs_rounds_until_the_wake_they_return() {
        struct Count(std::sync::Arc<std::sync::atomic::AtomicU32>);
        impl Rounds for Count {
            async fn round(&mut self, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
                self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Some(now + TimeDelta::milliseconds(20))
            }
        }
        let count = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
        let task = tokio::spawn(drive(
            Count(count.clone()),
            None,
            Duration::from_secs(60),
            None,
        ));
        tokio::time::sleep(Duration::from_millis(200)).await;
        task.abort();
        assert!(count.load(std::sync::atomic::Ordering::SeqCst) >= 3);
        assert_eq!(
            earliest([
                None,
                Some(utc("2026-11-30T10:00:00Z")),
                Some(utc("2026-11-30T09:00:00Z"))
            ]),
            Some(utc("2026-11-30T09:00:00Z"))
        );
        assert_eq!(earliest([None, None]), None);
    }

    #[test]
    fn a_post_is_done_unless_a_room_may_still_get_it() {
        let retry = Duration::from_secs(900);
        assert_eq!(outcome_of(2, 0, 0, retry), Outcome::Done);
        assert_eq!(outcome_of(0, 0, 0, retry), Outcome::Done, "no rooms");
        assert_eq!(outcome_of(1, 1, 0, retry), Outcome::RetryIn(retry));
        assert_eq!(
            outcome_of(1, 0, 1, retry),
            Outcome::Done,
            "forbidden in one"
        );
        assert_eq!(
            outcome_of(0, 0, 2, retry),
            Outcome::RetryIn(retry),
            "every send failed"
        );
    }
}
