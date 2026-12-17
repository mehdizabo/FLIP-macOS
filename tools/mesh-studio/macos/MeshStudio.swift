//
//  MeshStudio.swift
//  Mesh Studio – macOS interface for the mesh_studio command.
//
//  Build:  swiftc macos/MeshStudio.swift -o .local/ui/MeshStudio
//  Launch: ./"Mesh Studio.command"
//

import SwiftUI
import AppKit
import Combine
import UniformTypeIdentifiers

// MARK: - Info

enum AppInfo {
    static let name = "Mesh Studio"
    static let tagline = "From an image to a 3D model, entirely on your Mac"
    static let defaultOutputName = "mesh-studio-output"
}

enum Formats {
    static let images = ["png", "jpg", "jpeg", "webp"]
    static let meshes = ["obj", "glb", "gltf", "ply"]
}

// MARK: - Image intake

enum IntakeIssue: Equatable {
    case notAbsolute
    case notAFile
    case unsupported(String)

    var detail: String {
        switch self {
        case .notAbsolute: return "not an absolute path"
        case .notAFile: return "not a file"
        case .unsupported(let ext):
            return ext.isEmpty ? "unsupported format" : "unsupported format .\(ext)"
        }
    }
}

struct IntakeRejection: Equatable {
    let name: String
    let issue: IntakeIssue
}

/// Outcome of one intake: Finder drop or `--open-images` paths.
struct IntakeReport: Equatable {
    var accepted: [URL] = []
    var duplicates: [URL] = []
    var rejected: [IntakeRejection] = []

    var isEmpty: Bool { accepted.isEmpty && duplicates.isEmpty && rejected.isEmpty }
    var isWarning: Bool { !rejected.isEmpty }

    var message: String? {
        var parts: [String] = []
        if !accepted.isEmpty {
            parts.append("Added \(accepted.count) photo\(accepted.count == 1 ? "" : "s").")
        }
        if !duplicates.isEmpty {
            parts.append("\(duplicates.count) already in the list.")
        }
        for rejection in rejected.prefix(3) {
            parts.append("Skipped \(rejection.name) (\(rejection.issue.detail)).")
        }
        if rejected.count > 3 {
            parts.append("And \(rejected.count - 3) more skipped.")
        }
        return parts.isEmpty ? nil : parts.joined(separator: " ")
    }
}

/// Shared intake rules for Finder drops and `--open-images` paths: same order,
/// same validation, and never a conversion.
enum ImageIntake {
    static var fileURLType: String { UTType.fileURL.identifier }

    static func issue(for url: URL) -> IntakeIssue? {
        guard url.isFileURL else { return .notAFile }
        var isDirectory: ObjCBool = false
        if FileManager.default.fileExists(atPath: url.path, isDirectory: &isDirectory),
           isDirectory.boolValue {
            return .notAFile
        }
        guard Formats.images.contains(url.pathExtension.lowercased()) else {
            return .unsupported(url.pathExtension.lowercased())
        }
        return nil
    }

    /// Adds in incoming order, skipping duplicates and unsupported files.
    static func merge(_ urls: [URL], into existing: [URL]) -> IntakeReport {
        var report = IntakeReport()
        var seen = Set(existing.map { $0.standardizedFileURL.path })
        for url in urls {
            let candidate = url.standardizedFileURL
            if let issue = issue(for: candidate) {
                report.rejected.append(IntakeRejection(name: candidate.lastPathComponent, issue: issue))
                continue
            }
            guard seen.insert(candidate.path).inserted else {
                report.duplicates.append(candidate)
                continue
            }
            report.accepted.append(candidate)
        }
        return report
    }

    /// Decodes file URLs from drop providers, keeping provider order.
    /// Completion runs on a background queue.
    static func decodeFileURLs(
        from providers: [NSItemProvider],
        completion: @escaping ([URL]) -> Void
    ) {
        let conforming = providers.filter { $0.hasItemConformingToTypeIdentifier(fileURLType) }
        guard !conforming.isEmpty else {
            completion([])
            return
        }
        let group = DispatchGroup()
        let lock = NSLock()
        var decoded = [URL?](repeating: nil, count: conforming.count)
        for (index, provider) in conforming.enumerated() {
            group.enter()
            _ = provider.loadObject(ofClass: URL.self) { url, _ in
                lock.lock()
                decoded[index] = url
                lock.unlock()
                group.leave()
            }
        }
        group.notify(queue: .global()) {
            completion(decoded.compactMap { $0 })
        }
    }
}

enum AppPaths {
    /// Tool root (tools/mesh-studio). The launcher sets the cwd and MESH_STUDIO_ROOT.
    static var root: String {
        if let env = ProcessInfo.processInfo.environment["MESH_STUDIO_ROOT"], !env.isEmpty {
            return env
        }
        let fileManager = FileManager.default
        let cwd = fileManager.currentDirectoryPath
        if fileManager.fileExists(atPath: cwd + "/macos/MeshStudio.swift") {
            return cwd
        }
        if let executable = Bundle.main.executableURL?.resolvingSymlinksInPath() {
            var directory = executable.deletingLastPathComponent()
            for _ in 0..<6 {
                if fileManager.fileExists(
                    atPath: directory.appendingPathComponent("macos/MeshStudio.swift").path
                ) {
                    return directory.path
                }
                directory.deleteLastPathComponent()
            }
        }
        return cwd
    }
}

// MARK: - CLI options

enum StudioMode: String, CaseIterable, Identifiable, Hashable {
    case images
    case clean

    var id: String { rawValue }

    var label: String {
        switch self {
        case .images: return "From images"
        case .clean: return "Mesh cleanup"
        }
    }
}

enum MeshQuality: String, CaseIterable, Identifiable, Hashable {
    case standard
    case twoK = "2k"
    case fourK = "4k"

    var id: String { rawValue }

    var label: String {
        switch self {
        case .standard: return "Standard (256)"
        case .twoK: return "2K (384)"
        case .fourK: return "4K (512)"
        }
    }
}

enum Topology: String, CaseIterable, Identifiable, Hashable {
    case quad
    case tri

    var id: String { rawValue }

    var label: String {
        switch self {
        case .quad: return "Quad"
        case .tri: return "Triangles"
        }
    }
}

enum Limits {
    static let minTarget = 24
    static let maxTarget = 15_000
    static let maxTargetHighDetail = 250_000

    static func maxTarget(highDetail: Bool) -> Int {
        highDetail ? maxTargetHighDetail : maxTarget
    }

    static func rangeError(_ value: Int, highDetail: Bool) -> String? {
        let maximum = maxTarget(highDetail: highDetail)
        if value < minTarget || value > maximum {
            return "The polygon count must be between \(format(minTarget)) and \(format(maximum))."
        }
        return nil
    }

    static func format(_ value: Int) -> String {
        let formatter = NumberFormatter()
        formatter.locale = Locale(identifier: "en_US")
        formatter.numberStyle = .decimal
        return formatter.string(from: NSNumber(value: value)) ?? String(value)
    }
}

// MARK: - Request to run

struct ConversionRequest {
    var mode: StudioMode = .images
    var inputs: [URL] = []
    var output: URL
    var quality: MeshQuality = .standard
    var texture: Int? = nil
    var upscale: Bool = false
    var reduce: Bool = false
    var target: Int? = nil
    var topology: Topology? = nil
    var highDetail: Bool = false
    var split: Bool = false
    var removeFragments: Bool = false

    /// Fragment removal applies to generated meshes and to OBJ cleanup.
    private var fragmentsSupported: Bool {
        mode == .images || inputs.first?.pathExtension.lowercased() == "obj"
    }

    /// Arguments after `-m mesh_studio`.
    var meshStudioArguments: [String] {
        var arguments = [mode.rawValue] + inputs.map(\.path)
        arguments += ["--output", output.path]

        if mode == .images {
            arguments += ["--quality", quality.rawValue]
            if let texture {
                arguments += ["--texture", String(texture)]
                if upscale {
                    arguments += ["--upscale"]
                }
            }
        }

        if mode == .clean && split {
            arguments += ["--split"]
        }

        if removeFragments && fragmentsSupported {
            arguments += ["--remove-fragments"]
        }

        if mode == .images {
            if reduce {
                arguments += ["--reduce"]
                arguments += retopoArguments
            }
        } else {
            arguments += retopoArguments
        }

        return arguments
    }

    /// `--target`, `--high-detail` or `--topology` (omitted with high detail).
    private var retopoArguments: [String] {
        var arguments: [String] = []
        if let target {
            arguments += ["--target", String(target)]
        }
        if highDetail {
            arguments += ["--high-detail"]
        } else if let topology {
            arguments += ["--topology", topology.rawValue]
        }
        return arguments
    }

    /// Full process command.
    var processArguments: [String] {
        ["run", "--no-project", "--python", "3.11", "python", "-m", "mesh_studio"]
            + meshStudioArguments
    }
}

// MARK: - Interface state

enum Phase: Equatable {
    case idle
    case running
    case cancelling
    case success
    case failure
    case cancelled

    var label: String {
        switch self {
        case .idle: return "Ready"
        case .running: return "Converting…"
        case .cancelling: return "Cancelling…"
        case .success: return "Completed"
        case .failure: return "Error"
        case .cancelled: return "Cancelled"
        }
    }

    var isRunning: Bool { self == .running }

    /// A job is active, or stopping, so a new one cannot start yet.
    var isBusy: Bool { self == .running || self == .cancelling }
}

/// Compact durations for the status surface: 42s, 3m 07s, 1h 04m.
enum Elapsed {
    static func short(_ seconds: TimeInterval) -> String {
        let total = max(0, Int(seconds.rounded(.down)))
        if total < 60 { return "\(total)s" }
        let minutes = total / 60
        let remainder = total % 60
        if minutes < 60 {
            return remainder == 0 ? "\(minutes)m" : "\(minutes)m \(String(format: "%02d", remainder))s"
        }
        let hours = minutes / 60
        let rest = minutes % 60
        return rest == 0 ? "\(hours)h" : "\(hours)h \(String(format: "%02d", rest))m"
    }
}

final class StudioModel: ObservableObject {
    // Input
    @Published var mode: StudioMode = .images {
        didSet {
            guard mode != oldValue else { return }
            if !canRemoveFragments { removeFragments = false }
            resetRun()
        }
    }
    @Published var imageURLs: [URL] = []
    @Published var meshURL: URL? {
        didSet {
            if meshURL?.pathExtension.lowercased() != "obj" {
                split = false
                removeFragments = false
            }
        }
    }
    @Published var outputParent: URL?
    @Published var outputName: String = AppInfo.defaultOutputName
    /// Feedback for the last intake (Finder drop or `--open-images`).
    @Published var intakeMessage: String?
    @Published var intakeIsWarning = false

    // Options
    @Published var quality: MeshQuality = .standard
    @Published var textureEnabled = false {
        didSet { if !textureEnabled { upscale = false } }
    }
    @Published var textureSize = 2048
    @Published var upscale = false
    @Published var reduce = false {
        didSet { if !reduce { highDetail = false } }
    }
    @Published var targetText = "5000"
    @Published var topology: Topology = .quad
    @Published var highDetail = false {
        didSet { if highDetail { topology = .quad } }
    }
    @Published var split = false
    @Published var removeFragments = false

    // Execution
    @Published var phase: Phase = .idle
    @Published private(set) var startedAt: Date?
    @Published private(set) var finishedAt: Date?
    @Published var log = ""
    @Published var errorMessage: String?

    private var process: Process?
    private var outputPipe: Pipe?
    private var cancelled = false
    /// Identifies the current run so late pipe callbacks cannot touch a newer one.
    private var runID = UUID()
    /// Allows only the final pipe drain of the run that just finished.
    private var tailRun: UUID?
    private var terminationObserver: NSObjectProtocol?

    private static let logLimit = 20_000

    init(initialImages: [URL] = [], initialReport: IntakeReport = IntakeReport()) {
        imageURLs = initialImages
        intakeMessage = initialReport.message
        intakeIsWarning = initialReport.isWarning
        // Normal app lifecycle: quitting the app stops the direct child process.
        terminationObserver = NotificationCenter.default.addObserver(
            forName: NSApplication.willTerminateNotification,
            object: nil,
            queue: .main
        ) { [weak self] _ in
            self?.stopForAppTermination()
        }
    }

    deinit {
        if let terminationObserver {
            NotificationCenter.default.removeObserver(terminationObserver)
        }
    }

    // MARK: Derived state

    /// In `clean` retopology is always active; in `images` it needs --reduce.
    var retopoOptionsVisible: Bool { mode == .clean || reduce }

    /// The folder chosen by the user, or the one holding the first input.
    var automaticOutputParent: URL? {
        switch mode {
        case .images: return imageURLs.first?.deletingLastPathComponent()
        case .clean: return meshURL?.deletingLastPathComponent()
        }
    }

    var effectiveOutputParent: URL? { outputParent ?? automaticOutputParent }

    /// True when the output folder follows the input because none was chosen.
    var usesAutomaticOutputParent: Bool {
        outputParent == nil && automaticOutputParent != nil
    }

    var outputURL: URL? {
        guard let parent = effectiveOutputParent else { return nil }
        let name = outputName.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !name.isEmpty, !name.contains("/") else { return nil }
        return parent.appendingPathComponent(name, isDirectory: true)
    }

    var outputExists: Bool {
        guard let url = outputURL else { return false }
        return FileManager.default.fileExists(atPath: url.path)
    }

    var canSplit: Bool {
        mode == .clean && meshURL?.pathExtension.lowercased() == "obj"
    }

    /// Image generation always supports it; cleanup only for OBJ.
    var canRemoveFragments: Bool {
        mode == .images || canSplit
    }

    var fragmentsHint: String {
        canRemoveFragments
            ? "Deletes small detached pieces around the main surface. Attached dents and holes are kept."
            : "Removing fragments is available only for OBJ files."
    }

    var maxTargetLabel: String { Limits.format(Limits.maxTarget(highDetail: highDetail)) }

    var targetValue: Int? {
        Int(targetText.trimmingCharacters(in: .whitespacesAndNewlines))
    }

    var targetError: String? {
        guard retopoOptionsVisible else { return nil }
        let trimmed = targetText.trimmingCharacters(in: .whitespacesAndNewlines)
        if trimmed.isEmpty { return "Enter the polygon count." }
        guard let value = Int(trimmed) else { return "The polygon count is not valid." }
        return Limits.rangeError(value, highDetail: highDetail)
    }

    var request: ConversionRequest {
        let inputs: [URL]
        switch mode {
        case .images: inputs = imageURLs
        case .clean: inputs = meshURL.map { [$0] } ?? []
        }
        let output = outputURL ?? URL(fileURLWithPath: "/path/to/output")
        let usesRetopo = retopoOptionsVisible
        return ConversionRequest(
            mode: mode,
            inputs: inputs,
            output: output,
            quality: quality,
            texture: (mode == .images && textureEnabled) ? textureSize : nil,
            upscale: textureEnabled && upscale,
            reduce: (mode == .images && reduce),
            target: usesRetopo ? targetValue : nil,
            topology: (usesRetopo && !highDetail) ? topology : nil,
            highDetail: usesRetopo && highDetail,
            split: canSplit && split,
            removeFragments: canRemoveFragments && removeFragments
        )
    }

    var commandPreview: String {
        (["uv"] + request.processArguments)
            .map { Self.shellQuoted($0) }
            .joined(separator: " ")
    }

    var validationErrors: [String] {
        var errors: [String] = []
        switch mode {
        case .images:
            if imageURLs.isEmpty {
                errors.append("Add at least one photo.")
            }
            for url in imageURLs where !Formats.images.contains(url.pathExtension.lowercased()) {
                errors.append("Unsupported image format: \(url.lastPathComponent).")
            }
        case .clean:
            if let mesh = meshURL {
                if !Formats.meshes.contains(mesh.pathExtension.lowercased()) {
                    errors.append("Unsupported mesh format: \(mesh.lastPathComponent).")
                }
            } else {
                errors.append("Choose a source mesh.")
            }
        }
        if outputURL == nil {
            errors.append(
                effectiveOutputParent == nil
                    ? "Add a photo or choose the output folder."
                    : "Choose a valid output name."
            )
        } else if outputExists {
            errors.append("The output folder already exists: choose a new name.")
        }
        if let targetError {
            errors.append(targetError)
        }
        return errors
    }

    var canRun: Bool { !phase.isBusy && validationErrors.isEmpty }

    /// Phase plus real elapsed time for the fixed status surface. No percentages.
    func statusLine(at now: Date) -> String {
        guard let startedAt else { return phase.label }
        let end = finishedAt ?? now
        return "\(phase.label) · \(Elapsed.short(end.timeIntervalSince(startedAt)))"
    }

    // MARK: Actions

    func addImages() {
        let panel = NSOpenPanel()
        panel.title = "Choose the photos"
        panel.message = "One or more photos of the same object (PNG, JPG, WEBP)."
        panel.prompt = "Add"
        panel.canChooseDirectories = false
        panel.canChooseFiles = true
        panel.allowsMultipleSelection = true
        var types: [UTType] = [.png, .jpeg]
        if let webp = UTType(filenameExtension: "webp") { types.append(webp) }
        panel.allowedContentTypes = types
        guard panel.runModal() == .OK else { return }
        addImageURLs(panel.urls)
    }

    /// Shared intake for the file panel, Finder drops and launch arguments.
    /// It only fills the list: it never starts a conversion.
    func addImageURLs(_ urls: [URL]) {
        let report = ImageIntake.merge(urls, into: imageURLs)
        imageURLs.append(contentsOf: report.accepted)
        intakeMessage = report.message
        intakeIsWarning = report.isWarning
    }

    /// Finder drop: decode native file URLs and keep their order.
    @discardableResult
    func acceptDrop(_ providers: [NSItemProvider]) -> Bool {
        guard providers.contains(where: {
            $0.hasItemConformingToTypeIdentifier(ImageIntake.fileURLType)
        }) else {
            intakeMessage = "No image files in the drop."
            intakeIsWarning = true
            return false
        }
        ImageIntake.decodeFileURLs(from: providers) { [weak self] urls in
            DispatchQueue.main.async {
                guard let self else { return }
                if urls.isEmpty {
                    self.intakeMessage = "No image files in the drop."
                    self.intakeIsWarning = true
                } else {
                    self.addImageURLs(urls)
                }
            }
        }
        return true
    }

    func clearImages() {
        imageURLs = []
        intakeMessage = nil
        intakeIsWarning = false
    }

    func removeImage(_ url: URL) {
        imageURLs.removeAll { $0 == url }
    }

    func chooseMesh() {
        let panel = NSOpenPanel()
        panel.title = "Choose the mesh"
        panel.message = "Supported formats: OBJ, GLB, GLTF, PLY."
        panel.prompt = "Choose"
        panel.canChooseDirectories = false
        panel.canChooseFiles = true
        panel.allowsMultipleSelection = false
        guard panel.runModal() == .OK, let url = panel.url else { return }
        meshURL = url
    }

    func chooseOutputParent() {
        let panel = NSOpenPanel()
        panel.title = "Output folder"
        panel.message = "Choose where to create the new output folder."
        panel.prompt = "Choose"
        panel.canChooseDirectories = true
        panel.canChooseFiles = false
        panel.canCreateDirectories = true
        panel.allowsMultipleSelection = false
        guard panel.runModal() == .OK, let url = panel.url else { return }
        outputParent = url
    }

    func resetRun() {
        guard !phase.isBusy else { return }
        phase = .idle
        startedAt = nil
        finishedAt = nil
        log = ""
        errorMessage = nil
        intakeMessage = nil
        intakeIsWarning = false
        // Invalidate callbacks still queued by the previous run.
        runID = UUID()
        tailRun = nil
    }

    func run() {
        guard canRun else { return }

        let run = UUID()
        runID = run
        tailRun = nil
        cancelled = false
        log = ""
        errorMessage = nil
        startedAt = Date()
        finishedAt = nil
        phase = .running

        guard let uv = Self.findUV() else {
            finishedAt = Date()
            phase = .failure
            errorMessage = "uv not found. Install uv or add it to your PATH."
            return
        }
        guard let output = outputURL else {
            finishedAt = Date()
            phase = .failure
            errorMessage = "Choose the output folder and a valid name."
            return
        }

        let process = Process()
        process.executableURL = URL(fileURLWithPath: uv)
        process.currentDirectoryURL = URL(fileURLWithPath: AppPaths.root, isDirectory: true)
        process.arguments = request.processArguments

        var environment = ProcessInfo.processInfo.environment
        let extraPaths = "/opt/homebrew/bin:/usr/local/bin:\(NSHomeDirectory())/.local/bin"
        environment["PATH"] = (environment["PATH"] ?? "/usr/bin:/bin") + ":" + extraPaths
        environment["PYTHONUNBUFFERED"] = "1"
        environment["MESH_STUDIO_OWNER_PID"] = String(ProcessInfo.processInfo.processIdentifier)
        environment["MESH_STUDIO_ROOT"] = AppPaths.root
        process.environment = environment

        let pipe = Pipe()
        process.standardOutput = pipe
        process.standardError = pipe

        pipe.fileHandleForReading.readabilityHandler = { [weak self] handle in
            let data = handle.availableData
            guard !data.isEmpty else { return }
            let text = String(decoding: data, as: UTF8.self)
            DispatchQueue.main.async { self?.appendLog(text, run: run) }
        }

        process.terminationHandler = { [weak self] finished in
            pipe.fileHandleForReading.readabilityHandler = nil
            // Publish the terminal state first: draining the pipe can wait on
            // descendants that keep it open and must not hide the result.
            DispatchQueue.main.async {
                guard let self else { return }
                self.process = nil
                self.outputPipe = nil
                self.finishedAt = Date()
                if self.cancelled {
                    self.phase = .cancelled
                    self.appendLog("\n■ Cancelled.\n", run: run)
                } else if finished.terminationStatus == 0 {
                    self.phase = .success
                    self.appendLog("\n✔ Conversion completed: \(output.path)\n", run: run)
                } else {
                    self.phase = .failure
                    self.errorMessage = "mesh_studio exited with code \(finished.terminationStatus)."
                    self.appendLog("\n✖ Error: code \(finished.terminationStatus).\n", run: run)
                }
                // Drop pipe callbacks still queued for this finished run.
                self.runID = UUID()
                self.tailRun = run
            }
            let rest = pipe.fileHandleForReading.readDataToEndOfFile()
            if !rest.isEmpty {
                let text = String(decoding: rest, as: UTF8.self)
                DispatchQueue.main.async { self?.appendTail(text, run: run) }
            }
        }

        do {
            try process.run()
            self.process = process
            self.outputPipe = pipe
        } catch {
            pipe.fileHandleForReading.readabilityHandler = nil
            finishedAt = Date()
            phase = .failure
            errorMessage = "Failed to start: \(error.localizedDescription)"
        }
    }

    func cancel() {
        guard phase == .running, let process, process.isRunning else { return }
        cancelled = true
        phase = .cancelling
        appendLog("\n■ Cancelling…\n", run: runID)
        process.terminate()
    }

    func revealOutput() {
        guard let output = outputURL,
              FileManager.default.fileExists(atPath: output.path) else { return }
        NSWorkspace.shared.activateFileViewerSelecting([output])
    }

    // MARK: Support

    /// Main thread only. Ignores output queued by an older or finished run.
    private func appendLog(_ text: String, run: UUID) {
        guard run == runID else { return }
        appendToLog(text)
    }

    /// Last bytes drained after termination, kept apart from live callbacks.
    private func appendTail(_ text: String, run: UUID) {
        guard run == tailRun else { return }
        tailRun = nil
        appendToLog(text)
    }

    private func appendToLog(_ text: String) {
        log += text
        if log.count > Self.logLimit {
            log = String(log.suffix(Self.logLimit))
        }
    }

    /// Quitting the app stops the direct child process. Descendants belong to
    /// process-tree handling, not to this interface.
    private func stopForAppTermination() {
        guard let process, process.isRunning else { return }
        cancelled = true
        process.terminate()
    }

    private static func findUV() -> String? {
        let fileManager = FileManager.default
        var candidates: [String] = []
        if let path = ProcessInfo.processInfo.environment["PATH"] {
            candidates += path.split(separator: ":").map { String($0) + "/uv" }
        }
        candidates += [
            "/opt/homebrew/bin/uv",
            "/usr/local/bin/uv",
            NSHomeDirectory() + "/.local/bin/uv",
            NSHomeDirectory() + "/.cargo/bin/uv",
        ]
        return candidates.first { fileManager.isExecutableFile(atPath: $0) }
    }

    private static func shellQuoted(_ argument: String) -> String {
        guard argument.contains(where: { " '\"$".contains($0) }) else { return argument }
        return "'" + argument.replacingOccurrences(of: "'", with: "'\\''") + "'"
    }
}

// MARK: - Interface

struct ContentView: View {
    /// Drop highlight: an ObservableObject because plain `swiftc` has no
    /// SwiftUI macro plugins, so `@State` is not available.
    final class DropTarget: ObservableObject {
        @Published var isTargeted = false
    }

    @StateObject private var model: StudioModel
    @StateObject private var dropTarget = DropTarget()

    init() {
        _model = StateObject(wrappedValue: StudioModel(
            initialImages: LaunchOptions.openImages,
            initialReport: LaunchOptions.openImagesReport
        ))
    }

    var body: some View {
        VStack(spacing: 0) {
            header
            Divider()
            ScrollView {
                VStack(alignment: .leading, spacing: 16) {
                    modeSection
                    if model.mode == .images {
                        imagesSection
                    } else {
                        cleanSection
                    }
                    retopoSection
                    outputSection
                }
                .padding(20)
            }
            Divider()
            jobStatusBar
            footer
        }
        .frame(minWidth: 780, minHeight: 780)
    }

    // MARK: Header

    private var header: some View {
        HStack(spacing: 12) {
            Image(systemName: "cube.transparent")
                .font(.system(size: 30, weight: .light))
                .foregroundStyle(Color.accentColor)
            VStack(alignment: .leading, spacing: 2) {
                Text(AppInfo.name).font(.title2.weight(.semibold))
                Text(AppInfo.tagline).font(.subheadline).foregroundStyle(.secondary)
            }
            Spacer()
        }
        .padding(.horizontal, 20)
        .padding(.vertical, 14)
    }

    // MARK: Job status

    /// Fixed, compact surface: phase, real elapsed time and the Cancel control.
    private var jobStatusBar: some View {
        HStack(spacing: 8) {
            statusBadge
            Spacer(minLength: 12)
            cancelControl
        }
        .padding(.horizontal, 20)
        .padding(.vertical, 6)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(.bar)
    }

    private var statusBadge: some View {
        HStack(spacing: 6) {
            Group {
                if model.phase.isBusy {
                    ProgressView().controlSize(.mini)
                } else {
                    Circle().fill(statusColor).frame(width: 7, height: 7)
                }
            }
            .frame(width: 12, height: 12)
            statusText
        }
        .accessibilityElement(children: .combine)
    }

    private var statusText: some View {
        Group {
            if model.phase.isBusy {
                // Stable anchor: the timeline keeps ticking even when the log re-renders.
                TimelineView(.periodic(from: model.startedAt ?? .now, by: 0.5)) { context in
                    Text(model.statusLine(at: context.date))
                }
            } else {
                Text(model.statusLine(at: Date()))
            }
        }
        .font(.caption)
        .foregroundStyle(.secondary)
        .monospacedDigit()
        .lineLimit(1)
    }

    @ViewBuilder private var cancelControl: some View {
        switch model.phase {
        case .running:
            Button("Cancel") { model.cancel() }
                .buttonStyle(.borderless)
                .controlSize(.small)
                .help("Stop the current conversion")
        case .cancelling:
            Text("Stopping…")
                .font(.caption)
                .foregroundStyle(.secondary)
        default:
            EmptyView()
        }
    }

    private var statusColor: Color {
        switch model.phase {
        case .idle: return .secondary
        case .running, .cancelling: return .accentColor
        case .success: return .green
        case .failure: return .red
        case .cancelled: return .orange
        }
    }

    // MARK: Sections

    private var modeSection: some View {
        VStack(alignment: .leading, spacing: 8) {
            Picker("Mode", selection: $model.mode) {
                ForEach(StudioMode.allCases) { mode in
                    Text(mode.label).tag(mode)
                }
            }
            .pickerStyle(.segmented)
            .labelsHidden()
            .disabled(model.phase.isBusy)
            Text(
                model.mode == .images
                    ? "One photo (TripoSR) or several photos of the same object (photogrammetry)."
                    : "Clean an existing mesh. Pose selection is not supported."
            )
            .font(.caption)
            .foregroundStyle(.secondary)
        }
    }

    private var imagesSection: some View {
        section("Images", icon: "photo.on.rectangle.angled") {
            if model.imageURLs.isEmpty {
                Text("No photos selected.").foregroundStyle(.secondary).font(.callout)
            } else {
                ForEach(model.imageURLs, id: \.self) { url in
                    HStack(spacing: 6) {
                        Image(systemName: "photo")
                        Text(url.lastPathComponent)
                            .lineLimit(1)
                            .truncationMode(.middle)
                        Spacer()
                        Button {
                            model.removeImage(url)
                        } label: {
                            Image(systemName: "xmark.circle.fill")
                        }
                        .buttonStyle(.plain)
                        .help("Remove")
                    }
                    .font(.callout)
                }
            }
            if model.imageURLs.count == 1 {
                HStack(alignment: .firstTextBaseline, spacing: 6) {
                    Image(systemName: "info.circle")
                    Text(
                        "A PNG with a real transparent background gives the best result. "
                            + "A checkerboard drawn into the pixels is not transparency: "
                            + "the mesh will follow the squares."
                    )
                }
                .font(.caption)
                .foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)
            }
            HStack {
                Button("Add photos…") { model.addImages() }
                Button("Clear") { model.clearImages() }
                    .disabled(model.imageURLs.isEmpty)
            }
            dropZone
            if let message = model.intakeMessage {
                Label(
                    message,
                    systemImage: model.intakeIsWarning
                        ? "exclamationmark.triangle.fill"
                        : "checkmark.circle.fill"
                )
                .font(.caption)
                .foregroundStyle(model.intakeIsWarning ? Color.orange : Color.green)
                .fixedSize(horizontal: false, vertical: true)
            }
            Divider()
            HStack {
                Text("Mesh quality").frame(width: 140, alignment: .leading)
                Picker("Mesh quality", selection: $model.quality) {
                    ForEach(MeshQuality.allCases) { quality in
                        Text(quality.label).tag(quality)
                    }
                }
                .pickerStyle(.segmented)
                .labelsHidden()
            }
            Toggle("Texture", isOn: $model.textureEnabled)
            if model.textureEnabled {
                HStack {
                    Text("Texture size").frame(width: 140, alignment: .leading)
                    Picker("Texture size", selection: $model.textureSize) {
                        Text("2048").tag(2048)
                        Text("4096").tag(4096)
                    }
                    .pickerStyle(.segmented)
                    .labelsHidden()
                    .frame(maxWidth: 240)
                    Toggle("Upscale", isOn: $model.upscale)
                }
            }
            fragmentsToggle
        }
    }

    /// One opt-in cleanup toggle, shared by image generation and OBJ cleanup.
    private var fragmentsToggle: some View {
        VStack(alignment: .leading, spacing: 4) {
            Toggle("Remove floating fragments", isOn: $model.removeFragments)
                .disabled(!model.canRemoveFragments)
            Text(model.fragmentsHint)
                .font(.caption)
                .foregroundStyle(.secondary)
        }
    }

    private var dropZone: some View {
        HStack(spacing: 8) {
            Image(systemName: dropTarget.isTargeted ? "arrow.down.circle.fill" : "photo.badge.arrow.down")
                .foregroundStyle(dropTarget.isTargeted ? Color.accentColor : Color.secondary)
            Text(
                dropTarget.isTargeted
                    ? "Release to add the photos"
                    : "Drag photos here from Finder (PNG, JPG, WEBP)"
            )
            .font(.callout)
            .foregroundStyle(dropTarget.isTargeted ? Color.primary : Color.secondary)
            Spacer(minLength: 0)
        }
        .padding(.horizontal, 12)
        .padding(.vertical, 10)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(
            RoundedRectangle(cornerRadius: 8)
                .fill(dropTarget.isTargeted ? Color.accentColor.opacity(0.12) : Color(nsColor: .textBackgroundColor))
        )
        .overlay(
            RoundedRectangle(cornerRadius: 8)
                .strokeBorder(
                    dropTarget.isTargeted ? Color.accentColor : Color(nsColor: .separatorColor),
                    style: StrokeStyle(lineWidth: 1.5, dash: [6, 4])
                )
        )
        .onDrop(of: [UTType.fileURL], isTargeted: $dropTarget.isTargeted) { providers in
            model.acceptDrop(providers)
        }
        .accessibilityElement(children: .combine)
        .accessibilityLabel("Photos drop area")
        .accessibilityHint("Drop PNG, JPG or WEBP files from Finder")
    }

    private var cleanSection: some View {
        section("Source mesh", icon: "cube") {
            HStack(spacing: 6) {
                if let url = model.meshURL {
                    Image(systemName: "doc")
                    Text(url.lastPathComponent)
                        .lineLimit(1)
                        .truncationMode(.middle)
                    Spacer()
                    Button {
                        model.meshURL = nil
                    } label: {
                        Image(systemName: "xmark.circle.fill")
                    }
                    .buttonStyle(.plain)
                    .help("Remove")
                } else {
                    Text("No mesh selected.").foregroundStyle(.secondary)
                }
                Button("Choose mesh…") { model.chooseMesh() }
            }
            Text("Formats: OBJ, GLB, GLTF, PLY.")
                .font(.caption)
                .foregroundStyle(.secondary)
            Divider()
            Toggle("Split into parts", isOn: $model.split)
                .disabled(!model.canSplit)
            Text(
                model.canSplit
                    ? "Separates the geometric components of the mesh."
                    : "Splitting into parts is available only for OBJ files."
            )
            .font(.caption)
            .foregroundStyle(.secondary)
            fragmentsToggle
        }
    }

    private var retopoSection: some View {
        section("Reduction and topology", icon: "arrow.down.right.and.arrow.up.left") {
            if model.mode == .images {
                Toggle("Reduce the mesh", isOn: $model.reduce)
            }
            if model.retopoOptionsVisible {
                HStack {
                    Text("Polygons").frame(width: 140, alignment: .leading)
                    TextField("e.g. 5000", text: $model.targetText)
                        .textFieldStyle(.roundedBorder)
                        .frame(width: 120)
                    Text("between 24 and \(model.maxTargetLabel)")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
                HStack {
                    Text("Topology").frame(width: 140, alignment: .leading)
                    Picker("Topology", selection: $model.topology) {
                        ForEach(Topology.allCases) { topology in
                            Text(topology.label).tag(topology)
                        }
                    }
                    .pickerStyle(.segmented)
                    .labelsHidden()
                    .frame(maxWidth: 240)
                    .disabled(model.highDetail)
                }
                Toggle("High detail", isOn: $model.highDetail)
                Text("With high detail the cap rises to 250,000 polygons and topology is chosen automatically.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                if let message = model.targetError {
                    Text(message).font(.caption).foregroundStyle(.red)
                }
            } else {
                Text("Enable reduction to set polygons, topology and high detail.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
        }
    }

    private var outputSection: some View {
        section("Output", icon: "folder") {
            HStack(spacing: 6) {
                Text("Folder").frame(width: 140, alignment: .leading)
                Text(model.effectiveOutputParent?.path ?? "No folder chosen")
                    .lineLimit(1)
                    .truncationMode(.middle)
                    .foregroundStyle(model.effectiveOutputParent == nil ? .secondary : .primary)
                if model.usesAutomaticOutputParent {
                    Text("automatic")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
                Spacer()
                if model.outputParent != nil {
                    Button("Use input folder") { model.outputParent = nil }
                        .help("Go back to the folder of the first photo")
                }
                Button("Choose…") { model.chooseOutputParent() }
            }
            if model.usesAutomaticOutputParent {
                Text(
                    model.mode == .images
                        ? "No folder chosen: the output is created beside the first photo."
                        : "No folder chosen: the output is created beside the source mesh."
                )
                .font(.caption)
                .foregroundStyle(.secondary)
            }
            HStack(spacing: 6) {
                Text("Name").frame(width: 140, alignment: .leading)
                TextField("folder-name", text: $model.outputName)
                    .textFieldStyle(.roundedBorder)
            }
            if let output = model.outputURL {
                HStack(spacing: 6) {
                    Image(systemName: model.outputExists ? "exclamationmark.triangle.fill" : "folder.badge.plus")
                    Text(output.path)
                        .font(.system(.caption, design: .monospaced))
                        .textSelection(.enabled)
                }
                .foregroundStyle(model.outputExists ? .red : .secondary)
                if model.outputExists {
                    Text("This folder already exists: choose a new name.")
                        .font(.caption)
                        .foregroundStyle(.red)
                }
            }
            Divider()
            VStack(alignment: .leading, spacing: 4) {
                Text("Command").font(.caption.weight(.semibold))
                ScrollView(.horizontal, showsIndicators: false) {
                    Text(model.commandPreview)
                        .font(.system(.caption, design: .monospaced))
                        .textSelection(.enabled)
                        .padding(8)
                }
                .background(Color(nsColor: .textBackgroundColor))
                .clipShape(RoundedRectangle(cornerRadius: 6))
                Text("Working directory: \(AppPaths.root)")
                    .font(.caption2)
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
                    .truncationMode(.middle)
            }
        }
    }

    // MARK: Footer

    private var footer: some View {
        VStack(alignment: .leading, spacing: 10) {
            if let message = model.errorMessage {
                HStack(alignment: .top, spacing: 8) {
                    Image(systemName: "exclamationmark.octagon.fill")
                    Text(message).textSelection(.enabled)
                }
                .font(.callout)
                .foregroundStyle(.red)
            }
            logView
            HStack(spacing: 12) {
                Spacer()
                Button("Reveal output") { model.revealOutput() }
                    .disabled(!model.outputExists)
                Button(startButtonLabel) { model.run() }
                    .buttonStyle(.borderedProminent)
                    .keyboardShortcut(.return, modifiers: [.command])
                    .disabled(!model.canRun)
            }
        }
        .padding(14)
    }

    private var startButtonLabel: String {
        switch model.phase {
        case .running: return "Running…"
        case .cancelling: return "Cancelling…"
        default: return "Start conversion"
        }
    }

    private var logView: some View {
        ScrollViewReader { proxy in
            ScrollView {
                Text(model.log.isEmpty ? "The run log will appear here." : model.log)
                    .font(.system(.caption, design: .monospaced))
                    .foregroundStyle(model.log.isEmpty ? .secondary : .primary)
                    .textSelection(.enabled)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .padding(8)
                    .id("log-end")
            }
            .frame(height: 150)
            .background(Color(nsColor: .textBackgroundColor))
            .clipShape(RoundedRectangle(cornerRadius: 6))
            .overlay(
                RoundedRectangle(cornerRadius: 6)
                    .stroke(Color(nsColor: .separatorColor))
            )
            .onReceive(model.$log.dropFirst()) { _ in
                proxy.scrollTo("log-end", anchor: .bottom)
            }
        }
    }

    private func section<Content: View>(
        _ title: String,
        icon: String,
        @ViewBuilder content: () -> Content
    ) -> some View {
        GroupBox {
            VStack(alignment: .leading, spacing: 10) { content() }
                .padding(8)
                .frame(maxWidth: .infinity, alignment: .leading)
        } label: {
            Label(title, systemImage: icon).font(.headline)
        }
    }
}

// MARK: - Application

enum LaunchOptions {
    static var uiCheck = false
    static var openImages: [URL] = []
    static var openImagesReport = IntakeReport()

    struct Selection {
        var images: [URL] = []
        var report = IntakeReport()
    }

    /// `--open-images` takes every argument after it: absolute paths of image
    /// files, in the order given. Any other position keeps the old behaviour.
    static func parse(_ arguments: [String]) -> Selection {
        var selection = Selection()
        guard let flag = arguments.firstIndex(of: "--open-images") else { return selection }
        for value in arguments[(flag + 1)...] {
            guard value.hasPrefix("/") else {
                selection.report.rejected.append(
                    IntakeRejection(name: value, issue: .notAbsolute)
                )
                continue
            }
            let report = ImageIntake.merge(
                [URL(fileURLWithPath: value)],
                into: selection.images
            )
            selection.images += report.accepted
            selection.report.accepted += report.accepted
            selection.report.duplicates += report.duplicates
            selection.report.rejected += report.rejected
        }
        return selection
    }
}

final class AppDelegate: NSObject, NSApplicationDelegate {
    func applicationDidFinishLaunching(_ notification: Notification) {
        _ = NSApp.setActivationPolicy(.regular)
        NSApp.activate(ignoringOtherApps: true)
        if LaunchOptions.uiCheck {
            DispatchQueue.main.asyncAfter(deadline: .now() + 2.0) {
                print("UI OK")
                fflush(stdout)
                exit(0)
            }
        }
    }

    func applicationShouldTerminateAfterLastWindowClosed(_ sender: NSApplication) -> Bool {
        true
    }
}

struct MeshStudioApp: App {
    @NSApplicationDelegateAdaptor(AppDelegate.self) private var delegate

    var body: some Scene {
        WindowGroup("Mesh Studio") {
            ContentView()
        }
    }
}

// Launch: top-level code so the file compiles with a plain `swiftc`.
let launchArguments = CommandLine.arguments
if launchArguments.contains("--self-test") {
    SelfTest.run()
}
let launchSelection = LaunchOptions.parse(launchArguments)
LaunchOptions.openImages = launchSelection.images
LaunchOptions.openImagesReport = launchSelection.report
LaunchOptions.uiCheck = launchArguments.contains("--ui-check")
MeshStudioApp.main()

// MARK: - Self-test (used by tests/ui_smoke.sh)

enum SelfTest {
    static func run() -> Never {
        var failures: [String] = []
        var total = 0

        func check(_ name: String, _ condition: Bool, _ detail: @autoclosure () -> String = "") {
            total += 1
            if !condition {
                let suffix = detail()
                failures.append(name + (suffix.isEmpty ? "" : ": " + suffix))
            }
        }

        func checkArgs(_ name: String, _ request: ConversionRequest, _ expected: [String]) {
            let actual = request.meshStudioArguments
            check(name, actual == expected, "expected \(expected), got \(actual)")
        }

        func decodeProviders(_ providers: [NSItemProvider]) -> [URL] {
            let semaphore = DispatchSemaphore(value: 0)
            var decoded: [URL] = []
            ImageIntake.decodeFileURLs(from: providers) { urls in
                decoded = urls
                semaphore.signal()
            }
            _ = semaphore.wait(timeout: .now() + 10)
            return decoded
        }

        let output = URL(fileURLWithPath: "/tmp/output test")
        let imageOne = URL(fileURLWithPath: "/tmp/photo 1.png")
        let imageTwo = URL(fileURLWithPath: "/tmp/photo2.jpg")
        let obj = URL(fileURLWithPath: "/tmp/model.obj")
        let ply = URL(fileURLWithPath: "/tmp/model.ply")

        checkArgs(
            "images with all options",
            ConversionRequest(
                mode: .images, inputs: [imageOne, imageTwo], output: output,
                quality: .twoK, texture: 4096, upscale: true, reduce: true,
                target: 5000, topology: .quad, highDetail: false, split: false
            ),
            ["images", imageOne.path, imageTwo.path, "--output", output.path,
             "--quality", "2k", "--texture", "4096", "--upscale", "--reduce",
             "--target", "5000", "--topology", "quad"]
        )

        checkArgs(
            "images without texture",
            ConversionRequest(
                mode: .images, inputs: [imageOne], output: output,
                quality: .standard, texture: nil, upscale: true, reduce: false,
                target: 5000, topology: .quad, highDetail: true, split: false
            ),
            ["images", imageOne.path, "--output", output.path, "--quality", "standard"]
        )

        checkArgs(
            "clean high detail",
            ConversionRequest(
                mode: .clean, inputs: [obj], output: output,
                quality: .standard, texture: nil, upscale: false, reduce: false,
                target: 250000, topology: .quad, highDetail: true, split: true
            ),
            ["clean", obj.path, "--output", output.path, "--split",
             "--target", "250000", "--high-detail"]
        )

        checkArgs(
            "clean with topology",
            ConversionRequest(
                mode: .clean, inputs: [obj], output: output,
                quality: .standard, texture: nil, upscale: false, reduce: false,
                target: 3000, topology: .tri, highDetail: false, split: false
            ),
            ["clean", obj.path, "--output", output.path,
             "--target", "3000", "--topology", "tri"]
        )

        checkArgs(
            "clean without options",
            ConversionRequest(mode: .clean, inputs: [ply], output: output),
            ["clean", ply.path, "--output", output.path]
        )

        checkArgs(
            "images with fragment removal",
            ConversionRequest(
                mode: .images, inputs: [imageOne], output: output, removeFragments: true
            ),
            ["images", imageOne.path, "--output", output.path,
             "--quality", "standard", "--remove-fragments"]
        )

        checkArgs(
            "fragment removal is opt-in",
            ConversionRequest(mode: .images, inputs: [imageOne], output: output),
            ["images", imageOne.path, "--output", output.path, "--quality", "standard"]
        )

        checkArgs(
            "clean removes fragments from OBJ",
            ConversionRequest(
                mode: .clean, inputs: [obj], output: output, removeFragments: true
            ),
            ["clean", obj.path, "--output", output.path, "--remove-fragments"]
        )

        checkArgs(
            "clean ignores fragments for unsupported formats",
            ConversionRequest(
                mode: .clean, inputs: [ply], output: output, removeFragments: true
            ),
            ["clean", ply.path, "--output", output.path]
        )

        check("minimum limit", Limits.rangeError(24, highDetail: false) == nil)
        check("standard limit", Limits.rangeError(15000, highDetail: false) == nil)
        check("above standard limit", Limits.rangeError(15001, highDetail: false) != nil)
        check("above standard limit with high detail", Limits.rangeError(15001, highDetail: true) == nil)
        check("high detail limit", Limits.rangeError(250000, highDetail: true) == nil)
        check("above high detail limit", Limits.rangeError(250001, highDetail: true) != nil)
        check("below the minimum", Limits.rangeError(23, highDetail: false) != nil)

        check("cancelled phase is terminal", !Phase.cancelled.isBusy && !Phase.cancelled.isRunning)
        check("cancelling phase is busy", Phase.cancelling.isBusy && !Phase.cancelling.isRunning)
        check("cancelled label", Phase.cancelled.label == "Cancelled")
        check("cancelling label", Phase.cancelling.label == "Cancelling…")
        check("elapsed zero", Elapsed.short(0) == "0s")
        check("elapsed seconds", Elapsed.short(59.9) == "59s")
        check("elapsed minute", Elapsed.short(60) == "1m")
        check("elapsed minute seconds", Elapsed.short(67) == "1m 07s")
        check("elapsed hour", Elapsed.short(3600) == "1h")
        check("elapsed hour minute", Elapsed.short(3900) == "1h 05m")

        let idleModel = StudioModel()
        check("initial phase", idleModel.phase == .idle)
        check("initial status line", idleModel.statusLine(at: Date()) == "Ready")

        // Intake rules shared by Finder drops and --open-images.
        let notes = URL(fileURLWithPath: "/tmp/notes.txt")
        let mergeReport = ImageIntake.merge([imageTwo, imageOne, imageTwo, notes], into: [imageOne])
        check("intake keeps order", mergeReport.accepted == [imageTwo], "got \(mergeReport.accepted)")
        check("intake skips duplicates", mergeReport.duplicates == [imageOne, imageTwo], "got \(mergeReport.duplicates)")
        check("intake rejects unsupported", mergeReport.rejected.map(\.name) == ["notes.txt"])
        check(
            "intake message",
            mergeReport.message == "Added 1 photo. 2 already in the list. Skipped notes.txt (unsupported format .txt).",
            mergeReport.message ?? "nil"
        )
        check("intake accepts uppercase extension", ImageIntake.issue(for: URL(fileURLWithPath: "/tmp/photo.PNG")) == nil)
        check("intake rejects folders", ImageIntake.issue(for: URL(fileURLWithPath: "/tmp")) == .notAFile)

        let launchTwo = LaunchOptions.parse(["app", "--open-images", "/tmp/two.jpg", "/tmp/one.png"])
        check(
            "launch keeps order",
            launchTwo.images == [URL(fileURLWithPath: "/tmp/two.jpg"), URL(fileURLWithPath: "/tmp/one.png")],
            "got \(launchTwo.images)"
        )
        let launchMixed = LaunchOptions.parse(
            ["app", "--open-images", "/tmp/a.png", "/tmp/a.png", "relative.png", "/tmp/x.txt"]
        )
        check("launch dedupes", launchMixed.images.count == 1)
        check("launch rejects relative and unsupported", launchMixed.report.rejected.count == 2, "got \(launchMixed.report.rejected)")
        check("launch without flag", LaunchOptions.parse(["app"]).report.isEmpty)
        check("launch flag without paths", LaunchOptions.parse(["app", "--open-images"]).report.isEmpty)

        idleModel.addImageURLs([imageOne, imageOne, notes])
        check("intake adds images once", idleModel.imageURLs == [imageOne], "got \(idleModel.imageURLs)")
        check("intake does not start a run", idleModel.phase == .idle && idleModel.startedAt == nil)
        check("intake shows feedback", idleModel.intakeMessage != nil && idleModel.intakeIsWarning)
        idleModel.addImageURLs([imageTwo])
        check("intake appends in order", idleModel.imageURLs == [imageOne, imageTwo], "got \(idleModel.imageURLs)")

        let preselected = StudioModel(
            initialImages: [imageTwo, imageOne],
            initialReport: IntakeReport(accepted: [imageTwo, imageOne])
        )
        check("preselected order", preselected.imageURLs == [imageTwo, imageOne])
        check("preselected feedback", preselected.intakeMessage == "Added 2 photos.")

        // Output location: beside the first input unless the folder is chosen.
        let shots = URL(fileURLWithPath: "/Users/example/Shots/a.png")
        let outputModel = StudioModel(initialImages: [shots, imageOne])
        check(
            "output defaults beside first image",
            outputModel.outputURL?.path == "/Users/example/Shots/\(AppInfo.defaultOutputName)",
            "got \(outputModel.outputURL?.path ?? "nil")"
        )
        check("output automatic is exposed", outputModel.usesAutomaticOutputParent)
        let explicitFolder = URL(fileURLWithPath: "/Users/example/Exports")
        outputModel.outputParent = explicitFolder
        check(
            "output override wins",
            outputModel.outputURL?.path
                == explicitFolder.appendingPathComponent(AppInfo.defaultOutputName).path
        )
        check("output override is not automatic", !outputModel.usesAutomaticOutputParent)
        outputModel.outputParent = nil
        outputModel.removeImage(shots)
        check("output follows the first remaining image", outputModel.outputURL?.deletingLastPathComponent().path == "/tmp")

        let cleanModel = StudioModel()
        cleanModel.mode = .clean
        cleanModel.meshURL = obj
        check(
            "output defaults beside the source mesh",
            cleanModel.outputURL?.path == "/tmp/\(AppInfo.defaultOutputName)",
            "got \(cleanModel.outputURL?.path ?? "nil")"
        )
        check("output without input", StudioModel().outputURL == nil)

        // Fragment removal: available for images and OBJ cleanup, never emitted otherwise.
        let fragmentsModel = StudioModel()
        check("images allow fragment removal", fragmentsModel.canRemoveFragments)
        fragmentsModel.mode = .clean
        fragmentsModel.meshURL = obj
        check("OBJ cleanup allows fragment removal", fragmentsModel.canRemoveFragments)
        fragmentsModel.removeFragments = true
        check(
            "fragment flag reaches the command",
            fragmentsModel.request.meshStudioArguments.contains("--remove-fragments")
        )
        fragmentsModel.meshURL = ply
        check(
            "non-OBJ cleanup disables fragment removal",
            !fragmentsModel.canRemoveFragments && !fragmentsModel.removeFragments
        )
        fragmentsModel.removeFragments = true
        check(
            "unsupported format never emits the flag",
            !fragmentsModel.request.meshStudioArguments.contains("--remove-fragments")
        )

        let existingParent = FileManager.default.temporaryDirectory
            .appendingPathComponent("meshstudio-output-\(UUID().uuidString)", isDirectory: true)
        try? FileManager.default.createDirectory(
            at: existingParent.appendingPathComponent(AppInfo.defaultOutputName),
            withIntermediateDirectories: true
        )
        let overwriteModel = StudioModel(initialImages: [imageOne])
        overwriteModel.outputParent = existingParent
        check("output existing folder detected", overwriteModel.outputExists)
        check(
            "output never overwrites",
            overwriteModel.validationErrors.contains { $0.contains("already exists") },
            "got \(overwriteModel.validationErrors)"
        )
        try? FileManager.default.removeItem(at: existingParent)

        // Finder drop providers: native file URLs, decoded in provider order.
        let scratch = FileManager.default.temporaryDirectory
            .appendingPathComponent("meshstudio-selftest-\(UUID().uuidString)", isDirectory: true)
        try? FileManager.default.createDirectory(at: scratch, withIntermediateDirectories: true)
        let dropOne = scratch.appendingPathComponent("one.png")
        let dropTwo = scratch.appendingPathComponent("two.jpg")
        let dropText = scratch.appendingPathComponent("notes.txt")
        for file in [dropOne, dropTwo, dropText] {
            FileManager.default.createFile(atPath: file.path, contents: Data([0x00]))
        }
        let providers = [dropTwo, dropOne, dropText].compactMap { NSItemProvider(contentsOf: $0) }
        check("drop providers created", providers.count == 3, "got \(providers.count)")
        let decoded = decodeProviders(providers)
        check("drop decodes every file", decoded.count == 3, "got \(decoded.map(\.lastPathComponent))")
        check(
            "drop keeps provider order",
            decoded.map(\.lastPathComponent) == ["two.jpg", "one.png", "notes.txt"],
            "got \(decoded.map(\.lastPathComponent))"
        )
        let dropReport = ImageIntake.merge(decoded, into: [])
        check("drop accepts only images", dropReport.accepted.map(\.lastPathComponent) == ["two.jpg", "one.png"])
        check("drop rejects text", dropReport.rejected.map(\.name) == ["notes.txt"])
        try? FileManager.default.removeItem(at: scratch)

        if failures.isEmpty {
            print("SELF-TEST OK (\(total) checks)")
            exit(0)
        } else {
            for failure in failures {
                print("SELF-TEST FAILED: \(failure)")
            }
            exit(1)
        }
    }
}
