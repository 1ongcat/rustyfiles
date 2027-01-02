import AppKit
import NetFS

/// Go › Connect to Server… (Windows: network shares and FTP): an smb://, afp://, nfs://,
/// ftp:// or WebDAV (https://) address is mounted with macOS's own NetFS, asking for a name
/// and password when the server wants them, and the share opens here. The last servers are
/// offered again.
@MainActor
enum ConnectServer {
    private static let key = "recentServers"

    static var recent: [String] {
        get { UserDefaults.standard.stringArray(forKey: key) ?? [] }
        set {
            UserDefaults.standard.set(Array(newValue.prefix(10)), forKey: key)
            NotificationCenter.default.post(name: .rfNetworkServersChanged, object: nil)
        }
    }

    static func removeRecent(_ address: String) {
        recent = recent.filter { $0 != address }
    }

    static func ask(in window: NSWindow?, then open: @escaping (URL) -> Void) {
        let alert = NSAlert()
        alert.messageText = String(localized: "Connect to server")
        alert.informativeText = String(localized: "A server address, such as smb://nas.local/share, afp://, nfs://, ftp:// or https:// for WebDAV.")
        let field = NSComboBox(frame: NSRect(x: 0, y: 50, width: 256, height: 26))
        field.addItems(withObjectValues: recent)
        field.stringValue = recent.first ?? "smb://"
        field.completes = true

        let probeLabel = NSTextField(labelWithString: "")
        probeLabel.font = .systemFont(ofSize: 11)
        probeLabel.textColor = .secondaryLabelColor
        probeLabel.lineBreakMode = .byTruncatingTail
        probeLabel.frame = NSRect(x: 0, y: 26, width: 320, height: 18)

        let probeAction = ProbeAction(field: field, label: probeLabel)
        let probeBtn = NSButton(title: String(localized: "Probe"), target: probeAction, action: #selector(ProbeAction.run))
        probeBtn.bezelStyle = .rounded
        probeBtn.controlSize = .small
        probeBtn.frame = NSRect(x: 262, y: 52, width: 58, height: 22)

        // servers on this network (Bonjour), added to the dropdown as they answer; a spinner and a
        // line under the field say it is looking, then how many answered (Bonjour never says "done")
        let spinner = NSProgressIndicator(frame: NSRect(x: 0, y: 3, width: 16, height: 16))
        spinner.style = .spinning
        spinner.controlSize = .small
        spinner.startAnimation(nil)
        let status = NSTextField(labelWithString: String(localized: "Searching this network…"))
        status.font = .systemFont(ofSize: 11)
        status.textColor = .secondaryLabelColor
        status.frame = NSRect(x: 22, y: 2, width: 298, height: 16)
        let box = NSView(frame: NSRect(x: 0, y: 0, width: 320, height: 78))
        box.addSubview(field)
        box.addSubview(probeBtn)
        box.addSubview(probeLabel)
        box.addSubview(spinner)
        box.addSubview(status)
        alert.accessoryView = box
        _ = probeAction
        var count = 0
        let finder = Finder { address in
            if !field.objectValues.contains(where: { ($0 as? String) == address }) {
                field.addItem(withObjectValue: address)
                count += 1
                status.stringValue = String(localized: "Searching this network… \(count) found")
            }
        }
        finder.start()
        let done = Timer(timeInterval: 8, repeats: false) { _ in
            MainActor.assumeIsolated {
                spinner.stopAnimation(nil)
                spinner.isHidden = true
                status.frame.origin.x = 0
                status.stringValue = count == 0 ? String(localized: "No servers found on this network") : String(localized: "\(count) found on this network")
            }
        }
        RunLoop.main.add(done, forMode: .common)
        defer { finder.stop(); done.invalidate() }
        alert.addButton(withTitle: String(localized: "Connect"))
        alert.addButton(withTitle: String(localized: "Cancel"))
        alert.window.initialFirstResponder = field
        guard alert.runModal() == .alertFirstButtonReturn else { return }
        var text = field.stringValue.trimmingCharacters(in: .whitespaces)
        if !text.contains("://") { text = "smb://" + text }
        guard let url = URL(string: text), url.host != nil else {
            return fail(String(localized: "“\(text)” is not a server address."), window)
        }
        recent = [text] + recent.filter { $0 != text }
        mount(url, window: window, then: open)
    }

    /// Runs a non-blocking XNU pre-flight probe (nw_path + unprivileged ICMP + TCP RTT/MSS)
    /// against the address currently typed in the Connect to Server dialog.
    @MainActor
    private final class ProbeAction: NSObject {
        private weak var field: NSComboBox?
        private weak var label: NSTextField?

        init(field: NSComboBox, label: NSTextField) {
            self.field = field
            self.label = label
        }

        @objc func run() {
            guard let field, let label else { return }
            var text = field.stringValue.trimmingCharacters(in: .whitespaces)
            if !text.contains("://") { text = "smb://" + text }
            guard let url = URL(string: text), let host = url.host, !host.isEmpty else {
                label.textColor = .systemRed
                label.stringValue = String(localized: "Enter a valid server address first.")
                return
            }
            let defaultPort: UInt16 = switch url.scheme?.lowercased() {
            case "smb": 445
            case "afp": 548
            case "nfs": 2049
            case "ftp": 21
            case "http": 80
            default: 443
            }
            let port = url.port.map { UInt16(clamping: $0) } ?? defaultPort
            label.textColor = .secondaryLabelColor
            label.stringValue = String(localized: "Probing \(host):\(port)…")
            DispatchQueue.global(qos: .userInitiated).async {
                let res = probeRemoteHost(host: host, port: port, timeoutMs: 1800)
                DispatchQueue.main.async {
                    MainActor.assumeIsolated { [weak label] in
                        guard let label else { return }
                        if res.tcpReachable {
                            var parts: [String] = []
                            if let ip = res.resolvedIp { parts.append("\(ip):\(res.port)") }
                            if let ms = res.tcpRttMs { parts.append(String(format: "TCP %.1f ms", ms)) }
                            if let icmp = res.icmpRttMs { parts.append(String(format: "ICMP %.1f ms", icmp)) }
                            parts.append(res.interfaceKind)
                            if let px = res.proxySummary, px != "Direct" { parts.append(px) }
                            label.textColor = .systemGreen
                            label.stringValue = "✓ " + parts.joined(separator: " · ")
                        } else {
                            label.textColor = .systemRed
                            let reason = res.error ?? String(localized: "Unreachable")
                            label.stringValue = "✗ \(reason)"
                        }
                    }
                }
            }
        }
    }

    /// Looks for file servers announcing themselves on the local network. Scheduled in the
    /// common run-loop modes so it keeps working while the dialog is modal.
    @MainActor
    private final class Finder: NSObject, NetServiceBrowserDelegate, NetServiceDelegate {
        private let found: (String) -> Void
        private var browsers: [NetServiceBrowser] = []
        private var pending: [NetService] = []

        init(found: @escaping (String) -> Void) { self.found = found }

        func start() {
            for type in ["_smb._tcp.", "_afp._tcp."] {
                let b = NetServiceBrowser()
                b.delegate = self
                b.schedule(in: .main, forMode: .common)
                b.searchForServices(ofType: type, inDomain: "local.")
                browsers.append(b)
            }
        }

        func stop() {
            browsers.forEach { $0.stop() }
            pending.forEach { $0.stop() }
        }

        nonisolated func netServiceBrowser(_ browser: NetServiceBrowser, didFind service: NetService, moreComing: Bool) {
            MainActor.assumeIsolated {
                service.delegate = self
                service.schedule(in: .main, forMode: .common)
                pending.append(service)
                service.resolve(withTimeout: 5)
            }
        }

        nonisolated func netServiceDidResolveAddress(_ sender: NetService) {
            MainActor.assumeIsolated {
                guard let host = sender.hostName?.trimmingCharacters(in: CharacterSet(charactersIn: ".")), !host.isEmpty else { return }
                found((sender.type.hasPrefix("_afp") ? "afp://" : "smb://") + host)
            }
        }
    }

    static func mount(_ url: URL, window: NSWindow?, then open: @escaping (URL) -> Void) {
        let job = StatusCenter.shared.add(title: String(localized: "Connecting to \(url.host ?? url.absoluteString)"), folder: nil, cancel: nil)
        // Reuse Keychain internet credentials when saved; otherwise macOS prompts for them.
        let saved = KeychainStore.internetPassword(for: url)
        let ui = NSMutableDictionary()
        ui[kNAUIOptionKey] = kNAUIOptionAllowUI
        var request: AsyncRequestID?
        let status = NetFSMountURLAsync(
            url as CFURL,
            nil,
            saved?.account as CFString?,
            saved?.password as CFString?,
            ui,
            nil,
            &request,
            DispatchQueue.main
        ) { status, _, mounts in
            MainActor.assumeIsolated {
                let points = (mounts as? [String]) ?? []
                if status == 0, let first = points.first {
                    job.succeed()
                    open(URL(fileURLWithPath: first))
                } else if status == 0 || status == Int32(EEXIST) {
                    // already mounted: the volume under /Volumes with the share's name
                    job.succeed()
                    let name = url.lastPathComponent.isEmpty ? (url.host ?? "") : url.lastPathComponent
                    open(URL(fileURLWithPath: "/Volumes").appendingPathComponent(name))
                } else if status == Int32(ECANCELED) || status == -128 {
                    job.fail(String(localized: "Cancelled"))
                } else {
                    let text = String(localized: "Could not connect to \(url.absoluteString) (error \(Int(status))).")
                    job.fail(text)
                    fail(text, window)
                }
            }
        }
        if status != 0 {
            let text = String(localized: "Could not connect to \(url.absoluteString) (error \(Int(status))).")
            job.fail(text)
            fail(text, window)
        }
    }

    private static func fail(_ text: String, _ window: NSWindow?) {
        let a = NSAlert()
        a.messageText = text
        a.alertStyle = .warning
        if let window { a.beginSheetModal(for: window) } else { a.runModal() }
    }
}

extension Notification.Name {
    static let rfNetworkServersChanged = Notification.Name("rfNetworkServersChanged")
}

/// Persistent zero-blocking LAN file-server monitor backed by `BonjourLanBrowser` (`nw_browser_t`)
/// for the Network sidebar section (discussion #5216, PR #7020).
@MainActor
final class LanServerMonitor {
    struct Server: Equatable {
        let name: String
        let scheme: String
        let address: String
        let url: URL
    }

    static let shared = LanServerMonitor()
    private(set) var servers: [Server] = []
    private var smbBrowser: BonjourLanBrowser?
    private var afpBrowser: BonjourLanBrowser?
    private var timer: Timer?
    private var started = false

    private init() {}

    func start() {
        guard !started else { return }
        started = true
        smbBrowser = try? BonjourLanBrowser.start(serviceType: "_smb._tcp", domain: "local.")
        afpBrowser = try? BonjourLanBrowser.start(serviceType: "_afp._tcp", domain: "local.")
        for delay in [0.6, 2.0, 5.0] {
            DispatchQueue.main.asyncAfter(deadline: .now() + delay) { [weak self] in
                self?.refreshNow()
            }
        }
        timer = Timer.scheduledTimer(withTimeInterval: 15, repeats: true) { [weak self] _ in
            Task { @MainActor [weak self] in self?.refreshNow() }
        }
    }

    func refreshNow() {
        guard started else { return }
        var byKey: [String: Server] = [:]
        // Prefer SMB over AFP when a server advertises both.
        let batches: [(String, [BonjourServiceInfo])] = [
            ("afp", afpBrowser?.snapshot() ?? []),
            ("smb", smbBrowser?.snapshot() ?? []),
        ]
        for (scheme, list) in batches {
            for svc in list {
                let name = svc.name.trimmingCharacters(in: .whitespacesAndNewlines)
                guard !name.isEmpty else { continue }
                let host = name.hasSuffix(".local") ? name : "\(name).local"
                let encodedHost = host.addingPercentEncoding(withAllowedCharacters: .urlHostAllowed) ?? host
                let addr = "\(scheme)://\(encodedHost)"
                guard let url = URL(string: addr) else { continue }
                byKey[name.lowercased()] = Server(name: name, scheme: scheme, address: addr, url: url)
            }
        }
        let next = byKey.values.sorted { $0.name.localizedStandardCompare($1.name) == .orderedAscending }
        if next != servers {
            servers = next
            NotificationCenter.default.post(name: .rfNetworkServersChanged, object: nil)
        }
    }
}
