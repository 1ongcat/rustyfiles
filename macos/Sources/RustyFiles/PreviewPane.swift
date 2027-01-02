import AppKit
import AVFoundation
import AVKit
import ImageIO
import Quartz

/// The preview / details pane at the right of the list (preview.rs): a large picture of the
/// focused item, its name, and its properties. Quick Look draws the picture, so pictures,
/// PDFs, text, code, audio and video (playable) show as they do in Finder; a folder shows its
/// icon and how much is in it. Nothing is read on the main thread.
@MainActor
final class PreviewPane: FlippedView {
    static let minWidth: CGFloat = 220
    static let maxWidth: CGFloat = 720
    static let defaultWidth: CGFloat = 300
    /// XNU `VM_PURGABLE_VOLATILE` cache for preview probe payloads; reclaimed automatically under memory pressure.
    nonisolated static let blobCache = PurgeableByteCache(maxBytes: 32 * 1024 * 1024)

    private let visualBox = FlippedView()
    private var quickLook: QLPreviewView?
    private let edrImageView = EDRImageView()
    private let ocrButton = NSButton(title: "", target: nil, action: nil)
    private var recognizedText: String?
    private var probeWorker: IsolatedWorker?
    private let iconView = NSImageView()
    private let nameLabel = NSTextField(wrappingLabelWithString: "")
    private let rows = FlippedView()
    private let empty = NSTextField(labelWithString: String(localized: "Select an item to preview"))
    private let emptyIcon = NSImageView()
    private let scroll = NSScrollView()
    private let content = FlippedView()
    private var shown: URL?
    private var properties: [(String, String)] = []
    private var generation = 0
    /// The file whose playback last stopped part way, and where (seconds): back on it, the
    /// player is put at that place, so Play goes on from there (issue 326). One for the app,
    /// as the pane of another tab or window may be the one that shows the file next.
    private static var resume: (url: URL, at: Double)?

    override init(frame: NSRect) {
        super.init(frame: frame)
        visualBox.wantsLayer = true
        visualBox.layer?.cornerRadius = Metrics.radius
        visualBox.layer?.masksToBounds = true
        iconView.imageScaling = .scaleProportionallyUpOrDown
        visualBox.addSubview(iconView)
        edrImageView.isHidden = true
        visualBox.addSubview(edrImageView)
        ocrButton.bezelStyle = .recessed
        ocrButton.isBordered = true
        ocrButton.controlSize = .small
        ocrButton.font = Metrics.textXs
        ocrButton.image = NSImage(systemSymbolName: "text.viewfinder", accessibilityDescription: nil)
        ocrButton.imagePosition = .imageLeading
        ocrButton.title = String(localized: "Copy Text")
        ocrButton.target = self
        ocrButton.action = #selector(copyRecognizedText)
        ocrButton.isHidden = true
        visualBox.addSubview(ocrButton)
        nameLabel.font = NSFont.systemFont(ofSize: 14, weight: .semibold)
        nameLabel.maximumNumberOfLines = 4
        nameLabel.isSelectable = true
        empty.font = Metrics.textSm
        empty.alignment = .center
        emptyIcon.image = Icons.named("panel-right")
        emptyIcon.contentTintColor = .tertiaryLabelColor
        [visualBox, nameLabel, rows].forEach(content.addSubview)
        scroll.documentView = content
        scroll.drawsBackground = false
        scroll.hasVerticalScroller = true
        scroll.autohidesScrollers = true
        [scroll, empty, emptyIcon].forEach(addSubview)
        show(nil)
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { fatalError() }

    /// Under the list (Appearance › Preview pane position): the picture at the left, the
    /// name and properties beside it (preview_wide.rs).
    var atBottom = false { didSet { if atBottom != oldValue { needsLayout = true; needsDisplay = true } } }

    override func viewDidChangeEffectiveAppearance() {
        super.viewDidChangeEffectiveAppearance()
        let p = Palette.of(self)
        nameLabel.textColor = p.text
        empty.textColor = p.textSecondary
        for pair in rows.subviews.chunked(2) {
            guard pair.count == 2, let key = pair[0] as? NSTextField, let value = pair[1] as? NSTextField else { continue }
            key.textColor = p.textSecondary
            value.textColor = p.text
        }
        needsLayout = true
        needsDisplay = true
    }

    override func draw(_ dirtyRect: NSRect) {
        // the divider on the side next to the list (`border_l_1`, or `border_t_1` at the bottom)
        let p = Palette.of(self)
        p.divider.setFill()
        (atBottom ? NSRect(x: 0, y: 0, width: bounds.width, height: 1) : NSRect(x: 0, y: 0, width: 1, height: bounds.height)).fill()
    }

    override func layout() {
        super.layout()
        let p = Palette.of(self)
        visualBox.layer?.backgroundColor = p.hover.cgColor
        scroll.frame = atBottom ? NSRect(x: 0, y: 1, width: bounds.width, height: bounds.height - 1) : NSRect(x: 1, y: 0, width: bounds.width - 1, height: bounds.height)
        emptyIcon.frame = NSRect(x: (bounds.width - 32) / 2, y: bounds.height / 2 - 40, width: 32, height: 32)
        empty.frame = NSRect(x: 12, y: bounds.height / 2, width: bounds.width - 24, height: 20)
        empty.textColor = p.textSecondary
        layoutContent()
    }

    /// `p_3 gap_3`: the picture 232 high, the name, then the property rows.
    private func layoutContent() {
        let details = AppSettings.previewDetails
        nameLabel.isHidden = !details
        rows.isHidden = !details
        if !details {
            // only the picture, as large as the pane
            let w = scroll.contentSize.width, h = scroll.contentSize.height
            visualBox.frame = NSRect(x: 12, y: 12, width: w - 24, height: h - 24)
            quickLook?.frame = visualBox.bounds
            edrImageView.frame = visualBox.bounds
            layoutOcrButton()
            iconView.frame = NSRect(x: (w - 24 - 96) / 2, y: (h - 24 - 96) / 2, width: 96, height: 96)
            content.frame = NSRect(x: 0, y: 0, width: w, height: h)
            return
        }
        if atBottom { return layoutWide() }
        let w = scroll.contentSize.width
        let inner = w - 24
        var y: CGFloat = 12
        let visualH: CGFloat = 232
        visualBox.frame = NSRect(x: 12, y: y, width: inner, height: visualH)
        quickLook?.frame = visualBox.bounds
        edrImageView.frame = visualBox.bounds
        layoutOcrButton()
        iconView.frame = NSRect(x: (inner - 96) / 2, y: (visualH - 96) / 2, width: 96, height: 96)
        y += visualH + 12
        nameLabel.preferredMaxLayoutWidth = inner
        let nh = nameLabel.sizeThatFits(NSSize(width: inner, height: 200)).height
        nameLabel.frame = NSRect(x: 12, y: y, width: inner, height: nh)
        y += nh + 12
        let rh = layoutRows(width: inner)
        rows.frame = NSRect(x: 12, y: y, width: inner, height: rh)
        y += rh + 12
        content.frame = NSRect(x: 0, y: 0, width: w, height: max(y, scroll.contentSize.height))
    }

    private func layoutWide() {
        let w = scroll.contentSize.width, h = scroll.contentSize.height
        let side = min(h - 24, 320, w * 0.4)
        visualBox.frame = NSRect(x: 12, y: 12, width: side, height: side)
        quickLook?.frame = visualBox.bounds
        edrImageView.frame = visualBox.bounds
        layoutOcrButton()
        iconView.frame = NSRect(x: (side - 96) / 2, y: (side - 96) / 2, width: 96, height: 96)
        let x = 12 + side + 16, inner = w - x - 12
        nameLabel.preferredMaxLayoutWidth = inner
        let nh = nameLabel.sizeThatFits(NSSize(width: inner, height: 200)).height
        nameLabel.frame = NSRect(x: x, y: 12, width: inner, height: nh)
        let rh = layoutRows(width: inner)
        rows.frame = NSRect(x: x, y: 12 + nh + 10, width: inner, height: rh)
        content.frame = NSRect(x: 0, y: 0, width: w, height: max(12 + nh + 10 + rh + 12, side + 24, h))
    }

    /// Key 92 wide in the secondary colour, the value beside it (`prop_row`).
    private func layoutRows(width: CGFloat) -> CGFloat {
        var y: CGFloat = 0
        for pair in rows.subviews.chunked(2) {
            guard pair.count == 2, let key = pair[0] as? NSTextField else { continue }
            let vw = width - 92 - 8
            let h: CGFloat
            if let value = pair[1] as? NSTextField {
                value.preferredMaxLayoutWidth = vw
                h = max(value.sizeThatFits(NSSize(width: vw, height: 400)).height, 16)
            } else if let badges = pair[1] as? TagBadgeView {
                h = max(badges.height(forWidth: vw), 18)
            } else {
                h = 16
            }
            key.frame = NSRect(x: 0, y: y, width: 92, height: 16)
            pair[1].frame = NSRect(x: 100, y: y, width: vw, height: h)
            y += h + 6
        }
        return max(y - 6, 0)
    }

    // MARK: what it shows

    /// Shows `url` (the focused item), or the empty prompt for nil.
    /// `knownFolderCount` comes from `getattrlistbulk(ATTR_DIR_ENTRYCOUNT)` so folder item counts
    /// render immediately with zero extra syscalls.
    func show(_ url: URL?, knownFolderCount: UInt32? = nil) {
        guard url != shown || url == nil else { return }
        probeWorker?.cancel()
        probeWorker = nil
        rememberPlace()
        shown = url
        generation += 1
        let none = url == nil
        scroll.isHidden = none
        empty.isHidden = !none
        emptyIcon.isHidden = !none
        guard let url else {
            quickLook?.previewItem = nil
            edrImageView.cgImage = nil
            edrImageView.isHidden = true
            ocrButton.isHidden = true
            recognizedText = nil
            return
        }
        edrImageView.cgImage = nil
        edrImageView.isHidden = true
        ocrButton.isHidden = true
        ocrButton.title = String(localized: "Copy Text")
        recognizedText = nil
        let values = try? url.resourceValues(forKeys: [.isDirectoryKey, .isPackageKey])
        let folder = values?.isDirectory == true && values?.isPackage != true
        nameLabel.stringValue = FileManager.default.displayName(atPath: url.path)

        let onlineOnly = !folder && FileListController.isOnlineOnly(url.path)
        if folder || onlineOnly {
            quickLook?.isHidden = true
            quickLook?.previewItem = nil
            iconView.isHidden = false
            iconView.image = NSWorkspace.shared.icon(forFile: url.path)
            if onlineOnly {
                // Preview a dataless file by its Quick Look thumbnail only: QLPreviewView and
                // slowProperties (AVURLAsset / CGImageSource) open and map the file, which makes
                // a provider that materializes on read download the whole file (issue 7622).
                let v = Self.quickPropertiesRaw(url)
                let size = UInt64(v?.fileSize ?? 0)
                let ms = Int64((v?.contentModificationDate?.timeIntervalSince1970 ?? 0) * 1000)
                let key = ThumbnailCache.key(url.path, size: size, modifiedMs: ms)
                let scale = window?.backingScaleFactor ?? 2
                ThumbnailCache.shared.request(url.path, key: key, scale: scale) { [weak self] img in
                    Task { @MainActor [weak self] in
                        guard let self, self.shown == url else { return }
                        self.iconView.image = img
                    }
                }
            }
        } else if MediaPreviewEngine.isImage(url.path) {
            quickLook?.isHidden = true
            quickLook?.previewItem = nil
            iconView.isHidden = true
            edrImageView.isHidden = false
            let gen = generation
            let v = Self.quickPropertiesRaw(url)
            let ocrKey = "\(url.path):\(v?.fileSize ?? 0):\(v?.contentModificationDate?.timeIntervalSince1970 ?? 0)"
            // Stage 1: fast low-res preview (~5ms), Stage 2: full HDR/EDR hardware decode.
            DispatchQueue.global(qos: .userInitiated).async {
                if let fast = MediaPreviewEngine.decodeImageThumbnailSync(
                    path: url.path, maxPixelSize: 512, preferEmbeddedFirst: true
                ) {
                    DispatchQueue.main.async {
                        MainActor.assumeIsolated {
                            guard gen == self.generation else { return }
                            if self.edrImageView.cgImage == nil {
                                self.edrImageView.cgImage = fast
                            }
                        }
                    }
                }
                if let full = MediaPreviewEngine.decodePreviewImage(url: url, maxPixelSize: 2048, preferHDR: true) {
                    DispatchQueue.main.async {
                        MainActor.assumeIsolated {
                            guard gen == self.generation else { return }
                            self.edrImageView.cgImage = full
                        }
                    }
                }
            }
            // Offline ANE Vision OCR cached in VM_PURGABLE_VOLATILE blobCache.
            DispatchQueue.global(qos: .utility).async {
                guard let text = MediaPreviewEngine.recognizeImageText(url: url, cacheKey: ocrKey) else { return }
                DispatchQueue.main.async {
                    MainActor.assumeIsolated {
                        guard gen == self.generation else { return }
                        self.recognizedText = text
                        self.ocrButton.isHidden = false
                        self.layoutOcrButton()
                    }
                }
            }
        } else {
            if quickLook == nil, let q = QLPreviewView(frame: visualBox.bounds, style: .compact) {
                q.autostarts = false
                q.shouldCloseWithWindow = false
                visualBox.addSubview(q)
                quickLook = q
            }
            quickLook?.isHidden = false
            iconView.isHidden = true
            quickLook?.previewItem = url as NSURL
            if let r = Self.resume, r.url == url { putBack(at: r.at, gen: generation, tries: 20) }
        }
        setProperties(Self.quickProperties(url, folder: folder, knownFolderCount: knownFolderCount))
        let gen = generation
        let isCloud = onlineOnly || CloudItemStatus.isCloudPath(url)
        let hasCount = knownFolderCount != nil
        let onDisk = AppSettings.folderSizeOnDisk
        if onlineOnly {
            // issue 7622: never run slowProperties on a dataless item; only read cached cloud status metadata.
            DispatchQueue.global(qos: .userInitiated).async {
                let status = CloudItemStatus.status(for: url)
                guard let status else { return }
                DispatchQueue.main.async {
                    MainActor.assumeIsolated {
                        guard gen == self.generation else { return }
                        self.setProperties(self.properties + [(String(localized: "Cloud status"), status.detailLabel)])
                    }
                }
            }
            needsLayout = true
            return
        }
        // the slow ones (folder contents, picture size, duration) come when they are known
        DispatchQueue.global(qos: .userInitiated).async {
            var more: [(String, String)] = []
            if isCloud, let status = CloudItemStatus.status(for: url) {
                more.append((String(localized: "Cloud status"), status.detailLabel))
            }
            more.append(contentsOf: Self.slowProperties(url, folder: folder, skipContains: hasCount, onDisk: onDisk))
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    guard gen == self.generation, !more.isEmpty else { return }
                    self.setProperties(self.properties + more)
                }
            }
        }
        needsLayout = true
    }

    private func layoutOcrButton() {
        ocrButton.sizeToFit()
        let bw = max(ocrButton.frame.width + 8, 76)
        let bh: CGFloat = 22
        ocrButton.frame = NSRect(
            x: max(6, visualBox.bounds.width - bw - 8),
            y: max(6, visualBox.bounds.height - bh - 8),
            width: bw,
            height: bh
        )
    }

    @objc private func copyRecognizedText() {
        guard let text = recognizedText, !text.isEmpty else { return }
        NSPasteboard.general.clearContents()
        NSPasteboard.general.setString(text, forType: .string)
        ocrButton.title = String(localized: "Copied")
        layoutOcrButton()
        let gen = generation
        DispatchQueue.main.asyncAfter(deadline: .now() + 1.2) { [weak self] in
            MainActor.assumeIsolated {
                guard let self, self.generation == gen else { return }
                self.ocrButton.title = String(localized: "Copy Text")
                self.layoutOcrButton()
            }
        }
    }

    /// Runs an isolated, cancellable preview probe via `posix_spawn` + `kqueue(EVFILT_PROC)`,
    /// automatically cancelled if the user moves focus to another item.
    func runIsolatedProbe(
        program: String, args: [String], timeoutMs: UInt32 = 1500, maxBytes: UInt32 = 256 * 1024,
        done: @escaping @MainActor (WorkerOutput?) -> Void
    ) {
        probeWorker?.cancel()
        let worker = IsolatedWorker()
        probeWorker = worker
        let gen = generation
        DispatchQueue.global(qos: .utility).async {
            let result = try? worker.run(program: program, args: args, timeoutMs: timeoutMs, maxBytes: maxBytes)
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    guard gen == self.generation else { return }
                    done(result)
                }
            }
        }
    }

    /// Quick Look's player, when the shown item is a sound or a video it has loaded.
    private var player: AVPlayer? {
        func find(_ v: NSView) -> AVPlayerView? {
            if let p = v as? AVPlayerView { return p }
            for s in v.subviews { if let p = find(s) { return p } }
            return nil
        }
        return quickLook.flatMap(find)?.player
    }

    /// Before the pane shows something else: where the shown file's playback stopped. One that
    /// had hardly begun or was at its end starts over next time (preview.rs `left_at`).
    private func rememberPlace() {
        guard let url = shown, let p = player, let item = p.currentItem else { return }
        let at = p.currentTime().seconds, length = item.duration.seconds
        let edge = 2.0
        if length.isFinite, length > 0, at >= edge, at < length - edge {
            Self.resume = (url, at)
        } else if Self.resume?.url == url {
            Self.resume = nil
        }
        p.pause()
    }

    /// Puts the newly shown file's player at `at` once Quick Look has made it.
    private func putBack(at: Double, gen: Int, tries: Int) {
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.15) { [weak self] in
            MainActor.assumeIsolated {
                guard let self, self.generation == gen, tries > 0 else { return }
                guard let p = self.player, p.currentItem?.status == .readyToPlay else {
                    return self.putBack(at: at, gen: gen, tries: tries - 1)
                }
                p.seek(to: CMTime(seconds: at, preferredTimescale: 600), toleranceBefore: .zero, toleranceAfter: .zero)
            }
        }
    }

    /// Forgets what it showed, so the next `show` reads it again (the file changed).
    func reload() {
        let u = shown
        shown = nil
        show(u)
    }

    private func setProperties(_ list: [(String, String)]) {
        properties = list
        rows.subviews.forEach { $0.removeFromSuperview() }
        let p = Palette.of(self)
        let tagsKey = String(localized: "Tags")
        for (k, v) in list {
            let key = NSTextField(labelWithString: k)
            key.font = Metrics.textXs
            key.textColor = p.textSecondary
            key.lineBreakMode = .byTruncatingTail
            rows.addSubview(key)
            if k == tagsKey {
                let tagList = v.split(separator: "\u{1F}").map(String.init)
                rows.addSubview(TagBadgeView(tags: tagList.isEmpty ? [v] : tagList))
            } else {
                let value = NSTextField(wrappingLabelWithString: v)
                value.font = Metrics.textXs
                value.textColor = p.text
                value.isSelectable = true
                rows.addSubview(value)
            }
        }
        needsLayout = true
    }

    // MARK: properties

    private static let keys: Set<URLResourceKey> = [
        .localizedTypeDescriptionKey, .fileSizeKey, .contentModificationDateKey, .creationDateKey,
        .contentAccessDateKey, .isHiddenKey, .isWritableKey,
    ]

    private static func when(_ d: Date?) -> String? {
        guard let d else { return nil }
        return ItemDisplay.date(Int64(d.timeIntervalSince1970 * 1000), style: AppSettings.dateStyle)
    }

    nonisolated private static func quickPropertiesRaw(_ url: URL) -> URLResourceValues? { try? url.resourceValues(forKeys: keys) }

    /// The box shown when the pointer rests on an item (Explorer's info tip, folder_view.rs
    /// `item_tooltip_text`): its name, then type, size, dates and a picture's dimensions.
    static func hoverDetails(_ url: URL, folder: Bool) -> String {
        let v = quickPropertiesRaw(url)
        var lines = [FileManager.default.displayName(atPath: url.path)]
        func add(_ k: String, _ value: String?) { if let value, !value.isEmpty { lines.append("\(k): \(value)") } }
        add(String(localized: "Type"), v?.localizedTypeDescription ?? (folder ? String(localized: "Folder") : nil))
        if !folder { add(String(localized: "Size"), v?.fileSize.map { formatSize(bytes: UInt64($0)) }) }
        // CGImageSource opens the file to probe its header; on a dataless File Provider item
        // reading any content materializes the whole cloud file just for a tooltip (issue 7622).
        if !folder, !FileListController.isOnlineOnly(url.path), let src = CGImageSourceCreateWithURL(url as CFURL, nil),
            let props = CGImageSourceCopyPropertiesAtIndex(src, 0, nil) as? [CFString: Any],
            let w = props[kCGImagePropertyPixelWidth] as? Int, let h = props[kCGImagePropertyPixelHeight] as? Int
        {
            add(String(localized: "Dimensions"), "\(w) × \(h)")
        }
        add(String(localized: "Modified"), when(v?.contentModificationDate))
        add(String(localized: "Created"), when(v?.creationDate))
        return lines.joined(separator: "\n")
    }

    private static func quickProperties(_ url: URL, folder: Bool, knownFolderCount: UInt32? = nil) -> [(String, String)] {
        let v = quickPropertiesRaw(url)
        var out: [(String, String)] = []
        out.append((String(localized: "Type"), v?.localizedTypeDescription ?? (folder ? String(localized: "Folder") : "")))
        if folder, let n = knownFolderCount {
            out.append((String(localized: "Contains"), n == 1 ? String(localized: "1 item") : String(localized: "\(n) items")))
        }
        if !folder, let s = v?.fileSize { out.append((String(localized: "Size"), formatSize(bytes: UInt64(s)))) }
        if let m = when(v?.contentModificationDate) { out.append((String(localized: "Modified"), m)) }
        if let c = when(v?.creationDate) { out.append((String(localized: "Created"), c)) }
        if let a = when(v?.contentAccessDate) { out.append((String(localized: "Accessed"), a)) }
        // zero-width spaces after each "/" let long paths wrap at folder boundaries
        out.append((String(localized: "Location"), url.deletingLastPathComponent().path.replacingOccurrences(of: "/", with: "/\u{200B}")))
        var attrs: [String] = []
        if v?.isHidden == true { attrs.append(String(localized: "Hidden")) }
        if v?.isWritable == false { attrs.append(String(localized: "Read only")) }
        if !attrs.isEmpty { out.append((String(localized: "Attributes"), attrs.joined(separator: ", "))) }
        return out
    }

    /// What the "Contains" row says.
    nonisolated static func containsText(_ folder: URL) -> String {
        guard let n = try? FileManager.default.contentsOfDirectory(atPath: folder.path).count else {
            return String(localized: "Unknown")
        }
        return n == 1 ? String(localized: "1 item") : String(localized: "\(n) items")
    }

    /// Read off the main thread: a folder's contents and size; a picture's dimensions; a
    /// recording's length; Finder tags.
    nonisolated private static func slowProperties(_ url: URL, folder: Bool, skipContains: Bool = false, onDisk: Bool = false) -> [(String, String)] {
        var out: [(String, String)] = []
        if folder {
            if !skipContains {
                out.append((String(localized: "Contains"), containsText(url)))
            }
            // a folder at the root of a disk (Users, System, Applications…) is most of the disk:
            // its size waits for "Calculate size", as in the list (issue 324)
            let parent = url.deletingLastPathComponent()
            let atRoot = parent.path == "/" || ((try? parent.resourceValues(forKeys: [.isVolumeKey]).isVolume) ?? false)
            let isVolume = (try? url.resourceValues(forKeys: [.isVolumeKey]).isVolume) ?? false
            if !atRoot && !isVolume {
                let bytes = onDisk
                    ? folderSizeWith(path: url.path, onDisk: true)
                    : folderSize(path: url.path)
                out.append((String(localized: "Size"), formatSize(bytes: bytes)))
            }
        } else if let src = CGImageSourceCreateWithURL(url as CFURL, nil),
            let props = CGImageSourceCopyPropertiesAtIndex(src, 0, nil) as? [CFString: Any],
            let w = props[kCGImagePropertyPixelWidth] as? Int, let h = props[kCGImagePropertyPixelHeight] as? Int
        {
            out.append((String(localized: "Dimensions"), "\(w) × \(h)"))
            if let color = MediaPreviewEngine.imageColorSummary(props: props, source: src) {
                out.append((String(localized: "Color"), color))
            }
            if let exif = props[kCGImagePropertyExifDictionary] as? [CFString: Any], let taken = exif[kCGImagePropertyExifDateTimeOriginal] as? String {
                out.append((String(localized: "Taken"), taken))
            }
            if let tiff = props[kCGImagePropertyTIFFDictionary] as? [CFString: Any], let model = tiff[kCGImagePropertyTIFFModel] as? String {
                out.append((String(localized: "Camera"), model))
            }
        } else {
            let asset = AVURLAsset(url: url)
            let semaphore = DispatchSemaphore(value: 0)
            nonisolated(unsafe) var seconds: Double = 0
            Task.detached {
                if let d = try? await asset.load(.duration), d.isNumeric { seconds = d.seconds }
                semaphore.signal()
            }
            _ = semaphore.wait(timeout: .now() + 2)
            if seconds > 0 {
                let s = Int(seconds.rounded())
                let text = s >= 3600 ? String(format: "%d:%02d:%02d", s / 3600, s / 60 % 60, s % 60) : String(format: "%d:%02d", s / 60, s % 60)
                out.append((String(localized: "Length"), text))
            } else if !FileListController.isOnlineOnly(url.path) {
                let ext = url.pathExtension.lowercased()
                if ["pem", "crt", "cer", "der"].contains(ext),
                   let cert = inspectCertificateFile(path: url.path)
                {
                    let status = cert.isExpired ? " (Expired)" : ""
                    out.append((String(localized: "Certificate"), "\(cert.commonName ?? cert.subject)\(status)"))
                    if let exp = cert.notAfterEpochSecs {
                        out.append((String(localized: "Expires"), Date(timeIntervalSince1970: exp).formatted(date: .abbreviated, time: .shortened)))
                    }
                    if let fp = cert.publicKeySha256 {
                        out.append((String(localized: "PubKey SHA-256"), String(fp.prefix(24)) + "…"))
                    }
                } else if ext == "plist", let fmt = inspectPlistFormat(path: url.path) {
                    out.append((String(localized: "Plist Format"), fmt))
                } else if ["icc", "icm"].contains(ext), let icc = inspectIccProfileFile(path: url.path) {
                    if let desc = icc.description, !desc.isEmpty {
                        out.append((String(localized: "Color Profile"), desc))
                    }
                    out.append((String(localized: "Gamut"), icc.isWideGamut ? "Wide Gamut" : "Standard"))
                } else if ["jpg", "jpeg", "png", "heic", "heif", "webp", "tif", "tiff", "bmp", "gif"].contains(ext),
                          let img = inspectImageNative(path: url.path)
                {
                    out.append((String(localized: "Image"), "\(img.width)×\(img.height)\(img.hasAlpha ? " · Alpha" : "")"))
                    if let luma = img.meanLuma {
                        out.append((String(localized: "Mean Luma"), String(format: "%.0f / 255", luma)))
                    }
                }
                let meta = quickPropertiesRaw(url)
                let cacheKey = "lines:\(url.path):\(meta?.fileSize ?? 0):\(meta?.contentModificationDate?.timeIntervalSince1970 ?? 0)"
                if let cached = blobCache.get(key: cacheKey), let text = String(data: cached, encoding: .utf8), !text.isEmpty {
                    out.append((String(localized: "Lines"), text))
                } else if let stats = try? inspectTextFileNeon(path: url.path, maxBytes: 1 << 20),
                    !stats.isLikelyBinary, stats.lineCount > 0
                {
                    let suffix = stats.bytesScanned >= (1 << 20) ? "+" : ""
                    let text = "\(stats.lineCount)\(suffix)"
                    _ = blobCache.store(key: cacheKey, data: Data(text.utf8))
                    out.append((String(localized: "Lines"), text))
                    if let intel = analyzeTextFileIntelligence(path: url.path, maxBytes: 16 * 1024) {
                        if let lang = intel.language {
                            out.append((String(localized: "Language"), lang))
                        }
                        let linkCount = intel.urlCount + intel.emailCount
                        if linkCount > 0 {
                            out.append((String(localized: "Links"), "\(linkCount)"))
                        }
                    }
                }
            }
        }
        if let tags = try? url.resourceValues(forKeys: [.tagNamesKey]).tagNames, !tags.isEmpty {
            out.append((String(localized: "Tags"), tags.joined(separator: "\u{1F}")))
        }
        return out
    }
}

/// The pane's left edge: drag to resize (the pane grows to the left).
@MainActor
final class PreviewResizeHandle: FlippedView {
    var onDrag: ((CGFloat) -> Void)?
    var currentWidth: () -> CGFloat = { PreviewPane.defaultWidth }
    private var start: (x: CGFloat, width: CGFloat)?

    override var mouseDownCanMoveWindow: Bool { false }
    override func resetCursorRects() { addCursorRect(bounds, cursor: .resizeLeftRight) }
    override func mouseDown(with event: NSEvent) { start = (event.locationInWindow.x, currentWidth()) }

    override func mouseDragged(with event: NSEvent) {
        guard let start else { return }
        onDrag?(min(max(start.width - (event.locationInWindow.x - start.x), PreviewPane.minWidth), PreviewPane.maxWidth))
    }

    override func mouseUp(with event: NSEvent) { start = nil }
}

extension Array {
    func chunked(_ n: Int) -> [[Element]] {
        stride(from: 0, to: count, by: n).map { Array(self[$0..<Swift.min($0 + n, count)]) }
    }
}
