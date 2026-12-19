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
                    use tauri::Emitter;
                    let state = state.clone();
                    let app_handle = app.clone();
                    tauri::async_runtime::spawn(async move {
                        // Stop ours (a no-op for a brain someone else runs),
                        // then raise a fresh one with the current config.
                        let _ = state.brain.stop();
                        let config = state
                            .config
                            .lock()
                            .map(|c| c.clone())
                            .unwrap_or_default();
                        let status = match state.brain.ensure_running(&config, &state.keys).await {
                            Ok(status) => {
                                log::info!("brain restarted on port {:?}", status.port);
                                status
                            }
                            Err(e) => {
                                log::warn!("brain restart: {e}");
                                // Причина — в Command Box: плашка ошибки под
                                // полем ввода, а не только «not running» в футере.
                                let _ = app_handle.emit(
                                    "agent:brain_error",
                                    serde_json::json!({
                                        "message": crate::brain::explain_brain_error(&e)
                                    }),
                                );
                                state.brain.status()
                            }
                        };
                        // The footer follows the state change.
                        let _ = app_handle.emit("agent:brain", &status);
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
            commands::fetch_remote_models,
            commands::brain_status,
            commands::start_brain,
            commands::stop_brain,
            commands::send_task,
            commands::confirm,
            commands::remember_foreground_window,
            commands::set_mode,
            commands::set_drive_consent,
            commands::stop_task,
            commands::run_doctor,
            commands::history_list,
            commands::history_clear,
            commands::show_window,
            commands::hide_window,
            commands::set_window_size,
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

            // Auto-start the brain (spec 7.2): with config.brain.auto_start
            // the brain is raised at launch — ensure_running attaches to a
            // Freefall brain someone else runs, starts ours on the first
            // free port and health-checks it. The status rides agent:brain
            // for the Command Box footer (the stale "brain: not running"
            // was the missing auto-start: nothing raised the brain until
            // the first task, and the footer read the status once at init).
            if config.brain.auto_start {
                use tauri::{Emitter, Manager};
                let st = state.clone();
                let app_handle = app.app_handle().clone();
                tauri::async_runtime::spawn(async move {
                    let status = match st.brain.ensure_running(&config, &st.keys).await {
                        Ok(status) => {
                            log::info!("brain auto-start: port {:?}", status.port);
                            status
                        }
                        Err(e) => {
                            log::warn!("brain auto-start: {e}");
                            // Причина — в Command Box: плашка ошибки под полем
                            // ввода (explain_brain_error: Python, API-ключ, порт).
                            let _ = app_handle.emit(
                                "agent:brain_error",
                                serde_json::json!({
                                    "message": crate::brain::explain_brain_error(&e)
                                }),
                            );
                            st.brain.status()
                        }
                    };
                    let _ = app_handle.emit("agent:brain", &status);
                });
            }

            // TODO(sprint-0/4):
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

#[cfg(test)]
mod tests {
    fn read_project_file(relative: &str) -> String {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(relative);
        std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
    }

    /// Every window must name its own page explicitly. A window without
    /// `url` falls back to the app's index page (WebviewUrl::default in
    /// tauri-utils is App("index.html")) — that once made the transparent
    /// overlay render the whole Command Box: a "ghost" in the screen's
    /// top-left corner.
    #[test]
    fn every_window_loads_its_own_page() {
        let text = read_project_file("tauri.conf.json");
        let config: serde_json::Value = serde_json::from_str(&text).unwrap();
        let windows = config["app"]["windows"].as_array().expect("app.windows");
        let url_of = |label: &str| {
            windows
                .iter()
                .find(|w| w["label"].as_str() == Some(label))
                .and_then(|w| w["url"].as_str())
                .map(str::to_string)
        };
        assert_eq!(url_of("main").as_deref(), Some("index.html"));
        assert_eq!(url_of("overlay").as_deref(), Some("overlay.html"));
        assert_eq!(url_of("settings").as_deref(), Some("settings.html"));
        for w in windows {
            assert!(
                w["url"].as_str().is_some(),
                "window {} has no explicit url",
                w["label"]
            );
        }
    }

    /// The Command Box auto-fits its window height to the content (app.js:
    /// getCurrentWindow().setSize(LogicalSize)). tao only honours set_size on
    /// a resizable window — with the fixed height from tauri.conf.json a
    /// hidden Now section leaves dead space under the panel.
    #[test]
    fn the_command_box_window_is_resizable_for_auto_fit() {
        let text = read_project_file("tauri.conf.json");
        let config: serde_json::Value = serde_json::from_str(&text).unwrap();
        let main = config["app"]["windows"]
            .as_array()
            .expect("app.windows")
            .iter()
            .find(|w| w["label"].as_str() == Some("main"))
            .expect("main window")
            .clone();
        assert_eq!(
            main["resizable"].as_bool(),
            Some(true),
            "setSize from app.js needs a resizable main window"
        );
    }

    /// setSize rides `plugin:window|set_size`: core:window:default does not
    /// include it, so some capability must grant it to the main window —
    /// otherwise the auto-fit fails silently in the ACL.
    #[test]
    fn a_capability_grants_set_size_to_the_command_box() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("capabilities");
        let mut granted = false;
        for entry in std::fs::read_dir(&dir).expect("capabilities directory") {
            let path = entry.expect("dir entry").path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let value: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&path).expect("read capability"))
                    .expect("valid capability json");
            let targets_main = value["windows"]
                .as_array()
                .map(|ws| ws.iter().any(|w| w.as_str() == Some("main")))
                .unwrap_or(false);
            let has_set_size = value["permissions"]
                .as_array()
                .map(|ps| {
                    ps.iter()
                        .any(|p| p.as_str() == Some("core:window:allow-set-size"))
                })
                .unwrap_or(false);
            granted |= targets_main && has_set_size;
        }
        assert!(
            granted,
            "no capability grants core:window:allow-set-size to the main window"
        );
    }

    /// The auto-fit lives in app.js (the only place that knows the content
    /// height): it must go through the Tauri window API (the global bundle of
    /// @tauri-apps/api/window — getCurrentWindow + LogicalSize), not guess
    /// pixels.
    #[test]
    fn the_command_box_fits_its_window_to_content_via_tauri() {
        let text = read_project_file("../src/app.js");
        for needle in ["getCurrentWindow", "LogicalSize", "setSize"] {
            assert!(text.contains(needle), "app.js must use {needle}");
        }
    }

    /// The overlay page stays a bare transparent canvas: no Command Box
    /// markup may ever render in it (the model never sees its own window,
    /// the user never sees a ghost). The transparency must not depend on
    /// styles.css loading.
    #[test]
    fn the_overlay_page_is_a_bare_transparent_canvas() {
        let text = read_project_file("../src/overlay.html");
        let lower = text.to_lowercase();
        assert!(lower.contains("overlay-canvas"), "the canvas stays");
        assert!(
            lower.contains("data-window=\"overlay\""),
            "app.js keys the overlay branch on it"
        );
        assert!(
            lower.contains("transparent"),
            "html/body stay transparent even if styles.css fails"
        );
        for forbidden in [
            "command-box",
            "ask-input",
            "mode-btn",
            "task-card",
            "consent",
            "btn-",
        ] {
            assert!(
                !lower.contains(forbidden),
                "overlay.html must not contain {forbidden:?} markup"
            );
        }
    }
}
