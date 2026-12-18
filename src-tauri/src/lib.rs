// Skeleton stage: modules are wired gradually (sprint-1+), so unused items
// are expected. Remove this allow as the wiring lands.
#![allow(dead_code)]

pub mod audio;
pub mod brain;
pub mod capture;
pub mod commands;
pub mod config;
pub mod drive;
pub mod executor;
pub mod hooks;
pub mod protocol;
pub mod session;
pub mod uia;
pub mod winapi;
pub mod winlist;

use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

pub struct AppState {
    pub config: Mutex<config::Config>,
    pub brain: Arc<brain::BrainSupervisor>,
    /// The live session (send handle + the mode it was created with) while a
    /// session is up; None before the first send_task (the router owns the
    /// Session itself and drops it — with the capture pipeline — when the
    /// session closes).
    pub session: Mutex<Option<session::LiveSession>>,
    /// The push-to-talk recording (Sprint 3): one at a time, driven by the
    /// talk shortcut and the Command Box mic button.
    pub ptt: Mutex<commands::PttState>,
    /// The Stop button's request (Sprint 4): the router lets go of held
    /// drive input and drops the pending queue.
    pub ui_stop: Arc<AtomicBool>,
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();

    // Per-monitor DPI v2: global points are physical pixels, scale 1.
    winapi::init_dpi_awareness();

    // Settings first: the brain and the talk shortcut come from config.toml.
    let mut config = config::Config::default();
    if let Some(path) = config::Config::config_path() {
        match config::Config::load(&path) {
            Ok(loaded) => config = loaded,
            Err(e) => log::warn!("config: {e} (using defaults)"),
        }
    }

    let state = Arc::new(AppState {
        config: Mutex::new(config.clone()),
        brain: Arc::new(brain::BrainSupervisor::new()),
        session: Mutex::new(None),
        ptt: Mutex::new(commands::PttState::default()),
        ui_stop: Arc::new(AtomicBool::new(false)),
    });

    let talk = config.shortcuts.talk.clone();

    tauri::Builder::default()
        .plugin(tauri_plugin_global_shortcut::Builder::new().build())
        .manage(state.clone())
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
            commands::set_drive_consent,
            commands::stop_task,
            commands::doctor,
            commands::list_target_apps,
            commands::overlay_metrics,
            commands::minimize_window,
            commands::ptt_start,
            commands::ptt_stop,
        ])
        .setup(move |app| {
            // The overlay window: click-through, kept out of every screen
            // capture (the model never sees its own markers), sized to the
            // primary monitor.
            #[cfg(target_os = "windows")]
            {
                use tauri::{Manager, PhysicalPosition, PhysicalSize};
                if let Some(overlay) = app.get_webview_window("overlay") {
                    let _ = overlay.set_ignore_cursor_events(true);
                    if let Ok(hwnd) = overlay.hwnd() {
                        crate::winapi::set_window_excluded_from_capture(hwnd.0 as isize);
                    }
                    let bounds = crate::winlist::win32::primary_bounds();
                    let _ = overlay.set_position(PhysicalPosition::new(
                        bounds[0] as i32,
                        bounds[1] as i32,
                    ));
                    let _ = overlay.set_size(PhysicalSize::new(
                        bounds[2] as u32,
                        bounds[3] as u32,
                    ));
                }
            }

            // Push-to-talk (spec 3.11): hold = record, release = send. The
            // shortcut comes from config.toml (default Ctrl+Space); the
            // Command Box mic button drives the same two commands.
            use tauri_plugin_global_shortcut::{GlobalShortcutExt, ShortcutState};
            let ptt_state = state.clone();
            match app.global_shortcut().on_shortcut(
                talk.as_str(),
                move |app, _shortcut, event| {
                    match event.state {
                        ShortcutState::Pressed => {
                            let (app, st) = (app.clone(), ptt_state.clone());
                            tauri::async_runtime::spawn(async move {
                                if let Err(e) = commands::ptt_start_impl(app, st).await {
                                    log::warn!("ptt start: {e}");
                                }
                            });
                        }
                        ShortcutState::Released => {
                            let (app, st) = (app.clone(), ptt_state.clone());
                            tauri::async_runtime::spawn(async move {
                                if let Err(e) = commands::ptt_stop_impl(app, st).await {
                                    log::warn!("ptt stop: {e}");
                                }
                            });
                        }
                    }
                },
            ) {
                Ok(()) => log::info!("talk shortcut: {talk}"),
                Err(e) => log::warn!(
                    "talk shortcut {talk:?}: {e} (push-to-talk falls back to the mic button)"
                ),
            }

            // TODO(sprint-0/4):
            // - register the command box shortcut (config.shortcuts.command_box);
            // - start the brain when config.brain.auto_start and nothing listens;
            // - tray menu: Open / Settings / History / Doctor / Quit.
            log::info!("freefall-win-gui started");
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
