//! Native-bridge rendering for mesh deliverables: 4-view blueprint (PNG/PDF) and
//! the turntable GIF. The mesh crosses the bridge as a small binary buffer.

use super::Mesh;
#[cfg(target_os = "macos")]
use crate::engines::bridge::{self, BridgeError};
use crate::engines::EngineError;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

#[cfg(target_os = "linux")]
use super::render_linux;

pub const BUFFER_MAGIC: &[u8; 8] = b"FLIPMESH";

/// Little-endian buffer shared with the bridge:
/// `"FLIPMESH"` (8 bytes), `u32` triangle count, then `count * 9` `f32` (xyz per corner).
pub fn write_buffer(mesh: &Mesh, path: &Path) -> Result<(), EngineError> {
    let mut buf = Vec::with_capacity(12 + mesh.positions.len() * 12);
    buf.extend_from_slice(BUFFER_MAGIC);
    buf.extend_from_slice(&(mesh.triangles() as u32).to_le_bytes());
    for p in &mesh.positions {
        for c in p {
            buf.extend_from_slice(&c.to_le_bytes());
        }
    }
    std::fs::write(path, buf)?;
    Ok(())
}

#[cfg(target_os = "macos")]
/// Pulls the bridge's `{"ok":false,"error":"..."}` message out of a failed command's detail,
/// falling back to the raw detail when it is not JSON.
#[cfg(target_os = "macos")]
fn bridge_failure_message(detail: &str) -> String {
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(detail) {
        if let Some(message) = value.get("error").and_then(|v| v.as_str()) {
            if !message.trim().is_empty() {
                return message.to_string();
            }
        }
    }
    detail.to_string()
}

#[cfg(target_os = "macos")]
fn render_via_bridge(
    mesh: &Mesh,
    staging_dir: &Path,
    out: &Path,
    cancel: &Arc<AtomicBool>,
    command: &str,
    timeout_secs: u64,
    label: &str,
) -> Result<(), EngineError> {
    if cancel.load(Ordering::Relaxed) {
        return Err(EngineError::Cancelled);
    }
    if mesh.triangles() == 0 {
        return Err(EngineError::ConversionFailed(
            "Mesh contains no triangles to render".to_string(),
        ));
    }
    std::fs::create_dir_all(staging_dir)?;
    let buffer_path = staging_dir.join(format!("{command}-mesh.buffer"));
    write_buffer(mesh, &buffer_path)?;

    let mut args = vec![
        command.to_string(),
        buffer_path.to_string_lossy().into_owned(),
        out.to_string_lossy().into_owned(),
    ];
    if !label.is_empty() {
        args.push(label.to_string());
    }
    let response = bridge::run_bridge_json(&args, timeout_secs, Some(cancel));
    let _ = std::fs::remove_file(&buffer_path);

    let value = match response {
        Ok(value) => value,
        Err(BridgeError::CommandFailed(_, detail)) => {
            return Err(EngineError::ConversionFailed(bridge_failure_message(
                &detail,
            )));
        }
        Err(err) => return Err(EngineError::Bridge(err)),
    };
    if value.get("ok").and_then(|v| v.as_bool()) != Some(true) {
        let message = value
            .get("error")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("Mesh renderer failed");
        return Err(EngineError::ConversionFailed(message.to_string()));
    }

    let meta = std::fs::metadata(out).map_err(|e| {
        EngineError::ConversionFailed(format!(
            "Renderer did not write `{}`: {e}",
            out.display()
        ))
    })?;
    if meta.len() < 1 {
        return Err(EngineError::ConversionFailed(format!(
            "Renderer produced an empty file `{}`",
            out.display()
        )));
    }
    Ok(())
}

pub fn blueprint_png(
    mesh: &Mesh,
    staging_dir: &Path,
    out: &Path,
    cancel: &Arc<AtomicBool>,
    label: &str,
) -> Result<(), EngineError> {
    #[cfg(target_os = "linux")]
    {
        let _ = staging_dir;
        if cancel.load(Ordering::Relaxed) {
            return Err(EngineError::Cancelled);
        }
        if mesh.triangles() == 0 {
            return Err(EngineError::ConversionFailed(
                "Mesh contains no triangles to render".to_string(),
            ));
        }
        render_linux::blueprint_png_impl(mesh, out, cancel, label)
    }
    #[cfg(target_os = "macos")]
    {
        render_via_bridge(mesh, staging_dir, out, cancel, "mesh-blueprint", 180, label)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = (mesh, staging_dir, out, cancel, label);
        Err(EngineError::ConversionFailed("Mesh rendering is not supported on this platform".to_string()))
    }
}

pub fn blueprint_pdf(
    mesh: &Mesh,
    staging_dir: &Path,
    out: &Path,
    cancel: &Arc<AtomicBool>,
    label: &str,
) -> Result<(), EngineError> {
    #[cfg(target_os = "linux")]
    {
        let _ = staging_dir;
        if cancel.load(Ordering::Relaxed) {
            return Err(EngineError::Cancelled);
        }
        if mesh.triangles() == 0 {
            return Err(EngineError::ConversionFailed(
                "Mesh contains no triangles to render".to_string(),
            ));
        }
        render_linux::blueprint_pdf_impl(mesh, out, cancel, label)
    }
    #[cfg(target_os = "macos")]
    {
        render_via_bridge(mesh, staging_dir, out, cancel, "mesh-blueprint", 180, label)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = (mesh, staging_dir, out, cancel, label);
        Err(EngineError::ConversionFailed("Mesh rendering is not supported on this platform".to_string()))
    }
}

pub fn turntable_gif(
    mesh: &Mesh,
    staging_dir: &Path,
    out: &Path,
    cancel: &Arc<AtomicBool>,
) -> Result<(), EngineError> {
    #[cfg(target_os = "linux")]
    {
        let _ = staging_dir;
        if cancel.load(Ordering::Relaxed) {
            return Err(EngineError::Cancelled);
        }
        if mesh.triangles() == 0 {
            return Err(EngineError::ConversionFailed(
                "Mesh contains no triangles to render".to_string(),
            ));
        }
        render_linux::turntable_gif_impl(mesh, out, cancel)
    }
    #[cfg(target_os = "macos")]
    {
        render_via_bridge(mesh, staging_dir, out, cancel, "mesh-turntable", 300, "")
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = (mesh, staging_dir, out, cancel);
        Err(EngineError::ConversionFailed("Mesh rendering is not supported on this platform".to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_os = "macos")]
    use crate::engines::bridge::resolve_bridge_binary;
    use crate::engines::validate_output;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn two_triangle_mesh() -> Mesh {
        let mut mesh = Mesh {
            positions: Vec::new(),
            mesh_count: 1,
        };
        mesh.push_triangle([0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]);
        mesh.push_triangle([0.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]);
        mesh
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "flip-mesh-render-{tag}-{}-{nanos}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp staging dir");
        dir
    }

    #[test]
    fn renders_blueprint_and_turntable_through_the_bridge() {
        #[cfg(target_os = "macos")]
        if resolve_bridge_binary().is_err() {
            eprintln!("skipping mesh render test: native bridge binary not available");
            return;
        }
        let dir = temp_dir("ok");
        let mesh = two_triangle_mesh();
        let cancel = Arc::new(AtomicBool::new(false));

        let png = dir.join("output.png");
        blueprint_png(&mesh, &dir, &png, &cancel, "cube.stl").expect("blueprint PNG renders");
        assert!(png.is_file() && png.metadata().map(|m| m.len() >= 1).unwrap_or(false));
        validate_output(&png, "PNG").expect("PNG validates");
        #[cfg(target_os = "macos")]
        assert!(!dir.join("mesh-blueprint-mesh.buffer").exists());

        let pdf = dir.join("output.pdf");
        blueprint_pdf(&mesh, &dir, &pdf, &cancel, "cube.stl").expect("blueprint PDF renders");
        assert!(pdf.is_file() && pdf.metadata().map(|m| m.len() >= 1).unwrap_or(false));
        validate_output(&pdf, "PDF").expect("PDF validates");

        let gif = dir.join("output.gif");
        turntable_gif(&mesh, &dir, &gif, &cancel).expect("turntable GIF renders");
        assert!(gif.is_file() && gif.metadata().map(|m| m.len() >= 1).unwrap_or(false));
        validate_output(&gif, "GIF").expect("GIF validates");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_a_zero_triangle_mesh() {
        let dir = temp_dir("empty");
        let mesh = Mesh::default();
        let cancel = Arc::new(AtomicBool::new(false));
        let out = dir.join("output.png");
        let result = blueprint_png(&mesh, &dir, &out, &cancel, "cube.stl");
        assert!(
            matches!(result, Err(EngineError::ConversionFailed(_))),
            "0-triangle mesh must fail, got {result:?}"
        );
        assert!(!out.exists(), "no output written for an empty mesh");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cancelled_before_start_does_not_render() {
        let dir = temp_dir("cancel");
        let mesh = two_triangle_mesh();
        let cancel = Arc::new(AtomicBool::new(true));
        let out = dir.join("output.png");
        let result = blueprint_png(&mesh, &dir, &out, &cancel, "cube.stl");
        assert!(matches!(result, Err(EngineError::Cancelled)), "{result:?}");
        assert!(!out.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
