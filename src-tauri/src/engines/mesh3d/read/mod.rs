//! Mesh readers: every format returns an unindexed [`Mesh`](super::Mesh).

pub mod dae;
pub mod fbx;
pub mod gltf;
pub mod obj;
pub mod ply;
pub mod stl;
pub mod threemf;

use crate::engines::mesh3d::Mesh;
use std::path::Path;

pub fn read_file(path: &Path, ext: &str) -> Result<Mesh, String> {
    match ext {
        "fbx" => fbx::read_path(path),
        "gltf" => {
            let bytes = std::fs::read(path).map_err(|e| format!("read failed: {e}"))?;
            gltf::read_with_base(&bytes, path.parent())
        }
        _ => {
            let bytes = std::fs::read(path).map_err(|e| format!("read failed: {e}"))?;
            read_bytes(ext, &bytes)
        }
    }
}

pub fn read_bytes(ext: &str, bytes: &[u8]) -> Result<Mesh, String> {
    match ext {
        "stl" => stl::read(bytes),
        "obj" => obj::read(bytes),
        "ply" => ply::read(bytes),
        "glb" | "gltf" => gltf::read(bytes),
        "3mf" => threemf::read(bytes),
        "dae" => dae::read(bytes),
        "fbx" => Err("FBX needs a file path".to_string()),
        other => Err(format!("unsupported mesh format: .{other}")),
    }
}
