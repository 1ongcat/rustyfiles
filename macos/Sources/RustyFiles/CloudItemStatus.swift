import Foundation

/// Cloud sync state resolved from Foundation ubiquitous `URLResourceKey` metadata
/// paired with the fast `lstat` `SF_DATALESS` check (never triggers file downloads).
enum CloudItemState: Equatable, Sendable {
    case onlineOnly
    case downloading
    case uploading
    case conflict
    case error(String)
    case local

    /// Short status label for the list view Status column.
    var label: String {
        switch self {
        case .onlineOnly: String(localized: "Online-only")
        case .downloading: String(localized: "Downloading…")
        case .uploading: String(localized: "Uploading…")
        case .conflict: String(localized: "Sync conflict")
        case .error: String(localized: "Sync error")
        case .local: String(localized: "Available on this device")
        }
    }

    /// Detailed status label for the preview pane (includes underlying error when present).
    var detailLabel: String {
        switch self {
        case .error(let message) where !message.isEmpty:
            String(localized: "Sync error: \(message)")
        default:
            label
        }
    }

    /// Existing Lucide icon name and whether it should use the accent tint.
    var icon: (name: String, accent: Bool) {
        switch self {
        case .onlineOnly, .conflict, .error: ("cloud", true)
        case .downloading: ("cloud-download", true)
        case .uploading: ("refresh-ccw", true)
        case .local: ("circle-check", false)
        }
    }
}

enum CloudItemStatus {
    private static let resourceKeys: Set<URLResourceKey> = [
        .isUbiquitousItemKey,
        .ubiquitousItemDownloadingStatusKey,
        .ubiquitousItemIsDownloadingKey,
        .ubiquitousItemIsUploadingKey,
        .ubiquitousItemHasUnresolvedConflictsKey,
        .ubiquitousItemDownloadingErrorKey,
        .ubiquitousItemUploadingErrorKey,
    ]

    /// True when `url` lives inside iCloud Drive or a macOS File Provider root.
    static func isCloudPath(_ url: URL) -> Bool {
        guard url.isFileURL else { return false }
        let p = url.standardizedFileURL.path
        return p.contains("/Library/Mobile Documents/") || p.contains("/Library/CloudStorage/")
    }

    /// Resolves cloud sync status using cached `URLResourceValues` metadata only.
    /// Returns `nil` immediately for regular local items to avoid extra syscalls.
    static func status(for url: URL) -> CloudItemState? {
        let dataless = FileListController.isOnlineOnly(url.path)
        guard dataless || isCloudPath(url) else { return nil }
        let values = try? url.resourceValues(forKeys: resourceKeys)
        if values?.ubiquitousItemHasUnresolvedConflicts == true {
            return .conflict
        }
        if let err = values?.ubiquitousItemDownloadingError ?? values?.ubiquitousItemUploadingError {
            return .error(err.localizedDescription)
        }
        if values?.ubiquitousItemIsDownloading == true {
            return .downloading
        }
        if values?.ubiquitousItemIsUploading == true {
            return .uploading
        }
        if dataless || values?.ubiquitousItemDownloadingStatus == .notDownloaded {
            return .onlineOnly
        }
        return .local
    }
}
