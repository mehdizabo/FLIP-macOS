import Foundation
import CoreGraphics
import CoreText
import ImageIO
import UniformTypeIdentifiers

/// Triangle soup decoded from the binary buffer shared with the Rust side:
/// magic "FLIPMESH" (8 bytes) + u32 LE triangle count + count * 9 f32 LE (xyz per corner).
struct MeshData {
    var positions: [Float]
    var triangles: Int
    var name: String
}

struct MeshRenderError: LocalizedError {
    let message: String
    init(_ message: String) { self.message = message }
    var errorDescription: String? { message }
}

private let meshBufferMagic: [UInt8] = Array("FLIPMESH".utf8)
private let meshMaxTriangles = 20_000_000

func loadMeshBuffer(_ path: String, displayName: String? = nil) throws -> MeshData {
    let data: Data
    do {
        data = try Data(contentsOf: URL(fileURLWithPath: path))
    } catch {
        throw MeshRenderError("cannot read mesh buffer: \(error.localizedDescription)")
    }
    guard data.count >= 12 else {
        throw MeshRenderError("mesh buffer is too small (\(data.count) bytes)")
    }
    let magic = [UInt8](data.prefix(8))
    guard magic == meshBufferMagic else {
        throw MeshRenderError("mesh buffer has an invalid magic header")
    }
    let countBits: UInt32 = data.withUnsafeBytes { raw in
        UInt32(littleEndian: raw.loadUnaligned(fromByteOffset: 8, as: UInt32.self))
    }
    let triangleCount = Int(countBits)
    guard triangleCount > 0 else {
        throw MeshRenderError("mesh buffer contains no triangles")
    }
    guard triangleCount <= meshMaxTriangles else {
        throw MeshRenderError("mesh buffer has \(triangleCount) triangles, over the \(meshMaxTriangles) limit")
    }
    let floatCount = triangleCount * 9
    let needed = 12 + floatCount * 4
    guard data.count >= needed else {
        throw MeshRenderError("mesh buffer is truncated: expected \(needed) bytes, got \(data.count)")
    }
    var positions = [Float](repeating: 0, count: floatCount)
    data.withUnsafeBytes { raw in
        positions.withUnsafeMutableBufferPointer { dst in
            for i in 0..<floatCount {
                let bits = raw.loadUnaligned(fromByteOffset: 12 + i * 4, as: UInt32.self)
                dst[i] = Float(bitPattern: UInt32(littleEndian: bits))
            }
        }
    }
    let fallback = (path as NSString).lastPathComponent
    let name = displayName.flatMap { $0.isEmpty ? nil : $0 } ?? fallback
    return MeshData(positions: positions, triangles: triangleCount, name: name)
}

struct V3 { var x: Float; var y: Float; var z: Float }

func vsub(_ a: V3, _ b: V3) -> V3 { V3(x: a.x - b.x, y: a.y - b.y, z: a.z - b.z) }
func vcross(_ a: V3, _ b: V3) -> V3 {
    V3(x: a.y * b.z - a.z * b.y, y: a.z * b.x - a.x * b.z, z: a.x * b.y - a.y * b.x)
}
func vdot(_ a: V3, _ b: V3) -> Float { a.x * b.x + a.y * b.y + a.z * b.z }
func vlen(_ a: V3) -> Float { sqrt(vdot(a, a)) }
func vnorm(_ a: V3) -> V3 {
    let l = vlen(a)
    return l > 1e-9 ? V3(x: a.x / l, y: a.y / l, z: a.z / l) : V3(x: 0, y: 0, z: 1)
}

struct Projected {
    var pts: [(x: Float, y: Float)]      // 3 corners
    var depth: Float
    var shade: Float
}

func projectOrtho(_ p: V3, axis: Int) -> (Float, Float, Float) {
    switch axis {
    case 0: return (p.x, p.y, p.z)          // front (XY), looking along -Z
    case 1: return (-p.z, p.y, p.x)         // side (ZY)
    default: return (p.x, -p.z, p.y)        // top (XZ)
    }
}

func rotateIso(_ p: V3, yaw: Float, pitch: Float) -> V3 {
    let cy = cos(yaw), sy = sin(yaw)
    let x1 = p.x * cy - p.z * sy
    let z1 = p.x * sy + p.z * cy
    let cp = cos(pitch), sp = sin(pitch)
    let y2 = p.y * cp - z1 * sp
    let z2 = p.y * sp + z1 * cp
    return V3(x: x1, y: y2, z: z2)
}

func meshColorSpace() -> CGColorSpace {
    CGColorSpace(name: CGColorSpace.sRGB) ?? CGColorSpaceCreateDeviceRGB()
}

func rasterIso(mesh: MeshData, pixelW: Int, pixelH: Int, yaw: Float, pitch: Float) -> CGImage? {
    let triCount = mesh.triangles
    guard triCount > 0, pixelW > 0, pixelH > 0 else { return nil }
    let pos = mesh.positions
    guard pos.count >= triCount * 9 else { return nil }
    let light = vnorm(V3(x: 0.35, y: 0.55, z: 0.75))

    var rotated = [V3](repeating: V3(x: 0, y: 0, z: 0), count: pos.count / 3)
    var minX = Float.greatestFiniteMagnitude, maxX = -Float.greatestFiniteMagnitude
    var minY = Float.greatestFiniteMagnitude, maxY = -Float.greatestFiniteMagnitude
    for i in 0..<rotated.count {
        let r = rotateIso(V3(x: pos[i * 3], y: pos[i * 3 + 1], z: pos[i * 3 + 2]), yaw: yaw, pitch: pitch)
        rotated[i] = r
        minX = min(minX, r.x); maxX = max(maxX, r.x)
        minY = min(minY, r.y); maxY = max(maxY, r.y)
    }
    let w = max(maxX - minX, 1e-6), h = max(maxY - minY, 1e-6)
    let pad: Float = 14
    let scale = min((Float(pixelW) - pad * 2) / w, (Float(pixelH) - pad * 2) / h)
    let cx = (minX + maxX) / 2, cy = (minY + maxY) / 2
    let halfW = Float(pixelW) / 2, halfH = Float(pixelH) / 2

    var color = [UInt8](repeating: 0, count: pixelW * pixelH * 4)
    var depth = [Float](repeating: -Float.greatestFiniteMagnitude, count: pixelW * pixelH)

    for t in 0..<triCount {
        let b = t * 9
        let i0 = b / 3
        let v0 = rotated[i0], v1 = rotated[i0 + 1], v2 = rotated[i0 + 2]
        let n = vnorm(vcross(vsub(v1, v0), vsub(v2, v0)))
        let intensity = 0.18 + 0.82 * abs(vdot(n, light))
        let x0 = (v0.x - cx) * scale + halfW, y0 = (v0.y - cy) * scale + halfH
        let x1 = (v1.x - cx) * scale + halfW, y1 = (v1.y - cy) * scale + halfH
        let x2 = (v2.x - cx) * scale + halfW, y2 = (v2.y - cy) * scale + halfH
        let area = (x1 - x0) * (y2 - y0) - (x2 - x0) * (y1 - y0)
        if abs(area) < 1e-7 { continue }
        let inv = 1 / area
        let minPX = max(0, Int(floor(min(x0, x1, x2))))
        let maxPX = min(pixelW - 1, Int(ceil(max(x0, x1, x2))))
        let minPY = max(0, Int(floor(min(y0, y1, y2))))
        let maxPY = min(pixelH - 1, Int(ceil(max(y0, y1, y2))))
        if minPX > maxPX || minPY > maxPY { continue }
        let r = UInt8(min(1, intensity * 0.95) * 255)
        let g = UInt8(min(1, intensity * 0.97) * 255)
        let bl = UInt8(min(1, intensity) * 255)
        for py in minPY...maxPY {
            let fy = Float(py) + 0.5
            let rowBase = (pixelH - 1 - py) * pixelW
            for px in minPX...maxPX {
                let fx = Float(px) + 0.5
                let w0 = ((x1 - fx) * (y2 - fy) - (x2 - fx) * (y1 - fy)) * inv
                if w0 < 0 { continue }
                let w1 = ((x2 - fx) * (y0 - fy) - (x0 - fx) * (y2 - fy)) * inv
                if w1 < 0 { continue }
                let w2 = 1 - w0 - w1
                if w2 < 0 { continue }
                let z = w0 * v0.z + w1 * v1.z + w2 * v2.z
                let idx = rowBase + px
                if z > depth[idx] {
                    depth[idx] = z
                    let o = idx * 4
                    color[o] = r; color[o + 1] = g; color[o + 2] = bl; color[o + 3] = 255
                }
            }
        }
    }
    guard let provider = CGDataProvider(data: Data(color) as CFData) else { return nil }
    return CGImage(
        width: pixelW, height: pixelH, bitsPerComponent: 8, bitsPerPixel: 32,
        bytesPerRow: pixelW * 4, space: meshColorSpace(),
        bitmapInfo: CGBitmapInfo(rawValue: CGImageAlphaInfo.premultipliedLast.rawValue),
        provider: provider, decode: nil, shouldInterpolate: true, intent: .defaultIntent
    )
}

func drawCell(_ ctx: CGContext, rect: CGRect, mesh: MeshData, title: String,
              projector: (V3) -> (Float, Float, Float), iso: Bool, yaw: Float, pitch: Float) {
    let triCount = mesh.triangles
    guard triCount > 0 else { return }
    if iso {
        let w = Int(rect.width), h = Int(rect.height)
        if let img = rasterIso(mesh: mesh, pixelW: w, pixelH: h, yaw: yaw, pitch: pitch) {
            ctx.saveGState()
            ctx.clip(to: rect)
            ctx.draw(img, in: rect)
            ctx.restoreGState()
        }
        ctx.setStrokeColor(CGColor(red: 0.75, green: 0.77, blue: 0.8, alpha: 1))
        ctx.setLineWidth(1)
        ctx.stroke(rect)
        if !title.isEmpty {
            drawText(ctx, title, x: rect.minX + 10, y: rect.maxY - 16, size: 10,
                     color: CGColor(red: 0.25, green: 0.27, blue: 0.3, alpha: 1))
        }
        return
    }
    let pos = mesh.positions
    guard pos.count >= triCount * 9 else { return }
    var proj = [Projected]()
    proj.reserveCapacity(triCount)
    var minX = Float.greatestFiniteMagnitude, maxX = -Float.greatestFiniteMagnitude
    var minY = Float.greatestFiniteMagnitude, maxY = -Float.greatestFiniteMagnitude
    let light = vnorm(V3(x: 0.35, y: 0.55, z: 0.75))

    for t in 0..<triCount {
        let b = t * 9
        let a0 = V3(x: pos[b], y: pos[b + 1], z: pos[b + 2])
        let a1 = V3(x: pos[b + 3], y: pos[b + 4], z: pos[b + 5])
        let a2 = V3(x: pos[b + 6], y: pos[b + 7], z: pos[b + 8])
        let p0 = projector(a0), p1 = projector(a1), p2 = projector(a2)
        let depth = (p0.2 + p1.2 + p2.2) / 3
        var shade: Float = 0.92
        let n = vnorm(vcross(vsub(a1, a0), vsub(a2, a0)))
        shade = 0.28 + 0.72 * abs(vdot(n, light))
        for p in [p0, p1, p2] {
            minX = min(minX, p.0); maxX = max(maxX, p.0)
            minY = min(minY, p.1); maxY = max(maxY, p.1)
        }
        proj.append(Projected(pts: [(p0.0, p0.1), (p1.0, p1.1), (p2.0, p2.1)], depth: depth, shade: shade))
    }
    let w = max(maxX - minX, 1e-6), h = max(maxY - minY, 1e-6)
    let pad: CGFloat = 18
    let availW = rect.width - pad * 2
    let availH = rect.height - pad * 2 - 16
    let scale = min(availW / CGFloat(w), availH / CGFloat(h))
    let cx = (minX + maxX) / 2, cy = (minY + maxY) / 2
    let ox = rect.midX, oy = rect.midY - 8

    func screen(_ p: (x: Float, y: Float)) -> CGPoint {
        CGPoint(
            x: ox + CGFloat(p.x - cx) * scale,
            y: oy + CGFloat(p.y - cy) * scale
        )
    }

    proj.sort { $0.depth < $1.depth }

    ctx.saveGState()
    ctx.clip(to: rect)
    ctx.setLineJoin(.round)
    for tri in proj {
        let p0 = screen(tri.pts[0]), p1 = screen(tri.pts[1]), p2 = screen(tri.pts[2])
        let g = CGFloat(tri.shade)
        ctx.setFillColor(CGColor(red: g, green: g, blue: g * 0.98, alpha: 1))
        ctx.beginPath()
        ctx.move(to: p0); ctx.addLine(to: p1); ctx.addLine(to: p2); ctx.closePath()
        ctx.fillPath()
        ctx.setStrokeColor(CGColor(red: 0.05, green: 0.05, blue: 0.08, alpha: 0.75))
        ctx.setLineWidth(0.6)
        ctx.beginPath()
        ctx.move(to: p0); ctx.addLine(to: p1); ctx.addLine(to: p2); ctx.closePath()
        ctx.strokePath()
    }
    ctx.restoreGState()

    ctx.setStrokeColor(CGColor(red: 0.75, green: 0.77, blue: 0.8, alpha: 1))
    ctx.setLineWidth(1)
    ctx.stroke(rect)

    drawText(ctx, title, x: rect.minX + 10, y: rect.maxY - 16, size: 10,
             color: CGColor(red: 0.25, green: 0.27, blue: 0.3, alpha: 1))
}

func drawText(_ ctx: CGContext, _ s: String, x: CGFloat, y: CGFloat, size: CGFloat, color: CGColor) {
    let font = CTFontCreateWithName("Helvetica" as CFString, size, nil)
    let attrs: [NSAttributedString.Key: Any] = [
        NSAttributedString.Key(kCTFontAttributeName as String): font,
        NSAttributedString.Key(kCTForegroundColorAttributeName as String): color,
    ]
    let line = CTLineCreateWithAttributedString(NSAttributedString(string: s, attributes: attrs))
    ctx.textPosition = CGPoint(x: x, y: y)
    CTLineDraw(line, ctx)
}

func drawBlueprint(_ ctx: CGContext, width: CGFloat, height: CGFloat, mesh: MeshData) {
    ctx.setFillColor(CGColor(red: 0.975, green: 0.975, blue: 0.97, alpha: 1))
    ctx.fill(CGRect(x: 0, y: 0, width: width, height: height))

    let margin: CGFloat = 24
    let titleH: CGFloat = 62
    let gridTop = height - margin - titleH
    let cellW = (width - margin * 2) / 2
    let cellH = gridTop / 2

    let c0 = CGRect(x: margin, y: margin + cellH, width: cellW, height: cellH)
    let c1 = CGRect(x: margin + cellW, y: margin + cellH, width: cellW, height: cellH)
    let c2 = CGRect(x: margin, y: margin, width: cellW, height: cellH)
    let c3 = CGRect(x: margin + cellW, y: margin, width: cellW, height: cellH)

    let yaw: Float = 0.6
    let pitch: Float = 0.42
    drawCell(ctx, rect: c0, mesh: mesh, title: "FRONT VIEW (XY)",
             projector: { projectOrtho($0, axis: 0) }, iso: false, yaw: yaw, pitch: pitch)
    drawCell(ctx, rect: c1, mesh: mesh, title: "SIDE VIEW (ZY)",
             projector: { projectOrtho($0, axis: 1) }, iso: false, yaw: yaw, pitch: pitch)
    drawCell(ctx, rect: c2, mesh: mesh, title: "TOP VIEW (XZ)",
             projector: { projectOrtho($0, axis: 2) }, iso: false, yaw: yaw, pitch: pitch)
    drawCell(ctx, rect: c3, mesh: mesh, title: "3D ISOMETRIC (SHADED)",
             projector: { p in
                let r = rotateIso(p, yaw: yaw, pitch: pitch)
                return (r.x, r.y, r.z)
             }, iso: true, yaw: yaw, pitch: pitch)

    // Title block
    let block = CGRect(x: margin, y: margin - 8, width: width - margin * 2, height: titleH - 10)
    ctx.setStrokeColor(CGColor(red: 0.75, green: 0.77, blue: 0.8, alpha: 1))
    ctx.setLineWidth(1)
    ctx.stroke(block)
    drawText(ctx, mesh.name, x: block.minX + 12, y: block.maxY - 20, size: 13,
             color: CGColor(red: 0.08, green: 0.08, blue: 0.1, alpha: 1))
    let info = "MESH  ·  triangles \(mesh.triangles)  ·  corners \(mesh.positions.count / 3)"
    drawText(ctx, info, x: block.minX + 12, y: block.minY + 10, size: 10,
             color: CGColor(red: 0.3, green: 0.32, blue: 0.36, alpha: 1))
}

func renderBitmap(mesh: MeshData, width: Int, height: Int) throws -> CGContext {
    guard let ctx = CGContext(
        data: nil, width: width, height: height, bitsPerComponent: 8, bytesPerRow: 0,
        space: meshColorSpace(), bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue
    ) else {
        throw MeshRenderError("cannot allocate a \(width)x\(height) bitmap context")
    }
    ctx.setShouldAntialias(true)
    drawBlueprint(ctx, width: CGFloat(width), height: CGFloat(height), mesh: mesh)
    return ctx
}

func removeExistingFile(_ url: URL) {
    if FileManager.default.fileExists(atPath: url.path) {
        try? FileManager.default.removeItem(at: url)
    }
}

func savePNG(_ ctx: CGContext, to path: String) throws {
    guard let img = ctx.makeImage() else {
        throw MeshRenderError("cannot snapshot the blueprint bitmap")
    }
    let url = URL(fileURLWithPath: path)
    removeExistingFile(url)
    guard let dest = CGImageDestinationCreateWithURL(url as CFURL, UTType.png.identifier as CFString, 1, nil) else {
        throw MeshRenderError("cannot create PNG destination at \(path)")
    }
    CGImageDestinationAddImage(dest, img, nil)
    guard CGImageDestinationFinalize(dest) else {
        throw MeshRenderError("failed writing PNG to \(path)")
    }
}

func savePDF(mesh: MeshData, width: Int, height: Int, to path: String) throws {
    var box = CGRect(x: 0, y: 0, width: width, height: height)
    let url = URL(fileURLWithPath: path)
    removeExistingFile(url)
    guard let ctx = CGContext(url as CFURL, mediaBox: &box, nil) else {
        throw MeshRenderError("cannot create PDF context at \(path)")
    }
    ctx.beginPDFPage(nil)
    drawBlueprint(ctx, width: CGFloat(width), height: CGFloat(height), mesh: mesh)
    ctx.endPDFPage()
    ctx.closePDF()
}

func renderTurntableFrame(mesh: MeshData, size: Int, yaw: Float) throws -> CGImage {
    guard let ctx = CGContext(
        data: nil, width: size, height: size, bitsPerComponent: 8, bytesPerRow: 0,
        space: meshColorSpace(), bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue
    ) else {
        throw MeshRenderError("cannot allocate a \(size)x\(size) turntable frame")
    }
    ctx.setFillColor(CGColor(red: 0.975, green: 0.975, blue: 0.97, alpha: 1))
    ctx.fill(CGRect(x: 0, y: 0, width: size, height: size))
    let rect = CGRect(x: 10, y: 10, width: CGFloat(size) - 20, height: CGFloat(size) - 20)
    drawCell(ctx, rect: rect, mesh: mesh, title: "", projector: { p in
        let r = rotateIso(p, yaw: yaw, pitch: 0.38)
        return (r.x, r.y, r.z)
    }, iso: true, yaw: yaw, pitch: 0.38)
    guard let img = ctx.makeImage() else {
        throw MeshRenderError("cannot snapshot turntable frame")
    }
    return img
}

func saveGIF(mesh: MeshData, size: Int, frames: Int, to path: String) throws {
    let url = URL(fileURLWithPath: path)
    removeExistingFile(url)
    guard let dest = CGImageDestinationCreateWithURL(url as CFURL, UTType.gif.identifier as CFString, frames, nil) else {
        throw MeshRenderError("cannot create GIF destination at \(path)")
    }
    let global: [CFString: Any] = [kCGImagePropertyGIFDictionary: [kCGImagePropertyGIFLoopCount: 0]]
    CGImageDestinationSetProperties(dest, global as CFDictionary)
    for i in 0..<frames {
        let yaw = Float(i) / Float(frames) * Float.pi * 2
        let img = try renderTurntableFrame(mesh: mesh, size: size, yaw: yaw)
        let props: [CFString: Any] = [kCGImagePropertyGIFDictionary: [kCGImagePropertyGIFDelayTime: 0.08]]
        CGImageDestinationAddImage(dest, img, props as CFDictionary)
    }
    guard CGImageDestinationFinalize(dest) else {
        throw MeshRenderError("failed writing GIF to \(path)")
    }
}

// ---- Bridge entry points ----

enum MeshRender {
    static let blueprintSize = 1200
    static let turntableSize = 480
    static let turntableFrames = 24

    static func blueprint(bufferPath: String, outputPath: String, label: String? = nil) throws -> [String: Any] {
        let mesh = try loadMeshBuffer(bufferPath, displayName: label)
        let isPDF = outputPath.lowercased().hasSuffix(".pdf")
        if isPDF {
            try savePDF(mesh: mesh, width: blueprintSize, height: blueprintSize, to: outputPath)
        } else {
            let ctx = try renderBitmap(mesh: mesh, width: blueprintSize, height: blueprintSize)
            try savePNG(ctx, to: outputPath)
        }
        return [
            "ok": true,
            "format": isPDF ? "pdf" : "png",
            "width": blueprintSize,
            "height": blueprintSize,
            "triangles": mesh.triangles,
        ]
    }

    static func turntable(bufferPath: String, outputPath: String) throws -> [String: Any] {
        let mesh = try loadMeshBuffer(bufferPath)
        try saveGIF(mesh: mesh, size: turntableSize, frames: turntableFrames, to: outputPath)
        return [
            "ok": true,
            "frames": turntableFrames,
            "size": turntableSize,
            "triangles": mesh.triangles,
        ]
    }
}
