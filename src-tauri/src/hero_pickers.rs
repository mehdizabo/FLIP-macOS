//! Native pickers for Hero Studio: the character/rig base file and the output folder.
//!
//! Both commands answer `Ok(None)` when the user closes the panel, so the frontend can
//! tell a cancellation apart from a bridge failure (`Err`). The panels themselves live
//! behind `bridge::pick_hero` (the macOS bridge `pick-hero` subcommand on macOS, the
//! native Linux implementation on Linux).

use std::path::PathBuf;

use crate::engines::bridge;

/// Runs `pick-hero <subcommand>` via the bridge and reduces the answer to a selected path.
fn pick(subcommand: &str) -> Result<Option<String>, String> {
    let result = bridge::pick_hero(subcommand).map_err(|e| e.to_string())?;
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
    use crate::engines::bridge::PickFileResult;

    #[test]
    fn parses_selected_path() {
        let value = serde_json::json!({ "ok": true, "path": "/tmp/hero.blend" });
        let result: PickFileResult = serde_json::from_value(value).unwrap();
        assert!(result.ok);
        assert!(!result.cancelled);
        assert_eq!(result.path.as_deref(), Some("/tmp/hero.blend"));
    }

    #[test]
    fn parses_cancellation() {
        let value = serde_json::json!({ "ok": false, "cancelled": true });
        let result: PickFileResult = serde_json::from_value(value).unwrap();
        assert!(!result.ok);
        assert!(result.cancelled);
        assert!(result.path.is_none());
    }
}
