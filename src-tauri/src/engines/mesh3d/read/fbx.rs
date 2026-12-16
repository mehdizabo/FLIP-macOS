//! FBX reader: delegates parsing to the vendored ufbx C library through a small shim
//! (`third_party/ufbx_shim.c`) that returns an unindexed triangle soup with node
//! transforms applied.

use crate::engines::mesh3d::{Mesh, MAX_TRIANGLES};
use std::ffi::{c_char, c_int, CStr, CString};
use std::path::Path;

extern "C" {
    fn ufbx_extract(
        path: *const c_char,
        out_positions: *mut *mut f64,
        out_corners: *mut usize,
        out_meshes: *mut usize,
        errbuf: *mut c_char,
        errbuf_len: usize,
    ) -> c_int;
    fn ufbx_release(positions: *mut f64);
}

/// Owns the C-allocated buffer returned by [`ufbx_extract`] and frees it on every exit
/// path (success or error), so a malformed file can never leak the corner buffer.
struct RawCorners(*mut f64);

impl Drop for RawCorners {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: the pointer came from ufbx_extract and is released exactly once
            // (we overwrite it right after) because RawCorners is not Clone/Copy.
            unsafe { ufbx_release(self.0) };
            self.0 = std::ptr::null_mut();
        }
    }
}

const ERRBUF_LEN: usize = 512;

pub fn read_path(path: &Path) -> Result<Mesh, String> {
    let cpath = CString::new(path.to_string_lossy().as_bytes())
        .map_err(|_| "fbx: path contains an interior NUL byte".to_string())?;
    let mut positions: *mut f64 = std::ptr::null_mut();
    let mut corners: usize = 0;
    let mut meshes: usize = 0;
    let mut errbuf: [c_char; ERRBUF_LEN] = [0; ERRBUF_LEN];
    // SAFETY: cpath is NUL-terminated and outlives the call; all out pointers are valid
    // stack slots; errbuf is a writable buffer of ERRBUF_LEN bytes.
    let rc = unsafe {
        ufbx_extract(
            cpath.as_ptr(),
            &mut positions,
            &mut corners,
            &mut meshes,
            errbuf.as_mut_ptr(),
            errbuf.len(),
        )
    };
    // Take ownership immediately so every early return below still releases the buffer.
    let raw = RawCorners(positions);

    if rc != 0 {
        // SAFETY: the shim always NUL-terminates errbuf via snprintf.
        let msg = unsafe { CStr::from_ptr(errbuf.as_ptr()) };
        let msg = msg.to_string_lossy();
        let msg = msg.trim();
        let detail = if msg.is_empty() {
            format!("ufbx failed with code {rc}")
        } else {
            msg.to_string()
        };
        return Err(format!("fbx: {detail}"));
    }
    if raw.0.is_null() || corners == 0 {
        return Err("fbx: no triangles".to_string());
    }
    if !corners.is_multiple_of(3) {
        return Err(format!("fbx: malformed corner count {corners}"));
    }
    let tris = corners / 3;
    if tris > MAX_TRIANGLES {
        return Err(format!(
            "fbx: {tris} triangles, over the {MAX_TRIANGLES} limit"
        ));
    }
    let values = corners
        .checked_mul(3)
        .ok_or_else(|| "fbx: corner count overflow".to_string())?;
    // SAFETY: on rc == 0 with corners > 0 the shim returns a buffer of `corners * 3`
    // f64 values, and the count was capped above before we touch it.
    let slice = unsafe { std::slice::from_raw_parts(raw.0, values) };
    let mut out = Vec::with_capacity(corners);
    for corner in slice.as_chunks::<3>().0 {
        let mut p = [0f32; 3];
        for (k, &v) in corner.iter().enumerate() {
            let f = v as f32;
            if !f.is_finite() {
                return Err(format!("fbx: non-finite vertex coordinate ({v})"));
            }
            p[k] = f;
        }
        out.push(p);
    }
    Ok(Mesh {
        positions: out,
        mesh_count: meshes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::NamedTempFile;

    fn temp_fbx(bytes: &[u8]) -> NamedTempFile {
        let mut f = tempfile::Builder::new()
            .suffix(".fbx")
            .tempfile()
            .expect("create temp fbx");
        f.write_all(bytes).expect("write temp fbx");
        f.flush().expect("flush temp fbx");
        f
    }

    /// Minimal ASCII FBX 7.4 with one non-square quad (triangulated into two triangles
    /// along the shorter 0-2 diagonal, so the split is deterministic) and an Lcl
    /// Translation on the model so the shim's geometry_to_world path is exercised.
    fn quad_fbx(z: &str, translate_z: &str) -> String {
        format!(
            "; FBX 7.4.0 project file\n\
             FBXHeaderExtension:  {{\n\
             \x20   FBXHeaderVersion: 1003\n\
             \x20   FBXVersion: 7400\n\
             }}\n\
             Objects:  {{\n\
             \x20   Geometry: 1000, \"Geometry::Quad\", \"Mesh\" {{\n\
             \x20       Vertices: *12 {{\n\
             \x20           a: 0,0,{z},2,0,{z},2,1,{z},0,3,{z}\n\
             \x20       }}\n\
             \x20       PolygonVertexIndex: *4 {{\n\
             \x20           a: 0,1,2,-4\n\
             \x20       }}\n\
             \x20       GeometryVersion: 124\n\
             \x20   }}\n\
             \x20   Model: 2000, \"Model::Quad\", \"Mesh\" {{\n\
             \x20       Version: 232\n\
             \x20       Properties70:  {{\n\
             \x20           P: \"Lcl Translation\", \"Lcl Translation\", \"\", \"A\",0,0,{translate_z}\n\
             \x20           P: \"Lcl Rotation\", \"Lcl Rotation\", \"\", \"A\",0,0,0\n\
             \x20           P: \"Lcl Scaling\", \"Lcl Scaling\", \"\", \"A\",1,1,1\n\
             \x20       }}\n\
             \x20   }}\n\
             }}\n\
             Connections:  {{\n\
             \x20   C: \"OO\",1000,2000\n\
             \x20   C: \"OO\",2000,0\n\
             }}\n"
        )
    }

    #[test]
    fn missing_file_returns_error() {
        let path = std::env::temp_dir().join("flip-fbx-does-not-exist-7f3a91.fbx");
        let _ = std::fs::remove_file(&path);
        let err = read_path(&path).expect_err("missing file must fail");
        assert!(err.starts_with("fbx: "), "unexpected message: {err}");
    }

    #[test]
    fn corrupt_file_returns_error() {
        let f = temp_fbx(b"this is definitely not an fbx file\n");
        let err = read_path(f.path()).expect_err("garbage must fail");
        assert!(err.starts_with("fbx: "), "unexpected message: {err}");
    }

    #[test]
    fn truncated_binary_header_returns_error() {
        let f = temp_fbx(b"Kaydara FBX Binary  \x00\x1a\x00\xe8\x1c\x00\x00");
        let err = read_path(f.path()).expect_err("truncated binary must fail");
        assert!(err.starts_with("fbx: "), "unexpected message: {err}");
    }

    #[test]
    fn empty_file_returns_error() {
        let f = temp_fbx(b"");
        let err = read_path(f.path()).expect_err("empty file must fail");
        assert!(err.starts_with("fbx: "), "unexpected message: {err}");
    }

    #[test]
    fn directory_path_returns_error() {
        let dir = tempfile::tempdir().expect("temp dir");
        let err = read_path(dir.path()).expect_err("directory must fail");
        assert!(err.starts_with("fbx: "), "unexpected message: {err}");
    }

    #[test]
    fn ascii_fbx_without_objects_returns_error() {
        let f = temp_fbx(
            b"; FBX 7.4.0 project file\nFBXHeaderExtension:  {\n    FBXVersion: 7400\n}\n",
        );
        let err = read_path(f.path()).expect_err("file without triangles must fail");
        assert_eq!(err, "fbx: no triangles");
    }

    #[test]
    fn reads_quad_and_triangulates_with_node_transform() {
        let f = temp_fbx(quad_fbx("2.5", "10").as_bytes());
        let mesh = read_path(f.path()).expect("quad fbx must parse");
        assert_eq!(mesh.mesh_count, 1);
        assert_eq!(mesh.triangles(), 2);
        assert_eq!(mesh.positions.len(), 6);
        assert_eq!(mesh.positions[0], [0.0, 0.0, 12.5]);
        assert_eq!(mesh.positions[1], [2.0, 0.0, 12.5]);
        assert_eq!(mesh.positions[2], [2.0, 1.0, 12.5]);
        assert_eq!(mesh.positions[3], [2.0, 1.0, 12.5]);
        assert_eq!(mesh.positions[4], [0.0, 3.0, 12.5]);
        assert_eq!(mesh.positions[5], [0.0, 0.0, 12.5]);
        let (min, max) = mesh.bounds().expect("bounds");
        assert!((min[2] - 12.5).abs() < 1e-4, "min z: {min:?}");
        assert!((max[2] - 12.5).abs() < 1e-4, "max z: {max:?}");
        assert_eq!(min[0], 0.0);
        assert_eq!(max[0], 2.0);
        assert_eq!(min[1], 0.0);
        assert_eq!(max[1], 3.0);
    }

    #[test]
    fn out_of_range_coordinate_is_rejected() {
        // 1e39 is finite as f64 but overflows f32 to +inf: the reader must reject it
        // instead of leaking an infinite coordinate into the renderer.
        let f = temp_fbx(quad_fbx("1e39", "0").as_bytes());
        let err = read_path(f.path()).expect_err("non-finite f32 coordinate must fail");
        assert!(err.contains("non-finite"), "unexpected message: {err}");
    }
}
