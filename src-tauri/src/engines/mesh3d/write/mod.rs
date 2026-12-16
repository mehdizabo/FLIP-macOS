//! Mesh writers: every format serializes a [`Mesh`](super::Mesh) into file bytes.

pub mod dae;
pub mod fbx;
pub mod gltf;
pub mod obj;
pub mod ply;
pub mod stl;
pub mod threemf;

pub fn write_mesh(ext: &str, mesh: &crate::engines::mesh3d::Mesh) -> Result<Vec<u8>, String> {
    match ext {
        "stl" => stl::write(mesh),
        "obj" => obj::write(mesh),
        "ply" => ply::write(mesh),
        "glb" | "gltf" => gltf::write(ext, mesh),
        "3mf" => threemf::write(mesh),
        "dae" => dae::write(mesh),
        "fbx" => fbx::write(mesh),
        other => Err(format!("unsupported mesh format: .{other}")),
    }
}
