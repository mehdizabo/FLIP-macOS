use crate::core::input_gate::{DragTriggerShortcut, IdleShortcut};
use crate::core::logging::{
    collect_macos_sw_vers, format_diagnostics_markdown, global_logger, log_event,
    DiagnosticsReportInput, DIAGNOSTICS_TAIL_LINES,
};
use crate::core::naming::conversion_stem;
use crate::core::preferences::{AppPreferences, RecentConversion};
use crate::core::hyprland_setup::{self, HyprlandSetupStatus};
use crate::core::quick_actions::{self, QuickActionsStatus};
use crate::core::settings_io;
use crate::core::startup;
use crate::core::updater::{self, UpdateCheckResult};
use crate::engines::bridge::{
    self, AudioPeaksResult, ClipboardInspect, PermissionsStatus, ThumbnailResult,
};
use crate::engines::create_new::{
    built_in_kinds, create_new_item, ensure_templates_dir_initialized, scan_user_templates,
    CreateNewResult, NewFileKindInfo, UserTemplateInfo,
};
use crate::engines::{
    convert_files_with_merge_options, detect_tools, ConversionResult, DetectedTools, EngineError,
};
use crate::host::tray::{open_templates_folder_in_finder, reveal_logs_in_finder, sync_tray_and_windows};
use crate::host::{
    hide_wheel, inspect_paths_with_prefs, present_wheel_at, query_finder_context_or_fallback,
    show_standard_window, HostState, InspectFilesResult, SettingsNavigatePayload,
    WheelStatePayload,
};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tauri::{AppHandle, Emitter, Manager, State};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NativeFrameworksStatus {
    #[serde(rename = "imageIO")]
    pub image_io: bool,
    pub pdf_kit: bool,
    pub vision_ocr: bool,
    pub av_foundation: bool,
}

fn default_platform() -> String {
    if cfg!(target_os = "linux") {
        "linux".to_string()
    } else {
        "macos".to_string()
    }
}

#[cfg(target_os = "linux")]
fn has_cli_tool(binary_name: &str) -> bool {
    for candidate in [
        format!("/usr/local/bin/{binary_name}"),
        format!("/usr/bin/{binary_name}"),
    ] {
        if Path::new(&candidate).is_file() {
            return true;
        }
    }
    if let Ok(path_var) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_var) {
            if dir.join(binary_name).is_file() {
                return true;
            }
        }
    }
    false
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EngineStatusPayload {
    #[serde(default = "default_platform")]
    pub platform: String,
    pub ffmpeg: Option<PathBuf>,
    pub ffprobe: Option<PathBuf>,
    pub pandoc: Option<PathBuf>,
    pub bridge: Option<PathBuf>,
    pub pages: bool,
    pub numbers: bool,
    pub keynote: bool,
    /// The whisper.cpp binary, or null when it is not installed.
    pub whisper: Option<PathBuf>,
    /// The `ggml-small.bin` model file, or null when it is missing.
    pub whisper_model: Option<PathBuf>,
    /// The Ghostscript binary used for PDF/A, or null when it is not installed.
    pub ghostscript: Option<PathBuf>,
    pub native_frameworks: NativeFrameworksStatus,
}

/// Frontend platform detection: returns `"linux"` on Linux, `"macos"` otherwise.
/// Registered in `lib.rs` and consumed via `appPlatform()` in `src/ipc.ts`.
#[tauri::command]
pub fn app_platform() -> String {
    default_platform()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NewFileKindsResponse {
    pub kinds: Vec<NewFileKindInfo>,
    pub templates: Vec<UserTemplateInfo>,
    pub clipboard: ClipboardInspect,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConversionCompletePayload {
    pub success: bool,
    pub results: Vec<ConversionResult>,
    pub error: Option<String>,
}

struct ConversionBusyGuard {
    state: Arc<HostState>,
}

impl Drop for ConversionBusyGuard {
    fn drop(&mut self) {
        self.state.is_converting.store(false, Ordering::Relaxed);
        if let Ok(mut guard) = self.state.active_cancel.lock() {
            *guard = None;
        }
    }
}

#[tauri::command]
pub fn get_wheel_state(
    window: tauri::WebviewWindow,
    state: State<'_, Arc<HostState>>,
) -> Result<WheelStatePayload, String> {
    let mut payload = state
        .wheel
        .lock()
        .map(|g| g.payload.clone())
        .map_err(|_| "Wheel state lock poisoned".to_string())?;
    if window.label() == "batch" {
        if let Ok(mut pending) = state.pending_batch_files.lock() {
            state.batch_mounted.store(true, Ordering::SeqCst);
            if let Some(files) = pending.take() {
                payload.files = files;
            }
        }
    }
    Ok(payload)
}

#[tauri::command]
pub async fn open_wheel_mode(
    mode: String,
    files: Vec<String>,
    app: AppHandle,
    state: State<'_, Arc<HostState>>,
) -> Result<WheelStatePayload, String> {
    if !matches!(mode.as_str(), "convert" | "new") {
        return Err(format!("Invalid wheel mode: {mode}"));
    }
    let state_arc = Arc::clone(&*state);
    tokio::task::spawn_blocking(move || {
        let prefs = state_arc.prefs.lock().map(|g| g.clone()).unwrap_or_default();
        let (_sel, folder) = query_finder_context_or_fallback(&prefs);
        present_wheel_at(
            &app,
            &state_arc,
            &mode,
            files,
            false,
            Some(folder),
            None,
            None,
            None,
        )
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn switch_wheel_mode(
    mode: String,
    state: State<'_, Arc<HostState>>,
) -> Result<WheelStatePayload, String> {
    let target_mode = match mode.as_str() {
        "convert" | "new" => mode,
        other => return Err(format!("Invalid wheel mode: {other}")),
    };

    let state_arc = Arc::clone(&*state);
    tokio::task::spawn_blocking(move || {
        let prefs = state_arc.prefs.lock().map(|g| g.clone()).unwrap_or_default();
        let mut target_folder = state_arc
            .wheel
            .lock()
            .map(|g| g.payload.target_folder.clone())
            .unwrap_or_else(|_| prefs.resolved_fallback_folder().to_string_lossy().into_owned());

        if target_mode == "new" {
            let (_sel, fresh_folder) = query_finder_context_or_fallback(&prefs);
            target_folder = fresh_folder;
        }

        let payload = {
            let mut guard = state_arc
                .wheel
                .lock()
                .map_err(|_| "Wheel state lock poisoned".to_string())?;
            if guard.payload.is_drag && target_mode == "new" {
                return Err("New File is unavailable during a file drag.".to_string());
            }
            guard.payload.mode = target_mode;
            guard.payload.target_folder = target_folder;
            guard.payload.clone()
        };

        Ok(payload)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub fn inspect_files(
    paths: Vec<String>,
    state: State<'_, Arc<HostState>>,
) -> Result<InspectFilesResult, String> {
    let prefs = state.prefs.lock().map(|g| g.clone()).unwrap_or_default();
    Ok(inspect_paths_with_prefs(&paths, &prefs))
}

#[tauri::command]
pub async fn get_thumbnail(path: String, size: Option<u32>) -> Result<ThumbnailResult, String> {
    let sz = size.unwrap_or(128).clamp(16, 512);
    tokio::task::spawn_blocking(move || bridge::thumbnail(Path::new(&path), sz))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn get_audio_peaks(
    path: String,
    buckets: Option<u32>,
) -> Result<AudioPeaksResult, String> {
    let n = bridge::clamp_audio_peaks_buckets(buckets.unwrap_or(120));
    tokio::task::spawn_blocking(move || bridge::audio_peaks(Path::new(&path), n))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

pub const LONG_CONVERSION_NOTIFY_THRESHOLD_SECS: u64 = 3;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotificationContent {
    pub title: String,
    pub body: String,
    pub reveal_path: Option<PathBuf>,
}

pub fn build_conversion_notification(
    prefs: &AppPreferences,
    results: &[ConversionResult],
    top_level_error: Option<&str>,
    cancelled: bool,
    elapsed: std::time::Duration,
    from_batch_or_tray: bool,
) -> Option<NotificationContent> {
    if !prefs.notifications_enabled || cancelled {
        return None;
    }
    if !from_batch_or_tray && elapsed.as_secs() < LONG_CONVERSION_NOTIFY_THRESHOLD_SECS {
        return None;
    }

    let outputs: Vec<&str> = results
        .iter()
        .flat_map(|r| r.outputs.iter().map(String::as_str))
        .collect();
    let err_count = results.iter().filter(|r| r.error.is_some()).count();

    if outputs.is_empty() && (top_level_error.is_some() || err_count > 0) {
        let msg = top_level_error
            .or_else(|| results.iter().find_map(|r| r.error.as_deref()))
            .unwrap_or("Conversion failed.");
        let short_msg: String = msg.chars().take(180).collect();
        return Some(NotificationContent {
            title: "FLIP Conversion Failed".to_string(),
            body: short_msg,
            reveal_path: None,
        });
    }

    if outputs.is_empty() {
        return None;
    }

    let first_out = PathBuf::from(outputs[0]);
    let first_name = first_out
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("converted file");

    let (title, body) = if err_count > 0 {
        (
            "FLIP Conversion Finished with Errors".to_string(),
            format!("{} succeeded, {} failed", outputs.len(), err_count),
        )
    } else if outputs.len() == 1 {
        (
            "FLIP Conversion Complete".to_string(),
            format!("Saved {first_name}"),
        )
    } else {
        (
            "FLIP Conversion Complete".to_string(),
            format!("Created {} files (e.g. {first_name})", outputs.len()),
        )
    };

    Some(NotificationContent {
        title,
        body,
        reveal_path: Some(first_out),
    })
}

pub fn spawn_completion_notification(
    prefs: &AppPreferences,
    results: &[ConversionResult],
    top_level_error: Option<&str>,
    cancelled: bool,
    elapsed: std::time::Duration,
    from_batch_or_tray: bool,
) {
    let Some(content) = build_conversion_notification(
        prefs,
        results,
        top_level_error,
        cancelled,
        elapsed,
        from_batch_or_tray,
    ) else {
        return;
    };

    std::thread::spawn(move || {
        if let Err(err) = bridge::notify(
            &content.title,
            &content.body,
            content.reveal_path.as_deref(),
        ) {
            log_event("notification.error", Some(json!({ "error": err.to_string() })));
        }
    });
}

fn finish_conversion_outcome(
    app: &AppHandle,
    state_arc: &Arc<HostState>,
    prefs_for_notify: &AppPreferences,
    outcome: Result<Vec<ConversionResult>, EngineError>,
    elapsed: std::time::Duration,
    from_batch: bool,
    wheel_was_open: bool,
) -> ConversionCompletePayload {
    let was_cancelled = matches!(outcome, Err(EngineError::Cancelled));

    let payload = match outcome {
        Ok(results) => {
            record_recent_conversion(app, state_arc, &results);
            // Remember the outputs of this conversion so the user can undo it from the tray.
            let outputs: Vec<String> = results
                .iter()
                .filter(|r| r.error.is_none())
                .flat_map(|r| r.outputs.iter().cloned())
                .collect();
            if !outputs.is_empty() {
                if let Ok(mut guard) = state_arc.last_outputs.lock() {
                    *guard = outputs;
                }
            }

            let first_err = results.iter().find_map(|r| r.error.clone());
            let all_ok = first_err.is_none();
            ConversionCompletePayload {
                success: all_ok,
                results,
                error: first_err,
            }
        }
        Err(EngineError::Cancelled) => ConversionCompletePayload {
            success: false,
            results: Vec::new(),
            error: Some("Conversion cancelled".to_string()),
        },
        Err(err) => ConversionCompletePayload {
            success: false,
            results: Vec::new(),
            error: Some(err.to_string()),
        },
    };

    let _ = app.emit("conversion:complete", &payload);
    if payload.success {
        if prefs_for_notify.aura_enabled {
            state_arc.send_monitor_command(json!({ "cmd": "aura", "state": "success" }));
        }
    } else {
        state_arc.send_monitor_command(json!({ "cmd": "aura", "state": "off" }));
    }
    spawn_completion_notification(
        prefs_for_notify,
        &payload.results,
        payload.error.as_deref(),
        was_cancelled,
        elapsed,
        from_batch || !wheel_was_open,
    );
    payload
}

#[allow(clippy::too_many_arguments)]
#[tauri::command]
pub async fn execute_conversion(
    paths: Vec<String>,
    formats: Vec<String>,
    raw_mode: Option<bool>,
    merge_page_size: Option<String>,
    merge_orientation: Option<String>,
    window: tauri::WebviewWindow,
    app: AppHandle,
    state: State<'_, Arc<HostState>>,
) -> Result<ConversionCompletePayload, String> {
    if state
        .is_converting
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return Err("Another conversion is already in progress.".to_string());
    }

    let cancel = Arc::new(AtomicBool::new(false));
    if let Ok(mut guard) = state.active_cancel.lock() {
        *guard = Some(Arc::clone(&cancel));
    }
    let from_batch = window.label() == "batch";
    let from_wheel = window.label() == "wheel";
    let wheel_was_open = if let Ok(mut wheel_guard) = state.wheel.lock() {
        if wheel_guard.is_open {
            if from_wheel {
                wheel_guard.acted_epoch = wheel_guard.open_epoch;
            }
            true
        } else {
            false
        }
    } else {
        false
    };

    let state_arc = Arc::clone(&*state);
    let _busy_guard = ConversionBusyGuard {
        state: Arc::clone(&state_arc),
    };

    let prefs = state_arc.prefs.lock().map(|g| g.clone()).unwrap_or_default();
    let prefs_for_notify = prefs.clone();
    let path_bufs: Vec<PathBuf> = paths.iter().map(PathBuf::from).collect();
    let app_for_progress = app.clone();
    let cancel_for_job = Arc::clone(&cancel);
    let started = std::time::Instant::now();
    let raw = raw_mode.unwrap_or(false);
    let merge_page_size = merge_page_size
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let merge_orientation = merge_orientation
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let outcome = tokio::task::spawn_blocking(move || {
        convert_files_with_merge_options(
            &path_bufs,
            &formats,
            &prefs,
            &cancel_for_job,
            Some(&|percent, label| {
                let _ = app_for_progress.emit(
                    "conversion:progress",
                    json!({
                        "percent": percent,
                        "label": label,
                    }),
                );
            }),
            raw,
            merge_page_size.as_deref(),
            merge_orientation.as_deref(),
        )
    })
    .await
    .map_err(|e| e.to_string())?;

    Ok(finish_conversion_outcome(
        &app,
        &state_arc,
        &prefs_for_notify,
        outcome,
        started.elapsed(),
        from_batch,
        wheel_was_open,
    ))
}

#[allow(clippy::too_many_arguments)]
#[tauri::command]
pub async fn execute_manual_crop(
    paths: Vec<String>,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    window: tauri::WebviewWindow,
    app: AppHandle,
    state: State<'_, Arc<HostState>>,
) -> Result<ConversionCompletePayload, String> {
    if state
        .is_converting
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return Err("Another conversion is already in progress.".to_string());
    }

    let cancel = Arc::new(AtomicBool::new(false));
    if let Ok(mut guard) = state.active_cancel.lock() {
        *guard = Some(Arc::clone(&cancel));
    }
    let from_batch = window.label() == "batch";
    let from_wheel = window.label() == "wheel";
    let wheel_was_open = if let Ok(mut wheel_guard) = state.wheel.lock() {
        if wheel_guard.is_open {
            if from_wheel {
                wheel_guard.acted_epoch = wheel_guard.open_epoch;
            }
            true
        } else {
            false
        }
    } else {
        false
    };

    let state_arc = Arc::clone(&*state);
    let _busy_guard = ConversionBusyGuard {
        state: Arc::clone(&state_arc),
    };

    let prefs = state_arc.prefs.lock().map(|g| g.clone()).unwrap_or_default();
    let prefs_for_notify = prefs.clone();
    let path_bufs: Vec<PathBuf> = paths.iter().map(PathBuf::from).collect();
    let app_for_progress = app.clone();
    let cancel_for_job = Arc::clone(&cancel);
    let started = std::time::Instant::now();

    let outcome = tokio::task::spawn_blocking(move || -> Result<Vec<ConversionResult>, EngineError> {
        if cancel_for_job.load(Ordering::Relaxed) {
            return Err(EngineError::Cancelled);
        }
        let validated = crate::core::policy::validate_input_files(&path_bufs)?;
        let total = validated.len().max(1);
        let mut results = Vec::with_capacity(validated.len());

        for (idx, src) in validated.iter().enumerate() {
            if cancel_for_job.load(Ordering::Relaxed) {
                return Err(EngineError::Cancelled);
            }
            let name = src
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("image");
            let pct = ((idx * 100) / total) as u8;
            let _ = app_for_progress.emit(
                "conversion:progress",
                json!({
                    "percent": pct,
                    "label": format!("Cropping {name}"),
                }),
            );

            match crate::engines::image_tools::apply_manual_crop(
                src,
                x,
                y,
                width,
                height,
                &prefs,
                &cancel_for_job,
            ) {
                Ok(out_path) => results.push(ConversionResult {
                    source: src.to_string_lossy().into_owned(),
                    format: "CROP_MANUAL".to_string(),
                    outputs: vec![out_path.to_string_lossy().into_owned()],
                    error: None,
                }),
                Err(err) if err.is_cancelled() => return Err(EngineError::Cancelled),
                Err(err) => results.push(ConversionResult {
                    source: src.to_string_lossy().into_owned(),
                    format: "CROP_MANUAL".to_string(),
                    outputs: Vec::new(),
                    error: Some(err.to_string()),
                }),
            }
        }

        let _ = app_for_progress.emit(
            "conversion:progress",
            json!({
                "percent": 100u8,
                "label": "Done",
            }),
        );
        Ok(results)
    })
    .await
    .map_err(|e| e.to_string())?;

    Ok(finish_conversion_outcome(
        &app,
        &state_arc,
        &prefs_for_notify,
        outcome,
        started.elapsed(),
        from_batch,
        wheel_was_open,
    ))
}

#[tauri::command]
pub fn cancel_conversion(state: State<'_, Arc<HostState>>) -> Result<(), String> {
    if let Ok(guard) = state.active_cancel.lock() {
        if let Some(flag) = guard.as_ref() {
            flag.store(true, Ordering::Relaxed);
        }
    }
    Ok(())
}

#[tauri::command]
pub async fn execute_create_new(
    kind_id: String,
    target_folder: Option<String>,
    app: AppHandle,
    state: State<'_, Arc<HostState>>,
) -> Result<CreateNewResult, String> {
    if let Some(win) = app.get_webview_window("wheel") {
        let _ = win.set_focusable(false);
    }
    let state_arc = Arc::clone(&*state);
    let prefs = state_arc.prefs.lock().map(|g| g.clone()).unwrap_or_default();
    let aura_enabled = prefs.aura_enabled;

    let created = tokio::task::spawn_blocking(move || {
        let dir_opt = target_folder
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(Path::new);
        create_new_item(&kind_id, dir_opt, &prefs, true).map(|res| (res, prefs.open_after_creating))
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())?;

    if aura_enabled {
        state_arc.send_monitor_command(json!({ "cmd": "aura", "state": "success" }));
    }

    let (result, open_after) = created;
    if open_after && !Path::new(&result.path).is_dir() {
        let _ = Command::new("/usr/bin/open").arg(&result.path).spawn();
    }
    Ok(result)
}

#[tauri::command]
pub async fn get_new_file_kinds(
    app: AppHandle,
    state: State<'_, Arc<HostState>>,
) -> Result<NewFileKindsResponse, String> {
    let state_arc = Arc::clone(&*state);
    tokio::task::spawn_blocking(move || {
        let clip = bridge::clipboard_inspect().unwrap_or(ClipboardInspect {
            available: false,
            kind: "empty".to_string(),
            extension: String::new(),
            types: Vec::new(),
        });
        let kinds = built_in_kinds(clip.available);
        let tmpl_dir = AppPreferences::templates_dir();
        let _ = ensure_templates_dir_initialized(&tmpl_dir);
        let templates = scan_user_templates(&tmpl_dir);
        sync_tray_and_windows(&app, &state_arc, &tmpl_dir, false);
        NewFileKindsResponse {
            kinds,
            templates,
            clipboard: clip,
        }
    })
    .await
    .map_err(|e| e.to_string())
}

pub fn record_recent_conversion(
    app: &AppHandle,
    state: &HostState,
    results: &[ConversionResult],
) {
    let added = if let Ok(mut prefs_guard) = state.prefs.lock() {
        let now = Utc::now().to_rfc3339();
        let mut added = false;
        for r in results {
            if r.error.is_none() {
                let source_name = Path::new(&r.source)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .map(String::from)
                    .unwrap_or_else(|| conversion_stem(Path::new(&r.source)));
                for out in &r.outputs {
                    prefs_guard.push_recent(RecentConversion {
                        source_name: source_name.clone(),
                        target_format: r.format.clone(),
                        output_path: out.clone(),
                        timestamp_utc: now.clone(),
                    });
                    added = true;
                }
                // Remember which target last worked for this source extension: the wheel points an
                // amber arc at it the next time the same kind of file is selected (FLIP 0.6.0).
                if let Some(ext) = Path::new(&r.source)
                    .extension()
                    .and_then(|e| e.to_str())
                {
                    prefs_guard.record_last_target(ext, &r.format);
                }
            }
        }
        if added {
            let _ = prefs_guard.save();
        }
        added
    } else {
        false
    };

    if added {
        sync_tray_and_windows(app, state, &AppPreferences::templates_dir(), true);
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UndoLastPayload {
    pub undone: bool,
    pub moved_to_trash: usize,
    pub restored_originals: usize,
    pub message: String,
}

/// Moves the outputs of the last conversion to the Trash and restores any original that a
/// watch-folder rule moved there during that conversion. Called from the tray menu and IPC.
pub fn undo_last_conversion_internal(state: &HostState) -> UndoLastPayload {
    let outputs = state
        .last_outputs
        .lock()
        .map(|mut g| std::mem::take(&mut *g))
        .unwrap_or_default();
    let existing: Vec<String> = outputs
        .into_iter()
        .filter(|p| Path::new(p).exists())
        .collect();
    if existing.is_empty() {
        return UndoLastPayload {
            undone: false,
            moved_to_trash: 0,
            restored_originals: 0,
            message: "No files from the last conversion to undo.".to_string(),
        };
    }

    // Restore originals first (the outputs they replaced are about to go to the Trash anyway).
    let originals = state
        .last_trashed_originals
        .lock()
        .map(|mut g| std::mem::take(&mut *g))
        .unwrap_or_default();
    let mut restored_originals = 0usize;
    if !originals.is_empty() {
        let payload = serde_json::Value::Array(originals);
        match bridge::restore_from_trash(&payload) {
            Ok(res) => {
                restored_originals = res
                    .get("restored")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0) as usize;
            }
            Err(e) => log_event("undo.restore.error", Some(json!({ "error": e.to_string() }))),
        }
    }

    let moved_to_trash = match bridge::trash_paths(&existing) {
        Ok(res) => {
            let count = res
                .get("trashed")
                .and_then(|v| v.as_array())
                .map(|a| a.len())
                .unwrap_or(0);
            log_event(
                "undo.last-conversion",
                Some(json!({ "count": count, "restored": restored_originals, "files": existing })),
            );
            count
        }
        Err(e) => {
            log_event("undo.trash.error", Some(json!({ "error": e.to_string() })));
            // Put the list back so the user can retry.
            if let Ok(mut guard) = state.last_outputs.lock() {
                *guard = existing;
            }
            0
        }
    };

    let undone = moved_to_trash > 0;
    let message = if undone {
        let mut m = format!(
            "Undid last conversion: moved {moved_to_trash} file(s) to Trash."
        );
        if restored_originals > 0 {
            m.push_str(&format!(" Originals restored: {restored_originals}."));
        }
        m
    } else {
        "Could not undo the last conversion.".to_string()
    };
    UndoLastPayload {
        undone,
        moved_to_trash,
        restored_originals,
        message,
    }
}

#[tauri::command]
pub fn undo_last_conversion(state: State<'_, Arc<HostState>>) -> UndoLastPayload {
    undo_last_conversion_internal(state.inner())
}

#[tauri::command]
pub fn get_preferences(state: State<'_, Arc<HostState>>) -> Result<AppPreferences, String> {
    let mut guard = state
        .prefs
        .lock()
        .map_err(|_| "Preferences lock poisoned".to_string())?;
    startup::sync_preferences_with_launch_agent(&mut guard);
    Ok(guard.clone())
}

pub fn merge_and_validate_preferences(
    mut prefs: AppPreferences,
    existing: &AppPreferences,
) -> Result<AppPreferences, String> {
    DragTriggerShortcut::parse(Some(&prefs.drag_trigger)).map_err(|e| e.to_string())?;
    IdleShortcut::parse(&prefs.idle_shortcut).map_err(|e| e.to_string())?;
    prefs.sanitize();
    prefs.onboarding_completed = prefs.onboarding_completed || existing.onboarding_completed;
    if !existing.recent_conversions.is_empty() {
        prefs.recent_conversions = existing.recent_conversions.clone();
    }
    Ok(prefs)
}

#[tauri::command]

/// The Homebrew formula an engine id installs, or an error naming the supported ids.
///
/// Only the engines the port really uses are installable; `whisper` is left out because it needs
/// a model download on top of the binary, which the app does not do silently.
pub fn install_engine_formula(engine: &str) -> Result<&'static str, String> {
    match engine.trim().to_ascii_lowercase().as_str() {
        "pandoc" => Ok("pandoc"),
        "ffmpeg" => Ok("ffmpeg"),
        "ghostscript" => Ok("ghostscript"),
        other => Err(format!(
            "Unknown engine: {other}. Installable engines are pandoc, ffmpeg and ghostscript."
        )),
    }
}

/// The Homebrew binary to use: the Apple-silicon prefix first, then Intel, then `PATH`.
fn brew_binary() -> Result<PathBuf, String> {
    for candidate in ["/opt/homebrew/bin/brew", "/usr/local/bin/brew"] {
        let path = PathBuf::from(candidate);
        if path.is_file() {
            return Ok(path);
        }
    }
    Err("Homebrew is not installed. Install it from https://brew.sh and try again.".to_string())
}

/// Runs `brew install <formula>` and returns the tail of its output as the log the UI shows.
fn run_brew_install(brew: &Path, formula: &str) -> Result<String, String> {
    let output = std::process::Command::new(brew)
        .arg("install")
        .arg("--formula")
        .arg(formula)
        .env("HOMEBREW_NO_AUTO_UPDATE", "1")
        .env("HOMEBREW_NO_INSTALL_CLEANUP", "1")
        .output()
        .map_err(|e| format!("Could not run Homebrew: {e}"))?;
    let mut log = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !stderr.trim().is_empty() {
        if !log.is_empty() {
            log.push('\n');
        }
        log.push_str(&stderr);
    }
    let tail: String = {
        let chars: Vec<char> = log.trim().chars().collect();
        let start = chars.len().saturating_sub(2000);
        chars[start..].iter().collect()
    };
    if output.status.success() {
        Ok(tail)
    } else {
        Err(format!(
            "Homebrew could not install {formula}: {}",
            if tail.is_empty() {
                "no output".to_string()
            } else {
                tail
            }
        ))
    }
}

/// A release package that was downloaded and passed its SHA-256 check.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateDownload {
    pub path: String,
    pub name: String,
    pub sha256: String,
}

fn curl_text(url: &str) -> Result<String, String> {
    let output = Command::new("/usr/bin/curl")
        .args(["-fsSL", "--max-time", "60", "--proto", "=https", url])
        .output()
        .map_err(|e| format!("Could not run curl: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(format!(
            "Download failed: {}",
            if stderr.is_empty() {
                "curl error".to_string()
            } else {
                stderr
            }
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn releases_api_url(repo_url: Option<&str>) -> Result<String, String> {
    let from_arg = repo_url.map(str::trim).filter(|s| !s.is_empty());
    let from_env = std::env::var("FLIP_UPDATE_REPO_URL").ok();
    let effective = from_arg.or(from_env.as_deref().map(str::trim).filter(|s| !s.is_empty()));
    match effective {
        Some(raw) => updater::normalize_github_releases_api_url(raw),
        None => Ok(updater::DEFAULT_GITHUB_RELEASES_API.to_string()),
    }
}

fn unique_download_path(dir: &Path, name: &str) -> PathBuf {
    let candidate = dir.join(name);
    if !candidate.exists() {
        return candidate;
    }
    let path = Path::new(name);
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or(name);
    let ext = path.extension().and_then(|s| s.to_str());
    for index in 2..1000 {
        let file = match ext {
            Some(ext) => format!("{stem} {index}.{ext}"),
            None => format!("{stem} {index}"),
        };
        let candidate = dir.join(file);
        if !candidate.exists() {
            return candidate;
        }
    }
    dir.join(format!("{stem}-{}", Utc::now().timestamp()))
}

/// Downloads the macOS package of the latest release into ~/Downloads and verifies its SHA-256
/// against the release's SHA256SUMS before returning its path (FLIP 0.6.3 update-from-the-app,
/// macOS edition: the user drags the verified package to Applications).
pub fn download_update_blocking(repo_url: Option<&str>) -> Result<UpdateDownload, String> {
    let api_url = releases_api_url(repo_url)?;
    let release_text = curl_text(&api_url)?;
    let release: serde_json::Value = serde_json::from_str(&release_text)
        .map_err(|e| format!("GitHub sent an unreadable release: {e}"))?;
    let assets = updater::select_macos_assets(&release)?;
    let checksums_url = assets.checksums_url.ok_or_else(|| {
        "This release has no SHA256SUMS file, so the download cannot be verified.".to_string()
    })?;
    let sums = curl_text(&checksums_url)?;
    let expected = updater::parse_sha256sums(&sums, &assets.package_name)?;
    let dir = dirs::download_dir().ok_or_else(|| "No Downloads folder in this account".to_string())?;
    let dest = unique_download_path(&dir, &assets.package_name);
    let sha256 =
        updater::download_and_verify(Path::new("/usr/bin/curl"), &assets.package_url, &dest, &expected)?;
    log_event("updater.downloaded", Some(json!({ "name": assets.package_name })));
    Ok(UpdateDownload {
        path: dest.to_string_lossy().into_owned(),
        name: assets.package_name,
        sha256,
    })
}


/// The first characters of a text file, for the Space preview.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TextPreview {
    pub text: String,
    pub truncated: bool,
    pub bytes: u64,
}

pub const TEXT_PREVIEW_MAX_BYTES: usize = 16 * 1024;
pub const TEXT_PREVIEW_MAX_CHARS: usize = 4000;

#[tauri::command]
pub async fn get_text_preview(path: String) -> Result<TextPreview, String> {
    tokio::task::spawn_blocking(move || -> Result<TextPreview, String> {
        use std::io::Read;
        let path_ref = Path::new(&path);
        let meta = std::fs::metadata(path_ref).map_err(|e| format!("Could not read {path}: {e}"))?;
        if !meta.is_file() {
            return Err("Not a file".to_string());
        }
        let file = std::fs::File::open(path_ref).map_err(|e| format!("Could not open {path}: {e}"))?;
        let mut buf = Vec::new();
        file.take(TEXT_PREVIEW_MAX_BYTES as u64)
            .read_to_end(&mut buf)
            .map_err(|e| e.to_string())?;
        let truncated = meta.len() > TEXT_PREVIEW_MAX_BYTES as u64;
        let text: String = String::from_utf8_lossy(&buf)
            .chars()
            .take(TEXT_PREVIEW_MAX_CHARS)
            .collect();
        Ok(TextPreview {
            text,
            truncated,
            bytes: meta.len(),
        })
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn download_update(repo_url: Option<String>) -> Result<UpdateDownload, String> {
    tokio::task::spawn_blocking(move || download_update_blocking(repo_url.as_deref()))
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn export_settings_file(
    state: State<'_, Arc<HostState>>,
) -> Result<Option<String>, String> {
    let prefs = state.prefs.lock().map(|g| g.clone()).unwrap_or_default();
    tokio::task::spawn_blocking(move || -> Result<Option<String>, String> {
        let default_name = format!("FLIP-settings-{}.json", Utc::now().format("%Y%m%d"));
        let picked = bridge::pick_file("save", Some("Export FLIP settings"), Some(&default_name))
            .map_err(|e| e.to_string())?;
        if picked.cancelled || !picked.ok {
            return Ok(None);
        }
        let Some(path) = picked.path else {
            return Ok(None);
        };
        let json = settings_io::export_settings(&prefs).map_err(|e| e.to_string())?;
        std::fs::write(&path, json).map_err(|e| format!("Could not write {path}: {e}"))?;
        log_event("settings.exported", None);
        Ok(Some(path))
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn import_settings_file(
    app: AppHandle,
    state: State<'_, Arc<HostState>>,
) -> Result<Option<String>, String> {
    let current = state.prefs.lock().map(|g| g.clone()).unwrap_or_default();
    let chosen = tokio::task::spawn_blocking(move || -> Result<Option<(String, AppPreferences)>, String> {
        let picked = bridge::pick_file("open", Some("Import FLIP settings"), None)
            .map_err(|e| e.to_string())?;
        if picked.cancelled || !picked.ok {
            return Ok(None);
        }
        let Some(path) = picked.path else {
            return Ok(None);
        };
        let raw = std::fs::read_to_string(&path).map_err(|e| format!("Could not read {path}: {e}"))?;
        let imported = settings_io::import_settings(&raw, &current).map_err(|e| e.to_string())?;
        Ok(Some((path, imported)))
    })
    .await
    .map_err(|e| e.to_string())??;

    let Some((path, imported)) = chosen else {
        return Ok(None);
    };

    let saved = {
        let mut guard = state
            .prefs
            .lock()
            .map_err(|_| "Preferences lock poisoned".to_string())?;
        let merged = merge_and_validate_preferences(imported, &guard)?;
        let desired_login = merged.launch_at_login;
        let actual_login = startup::is_launch_at_login_enabled();
        if desired_login != guard.launch_at_login || desired_login != actual_login {
            startup::set_launch_at_login(desired_login)?;
        }
        merged.save().map_err(|e| e.to_string())?;
        *guard = merged.clone();
        merged
    };

    state.sync_monitor_config();
    let _ = app.emit("prefs:changed", &saved);
    log_event("settings.imported", None);
    Ok(Some(path))
}

#[tauri::command]
pub fn dismiss_engine_advice(
    engine: String,
    app: AppHandle,
    state: State<'_, Arc<HostState>>,
) -> Result<AppPreferences, String> {
    let saved = {
        let mut guard = state
            .prefs
            .lock()
            .map_err(|_| "Preferences lock poisoned".to_string())?;
        guard.dismiss_engine_advice(&engine);
        guard.save().map_err(|e| e.to_string())?;
        guard.clone()
    };
    let _ = app.emit("prefs:changed", &saved);
    Ok(saved)
}

/// One-click engine install (FLIP 0.6.0 "Installer dei motori in 1 clic"): runs Homebrew for a
/// whitelisted engine and reports the log, so a missing engine stops being a dead end.
#[tauri::command]
pub async fn install_engine(engine: String) -> Result<serde_json::Value, String> {
    let formula = install_engine_formula(&engine)?;
    let brew = brew_binary()?;
    let log = tokio::task::spawn_blocking(move || run_brew_install(&brew, formula))
        .await
        .map_err(|e| e.to_string())??;
    log_event(
        "engine.installed",
        Some(serde_json::json!({ "engine": engine, "ok": true })),
    );
    Ok(serde_json::json!({ "ok": true, "engine": engine, "log": log }))
}

#[tauri::command]
pub fn save_preferences(
    prefs: AppPreferences,
    app: AppHandle,
    state: State<'_, Arc<HostState>>,
) -> Result<AppPreferences, String> {
    let shortcuts_changed;
    let saved = {
        let mut guard = state
            .prefs
            .lock()
            .map_err(|_| "Preferences lock poisoned".to_string())?;
        let merged = merge_and_validate_preferences(prefs, &guard)?;
        shortcuts_changed = merged.idle_shortcut != guard.idle_shortcut
            || merged.drag_trigger != guard.drag_trigger;
        let desired_login = merged.launch_at_login;
        let actual_login = startup::is_launch_at_login_enabled();
        if desired_login != guard.launch_at_login || desired_login != actual_login {
            startup::set_launch_at_login(desired_login)?;
        }
        merged.save().map_err(|e| e.to_string())?;
        *guard = merged.clone();
        merged
    };

    state.sync_monitor_config();
    let _ = app.emit("prefs:changed", &saved);
    if shortcuts_changed {
        let prefs = saved.clone();
        std::thread::spawn(move || hyprland_setup::refresh_hyprland_setup(&prefs));
    }
    Ok(saved)
}

#[tauri::command]
pub async fn get_engine_status(state: State<'_, Arc<HostState>>) -> Result<EngineStatusPayload, String> {
    let prefs = state.prefs.lock().map(|g| g.clone()).unwrap_or_default();
    let tools: DetectedTools = tokio::task::spawn_blocking(move || detect_tools(Some(&prefs)))
        .await
        .map_err(|e| e.to_string())?;

    #[cfg(target_os = "linux")]
    {
        let pdf_kit =
            has_cli_tool("pdftoppm") || has_cli_tool("qpdf") || tools.ghostscript.is_some();
        let vision_ocr = has_cli_tool("tesseract");
        let av_foundation = tools.ffmpeg.is_some();
        let bridge = tools.bridge.or_else(|| std::env::current_exe().ok());
        Ok(EngineStatusPayload {
            platform: default_platform(),
            ffmpeg: tools.ffmpeg,
            ffprobe: tools.ffprobe,
            pandoc: tools.pandoc,
            bridge,
            pages: false,
            numbers: false,
            keynote: false,
            whisper: tools.whisper,
            whisper_model: tools.whisper_model,
            ghostscript: tools.ghostscript,
            native_frameworks: NativeFrameworksStatus {
                image_io: true,
                pdf_kit,
                vision_ocr,
                av_foundation,
            },
        })
    }

    #[cfg(not(target_os = "linux"))]
    Ok(EngineStatusPayload {
        platform: default_platform(),
        ffmpeg: tools.ffmpeg,
        ffprobe: tools.ffprobe,
        pandoc: tools.pandoc,
        bridge: tools.bridge,
        pages: tools.pages,
        numbers: tools.numbers,
        keynote: tools.keynote,
        whisper: tools.whisper,
        whisper_model: tools.whisper_model,
        ghostscript: tools.ghostscript,
        native_frameworks: NativeFrameworksStatus {
            image_io: true,
            pdf_kit: true,
            vision_ocr: true,
            av_foundation: true,
        },
    })
}

#[tauri::command]
pub async fn get_permissions_status(
    state: State<'_, Arc<HostState>>,
) -> Result<PermissionsStatus, String> {
    let backend = state
        .monitor_backend
        .lock()
        .ok()
        .and_then(|g| g.clone());
    let mut status = tokio::task::spawn_blocking(|| bridge::permissions(false, false, false))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
    // The bridge has no window into the live monitor, so reflect what the
    // monitor actually reported: on Wayland fallback the command-only loop
    // cannot observe global input, and the UI must say so.
    if let Some(backend) = backend {
        status.backend = Some(backend.clone());
        if backend == "wayland-fallback" {
            status.accessibility = false;
            status.input_monitoring = false;
        }
    }
    Ok(status)
}

#[tauri::command]
pub async fn request_permission(
    kind: String,
    state: State<'_, Arc<HostState>>,
) -> Result<PermissionsStatus, String> {
    let state_arc = Arc::clone(&*state);
    let status = tokio::task::spawn_blocking(move || match kind.as_str() {
        "accessibility_prompt" => bridge::permissions(true, false, false),
        "open_accessibility" => bridge::permissions(false, true, false),
        "open_automation" => bridge::permissions(false, false, true),
        "open_input_monitoring" => {
            let val = bridge::run_bridge_json(
                &[
                    "permissions".to_string(),
                    "--open-input-monitoring".to_string(),
                ],
                15,
                None,
            )?;
            serde_json::from_value(val).map_err(|e| bridge::BridgeError::InvalidOutput(e.to_string()))
        }
        other => Err(bridge::BridgeError::CommandFailed(
            "permissions".to_string(),
            format!("Unknown permission kind: {other}"),
        )),
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())?;

    state_arc.send_monitor_command(json!({ "cmd": "recheck_permissions" }));
    Ok(status)
}

pub fn resolve_feedback_kind(
    kind: &str,
    sound_on: bool,
    haptics_on: bool,
) -> Option<&'static str> {
    match kind.trim().to_ascii_lowercase().as_str() {
        "tick" => match (sound_on, haptics_on) {
            (true, true) => Some("tick"),
            (true, false) => Some("sound"),
            (false, true) => Some("alignment"),
            (false, false) => None,
        },
        "sound" => sound_on.then_some("sound"),
        "error" => sound_on.then_some("error"),
        "alignment" => haptics_on.then_some("alignment"),
        "level" => haptics_on.then_some("level"),
        "generic" => haptics_on.then_some("generic"),
        "success" => match (sound_on, haptics_on) {
            (true, true) => Some("success"),
            (true, false) => Some("success_sound"),
            (false, true) => Some("success_haptic"),
            (false, false) => None,
        },
        _ => None,
    }
}

pub fn dispatch_feedback(state: &HostState, kind: &str) {
    let (sound_on, haptics_on, haptic_intensity) = state
        .prefs
        .lock()
        .map(|g| (g.sound_enabled, g.haptics_enabled, g.haptic_intensity.clone()))
        .unwrap_or_else(|_| (true, true, "firm".to_string()));

    let Some(effective_kind) = resolve_feedback_kind(kind, sound_on, haptics_on) else {
        return;
    };

    #[cfg(target_os = "linux")]
    {
        let wav = state.wav_path.lock().ok().and_then(|g| g.clone()).or_else(|| {
            let current_exe = std::env::current_exe().ok();
            crate::host::resolve_wav_path_from(
                &[],
                current_exe.as_deref(),
                bridge::dev_checkout_dir(),
            )
        });
        let kind_owned = effective_kind.to_string();
        let intensity_owned = haptic_intensity.clone();
        std::thread::spawn(move || {
            crate::engines::audio_linux::play_feedback(
                &kind_owned,
                wav.as_deref(),
                Some(&intensity_owned),
            );
        });
    }

    #[cfg(not(target_os = "linux"))]
    {
        let has_monitor = state
            .monitor_tx
            .lock()
            .map(|g| g.is_some())
            .unwrap_or(false);
        if has_monitor {
            state.send_monitor_command(json!({
                "cmd": "feedback",
                "kind": effective_kind,
                "intensity": haptic_intensity,
            }));
            return;
        }

        let wav = state.wav_path.lock().ok().and_then(|g| g.clone()).or_else(|| {
            let current_exe = std::env::current_exe().ok();
            crate::host::resolve_wav_path_from(&[], current_exe.as_deref(), bridge::dev_checkout_dir())
        });
        std::thread::spawn(move || {
            let _ = bridge::feedback_with_intensity(
                effective_kind,
                wav.as_deref(),
                Some(&haptic_intensity),
            );
        });
    }
}

#[tauri::command]
pub fn play_wheel_feedback(kind: String, state: State<'_, Arc<HostState>>) -> Result<(), String> {
    dispatch_feedback(&state, &kind);
    Ok(())
}

#[tauri::command]
pub fn dismiss_wheel(
    reason: String,
    app: AppHandle,
    state: State<'_, Arc<HostState>>,
) -> Result<(), String> {
    hide_wheel(&app, &state, &reason);
    Ok(())
}

#[tauri::command]
pub async fn open_window(
    label: String,
    app: AppHandle,
    state: State<'_, Arc<HostState>>,
) -> Result<(), String> {
    let state_arc = Arc::clone(&*state);
    if label == "wheel" {
        tokio::task::spawn_blocking(move || {
            let prefs = state_arc.prefs.lock().map(|g| g.clone()).unwrap_or_default();
            let (selected, folder) = query_finder_context_or_fallback(&prefs);
            present_wheel_at(
                &app,
                &state_arc,
                "new",
                selected,
                false,
                Some(folder),
                None,
                None,
                None,
            )
            .map(|_| ())
        })
        .await
        .map_err(|e| e.to_string())?
    } else {
        let res = show_standard_window(&app, &state_arc, &label);
        let wheel_open = state_arc.wheel.lock().map(|g| g.is_open).unwrap_or(false);
        if wheel_open {
            let reason = match label.as_str() {
                "settings" => "open-settings",
                "batch" => "open-batch",
                _ => "open-window",
            };
            hide_wheel(&app, &state_arc, reason);
        }
        res
    }
}

#[tauri::command]
pub fn open_templates_folder(
    app: AppHandle,
    state: State<'_, Arc<HostState>>,
) -> Result<(), String> {
    open_templates_folder_in_finder()?;
    sync_tray_and_windows(&app, &state, &AppPreferences::templates_dir(), false);
    Ok(())
}

#[tauri::command]
pub fn reveal_logs() -> Result<(), String> {
    reveal_logs_in_finder()
}

#[tauri::command]
pub async fn reveal_in_finder(paths: Vec<String>) -> Result<(), String> {
    tokio::task::spawn_blocking(move || {
        let refs: Vec<&Path> = paths.iter().map(Path::new).collect();
        bridge::finder_reveal(&refs, false)
    })
    .await
    .map_err(|e| e.to_string())?
    .map(|_| ())
    .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn get_recent_conversions(
    state: State<'_, Arc<HostState>>,
) -> Result<Vec<RecentConversion>, String> {
    state
        .prefs
        .lock()
        .map(|g| g.recent_conversions.clone())
        .map_err(|_| "Preferences lock poisoned".to_string())
}

#[tauri::command]
pub async fn get_quick_actions_status() -> Result<QuickActionsStatus, String> {
    tokio::task::spawn_blocking(|| Ok(quick_actions::get_quick_actions_status()))
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn install_finder_quick_actions(
    install_cli: Option<bool>,
) -> Result<QuickActionsStatus, String> {
    let with_cli = install_cli.unwrap_or(false);
    tokio::task::spawn_blocking(move || quick_actions::install_quick_actions(with_cli))
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn uninstall_finder_quick_actions(
    remove_cli: Option<bool>,
) -> Result<QuickActionsStatus, String> {
    let with_cli = remove_cli.unwrap_or(false);
    tokio::task::spawn_blocking(move || quick_actions::uninstall_quick_actions(with_cli))
        .await
        .map_err(|e| e.to_string())?
}

fn current_prefs(state: &State<'_, Arc<HostState>>) -> AppPreferences {
    state.prefs.lock().map(|g| g.clone()).unwrap_or_default()
}

#[tauri::command]
pub async fn get_hyprland_setup(
    state: State<'_, Arc<HostState>>,
) -> Result<HyprlandSetupStatus, String> {
    let prefs = current_prefs(&state);
    tokio::task::spawn_blocking(move || hyprland_setup::hyprland_setup_status(&prefs))
        .await
        .map_err(|e| e.to_string())
}

/// Sets up everything Hyprland needs in one go: the wheel shortcut, the drag
/// trigger and the file manager's context menu.
#[tauri::command]
pub async fn install_hyprland_setup(
    state: State<'_, Arc<HostState>>,
) -> Result<HyprlandSetupStatus, String> {
    let prefs = current_prefs(&state);
    tokio::task::spawn_blocking(move || {
        let status = hyprland_setup::install_hyprland_setup(&prefs)?;
        quick_actions::install_quick_actions(false)?;
        // Read again now that the menus are there too.
        Ok(HyprlandSetupStatus {
            backup_path: status.backup_path,
            ..hyprland_setup::hyprland_setup_status(&prefs)
        })
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn uninstall_hyprland_setup(
    state: State<'_, Arc<HostState>>,
) -> Result<HyprlandSetupStatus, String> {
    let prefs = current_prefs(&state);
    tokio::task::spawn_blocking(move || hyprland_setup::uninstall_hyprland_setup(&prefs))
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn check_for_updates(repo_url: Option<String>) -> Result<UpdateCheckResult, String> {
    tokio::task::spawn_blocking(move || updater::check_github_updates(repo_url.as_deref()))
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
pub fn open_release_url(url: String) -> Result<(), String> {
    let validated = updater::validate_release_html_url(&url)?;
    Command::new("/usr/bin/open")
        .arg(&validated)
        .spawn()
        .map_err(|e| format!("Failed to open GitHub release in browser: {e}"))?;
    Ok(())
}

/// Opens the Settings window on a specific tab (the wheel's "open Engines" advice link).
#[tauri::command]
pub fn open_settings_tab(tab: String, app: AppHandle, state: State<'_, Arc<HostState>>) -> Result<(), String> {
    let payload = SettingsNavigatePayload {
        tab: tab.trim().to_string(),
        check_updates: false,
    };
    let should_emit = if let Ok(mut pending) = state.pending_settings_nav.lock() {
        if state.settings_mounted.load(Ordering::SeqCst) {
            *pending = None;
            true
        } else {
            *pending = Some(payload.clone());
            false
        }
    } else {
        true
    };
    show_standard_window(&app, &state, "settings")?;
    if should_emit {
        if let Some(win) = app.get_webview_window("settings") {
            let _ = win.emit("settings:navigate", &payload);
        }
    }
    Ok(())
}

#[tauri::command]
pub fn consume_settings_navigation(
    state: State<'_, Arc<HostState>>,
) -> Result<Option<SettingsNavigatePayload>, String> {
    let mut pending_guard = state
        .pending_settings_nav
        .lock()
        .map_err(|_| "Settings navigation lock poisoned".to_string())?;
    state.settings_mounted.store(true, Ordering::SeqCst);
    Ok(pending_guard.take())
}

#[tauri::command]
pub async fn get_diagnostics_report(state: State<'_, Arc<HostState>>) -> Result<String, String> {
    let prefs = state.prefs.lock().map(|g| g.clone()).unwrap_or_default();
    tokio::task::spawn_blocking(move || {
        let macos_version = collect_macos_sw_vers();
        let tools = detect_tools(Some(&prefs));
        let perms_res = bridge::permissions(false, false, false).map_err(|e| e.to_string());
        let log_lines = global_logger().tail_events(DIAGNOSTICS_TAIL_LINES);
        let home = dirs::home_dir();
        format_diagnostics_markdown(&DiagnosticsReportInput {
            app_version: updater::current_version(),
            macos_version: &macos_version,
            tools: &tools,
            permissions: perms_res.as_ref().map_err(|e| e.as_str()),
            prefs: &prefs,
            log_lines: &log_lines,
            home_dir: home.as_deref(),
        })
    })
    .await
    .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_brew(dir: &Path, exit_code: i32) -> PathBuf {
        let path = dir.join("brew");
        std::fs::write(
            &path,
            format!("#!/bin/sh\nprintf '%s\\n' \"$@\" >> \"{}/brew-args.txt\"\nfor last do :; done\nprintf 'installed %s\\n' \"$last\"\nexit {exit_code}\n", dir.display()),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        path
    }

    #[test]
    fn install_engine_formula_accepts_only_the_supported_engines() {
        assert_eq!(install_engine_formula("pandoc").unwrap(), "pandoc");
        assert_eq!(install_engine_formula(" FFmpeg ").unwrap(), "ffmpeg");
        assert_eq!(install_engine_formula("ghostscript").unwrap(), "ghostscript");
        assert!(install_engine_formula("whisper").is_err());
        assert!(install_engine_formula("rm -rf /").is_err());
    }

    #[test]
    fn run_brew_install_reports_the_log_and_the_failure() {
        let dir = tempfile::tempdir().unwrap();
        let brew = fake_brew(dir.path(), 0);
        let log = run_brew_install(&brew, "pandoc").expect("fake brew succeeds");
        assert!(log.contains("installed pandoc"), "{log}");
        let args = std::fs::read_to_string(dir.path().join("brew-args.txt")).unwrap();
        assert_eq!(args.lines().collect::<Vec<_>>(), vec!["install", "--formula", "pandoc"]);

        let failing = fake_brew(dir.path(), 1);
        let err = run_brew_install(&failing, "ffmpeg").expect_err("fake brew fails");
        assert!(err.contains("could not install ffmpeg"), "{err}");
    }

    use std::time::Duration;

    #[test]
    fn completion_notification_threshold_and_preference_logic() {
        let mut prefs = AppPreferences::default();
        let ok_one = vec![ConversionResult {
            source: "/tmp/photo.heic".to_string(),
            format: "PNG".to_string(),
            outputs: vec!["/tmp/photo.png".to_string()],
            error: None,
        }];

        // Wheel quick conversion (< 3s) stays silent
        assert!(build_conversion_notification(
            &prefs,
            &ok_one,
            None,
            false,
            Duration::from_millis(2999),
            false
        )
        .is_none());

        // Wheel long conversion (>= 3s) triggers notification with output reveal path
        let long_wheel = build_conversion_notification(
            &prefs,
            &ok_one,
            None,
            false,
            Duration::from_secs(3),
            false,
        )
        .unwrap();
        assert_eq!(long_wheel.title, "FLIP Conversion Complete");
        assert_eq!(long_wheel.body, "Saved photo.png");
        assert_eq!(long_wheel.reveal_path, Some(PathBuf::from("/tmp/photo.png")));

        // Batch / Tray quick conversion still notifies when enabled
        let batch_quick = build_conversion_notification(
            &prefs,
            &ok_one,
            None,
            false,
            Duration::from_millis(120),
            true,
        )
        .unwrap();
        assert_eq!(batch_quick.title, "FLIP Conversion Complete");

        // Cancelled job never notifies
        assert!(build_conversion_notification(
            &prefs,
            &ok_one,
            Some("Conversion cancelled"),
            true,
            Duration::from_secs(10),
            true
        )
        .is_none());

        // Multi-output and failure cases
        let multi = vec![
            ConversionResult {
                source: "/tmp/a.png".to_string(),
                format: "JPG".to_string(),
                outputs: vec!["/tmp/a.jpg".to_string(), "/tmp/b.jpg".to_string()],
                error: None,
            },
        ];
        let multi_note = build_conversion_notification(
            &prefs,
            &multi,
            None,
            false,
            Duration::from_secs(4),
            true,
        )
        .unwrap();
        assert!(multi_note.body.contains("Created 2 files"));

        let err_res = vec![ConversionResult {
            source: "/tmp/bad.png".to_string(),
            format: "JPG".to_string(),
            outputs: Vec::new(),
            error: Some("Corrupt image".to_string()),
        }];
        let err_note = build_conversion_notification(
            &prefs,
            &err_res,
            Some("Corrupt image"),
            false,
            Duration::from_secs(4),
            true,
        )
        .unwrap();
        assert_eq!(err_note.title, "FLIP Conversion Failed");
        assert_eq!(err_note.body, "Corrupt image");
        assert!(err_note.reveal_path.is_none());

        // Disabled preference suppresses all notifications
        prefs.notifications_enabled = false;
        assert!(build_conversion_notification(
            &prefs,
            &ok_one,
            None,
            false,
            Duration::from_secs(10),
            true
        )
        .is_none());
    }

    #[test]
    fn wheel_feedback_kind_respects_independent_sound_and_haptics_flags() {
        assert_eq!(resolve_feedback_kind("tick", true, true), Some("tick"));
        assert_eq!(resolve_feedback_kind("tick", true, false), Some("sound"));
        assert_eq!(resolve_feedback_kind("tick", false, true), Some("alignment"));
        assert_eq!(resolve_feedback_kind("tick", false, false), None);

        assert_eq!(resolve_feedback_kind("sound", true, true), Some("sound"));
        assert_eq!(resolve_feedback_kind("sound", true, false), Some("sound"));
        assert_eq!(resolve_feedback_kind("sound", false, true), None);
        assert_eq!(resolve_feedback_kind("sound", false, false), None);

        assert_eq!(resolve_feedback_kind("error", true, true), Some("error"));
        assert_eq!(resolve_feedback_kind("error", true, false), Some("error"));
        assert_eq!(resolve_feedback_kind("error", false, true), None);
        assert_eq!(resolve_feedback_kind("error", false, false), None);

        assert_eq!(resolve_feedback_kind("level", true, true), Some("level"));
        assert_eq!(resolve_feedback_kind("level", false, true), Some("level"));
        assert_eq!(resolve_feedback_kind("level", true, false), None);
        assert_eq!(resolve_feedback_kind("level", false, false), None);

        assert_eq!(resolve_feedback_kind("success", true, true), Some("success"));
        assert_eq!(resolve_feedback_kind("success", true, false), Some("success_sound"));
        assert_eq!(resolve_feedback_kind("success", false, true), Some("success_haptic"));
        assert_eq!(resolve_feedback_kind("success", false, false), None);

        assert_eq!(resolve_feedback_kind("unknown", true, true), None);
    }

    #[test]
    fn undo_with_nothing_to_undo_is_a_noop() {
        let state = HostState::new(AppPreferences::default());
        let payload = undo_last_conversion_internal(&state);
        assert!(!payload.undone);
        assert_eq!(payload.moved_to_trash, 0);
        assert_eq!(payload.restored_originals, 0);
        assert!(payload.message.to_lowercase().contains("no files"));
    }
}
