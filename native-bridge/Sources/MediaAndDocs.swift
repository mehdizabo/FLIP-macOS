import Foundation
import AppKit
import PDFKit
import Vision
import CoreML
import CoreImage
import Quartz
import AVFoundation
import AudioToolbox
import QuickLookThumbnailing
import UniformTypeIdentifiers
import ImageIO

enum MediaAndDocs {
    // MARK: - Thumbnail via QuickLookThumbnailing
    static func generateThumbnail(path: String, size: CGFloat) -> [String: Any] {
        let url = URL(fileURLWithPath: path)
        guard FileManager.default.fileExists(atPath: path) else {
            return ["ok": false, "error": "File does not exist"]
        }

        let semaphore = DispatchSemaphore(value: 0)
        var resultImage: NSImage?

        let request = QLThumbnailGenerator.Request(
            fileAt: url,
            size: CGSize(width: size, height: size),
            scale: 2.0,
            representationTypes: .all
        )

        QLThumbnailGenerator.shared.generateBestRepresentation(for: request) { rep, _ in
            if let rep = rep {
                resultImage = rep.nsImage
            }
            semaphore.signal()
        }

        _ = semaphore.wait(timeout: .now() + 1.5)
        let finalImage = resultImage ?? NSWorkspace.shared.icon(forFile: path)

        guard let tiff = finalImage.tiffRepresentation,
              let bitmap = NSBitmapImageRep(data: tiff),
              let pngData = bitmap.representation(using: .png, properties: [:]) else {
            return ["ok": false, "error": "Failed to encode thumbnail PNG"]
        }

        return [
            "ok": true,
            "pngBase64": pngData.base64EncodedString(),
            "width": Int(finalImage.size.width),
            "height": Int(finalImage.size.height)
        ]
    }

    private static let maxImagePixels: Int64 = 40_000_000
    private static let maxContainerBytes: Int = 256 * 1024 * 1024
    private static let maxHtmlInputBytes: Int = 20 * 1024 * 1024
    private static let maxSvgInputBytes: Int = 20 * 1024 * 1024

    private static func inspectImagePropertiesPreDecode(
        _ src: CGImageSource,
        path: String
    ) throws -> (orientation: UInt32, props: [CFString: Any]?) {
        let srcProps = CGImageSourceCopyPropertiesAtIndex(src, 0, nil) as? [CFString: Any]
        if let pw = (srcProps?[kCGImagePropertyPixelWidth] as? NSNumber)?.int64Value,
           let ph = (srcProps?[kCGImagePropertyPixelHeight] as? NSNumber)?.int64Value {
            if pw <= 0 || ph <= 0 {
                throw BridgeError.operationFailed("Image has invalid zero dimensions: \(path)")
            }
            let (pixels, overflow) = pw.multipliedReportingOverflow(by: ph)
            if overflow || pixels > maxImagePixels {
                throw BridgeError.operationFailed("Image exceeds 40 megapixel safety limit (\(pw)x\(ph))")
            }
        }
        let orientation = (srcProps?[kCGImagePropertyOrientation] as? NSNumber)?.uint32Value ?? 1
        return (orientation, srcProps)
    }

    // MARK: - Vision OCR
    private static func performRecognizeText(
        cgImage: CGImage,
        orientation: CGImagePropertyOrientation,
        level: VNRequestTextRecognitionLevel
    ) throws -> String {
        var recognizedLines: [String] = []
        var visionError: Error?

        let request = VNRecognizeTextRequest { req, err in
            if let err = err {
                visionError = err
                return
            }
            guard let observations = req.results as? [VNRecognizedTextObservation] else { return }
            for obs in observations {
                if let top = obs.topCandidates(1).first {
                    recognizedLines.append(top.string)
                }
            }
        }
        request.recognitionLevel = level
        request.usesLanguageCorrection = true
        if #available(macOS 13.0, *) {
            request.automaticallyDetectsLanguage = true
        }
        // In CLI / non-windowed helper processes, ANE/GPU compute stages can stall.
        // Force the CPU compute device cleanly via macOS 14+ ComputeStage APIs.
        if #available(macOS 14.0, *) {
            if let stageDevices = try? request.supportedComputeStageDevices {
                for (stage, devices) in stageDevices {
                    if let cpuDevice = devices.first(where: {
                        if case .cpu = $0 { return true }
                        return false
                    }) {
                        request.setComputeDevice(cpuDevice, for: stage)
                    }
                }
            }
        } else {
            request.usesCPUOnly = true
        }

        let handler = VNImageRequestHandler(cgImage: cgImage, orientation: orientation, options: [:])
        try handler.perform([request])
        if let err = visionError {
            throw err
        }
        return recognizedLines.joined(separator: "\n")
    }

    private static func upscale2xForOCR(_ cgImage: CGImage) -> CGImage? {
        let w = cgImage.width
        let h = cgImage.height
        guard w > 0 && h > 0 && max(w, h) <= 3200 else { return nil }
        let outW = w * 2
        let outH = h * 2
        let (pixels, overflow) = Int64(outW).multipliedReportingOverflow(by: Int64(outH))
        guard !overflow && pixels <= maxImagePixels else { return nil }
        guard let cs = CGColorSpace(name: CGColorSpace.sRGB),
              let ctx = CGContext(
                data: nil,
                width: outW,
                height: outH,
                bitsPerComponent: 8,
                bytesPerRow: 0,
                space: cs,
                bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue
              ) else {
            return nil
        }
        ctx.setFillColor(CGColor.white)
        ctx.fill(CGRect(x: 0, y: 0, width: outW, height: outH))
        ctx.interpolationQuality = .high
        ctx.draw(cgImage, in: CGRect(x: 0, y: 0, width: outW, height: outH))
        return ctx.makeImage()
    }

    static func recognizeText(
        cgImage: CGImage,
        orientation: CGImagePropertyOrientation = .up
    ) throws -> String {
        let accurateText = try performRecognizeText(cgImage: cgImage, orientation: orientation, level: .accurate)
        if !accurateText.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            return accurateText
        }
        // Vision .accurate can return 0 observations on smaller body text (e.g. 144 DPI full-page docs);
        // retry .accurate on a 2x white-backed upscale (no .fast hallucinations on geometric shapes).
        if let upscaled = upscale2xForOCR(cgImage) {
            return try performRecognizeText(cgImage: upscaled, orientation: orientation, level: .accurate)
        }
        return accurateText
    }

    /// One entry per whitespace-separated word, in Vision reading order, with the box converted to
    /// normalised top-left origin coordinates in the display (EXIF-oriented) image space.
    private static func wordBoxes(for candidate: VNRecognizedText) -> [[String: Any]] {
        let text = candidate.string
        var words: [[String: Any]] = []
        var index = text.startIndex
        while index < text.endIndex {
            while index < text.endIndex && text[index].isWhitespace {
                index = text.index(after: index)
            }
            guard index < text.endIndex else { break }
            let start = index
            while index < text.endIndex && !text[index].isWhitespace {
                index = text.index(after: index)
            }
            let wordRange = start..<index
            guard let observation = try? candidate.boundingBox(for: wordRange) else { continue }
            let box = observation.boundingBox
            // Vision's origin is bottom-left; the contract wants top-left.
            let y = 1.0 - (box.origin.y + box.size.height)
            words.append([
                "text": String(text[start..<index]),
                "box": [box.origin.x, y, box.size.width, box.size.height]
            ])
        }
        return words
    }

    private static func performRecognizeWordBoxes(
        cgImage: CGImage,
        orientation: CGImagePropertyOrientation,
        level: VNRequestTextRecognitionLevel,
        usesLanguageCorrection: Bool
    ) throws -> [[[String: Any]]] {
        var recognizedLines: [[[String: Any]]] = []
        var visionError: Error?

        let request = VNRecognizeTextRequest { req, err in
            if let err = err {
                visionError = err
                return
            }
            guard let observations = req.results as? [VNRecognizedTextObservation] else { return }
            for obs in observations {
                guard let top = obs.topCandidates(1).first else { continue }
                let words = wordBoxes(for: top)
                if !words.isEmpty {
                    recognizedLines.append(words)
                }
            }
        }
        request.recognitionLevel = level
        request.usesLanguageCorrection = usesLanguageCorrection
        if #available(macOS 13.0, *) {
            request.automaticallyDetectsLanguage = true
        }
        // In CLI / non-windowed helper processes, ANE/GPU compute stages can stall.
        // Force the CPU compute device cleanly via macOS 14+ ComputeStage APIs.
        if #available(macOS 14.0, *) {
            if let stageDevices = try? request.supportedComputeStageDevices {
                for (stage, devices) in stageDevices {
                    if let cpuDevice = devices.first(where: {
                        if case .cpu = $0 { return true }
                        return false
                    }) {
                        request.setComputeDevice(cpuDevice, for: stage)
                    }
                }
            }
        } else {
            request.usesCPUOnly = true
        }

        let handler = VNImageRequestHandler(cgImage: cgImage, orientation: orientation, options: [:])
        try handler.perform([request])
        if let err = visionError {
            throw err
        }
        return recognizedLines
    }

    private static func recognizeWordBoxes(
        cgImage: CGImage,
        orientation: CGImagePropertyOrientation
    ) throws -> [[[String: Any]]] {
        // Language correction rewrites codes ("0" -> "O"), which would make a redaction tool miss
        // an IBAN or a tax code: keep it off and take the recogniser's raw words.
        let accurateLines = try performRecognizeWordBoxes(
            cgImage: cgImage,
            orientation: orientation,
            level: .accurate,
            usesLanguageCorrection: false
        )
        let hasText = accurateLines.contains { line in
            line.contains { word in
                let text = word["text"] as? String ?? ""
                return !text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
            }
        }
        if hasText {
            return accurateLines
        }
        // Same retry as recognizeText: .accurate can return nothing on smaller body text.
        if let upscaled = upscale2xForOCR(cgImage) {
            return try performRecognizeWordBoxes(
                cgImage: upscaled,
                orientation: orientation,
                level: .accurate,
                usesLanguageCorrection: false
            )
        }
        return accurateLines
    }

    private static func sanitizeSVGForOfflineRasterization(_ svg: String) -> String {
        var out = svg
        let stripPatterns = [
            "<!DOCTYPE\\b[^>]*\\[[\\s\\S]*?\\]\\s*>",
            "<!DOCTYPE\\b[^>]*>",
            "<!ENTITY\\b[^>]*>",
            "<\\?xml-stylesheet\\b[\\s\\S]*?\\?>",
            "<script\\b[^>]*>[\\s\\S]*?</script>",
            "<script\\b[^>]*>",
            "<foreignObject\\b[^>]*>[\\s\\S]*?</foreignObject>",
            "<foreignObject\\b[^>]*>",
            "<iframe\\b[^>]*>[\\s\\S]*?</iframe>",
            "<iframe\\b[^>]*>",
            "<object\\b[^>]*>[\\s\\S]*?</object>",
            "<embed\\b[^>]*>"
        ]
        for pattern in stripPatterns {
            if let regex = try? NSRegularExpression(pattern: pattern, options: [.caseInsensitive]) {
                out = regex.stringByReplacingMatches(in: out, range: NSRange(out.startIndex..., in: out), withTemplate: "")
            }
        }

        // Preserve local SVG fragment refs (#id) and safe inline raster data:image/ URIs; block file://, http(s)://, and relative paths.
        let transparent1x1 = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNkYAAAAAYAAjCB0C8AAAAASUVORK5CYII="
        let safePrefix = "(?!\\s*(?:#|data:image/(?:png|jpe?g|gif|webp|bmp|tiff)\\b))"
        let refDoubleQuoted = "((?:\\bxlink:)?\\b(?:href|src|srcset|poster|data)\\s*=\\s*\")\(safePrefix)([^\"]*)(\")"
        let refSingleQuoted = "((?:\\bxlink:)?\\b(?:href|src|srcset|poster|data)\\s*=\\s*')\(safePrefix)([^']*)(')"
        let refUnquoted = "((?:\\bxlink:)?\\b(?:href|src|srcset|poster|data)\\s*=\\s*)(?!\"|'|\(safePrefix.dropFirst(3).dropLast(1)))([^\\s>]+)"
        for (idx, pattern) in [refDoubleQuoted, refSingleQuoted, refUnquoted].enumerated() {
            if let regex = try? NSRegularExpression(pattern: pattern, options: [.caseInsensitive]) {
                let template = idx == 2 ? "$1\"\(transparent1x1)\"" : "$1\(transparent1x1)$3"
                out = regex.stringByReplacingMatches(in: out, range: NSRange(out.startIndex..., in: out), withTemplate: template)
            }
        }

        if let cssImportRegex = try? NSRegularExpression(pattern: "@import\\b[^;<\\n]*[;\\n]?", options: [.caseInsensitive]) {
            out = cssImportRegex.stringByReplacingMatches(in: out, range: NSRange(out.startIndex..., in: out), withTemplate: "")
        }
        if let cssUrlRegex = try? NSRegularExpression(pattern: "url\\(\\s*(?![\"']?(?:#|data:image/(?:png|jpe?g|gif|webp|bmp|tiff)\\b))[^)]*\\)", options: [.caseInsensitive]) {
            out = cssUrlRegex.stringByReplacingMatches(in: out, range: NSRange(out.startIndex..., in: out), withTemplate: "url()")
        }
        return out
    }

    private static func loadSanitizedSVGData(path: String) throws -> Data {
        let url = URL(fileURLWithPath: path)
        if let attrs = try? FileManager.default.attributesOfItem(atPath: path) {
            if let ftype = attrs[.type] as? FileAttributeType, ftype == .typeSymbolicLink {
                throw BridgeError.operationFailed("Refusing symlinked SVG image: \(path)")
            }
            let size = (attrs[.size] as? NSNumber)?.intValue ?? 0
            if size <= 0 {
                throw BridgeError.operationFailed("SVG image is empty: \(path)")
            }
            if size > maxSvgInputBytes {
                throw BridgeError.operationFailed("SVG image exceeds 20 MiB safety limit")
            }
        }
        let rawData = try Data(contentsOf: url)
        if rawData.count > maxSvgInputBytes {
            throw BridgeError.operationFailed("SVG image exceeds 20 MiB safety limit")
        }
        let rawStr: String
        if let utf8 = String(data: rawData, encoding: .utf8) {
            rawStr = utf8
        } else if let latin1 = String(data: rawData, encoding: .isoLatin1) {
            rawStr = latin1
        } else {
            throw BridgeError.operationFailed("Could not decode SVG text encoding: \(path)")
        }
        let sanitized = sanitizeSVGForOfflineRasterization(rawStr)
        return Data(sanitized.utf8)
    }

    private static func rasterizeSVGToCGImage(path: String) throws -> CGImage {
        let sanitizedData = try loadSanitizedSVGData(path: path)
        if let nsImg = NSImage(data: sanitizedData), !nsImg.representations.isEmpty {
            let srcSize = nsImg.size
            let rawW = srcSize.width > 0 ? srcSize.width : 1024.0
            let rawH = srcSize.height > 0 ? srcSize.height : 1024.0
            let maxSide = max(rawW, rawH)
            let scale: CGFloat = maxSide < 1024.0 ? (1024.0 / maxSide) : 1.0
            var outW = max(1, Int((rawW * scale).rounded()))
            var outH = max(1, Int((rawH * scale).rounded()))
            let (pixels, overflow) = Int64(outW).multipliedReportingOverflow(by: Int64(outH))
            if overflow || pixels > maxImagePixels {
                let downScale = sqrt(Double(maxImagePixels) / (Double(outW) * Double(outH))) * 0.99
                outW = max(1, Int(floor(Double(outW) * downScale)))
                outH = max(1, Int(floor(Double(outH) * downScale)))
            }
            if let cs = CGColorSpace(name: CGColorSpace.sRGB),
               let ctx = CGContext(
                data: nil,
                width: outW,
                height: outH,
                bitsPerComponent: 8,
                bytesPerRow: 0,
                space: cs,
                bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue
               ) {
                let nsCtx = NSGraphicsContext(cgContext: ctx, flipped: false)
                NSGraphicsContext.saveGraphicsState()
                NSGraphicsContext.current = nsCtx
                nsImg.draw(
                    in: NSRect(x: 0, y: 0, width: outW, height: outH),
                    from: .zero,
                    operation: .copy,
                    fraction: 1.0
                )
                NSGraphicsContext.restoreGraphicsState()
                if let cgImg = ctx.makeImage() {
                    return cgImg
                }
            }
        }

        let tmpURL = FileManager.default.temporaryDirectory
            .appendingPathComponent("flip-svg-\(UUID().uuidString).svg")
        try sanitizedData.write(to: tmpURL, options: .atomic)
        defer { try? FileManager.default.removeItem(at: tmpURL) }

        let semaphore = DispatchSemaphore(value: 0)
        var qlImage: CGImage?
        let request = QLThumbnailGenerator.Request(
            fileAt: tmpURL,
            size: CGSize(width: 1024, height: 1024),
            scale: 1.0,
            representationTypes: .thumbnail
        )
        QLThumbnailGenerator.shared.generateBestRepresentation(for: request) { rep, _ in
            qlImage = rep?.cgImage
            semaphore.signal()
        }
        _ = semaphore.wait(timeout: .now() + 3.0)
        if let cgImg = qlImage {
            let (pixels, overflow) = Int64(cgImg.width).multipliedReportingOverflow(by: Int64(cgImg.height))
            if cgImg.width > 0 && cgImg.height > 0 && !overflow && pixels <= maxImagePixels {
                return cgImg
            }
        }

        throw BridgeError.operationFailed("Could not decode image: \(path)")
    }

    private static func decodeCGImageAndProps(path: String) throws -> (image: CGImage, orientation: UInt32, props: [CFString: Any]?) {
        let url = URL(fileURLWithPath: path)
        if let src = CGImageSourceCreateWithURL(url as CFURL, nil) {
            let (orientation, props) = try inspectImagePropertiesPreDecode(src, path: path)
            if let cgImg = CGImageSourceCreateImageAtIndex(src, 0, nil) {
                let (pixels, overflow) = Int64(cgImg.width).multipliedReportingOverflow(by: Int64(cgImg.height))
                if cgImg.width <= 0 || cgImg.height <= 0 || overflow || pixels > maxImagePixels {
                    throw BridgeError.operationFailed("Image exceeds 40 megapixel safety limit or has zero size")
                }
                return (cgImg, orientation, props)
            }
        }
        if url.pathExtension.lowercased() == "svg" {
            let cgImg = try rasterizeSVGToCGImage(path: path)
            return (cgImg, 1, nil)
        }
        throw BridgeError.operationFailed("Could not open or decode image: \(path)")
    }

    static func ocrImageFile(path: String, outTxtPath: String?) throws -> [String: Any] {
        let (decodedImg, rawOrientation, _) = try decodeCGImageAndProps(path: path)
        let isSvg = URL(fileURLWithPath: path).pathExtension.lowercased() == "svg"
        let cgImg = isSvg
            ? (normalizeOrientedImage(decodedImg, orientation: 1, flattenAlpha: true) ?? decodedImg)
            : decodedImg

        let cgOrientation = CGImagePropertyOrientation(rawValue: rawOrientation) ?? .up
        let text = try recognizeText(cgImage: cgImg, orientation: cgOrientation)
        let trimmed = text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else {
            throw BridgeError.operationFailed("Vision OCR found no readable text in image")
        }
        if let outTxtPath = outTxtPath {
            try Data(text.utf8).write(to: URL(fileURLWithPath: outTxtPath), options: .atomic)
        }
        return ["ok": true, "text": text, "characters": text.count]
    }

    static func ocrBoxes(path: String) throws -> [String: Any] {
        let (decodedImg, rawOrientation, _) = try decodeCGImageAndProps(path: path)
        let isSvg = URL(fileURLWithPath: path).pathExtension.lowercased() == "svg"
        let cgImg = isSvg
            ? (normalizeOrientedImage(decodedImg, orientation: 1, flattenAlpha: true) ?? decodedImg)
            : decodedImg

        let cgOrientation = CGImagePropertyOrientation(rawValue: rawOrientation) ?? .up
        let lines = try recognizeWordBoxes(cgImage: cgImg, orientation: cgOrientation)

        // The pipeline works on the stored pixels; the reported size is the upright one.
        let swapAxes = rawOrientation >= 5 && rawOrientation <= 8
        let width = swapAxes ? cgImg.height : cgImg.width
        let height = swapAxes ? cgImg.width : cgImg.height

        return [
            "ok": true,
            "width": width,
            "height": height,
            "lines": lines.map { ["words": $0] }
        ]
    }

    // MARK: - PDFKit + Vision OCR
    private static func renderPageToCGImage(_ page: PDFPage, dpi: CGFloat, box: PDFDisplayBox = .mediaBox) throws -> CGImage {
        let scale = dpi / 72.0
        let mediaBox = page.bounds(for: box)
        let transform = page.transform(for: box)
        let displayBox = mediaBox.applying(transform)

        let pixelWidth = (displayBox.width * scale).rounded()
        let pixelHeight = (displayBox.height * scale).rounded()
        // Bound the bitmap before converting dimensions to Int or allocating it.
        // Match the image engine's 40-megapixel ceiling.
        let maxPixels: CGFloat = 40_000_000
        guard pixelWidth.isFinite, pixelHeight.isFinite,
              pixelWidth > 0, pixelHeight > 0,
              pixelWidth <= maxPixels / pixelHeight else {
            throw BridgeError.operationFailed("PDF page raster exceeds the 40-megapixel limit or has invalid dimensions")
        }
        let width = Int(pixelWidth)
        let height = Int(pixelHeight)

        guard let colorSpace = CGColorSpace(name: CGColorSpace.sRGB),
              let ctx = CGContext(
                data: nil,
                width: width,
                height: height,
                bitsPerComponent: 8,
                bytesPerRow: 0,
                space: colorSpace,
                bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue
              ) else {
            throw BridgeError.operationFailed("Failed to allocate PDF page render context")
        }

        ctx.setFillColor(CGColor.white)
        ctx.fill(CGRect(x: 0, y: 0, width: width, height: height))
        ctx.scaleBy(x: scale, y: scale)
        ctx.translateBy(x: -displayBox.origin.x, y: -displayBox.origin.y)
        page.draw(with: box, to: ctx)

        guard let cgImage = ctx.makeImage() else {
            throw BridgeError.operationFailed("Failed to render PDF page to image")
        }
        return cgImage
    }

    static func renderPDFPages(pdfPath: String, outDir: String, format: String, dpi: CGFloat = 144.0) throws -> [String: Any] {
        guard let doc = PDFDocument(url: URL(fileURLWithPath: pdfPath)) else {
            throw BridgeError.operationFailed("Failed to open PDF: \(pdfPath)")
        }
        if doc.isLocked {
            throw BridgeError.operationFailed("PDF is password-protected or encrypted")
        }
        let pageCount = doc.pageCount
        guard pageCount > 0 else {
            throw BridgeError.operationFailed("PDF has 0 pages")
        }
        if pageCount > 200 {
            throw BridgeError.operationFailed("PDF exceeds 200-page safety limit (\(pageCount) pages)")
        }

        let fmtUpper = format.uppercased()
        let ext: String
        let utType: UTType
        switch fmtUpper {
        case "PNG": ext = "png"; utType = .png
        case "JPG", "JPEG": ext = "jpg"; utType = .jpeg
        case "TIFF", "TIF": ext = "tiff"; utType = .tiff
        case "HEIC": ext = "heic"; utType = .heic
        case "BMP": ext = "bmp"; utType = .bmp
        case "GIF": ext = "gif"; utType = .gif
        default:
            throw BridgeError.invalidArguments("Unsupported PDF render format: \(format)")
        }

        try FileManager.default.createDirectory(atPath: outDir, withIntermediateDirectories: true)
        var outputs: [String] = []

        for idx in 0..<pageCount {
            guard let page = doc.page(at: idx) else { continue }
            let cgImage = try renderPageToCGImage(page, dpi: dpi)

            let outPath = (outDir as NSString).appendingPathComponent(String(format: "page-%03d.%@", idx + 1, ext))
            let outURL = URL(fileURLWithPath: outPath)
            guard let dest = CGImageDestinationCreateWithURL(outURL as CFURL, utType.identifier as CFString, 1, nil) else {
                throw BridgeError.operationFailed("Failed to create image destination for \(outPath)")
            }
            let props: CFDictionary = (fmtUpper == "JPG" || fmtUpper == "JPEG" || fmtUpper == "HEIC")
                ? ([kCGImageDestinationLossyCompressionQuality: 0.92] as CFDictionary)
                : ([:] as CFDictionary)
            CGImageDestinationAddImage(dest, cgImage, props)
            if !CGImageDestinationFinalize(dest) {
                throw BridgeError.operationFailed("Failed to finalize image file \(outPath)")
            }
            outputs.append(outPath)
        }

        return ["ok": true, "outputs": outputs, "pages": pageCount]
    }

    static func extractPDFText(pdfPath: String, outTxtPath: String) throws -> [String: Any] {
        guard let doc = PDFDocument(url: URL(fileURLWithPath: pdfPath)) else {
            throw BridgeError.operationFailed("Failed to open PDF: \(pdfPath)")
        }
        if doc.isLocked {
            throw BridgeError.operationFailed("PDF is password-protected or encrypted")
        }
        let pageCount = doc.pageCount
        guard pageCount > 0 else {
            throw BridgeError.operationFailed("PDF has 0 pages")
        }
        if pageCount > 200 {
            throw BridgeError.operationFailed("PDF exceeds 200-page safety limit")
        }

        var parts: [String] = []
        var ocrPages = 0

        for idx in 0..<pageCount {
            guard let page = doc.page(at: idx) else { continue }
            let raw = (page.string ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
            if !raw.isEmpty {
                parts.append(raw)
            } else {
                // Scanned page -> Vision OCR fallback (with full rotation & MediaBox origin handling)
                if let cgImg = try? renderPageToCGImage(page, dpi: 200.0) {
                    let ocr = try recognizeText(cgImage: cgImg)
                    if !ocr.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                        parts.append(ocr)
                        ocrPages += 1
                    }
                }
            }
        }

        let combined = parts.joined(separator: "\n\n")
        guard !combined.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
            throw BridgeError.operationFailed("PDF contains no extractable text; Vision OCR found no readable text")
        }
        try Data(combined.utf8).write(to: URL(fileURLWithPath: outTxtPath), options: .atomic)
        return ["ok": true, "pages": pageCount, "ocrPages": ocrPages, "characters": combined.count]
    }

    static func imagesToPDF(outPdfPath: String, imagePaths: [String]) throws -> [String: Any] {
        guard !imagePaths.isEmpty && imagePaths.count <= 128 else {
            throw BridgeError.invalidArguments("Select between 1 and 128 images for PDF")
        }
        guard !FileManager.default.fileExists(atPath: outPdfPath),
              (try? FileManager.default.attributesOfItem(atPath: outPdfPath)) == nil else {
            throw BridgeError.operationFailed("Refusing to overwrite existing output PDF: \(outPdfPath)")
        }

        // Pass 1: Pre-decode dimension & format validation across all inputs before decoding pixels
        enum PreparedPDFImage {
            case cgSource(src: CGImageSource, path: String, orientation: UInt32)
            case svgPath(path: String)
        }
        var preparedSources: [PreparedPDFImage] = []
        preparedSources.reserveCapacity(imagePaths.count)
        for path in imagePaths {
            let url = URL(fileURLWithPath: path)
            if url.pathExtension.lowercased() == "svg" {
                let sanitizedData = try loadSanitizedSVGData(path: path)
                guard let nsImg = NSImage(data: sanitizedData), !nsImg.representations.isEmpty else {
                    throw BridgeError.operationFailed("Could not open SVG image for PDF: \(path)")
                }
                preparedSources.append(.svgPath(path: path))
            } else {
                guard let src = CGImageSourceCreateWithURL(url as CFURL, nil) else {
                    throw BridgeError.operationFailed("Could not open image for PDF: \(path)")
                }
                let (orientation, _) = try inspectImagePropertiesPreDecode(src, path: path)
                preparedSources.append(.cgSource(src: src, path: path, orientation: orientation))
            }
        }

        // A4 595 x 842 pt with 30 pt margins aspect-fit (matching FLIP-windows ImagePdf)
        let pdfData = NSMutableData()
        guard let consumer = CGDataConsumer(data: pdfData as CFMutableData) else {
            throw BridgeError.operationFailed("Failed to allocate PDF data consumer")
        }
        var mediaBox = CGRect(x: 0, y: 0, width: 595, height: 842)
        guard let pdfCtx = CGContext(consumer: consumer, mediaBox: &mediaBox, nil) else {
            throw BridgeError.operationFailed("Failed to create PDF CGContext")
        }

        let margin: CGFloat = 30
        let availW = mediaBox.width - 2 * margin
        let availH = mediaBox.height - 2 * margin

        // Pass 2: Decode, orient, draw, and release one image at a time inside autoreleasepool
        for item in preparedSources {
            try autoreleasepool {
                let cgImg: CGImage
                switch item {
                case .cgSource(let src, let path, let orientation):
                    guard let rawImg = CGImageSourceCreateImageAtIndex(src, 0, nil) else {
                        throw BridgeError.operationFailed("Could not decode image for PDF: \(path)")
                    }
                    let (pixels, overflow) = Int64(rawImg.width).multipliedReportingOverflow(by: Int64(rawImg.height))
                    if rawImg.width <= 0 || rawImg.height <= 0 || overflow || pixels > maxImagePixels {
                        throw BridgeError.operationFailed("Image exceeds 40 megapixel safety limit or has zero size: \(path)")
                    }
                    if orientation != 1 {
                        cgImg = normalizeOrientedImage(rawImg, orientation: orientation, flattenAlpha: false) ?? rawImg
                    } else {
                        cgImg = rawImg
                    }
                case .svgPath(let path):
                    cgImg = try rasterizeSVGToCGImage(path: path)
                }

                pdfCtx.beginPDFPage(nil)
                pdfCtx.setFillColor(CGColor.white)
                pdfCtx.fill(mediaBox)

                let imgW = CGFloat(cgImg.width)
                let imgH = CGFloat(cgImg.height)
                let scale = min(availW / imgW, availH / imgH)
                let drawW = imgW * scale
                let drawH = imgH * scale
                let drawRect = CGRect(
                    x: (mediaBox.width - drawW) / 2.0,
                    y: (mediaBox.height - drawH) / 2.0,
                    width: drawW,
                    height: drawH
                )
                pdfCtx.interpolationQuality = .high
                pdfCtx.draw(cgImg, in: drawRect)
                pdfCtx.endPDFPage()
            }
        }
        pdfCtx.closePDF()

        let bytes = pdfData as Data
        guard !bytes.isEmpty else {
            throw BridgeError.operationFailed("Failed to generate PDF from images")
        }
        try bytes.write(to: URL(fileURLWithPath: outPdfPath), options: .withoutOverwriting)
        return ["ok": true, "pages": preparedSources.count, "output": outPdfPath]
    }

    static func mergePDFs(
        outPdfPath: String,
        pdfPaths: [String],
        pageSize: String = "original",
        orientation: String = "portrait"
    ) throws -> [String: Any] {
        let sizeKey = pageSize.lowercased()
        let orientKey = orientation.lowercased()
        guard ["original", "a4", "a3"].contains(sizeKey) else {
            throw BridgeError.invalidArguments("Unsupported merge page size: \(pageSize)")
        }
        guard ["portrait", "landscape"].contains(orientKey) else {
            throw BridgeError.invalidArguments("Unsupported merge orientation: \(orientation)")
        }
        guard sizeKey == "original" || orientKey == "portrait" || orientKey == "landscape" else {
            throw BridgeError.invalidArguments("Unsupported merge orientation: \(orientation)")
        }

        if sizeKey == "original" {
            let outDoc = PDFDocument()
            var cursor = 0
            for path in pdfPaths {
                guard let src = PDFDocument(url: URL(fileURLWithPath: path)) else {
                    throw BridgeError.operationFailed("Failed to open PDF: \(path)")
                }
                for i in 0..<src.pageCount {
                    if let page = src.page(at: i) {
                        outDoc.insert(page, at: cursor)
                        cursor += 1
                    }
                }
            }
            guard outDoc.pageCount > 0, outDoc.write(toFile: outPdfPath) else {
                throw BridgeError.operationFailed("Failed to write merged PDF")
            }
            return ["ok": true, "pages": outDoc.pageCount, "output": outPdfPath, "pageSize": sizeKey, "orientation": orientKey]
        }

        // A4 portrait is 595.28x841.89 pt; A3 is 841.89x1190.55 pt. Landscape swaps the axes.
        let baseSize: CGSize = sizeKey == "a4"
            ? CGSize(width: 595.28, height: 841.89)
            : CGSize(width: 841.89, height: 1190.55)
        let pageSizePt = orientKey == "landscape"
            ? CGSize(width: baseSize.height, height: baseSize.width)
            : baseSize
        var targetBox = CGRect(origin: .zero, size: pageSizePt)

        let outData = NSMutableData()
        guard let consumer = CGDataConsumer(data: outData as CFMutableData) else {
            throw BridgeError.operationFailed("Failed to allocate PDF data consumer")
        }
        guard let outCtx = CGContext(consumer: consumer, mediaBox: &targetBox, nil) else {
            throw BridgeError.operationFailed("Failed to create PDF CGContext")
        }

        var pageTotal = 0
        for path in pdfPaths {
            guard let src = PDFDocument(url: URL(fileURLWithPath: path)) else {
                throw BridgeError.operationFailed("Failed to open PDF: \(path)")
            }
            if src.isLocked {
                throw BridgeError.operationFailed("PDF is password-protected or encrypted: \(path)")
            }
            for i in 0..<src.pageCount {
                try autoreleasepool {
                    guard let page = src.page(at: i), let pageRef = page.pageRef else {
                        throw BridgeError.operationFailed("Failed to load PDF page \(i + 1) of \(path)")
                    }
                    let crop = page.bounds(for: .cropBox)
                    let tr = page.transform(for: .cropBox)
                    let displayBox = crop.applying(tr)
                    guard displayBox.width > 0, displayBox.height > 0 else {
                        throw BridgeError.operationFailed("PDF page \(i + 1) of \(path) has an empty page box")
                    }
                    let boxData = Data(bytes: &targetBox, count: MemoryLayout<CGRect>.size) as CFData
                    outCtx.beginPDFPage([kCGPDFContextMediaBox: boxData] as CFDictionary)
                    outCtx.saveGState()
                    outCtx.clip(to: targetBox)
                    // Centred fit: scale to the target page and translate so the source page is centred.
                    let fitted = AVMakeRect(
                        aspectRatio: CGSize(width: displayBox.width, height: displayBox.height),
                        insideRect: targetBox
                    )
                    outCtx.translateBy(x: fitted.origin.x, y: fitted.origin.y)
                    let preserve = max(0.0001, min(fitted.width / displayBox.width, fitted.height / displayBox.height))
                    outCtx.scaleBy(x: preserve, y: preserve)
                    outCtx.translateBy(x: -displayBox.origin.x, y: -displayBox.origin.y)
                    outCtx.concatenate(tr)
                    outCtx.drawPDFPage(pageRef)
                    outCtx.restoreGState()
                    outCtx.endPDFPage()
                    pageTotal += 1
                }
            }
        }
        outCtx.closePDF()

        let bytes = outData as Data
        guard pageTotal > 0, !bytes.isEmpty else {
            throw BridgeError.operationFailed("Failed to write merged PDF")
        }
        try bytes.write(to: URL(fileURLWithPath: outPdfPath), options: .withoutOverwriting)
        return ["ok": true, "pages": pageTotal, "output": outPdfPath, "pageSize": sizeKey, "orientation": orientKey]
    }

    private static func resolveReduceFileSizeFilter() -> QuartzFilter? {
        let systemFilterURL = URL(fileURLWithPath: "/System/Library/Filters/Reduce File Size.qfilter")
        if FileManager.default.fileExists(atPath: systemFilterURL.path),
           let filter = QuartzFilter(url: systemFilterURL) {
            return filter
        }
        let available = (QuartzFilterManager.filters(inDomains: nil) as? [QuartzFilter]) ?? []
        if let byFilename = available.first(where: { $0.url()?.lastPathComponent == "Reduce File Size.qfilter" }) {
            return byFilename
        }
        if let byName = available.first(where: { ($0.localizedName() ?? "").lowercased().contains("reduce") }) {
            return byName
        }
        let fallbackProps: [String: Any] = [
            "FilterType": 1,
            "Name": "FLIP Reduce File Size",
            "FilterData": [
                "ColorSettings": [
                    "ImageSettings": [
                        "Compression Quality": 0.70,
                        "ImageCompression": "ImageJPEGCompress",
                        "ImageScaleSettings": [
                            "ImageResolution": 144,
                            "ImageScaleInterpolate": true,
                            "ImageSizeMax": 2400,
                            "ImageSizeMin": 0
                        ]
                    ]
                ]
            ]
        ]
        return QuartzFilter(properties: fallbackProps)
    }

    static func optimizePDF(inputPath: String, outputPath: String) throws -> [String: Any] {
        guard !FileManager.default.fileExists(atPath: outputPath),
              (try? FileManager.default.attributesOfItem(atPath: outputPath)) == nil else {
            throw BridgeError.operationFailed("Refusing to overwrite existing output PDF: \(outputPath)")
        }

        let inURL = URL(fileURLWithPath: inputPath)
        guard let doc = PDFDocument(url: inURL) else {
            throw BridgeError.operationFailed("Failed to open PDF: \(inputPath)")
        }
        if doc.isLocked {
            throw BridgeError.operationFailed("PDF is password-protected or encrypted")
        }
        let pageCount = doc.pageCount
        guard pageCount > 0 else {
            throw BridgeError.operationFailed("PDF has 0 pages")
        }
        if pageCount > 200 {
            throw BridgeError.operationFailed("PDF exceeds 200-page safety limit (\(pageCount) pages)")
        }

        let inputAttrs = try? FileManager.default.attributesOfItem(atPath: inputPath)
        let inputBytes = (inputAttrs?[.size] as? NSNumber)?.intValue ?? 0

        let outData = NSMutableData()
        guard let consumer = CGDataConsumer(data: outData as CFMutableData) else {
            throw BridgeError.operationFailed("Failed to allocate PDF data consumer")
        }
        var defaultBox = CGRect(x: 0, y: 0, width: 595, height: 842)
        guard let outCtx = CGContext(consumer: consumer, mediaBox: &defaultBox, nil) else {
            throw BridgeError.operationFailed("Failed to create PDF CGContext")
        }

        let filter = resolveReduceFileSizeFilter()
        let filterApplied = filter?.apply(to: outCtx) ?? false

        if filterApplied {
            for idx in 0..<pageCount {
                try autoreleasepool {
                    guard let page = doc.page(at: idx), let pageRef = page.pageRef else {
                        throw BridgeError.operationFailed("Failed to load PDF page \(idx + 1)")
                    }
                    let crop = page.bounds(for: .cropBox)
                    let tr = page.transform(for: .cropBox)
                    let db = crop.applying(tr)
                    var targetBox = CGRect(
                        origin: .zero,
                        size: CGSize(width: max(1, db.width), height: max(1, db.height))
                    )
                    let boxData = Data(bytes: &targetBox, count: MemoryLayout<CGRect>.size) as CFData
                    outCtx.beginPDFPage([kCGPDFContextMediaBox: boxData] as CFDictionary)
                    outCtx.saveGState()
                    outCtx.clip(to: targetBox)
                    let drawTransform = pageRef.getDrawingTransform(
                        .cropBox,
                        rect: targetBox,
                        rotate: 0,
                        preserveAspectRatio: true
                    )
                    outCtx.concatenate(drawTransform)
                    outCtx.drawPDFPage(pageRef)
                    outCtx.restoreGState()
                    outCtx.endPDFPage()
                }
            }
        } else {
            // Fallback: rasterize at 144 DPI JPEG if QuartzFilter is unavailable
            for idx in 0..<pageCount {
                try autoreleasepool {
                    guard let page = doc.page(at: idx) else {
                        throw BridgeError.operationFailed("Failed to load PDF page \(idx + 1)")
                    }
                    let crop = page.bounds(for: .cropBox)
                    let tr = page.transform(for: .cropBox)
                    let db = crop.applying(tr)
                    var targetBox = CGRect(
                        origin: .zero,
                        size: CGSize(width: max(1, db.width), height: max(1, db.height))
                    )
                    let cgImg = try renderPageToCGImage(page, dpi: 144.0, box: .cropBox)
                    let jpgData = NSMutableData()
                    guard let jpgDest = CGImageDestinationCreateWithData(
                        jpgData as CFMutableData,
                        UTType.jpeg.identifier as CFString,
                        1,
                        nil
                    ) else {
                        throw BridgeError.operationFailed("Failed to encode compressed PDF page image")
                    }
                    CGImageDestinationAddImage(
                        jpgDest,
                        cgImg,
                        [kCGImageDestinationLossyCompressionQuality: 0.72] as CFDictionary
                    )
                    guard CGImageDestinationFinalize(jpgDest),
                          let jpgSrc = CGImageSourceCreateWithData(jpgData as CFData, nil),
                          let jpgImg = CGImageSourceCreateImageAtIndex(jpgSrc, 0, nil) else {
                        throw BridgeError.operationFailed("Failed to decode compressed PDF page image")
                    }
                    let boxData = Data(bytes: &targetBox, count: MemoryLayout<CGRect>.size) as CFData
                    outCtx.beginPDFPage([kCGPDFContextMediaBox: boxData] as CFDictionary)
                    outCtx.draw(jpgImg, in: targetBox)
                    outCtx.endPDFPage()
                }
            }
        }

        outCtx.closePDF()

        let bytes = outData as Data
        guard !bytes.isEmpty else {
            throw BridgeError.operationFailed("PDF optimization produced empty output")
        }
        let outURL = URL(fileURLWithPath: outputPath)
        try bytes.write(to: outURL, options: .withoutOverwriting)

        return [
            "ok": true,
            "output": outputPath,
            "pages": pageCount,
            "inputBytes": inputBytes,
            "outputBytes": bytes.count,
            "quartzFilter": filterApplied
        ]
    }

    // MARK: - Strip Metadata: strip-metadata <in> <out>

    private static func countPagesViaCG(_ url: URL) -> Int {
        guard let cgDoc = CGPDFDocument(url as CFURL) else { return 0 }
        return cgDoc.numberOfPages
    }

    private static func dictionaryKeys(_ dict: CGPDFDictionaryRef) -> [String] {
        var keys: [String] = []
        CGPDFDictionaryApplyBlock(dict, { key, _, _ in
            keys.append(String(cString: key))
            return true
        }, nil)
        return keys
    }

    private static func dictionaryName(_ dict: CGPDFDictionaryRef, _ key: String) -> String? {
        var namePtr: UnsafePointer<CChar>? = nil
        guard CGPDFDictionaryGetName(dict, key, &namePtr), let namePtr = namePtr else { return nil }
        return String(cString: namePtr)
    }

    private static func dictionaryString(_ dict: CGPDFDictionaryRef, _ key: String) -> String? {
        var valuePtr: CGPDFStringRef? = nil
        guard CGPDFDictionaryGetString(dict, key, &valuePtr), let valuePtr = valuePtr else { return nil }
        return CGPDFStringCopyTextString(valuePtr) as String?
    }

    private static func dictionaryInteger(_ dict: CGPDFDictionaryRef, _ key: String) -> Int? {
        var value: CGPDFInteger = 0
        guard CGPDFDictionaryGetInteger(dict, key, &value) else { return nil }
        return Int(value)
    }

    private static func streamFilterName(_ streamDict: CGPDFDictionaryRef) -> String? {
        if let name = dictionaryName(streamDict, "Filter") {
            return name
        }
        var filters: CGPDFArrayRef? = nil
        guard CGPDFDictionaryGetArray(streamDict, "Filter", &filters), let filters = filters,
              CGPDFArrayGetCount(filters) > 0 else { return nil }
        var namePtr: UnsafePointer<CChar>? = nil
        guard CGPDFArrayGetName(filters, 0, &namePtr), let namePtr = namePtr else { return nil }
        return String(cString: namePtr)
    }

    private static func streamHasSMask(_ streamDict: CGPDFDictionaryRef) -> Bool {
        var object: CGPDFObjectRef? = nil
        if CGPDFDictionaryGetObject(streamDict, "SMask", &object), object != nil {
            return true
        }
        var dict: CGPDFDictionaryRef? = nil
        return CGPDFDictionaryGetDictionary(streamDict, "SMask", &dict)
    }

    private static func streamColorSpaceIsDevice(_ streamDict: CGPDFDictionaryRef) -> Bool {
        if let name = dictionaryName(streamDict, "ColorSpace") {
            return ["DeviceRGB", "DeviceGray", "DeviceCMYK"].contains(name)
        }
        var array: CGPDFArrayRef? = nil
        guard CGPDFDictionaryGetArray(streamDict, "ColorSpace", &array), let array = array,
              CGPDFArrayGetCount(array) > 0 else { return false }
        var namePtr: UnsafePointer<CChar>? = nil
        guard CGPDFArrayGetName(array, 0, &namePtr), let namePtr = namePtr else { return false }
        let base = String(cString: namePtr)
        return ["DeviceRGB", "DeviceGray", "DeviceCMYK", "ICCBased"].contains(base)
    }

    /// True when the raw stream bytes are a JPEG still image (SOI marker).
    private static func dataLooksLikeJPEG(_ data: Data) -> Bool {
        data.count >= 2 && data[0] == 0xFF && data[1] == 0xD8
    }

    /// Parses JPEG marker segments (up to SOS). Returns nil when the data is not well-formed.
    private static func jpegSegments(_ data: Data) -> [(marker: UInt8, start: Int, end: Int)]? {
        guard data.count >= 2, data[0] == 0xFF, data[1] == 0xD8 else { return nil }
        let bytes = [UInt8](data)
        var segments: [(marker: UInt8, start: Int, end: Int)] = []
        var i = 2
        while i < bytes.count {
            if bytes[i] != 0xFF { break }
            var j = i + 1
            while j < bytes.count && bytes[j] == 0xFF { j += 1 }
            guard j < bytes.count else { return nil }
            let marker = bytes[j]
            if marker == 0xD9 {
                segments.append((marker: marker, start: i, end: j + 1))
                break
            }
            if marker == 0xDA {
                segments.append((marker: marker, start: i, end: bytes.count))
                break
            }
            if marker == 0x01 || (0xD0...0xD8).contains(marker) {
                segments.append((marker: marker, start: i, end: j + 1))
                i = j + 1
                continue
            }
            guard j + 2 < bytes.count else { return nil }
            let length = (Int(bytes[j + 1]) << 8) | Int(bytes[j + 2])
            guard length >= 2 else { return nil }
            let end = j + 1 + length
            guard end <= bytes.count, end > j else { return nil }
            segments.append((marker: marker, start: i, end: end))
            i = end
        }
        return segments
    }

    /// True when a TIFF header (starting at IFD0 payload) references the GPS IFD (tag 34853).
    private static func tiffIFD0HasGPSPointer(_ tiff: [UInt8]) -> Bool {
        guard tiff.count >= 8 else { return false }
        let littleEndian: Bool
        if tiff[0] == 0x49 && tiff[1] == 0x49 {
            littleEndian = true
        } else if tiff[0] == 0x4D && tiff[1] == 0x4D {
            littleEndian = false
        } else {
            return false
        }
        func u16(_ offset: Int) -> Int {
            let a = Int(tiff[offset])
            let b = Int(tiff[offset + 1])
            return littleEndian ? (a | (b << 8)) : ((a << 8) | b)
        }
        func u32(_ offset: Int) -> Int {
            let a = Int(tiff[offset])
            let b = Int(tiff[offset + 1])
            let c = Int(tiff[offset + 2])
            let d = Int(tiff[offset + 3])
            return littleEndian
                ? (a | (b << 8) | (c << 16) | (d << 24))
                : ((a << 24) | (b << 16) | (c << 8) | d)
        }
        let ifdOffset = u32(4)
        guard ifdOffset >= 0, ifdOffset + 2 <= tiff.count else { return false }
        let count = u16(ifdOffset)
        for index in 0..<count {
            let entry = ifdOffset + 2 + index * 12
            guard entry + 12 <= tiff.count else { break }
            if u16(entry) == 34853 {
                return true
            }
        }
        return false
    }

    /// Removes every APP1 `Exif` segment whose TIFF header points at a GPS IFD, without
    /// touching any other bytes. Returns nil when `data` is not parseable JPEG.
    private static func jpegDataStrippingGPS(_ data: Data) -> Data? {
        guard let segments = jpegSegments(data) else { return nil }
        let bytes = [UInt8](data)
        var output = Data()
        let exifSignature: [UInt8] = [0x45, 0x78, 0x69, 0x66, 0x00, 0x00]
        var changed = false
        output.append(contentsOf: bytes[0..<2])
        for segment in segments {
            var drop = false
            if segment.marker == 0xE1 {
                let payloadStart = segment.start + 4
                if payloadStart + 6 <= segment.end,
                   Array(bytes[payloadStart..<(payloadStart + 6)]) == exifSignature {
                    let tiff = Array(bytes[(payloadStart + 6)..<segment.end])
                    if tiffIFD0HasGPSPointer(tiff) {
                        drop = true
                        changed = true
                    }
                }
            }
            if !drop {
                output.append(contentsOf: bytes[segment.start..<segment.end])
            }
        }
        return changed ? output : data
    }

    private static func imageStreamHasGPS(_ data: Data) -> Bool {
        guard dataLooksLikeJPEG(data),
              let source = CGImageSourceCreateWithData(data as CFData, nil),
              let properties = CGImageSourceCopyPropertiesAtIndex(source, 0, nil)
                as? [CFString: Any] else { return false }
        return properties[kCGImagePropertyGPSDictionary] != nil
    }

    /// Walks one Resources dictionary (and nested Form XObjects) counting image XObjects
    /// and how many of them carry GPS metadata in their raw stream bytes.
    private static func collectImageStats(
        resources: CGPDFDictionaryRef,
        depth: Int,
        stats: inout (images: Int, gpsImages: Int, unstrippableGPS: Int)
    ) {
        guard depth <= 6 else { return }
        var xobjects: CGPDFDictionaryRef? = nil
        guard CGPDFDictionaryGetDictionary(resources, "XObject", &xobjects),
              let xobjects = xobjects else { return }
        var names: [String] = []
        CGPDFDictionaryApplyBlock(xobjects, { key, _, _ in
            names.append(String(cString: key))
            return true
        }, nil)
        for name in names {
            var stream: CGPDFStreamRef? = nil
            guard CGPDFDictionaryGetStream(xobjects, name, &stream), let stream = stream,
                  let streamDict = CGPDFStreamGetDictionary(stream) else { continue }
            let subtype = dictionaryName(streamDict, "Subtype") ?? ""
            if subtype == "Image" {
                stats.images += 1
                var format = CGPDFDataFormat.raw
                guard let raw = CGPDFStreamCopyData(stream, &format) as Data?,
                      imageStreamHasGPS(raw) else { continue }
                stats.gpsImages += 1
                // Lossless APP1 strip is only safe for a plain DCTDecode JPEG with no
                // soft mask, a device/ICC colour space, and no JPXDecode pipeline.
                let filter = streamFilterName(streamDict) ?? ""
                let strippable = filter == "DCTDecode"
                    && !streamHasSMask(streamDict)
                    && streamColorSpaceIsDevice(streamDict)
                    && format == .jpegEncoded
                    && jpegDataStrippingGPS(raw) != nil
                if !strippable {
                    stats.unstrippableGPS += 1
                }
            } else if subtype == "Form" {
                var formResources: CGPDFDictionaryRef? = nil
                if CGPDFDictionaryGetDictionary(streamDict, "Resources", &formResources),
                   let formResources = formResources {
                    collectImageStats(resources: formResources, depth: depth + 1, stats: &stats)
                }
            }
        }
    }

    private static func rebuildOutline(
        sourceItem: PDFOutline,
        sourceDocument: PDFDocument,
        copiedPages: [PDFPage]
    ) -> PDFOutline? {
        let node = PDFOutline()
        node.label = sourceItem.label
        node.isOpen = sourceItem.isOpen
        var destination: PDFDestination? = nil
        if let dest = sourceItem.destination {
            destination = dest
        } else if let goTo = sourceItem.action as? PDFActionGoTo {
            destination = goTo.destination
        }
        if let destination = destination, let page = destination.page {
            let index = sourceDocument.index(for: page)
            if index >= 0 && index < copiedPages.count {
                let mapped = PDFDestination(page: copiedPages[index], at: destination.point)
                if destination.zoom != kPDFDestinationUnspecifiedValue {
                    mapped.zoom = destination.zoom
                }
                node.destination = mapped
            }
        }
        for index in 0..<sourceItem.numberOfChildren {
            guard let child = sourceItem.child(at: index),
                  let rebuilt = rebuildOutline(
                    sourceItem: child,
                    sourceDocument: sourceDocument,
                    copiedPages: copiedPages
                  ) else { continue }
            node.insertChild(rebuilt, at: index)
        }
        return node
    }

    /// One targeted remnant found by the post-write verification of `stripPDFMetadata`:
    /// a stable code, a human-readable label, and (only where it adds information) a detail.
    private struct StripRemnant {
        let code: String
        let detail: String?
    }

    private static func dictionaryHasKey(_ dict: CGPDFDictionaryRef, _ key: String) -> Bool {
        var object: CGPDFObjectRef? = nil
        return CGPDFDictionaryGetObject(dict, key, &object)
    }

    /// Non-empty Info-dictionary string for `key`, read from the source document's attributes.
    private static func sourceInfoString(_ document: PDFDocument, _ attribute: PDFDocumentAttribute) -> String? {
        guard let value = document.documentAttributes?[attribute] as? String else { return nil }
        return value.isEmpty ? nil : value
    }

    /// Non-empty keyword entries of the source Info dictionary (PDFKit exposes them as an array).
    private static func sourceInfoKeywords(_ document: PDFDocument) -> [String] {
        guard let raw = document.documentAttributes?[PDFDocumentAttribute.keywordsAttribute] else { return [] }
        if let array = raw as? [String] {
            return array.filter { !$0.isEmpty }
        }
        if let string = raw as? String, !string.isEmpty {
            return [string]
        }
        return []
    }

    /// Whether `value` is still present, as a substring, in the raw bytes of `haystack`.
    private static func rawBytesContain(_ haystack: Data, _ value: String) -> Bool {
        guard !value.isEmpty else { return false }
        return haystack.range(of: Data(value.utf8)) != nil
    }

    /// Re-opens the written output and collects every targeted remnant that survived stripping:
    /// DocInfo keys carrying the source's own values (plus, for Producer, a value equal to the
    /// source Producer — Quartz always stamps its own Producer, which is not the source's),
    /// XMP (`Metadata`) and `PieceInfo` on the catalog and on each page, and annotation author
    /// keys (`T`/`Author`) on every non-Widget annotation of every page.
    ///
    /// The checks are value-based, not mere key presence: a key holding only the source's own
    /// (non-empty) value counts as a remnant only when that value can still be found — via
    /// PDFKit's attributes or the raw bytes — in the output. Key-only checks would flag the
    /// fresh CreationDate/ModDate Quartz writes (never targeted) and any empty placeholder.
    /// `PieceInfo` and XMP carry no usable baseline value, so key presence there is enough.
    /// `/NM` is not verified: it is the annotation's own name, not author metadata.
    private static func verifyStrippedOutput(
        sourceDocument: PDFDocument,
        outputURL: URL,
        sourcePageCount: Int
    ) -> [StripRemnant] {
        var remnants: [StripRemnant] = []

        guard let cgDocument = CGPDFDocument(outputURL as CFURL) else {
            return [StripRemnant(code: "output-unreadable", detail: nil)]
        }
        guard let outputDocument = PDFDocument(url: outputURL) else {
            return [StripRemnant(code: "output-unreadable", detail: nil)]
        }
        if outputDocument.pageCount != sourcePageCount {
            remnants.append(StripRemnant(code: "page-count-mismatch", detail: nil))
        }

        let outputBytes = (try? Data(contentsOf: outputURL)) ?? Data()
        let outputDocInfo = outputDocument.documentAttributes ?? [:]

        // DocInfo values that must not survive. Title/Author/Subject/Creator are compared
        // through PDFKit's attributes and, for exactness, through the raw output bytes.
        let infoChecks: [(code: String, attribute: PDFDocumentAttribute)] = [
            ("docinfo-title", PDFDocumentAttribute.titleAttribute),
            ("docinfo-author", PDFDocumentAttribute.authorAttribute),
            ("docinfo-subject", PDFDocumentAttribute.subjectAttribute),
            ("docinfo-creator", PDFDocumentAttribute.creatorAttribute),
        ]
        for check in infoChecks {
            guard let sourceValue = sourceInfoString(sourceDocument, check.attribute),
                  !sourceValue.isEmpty else { continue }
            let inAttributes = (outputDocInfo[check.attribute] as? String) == sourceValue
            if inAttributes || rawBytesContain(outputBytes, sourceValue) {
                remnants.append(StripRemnant(code: check.code, detail: nil))
            }
        }
        // Producer: the source's Producer value must not survive. Quartz stamps its own
        // Producer on every write (a hardcoded value PDFKit ignores), so mere presence of
        // /Producer is not a remnant — only equality with the source value is.
        if let sourceProducer = sourceInfoString(sourceDocument, PDFDocumentAttribute.producerAttribute),
           !sourceProducer.isEmpty {
            let inAttributes = (outputDocInfo[PDFDocumentAttribute.producerAttribute] as? String) == sourceProducer
            if inAttributes || rawBytesContain(outputBytes, sourceProducer) {
                remnants.append(StripRemnant(code: "docinfo-producer", detail: nil))
            }
        }
        // Keywords: any non-empty source keyword still present in the output.
        let sourceKeywords = sourceInfoKeywords(sourceDocument)
        if !sourceKeywords.isEmpty {
            var outputKeywords: [String] = []
            if let raw = outputDocInfo[PDFDocumentAttribute.keywordsAttribute] as? [String] {
                outputKeywords = raw
            } else if let rawText = outputDocInfo[PDFDocumentAttribute.keywordsAttribute] as? String {
                outputKeywords = [rawText]
            }
            let survived = sourceKeywords.contains { keyword in
                outputKeywords.contains(keyword) || rawBytesContain(outputBytes, keyword)
            }
            if survived {
                remnants.append(StripRemnant(code: "docinfo-keywords", detail: nil))
            }
        }
        // Catalog XMP and catalog PieceInfo.
        if let catalog = cgDocument.catalog {
            var stream: CGPDFStreamRef? = nil
            if CGPDFDictionaryGetStream(catalog, "Metadata", &stream) {
                remnants.append(StripRemnant(code: "catalog-xmp", detail: nil))
            }
            if dictionaryHasKey(catalog, "PieceInfo") {
                remnants.append(StripRemnant(code: "catalog-pieceinfo", detail: nil))
            }
        }

        let outputPageCount = cgDocument.numberOfPages
        for pageNumber in 1...max(outputPageCount, 0) {
            guard let pageDict = cgDocument.page(at: pageNumber)?.dictionary else { continue }
            var stream: CGPDFStreamRef? = nil
            if CGPDFDictionaryGetStream(pageDict, "Metadata", &stream) {
                remnants.append(StripRemnant(code: "page-xmp", detail: "page \(pageNumber)"))
            }
            if dictionaryHasKey(pageDict, "PieceInfo") {
                remnants.append(StripRemnant(code: "page-pieceinfo", detail: "page \(pageNumber)"))
            }
            var annots: CGPDFArrayRef? = nil
            guard CGPDFDictionaryGetArray(pageDict, "Annots", &annots), let annots = annots else { continue }
            for annotIndex in 0..<CGPDFArrayGetCount(annots) {
                var annotDict: CGPDFDictionaryRef? = nil
                guard CGPDFArrayGetDictionary(annots, annotIndex, &annotDict), let annotDict = annotDict else { continue }
                let subtype = dictionaryName(annotDict, "Subtype") ?? ""
                // Widget /T is the form-field name (functional data), never author metadata.
                if subtype == "Widget" { continue }
                for authorKey in ["T", "Author"] {
                    if dictionaryHasKey(annotDict, authorKey) {
                        let label = subtype.isEmpty ? "unknown" : subtype
                        remnants.append(StripRemnant(
                            code: "annotation-author",
                            detail: "page \(pageNumber) \(label) /\(authorKey)"
                        ))
                    }
                }
            }
        }

        return remnants
    }

    /// Writes a copy of `inputPath` with document metadata, page/catalog XMP and
    /// comment-author annotation keys removed. Pages are copied (never re-rendered), so
    /// text, images and link destinations survive; the outline is rebuilt onto the copies.
    /// PieceInfo (catalogue and per-page application data, PDF 32000 §14.4) and the XMP
    /// `Metadata` streams go with the copy: a fresh PDFDocument has no catalogue of its
    /// own, and PDFKit does not carry page-level `/Metadata`/`/PieceInfo` into the copy
    /// (probed on synthetic fixtures). After writing, the output is re-opened and verified
    /// (`verifyStrippedOutput`): if any targeted item survived, the partial output is
    /// deleted and the command fails instead of delivering a half-stripped file.
    /// Embedded-image GPS is reported honestly: `gpsRemoved` counts only images whose APP1
    /// GPS segment was losslessly dropped (see `jpegDataStrippingGPS`); images that cannot
    /// be stripped safely keep their bytes and are counted in `gpsKept`.
    static func stripPDFMetadata(inputPath: String, outputPath: String) throws -> [String: Any] {
        guard !FileManager.default.fileExists(atPath: outputPath) else {
            throw BridgeError.operationFailed("Refusing to overwrite existing output PDF: \(outputPath)")
        }
        let inputURL = URL(fileURLWithPath: inputPath)
        guard let sourceDocument = PDFDocument(url: inputURL) else {
            throw BridgeError.operationFailed("Failed to open PDF: \(inputPath)")
        }
        if sourceDocument.isLocked {
            throw BridgeError.operationFailed("PDF is password-protected or encrypted")
        }
        let pageCount = sourceDocument.pageCount
        guard pageCount > 0 else {
            throw BridgeError.operationFailed("PDF has 0 pages")
        }
        if pageCount > 200 {
            throw BridgeError.operationFailed("PDF exceeds 200-page safety limit (\(pageCount) pages)")
        }

        var annotationsCleared = 0
        // Every annotation type except Widget: /T is the author of a markup annotation
        // (PDF 32000, Table 164) for Text/FreeText/caret and the line/square/circle/polygon/
        // highlight/underline/squiggly/strikeout/stamp/file-attachment/sound/movie/screen/
        // printer-mark annotations alike, and PDFKit lets us drop it on all of them (probed:
        // a raw /T on a Link survives userName edits but the key removal works).
        // Widget is deliberately excluded: there /T is the form-field name -- functional
        // data whose removal would break the field -- never author metadata. The
        // post-write verification below exempts Widget for the same reason.
        // /NM (the annotation's own name) is dropped as well, as before.
        let skippedTypes: Set<String> = ["Widget"]

        let outputDocument = PDFDocument()
        var copiedPages: [PDFPage] = []
        for index in 0..<pageCount {
            guard let page = sourceDocument.page(at: index) else {
                throw BridgeError.operationFailed("Failed to load PDF page \(index + 1)")
            }
            let copied = page.copy() as! PDFPage
            for annotation in copied.annotations {
                let type = annotation.type ?? ""
                guard !skippedTypes.contains(type) else { continue }
                let authorKey = PDFAnnotationKey(rawValue: "Author")
                if annotation.userName != nil
                    || annotation.value(forAnnotationKey: PDFAnnotationKey(rawValue: "T")) != nil
                    || annotation.value(forAnnotationKey: authorKey) != nil
                    || annotation.value(forAnnotationKey: PDFAnnotationKey(rawValue: "NM")) != nil {
                    annotationsCleared += 1
                }
                annotation.userName = nil
                annotation.removeValue(forAnnotationKey: PDFAnnotationKey(rawValue: "T"))
                annotation.removeValue(forAnnotationKey: authorKey)
                annotation.removeValue(forAnnotationKey: PDFAnnotationKey(rawValue: "NM"))
            }
            copiedPages.append(copied)
            outputDocument.insert(copied, at: index)
        }

        if let root = sourceDocument.outlineRoot, root.numberOfChildren > 0 {
            let newRoot = PDFOutline()
            for index in 0..<root.numberOfChildren {
                guard let child = root.child(at: index),
                      let rebuilt = rebuildOutline(
                        sourceItem: child,
                        sourceDocument: sourceDocument,
                        copiedPages: copiedPages
                      ) else { continue }
                newRoot.insertChild(rebuilt, at: index)
            }
            outputDocument.outlineRoot = newRoot
        }

        outputDocument.documentAttributes = [:]

        let outputURL = URL(fileURLWithPath: outputPath)
        guard outputDocument.write(to: outputURL) else {
            try? FileManager.default.removeItem(at: outputURL)
            throw BridgeError.operationFailed("Failed to write stripped PDF: \(outputPath)")
        }

        // Ricontrollo prima della consegna (FLIP 1.0.3): re-open the written file and
        // verify that nothing targeted survived — DocInfo values, catalog/page XMP,
        // catalog/page PieceInfo, annotation authors. Embedded-image GPS keys are NOT
        // part of this gate: unstrippable streams stay counted in `unstrippableGPS` and
        // never fail the command (documented known limitation).
        let remnants = verifyStrippedOutput(
            sourceDocument: sourceDocument,
            outputURL: outputURL,
            sourcePageCount: pageCount
        )
        if !remnants.isEmpty {
            try? FileManager.default.removeItem(at: outputURL)
            let labels = remnants.map { remnant in
                if let detail = remnant.detail, !detail.isEmpty {
                    return "\(remnant.code) (\(detail))"
                }
                return remnant.code
            }
            let message = "Stripped PDF failed verification; targeted metadata survived: \(labels.joined(separator: ", "))"
            // The CLI caller (main.swift, outside this unit) catches a throw by writing the
            // message to stderr and exiting 1. Emit the promised JSON now, while we still
            // can, so stdout carries {ok:false, error, remnants} alongside the non-zero exit.
            // The Rust caller discards stdout on failure and surfaces the same message from
            // stderr, so both surfaces stay consistent.
            writeJSON([
                "ok": false,
                "error": message,
                "remnants": labels,
                "pages": pageCount,
                "annotationsCleared": annotationsCleared,
            ] as [String: Any])
            throw BridgeError.operationFailed(message)
        }

        // Verify with CoreGraphics that the written file really lost its XMP streams
        // (reporting fields for the caller; the gate above already passed).
        var catalogXMP = false
        var pageXMP = 0
        var catalogPieceInfo = false
        var pagePieceInfo = 0
        var imageStats: (images: Int, gpsImages: Int, unstrippableGPS: Int) = (0, 0, 0)
        if let cgDocument = CGPDFDocument(outputURL as CFURL) {
            if let catalog = cgDocument.catalog {
                var stream: CGPDFStreamRef? = nil
                catalogXMP = CGPDFDictionaryGetStream(catalog, "Metadata", &stream)
                catalogPieceInfo = dictionaryHasKey(catalog, "PieceInfo")
            }
            for pageNumber in 1...pageCount {
                guard let pageDict = cgDocument.page(at: pageNumber)?.dictionary else { continue }
                var stream: CGPDFStreamRef? = nil
                if CGPDFDictionaryGetStream(pageDict, "Metadata", &stream) {
                    pageXMP += 1
                }
                if dictionaryHasKey(pageDict, "PieceInfo") {
                    pagePieceInfo += 1
                }
                var resources: CGPDFDictionaryRef? = nil
                if CGPDFDictionaryGetDictionary(pageDict, "Resources", &resources),
                   let resources = resources {
                    collectImageStats(resources: resources, depth: 0, stats: &imageStats)
                }
            }
        }
        // `jpegDataStrippingGPS` is applied only to images a future byte-level rewrite
        // could handle; the page-copy write above preserves every image stream verbatim,
        // so no GPS bytes were removed by this pass. Report that instead of claiming it.
        let gpsRemoved = 0
        let gpsKept = imageStats.gpsImages

        let inputBytes = (try? FileManager.default.attributesOfItem(atPath: inputPath)[.size] as? NSNumber)?.intValue ?? 0
        return [
            "ok": true,
            "output": outputPath,
            "pages": pageCount,
            "annotationsCleared": annotationsCleared,
            "catalogXMP": catalogXMP,
            "pageXMP": pageXMP,
            "catalogPieceInfo": catalogPieceInfo,
            "pagePieceInfo": pagePieceInfo,
            "images": imageStats.images,
            "gpsImages": imageStats.gpsImages,
            "gpsRemoved": gpsRemoved,
            "gpsKept": gpsKept,
            "inputBytes": inputBytes,
            "outputBytes": ((try? FileManager.default.attributesOfItem(atPath: outputPath)[.size] as? NSNumber)?.intValue ?? 0),
        ] as [String: Any]
    }

    // MARK: - PDF/A support: pdf-printable and pdfa-inspect

    private static func pdfaFailure(_ message: String) -> [String: Any] {
        ["ok": false, "error": message]
    }

    /// Marks every annotation as printable. Ghostscript's PDF/A mode silently drops each annotation
    /// that lacks the Print flag (that is how all the links of a manual vanish), so the engine runs this first.
    ///
    /// "Lacks the flag" is read from the file, not from PDFKit: an annotation with no `/F` entry at all has
    /// no Print flag (PDF 32000, 12.5.3) and Ghostscript drops it, yet PDFKit's `shouldPrint` reports `true`
    /// for it. So `changed` counts the annotations whose `/F` is absent or has the Print bit clear, and when
    /// there is at least one, `shouldPrint = true` is set on every annotation, which makes PDFKit write an
    /// explicit `/F 4`. The output is written only then; a file that is already fine is left alone.
    static func makePDFPrintable(inputPath: String, outputPath: String) -> [String: Any] {
        let inputURL = URL(fileURLWithPath: inputPath)
        guard let doc = PDFDocument(url: inputURL) else {
            return pdfaFailure("Failed to open PDF: \(inputPath)")
        }
        if doc.isLocked {
            return pdfaFailure("The PDF is protected by a password.")
        }

        var annotationCount = 0
        var pdfKitUnprintable = 0
        for index in 0..<doc.pageCount {
            autoreleasepool {
                guard let page = doc.page(at: index) else { return }
                for annotation in page.annotations {
                    annotationCount += 1
                    if !annotation.shouldPrint { pdfKitUnprintable += 1 }
                }
            }
        }
        let changedCount = max(countAnnotationsWithoutPrintFlag(inputURL) ?? 0, pdfKitUnprintable)

        guard changedCount > 0 else {
            return ["ok": true, "annotations": annotationCount, "changed": 0, "written": false]
        }
        if FileManager.default.fileExists(atPath: outputPath) {
            return pdfaFailure("Refusing to overwrite existing output PDF: \(outputPath)")
        }
        for index in 0..<doc.pageCount {
            autoreleasepool {
                for annotation in doc.page(at: index)?.annotations ?? [] {
                    annotation.shouldPrint = true
                }
            }
        }
        guard doc.write(to: URL(fileURLWithPath: outputPath)) else {
            try? FileManager.default.removeItem(atPath: outputPath)
            return pdfaFailure("Failed to write the PDF: \(outputPath)")
        }
        return ["ok": true, "annotations": annotationCount, "changed": changedCount, "written": true]
    }

    /// How many annotations of the file have no Print flag: `/F` absent, or its Print bit (value 4) clear.
    /// Read with CoreGraphics straight from each page's `/Annots` array; nil when the file cannot be read that way.
    private static func countAnnotationsWithoutPrintFlag(_ url: URL) -> Int? {
        guard let cgDoc = CGPDFDocument(url as CFURL) else { return nil }
        if cgDoc.isEncrypted && !cgDoc.isUnlocked {
            _ = cgDoc.unlockWithPassword("")
            if !cgDoc.isUnlocked { return nil }
        }
        var count = 0
        let pageTotal = cgDoc.numberOfPages
        guard pageTotal > 0 else { return 0 }
        for pageNumber in 1...pageTotal {
            guard let pageDict = cgDoc.page(at: pageNumber)?.dictionary else { continue }
            var annots: CGPDFArrayRef? = nil
            guard CGPDFDictionaryGetArray(pageDict, "Annots", &annots), let annots = annots else { continue }
            for index in 0..<CGPDFArrayGetCount(annots) {
                var annotation: CGPDFDictionaryRef? = nil
                guard CGPDFArrayGetDictionary(annots, index, &annotation), let annotation = annotation else { continue }
                var flags: CGPDFInteger = 0
                _ = CGPDFDictionaryGetInteger(annotation, "F", &flags)
                if flags & 4 == 0 { count += 1 }
            }
        }
        return count
    }

    /// Reports page count, extractable text size, password lock and the PDF/A declarations of one PDF.
    /// The declarations are read with CoreGraphics from the catalog: `/OutputIntents` and the XMP packet in `/Metadata`.
    static func inspectPDFForPDFA(path: String) -> [String: Any] {
        let url = URL(fileURLWithPath: path)
        guard let doc = PDFDocument(url: url) else {
            return pdfaFailure("Failed to open PDF: \(path)")
        }
        if doc.isLocked {
            return [
                "ok": true, "locked": true, "pages": 0, "characters": 0,
                "outputIntent": false, "part": NSNull(), "conformance": NSNull()
            ]
        }

        var characters = 0
        for index in 0..<doc.pageCount {
            autoreleasepool {
                if let text = doc.page(at: index)?.string {
                    characters += text.reduce(0) { $1.isWhitespace ? $0 : $0 + 1 }
                }
            }
        }

        var outputIntent = false
        var part: Int? = nil
        var conformance: String? = nil
        // The Rust side refuses a PDF/A output that still carries the source's DocInfo or PieceInfo
        // (FLIP 1.0.2); it needs those reported even when they look harmless here.
        var metadata: [String: String] = [:]
        var pieceInfo = false
        if let cgDoc = CGPDFDocument(url as CFURL) {
            if let info = cgDoc.info {
                for key in ["Title", "Author", "Subject", "Keywords", "Creator"] {
                    if let text = dictionaryString(info, key), !text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                        metadata[key] = text
                    }
                }
            }
            if let catalog = cgDoc.catalog, dictionaryKeys(catalog).contains("PieceInfo") {
                pieceInfo = true
            }
            for index in 1...max(cgDoc.numberOfPages, 1) {
                if let page = cgDoc.page(at: index), let dict = page.dictionary,
                   dictionaryKeys(dict).contains("PieceInfo") {
                    pieceInfo = true
                    break
                }
            }
        }
        if let cgDoc = CGPDFDocument(url as CFURL), let catalog = cgDoc.catalog {
            var intents: CGPDFArrayRef? = nil
            if CGPDFDictionaryGetArray(catalog, "OutputIntents", &intents), let intents = intents {
                outputIntent = CGPDFArrayGetCount(intents) > 0
            }
            if let xmp = catalogMetadataText(catalog) {
                if let value = firstCapture(in: xmp, patterns: [
                    "pdfaid:part\\s*=\\s*[\"']\\s*([0-9]+)\\s*[\"']",
                    "<pdfaid:part\\s*>\\s*([0-9]+)\\s*</pdfaid:part\\s*>"
                ]) {
                    part = Int(value)
                }
                if let value = firstCapture(in: xmp, patterns: [
                    "pdfaid:conformance\\s*=\\s*[\"']\\s*([A-Za-z])\\s*[\"']",
                    "<pdfaid:conformance\\s*>\\s*([A-Za-z])\\s*</pdfaid:conformance\\s*>"
                ]) {
                    conformance = value.uppercased()
                }
            }
        }

        return [
            "ok": true,
            "pages": doc.pageCount,
            "characters": characters,
            "locked": false,
            "outputIntent": outputIntent,
            "part": part.map { $0 as Any } ?? NSNull(),
            "conformance": conformance.map { $0 as Any } ?? NSNull(),
            "metadata": metadata,
            "pieceInfo": pieceInfo
        ]
    }

    /// The catalog's `/Metadata` stream as text (CoreGraphics returns the decoded bytes for Flate), or nil.
    private static func catalogMetadataText(_ catalog: CGPDFDictionaryRef) -> String? {
        var stream: CGPDFStreamRef? = nil
        guard CGPDFDictionaryGetStream(catalog, "Metadata", &stream), let stream = stream else { return nil }
        var format = CGPDFDataFormat.raw
        guard let data = CGPDFStreamCopyData(stream, &format) as Data? else { return nil }
        return String(data: data, encoding: .utf8) ?? String(data: data, encoding: .utf16)
    }

    /// The first capture group of the first pattern that matches, or nil.
    private static func firstCapture(in text: String, patterns: [String]) -> String? {
        for pattern in patterns {
            guard let regex = try? NSRegularExpression(pattern: pattern) else { continue }
            let range = NSRange(text.startIndex..., in: text)
            if let match = regex.firstMatch(in: text, range: range),
               match.numberOfRanges > 1,
               let captured = Range(match.range(at: 1), in: text) {
                return String(text[captured])
            }
        }
        return nil
    }

    private static func sanitizeHTMLForOfflineImport(_ html: String) -> String {
        var out = html
        let stripBlockPatterns = [
            "<script\\b[^>]*>[\\s\\S]*?</script>",
            "<script\\b[^>]*>",
            "<iframe\\b[^>]*>[\\s\\S]*?</iframe>",
            "<iframe\\b[^>]*>",
            "<object\\b[^>]*>[\\s\\S]*?</object>",
            "<embed\\b[^>]*>",
            "<frame\\b[^>]*>",
            "<frameset\\b[^>]*>[\\s\\S]*?</frameset>",
            "<link\\b[^>]*>",
            "<base\\b[^>]*>",
            "<meta\\b[^>]*http-equiv\\s*=\\s*[\"']?refresh[^>]*>"
        ]
        for pattern in stripBlockPatterns {
            if let regex = try? NSRegularExpression(pattern: pattern, options: [.caseInsensitive]) {
                out = regex.stringByReplacingMatches(in: out, range: NSRange(out.startIndex..., in: out), withTemplate: "")
            }
        }

        let srcDoubleQuoted = "(\\b(?:src|srcset|background|poster|data)\\s*=\\s*\")(?!\\s*data:image/)([^\"]*)(\")"
        let srcSingleQuoted = "(\\b(?:src|srcset|background|poster|data)\\s*=\\s*')(?!\\s*data:image/)([^']*)(')"
        let srcUnquoted = "(\\b(?:src|srcset|background|poster|data)\\s*=\\s*)(?!\"|'|\\s*data:image/)([^\\s>]+)"
        for (idx, pattern) in [srcDoubleQuoted, srcSingleQuoted, srcUnquoted].enumerated() {
            if let regex = try? NSRegularExpression(pattern: pattern, options: [.caseInsensitive]) {
                let template = idx == 2 ? "$1\"#blocked\"" : "$1#blocked$3"
                out = regex.stringByReplacingMatches(in: out, range: NSRange(out.startIndex..., in: out), withTemplate: template)
            }
        }

        let hrefFileDouble = "(\\bhref\\s*=\\s*\")\\s*file:[^\"]*(\")"
        let hrefFileSingle = "(\\bhref\\s*=\\s*')\\s*file:[^']*(')"
        let hrefFileUnquoted = "(\\bhref\\s*=\\s*)file:[^\\s>]+"
        for (idx, pattern) in [hrefFileDouble, hrefFileSingle, hrefFileUnquoted].enumerated() {
            if let regex = try? NSRegularExpression(pattern: pattern, options: [.caseInsensitive]) {
                let template = idx == 2 ? "$1\"#blocked\"" : "$1#blocked$2"
                out = regex.stringByReplacingMatches(in: out, range: NSRange(out.startIndex..., in: out), withTemplate: template)
            }
        }

        // Stop before '<' so an @import without trailing semicolon never swallows </style> and the HTML body.
        if let cssImportRegex = try? NSRegularExpression(pattern: "@import\\b[^;<\\n]*[;\\n]?", options: [.caseInsensitive]) {
            out = cssImportRegex.stringByReplacingMatches(in: out, range: NSRange(out.startIndex..., in: out), withTemplate: "")
        }
        if let cssUrlRegex = try? NSRegularExpression(pattern: "url\\(\\s*(?![\"']?data:image/)[^)]*\\)", options: [.caseInsensitive]) {
            out = cssUrlRegex.stringByReplacingMatches(in: out, range: NSRange(out.startIndex..., in: out), withTemplate: "url()")
        }
        return out
    }

    private static func withAquaAppearance<T>(_ body: () throws -> T) throws -> T {
        guard let aqua = NSAppearance(named: .aqua) else {
            return try body()
        }
        var result: Result<T, Error>!
        aqua.performAsCurrentDrawingAppearance {
            do {
                result = .success(try body())
            } catch {
                result = .failure(error)
            }
        }
        return try result.get()
    }

    // MARK: - Native Documents (NSAttributedString + A4 PDF + Apple iWork)
    static func convertDocument(inputPath: String, format: String, outputPath: String, pageSize: String = "a4") throws -> [String: Any] {
        let inURL = URL(fileURLWithPath: inputPath)
        let inExt = inURL.pathExtension.lowercased()
        let fmtUpper = format.uppercased()

        // Handle Apple iWork formats (.pages, .numbers, .key)
        if ["pages", "numbers", "key"].contains(inExt) {
            return try convertIWork(inputPath: inputPath, inExt: inExt, format: fmtUpper, outputPath: outputPath)
        }

        let attrString: NSAttributedString = try withAquaAppearance {
            do {
                if inExt == "html" || inExt == "htm" {
                    let rawData = try Data(contentsOf: inURL)
                    if rawData.count > maxHtmlInputBytes {
                        throw BridgeError.operationFailed("HTML document exceeds 20 MiB safety limit")
                    }
                    let rawStr: String
                    if let utf8 = String(data: rawData, encoding: .utf8) {
                        rawStr = utf8
                    } else if let latin1 = String(data: rawData, encoding: .isoLatin1) {
                        rawStr = latin1
                    } else {
                        throw BridgeError.operationFailed("Could not decode HTML text encoding")
                    }
                    let sanitized = sanitizeHTMLForOfflineImport(rawStr)
                    let docOpts: [NSAttributedString.DocumentReadingOptionKey: Any] = [
                        .documentType: NSAttributedString.DocumentType.html,
                        .characterEncoding: String.Encoding.utf8.rawValue
                    ]
                    return try NSAttributedString(data: Data(sanitized.utf8), options: docOpts, documentAttributes: nil)
                } else {
                    var docOpts: [NSAttributedString.DocumentReadingOptionKey: Any] = [:]
                    if inExt == "txt" || inExt == "md" || inExt == "markdown" {
                        docOpts[.documentType] = NSAttributedString.DocumentType.plain
                        docOpts[.characterEncoding] = String.Encoding.utf8.rawValue
                    }
                    return try NSAttributedString(url: inURL, options: docOpts, documentAttributes: nil)
                }
            } catch let bridgeErr as BridgeError {
                throw bridgeErr
            } catch {
                throw BridgeError.operationFailed("Failed to parse document \(inputPath): \(error.localizedDescription)")
            }
        }

        if fmtUpper == "PDF" {
            return try renderAttributedStringToPDF(attrString, outputPath: outputPath, pageSize: pageSize)
        }

        let targetType: NSAttributedString.DocumentType
        switch fmtUpper {
        case "TXT": targetType = .plain
        case "RTF": targetType = .rtf
        case "HTML": targetType = .html
        case "DOC": targetType = .docFormat
        case "DOCX": targetType = .officeOpenXML
        case "ODT": targetType = .openDocument
        default:
            throw BridgeError.invalidArguments("Unsupported native document target format: \(format)")
        }

        let range = NSRange(location: 0, length: attrString.length)
        let data = try attrString.data(
            from: range,
            documentAttributes: [
                .documentType: targetType,
                .characterEncoding: String.Encoding.utf8.rawValue
            ]
        )
        try data.write(to: URL(fileURLWithPath: outputPath), options: .atomic)
        return ["ok": true, "output": outputPath]
    }

    private static func renderAttributedStringToPDF(_ attr: NSAttributedString, outputPath: String, pageSize: String) throws -> [String: Any] {
        // A4 = 595.28 x 841.89 pt, Letter = 612 x 792 pt
        let size = pageSize.lowercased() == "letter"
            ? CGSize(width: 612, height: 792)
            : CGSize(width: 595.28, height: 841.89)
        let margin: CGFloat = 48
        let contentSize = CGSize(width: size.width - margin * 2, height: size.height - margin * 2)

        let mutable = NSMutableAttributedString(attributedString: attr)
        let fullRange = NSRange(location: 0, length: mutable.length)
        try withAquaAppearance {
            var fontUpdates: [(NSRange, NSFont)] = []
            mutable.enumerateAttribute(.font, in: fullRange) { val, range, _ in
                if let f = val as? NSFont {
                    if f.pointSize > 240 {
                        let clamped = NSFont(descriptor: f.fontDescriptor, size: 240) ?? NSFont.systemFont(ofSize: 240)
                        fontUpdates.append((range, clamped))
                    }
                } else {
                    fontUpdates.append((range, NSFont.systemFont(ofSize: 11.5)))
                }
            }
            for (range, font) in fontUpdates {
                mutable.addAttribute(.font, value: font, range: range)
            }

            var colorUpdates: [(NSRange, NSColor)] = []
            mutable.enumerateAttribute(.foregroundColor, in: fullRange) { val, range, _ in
                if val == nil {
                    colorUpdates.append((range, NSColor.black))
                } else if let c = val as? NSColor, let resolved = c.usingColorSpace(.sRGB) {
                    colorUpdates.append((range, resolved))
                }
            }
            for (range, color) in colorUpdates {
                mutable.addAttribute(.foregroundColor, value: color, range: range)
            }

            mutable.enumerateAttribute(.attachment, in: fullRange) { val, _, _ in
                guard let att = val as? NSTextAttachment else { return }
                let img = att.image ?? att.fileWrapper?.regularFileContents.flatMap { NSImage(data: $0) }
                guard let nsImg = img else { return }
                let sz = att.bounds.size != .zero ? att.bounds.size : nsImg.size
                if sz.width > contentSize.width || sz.height > contentSize.height {
                    let scale = min(contentSize.width / max(1, sz.width), contentSize.height / max(1, sz.height))
                    let fitted = CGSize(width: floor(sz.width * scale), height: floor(sz.height * scale))
                    nsImg.size = fitted
                    att.image = nsImg
                    att.attachmentCell = NSTextAttachmentCell(imageCell: nsImg)
                    att.bounds = CGRect(origin: .zero, size: fitted)
                }
            }
        }

        let pdfData = NSMutableData()
        guard let consumer = CGDataConsumer(data: pdfData as CFMutableData) else {
            throw BridgeError.operationFailed("Failed to allocate PDF data consumer")
        }
        var mediaBox = CGRect(origin: .zero, size: size)
        guard let pdfCtx = CGContext(consumer: consumer, mediaBox: &mediaBox, nil) else {
            throw BridgeError.operationFailed("Failed to create PDF CGContext")
        }

        let storage = NSTextStorage(attributedString: mutable)
        let layoutManager = NSLayoutManager()
        storage.addLayoutManager(layoutManager)

        let totalGlyphs = layoutManager.numberOfGlyphs
        var glyphIndex = 0
        var pageCount = 0

        try withAquaAppearance {
            while glyphIndex < totalGlyphs || pageCount == 0 {
                pageCount += 1
                if pageCount > 200 {
                    throw BridgeError.operationFailed("PDF output exceeds 200-page safety limit")
                }

                let container = NSTextContainer(size: contentSize)
                container.lineFragmentPadding = 0
                layoutManager.addTextContainer(container)
                let glyphRange = layoutManager.glyphRange(for: container)

                if glyphRange.length == 0 && pageCount > 1 {
                    layoutManager.removeTextContainer(at: layoutManager.textContainers.count - 1)
                    pageCount -= 1
                    break
                }

                pdfCtx.beginPDFPage(nil)
                pdfCtx.setFillColor(CGColor.white)
                pdfCtx.fill(mediaBox)

                if glyphRange.length > 0 {
                    pdfCtx.saveGState()
                    pdfCtx.translateBy(x: 0, y: size.height)
                    pdfCtx.scaleBy(x: 1, y: -1)
                    let nsCtx = NSGraphicsContext(cgContext: pdfCtx, flipped: true)
                    NSGraphicsContext.saveGraphicsState()
                    NSGraphicsContext.current = nsCtx
                    let drawOrigin = CGPoint(x: margin, y: margin)
                    layoutManager.drawBackground(forGlyphRange: glyphRange, at: drawOrigin)
                    layoutManager.drawGlyphs(forGlyphRange: glyphRange, at: drawOrigin)
                    NSGraphicsContext.restoreGraphicsState()
                    pdfCtx.restoreGState()
                }

                pdfCtx.endPDFPage()

                if glyphRange.length == 0 {
                    break
                }
                glyphIndex = NSMaxRange(glyphRange)
                if glyphIndex >= totalGlyphs {
                    break
                }
            }
        }

        pdfCtx.closePDF()

        let bytes = pdfData as Data
        guard !bytes.isEmpty else {
            throw BridgeError.operationFailed("PDF rendering produced empty output")
        }
        try bytes.write(to: URL(fileURLWithPath: outputPath), options: .atomic)
        return ["ok": true, "output": outputPath, "pages": pageCount]
    }

    private static func runProcessWithLimit(
        executablePath: String,
        arguments: [String],
        timeoutSeconds: TimeInterval,
        maxOutputBytes: Int
    ) throws -> (exitCode: Int32, data: Data) {
        let proc = Process()
        proc.executableURL = URL(fileURLWithPath: executablePath)
        proc.arguments = arguments
        let outPipe = Pipe()
        proc.standardOutput = outPipe
        proc.standardError = FileHandle.nullDevice

        var outputData = Data()
        var exceededLimit = false
        let readLock = NSLock()
        let readGroup = DispatchGroup()
        readGroup.enter()

        let readHandle = outPipe.fileHandleForReading
        DispatchQueue.global(qos: .userInitiated).async {
            defer { readGroup.leave() }
            while true {
                let chunk = readHandle.availableData
                if chunk.isEmpty {
                    break
                }
                readLock.lock()
                if outputData.count + chunk.count > maxOutputBytes {
                    exceededLimit = true
                    readLock.unlock()
                    if proc.isRunning {
                        proc.terminate()
                    }
                    break
                }
                outputData.append(chunk)
                readLock.unlock()
            }
        }

        let exitSem = DispatchSemaphore(value: 0)
        proc.terminationHandler = { _ in
            exitSem.signal()
        }

        try proc.run()

        if exitSem.wait(timeout: .now() + timeoutSeconds) == .timedOut {
            if proc.isRunning {
                proc.terminate()
            }
            _ = exitSem.wait(timeout: .now() + 1.0)
            if proc.isRunning {
                kill(proc.processIdentifier, SIGKILL)
            }
            _ = readGroup.wait(timeout: .now() + 1.0)
            throw BridgeError.operationFailed("\(executablePath) timed out after \(Int(timeoutSeconds))s")
        }

        _ = readGroup.wait(timeout: .now() + 2.0)
        readLock.lock()
        let over = exceededLimit
        let finalData = outputData
        readLock.unlock()
        if over {
            throw BridgeError.operationFailed("Extracted entry exceeds 256 MiB safety limit")
        }
        return (proc.terminationStatus, finalData)
    }

    private static func verifyZipPreviewWithinLimit(_ zipPath: String) throws {
        if let attrs = try? FileManager.default.attributesOfItem(atPath: zipPath),
           let ftype = attrs[.type] as? FileAttributeType,
           ftype == .typeSymbolicLink {
            throw BridgeError.operationFailed("Refusing symlinked iWork archive")
        }
        let (code, listData) = try runProcessWithLimit(
            executablePath: "/usr/bin/unzip",
            arguments: ["-l", zipPath],
            timeoutSeconds: 10.0,
            maxOutputBytes: 4 * 1024 * 1024
        )
        guard code == 0, let listing = String(data: listData, encoding: .utf8) else {
            throw BridgeError.operationFailed("Failed to inspect iWork archive")
        }
        var totalDeclared: Int64 = 0
        for line in listing.split(separator: "\n") {
            let trimmed = line.trimmingCharacters(in: .whitespaces)
            let parts = trimmed.split(whereSeparator: { $0.isWhitespace })
            guard parts.count >= 4, let sizeVal = Int64(parts[0]) else { continue }
            totalDeclared = totalDeclared.addingReportingOverflow(sizeVal).partialValue
            if sizeVal > Int64(maxContainerBytes) || totalDeclared > Int64(maxContainerBytes) {
                throw BridgeError.operationFailed("iWork container exceeds 256 MiB safety limit")
            }
        }
    }

    private static func convertIWork(inputPath: String, inExt: String, format: String, outputPath: String) throws -> [String: Any] {
        let appName: String
        let appleFormat: String
        switch inExt {
        case "pages":
            appName = "Pages"
            switch format {
            case "PDF": appleFormat = "PDF"
            case "DOCX": appleFormat = "Microsoft Word"
            case "EPUB": appleFormat = "EPUB"
            case "RTF": appleFormat = "RTF"
            case "TXT": appleFormat = "unformatted text"
            default: throw BridgeError.invalidArguments("Pages cannot export to \(format)")
            }
        case "numbers":
            appName = "Numbers"
            switch format {
            case "PDF": appleFormat = "PDF"
            case "XLSX": appleFormat = "Microsoft Excel"
            case "CSV": appleFormat = "CSV"
            default: throw BridgeError.invalidArguments("Numbers cannot export to \(format)")
            }
        case "key":
            appName = "Keynote"
            switch format {
            case "PDF": appleFormat = "PDF"
            case "PPTX": appleFormat = "Microsoft PowerPoint"
            default: throw BridgeError.invalidArguments("Keynote cannot export to \(format)")
            }
        default:
            throw BridgeError.invalidArguments("Unknown iWork extension: \(inExt)")
        }

        guard !FileManager.default.fileExists(atPath: outputPath),
              (try? FileManager.default.attributesOfItem(atPath: outputPath)) == nil else {
            throw BridgeError.operationFailed("Refusing to overwrite existing output: \(outputPath)")
        }

        if let inAttrs = try? FileManager.default.attributesOfItem(atPath: inputPath),
           let inType = inAttrs[.type] as? FileAttributeType,
           inType == .typeSymbolicLink {
            throw BridgeError.operationFailed("Refusing symlinked iWork input")
        }

        var isDir: ObjCBool = false
        let inputExists = FileManager.default.fileExists(atPath: inputPath, isDirectory: &isDir)
        guard inputExists else {
            throw BridgeError.operationFailed("Input iWork file does not exist: \(inputPath)")
        }
        if !isDir.boolValue {
            try verifyZipPreviewWithinLimit(inputPath)
        }

        let bundleId = "com.apple.iWork.\(appName)"
        if NSWorkspace.shared.urlForApplication(withBundleIdentifier: bundleId) != nil {
            let escapedIn = inputPath
                .replacingOccurrences(of: "\\", with: "\\\\")
                .replacingOccurrences(of: "\"", with: "\\\"")
            let escapedOut = outputPath
                .replacingOccurrences(of: "\\", with: "\\\\")
                .replacingOccurrences(of: "\"", with: "\\\"")
            let script = """
            with timeout of 25 seconds
                tell application "\(appName)"
                    set doc to open POSIX file "\(escapedIn)"
                    export doc to POSIX file "\(escapedOut)" as \(appleFormat)
                    close doc saving no
                end tell
            end timeout
            """
            let (_, err) = FinderBridge.runAppleScript(script, timeoutSeconds: 26.0)
            if err == nil && FileManager.default.fileExists(atPath: outputPath) {
                return ["ok": true, "engine": appName, "output": outputPath]
            }
        }

        // Fallback: if format is PDF and QuickLook/Preview.pdf exists inside iWork package/zip
        if format == "PDF" {
            if isDir.boolValue {
                let previewInsidePkg = (inputPath as NSString).appendingPathComponent("QuickLook/Preview.pdf")
                if FileManager.default.fileExists(atPath: previewInsidePkg) {
                    let attrs = try FileManager.default.attributesOfItem(atPath: previewInsidePkg)
                    if let ftype = attrs[.type] as? FileAttributeType, ftype == .typeSymbolicLink {
                        throw BridgeError.operationFailed("Refusing symlinked iWork Preview.pdf")
                    }
                    let size = (attrs[.size] as? NSNumber)?.intValue ?? 0
                    if size <= 0 || size > maxContainerBytes {
                        throw BridgeError.operationFailed("iWork Preview.pdf exceeds 256 MiB safety limit")
                    }
                    let data = try Data(contentsOf: URL(fileURLWithPath: previewInsidePkg))
                    guard data.starts(with: Data("%PDF-".utf8)) else {
                        throw BridgeError.operationFailed("iWork Preview.pdf is not a valid PDF")
                    }
                    try data.write(to: URL(fileURLWithPath: outputPath), options: .withoutOverwriting)
                    return ["ok": true, "engine": "iwork-preview", "output": outputPath]
                }
            } else {
                let (code, data) = try runProcessWithLimit(
                    executablePath: "/usr/bin/unzip",
                    arguments: ["-p", inputPath, "QuickLook/Preview.pdf"],
                    timeoutSeconds: 15.0,
                    maxOutputBytes: maxContainerBytes
                )
                if code == 0 && !data.isEmpty && data.starts(with: Data("%PDF-".utf8)) {
                    try data.write(to: URL(fileURLWithPath: outputPath), options: .withoutOverwriting)
                    return ["ok": true, "engine": "iwork-preview", "output": outputPath]
                }
            }
        }

        throw BridgeError.operationFailed("\(appName) is not installed or failed to export \(inExt) to \(format)")
    }

    static func createIWorkDocument(kind: String, outputPath: String) throws -> [String: Any] {
        let appName: String
        switch kind.lowercased() {
        case "pages": appName = "Pages"
        case "numbers": appName = "Numbers"
        case "key", "keynote": appName = "Keynote"
        default: throw BridgeError.invalidArguments("Unknown iWork kind: \(kind)")
        }

        let bundleId = "com.apple.iWork.\(appName)"
        guard NSWorkspace.shared.urlForApplication(withBundleIdentifier: bundleId) != nil else {
            throw BridgeError.operationFailed("\(appName).app is not installed")
        }

        let escapedOut = outputPath
            .replacingOccurrences(of: "\\", with: "\\\\")
            .replacingOccurrences(of: "\"", with: "\\\"")
        let script = """
        with timeout of 25 seconds
            tell application "\(appName)"
                set newDoc to make new document
                save newDoc in POSIX file "\(escapedOut)"
                close newDoc saving no
            end tell
        end timeout
        """
        let (_, err) = FinderBridge.runAppleScript(script, timeoutSeconds: 26.0)
        if let err = err {
            throw BridgeError.operationFailed("\(appName) failed to create document: \(err)")
        }
        guard FileManager.default.fileExists(atPath: outputPath) else {
            throw BridgeError.operationFailed("\(appName) did not produce output at \(outputPath)")
        }
        return ["ok": true, "engine": appName, "output": outputPath]
    }

    // MARK: - Image conversion via ImageIO (HEIC, AVIF, ICNS, PNG, JPG, TIFF, BMP, GIF)
    private static func normalizeOrientedImage(_ cgImage: CGImage, orientation: UInt32, flattenAlpha: Bool) -> CGImage? {
        let w = cgImage.width
        let h = cgImage.height
        let swapAxes = orientation >= 5 && orientation <= 8
        let outW = swapAxes ? h : w
        let outH = swapAxes ? w : h

        guard let colorSpace = CGColorSpace(name: CGColorSpace.sRGB) else { return nil }
        let bitmapInfo: UInt32 = flattenAlpha
            ? CGImageAlphaInfo.noneSkipLast.rawValue
            : CGImageAlphaInfo.premultipliedLast.rawValue

        guard let ctx = CGContext(
            data: nil,
            width: outW,
            height: outH,
            bitsPerComponent: 8,
            bytesPerRow: 0,
            space: colorSpace,
            bitmapInfo: bitmapInfo
        ) else {
            return nil
        }

        if flattenAlpha {
            ctx.setFillColor(CGColor.white)
            ctx.fill(CGRect(x: 0, y: 0, width: outW, height: outH))
        }

        let transform: CGAffineTransform
        switch orientation {
        case 2:
            transform = CGAffineTransform(a: -1, b: 0, c: 0, d: 1, tx: CGFloat(w), ty: 0)
        case 3:
            transform = CGAffineTransform(a: -1, b: 0, c: 0, d: -1, tx: CGFloat(w), ty: CGFloat(h))
        case 4:
            transform = CGAffineTransform(a: 1, b: 0, c: 0, d: -1, tx: 0, ty: CGFloat(h))
        case 5:
            transform = CGAffineTransform(a: 0, b: -1, c: -1, d: 0, tx: CGFloat(h), ty: CGFloat(w))
        case 6:
            transform = CGAffineTransform(a: 0, b: -1, c: 1, d: 0, tx: 0, ty: CGFloat(w))
        case 7:
            transform = CGAffineTransform(a: 0, b: 1, c: 1, d: 0, tx: 0, ty: 0)
        case 8:
            transform = CGAffineTransform(a: 0, b: 1, c: -1, d: 0, tx: CGFloat(h), ty: 0)
        default:
            transform = .identity
        }

        ctx.concatenate(transform)
        ctx.draw(cgImage, in: CGRect(x: 0, y: 0, width: w, height: h))
        return ctx.makeImage()
    }

    static func convertImage(
        inputPath: String,
        format: String,
        outputPath: String,
        quality: Double = 0.92,
        preserveExif: Bool = true,
        stripGps: Bool = false
    ) throws -> [String: Any] {
        let (rawImage, orientation, srcProps) = try decodeCGImageAndProps(path: inputPath)

        let fmtUpper = format.uppercased()
        let utType: UTType
        switch fmtUpper {
        case "PNG": utType = .png
        case "JPG", "JPEG": utType = .jpeg
        case "HEIC": utType = .heic
        case "TIFF", "TIF": utType = .tiff
        case "BMP": utType = .bmp
        case "GIF": utType = .gif
        case "ICNS": utType = .icns
        default:
            throw BridgeError.invalidArguments("Unsupported ImageIO output format: \(format)")
        }

        let flattenAlpha = (fmtUpper == "JPG" || fmtUpper == "JPEG" || fmtUpper == "BMP")
        let nonRgbSpace = rawImage.colorSpace?.model != .rgb
        var finalImage: CGImage
        if orientation != 1 || flattenAlpha || nonRgbSpace {
            finalImage = normalizeOrientedImage(rawImage, orientation: orientation, flattenAlpha: flattenAlpha) ?? rawImage
        } else {
            finalImage = rawImage
        }

        if fmtUpper == "ICNS" {
            let maxDim = max(finalImage.width, finalImage.height)
            let validSizes = [16, 32, 64, 128, 256, 512]
            let targetSide = validSizes.first(where: { $0 >= maxDim }) ?? 512
            if finalImage.width != targetSide || finalImage.height != targetSide {
                if let cs = CGColorSpace(name: CGColorSpace.sRGB),
                   let ctx = CGContext(
                    data: nil,
                    width: targetSide,
                    height: targetSide,
                    bitsPerComponent: 8,
                    bytesPerRow: 0,
                    space: cs,
                    bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue
                   ) {
                    let scale = min(CGFloat(targetSide) / CGFloat(finalImage.width), CGFloat(targetSide) / CGFloat(finalImage.height))
                    let drawW = CGFloat(finalImage.width) * scale
                    let drawH = CGFloat(finalImage.height) * scale
                    let drawRect = CGRect(
                        x: (CGFloat(targetSide) - drawW) / 2.0,
                        y: (CGFloat(targetSide) - drawH) / 2.0,
                        width: drawW,
                        height: drawH
                    )
                    ctx.interpolationQuality = .high
                    ctx.draw(finalImage, in: drawRect)
                    if let scaled = ctx.makeImage() {
                        finalImage = scaled
                    }
                }
            }
        }

        let outURL = URL(fileURLWithPath: outputPath)
        guard let dest = CGImageDestinationCreateWithURL(outURL as CFURL, utType.identifier as CFString, 1, nil) else {
            throw BridgeError.operationFailed("Failed to create ImageIO destination for \(fmtUpper)")
        }

        var props: [CFString: Any] = [:]
        if preserveExif, let srcProps = srcProps {
            let metadataKeys: [CFString] = [
                kCGImagePropertyExifDictionary,
                kCGImagePropertyExifAuxDictionary,
                kCGImagePropertyTIFFDictionary,
                kCGImagePropertyIPTCDictionary,
                kCGImagePropertyGPSDictionary,
            ]
            for key in metadataKeys {
                if key == kCGImagePropertyGPSDictionary && stripGps {
                    continue
                }
                if let dict = srcProps[key] {
                    if key == kCGImagePropertyTIFFDictionary, var tiffDict = dict as? [CFString: Any] {
                        tiffDict[kCGImagePropertyTIFFOrientation] = 1
                        props[key] = tiffDict
                    } else {
                        props[key] = dict
                    }
                }
            }
        }

        props[kCGImagePropertyOrientation] = 1
        if fmtUpper == "JPG" || fmtUpper == "JPEG" || fmtUpper == "HEIC" {
            props[kCGImageDestinationLossyCompressionQuality] = quality
        }
        CGImageDestinationAddImage(dest, finalImage, props as CFDictionary)
        guard CGImageDestinationFinalize(dest) else {
            throw BridgeError.operationFailed("ImageIO failed to write \(outputPath)")
        }
        return ["ok": true, "output": outputPath, "width": finalImage.width, "height": finalImage.height]
    }

    static func removeBackground(inputPath: String, outputPath: String) throws -> [String: Any] {
        guard !FileManager.default.fileExists(atPath: outputPath),
              (try? FileManager.default.attributesOfItem(atPath: outputPath)) == nil else {
            throw BridgeError.operationFailed("Refusing to overwrite existing output PNG: \(outputPath)")
        }

        let (rawImage, orientation, _) = try decodeCGImageAndProps(path: inputPath)

        let uprightImage: CGImage
        if orientation != 1 || rawImage.colorSpace?.model != .rgb {
            uprightImage = normalizeOrientedImage(rawImage, orientation: orientation, flattenAlpha: false) ?? rawImage
        } else {
            uprightImage = rawImage
        }

        guard #available(macOS 14.0, *) else {
            throw BridgeError.operationFailed("Vision background removal requires macOS 14.0 or newer")
        }

        let request = VNGenerateForegroundInstanceMaskRequest()
        let handler = VNImageRequestHandler(cgImage: uprightImage, options: [:])
        try handler.perform([request])

        guard let observation = request.results?.first, !observation.allInstances.isEmpty else {
            throw BridgeError.operationFailed("No foreground subject detected in image")
        }

        let maskPixelBuffer = try observation.generateScaledMaskForImage(
            forInstances: observation.allInstances,
            from: handler
        )

        let width = uprightImage.width
        let height = uprightImage.height
        guard width > 0, height > 0, let srgb = CGColorSpace(name: CGColorSpace.sRGB) else {
            throw BridgeError.operationFailed("Invalid image dimensions for background removal")
        }

        // Mask canopy aligned to the source extent, then rasterized once to 8-bit.
        let inputCI = CIImage(cgImage: uprightImage)
        var maskCI = CIImage(cvPixelBuffer: maskPixelBuffer)
        if maskCI.extent.size != inputCI.extent.size || maskCI.extent.origin != inputCI.extent.origin {
            let sx = inputCI.extent.width / max(1.0, maskCI.extent.width)
            let sy = inputCI.extent.height / max(1.0, maskCI.extent.height)
            maskCI = maskCI
                .transformed(by: CGAffineTransform(translationX: -maskCI.extent.origin.x, y: -maskCI.extent.origin.y))
                .transformed(by: CGAffineTransform(scaleX: sx, y: sy))
                .transformed(by: CGAffineTransform(translationX: inputCI.extent.origin.x, y: inputCI.extent.origin.y))
        }

        let ciCtx = CIContext(options: [.workingColorSpace: srgb])
        var maskBytes = [UInt8](repeating: 0, count: width * height * 4)
        ciCtx.render(
            maskCI,
            toBitmap: &maskBytes,
            rowBytes: width * 4,
            bounds: inputCI.extent,
            format: .RGBA8,
            colorSpace: srgb
        )

        // Source pixels, premultiplied sRGB (unpremultiplied when consumed).
        var srcBytes = [UInt8](repeating: 0, count: width * height * 4)
        let drewSource = srcBytes.withUnsafeMutableBytes { raw -> Bool in
            guard let ctx = CGContext(
                data: raw.baseAddress,
                width: width,
                height: height,
                bitsPerComponent: 8,
                bytesPerRow: width * 4,
                space: srgb,
                bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue
            ) else { return false }
            ctx.draw(uprightImage, in: CGRect(x: 0, y: 0, width: width, height: height))
            return true
        }
        guard drewSource else {
            throw BridgeError.operationFailed("Failed to rasterize source image for background removal")
        }

        // Edge-aware alpha refinement followed by edge color decontamination.
        let refinedAlpha = refineCutoutAlpha(
            maskBytes: maskBytes,
            srcBytes: srcBytes,
            width: width,
            height: height
        )
        let outBytes = decontaminateCutoutEdges(
            alpha: refinedAlpha,
            srcBytes: srcBytes,
            width: width,
            height: height
        )

        guard let provider = CGDataProvider(data: Data(outBytes) as CFData),
              let outCG = CGImage(
                width: width,
                height: height,
                bitsPerComponent: 8,
                bitsPerPixel: 32,
                bytesPerRow: width * 4,
                space: srgb,
                bitmapInfo: CGBitmapInfo(rawValue: CGImageAlphaInfo.premultipliedLast.rawValue),
                provider: provider,
                decode: nil,
                shouldInterpolate: false,
                intent: .defaultIntent
              ) else {
            throw BridgeError.operationFailed("Failed to build cutout CGImage")
        }

        let outURL = URL(fileURLWithPath: outputPath)
        guard let dest = CGImageDestinationCreateWithURL(outURL as CFURL, UTType.png.identifier as CFString, 1, nil) else {
            throw BridgeError.operationFailed("Failed to create ImageIO PNG destination")
        }
        let outProps: [CFString: Any] = [kCGImagePropertyOrientation: 1]
        CGImageDestinationAddImage(dest, outCG, outProps as CFDictionary)
        guard CGImageDestinationFinalize(dest) else {
            throw BridgeError.operationFailed("ImageIO failed to finalize cutout PNG: \(outputPath)")
        }

        return [
            "ok": true,
            "output": outputPath,
            "width": outCG.width,
            "height": outCG.height,
            "instances": observation.allInstances.count
        ]
    }

    // MARK: - Background removal: mask refinement + edge decontamination

    /// Separable box blur using clamped borders; O(pixels) regardless of radius.
    private static func boxBlurFloat(_ src: [Float], width: Int, height: Int, radius: Int) -> [Float] {
        let r = max(0, radius)
        if r == 0 { return src }
        let win = Float(2 * r + 1)
        var tmp = [Float](repeating: 0, count: width * height)
        var out = [Float](repeating: 0, count: width * height)

        for y in 0..<height {
            let row = y * width
            var sum: Float = 0
            for x in -r...r { sum += src[row + min(max(x, 0), width - 1)] }
            for x in 0..<width {
                tmp[row + x] = sum / win
                sum += src[row + min(x + r + 1, width - 1)] - src[row + max(x - r, 0)]
            }
        }
        for x in 0..<width {
            var sum: Float = 0
            for y in -r...r { sum += tmp[min(max(y, 0), height - 1) * width + x] }
            for y in 0..<height {
                out[y * width + x] = sum / win
                sum += tmp[min(y + r + 1, height - 1) * width + x] - tmp[max(y - r, 0) * width + x]
            }
        }
        return out
    }

    /// Exact squared Euclidean distance transform, 1D pass (Felzenszwalb & Huttenlocher).
    private static func edt1D(_ f: [Float]) -> [Float] {
        let n = f.count
        var d = [Float](repeating: 0, count: n)
        var v = [Int](repeating: 0, count: n)
        var z = [Float](repeating: 0, count: n + 1)
        var k = 0
        v[0] = 0
        z[0] = -.infinity
        z[1] = .infinity
        if n > 1 {
            for q in 1..<n {
                var s = ((f[q] + Float(q * q)) - (f[v[k]] + Float(v[k] * v[k]))) / Float(2 * q - 2 * v[k])
                while s <= z[k] {
                    k -= 1
                    s = ((f[q] + Float(q * q)) - (f[v[k]] + Float(v[k] * v[k]))) / Float(2 * q - 2 * v[k])
                }
                k += 1
                v[k] = q
                z[k] = s
                z[k + 1] = .infinity
            }
        }
        k = 0
        for q in 0..<n {
            while z[k + 1] < Float(q) { k += 1 }
            d[q] = Float((q - v[k]) * (q - v[k])) + f[v[k]]
        }
        return d
    }

    /// Euclidean distance (in pixels) to the nearest seed pixel.
    private static func euclideanDistance(_ seeds: [Bool], width: Int, height: Int) -> [Float] {
        let n = width * height
        var grid = [Float](repeating: .infinity, count: n)
        for i in 0..<n where seeds[i] { grid[i] = 0 }
        var row = [Float](repeating: 0, count: width)
        for y in 0..<height {
            for x in 0..<width { row[x] = grid[y * width + x] }
            let d = edt1D(row)
            for x in 0..<width { grid[y * width + x] = d[x] }
        }
        var col = [Float](repeating: 0, count: height)
        for x in 0..<width {
            for y in 0..<height { col[y] = grid[y * width + x] }
            let d = edt1D(col)
            for y in 0..<height { grid[y * width + x] = d[y] }
        }
        for i in 0..<n { grid[i] = grid[i].squareRoot() }
        return grid
    }

    /// Narrows Vision's soft mask onto a crisp edge at the 0.5 level set while
    /// keeping fractional alpha and thin structures (which a plain threshold
    /// would erase).
    private static func refineCutoutAlpha(
        maskBytes: [UInt8],
        srcBytes: [UInt8],
        width: Int,
        height: Int
    ) -> [Float] {
        let n = width * height
        var mask = [Float](repeating: 0, count: n)
        var luma = [Float](repeating: 0, count: n)
        for i in 0..<n {
            let p = i * 4
            mask[i] = Float(maskBytes[p]) / 255.0
            let a = Float(srcBytes[p + 3]) / 255.0
            if a > 0 {
                let r = Float(srcBytes[p]) / 255.0 / a
                let g = Float(srcBytes[p + 1]) / 255.0 / a
                let b = Float(srcBytes[p + 2]) / 255.0 / a
                luma[i] = 0.299 * r + 0.587 * g + 0.114 * b
            }
        }

        // Signed distance to the silhouette boundary, rebuilt from the mask core.
        var inside = [Bool](repeating: false, count: n)
        var outside = [Bool](repeating: true, count: n)
        for i in 0..<n {
            inside[i] = mask[i] >= 0.5
            outside[i] = !inside[i]
        }
        let distIn = euclideanDistance(outside, width: width, height: height)  // distance of foreground px to background
        let distOut = euclideanDistance(inside, width: width, height: height)  // distance of background px to foreground

        // Anti-aliased edge: the 0.5 isocontour sits halfway between the last
        // foreground and first background pixel, so shrink distances by 0.5 px.
        // A ~2 px ramp keeps fractional alpha instead of a hard binary edge.
        let edgeWidth: Float = 2.0
        var alpha = [Float](repeating: 0, count: n)
        for i in 0..<n {
            let signed = inside[i] ? (distIn[i] - 0.5) : -(distOut[i] - 0.5)
            alpha[i] = min(1, max(0, 0.5 + signed / edgeWidth))
        }

        // Only narrow ramps that are genuinely too wide: Vision's mask is already
        // tight on clean edges but can span tens of pixels on textured ones. The
        // mask ramp width is compared against the source image's own edge width,
        // so legitimately soft (defocused) edges are left soft.
        var maskGrad = [Float](repeating: 0, count: n)
        var lumaGrad = [Float](repeating: 0, count: n)
        if width > 2 && height > 2 {
            for y in 1..<(height - 1) {
                for x in 1..<(width - 1) {
                    let i = y * width + x
                    let mgx = mask[i + 1] - mask[i - 1]
                    let mgy = mask[i + width] - mask[i - width]
                    maskGrad[i] = (mgx * mgx + mgy * mgy).squareRoot()
                    let lgx = luma[i + 1] - luma[i - 1]
                    let lgy = luma[i + width] - luma[i - width]
                    lumaGrad[i] = (lgx * lgx + lgy * lgy).squareRoot()
                }
            }
        }
        let maskPeak = maxFilter(maskGrad, width: width, height: height, radius: 4)
        let lumaPeak = maxFilter(lumaGrad, width: width, height: height, radius: 4)
        for i in 0..<n {
            // Central difference spans 2 px, so |grad| ~= 2 / rampWidth.
            let maskWidth = maskPeak[i] > 0.004 ? 2.0 / maskPeak[i] : 999
            let imageWidth = lumaPeak[i] > 0.01 ? 2.0 / lumaPeak[i] : 999
            let target = max(3.0, imageWidth)
            let t = min(1, max(0, (maskWidth - target) / 5.0))
            alpha[i] = (1 - t) * mask[i] + t * alpha[i]
        }

        // Thin-structure protection: where the raw mask peaks low (wires, struts,
        // antenna-like details) keep the raw mask instead of the reconstructed edge.
        let peak = maxFilter(mask, width: width, height: height, radius: 3)
        for i in 0..<n {
            let thin = min(1, max(0, (0.6 - peak[i]) / 0.4))
            var a = max(alpha[i], mask[i] * thin)
            if a < 0.02 { a = 0 }  // remove sub-2% haze far from the subject
            alpha[i] = a
        }
        return alpha
    }

    /// Separable window maximum (thin-structure detector).
    private static func maxFilter(_ src: [Float], width: Int, height: Int, radius: Int) -> [Float] {
        let r = max(0, radius)
        if r == 0 { return src }
        var tmp = [Float](repeating: 0, count: width * height)
        var out = [Float](repeating: 0, count: width * height)
        for y in 0..<height {
            let row = y * width
            for x in 0..<width {
                var m: Float = 0
                for dx in -r...r { m = max(m, src[row + min(max(x + dx, 0), width - 1)]) }
                tmp[row + x] = m
            }
        }
        for x in 0..<width {
            for y in 0..<height {
                var m: Float = 0
                for dy in -r...r { m = max(m, tmp[min(max(y + dy, 0), height - 1) * width + x]) }
                out[y * width + x] = m
            }
        }
        return out
    }

    /// Removes background color spilled into partially transparent edge pixels:
    /// F = (C - (1 - a) * B) / a, with B estimated from the transparent side.
    private static func decontaminateCutoutEdges(
        alpha: [Float],
        srcBytes: [UInt8],
        width: Int,
        height: Int
    ) -> [UInt8] {
        let n = width * height
        var wR = [Float](repeating: 0, count: n)
        var wG = wR
        var wB = wR
        var wW = wR
        for i in 0..<n {
            let p = i * 4
            let a = alpha[i]
            let sa = Float(srcBytes[p + 3]) / 255.0
            let wgt = 1 - a
            if sa > 0, wgt > 0 {
                wR[i] = Float(srcBytes[p]) / 255.0 / sa * wgt
                wG[i] = Float(srcBytes[p + 1]) / 255.0 / sa * wgt
                wB[i] = Float(srcBytes[p + 2]) / 255.0 / sa * wgt
            }
            wW[i] = wgt
        }
        let blurR = boxBlurFloat(wR, width: width, height: height, radius: 24)
        let blurG = boxBlurFloat(wG, width: width, height: height, radius: 24)
        let blurB = boxBlurFloat(wB, width: width, height: height, radius: 24)
        let blurW = boxBlurFloat(wW, width: width, height: height, radius: 24)

        var out = [UInt8](repeating: 0, count: n * 4)
        for i in 0..<n {
            let a = alpha[i]
            if a <= 0.004 { continue }
            let p = i * 4
            let sa = Float(srcBytes[p + 3]) / 255.0
            if sa <= 0 { continue }
            var r = Float(srcBytes[p]) / 255.0 / sa
            var g = Float(srcBytes[p + 1]) / 255.0 / sa
            var b = Float(srcBytes[p + 2]) / 255.0 / sa

            if a < 0.999 && blurW[i] > 0.02 {
                // Full unmix from a=0.4 up; below that the 1/a amplification is
                // mostly quantization noise and the pixel is barely visible.
                let strength = min(1, a / 0.4)
                let br = blurR[i] / blurW[i]
                let bg = blurG[i] / blurW[i]
                let bb = blurB[i] / blurW[i]
                r += strength * ((r - (1 - a) * br) / a - r)
                g += strength * ((g - (1 - a) * bg) / a - g)
                b += strength * ((b - (1 - a) * bb) / a - b)
            }
            r = min(1, max(0, r))
            g = min(1, max(0, g))
            b = min(1, max(0, b))

            out[p] = UInt8(min(255, max(0, (r * a * 255).rounded())))
            out[p + 1] = UInt8(min(255, max(0, (g * a * 255).rounded())))
            out[p + 2] = UInt8(min(255, max(0, (b * a * 255).rounded())))
            out[p + 3] = UInt8(min(255, max(0, (a * 255).rounded())))
        }
        return out
    }

    // MARK: - AVFoundation Native Media Export
    private static func convertVideoToGIF(inURL: URL, outURL: URL) throws -> [String: Any] {
        let asset = AVURLAsset(url: inURL)
        let sem = DispatchSemaphore(value: 0)
        var gifError: Error?
        var totalFramesWritten = 0

        Task {
            do {
                let durationCM = try await asset.load(.duration)
                let durationSecs = max(0.2, min(15.0, CMTimeGetSeconds(durationCM)))
                let fps = 12.0
                let frameCount = max(1, min(180, Int((durationSecs * fps).rounded())))
                let frameDelay = 1.0 / fps

                let generator = AVAssetImageGenerator(asset: asset)
                generator.appliesPreferredTrackTransform = true
                generator.maximumSize = CGSize(width: 480, height: 480)
                generator.requestedTimeToleranceBefore = CMTime(seconds: 0.05, preferredTimescale: 600)
                generator.requestedTimeToleranceAfter = CMTime(seconds: 0.05, preferredTimescale: 600)

                var frames: [CGImage] = []
                frames.reserveCapacity(frameCount)
                for idx in 0..<frameCount {
                    let t = CMTime(seconds: Double(idx) * frameDelay, preferredTimescale: 600)
                    if let result = try? await generator.image(at: t) {
                        frames.append(result.image)
                    }
                }
                guard !frames.isEmpty else {
                    throw BridgeError.operationFailed("Video produced zero frames for animated GIF export")
                }

                guard let dest = CGImageDestinationCreateWithURL(
                    outURL as CFURL,
                    UTType.gif.identifier as CFString,
                    frames.count,
                    nil
                ) else {
                    throw BridgeError.operationFailed("Failed to create animated GIF destination")
                }

                let fileProps: [CFString: Any] = [
                    kCGImagePropertyGIFDictionary: [
                        kCGImagePropertyGIFLoopCount: 0
                    ]
                ]
                CGImageDestinationSetProperties(dest, fileProps as CFDictionary)

                let frameProps: [CFString: Any] = [
                    kCGImagePropertyGIFDictionary: [
                        kCGImagePropertyGIFDelayTime: frameDelay
                    ]
                ]
                for img in frames {
                    CGImageDestinationAddImage(dest, img, frameProps as CFDictionary)
                }
                guard CGImageDestinationFinalize(dest) else {
                    throw BridgeError.operationFailed("Failed to finalize animated GIF")
                }
                totalFramesWritten = frames.count
            } catch {
                gifError = error
            }
            sem.signal()
        }
        sem.wait()

        if let err = gifError {
            throw BridgeError.operationFailed(err.localizedDescription)
        }
        return ["ok": true, "output": outURL.path, "frames": totalFramesWritten]
    }

    private static func convertAudioViaExtAudioFile(inURL: URL, format: String, outURL: URL) throws -> [String: Any] {
        var inExt: ExtAudioFileRef?
        let openStatus = ExtAudioFileOpenURL(inURL as CFURL, &inExt)
        guard openStatus == noErr, let inRef = inExt else {
            throw BridgeError.operationFailed("Could not open audio file via ExtAudioFile (\(openStatus)): \(inURL.path)")
        }
        defer { ExtAudioFileDispose(inRef) }

        var srcDesc = AudioStreamBasicDescription()
        var asbdSize = UInt32(MemoryLayout<AudioStreamBasicDescription>.size)
        let fmtStatus = ExtAudioFileGetProperty(inRef, kExtAudioFileProperty_FileDataFormat, &asbdSize, &srcDesc)
        guard fmtStatus == noErr else {
            throw BridgeError.operationFailed("Could not inspect audio format (\(fmtStatus)): \(inURL.path)")
        }

        let sampleRate = srcDesc.mSampleRate > 0 ? srcDesc.mSampleRate : 44100.0
        let channels = max(1, srcDesc.mChannelsPerFrame)
        let bytesPerFrame = 2 * channels
        var clientDesc = AudioStreamBasicDescription(
            mSampleRate: sampleRate,
            mFormatID: kAudioFormatLinearPCM,
            mFormatFlags: kAudioFormatFlagIsSignedInteger | kAudioFormatFlagIsPacked,
            mBytesPerPacket: bytesPerFrame,
            mFramesPerPacket: 1,
            mBytesPerFrame: bytesPerFrame,
            mChannelsPerFrame: channels,
            mBitsPerChannel: 16,
            mReserved: 0
        )

        let setInClientStatus = ExtAudioFileSetProperty(inRef, kExtAudioFileProperty_ClientDataFormat, asbdSize, &clientDesc)
        guard setInClientStatus == noErr else {
            throw BridgeError.operationFailed("Failed to configure PCM decoder format (\(setInClientStatus))")
        }

        // Buffer up to 4608 frames before opening output so short (<4608 frame) inputs choose a matching FLAC block size.
        let prefillCap: UInt32 = 4608
        let prefillBytes = Int(prefillCap * bytesPerFrame)
        let prefillBuf = UnsafeMutableRawPointer.allocate(byteCount: prefillBytes, alignment: 4)
        defer { prefillBuf.deallocate() }
        prefillBuf.initializeMemory(as: UInt8.self, repeating: 0, count: prefillBytes)

        var prefillFrames: UInt32 = 0
        while prefillFrames < prefillCap {
            let remaining = prefillCap - prefillFrames
            let offsetPtr = prefillBuf.advanced(by: Int(prefillFrames * bytesPerFrame))
            var nFrames = remaining
            var abl = AudioBufferList(
                mNumberBuffers: 1,
                mBuffers: AudioBuffer(
                    mNumberChannels: channels,
                    mDataByteSize: remaining * bytesPerFrame,
                    mData: offsetPtr
                )
            )
            let readErr = ExtAudioFileRead(inRef, &nFrames, &abl)
            if readErr != noErr {
                throw BridgeError.operationFailed("Failed reading audio frames (\(readErr))")
            }
            if nFrames == 0 {
                break
            }
            prefillFrames += nFrames
        }

        guard prefillFrames > 0 else {
            throw BridgeError.operationFailed("Audio file contains no decodable frames: \(inURL.path)")
        }

        let fmtUpper = format.uppercased()
        let fileTypeID: AudioFileTypeID
        var dstDesc: AudioStreamBasicDescription
        var initialFramesToWrite = prefillFrames

        switch fmtUpper {
        case "FLAC":
            fileTypeID = kAudioFileFLACType
            let blockSize: UInt32
            if prefillFrames >= 4608 {
                blockSize = 4608
            } else if prefillFrames >= 1152 {
                blockSize = 1152
            } else if prefillFrames >= 576 {
                blockSize = 576
            } else {
                blockSize = 192
                if prefillFrames < 192 {
                    initialFramesToWrite = 192
                }
            }
            dstDesc = AudioStreamBasicDescription(
                mSampleRate: sampleRate,
                mFormatID: kAudioFormatFLAC,
                mFormatFlags: 0,
                mBytesPerPacket: 0,
                mFramesPerPacket: blockSize,
                mBytesPerFrame: 0,
                mChannelsPerFrame: channels,
                mBitsPerChannel: 0,
                mReserved: 0
            )
        case "CAF":
            fileTypeID = kAudioFileCAFType
            dstDesc = clientDesc
        default:
            throw BridgeError.invalidArguments("ExtAudioFile audio export does not support \(format)")
        }

        var outExt: ExtAudioFileRef?
        let createStatus = ExtAudioFileCreateWithURL(
            outURL as CFURL,
            fileTypeID,
            &dstDesc,
            nil,
            AudioFileFlags.eraseFile.rawValue,
            &outExt
        )
        guard createStatus == noErr, let outRef = outExt else {
            throw BridgeError.operationFailed("Failed creating \(fmtUpper) audio output (\(createStatus)): \(outURL.path)")
        }

        var disposed = false
        defer {
            if !disposed {
                ExtAudioFileDispose(outRef)
            }
        }

        let setOutClientStatus = ExtAudioFileSetProperty(outRef, kExtAudioFileProperty_ClientDataFormat, asbdSize, &clientDesc)
        guard setOutClientStatus == noErr else {
            try? FileManager.default.removeItem(at: outURL)
            throw BridgeError.operationFailed("Failed to configure \(fmtUpper) encoder format (\(setOutClientStatus))")
        }

        var initialABL = AudioBufferList(
            mNumberBuffers: 1,
            mBuffers: AudioBuffer(
                mNumberChannels: channels,
                mDataByteSize: initialFramesToWrite * bytesPerFrame,
                mData: prefillBuf
            )
        )
        let firstWriteErr = ExtAudioFileWrite(outRef, initialFramesToWrite, &initialABL)
        guard firstWriteErr == noErr else {
            try? FileManager.default.removeItem(at: outURL)
            throw BridgeError.operationFailed("Failed writing \(fmtUpper) initial frames (\(firstWriteErr))")
        }

        var totalWritten: UInt64 = UInt64(initialFramesToWrite)
        if prefillFrames == prefillCap {
            let chunkCap: UInt32 = 4096
            let chunkBytes = Int(chunkCap * bytesPerFrame)
            let chunkBuf = UnsafeMutableRawPointer.allocate(byteCount: chunkBytes, alignment: 4)
            defer { chunkBuf.deallocate() }

            while true {
                var nFrames = chunkCap
                var abl = AudioBufferList(
                    mNumberBuffers: 1,
                    mBuffers: AudioBuffer(
                        mNumberChannels: channels,
                        mDataByteSize: UInt32(chunkBytes),
                        mData: chunkBuf
                    )
                )
                let readErr = ExtAudioFileRead(inRef, &nFrames, &abl)
                if readErr != noErr {
                    try? FileManager.default.removeItem(at: outURL)
                    throw BridgeError.operationFailed("Failed reading audio stream (\(readErr))")
                }
                if nFrames == 0 {
                    break
                }
                let writeErr = ExtAudioFileWrite(outRef, nFrames, &abl)
                if writeErr != noErr {
                    try? FileManager.default.removeItem(at: outURL)
                    throw BridgeError.operationFailed("Failed writing \(fmtUpper) frames (\(writeErr))")
                }
                totalWritten += UInt64(nFrames)
            }
        }

        disposed = true
        let disposeStatus = ExtAudioFileDispose(outRef)
        guard disposeStatus == noErr else {
            try? FileManager.default.removeItem(at: outURL)
            throw BridgeError.operationFailed("Failed finalizing \(fmtUpper) output (\(disposeStatus))")
        }

        let attrs = try? FileManager.default.attributesOfItem(atPath: outURL.path)
        let outSize = (attrs?[.size] as? NSNumber)?.intValue ?? 0
        let minSize = fmtUpper == "FLAC" ? 43 : 1
        guard outSize >= minSize else {
            try? FileManager.default.removeItem(at: outURL)
            throw BridgeError.operationFailed("\(fmtUpper) encoding produced incomplete output (\(outSize) bytes)")
        }

        return [
            "ok": true,
            "output": outURL.path,
            "frames": totalWritten,
            "engine": "ExtAudioFile"
        ]
    }

    static func convertAV(inputPath: String, format: String, outputPath: String) throws -> [String: Any] {
        let inURL = URL(fileURLWithPath: inputPath)
        let outURL = URL(fileURLWithPath: outputPath)
        let fmtUpper = format.uppercased()

        if fmtUpper == "GIF" {
            return try convertVideoToGIF(inURL: inURL, outURL: outURL)
        }
        if fmtUpper == "FLAC" || fmtUpper == "CAF" {
            return try convertAudioViaExtAudioFile(inURL: inURL, format: fmtUpper, outURL: outURL)
        }
        if fmtUpper == "M4A" && inURL.pathExtension.lowercased() == "alac" {
            return try convertM4AViaAfconvert(inURL: inURL, outURL: outURL)
        }

        let preset: String
        let fileType: AVFileType
        switch fmtUpper {
        case "M4A":
            preset = AVAssetExportPresetAppleM4A
            fileType = .m4a
        case "MP4":
            preset = AVAssetExportPresetHighestQuality
            fileType = .mp4
        case "MOV":
            preset = AVAssetExportPresetHighestQuality
            fileType = .mov
        case "M4V":
            preset = AVAssetExportPresetHighestQuality
            fileType = .m4v
        default:
            throw BridgeError.invalidArguments("AVFoundation native export does not target \(format)")
        }

        let asset = AVURLAsset(url: inURL)
        guard let exporter = AVAssetExportSession(asset: asset, presetName: preset) else {
            throw BridgeError.operationFailed("Could not initialize AVAssetExportSession for \(inputPath)")
        }
        exporter.shouldOptimizeForNetworkUse = true
        let sem = DispatchSemaphore(value: 0)
        var exportError: Error?
        Task {
            do {
                try await exporter.export(to: outURL, as: fileType)
            } catch {
                exportError = error
            }
            sem.signal()
        }
        sem.wait()

        if let err = exportError {
            throw BridgeError.operationFailed(err.localizedDescription)
        }
        return ["ok": true, "output": outputPath]
    }

    private static func convertM4AViaAfconvert(inURL: URL, outURL: URL) throws -> [String: Any] {
        let afconvertPath = "/usr/bin/afconvert"
        guard FileManager.default.isExecutableFile(atPath: afconvertPath) else {
            throw BridgeError.operationFailed("afconvert not found for ALAC -> M4A conversion")
        }
        try? FileManager.default.removeItem(at: outURL)
        let proc = Process()
        proc.executableURL = URL(fileURLWithPath: afconvertPath)
        proc.arguments = ["-f", "m4af", "-d", "aac", inURL.path, outURL.path]
        let errPipe = Pipe()
        proc.standardError = errPipe
        proc.standardOutput = Pipe()
        try proc.run()
        proc.waitUntilExit()
        guard proc.terminationStatus == 0 else {
            try? FileManager.default.removeItem(at: outURL)
            let errText = String(data: errPipe.fileHandleForReading.readDataToEndOfFile(), encoding: .utf8)?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
            throw BridgeError.operationFailed(errText.isEmpty ? "afconvert exited with status \(proc.terminationStatus)" : errText)
        }
        return ["ok": true, "output": outURL.path, "engine": "afconvert"]
    }

    // MARK: - Audio waveform peaks (Space QuickLook preview)

    /// Reads `path` with AVAudioFile, mixes channels down to a per-bucket peak (0...1),
    /// and returns the peaks plus the duration in seconds. `buckets` is clamped to 1...1024.
    static func audioPeaks(path: String, buckets: Int) throws -> [String: Any] {
        let clamped = min(1024, max(1, buckets))
        guard FileManager.default.fileExists(atPath: path) else {
            throw BridgeError.operationFailed("File does not exist: \(path)")
        }
        let url = URL(fileURLWithPath: path)
        let file: AVAudioFile
        do {
            file = try AVAudioFile(forReading: url)
        } catch {
            throw BridgeError.operationFailed("Could not open audio file: \(error.localizedDescription)")
        }
        let format = file.processingFormat
        let totalFrames = file.length
        guard totalFrames > 0, format.sampleRate > 0 else {
            throw BridgeError.operationFailed("Audio file contains no frames: \(path)")
        }
        let duration = Double(totalFrames) / format.sampleRate
        var peaks = [Double](repeating: 0, count: clamped)
        let chunkFrames: AVAudioFrameCount = 8192
        guard let buffer = AVAudioPCMBuffer(pcmFormat: format, frameCapacity: chunkFrames) else {
            throw BridgeError.operationFailed("Could not allocate audio buffer")
        }
        var framePos: Int64 = 0
        while file.framePosition < file.length {
            let remaining = file.length - file.framePosition
            let want = AVAudioFrameCount(min(Int64(chunkFrames), remaining))
            do {
                try file.read(into: buffer, frameCount: want)
            } catch {
                throw BridgeError.operationFailed("Failed reading audio: \(error.localizedDescription)")
            }
            let read = buffer.frameLength
            if read == 0 { break }
            guard let channels = buffer.floatChannelData else {
                throw BridgeError.operationFailed("Audio buffer has no float channel data")
            }
            let channelCount = Int(buffer.format.channelCount)
            let framesRead = Int(read)
            for i in 0..<framesRead {
                var peak: Float = 0
                for c in 0..<channelCount {
                    let sample = channels[c][i]
                    if sample.isFinite {
                        let magnitude = abs(sample)
                        if magnitude > peak { peak = magnitude }
                    }
                }
                if peak > 0 {
                    let frame = framePos + Int64(i)
                    var idx = Int((frame * Int64(clamped)) / totalFrames)
                    if idx < 0 { idx = 0 }
                    if idx >= clamped { idx = clamped - 1 }
                    let value = Double(min(peak, 1))
                    if value > peaks[idx] { peaks[idx] = value }
                }
            }
            framePos += Int64(read)
        }
        guard framePos > 0 else {
            throw BridgeError.operationFailed("Audio file contains no decodable frames: \(path)")
        }
        return ["ok": true, "peaks": peaks, "duration_seconds": duration, "buckets": clamped]
    }

    // MARK: - Waveform PNG (FLIP 0.6 "Waveform" tool)

    /// Draws the audio waveform of `inputPath` as vertical bars in a transparent-background PNG
    /// at `outputPath` (never overwrites). Peaks come from `audioPeaks` above; one peak bucket
    /// is stretched/compressed to one bar per pixel column. Bars are FLIP orange, opaque, with a
    /// minimum height of 1 px so silence still renders as a centre line.
    static func waveformPNG(inputPath: String, outputPath: String, width: Int, height: Int) -> [String: Any] {
        // Dimension limits mirror the audio-peaks bucket clamp: at least 1x1, at most 8192 on each side.
        guard (1...8192).contains(width), (1...8192).contains(height) else {
            return ["ok": false, "error": "waveform-png dimensions must be between 1 and 8192 pixels (got \(width)x\(height))"]
        }
        guard !FileManager.default.fileExists(atPath: outputPath),
              (try? FileManager.default.attributesOfItem(atPath: outputPath)) == nil else {
            return ["ok": false, "error": "Refusing to overwrite existing output PNG: \(outputPath)"]
        }

        let peaksResult: [String: Any]
        do {
            // One bucket per pixel column; audioPeaks clamps the request to 1024, so for
            // wider canvases the bars are upsampled from those peaks below.
            peaksResult = try audioPeaks(path: inputPath, buckets: width)
        } catch {
            return ["ok": false, "error": error.localizedDescription]
        }
        guard let peaks = peaksResult["peaks"] as? [Double], !peaks.isEmpty,
              let duration = peaksResult["duration_seconds"] as? Double else {
            return ["ok": false, "error": "Could not read audio peaks: \(inputPath)"]
        }

        guard let colorSpace = CGColorSpace(name: CGColorSpace.sRGB),
              let ctx = CGContext(
                data: nil,
                width: width,
                height: height,
                bitsPerComponent: 8,
                bytesPerRow: 0,
                space: colorSpace,
                bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue
              ) else {
            return ["ok": false, "error": "Failed to allocate waveform render context"]
        }
        // Transparent background: the context starts cleared; draw only the bars (no fill).

        // FLIP orange.
        ctx.setFillColor(CGColor(red: 1.0, green: 0.48, blue: 0.0, alpha: 1.0))
        let midY = CGFloat(height) / 2.0
        let usableH = max(1.0, CGFloat(height) - 4.0) // few-pixel margin top/bottom
        for x in 0..<width {
            let idx = min(peaks.count - 1, (x * peaks.count) / max(1, width))
            let peak = min(1.0, max(0.0, peaks[idx]))
            let barH = max(1.0, CGFloat(peak) * usableH)
            let rect = CGRect(x: CGFloat(x), y: midY - barH / 2.0, width: 1.0, height: barH)
            ctx.fill(rect)
        }

        guard let image = ctx.makeImage() else {
            return ["ok": false, "error": "Failed to render waveform image"]
        }
        let outURL = URL(fileURLWithPath: outputPath)
        guard let dest = CGImageDestinationCreateWithURL(
            outURL as CFURL,
            UTType.png.identifier as CFString,
            1,
            nil
        ) else {
            return ["ok": false, "error": "Failed to create image destination for \(outputPath)"]
        }
        CGImageDestinationAddImage(dest, image, nil)
        guard CGImageDestinationFinalize(dest) else {
            try? FileManager.default.removeItem(at: outURL)
            return ["ok": false, "error": "Failed to finalize image file \(outputPath)"]
        }

        return ["ok": true, "output": outputPath, "width": width, "height": height, "duration": duration]
    }
}
