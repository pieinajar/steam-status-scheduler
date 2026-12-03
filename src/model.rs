//! Data models: Config, Rule, Status, Weekday, RuntimeState, and SteamInfo.

use chrono::NaiveDateTime;
use serde::{Deserialize, Serialize};
use std::fmt;

pub const CURRENT_CONFIG_VERSION: u32 = 1;
pub const DEFAULT_POLL_INTERVAL_SECS: u64 = 15;
pub const DEFAULT_STEAM_READY_DELAY_SECS: u64 = 20;

pub const MIN_POLL_INTERVAL_SECS: u64 = 5;
pub const MAX_POLL_INTERVAL_SECS: u64 = 300;
pub const MAX_STEAM_READY_DELAY_SECS: u64 = 120;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Online,
    Invisible,
    Away,
    Offline,
    Manual,
}

impl Status {
    pub const ALL: [Status; 5] = [
        Status::Online,
        Status::Invisible,
        Status::Away,
        Status::Offline,
        Status::Manual,
    ];

    /// Returns the Steam protocol URI for actionable statuses, or `None` for `Manual`.
    pub const fn steam_uri(self) -> Option<&'static str> {
        match self {
            Status::Online => Some("steam://friends/status/online"),
            Status::Invisible => Some("steam://friends/status/invisible"),
            Status::Away => Some("steam://friends/status/away"),
            Status::Offline => Some("steam://friends/status/offline"),
            Status::Manual => None,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Status::Online => "Online",
            Status::Invisible => "Invisible",
            Status::Away => "Away",
            Status::Offline => "Offline",
            Status::Manual => "Manual",
        }
    }
}

impl fmt::Display for Status {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Weekday {
    Mon,
    Tue,
    Wed,
    Thu,
    Fri,
    Sat,
    Sun,
}

impl Weekday {
    pub const ALL: [Weekday; 7] = [
        Weekday::Mon,
        Weekday::Tue,
        Weekday::Wed,
        Weekday::Thu,
        Weekday::Fri,
        Weekday::Sat,
        Weekday::Sun,
    ];

    pub const WORKDAYS: [Weekday; 5] = [
        Weekday::Mon,
        Weekday::Tue,
        Weekday::Wed,
        Weekday::Thu,
        Weekday::Fri,
    ];

    pub const WEEKEND: [Weekday; 2] = [Weekday::Sat, Weekday::Sun];

    /// Zero-based index where Monday = 0 and Sunday = 6.
    pub const fn index(self) -> u8 {
        match self {
            Weekday::Mon => 0,
            Weekday::Tue => 1,
            Weekday::Wed => 2,
            Weekday::Thu => 3,
            Weekday::Fri => 4,
            Weekday::Sat => 5,
            Weekday::Sun => 6,
        }
    }

    pub const fn short_label(self) -> &'static str {
        match self {
            Weekday::Mon => "Mon",
            Weekday::Tue => "Tue",
            Weekday::Wed => "Wed",
            Weekday::Thu => "Thu",
            Weekday::Fri => "Fri",
            Weekday::Sat => "Sat",
            Weekday::Sun => "Sun",
        }
    }

    pub const fn from_chrono(day: chrono::Weekday) -> Self {
        match day {
            chrono::Weekday::Mon => Weekday::Mon,
            chrono::Weekday::Tue => Weekday::Tue,
            chrono::Weekday::Wed => Weekday::Wed,
            chrono::Weekday::Thu => Weekday::Thu,
            chrono::Weekday::Fri => Weekday::Fri,
            chrono::Weekday::Sat => Weekday::Sat,
            chrono::Weekday::Sun => Weekday::Sun,
        }
    }
}

impl fmt::Display for Weekday {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.short_label())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Settings {
    #[serde(default = "default_poll_interval_secs")]
    pub poll_interval_secs: u64,
    #[serde(default = "default_steam_ready_delay_secs")]
    pub steam_ready_delay_secs: u64,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            poll_interval_secs: DEFAULT_POLL_INTERVAL_SECS,
            steam_ready_delay_secs: DEFAULT_STEAM_READY_DELAY_SECS,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rule {
    #[serde(default = "default_true")]
    pub enabled: bool,
    pub at: String,
    pub status: Status,
    pub days: Vec<Weekday>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Config {
    #[serde(default = "default_config_version")]
    pub version: u32,
    #[serde(default)]
    pub settings: Settings,
    #[serde(default)]
    pub rules: Vec<Rule>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            version: CURRENT_CONFIG_VERSION,
            settings: Settings::default(),
            rules: Vec::new(),
        }
    }
}

impl Config {
    /// Returns a helpful initial configuration with a mix of enabled and disabled rules
    /// so first-time users see a live weekly preview immediately without mutating live status
    /// unexpectedly on the very first tick.
    pub fn default_sample() -> Self {
        Self {
            version: CURRENT_CONFIG_VERSION,
            settings: Settings::default(),
            rules: vec![
                Rule {
                    enabled: true,
                    at: "08:30".to_string(),
                    status: Status::Online,
                    days: Weekday::WORKDAYS.to_vec(),
                },
                Rule {
                    enabled: true,
                    at: "18:00".to_string(),
                    status: Status::Invisible,
                    days: Weekday::WORKDAYS.to_vec(),
                },
                Rule {
                    enabled: false,
                    at: "12:30".to_string(),
                    status: Status::Away,
                    days: Weekday::WORKDAYS.to_vec(),
                },
                Rule {
                    enabled: false,
                    at: "23:30".to_string(),
                    status: Status::Offline,
                    days: Weekday::WEEKEND.to_vec(),
                },
            ],
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeState {
    pub last_steam_pid: Option<u32>,
    pub last_applied_occurrence: Option<String>,
    pub last_applied_status: Option<Status>,
    pub paused_until: Option<NaiveDateTime>,
    #[serde(default)]
    pub paused_indefinitely: bool,
    #[serde(default)]
    pub skipped_occurrence: Option<String>,
}

impl RuntimeState {
    pub fn is_paused(&self, now: NaiveDateTime) -> bool {
        if self.paused_indefinitely {
            return true;
        }
        self.paused_until.is_some_and(|until| now < until)
    }

    pub fn is_occurrence_skipped(&self, occurrence_key: &str) -> bool {
        self.skipped_occurrence.as_deref() == Some(occurrence_key)
    }

    pub fn record_applied(&mut self, steam_pid: u32, occurrence_key: String, status: Status) {
        self.last_steam_pid = Some(steam_pid);
        self.last_applied_occurrence = Some(occurrence_key);
        self.last_applied_status = Some(status);
    }

    pub fn clear_pause(&mut self) {
        self.paused_until = None;
        self.paused_indefinitely = false;
    }

    pub fn clear_skip(&mut self) {
        self.skipped_occurrence = None;
    }
}

/// Pure snapshot of local Steam process state passed into the Core Engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SteamInfo {
    pub pid: u32,
    /// Seconds since `steamwebhelper.exe` started, or `None` if it is not running yet.
    pub webhelper_uptime_secs: Option<u64>,
}

const fn default_config_version() -> u32 {
    CURRENT_CONFIG_VERSION
}

const fn default_poll_interval_secs() -> u64 {
    DEFAULT_POLL_INTERVAL_SECS
}

const fn default_steam_ready_delay_secs() -> u64 {
    DEFAULT_STEAM_READY_DELAY_SECS
}

const fn default_true() -> bool {
    true
}
