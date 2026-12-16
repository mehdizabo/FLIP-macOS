//! STL reader: binary (80-byte header + u32 LE count + 50-byte records) and ASCII.
//!
//! Binary detection matches FLIP 1.0.4: the file is binary when its length is
//! exactly `84 + 50 * count`. The triangle count is validated against
//! [`MAX_TRIANGLES`] before any allocation happens.

use crate::engines::mesh3d::{Mesh, MAX_TRIANGLES};

const HEADER_LEN: usize = 84;
const RECORD_LEN: u64 = 50;

pub fn read(bytes: &[u8]) -> Result<Mesh, String> {
    if bytes.len() >= HEADER_LEN {
        let count = u32::from_le_bytes([bytes[80], bytes[81], bytes[82], bytes[83]]) as u64;
        if HEADER_LEN as u64 + count * RECORD_LEN == bytes.len() as u64 {
            return read_binary(bytes, count as usize);
        }
    }
    read_ascii(bytes)
}

fn read_binary(bytes: &[u8], count: usize) -> Result<Mesh, String> {
    if count == 0 {
        return Err("STL binary: file declares zero triangles".to_string());
    }
    if count > MAX_TRIANGLES {
        return Err(format!(
            "STL binary: {count} triangles, over the {MAX_TRIANGLES} limit"
        ));
    }

    let mut mesh = Mesh {
        positions: Vec::with_capacity(count * 3),
        mesh_count: 1,
    };
    let mut pos = HEADER_LEN;
    for _ in 0..count {
        // 12-byte normal is skipped: FLIP recomputes normals from the winding.
        let base = pos + 12;
        let mut tri = [[0f32; 3]; 3];
        for (k, slot) in tri.iter_mut().enumerate() {
            let o = base + k * 12;
            *slot = [
                f32::from_le_bytes([bytes[o], bytes[o + 1], bytes[o + 2], bytes[o + 3]]),
                f32::from_le_bytes([bytes[o + 4], bytes[o + 5], bytes[o + 6], bytes[o + 7]]),
                f32::from_le_bytes([bytes[o + 8], bytes[o + 9], bytes[o + 10], bytes[o + 11]]),
            ];
            if !slot.iter().all(|c| c.is_finite()) {
                return Err(format!(
                    "STL binary: non-finite vertex coordinate in triangle {}",
                    mesh.triangles() + 1
                ));
            }
        }
        mesh.push_triangle(tri[0], tri[1], tri[2]);
        pos += RECORD_LEN as usize;
    }
    Ok(mesh)
}

fn parse_f32(tok: &str, what: &str) -> Result<f32, String> {
    let v: f32 = tok
        .parse()
        .map_err(|_| format!("STL ASCII: invalid number '{tok}' in {what}"))?;
    if !v.is_finite() {
        return Err(format!("STL ASCII: non-finite number '{tok}' in {what}"));
    }
    Ok(v)
}

fn first_token(line: &str) -> &str {
    line.split_whitespace().next().unwrap_or("")
}

fn expect_keywords<'a, I: Iterator<Item = &'a str>>(
    lines: &mut I,
    expected: &[&str],
) -> Result<(), String> {
    let line = lines.next().ok_or_else(|| {
        format!(
            "STL ASCII: unexpected end of file, expected '{}'",
            expected.join(" ")
        )
    })?;
    let mut toks = line.split_whitespace();
    for word in expected {
        match toks.next() {
            Some(t) if t.eq_ignore_ascii_case(word) => {}
            _ => {
                return Err(format!(
                    "STL ASCII: expected '{}', found '{line}'",
                    expected.join(" ")
                ))
            }
        }
    }
    if toks.next().is_some() {
        return Err(format!(
            "STL ASCII: expected '{}', found '{line}'",
            expected.join(" ")
        ));
    }
    Ok(())
}

fn read_ascii(bytes: &[u8]) -> Result<Mesh, String> {
    let text = std::str::from_utf8(bytes).map_err(|_| {
        "STL: length does not match binary layout and content is not valid UTF-8 ASCII".to_string()
    })?;
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());

    let mut mesh = Mesh::default();
    let mut solids = 0usize;

    while let Some(line) = lines.next() {
        let kw = first_token(line);
        if !kw.eq_ignore_ascii_case("solid") {
            return Err(format!(
                "STL: not binary and not ASCII (expected 'solid', found '{kw}')"
            ));
        }
        solids += 1;

        loop {
            let fline = lines.next().ok_or_else(|| {
                "STL ASCII: unexpected end of file inside solid (missing 'endsolid')".to_string()
            })?;
            let mut toks = fline.split_whitespace();
            let kw = toks.next().unwrap_or("");
            if kw.eq_ignore_ascii_case("endsolid") {
                break;
            }
            if !kw.eq_ignore_ascii_case("facet")
                || !toks
                    .next()
                    .map(|t| t.eq_ignore_ascii_case("normal"))
                    .unwrap_or(false)
            {
                return Err(format!(
                    "STL ASCII: expected 'facet normal' or 'endsolid', found '{fline}'"
                ));
            }
            for _ in 0..3 {
                let tok = toks
                    .next()
                    .ok_or_else(|| "STL ASCII: 'facet normal' needs 3 numbers".to_string())?;
                parse_f32(tok, "facet normal")?;
            }
            if toks.next().is_some() {
                return Err(format!(
                    "STL ASCII: unexpected tokens after facet normal in '{fline}'"
                ));
            }
            expect_keywords(&mut lines, &["outer", "loop"])?;

            let mut tri = [[0f32; 3]; 3];
            for slot in tri.iter_mut() {
                let vline = lines.next().ok_or_else(|| {
                    "STL ASCII: unexpected end of file inside facet".to_string()
                })?;
                let mut vt = vline.split_whitespace();
                if !vt
                    .next()
                    .map(|t| t.eq_ignore_ascii_case("vertex"))
                    .unwrap_or(false)
                {
                    return Err(format!(
                        "STL ASCII: expected 'vertex x y z', found '{vline}'"
                    ));
                }
                for c in slot.iter_mut() {
                    let tok = vt
                        .next()
                        .ok_or_else(|| "STL ASCII: 'vertex' needs 3 coordinates".to_string())?;
                    *c = parse_f32(tok, "vertex")?;
                }
                if vt.next().is_some() {
                    return Err(format!(
                        "STL ASCII: unexpected tokens after vertex in '{vline}'"
                    ));
                }
            }
            expect_keywords(&mut lines, &["endloop"])?;
            expect_keywords(&mut lines, &["endfacet"])?;

            if mesh.triangles() >= MAX_TRIANGLES {
                return Err(format!("STL: more than {MAX_TRIANGLES} triangles"));
            }
            mesh.push_triangle(tri[0], tri[1], tri[2]);
        }
    }

    if mesh.triangles() == 0 {
        return Err("STL ASCII: no triangles found".to_string());
    }
    mesh.mesh_count = solids.max(1);
    Ok(mesh)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tri_mesh() -> Mesh {
        let mut m = Mesh::default();
        m.push_triangle([0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]);
        m.push_triangle([0.0, 0.0, 0.5], [1.0, 0.0, 0.5], [0.0, 1.0, 0.5]);
        m.mesh_count = 1;
        m
    }

    fn binary_stl(positions: &[[f32; 3]]) -> Vec<u8> {
        let n = positions.len() / 3;
        let mut out = vec![0u8; 80];
        out.extend_from_slice(&(n as u32).to_le_bytes());
        for tri in positions.as_chunks::<3>().0 {
            out.extend_from_slice(&[0u8; 12]); // normal
            for p in tri {
                for c in p {
                    out.extend_from_slice(&c.to_le_bytes());
                }
            }
            out.extend_from_slice(&0u16.to_le_bytes());
        }
        out
    }

    #[test]
    fn reads_binary() {
        let mesh = tri_mesh();
        let bytes = binary_stl(&mesh.positions);
        assert_eq!(bytes.len(), 84 + 50 * 2);
        let parsed = read(&bytes).expect("binary stl");
        assert_eq!(parsed.triangles(), 2);
        assert_eq!(parsed.mesh_count, 1);
        assert_eq!(parsed.positions, mesh.positions);
    }

    #[test]
    fn reads_binary_with_header_text() {
        let mesh = tri_mesh();
        let mut bytes = binary_stl(&mesh.positions);
        bytes[..12].copy_from_slice(b"FLIP binary ");
        let parsed = read(&bytes).expect("binary stl");
        assert_eq!(parsed.triangles(), 2);
    }

    #[test]
    fn reads_ascii_fixture() {
        let text = "solid cube\n\
             facet normal 0 0 1\n\
               outer loop\n\
                 vertex 0 0 0\n\
                 vertex 1 0 0\n\
                 vertex 0 1 0\n\
               endloop\n\
             endfacet\n\
             facet normal 0 0 1\n\
               outer loop\n\
                 vertex 0 0 0.25\n\
                 vertex 0 1 0.25\n\
                 vertex 1 0 0.25\n\
               endloop\n\
             endfacet\n\
             endsolid cube\n";
        let parsed = read(text.as_bytes()).expect("ascii stl");
        assert_eq!(parsed.triangles(), 2);
        assert_eq!(parsed.mesh_count, 1);
        assert_eq!(parsed.positions[0], [0.0, 0.0, 0.0]);
        assert_eq!(parsed.positions[3], [0.0, 0.0, 0.25]);
        assert_eq!(parsed.positions[5], [1.0, 0.0, 0.25]);
    }

    #[test]
    fn reads_ascii_crlf_and_case_insensitive() {
        let text = "SOLID part\r\n  FACET NORMAL 0 0 1\r\n    OUTER LOOP\r\n      VERTEX 0 0 0\r\n      VERTEX 1 0 0\r\n      VERTEX 0 1 0\r\n    ENDLOOP\r\n  ENDFACET\r\nENDSOLID part\r\n";
        let parsed = read(text.as_bytes()).expect("ascii crlf stl");
        assert_eq!(parsed.triangles(), 1);
    }

    #[test]
    fn reads_ascii_multiple_solids() {
        let one = "solid a\nfacet normal 0 0 1\nouter loop\nvertex 0 0 0\nvertex 1 0 0\nvertex 0 1 0\nendloop\nendfacet\nendsolid a\n";
        let two = format!("{one}{one}");
        let parsed = read(two.as_bytes()).expect("two solids");
        assert_eq!(parsed.triangles(), 2);
        assert_eq!(parsed.mesh_count, 2);
    }

    #[test]
    fn ascii_incomplete_facet_is_err() {
        let text = "solid x\nfacet normal 0 0 1\nouter loop\nvertex 0 0 0\nvertex 1 0 0\nendloop\nendfacet\nendsolid x\n";
        assert!(read(text.as_bytes()).is_err());
    }

    #[test]
    fn ascii_non_finite_is_err() {
        let text = "solid x\nfacet normal 0 0 1\nouter loop\nvertex 0 0 0\nvertex 1 nan 0\nvertex 0 1 0\nendloop\nendfacet\nendsolid x\n";
        assert!(read(text.as_bytes()).is_err());
    }

    #[test]
    fn binary_non_finite_is_err() {
        let mesh = tri_mesh();
        let mut bytes = binary_stl(&mesh.positions);
        bytes[84 + 12..84 + 16].copy_from_slice(&f32::NAN.to_le_bytes());
        assert!(read(&bytes).is_err());
    }

    #[test]
    fn binary_count_bounds_checked_before_alloc() {
        // Empty slice: the cap checks must fire before any indexing/allocation.
        assert!(read_binary(&[], 0).is_err());
        assert!(read_binary(&[], MAX_TRIANGLES + 1).is_err());
    }

    #[test]
    fn garbage_is_err() {
        assert!(read(b"this is definitely not an stl file").is_err());
        assert!(read(b"").is_err());
        assert!(read(b"solid empty\nendsolid empty\n").is_err());
        assert!(read(&[0xffu8; 84]).is_err());
    }
}
