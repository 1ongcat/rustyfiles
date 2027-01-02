import AppKit
@preconcurrency import CoreSpotlight
import UniformTypeIdentifiers

/// Indexes app-level virtual items (pinned folders, local bookmarks, `@alias` shortcuts,
/// and saved network servers) into macOS Spotlight via `CoreSpotlight` without duplicating
/// the filesystem index already maintained by `mds`.
@MainActor
enum SpotlightIndexer {
    private static let domainPins = "com.rustyfiles.spotlight.pins"
    private static let domainBookmarks = "com.rustyfiles.spotlight.bookmarks"
    private static let domainAliases = "com.rustyfiles.spotlight.aliases"
    private static let domainServers = "com.rustyfiles.spotlight.servers"

    private static var started = false
    private static var pendingWork: DispatchWorkItem?

    static func start() {
        guard !started else { return }
        guard ProcessInfo.processInfo.environment["RF_SELFTEST"] == nil else { return }
        guard CSSearchableIndex.isIndexingAvailable() else { return }
        started = true
        let nc = NotificationCenter.default
        nc.addObserver(forName: .rfPinsChanged, object: nil, queue: .main) { _ in
            MainActor.assumeIsolated { scheduleReindex() }
        }
        nc.addObserver(forName: .rfBookmarksChanged, object: nil, queue: .main) { _ in
            MainActor.assumeIsolated { scheduleReindex() }
        }
        nc.addObserver(forName: .rfNetworkServersChanged, object: nil, queue: .main) { _ in
            MainActor.assumeIsolated { scheduleReindex() }
        }
        scheduleReindex()
    }

    static func scheduleReindex() {
        guard ProcessInfo.processInfo.environment["RF_SELFTEST"] == nil else { return }
        guard CSSearchableIndex.isIndexingAvailable() else { return }
        pendingWork?.cancel()
        let work = DispatchWorkItem {
            MainActor.assumeIsolated { reindexAll() }
        }
        pendingWork = work
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.4, execute: work)
    }

    private static func reindexAll() {
        var items: [CSSearchableItem] = []

        // Pinned folders
        for url in Pins.load() where url.isFileURL {
            let name = FileManager.default.displayName(atPath: url.path)
            let attrs = CSSearchableItemAttributeSet(contentType: .folder)
            attrs.title = name
            attrs.contentDescription = String(localized: "Pinned folder · \(url.path)")
            attrs.contentURL = url
            attrs.keywords = ["rustyfiles", "pinned", name]
            items.append(CSSearchableItem(uniqueIdentifier: "rf:pin:\(url.path)", domainIdentifier: domainPins, attributeSet: attrs))
        }

        // Local bookmarks (flattened across folders)
        for (name, path) in flattenLocalBookmarks(Bookmarks.items) {
            let url = URL(fileURLWithPath: path)
            let attrs = CSSearchableItemAttributeSet(contentType: .folder)
            attrs.title = name
            attrs.contentDescription = String(localized: "Bookmark · \(path)")
            attrs.contentURL = url
            attrs.keywords = ["rustyfiles", "bookmark", name]
            items.append(CSSearchableItem(uniqueIdentifier: "rf:bookmark:\(path)", domainIdentifier: domainBookmarks, attributeSet: attrs))
        }

        // Folder aliases (@name)
        for (alias, rawPath) in AppSettings.folderAliases.sorted(by: { $0.key < $1.key }) {
            let path = (rawPath as NSString).expandingTildeInPath
            let attrs = CSSearchableItemAttributeSet(contentType: .folder)
            attrs.title = "@\(alias)"
            attrs.contentDescription = String(localized: "Folder alias · \(path)")
            attrs.contentURL = URL(fileURLWithPath: path)
            attrs.keywords = ["rustyfiles", "alias", alias, "@\(alias)"]
            items.append(CSSearchableItem(uniqueIdentifier: "rf:alias:\(alias):\(path)", domainIdentifier: domainAliases, attributeSet: attrs))
        }

        // Saved network servers (SMB/AFP/NFS/FTP/WebDAV)
        for address in ConnectServer.recent {
            guard let url = URL(string: address), let host = url.host else { continue }
            let attrs = CSSearchableItemAttributeSet(contentType: .url)
            attrs.title = host
            attrs.contentDescription = String(localized: "Network server · \(address)")
            attrs.keywords = ["rustyfiles", "server", "network", host, address]
            items.append(CSSearchableItem(uniqueIdentifier: "rf:server:\(address)", domainIdentifier: domainServers, attributeSet: attrs))
        }

        let index = CSSearchableIndex.default()
        let domains = [domainPins, domainBookmarks, domainAliases, domainServers]
        index.deleteSearchableItems(withDomainIdentifiers: domains) { _ in
            guard !items.isEmpty else { return }
            index.indexSearchableItems(items, completionHandler: nil)
        }
    }

    private static func flattenLocalBookmarks(_ list: [Bookmark]) -> [(String, String)] {
        var out: [(String, String)] = []
        for b in list {
            switch b {
            case .link(let name, let target, _):
                if let url = Bookmark.localPath(target) {
                    out.append((name, url.path))
                }
            case .folder(_, let children, _):
                out.append(contentsOf: flattenLocalBookmarks(children))
            }
        }
        return out
    }

    /// Handles clicking a rustyfiles entry in system Spotlight.
    static func handle(_ userActivity: NSUserActivity, in app: AppDelegate) -> Bool {
        guard userActivity.activityType == CSSearchableItemActionType,
              let id = userActivity.userInfo?[CSSearchableItemActivityIdentifier] as? String
        else { return false }

        if id.hasPrefix("rf:server:") {
            let address = String(id.dropFirst("rf:server:".count))
            guard let url = URL(string: address) else { return false }
            ConnectServer.mount(url, window: app.frontController?.window) { mounted in
                app.application(NSApp, open: [mounted])
            }
            return true
        }

        let path: String?
        if id.hasPrefix("rf:pin:") {
            path = String(id.dropFirst("rf:pin:".count))
        } else if id.hasPrefix("rf:bookmark:") {
            path = String(id.dropFirst("rf:bookmark:".count))
        } else if id.hasPrefix("rf:alias:") {
            let rest = id.dropFirst("rf:alias:".count)
            path = rest.firstIndex(of: ":").map { String(rest[rest.index(after: $0)...]) }
        } else {
            path = nil
        }

        guard let path, !path.isEmpty else { return false }
        app.application(NSApp, open: [URL(fileURLWithPath: path)])
        return true
    }
}
