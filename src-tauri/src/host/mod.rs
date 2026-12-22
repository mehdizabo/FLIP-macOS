pub mod commands;
#[cfg(target_os = "linux")]
pub mod linux_session;
pub mod monitor;
#[cfg(target_os = "linux")]
pub mod monitor_linux;
pub mod tray;
pub mod watch;

use crate::core::input_gate::{ShortcutOrderGate, ShortcutPressGate};
use crate::core::logging::log_event;
use crate::core::engine_advice::{self, EngineAdvice};
use crate::core::policy::{
    availability_message, batch_actions, ext_lower, family_for_ext, groups_for_paths, order_formats,
    outputs, validate_input_files, FileGroup, FormatFamily, PolicyError, AUDIO_ALL_EXTS,
};
use crate::core::preferences::AppPreferences;
use crate::engines::{bridge, detect_tools};
use monitor::{clamp_to_screen, MonitorScreenGeom};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use tauri::path::BaseDirectory;
use tauri::{AppHandle, Emitter, LogicalPosition, LogicalSize, Manager, Position, Size, WebviewWindow, WebviewWindowBuilder, WindowEvent};

pub const WHEEL_WINDOW_SIZE: i32 = 440;

/// Spawns `/usr/bin/open` (on macOS) or `xdg-open` (on Linux) with `args` and reaps the child
/// process on a background thread so exited children never remain as zombies.
/// On Linux, macOS-only flags (`-R`, `-a <app>`) are filtered out before invoking `xdg-open`.
pub fn spawn_open_reaped<I, S>(args: I) -> Result<(), String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<std::ffi::OsStr>,
{
    #[cfg(target_os = "macos")]
    let (program, cmd_args): (&str, Vec<std::ffi::OsString>) = (
        "/usr/bin/open",
        args.into_iter().map(|s| s.as_ref().to_os_string()).collect(),
    );

    #[cfg(not(target_os = "macos"))]
    let (program, cmd_args): (&str, Vec<std::ffi::OsString>) = {
        let mut filtered = Vec::new();
        let mut skip_next = false;
        for arg in args {
            let os = arg.as_ref();
            if skip_next {
                skip_next = false;
                continue;
            }
            if os == "-R" {
                continue;
            }
            if os == "-a" {
                skip_next = true;
                continue;
            }
            filtered.push(os.to_os_string());
        }
        if filtered.is_empty() {
            return Err("No target passed to xdg-open".to_string());
        }
        ("xdg-open", filtered)
    };

    let child = std::process::Command::new(program)
        .args(&cmd_args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("Failed to invoke {program}: {e}"))?;

    let _ = std::thread::Builder::new()
        .name("flip-open-reaper".to_string())
        .spawn(move || {
            match child.wait_with_output() {
                Ok(out) if !out.status.success() => {
                    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
                    eprintln!(
                        "{program} exited with status {:?}: {}",
                        out.status.code(),
                        stderr
                    );
                    log_event(
                        "host.open.failed",
                        Some(json!({
                            "program": program,
                            "status": out.status.code(),
                            "stderr": stderr,
                        })),
                    );
                }
                Err(err) => {
                    eprintln!("Failed waiting for {program}: {err}");
                    log_event(
                        "host.open.wait_error",
                        Some(json!({ "program": program, "error": err.to_string() })),
                    );
                }
                Ok(_) => {}
            }
        });
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WheelOverlayConfig {
    pub focusable: bool,
    pub order_front: bool,
    pub make_key: bool,
    pub window_level: isize,
    pub hides_on_deactivate: bool,
    pub can_join_all_spaces: bool,
    pub full_screen_auxiliary: bool,
    pub ignores_cycle: bool,
    pub transient: bool,
    pub logical_bounds: Option<(f64, f64, f64, f64)>,
}

pub fn wheel_overlay_config(is_drag: bool, order_front: bool) -> WheelOverlayConfig {
    WheelOverlayConfig {
        focusable: !is_drag,
        order_front,
        make_key: !is_drag,
        window_level: 101, // NSPopUpMenuWindowLevel
        hides_on_deactivate: false,
        can_join_all_spaces: true,
        full_screen_auxiliary: true,
        ignores_cycle: true,
        transient: true,
        logical_bounds: None,
    }
}

pub fn configure_wheel_overlay(win: &WebviewWindow, cfg: WheelOverlayConfig) {
    configure_wheel_overlay_with_sync(win, cfg, None);
}

pub fn configure_wheel_overlay_with_sync(
    win: &WebviewWindow,
    cfg: WheelOverlayConfig,
    sync_target: Option<(Arc<HostState>, u64)>,
) {
    configure_wheel_overlay_internal(win, cfg, sync_target, None);
}

// cursor_x/cursor_y are read only by the macOS overlay sync path.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
struct WheelInitialEmit {
    cursor_x: f64,
    cursor_y: f64,
    fallback_payload: WheelStatePayload,
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn configure_wheel_overlay_internal(
    win: &WebviewWindow,
    cfg: WheelOverlayConfig,
    _sync_target: Option<(Arc<HostState>, u64)>,
    initial_emit: Option<WheelInitialEmit>,
) {
    let _ = win.set_visible_on_all_workspaces(cfg.can_join_all_spaces);
    let _ = win.set_focusable(cfg.focusable);

    #[cfg(target_os = "macos")]
    {
        let fallback_for_err = initial_emit.as_ref().map(|i| i.fallback_payload.clone());
        let win_for_emit = win.clone();
        let res = win.with_webview(move |webview| {
            use objc2_app_kit::{
                NSApplication, NSColor, NSPopUpMenuWindowLevel, NSScreen, NSWindow,
                NSWindowAnimationBehavior, NSWindowCollectionBehavior,
            };
            use objc2_foundation::{MainThreadMarker, NSPoint, NSSize};
            let ptr = webview.ns_window().cast::<NSWindow>();
            if ptr.is_null() {
                if let Some(init) = initial_emit {
                    let _ = win_for_emit.emit("wheel:state", &init.fallback_payload);
                    let _ = win_for_emit.emit(
                        "wheel:pointer-move",
                        json!({
                            "localX": init.fallback_payload.origin_x,
                            "localY": init.fallback_payload.origin_y,
                        }),
                    );
                }
                return;
            }
            // SAFETY: `with_webview` runs on the macOS main thread with a live NSWindow handle.
            unsafe {
                let ns_win = &*ptr;
                ns_win.setOpaque(false);
                ns_win.setBackgroundColor(Some(&NSColor::clearColor()));
                ns_win.setHasShadow(false);
                let mut behavior = NSWindowCollectionBehavior::empty();
                if cfg.can_join_all_spaces {
                    behavior |= NSWindowCollectionBehavior::CanJoinAllSpaces;
                }
                if cfg.full_screen_auxiliary {
                    behavior |= NSWindowCollectionBehavior::FullScreenAuxiliary;
                }
                if cfg.ignores_cycle {
                    behavior |= NSWindowCollectionBehavior::IgnoresCycle;
                }
                if cfg.transient {
                    behavior |= NSWindowCollectionBehavior::Transient;
                }
                ns_win.setCollectionBehavior(behavior);
                let level = if cfg.window_level == 101 {
                    NSPopUpMenuWindowLevel
                } else {
                    cfg.window_level
                };
                ns_win.setLevel(level);
                ns_win.setHidesOnDeactivate(cfg.hides_on_deactivate);
                ns_win.setAnimationBehavior(NSWindowAnimationBehavior::None);

                let mtm = MainThreadMarker::new();
                if let (Some((x, y, width, height)), Some(mtm)) = (cfg.logical_bounds, mtm) {
                    if let Some(primary) = NSScreen::screens(mtm).firstObject() {
                        let primary_height = primary.frame().size.height;
                        ns_win.setContentSize(NSSize::new(width, height));
                        ns_win.setFrameTopLeftPoint(NSPoint::new(x, primary_height - y));
                        let actual_frame = ns_win.frame();
                        let actual_x = actual_frame.origin.x.round() as i32;
                        let actual_y = (primary_height
                            - (actual_frame.origin.y + actual_frame.size.height))
                            .round() as i32;
                        if let Some((ref host_state, expected_epoch)) = _sync_target {
                            if let Ok(mut guard) = host_state.wheel.lock() {
                                if guard.is_open && guard.open_epoch == expected_epoch {
                                    guard.window_x = actual_x;
                                    guard.window_y = actual_y;
                                    if let Some(ref init) = initial_emit {
                                        guard.payload.origin_x = init.cursor_x - actual_x as f64;
                                        guard.payload.origin_y = init.cursor_y - actual_y as f64;
                                    }
                                }
                            }
                        }
                    }
                }

                if cfg.order_front {
                    if cfg.make_key {
                        if let Some(mtm) = mtm {
                            let ns_app = NSApplication::sharedApplication(mtm);
                            #[allow(deprecated)]
                            ns_app.activateIgnoringOtherApps(true);
                        }
                        ns_win.makeKeyAndOrderFront(None);
                    } else {
                        if let Some(mtm) = mtm {
                            let ns_app = NSApplication::sharedApplication(mtm);
                            if ns_app.isHidden() {
                                ns_app.unhideWithoutActivation();
                            }
                        }
                        ns_win.orderFrontRegardless();
                    }
                }
            }

            if let Some(init) = initial_emit {
                let synced_payload = if let Some((ref host_state, expected_epoch)) = _sync_target {
                    host_state.wheel.lock().ok().and_then(|guard| {
                        if guard.is_open && guard.open_epoch == expected_epoch {
                            Some(guard.payload.clone())
                        } else {
                            None
                        }
                    })
                } else {
                    Some(init.fallback_payload)
                };
                if let Some(payload_to_emit) = synced_payload {
                    let _ = win_for_emit.emit("wheel:state", &payload_to_emit);
                    let _ = win_for_emit.emit(
                        "wheel:pointer-move",
                        json!({
                            "localX": payload_to_emit.origin_x,
                            "localY": payload_to_emit.origin_y,
                        }),
                    );
                }
            }
        });
        if res.is_err() {
            if let Some(payload) = fallback_for_err {
                let _ = win.emit("wheel:state", &payload);
                let _ = win.emit(
                    "wheel:pointer-move",
                    json!({
                        "localX": payload.origin_x,
                        "localY": payload.origin_y,
                    }),
                );
            }
        }
    }

    #[cfg(not(target_os = "macos"))]
    {
        let _ = win.set_always_on_top(true);
        let _ = win.set_skip_taskbar(true);
        let _ = win.set_decorations(false);
        let _ = win.set_shadow(false);
        let _ = win.set_resizable(false);
        let _ = win.set_size(Size::Logical(LogicalSize::new(
            WHEEL_WINDOW_SIZE as f64,
            WHEEL_WINDOW_SIZE as f64,
        )));
        if let Some((x, y, width, height)) = cfg.logical_bounds {
            let _ = win.set_size(Size::Logical(LogicalSize::new(width, height)));
            let _ = win.set_position(Position::Logical(LogicalPosition::new(x, y)));
        }
        if cfg.order_front {
            let _ = win.show();
            // Linux-only: some compositors (Hyprland included) map a floating
            // toplevel ignoring the pre-show position and center it instead.
            // Re-assert the requested bounds now that the surface is mapped;
            // no-op on macOS (this whole branch is `not(macOS)`).
            #[cfg(target_os = "linux")]
            if let Some((x, y, width, height)) = cfg.logical_bounds {
                let _ = win.set_size(Size::Logical(LogicalSize::new(
                    WHEEL_WINDOW_SIZE as f64,
                    WHEEL_WINDOW_SIZE as f64,
                )));
                let _ = win.set_size(Size::Logical(LogicalSize::new(width, height)));
                let _ = win.set_position(Position::Logical(LogicalPosition::new(x, y)));
            }
            #[cfg(target_os = "linux")]
            crate::engines::audio_linux::set_wheel_open(true);
            if cfg.make_key {
                let _ = win.set_focus();
            }
        }
        // Linux-only, Hyprland-only runtime hints (no-op on X11/GNOME/KDE/Sway/other
        // Wayland). The macOS-only branch above is untouched.
        #[cfg(target_os = "linux")]
        crate::host::linux_session::apply_runtime_window_hints(win, "wheel");
        if let Some(init) = initial_emit {
            let _ = win.emit("wheel:state", &init.fallback_payload);
            let _ = win.emit(
                "wheel:pointer-move",
                json!({
                    "localX": init.fallback_payload.origin_x,
                    "localY": init.fallback_payload.origin_y,
                }),
            );
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WheelStatePayload {
    pub mode: String,
    pub files: Vec<String>,
    pub is_drag: bool,
    pub target_folder: String,
    pub compatible_formats: Vec<String>,
    pub batch_actions: Vec<String>,
    /// Image tool tokens (crop, rotate, scale, palette, ...) that apply to every selected file.
    #[serde(default)]
    pub tool_actions: Vec<String>,
    /// The selection split by file family ("Group by type"): one entry per kind present, each
    /// with that group's own target intersection. Empty for an empty/invalid selection.
    #[serde(default)]
    pub groups: Vec<FileGroup>,
    pub origin_x: f64,
    pub origin_y: f64,
    pub availability_message: String,
    /// The target remembered for this selection's extension, drawn as the amber "last used" arc.
    #[serde(default)]
    pub last_successful_target: Option<String>,
    /// Missing optional engines that would unlock formats in this selection (FLIP 1.0.2 advice).
    #[serde(default)]
    pub engine_advice: Vec<EngineAdvice>,
    pub family: Option<FormatFamily>,
    #[serde(default)]
    pub image_width: Option<u32>,
    #[serde(default)]
    pub image_height: Option<u32>,
}

impl WheelStatePayload {
    /// Replaces the part of the payload that depends on which files are selected (what a Finder
    /// drag brought in after the wheel had already opened) and keeps position, mode and folder.
    pub fn apply_inspection(&mut self, inspected: InspectFilesResult) {
        self.files = inspected.files;
        self.compatible_formats = inspected.compatible_formats;
        self.batch_actions = inspected.batch_actions;
        self.tool_actions = inspected.tool_actions;
        self.groups = inspected.groups;
        self.availability_message = inspected.availability_message;
        self.last_successful_target = inspected.last_successful_target;
        self.engine_advice = inspected.engine_advice;
        self.family = inspected.family;
        self.image_width = inspected.image_width;
        self.image_height = inspected.image_height;
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InspectFilesResult {
    pub files: Vec<String>,
    pub compatible_formats: Vec<String>,
    pub batch_actions: Vec<String>,
    /// Image tool tokens (crop, rotate, scale, palette, ...) that apply to every selected file.
    #[serde(default)]
    pub tool_actions: Vec<String>,
    /// The selection split by file family ("Group by type"): one entry per kind present, each
    /// with that group's own target intersection. Empty for an empty/invalid selection.
    #[serde(default)]
    pub groups: Vec<FileGroup>,
    pub availability_message: String,
    /// The target remembered for this selection's extension, drawn as the amber "last used" arc.
    #[serde(default)]
    pub last_successful_target: Option<String>,
    /// Missing optional engines that would unlock formats in this selection (FLIP 1.0.2 advice).
    #[serde(default)]
    pub engine_advice: Vec<EngineAdvice>,
    pub family: Option<FormatFamily>,
    #[serde(default)]
    pub image_width: Option<u32>,
    #[serde(default)]
    pub image_height: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SettingsNavigatePayload {
    pub tab: String,
    pub check_updates: bool,
}

#[derive(Debug, Clone)]
pub struct WheelRuntimeState {
    pub payload: WheelStatePayload,
    pub is_open: bool,
    pub window_x: i32,
    pub window_y: i32,
    pub open_epoch: u64,
    pub acted_epoch: u64,
}

pub struct HostState {
    pub prefs: Mutex<AppPreferences>,
    pub wheel: Mutex<WheelRuntimeState>,
    pub is_converting: AtomicBool,
    pub active_cancel: Mutex<Option<Arc<AtomicBool>>>,
    pub monitor_tx: Mutex<Option<std::sync::mpsc::Sender<String>>>,
    pub shutting_down: AtomicBool,
    pub opened_from_url: AtomicBool,
    pub settings_mounted: AtomicBool,
    pub pending_settings_nav: Mutex<Option<SettingsNavigatePayload>>,
    pub batch_mounted: AtomicBool,
    pub pending_batch_files: Mutex<Option<Vec<String>>>,
    pub wav_path: Mutex<Option<PathBuf>>,
    pub last_tray_templates: Mutex<Vec<tray::TemplateMenuEntry>>,
    pub order_gate: Mutex<ShortcutOrderGate>,
    pub press_gate: Mutex<ShortcutPressGate>,
    /// Outputs of the last successful conversion, for "Undo last conversion".
    pub last_outputs: Mutex<Vec<String>>,
    /// Originals moved to Trash by a watch-folder rule during the last conversion, as
    /// `{"trashed": path, "original": path}` entries, so Undo can restore them.
    pub last_trashed_originals: Mutex<Vec<serde_json::Value>>,
    /// Format tokens (paths) created by watch folders, so the watcher never converts its own output.
    pub watch_generated: Mutex<Vec<String>>,
    /// Linux input-monitor backend reported by the monitor's `ready` event
    /// (`"x11-xinput2"` / `"wayland-fallback"`). `None` until the monitor
    /// reports, and always `None` on macOS (no such backend concept there).
    /// Surfaced through `PermissionsStatus.backend` so the UI can explain
    /// Wayland compositor binds instead of claiming global input monitoring.
    pub monitor_backend: Mutex<Option<String>>,
}

impl HostState {
    pub fn new(prefs: AppPreferences) -> Self {
        let fallback = prefs.resolved_fallback_folder().to_string_lossy().into_owned();
        Self {
            prefs: Mutex::new(prefs),
            wheel: Mutex::new(WheelRuntimeState {
                payload: WheelStatePayload {
                    mode: "convert".to_string(),
                    files: Vec::new(),
                    is_drag: false,
                    target_folder: fallback,
                    compatible_formats: Vec::new(),
                    batch_actions: Vec::new(),
                    tool_actions: Vec::new(),
                    groups: Vec::new(),
                    last_successful_target: None,
                    engine_advice: Vec::new(),
                    origin_x: (WHEEL_WINDOW_SIZE / 2) as f64,
                    origin_y: (WHEEL_WINDOW_SIZE / 2) as f64,
                    availability_message: "Drop local files here".to_string(),
                    family: None,
                    image_width: None,
                    image_height: None,
                },
                is_open: false,
                window_x: 0,
                window_y: 0,
                open_epoch: 0,
                acted_epoch: 0,
            }),
            is_converting: AtomicBool::new(false),
            active_cancel: Mutex::new(None),
            monitor_tx: Mutex::new(None),
            shutting_down: AtomicBool::new(false),
            opened_from_url: AtomicBool::new(false),
            settings_mounted: AtomicBool::new(false),
            pending_settings_nav: Mutex::new(None),
            batch_mounted: AtomicBool::new(false),
            pending_batch_files: Mutex::new(None),
            wav_path: Mutex::new(None),
            last_tray_templates: Mutex::new(Vec::new()),
            order_gate: Mutex::new(ShortcutOrderGate::default()),
            press_gate: Mutex::new(ShortcutPressGate::default()),
            last_outputs: Mutex::new(Vec::new()),
            last_trashed_originals: Mutex::new(Vec::new()),
            watch_generated: Mutex::new(Vec::new()),
            monitor_backend: Mutex::new(None),
        }
    }

    pub fn send_monitor_command(&self, cmd: serde_json::Value) {
        let Ok(guard) = self.monitor_tx.lock() else {
            return;
        };
        if let Some(tx) = guard.as_ref() {
            if let Ok(line) = serde_json::to_string(&cmd) {
                let _ = tx.send(line);
            }
        }
    }

    pub fn sync_monitor_config(&self) {
        let prefs = self.prefs.lock().map(|g| g.clone()).unwrap_or_default();
        let wav = self
            .wav_path
            .lock()
            .ok()
            .and_then(|g| g.clone())
            .map(|p| p.to_string_lossy().into_owned());
        let wheel_open = self.wheel.lock().map(|g| g.is_open).unwrap_or(false);
        self.send_monitor_command(json!({
            "cmd": "set_config",
            "dragKey": prefs.drag_trigger,
            "idleShortcut": prefs.idle_shortcut,
            "mouseButton": prefs.mouse_trigger_button.map(|b| b as i64).unwrap_or(-1),
            "wavPath": wav,
            "wheelOpen": wheel_open,
            "hapticIntensity": prefs.haptic_intensity,
            "auraEnabled": prefs.aura_enabled,
            "holdToOpenEnabled": prefs.hold_to_open_enabled,
            "holdToOpenMs": prefs.hold_to_open_ms as i64,
        }));
    }

    pub fn mark_onboarding_completed(&self) {
        let Ok(mut guard) = self.prefs.lock() else {
            return;
        };
        if !guard.onboarding_completed {
            guard.onboarding_completed = true;
            let _ = guard.save();
        }
    }
}

pub fn resolve_wav_path(app: &AppHandle) -> Option<PathBuf> {
    let mut resource_candidates = Vec::new();
    if let Ok(res) = app.path().resolve("resources/flip-tick.wav", BaseDirectory::Resource) {
        resource_candidates.push(res);
    }
    if let Ok(res) = app.path().resolve("flip-tick.wav", BaseDirectory::Resource) {
        resource_candidates.push(res);
    }
    let current_exe = std::env::current_exe().ok();
    resolve_wav_path_from(
        &resource_candidates,
        current_exe.as_deref(),
        bridge::dev_checkout_dir(),
    )
}

fn probe_wav_near_exe(exe: &Path) -> Option<PathBuf> {
    let macos_dir = exe.parent()?;
    let contents = macos_dir.parent()?;
    let res_nested = contents.join("Resources").join("resources").join("flip-tick.wav");
    if res_nested.is_file() {
        return Some(res_nested);
    }
    let res_flat = contents.join("Resources").join("flip-tick.wav");
    if res_flat.is_file() {
        return Some(res_flat);
    }
    None
}

pub fn resolve_wav_path_from(
    resource_candidates: &[PathBuf],
    exe_path: Option<&Path>,
    manifest_dir: Option<&Path>,
) -> Option<PathBuf> {
    for candidate in resource_candidates {
        if candidate.is_file() {
            return Some(candidate.clone());
        }
    }
    if let Some(exe) = exe_path {
        if let Some(found) = probe_wav_near_exe(exe) {
            return Some(found);
        }
        if let Ok(canon) = std::fs::canonicalize(exe) {
            if canon != exe {
                if let Some(found) = probe_wav_near_exe(&canon) {
                    return Some(found);
                }
            }
        }
    }
    manifest_dir
        .map(|dir| dir.join("resources").join("flip-tick.wav"))
        .filter(|dev| dev.is_file())
}

/// `HERO_RETARGET`: the Tools-face token for a 3D selection Hero Studio can retarget.
///
/// FBX/GLB/GLTF carry a rig and animation; OBJ is a static mesh, so Hero Studio treats it
/// as a static pose instead of an animated retarget.
pub const HERO_RETARGET_TOKEN: &str = "HERO_RETARGET";

/// Extensions Hero Studio accepts as a retarget input (lower-case, no dot).
pub const HERO_RETARGET_EXTS: &[&str] = &["fbx", "glb", "gltf", "obj"];

/// True when the selection is non-empty and every file is a 3D format Hero Studio can open.
pub fn supports_hero_retarget_paths(paths: &[PathBuf]) -> bool {
    !paths.is_empty()
        && paths
            .iter()
            .all(|path| HERO_RETARGET_EXTS.contains(&ext_lower(path).as_str()))
}

pub fn inspect_paths_with_prefs(paths: &[String], prefs: &AppPreferences) -> InspectFilesResult {
    if paths.is_empty() {
        return InspectFilesResult {
            files: Vec::new(),
            compatible_formats: Vec::new(),
            batch_actions: Vec::new(),
            tool_actions: Vec::new(),
            groups: Vec::new(),
            availability_message: "Drop local files here".to_string(),
            last_successful_target: None,
            engine_advice: Vec::new(),
            family: None,
            image_width: None,
            image_height: None,
        };
    }

    let path_bufs: Vec<PathBuf> = paths.iter().map(PathBuf::from).collect();
    match validate_input_files(&path_bufs) {
        Ok(valid) => {
            let caps = detect_tools(Some(prefs)).capabilities();
            let raw_outputs = outputs(&valid, &caps);
            let family = valid
                .first()
                .and_then(|p| family_for_ext(&ext_lower(p)));
            let ordered = order_formats(&raw_outputs, family, Some(prefs));
            let batches = batch_actions(&valid);
            let mut tool_actions: Vec<String> = crate::engines::image_tools::tools_for_paths(&valid)
                .into_iter()
                .map(String::from)
                .collect();
            // Audio selections get the waveform export (a transparent PNG of the peaks) on top of
            // the format wheel, like images get the crop/rotate/palette tools.
            if !valid.is_empty()
                && valid
                    .iter()
                    .all(|p| AUDIO_ALL_EXTS.contains(&ext_lower(p).as_str()))
            {
                tool_actions.push("WAVEFORM_PNG".to_string());
            }
            // Supported images can also be handed to Mesh Studio instead of converted.
            if crate::mesh_studio::supports_image_paths(&valid) {
                tool_actions.push(crate::mesh_studio::OPEN_MESH_STUDIO_TOKEN.to_string());
            }
            // Rigged 3D models (and static OBJ meshes) can be retargeted in Hero Studio.
            if supports_hero_retarget_paths(&valid) {
                tool_actions.push(HERO_RETARGET_TOKEN.to_string());
            }
            let (image_width, image_height) =
                if family == Some(FormatFamily::Image) && !valid.is_empty() {
                    image::image_dimensions(&valid[0])
                        .ok()
                        .map(|(w, h)| (Some(w), Some(h)))
                        .unwrap_or((None, None))
                } else {
                    (None, None)
                };
            let groups = groups_for_paths(&valid, &caps);
            let msg = availability_message(&valid, &caps);
            // A homogeneous selection remembers one extension, so the wheel can point at the target
            // that last worked for it (and only when that target is still offered here).
            let shared_ext = {
                let mut exts = valid.iter().map(|p| ext_lower(p));
                match exts.next() {
                    Some(first) if exts.all(|ext| ext == first) => Some(first),
                    _ => None,
                }
            };
            let last_successful_target = shared_ext
                .as_deref()
                .and_then(|ext| prefs.last_target_for(ext))
                .filter(|target| ordered.iter().any(|offered| offered == target))
                .map(str::to_string);
            let engine_advice: Vec<EngineAdvice> = engine_advice::advice_for(
                &valid.iter().map(|p| ext_lower(p)).collect::<Vec<_>>(),
                &engine_advice::EngineAvailability {
                    pandoc: caps.pandoc,
                    ffmpeg: caps.ffmpeg,
                    ghostscript: caps.ghostscript,
                    whisper: caps.whisper,
                },
            )
            .into_iter()
            .filter(|a| !prefs.is_engine_advice_dismissed(&a.engine))
            .collect();
            InspectFilesResult {
                files: valid
                    .into_iter()
                    .map(|p| p.to_string_lossy().into_owned())
                    .collect(),
                compatible_formats: ordered,
                batch_actions: batches,
                tool_actions,
                groups,
                availability_message: msg,
                last_successful_target,
                engine_advice,
                family,
                image_width,
                image_height,
            }
        }
        Err(PolicyError::InvalidBatchCount) => InspectFilesResult {
            files: paths.to_vec(),
            compatible_formats: Vec::new(),
            batch_actions: Vec::new(),
            tool_actions: Vec::new(),
            groups: Vec::new(),
            availability_message: PolicyError::InvalidBatchCount.to_string(),
            last_successful_target: None,
            engine_advice: Vec::new(),
            family: None,
            image_width: None,
            image_height: None,
        },
        Err(err) => InspectFilesResult {
            files: paths.to_vec(),
            compatible_formats: Vec::new(),
            batch_actions: Vec::new(),
            tool_actions: Vec::new(),
            groups: Vec::new(),
            availability_message: err.to_string(),
            last_successful_target: None,
            engine_advice: Vec::new(),
            family: None,
            image_width: None,
            image_height: None,
        },
    }
}

pub fn attach_window_close_guard(win: &WebviewWindow, app: &AppHandle, state: &Arc<HostState>) {
    let label = win.label().to_string();
    let app_handle = app.clone();
    let state_arc = Arc::clone(state);
    win.on_window_event(move |event| {
        if let WindowEvent::CloseRequested { api, .. } = event {
            api.prevent_close();
            if label == "wheel" {
                hide_wheel(&app_handle, &state_arc, "window-close");
            } else {
                if label == "onboarding" {
                    state_arc.mark_onboarding_completed();
                }
                if let Some(w) = app_handle.get_webview_window(&label) {
                    let _ = w.hide();
                }
            }
        }
    });
}

pub fn ensure_window(
    app: &AppHandle,
    state: &Arc<HostState>,
    label: &str,
) -> Result<WebviewWindow, String> {
    if let Some(existing) = app.get_webview_window(label) {
        return Ok(existing);
    }
    let config = app
        .config()
        .app
        .windows
        .iter()
        .find(|w| w.label == label)
        .cloned()
        .ok_or_else(|| format!("Unknown window label: {label}"))?;

    let built = WebviewWindowBuilder::from_config(app, &config)
        .map_err(|e| e.to_string())?
        .build()
        .map_err(|e| e.to_string())?;
    attach_window_close_guard(&built, app, state);
    if label == "wheel" {
        configure_wheel_overlay(&built, wheel_overlay_config(true, false));
    }
    Ok(built)
}

pub fn show_standard_window(
    app: &AppHandle,
    state: &Arc<HostState>,
    label: &str,
) -> Result<(), String> {
    if label == "settings" {
        if let Some(ob) = app.get_webview_window("onboarding") {
            if ob.is_visible().unwrap_or(false) {
                state.mark_onboarding_completed();
                let _ = ob.hide();
            }
        }
    }
    let win = ensure_window(app, state, label)?;
    // Linux-only: some Wayland compositors ignore the configured onboarding
    // size and maximise the floating window (620x480 -> full height at y=0).
    // Re-assert the declared size and center before showing; no-op on macOS.
    #[cfg(target_os = "linux")]
    if label == "onboarding" {
        let _ = win.set_size(Size::Logical(LogicalSize::new(620.0, 480.0)));
        let _ = win.center();
    }
    let _ = win.show();
    let _ = win.unminimize();
    let _ = win.set_focus();
    // Linux-only: re-assert after show — some compositors apply the pre-show
    // size to the initial surface and then honour the WebView min-height.
    #[cfg(target_os = "linux")]
    if label == "onboarding" {
        let _ = win.set_size(Size::Logical(LogicalSize::new(620.0, 480.0)));
        let _ = win.center();
    }
    // Linux-only, Hyprland-only runtime hints (no-op on X11/GNOME/KDE/Sway/other Wayland).
    #[cfg(target_os = "linux")]
    crate::host::linux_session::apply_runtime_window_hints(&win, label);
    #[cfg(target_os = "macos")]
    {
        let _ = win.with_webview(|webview| {
            use objc2_app_kit::{NSApplication, NSWindow};
            use objc2_foundation::MainThreadMarker;
            if let Some(mtm) = MainThreadMarker::new() {
                let ns_app = NSApplication::sharedApplication(mtm);
                if ns_app.isHidden() {
                    ns_app.unhideWithoutActivation();
                }
                #[allow(deprecated)]
                ns_app.activateIgnoringOtherApps(true);
            }
            let ptr = webview.ns_window().cast::<NSWindow>();
            if !ptr.is_null() {
                // SAFETY: `with_webview` runs on the macOS main thread with a live NSWindow handle.
                unsafe {
                    let ns_win = &*ptr;
                    ns_win.makeKeyAndOrderFront(None);
                }
            }
        });
    }
    Ok(())
}

fn fallback_screen_center(app: &AppHandle, win: &WebviewWindow) -> (f64, f64, MonitorScreenGeom) {
    let top_bar_offset = if cfg!(target_os = "macos") { 25.0 } else { 0.0 };
    let monitor = win
        .current_monitor()
        .ok()
        .flatten()
        .or_else(|| app.primary_monitor().ok().flatten());
    if let Some(m) = monitor {
        let scale = m.scale_factor();
        let pos = m.position().to_logical::<f64>(scale);
        let size = m.size().to_logical::<f64>(scale);
        let geom = MonitorScreenGeom {
            x: pos.x,
            y: pos.y,
            width: size.width,
            height: size.height,
            visible_x: pos.x,
            visible_y: pos.y + top_bar_offset,
            visible_width: size.width,
            visible_height: (size.height - top_bar_offset).max(1.0),
            scale,
        };
        let cx = geom.visible_x + geom.visible_width / 2.0;
        let cy = geom.visible_y + geom.visible_height / 2.0;
        return (cx, cy, geom);
    }
    let geom = MonitorScreenGeom {
        x: 0.0,
        y: 0.0,
        width: 1440.0,
        height: 900.0,
        visible_x: 0.0,
        visible_y: top_bar_offset,
        visible_width: 1440.0,
        visible_height: 900.0 - top_bar_offset,
        scale: if cfg!(target_os = "macos") { 2.0 } else { 1.0 },
    };
    let cy = if cfg!(target_os = "macos") { 462.0 } else { 450.0 };
    (720.0, cy, geom)
}

#[allow(clippy::too_many_arguments)]
pub fn present_wheel_at(
    app: &AppHandle,
    state: &Arc<HostState>,
    mode: &str,
    files: Vec<String>,
    is_drag: bool,
    target_folder: Option<String>,
    cursor_x: Option<f64>,
    cursor_y: Option<f64>,
    screen: Option<&MonitorScreenGeom>,
) -> Result<WheelStatePayload, String> {
    let prefs = state.prefs.lock().map(|g| g.clone()).unwrap_or_default();
    let inspected = if files.is_empty() {
        InspectFilesResult {
            files: Vec::new(),
            compatible_formats: Vec::new(),
            batch_actions: Vec::new(),
            tool_actions: Vec::new(),
            groups: Vec::new(),
            availability_message: "Drop local files here".to_string(),
            last_successful_target: None,
            engine_advice: Vec::new(),
            family: None,
            image_width: None,
            image_height: None,
        }
    } else {
        inspect_paths_with_prefs(&files, &prefs)
    };

    let resolved_folder = target_folder
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| prefs.resolved_fallback_folder().to_string_lossy().into_owned());

    let win = ensure_window(app, state, "wheel")?;
    let (cx, cy, geom) = match (cursor_x, cursor_y, screen) {
        (Some(x), Some(y), Some(s)) => (x, y, *s),
        _ => {
            #[cfg(target_os = "linux")]
            let linux_pointer = crate::host::monitor_linux::query_pointer_and_screen::<
                x11rb::rust_connection::RustConnection,
            >(None, None);
            #[cfg(not(target_os = "linux"))]
            let linux_pointer: Option<(f64, f64, MonitorScreenGeom)> = None;
            if let Some((lx, ly, lgeom)) = linux_pointer {
                (
                    cursor_x.unwrap_or(lx),
                    cursor_y.unwrap_or(ly),
                    screen.copied().unwrap_or(lgeom),
                )
            } else {
                let (fcx, fcy, fgeom) = fallback_screen_center(app, &win);
                (cursor_x.unwrap_or(fcx), cursor_y.unwrap_or(fcy), screen.copied().unwrap_or(fgeom))
            }
        }
    };

    let (win_x, win_y) = clamp_to_screen(cx, cy, WHEEL_WINDOW_SIZE, &geom);
    let origin_x = cx - win_x as f64;
    let origin_y = cy - win_y as f64;

    let payload = WheelStatePayload {
        mode: mode.to_string(),
        files: inspected.files,
        is_drag,
        target_folder: resolved_folder,
        compatible_formats: inspected.compatible_formats,
        batch_actions: inspected.batch_actions,
        tool_actions: inspected.tool_actions,
        groups: inspected.groups,
        last_successful_target: inspected.last_successful_target,
        engine_advice: inspected.engine_advice,
        origin_x,
        origin_y,
        availability_message: inspected.availability_message,
        family: inspected.family,
        image_width: inspected.image_width,
        image_height: inspected.image_height,
    };

    let mut present_epoch = 0u64;
    if let Ok(mut guard) = state.wheel.lock() {
        guard.payload = payload.clone();
        guard.is_open = true;
        guard.window_x = win_x;
        guard.window_y = win_y;
        guard.open_epoch = guard.open_epoch.wrapping_add(1);
        present_epoch = guard.open_epoch;
    }

    let _ = win.set_size(Size::Logical(LogicalSize::new(
        WHEEL_WINDOW_SIZE as f64,
        WHEEL_WINDOW_SIZE as f64,
    )));
    let _ = win.set_position(Position::Logical(LogicalPosition::new(
        win_x as f64,
        win_y as f64,
    )));
    let mut overlay_cfg = wheel_overlay_config(is_drag, true);
    overlay_cfg.logical_bounds = Some((
        win_x as f64,
        win_y as f64,
        WHEEL_WINDOW_SIZE as f64,
        WHEEL_WINDOW_SIZE as f64,
    ));
    configure_wheel_overlay_internal(
        &win,
        overlay_cfg,
        Some((Arc::clone(state), present_epoch)),
        Some(WheelInitialEmit {
            cursor_x: cx,
            cursor_y: cy,
            fallback_payload: payload.clone(),
        }),
    );
    // Linux-only belt-and-braces (same pattern as the onboarding re-assert in
    // `show_standard_window`): Hyprland may have centered the floating wheel
    // at map time, ignoring the pre-show position set above, so re-assert the
    // cursor-relative position after the overlay configuration/show.
    #[cfg(target_os = "linux")]
    let _ = win.set_position(Position::Logical(LogicalPosition::new(
        win_x as f64,
        win_y as f64,
    )));
    // Linux/Hyprland-only: `set_position` (xdg_toplevel) is ignored by Hyprland
    // 0.57.2 for floating windows already mapped/centered by window rules, so the
    // wheel is really moved under the cursor via the compositor dispatcher.
    // `win_x`/`win_y` are already clamped by `clamp_to_screen` above. No-op on
    // every other compositor (they keep the `set_position` behaviour).
    #[cfg(target_os = "linux")]
    crate::host::linux_session::hyprland_move_wheel_to(win_x, win_y);
    if !is_drag {
        let _ = win.set_focus();
    }

    state.send_monitor_command(json!({
        "cmd": "wheel_state",
        "open": true
    }));
    if prefs.aura_enabled {
        state.send_monitor_command(json!({
            "cmd": "aura",
            "state": "active"
        }));
    }

    log_event(
        "wheel.open",
        Some(json!({
            "mode": payload.mode,
            "isDrag": payload.is_drag,
            "fileCount": payload.files.len(),
            "x": win_x,
            "y": win_y,
        })),
    );

    Ok(payload)
}

pub fn hide_wheel(app: &AppHandle, state: &Arc<HostState>, reason: &str) {
    let was_open = if let Ok(mut guard) = state.wheel.lock() {
        let prev = guard.is_open;
        guard.is_open = false;
        guard.payload.is_drag = false;
        prev
    } else {
        false
    };
    if !was_open && reason != "window-close" {
        return;
    }
    state.send_monitor_command(json!({
        "cmd": "wheel_state",
        "open": false
    }));
    #[cfg(target_os = "linux")]
    crate::engines::audio_linux::set_wheel_open(false);
    if reason == "escape-key" || reason == "drag-ended" {
        state.send_monitor_command(json!({
            "cmd": "aura",
            "state": "off"
        }));
    }
    if let Some(win) = app.get_webview_window("wheel") {
        let _ = win.hide();
        let _ = win.set_focusable(false);
        #[cfg(target_os = "macos")]
        {
            let any_standard_visible = ["settings", "batch", "onboarding"].iter().any(|lbl| {
                app.get_webview_window(lbl)
                    .and_then(|w| w.is_visible().ok())
                    .unwrap_or(false)
            });
            if !any_standard_visible
                && !matches!(
                    reason,
                    "create-new-completed" | "open-settings" | "open-batch"
                )
            {
                let _ = win.with_webview(|_| {
                    use objc2_app_kit::NSApplication;
                    use objc2_foundation::MainThreadMarker;
                    if let Some(mtm) = MainThreadMarker::new() {
                        let ns_app = NSApplication::sharedApplication(mtm);
                        if ns_app.isActive() {
                            ns_app.hide(None);
                        }
                    }
                });
            }
        }
    }
    log_event("wheel.dismiss", Some(json!({ "reason": reason })));
}

pub fn query_finder_context_or_fallback(prefs: &AppPreferences) -> (Vec<String>, String) {
    #[cfg(target_os = "linux")]
    let ctx_result = crate::engines::bridge_linux::finder_context();
    #[cfg(not(target_os = "linux"))]
    let ctx_result = bridge::finder_context();
    match ctx_result {
        Ok(ctx) => {
            let folder = if !ctx.target_folder.trim().is_empty()
                && Path::new(&ctx.target_folder).is_dir()
            {
                ctx.target_folder
            } else {
                prefs.resolved_fallback_folder().to_string_lossy().into_owned()
            };
            (ctx.selected_files, folder)
        }
        Err(_) => (
            Vec::new(),
            prefs.resolved_fallback_folder().to_string_lossy().into_owned(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn inspect_paths_validates_local_files_and_offers_zip_for_a_lone_folder() {
        let dir = tempdir().unwrap();
        let prefs = AppPreferences::default();

        let empty = inspect_paths_with_prefs(&[], &prefs);
        assert!(empty.compatible_formats.is_empty());
        assert_eq!(empty.availability_message, "Drop local files here");

        let png = dir.path().join("sample.png");
        fs::write(&png, b"fake").unwrap();
        let res = inspect_paths_with_prefs(&[png.to_string_lossy().into_owned()], &prefs);
        assert_eq!(res.files.len(), 1);
        assert!(res.compatible_formats.contains(&"JPG".to_string()));
        assert!(!res.compatible_formats.contains(&"PNG".to_string()));
        assert_eq!(res.family, Some(FormatFamily::Image));
        assert!(res.availability_message.is_empty());

        // A lone folder is archivable: the wheel offers ZIP next to the folder, no refusal.
        let dir_res = inspect_paths_with_prefs(&[dir.path().to_string_lossy().into_owned()], &prefs);
        assert_eq!(dir_res.compatible_formats, vec!["ZIP".to_string()]);
        assert!(dir_res.availability_message.is_empty());
    }

    fn empty_payload() -> WheelStatePayload {
        WheelStatePayload {
            mode: "convert".to_string(),
            files: Vec::new(),
            is_drag: true,
            target_folder: "/tmp".to_string(),
            compatible_formats: Vec::new(),
            batch_actions: Vec::new(),
            tool_actions: Vec::new(),
            groups: Vec::new(),
            origin_x: 220.0,
            origin_y: 220.0,
            availability_message: "Drop local files here".to_string(),
            last_successful_target: None,
            engine_advice: Vec::new(),
            family: None,
            image_width: None,
            image_height: None,
        }
    }

    #[test]
    fn inspect_paths_reports_the_remembered_target_only_when_offered() {
        let dir = tempfile::tempdir().unwrap();
        let photo = dir.path().join("shot.jpg");
        std::fs::write(&photo, [0u8; 16]).unwrap();
        let path = photo.to_string_lossy().into_owned();

        let mut prefs = AppPreferences::default();
        prefs.record_last_target("jpg", "PNG");
        let remembered = inspect_paths_with_prefs(std::slice::from_ref(&path), &prefs);
        assert_eq!(remembered.last_successful_target.as_deref(), Some("PNG"));

        // A target that this selection cannot produce is never pointed at.
        prefs.record_last_target("jpg", "NOT_A_TARGET");
        let stale = inspect_paths_with_prefs(&[path], &prefs);
        assert_eq!(stale.last_successful_target, None);
    }

    #[test]
    fn inspect_paths_offers_the_waveform_tool_for_audio_only() {
        let dir = tempfile::tempdir().unwrap();
        let prefs = AppPreferences::default();
        let track = dir.path().join("track.mp3");
        std::fs::write(&track, b"ID3fake").unwrap();
        let audio =
            inspect_paths_with_prefs(&[track.to_string_lossy().into_owned()], &prefs);
        assert!(
            audio.tool_actions.contains(&"WAVEFORM_PNG".to_string()),
            "{:?}",
            audio.tool_actions
        );

        let image = dir.path().join("photo.png");
        std::fs::write(&image, [0u8; 8]).unwrap();
        let img = inspect_paths_with_prefs(&[image.to_string_lossy().into_owned()], &prefs);
        assert!(!img.tool_actions.contains(&"WAVEFORM_PNG".to_string()));

        // A mixed selection gets neither: the tool converts one kind of file.
        let mixed = inspect_paths_with_prefs(
            &[
                dir.path().join("track.mp3").to_string_lossy().into_owned(),
                dir.path().join("photo.png").to_string_lossy().into_owned(),
            ],
            &prefs,
        );
        assert!(!mixed.tool_actions.contains(&"WAVEFORM_PNG".to_string()));
    }

    #[test]
    fn inspect_paths_offers_mesh_studio_only_for_supported_images() {
        let dir = tempfile::tempdir().unwrap();
        let prefs = AppPreferences::default();
        let token = crate::mesh_studio::OPEN_MESH_STUDIO_TOKEN.to_string();
        let inspect = |name: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, [0u8; 8]).unwrap();
            inspect_paths_with_prefs(&[path.to_string_lossy().into_owned()], &prefs)
        };

        for name in ["photo.png", "photo.jpg", "photo.jpeg", "photo.webp", "photo.JPG"] {
            let payload = inspect(name);
            assert!(payload.tool_actions.contains(&token), "{name}: {:?}", payload.tool_actions);
        }
        // Valid FLIP images that Mesh Studio's interface cannot open.
        for name in ["photo.heic", "photo.gif", "photo.svg", "photo.tiff"] {
            let payload = inspect(name);
            assert!(!payload.tool_actions.contains(&token), "{name}: {:?}", payload.tool_actions);
        }
        // A mixed selection is only offered when every file is supported.
        let mixed = inspect_paths_with_prefs(
            &[
                dir.path().join("photo.png").to_string_lossy().into_owned(),
                dir.path().join("photo.heic").to_string_lossy().into_owned(),
            ],
            &prefs,
        );
        assert!(!mixed.tool_actions.contains(&token));
    }

    #[test]
    fn inspect_paths_offers_hero_retarget_only_for_rigged_3d_inputs() {
        let dir = tempfile::tempdir().unwrap();
        let prefs = AppPreferences::default();
        let token = HERO_RETARGET_TOKEN.to_string();
        let inspect = |name: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, [0u8; 8]).unwrap();
            inspect_paths_with_prefs(&[path.to_string_lossy().into_owned()], &prefs)
        };

        // Rigged formats plus OBJ (a static mesh: Hero Studio poses it instead of retargeting).
        for name in ["character.fbx", "character.glb", "character.gltf", "character.obj", "HERO.FBX"] {
            let payload = inspect(name);
            assert!(payload.tool_actions.contains(&token), "{name}: {:?}", payload.tool_actions);
        }
        // Other 3D formats, images and documents are not Hero Studio inputs.
        for name in ["model.stl", "model.ply", "model.dae", "photo.png", "notes.pdf"] {
            let payload = inspect(name);
            assert!(!payload.tool_actions.contains(&token), "{name}: {:?}", payload.tool_actions);
        }
        // A mixed selection is only offered when every file is a Hero Studio input.
        let mixed = inspect_paths_with_prefs(
            &[
                dir.path().join("character.fbx").to_string_lossy().into_owned(),
                dir.path().join("model.stl").to_string_lossy().into_owned(),
            ],
            &prefs,
        );
        assert!(!mixed.tool_actions.contains(&token));
    }

    #[test]
    fn inspect_paths_populates_image_dimensions_and_clears_for_non_images() {
        let dir = tempdir().unwrap();
        let prefs = AppPreferences::default();
        let img_path = dir.path().join("photo.png");
        let img = image::RgbaImage::new(48, 24);
        img.save(&img_path).unwrap();

        let doc_path = dir.path().join("notes.pdf");
        fs::write(&doc_path, b"fake").unwrap();

        let mut payload = empty_payload();
        payload.apply_inspection(inspect_paths_with_prefs(
            &[img_path.to_string_lossy().into_owned()],
            &prefs,
        ));
        assert_eq!(payload.image_width, Some(48));
        assert_eq!(payload.image_height, Some(24));

        payload.apply_inspection(inspect_paths_with_prefs(
            &[doc_path.to_string_lossy().into_owned()],
            &prefs,
        ));
        assert_eq!(payload.image_width, None);
        assert_eq!(payload.image_height, None);
    }

    #[test]
    fn files_that_arrive_after_the_wheel_opened_bring_their_image_tools_along() {
        // Finder drag: the wheel opens first (no files), the monitor reports the files afterwards.
        // The stored payload must then carry the tools too, or `T` has nothing to switch to.
        let dir = tempdir().unwrap();
        let prefs = AppPreferences::default();
        let photo = dir.path().join("photo.jpg");
        fs::write(&photo, b"fake").unwrap();
        let doc = dir.path().join("notes.pdf");
        fs::write(&doc, b"fake").unwrap();

        let mut payload = empty_payload();
        payload.apply_inspection(inspect_paths_with_prefs(
            &[photo.to_string_lossy().into_owned()],
            &prefs,
        ));
        assert!(payload.tool_actions.contains(&"CROP_9_16".to_string()));
        assert!(payload.tool_actions.contains(&"STRIP_EXIF".to_string()));
        assert_eq!(payload.family, Some(FormatFamily::Image));
        // Position, mode and folder belong to the open wheel and are left alone.
        assert_eq!(payload.mode, "convert");
        assert_eq!(payload.target_folder, "/tmp");
        assert!(payload.is_drag);
        assert_eq!(payload.origin_x, 220.0);

        // A later drag of a non-image must not keep the previous selection's tools.
        payload.apply_inspection(inspect_paths_with_prefs(
            &[doc.to_string_lossy().into_owned()],
            &prefs,
        ));
        assert!(payload.tool_actions.is_empty());
    }
}
