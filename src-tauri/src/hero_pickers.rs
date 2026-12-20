//! Native pickers for Hero Studio: the character/rig base file and the output folder.
//!
//! Both commands answer `Ok(None)` when the user closes the panel, so the frontend can
//! tell a cancellation apart from a bridge failure (`Err`). The panels themselves live
//! in the macOS bridge (`native-bridge/Sources/FilePanels.swift`, `pick-hero`).

use serde::Deserialize;
use std::path::PathBuf;

use crate::engines::bridge;

/// Timeout for a panel: the user may keep it open as long as they like.
const PANEL_TIMEOUT_SECS: u64 = 600;

/// One answer from the bridge `pick-hero` subcommand.
#[derive(Debug, Clone, Deserialize, Default)]
struct HeroPickResult {
    #[serde(default)]
    ok: bool,
    #[serde(default)]
    cancelled: bool,
    #[serde(default)]
    path: Option<String>,
}

/// Runs `pick-hero <subcommand>` and reduces the bridge answer to a selected path.
fn pick(subcommand: &str) -> Result<Option<String>, String> {
    let args = vec!["pick-hero".to_string(), subcommand.to_string()];
    let value =
        bridge::run_bridge_json(&args, PANEL_TIMEOUT_SECS, None).map_err(|e| e.to_string())?;
    let result: HeroPickResult = serde_json::from_value(value).map_err(|e| e.to_string())?;
    if !result.ok || result.cancelled {
        return Ok(None);
    }
    let Some(path) = result.path.filter(|p| !p.is_empty()) else {
        return Ok(None);
    };
    // The bridge only ever reports absolute paths; refuse anything else rather than
    // resolve a relative path against the app's working directory downstream.
    let path = PathBuf::from(path);
    if !path.is_absolute() {
        return Err("Hero picker returned a non-absolute path".to_string());
    }
    Ok(Some(path.to_string_lossy().into_owned()))
}

/// Opens the native character/rig picker (`.blend`, `.fbx`, `.glb`, `.gltf`, `.obj`).
#[tauri::command]
pub fn hero_pick_base() -> Result<Option<String>, String> {
    pick("character")
}

/// Opens the native output-folder picker.
#[tauri::command]
pub fn hero_pick_output() -> Result<Option<String>, String> {
    pick("output")
}

static PANEL_OPEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[tauri::command]
pub fn hero_set_panel_open(open: bool) {
    PANEL_OPEN.store(open, std::sync::atomic::Ordering::Release);
}

pub fn hero_panel_open() -> bool {
    PANEL_OPEN.load(std::sync::atomic::Ordering::Acquire)
}

#[cfg(test)]
mod tests {
    use super::HeroPickResult;

    #[test]
    fn parses_selected_path() {
        let value = serde_json::json!({ "ok": true, "path": "/tmp/hero.blend" });
        let result: HeroPickResult = serde_json::from_value(value).unwrap();
        assert!(result.ok);
        assert!(!result.cancelled);
        assert_eq!(result.path.as_deref(), Some("/tmp/hero.blend"));
    }

    #[test]
    fn parses_cancellation() {
        let value = serde_json::json!({ "ok": false, "cancelled": true });
        let result: HeroPickResult = serde_json::from_value(value).unwrap();
        assert!(!result.ok);
        assert!(result.cancelled);
        assert!(result.path.is_none());
    }
}
