//! Pure-Rust software renderer for mesh deliverables (Linux): 4-view blueprint
//! (PNG/PDF) and the rotating turntable GIF. No external tools: triangles are
//! rasterized into an `image` buffer with a Z-buffer and flat shading, and the
//! PDF embeds the blueprint as a JPEG XObject via `lopdf`.
//!
//! Geometry and layout mirror the macOS Swift renderer (`MeshRender.swift`):
//! FRONT (XY), SIDE (ZY), TOP (XZ) orthographic projections plus an isometric
//! shaded view, on a light blueprint sheet with a title block.

use super::Mesh;
use crate::engines::EngineError;
use lopdf::content::{Content, Operation};
use lopdf::{dictionary, Document, Object, Stream};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

type V3 = [f32; 3];

const BLUEPRINT_W: u32 = 1600;
const BLUEPRINT_H: u32 = 1200;
const TURNTABLE_SIZE: u32 = 480;
const TURNTABLE_FRAMES: usize = 36;
const ISO_YAW: f32 = 0.6;
const ISO_PITCH: f32 = 0.42;
const TURN_PITCH: f32 = 0.38;

fn check_cancel(cancel: &Arc<AtomicBool>) -> Result<(), EngineError> {
    if cancel.load(Ordering::Relaxed) {
        Err(EngineError::Cancelled)
    } else {
        Ok(())
    }
}

fn vsub(a: V3, b: V3) -> V3 {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn vcross(a: V3, b: V3) -> V3 {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn vdot(a: V3, b: V3) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn vnorm(a: V3) -> V3 {
    let l = vdot(a, a).sqrt();
    if l > 1e-9 {
        [a[0] / l, a[1] / l, a[2] / l]
    } else {
        [0.0, 0.0, 1.0]
    }
}

fn light_dir() -> V3 {
    vnorm([0.35, 0.55, 0.75])
}

/// Orthographic projections mirroring `projectOrtho` in MeshRender.swift:
/// axis 0 front (x, y, z), axis 1 side (-z, y, x), axis 2 top (x, -z, y).
fn project_ortho(p: V3, axis: u8) -> V3 {
    match axis {
        0 => [p[0], p[1], p[2]],
        1 => [-p[2], p[1], p[0]],
        _ => [p[0], -p[2], p[1]],
    }
}

fn rotate_iso(p: V3, yaw: f32, pitch: f32) -> V3 {
    let (sy, cy) = yaw.sin_cos();
    let x1 = p[0] * cy - p[2] * sy;
    let z1 = p[0] * sy + p[2] * cy;
    let (sp, cp) = pitch.sin_cos();
    let y2 = p[1] * cp - z1 * sp;
    let z2 = p[1] * sp + z1 * cp;
    [x1, y2, z2]
}

fn fill_rect(img: &mut image::RgbaImage, x0: i32, y0: i32, x1: i32, y1: i32, c: [u8; 4]) {
    let (w, h) = img.dimensions();
    let xa = x0.max(0).min(w as i32);
    let xb = x1.max(0).min(w as i32);
    let ya = y0.max(0).min(h as i32);
    let yb = y1.max(0).min(h as i32);
    for y in ya..yb {
        for x in xa..xb {
            img.put_pixel(x as u32, y as u32, image::Rgba(c));
        }
    }
}

fn stroke_rect(img: &mut image::RgbaImage, x0: i32, y0: i32, x1: i32, y1: i32, c: [u8; 4]) {
    fill_rect(img, x0, y0, x1, y0 + 1, c);
    fill_rect(img, x0, y1 - 1, x1, y1, c);
    fill_rect(img, x0, y0, x0 + 1, y1, c);
    fill_rect(img, x1 - 1, y0, x1, y1, c);
}

/// Minimal 5x7 bitmap font for view labels and the title block (ASCII only).
fn draw_text(img: &mut image::RgbaImage, mut x: i32, y: i32, text: &str, color: [u8; 4], scale: u32) {
    let (w, h) = (img.width() as i32, img.height() as i32);
    for ch in text.chars() {
        let glyph = glyph5x7(ch);
        for row in 0..7 {
            for col in 0..5 {
                if glyph[row * 5 + col] == b'#' {
                    let px = x + (col as i32) * scale as i32;
                    let py = y + (row as i32) * scale as i32;
                    if px >= 0 && py >= 0 && px < w && py < h {
                        fill_rect(img, px, py, px + scale as i32, py + scale as i32, color);
                    }
                }
            }
        }
        x += 6 * scale as i32;
    }
}

fn glyph5x7(c: char) -> [u8; 35] {
    // Each glyph: 7 rows x 5 cols, '#' = ink.
    match c {
        'A' => *b" ###  #   # ##### #   # #   #      ",
        'B' => *b"####  #   # ####  #   # ####       ",
        'C' => *b" #### #    #     #     # ####      ",
        'D' => *b"####  #   # #   # #   # ####       ",
        'E' => *b"##### #     ####  #     #####      ",
        'F' => *b"##### #     ####  #     #          ",
        'G' => *b" #### #     #  ## #   # ####       ",
        'H' => *b"#   # #   # ##### #   # #   #      ",
        'I' => *b"#####  #    #     #     #####      ",
        'J' => *b"....# ....# ....# ....# #..#  ##   ",
        'K' => *b"#   # #  #  # #   ## #  # #   #    ",
        'L' => *b"#     #     #     #     #     #####",
        'M' => *b"#   # ## ## # # # #   # #   #      ",
        'N' => *b"#   # ##  # # # # #  ## #   #      ",
        'O' => *b" ###  #   # #   # #   #  ###       ",
        'P' => *b"####  #   # ####  #     #          ",
        'Q' => *b" ###  #   # #   # #  #  ## # ####  ",
        'R' => *b"####  #   # ####  # #   #  # #     ",
        'S' => *b" #### #     ####      # ####       ",
        'T' => *b"#####  #    #     #     #          ",
        'U' => *b"#   # #   # #   # #   #  ###       ",
        'V' => *b"#   # #   # #   #  # #   # #       ",
        'W' => *b"#   # #   # # # # # # #  # # #     ",
        'X' => *b"#   #  # #   ###   # #  # #   #    ",
        'Y' => *b"#   #  # #   #     #     #         ",
        'Z' => *b"#####    #   ###   #    #####      ",
        '0' => *b" ###  #  ## # # # #  ##  ###       ",
        '1' => *b"  #   ##    #     #     #####      ",
        '2' => *b"####      #   ##  #     #####      ",
        '3' => *b"####      #   ##     # ####        ",
        '4' => *b"#   # #   # #####     #            ",
        '5' => *b"##### #     ####      # ####       ",
        '6' => *b" #### #     ####  #   #  ###       ",
        '7' => *b"#####     #    #     #             ",
        '8' => *b" ###  #   #  ###  #   #  ###       ",
        '9' => *b" ###  #   #  ####     # ####       ",
        '(' => *b"    #   #     #     #     #   #    ",
        ')' => *b"#     #       #     #       #      ",
        '/' => *b"    #    #    #   #   #  #    #    ",
        '.' => *b"                      #    ##      ",
        ':' => *b"     #        #                    ",
        '-' => *b"          #####                    ",
        '_' => *b"                    #####          ",
        '+' => *b"      #  #  #####  #  #            ",
        '·' | '•' => *b"      #    #  #     #              ",
        _ => *b"                 #                 ",
    }
}

struct ProjectedTri {
    pts: [V3; 3], // (screen-space pre-scale x, y), depth z
    shade: f32,
}

/// Software Z-buffered rasterizer. `project` maps a corner to (x, y, depth).
/// The frame is fitted (pad px) into the rect and clipped to it.
fn rasterize_cell(
    img: &mut image::RgbaImage,
    _mesh: &Mesh,
    rect: (i32, i32, u32, u32), // x, y, w, h
    title: &str,
    projected: &[ProjectedTri],
    iso_color: bool,
) {
    let (rx, ry, rw, rh) = rect;
    if rw == 0 || rh == 0 || projected.is_empty() {
        stroke_rect(img, rx, ry, rx + rw as i32, ry + rh as i32, [191, 196, 204, 255]);
        return;
    }
    let mut min_x = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    for tri in projected {
        for p in &tri.pts {
            min_x = min_x.min(p[0]);
            max_x = max_x.max(p[0]);
            min_y = min_y.min(p[1]);
            max_y = max_y.max(p[1]);
        }
    }
    let range_x = (max_x - min_x).max(1e-6);
    let range_y = (max_y - min_y).max(1e-6);
    let label_h = 16.0f32;
    let avail_w = (rw as f32 - 28.0).max(1.0);
    let avail_h = (rh as f32 - 28.0 - label_h).max(1.0);
    let scale = (avail_w / range_x).min(avail_h / range_y);
    let cx = (min_x + max_x) / 2.0;
    let cy = (min_y + max_y) / 2.0;
    let ox = rx as f32 + rw as f32 / 2.0;
    let oy = ry as f32 + rh as f32 / 2.0 - label_h / 2.0;
    let to_screen = |p: V3| -> (f32, f32, f32) {
        (ox + (p[0] - cx) * scale, oy + (p[1] - cy) * scale, p[2])
    };

    let x_lo = rx.max(0) as u32;
    let y_lo = ry.max(0) as u32;
    let x_hi = (rx + rw as i32).min(img.width() as i32).max(0) as u32;
    let y_hi = (ry + rh as i32).min(img.height() as i32).max(0) as u32;
    if x_hi <= x_lo || y_hi <= y_lo {
        return;
    }
    let cw = (x_hi - x_lo) as usize;
    let mut depth = vec![f32::NEG_INFINITY; cw * (y_hi - y_lo) as usize];
    let light = light_dir();
    let _ = light;

    for tri in projected {
        let (x0f, y0f, z0) = to_screen(tri.pts[0]);
        let (x1f, y1f, z1) = to_screen(tri.pts[1]);
        let (x2f, y2f, z2) = to_screen(tri.pts[2]);
        let area = (x1f - x0f) * (y2f - y0f) - (x2f - x0f) * (y1f - y0f);
        if area.abs() < 1e-7 {
            continue;
        }
        let inv = 1.0 / area;
        let min_px = x0f.min(x1f).min(x2f).floor().max(x_lo as f32) as i32;
        let max_px = x0f.max(x1f).max(x2f).ceil().min(x_hi as f32) as i32;
        let min_py = y0f.min(y1f).min(y2f).floor().max(y_lo as f32) as i32;
        let max_py = y0f.max(y1f).max(y2f).ceil().min(y_hi as f32) as i32;
        let shade = tri.shade.clamp(0.0, 1.0);
        let color: [u8; 4] = if iso_color {
            [
                (shade * 0.95 * 255.0) as u8,
                (shade * 0.97 * 255.0) as u8,
                (shade * 255.0) as u8,
                255,
            ]
        } else {
            let g = (shade * 255.0) as u8;
            [g, g, (shade * 0.98 * 255.0) as u8, 255]
        };
        for py in min_py..=max_py {
            let fy = py as f32 + 0.5;
            let row = (py - y_lo as i32) as usize;
            for px in min_px..=max_px {
                let fx = px as f32 + 0.5;
                let w0 = ((x1f - fx) * (y2f - fy) - (x2f - fx) * (y1f - fy)) * inv;
                if w0 < 0.0 { continue; }
                let w1 = ((x2f - fx) * (y0f - fy) - (x0f - fx) * (y2f - fy)) * inv;
                if w1 < 0.0 { continue; }
                let w2 = 1.0 - w0 - w1;
                if w2 < 0.0 { continue; }
                let z = w0 * z0 + w1 * z1 + w2 * z2;
                let col = (px - x_lo as i32) as usize;
                let idx = row * cw + col;
                if z > depth[idx] {
                    depth[idx] = z;
                    img.put_pixel(px as u32, py as u32, image::Rgba(color));
                }
            }
        }
    }

    // Silhouette edges (flat views only): dark stroke on triangle borders.
    if !iso_color {
        let edge = [13, 13, 20, 192];
        for tri in projected {
            let pts: Vec<(f32, f32)> = tri.pts.iter().map(|p| { let (sx, sy, _) = to_screen(*p); (sx, sy) }).collect();
            for k in 0..3 {
                let (ax, ay) = pts[k];
                let (bx, by) = pts[(k + 1) % 3];
                draw_line(img, ax, ay, bx, by, edge);
            }
        }
    }

    stroke_rect(img, rx, ry, rx + rw as i32, ry + rh as i32, [191, 196, 204, 255]);
    if !title.is_empty() {
        draw_text(img, rx + 10, ry + rh as i32 - 22, title, [64, 69, 77, 255], 2);
    }
}

fn draw_line(img: &mut image::RgbaImage, mut x0: f32, mut y0: f32, x1: f32, y1: f32, c: [u8; 4]) {
    let steps = ((x1 - x0).abs().max((y1 - y0).abs()).ceil() as i32).max(1);
    let dx = (x1 - x0) / steps as f32;
    let dy = (y1 - y0) / steps as f32;
    for _ in 0..=steps {
        let px = x0.round() as i32;
        let py = y0.round() as i32;
        if px >= 0 && py >= 0 && (px as u32) < img.width() && (py as u32) < img.height() {
            img.put_pixel(px as u32, py as u32, image::Rgba(c));
        }
        x0 += dx;
        y0 += dy;
    }
}

fn project_mesh(mesh: &Mesh, mode: u8) -> Vec<ProjectedTri> {
    // mode: 0 front, 1 side, 2 top, 3 iso
    let light = light_dir();
    let n = mesh.triangles();
    let mut out = Vec::with_capacity(n);
    for t in 0..n {
        let a = mesh.positions[t * 3];
        let b = mesh.positions[t * 3 + 1];
        let c = mesh.positions[t * 3 + 2];
        let normal = vnorm(vcross(vsub(b, a), vsub(c, a)));
        let shade = 0.28 + 0.72 * vdot(normal, light).abs();
        let pts = [a, b, c].map(|p| match mode {
            3 => rotate_iso(p, ISO_YAW, ISO_PITCH),
            m => project_ortho(p, m),
        });
        out.push(ProjectedTri { pts, shade });
    }
    out
}

fn render_blueprint_image(mesh: &Mesh, label: &str) -> image::RgbaImage {
    let mut img = image::RgbaImage::new(BLUEPRINT_W, BLUEPRINT_H);
    fill_rect(&mut img, 0, 0, BLUEPRINT_W as i32, BLUEPRINT_H as i32, [249, 249, 247, 255]);
    let margin: i32 = 24;
    let title_h: i32 = 62;
    let grid_top = BLUEPRINT_H as i32 - margin - title_h;
    let cell_w = ((BLUEPRINT_W as i32 - margin * 2) / 2) as u32;
    let cell_h = (grid_top / 2) as u32;
    let c0 = (margin, margin + cell_h as i32, cell_w, cell_h);
    let c1 = (margin + cell_w as i32, margin + cell_h as i32, cell_w, cell_h);
    let c2 = (margin, margin, cell_w, cell_h);
    let c3 = (margin + cell_w as i32, margin, cell_w, cell_h);
    rasterize_cell(&mut img, mesh, c0, "FRONT VIEW (XY)", &project_mesh(mesh, 0), false);
    rasterize_cell(&mut img, mesh, c1, "SIDE VIEW (ZY)", &project_mesh(mesh, 1), false);
    rasterize_cell(&mut img, mesh, c2, "TOP VIEW (XZ)", &project_mesh(mesh, 2), false);
    rasterize_cell(&mut img, mesh, c3, "3D ISOMETRIC (SHADED)", &project_mesh(mesh, 3), true);

    let bx0 = margin;
    let by1 = margin + title_h - 10;
    let by0 = by1 - (title_h - 10);
    stroke_rect(&mut img, bx0, by0, BLUEPRINT_W as i32 - margin, by1, [191, 196, 204, 255]);
    let name: String = label.chars().take(80).collect();
    draw_text(&mut img, bx0 + 12, by1 - 34, &name, [20, 20, 26, 255], 2);
    let info = format!("MESH  ·  triangles {}  ·  corners {}", mesh.triangles(), mesh.positions.len());
    draw_text(&mut img, bx0 + 12, by0 + 8, &info, [77, 82, 92, 255], 2);
    img
}

fn render_frame_iso(mesh: &Mesh, size: u32, yaw: f32) -> image::RgbaImage {
    let mut img = image::RgbaImage::new(size, size);
    fill_rect(&mut img, 0, 0, size as i32, size as i32, [249, 249, 247, 255]);
    let light = light_dir();
    let n = mesh.triangles();
    let mut projected: Vec<ProjectedTri> = Vec::with_capacity(n);
    for t in 0..n {
        let a = mesh.positions[t * 3];
        let b = mesh.positions[t * 3 + 1];
        let c = mesh.positions[t * 3 + 2];
        let normal = vnorm(vcross(vsub(b, a), vsub(c, a)));
        let shade = 0.18 + 0.82 * vdot(normal, light).abs();
        projected.push(ProjectedTri {
            pts: [rotate_iso(a, yaw, TURN_PITCH), rotate_iso(b, yaw, TURN_PITCH), rotate_iso(c, yaw, TURN_PITCH)],
            shade,
        });
    }
    rasterize_cell(&mut img, mesh, (10, 10, size - 20, size - 20), "", &projected, true);
    img
}

fn write_new_file(out: &Path, bytes: &[u8]) -> Result<(), EngineError> {
    if out.symlink_metadata().is_ok() {
        return Err(EngineError::ConversionFailed(format!(
            "Refusing to overwrite existing output: {}",
            out.display()
        )));
    }
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(out)
        .map_err(EngineError::Io)?;
    f.write_all(bytes).map_err(EngineError::Io)?;
    f.sync_all().map_err(EngineError::Io)?;
    Ok(())
}

pub fn blueprint_png_impl(
    mesh: &Mesh,
    out: &Path,
    cancel: &Arc<AtomicBool>,
    label: &str,
) -> Result<(), EngineError> {
    check_cancel(cancel)?;
    if mesh.triangles() == 0 {
        return Err(EngineError::ConversionFailed(
            "Mesh contains no triangles to render".to_string(),
        ));
    }
    let img = render_blueprint_image(mesh, label);
    let mut buf: Vec<u8> = Vec::new();
    {
        use image::ImageEncoder;
        image::codecs::png::PngEncoder::new(&mut buf)
            .write_image(img.as_raw(), img.width(), img.height(), image::ExtendedColorType::Rgba8)
            .map_err(|e| EngineError::ConversionFailed(format!("PNG encode failed: {e}")))?;
    }
    check_cancel(cancel)?;
    write_new_file(out, &buf)
}


pub fn blueprint_pdf_impl(
    mesh: &Mesh,
    out: &Path,
    cancel: &Arc<AtomicBool>,
    label: &str,
) -> Result<(), EngineError> {
    check_cancel(cancel)?;
    if mesh.triangles() == 0 {
        return Err(EngineError::ConversionFailed(
            "Mesh contains no triangles to render".to_string(),
        ));
    }
    let img = render_blueprint_image(mesh, label);
    // Flatten to RGB and JPEG-encode for the PDF image XObject.
    let rgb = image::DynamicImage::ImageRgba8(img).to_rgb8();
    let (w, h) = rgb.dimensions();
    let mut jpeg_bytes: Vec<u8> = Vec::new();
    {
        rgb.write_with_encoder(image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg_bytes, 90))
            .map_err(|e| EngineError::ConversionFailed(format!("JPEG encode failed: {e}")))?;
    }
    check_cancel(cancel)?;

    // A4 landscape: 842 x 595 pt.
    const PW: f32 = 842.0;
    const PH: f32 = 595.0;
    const MARGIN: f32 = 24.0;
    let avail_w = PW - 2.0 * MARGIN;
    let avail_h = PH - 2.0 * MARGIN;
    let scale = (avail_w / w as f32).min(avail_h / h as f32);
    let draw_w = w as f32 * scale;
    let draw_h = h as f32 * scale;
    let x = (PW - draw_w) / 2.0;
    let y = (PH - draw_h) / 2.0;

    let mut doc = Document::with_version("1.4");
    let pages_id = doc.new_object_id();
    let img_stream = Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Image",
            "Width" => i64::from(w),
            "Height" => i64::from(h),
            "ColorSpace" => "DeviceRGB",
            "BitsPerComponent" => 8i64,
            "Filter" => "DCTDecode",
        },
        jpeg_bytes,
    );
    let img_id = doc.add_object(img_stream);
    let content = Content {
        operations: vec![
            Operation::new("q", vec![]),
            Operation::new(
                "cm",
                vec![
                    draw_w.into(),
                    0.0.into(),
                    0.0.into(),
                    draw_h.into(),
                    x.into(),
                    y.into(),
                ],
            ),
            Operation::new("Do", vec![Object::Name(b"Im1".to_vec())]),
            Operation::new("Q", vec![]),
        ],
    };
    let content_bytes = content
        .encode()
        .map_err(|e| EngineError::ConversionFailed(format!("PDF content encode: {e}")))?;
    let content_id = doc.add_object(Stream::new(dictionary! {}, content_bytes));
    let resources_id = doc.add_object(dictionary! {
        "XObject" => dictionary! {
            "Im1" => img_id,
        },
    });
    let page_id = doc.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "MediaBox" => vec![Object::Integer(0), Object::Integer(0), Object::Integer(PW as i64), Object::Integer(PH as i64)],
        "Resources" => resources_id,
        "Contents" => content_id,
    });
    let kids: Vec<Object> = vec![Object::Reference(page_id)];
    doc.objects.insert(
        pages_id,
        Object::Dictionary(dictionary! {
            "Type" => "Pages",
            "Kids" => kids,
            "Count" => 1i64,
        }),
    );
    let catalog_id = doc.add_object(dictionary! {
        "Type" => "Catalog",
        "Pages" => pages_id,
    });
    doc.trailer.set("Root", catalog_id);
    let mut out_bytes: Vec<u8> = Vec::new();
    doc.save_to(&mut out_bytes)
        .map_err(|e| EngineError::ConversionFailed(format!("PDF write failed: {e}")))?;
    check_cancel(cancel)?;
    if out_bytes.len() < 5 || &out_bytes[..5] != b"%PDF-" {
        return Err(EngineError::ConversionFailed(
            "Blueprint PDF failed verification: invalid output".to_string(),
        ));
    }
    write_new_file(out, &out_bytes)
}

pub fn turntable_gif_impl(
    mesh: &Mesh,
    out: &Path,
    cancel: &Arc<AtomicBool>,
) -> Result<(), EngineError> {
    check_cancel(cancel)?;
    if mesh.triangles() == 0 {
        return Err(EngineError::ConversionFailed(
            "Mesh contains no triangles to render".to_string(),
        ));
    }
    if out.symlink_metadata().is_ok() {
        return Err(EngineError::ConversionFailed(format!(
            "Refusing to overwrite existing output: {}",
            out.display()
        )));
    }
    let mut frames: Vec<Vec<u8>> = Vec::with_capacity(TURNTABLE_FRAMES);
    for i in 0..TURNTABLE_FRAMES {
        check_cancel(cancel)?;
        let yaw = (i as f32) * 2.0 * std::f32::consts::PI / TURNTABLE_FRAMES as f32;
        let frame = render_frame_iso(mesh, TURNTABLE_SIZE, yaw);
        let mut buf: Vec<u8> = Vec::new();
        {
            use image::ImageEncoder;
            image::codecs::png::PngEncoder::new(&mut buf)
                .write_image(frame.as_raw(), frame.width(), frame.height(), image::ExtendedColorType::Rgba8)
                .map_err(|e| EngineError::ConversionFailed(format!("frame encode failed: {e}")))?;
        }
        frames.push(buf);
    }
    // Encode animated GIF from the rendered frames (decoded back through image
    // so the encoder receives consistent RGBA frames).
    let mut gif_bytes: Vec<u8> = Vec::new();
    {
        let mut encoder = image::codecs::gif::GifEncoder::new_with_speed(&mut gif_bytes, 10);
        encoder
            .set_repeat(image::codecs::gif::Repeat::Infinite)
            .map_err(|e| EngineError::ConversionFailed(format!("GIF setup failed: {e}")))?;
        for png in &frames {
            let img = image::load_from_memory(png)
                .map_err(|e| EngineError::ConversionFailed(format!("frame decode failed: {e}")))?;
            let frame = image::Frame::from_parts(
                img.to_rgba8(),
                0,
                0,
                image::Delay::from_numer_denom_ms(100, 1),
            );
            encoder
                .encode_frame(frame)
                .map_err(|e| EngineError::ConversionFailed(format!("GIF encode failed: {e}")))?;
        }
    }
    check_cancel(cancel)?;
    if gif_bytes.len() < 6 || &gif_bytes[..6] != b"GIF89a" {
        return Err(EngineError::ConversionFailed(
            "Turntable GIF failed verification: invalid output".to_string(),
        ));
    }
    write_new_file(out, &gif_bytes)
}
