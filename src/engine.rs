//! Core Engine: schedule compilation, DST-safe resolver, timeline builder, and reconciler.

use crate::model::{
    Config, RuntimeState, Settings, Status, SteamInfo, Weekday, MAX_POLL_INTERVAL_SECS,
    MAX_STEAM_READY_DELAY_SECS, MIN_POLL_INTERVAL_SECS,
};
use chrono::{Datelike, Days, NaiveDateTime, NaiveTime, Timelike};
use std::collections::{BTreeMap, BTreeSet};
use thiserror::Error;

pub const MINUTES_PER_DAY: u16 = 1440;

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ValidationError {
    #[error("poll_interval_secs ({value}) must be between {MIN_POLL_INTERVAL_SECS} and {MAX_POLL_INTERVAL_SECS}")]
    InvalidPollInterval { value: u64 },

    #[error("steam_ready_delay_secs ({value}) must be between 0 and {MAX_STEAM_READY_DELAY_SECS}")]
    InvalidSteamReadyDelay { value: u64 },

    #[error("rule #{rule_index}: invalid 24h time '{value}' (expected HH:MM)")]
    InvalidTime { rule_index: usize, value: String },

    #[error("rule #{rule_index}: at least one weekday must be selected")]
    EmptyDays { rule_index: usize },

    #[error("rule #{rule_index}: duplicate weekday '{day}'")]
    DuplicateDayInRule { rule_index: usize, day: Weekday },

    #[error(
        "collision on {day} at {at} between rule #{first_rule_index} and rule #{second_rule_index}"
    )]
    TransitionCollision {
        day: Weekday,
        at: String,
        first_rule_index: usize,
        second_rule_index: usize,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WeeklyTransition {
    pub day: Weekday,
    pub minute_of_day: u16,
    pub status: Status,
}

impl WeeklyTransition {
    /// Minute offset from Monday 00:00 (`0..=10079`).
    pub const fn week_minute(self) -> u16 {
        (self.day.index() as u16) * MINUTES_PER_DAY + self.minute_of_day
    }

    pub const fn hour(self) -> u32 {
        (self.minute_of_day / 60) as u32
    }

    pub const fn minute(self) -> u32 {
        (self.minute_of_day % 60) as u32
    }

    pub fn naive_time(self) -> NaiveTime {
        NaiveTime::from_hms_opt(self.hour(), self.minute(), 0)
            .expect("validated transition hour and minute")
    }

    pub fn format_hh_mm(self) -> String {
        format!("{:02}:{:02}", self.hour(), self.minute())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveTransition {
    pub occurrence_key: String,
    pub status: Status,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NextTransition {
    pub occurrence: NaiveDateTime,
    pub occurrence_key: String,
    pub status: Status,
    pub transition: WeeklyTransition,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimelineSegment {
    pub start_minute: u16,
    pub end_minute: u16,
    pub status: Status,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SkipReason {
    Paused,
    TransitionSkipped,
    NoActiveRule,
    ManualStatus,
    SteamNotRunning,
    SteamWebHelperNotRunning,
    SteamWarmingUp {
        elapsed_secs: u64,
        required_secs: u64,
    },
    AlreadyApplied,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReconcileDecision {
    Skip(SkipReason),
    Apply {
        steam_pid: u32,
        occurrence_key: String,
        status: Status,
        uri: &'static str,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CompiledSchedule {
    transitions: Vec<WeeklyTransition>,
}

impl CompiledSchedule {
    pub fn transitions(&self) -> &[WeeklyTransition] {
        &self.transitions
    }

    /// Resolves the active transition for local wall-clock time `now` using pure calendar
    /// arithmetic so DST 23h/25h days cannot skew the occurrence timestamp.
    pub fn resolve_active(&self, now: NaiveDateTime) -> Option<ActiveTransition> {
        if self.transitions.is_empty() {
            return None;
        }

        let now_day = Weekday::from_chrono(now.weekday());
        let now_min_of_day = (now.hour() * 60 + now.minute()) as u16;
        let now_week_min = (now_day.index() as u16) * MINUTES_PER_DAY + now_min_of_day;

        let idx = self
            .transitions
            .partition_point(|t| t.week_minute() <= now_week_min);

        let transition = if idx == 0 {
            *self.transitions.last()?
        } else {
            self.transitions[idx - 1]
        };

        let mut days_back =
            (now_day.index() as i32 - transition.day.index() as i32).rem_euclid(7) as u64;
        if days_back == 0 && now_min_of_day < transition.minute_of_day {
            days_back = 7;
        }

        let occurrence_date = now
            .date()
            .checked_sub_days(Days::new(days_back))
            .expect("valid calendar date subtraction");
        let occurrence = NaiveDateTime::new(occurrence_date, transition.naive_time());
        let occurrence_key = format_occurrence_key(occurrence);

        Some(ActiveTransition {
            occurrence_key,
            status: transition.status,
        })
    }

    /// Resolves the next upcoming transition strictly after `now` (at minute granularity).
    pub fn resolve_next(&self, now: NaiveDateTime) -> Option<NextTransition> {
        self.resolve_next_matching(now, |_| true)
    }

    /// Resolves the next upcoming non-`Manual` transition strictly after `now` (at minute
    /// granularity). Returns `None` if no enabled actionable rules exist.
    pub fn resolve_next_actionable(&self, now: NaiveDateTime) -> Option<NextTransition> {
        self.resolve_next_matching(now, |t| t.status != Status::Manual)
    }

    fn resolve_next_matching<F>(&self, now: NaiveDateTime, predicate: F) -> Option<NextTransition>
    where
        F: Fn(WeeklyTransition) -> bool,
    {
        if self.transitions.is_empty() {
            return None;
        }

        let now_day = Weekday::from_chrono(now.weekday());
        let now_min_of_day = (now.hour() * 60 + now.minute()) as u16;
        let now_week_min = (now_day.index() as u16) * MINUTES_PER_DAY + now_min_of_day;

        let start_idx = self
            .transitions
            .partition_point(|t| t.week_minute() <= now_week_min);

        let transition = self.transitions[start_idx..]
            .iter()
            .chain(self.transitions[..start_idx].iter())
            .copied()
            .find(|&t| predicate(t))?;

        let mut days_ahead =
            (transition.day.index() as i32 - now_day.index() as i32).rem_euclid(7) as u64;
        if days_ahead == 0 && transition.minute_of_day <= now_min_of_day {
            days_ahead = 7;
        }

        let occurrence_date = now
            .date()
            .checked_add_days(Days::new(days_ahead))
            .expect("valid calendar date addition");
        let occurrence = NaiveDateTime::new(occurrence_date, transition.naive_time());
        let occurrence_key = format_occurrence_key(occurrence);

        Some(NextTransition {
            occurrence,
            occurrence_key,
            status: transition.status,
            transition,
        })
    }

    /// Builds 7 contiguous 24-hour segment lists (`Mon`..`Sun`, covering `0..1440`) for UI rendering.
    /// If no enabled rules exist, every day renders as a single `Manual` segment.
    pub fn build_weekly_timeline(&self) -> [Vec<TimelineSegment>; 7] {
        if self.transitions.is_empty() {
            return std::array::from_fn(|_| {
                vec![TimelineSegment {
                    start_minute: 0,
                    end_minute: MINUTES_PER_DAY,
                    status: Status::Manual,
                }]
            });
        }

        std::array::from_fn(|day_idx| {
            let day = Weekday::ALL[day_idx];
            let day_start_week_min = (day_idx as u16) * MINUTES_PER_DAY;

            let start_idx = self
                .transitions
                .partition_point(|t| t.week_minute() <= day_start_week_min);
            let mut current_status = if start_idx == 0 {
                self.transitions
                    .last()
                    .expect("non-empty transitions")
                    .status
            } else {
                self.transitions[start_idx - 1].status
            };

            let mut segments = Vec::new();
            let mut cursor: u16 = 0;

            for t in self
                .transitions
                .iter()
                .filter(|t| t.day == day && t.minute_of_day > 0)
            {
                segments.push(TimelineSegment {
                    start_minute: cursor,
                    end_minute: t.minute_of_day,
                    status: current_status,
                });
                cursor = t.minute_of_day;
                current_status = t.status;
            }

            segments.push(TimelineSegment {
                start_minute: cursor,
                end_minute: MINUTES_PER_DAY,
                status: current_status,
            });

            segments
        })
    }
}

/// Validates the entire configuration and compiles enabled rules into a sorted weekly schedule.
pub fn validate_and_compile(config: &Config) -> Result<CompiledSchedule, Vec<ValidationError>> {
    let mut errors = Vec::new();

    if !(MIN_POLL_INTERVAL_SECS..=MAX_POLL_INTERVAL_SECS)
        .contains(&config.settings.poll_interval_secs)
    {
        errors.push(ValidationError::InvalidPollInterval {
            value: config.settings.poll_interval_secs,
        });
    }

    if config.settings.steam_ready_delay_secs > MAX_STEAM_READY_DELAY_SECS {
        errors.push(ValidationError::InvalidSteamReadyDelay {
            value: config.settings.steam_ready_delay_secs,
        });
    }

    // Track enabled transitions by (Weekday, minute_of_day) -> rule_index to catch collisions.
    let mut seen_enabled: BTreeMap<(Weekday, u16), usize> = BTreeMap::new();
    let mut transitions = Vec::new();

    for (rule_index, rule) in config.rules.iter().enumerate() {
        let parsed_minute = parse_hh_mm(&rule.at);
        if parsed_minute.is_none() {
            errors.push(ValidationError::InvalidTime {
                rule_index,
                value: rule.at.clone(),
            });
        }

        if rule.days.is_empty() {
            errors.push(ValidationError::EmptyDays { rule_index });
        }

        let mut seen_days_in_rule = BTreeSet::new();
        for &day in &rule.days {
            if !seen_days_in_rule.insert(day) {
                errors.push(ValidationError::DuplicateDayInRule { rule_index, day });
                continue;
            }

            if rule.enabled {
                if let Some(minute_of_day) = parsed_minute {
                    if let Some(&first_rule_index) = seen_enabled.get(&(day, minute_of_day)) {
                        errors.push(ValidationError::TransitionCollision {
                            day,
                            at: rule.at.clone(),
                            first_rule_index,
                            second_rule_index: rule_index,
                        });
                    } else {
                        seen_enabled.insert((day, minute_of_day), rule_index);
                        transitions.push(WeeklyTransition {
                            day,
                            minute_of_day,
                            status: rule.status,
                        });
                    }
                }
            }
        }
    }

    if !errors.is_empty() {
        return Err(errors);
    }

    transitions.sort_by_key(|t| t.week_minute());
    Ok(CompiledSchedule { transitions })
}

/// Evaluates whether the daemon should dispatch a Steam status URI on this tick.
/// When `force` is `true`, pause state, skipped transitions, and saved-state deduplication are bypassed.
pub fn reconcile(
    now: NaiveDateTime,
    schedule: &CompiledSchedule,
    settings: &Settings,
    state: &RuntimeState,
    steam: Option<SteamInfo>,
    force: bool,
) -> ReconcileDecision {
    if !force && state.is_paused(now) {
        return ReconcileDecision::Skip(SkipReason::Paused);
    }

    let Some(active) = schedule.resolve_active(now) else {
        return ReconcileDecision::Skip(SkipReason::NoActiveRule);
    };

    let Some(uri) = active.status.steam_uri() else {
        return ReconcileDecision::Skip(SkipReason::ManualStatus);
    };

    if !force && state.is_occurrence_skipped(&active.occurrence_key) {
        return ReconcileDecision::Skip(SkipReason::TransitionSkipped);
    }

    let Some(steam) = steam else {
        return ReconcileDecision::Skip(SkipReason::SteamNotRunning);
    };

    let Some(uptime) = steam.webhelper_uptime_secs else {
        return ReconcileDecision::Skip(SkipReason::SteamWebHelperNotRunning);
    };

    if uptime < settings.steam_ready_delay_secs {
        return ReconcileDecision::Skip(SkipReason::SteamWarmingUp {
            elapsed_secs: uptime,
            required_secs: settings.steam_ready_delay_secs,
        });
    }

    if !force
        && state.last_steam_pid == Some(steam.pid)
        && state.last_applied_occurrence.as_deref() == Some(active.occurrence_key.as_str())
        && state.last_applied_status == Some(active.status)
    {
        return ReconcileDecision::Skip(SkipReason::AlreadyApplied);
    }

    ReconcileDecision::Apply {
        steam_pid: steam.pid,
        occurrence_key: active.occurrence_key,
        status: active.status,
        uri,
    }
}

/// Parses 24-hour `H:MM` or `HH:MM` format (`0:00`..=`23:59`) into minutes since midnight.
pub fn parse_hh_mm(input: &str) -> Option<u16> {
    let trimmed = input.trim();
    let (h_str, m_str) = trimmed.split_once(':')?;
    if !(1..=2).contains(&h_str.len()) || m_str.len() != 2 {
        return None;
    }
    if !h_str.bytes().all(|b| b.is_ascii_digit()) || !m_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }

    let hour: u16 = h_str.parse().ok()?;
    let minute: u16 = m_str.parse().ok()?;
    if hour > 23 || minute > 59 {
        return None;
    }

    Some(hour * 60 + minute)
}

fn format_occurrence_key(dt: NaiveDateTime) -> String {
    dt.format("%Y-%m-%dT%H:%M").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Rule;
    use chrono::NaiveDate;

    fn dt(y: i32, m: u32, d: u32, h: u32, min: u32) -> NaiveDateTime {
        NaiveDate::from_ymd_opt(y, m, d)
            .unwrap()
            .and_hms_opt(h, min, 0)
            .unwrap()
    }

    fn workday_schedule_config() -> Config {
        Config {
            rules: vec![
                Rule {
                    enabled: true,
                    at: "03:00".to_string(),
                    status: Status::Invisible,
                    days: Weekday::WORKDAYS.to_vec(),
                },
                Rule {
                    enabled: true,
                    at: "17:00".to_string(),
                    status: Status::Online,
                    days: Weekday::WORKDAYS.to_vec(),
                },
            ],
            ..Config::default()
        }
    }

    #[test]
    fn parses_valid_and_rejects_invalid_hh_mm() {
        assert_eq!(parse_hh_mm("00:00"), Some(0));
        assert_eq!(parse_hh_mm("03:00"), Some(180));
        assert_eq!(parse_hh_mm("3:00"), Some(180));
        assert_eq!(parse_hh_mm("17:45"), Some(1065));
        assert_eq!(parse_hh_mm("23:59"), Some(1439));

        assert_eq!(parse_hh_mm("24:00"), None);
        assert_eq!(parse_hh_mm("12:60"), None);
        assert_eq!(parse_hh_mm("03:5"), None);
        assert_eq!(parse_hh_mm("03:00:00"), None);
        assert_eq!(parse_hh_mm("ab:cd"), None);
    }

    #[test]
    fn detects_validation_errors_and_collisions() {
        let cfg = Config {
            settings: Settings {
                poll_interval_secs: 2,
                steam_ready_delay_secs: 999,
            },
            rules: vec![
                Rule {
                    enabled: true,
                    at: "03:00".to_string(),
                    status: Status::Invisible,
                    days: vec![Weekday::Mon, Weekday::Mon],
                },
                Rule {
                    enabled: true,
                    at: "03:00".to_string(),
                    status: Status::Online,
                    days: vec![Weekday::Mon],
                },
                Rule {
                    enabled: false,
                    at: "99:99".to_string(),
                    status: Status::Away,
                    days: vec![],
                },
            ],
            ..Config::default()
        };

        let errs = validate_and_compile(&cfg).unwrap_err();
        assert!(errs
            .iter()
            .any(|e| matches!(e, ValidationError::InvalidPollInterval { value: 2 })));
        assert!(errs
            .iter()
            .any(|e| matches!(e, ValidationError::InvalidSteamReadyDelay { value: 999 })));
        assert!(errs.iter().any(|e| matches!(
            e,
            ValidationError::DuplicateDayInRule {
                rule_index: 0,
                day: Weekday::Mon
            }
        )));
        assert!(errs.iter().any(|e| matches!(
            e,
            ValidationError::TransitionCollision {
                day: Weekday::Mon,
                first_rule_index: 0,
                second_rule_index: 1,
                ..
            }
        )));
        assert!(errs
            .iter()
            .any(|e| matches!(e, ValidationError::InvalidTime { rule_index: 2, .. })));
        assert!(errs
            .iter()
            .any(|e| matches!(e, ValidationError::EmptyDays { rule_index: 2 })));
    }

    #[test]
    fn disabled_rule_does_not_collide_with_enabled_rule() {
        let cfg = Config {
            rules: vec![
                Rule {
                    enabled: true,
                    at: "03:00".to_string(),
                    status: Status::Invisible,
                    days: vec![Weekday::Mon],
                },
                Rule {
                    enabled: false,
                    at: "03:00".to_string(),
                    status: Status::Online,
                    days: vec![Weekday::Mon],
                },
            ],
            ..Config::default()
        };

        let compiled = validate_and_compile(&cfg).unwrap();
        assert_eq!(compiled.transitions().len(), 1);
        assert_eq!(compiled.transitions()[0].status, Status::Invisible);
    }

    #[test]
    fn resolves_midnight_and_weekend_wrap_correctly() {
        let schedule = validate_and_compile(&workday_schedule_config()).unwrap();

        // Thursday 2026-12-03 11:00 -> Thursday 03:00 Invisible
        let active = schedule.resolve_active(dt(2026, 12, 3, 11, 0)).unwrap();
        assert_eq!(active.status, Status::Invisible);
        assert_eq!(active.occurrence_key, "2026-12-03T03:00");

        // Thursday 2026-12-03 01:30 -> Wednesday 17:00 Online (crosses midnight)
        let active = schedule.resolve_active(dt(2026, 12, 3, 1, 30)).unwrap();
        assert_eq!(active.status, Status::Online);
        assert_eq!(active.occurrence_key, "2026-12-02T17:00");

        // Sunday 2026-12-06 14:00 -> Friday 17:00 Online (carries through weekend)
        let active = schedule.resolve_active(dt(2026, 12, 6, 14, 0)).unwrap();
        assert_eq!(active.status, Status::Online);
        assert_eq!(active.occurrence_key, "2026-12-04T17:00");

        // Monday 2026-12-07 02:59 -> Previous Friday 17:00 Online (wraps across week boundary)
        let active = schedule.resolve_active(dt(2026, 12, 7, 2, 59)).unwrap();
        assert_eq!(active.status, Status::Online);
        assert_eq!(active.occurrence_key, "2026-12-04T17:00");

        // Monday 2026-12-07 03:00 -> Exact boundary activates Monday 03:00 Invisible
        let active = schedule.resolve_active(dt(2026, 12, 7, 3, 0)).unwrap();
        assert_eq!(active.status, Status::Invisible);
        assert_eq!(active.occurrence_key, "2026-12-07T03:00");
    }

    #[test]
    fn resolves_single_weekly_rule_wrapping_full_seven_days() {
        let cfg = Config {
            rules: vec![Rule {
                enabled: true,
                at: "03:00".to_string(),
                status: Status::Invisible,
                days: vec![Weekday::Mon],
            }],
            ..Config::default()
        };
        let schedule = validate_and_compile(&cfg).unwrap();

        // Monday 2026-12-07 02:59 -> previous Monday 2026-11-30 03:00
        let active = schedule.resolve_active(dt(2026, 12, 7, 2, 59)).unwrap();
        assert_eq!(active.occurrence_key, "2026-11-30T03:00");

        // Next from Monday 2026-12-07 03:00 -> next Monday 2026-12-14 03:00
        let next = schedule.resolve_next(dt(2026, 12, 7, 3, 0)).unwrap();
        assert_eq!(next.occurrence, dt(2026, 12, 14, 3, 0));
        assert_eq!(next.occurrence_key, "2026-12-14T03:00");
    }

    #[test]
    fn dst_spring_forward_and_fall_back_preserve_wall_clock_keys() {
        let schedule = validate_and_compile(&workday_schedule_config()).unwrap();

        // 2026-03-29 (Sun) is EU spring-forward DST date; Monday 2026-03-30 01:00 must still
        // reference Friday 2026-03-27T17:00 without hour drift.
        let active = schedule.resolve_active(dt(2026, 3, 30, 1, 0)).unwrap();
        assert_eq!(active.occurrence_key, "2026-03-27T17:00");

        // 2026-10-25 (Sun) is EU fall-back DST date; Monday 2026-10-26 02:00 -> Friday 2026-10-23T17:00.
        let active = schedule.resolve_active(dt(2026, 10, 26, 2, 0)).unwrap();
        assert_eq!(active.occurrence_key, "2026-10-23T17:00");
    }

    #[test]
    fn resolves_next_transition_across_week_boundary() {
        let schedule = validate_and_compile(&workday_schedule_config()).unwrap();

        // Friday 2026-12-04 17:00 -> Next is Monday 2026-12-07 03:00 Invisible
        let next = schedule.resolve_next(dt(2026, 12, 4, 17, 0)).unwrap();
        assert_eq!(next.status, Status::Invisible);
        assert_eq!(next.occurrence, dt(2026, 12, 7, 3, 0));
        assert_eq!(next.occurrence_key, "2026-12-07T03:00");

        // Thursday 2026-12-03 11:00 -> Next is Thursday 2026-12-03 17:00 Online
        let next = schedule.resolve_next(dt(2026, 12, 3, 11, 0)).unwrap();
        assert_eq!(next.status, Status::Online);
        assert_eq!(next.occurrence, dt(2026, 12, 3, 17, 0));
        assert_eq!(next.occurrence_key, "2026-12-03T17:00");
    }

    #[test]
    fn resolve_next_actionable_ignores_manual_rules() {
        let cfg = Config {
            rules: vec![
                Rule {
                    enabled: true,
                    at: "08:30".to_string(),
                    status: Status::Manual,
                    days: vec![Weekday::Sat],
                },
                Rule {
                    enabled: true,
                    at: "08:30".to_string(),
                    status: Status::Online,
                    days: vec![Weekday::Mon],
                },
            ],
            ..Config::default()
        };
        let schedule = validate_and_compile(&cfg).unwrap();

        let next_any = schedule.resolve_next(dt(2026, 12, 4, 18, 0)).unwrap();
        assert_eq!(next_any.status, Status::Manual);

        let next_actionable = schedule
            .resolve_next_actionable(dt(2026, 12, 4, 18, 0))
            .unwrap();
        assert_eq!(next_actionable.status, Status::Online);
        assert_eq!(next_actionable.occurrence_key, "2026-12-07T08:30");
    }

    #[test]
    fn builds_contiguous_7x24h_timeline() {
        let schedule = validate_and_compile(&workday_schedule_config()).unwrap();
        let timeline = schedule.build_weekly_timeline();

        // Monday: 00:00-03:00 Online, 03:00-17:00 Invisible, 17:00-24:00 Online
        assert_eq!(
            timeline[0],
            vec![
                TimelineSegment {
                    start_minute: 0,
                    end_minute: 180,
                    status: Status::Online
                },
                TimelineSegment {
                    start_minute: 180,
                    end_minute: 1020,
                    status: Status::Invisible
                },
                TimelineSegment {
                    start_minute: 1020,
                    end_minute: 1440,
                    status: Status::Online
                },
            ]
        );

        // Saturday & Sunday: full day Online
        for weekend_day in [5, 6] {
            assert_eq!(
                timeline[weekend_day],
                vec![TimelineSegment {
                    start_minute: 0,
                    end_minute: 1440,
                    status: Status::Online
                }]
            );
        }

        // Every day covers 0..1440 contiguously
        for day_segments in &timeline {
            assert_eq!(day_segments.first().unwrap().start_minute, 0);
            assert_eq!(day_segments.last().unwrap().end_minute, 1440);
            for pair in day_segments.windows(2) {
                assert_eq!(pair[0].end_minute, pair[1].start_minute);
            }
        }
    }

    #[test]
    fn timeline_handles_exact_midnight_transition() {
        let cfg = Config {
            rules: vec![
                Rule {
                    enabled: true,
                    at: "00:00".to_string(),
                    status: Status::Manual,
                    days: vec![Weekday::Sat],
                },
                Rule {
                    enabled: true,
                    at: "03:00".to_string(),
                    status: Status::Invisible,
                    days: vec![Weekday::Mon],
                },
            ],
            ..Config::default()
        };
        let timeline = validate_and_compile(&cfg).unwrap().build_weekly_timeline();

        // Saturday starts directly with Manual at 00:00 (no zero-length leading segment)
        assert_eq!(
            timeline[5],
            vec![TimelineSegment {
                start_minute: 0,
                end_minute: 1440,
                status: Status::Manual
            }]
        );
    }

    #[test]
    fn reconciler_respects_manual_override_steam_restart_and_rule_edits() {
        let cfg = workday_schedule_config();
        let schedule = validate_and_compile(&cfg).unwrap();
        let now = dt(2026, 12, 3, 11, 0); // Thursday 11:00 -> Invisible (2026-12-03T03:00)
        let mut state = RuntimeState::default();
        let ready_steam = Some(SteamInfo {
            pid: 1001,
            webhelper_uptime_secs: Some(60),
        });

        // 1. First tick applies Invisible
        let decision = reconcile(now, &schedule, &cfg.settings, &state, ready_steam, false);
        assert_eq!(
            decision,
            ReconcileDecision::Apply {
                steam_pid: 1001,
                occurrence_key: "2026-12-03T03:00".to_string(),
                status: Status::Invisible,
                uri: "steam://friends/status/invisible",
            }
        );
        state.record_applied(1001, "2026-12-03T03:00".to_string(), Status::Invisible);

        // 2. Subsequent tick for same PID & occurrence is a No-op (respects manual user changes)
        let decision = reconcile(
            dt(2026, 12, 3, 12, 30),
            &schedule,
            &cfg.settings,
            &state,
            ready_steam,
            false,
        );
        assert_eq!(
            decision,
            ReconcileDecision::Skip(SkipReason::AlreadyApplied)
        );

        // 3. Force sync bypasses AlreadyApplied
        let decision = reconcile(
            dt(2026, 12, 3, 12, 30),
            &schedule,
            &cfg.settings,
            &state,
            ready_steam,
            true,
        );
        assert!(matches!(decision, ReconcileDecision::Apply { .. }));

        // 4. Steam restart (new PID) triggers re-application
        let restarted_steam = Some(SteamInfo {
            pid: 2002,
            webhelper_uptime_secs: Some(30),
        });
        let decision = reconcile(
            dt(2026, 12, 3, 12, 35),
            &schedule,
            &cfg.settings,
            &state,
            restarted_steam,
            false,
        );
        assert_eq!(
            decision,
            ReconcileDecision::Apply {
                steam_pid: 2002,
                occurrence_key: "2026-12-03T03:00".to_string(),
                status: Status::Invisible,
                uri: "steam://friends/status/invisible",
            }
        );

        // 5. Editing the active rule's status to Away triggers immediate update even with same PID
        let mut edited_cfg = cfg.clone();
        edited_cfg.rules[0].status = Status::Away;
        let edited_schedule = validate_and_compile(&edited_cfg).unwrap();
        let decision = reconcile(
            dt(2026, 12, 3, 12, 40),
            &edited_schedule,
            &edited_cfg.settings,
            &state,
            ready_steam,
            false,
        );
        assert_eq!(
            decision,
            ReconcileDecision::Apply {
                steam_pid: 1001,
                occurrence_key: "2026-12-03T03:00".to_string(),
                status: Status::Away,
                uri: "steam://friends/status/away",
            }
        );
    }

    #[test]
    fn reconciler_handles_pause_manual_and_steam_readiness() {
        let cfg = workday_schedule_config();
        let schedule = validate_and_compile(&cfg).unwrap();
        let now = dt(2026, 12, 3, 11, 0);

        // Paused
        let paused_state = RuntimeState {
            paused_until: Some(dt(2026, 12, 3, 12, 0)),
            ..RuntimeState::default()
        };
        assert_eq!(
            reconcile(
                now,
                &schedule,
                &cfg.settings,
                &paused_state,
                Some(SteamInfo {
                    pid: 1,
                    webhelper_uptime_secs: Some(60)
                }),
                false
            ),
            ReconcileDecision::Skip(SkipReason::Paused)
        );

        // Steam not running
        let state = RuntimeState::default();
        assert_eq!(
            reconcile(now, &schedule, &cfg.settings, &state, None, false),
            ReconcileDecision::Skip(SkipReason::SteamNotRunning)
        );

        // Steam warming up
        assert_eq!(
            reconcile(
                now,
                &schedule,
                &cfg.settings,
                &state,
                Some(SteamInfo {
                    pid: 1,
                    webhelper_uptime_secs: Some(5)
                }),
                false
            ),
            ReconcileDecision::Skip(SkipReason::SteamWarmingUp {
                elapsed_secs: 5,
                required_secs: 20
            })
        );

        // Manual status rule
        let manual_cfg = Config {
            rules: vec![Rule {
                enabled: true,
                at: "00:00".to_string(),
                status: Status::Manual,
                days: Weekday::ALL.to_vec(),
            }],
            ..Config::default()
        };
        let manual_schedule = validate_and_compile(&manual_cfg).unwrap();
        assert_eq!(
            reconcile(
                now,
                &manual_schedule,
                &manual_cfg.settings,
                &state,
                Some(SteamInfo {
                    pid: 1,
                    webhelper_uptime_secs: Some(60)
                }),
                false
            ),
            ReconcileDecision::Skip(SkipReason::ManualStatus)
        );
    }

    #[test]
    fn reconciler_skips_queued_transition_until_next_occurrence_or_force() {
        let cfg = workday_schedule_config();
        let schedule = validate_and_compile(&cfg).unwrap();
        let ready_steam = Some(SteamInfo {
            pid: 1001,
            webhelper_uptime_secs: Some(60),
        });

        // At Thu 16:45, queue skip for Thu 17:00 Online.
        let next = schedule
            .resolve_next_actionable(dt(2026, 12, 3, 16, 45))
            .unwrap();
        assert_eq!(next.occurrence_key, "2026-12-03T17:00");

        let state = RuntimeState {
            skipped_occurrence: Some(next.occurrence_key),
            ..RuntimeState::default()
        };

        // At Thu 17:05 (even with a new Steam PID), Thu 17:00 stays skipped.
        let restarted_steam = Some(SteamInfo {
            pid: 2002,
            webhelper_uptime_secs: Some(60),
        });
        assert_eq!(
            reconcile(
                dt(2026, 12, 3, 17, 5),
                &schedule,
                &cfg.settings,
                &state,
                restarted_steam,
                false,
            ),
            ReconcileDecision::Skip(SkipReason::TransitionSkipped)
        );

        // Force sync still overrides a skipped transition.
        assert!(matches!(
            reconcile(
                dt(2026, 12, 3, 17, 5),
                &schedule,
                &cfg.settings,
                &state,
                restarted_steam,
                true,
            ),
            ReconcileDecision::Apply {
                status: Status::Online,
                ..
            }
        ));

        // Next transition (Fri 03:00 Invisible) applies normally.
        assert_eq!(
            reconcile(
                dt(2026, 12, 4, 3, 5),
                &schedule,
                &cfg.settings,
                &state,
                ready_steam,
                false,
            ),
            ReconcileDecision::Apply {
                steam_pid: 1001,
                occurrence_key: "2026-12-04T03:00".to_string(),
                status: Status::Invisible,
                uri: "steam://friends/status/invisible",
            }
        );
    }
}
