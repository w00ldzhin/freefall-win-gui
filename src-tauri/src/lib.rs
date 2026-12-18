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
pub mod history;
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
    /// The API keys (secrets.json), kept apart from config.toml: a config
    /// copy or a bug report never carries a key.
    pub keys: config::KeyStore,
    /// The task history (history.json) and the task in flight (sprint 4).
    pub history: Arc<history::HistoryTracker>,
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
    let first_run = match config::Config::config_path() {
        Some(path) => match config::Config::load(&path) {
            Ok(loaded) => {
                config = loaded;
                false
            }
            Err(e) => {
                log::warn!("config: {e} (using defaults)");
                true
            }
        },
        None => true,
    };

    // The API keys and the task history live apart from config.toml.
    let keys = config::KeyStore::load(
        config::Config::secrets_path()
            .unwrap_or_else(|| std::path::PathBuf::from("secrets.json")),
    );
    let history = Arc::new(history::HistoryTracker::load(
        &config::Config::history_path()
            .unwrap_or_else(|| std::path::PathBuf::from("history.json")),
    ));

    let state = Arc::new(AppState {
        config: Mutex::new(config.clone()),
        keys,
        history: history.clone(),
        brain: Arc::new(brain::BrainSupervisor::new()),
        session: Mutex::new(None),
        ptt: Mutex::new(commands::PttState::default()),
        ui_stop: Arc::new(AtomicBool::new(false)),
    });

    let talk = config.shortcuts.talk.clone();
    let command_box = config.shortcuts.command_box.clone();

    tauri::Builder::default()
        .plugin(tauri_plugin_global_shortcut::Builder::new().build())
        .manage(state.clone())
        .on_menu_event({
            let state = state.clone();
            move |app, event| match event.id().as_ref() {
                "open-box" => show_main(app),
                "settings" => show_settings(app, "settings"),
                "history" => show_settings(app, "history"),
                "restart-brain" => {
                    let state = state.clone();
                    tauri::async_runtime::spawn(async move {
                        // Stop ours (a no-op for a brain someone else runs),
                        // then raise a fresh one with the current config.
                        let _ = state.brain.stop();
                        let config = state
                            .config
                            .lock()
                            .map(|c| c.clone())
                            .unwrap_or_default();
                        match state.brain.ensure_running(&config, &state.keys).await {
                            Ok(status) => {
                                log::info!("brain restarted on port {:?}", status.port)
                            }
                            Err(e) => log::warn!("brain restart: {e}"),
                        }
                    });
                }
                "quit" => app.exit(0),
                other => log::debug!("tray menu: {other}"),
            }
        })
        .on_window_event(|window, event| {
            // The settings window hides on × (it stays alive for reopening).
            if window.label() == "settings" {
                if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                    api.prevent_close();
                    let _ = window.hide();
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            commands::app_version,
            commands::get_config,
            commands::save_config,
            commands::first_run,
            commands::set_api_key,
            commands::clear_api_key,
            commands::api_key_state,
            commands::find_brain_python,
            commands::brain_status,
            commands::start_brain,
            commands::stop_brain,
            commands::send_task,
            commands::confirm,
            commands::set_mode,
            commands::set_drive_consent,
            commands::stop_task,
            commands::run_doctor,
            commands::history_list,
            commands::history_clear,
            commands::show_window,
            commands::hide_window,
            commands::list_target_apps,
            commands::overlay_metrics,
            commands::minimize_window,
            commands::ptt_start,
            commands::ptt_stop,
        ])
        .setup(move |app| {
            // Tray menu (spec 4.8): Open / Settings / History / Restart / Quit.
            {
                use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
                let open = MenuItem::with_id(app, "open-box", "Открыть Command Box", true, None::<&str>)?;
                let settings =
                    MenuItem::with_id(app, "settings", "Настройки и диагностика", true, None::<&str>)?;
                let history_item =
                    MenuItem::with_id(app, "history", "История задач", true, None::<&str>)?;
                let restart =
                    MenuItem::with_id(app, "restart-brain", "Перезапустить Brain", true, None::<&str>)?;
                let quit = MenuItem::with_id(app, "quit", "Выход", true, None::<&str>)?;
                let menu = Menu::with_items(
                    app,
                    &[
                        &open,
                        &settings,
                        &history_item,
                        &restart,
                        &PredefinedMenuItem::separator(app)?,
                        &quit,
                    ],
                )?;
                if let Some(tray) = app.tray_by_id("main") {
                    tray.set_menu(Some(menu))?;
                } else {
                    log::warn!("tray: no tray icon with id 'main'");
                }
            }

            // First run (spec 4.4): open the settings window on the
            // onboarding tab; the wizard ends with a saved config.
            if first_run {
                log::info!("first run: opening the onboarding wizard");
                use tauri::Manager;
                show_settings(app.app_handle(), "onboarding");
            }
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

            // The Command Box shortcut (spec 4.8): raise and focus the main
            // window. The settings window's shortcuts apply on the next start
            // (the Settings UI says so).
            match app.global_shortcut().on_shortcut(command_box.as_str(), {
                move |_app, _shortcut, event| {
                    if event.state == ShortcutState::Pressed {
                        show_main(_app);
                    }
                }
            }) {
                Ok(()) => log::info!("command box shortcut: {command_box}"),
                Err(e) => log::warn!("command box shortcut {command_box:?}: {e}"),
            }

            // TODO(sprint-0/4):
            // - start the brain when config.brain.auto_start and nothing listens;
            // - re-register the talk/command-box shortcuts after a settings save
            //   (until then they apply on the next start).
            log::info!("freefall-win-gui started");
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

/// Raise and focus the Command Box (the tray menu, the global shortcut).
fn show_main(app: &tauri::AppHandle) {
    use tauri::Manager;
    if let Some(win) = app.get_webview_window("main") {
        let _ = win.show();
        let _ = win.set_focus();
    }
}

/// Raise the settings window on a tab (the tray menu, the Command Box gear,
/// the first-run wizard). The tab rides a `settings:tab` event; the window
/// listens for it and switches.
fn show_settings(app: &tauri::AppHandle, tab: &str) {
    use tauri::{Emitter, Manager};
    if let Some(win) = app.get_webview_window("settings") {
        let _ = win.emit(
            "settings:tab",
            serde_json::json!({ "tab": tab }),
        );
        let _ = win.show();
        let _ = win.set_focus();
    }
}
