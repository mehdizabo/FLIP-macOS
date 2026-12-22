pub mod cli;
pub mod core;
pub mod engines;
mod hero_pickers;
pub mod hero_studio;
pub mod host;
pub mod mesh_studio;
mod mesh_studio_runtime;

use crate::core::ipc_socket::{self, IpcCommand, IpcResponse, IpcServerHandle};
use crate::core::logging::log_event;
use crate::core::preferences::AppPreferences;
use crate::core::quick_actions::{parse_flip_url, FlipUrlAction};
use crate::core::startup;
#[cfg(target_os = "macos")]
use crate::engines::bridge;
use crate::engines::convert_files;
use crate::engines::create_new::{create_new_item, ensure_templates_dir_initialized};
use host::{
    attach_window_close_guard,
    commands::{dispatch_feedback, record_recent_conversion, spawn_completion_notification},
    configure_wheel_overlay, monitor, present_wheel_at, query_finder_context_or_fallback,
    resolve_wav_path, show_standard_window, tray, watch, wheel_overlay_config, HostState,
    WheelStatePayload,
};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tauri::{AppHandle, Emitter, Manager, RunEvent, Url};

struct UrlConversionBusyGuard {
    state: Arc<HostState>,
}

impl Drop for UrlConversionBusyGuard {
    fn drop(&mut self) {
        self.state.is_converting.store(false, Ordering::Relaxed);
        if let Ok(mut guard) = self.state.active_cancel.lock() {
            *guard = None;
        }
    }
}

fn dispatch_open_batch(
    app: &AppHandle,
    state: &Arc<HostState>,
    files: Vec<String>,
) -> Result<(), String> {
    state.opened_from_url.store(true, Ordering::Relaxed);
    let should_emit = if !files.is_empty() {
        if let Ok(mut pending) = state.pending_batch_files.lock() {
            if state.batch_mounted.load(Ordering::SeqCst) {
                *pending = None;
                true
            } else {
                *pending = Some(files.clone());
                false
            }
        } else {
            true
        }
    } else {
        false
    };
    show_standard_window(app, state, "batch")?;
    if should_emit {
        if let Some(win) = app.get_webview_window("batch") {
            let _ = win.emit(
                "batch:files",
                json!({ "files": files, "results": null }),
            );
        }
    }
    Ok(())
}

fn dispatch_open_wheel(
    app: &AppHandle,
    state: &Arc<HostState>,
    mode: &str,
    files: Vec<String>,
    folder: Option<String>,
) -> Result<WheelStatePayload, String> {
    state.opened_from_url.store(true, Ordering::Relaxed);
    let normalized_mode = mode.trim().to_ascii_lowercase();
    if !matches!(normalized_mode.as_str(), "convert" | "new" | "auto" | "") {
        return Err(format!("Invalid wheel mode: {mode}"));
    }
    if let Some(ref f) = folder {
        if !Path::new(f).is_dir() {
            return Err(format!("Target folder does not exist: {f}"));
        }
    }

    let prefs = state.prefs.lock().map(|g| g.clone()).unwrap_or_default();
    let (resolved_mode, resolved_files, resolved_folder) = if normalized_mode == "new" {
        let target = match folder {
            Some(f) => f,
            None => query_finder_context_or_fallback(&prefs).1,
        };
        ("new", Vec::new(), Some(target))
    } else if normalized_mode == "convert" {
        let (ctx_files, ctx_folder) = if files.is_empty() {
            query_finder_context_or_fallback(&prefs)
        } else {
            (
                files,
                prefs.resolved_fallback_folder().to_string_lossy().into_owned(),
            )
        };
        ("convert", ctx_files, folder.or(Some(ctx_folder)))
    } else {
        if folder.is_none() && files.len() == 1 {
            let p = Path::new(&files[0]);
            let ext = p
                .extension()
                .and_then(|e| e.to_str())
                .map(|s| s.to_ascii_lowercase())
                .unwrap_or_default();
            let is_iwork = matches!(ext.as_str(), "pages" | "numbers" | "key");
            if p.is_dir() && !is_iwork {
                return present_wheel_at(
                    app,
                    state,
                    "new",
                    Vec::new(),
                    false,
                    Some(files[0].clone()),
                    None,
                    None,
                    None,
                );
            }
        }
        let (ctx_files, ctx_folder) = if files.is_empty() {
            query_finder_context_or_fallback(&prefs)
        } else {
            (
                files,
                prefs.resolved_fallback_folder().to_string_lossy().into_owned(),
            )
        };
        let eff_mode = if ctx_files.is_empty() {
            "new"
        } else {
            "convert"
        };
        (eff_mode, ctx_files, folder.or(Some(ctx_folder)))
    };

    present_wheel_at(
        app,
        state,
        resolved_mode,
        resolved_files,
        false,
        resolved_folder,
        None,
        None,
        None,
    )
}

fn handle_flip_url_action(app: &AppHandle, state: &Arc<HostState>, action: FlipUrlAction) {
    state.opened_from_url.store(true, Ordering::Relaxed);
    match action {
        FlipUrlAction::OpenSettings => {
            let _ = show_standard_window(app, state, "settings");
        }
        FlipUrlAction::OpenBatch { files } => {
            let _ = dispatch_open_batch(app, state, files);
        }
        FlipUrlAction::OpenWheel {
            mode,
            files,
            folder,
        } => {
            let app_h = app.clone();
            let state_arc = Arc::clone(state);
            std::thread::spawn(move || {
                let _ = dispatch_open_wheel(&app_h, &state_arc, &mode, files, folder);
            });
        }
        FlipUrlAction::CreateNew {
            kind,
            folder,
            no_rename,
        } => {
            let app_h = app.clone();
            let state_arc = Arc::clone(state);
            std::thread::spawn(move || {
                if let Some(kind_id) = kind {
                    if let Some(ref f) = folder {
                        if !Path::new(f).is_dir() {
                            log_event(
                                "url.create_new.error",
                                Some(json!({ "kind": kind_id, "error": format!("Target folder does not exist: {f}") })),
                            );
                            dispatch_feedback(&state_arc, "error");
                            return;
                        }
                    }
                    let mut prefs = state_arc.prefs.lock().map(|g| g.clone()).unwrap_or_default();
                    if no_rename {
                        prefs.auto_rename_on_create = false;
                    }
                    let dir_opt = folder.as_deref().map(Path::new);
                    match create_new_item(&kind_id, dir_opt, &prefs, true) {
                        Ok(res) => {
                            dispatch_feedback(&state_arc, "success");
                            if prefs.open_after_creating && !Path::new(&res.path).is_dir() {
                                let _ = std::process::Command::new("/usr/bin/open")
                                    .arg(&res.path)
                                    .spawn();
                            }
                        }
                        Err(err) => {
                            log_event(
                                "url.create_new.error",
                                Some(json!({ "kind": kind_id, "error": err.to_string() })),
                            );
                            dispatch_feedback(&state_arc, "error");
                        }
                    }
                } else {
                    let prefs = state_arc.prefs.lock().map(|g| g.clone()).unwrap_or_default();
                    let target = match folder {
                        Some(f) if Path::new(&f).is_dir() => f,
                        _ => query_finder_context_or_fallback(&prefs).1,
                    };
                    let _ = present_wheel_at(
                        &app_h,
                        &state_arc,
                        "new",
                        Vec::new(),
                        false,
                        Some(target),
                        None,
                        None,
                        None,
                    );
                }
            });
        }
        FlipUrlAction::Convert { files, formats } => {
            if files.is_empty() {
                return;
            }
            if state
                .is_converting
                .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                .is_err()
            {
                dispatch_feedback(state, "error");
                return;
            }
            let cancel = Arc::new(AtomicBool::new(false));
            if let Ok(mut guard) = state.active_cancel.lock() {
                *guard = Some(Arc::clone(&cancel));
            }
            let app_h = app.clone();
            let state_arc = Arc::clone(state);
            std::thread::spawn(move || {
                let _busy = UrlConversionBusyGuard {
                    state: Arc::clone(&state_arc),
                };
                let prefs = state_arc.prefs.lock().map(|g| g.clone()).unwrap_or_default();
                let path_bufs: Vec<PathBuf> = files.iter().map(PathBuf::from).collect();
                let started = std::time::Instant::now();
                match convert_files(&path_bufs, &formats, &prefs, &cancel, None) {
                    Ok(results) => {
                        record_recent_conversion(&app_h, &state_arc, &results);
                        let first_err = results.iter().find_map(|r| r.error.as_deref());
                        dispatch_feedback(
                            &state_arc,
                            if first_err.is_some() { "error" } else { "success" },
                        );
                        spawn_completion_notification(
                            &prefs,
                            &results,
                            first_err,
                            false,
                            started.elapsed(),
                            true,
                        );
                    }
                    Err(err) => {
                        let msg = err.to_string();
                        log_event(
                            "url.convert.error",
                            Some(json!({ "error": msg })),
                        );
                        dispatch_feedback(&state_arc, "error");
                        spawn_completion_notification(
                            &prefs,
                            &[],
                            Some(&msg),
                            matches!(err, crate::engines::EngineError::Cancelled),
                            started.elapsed(),
                            true,
                        );
                    }
                }
            });
        }
    }
}

fn handle_opened_urls(app: &AppHandle, state: &Arc<HostState>, urls: &[Url]) {
    if !urls.is_empty() {
        state.opened_from_url.store(true, Ordering::Relaxed);
    }
    let mut file_paths: Vec<String> = Vec::new();
    for url in urls {
        if url.scheme().eq_ignore_ascii_case("flip") {
            match parse_flip_url(url.as_str()) {
                Ok(action) => handle_flip_url_action(app, state, action),
                Err(err) => {
                    log_event(
                        "url.parse.error",
                        Some(json!({ "url": url.as_str(), "error": err })),
                    );
                }
            }
        } else if url.scheme() == "file" {
            if let Ok(path) = url.to_file_path() {
                file_paths.push(path.to_string_lossy().into_owned());
            }
        }
    }

    if !file_paths.is_empty() {
        if file_paths.len() == 1 {
            let p = Path::new(&file_paths[0]);
            let ext = p
                .extension()
                .and_then(|e| e.to_str())
                .map(|s| s.to_ascii_lowercase())
                .unwrap_or_default();
            let is_iwork = matches!(ext.as_str(), "pages" | "numbers" | "key");
            if p.is_dir() && !is_iwork {
                handle_flip_url_action(
                    app,
                    state,
                    FlipUrlAction::OpenWheel {
                        mode: "new".to_string(),
                        files: Vec::new(),
                        folder: Some(file_paths[0].clone()),
                    },
                );
                return;
            }
        }
        handle_flip_url_action(
            app,
            state,
            FlipUrlAction::OpenWheel {
                mode: "convert".to_string(),
                files: file_paths,
                folder: None,
            },
        );
    }
}

fn handle_ipc_command(
    app: &AppHandle,
    state: &Arc<HostState>,
    ipc_slot: &Arc<Mutex<Option<IpcServerHandle>>>,
    cmd: IpcCommand,
) -> IpcResponse {
    if state.shutting_down.load(Ordering::Relaxed) {
        return match cmd {
            IpcCommand::Quit => IpcResponse::ok("quitting"),
            _ => IpcResponse::err("FLIP is shutting down"),
        };
    }
    match cmd {
        IpcCommand::Ping => IpcResponse::ok("pong"),
        IpcCommand::Activate => {
            state.opened_from_url.store(true, Ordering::Relaxed);
            for lbl in ["onboarding", "settings", "batch"] {
                if let Some(win) = app.get_webview_window(lbl) {
                    if win.is_visible().unwrap_or(false) {
                        let _ = win.unminimize();
                        let _ = win.show();
                        let _ = win.set_focus();
                        return IpcResponse::ok(format!("activated {lbl}"));
                    }
                }
            }
            match dispatch_open_wheel(app, state, "auto", Vec::new(), None) {
                Ok(_) => IpcResponse::ok("activated wheel"),
                Err(err) => IpcResponse::err(err),
            }
        }
        IpcCommand::OpenUrl { url } => {
            if let Ok(parsed) = Url::parse(&url) {
                if parsed.scheme().eq_ignore_ascii_case("flip") {
                    match parse_flip_url(parsed.as_str()) {
                        Ok(action) => {
                            handle_flip_url_action(app, state, action);
                            IpcResponse::ok("opened flip url")
                        }
                        Err(err) => IpcResponse::err(err),
                    }
                } else if parsed.scheme() == "file" {
                    handle_opened_urls(app, state, &[parsed]);
                    IpcResponse::ok("opened file url")
                } else {
                    IpcResponse::err(format!("Unsupported URL scheme: {}", parsed.scheme()))
                }
            } else {
                match parse_flip_url(&url) {
                    Ok(action) => {
                        handle_flip_url_action(app, state, action);
                        IpcResponse::ok("opened flip url")
                    }
                    Err(err) => IpcResponse::err(err),
                }
            }
        }
        IpcCommand::OpenWheel {
            mode,
            files,
            folder,
        } => {
            let eff_mode = mode.as_deref().unwrap_or("auto");
            match dispatch_open_wheel(app, state, eff_mode, files, folder) {
                Ok(_) => IpcResponse::ok("opened wheel"),
                Err(err) => IpcResponse::err(err),
            }
        }
        IpcCommand::OpenSettings => {
            state.opened_from_url.store(true, Ordering::Relaxed);
            match show_standard_window(app, state, "settings") {
                Ok(()) => IpcResponse::ok("opened settings"),
                Err(err) => IpcResponse::err(err),
            }
        }
        IpcCommand::OpenBatch { files } => match dispatch_open_batch(app, state, files) {
            Ok(()) => IpcResponse::ok("opened batch"),
            Err(err) => IpcResponse::err(err),
        },
        IpcCommand::Quit => {
            state.shutting_down.store(true, Ordering::Relaxed);
            state.send_monitor_command(serde_json::json!({ "cmd": "quit" }));
            let app_h = app.clone();
            let slot_for_quit = Arc::clone(ipc_slot);
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(30));
                if let Ok(mut guard) = slot_for_quit.lock() {
                    if let Some(mut server) = guard.take() {
                        server.stop();
                    }
                }
                app_h.exit(0);
            });
            IpcResponse::ok("quitting")
        }
    }
}

struct IpcServerCleanupGuard {
    slot: Arc<Mutex<Option<IpcServerHandle>>>,
}

impl Drop for IpcServerCleanupGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.slot.lock() {
            if let Some(mut server) = guard.take() {
                server.stop();
            }
        }
    }
}

fn try_forward_to_running_instance(
    socket_path: &Path,
    initial_url: Option<&str>,
    is_login_item: bool,
) -> bool {
    if is_login_item {
        return startup::is_gui_instance_running() || ipc_socket::is_server_listening(socket_path);
    }

    let cmd = match initial_url {
        Some(url) => IpcCommand::OpenUrl {
            url: url.to_string(),
        },
        None => IpcCommand::Activate,
    };

    match ipc_socket::send_command(socket_path, &cmd) {
        Ok(resp) if resp.error.as_deref() == Some("FLIP is shutting down") => {
            for _ in 0..30 {
                std::thread::sleep(std::time::Duration::from_millis(50));
                match ipc_socket::send_command(socket_path, &cmd) {
                    Ok(r) if r.error.as_deref() == Some("FLIP is shutting down") => continue,
                    Ok(r) => {
                        if !r.ok {
                            if let Some(err) = r.error {
                                log_event("ipc.forward.rejected", Some(json!({ "error": err })));
                            }
                        }
                        return true;
                    }
                    Err(ipc_socket::IpcSocketError::NotRunning(_)) => return false,
                    Err(_) => break,
                }
            }
        }
        Ok(resp) => {
            if !resp.ok {
                if let Some(err) = resp.error {
                    log_event("ipc.forward.rejected", Some(json!({ "error": err })));
                }
            }
            return true;
        }
        Err(_) => {}
    }

    if startup::is_gui_instance_running() {
        for _ in 0..40 {
            std::thread::sleep(std::time::Duration::from_millis(50));
            match ipc_socket::send_command(socket_path, &cmd) {
                Ok(resp) if resp.error.as_deref() == Some("FLIP is shutting down") => continue,
                Ok(resp) => {
                    if !resp.ok {
                        if let Some(err) = resp.error {
                            log_event("ipc.forward.rejected", Some(json!({ "error": err })));
                        }
                    }
                    return true;
                }
                Err(ipc_socket::IpcSocketError::NotRunning(_))
                    if !startup::is_gui_instance_running() =>
                {
                    return false;
                }
                Err(_) => {}
            }
        }
        return startup::is_gui_instance_running();
    }

    false
}

pub fn run() {
    run_with_options(None, false);
}

pub fn run_with_options(initial_url: Option<String>, is_login_item: bool) {
    let socket_path = ipc_socket::default_socket_path();
    if try_forward_to_running_instance(&socket_path, initial_url.as_deref(), is_login_item) {
        return;
    }

    let mut _gui_lock = startup::acquire_gui_lock();
    if _gui_lock.is_none() {
        let cmd = match initial_url.as_deref() {
            Some(url) => IpcCommand::OpenUrl {
                url: url.to_string(),
            },
            None => IpcCommand::Activate,
        };
        for _ in 0..40 {
            std::thread::sleep(std::time::Duration::from_millis(50));
            if !is_login_item {
                if let Ok(resp) = ipc_socket::send_command(&socket_path, &cmd) {
                    if resp.error.as_deref() != Some("FLIP is shutting down") {
                        if !resp.ok {
                            if let Some(err) = resp.error {
                                log_event("ipc.forward.rejected", Some(json!({ "error": err })));
                            }
                        }
                        return;
                    }
                }
            }
            if let Some(lock) = startup::acquire_gui_lock() {
                _gui_lock = Some(lock);
                break;
            }
        }
        if _gui_lock.is_none() {
            return;
        }
    }

    let mut prefs = AppPreferences::load();
    prefs.sanitize();
    startup::sync_preferences_with_launch_agent(&mut prefs);
    let _ = ensure_templates_dir_initialized(&AppPreferences::templates_dir());
    let host_state = Arc::new(HostState::new(prefs));
    let state_for_setup = Arc::clone(&host_state);
    let state_for_exit = Arc::clone(&host_state);
    let has_initial_url = initial_url.is_some();

    let ipc_server_slot: Arc<Mutex<Option<IpcServerHandle>>> = Arc::new(Mutex::new(None));
    let ipc_for_setup = Arc::clone(&ipc_server_slot);
    let ipc_for_exit = Arc::clone(&ipc_server_slot);
    let _ipc_cleanup_guard = IpcServerCleanupGuard {
        slot: Arc::clone(&ipc_server_slot),
    };

    let app = tauri::Builder::default()
        .manage(host_state)
        .manage(mesh_studio::MeshStudioInstallState::default())
        .manage(hero_studio::HeroStudioState::default())
        .setup(move |app| {
            #[cfg(target_os = "macos")]
            app.set_activation_policy(tauri::ActivationPolicy::Accessory);

            // Linux-only: register Hyprland runtime window rules once at startup
            // (immediate no-op outside Hyprland). No effect on macOS.
            #[cfg(target_os = "linux")]
            crate::host::linux_session::hyprland_apply_window_rules();

            if let Some(wav) = resolve_wav_path(app.handle()) {
                if let Ok(mut guard) = state_for_setup.wav_path.lock() {
                    *guard = Some(wav);
                }
            }

            tray::setup_tray(app.handle())?;
            tray::start_templates_watcher(app.handle().clone(), Arc::clone(&state_for_setup));

            for label in ["wheel", "settings", "batch", "onboarding"] {
                if let Some(win) = app.get_webview_window(label) {
                    attach_window_close_guard(&win, app.handle(), &state_for_setup);
                    if label == "wheel" {
                        configure_wheel_overlay(&win, wheel_overlay_config(true, false));
                    }
                }
            }

            monitor::start_monitor_supervisor(app.handle().clone(), Arc::clone(&state_for_setup));
            watch::start_watch_folders(app.handle().clone(), Arc::clone(&state_for_setup));

            let app_for_ipc = app.handle().clone();
            let state_for_ipc = Arc::clone(&state_for_setup);
            let ipc_for_handler = Arc::clone(&ipc_for_setup);
            match ipc_socket::start_server(&socket_path, move |cmd| {
                handle_ipc_command(&app_for_ipc, &state_for_ipc, &ipc_for_handler, cmd)
            }) {
                Ok(handle) => {
                    if let Ok(mut guard) = ipc_for_setup.lock() {
                        *guard = Some(handle);
                    }
                }
                Err(err) => {
                    log_event(
                        "ipc.server.error",
                        Some(json!({ "error": err.to_string() })),
                    );
                }
            }

            if let Some(raw_url) = initial_url.clone() {
                let app_h = app.handle().clone();
                let st = Arc::clone(&state_for_setup);
                if let Ok(parsed) = Url::parse(&raw_url) {
                    handle_opened_urls(&app_h, &st, &[parsed]);
                } else if let Ok(action) = parse_flip_url(&raw_url) {
                    handle_flip_url_action(&app_h, &st, action);
                }
            }

            // Show onboarding automatically on first launch or when permissions are missing
            if !has_initial_url {
                let app_handle = app.handle().clone();
                let state_for_onboarding = Arc::clone(&state_for_setup);
                tauri::async_runtime::spawn(async move {
                    let first_launch = state_for_onboarding
                        .prefs
                        .lock()
                        .map(|p| !p.onboarding_completed)
                        .unwrap_or(true);
                    #[cfg(target_os = "macos")]
                    let missing_perms = tokio::task::spawn_blocking(|| {
                        bridge::permissions(false, false, false)
                            .map(|p| !p.accessibility || p.automation_finder != "granted")
                            .unwrap_or(false)
                    })
                    .await
                    .unwrap_or(false);
                    #[cfg(not(target_os = "macos"))]
                    let missing_perms = false;

                    // Give cold-launched CLI socket handoff a brief window before presenting onboarding.
                    tokio::time::sleep(std::time::Duration::from_millis(250)).await;

                    let opened_url = state_for_onboarding.opened_from_url.load(Ordering::Relaxed);
                    let wheel_open = state_for_onboarding
                        .wheel
                        .lock()
                        .map(|w| w.is_open)
                        .unwrap_or(false);
                    if !opened_url && !wheel_open && (first_launch || missing_perms) {
                        let _ = show_standard_window(&app_handle, &state_for_onboarding, "onboarding");
                    }
                });
            }

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            host::commands::get_wheel_state,
            host::commands::open_wheel_mode,
            host::commands::switch_wheel_mode,
            host::commands::inspect_files,
            host::commands::get_thumbnail,
            host::commands::get_audio_peaks,
            host::commands::execute_conversion,
            host::commands::execute_manual_crop,
            host::commands::cancel_conversion,
            host::commands::execute_create_new,
            host::commands::get_new_file_kinds,
            host::commands::get_preferences,
            host::commands::install_engine,
            host::commands::download_update,
            host::commands::get_text_preview,
            host::commands::open_settings_tab,
            host::commands::export_settings_file,
            host::commands::import_settings_file,
            host::commands::dismiss_engine_advice,
            host::commands::save_preferences,
            host::commands::app_platform,
            host::commands::get_engine_status,
            host::commands::get_permissions_status,
            host::commands::request_permission,
            host::commands::play_wheel_feedback,
            host::commands::dismiss_wheel,
            host::commands::open_window,
            host::commands::open_templates_folder,
            host::commands::reveal_logs,
            host::commands::reveal_in_finder,
            host::commands::get_recent_conversions,
            host::commands::undo_last_conversion,
            host::commands::get_quick_actions_status,
            host::commands::install_finder_quick_actions,
            host::commands::uninstall_finder_quick_actions,
            host::commands::get_hyprland_setup,
            host::commands::install_hyprland_setup,
            host::commands::uninstall_hyprland_setup,
            host::commands::check_for_updates,
            host::commands::open_release_url,
            host::commands::consume_settings_navigation,
            host::commands::get_diagnostics_report,
            mesh_studio::mesh_studio_status,
            mesh_studio::install_mesh_studio_component,
            mesh_studio::open_mesh_studio,
            hero_pickers::hero_set_panel_open,
            hero_pickers::hero_pick_base,
            hero_pickers::hero_pick_output,
            hero_studio::hero_run,
            hero_studio::hero_cancel,
        ])
        .build(tauri::generate_context!())
        .expect("error while building FLIP tauri application");

    app.run(move |app_handle, event| {
        #[cfg(not(target_os = "macos"))]
        let _ = &app_handle;
        match event {
            #[cfg(target_os = "macos")]
            RunEvent::Opened { urls } => {
                handle_opened_urls(app_handle, &state_for_exit, &urls);
            }
            RunEvent::Exit => {
                state_for_exit.shutting_down.store(true, Ordering::Relaxed);
                state_for_exit.send_monitor_command(serde_json::json!({ "cmd": "quit" }));
                if let Ok(mut guard) = ipc_for_exit.lock() {
                    if let Some(mut server) = guard.take() {
                        server.stop();
                    }
                }
            }
            _ => {}
        }
    });
}
