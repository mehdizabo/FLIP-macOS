import Foundation
import AppKit
import UniformTypeIdentifiers

struct FilePanels {
    /// File extensions Hero Studio can load as a character/rig base
    /// (`.blend` plus rig-capable interchange formats).
    static let heroCharacterExtensions = ["blend", "fbx", "glb", "gltf"]

    /// Filters an open panel by extension. Formats without a system UTI (e.g. `.blend`
    /// on a machine without Blender installed) fall back to a dynamic extension type.
    private static func restrict(_ panel: NSOpenPanel, toExtensions extensions: [String]) {
        let types = extensions.compactMap { ext in
            UTType(filenameExtension: ext)
                ?? UTType(tag: ext, tagClass: .filenameExtension, conformingTo: .data)
        }
        if !types.isEmpty {
            panel.allowedContentTypes = types
        }
    }

    /// pick-file check: returns {"ok":true,"supported":true} without opening any panel.
    static func checkSupport() -> [String: Any] {
        return ["ok": true, "supported": true]
    }

    /// pick-file open [--title T]: opens NSOpenPanel, allows one file selection.
    static func pickFileOpen(title: String?) -> [String: Any] {
        let panel = NSOpenPanel()
        panel.allowsMultipleSelection = false
        panel.canChooseDirectories = false
        panel.canChooseFiles = true
        panel.canCreateDirectories = false

        if let title = title, !title.isEmpty {
            panel.title = title
        }

        NSApplication.shared.setActivationPolicy(.accessory)
        NSApp.activate(ignoringOtherApps: true)

        let result = panel.runModal()
        if result == .OK, let url = panel.url {
            return ["ok": true, "path": url.path]
        } else {
            return ["ok": false, "cancelled": true]
        }
    }

    /// pick-file save [--title T] [--default-name NAME]: opens NSSavePanel.
    static func pickFileSave(title: String?, defaultName: String?) -> [String: Any] {
        let panel = NSSavePanel()
        panel.canCreateDirectories = true

        if let title = title, !title.isEmpty {
            panel.title = title
        }
        if let defaultName = defaultName, !defaultName.isEmpty {
            panel.nameFieldStringValue = defaultName
        }

        NSApplication.shared.setActivationPolicy(.accessory)
        NSApp.activate(ignoringOtherApps: true)

        let result = panel.runModal()
        if result == .OK, let url = panel.url {
            return ["ok": true, "path": url.path]
        } else {
            return ["ok": false, "cancelled": true]
        }
    }

    /// pick-hero character: opens NSOpenPanel filtered to Hero Studio character/rig formats.
    static func pickHeroCharacter() -> [String: Any] {
        let panel = NSOpenPanel()
        panel.allowsMultipleSelection = false
        panel.canChooseDirectories = false
        panel.canChooseFiles = true
        panel.canCreateDirectories = false
        panel.title = "Select a character or rig"
        panel.prompt = "Select"
        restrict(panel, toExtensions: heroCharacterExtensions)

        NSApplication.shared.setActivationPolicy(.accessory)
        NSApp.activate(ignoringOtherApps: true)

        let result = panel.runModal()
        if result == .OK, let url = panel.url {
            return ["ok": true, "path": url.path]
        } else {
            return ["ok": false, "cancelled": true]
        }
    }

    /// pick-hero output: opens NSOpenPanel restricted to one output directory.
    static func pickHeroOutput() -> [String: Any] {
        let panel = NSOpenPanel()
        panel.allowsMultipleSelection = false
        panel.canChooseDirectories = true
        panel.canChooseFiles = false
        panel.canCreateDirectories = true
        panel.title = "Choose an output folder"
        panel.prompt = "Choose"

        NSApplication.shared.setActivationPolicy(.accessory)
        NSApp.activate(ignoringOtherApps: true)

        let result = panel.runModal()
        if result == .OK, let url = panel.url {
            return ["ok": true, "path": url.path]
        } else {
            return ["ok": false, "cancelled": true]
        }
    }
}
