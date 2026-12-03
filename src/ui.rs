//! Settings window (`--ui` mode) built with eframe/egui and custom 7x24h timeline widget.

use crate::engine::{
    parse_hh_mm, reconcile, validate_and_compile, CompiledSchedule, ReconcileDecision, SkipReason,
    ValidationError, MINUTES_PER_DAY,
};
use crate::logging::log_info;
use crate::model::{
    Config, Rule, RuntimeState, Status, Weekday, MAX_POLL_INTERVAL_SECS,
    MAX_STEAM_READY_DELAY_SECS, MIN_POLL_INTERVAL_SECS,
};
use crate::platform::{
    detect_steam, dispatch_steam_uri, is_autostart_enabled, open_file_in_editor,
    open_path_in_shell, set_autostart_enabled, set_window_taskbar_icon, wait_for_process_exit,
    TaskbarIconGuard, UI_WINDOW_TITLE,
};
use crate::storage::AppPaths;
use crate::tray::{render_badge_rgba, resolve_live_badge, TrayBadge};
use chrono::{Datelike, Duration as ChronoDuration, Local, NaiveDateTime, Timelike};
use eframe::egui::{self, Align2, Color32, FontId, Pos2, Rect, RichText, Sense, Stroke, Vec2};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

const DAY_PILL_LABELS: [(Weekday, &str); 7] = [
    (Weekday::Mon, "M"),
    (Weekday::Tue, "T"),
    (Weekday::Wed, "W"),
    (Weekday::Thu, "T"),
    (Weekday::Fri, "F"),
    (Weekday::Sat, "S"),
    (Weekday::Sun, "S"),
];

pub fn run_ui(paths: &AppPaths, daemon_pid: Option<u32>) -> Result<(), Box<dyn std::error::Error>> {
    let (config, config_load_error) = match paths.load_or_create_config() {
        Ok((cfg, _)) => (cfg, None),
        Err(err) => {
            let err_msg = err.to_string();
            log_info(&format!("UI opened in config recovery mode: {err_msg}"));
            (Config::default(), Some(err_msg))
        }
    };
    let autostart = is_autostart_enabled();

    let runtime_state = paths.load_state().unwrap_or_default();
    let steam_running = detect_steam().is_some();
    let now = Local::now().naive_local();
    let initial_compiled = if config_load_error.is_none() {
        validate_and_compile(&config).ok()
    } else {
        None
    };
    let initial_badge = resolve_live_badge(
        initial_compiled.as_ref(),
        config_load_error.is_some() || initial_compiled.is_none(),
        &runtime_state,
        steam_running,
        now,
    );

    let options = eframe::NativeOptions {
        vsync: false,
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([900.0, 580.0])
            .with_min_inner_size([800.0, 480.0])
            .with_icon(Arc::new(build_icon_data(initial_badge))),
        ..Default::default()
    };

    let paths_owned = paths.clone();
    eframe::run_native(
        UI_WINDOW_TITLE,
        options,
        Box::new(move |cc| {
            cc.egui_ctx.set_visuals(egui::Visuals::dark());

            if let Some(pid) = daemon_pid {
                let ctx = cc.egui_ctx.clone();
                std::thread::spawn(move || {
                    if wait_for_process_exit(pid) {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                        ctx.request_repaint();
                        // Fallback in case the window is minimized and does not pump immediately.
                        std::thread::sleep(Duration::from_millis(400));
                        std::process::exit(0);
                    }
                });
            }

            Ok(Box::new(SettingsApp::new(
                paths_owned,
                config,
                config_load_error,
                autostart,
                runtime_state,
                steam_running,
                initial_badge,
            )))
        }),
    )?;

    Ok(())
}

struct SettingsApp {
    paths: AppPaths,
    config: Config,
    config_load_error: Option<String>,
    config_stamp: Option<(SystemTime, u64)>,
    external_config_changed: bool,
    saved_snapshot: Config,
    autostart: bool,
    saved_autostart: bool,
    saved_schedule: Option<CompiledSchedule>,
    saved_has_error: bool,
    compiled: Option<CompiledSchedule>,
    last_valid_schedule: CompiledSchedule,
    validation_errors: Vec<ValidationError>,
    runtime_state: RuntimeState,
    steam_running: bool,
    state_stamp: Option<(SystemTime, u64)>,
    last_file_poll: Instant,
    last_live_poll: Instant,
    current_window_badge: TrayBadge,
    feedback: Option<(String, bool)>, // (message, is_error)
    taskbar_icon: Option<TaskbarIconGuard>,
}

impl SettingsApp {
    fn new(
        paths: AppPaths,
        config: Config,
        config_load_error: Option<String>,
        autostart: bool,
        runtime_state: RuntimeState,
        steam_running: bool,
        initial_badge: TrayBadge,
    ) -> Self {
        let saved_snapshot = config.clone();
        let saved_schedule = if config_load_error.is_none() {
            validate_and_compile(&saved_snapshot).ok()
        } else {
            None
        };
        let saved_has_error = config_load_error.is_some() || saved_schedule.is_none();
        let config_stamp = read_file_stamp(&paths.config_file());
        let state_stamp = read_file_stamp(&paths.state_file());

        let mut app = Self {
            paths,
            config,
            config_load_error,
            config_stamp,
            external_config_changed: false,
            saved_snapshot,
            autostart,
            saved_autostart: autostart,
            saved_schedule,
            saved_has_error,
            compiled: None,
            last_valid_schedule: CompiledSchedule::default(),
            validation_errors: Vec::new(),
            runtime_state,
            steam_running,
            state_stamp,
            last_file_poll: Instant::now(),
            last_live_poll: Instant::now(),
            current_window_badge: initial_badge,
            feedback: None,
            taskbar_icon: None,
        };
        if app.config_load_error.is_none() {
            app.recompute();
        }
        app
    }

    fn recompute(&mut self) {
        match validate_and_compile(&self.config) {
            Ok(schedule) => {
                self.last_valid_schedule = schedule.clone();
                self.compiled = Some(schedule);
                self.validation_errors.clear();
            }
            Err(errors) => {
                self.compiled = None;
                self.validation_errors = errors;
            }
        }
    }

    fn is_dirty(&self) -> bool {
        self.config != self.saved_snapshot || self.autostart != self.saved_autostart
    }

    fn poll_live_status(&mut self) {
        if self.last_file_poll.elapsed() >= Duration::from_millis(500) {
            self.last_file_poll = Instant::now();

            let cfg_stamp = read_file_stamp(&self.paths.config_file());
            if cfg_stamp != self.config_stamp {
                self.handle_external_config_change();
            }

            let state_stamp = read_file_stamp(&self.paths.state_file());
            if state_stamp != self.state_stamp {
                if let Ok(loaded) = self.paths.load_state() {
                    self.runtime_state = loaded;
                    self.state_stamp = state_stamp;
                }
            }
        }

        if self.last_live_poll.elapsed() < Duration::from_secs(2) {
            return;
        }
        self.last_live_poll = Instant::now();
        self.steam_running = detect_steam().is_some();

        // Reflect external Registry toggle (e.g. from tray menu) if user has not edited it here.
        if self.autostart == self.saved_autostart {
            let live_autostart = is_autostart_enabled();
            if live_autostart != self.saved_autostart {
                self.autostart = live_autostart;
                self.saved_autostart = live_autostart;
            }
        }
    }

    fn handle_external_config_change(&mut self) {
        self.config_stamp = read_file_stamp(&self.paths.config_file());
        let has_unsaved_config_edits =
            self.config_load_error.is_none() && self.config != self.saved_snapshot;

        match load_config_with_retry(&self.paths) {
            Ok(Some(loaded)) => {
                if has_unsaved_config_edits {
                    if loaded != self.saved_snapshot {
                        self.saved_snapshot = loaded;
                        self.saved_schedule = validate_and_compile(&self.saved_snapshot).ok();
                        self.saved_has_error = self.saved_schedule.is_none();
                        self.external_config_changed = true;
                        log_info(
                            "UI detected external config.toml edit while unsaved changes exist.",
                        );
                    }
                    return;
                }

                let was_error = self.config_load_error.is_some();
                if !was_error && loaded == self.saved_snapshot {
                    return;
                }

                self.config_load_error = None;
                self.external_config_changed = false;
                self.config = loaded.clone();
                self.saved_snapshot = loaded;
                self.recompute();
                self.saved_schedule = self.compiled.clone();
                self.saved_has_error = self.saved_schedule.is_none();

                if was_error {
                    log_info("UI recovered from configuration error after reload.");
                    self.feedback = Some(("Configuration loaded successfully.".to_string(), false));
                } else {
                    log_info("UI hot-reloaded config.toml from disk.");
                    self.feedback = Some(("Reloaded config.toml from disk.".to_string(), false));
                }
            }
            Ok(None) => {
                // Config file was removed externally; keep current view until saved or reloaded.
                if has_unsaved_config_edits {
                    self.external_config_changed = true;
                }
            }
            Err(err) => {
                self.saved_schedule = None;
                self.saved_has_error = true;
                if has_unsaved_config_edits {
                    self.external_config_changed = true;
                    log_info(&format!(
                        "UI detected invalid external config.toml while unsaved changes exist: {err}"
                    ));
                } else {
                    log_info(&format!(
                        "UI entered config recovery mode after external edit: {err}"
                    ));
                    self.config_load_error = Some(err);
                    self.external_config_changed = false;
                }
            }
        }
    }

    fn try_reload_config_from_disk(&mut self, user_triggered: bool) {
        self.config_stamp = read_file_stamp(&self.paths.config_file());
        match self.paths.load_or_create_config() {
            Ok((loaded, _)) => {
                let was_error = self.config_load_error.is_some();
                self.config_load_error = None;
                self.external_config_changed = false;
                self.config = loaded.clone();
                self.saved_snapshot = loaded;
                self.recompute();
                self.saved_schedule = self.compiled.clone();
                self.saved_has_error = self.saved_schedule.is_none();
                if was_error {
                    log_info("UI recovered from configuration error after reload.");
                    self.feedback = Some(("Configuration loaded successfully.".to_string(), false));
                } else {
                    log_info("UI reloaded config.toml from disk.");
                    self.feedback = Some(("Reloaded config.toml from disk.".to_string(), false));
                }
            }
            Err(err) => {
                self.config_load_error = Some(err.to_string());
                self.external_config_changed = false;
                self.saved_schedule = None;
                self.saved_has_error = true;
                if user_triggered {
                    self.feedback = Some((
                        "Configuration file still contains errors.".to_string(),
                        true,
                    ));
                }
            }
        }
    }

    fn reset_config_to_default(&mut self) {
        match self.paths.reset_config_to_default() {
            Ok((sample, backed_up)) => {
                self.config_load_error = None;
                self.external_config_changed = false;
                self.config = sample.clone();
                self.saved_snapshot = sample;
                self.config_stamp = read_file_stamp(&self.paths.config_file());
                self.recompute();
                self.saved_schedule = self.compiled.clone();
                self.saved_has_error = self.saved_schedule.is_none();
                let msg = if backed_up {
                    "Configuration reset (previous file backed up to config.toml.bak).".to_string()
                } else {
                    "Configuration reset to default rules.".to_string()
                };
                log_info(&format!("UI: {msg}"));
                self.feedback = Some((msg, false));
            }
            Err(err) => {
                log_info(&format!("UI failed to reset config.toml: {err}"));
                self.feedback = Some((format!("Could not reset configuration: {err}"), true));
            }
        }
    }

    fn sync_window_icon(&mut self, ctx: &egui::Context, now: NaiveDateTime) {
        let badge = resolve_live_badge(
            self.saved_schedule.as_ref(),
            self.saved_has_error,
            &self.runtime_state,
            self.steam_running,
            now,
        );
        if badge != self.current_window_badge {
            let (rgba, size) = render_badge_rgba(badge);
            ctx.send_viewport_cmd(egui::ViewportCommand::Icon(Some(Arc::new(
                egui::IconData {
                    rgba: rgba.clone(),
                    width: size,
                    height: size,
                },
            ))));
            if let Some(guard) = set_window_taskbar_icon(&rgba, size) {
                self.taskbar_icon = Some(guard);
            }
            self.current_window_badge = badge;
        }
    }

    fn persist_runtime_state(&mut self) -> bool {
        match self.paths.save_state(&self.runtime_state) {
            Ok(()) => {
                self.state_stamp = read_file_stamp(&self.paths.state_file());
                true
            }
            Err(err) => {
                log_info(&format!("UI failed to save state.json: {err}"));
                self.feedback = Some((format!("Could not update runtime state: {err}"), true));
                false
            }
        }
    }

    fn set_pause(&mut self, until: Option<NaiveDateTime>, indefinitely: bool) {
        self.runtime_state.paused_until = until;
        self.runtime_state.paused_indefinitely = indefinitely;
        if self.persist_runtime_state() {
            let msg = if indefinitely {
                "Scheduler paused indefinitely.".to_string()
            } else if let Some(u) = until {
                format!("Scheduler paused until {}.", u.format("%H:%M"))
            } else {
                "Scheduler paused.".to_string()
            };
            log_info(&format!("UI: {msg}"));
            self.feedback = Some((msg, false));
        }
    }

    fn resume_scheduler(&mut self) {
        self.runtime_state.clear_pause();
        if self.persist_runtime_state() {
            log_info("UI: Scheduler resumed.");
            self.feedback = Some(("Scheduler resumed.".to_string(), false));
        }
    }

    fn toggle_skip_next(&mut self, now: NaiveDateTime) {
        let Some(ref schedule) = self.saved_schedule else {
            self.feedback = Some(("Save a valid schedule first.".to_string(), true));
            return;
        };

        let active_skipped = schedule.resolve_active(now).is_some_and(|a| {
            a.status != Status::Manual
                && self.runtime_state.is_occurrence_skipped(&a.occurrence_key)
        });
        let next = schedule.resolve_next_actionable(now);
        let next_skipped = next
            .as_ref()
            .is_some_and(|n| self.runtime_state.is_occurrence_skipped(&n.occurrence_key));

        if active_skipped || next_skipped {
            self.runtime_state.clear_skip();
            if self.persist_runtime_state() {
                log_info("UI: Cancelled skipped transition.");
                self.feedback = Some(("Cancelled skipped transition.".to_string(), false));
            }
        } else if let Some(n) = next {
            let msg = format!(
                "Will skip next transition: {} ({} {}).",
                n.status,
                n.transition.day,
                n.transition.format_hh_mm()
            );
            self.runtime_state.skipped_occurrence = Some(n.occurrence_key);
            if self.persist_runtime_state() {
                log_info(&format!("UI: {msg}"));
                self.feedback = Some((msg, false));
            }
        } else {
            self.feedback = Some((
                "No upcoming actionable transition to skip.".to_string(),
                true,
            ));
        }
    }

    fn force_sync_now(&mut self) {
        let now = Local::now().naive_local();
        let Some(ref schedule) = self.saved_schedule else {
            self.feedback = Some(("Save a valid schedule before syncing.".to_string(), true));
            return;
        };

        let steam = detect_steam();
        self.steam_running = steam.is_some();

        let decision = reconcile(
            now,
            schedule,
            &self.saved_snapshot.settings,
            &self.runtime_state,
            steam,
            true,
        );

        match decision {
            ReconcileDecision::Apply {
                steam_pid,
                occurrence_key,
                status,
                uri,
            } => {
                log_info(&format!(
                    "[ui_force] Applying {status} ({uri}) for Steam PID {steam_pid} (occurrence {occurrence_key})."
                ));
                match dispatch_steam_uri(uri) {
                    Ok(()) => {
                        if self.runtime_state.is_occurrence_skipped(&occurrence_key) {
                            self.runtime_state.clear_skip();
                        }
                        self.runtime_state
                            .record_applied(steam_pid, occurrence_key, status);
                        self.persist_runtime_state();
                        let suffix = if self.config != self.saved_snapshot {
                            " (from saved schedule)"
                        } else {
                            ""
                        };
                        self.feedback = Some((format!("Synced Steam to {status}{suffix}."), false));
                    }
                    Err(err) => {
                        log_info(&format!("UI failed to dispatch Steam URI '{uri}': {err}"));
                        self.feedback =
                            Some((format!("Could not update Steam status: {err}"), true));
                    }
                }
            }
            ReconcileDecision::Skip(reason) => {
                let msg = match reason {
                    SkipReason::NoActiveRule => "No active rules to sync.".to_string(),
                    SkipReason::ManualStatus => {
                        "Current schedule period is Manual — nothing to apply.".to_string()
                    }
                    SkipReason::SteamNotRunning => "Steam is not running.".to_string(),
                    SkipReason::SteamWebHelperNotRunning => {
                        "Steam is still starting up.".to_string()
                    }
                    SkipReason::SteamWarmingUp {
                        elapsed_secs,
                        required_secs,
                    } => {
                        format!("Steam is still starting up ({elapsed_secs}s / {required_secs}s).")
                    }
                    SkipReason::Paused
                    | SkipReason::AlreadyApplied
                    | SkipReason::TransitionSkipped => "Nothing to sync.".to_string(),
                };
                self.feedback = Some((msg, true));
            }
        }
    }

    fn save(&mut self) -> bool {
        // Normalize all rule times into canonical HH:MM before persisting.
        for rule in &mut self.config.rules {
            if let Some(normalized) = normalize_time_input(&rule.at) {
                rule.at = normalized;
            }
        }

        self.recompute();
        if !self.validation_errors.is_empty() {
            return false;
        }

        if self.config != self.saved_snapshot || self.external_config_changed {
            if let Err(err) = self.paths.save_config(&self.config) {
                log_info(&format!("UI failed to save config.toml: {err}"));
                self.feedback = Some((format!("Could not save settings: {err}"), true));
                return false;
            }
            self.saved_snapshot = self.config.clone();
            self.saved_schedule = self.compiled.clone();
            self.saved_has_error = self.saved_schedule.is_none();
            self.config_stamp = read_file_stamp(&self.paths.config_file());
            self.external_config_changed = false;

            if let (Some(sched), Some(skipped)) = (
                self.saved_schedule.as_ref(),
                self.runtime_state.skipped_occurrence.as_ref(),
            ) {
                let now = Local::now().naive_local();
                let valid = sched
                    .resolve_active(now)
                    .is_some_and(|a| a.status != Status::Manual && a.occurrence_key == *skipped)
                    || sched
                        .resolve_next_actionable(now)
                        .is_some_and(|n| n.occurrence_key == *skipped);
                if !valid {
                    self.runtime_state.clear_skip();
                    let _ = self.persist_runtime_state();
                }
            }
        }

        if self.autostart != self.saved_autostart || self.autostart != is_autostart_enabled() {
            if let Err(err) = set_autostart_enabled(self.autostart) {
                log_info(&format!(
                    "UI failed to update autostart registry entry: {err}"
                ));
                self.feedback = Some((
                    format!("Settings saved, but could not update Windows autostart: {err}"),
                    true,
                ));
                return false;
            }
            self.saved_autostart = self.autostart;
        }

        log_info("Saved configuration from Settings UI.");
        self.feedback = Some(("Settings saved.".to_string(), false));
        true
    }

    /// Header always reflects the currently saved (active) schedule so it stays 1:1 with the tray.
    fn render_header(&self, ui: &mut egui::Ui, now: NaiveDateTime) {
        let is_paused = self.runtime_state.is_paused(now);

        ui.horizontal(|ui| {
            ui.heading("Steam Status Scheduler");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if let Some(next) = self
                    .saved_schedule
                    .as_ref()
                    .and_then(|s| s.resolve_next(now))
                {
                    let will_skip = self
                        .runtime_state
                        .is_occurrence_skipped(&next.occurrence_key);
                    let next_text = if will_skip {
                        format!(
                            "Next: {} ({} {}, skipping)",
                            next.status,
                            next.transition.day,
                            next.transition.format_hh_mm()
                        )
                    } else {
                        format!(
                            "Next: {} ({} {})",
                            next.status,
                            next.transition.day,
                            next.transition.format_hh_mm()
                        )
                    };
                    let rich = if will_skip {
                        RichText::new(next_text).color(Color32::from_rgb(0xFB, 0xBF, 0x24))
                    } else {
                        RichText::new(next_text).weak()
                    };
                    ui.label(rich);
                    ui.label(RichText::new("•").weak());
                }

                if self.saved_has_error {
                    ui.label(
                        RichText::new("Config error")
                            .color(Color32::from_rgb(0xF8, 0x71, 0x71))
                            .strong(),
                    );
                    ui.label("Current status:");
                } else if !self.steam_running {
                    let detail = if is_paused {
                        "(Steam not running, paused)"
                    } else {
                        "(Steam not running)"
                    };
                    let detail_color = if is_paused {
                        status_text_color(Status::Manual)
                    } else {
                        Color32::from_rgb(0x9C, 0xA3, 0xAF)
                    };
                    ui.label(RichText::new(detail).color(detail_color));
                    ui.label(
                        RichText::new(Status::Offline.label())
                            .color(status_text_color(Status::Offline))
                            .strong(),
                    );
                    ui.label("Current status:");
                } else if is_paused {
                    let pause_label = if self.runtime_state.paused_indefinitely {
                        "Paused indefinitely".to_string()
                    } else if let Some(until) = self.runtime_state.paused_until {
                        format!("Paused until {}", until.format("%H:%M"))
                    } else {
                        "Paused".to_string()
                    };
                    ui.label(
                        RichText::new(pause_label)
                            .color(status_text_color(Status::Manual))
                            .strong(),
                    );
                    ui.label("Current status:");
                } else {
                    match self
                        .saved_schedule
                        .as_ref()
                        .and_then(|s| s.resolve_active(now))
                    {
                        Some(active)
                            if active.status != Status::Manual
                                && self
                                    .runtime_state
                                    .is_occurrence_skipped(&active.occurrence_key) =>
                        {
                            ui.label(
                                RichText::new(format!("Skipped ({})", active.status.label()))
                                    .color(status_text_color(Status::Manual))
                                    .strong(),
                            );
                            ui.label("Current status:");
                        }
                        Some(active) => {
                            ui.label(
                                RichText::new(active.status.label())
                                    .color(status_text_color(active.status))
                                    .strong(),
                            );
                            ui.label("Current status:");
                        }
                        None => {
                            ui.label(RichText::new("No active rules (Manual)").weak());
                            ui.label("Current status:");
                        }
                    }
                }
            });
        });
    }

    fn render_timeline_section(&self, ui: &mut egui::Ui, now: NaiveDateTime) {
        let now_day_idx = Weekday::from_chrono(now.weekday()).index() as usize;
        let now_minute = (now.hour() * 60 + now.minute()) as f32;

        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new("Weekly Preview").strong());
                if self.compiled.is_none() {
                    let has_collision = self
                        .validation_errors
                        .iter()
                        .any(|e| matches!(e, ValidationError::TransitionCollision { .. }));
                    let notice = if has_collision {
                        "(fix rule conflicts to update)"
                    } else {
                        "(fix rule errors to update)"
                    };
                    ui.label(
                        RichText::new(notice)
                            .small()
                            .color(Color32::from_rgb(0xFB, 0xBF, 0x24)),
                    );
                }

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    for &status in Status::ALL.iter().rev() {
                        ui.label(RichText::new(status.label()).small());
                        let (dot_rect, _) =
                            ui.allocate_exact_size(Vec2::splat(10.0), Sense::hover());
                        ui.painter()
                            .rect_filled(dot_rect, 2.0_f32, status_bar_color(status));
                        if status == Status::Manual {
                            draw_diagonal_stripes(ui.painter(), dot_rect, 4.0_f32);
                        }
                        ui.add_space(4.0);
                    }
                });
            });

            ui.add_space(6.0);

            let timeline = self.last_valid_schedule.build_weekly_timeline();
            let desired_width = ui.available_width().max(400.0);
            let axis_height = 18.0;
            let row_height = 18.0;
            let row_gap = 4.0;
            let total_height = axis_height + 7.0 * row_height + 6.0 * row_gap + 4.0;

            let (rect, painter) =
                ui.allocate_painter(Vec2::new(desired_width, total_height), Sense::hover());
            let rect = rect.rect;

            let label_col_w = 38.0;
            let right_pad = 12.0;
            let bar_left = rect.left() + label_col_w;
            let bar_right = (rect.right() - right_pad).max(bar_left + 100.0);
            let bar_width = bar_right - bar_left;

            let grid_color = Color32::from_rgba_unmultiplied(255, 255, 255, 24);
            let tick_color = Color32::from_rgb(0x9C, 0xA3, 0xAF);
            let bars_top = rect.top() + axis_height;
            let bars_bottom = bars_top + 7.0 * row_height + 6.0 * row_gap;

            for hour in [0, 3, 6, 9, 12, 15, 18, 21, 24] {
                let frac = hour as f32 / 24.0;
                let x = bar_left + frac * bar_width;

                if hour % 6 == 0 {
                    let align = if hour == 0 {
                        Align2::LEFT_TOP
                    } else if hour == 24 {
                        Align2::RIGHT_TOP
                    } else {
                        Align2::CENTER_TOP
                    };
                    painter.text(
                        Pos2::new(x, rect.top()),
                        align,
                        format!("{hour:02}:00"),
                        FontId::proportional(10.5),
                        tick_color,
                    );
                }

                painter.line_segment(
                    [Pos2::new(x, bars_top - 2.0), Pos2::new(x, bars_bottom)],
                    Stroke::new(1.0_f32, grid_color),
                );
            }

            let popup_open = ui.memory(|m| m.any_popup_open());
            let hover_pos = if !popup_open && ui.rect_contains_pointer(rect) {
                ui.input(|i| i.pointer.latest_pos())
            } else {
                None
            };
            let mut hovered_tooltip: Option<(Pos2, Weekday, u16, u16, Status)> = None;

            for (day_idx, segments) in timeline.iter().enumerate() {
                let y_top = bars_top + day_idx as f32 * (row_height + row_gap);
                let y_bottom = y_top + row_height;
                let is_today = day_idx == now_day_idx;

                let day_label_color = if is_today {
                    Color32::WHITE
                } else {
                    Color32::from_rgb(0x9C, 0xA3, 0xAF)
                };
                painter.text(
                    Pos2::new(rect.left() + 4.0, (y_top + y_bottom) * 0.5),
                    Align2::LEFT_CENTER,
                    Weekday::ALL[day_idx].short_label(),
                    FontId::proportional(if is_today { 12.0 } else { 11.0 }),
                    day_label_color,
                );

                let row_rect =
                    Rect::from_min_max(Pos2::new(bar_left, y_top), Pos2::new(bar_right, y_bottom));
                painter.rect_filled(row_rect, 3.0_f32, Color32::from_rgb(0x1E, 0x24, 0x2E));

                for seg in segments {
                    let x0 =
                        bar_left + (seg.start_minute as f32 / MINUTES_PER_DAY as f32) * bar_width;
                    let x1 =
                        bar_left + (seg.end_minute as f32 / MINUTES_PER_DAY as f32) * bar_width;
                    let seg_rect =
                        Rect::from_min_max(Pos2::new(x0, y_top), Pos2::new(x1, y_bottom));

                    painter.rect_filled(seg_rect, 2.0_f32, status_bar_color(seg.status));
                    if seg.status == Status::Manual {
                        draw_diagonal_stripes(&painter, seg_rect, 8.0_f32);
                    }

                    if seg.start_minute > 0 {
                        painter.line_segment(
                            [Pos2::new(x0, y_top), Pos2::new(x0, y_bottom)],
                            Stroke::new(1.0_f32, Color32::from_rgb(0x11, 0x15, 0x1C)),
                        );
                    }

                    if let Some(pos) = hover_pos {
                        if seg_rect.contains(pos) {
                            painter.rect_stroke(
                                seg_rect,
                                2.0_f32,
                                Stroke::new(1.5_f32, Color32::WHITE),
                            );
                            hovered_tooltip = Some((
                                pos,
                                Weekday::ALL[day_idx],
                                seg.start_minute,
                                seg.end_minute,
                                seg.status,
                            ));
                        }
                    }
                }

                if is_today {
                    painter.rect_stroke(
                        row_rect,
                        3.0_f32,
                        Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(255, 255, 255, 70)),
                    );

                    let now_x = bar_left + (now_minute / MINUTES_PER_DAY as f32) * bar_width;
                    painter.line_segment(
                        [
                            Pos2::new(now_x, y_top - 2.0),
                            Pos2::new(now_x, y_bottom + 2.0),
                        ],
                        Stroke::new(2.0_f32, Color32::WHITE),
                    );
                    painter.circle_filled(Pos2::new(now_x, y_top - 2.0), 2.5_f32, Color32::WHITE);
                }
            }

            if let Some((pos, day, start_min, end_min, status)) = hovered_tooltip {
                egui::Area::new(egui::Id::new("timeline_hover_tooltip"))
                    .order(egui::Order::Tooltip)
                    .interactable(false)
                    .constrain(true)
                    .fixed_pos(pos + Vec2::new(14.0, 14.0))
                    .show(ui.ctx(), |ui| {
                        egui::Frame::popup(ui.style()).show(ui, |ui| {
                            ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
                            ui.label(
                                RichText::new(format!(
                                    "{} {}–{}",
                                    day.short_label(),
                                    format_minute(start_min),
                                    format_minute(end_min),
                                ))
                                .color(Color32::from_rgb(0xE5, 0xE7, 0xEB)),
                            );
                            ui.horizontal(|ui| {
                                let (dot_rect, _) =
                                    ui.allocate_exact_size(Vec2::splat(9.0), Sense::hover());
                                ui.painter().rect_filled(
                                    dot_rect,
                                    2.0_f32,
                                    status_bar_color(status),
                                );
                                if status == Status::Manual {
                                    draw_diagonal_stripes(ui.painter(), dot_rect, 4.0_f32);
                                }
                                ui.label(
                                    RichText::new(status.label())
                                        .color(status_text_color(status))
                                        .strong(),
                                );
                            });
                        });
                    });
            }
        });
    }

    fn render_rules_section(&mut self, ui: &mut egui::Ui) -> bool {
        let mut changed = false;

        ui.horizontal(|ui| {
            ui.label(RichText::new("Schedule Rules").strong());
            ui.label(
                RichText::new(
                    "(each rule switches Steam status at the given time on selected days)",
                )
                .small()
                .weak(),
            );

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("+ Add Rule").clicked() {
                    let default_time = pick_default_rule_time(&self.config.rules);
                    self.config.rules.push(Rule {
                        enabled: true,
                        at: default_time,
                        status: Status::Online,
                        days: Weekday::WORKDAYS.to_vec(),
                    });
                    changed = true;
                }

                if ui
                    .button("Sort by Time")
                    .on_hover_text("Sort rules chronologically by HH:MM")
                    .clicked()
                {
                    self.config.rules.sort_by_key(|r| {
                        (
                            parse_hh_mm(&r.at).unwrap_or(u16::MAX),
                            r.days.first().map_or(u8::MAX, |d| d.index()),
                        )
                    });
                    changed = true;
                }
            });
        });

        ui.add_space(6.0);

        let mut delete_idx: Option<usize> = None;
        let errored_rows = collect_highlighted_rule_indices(&self.validation_errors);

        egui::Frame::group(ui.style()).show(ui, |ui| {
            if self.config.rules.is_empty() {
                ui.vertical_centered(|ui| {
                    ui.add_space(16.0);
                    ui.label(
                        RichText::new(
                            "No rules yet. Click '+ Add Rule' to create your first schedule transition.",
                        )
                            .weak(),
                    );
                    ui.add_space(16.0);
                });
                return;
            }

            let rules_len = self.config.rules.len();
            let scroll_max_h = ui.available_height().max(120.0);
            egui::ScrollArea::vertical()
                .id_salt("rules_scroll_area")
                .max_height(scroll_max_h)
                .show(ui, |ui| {
                    for (idx, rule) in self.config.rules.iter_mut().enumerate() {
                        ui.push_id(idx, |ui| {
                            let time_id = ui.make_persistent_id(("rule_time", idx));
                            let time_focused = ui.memory(|m| m.has_focus(time_id));
                            let time_valid = parse_hh_mm(&rule.at).is_some();
                            let invalid_time_blurred = !time_valid && !time_focused;
                            let highlight_row =
                                errored_rows.contains(&idx) || invalid_time_blurred;

                            let row_frame = if highlight_row {
                                egui::Frame::none()
                                    .fill(Color32::from_rgba_unmultiplied(0xDC, 0x26, 0x26, 26))
                                    .stroke(Stroke::new(
                                        1.0_f32,
                                        Color32::from_rgb(0xEF, 0x44, 0x44),
                                    ))
                                    .rounding(4.0_f32)
                                    .inner_margin(egui::Margin::symmetric(6.0, 4.0))
                            } else {
                                egui::Frame::none()
                                    .rounding(4.0_f32)
                                    .inner_margin(egui::Margin::symmetric(6.0, 4.0))
                            };

                            let row_alpha: u8 = if rule.enabled { 255 } else { 125 };

                            row_frame.show(ui, |ui| {
                                if !rule.enabled {
                                    ui.multiply_opacity(row_alpha as f32 / 255.0);
                                }

                                ui.horizontal(|ui| {
                                    // Blue checked box for clear active vs disabled state.
                                    let cb_resp = ui.scope(|ui| {
                                        if rule.enabled {
                                            let accent = Color32::from_rgb(0x25, 0x63, 0xEB);
                                            ui.visuals_mut().selection.bg_fill = accent;
                                            ui.visuals_mut().widgets.hovered.bg_stroke =
                                                Stroke::new(1.0_f32, accent);
                                        }
                                        ui.checkbox(&mut rule.enabled, "")
                                            .on_hover_text(if rule.enabled {
                                                "Rule enabled (click to disable)"
                                            } else {
                                                "Rule disabled (click to enable)"
                                            })
                                            .changed()
                                    });
                                    if cb_resp.inner {
                                        changed = true;
                                    }

                                    // Time input (accepts H:MM / HH:MM; auto-normalizes on blur/Enter)
                                    let time_resp = ui.scope(|ui| {
                                        if invalid_time_blurred {
                                            ui.visuals_mut().widgets.inactive.bg_stroke =
                                                Stroke::new(
                                                    1.5_f32,
                                                    Color32::from_rgb(0xEF, 0x44, 0x44),
                                                );
                                        }
                                        ui.add(
                                            egui::TextEdit::singleline(&mut rule.at)
                                                .id(time_id)
                                                .desired_width(46.0)
                                                .char_limit(5)
                                                .font(egui::TextStyle::Monospace)
                                                .hint_text("HH:MM"),
                                        )
                                    });
                                    let pressed_enter = time_resp.inner.has_focus()
                                        && ui.input(|i| i.key_pressed(egui::Key::Enter));
                                    if time_resp.inner.changed() {
                                        changed = true;
                                    }
                                    if time_resp.inner.lost_focus() || pressed_enter {
                                        if let Some(normalized) = normalize_time_input(&rule.at) {
                                            if normalized != rule.at {
                                                rule.at = normalized;
                                                changed = true;
                                            }
                                        }
                                    }

                                    // Compact clock button + slider time picker popup
                                    if render_time_picker_button(ui, idx, &mut rule.at) {
                                        changed = true;
                                    }

                                    // Status dropdown
                                    let selected_label = RichText::new(rule.status.label())
                                        .color(status_text_color(rule.status));
                                    egui::ComboBox::from_id_salt(("status_combo", idx))
                                        .width(94.0)
                                        .selected_text(selected_label)
                                        .show_ui(ui, |ui| {
                                            for &status in &Status::ALL {
                                                let label = RichText::new(status.label())
                                                    .color(status_text_color(status));
                                                let resp = ui.selectable_value(
                                                    &mut rule.status,
                                                    status,
                                                    label,
                                                );
                                                let resp = if status == Status::Manual {
                                                    resp.on_hover_text(
                                                        "Leave Steam status untouched until the next rule",
                                                    )
                                                } else {
                                                    resp
                                                };
                                                if resp.changed() {
                                                    changed = true;
                                                }
                                            }
                                        });

                                    ui.add_space(4.0);

                                    // Weekday toggle pills (Mon..Sun)
                                    for (day, pill_text) in DAY_PILL_LABELS {
                                        let selected = rule.days.contains(&day);
                                        let fill = if selected {
                                            if rule.enabled {
                                                Color32::from_rgb(0x25, 0x63, 0xEB)
                                            } else {
                                                Color32::from_rgb(0x47, 0x55, 0x69)
                                            }
                                        } else {
                                            Color32::from_rgb(0x27, 0x2B, 0x33)
                                        };
                                        let text_color = if selected {
                                            Color32::WHITE
                                        } else {
                                            Color32::from_rgb(0x9C, 0xA3, 0xAF)
                                        };

                                        let btn = egui::Button::new(
                                            RichText::new(pill_text).color(text_color).strong(),
                                        )
                                            .fill(fill)
                                            .min_size(Vec2::new(24.0, 22.0));

                                        if ui.add(btn).on_hover_text(day.short_label()).clicked() {
                                            toggle_day(&mut rule.days, day);
                                            changed = true;
                                        }
                                    }

                                    ui.add_space(6.0);

                                    // Quick day-set presets
                                    if ui
                                        .small_button("Weekdays")
                                        .on_hover_text("Select Monday–Friday")
                                        .clicked()
                                    {
                                        rule.days = Weekday::WORKDAYS.to_vec();
                                        changed = true;
                                    }
                                    if ui
                                        .small_button("Weekend")
                                        .on_hover_text("Select Saturday–Sunday")
                                        .clicked()
                                    {
                                        rule.days = Weekday::WEEKEND.to_vec();
                                        changed = true;
                                    }
                                    if ui
                                        .small_button("7d")
                                        .on_hover_text("Select every day (Mon–Sun)")
                                        .clicked()
                                    {
                                        rule.days = Weekday::ALL.to_vec();
                                        changed = true;
                                    }

                                    // Delete rule button
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            let del_btn = egui::Button::new(
                                                RichText::new("X")
                                                    .color(Color32::from_rgb(0xF8, 0x71, 0x71)),
                                            )
                                                .min_size(Vec2::new(24.0, 22.0));
                                            if ui
                                                .add(del_btn)
                                                .on_hover_text("Delete rule")
                                                .clicked()
                                            {
                                                delete_idx = Some(idx);
                                            }
                                        },
                                    );
                                });
                            });
                        });
                        if idx + 1 < rules_len {
                            ui.add_space(2.0);
                        }
                    }
                });
        });

        if let Some(idx) = delete_idx {
            ui.memory_mut(|mem| mem.close_popup());
            self.config.rules.remove(idx);
            changed = true;
        }

        changed
    }

    fn render_controls_section(&mut self, ui: &mut egui::Ui, now: NaiveDateTime) -> bool {
        let mut changed = false;
        let is_paused = self.runtime_state.is_paused(now);

        ui.horizontal(|ui| {
            if ui
                .checkbox(&mut self.autostart, "Start with Windows")
                .on_hover_text("Automatically launch on Windows sign-in")
                .changed()
            {
                changed = true;
            }

            ui.add_space(12.0);

            if ui
                .button("Force Sync Now")
                .on_hover_text("Immediately apply the current scheduled status to Steam")
                .clicked()
            {
                self.force_sync_now();
            }

            let active_skipped = self
                .saved_schedule
                .as_ref()
                .and_then(|s| s.resolve_active(now))
                .is_some_and(|a| {
                    a.status != Status::Manual
                        && self.runtime_state.is_occurrence_skipped(&a.occurrence_key)
                });
            let next_actionable = self
                .saved_schedule
                .as_ref()
                .and_then(|s| s.resolve_next_actionable(now));
            let next_skipped = next_actionable
                .as_ref()
                .is_some_and(|n| self.runtime_state.is_occurrence_skipped(&n.occurrence_key));

            if active_skipped || next_skipped {
                let hover = if active_skipped {
                    "Cancel active skip and allow the current scheduled status to apply".to_string()
                } else if let Some(ref n) = next_actionable {
                    format!(
                        "Currently skipping: {} ({} {}) — click to cancel",
                        n.status,
                        n.transition.day,
                        n.transition.format_hh_mm()
                    )
                } else {
                    "Cancel skipped transition".to_string()
                };
                let cancel_skip_btn = egui::Button::new(
                    RichText::new("Cancel Skip").color(Color32::from_rgb(0xFB, 0xBF, 0x24)),
                );
                if ui.add(cancel_skip_btn).on_hover_text(hover).clicked() {
                    self.toggle_skip_next(now);
                }
            } else {
                let hover = match next_actionable {
                    Some(ref n) => format!(
                        "Skip the next scheduled switch: {} ({} {})",
                        n.status,
                        n.transition.day,
                        n.transition.format_hh_mm()
                    ),
                    None => "No upcoming actionable transition to skip".to_string(),
                };
                if ui
                    .add_enabled(next_actionable.is_some(), egui::Button::new("Skip Next"))
                    .on_hover_text(hover)
                    .clicked()
                {
                    self.toggle_skip_next(now);
                }
            }

            if is_paused {
                let resume_btn = egui::Button::new(
                    RichText::new("Resume").color(Color32::from_rgb(0x4A, 0xDE, 0x80)),
                );
                if ui
                    .add(resume_btn)
                    .on_hover_text("Resume automatic schedule updates")
                    .clicked()
                {
                    self.resume_scheduler();
                }
            }

            ui.menu_button("Pause", |ui| {
                if ui.button("For 1 hour").clicked() {
                    self.set_pause(Some(now + ChronoDuration::hours(1)), false);
                    ui.close_menu();
                }
                if ui.button("For 2 hours").clicked() {
                    self.set_pause(Some(now + ChronoDuration::hours(2)), false);
                    ui.close_menu();
                }
                if ui.button("Indefinitely").clicked() {
                    self.set_pause(None, true);
                    ui.close_menu();
                }
                ui.separator();
                if ui
                    .add_enabled(is_paused, egui::Button::new("Resume"))
                    .clicked()
                {
                    self.resume_scheduler();
                    ui.close_menu();
                }
            });
        });

        ui.add_space(4.0);

        egui::CollapsingHeader::new(RichText::new("Advanced").small().weak())
            .default_open(false)
            .show(ui, |ui| {
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.label("Poll interval:");
                    if ui
                        .add(
                            egui::DragValue::new(&mut self.config.settings.poll_interval_secs)
                                .range(MIN_POLL_INTERVAL_SECS..=MAX_POLL_INTERVAL_SECS)
                                .suffix(" s"),
                        )
                        .on_hover_text("How often Steam and schedule state are checked (5–300s)")
                        .changed()
                    {
                        changed = true;
                    }

                    ui.add_space(12.0);

                    ui.label("Steam ready delay:");
                    if ui
                        .add(
                            egui::DragValue::new(
                                &mut self.config.settings.steam_ready_delay_secs,
                            )
                                .range(0..=MAX_STEAM_READY_DELAY_SECS)
                                .suffix(" s"),
                        )
                        .on_hover_text(
                            "Wait time after Steam finishes starting before applying a status (0–120s)",
                        )
                        .changed()
                    {
                        changed = true;
                    }

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .button("Log File")
                            .on_hover_text("Open app.log in default text viewer")
                            .clicked()
                        {
                            let log_path = self.paths.log_file();
                            if let Err(err) = open_path_in_shell(&log_path) {
                                self.feedback =
                                    Some((format!("Could not open log file: {err}"), true));
                            }
                        }
                        if ui
                            .button("Config Folder")
                            .on_hover_text("Open configuration directory in Explorer")
                            .clicked()
                        {
                            let _ = std::fs::create_dir_all(&self.paths.config_dir);
                            if let Err(err) = open_path_in_shell(&self.paths.config_dir) {
                                self.feedback =
                                    Some((format!("Could not open config folder: {err}"), true));
                            }
                        }
                    });
                });
            });

        changed
    }

    fn render_footer(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.horizontal(|ui| {
            if let Some(summary) = summarize_validation_errors(&self.validation_errors) {
                ui.label(RichText::new(summary).color(Color32::from_rgb(0xF8, 0x71, 0x71)));
            } else if self.external_config_changed {
                ui.label(
                    RichText::new("config.toml changed on disk")
                        .color(Color32::from_rgb(0xFB, 0xBF, 0x24)),
                );
                if ui
                    .small_button("Reload")
                    .on_hover_text("Discard unsaved GUI edits and load config.toml from disk")
                    .clicked()
                {
                    self.try_reload_config_from_disk(true);
                }
            } else if let Some((ref msg, is_err)) = self.feedback {
                let color = if is_err {
                    Color32::from_rgb(0xF8, 0x71, 0x71)
                } else {
                    Color32::from_rgb(0x4A, 0xDE, 0x80)
                };
                ui.label(RichText::new(msg).color(color));
            } else if self.is_dirty() {
                ui.label(
                    RichText::new("Unsaved changes").color(Color32::from_rgb(0xFB, 0xBF, 0x24)),
                );
            } else {
                ui.label(
                    RichText::new(format!("v{}", env!("CARGO_PKG_VERSION")))
                        .small()
                        .weak(),
                );
            }

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let can_save = self.validation_errors.is_empty();
                let needs_save = self.is_dirty() || self.external_config_changed;

                if ui
                    .add_enabled(can_save, egui::Button::new("Save & Close"))
                    .clicked()
                    && (!needs_save || self.save())
                {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }

                if ui
                    .add_enabled(can_save && needs_save, egui::Button::new("Save"))
                    .clicked()
                {
                    self.save();
                }

                if ui.button("Cancel").clicked() {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            });
        });
    }

    fn render_config_error_screen(&mut self, ui: &mut egui::Ui) {
        let Some(error_text) = self.config_load_error.clone() else {
            return;
        };

        ui.vertical_centered(|ui| {
            ui.add_space(36.0);

            egui::Frame::group(ui.style())
                .fill(Color32::from_rgba_unmultiplied(0xDC, 0x26, 0x26, 20))
                .stroke(Stroke::new(1.0_f32, Color32::from_rgb(0xEF, 0x44, 0x44)))
                .rounding(8.0_f32)
                .inner_margin(egui::Margin::same(22.0))
                .show(ui, |ui| {
                    ui.set_max_width(640.0);
                    ui.vertical(|ui| {
                        ui.label(
                            RichText::new("Configuration File Error")
                                .size(20.0)
                                .strong()
                                .color(Color32::from_rgb(0xF8, 0x71, 0x71)),
                        );
                        ui.add_space(6.0);
                        ui.label(
                            "Steam Status Scheduler could not parse config.toml. Fix the file in your editor or reset it to the default schedule.",
                        );
                        ui.add_space(12.0);

                        egui::Frame::none()
                            .fill(Color32::from_rgb(0x11, 0x13, 0x18))
                            .stroke(Stroke::new(1.0_f32, Color32::from_rgb(0x2D, 0x33, 0x3F)))
                            .rounding(4.0_f32)
                            .inner_margin(egui::Margin::same(10.0))
                            .show(ui, |ui| {
                                egui::ScrollArea::vertical()
                                    .id_salt("config_error_details")
                                    .max_height(150.0)
                                    .show(ui, |ui| {
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(&error_text)
                                                    .monospace()
                                                    .color(Color32::from_rgb(0xFD, 0xBA, 0x74)),
                                            )
                                                .wrap(),
                                        );
                                    });
                            });

                        ui.add_space(16.0);

                        ui.horizontal(|ui| {
                            let open_btn = egui::Button::new(
                                RichText::new("Open Configuration File").strong(),
                            )
                                .min_size(Vec2::new(170.0, 30.0));
                            if ui
                                .add(open_btn)
                                .on_hover_text("Open config.toml to fix syntax errors manually")
                                .clicked()
                            {
                                let cfg_path = self.paths.config_file();
                                if let Err(err) = open_file_in_editor(&cfg_path) {
                                    self.feedback = Some((
                                        format!("Could not open config.toml: {err}"),
                                        true,
                                    ));
                                }
                            }

                            ui.add_space(8.0);

                            let reset_btn = egui::Button::new(
                                RichText::new("Reset Configuration")
                                    .color(Color32::from_rgb(0xFC, 0xA5, 0xA5))
                                    .strong(),
                            )
                                .fill(Color32::from_rgb(0x45, 0x1A, 0x1A))
                                .min_size(Vec2::new(150.0, 30.0));
                            if ui
                                .add(reset_btn)
                                .on_hover_text(
                                    "Back up the broken file to config.toml.bak and restore default rules",
                                )
                                .clicked()
                            {
                                self.reset_config_to_default();
                            }

                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    let reload_btn = egui::Button::new("Reload")
                                        .min_size(Vec2::new(72.0, 30.0));
                                    if ui
                                        .add(reload_btn)
                                        .on_hover_text("Re-read config.toml now")
                                        .clicked()
                                    {
                                        self.try_reload_config_from_disk(true);
                                    }
                                },
                            );
                        });

                        ui.add_space(10.0);
                        ui.label(
                            RichText::new(
                                "Tip: saving a valid fix in your editor will automatically reload this window.",
                            )
                                .small()
                                .weak(),
                        );
                    });
                });
        });
    }

    fn render_error_footer(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.horizontal(|ui| {
            if let Some((ref msg, is_err)) = self.feedback {
                let color = if is_err {
                    Color32::from_rgb(0xF8, 0x71, 0x71)
                } else {
                    Color32::from_rgb(0x4A, 0xDE, 0x80)
                };
                ui.label(RichText::new(msg).color(color));
            } else {
                ui.label(
                    RichText::new(format!("v{}", env!("CARGO_PKG_VERSION")))
                        .small()
                        .weak(),
                );
            }

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("Close").clicked() {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            });
        });
    }
}

impl eframe::App for SettingsApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        ctx.request_repaint_after(Duration::from_millis(500));

        let now = Local::now().naive_local();
        self.poll_live_status();
        self.sync_window_icon(ctx, now);

        let panel_fill = ctx.style().visuals.panel_fill;
        let footer_fill = Color32::from_rgb(0x11, 0x12, 0x15);

        egui::TopBottomPanel::top("header")
            .show_separator_line(false)
            .frame(
                egui::Frame::none()
                    .fill(panel_fill)
                    .inner_margin(egui::Margin {
                        left: 14.0,
                        right: 14.0,
                        top: 12.0,
                        bottom: 4.0,
                    }),
            )
            .show(ctx, |ui| {
                self.render_header(ui, now);
            });

        if self.config_load_error.is_some() {
            egui::TopBottomPanel::bottom("footer")
                .show_separator_line(false)
                .frame(
                    egui::Frame::none()
                        .fill(footer_fill)
                        .inner_margin(egui::Margin {
                            left: 14.0,
                            right: 14.0,
                            top: 10.0,
                            bottom: 10.0,
                        }),
                )
                .show(ctx, |ui| {
                    self.render_error_footer(ui, ctx);
                });

            egui::CentralPanel::default()
                .frame(
                    egui::Frame::none()
                        .fill(panel_fill)
                        .inner_margin(egui::Margin::symmetric(14.0, 6.0)),
                )
                .show(ctx, |ui| {
                    self.render_config_error_screen(ui);
                });
            return;
        }

        egui::TopBottomPanel::bottom("footer")
            .show_separator_line(false)
            .frame(
                egui::Frame::none()
                    .fill(footer_fill)
                    .inner_margin(egui::Margin {
                        left: 14.0,
                        right: 14.0,
                        top: 10.0,
                        bottom: 10.0,
                    }),
            )
            .show(ctx, |ui| {
                self.render_footer(ui, ctx);
            });

        let mut changed = false;

        egui::TopBottomPanel::bottom("controls")
            .show_separator_line(false)
            .frame(
                egui::Frame::none()
                    .fill(panel_fill)
                    .inner_margin(egui::Margin {
                        left: 14.0,
                        right: 14.0,
                        top: 6.0,
                        bottom: 8.0,
                    }),
            )
            .show(ctx, |ui| {
                changed |= self.render_controls_section(ui, now);
            });

        egui::CentralPanel::default()
            .frame(
                egui::Frame::none()
                    .fill(panel_fill)
                    .inner_margin(egui::Margin::symmetric(14.0, 6.0)),
            )
            .show(ctx, |ui| {
                self.render_timeline_section(ui, now);
                ui.add_space(10.0);
                changed |= self.render_rules_section(ui);
            });

        if changed {
            self.feedback = None;
            self.recompute();
        }
    }
}

/// Reads `config.toml` with a brief retry in case an external editor is mid-save.
fn load_config_with_retry(paths: &AppPaths) -> Result<Option<Config>, String> {
    match paths.load_config() {
        Ok(cfg) => Ok(cfg),
        Err(_) => {
            std::thread::sleep(Duration::from_millis(60));
            paths.load_config().map_err(|err| err.to_string())
        }
    }
}

/// Renders a crisp vector clock button next to the time input and a compact slider popup.
fn render_time_picker_button(ui: &mut egui::Ui, idx: usize, at: &mut String) -> bool {
    let popup_id = ui.make_persistent_id(("time_picker_popup", idx));
    let btn_resp = ui
        .add(egui::Button::new("").min_size(Vec2::new(22.0, 20.0)))
        .on_hover_text("Pick time");

    let center = btn_resp.rect.center();
    let icon_color = if btn_resp.hovered() {
        Color32::WHITE
    } else {
        Color32::from_rgb(0xCB, 0xD5, 0xE1)
    };
    let painter = ui.painter();
    painter.circle_stroke(center, 5.5_f32, Stroke::new(1.2_f32, icon_color));
    painter.line_segment(
        [center, Pos2::new(center.x, center.y - 3.3)],
        Stroke::new(1.2_f32, icon_color),
    );
    painter.line_segment(
        [center, Pos2::new(center.x + 2.6, center.y + 1.0)],
        Stroke::new(1.2_f32, icon_color),
    );

    if btn_resp.clicked() {
        ui.memory_mut(|mem| mem.toggle_popup(popup_id));
    }

    let mut changed = false;
    egui::popup_below_widget(
        ui,
        popup_id,
        &btn_resp,
        egui::PopupCloseBehavior::CloseOnClickOutside,
        |ui| {
            let (mut hour, mut minute) = parse_hh_mm(at)
                .map(|m| ((m / 60) as u8, (m % 60) as u8))
                .unwrap_or((12, 0));

            ui.set_width(224.0);
            ui.spacing_mut().slider_width = 136.0;

            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(format!("{hour:02}:{minute:02}"))
                        .monospace()
                        .strong()
                        .size(14.0),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.small_button("Done").clicked() {
                        ui.memory_mut(|mem| mem.close_popup());
                    }
                });
            });

            ui.add_space(4.0);

            egui::Grid::new(("time_picker_grid", idx))
                .num_columns(2)
                .spacing([8.0, 6.0])
                .show(ui, |ui| {
                    ui.label(RichText::new("Hour").small().weak());
                    if ui
                        .add(
                            egui::Slider::new(&mut hour, 0..=23)
                                .custom_formatter(|v, _| format!("{:02}", v.round() as u8)),
                        )
                        .changed()
                    {
                        changed = true;
                    }
                    ui.end_row();

                    ui.label(RichText::new("Min").small().weak());
                    if ui
                        .add(
                            egui::Slider::new(&mut minute, 0..=59)
                                .custom_formatter(|v, _| format!("{:02}", v.round() as u8)),
                        )
                        .changed()
                    {
                        changed = true;
                    }
                    ui.end_row();
                });

            ui.add_space(6.0);

            ui.horizontal(|ui| {
                ui.label(RichText::new("Quick:").small().weak());
                for preset in [0u8, 15, 30, 45] {
                    let selected = minute == preset;
                    let btn = egui::Button::new(
                        RichText::new(format!(":{preset:02}"))
                            .monospace()
                            .size(11.0)
                            .color(if selected {
                                Color32::WHITE
                            } else {
                                Color32::from_rgb(0xD1, 0xD5, 0xDB)
                            }),
                    )
                    .fill(if selected {
                        Color32::from_rgb(0x25, 0x63, 0xEB)
                    } else {
                        Color32::from_rgb(0x27, 0x2B, 0x33)
                    })
                    .min_size(Vec2::new(34.0, 20.0));

                    if ui.add(btn).clicked() {
                        minute = preset;
                        changed = true;
                    }
                }
            });

            if changed {
                *at = format!("{hour:02}:{minute:02}");
            }
        },
    );

    changed
}

/// Normalizes flexible user time inputs (`"3:00"`, `"9"`, `"9:5"`, `"0930"`) into canonical `"HH:MM"`.
fn normalize_time_input(input: &str) -> Option<String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }

    if let Some(total_min) = parse_hh_mm(trimmed) {
        return Some(format!("{:02}:{:02}", total_min / 60, total_min % 60));
    }

    if let Some((h_str, m_str)) = trimmed.split_once(':') {
        if (1..=2).contains(&h_str.len())
            && (1..=2).contains(&m_str.len())
            && h_str.bytes().all(|b| b.is_ascii_digit())
            && m_str.bytes().all(|b| b.is_ascii_digit())
        {
            let h: u16 = h_str.parse().ok()?;
            let m: u16 = m_str.parse().ok()?;
            if h <= 23 && m <= 59 {
                return Some(format!("{h:02}:{m:02}"));
            }
        }
        return None;
    }

    if trimmed.bytes().all(|b| b.is_ascii_digit()) {
        match trimmed.len() {
            1..=2 => {
                let h: u16 = trimmed.parse().ok()?;
                if h <= 23 {
                    return Some(format!("{h:02}:00"));
                }
            }
            3 => {
                let h: u16 = trimmed[..1].parse().ok()?;
                let m: u16 = trimmed[1..].parse().ok()?;
                if h <= 23 && m <= 59 {
                    return Some(format!("{h:02}:{m:02}"));
                }
            }
            4 => {
                let h: u16 = trimmed[..2].parse().ok()?;
                let m: u16 = trimmed[2..].parse().ok()?;
                if h <= 23 && m <= 59 {
                    return Some(format!("{h:02}:{m:02}"));
                }
            }
            _ => {}
        }
    }

    None
}

fn collect_highlighted_rule_indices(errors: &[ValidationError]) -> BTreeSet<usize> {
    let mut set = BTreeSet::new();
    for err in errors {
        match err {
            ValidationError::TransitionCollision {
                first_rule_index,
                second_rule_index,
                ..
            } => {
                set.insert(*first_rule_index);
                set.insert(*second_rule_index);
            }
            ValidationError::EmptyDays { rule_index }
            | ValidationError::DuplicateDayInRule { rule_index, .. } => {
                set.insert(*rule_index);
            }
            ValidationError::InvalidTime { .. }
            | ValidationError::InvalidPollInterval { .. }
            | ValidationError::InvalidSteamReadyDelay { .. } => {}
        }
    }
    set
}

fn summarize_validation_errors(errors: &[ValidationError]) -> Option<String> {
    if errors.is_empty() {
        return None;
    }

    let mut messages: Vec<String> = Vec::new();
    let mut collisions: BTreeMap<(usize, usize, String), Vec<Weekday>> = BTreeMap::new();

    for err in errors {
        match err {
            ValidationError::InvalidTime { rule_index, .. } => {
                messages.push(format!(
                    "Rule #{}: enter time as HH:MM (e.g. 09:30)",
                    rule_index + 1
                ));
            }
            ValidationError::EmptyDays { rule_index } => {
                messages.push(format!(
                    "Rule #{}: select at least one weekday",
                    rule_index + 1
                ));
            }
            ValidationError::DuplicateDayInRule { rule_index, day } => {
                messages.push(format!("Rule #{}: duplicate day {day}", rule_index + 1));
            }
            ValidationError::TransitionCollision {
                day,
                at,
                first_rule_index,
                second_rule_index,
            } => {
                collisions
                    .entry((*first_rule_index, *second_rule_index, at.clone()))
                    .or_default()
                    .push(*day);
            }
            ValidationError::InvalidPollInterval { .. }
            | ValidationError::InvalidSteamReadyDelay { .. } => {
                messages.push(err.to_string());
            }
        }
    }

    for ((first, second, at), mut days) in collisions {
        days.sort();
        days.dedup();
        let days_str = days
            .iter()
            .map(|d| d.short_label())
            .collect::<Vec<_>>()
            .join(", ");
        messages.push(format!(
            "Rules #{} & #{} conflict at {at} ({days_str})",
            first + 1,
            second + 1
        ));
    }

    let first = messages.first()?.clone();
    let remaining = messages.len().saturating_sub(1);
    if remaining > 0 {
        Some(format!("{first} (+{remaining} more)"))
    } else {
        Some(first)
    }
}

fn pick_default_rule_time(existing: &[Rule]) -> String {
    for offset in 0..24u16 {
        let hour = (12 + offset) % 24;
        let candidate = format!("{hour:02}:00");
        if !existing.iter().any(|r| r.at == candidate) {
            return candidate;
        }
    }
    "12:00".to_string()
}

fn toggle_day(days: &mut Vec<Weekday>, day: Weekday) {
    if let Some(pos) = days.iter().position(|&d| d == day) {
        days.remove(pos);
    } else {
        days.push(day);
        days.sort();
    }
}

const fn status_bar_color(status: Status) -> Color32 {
    match status {
        Status::Online => Color32::from_rgb(0x38, 0xBD, 0xF8),
        Status::Invisible => Color32::from_rgb(0x6E, 0x76, 0x81),
        Status::Away => Color32::from_rgb(0xF5, 0x9E, 0x0B),
        Status::Offline => Color32::from_rgb(0xEF, 0x44, 0x44),
        Status::Manual => Color32::from_rgb(0x7C, 0x3A, 0xED),
    }
}

const fn status_text_color(status: Status) -> Color32 {
    match status {
        Status::Online => Color32::from_rgb(0x38, 0xBD, 0xF8),
        Status::Invisible => Color32::from_rgb(0xCB, 0xD5, 0xE1),
        Status::Away => Color32::from_rgb(0xFB, 0xBF, 0x24),
        Status::Offline => Color32::from_rgb(0xF8, 0x71, 0x71),
        Status::Manual => Color32::from_rgb(0xC4, 0xB5, 0xFD),
    }
}

fn draw_diagonal_stripes(painter: &egui::Painter, rect: Rect, step: f32) {
    let clipped = painter.with_clip_rect(rect);
    let stripe_color = Color32::from_rgba_unmultiplied(255, 255, 255, 36);
    let h = rect.height();
    let mut sx = rect.left() - h;
    while sx < rect.right() {
        clipped.line_segment(
            [Pos2::new(sx, rect.bottom()), Pos2::new(sx + h, rect.top())],
            Stroke::new(1.0_f32, stripe_color),
        );
        sx += step;
    }
}

fn format_minute(minute: u16) -> String {
    if minute >= MINUTES_PER_DAY {
        return "24:00".to_string();
    }
    format!("{:02}:{:02}", minute / 60, minute % 60)
}

fn build_icon_data(badge: TrayBadge) -> egui::IconData {
    let (rgba, size) = render_badge_rgba(badge);
    egui::IconData {
        rgba,
        width: size,
        height: size,
    }
}

fn read_file_stamp(path: &std::path::Path) -> Option<(SystemTime, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}
