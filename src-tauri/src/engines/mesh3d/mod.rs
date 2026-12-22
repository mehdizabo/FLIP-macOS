//! 3D mesh engine: STL, OBJ, PLY, GLB/GLTF, 3MF, DAE, FBX.
//!
//! Reading and writing happen in Rust (FBX reading goes through the vendored ufbx C
//! library). Raster and PDF deliverables render through the native bridge; SVG/DXF
//! projections reuse `engines::vector`.

pub mod read;
pub mod render;
#[cfg(target_os = "linux")]
pub mod render_linux;
pub mod write;

use crate::core::preferences::AppPreferences;
use crate::core::policy::MESH_EXTS;
use crate::engines::image::{self, ImageEncodeOptions};
use crate::engines::vector;
use crate::engines::EngineError;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// Upper bound on triangles parsed from any single mesh, so a malformed or hostile
/// file cannot exhaust memory (each triangle is 36 bytes of positions).
pub const MAX_TRIANGLES: usize = 2_000_000;

/// Unindexed triangle soup: three corners per triangle, in source units.
#[derive(Debug, Clone, Default)]
pub struct Mesh {
    pub positions: Vec<[f32; 3]>,
    /// Sub-meshes merged into this soup (display only).
    pub mesh_count: usize,
}

impl Mesh {
    pub fn triangles(&self) -> usize {
        self.positions.len() / 3
    }

    pub    fn is_empty(&self) -> bool {
        self.triangles() == 0
    }

    pub fn push_triangle(&mut self, a: [f32; 3], b: [f32; 3], c: [f32; 3]) {
        self.positions.push(a);
        self.positions.push(b);
        self.positions.push(c);
    }

    pub fn bounds(&self) -> Option<([f32; 3], [f32; 3])> {
        let first = *self.positions.first()?;
        let mut min = first;
        let mut max = first;
        for p in &self.positions {
            for k in 0..3 {
                min[k] = min[k].min(p[k]);
                max[k] = max[k].max(p[k]);
            }
        }
        Some((min, max))
    }
}

pub fn read_mesh(path: &Path, ext: &str) -> Result<Mesh, EngineError> {
    let ext = ext.to_ascii_lowercase();
    let mesh = read::read_file(path, &ext)
        .map_err(|e| EngineError::ConversionFailed(format!(".{ext} read failed: {e}")))?;
    if mesh.is_empty() {
        return Err(EngineError::ConversionFailed(format!(
            ".{ext} contains no triangles"
        )));
    }
    if mesh.triangles() > MAX_TRIANGLES {
        return Err(EngineError::ConversionFailed(format!(
            ".{ext} has {} triangles, over the {MAX_TRIANGLES} limit",
            mesh.triangles()
        )));
    }
    Ok(mesh)
}

/// Isometric projection used for mesh → SVG/DXF (same geometry as FLIP 1.0.4):
/// `X' = x − z·cos30`, `Y' = −(y − z·sin30)`, fitted into an 800×800 canvas.
pub fn project_iso_triangles(mesh: &Mesh) -> Vec<[[f32; 2]; 3]> {
    const CANVAS: f32 = 800.0;
    const FIT: f32 = 720.0;
    let project = |v: [f32; 3]| -> (f32, f32) {
        (v[0] - v[2] * 0.866_025, -(v[1] - v[2] * 0.5))
    };
    let mut min_x = f32::INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    for p in &mesh.positions {
        let (px, py) = project(*p);
        min_x = min_x.min(px);
        max_x = max_x.max(px);
        min_y = min_y.min(py);
        max_y = max_y.max(py);
    }
    let range_x = (max_x - min_x).max(1e-6);
    let range_y = (max_y - min_y).max(1e-6);
    let scale = FIT / range_x.max(range_y);
    let off_x = (CANVAS - range_x * scale) / 2.0;
    let off_y = (CANVAS - range_y * scale) / 2.0;
    let mut out = Vec::with_capacity(mesh.triangles());
    for tri in mesh.positions.as_chunks::<3>().0 {
        let mut pts = [[0f32; 2]; 3];
        for (i, p) in tri.iter().enumerate() {
            let (px, py) = project(*p);
            pts[i] = [off_x + (px - min_x) * scale, off_y + (py - min_y) * scale];
        }
        out.push(pts);
    }
    out
}

#[allow(clippy::too_many_arguments)]
pub fn convert(
    source: &Path,
    ext: &str,
    format: &str,
    staging_dir: &Path,
    prefs: &AppPreferences,
    cancel: &Arc<AtomicBool>,
    unit_progress: &dyn Fn(u8),
) -> Result<Vec<PathBuf>, EngineError> {
    let fmt = format.trim().to_ascii_uppercase();
    let ext = ext.to_ascii_lowercase();
    unit_progress(20);
    let mesh = read_mesh(source, &ext)?;
    unit_progress(55);
    if cancel.load(Ordering::Relaxed) {
        return Err(EngineError::Cancelled);
    }
    let out = staging_dir.join(format!(
        "output.{}",
        crate::core::naming::format_extension(&fmt)
    ));
    let label = source
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("mesh");

    match fmt.as_str() {
        "PNG" => render::blueprint_png(&mesh, staging_dir, &out, cancel, label)?,
        "PDF" => render::blueprint_pdf(&mesh, staging_dir, &out, cancel, label)?,
        "GIF" => render::turntable_gif(&mesh, staging_dir, &out, cancel)?,
        "JPG" | "WEBP" | "BMP" => {
            let tmp_png = staging_dir.join("blueprint-render.png");
            render::blueprint_png(&mesh, staging_dir, &tmp_png, cancel, label)?;
            image::convert(
                &tmp_png,
                &fmt,
                &out,
                staging_dir,
                ImageEncodeOptions {
                    quality_pct: prefs.image_quality,
                    preserve_exif: false,
                    strip_gps_exif: false,
                },
                cancel,
            )?;
            let _ = std::fs::remove_file(&tmp_png);
        }
        "SVG" => {
            let tris = project_iso_triangles(&mesh);
            std::fs::write(&out, vector::triangles_to_svg(&tris))?;
        }
        "DXF" => {
            let tris = project_iso_triangles(&mesh);
            std::fs::write(&out, vector::triangles_to_dxf(&tris, 800.0))?;
        }
        other if MESH_EXTS.contains(&other.to_ascii_lowercase().as_str()) => {
            let bytes = write::write_mesh(&other.to_ascii_lowercase(), &mesh)
                .map_err(EngineError::ConversionFailed)?;
            std::fs::write(&out, bytes)?;
        }
        other => return Err(EngineError::Unsupported(format!(".{ext} → {other}"))),
    }

    unit_progress(90);
    Ok(vec![out])
}
