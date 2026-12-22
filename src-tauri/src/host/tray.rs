use crate::core::logging::{global_logger, log_event};
use crate::core::preferences::{AppPreferences, RecentConversion};
#[cfg_attr(target_os = "linux", allow(unused_imports))]
use crate::engines::bridge;
use crate::engines::create_new::{
    create_new_item, ensure_templates_dir_initialized, scan_user_templates, UserTemplateInfo,
};
use crate::host::{
    commands::dispatch_feedback, present_wheel_at, query_finder_context_or_fallback,
    show_standard_window, HostState, SettingsNavigatePayload,
};
use serde_json::json;
use std::fs;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tauri::image::Image;
use tauri::menu::{Menu, MenuBuilder, MenuItem, PredefinedMenuItem, SubmenuBuilder};
use tauri::tray::TrayIconBuilder;
use tauri::{AppHandle, Emitter, Manager, Wry};

pub const NEW_FILE_TRAY_ITEMS: &[(&str, &str)] = &[
    ("folder", "Folder"),
    ("txt", "Plain Text (.txt)"),
    ("md", "Markdown (.md)"),
    ("rtf", "Rich Text (.rtf)"),
    ("docx", "Word Document (.docx)"),
    ("xlsx", "Spreadsheet (.xlsx)"),
    ("pptx", "Presentation (.pptx)"),
    ("pdf", "Blank PDF (.pdf)"),
    ("html", "HTML (.html)"),
    ("json", "JSON (.json)"),
    ("yaml", "YAML Config (.yaml)"),
    ("toml", "TOML Config (.toml)"),
    ("xml", "XML Document (.xml)"),
    ("sh", "Shell Script (.sh)"),
    ("clipboard", "From Clipboard"),
];

pub const TRAY_UTILITY_ITEMS: &[(&str, &str)] = &[
    ("settings", "Settings & Shortcuts…"),
    ("check_updates", "Check for Updates…"),
    ("templates", "Open Templates Folder"),
    ("logs", "Reveal Diagnostic Logs"),
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecentMenuEntry {
    pub id: String,
    pub label: String,
    pub enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TemplateMenuEntry {
    pub id: String,
    pub label: String,
    pub group: Option<String>,
}

pub fn format_template_menu_label(tmpl: &UserTemplateInfo) -> String {
    let ext_suffix = tmpl
        .extension
        .as_deref()
        .filter(|e| !e.is_empty())
        .map(|e| format!(" (.{e})"))
        .unwrap_or_default();
    let full = match tmpl.group.as_deref().filter(|g| !g.is_empty()) {
        Some(group) => format!("{group} / {}{ext_suffix}", tmpl.name),
        None => format!("{}{ext_suffix}", tmpl.name),
    };
    truncate_chars(&full, 64)
}

pub fn template_menu_entries_from_dir(templates_dir: &Path) -> Vec<TemplateMenuEntry> {
    let _ = ensure_templates_dir_initialized(templates_dir);
    scan_user_templates(templates_dir)
        .into_iter()
        .map(|t| TemplateMenuEntry {
            id: format!("new_kind:{}", t.id),
            label: format_template_menu_label(&t),
            group: t.group,
        })
        .collect()
}

fn truncate_chars(raw: &str, max_chars: usize) -> String {
    let count = raw.chars().count();
    if count <= max_chars {
        return raw.to_string();
    }
    let keep = max_chars.saturating_sub(1);
    let mut out: String = raw.chars().take(keep).collect();
    out.push('…');
    out
}

pub fn format_recent_menu_label(item: &RecentConversion) -> String {
    let out_name = Path::new(&item.output_path)
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(&item.output_path);
    let full = format!("{} → {} ({})", item.source_name, item.target_format, out_name);
    truncate_chars(&full, 68)
}

pub fn escape_menu_mnemonic(raw: &str) -> String {
    raw.replace('&', "&&")
}

pub fn recent_menu_entries(recent: &[RecentConversion]) -> Vec<RecentMenuEntry> {
    if recent.is_empty() {
        return vec![RecentMenuEntry {
            id: "recent_empty".to_string(),
            label: "No Recent Conversions".to_string(),
            enabled: false,
        }];
    }
    let mut seen = std::collections::HashSet::new();
    recent
        .iter()
        .filter(|item| seen.insert(item.output_path.as_str()))
        .take(10)
        .map(|item| RecentMenuEntry {
            id: format!("recent_path:{}", item.output_path),
            label: format_recent_menu_label(item),
            enabled: true,
        })
        .collect()
}

pub fn build_tray_template_icon() -> Image<'static> {
    let size: usize = 36;
    let mut rgba = vec![0u8; size * size * 4];
    let center = (size as f64 - 1.0) / 2.0;

    for y in 0..size {
        for x in 0..size {
            let dx = x as f64 - center;
            let dy = y as f64 - center;
            let r = (dx * dx + dy * dy).sqrt();

            // Outer segmented radial wheel ring (r in 8.8..15.2) with 6 clean sectors
            let ring_outer_cov = (15.2 - r).clamp(0.0, 1.0);
            let ring_inner_cov = (r - 8.6).clamp(0.0, 1.0);
            let ring_cov = ring_outer_cov.min(ring_inner_cov);

            let angle_deg = (dy.atan2(dx).to_degrees() + 360.0 + 90.0) % 360.0;
            let sector_pos = angle_deg % 60.0;
            let gap_dist = sector_pos.min(60.0 - sector_pos);
            // Smooth 1px anti-aliased gap between the 6 wheel sectors
            let angular_cov = ((gap_dist - 4.0) * (r * std::f64::consts::PI / 180.0)).clamp(0.0, 1.0);

            // Center dot hub (r <= 3.6)
            let hub_cov = (3.8 - r).clamp(0.0, 1.0);

            let alpha = (ring_cov * angular_cov).max(hub_cov);
            let idx = (y * size + x) * 4;
            rgba[idx] = 0;
            rgba[idx + 1] = 0;
            rgba[idx + 2] = 0;
            rgba[idx + 3] = (alpha * 255.0).round().clamp(0.0, 255.0) as u8;
        }
    }

    Image::new_owned(rgba, size as u32, size as u32)
}

/// Builds a light-stroked RGBA tray icon with a subtle dark halo for Linux system trays
/// (AppIndicator / StatusNotifierItem) so it remains legible on both light and dark panels.
pub fn build_tray_linux_icon() -> Image<'static> {
    let size: usize = 36;
    let mut rgba = vec![0u8; size * size * 4];
    let center = (size as f64 - 1.0) / 2.0;

    for y in 0..size {
        for x in 0..size {
            let dx = x as f64 - center;
            let dy = y as f64 - center;
            let r = (dx * dx + dy * dy).sqrt();

            let angle_deg = (dy.atan2(dx).to_degrees() + 360.0 + 90.0) % 360.0;
            let sector_pos = angle_deg % 60.0;
            let gap_dist = sector_pos.min(60.0 - sector_pos);

            // Foreground wheel ring (r in 8.6..15.2) + center hub (r <= 3.8)
            let ring_cov = (15.2 - r).clamp(0.0, 1.0).min((r - 8.6).clamp(0.0, 1.0));
            let angular_cov = ((gap_dist - 4.0) * (r * std::f64::consts::PI / 180.0)).clamp(0.0, 1.0);
            let hub_cov = (3.8 - r).clamp(0.0, 1.0);
            let fg_cov = (ring_cov * angular_cov).max(hub_cov);

            // Subtle dark halo around ring & hub
            let halo_ring = (16.4 - r).clamp(0.0, 1.0).min((r - 7.4).clamp(0.0, 1.0));
            let halo_ang = ((gap_dist - 2.2) * (r * std::f64::consts::PI / 180.0)).clamp(0.0, 1.0);
            let halo_hub = (5.0 - r).clamp(0.0, 1.0);
            let bg_cov = (halo_ring * halo_ang).max(halo_hub) * 0.55;

            let out_a = fg_cov + bg_cov * (1.0 - fg_cov);
            let idx = (y * size + x) * 4;
            if out_a <= 0.001 {
                continue;
            }
            let r_ch = (235.0 * fg_cov + 20.0 * bg_cov * (1.0 - fg_cov)) / out_a;
            let g_ch = (240.0 * fg_cov + 24.0 * bg_cov * (1.0 - fg_cov)) / out_a;
            let b_ch = (248.0 * fg_cov + 32.0 * bg_cov * (1.0 - fg_cov)) / out_a;
            rgba[idx] = r_ch.round().clamp(0.0, 255.0) as u8;
            rgba[idx + 1] = g_ch.round().clamp(0.0, 255.0) as u8;
            rgba[idx + 2] = b_ch.round().clamp(0.0, 255.0) as u8;
            rgba[idx + 3] = (out_a * 255.0).round().clamp(0.0, 255.0) as u8;
        }
    }

    Image::new_owned(rgba, size as u32, size as u32)
}

pub fn open_templates_folder_in_finder() -> Result<(), String> {
    let dir = AppPreferences::templates_dir();
    ensure_templates_dir_initialized(&dir).map_err(|e| e.to_string())?;
    crate::host::spawn_open_reaped([dir.as_os_str()])
        .map_err(|e| format!("Failed to open Templates folder: {e}"))?;
    Ok(())
}

pub fn reveal_logs_in_finder() -> Result<(), String> {
    let dir = global_logger().directory();
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let events_file = dir.join("events.jsonl");
    if events_file.is_file() {
        #[cfg(target_os = "macos")]
        {
            crate::host::spawn_open_reaped([
                std::ffi::OsStr::new("-R"),
                events_file.as_os_str(),
            ])
            .map_err(|e| format!("Failed to reveal logs: {e}"))?;
        }
        #[cfg(not(target_os = "macos"))]
        {
            if let Err(err) = crate::engines::bridge_linux::finder_reveal(&[events_file.as_path()], false) {
                log_event(
                    "tray.logs.reveal_error",
                    Some(json!({ "path": events_file, "error": err.to_string() })),
                );
                crate::host::spawn_open_reaped([dir.as_os_str()])
                    .map_err(|e| format!("Failed to open log directory: {e}"))?;
            }
        }
    } else {
        crate::host::spawn_open_reaped([dir.as_os_str()])
            .map_err(|e| format!("Failed to open log directory: {e}"))?;
    }
    Ok(())
}

pub fn build_tray_menu(app: &AppHandle, recent: &[RecentConversion]) -> tauri::Result<Menu<Wry>> {
    let templates = template_menu_entries_from_dir(&AppPreferences::templates_dir());
    build_tray_menu_with_templates(app, recent, &templates)
}

pub fn build_tray_menu_with_templates(
    app: &AppHandle,
    recent: &[RecentConversion],
    templates: &[TemplateMenuEntry],
) -> tauri::Result<Menu<Wry>> {
    let open_wheel = MenuItem::with_id(app, "open_wheel", "Open FLIP Wheel", true, None::<&str>)?;

    let new_file_menu_label = if cfg!(target_os = "macos") {
        "New File in Finder Folder"
    } else {
        "New File in Active Folder"
    };
    let mut new_file_builder =
        SubmenuBuilder::with_id(app, "new_file_menu", new_file_menu_label)
            .item(&MenuItem::with_id(
                app,
                "new_file_wheel",
                "Open New File Wheel…",
                true,
                None::<&str>,
            )?)
            .separator();

    for (kind_id, label) in NEW_FILE_TRAY_ITEMS {
        let item = MenuItem::with_id(
            app,
            format!("new_kind:{kind_id}"),
            *label,
            true,
            None::<&str>,
        )?;
        new_file_builder = new_file_builder.item(&item);
    }

    if !templates.is_empty() {
        new_file_builder = new_file_builder.separator().item(&MenuItem::with_id(
            app,
            "templates_section",
            "Templates",
            false,
            None::<&str>,
        )?);
        for entry in templates {
            let item = MenuItem::with_id(
                app,
                entry.id.clone(),
                escape_menu_mnemonic(&entry.label),
                true,
                None::<&str>,
            )?;
            new_file_builder = new_file_builder.item(&item);
        }
    }

    let new_file_submenu = new_file_builder.build()?;

    let mut recent_builder = SubmenuBuilder::with_id(app, "recent_menu", "Recent Conversions");
    for entry in recent_menu_entries(recent) {
        let item = MenuItem::with_id(
            app,
            entry.id,
            escape_menu_mnemonic(&entry.label),
            entry.enabled,
            None::<&str>,
        )?;
        recent_builder = recent_builder.item(&item);
    }
    let recent_submenu = recent_builder.build()?;

    let batch = MenuItem::with_id(
        app,
        "batch",
        "Batch / Multiple Formats…",
        true,
        None::<&str>,
    )?;
    let undo_last = MenuItem::with_id(
        app,
        "undo_last",
        "Undo Last Conversion",
        true,
        None::<&str>,
    )?;
    let sep1 = PredefinedMenuItem::separator(app)?;
    let settings = MenuItem::with_id(
        app,
        "settings",
        escape_menu_mnemonic("Settings & Shortcuts…"),
        true,
        None::<&str>,
    )?;
    let check_updates = MenuItem::with_id(
        app,
        "check_updates",
        "Check for Updates…",
        true,
        None::<&str>,
    )?;
    let templates = MenuItem::with_id(
        app,
        "templates",
        "Open Templates Folder",
        true,
        None::<&str>,
    )?;
    let logs = MenuItem::with_id(app, "logs", "Reveal Diagnostic Logs", true, None::<&str>)?;
    let sep2 = PredefinedMenuItem::separator(app)?;
    let quit = MenuItem::with_id(app, "quit", "Quit FLIP", true, None::<&str>)?;

    MenuBuilder::new(app)
        .items(&[
            &open_wheel,
            &new_file_submenu,
            &recent_submenu,
            &batch,
            &undo_last,
            &sep1,
            &settings,
            &check_updates,
            &templates,
            &logs,
            &sep2,
            &quit,
        ])
        .build()
}

pub fn refresh_tray_menu(app: &AppHandle, recent: &[RecentConversion]) {
    let templates = template_menu_entries_from_dir(&AppPreferences::templates_dir());
    refresh_tray_menu_with_templates(app, recent, &templates);
}

pub fn refresh_tray_menu_with_templates(
    app: &AppHandle,
    recent: &[RecentConversion],
    templates: &[TemplateMenuEntry],
) {
    if let Some(tray) = app.tray_by_id("flip-tray") {
        match build_tray_menu_with_templates(app, recent, templates) {
            Ok(menu) => {
                if let Err(err) = tray.set_menu(Some(menu)) {
                    log_event(
                        "tray.refresh.error",
                        Some(json!({ "error": err.to_string() })),
                    );
                }
            }
            Err(err) => {
                log_event("tray.build.error", Some(json!({ "error": err.to_string() })));
            }
        }
    }
}

pub fn sync_tray_and_windows(
    app: &AppHandle,
    state: &HostState,
    templates_dir: &Path,
    force_tray_rebuild: bool,
) -> bool {
    let templates = template_menu_entries_from_dir(templates_dir);
    let templates_changed = if let Ok(mut guard) = state.last_tray_templates.lock() {
        if *guard != templates {
            *guard = templates.clone();
            true
        } else {
            false
        }
    } else {
        false
    };

    if force_tray_rebuild || templates_changed {
        let recent = state
            .prefs
            .lock()
            .map(|g| g.recent_conversions.clone())
            .unwrap_or_default();
        refresh_tray_menu_with_templates(app, &recent, &templates);
    }

    if templates_changed {
        let _ = app.emit("templates:changed", json!({ "count": templates.len() }));
    }

    templates_changed
}

pub fn start_templates_watcher(app: AppHandle, state: Arc<HostState>) {
    std::thread::spawn(move || {
        let templates_dir = AppPreferences::templates_dir();
        while !state.shutting_down.load(Ordering::Relaxed) {
            for _ in 0..8 {
                if state.shutting_down.load(Ordering::Relaxed) {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(250));
            }
            sync_tray_and_windows(&app, &state, &templates_dir, false);
        }
    });
}

pub fn setup_tray(app: &AppHandle) -> tauri::Result<()> {
    let state = app.state::<Arc<HostState>>();
    let recent = state
        .prefs
        .lock()
        .map(|g| g.recent_conversions.clone())
        .unwrap_or_default();
    let templates = template_menu_entries_from_dir(&AppPreferences::templates_dir());
    if let Ok(mut guard) = state.last_tray_templates.lock() {
        *guard = templates.clone();
    }

    let menu = build_tray_menu_with_templates(app, &recent, &templates)?;
    #[cfg(target_os = "macos")]
    let icon = build_tray_template_icon();
    #[cfg(not(target_os = "macos"))]
    let icon = build_tray_linux_icon();

    TrayIconBuilder::with_id("flip-tray")
        .icon(icon)
        .icon_as_template(cfg!(target_os = "macos"))
        .tooltip("FLIP — Local File Converter")
        .menu(&menu)
        .show_menu_on_left_click(true)
        .on_menu_event(|app, event| {
            let state = Arc::clone(&*app.state::<Arc<HostState>>());
            let id = event.id().as_ref().to_string();
            if let Some(kind) = id.strip_prefix("new_kind:") {
                let kind = kind.to_string();
                let app_h = app.clone();
                std::thread::spawn(move || {
                    let prefs = state.prefs.lock().map(|g| g.clone()).unwrap_or_default();
                    match create_new_item(&kind, None, &prefs, true) {
                        Ok(res) => {
                            dispatch_feedback(&state, "success");
                            if prefs.open_after_creating && !Path::new(&res.path).is_dir() {
                                let _ = crate::host::spawn_open_reaped([std::path::Path::new(&res.path).as_os_str()]);
                            }
                        }
                        Err(err) => {
                            log_event(
                                "tray.create_new.error",
                                Some(json!({ "kind": kind, "error": err.to_string() })),
                            );
                            dispatch_feedback(&state, "error");
                            if kind.starts_with("template:") {
                                sync_tray_and_windows(
                                    &app_h,
                                    &state,
                                    &AppPreferences::templates_dir(),
                                    false,
                                );
                            }
                        }
                    }
                });
                return;
            }

            if let Some(path_str) = id.strip_prefix("recent_path:") {
                let path_str = path_str.to_string();
                let state = Arc::clone(&state);
                std::thread::spawn(move || {
                    let p = Path::new(&path_str);
                    if p.exists() || fs::symlink_metadata(p).is_ok() {
                        #[cfg(target_os = "linux")]
                        let reveal_result = crate::engines::bridge_linux::finder_reveal(&[p], false);
                        #[cfg(not(target_os = "linux"))]
                        let reveal_result = bridge::finder_reveal(&[p], false);
                        if let Err(err) = reveal_result {
                            log_event(
                                "tray.recent.reveal_error",
                                Some(json!({ "path": path_str, "error": err.to_string() })),
                            );
                            #[cfg(target_os = "macos")]
                            let _ = crate::host::spawn_open_reaped([
                                std::ffi::OsStr::new("-R"),
                                p.as_os_str(),
                            ]);
                            #[cfg(not(target_os = "macos"))]
                            if let Some(parent) = p.parent().filter(|d| d.is_dir()) {
                                let _ = crate::host::spawn_open_reaped([parent.as_os_str()]);
                            }
                        }
                    } else if let Some(parent) = p.parent().filter(|d| d.is_dir()) {
                        let _ = crate::host::spawn_open_reaped([parent.as_os_str()]);
                    } else {
                        log_event("tray.recent.missing", Some(json!({ "path": path_str })));
                        dispatch_feedback(&state, "error");
                    }
                });
                return;
            }

            match id.as_str() {
                "open_wheel" => {
                    let app_h = app.clone();
                    std::thread::spawn(move || {
                        let prefs = state.prefs.lock().map(|g| g.clone()).unwrap_or_default();
                        let (selected, folder) = query_finder_context_or_fallback(&prefs);
                        let _ = present_wheel_at(
                            &app_h,
                            &state,
                            "new",
                            selected,
                            false,
                            Some(folder),
                            None,
                            None,
                            None,
                        );
                    });
                }
                "new_file" | "new_file_wheel" => {
                    let app_h = app.clone();
                    std::thread::spawn(move || {
                        let prefs = state.prefs.lock().map(|g| g.clone()).unwrap_or_default();
                        let (_selected, folder) = query_finder_context_or_fallback(&prefs);
                        let _ = present_wheel_at(
                            &app_h,
                            &state,
                            "new",
                            Vec::new(),
                            false,
                            Some(folder),
                            None,
                            None,
                            None,
                        );
                    });
                }
                "batch" => {
                    let app_h = app.clone();
                    std::thread::spawn(move || {
                        let prefs = state.prefs.lock().map(|g| g.clone()).unwrap_or_default();
                        let (selected, _) = query_finder_context_or_fallback(&prefs);
                        let should_emit = if !selected.is_empty() {
                            if let Ok(mut pending) = state.pending_batch_files.lock() {
                                if state.batch_mounted.load(Ordering::SeqCst) {
                                    *pending = None;
                                    true
                                } else {
                                    *pending = Some(selected.clone());
                                    false
                                }
                            } else {
                                true
                            }
                        } else {
                            false
                        };
                        let _ = show_standard_window(&app_h, &state, "batch");
                        if should_emit {
                            if let Some(win) = app_h.get_webview_window("batch") {
                                let _ = win.emit(
                                    "batch:files",
                                    serde_json::json!({ "files": selected, "results": null }),
                                );
                            }
                        }
                    });
                }
                "undo_last" => {
                    let payload = crate::host::commands::undo_last_conversion_internal(&state);
                    let _ = crate::engines::bridge::notify("FLIP Undo", &payload.message, None);
                    dispatch_feedback(&state, if payload.undone { "success" } else { "error" });
                }
                "settings" => {
                    let _ = show_standard_window(app, &state, "settings");
                }
                "check_updates" => {
                    let payload = SettingsNavigatePayload {
                        tab: "about".to_string(),
                        check_updates: true,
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
                    let _ = show_standard_window(app, &state, "settings");
                    if should_emit {
                        if let Some(win) = app.get_webview_window("settings") {
                            let _ = win.emit("settings:navigate", &payload);
                        }
                    }
                }
                "templates" => {
                    let app_h = app.clone();
                    std::thread::spawn(move || {
                        let _ = open_templates_folder_in_finder();
                        sync_tray_and_windows(
                            &app_h,
                            &state,
                            &AppPreferences::templates_dir(),
                            false,
                        );
                    });
                }
                "logs" => {
                    let _ = reveal_logs_in_finder();
                }
                "quit" => {
                    state.shutting_down.store(true, Ordering::Relaxed);
                    state.send_monitor_command(serde_json::json!({ "cmd": "quit" }));
                    app.exit(0);
                }
                _ => {}
            }
        })
        .build(app)?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tray_template_icon_has_transparent_background_and_visible_ring() {
        let img = build_tray_template_icon();
        assert_eq!(img.width(), 36);
        assert_eq!(img.height(), 36);
        let rgba = img.rgba();
        assert_eq!(rgba.len(), 36 * 36 * 4);
        // Corner pixel (0,0) must be fully transparent for template image
        assert_eq!(rgba[3], 0);
        // Center pixel (18,18) must be opaque black template pixel
        let center_idx = (18 * 36 + 18) * 4;
        assert!(rgba[center_idx + 3] > 200);
        assert_eq!(rgba[center_idx], 0);

        let linux_img = build_tray_linux_icon();
        assert_eq!(linux_img.width(), 36);
        assert_eq!(linux_img.height(), 36);
        let linux_rgba = linux_img.rgba();
        assert_eq!(linux_rgba[3], 0);
        assert!(linux_rgba[center_idx + 3] > 200);
        assert!(linux_rgba[center_idx] >= 220);
        assert!(linux_rgba[center_idx + 1] >= 225);
        assert!(linux_rgba[center_idx + 2] >= 235);
    }

    #[test]
    fn tray_new_file_and_recent_submenu_specs_match_ux_contract() {
        let labels: Vec<&str> = NEW_FILE_TRAY_ITEMS.iter().map(|(_, l)| *l).collect();
        assert_eq!(
            labels,
            vec![
                "Folder",
                "Plain Text (.txt)",
                "Markdown (.md)",
                "Rich Text (.rtf)",
                "Word Document (.docx)",
                "Spreadsheet (.xlsx)",
                "Presentation (.pptx)",
                "Blank PDF (.pdf)",
                "HTML (.html)",
                "JSON (.json)",
                "YAML Config (.yaml)",
                "TOML Config (.toml)",
                "XML Document (.xml)",
                "Shell Script (.sh)",
                "From Clipboard",
            ]
        );

        let empty = recent_menu_entries(&[]);
        assert_eq!(empty.len(), 1);
        assert!(!empty[0].enabled);
        assert_eq!(empty[0].label, "No Recent Conversions");

        let items: Vec<RecentConversion> = (0..12)
            .map(|i| RecentConversion {
                source_name: format!("file_{i}.heic"),
                target_format: "PNG".into(),
                output_path: format!("/tmp/file_{i}.png"),
                timestamp_utc: "2026-11-17T20:00:00Z".into(),
            })
            .collect();
        let entries = recent_menu_entries(&items);
        assert_eq!(entries.len(), 10);
        assert!(entries[0].enabled);
        assert_eq!(entries[0].id, "recent_path:/tmp/file_0.png");
        assert!(entries[0].label.contains("file_0.heic → PNG (file_0.png)"));

        // Long UTF-8 filename truncation must stay char-boundary safe
        let long_item = RecentConversion {
            source_name: "è🎉".repeat(30),
            target_format: "WEBP".into(),
            output_path: format!("/tmp/{}.webp", "ä".repeat(30)),
            timestamp_utc: "2026-11-17T20:00:00Z".into(),
        };
        let label = format_recent_menu_label(&long_item);
        assert!(label.ends_with('…'));
        assert!(label.chars().count() <= 68);

        // Ampersands must be escaped for muda macOS mnemonic stripping, and duplicate paths filtered
        assert_eq!(
            escape_menu_mnemonic("Settings & Shortcuts…"),
            "Settings && Shortcuts…"
        );
        assert_eq!(
            escape_menu_mnemonic("R&D.pdf → MD (R&D.md)"),
            "R&&D.pdf → MD (R&&D.md)"
        );
        let dup_items = vec![
            RecentConversion {
                source_name: "R&D.pdf".into(),
                target_format: "MD".into(),
                output_path: "/tmp/R&D.md".into(),
                timestamp_utc: "2026-11-17T20:00:00Z".into(),
            },
            RecentConversion {
                source_name: "R&D.pdf".into(),
                target_format: "MD".into(),
                output_path: "/tmp/R&D.md".into(),
                timestamp_utc: "2026-11-17T19:00:00Z".into(),
            },
        ];
        assert_eq!(recent_menu_entries(&dup_items).len(), 1);
        assert!(TRAY_UTILITY_ITEMS
            .iter()
            .any(|(id, label)| *id == "check_updates" && *label == "Check for Updates…"));

        // Dynamic user templates scanning & non-destructive README seeding
        let dir = tempfile::tempdir().unwrap();
        let tmpl_dir = dir.path().join("Templates");
        assert!(template_menu_entries_from_dir(&tmpl_dir).is_empty());
        let readme = tmpl_dir.join("README.txt");
        let readme_txt = fs::read_to_string(&readme).unwrap();
        assert!(readme_txt.contains("{{date}}"));
        assert!(readme_txt.contains("{{time}}"));
        assert!(readme_txt.contains("{{user}}"));
        assert!(readme_txt.contains("{{folder}}"));

        // Custom README edits must never be overwritten, and macOS package bundles must not be traversed
        fs::write(&readme, "CUSTOM README CONTENT").unwrap();
        let pkg_dir = tmpl_dir.join("Package.pages").join("Index");
        fs::create_dir_all(&pkg_dir).unwrap();
        fs::write(pkg_dir.join("Document.iwa"), b"iwa").unwrap();
        let notes_dir = tmpl_dir.join("Meeting & Notes");
        fs::create_dir_all(&notes_dir).unwrap();
        fs::write(notes_dir.join("Agenda.md"), "# {{date}}").unwrap();
        fs::write(tmpl_dir.join("Quick Checklist.txt"), "- [ ] Todo").unwrap();

        let entries = template_menu_entries_from_dir(&tmpl_dir);
        assert_eq!(
            fs::read_to_string(&readme).unwrap(),
            "CUSTOM README CONTENT"
        );
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].label, "Quick Checklist (.txt)");
        assert!(entries[0].id.starts_with("new_kind:template:"));
        assert_eq!(entries[1].label, "Meeting & Notes / Agenda (.md)");
        assert_eq!(
            escape_menu_mnemonic(&entries[1].label),
            "Meeting && Notes / Agenda (.md)"
        );
    }
}
