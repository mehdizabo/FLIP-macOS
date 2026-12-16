//! DAE (COLLADA) reader.
//!
//! Port of FLIP 1.0.4 `LoadDae` (Mesh3DVectorGeoEngine.cs): reads `source/float_array`
//! position arrays, `vertices` POSITION inputs, and `triangles` / `polylist` primitives
//! with their `input` offsets and `p` index streams.
//!
//! The C# reader scanned every `<mesh>` descendant and ignored the scene graph. This
//! port instead resolves `visual_scene` → `node` (nested nodes, `matrix`, `translate`,
//! `rotate`, `scale`, `instance_node`) → `instance_geometry url="#geometry"` so that
//! instanced and transformed geometry lands where the scene puts it. When no usable
//! scene instance exists it falls back to every geometry untransformed, matching the
//! C# scope. `up_axis` is accepted and ignored (geometry stays in source axes, as in
//! the C# reader).

use crate::engines::mesh3d::{Mesh, MAX_TRIANGLES};
use quick_xml::events::{BytesStart, Event};
use quick_xml::Reader;
use std::collections::HashMap;
use std::rc::Rc;

/// Maximum XML elements accepted in one document (bounds the DOM's memory).
const MAX_ELEMENTS: usize = 1_000_000;
/// Maximum XML nesting depth.
const MAX_DOM_DEPTH: usize = 256;
/// Maximum vertices in a single geometry.
const MAX_MESH_VERTICES: usize = 4_000_000;
/// Maximum scene-graph nesting depth while instancing.
const MAX_SCENE_DEPTH: usize = 64;

pub fn read(bytes: &[u8]) -> Result<Mesh, String> {
    let root = parse_dom(bytes)?;
    if !root.name.eq_ignore_ascii_case("COLLADA") {
        return Err(format!(
            "DAE: root element is <{}>, expected <COLLADA>",
            root.name
        ));
    }

    // ── Geometries ────────────────────────────────────────────────────────────
    let mut geometry_elems: Vec<&Elem> = Vec::new();
    for lib in root
        .children
        .iter()
        .filter(|c| c.name == "library_geometries")
    {
        geometry_elems.extend(lib.children.iter().filter(|c| c.name == "geometry"));
    }
    if geometry_elems.is_empty() {
        // Lenient: the C# reader picked up any <mesh> anywhere in the document.
        collect_descendants(&root, "geometry", &mut geometry_elems, 0);
    }
    let mut geometries: Vec<(String, RawMesh)> = Vec::new();
    let mut geo_index: HashMap<String, usize> = HashMap::new();
    for g in &geometry_elems {
        let id = g.attr("id").unwrap_or("").to_string();
        let raw = match g.child("mesh") {
            Some(mesh) => parse_mesh_elem(mesh)?,
            None => RawMesh::default(),
        };
        let idx = geometries.len();
        geo_index.entry(id.clone()).or_insert(idx);
        geometries.push((id, raw));
    }

    // ── Scene graph ───────────────────────────────────────────────────────────
    let mut visual_scenes: Vec<&Elem> = Vec::new();
    for lib in root
        .children
        .iter()
        .filter(|c| c.name == "library_visual_scenes")
    {
        visual_scenes.extend(lib.children.iter().filter(|c| c.name == "visual_scene"));
    }
    let mut library_nodes: Vec<&Elem> = Vec::new();
    for lib in root.children.iter().filter(|c| c.name == "library_nodes") {
        library_nodes.extend(lib.children.iter().filter(|c| c.name == "node"));
    }

    let scene_url: Option<String> = root
        .child("scene")
        .and_then(|s| s.child("instance_visual_scene"))
        .and_then(|i| i.attr("url"))
        .map(|u| u.trim_start_matches('#').to_string());
    let active_scenes: Vec<&Elem> = match &scene_url {
        Some(id) if visual_scenes.iter().any(|vs| vs.attr("id") == Some(id.as_str())) => {
            visual_scenes
                .iter()
                .copied()
                .filter(|vs| vs.attr("id") == Some(id.as_str()))
                .collect()
        }
        _ => visual_scenes.clone(),
    };

    let mut nodes_by_id: HashMap<String, NodeRef> = HashMap::new();
    for n in &library_nodes {
        let node = parse_node(n)?;
        register_node(&node, &mut nodes_by_id);
    }
    let mut scene_nodes: Vec<NodeRef> = Vec::new();
    for vs in &active_scenes {
        for n in vs.children.iter().filter(|c| c.name == "node") {
            let node = parse_node(n)?;
            register_node(&node, &mut nodes_by_id);
            scene_nodes.push(node);
        }
    }

    // ── Instantiate ───────────────────────────────────────────────────────────
    let mut emit = SceneEmit {
        geometries: &geometries,
        geo_index: &geo_index,
        nodes_by_id: &nodes_by_id,
        out: Mesh::default(),
        mesh_count: 0,
    };
    let mut node_stack: Vec<String> = Vec::new();
    for node in &scene_nodes {
        emit.emit_node(node, Affine::IDENTITY, 0, &mut node_stack)?;
    }
    if emit.out.triangles() == 0 {
        // No usable scene instance: emit every geometry untransformed (C# scope).
        for gi in 0..geometries.len() {
            emit.emit_geometry(gi, Affine::IDENTITY)?;
        }
    }
    let mut mesh = emit.out;
    if mesh.triangles() == 0 {
        return Err("DAE: no valid triangles found".to_string());
    }
    mesh.mesh_count = emit.mesh_count;
    Ok(mesh)
}

// ── Minimal XML DOM ────────────────────────────────────────────────────────────────

struct Elem {
    name: String,
    attrs: Vec<(String, String)>,
    children: Vec<Elem>,
    text: String,
}

impl Elem {
    fn from_start(e: &BytesStart<'_>) -> Result<Elem, String> {
        let name = String::from_utf8_lossy(e.local_name().as_ref()).into_owned();
        let mut attrs = Vec::new();
        for a in e.attributes() {
            let a = a.map_err(|err| format!("DAE: malformed attribute: {err}"))?;
            let key = String::from_utf8_lossy(a.key.local_name().as_ref()).into_owned();
            let value = a
                .unescape_value()
                .map_err(|err| format!("DAE: malformed attribute value: {err}"))?;
            attrs.push((key, value.into_owned()));
        }
        Ok(Elem {
            name,
            attrs,
            children: Vec::new(),
            text: String::new(),
        })
    }

    fn attr(&self, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }

    fn child(&self, name: &str) -> Option<&Elem> {
        self.children.iter().find(|c| c.name == name)
    }
}

fn parse_dom(bytes: &[u8]) -> Result<Elem, String> {
    let mut reader = Reader::from_reader(bytes);
    let mut buf = Vec::new();
    let mut stack: Vec<Elem> = Vec::new();
    let mut root: Option<Elem> = None;
    let mut elements = 0usize;

    loop {
        let event = reader
            .read_event_into(&mut buf)
            .map_err(|e| format!("DAE: malformed XML: {e}"))?;
        match event {
            Event::Start(e) => {
                elements += 1;
                if elements > MAX_ELEMENTS {
                    return Err(format!("DAE: document has more than {MAX_ELEMENTS} elements"));
                }
                if stack.len() >= MAX_DOM_DEPTH {
                    return Err(format!("DAE: XML nesting exceeds depth {MAX_DOM_DEPTH}"));
                }
                stack.push(Elem::from_start(&e)?);
            }
            Event::Empty(e) => {
                elements += 1;
                if elements > MAX_ELEMENTS {
                    return Err(format!("DAE: document has more than {MAX_ELEMENTS} elements"));
                }
                let elem = Elem::from_start(&e)?;
                attach(&mut stack, &mut root, elem)?;
            }
            Event::End(_) => {
                let elem = stack
                    .pop()
                    .ok_or_else(|| "DAE: unbalanced XML end tag".to_string())?;
                attach(&mut stack, &mut root, elem)?;
            }
            Event::Text(t) => {
                if let Some(parent) = stack.last_mut() {
                    let text = t
                        .unescape()
                        .map_err(|err| format!("DAE: malformed text: {err}"))?;
                    parent.text.push_str(&text);
                }
            }
            Event::CData(c) => {
                if let Some(parent) = stack.last_mut() {
                    let data = c.into_inner();
                    parent.text.push_str(&String::from_utf8_lossy(&data));
                }
            }
            Event::Eof => break,
            // Decl, Comment, PI, DocType: not needed for geometry or scene transforms.
            _ => {}
        }
        buf.clear();
    }

    if !stack.is_empty() {
        return Err("DAE: truncated XML document".to_string());
    }
    root.ok_or_else(|| "DAE: empty XML document".to_string())
}

fn attach(stack: &mut [Elem], root: &mut Option<Elem>, elem: Elem) -> Result<(), String> {
    if let Some(parent) = stack.last_mut() {
        parent.children.push(elem);
    } else if root.is_some() {
        return Err("DAE: multiple root elements".to_string());
    } else {
        *root = Some(elem);
    }
    Ok(())
}

fn collect_descendants<'a>(elem: &'a Elem, name: &str, out: &mut Vec<&'a Elem>, depth: usize) {
    if depth > MAX_DOM_DEPTH {
        return;
    }
    for c in &elem.children {
        if c.name == name {
            out.push(c);
        } else {
            collect_descendants(c, name, out, depth + 1);
        }
    }
}

// ── Affine transforms (row-vector storage, COLLADA column-vector semantics) ───────

#[derive(Clone, Copy)]
struct Affine([f32; 12]);

impl Affine {
    const IDENTITY: Affine = Affine([
        1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0,
    ]);

    fn apply(&self, p: [f32; 3]) -> [f32; 3] {
        let m = &self.0;
        [
            p[0] * m[0] + p[1] * m[3] + p[2] * m[6] + m[9],
            p[0] * m[1] + p[1] * m[4] + p[2] * m[7] + m[10],
            p[0] * m[2] + p[1] * m[5] + p[2] * m[8] + m[11],
        ]
    }

    /// Row-vector product `self * other`: a point is transformed by `self` first, then
    /// by `other`.
    fn mul(&self, other: &Affine) -> Affine {
        let a = &self.0;
        let b = &other.0;
        let lin = |r: usize, c: usize| a[r] * b[c] + a[r + 1] * b[c + 3] + a[r + 2] * b[c + 6];
        let tr = |c: usize| a[9] * b[c] + a[10] * b[c + 3] + a[11] * b[c + 6] + b[c + 9];
        Affine([
            lin(0, 0),
            lin(0, 1),
            lin(0, 2),
            lin(3, 0),
            lin(3, 1),
            lin(3, 2),
            lin(6, 0),
            lin(6, 1),
            lin(6, 2),
            tr(0),
            tr(1),
            tr(2),
        ])
    }

    /// `<matrix>` holds 16 numbers in row-major order for column vectors (translation in
    /// elements 3, 7, 11); transpose into row-vector storage.
    fn from_collada_matrix(n: &[f32]) -> Affine {
        Affine([
            n[0], n[4], n[8], n[1], n[5], n[9], n[2], n[6], n[10], n[3], n[7], n[11],
        ])
    }

    fn translate(x: f32, y: f32, z: f32) -> Affine {
        Affine([
            1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, x, y, z,
        ])
    }

    fn scale(x: f32, y: f32, z: f32) -> Affine {
        Affine([x, 0.0, 0.0, 0.0, y, 0.0, 0.0, 0.0, z, 0.0, 0.0, 0.0])
    }

    /// Right-handed rotation of `deg` degrees about the axis, stored transposed so that
    /// the row-vector product matches COLLADA's column-vector `<rotate>`.
    fn rotate(ax: f32, ay: f32, az: f32, deg: f32) -> Affine {
        let len = (ax * ax + ay * ay + az * az).sqrt();
        if len < 1e-12 || deg == 0.0 {
            return Affine::IDENTITY;
        }
        let (x, y, z) = (ax / len, ay / len, az / len);
        let (s, c) = deg.to_radians().sin_cos();
        let t = 1.0 - c;
        Affine([
            t * x * x + c,
            t * x * y + s * z,
            t * x * z - s * y,
            t * x * y - s * z,
            t * y * y + c,
            t * y * z + s * x,
            t * x * z + s * y,
            t * y * z - s * x,
            t * z * z + c,
            0.0,
            0.0,
            0.0,
        ])
    }
}

// ── Geometry parsing ───────────────────────────────────────────────────────────────

#[derive(Default)]
struct RawMesh {
    verts: Vec<[f32; 3]>,
    tris: Vec<[u32; 3]>,
}

fn parse_f32_list(text: &str, what: &str) -> Result<Vec<f32>, String> {
    let mut out = Vec::new();
    for token in text.split_whitespace() {
        let v: f32 = token
            .parse()
            .map_err(|_| format!("DAE: invalid number {token:?} in {what}"))?;
        if !v.is_finite() {
            return Err(format!("DAE: non-finite number {token:?} in {what}"));
        }
        out.push(v);
    }
    Ok(out)
}

fn parse_i64_list(text: &str, what: &str) -> Result<Vec<i64>, String> {
    let mut out = Vec::new();
    for token in text.split_whitespace() {
        let v: i64 = token
            .parse()
            .map_err(|_| format!("DAE: invalid index {token:?} in {what}"))?;
        out.push(v);
    }
    Ok(out)
}

fn push_face(
    tris: &mut Vec<[u32; 3]>,
    vert_count: usize,
    a: i64,
    b: i64,
    c: i64,
) -> Result<(), String> {
    let ok = |i: i64| i >= 0 && (i as usize) < vert_count;
    if !(ok(a) && ok(b) && ok(c)) {
        return Ok(());
    }
    if tris.len() >= MAX_TRIANGLES {
        return Err(format!(
            "DAE: geometry exceeds the {MAX_TRIANGLES} triangle limit"
        ));
    }
    tris.push([a as u32, b as u32, c as u32]);
    Ok(())
}

fn parse_mesh_elem(mesh: &Elem) -> Result<RawMesh, String> {
    // Position arrays keyed by their <source id>.
    let mut arrays: Vec<(&str, Vec<f32>)> = Vec::new();
    for src in mesh.children.iter().filter(|c| c.name == "source") {
        let id = src.attr("id").unwrap_or("");
        if let Some(fa) = src.child("float_array") {
            let values = parse_f32_list(&fa.text, "float_array")?;
            arrays.push((id, values));
        }
    }

    let vertices = mesh.child("vertices");
    let vertices_id = vertices
        .and_then(|v| v.attr("id"))
        .map(|id| format!("#{id}"));
    let pos_uri = vertices
        .and_then(|v| {
            v.children
                .iter()
                .find(|c| c.name == "input" && c.attr("semantic") == Some("POSITION"))
        })
        .and_then(|i| i.attr("source"))
        .unwrap_or("");

    let lookup = |uri: &str| -> Option<&[f32]> {
        let key = uri.trim_start_matches('#');
        arrays
            .iter()
            .find(|(id, _)| *id == key)
            .map(|(_, values)| values.as_slice())
    };
    // Fallback to the first float_array when the POSITION source is missing, as in C#.
    let pos: Option<&[f32]> = if pos_uri.is_empty() {
        None
    } else {
        lookup(pos_uri)
    }
    .or_else(|| arrays.first().map(|(_, values)| values.as_slice()));

    let Some(pos) = pos else {
        return Ok(RawMesh::default());
    };
    if pos.len() < 3 {
        return Ok(RawMesh::default());
    }
    let vert_count = pos.len() / 3;
    if vert_count > MAX_MESH_VERTICES {
        return Err(format!(
            "DAE: geometry has {vert_count} vertices, over the {MAX_MESH_VERTICES} limit"
        ));
    }
    let verts: Vec<[f32; 3]> = (0..vert_count)
        .map(|i| [pos[i * 3], pos[i * 3 + 1], pos[i * 3 + 2]])
        .collect();
    let mut tris: Vec<[u32; 3]> = Vec::new();

    for group in &mesh.children {
        let is_triangles = group.name == "triangles";
        let is_polylist = group.name == "polylist";
        if !is_triangles && !is_polylist {
            continue;
        }

        // Stride = highest input offset + 1; vertex offset = the VERTEX input's offset.
        let mut have_inputs = false;
        let mut max_offset = 0usize;
        let mut vertex_offset = 0usize;
        for inp in group.children.iter().filter(|c| c.name == "input") {
            have_inputs = true;
            let off = inp
                .attr("offset")
                .and_then(|s| s.trim().parse::<usize>().ok())
                .unwrap_or(0);
            max_offset = max_offset.max(off);
            let is_vertex = inp.attr("semantic") == Some("VERTEX")
                || match &vertices_id {
                    Some(vid) => inp.attr("source") == Some(vid.as_str()),
                    None => false,
                };
            if is_vertex {
                vertex_offset = off;
            }
        }
        let stride = if have_inputs { max_offset + 1 } else { 1 };
        if vertex_offset >= stride {
            continue;
        }
        let Some(p_elem) = group.child("p") else {
            continue;
        };
        let p = parse_i64_list(&p_elem.text, "p")?;

        if is_triangles {
            let step = stride * 3;
            let mut i = 0usize;
            while i + step <= p.len() {
                push_face(
                    &mut tris,
                    vert_count,
                    p[i + vertex_offset],
                    p[i + stride + vertex_offset],
                    p[i + stride * 2 + vertex_offset],
                )?;
                i += step;
            }
        } else {
            let Some(vcount_elem) = group.child("vcount") else {
                continue;
            };
            let vcounts = parse_i64_list(&vcount_elem.text, "vcount")?;
            let mut cursor = 0usize;
            for n in vcounts {
                if n < 0 {
                    break;
                }
                let Some(span) = (n as usize).checked_mul(stride) else {
                    break;
                };
                let Some(end) = cursor.checked_add(span) else {
                    break;
                };
                if end > p.len() {
                    break;
                }
                if n >= 3 {
                    let i0 = p[cursor + vertex_offset];
                    for j in 1..(n as usize - 1) {
                        push_face(
                            &mut tris,
                            vert_count,
                            i0,
                            p[cursor + j * stride + vertex_offset],
                            p[cursor + (j + 1) * stride + vertex_offset],
                        )?;
                    }
                }
                cursor = end;
            }
        }
    }

    Ok(RawMesh { verts, tris })
}

// ── Scene graph ────────────────────────────────────────────────────────────────────

type NodeRef = Rc<NodeDef>;

struct NodeDef {
    id: Option<String>,
    /// Local transform chain, already composed in document order.
    local: Affine,
    geometry_refs: Vec<String>,
    node_refs: Vec<String>,
    children: Vec<NodeRef>,
}

fn parse_node(e: &Elem) -> Result<NodeRef, String> {
    let mut local = Affine::IDENTITY;
    let mut geometry_refs = Vec::new();
    let mut node_refs = Vec::new();
    let mut children = Vec::new();

    for c in &e.children {
        match c.name.as_str() {
            "matrix" => {
                let n = parse_f32_list(&c.text, "matrix")?;
                if n.len() != 16 {
                    return Err(format!(
                        "DAE: <matrix> has {} values, expected 16",
                        n.len()
                    ));
                }
                // COLLADA composes transforms in document order by post-multiplying
                // column-vector matrices; in row-vector storage that is a left-multiply.
                local = Affine::from_collada_matrix(&n).mul(&local);
            }
            "translate" => {
                let v = parse_f32_list(&c.text, "translate")?;
                if v.len() >= 3 {
                    local = Affine::translate(v[0], v[1], v[2]).mul(&local);
                }
            }
            "rotate" => {
                let v = parse_f32_list(&c.text, "rotate")?;
                if v.len() >= 4 {
                    local = Affine::rotate(v[0], v[1], v[2], v[3]).mul(&local);
                }
            }
            "scale" => {
                let v = parse_f32_list(&c.text, "scale")?;
                if v.len() >= 3 {
                    local = Affine::scale(v[0], v[1], v[2]).mul(&local);
                }
            }
            "instance_geometry" => {
                if let Some(url) = c.attr("url") {
                    geometry_refs.push(url.trim_start_matches('#').to_string());
                }
            }
            "instance_node" => {
                if let Some(url) = c.attr("url") {
                    node_refs.push(url.trim_start_matches('#').to_string());
                }
            }
            "node" => children.push(parse_node(c)?),
            _ => {}
        }
    }

    Ok(Rc::new(NodeDef {
        id: e.attr("id").map(str::to_string),
        local,
        geometry_refs,
        node_refs,
        children,
    }))
}

fn register_node(node: &NodeRef, map: &mut HashMap<String, NodeRef>) {
    if let Some(id) = &node.id {
        map.entry(id.clone()).or_insert_with(|| Rc::clone(node));
    }
    for child in &node.children {
        register_node(child, map);
    }
}

struct SceneEmit<'a> {
    geometries: &'a [(String, RawMesh)],
    geo_index: &'a HashMap<String, usize>,
    nodes_by_id: &'a HashMap<String, NodeRef>,
    out: Mesh,
    mesh_count: usize,
}

impl SceneEmit<'_> {
    fn emit_node(
        &mut self,
        node: &NodeRef,
        parent_world: Affine,
        depth: usize,
        node_stack: &mut Vec<String>,
    ) -> Result<(), String> {
        if depth > MAX_SCENE_DEPTH {
            return Err(format!(
                "DAE: node nesting exceeds depth {MAX_SCENE_DEPTH}"
            ));
        }
        // The node's local transform is applied first, then its parent's world transform.
        let world = node.local.mul(&parent_world);

        for gid in &node.geometry_refs {
            if let Some(&gi) = self.geo_index.get(gid) {
                self.emit_geometry(gi, world)?;
            }
        }
        for nid in &node.node_refs {
            if node_stack.contains(nid) {
                continue;
            }
            let target = match self.nodes_by_id.get(nid) {
                Some(t) => Rc::clone(t),
                None => continue,
            };
            node_stack.push(nid.clone());
            let result = self.emit_node(&target, world, depth + 1, node_stack);
            node_stack.pop();
            result?;
        }
        for child in &node.children {
            self.emit_node(child, world, depth + 1, node_stack)?;
        }
        Ok(())
    }

    fn emit_geometry(&mut self, gi: usize, world: Affine) -> Result<(), String> {
        let raw = &self.geometries[gi].1;
        if raw.tris.is_empty() {
            return Ok(());
        }
        if self.out.triangles() + raw.tris.len() > MAX_TRIANGLES {
            return Err(format!(
                "DAE: output exceeds the {MAX_TRIANGLES} triangle limit"
            ));
        }
        for t in &raw.tris {
            let a = world.apply(raw.verts[t[0] as usize]);
            let b = world.apply(raw.verts[t[1] as usize]);
            let c = world.apply(raw.verts[t[2] as usize]);
            self.out.push_triangle(a, b, c);
        }
        self.mesh_count += 1;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn approx(a: [f32; 3], b: [f32; 3]) -> bool {
        (0..3).all(|k| (a[k] - b[k]).abs() < 1e-4)
    }

    const SIMPLE_DAE: &str = r##"<?xml version="1.0" encoding="utf-8"?>
<COLLADA xmlns="http://www.collada.org/2005/11/COLLADASchema" version="1.4.1">
  <asset><up_axis>Y_UP</up_axis></asset>
  <library_geometries>
    <geometry id="tri" name="Tri">
      <mesh>
        <source id="tri-pos">
          <float_array id="tri-pos-arr" count="9">0 0 0 1 0 0 0 1 0</float_array>
          <technique_common>
            <accessor source="#tri-pos-arr" count="3" stride="3"/>
          </technique_common>
        </source>
        <vertices id="tri-verts">
          <input semantic="POSITION" source="#tri-pos"/>
        </vertices>
        <triangles count="1">
          <input semantic="VERTEX" source="#tri-verts" offset="0"/>
          <p>0 1 2</p>
        </triangles>
      </mesh>
    </geometry>
  </library_geometries>
  <library_visual_scenes>
    <visual_scene id="Scene" name="Scene">
      <node id="N" name="N" type="NODE">
        <instance_geometry url="#tri"/>
      </node>
    </visual_scene>
  </library_visual_scenes>
  <scene><instance_visual_scene url="#Scene"/></scene>
</COLLADA>
"##;

    #[test]
    fn parses_simple_dae() {
        let mesh = read(SIMPLE_DAE.as_bytes()).unwrap();
        assert_eq!(mesh.triangles(), 1);
        assert_eq!(mesh.mesh_count, 1);
        assert!(approx(mesh.positions[0], [0.0, 0.0, 0.0]));
        assert!(approx(mesh.positions[1], [1.0, 0.0, 0.0]));
        assert!(approx(mesh.positions[2], [0.0, 1.0, 0.0]));
    }

    #[test]
    fn applies_node_matrix_translation() {
        // COLLADA column-vector matrix: translation in elements 3, 7, 11.
        let dae = SIMPLE_DAE.replace(
            "<instance_geometry url=\"#tri\"/>",
            "<matrix>1 0 0 10 0 1 0 20 0 0 1 30 0 0 0 1</matrix><instance_geometry url=\"#tri\"/>",
        );
        let mesh = read(dae.as_bytes()).unwrap();
        assert_eq!(mesh.triangles(), 1);
        assert!(approx(mesh.positions[0], [10.0, 20.0, 30.0]));
        assert!(approx(mesh.positions[1], [11.0, 20.0, 30.0]));
        assert!(approx(mesh.positions[2], [10.0, 21.0, 30.0]));
    }

    #[test]
    fn applies_node_matrix_scale_and_rotation() {
        // Matrix: scale 2 in x, and column 1 -> (0, 0, 1) (rotation about x by -90? just
        // check the linear part is transposed correctly): rows [2 0 0 0; 0 0 1 0; 0 1 0 0].
        let dae = SIMPLE_DAE.replace(
            "<instance_geometry url=\"#tri\"/>",
            "<matrix>2 0 0 0 0 0 1 0 0 1 0 0 0 0 0 1</matrix><instance_geometry url=\"#tri\"/>",
        );
        let mesh = read(dae.as_bytes()).unwrap();
        // (x,y,z) -> (2x, z, y)
        assert!(approx(mesh.positions[0], [0.0, 0.0, 0.0]));
        assert!(approx(mesh.positions[1], [2.0, 0.0, 0.0]));
        assert!(approx(mesh.positions[2], [0.0, 0.0, 1.0]));
    }

    #[test]
    fn composes_parent_node_transform_with_child() {
        // Parent translate +10 x; child scale 2. COLLADA column order: parent * child,
        // so the child's geometry is scaled first, then translated by the parent.
        let dae = SIMPLE_DAE.replace(
            "<node id=\"N\" name=\"N\" type=\"NODE\">\n        <instance_geometry url=\"#tri\"/>\n      </node>",
            "<node id=\"P\" name=\"P\" type=\"NODE\">\n        <translate>10 0 0</translate>\n        <node id=\"C\" name=\"C\" type=\"NODE\">\n          <scale>2 2 2</scale>\n          <instance_geometry url=\"#tri\"/>\n        </node>\n      </node>",
        );
        assert_ne!(dae, SIMPLE_DAE, "fixture replacement must match");
        let mesh = read(dae.as_bytes()).unwrap();
        assert_eq!(mesh.triangles(), 1);
        assert!(approx(mesh.positions[0], [10.0, 0.0, 0.0]));
        assert!(approx(mesh.positions[1], [12.0, 0.0, 0.0]));
        assert!(approx(mesh.positions[2], [10.0, 2.0, 0.0]));
    }

    #[test]
    fn node_translate_then_rotate_follows_collada_document_order() {
        // <translate> then <rotate Z 90>: matrix = T * R (column), so the point is
        // rotated first (1,0,0)->(0,1,0) then translated to (10,1,0).
        let dae = SIMPLE_DAE.replace(
            "<instance_geometry url=\"#tri\"/>",
            "<translate>10 0 0</translate><rotate>0 0 1 90</rotate><instance_geometry url=\"#tri\"/>",
        );
        let mesh = read(dae.as_bytes()).unwrap();
        assert!(approx(mesh.positions[0], [10.0, 0.0, 0.0]));
        assert!(approx(mesh.positions[1], [10.0, 1.0, 0.0]));
        assert!(approx(mesh.positions[2], [9.0, 0.0, 0.0]));
    }

    #[test]
    fn parses_polylist_quad_with_offsets() {
        let dae = r##"<?xml version="1.0"?>
<COLLADA xmlns="http://www.collada.org/2005/11/COLLADASchema" version="1.4.1">
  <library_geometries>
    <geometry id="quad">
      <mesh>
        <source id="pos">
          <float_array id="pos-arr" count="12">0 0 0 1 0 0 1 1 0 0 1 0</float_array>
        </source>
        <source id="uv">
          <float_array id="uv-arr" count="8">0 0 1 0 1 1 0 1</float_array>
        </source>
        <vertices id="v"><input semantic="POSITION" source="#pos"/></vertices>
        <polylist count="1">
          <input semantic="VERTEX" source="#v" offset="0"/>
          <input semantic="TEXCOORD" source="#uv" offset="1"/>
          <vcount>4</vcount>
          <p>0 0 1 0 2 0 3 0</p>
        </polylist>
      </mesh>
    </geometry>
  </library_geometries>
</COLLADA>"##;
        let mesh = read(dae.as_bytes()).unwrap();
        assert_eq!(mesh.triangles(), 2);
        // Quad (0,1,2,3) fan-triangulates to (0,1,2) and (0,2,3).
        assert!(approx(mesh.positions[2], [1.0, 1.0, 0.0]));
        assert!(approx(mesh.positions[3], [0.0, 0.0, 0.0]));
        assert!(approx(mesh.positions[4], [1.0, 1.0, 0.0]));
        assert!(approx(mesh.positions[5], [0.0, 1.0, 0.0]));
    }

    #[test]
    fn triangles_with_vertex_offset_and_stride() {
        let dae = r##"<COLLADA>
          <library_geometries>
            <geometry id="g">
              <mesh>
                <source id="p"><float_array id="pa">0 0 0 1 0 0 0 1 0</float_array></source>
                <vertices id="v"><input semantic="POSITION" source="#p"/></vertices>
                <triangles count="1">
                  <input semantic="NORMAL" source="#n" offset="0"/>
                  <input semantic="VERTEX" source="#v" offset="1"/>
                  <p>0 0 0 1 0 2</p>
                </triangles>
              </mesh>
            </geometry>
          </library_geometries>
        </COLLADA>"##;
        let mesh = read(dae.as_bytes()).unwrap();
        assert_eq!(mesh.triangles(), 1);
        assert!(approx(mesh.positions[2], [0.0, 1.0, 0.0]));
    }

    #[test]
    fn falls_back_to_all_geometries_without_visual_scene() {
        let dae = SIMPLE_DAE
            .split("<library_visual_scenes>")
            .next()
            .unwrap()
            .to_string()
            + "</COLLADA>";
        let mesh = read(dae.as_bytes()).unwrap();
        assert_eq!(mesh.triangles(), 1);
        assert!(approx(mesh.positions[1], [1.0, 0.0, 0.0]));
    }

    #[test]
    fn resolves_instance_node_from_library_nodes() {
        let dae = SIMPLE_DAE.replace(
            "<instance_geometry url=\"#tri\"/>",
            "<instance_node url=\"#Shared\"/>",
        );
        let dae = dae.replace(
            "<library_visual_scenes>",
            "<library_nodes><node id=\"Shared\" type=\"NODE\"><translate>0 7 0</translate><instance_geometry url=\"#tri\"/></node></library_nodes><library_visual_scenes>",
        );
        let mesh = read(dae.as_bytes()).unwrap();
        assert_eq!(mesh.triangles(), 1);
        assert!(approx(mesh.positions[0], [0.0, 7.0, 0.0]));
        assert!(approx(mesh.positions[2], [0.0, 8.0, 0.0]));
    }

    #[test]
    fn skips_out_of_range_indices() {
        let dae = SIMPLE_DAE
            .replace("<p>0 1 2</p>", "<p>0 1 9 0 1 2</p>")
            .replace("count=\"1\">\n          <input", "count=\"2\">\n          <input");
        let mesh = read(dae.as_bytes()).unwrap();
        assert_eq!(mesh.triangles(), 1);
    }

    #[test]
    fn accepts_cdata_and_prefixed_elements() {
        let dae = r##"<c:COLLADA xmlns:c="http://www.collada.org/2005/11/COLLADASchema">
          <c:library_geometries>
            <c:geometry id="g">
              <c:mesh>
                <c:source id="p"><c:float_array><![CDATA[0 0 0 2 0 0 0 2 0]]></c:float_array></c:source>
                <c:vertices id="v"><c:input semantic="POSITION" source="#p"/></c:vertices>
                <c:triangles><c:input semantic="VERTEX" source="#v" offset="0"/><c:p>0 1 2</c:p></c:triangles>
              </c:mesh>
            </c:geometry>
          </c:library_geometries>
        </c:COLLADA>"##;
        let mesh = read(dae.as_bytes()).unwrap();
        assert_eq!(mesh.triangles(), 1);
        assert!(approx(mesh.positions[1], [2.0, 0.0, 0.0]));
    }

    #[test]
    fn rejects_non_xml_and_truncated_documents() {
        assert!(read(b"").is_err());
        assert!(read(b"not xml at all").is_err());
        assert!(read(b"<COLLADA><library_geometries><geometry id=\"g\"><mesh>").is_err());
        assert!(read(b"<COLLADA></other>").is_err());
        assert!(read(b"<notcollada/>").is_err());
    }

    #[test]
    fn rejects_bad_numbers_and_bad_matrix() {
        let bad = SIMPLE_DAE.replace("0 0 0 1 0 0 0 1 0", "0 0 0 1 oops 0 0 1 0");
        assert!(read(bad.as_bytes()).is_err());

        let bad_matrix = SIMPLE_DAE.replace(
            "<instance_geometry url=\"#tri\"/>",
            "<matrix>1 0 0 0 1 0 0 0 1 0 0 0 1</matrix><instance_geometry url=\"#tri\"/>",
        );
        let err = read(bad_matrix.as_bytes()).unwrap_err();
        assert!(err.contains("matrix"), "{err}");
    }

    #[test]
    fn rejects_document_without_triangles() {
        let dae = SIMPLE_DAE.replace("<p>0 1 2</p>", "<p></p>");
        let err = read(dae.as_bytes()).unwrap_err();
        assert!(err.contains("no valid triangles"), "{err}");
    }
}
