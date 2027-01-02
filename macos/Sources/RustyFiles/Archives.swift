import AppKit

/// A place inside an archive: the archive file and the folder in it ("" for the top). Such a
/// place is written as a path that goes on past the archive (`~/a.zip/photos/2024`), so the
/// breadcrumb, Up and the history work on it as on any folder.
struct ArchivePlace: Sendable {
    let archive: URL
    let inner: String

    /// The archive `url` lies in, if it does: the nearest file on the way up that rustyfiles
    /// opens as a folder. Touches the disk (a few `stat`s); cheap enough off the main thread.
    static func locate(_ url: URL) -> ArchivePlace? {
        guard url.isFileURL else { return nil }
        var parts: [String] = []
        var u = url.standardizedFileURL
        let fm = FileManager.default
        while u.path != "/" && !u.path.isEmpty {
            var isDir: ObjCBool = false
            if fm.fileExists(atPath: u.path, isDirectory: &isDir) {
                if !isDir.boolValue, isArchive(path: u.path) {
                    return ArchivePlace(archive: u, inner: parts.reversed().joined(separator: "/"))
                }
                // a real folder: nothing above it is an archive this path goes into
                if isDir.boolValue { return nil }
            }
            parts.append(u.lastPathComponent)
            u = u.deletingLastPathComponent()
        }
        return nil
    }

    func child(_ name: String) -> String { inner.isEmpty ? name : inner + "/" + name }
}

/// What the window keeps about an archive it shows: where in it, and the listed archive.
struct ArchiveView {
    let place: ArchivePlace
    let archive: Archive
}

/// Listed archives, kept while their file is unchanged, and the passwords given for them.
@MainActor
enum ArchiveStore {
    private struct Key: Hashable {
        let path: String
        let modified: Date?
    }

    private static var archives: [Key: Archive] = [:]
    private static var passwords: [String: String] = [:]

    private static func key(_ url: URL) -> Key {
        Key(path: url.path, modified: try? url.resourceValues(forKeys: [.contentModificationDateKey]).contentModificationDate)
    }

    static func cached(_ url: URL) -> Archive? { archives[key(url)] }
    static func store(_ archive: Archive, for url: URL) { archives[key(url)] = archive }
    static func password(for url: URL) -> String? {
        if let pw = passwords[url.path] { return pw }
        guard ProcessInfo.processInfo.environment["RF_SELFTEST"] == nil,
              let saved = KeychainStore.genericPassword(service: KeychainStore.archiveService, account: url.standardizedFileURL.path)
        else { return nil }
        passwords[url.path] = saved
        return saved
    }
    static func setPassword(_ pw: String, for url: URL) { passwords[url.path] = pw }
    static func forgetKeychainPassword(for url: URL) {
        passwords.removeValue(forKey: url.path)
        KeychainStore.deleteGenericPassword(service: KeychainStore.archiveService, account: url.standardizedFileURL.path)
    }

    /// Asks for an archive's password (nil: cancelled).
    static func askPassword(for url: URL, in window: NSWindow?, wrong: Bool) -> String? {
        let alert = NSAlert()
        alert.messageText = wrong
            ? String(localized: "The password for “\(url.lastPathComponent)” is not right.")
            : String(localized: "“\(url.lastPathComponent)” is protected by a password.")
        alert.informativeText = String(localized: "Enter the password to open it.")
        let field = PasswordField(frame: NSRect(x: 0, y: 26, width: 260, height: 24))
        let remember = NSButton(checkboxWithTitle: String(localized: "Remember password in Keychain"), target: nil, action: nil)
        remember.frame = NSRect(x: 0, y: 0, width: 260, height: 20)
        remember.state = .off
        let box = NSView(frame: NSRect(x: 0, y: 0, width: 260, height: 50))
        box.addSubview(field)
        box.addSubview(remember)
        alert.accessoryView = box
        alert.addButton(withTitle: String(localized: "Open"))
        alert.addButton(withTitle: String(localized: "Cancel"))
        alert.window.initialFirstResponder = field.field
        guard alert.runModal() == .alertFirstButtonReturn, !field.stringValue.isEmpty else { return nil }
        let pw = field.stringValue
        if remember.state == .on, ProcessInfo.processInfo.environment["RF_SELFTEST"] == nil {
            KeychainStore.setGenericPassword(pw, service: KeychainStore.archiveService, account: url.standardizedFileURL.path)
        }
        return pw
    }

    /// Runs `work` on an archive, prompting for a password and reopening if `ArchiveError.PasswordNeeded`
    /// is thrown. A ZIP's directory can be listed without its password, so the error only arrives on
    /// extraction (issue #4021 case 3).
    nonisolated static func runWithPassword<T>(
        for url: URL,
        archive initial: Archive? = nil,
        _ work: (Archive) throws -> T
    ) throws -> T {
        var current: Archive? = initial
        var triedStored = false
        var wrong = false
        while true {
            do {
                let a: Archive
                if let existing = current {
                    a = existing
                } else {
                    let pw = DispatchQueue.main.sync { MainActor.assumeIsolated { password(for: url) } }
                    let opened = try Archive.open(path: url.path, password: pw)
                    DispatchQueue.main.async { MainActor.assumeIsolated { store(opened, for: url) } }
                    current = opened
                    a = opened
                }
                return try work(a)
            } catch ArchiveError.PasswordNeeded {
                if !triedStored {
                    triedStored = true
                    let saved = DispatchQueue.main.sync { MainActor.assumeIsolated { password(for: url) } }
                    if let saved, !saved.isEmpty {
                        do {
                            let reopened = try Archive.open(path: url.path, password: saved)
                            DispatchQueue.main.async { MainActor.assumeIsolated { store(reopened, for: url) } }
                            current = reopened
                            wrong = true
                            continue
                        } catch ArchiveError.PasswordNeeded {
                            wrong = true
                        }
                    }
                }
                guard ProcessInfo.processInfo.environment["RF_SELFTEST"] == nil else {
                    throw FileOps.Failure(message: String(localized: "“\(url.lastPathComponent)” needs a password."))
                }
                let pw: String? = DispatchQueue.main.sync {
                    MainActor.assumeIsolated {
                        let win = NSApp.keyWindow ?? NSApp.mainWindow
                        return askPassword(for: url, in: win, wrong: wrong)
                    }
                }
                guard let pw else {
                    throw FileOps.Failure(message: String(localized: "“\(url.lastPathComponent)” needs a password."))
                }
                DispatchQueue.main.sync { MainActor.assumeIsolated { setPassword(pw, for: url) } }
                wrong = true
                do {
                    let reopened = try Archive.open(path: url.path, password: pw)
                    DispatchQueue.main.async { MainActor.assumeIsolated { store(reopened, for: url) } }
                    current = reopened
                } catch ArchiveError.PasswordNeeded {
                    current = nil
                }
            }
        }
    }

    /// Runs `work` directly with the archive's password without pre-listing it via `Archive.open`
    /// (keeps streaming formats like `.tar.gz` single-pass), prompting on `ArchiveError.PasswordNeeded`.
    nonisolated static func runWithDirectPassword<T>(
        for url: URL,
        _ work: (String?) throws -> T
    ) throws -> T {
        var pw: String? = DispatchQueue.main.sync { MainActor.assumeIsolated { password(for: url) } }
        var wrong = false
        while true {
            do {
                return try work(pw)
            } catch ArchiveError.PasswordNeeded {
                guard ProcessInfo.processInfo.environment["RF_SELFTEST"] == nil else {
                    throw FileOps.Failure(message: String(localized: "“\(url.lastPathComponent)” needs a password."))
                }
                let asked: String? = DispatchQueue.main.sync {
                    MainActor.assumeIsolated {
                        let win = NSApp.keyWindow ?? NSApp.mainWindow
                        return askPassword(for: url, in: win, wrong: wrong)
                    }
                }
                guard let asked else {
                    throw FileOps.Failure(message: String(localized: "“\(url.lastPathComponent)” needs a password."))
                }
                DispatchQueue.main.sync { MainActor.assumeIsolated { setPassword(asked, for: url) } }
                pw = asked
                wrong = true
            }
        }
    }

    /// A new, empty folder for files written out of archives (opened, previewed, copied).
    nonisolated static func scratchFolder() -> URL {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent("rustyfiles-archives", isDirectory: true)
            .appendingPathComponent(UUID().uuidString, isDirectory: true)
        try? FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        return dir
    }

    /// Whether `url` was written into a `scratchFolder()`.
    nonisolated static func isScratch(_ url: URL) -> Bool {
        let all = FileManager.default.temporaryDirectory.appendingPathComponent("rustyfiles-archives", isDirectory: true)
        return url.standardizedFileURL.path.hasPrefix(all.standardizedFileURL.path + "/")
    }
}

/// Says that an extraction left links out: the files that came out don't show it.
final class LeftOutLinks: LeftOutListener {
    /// Not told yet, by archive (or by the folder its files were brought to).
    @MainActor private static var waiting: [String: Int] = [:]
    @MainActor private static var telling = false

    func linksLeftOut(place: String, count: UInt64) {
        DispatchQueue.main.async {
            MainActor.assumeIsolated {
                Self.waiting[place, default: 0] += Int(count)
                guard !Self.telling else { return }
                Self.telling = true
                // (several items dragged to another app come one by one: one message for all of them)
                DispatchQueue.main.asyncAfter(deadline: .now() + 0.5) { MainActor.assumeIsolated { Self.tell() } }
            }
        }
    }

    @MainActor private static func tell() {
        let n = waiting.values.reduce(0, +), places = waiting.keys.sorted().map { "“\($0)”" }.joined(separator: ", ")
        waiting = [:]
        let title = n == 1 ? String(localized: "1 link was left out") : String(localized: "\(n) links were left out")
        let why = String(localized: "A link that leads outside the folder is not created, and neither is one that this disk or this type of archive doesn’t support. Everything else is there.")
        Log.write("\(title): \(places)")
        let told = {
            telling = !waiting.isEmpty
            if telling { tell() }
        }
        guard let window = NSApp.keyWindow ?? NSApp.mainWindow ?? NSApp.windows.first(where: { $0.isVisible && $0.canBecomeMain }) else {
            StatusCenter.shared.failed(title: title, message: places + "\n" + why)
            return told()
        }
        let alert = NSAlert()
        alert.messageText = title
        alert.informativeText = places + "\n\n" + why
        alert.beginSheetModal(for: window) { _ in told() }
    }
}

/// Disk images (.dmg): macOS mounts them (hdiutil); the mounted disk is then a folder like any.
enum DiskImages {
    struct Failure: LocalizedError {
        let message: String
        var errorDescription: String? { message }
    }

    static func isDiskImage(_ url: URL) -> Bool {
        ["dmg", "sparseimage", "sparsebundle"].contains(url.pathExtension.lowercased())
    }

    /// Mounts `url` and returns where it is mounted. Blocks: call it off the main thread.
    /// `diskutil image attach` is the current tool; `hdiutil attach` (deprecated in macOS 27)
    /// stands in where it is missing.
    static func attach(_ url: URL) throws -> URL {
        do {
            return try run("/usr/sbin/diskutil", ["image", "attach", "--plist", url.path], url)
        } catch {
            return try run("/usr/bin/hdiutil", ["attach", "-plist", "-noautoopen", url.path], url)
        }
    }

    private static func run(_ tool: String, _ args: [String], _ url: URL) throws -> URL {
        let p = Process()
        p.executableURL = URL(fileURLWithPath: tool)
        p.arguments = args
        let out = Pipe(), err = Pipe()
        p.standardOutput = out
        p.standardError = err
        // a licence agreement would be shown on the terminal: answer it by agreeing, as Finder does
        let input = Pipe()
        p.standardInput = input
        try p.run()
        input.fileHandleForWriting.write("Y\n".data(using: .utf8)!)
        try? input.fileHandleForWriting.close()
        let data = out.fileHandleForReading.readDataToEndOfFile()
        let errText = String(data: err.fileHandleForReading.readDataToEndOfFile(), encoding: .utf8) ?? ""
        p.waitUntilExit()
        guard p.terminationStatus == 0 else {
            throw Failure(message: errText.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
                ? String(localized: "“\(url.lastPathComponent)” could not be opened.") : errText)
        }
        // the plist may come after the licence text: start at its XML header
        let xml = data.range(of: Data("<?xml".utf8)).map { data[$0.lowerBound...] } ?? data
        guard let plist = try? PropertyListSerialization.propertyList(from: Data(xml), format: nil) as? [String: Any],
            let entities = plist["system-entities"] as? [[String: Any]],
            let mount = entities.compactMap({ $0["mount-point"] as? String }).first
        else {
            throw Failure(message: String(localized: "“\(url.lastPathComponent)” was opened but has no disk to show."))
        }
        return URL(fileURLWithPath: mount)
    }
}
