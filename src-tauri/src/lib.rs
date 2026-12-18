// Skeleton stage: modules are wired gradually (sprint-1+), so unused items
// are expected. Remove this allow as the wiring lands.
#![allow(dead_code)]

pub mod brain;
pub mod capture;
pub mod commands;
pub mod config;
pub mod executor;
pub mod protocol;
pub mod session;
pub mod uia;
pub mod winapi;
pub mod winlist;

use std::sync::{Arc, Mutex};

pub struct AppState {
    pub config: Mutex<config::Config>,
    pub brain: Arc<brain::BrainSupervisor>,
    /// The live session's send handle while a session is up; None before
    /// the first send_task (the router owns the Session itself and drops it
    /// — with the capture pipeline — when the session closes).
    pub session: Mutex<Option<session::SessionHandle>>,
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();

    // Per-monitor DPI v2: global points are physical pixels, scale 1.
    winapi::init_dpi_awareness();

    let state = Arc::new(AppState {
        config: Mutex::new(config::Config::default()),
        brain: Arc::new(brain::BrainSupervisor::new()),
        session: Mutex::new(None),
    });

    tauri::Builder::default()
        .plugin(tauri_plugin_global_shortcut::Builder::new().build())
        .manage(state)
        .invoke_handler(tauri::generate_handler![
            commands::app_version,
            commands::get_config,
            commands::save_config,
            commands::brain_status,
            commands::start_brain,
            commands::stop_brain,
            commands::send_task,
            commands::confirm,
            commands::set_mode,
            commands::stop_task,
            commands::doctor,
            commands::list_target_apps,
        ])
        .setup(|_app| {
            // TODO(sprint-0):
            // - load config.toml into state (config::Config::load);
            // - register global shortcuts via tauri-plugin-global-shortcut
            //   (command box: config.shortcuts.command_box;
            //    push-to-talk hold/release: config.shortcuts.talk);
            // - start the brain when config.brain.auto_start and nothing listens;
            // - tray menu: Open / Settings / History / Doctor / Quit.
            log::info!("freefall-win-gui started");
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
