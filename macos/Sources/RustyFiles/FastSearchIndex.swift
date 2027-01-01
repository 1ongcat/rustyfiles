import AppKit
import CoreServices
import Darwin

// MARK: - Settings (issue #8517: off by default)

extension AppSettings {
    private static var fastIndexDefaults: UserDefaults { .standard }

    /// Advanced › Fast search index: optional FSEvents-backed name/path/size/date index in memory.
    static var fastSearchIndex: Bool {
        get { fastIndexDefaults.bool(forKey: "fastSearchIndex") }
        set {
            fastIndexDefaults.set(newValue, forKey: "fastSearchIndex")
            NotificationCenter.default.post(name: .rfSettingsChanged, object: nil, userInfo: ["key": "fastSearchIndex"])
        }
    }

    /// Folders and volumes watched and indexed by `FastSearchIndex`. Defaults to the user's Home folder.
    static var fastSearchRoots: [String] {
        get {
            let saved = fastIndexDefaults.stringArray(forKey: "fastSearchRoots") ?? []
            return saved.isEmpty ? [NSHomeDirectory()] : saved
        }
        set {
            let cleaned = Array(NSOrderedSet(array: newValue.map { $0.trimmingCharacters(in: .whitespacesAndNewlines) }.filter { !$0.isEmpty })) as? [String] ?? []
            if cleaned.isEmpty {
                fastIndexDefaults.removeObject(forKey: "fastSearchRoots")
            } else {
                fastIndexDefaults.set(cleaned, forKey: "fastSearchRoots")
            }
            NotificationCenter.default.post(name: .rfSettingsChanged, object: nil, userInfo: ["key": "fastSearchRoots"])
        }
    }

    /// Advanced › Let launchers query the search index (`RustyFiles --search "<query>" --limit 50`).
    static var scriptSearch: Bool {
        get { fastIndexDefaults.bool(forKey: "scriptSearch") }
        set {
            fastIndexDefaults.set(newValue, forKey: "scriptSearch")
            NotificationCenter.default.post(name: .rfSettingsChanged, object: nil, userInfo: ["key": "scriptSearch"])
        }
    }
}

// MARK: - FSEvents-backed Fast Search Index

/// Manages the optional Rust `FastIndex` (`getattrlistbulk(2)` + incremental `FSEventStream`).
/// Queries are lock-free of the main thread so HyperSearch and `RustyFiles --search` answer in milliseconds.
final class FastSearchIndex: @unchecked Sendable {
    static let shared = FastSearchIndex()

    private let core = FastIndex()
    private let queue = DispatchQueue(label: "rustyfiles.fastindex.fsevents", qos: .utility)
    private let stateLock = NSLock()
    private var stream: FSEventStreamRef?
    private var watchedRoots: [String] = []
    private var _enabled = false
    private var observing = false

    private init() {}

    var isEnabled: Bool {
        stateLock.withLock { _enabled }
    }

    @MainActor func apply() {
        if !observing {
            observing = true
            NotificationCenter.default.addObserver(forName: .rfSettingsChanged, object: nil, queue: .main) { note in
                let key = AppSettings.changedKey(note)
                guard key == "fastSearchIndex" || key == "fastSearchRoots" else { return }
                MainActor.assumeIsolated { self.apply() }
            }
        }
        let enabled = AppSettings.fastSearchIndex
        let roots = AppSettings.fastSearchRoots
        stateLock.withLock { _enabled = enabled }

        guard enabled else {
            stopStream()
            core.stop()
            return
        }

        let currentRoots = stateLock.withLock { watchedRoots }
        if currentRoots != roots || stateLock.withLock({ stream == nil }) {
            startStream(for: roots)
            core.setRoots(roots: roots)
        }
    }

    func rebuild() {
        guard isEnabled else { return }
        core.rebuild()
    }

    func status() -> FastIndexStatus {
        core.status()
    }

    func query(_ text: String, limit: Int = 50, kind: String? = nil, root: String? = nil) -> [FastIndexHit] {
        guard isEnabled else { return [] }
        let clamped = UInt32(max(1, min(limit, 500)))
        return core.query(text: text, limit: clamped, kindFilter: kind, rootFilter: root)
    }

    /// Human-readable status line for Settings › Advanced.
    @MainActor static func statusDetail() -> String {
        guard AppSettings.fastSearchIndex else {
            return String(localized: "Off. Indexes names, paths, sizes and dates of chosen folders with FSEvents so HyperSearch works even with Spotlight turned off.")
        }
        let st = shared.status()
        let rootCount = st.roots.count
        let rootLabel = rootCount == 1
            ? (st.roots[0] == NSHomeDirectory() ? "~" : URL(fileURLWithPath: st.roots[0]).lastPathComponent)
            : "\(rootCount) folders"
        if st.indexing {
            return String(localized: "Indexing \(rootLabel)… (\(st.entryCount) items so far)")
        }
        let countText = NumberFormatter.localizedString(from: NSNumber(value: st.entryCount), number: .decimal)
        return String(localized: "\(countText) items indexed in \(st.lastBuildMs) ms (\(rootLabel)).")
    }

    @MainActor static func addRootInteractive() {
        let panel = NSOpenPanel()
        panel.canChooseFiles = false
        panel.canChooseDirectories = true
        panel.allowsMultipleSelection = true
        panel.prompt = String(localized: "Add Folder")
        panel.message = String(localized: "Choose folders or drives to include in the fast search index.")
        guard panel.runModal() == .OK else { return }
        let picked = panel.urls.map(\.path)
        guard !picked.isEmpty else { return }
        var roots = AppSettings.fastSearchRoots
        for p in picked where !roots.contains(p) { roots.append(p) }
        AppSettings.fastSearchRoots = roots
    }

    private func startStream(for roots: [String]) {
        stopStream()
        let existing = roots.filter { FileManager.default.fileExists(atPath: $0) }
        guard !existing.isEmpty else { return }

        var ctx = FSEventStreamContext(
            version: 0,
            info: Unmanaged.passUnretained(self).toOpaque(),
            retain: nil,
            release: nil,
            copyDescription: nil
        )
        let cb: FSEventStreamCallback = { _, info, numEvents, eventPaths, eventFlags, _ in
            guard let info, numEvents > 0 else { return }
            let index = Unmanaged<FastSearchIndex>.fromOpaque(info).takeUnretainedValue()
            let paths = Unmanaged<CFArray>.fromOpaque(eventPaths).takeUnretainedValue() as? [String] ?? []
            guard paths.count == numEvents else { return }

            let rescanMask = FSEventStreamEventFlags(
                kFSEventStreamEventFlagMustScanSubDirs
                | kFSEventStreamEventFlagRootChanged
                | kFSEventStreamEventFlagEventIdsWrapped
                | kFSEventStreamEventFlagKernelDropped
                | kFSEventStreamEventFlagUserDropped
            )
            var changed: [String] = []
            var rescans: [String] = []
            changed.reserveCapacity(numEvents)
            for i in 0..<numEvents {
                let flags = eventFlags[i]
                if (flags & rescanMask) != 0 {
                    rescans.append(paths[i])
                } else {
                    changed.append(paths[i])
                }
            }
            index.core.applyFsEvents(changedPaths: changed, rescanDirs: rescans)
        }
        let flags = FSEventStreamCreateFlags(
            kFSEventStreamCreateFlagUseCFTypes
            | kFSEventStreamCreateFlagFileEvents
            | kFSEventStreamCreateFlagNoDefer
            | kFSEventStreamCreateFlagWatchRoot
        )
        guard let created = FSEventStreamCreate(
            nil, cb, &ctx, existing as CFArray,
            FSEventStreamEventId(kFSEventStreamEventIdSinceNow),
            0.25,
            flags
        ) else {
            Log.write("FastSearchIndex: failed to create FSEventStream")
            return
        }
        FSEventStreamSetDispatchQueue(created, queue)
        guard FSEventStreamStart(created) else {
            FSEventStreamInvalidate(created)
            FSEventStreamRelease(created)
            Log.write("FastSearchIndex: failed to start FSEventStream")
            return
        }
        stateLock.withLock {
            stream = created
            watchedRoots = roots
        }
    }

    private func stopStream() {
        let old: FSEventStreamRef? = stateLock.withLock {
            let s = stream
            stream = nil
            watchedRoots = []
            return s
        }
        guard let old else { return }
        FSEventStreamStop(old)
        FSEventStreamInvalidate(old)
        FSEventStreamRelease(old)
    }
}

// MARK: - Launcher CLI & Unix Socket IPC (`RustyFiles --search "<query>" --limit 50`)

/// Read-only Unix domain socket answering `RustyFiles --search` in a few milliseconds without
/// touching the main thread. Off by default behind Settings › Advanced › `scriptSearch`.
enum SearchAPI {
    private static let enabledLock = NSLock()
    nonisolated(unsafe) private static var _scriptSearchEnabled = false

    nonisolated static var socketPath: String {
        let dir = FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask)[0]
            .appendingPathComponent("rustyfiles", isDirectory: true)
        try? FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        let path = dir.appendingPathComponent("search.sock").path
        return path.utf8.count < 100
            ? path
            : (NSTemporaryDirectory() as NSString).appendingPathComponent("rustyfiles-search.sock")
    }

    private nonisolated static func address(_ path: String) -> sockaddr_un? {
        var a = sockaddr_un()
        a.sun_family = sa_family_t(AF_UNIX)
        let bytes = Array(path.utf8)
        guard bytes.count < MemoryLayout.size(ofValue: a.sun_path) else { return nil }
        withUnsafeMutableBytes(of: &a.sun_path) { buf in
            for (i, b) in bytes.enumerated() { buf[i] = b }
            buf[bytes.count] = 0
        }
        return a
    }

    // MARK: CLI (`RustyFiles --search "<query>" [--limit 50] [--kind file|folder|app] [--root /path]`)

    nonisolated static func cliMain(_ args: [String]) -> Int32 {
        let fail = { (s: String) -> Int32 in
            FileHandle.standardError.write(Data((s + "\n").utf8))
            return 1
        }
        var queryParts: [String] = []
        var limit = 50
        var kind: String?
        var root: String?

        var i = 0
        while i < args.count {
            let arg = args[i]
            if arg == "--search" {
                i += 1
                continue
            } else if let eq = arg.range(of: "--search="), eq.lowerBound == arg.startIndex {
                let val = String(arg[eq.upperBound...])
                if !val.isEmpty { queryParts.append(val) }
            } else if arg == "--limit", i + 1 < args.count {
                i += 1
                limit = max(1, min(Int(args[i]) ?? 50, 500))
            } else if let eq = arg.range(of: "--limit="), eq.lowerBound == arg.startIndex {
                limit = max(1, min(Int(arg[eq.upperBound...]) ?? 50, 500))
            } else if arg == "--kind", i + 1 < args.count {
                i += 1
                kind = args[i]
            } else if let eq = arg.range(of: "--kind="), eq.lowerBound == arg.startIndex {
                kind = String(arg[eq.upperBound...])
            } else if arg == "--root", i + 1 < args.count {
                i += 1
                root = args[i]
            } else if let eq = arg.range(of: "--root="), eq.lowerBound == arg.startIndex {
                root = String(arg[eq.upperBound...])
            } else if !arg.hasPrefix("--") {
                queryParts.append(arg)
            }
            i += 1
        }

        let query = queryParts.joined(separator: " ").trimmingCharacters(in: .whitespacesAndNewlines)
        guard !query.isEmpty else {
            return fail("Usage: RustyFiles --search \"<query>\" [--limit 50] [--kind file|folder|app] [--root /path]")
        }

        guard var a = address(socketPath) else { return fail("rustyfiles: the search socket's path is too long") }
        let fd = socket(AF_UNIX, SOCK_STREAM, 0)
        guard fd >= 0 else { return fail("rustyfiles: no socket") }
        defer { close(fd) }
        var tv = timeval(tv_sec: 5, tv_usec: 0)
        setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &tv, socklen_t(MemoryLayout<timeval>.size))
        let ok = withUnsafePointer(to: &a) {
            $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                connect(fd, $0, socklen_t(MemoryLayout<sockaddr_un>.size))
            }
        }
        guard ok == 0 else {
            return fail("rustyfiles is not running, or Settings › Advanced › “Let launchers query the search index” is off.")
        }

        var reqObj: [String: Any] = ["query": query, "limit": limit]
        if let kind { reqObj["kind"] = kind }
        if let root { reqObj["root"] = root }
        guard var reqData = try? JSONSerialization.data(withJSONObject: reqObj, options: []) else {
            return fail("rustyfiles: failed to encode query")
        }
        reqData.append(0x0A) // '\n'
        let reqBytes = Array(reqData)
        var sent = 0
        while sent < reqBytes.count {
            let n = reqBytes[sent...].withUnsafeBytes { write(fd, $0.baseAddress, $0.count) }
            if n <= 0 { return fail("rustyfiles: failed to send query") }
            sent += n
        }

        var out = Data()
        var buf = [UInt8](repeating: 0, count: 65536)
        while true {
            let n = read(fd, &buf, buf.count)
            if n <= 0 { break }
            out.append(buf, count: n)
        }
        guard !out.isEmpty else { return fail("rustyfiles did not answer") }
        FileHandle.standardOutput.write(out)
        FileHandle.standardOutput.write(Data("\n".utf8))
        return 0
    }

    // MARK: Running App Server

    @MainActor private static var serving = false
    @MainActor private static var observing = false

    @MainActor static func apply() {
        if !observing {
            observing = true
            NotificationCenter.default.addObserver(forName: .rfSettingsChanged, object: nil, queue: .main) { note in
                guard AppSettings.changedKey(note) == "scriptSearch" else { return }
                MainActor.assumeIsolated { apply() }
            }
        }
        let enabled = AppSettings.scriptSearch
        enabledLock.withLock { _scriptSearchEnabled = enabled }

        guard enabled, !serving else { return }
        let path = socketPath
        guard var a = address(path) else { return Log.write("search API: the socket's path is too long") }
        let fd = socket(AF_UNIX, SOCK_STREAM, 0)
        guard fd >= 0 else { return }
        unlink(path)
        let bound = withUnsafePointer(to: &a) {
            $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                bind(fd, $0, socklen_t(MemoryLayout<sockaddr_un>.size))
            }
        }
        guard bound == 0, chmod(path, 0o600) == 0, listen(fd, 16) == 0 else {
            close(fd)
            return Log.write("search API: the socket could not be opened")
        }
        serving = true
        Thread.detachNewThread {
            while true {
                let c = accept(fd, nil, nil)
                if c < 0 { continue }
                var on: Int32 = 1
                setsockopt(c, SOL_SOCKET, SO_NOSIGPIPE, &on, socklen_t(MemoryLayout<Int32>.size))
                var tv = timeval(tv_sec: 2, tv_usec: 0)
                setsockopt(c, SOL_SOCKET, SO_RCVTIMEO, &tv, socklen_t(MemoryLayout<timeval>.size))

                var reqBuf = Data()
                var tmp = [UInt8](repeating: 0, count: 4096)
                while reqBuf.count < 16_384 {
                    let n = read(c, &tmp, tmp.count)
                    if n <= 0 { break }
                    reqBuf.append(tmp, count: n)
                    if reqBuf.contains(0x0A) { break }
                }
                let text = handleRequest(reqBuf)
                let data = Array(text.utf8)
                var sent = 0
                while sent < data.count {
                    let n = data[sent...].withUnsafeBytes { write(c, $0.baseAddress, $0.count) }
                    if n <= 0 { break }
                    sent += n
                }
                close(c)
            }
        }
    }

    /// Runs directly on the socket thread (zero main-thread hops) for single-digit millisecond latency.
    private nonisolated static func handleRequest(_ raw: Data) -> String {
        let allowed = enabledLock.withLock { _scriptSearchEnabled }
        guard allowed else { return #"{"version":1,"enabled":false}"# }
        guard FastSearchIndex.shared.isEnabled else {
            return #"{"version":1,"enabled":true,"index_enabled":false,"results":[]}"#
        }
        guard let obj = (try? JSONSerialization.jsonObject(with: raw)) as? [String: Any],
              let query = obj["query"] as? String else {
            return #"{"version":1,"error":"invalid query"}"#
        }
        let limit = (obj["limit"] as? Int) ?? 50
        let kind = obj["kind"] as? String
        let root = obj["root"] as? String

        let t0 = DispatchTime.now().uptimeNanoseconds
        let hits = FastSearchIndex.shared.query(query, limit: limit, kind: kind, root: root)
        let elapsedMs = Double(DispatchTime.now().uptimeNanoseconds - t0) / 1_000_000.0
        let st = FastSearchIndex.shared.status()

        let items: [[String: Any]] = hits.map { hit in
            [
                "path": hit.path,
                "kind": hit.kind,
                "size": hit.size,
                "modified": hit.modified,
            ]
        }
        let body: [String: Any] = [
            "version": 1,
            "query": query,
            "elapsed_ms": (elapsedMs * 100).rounded() / 100,
            "indexed_count": st.entryCount,
            "indexing": st.indexing,
            "results": items,
        ]
        guard let data = try? JSONSerialization.data(withJSONObject: body, options: [.withoutEscapingSlashes, .sortedKeys]) else {
            return #"{"version":1,"error":"encode failed"}"#
        }
        return String(decoding: data, as: UTF8.self)
    }
}
