import Foundation
import AppKit

struct FilePanels {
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
}
