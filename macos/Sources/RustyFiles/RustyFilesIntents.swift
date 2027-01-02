import AppIntents
import AppKit

/// Opens a folder or reveals a file inside rustyfiles from Shortcuts, Spotlight, or launchers.
struct OpenFolderIntent: AppIntent {
    static let title: LocalizedStringResource = "Open Folder in rustyfiles"
    static let description = IntentDescription("Opens a folder path (or reveals a file) in rustyfiles.")
    static let openAppWhenRun = true

    @Parameter(title: "Folder Path")
    var path: String

    @MainActor
    func perform() async throws -> some IntentResult {
        let expanded = (path.trimmingCharacters(in: .whitespacesAndNewlines) as NSString).expandingTildeInPath
        guard !expanded.isEmpty else {
            return .result()
        }
        let url = URL(fileURLWithPath: expanded)
        guard FileManager.default.fileExists(atPath: url.path) else {
            throw OpenFolderError.notFound(expanded)
        }
        AppDelegate.shared.application(NSApp, open: [url])
        return .result()
    }
}

enum OpenFolderError: Swift.Error, CustomLocalizedStringResourceConvertible {
    case notFound(String)

    var localizedStringResource: LocalizedStringResource {
        switch self {
        case .notFound(let path):
            "“\(path)” could not be found."
        }
    }
}

/// Searches the optional rustyfiles FastIndex without launching or blocking the UI.
struct SearchFilesIntent: AppIntent {
    static let title: LocalizedStringResource = "Search Files in rustyfiles"
    static let description = IntentDescription("Searches indexed filenames and paths using the rustyfiles FastIndex.")
    static let openAppWhenRun = false

    @Parameter(title: "Query")
    var query: String

    @Parameter(title: "Limit", default: 25)
    var limit: Int

    func perform() async throws -> some IntentResult & ReturnsValue<[String]> {
        let trimmed = query.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty, FastSearchIndex.shared.isEnabled else {
            return .result(value: [])
        }
        let clamped = max(1, min(limit, 500))
        let hits = FastSearchIndex.shared.query(trimmed, limit: clamped)
        return .result(value: hits.map(\.path))
    }
}

/// Registers rustyfiles actions with macOS Shortcuts and Spotlight.
struct RustyFilesShortcuts: AppShortcutsProvider {
    static var appShortcuts: [AppShortcut] {
        AppShortcut(
            intent: OpenFolderIntent(),
            phrases: [
                "Open folder in \(.applicationName)",
            ],
            shortTitle: "Open Folder",
            systemImageName: "folder"
        )
        AppShortcut(
            intent: SearchFilesIntent(),
            phrases: [
                "Search files in \(.applicationName)",
            ],
            shortTitle: "Search Files",
            systemImageName: "magnifyingglass"
        )
    }
}
