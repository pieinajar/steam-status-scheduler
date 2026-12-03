//! System tray icon, context menu event loop, config/state hot-reload watchers, and daemon ticker.

use crate::engine::{
    reconcile, validate_and_compile, CompiledSchedule, ReconcileDecision, SkipReason,
};
use crate::logging::log_info;
use crate::model::{Config, RuntimeState, Status};
use crate::platform::{
    detect_steam, dispatch_steam_uri, is_autostart_enabled, open_path_in_shell,
    set_autostart_enabled, spawn_ui_process, HiddenMessageWindow, WindowEvent, WindowWakeHandle,
};
use crate::storage::AppPaths;
use chrono::{Duration, Local, NaiveDateTime};
use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};
use std::ffi::OsStr;
use std::path::Path;
use std::sync::{mpsc, Arc, Mutex};
use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem, Submenu};
use tray_icon::{Icon, MouseButton, TrayIcon, TrayIconBuilder, TrayIconEvent};

const MENU_OPEN_SETTINGS: &str = "open_settings";
const MENU_FORCE_SYNC: &str = "force_sync";
const MENU_SKIP_NEXT: &str = "skip_next";
const MENU_PAUSE_1H: &str = "pause_1h";
const MENU_PAUSE_2H: &str = "pause_2h";
const MENU_PAUSE_INDEF: &str = "pause_indef";
const MENU_PAUSE_RESUME: &str = "pause_resume";
const MENU_AUTOSTART: &str = "autostart";
const MENU_OPEN_CONFIG_DIR: &str = "open_config_dir";
const MENU_OPEN_LOG: &str = "open_log";
const MENU_EXIT: &str = "exit";

#[derive(Debug)]
enum DaemonSignal {
    Tick,
    PowerResume,
    ConfigChanged,
    StateChanged,
    Menu(String),
    TrayDoubleClick,
    SyncAutostart,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayBadge {
    Online,
    Invisible,
    Away,
    Offline,
    Manual,
    Paused,
    Error,
}

#[derive(Clone)]
struct SignalSender {
    tx: Arc<Mutex<mpsc::Sender<DaemonSignal>>>,
    wake: WindowWakeHandle,
}

impl SignalSender {
    fn send(&self, signal: DaemonSignal) {
        if let Ok(guard) = self.tx.lock() {
            let _ = guard.send(signal);
        }
        self.wake.wake();
    }
}

struct Daemon {
    paths: AppPaths,
    config: Config,
    schedule: Option<CompiledSchedule>,
    config_error: Option<String>,
    state: RuntimeState,
    steam_running: bool,
    tray_icon: TrayIcon,
    status_item: MenuItem,
    skip_next_item: CheckMenuItem,
    autostart_item: CheckMenuItem,
    last_badge: Option<TrayBadge>,
    last_tooltip: String,
    last_status_text: String,
    last_skip_item_text: String,
    last_skip_item_enabled: bool,
    last_skip_reason: Option<SkipReason>,
    should_exit: bool,
}

pub fn run_daemon(paths: AppPaths) -> Result<(), Box<dyn std::error::Error>> {
    let (config, schedule, config_error, created) = match paths.load_or_create_config() {
        Ok((cfg, created)) => {
            if created {
                log_info(&format!(
                    "Created initial sample config at {}",
                    paths.config_file().display()
                ));
            }
            let (schedule, config_error) = compile_config(&cfg);
            if let Some(ref err) = config_error {
                log_info(&format!("Initial config.toml has validation errors: {err}"));
            }
            (cfg, schedule, config_error, created)
        }
        Err(err) => {
            let err_msg = err.to_string();
            log_info(&format!(
                "Failed to load config.toml on startup (entering error state): {err_msg}"
            ));
            (Config::default(), None, Some(err_msg), false)
        }
    };

    let state = paths.load_state().unwrap_or_else(|err| {
        log_info(&format!(
            "Failed to read state.json (starting fresh): {err}"
        ));
        RuntimeState::default()
    });

    let (tx, rx) = mpsc::channel::<DaemonSignal>();
    let tx = Arc::new(Mutex::new(tx));

    let tx_for_wnd = Arc::clone(&tx);
    let window = HiddenMessageWindow::create(move |event| match event {
        WindowEvent::TimerTick => {
            if let Ok(guard) = tx_for_wnd.lock() {
                let _ = guard.send(DaemonSignal::Tick);
            }
        }
        WindowEvent::PowerResume => {
            if let Ok(guard) = tx_for_wnd.lock() {
                let _ = guard.send(DaemonSignal::PowerResume);
            }
        }
        WindowEvent::Wake => {}
    })?;

    let signal_sender = SignalSender {
        tx: Arc::clone(&tx),
        wake: window.wake_handle(),
    };

    // Route tray menu clicks and double-clicks into our main message loop.
    let menu_sender = signal_sender.clone();
    MenuEvent::set_event_handler(Some(move |event: MenuEvent| {
        menu_sender.send(DaemonSignal::Menu(event.id().0.clone()));
    }));

    let tray_sender = signal_sender.clone();
    TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| match event {
        TrayIconEvent::DoubleClick {
            button: MouseButton::Left,
            ..
        } => {
            tray_sender.send(DaemonSignal::TrayDoubleClick);
        }
        TrayIconEvent::Enter { .. } => {
            tray_sender.send(DaemonSignal::SyncAutostart);
        }
        _ => {}
    }));

    // Build tray context menu.
    let status_item = MenuItem::new("Initializing...", false, None);
    let open_settings = MenuItem::with_id(MENU_OPEN_SETTINGS, "Open Settings...", true, None);
    let force_sync = MenuItem::with_id(MENU_FORCE_SYNC, "Force Sync Now", true, None);
    let skip_next_item =
        CheckMenuItem::with_id(MENU_SKIP_NEXT, "Skip Next Transition", false, false, None);

    let pause_submenu = Submenu::new("Pause", true);
    pause_submenu.append(&MenuItem::with_id(MENU_PAUSE_1H, "For 1 hour", true, None))?;
    pause_submenu.append(&MenuItem::with_id(MENU_PAUSE_2H, "For 2 hours", true, None))?;
    pause_submenu.append(&MenuItem::with_id(
        MENU_PAUSE_INDEF,
        "Indefinitely",
        true,
        None,
    ))?;
    pause_submenu.append(&PredefinedMenuItem::separator())?;
    pause_submenu.append(&MenuItem::with_id(MENU_PAUSE_RESUME, "Resume", true, None))?;

    let autostart_item = CheckMenuItem::with_id(
        MENU_AUTOSTART,
        "Start with Windows",
        true,
        is_autostart_enabled(),
        None,
    );
    let open_config_dir = MenuItem::with_id(MENU_OPEN_CONFIG_DIR, "Open Config Folder", true, None);
    let open_log = MenuItem::with_id(MENU_OPEN_LOG, "Open Log File", true, None);
    let exit_item = MenuItem::with_id(MENU_EXIT, "Exit", true, None);

    let menu = Menu::new();
    menu.append(&status_item)?;
    menu.append(&PredefinedMenuItem::separator())?;
    menu.append(&open_settings)?;
    menu.append(&force_sync)?;
    menu.append(&skip_next_item)?;
    menu.append(&pause_submenu)?;
    menu.append(&PredefinedMenuItem::separator())?;
    menu.append(&autostart_item)?;
    menu.append(&open_config_dir)?;
    menu.append(&open_log)?;
    menu.append(&PredefinedMenuItem::separator())?;
    menu.append(&exit_item)?;

    let initial_icon = build_badge_icon(TrayBadge::Manual)?;
    let tray_icon = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_menu_on_left_click(false)
        .with_tooltip("Steam Status Scheduler")
        .with_icon(initial_icon)
        .build()?;

    // Watch both config.toml and state.json directories for atomic-rename updates from --ui.
    let _config_watcher = start_file_watcher(
        &paths.config_dir,
        "config.toml",
        signal_sender.clone(),
        || DaemonSignal::ConfigChanged,
    );
    let _state_watcher =
        start_file_watcher(&paths.data_dir, "state.json", signal_sender.clone(), || {
            DaemonSignal::StateChanged
        });

    let poll_interval = if config_error.is_none() {
        config.settings.poll_interval_secs
    } else {
        crate::model::DEFAULT_POLL_INTERVAL_SECS
    };
    window.set_poll_interval_secs(poll_interval);

    let mut daemon = Daemon {
        paths,
        config,
        schedule,
        config_error,
        state,
        steam_running: false,
        tray_icon,
        status_item,
        skip_next_item,
        autostart_item,
        last_badge: None,
        last_tooltip: String::new(),
        last_status_text: String::new(),
        last_skip_item_text: "Skip Next Transition".to_string(),
        last_skip_item_enabled: false,
        last_skip_reason: None,
        should_exit: false,
    };

    log_info("Daemon started.");
    daemon.reconcile_now(false, "startup");
    if created {
        daemon.open_settings();
    }

    window.run_message_loop(|| {
        let mut needs_config_reload = false;
        let mut needs_state_reload = false;
        let mut needs_tick = false;
        let mut resume_event = false;

        while let Ok(signal) = rx.try_recv() {
            match signal {
                DaemonSignal::Tick => needs_tick = true,
                DaemonSignal::PowerResume => resume_event = true,
                DaemonSignal::ConfigChanged => needs_config_reload = true,
                DaemonSignal::StateChanged => needs_state_reload = true,
                DaemonSignal::TrayDoubleClick => daemon.open_settings(),
                DaemonSignal::Menu(id) => daemon.handle_menu_click(&id, &window),
                DaemonSignal::SyncAutostart => {
                    daemon.autostart_item.set_checked(is_autostart_enabled());
                }
            }
        }

        if daemon.should_exit {
            window.request_quit();
            return;
        }

        if needs_config_reload {
            daemon.reload_config(&window);
        }
        if needs_state_reload {
            daemon.reload_state();
        }
        if resume_event {
            log_info("System wake-up detected (WM_POWERBROADCAST); reconciling.");
            daemon.reconcile_now(false, "wake");
        } else if needs_tick {
            daemon.reconcile_now(false, "tick");
        }
    });

    log_info("Daemon exited cleanly.");
    Ok(())
}

impl Daemon {
    fn handle_menu_click(&mut self, id: &str, window: &HiddenMessageWindow) {
        let now = Local::now().naive_local();
        match id {
            MENU_OPEN_SETTINGS => self.open_settings(),
            MENU_FORCE_SYNC => {
                log_info("Manual 'Force Sync Now' requested.");
                self.reconcile_now(true, "force");
            }
            MENU_SKIP_NEXT => {
                self.toggle_skip_next(now);
            }
            MENU_PAUSE_1H => {
                self.set_pause(Some(now + Duration::hours(1)), false);
            }
            MENU_PAUSE_2H => {
                self.set_pause(Some(now + Duration::hours(2)), false);
            }
            MENU_PAUSE_INDEF => {
                self.set_pause(None, true);
            }
            MENU_PAUSE_RESUME => {
                self.state.clear_pause();
                self.persist_state();
                self.last_skip_reason = None;
                log_info("Scheduler resumed.");
                self.reconcile_now(false, "resume");
            }
            MENU_AUTOSTART => {
                let desired = self.autostart_item.is_checked();
                match set_autostart_enabled(desired) {
                    Ok(()) => {
                        log_info(&format!("Windows autostart set to {desired}."));
                    }
                    Err(err) => {
                        log_info(&format!("Failed to update Windows autostart: {err}"));
                        self.autostart_item.set_checked(is_autostart_enabled());
                    }
                }
            }
            MENU_OPEN_CONFIG_DIR => {
                let _ = std::fs::create_dir_all(&self.paths.config_dir);
                if let Err(err) = open_path_in_shell(&self.paths.config_dir) {
                    log_info(&format!("Failed to open config folder: {err}"));
                }
            }
            MENU_OPEN_LOG => {
                let log_path = self.paths.log_file();
                if let Err(err) = open_path_in_shell(&log_path) {
                    log_info(&format!("Failed to open log file: {err}"));
                }
            }
            MENU_EXIT => {
                self.should_exit = true;
                window.request_quit();
            }
            _ => {}
        }
    }

    fn open_settings(&self) {
        if let Err(err) = spawn_ui_process() {
            log_info(&format!("Failed to launch --ui process: {err}"));
        }
    }

    fn set_pause(&mut self, until: Option<NaiveDateTime>, indefinitely: bool) {
        self.state.paused_until = until;
        self.state.paused_indefinitely = indefinitely;
        self.persist_state();
        self.last_skip_reason = None;
        if indefinitely {
            log_info("Scheduler paused indefinitely.");
        } else if let Some(u) = until {
            log_info(&format!(
                "Scheduler paused until {}.",
                u.format("%Y-%m-%d %H:%M")
            ));
        }
        self.steam_running = detect_steam().is_some();
        self.refresh_tray_visuals(Local::now().naive_local());
    }

    fn toggle_skip_next(&mut self, now: NaiveDateTime) {
        let desired = self.skip_next_item.is_checked();
        if !desired {
            self.state.clear_skip();
            self.persist_state();
            self.last_skip_reason = None;
            log_info("Cancelled skipped transition.");
            self.reconcile_now(false, "cancel_skip");
            return;
        }

        let Some(ref schedule) = self.schedule else {
            log_info("Cannot skip next transition: no valid schedule.");
            self.refresh_tray_visuals(now);
            return;
        };

        if let Some(n) = schedule.resolve_next_actionable(now) {
            log_info(&format!(
                "Queued skip for next transition: {} ({} {}, key {}).",
                n.status,
                n.transition.day,
                n.transition.format_hh_mm(),
                n.occurrence_key
            ));
            self.state.skipped_occurrence = Some(n.occurrence_key);
            self.persist_state();
            self.last_skip_reason = None;
            self.steam_running = detect_steam().is_some();
        } else {
            log_info("Cannot skip next transition: no upcoming actionable rules.");
        }

        self.refresh_tray_visuals(now);
    }

    fn prune_invalid_skip(&mut self, now: NaiveDateTime) {
        let Some(ref skipped) = self.state.skipped_occurrence else {
            return;
        };
        let Some(ref schedule) = self.schedule else {
            return;
        };
        let matches_active = schedule
            .resolve_active(now)
            .is_some_and(|a| a.status != Status::Manual && a.occurrence_key == *skipped);
        let matches_next = schedule
            .resolve_next_actionable(now)
            .is_some_and(|n| n.occurrence_key == *skipped);
        if !matches_active && !matches_next {
            self.state.clear_skip();
            self.persist_state();
            log_info("Cleared skipped transition after schedule change.");
        }
    }

    fn reload_config(&mut self, window: &HiddenMessageWindow) {
        // Brief retry in case an external editor is mid-save.
        let loaded = match self.paths.load_config() {
            Ok(Some(cfg)) => Ok(cfg),
            Ok(None) => return,
            Err(_) => {
                std::thread::sleep(std::time::Duration::from_millis(60));
                match self.paths.load_config() {
                    Ok(Some(cfg)) => Ok(cfg),
                    Ok(None) => return,
                    Err(err) => Err(err.to_string()),
                }
            }
        };

        self.autostart_item.set_checked(is_autostart_enabled());

        match loaded {
            Ok(new_cfg) => {
                if new_cfg == self.config && self.config_error.is_none() {
                    return;
                }
                let had_error = self.config_error.is_some();
                let (schedule, config_error) = compile_config(&new_cfg);
                if let Some(ref err) = config_error {
                    log_info(&format!(
                        "Reloaded config.toml has validation errors: {err}"
                    ));
                } else {
                    log_info(&format!(
                        "Hot-reloaded config.toml ({} weekly transitions).",
                        schedule.as_ref().map_or(0, |s| s.transitions().len())
                    ));
                    if had_error
                        || new_cfg.settings.poll_interval_secs
                            != self.config.settings.poll_interval_secs
                    {
                        window.set_poll_interval_secs(new_cfg.settings.poll_interval_secs);
                    }
                }

                self.config = new_cfg;
                self.schedule = schedule;
                self.config_error = config_error;
                self.last_skip_reason = None;
                self.prune_invalid_skip(Local::now().naive_local());
                self.reconcile_now(false, "config_reload");
            }
            Err(err) => {
                log_info(&format!("Failed to reload config.toml: {err}"));
                self.schedule = None;
                self.config_error = Some(err);
                self.steam_running = detect_steam().is_some();
                self.refresh_tray_visuals(Local::now().naive_local());
            }
        }
    }

    fn reload_state(&mut self) {
        let loaded = match self.paths.load_state() {
            Ok(s) => Ok(s),
            Err(_) => {
                std::thread::sleep(std::time::Duration::from_millis(60));
                self.paths.load_state()
            }
        };

        self.autostart_item.set_checked(is_autostart_enabled());

        match loaded {
            Ok(new_state) => {
                if new_state == self.state {
                    return;
                }
                log_info("Synced state.json updated by Settings UI.");
                self.state = new_state;
                self.last_skip_reason = None;
                self.reconcile_now(false, "state_sync");
            }
            Err(err) => {
                log_info(&format!("Failed to reload state.json: {err}"));
            }
        }
    }

    fn reconcile_now(&mut self, force: bool, reason: &str) {
        let now = Local::now().naive_local();

        // Keep tray autostart checkmark synced even if changed from Settings UI or Registry.
        self.autostart_item.set_checked(is_autostart_enabled());

        // Automatically clear an expired timed pause so state.json stays clean.
        if !self.state.paused_indefinitely
            && self.state.paused_until.is_some_and(|until| now >= until)
        {
            self.state.paused_until = None;
            self.persist_state();
            self.last_skip_reason = None;
            log_info("Scheduled pause expired; resuming reconciliation.");
        }

        // Automatically clear a skipped transition once a newer transition becomes active.
        if let Some(ref schedule) = self.schedule {
            if let Some(active) = schedule.resolve_active(now) {
                if self
                    .state
                    .skipped_occurrence
                    .as_deref()
                    .is_some_and(|skipped| skipped < active.occurrence_key.as_str())
                {
                    self.state.clear_skip();
                    self.persist_state();
                    self.last_skip_reason = None;
                    log_info("Cleared expired skipped transition.");
                }
            }
        }

        let steam = detect_steam();
        self.steam_running = steam.is_some();

        if let Some(ref schedule) = self.schedule {
            let decision = reconcile(
                now,
                schedule,
                &self.config.settings,
                &self.state,
                steam,
                force,
            );

            match decision {
                ReconcileDecision::Apply {
                    steam_pid,
                    occurrence_key,
                    status,
                    uri,
                } => {
                    log_info(&format!(
                        "[{reason}] Applying {status} ({uri}) for Steam PID {steam_pid} (occurrence {occurrence_key})."
                    ));
                    match dispatch_steam_uri(uri) {
                        Ok(()) => {
                            if self.state.is_occurrence_skipped(&occurrence_key) {
                                self.state.clear_skip();
                            }
                            self.state.record_applied(steam_pid, occurrence_key, status);
                            self.persist_state();
                            self.last_skip_reason = Some(SkipReason::AlreadyApplied);
                        }
                        Err(err) => {
                            self.last_skip_reason = None;
                            log_info(&format!("Failed to dispatch Steam URI '{uri}': {err}"));
                        }
                    }
                }
                ReconcileDecision::Skip(skip_reason) => {
                    let changed = self
                        .last_skip_reason
                        .as_ref()
                        .is_none_or(|prev| !is_same_skip(prev, &skip_reason));
                    if force || changed {
                        log_info(&format!("[{reason}] Skipped: {skip_reason:?}"));
                        self.last_skip_reason = Some(skip_reason);
                    }
                }
            }
        }

        self.refresh_tray_visuals(now);
    }

    fn refresh_tray_visuals(&mut self, now: NaiveDateTime) {
        let badge = resolve_live_badge(
            self.schedule.as_ref(),
            self.config_error.is_some(),
            &self.state,
            self.steam_running,
            now,
        );

        let active = self.schedule.as_ref().and_then(|s| s.resolve_active(now));
        let active_skipped = active.as_ref().is_some_and(|a| {
            a.status != Status::Manual && self.state.is_occurrence_skipped(&a.occurrence_key)
        });

        let next = self.schedule.as_ref().and_then(|s| s.resolve_next(now));
        let next_actionable = self
            .schedule
            .as_ref()
            .and_then(|s| s.resolve_next_actionable(now));
        let next_actionable_skipped = next_actionable
            .as_ref()
            .is_some_and(|n| self.state.is_occurrence_skipped(&n.occurrence_key));

        let (skip_item_text, skip_item_enabled, skip_item_checked) = if self.config_error.is_some()
        {
            ("Skip Next Transition".to_string(), false, false)
        } else if active_skipped {
            let status_label = active.as_ref().map_or("active", |a| a.status.label());
            (format!("Skip Current ({status_label})"), true, true)
        } else if let Some(ref n) = next_actionable {
            (
                format!(
                    "Skip Next ({} {} {})",
                    n.status,
                    n.transition.day,
                    n.transition.format_hh_mm()
                ),
                true,
                next_actionable_skipped,
            )
        } else {
            ("Skip Next Transition".to_string(), false, false)
        };

        let next_menu_part = next
            .as_ref()
            .map(|n| {
                let tag = if self.state.is_occurrence_skipped(&n.occurrence_key) {
                    ", skipping"
                } else {
                    ""
                };
                format!(
                    " (Next: {} {} {}{tag})",
                    n.status,
                    n.transition.day,
                    n.transition.format_hh_mm()
                )
            })
            .unwrap_or_default();

        let next_tip_line = next
            .as_ref()
            .map(|n| {
                let prefix = if self.state.is_occurrence_skipped(&n.occurrence_key) {
                    "Skip"
                } else {
                    "Next"
                };
                format!(
                    "\n{prefix}: {} ({} {})",
                    n.status,
                    n.transition.day,
                    n.transition.format_hh_mm()
                )
            })
            .unwrap_or_default();

        let (status_text, tooltip) = if self.config_error.is_some() {
            (
                "Config error (open Settings to fix)".to_string(),
                "Steam Scheduler: Config error\nOpen Settings to fix".to_string(),
            )
        } else if !self.steam_running {
            let menu_detail = if self.state.is_paused(now) {
                "Steam not running, paused"
            } else {
                "Steam not running"
            };
            let tip_status = if self.state.is_paused(now) {
                "Steam off (paused)"
            } else {
                "Steam off"
            };
            (
                format!("Current status: Offline ({menu_detail}){next_menu_part}"),
                format!("Steam Scheduler: {tip_status}{next_tip_line}"),
            )
        } else if self.state.is_paused(now) {
            let pause_desc = if self.state.paused_indefinitely {
                "Paused indefinitely".to_string()
            } else if let Some(until) = self.state.paused_until {
                format!("Paused until {}", until.format("%H:%M"))
            } else {
                "Paused".to_string()
            };
            let tip_pause = if self.state.paused_indefinitely {
                "Paused".to_string()
            } else {
                pause_desc.clone()
            };
            (
                format!("Current status: {pause_desc}"),
                format!("Steam Scheduler: {tip_pause}{next_tip_line}"),
            )
        } else if active_skipped {
            let active_label = active.as_ref().map_or("transition", |a| a.status.label());
            (
                format!("Current status: Skipped ({active_label}){next_menu_part}"),
                format!("Steam Scheduler: Skipped{next_tip_line}"),
            )
        } else if let Some(ref a) = active {
            let active_label = a.status.label();
            (
                format!("Current status: {active_label}{next_menu_part}"),
                format!("Steam Scheduler: {active_label}{next_tip_line}"),
            )
        } else {
            (
                "Current status: No rules".to_string(),
                "Steam Scheduler: No rules".to_string(),
            )
        };

        if self.last_badge != Some(badge) {
            if let Ok(icon) = build_badge_icon(badge) {
                let _ = self.tray_icon.set_icon(Some(icon));
                self.last_badge = Some(badge);
            }
        }

        if self.last_tooltip != tooltip {
            let _ = self.tray_icon.set_tooltip(Some(&tooltip));
            self.last_tooltip = tooltip;
        }

        if self.last_status_text != status_text {
            self.status_item.set_text(&status_text);
            self.last_status_text = status_text;
        }

        if self.last_skip_item_text != skip_item_text {
            self.skip_next_item.set_text(&skip_item_text);
            self.last_skip_item_text = skip_item_text;
        }

        if self.last_skip_item_enabled != skip_item_enabled {
            self.skip_next_item.set_enabled(skip_item_enabled);
            self.last_skip_item_enabled = skip_item_enabled;
        }

        if self.skip_next_item.is_checked() != skip_item_checked {
            self.skip_next_item.set_checked(skip_item_checked);
        }
    }

    fn persist_state(&self) {
        if let Err(err) = self.paths.save_state(&self.state) {
            log_info(&format!("Failed to save state.json: {err}"));
        }
    }
}

fn compile_config(config: &Config) -> (Option<CompiledSchedule>, Option<String>) {
    match validate_and_compile(config) {
        Ok(schedule) => (Some(schedule), None),
        Err(errs) => {
            let joined = errs
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("; ");
            (None, Some(joined))
        }
    }
}

fn start_file_watcher<F>(
    dir: &Path,
    file_name: &str,
    sender: SignalSender,
    make_signal: F,
) -> Option<RecommendedWatcher>
where
    F: Fn() -> DaemonSignal + Send + Sync + 'static,
{
    let _ = std::fs::create_dir_all(dir);
    let target_name = OsStr::new(file_name).to_os_string();

    let watcher_res = notify::recommended_watcher(move |res: notify::Result<Event>| {
        if let Ok(event) = res {
            let touches_target = event
                .paths
                .iter()
                .any(|p| p.file_name() == Some(target_name.as_os_str()));
            if touches_target {
                sender.send(make_signal());
            }
        }
    });

    match watcher_res {
        Ok(mut watcher) => {
            if let Err(err) = watcher.watch(dir, RecursiveMode::NonRecursive) {
                log_info(&format!(
                    "Failed to watch directory {} for {file_name}: {err}",
                    dir.display()
                ));
                return None;
            }
            Some(watcher)
        }
        Err(err) => {
            log_info(&format!(
                "Failed to initialize file watcher for {file_name}: {err}"
            ));
            None
        }
    }
}

fn is_same_skip(a: &SkipReason, b: &SkipReason) -> bool {
    match (a, b) {
        (SkipReason::SteamWarmingUp { .. }, SkipReason::SteamWarmingUp { .. }) => true,
        _ => a == b,
    }
}

const fn badge_for_status(status: Status) -> TrayBadge {
    match status {
        Status::Online => TrayBadge::Online,
        Status::Invisible => TrayBadge::Invisible,
        Status::Away => TrayBadge::Away,
        Status::Offline => TrayBadge::Offline,
        Status::Manual => TrayBadge::Manual,
    }
}

/// Shared badge resolver so the tray icon and `--ui` window icon stay 1:1 in sync.
pub fn resolve_live_badge(
    schedule: Option<&CompiledSchedule>,
    has_config_error: bool,
    state: &RuntimeState,
    steam_running: bool,
    now: NaiveDateTime,
) -> TrayBadge {
    if has_config_error {
        return TrayBadge::Error;
    }
    if !steam_running {
        return TrayBadge::Offline;
    }
    if state.is_paused(now) {
        return TrayBadge::Paused;
    }
    match schedule.and_then(|s| s.resolve_active(now)) {
        Some(active)
            if active.status != Status::Manual
                && state.is_occurrence_skipped(&active.occurrence_key) =>
        {
            TrayBadge::Paused
        }
        Some(active) => badge_for_status(active.status),
        None => TrayBadge::Manual,
    }
}

/// Procedurally renders a crisp 32x32 RGBA badge shared by tray icon and settings window icon.
pub fn render_badge_rgba(badge: TrayBadge) -> (Vec<u8>, u32) {
    const SIZE: u32 = 32;
    let mut rgba = vec![0u8; (SIZE * SIZE * 4) as usize];

    let fill: [u8; 3] = match badge {
        TrayBadge::Online => [0x38, 0xBD, 0xF8],    // Steam sky-blue
        TrayBadge::Invisible => [0x8B, 0x94, 0x9E], // Slate gray
        TrayBadge::Away => [0xF5, 0x9E, 0x0B],      // Amber
        TrayBadge::Offline => [0xEF, 0x44, 0x44],   // Crimson
        TrayBadge::Manual => [0x7C, 0x3A, 0xED],    // Hollow violet ring
        TrayBadge::Paused => [0x7C, 0x3A, 0xED],    // Violet pause badge
        TrayBadge::Error => [0xDC, 0x26, 0x26],     // Alert red
    };
    let border: [u8; 3] = [0x14, 0x18, 0x20];

    let center = (SIZE as f32 - 1.0) / 2.0;
    let outer_r = 13.5f32;
    let inner_r = 11.0f32;
    let hollow_r = 6.2f32;

    for y in 0..SIZE {
        for x in 0..SIZE {
            let dx = x as f32 - center;
            let dy = y as f32 - center;
            let dist = (dx * dx + dy * dy).sqrt();

            let idx = ((y * SIZE + x) * 4) as usize;
            if dist > outer_r + 0.8 {
                continue;
            }

            let alpha = if dist <= outer_r {
                255u8
            } else {
                (((outer_r + 0.8 - dist) / 0.8).clamp(0.0, 1.0) * 255.0) as u8
            };

            let mut rgb = if dist > inner_r { border } else { fill };

            if badge == TrayBadge::Manual && dist < hollow_r {
                rgb = border;
            } else if badge == TrayBadge::Paused {
                let in_left_bar = (11..=14).contains(&x) && (10..=21).contains(&y);
                let in_right_bar = (17..=20).contains(&x) && (10..=21).contains(&y);
                if in_left_bar || in_right_bar {
                    rgb = [0xFF, 0xFF, 0xFF];
                }
            } else if badge == TrayBadge::Error {
                let in_stem = (14..=17).contains(&x) && (8..=17).contains(&y);
                let in_dot = (14..=17).contains(&x) && (20..=23).contains(&y);
                if in_stem || in_dot {
                    rgb = [0xFF, 0xFF, 0xFF];
                }
            }

            rgba[idx] = rgb[0];
            rgba[idx + 1] = rgb[1];
            rgba[idx + 2] = rgb[2];
            rgba[idx + 3] = alpha;
        }
    }

    (rgba, SIZE)
}

fn build_badge_icon(badge: TrayBadge) -> Result<Icon, tray_icon::BadIcon> {
    let (rgba, size) = render_badge_rgba(badge);
    Icon::from_rgba(rgba, size, size)
}
