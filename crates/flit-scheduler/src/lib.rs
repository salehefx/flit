//! Pure, testable scheduling rules for Flit queues.
//!
//! The desktop app drives a `ScheduleEngine` periodically with the current UTC time. The engine
//! emits idempotent commands when a queue's active window opens/closes, when a weekly start-only
//! schedule's time passes, or when a one-time schedule fires. All wall-clock logic uses the
//! configured time zone so DST gaps and repeated hours are handled explicitly and testably.

use std::collections::HashMap;

use chrono::{
    DateTime, Datelike, Duration, LocalResult, NaiveDate, NaiveDateTime, NaiveTime, TimeZone, Utc,
    Weekday,
};
use flit_core::{AfterFinish, ScheduleRecord, ScheduleStart};

pub const POWER_ACTION_COUNTDOWN_SECS: u32 = 30;
const MAX_EVENT_SCAN_DAYS: i64 = 370;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScheduleCommand {
    StartQueue { schedule_id: i64, queue_id: i64 },
    StopQueue { schedule_id: i64, queue_id: i64 },
}

#[derive(Debug, Clone)]
struct ScheduleState {
    prev_window: bool,
    prev_check: DateTime<Utc>,
    once_started: bool,
    once_stopped: bool,
    missed: bool,
}

/// Resolve a local wall-clock datetime in `tz`.
///
/// - Ambiguous (fall-back repeated hour): choose the first occurrence.
/// - Nonexistent (spring-forward gap): advance minute by minute to the first valid local time.
pub fn resolve_local_datetime<Tz: TimeZone>(tz: &Tz, naive: NaiveDateTime) -> DateTime<Tz> {
    match tz.from_local_datetime(&naive) {
        LocalResult::Single(dt) => dt,
        LocalResult::Ambiguous(first, _second) => first,
        LocalResult::None => {
            for minutes in 1..=180 {
                let shifted = naive + Duration::minutes(minutes);
                match tz.from_local_datetime(&shifted) {
                    LocalResult::Single(dt) => return dt,
                    LocalResult::Ambiguous(first, _) => return first,
                    LocalResult::None => {}
                }
            }
            tz.from_utc_datetime(&naive)
        }
    }
}

fn weekday_index(day: Weekday) -> usize {
    day.num_days_from_monday() as usize
}

/// If `start` and `stop` are on the same day, the window ends on the same local date; when the
/// stop time is earlier than or equal to the start time, it ends on the next local date.
fn end_day_offset(start_time: NaiveTime, stop_time: NaiveTime) -> i64 {
    if stop_time <= start_time {
        1
    } else {
        0
    }
}

fn once_bounds<Tz: TimeZone>(
    tz: &Tz,
    date: NaiveDate,
    time: NaiveTime,
    stop_time: Option<NaiveTime>,
) -> (DateTime<Utc>, Option<DateTime<Utc>>) {
    let start_local = resolve_local_datetime(tz, date.and_time(time));
    let start_utc = start_local.with_timezone(&Utc);
    let stop_utc = stop_time.map(|stop| {
        let end_date = date + Duration::days(end_day_offset(time, stop));
        resolve_local_datetime(tz, end_date.and_time(stop)).with_timezone(&Utc)
    });
    (start_utc, stop_utc)
}

fn weekly_window_active<Tz: TimeZone>(
    tz: &Tz,
    days: &[bool; 7],
    start_time: NaiveTime,
    stop_time: NaiveTime,
    now_utc: DateTime<Utc>,
) -> bool {
    let local_now = now_utc.with_timezone(tz);
    let today = local_now.date_naive();
    let offset = end_day_offset(start_time, stop_time);
    for back in 0..=1i64 {
        let Some(start_day) = today.checked_sub_signed(Duration::days(back)) else {
            continue;
        };
        if !days[weekday_index(start_day.weekday())] {
            continue;
        }
        let Some(end_day) = start_day.checked_add_signed(Duration::days(offset)) else {
            continue;
        };
        let start = resolve_local_datetime(tz, start_day.and_time(start_time)).with_timezone(&Utc);
        let end = resolve_local_datetime(tz, end_day.and_time(stop_time)).with_timezone(&Utc);
        if now_utc >= start && now_utc < end {
            return true;
        }
    }
    false
}

/// Does a weekly start-only schedule have an occurrence in `(prev, now]`?
fn weekly_start_occurred<Tz: TimeZone>(
    tz: &Tz,
    days: &[bool; 7],
    time: NaiveTime,
    prev_utc: DateTime<Utc>,
    now_utc: DateTime<Utc>,
) -> bool {
    if now_utc <= prev_utc {
        return false;
    }
    let prev_local = prev_utc.with_timezone(tz);
    let mut day = prev_local.date_naive() - Duration::days(1);
    let last_day = now_utc.with_timezone(tz).date_naive();
    let mut checked = 0i64;
    while day <= last_day && checked <= MAX_EVENT_SCAN_DAYS {
        if days[weekday_index(day.weekday())] {
            let occurrence = resolve_local_datetime(tz, day.and_time(time)).with_timezone(&Utc);
            if occurrence > prev_utc && occurrence <= now_utc {
                return true;
            }
        }
        day += Duration::days(1);
        checked += 1;
    }
    false
}

pub struct ScheduleEngine<Tz: TimeZone> {
    tz: Tz,
    states: HashMap<i64, ScheduleState>,
}

impl<Tz: TimeZone> ScheduleEngine<Tz> {
    pub fn new(tz: Tz) -> Self {
        Self {
            tz,
            states: HashMap::new(),
        }
    }

    /// Forget a schedule's runtime state (call after editing/recreating it).
    pub fn forget(&mut self, schedule_id: i64) {
        self.states.remove(&schedule_id);
    }

    /// Schedule ids whose one-time run was missed while the app was not evaluating ticks.
    pub fn missed_schedule_ids(&self) -> Vec<i64> {
        let mut ids: Vec<i64> = self
            .states
            .iter()
            .filter(|(_, state)| state.missed)
            .map(|(id, _)| *id)
            .collect();
        ids.sort_unstable();
        ids
    }

    /// Evaluate all schedules at `now_utc` and return commands for this tick.
    pub fn tick(
        &mut self,
        now_utc: DateTime<Utc>,
        schedules: &[ScheduleRecord],
    ) -> Vec<ScheduleCommand> {
        let live_ids: std::collections::HashSet<i64> = schedules.iter().map(|s| s.id).collect();
        self.states.retain(|id, _| live_ids.contains(id));

        let mut commands = Vec::new();
        for schedule in schedules {
            if !schedule.enabled {
                // A disabled schedule keeps no active window. If it was previously active, its
                // window naturally ends; re-enabling re-evaluates from scratch.
                self.states.remove(&schedule.id);
                continue;
            }
            if !self.states.contains_key(&schedule.id) {
                let state = self.initial_state(schedule, now_utc, &mut commands);
                self.states.insert(schedule.id, state);
                continue;
            }
            self.advance_state(schedule, now_utc, &mut commands);
        }
        commands
    }

    fn initial_state(
        &self,
        schedule: &ScheduleRecord,
        now_utc: DateTime<Utc>,
        commands: &mut Vec<ScheduleCommand>,
    ) -> ScheduleState {
        match &schedule.start {
            ScheduleStart::Weekly { days, time } => {
                if let Some(stop) = schedule.stop_time {
                    let active = weekly_window_active(&self.tz, days, *time, stop, now_utc);
                    if active {
                        commands.push(ScheduleCommand::StartQueue {
                            schedule_id: schedule.id,
                            queue_id: schedule.queue_id,
                        });
                    }
                    ScheduleState {
                        prev_window: active,
                        prev_check: now_utc,
                        once_started: false,
                        once_stopped: false,
                        missed: false,
                    }
                } else {
                    // Start-only schedules missed while Flit was not running are skipped.
                    ScheduleState {
                        prev_window: false,
                        prev_check: now_utc,
                        once_started: false,
                        once_stopped: false,
                        missed: false,
                    }
                }
            }
            ScheduleStart::Once { date, time } => {
                let (start_utc, _) = once_bounds(&self.tz, *date, *time, schedule.stop_time);
                let missed = now_utc >= start_utc;
                ScheduleState {
                    prev_window: false,
                    prev_check: now_utc,
                    once_started: false,
                    once_stopped: false,
                    missed,
                }
            }
        }
    }

    fn advance_state(
        &mut self,
        schedule: &ScheduleRecord,
        now_utc: DateTime<Utc>,
        commands: &mut Vec<ScheduleCommand>,
    ) {
        let Some(state) = self.states.get_mut(&schedule.id) else {
            return;
        };
        let prev_check = state.prev_check;
        match &schedule.start {
            ScheduleStart::Weekly { days, time } => {
                if let Some(stop) = schedule.stop_time {
                    let active = weekly_window_active(&self.tz, days, *time, stop, now_utc);
                    if active && !state.prev_window {
                        commands.push(ScheduleCommand::StartQueue {
                            schedule_id: schedule.id,
                            queue_id: schedule.queue_id,
                        });
                    } else if state.prev_window && !active {
                        commands.push(ScheduleCommand::StopQueue {
                            schedule_id: schedule.id,
                            queue_id: schedule.queue_id,
                        });
                    }
                    state.prev_window = active;
                } else if weekly_start_occurred(&self.tz, days, *time, prev_check, now_utc) {
                    commands.push(ScheduleCommand::StartQueue {
                        schedule_id: schedule.id,
                        queue_id: schedule.queue_id,
                    });
                }
            }
            ScheduleStart::Once { date, time } => {
                let (start_utc, stop_utc) = once_bounds(&self.tz, *date, *time, schedule.stop_time);
                if !state.once_started && !state.missed && now_utc >= start_utc {
                    if prev_check < start_utc {
                        commands.push(ScheduleCommand::StartQueue {
                            schedule_id: schedule.id,
                            queue_id: schedule.queue_id,
                        });
                        state.once_started = true;
                    } else {
                        state.missed = true;
                    }
                }
                if state.once_started && !state.once_stopped {
                    if let Some(stop_utc) = stop_utc {
                        if now_utc >= stop_utc && prev_check < stop_utc {
                            commands.push(ScheduleCommand::StopQueue {
                                schedule_id: schedule.id,
                                queue_id: schedule.queue_id,
                            });
                            state.once_stopped = true;
                        }
                    }
                }
            }
        }
        state.prev_check = now_utc;
    }
}

/// Validate user-editable schedule fields. `now_local` is the current local wall-clock time.
pub fn validate_schedule(
    schedule: &ScheduleRecord,
    now_local: NaiveDateTime,
) -> Result<(), String> {
    match &schedule.start {
        ScheduleStart::Once { date, time } => {
            let start = date.and_time(*time);
            if start <= now_local {
                return Err("The one-time start is in the past.".into());
            }
            if let Some(stop) = schedule.stop_time {
                if stop == *time {
                    return Err("Stop time must differ from the start time.".into());
                }
                let offset = end_day_offset(*time, stop);
                let end = (*date + Duration::days(offset)).and_time(stop);
                if end <= start {
                    return Err("The stop time must be after the start time.".into());
                }
            }
        }
        ScheduleStart::Weekly { days, time } => {
            if !days.iter().any(|d| *d) {
                return Err("Select at least one day of the week.".into());
            }
            if let Some(stop) = schedule.stop_time {
                if stop == *time {
                    return Err("Stop time must differ from the start time.".into());
                }
            }
        }
    }
    if schedule.queue_id <= 0 {
        return Err("Choose a queue.".into());
    }
    Ok(())
}

/// Power action countdown used when a queue's after-finish action is pending.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActionCountdown {
    pub queue_id: i64,
    pub action: AfterFinish,
    remaining: Duration,
}

impl ActionCountdown {
    /// Returns None when there is no power action to schedule.
    pub fn new(queue_id: i64, action: AfterFinish) -> Option<Self> {
        match action {
            AfterFinish::None => None,
            other => Some(Self {
                queue_id,
                action: other,
                remaining: Duration::seconds(POWER_ACTION_COUNTDOWN_SECS as i64),
            }),
        }
    }

    pub fn remaining_secs(&self) -> u32 {
        self.remaining.num_seconds().max(0) as u32
    }

    /// Advance the countdown; returns true when it reaches zero and the action should run.
    pub fn tick(&mut self, elapsed: Duration) -> bool {
        self.remaining = self.remaining - elapsed;
        self.remaining <= Duration::zero()
    }
}

/// Default policy: if any item failed or was stopped by the user, a scheduled after-finish action
/// is skipped (with a notification) rather than powering the PC off unexpectedly.
pub fn should_run_after_finish(schedule_action: AfterFinish, any_failed: bool) -> bool {
    !matches!(schedule_action, AfterFinish::None) && !any_failed
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;
    use chrono_tz::America::New_York;

    fn utc(y: i32, m: u32, d: u32, h: u32, min: u32, s: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, m, d, h, min, s).unwrap()
    }

    fn schedule(id: i64, start: ScheduleStart, stop_time: Option<NaiveTime>) -> ScheduleRecord {
        ScheduleRecord {
            id,
            queue_id: 10 + id,
            enabled: true,
            start,
            stop_time,
            retries: None,
            after_finish: AfterFinish::None,
        }
    }

    fn hm(h: u32, m: u32) -> NaiveTime {
        NaiveTime::from_hms_opt(h, m, 0).unwrap()
    }

    #[test]
    fn weekly_window_crossing_midnight_starts_and_stops() {
        let mut days = [false; 7];
        days[0] = true; // Monday
        let s = schedule(
            1,
            ScheduleStart::Weekly {
                days,
                time: hm(23, 0),
            },
            Some(hm(6, 0)),
        );
        let mut engine = ScheduleEngine::new(Utc);
        // Monday 2026-12-14 22:59 UTC: before the window.
        let cmds = engine.tick(utc(2026, 12, 14, 22, 59, 0), std::slice::from_ref(&s));
        assert!(cmds.is_empty());
        // Monday 23:00: window opens.
        let cmds = engine.tick(utc(2026, 12, 14, 23, 0, 0), std::slice::from_ref(&s));
        assert_eq!(
            cmds,
            vec![ScheduleCommand::StartQueue {
                schedule_id: 1,
                queue_id: 11
            }]
        );
        // Tuesday 05:59: still active, no command.
        let cmds = engine.tick(utc(2026, 12, 15, 5, 59, 0), std::slice::from_ref(&s));
        assert!(cmds.is_empty());
        // Tuesday 06:00: window closes.
        let cmds = engine.tick(utc(2026, 12, 15, 6, 0, 0), std::slice::from_ref(&s));
        assert_eq!(
            cmds,
            vec![ScheduleCommand::StopQueue {
                schedule_id: 1,
                queue_id: 11
            }]
        );
        // Tuesday 06:01: stays quiet.
        let cmds = engine.tick(utc(2026, 12, 15, 6, 1, 0), std::slice::from_ref(&s));
        assert!(cmds.is_empty());
    }

    #[test]
    fn app_started_inside_window_starts_queue_immediately() {
        let mut days = [false; 7];
        days[1] = true; // Tuesday
        let s = schedule(
            2,
            ScheduleStart::Weekly {
                days,
                time: hm(1, 0),
            },
            Some(hm(6, 0)),
        );
        let mut engine = ScheduleEngine::new(Utc);
        let cmds = engine.tick(utc(2026, 12, 15, 3, 0, 0), std::slice::from_ref(&s));
        assert_eq!(
            cmds,
            vec![ScheduleCommand::StartQueue {
                schedule_id: 2,
                queue_id: 12
            }]
        );
    }

    #[test]
    fn weekly_start_only_fires_when_time_passes_but_not_on_first_sight() {
        let mut days = [false; 7];
        days[0] = true; // Monday
        let s = schedule(
            3,
            ScheduleStart::Weekly {
                days,
                time: hm(12, 0),
            },
            None,
        );
        let mut engine = ScheduleEngine::new(Utc);
        // First evaluation after the time already passed: skipped (missed while closed).
        let cmds = engine.tick(utc(2026, 12, 14, 13, 0, 0), std::slice::from_ref(&s));
        assert!(cmds.is_empty());
        // Before next Monday's noon: nothing.
        let cmds = engine.tick(utc(2026, 12, 21, 11, 59, 0), std::slice::from_ref(&s));
        assert!(cmds.is_empty());
        // Crossing noon: start.
        let cmds = engine.tick(utc(2026, 12, 21, 12, 0, 1), std::slice::from_ref(&s));
        assert_eq!(
            cmds,
            vec![ScheduleCommand::StartQueue {
                schedule_id: 3,
                queue_id: 13
            }]
        );
        // Same tick again: no duplicate start.
        let cmds = engine.tick(utc(2026, 12, 21, 12, 0, 2), std::slice::from_ref(&s));
        assert!(cmds.is_empty());
    }

    #[test]
    fn once_schedule_fires_then_stops_and_missed_once_is_not_run() {
        let start = ScheduleStart::Once {
            date: NaiveDate::from_ymd_opt(2026, 12, 17).unwrap(),
            time: hm(2, 30),
        };
        let s = schedule(4, start.clone(), Some(hm(4, 0)));
        let mut engine = ScheduleEngine::new(Utc);
        assert!(engine
            .tick(utc(2026, 12, 17, 2, 29, 0), std::slice::from_ref(&s))
            .is_empty());
        let cmds = engine.tick(utc(2026, 12, 17, 2, 30, 0), std::slice::from_ref(&s));
        assert_eq!(
            cmds,
            vec![ScheduleCommand::StartQueue {
                schedule_id: 4,
                queue_id: 14
            }]
        );
        let cmds = engine.tick(utc(2026, 12, 17, 3, 59, 0), std::slice::from_ref(&s));
        assert!(cmds.is_empty());
        let cmds = engine.tick(utc(2026, 12, 17, 4, 0, 0), std::slice::from_ref(&s));
        assert_eq!(
            cmds,
            vec![ScheduleCommand::StopQueue {
                schedule_id: 4,
                queue_id: 14
            }]
        );
        assert!(engine.missed_schedule_ids().is_empty());

        // A new engine seeing a once schedule after its start marks it missed and does not run it.
        let mut fresh = ScheduleEngine::new(Utc);
        let cmds = fresh.tick(utc(2026, 12, 17, 3, 0, 0), std::slice::from_ref(&s));
        assert!(cmds.is_empty());
        assert_eq!(fresh.missed_schedule_ids(), vec![4]);
    }

    #[test]
    fn dst_spring_forward_gap_resolves_to_first_valid_time() {
        let tz = New_York;
        // 2026-03-08 02:30 does not exist in New York; clocks jump 02:00 -> 03:00.
        let local = NaiveDate::from_ymd_opt(2026, 3, 8)
            .unwrap()
            .and_hms_opt(2, 30, 0)
            .unwrap();
        let resolved = resolve_local_datetime(&tz, local).with_timezone(&Utc);
        // 03:00 EDT == 07:00 UTC.
        assert_eq!(resolved, utc(2026, 3, 8, 7, 0, 0));

        let days = [true; 7];
        let s = schedule(
            5,
            ScheduleStart::Weekly {
                days,
                time: hm(2, 30),
            },
            Some(hm(3, 30)),
        );
        let mut engine = ScheduleEngine::new(tz);
        // 06:59 UTC == 01:59 EST: before the window.
        assert!(engine
            .tick(utc(2026, 3, 8, 6, 59, 0), std::slice::from_ref(&s))
            .is_empty());
        // 07:00 UTC == 03:00 EDT: start fires.
        let cmds = engine.tick(utc(2026, 3, 8, 7, 0, 0), std::slice::from_ref(&s));
        assert_eq!(
            cmds,
            vec![ScheduleCommand::StartQueue {
                schedule_id: 5,
                queue_id: 15
            }]
        );
        // 07:30 UTC == 03:30 EDT: stop fires.
        let cmds = engine.tick(utc(2026, 3, 8, 7, 30, 0), std::slice::from_ref(&s));
        assert_eq!(
            cmds,
            vec![ScheduleCommand::StopQueue {
                schedule_id: 5,
                queue_id: 15
            }]
        );
    }

    #[test]
    fn dst_fall_back_repeated_hour_uses_first_occurrence() {
        let tz = New_York;
        // 2026-11-01 01:30 happens twice: 05:30 UTC (EDT) and 06:30 UTC (EST).
        let local = NaiveDate::from_ymd_opt(2026, 11, 1)
            .unwrap()
            .and_hms_opt(1, 30, 0)
            .unwrap();
        let resolved = resolve_local_datetime(&tz, local).with_timezone(&Utc);
        assert_eq!(resolved, utc(2026, 11, 1, 5, 30, 0));

        let mut days = [false; 7];
        days[chrono::Weekday::Sun.num_days_from_monday() as usize] = true;
        let s = schedule(
            6,
            ScheduleStart::Weekly {
                days,
                time: hm(1, 30),
            },
            None,
        );
        let mut engine = ScheduleEngine::new(tz);
        // First sight at 05:00 UTC (01:00 EDT): before the first occurrence.
        assert!(engine
            .tick(utc(2026, 11, 1, 5, 0, 0), std::slice::from_ref(&s))
            .is_empty());
        // 05:31 UTC crosses the first 01:30 (EDT): fires once.
        let cmds = engine.tick(utc(2026, 11, 1, 5, 31, 0), std::slice::from_ref(&s));
        assert_eq!(
            cmds,
            vec![ScheduleCommand::StartQueue {
                schedule_id: 6,
                queue_id: 16
            }]
        );
        // 06:31 UTC is the second 01:30 (EST); it must not fire again.
        assert!(engine
            .tick(utc(2026, 11, 1, 6, 31, 0), std::slice::from_ref(&s))
            .is_empty());
    }

    #[test]
    fn validation_rejects_obvious_mistakes() {
        let now = NaiveDate::from_ymd_opt(2026, 12, 16)
            .unwrap()
            .and_hms_opt(12, 0, 0)
            .unwrap();
        let mut s = schedule(
            7,
            ScheduleStart::Weekly {
                days: [false; 7],
                time: hm(10, 0),
            },
            None,
        );
        assert!(validate_schedule(&s, now).is_err());
        s.start = ScheduleStart::Weekly {
            days: [true; 7],
            time: hm(10, 0),
        };
        assert!(validate_schedule(&s, now).is_ok());
        s.stop_time = Some(hm(10, 0));
        assert!(validate_schedule(&s, now).is_err());
        s.start = ScheduleStart::Once {
            date: NaiveDate::from_ymd_opt(2026, 12, 16).unwrap(),
            time: hm(9, 0),
        };
        s.stop_time = None;
        assert!(validate_schedule(&s, now).is_err());
    }

    #[test]
    fn countdown_and_failure_policy() {
        assert!(ActionCountdown::new(1, AfterFinish::None).is_none());
        let mut c = ActionCountdown::new(1, AfterFinish::Shutdown).unwrap();
        assert_eq!(c.remaining_secs(), 30);
        assert!(!c.tick(Duration::seconds(29)));
        assert_eq!(c.remaining_secs(), 1);
        assert!(c.tick(Duration::seconds(1)));
        assert!(should_run_after_finish(AfterFinish::Sleep, false));
        assert!(!should_run_after_finish(AfterFinish::Sleep, true));
        assert!(!should_run_after_finish(AfterFinish::None, false));
    }
}
