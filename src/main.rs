//! Entry point: CLI dispatch (`--ui` vs daemon), logging, and Windows subsystem setup.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod engine;
mod model;
mod platform;
mod storage;
mod tray;
mod ui;

mod logging {
    use chrono::Local;
    use std::fs::{self, OpenOptions};
    use std::io::Write;
    use std::path::PathBuf;
    use std::sync::{Mutex, OnceLock};

    const MAX_LOG_BYTES: u64 = 512 * 1024;
    static LOG_STATE: OnceLock<Mutex<PathBuf>> = OnceLock::new();

    pub fn init(path: PathBuf) {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let _ = LOG_STATE.set(Mutex::new(path));
    }

    pub fn log_info(msg: &str) {
        let now = Local::now();
        #[cfg(debug_assertions)]
        eprintln!("[{}] {msg}", now.format("%H:%M:%S"));

        let Some(lock) = LOG_STATE.get() else {
            return;
        };
        let Ok(path) = lock.lock() else {
            return;
        };

        if let Ok(meta) = fs::metadata(&*path) {
            if meta.len() > MAX_LOG_BYTES {
                let backup = path.with_extension("log.old");
                let _ = fs::remove_file(&backup);
                let _ = fs::rename(&*path, &backup);
            }
        }

        if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(&*path) {
            let _ = writeln!(file, "[{}] {msg}", now.format("%Y-%m-%d %H:%M:%S"));
        }
    }
}

use logging::{init as init_logging, log_info};
use platform::{focus_existing_ui_window, NamedMutex};
use storage::AppPaths;

const DAEMON_MUTEX_NAME: &str = r"Local\SteamStatusScheduler_Daemon";
const UI_MUTEX_NAME: &str = r"Local\SteamStatusScheduler_UI";

fn main() {
    let paths = match AppPaths::resolve() {
        Ok(p) => p,
        Err(err) => {
            eprintln!("Failed to resolve app directories: {err}");
            std::process::exit(1);
        }
    };
    init_logging(paths.log_file());

    let args: Vec<String> = std::env::args().collect();
    let ui_mode = args.iter().any(|arg| arg == "--ui");
    let daemon_pid = args
        .windows(2)
        .find(|w| w[0] == "--daemon-pid")
        .and_then(|w| w[1].parse::<u32>().ok());

    if ui_mode {
        let _guard = match NamedMutex::try_acquire(UI_MUTEX_NAME) {
            Ok(Some(guard)) => guard,
            Ok(None) => {
                let focused = focus_existing_ui_window();
                log_info(&format!(
                    "Another --ui instance is already running (focused={focused}); exiting."
                ));
                return;
            }
            Err(err) => {
                log_info(&format!("Failed to acquire UI mutex: {err}"));
                std::process::exit(1);
            }
        };

        if let Err(err) = ui::run_ui(&paths, daemon_pid) {
            log_info(&format!("UI mode failed: {err}"));
            std::process::exit(1);
        }
    } else {
        let _guard = match NamedMutex::try_acquire(DAEMON_MUTEX_NAME) {
            Ok(Some(guard)) => guard,
            Ok(None) => {
                log_info("Another daemon instance is already running; exiting.");
                return;
            }
            Err(err) => {
                log_info(&format!("Failed to acquire daemon mutex: {err}"));
                std::process::exit(1);
            }
        };

        if let Err(err) = tray::run_daemon(paths) {
            log_info(&format!("Daemon terminated with error: {err}"));
            std::process::exit(1);
        }
    }
}
