//
//  MeshStudio.swift
//  Mesh Studio – interfaccia macOS per il comando mesh_studio.
//
//  Compilazione: swiftc macos/MeshStudio.swift -o .local/ui/MeshStudio
//  Avvio:        ./"Mesh Studio.command"
//

import SwiftUI
import AppKit
import Combine
import UniformTypeIdentifiers

// MARK: - Informazioni

enum AppInfo {
    static let name = "Mesh Studio"
    static let tagline = "Da immagine a modello 3D, tutto in locale"
    static let defaultOutputName = "mesh-studio-output"
}

enum Formats {
    static let images = ["png", "jpg", "jpeg", "webp"]
    static let meshes = ["obj", "glb", "gltf", "ply"]
}

enum AppPaths {
    /// Radice del tool (tools/mesh-studio). Il lanciatore imposta la cwd e MESH_STUDIO_ROOT.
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

// MARK: - Opzioni della CLI

enum StudioMode: String, CaseIterable, Identifiable, Hashable {
    case images
    case clean

    var id: String { rawValue }

    var label: String {
        switch self {
        case .images: return "Da immagini"
        case .clean: return "Pulizia mesh"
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
        case .tri: return "Triangoli"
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
            return "Il numero di poligoni deve essere tra \(format(minTarget)) e \(format(maximum))."
        }
        return nil
    }

    static func format(_ value: Int) -> String {
        let formatter = NumberFormatter()
        formatter.locale = Locale(identifier: "it_IT")
        formatter.numberStyle = .decimal
        return formatter.string(from: NSNumber(value: value)) ?? String(value)
    }
}

// MARK: - Richiesta da eseguire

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

    /// Argomenti dopo `-m mesh_studio`.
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

    /// `--target`, `--high-detail` oppure `--topology` (omesso con alto dettaglio).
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

    /// Comando completo del processo.
    var processArguments: [String] {
        ["run", "--no-project", "--python", "3.11", "python", "-m", "mesh_studio"]
            + meshStudioArguments
    }
}

// MARK: - Stato dell'interfaccia

enum Phase: Equatable {
    case idle
    case running
    case success
    case failure

    var label: String {
        switch self {
        case .idle: return "Pronto"
        case .running: return "Conversione in corso…"
        case .success: return "Completato"
        case .failure: return "Errore"
        }
    }

    var isRunning: Bool { self == .running }
}

final class StudioModel: ObservableObject {
    // Ingresso
    @Published var mode: StudioMode = .images {
        didSet { if mode != oldValue { resetRun() } }
    }
    @Published var imageURLs: [URL] = []
    @Published var meshURL: URL? {
        didSet { if meshURL?.pathExtension.lowercased() != "obj" { split = false } }
    }
    @Published var outputParent: URL?
    @Published var outputName: String = AppInfo.defaultOutputName

    // Opzioni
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

    // Esecuzione
    @Published var phase: Phase = .idle
    @Published var log = ""
    @Published var errorMessage: String?

    private var process: Process?
    private var outputPipe: Pipe?
    private var cancelled = false

    // MARK: Stato derivato

    /// In `clean` la retopologia è sempre attiva; in `images` serve --reduce.
    var retopoOptionsVisible: Bool { mode == .clean || reduce }

    var outputURL: URL? {
        guard let parent = outputParent else { return nil }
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

    var maxTargetLabel: String { Limits.format(Limits.maxTarget(highDetail: highDetail)) }

    var targetValue: Int? {
        Int(targetText.trimmingCharacters(in: .whitespacesAndNewlines))
    }

    var targetError: String? {
        guard retopoOptionsVisible else { return nil }
        let trimmed = targetText.trimmingCharacters(in: .whitespacesAndNewlines)
        if trimmed.isEmpty { return "Indica il numero di poligoni." }
        guard let value = Int(trimmed) else { return "Il numero di poligoni non è valido." }
        return Limits.rangeError(value, highDetail: highDetail)
    }

    var request: ConversionRequest {
        let inputs: [URL]
        switch mode {
        case .images: inputs = imageURLs
        case .clean: inputs = meshURL.map { [$0] } ?? []
        }
        let output = outputURL ?? URL(fileURLWithPath: "/percorso/di/uscita")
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
            split: canSplit && split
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
                errors.append("Aggiungi almeno una foto.")
            }
            for url in imageURLs where !Formats.images.contains(url.pathExtension.lowercased()) {
                errors.append("Formato immagine non supportato: \(url.lastPathComponent).")
            }
        case .clean:
            if let mesh = meshURL {
                if !Formats.meshes.contains(mesh.pathExtension.lowercased()) {
                    errors.append("Formato mesh non supportato: \(mesh.lastPathComponent).")
                }
            } else {
                errors.append("Scegli una mesh di partenza.")
            }
        }
        if outputURL == nil {
            errors.append("Scegli la cartella di uscita e un nome valido.")
        } else if outputExists {
            errors.append("La cartella di uscita esiste già: scegli un nome nuovo.")
        }
        if let targetError {
            errors.append(targetError)
        }
        return errors
    }

    var canRun: Bool { !phase.isRunning && validationErrors.isEmpty }

    // MARK: Azioni

    func addImages() {
        let panel = NSOpenPanel()
        panel.title = "Scegli le foto"
        panel.message = "Una o più foto dello stesso oggetto (PNG, JPG, WEBP)."
        panel.prompt = "Aggiungi"
        panel.canChooseDirectories = false
        panel.canChooseFiles = true
        panel.allowsMultipleSelection = true
        var types: [UTType] = [.png, .jpeg]
        if let webp = UTType(filenameExtension: "webp") { types.append(webp) }
        panel.allowedContentTypes = types
        guard panel.runModal() == .OK else { return }
        for url in panel.urls where !imageURLs.contains(url) {
            imageURLs.append(url)
        }
    }

    func removeImage(_ url: URL) {
        imageURLs.removeAll { $0 == url }
    }

    func chooseMesh() {
        let panel = NSOpenPanel()
        panel.title = "Scegli la mesh"
        panel.message = "Formati supportati: OBJ, GLB, GLTF, PLY."
        panel.prompt = "Scegli"
        panel.canChooseDirectories = false
        panel.canChooseFiles = true
        panel.allowsMultipleSelection = false
        guard panel.runModal() == .OK, let url = panel.url else { return }
        meshURL = url
    }

    func chooseOutputParent() {
        let panel = NSOpenPanel()
        panel.title = "Cartella di uscita"
        panel.message = "Scegli dove creare la nuova cartella di uscita."
        panel.prompt = "Scegli"
        panel.canChooseDirectories = true
        panel.canChooseFiles = false
        panel.canCreateDirectories = true
        panel.allowsMultipleSelection = false
        guard panel.runModal() == .OK, let url = panel.url else { return }
        outputParent = url
    }

    func resetRun() {
        guard !phase.isRunning else { return }
        phase = .idle
        log = ""
        errorMessage = nil
    }

    func run() {
        guard canRun else { return }
        guard let uv = Self.findUV() else {
            phase = .failure
            errorMessage = "uv non trovato. Installa uv oppure aggiungilo al PATH."
            return
        }
        guard let output = outputURL else { return }

        cancelled = false
        log = ""
        errorMessage = nil
        phase = .running

        let process = Process()
        process.executableURL = URL(fileURLWithPath: uv)
        process.currentDirectoryURL = URL(fileURLWithPath: AppPaths.root, isDirectory: true)
        process.arguments = request.processArguments

        var environment = ProcessInfo.processInfo.environment
        let extraPaths = "/opt/homebrew/bin:/usr/local/bin:\(NSHomeDirectory())/.local/bin"
        environment["PATH"] = (environment["PATH"] ?? "/usr/bin:/bin") + ":" + extraPaths
        environment["PYTHONUNBUFFERED"] = "1"
        environment["MESH_STUDIO_ROOT"] = AppPaths.root
        process.environment = environment

        let pipe = Pipe()
        process.standardOutput = pipe
        process.standardError = pipe

        pipe.fileHandleForReading.readabilityHandler = { [weak self] handle in
            let data = handle.availableData
            guard !data.isEmpty else { return }
            let text = String(decoding: data, as: UTF8.self)
            DispatchQueue.main.async { self?.appendLog(text) }
        }

        process.terminationHandler = { [weak self] finished in
            pipe.fileHandleForReading.readabilityHandler = nil
            let rest = pipe.fileHandleForReading.readDataToEndOfFile()
            if !rest.isEmpty, let text = String(data: rest, encoding: .utf8) {
                DispatchQueue.main.async { self?.appendLog(text) }
            }
            DispatchQueue.main.async {
                self?.process = nil
                self?.outputPipe = nil
                if self?.cancelled == true {
                    self?.phase = .idle
                    self?.appendLog("\n■ Annullato.\n")
                } else if finished.terminationStatus == 0 {
                    self?.phase = .success
                    self?.appendLog("\n✔ Conversione completata: \(output.path)\n")
                } else {
                    self?.phase = .failure
                    self?.errorMessage = "mesh_studio è terminato con codice \(finished.terminationStatus)."
                    self?.appendLog("\n✖ Errore: codice \(finished.terminationStatus).\n")
                }
            }
        }

        do {
            try process.run()
            self.process = process
            self.outputPipe = pipe
        } catch {
            phase = .failure
            errorMessage = "Avvio non riuscito: \(error.localizedDescription)"
        }
    }

    func cancel() {
        guard phase.isRunning else { return }
        cancelled = true
        process?.terminate()
    }

    func revealOutput() {
        guard let output = outputURL,
              FileManager.default.fileExists(atPath: output.path) else { return }
        NSWorkspace.shared.activateFileViewerSelecting([output])
    }

    // MARK: Supporto

    private func appendLog(_ text: String) {
        log += text
        if log.count > 200_000 {
            log = String(log.suffix(200_000))
        }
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

// MARK: - Interfaccia

struct ContentView: View {
    @StateObject private var model = StudioModel()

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
            footer
        }
        .frame(minWidth: 780, minHeight: 780)
    }

    // MARK: Intestazione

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
            statusBadge
        }
        .padding(.horizontal, 20)
        .padding(.vertical, 14)
    }

    private var statusBadge: some View {
        HStack(spacing: 6) {
            if model.phase.isRunning {
                ProgressView().controlSize(.small)
            } else {
                Circle().fill(statusColor).frame(width: 8, height: 8)
            }
            Text(model.phase.label).font(.caption.weight(.medium))
        }
    }

    private var statusColor: Color {
        switch model.phase {
        case .idle: return .secondary
        case .running: return .accentColor
        case .success: return .green
        case .failure: return .red
        }
    }

    // MARK: Sezioni

    private var modeSection: some View {
        VStack(alignment: .leading, spacing: 8) {
            Picker("Modalità", selection: $model.mode) {
                ForEach(StudioMode.allCases) { mode in
                    Text(mode.label).tag(mode)
                }
            }
            .pickerStyle(.segmented)
            .labelsHidden()
            .disabled(model.phase.isRunning)
            Text(
                model.mode == .images
                    ? "Una foto (TripoSR) o più foto dello stesso oggetto (fotogrammetria)."
                    : "Pulisci una mesh esistente. La scelta della posa non è supportata."
            )
            .font(.caption)
            .foregroundStyle(.secondary)
        }
    }

    private var imagesSection: some View {
        section("Immagini", icon: "photo.on.rectangle.angled") {
            if model.imageURLs.isEmpty {
                Text("Nessuna foto selezionata.").foregroundStyle(.secondary).font(.callout)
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
                        .help("Rimuovi")
                    }
                    .font(.callout)
                }
            }
            HStack {
                Button("Aggiungi foto…") { model.addImages() }
                Button("Svuota") { model.imageURLs = [] }
                    .disabled(model.imageURLs.isEmpty)
            }
            Divider()
            HStack {
                Text("Qualità mesh").frame(width: 140, alignment: .leading)
                Picker("Qualità mesh", selection: $model.quality) {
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
                    Text("Dimensione texture").frame(width: 140, alignment: .leading)
                    Picker("Dimensione texture", selection: $model.textureSize) {
                        Text("2048").tag(2048)
                        Text("4096").tag(4096)
                    }
                    .pickerStyle(.segmented)
                    .labelsHidden()
                    .frame(maxWidth: 240)
                    Toggle("Upscale", isOn: $model.upscale)
                }
            }
        }
    }

    private var cleanSection: some View {
        section("Mesh di partenza", icon: "cube") {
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
                    .help("Rimuovi")
                } else {
                    Text("Nessuna mesh selezionata.").foregroundStyle(.secondary)
                }
                Button("Scegli mesh…") { model.chooseMesh() }
            }
            Text("Formati: OBJ, GLB, GLTF, PLY.")
                .font(.caption)
                .foregroundStyle(.secondary)
            Divider()
            Toggle("Dividi in parti", isOn: $model.split)
                .disabled(!model.canSplit)
            Text(
                model.canSplit
                    ? "Separa le componenti geometriche della mesh."
                    : "La divisione in parti è disponibile solo per file OBJ."
            )
            .font(.caption)
            .foregroundStyle(.secondary)
        }
    }

    private var retopoSection: some View {
        section("Riduzione e topologia", icon: "arrow.down.right.and.arrow.up.left") {
            if model.mode == .images {
                Toggle("Riduci la mesh", isOn: $model.reduce)
            }
            if model.retopoOptionsVisible {
                HStack {
                    Text("Poligoni").frame(width: 140, alignment: .leading)
                    TextField("es. 5000", text: $model.targetText)
                        .textFieldStyle(.roundedBorder)
                        .frame(width: 120)
                    Text("tra 24 e \(model.maxTargetLabel)")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
                HStack {
                    Text("Topologia").frame(width: 140, alignment: .leading)
                    Picker("Topologia", selection: $model.topology) {
                        ForEach(Topology.allCases) { topology in
                            Text(topology.label).tag(topology)
                        }
                    }
                    .pickerStyle(.segmented)
                    .labelsHidden()
                    .frame(maxWidth: 240)
                    .disabled(model.highDetail)
                }
                Toggle("Alto dettaglio", isOn: $model.highDetail)
                Text("Con alto dettaglio il tetto sale a 250 000 poligoni e la topologia viene scelta automaticamente.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                if let message = model.targetError {
                    Text(message).font(.caption).foregroundStyle(.red)
                }
            } else {
                Text("Attiva la riduzione per impostare poligoni, topologia e alto dettaglio.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
        }
    }

    private var outputSection: some View {
        section("Uscita", icon: "folder") {
            HStack(spacing: 6) {
                Text("Cartella").frame(width: 140, alignment: .leading)
                Text(model.outputParent?.path ?? "Nessuna cartella scelta")
                    .lineLimit(1)
                    .truncationMode(.middle)
                    .foregroundStyle(model.outputParent == nil ? .secondary : .primary)
                Spacer()
                Button("Scegli…") { model.chooseOutputParent() }
            }
            HStack(spacing: 6) {
                Text("Nome").frame(width: 140, alignment: .leading)
                TextField("nome-cartella", text: $model.outputName)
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
                    Text("Questa cartella esiste già: scegli un nome nuovo.")
                        .font(.caption)
                        .foregroundStyle(.red)
                }
            }
            Divider()
            VStack(alignment: .leading, spacing: 4) {
                Text("Comando").font(.caption.weight(.semibold))
                ScrollView(.horizontal, showsIndicators: false) {
                    Text(model.commandPreview)
                        .font(.system(.caption, design: .monospaced))
                        .textSelection(.enabled)
                        .padding(8)
                }
                .background(Color(nsColor: .textBackgroundColor))
                .clipShape(RoundedRectangle(cornerRadius: 6))
                Text("Cartella di lavoro: \(AppPaths.root)")
                    .font(.caption2)
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
                    .truncationMode(.middle)
            }
        }
    }

    // MARK: Piè di pagina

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
                statusBadge
                Spacer()
                Button("Rivela output") { model.revealOutput() }
                    .disabled(!model.outputExists)
                if model.phase.isRunning {
                    Button("Annulla") { model.cancel() }
                }
                Button(model.phase.isRunning ? "In corso…" : "Avvia conversione") { model.run() }
                    .buttonStyle(.borderedProminent)
                    .keyboardShortcut(.return, modifiers: [.command])
                    .disabled(!model.canRun)
            }
        }
        .padding(14)
    }

    private var logView: some View {
        ScrollViewReader { proxy in
            ScrollView {
                Text(model.log.isEmpty ? "Il registro dell'esecuzione apparirà qui." : model.log)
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
                withAnimation(.linear(duration: 0.1)) {
                    proxy.scrollTo("log-end", anchor: .bottom)
                }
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

// MARK: - Applicazione

enum LaunchOptions {
    static var uiCheck = false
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

// Avvio: codice di primo livello, così il file si compila con un semplice `swiftc`.
let launchArguments = CommandLine.arguments
if launchArguments.contains("--self-test") {
    SelfTest.run()
}
LaunchOptions.uiCheck = launchArguments.contains("--ui-check")
MeshStudioApp.main()

// MARK: - Self-test (usato da tests/ui_smoke.sh)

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
            check(name, actual == expected, "atteso \(expected), ottenuto \(actual)")
        }

        let output = URL(fileURLWithPath: "/tmp/uscita test")
        let imageOne = URL(fileURLWithPath: "/tmp/foto 1.png")
        let imageTwo = URL(fileURLWithPath: "/tmp/foto2.jpg")
        let obj = URL(fileURLWithPath: "/tmp/modello.obj")
        let ply = URL(fileURLWithPath: "/tmp/modello.ply")

        checkArgs(
            "images complete",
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
            "images senza texture",
            ConversionRequest(
                mode: .images, inputs: [imageOne], output: output,
                quality: .standard, texture: nil, upscale: true, reduce: false,
                target: 5000, topology: .quad, highDetail: true, split: false
            ),
            ["images", imageOne.path, "--output", output.path, "--quality", "standard"]
        )

        checkArgs(
            "clean alto dettaglio",
            ConversionRequest(
                mode: .clean, inputs: [obj], output: output,
                quality: .standard, texture: nil, upscale: false, reduce: false,
                target: 250000, topology: .quad, highDetail: true, split: true
            ),
            ["clean", obj.path, "--output", output.path, "--split",
             "--target", "250000", "--high-detail"]
        )

        checkArgs(
            "clean con topologia",
            ConversionRequest(
                mode: .clean, inputs: [obj], output: output,
                quality: .standard, texture: nil, upscale: false, reduce: false,
                target: 3000, topology: .tri, highDetail: false, split: false
            ),
            ["clean", obj.path, "--output", output.path,
             "--target", "3000", "--topology", "tri"]
        )

        checkArgs(
            "clean senza opzioni",
            ConversionRequest(mode: .clean, inputs: [ply], output: output),
            ["clean", ply.path, "--output", output.path]
        )

        check("limite minimo", Limits.rangeError(24, highDetail: false) == nil)
        check("limite standard", Limits.rangeError(15000, highDetail: false) == nil)
        check("oltre limite standard", Limits.rangeError(15001, highDetail: false) != nil)
        check("oltre limite standard con alto dettaglio", Limits.rangeError(15001, highDetail: true) == nil)
        check("limite alto dettaglio", Limits.rangeError(250000, highDetail: true) == nil)
        check("oltre limite alto dettaglio", Limits.rangeError(250001, highDetail: true) != nil)
        check("sotto il minimo", Limits.rangeError(23, highDetail: false) != nil)

        if failures.isEmpty {
            print("SELF-TEST OK (\(total) controlli)")
            exit(0)
        } else {
            for failure in failures {
                print("SELF-TEST FALLITO: \(failure)")
            }
            exit(1)
        }
    }
}
