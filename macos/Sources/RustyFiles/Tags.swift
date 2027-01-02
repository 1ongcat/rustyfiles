import AppKit
import CoreServices

/// Tags (settings_view.rs `tags`): Finder's own tags, which every Mac app shares. rustyfiles
/// keeps the list it offers (names and colours), finds tagged files with Spotlight, and renames
/// or deletes a tag on every file that has it.
@MainActor
enum TagStore {
    struct Tag: Codable, Equatable {
        var name: String
        /// Finder's colour index: 0 none, 1 gray, 2 green, 3 purple, 4 blue, 5 yellow, 6 red, 7 orange.
        var color: Int
    }

    private static let key = "tagList"

    /// The tags offered in menus, the sidebar and Home: the user's own list, or Finder's
    /// coloured tags as this Mac names them.
    static var all: [Tag] {
        get {
            if let data = UserDefaults.standard.data(forKey: key), let list = try? JSONDecoder().decode([Tag].self, from: data) { return list }
            let names = NSWorkspace.shared.fileLabels
            return names.indices.dropFirst().map { Tag(name: names[$0], color: $0) }
        }
        set {
            if let data = try? JSONEncoder().encode(newValue) { UserDefaults.standard.set(data, forKey: key) }
            NotificationCenter.default.post(name: .rfSettingsChanged, object: nil, userInfo: ["key": "tagList"])
        }
    }

    static func color(_ index: Int) -> NSColor? {
        let colors = NSWorkspace.shared.fileLabelColors
        return index > 0 && index < colors.count ? colors[index] : nil
    }

    static func color(of name: String) -> NSColor? {
        if let tag = all.first(where: { $0.name == name }) { return color(tag.color) }
        // a Finder colour tag left out of the user's own list still has its colour (issue 7148)
        return NSWorkspace.shared.fileLabels.firstIndex(of: name).flatMap { color($0) }
    }
}

/// Flowing row of Finder-style coloured tag pills for Properties and the Preview pane (issue 8403).
@MainActor
final class TagBadgeView: NSView {
    let tags: [String]
    private static let pillH: CGFloat = 18
    private static let gapX: CGFloat = 6
    private static let gapY: CGFloat = 4
    private static let padX: CGFloat = 7
    private static let dotSize: CGFloat = 8
    private static let dotGap: CGFloat = 5

    override var isFlipped: Bool { true }

    init(tags: [String]) {
        self.tags = tags
        super.init(frame: .zero)
        setContentHuggingPriority(.defaultLow, for: .horizontal)
        setContentCompressionResistancePriority(.required, for: .vertical)
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { fatalError() }

    private func pillWidth(for name: String) -> CGFloat {
        let textW = ceil((name as NSString).size(withAttributes: [.font: Metrics.textXs]).width)
        let hasDot = TagStore.color(of: name) != nil
        return Self.padX * 2 + (hasDot ? Self.dotSize + Self.dotGap : 0) + textW
    }

    private func layoutRects(in width: CGFloat) -> [(String, NSRect)] {
        let maxW = max(width, 60)
        var x: CGFloat = 0, y: CGFloat = 0
        var out: [(String, NSRect)] = []
        for tag in tags {
            let pw = min(pillWidth(for: tag), maxW)
            if x > 0 && x + pw > maxW {
                x = 0
                y += Self.pillH + Self.gapY
            }
            out.append((tag, NSRect(x: x, y: y, width: pw, height: Self.pillH)))
            x += pw + Self.gapX
        }
        return out
    }

    func height(forWidth width: CGFloat) -> CGFloat {
        guard let last = layoutRects(in: width).last else { return Self.pillH }
        return last.1.maxY
    }

    override var intrinsicContentSize: NSSize {
        let w = bounds.width > 1 ? bounds.width : 240
        return NSSize(width: NSView.noIntrinsicMetric, height: height(forWidth: w))
    }

    override func layout() {
        super.layout()
        invalidateIntrinsicContentSize()
    }

    override func draw(_ dirtyRect: NSRect) {
        let p = Palette.of(self)
        for (tag, r) in layoutRects(in: bounds.width) where r.intersects(dirtyRect) {
            let col = TagStore.color(of: tag)
            let fill = col?.withAlphaComponent(0.16) ?? p.hover
            let stroke = col?.withAlphaComponent(0.4) ?? p.divider
            let path = NSBezierPath(roundedRect: r.insetBy(dx: 0.5, dy: 0.5), xRadius: r.height / 2, yRadius: r.height / 2)
            fill.setFill()
            path.fill()
            stroke.setStroke()
            path.lineWidth = 1
            path.stroke()
            var tx = r.minX + Self.padX
            if let col {
                col.setFill()
                NSBezierPath(ovalIn: NSRect(x: tx, y: r.midY - Self.dotSize / 2, width: Self.dotSize, height: Self.dotSize)).fill()
                tx += Self.dotSize + Self.dotGap
            }
            Draw.text(tag, in: NSRect(x: tx, y: r.minY, width: max(0, r.maxX - tx - Self.padX), height: r.height),
                      font: Metrics.textXs, color: p.text)
        }
    }
}

extension TagStore {

    static let colorNames: [String] = [
        String(localized: "No colour"), String(localized: "Gray"), String(localized: "Green"), String(localized: "Purple"),
        String(localized: "Blue"), String(localized: "Yellow"), String(localized: "Red"), String(localized: "Orange"),
    ]

    /// The files that carry `name`, from Spotlight (only what it indexes).
    /// Uses CoreServices `MDQuery` synchronously in-process instead of spawning `/usr/bin/mdfind`.
    nonisolated static func files(tagged name: String) -> [String] {
        let escaped = name
            .replacingOccurrences(of: "\\", with: "\\\\")
            .replacingOccurrences(of: "\"", with: "\\\"")
        let expr = "kMDItemUserTags == \"\(escaped)\"" as CFString
        guard let query = MDQueryCreate(kCFAllocatorDefault, expr, nil, nil) else { return [] }
        MDQuerySetSearchScope(query, [kMDQueryScopeComputer] as CFArray, 0)
        guard MDQueryExecute(query, CFOptionFlags(kMDQuerySynchronous.rawValue)) else { return [] }
        let count = MDQueryGetResultCount(query)
        var paths: [String] = []
        paths.reserveCapacity(count)
        for i in 0..<count {
            guard let raw = MDQueryGetResultAtIndex(query, i) else { continue }
            let item = Unmanaged<MDItem>.fromOpaque(raw).takeUnretainedValue()
            if let path = MDItemCopyAttribute(item, kMDItemPath) as? String {
                paths.append(path)
            }
        }
        return paths
    }

    /// Gives `new` in place of `old` (nil: takes it away) on every file that has `old`.
    nonisolated static func retag(_ old: String, to new: String?) {
        let paths = files(tagged: old)
        for path in paths {
            var u = URL(fileURLWithPath: path)
            var tags = (try? u.resourceValues(forKeys: [.tagNamesKey]).tagNames) ?? []
            tags.removeAll { $0 == old }
            if let new, !tags.contains(new) { tags.append(new) }
            try? (u as NSURL).setResourceValue(tags, forKey: .tagNamesKey)
            u.removeAllCachedResourceValues()
        }
        let folders = paths.map { URL(fileURLWithPath: $0).deletingLastPathComponent() }
        DispatchQueue.main.async { MainActor.assumeIsolated { FileOps.notifyChanged(folders) } }
    }

    static func rename(_ i: Int) {
        var list = all
        guard list.indices.contains(i) else { return }
        let old = list[i].name
        guard let name = TagPrompt.ask(String(localized: "Rename the tag “\(old)”"), initial: old), name != old else { return }
        list[i].name = name
        all = list
        DispatchQueue.global(qos: .userInitiated).async { retag(old, to: name) }
    }

    static func recolor(_ i: Int) {
        var list = all
        guard list.indices.contains(i) else { return }
        let menu = NSMenu()
        for (c, title) in colorNames.enumerated() {
            let item = ClosureMenuItem(title: title) {
                list[i].color = c
                all = list
            }
            item.state = list[i].color == c ? .on : .off
            if let col = color(c) { item.image = TagStore.dot(col) }
            menu.addItem(item)
        }
        menu.popUp(positioning: nil, at: NSEvent.mouseLocation, in: nil)
    }

    static func delete(_ i: Int) {
        var list = all
        guard list.indices.contains(i) else { return }
        let name = list[i].name
        let alert = NSAlert()
        alert.messageText = String(localized: "Delete the tag “\(name)”?")
        alert.informativeText = String(localized: "The tag is taken off every item. The files are not deleted.")
        alert.addButton(withTitle: String(localized: "Delete"))
        alert.addButton(withTitle: String(localized: "Cancel"))
        guard alert.runModal() == .alertFirstButtonReturn else { return }
        list.remove(at: i)
        all = list
        DispatchQueue.global(qos: .userInitiated).async { retag(name, to: nil) }
    }

    static func add() {
        guard let name = TagPrompt.ask(String(localized: "New tag"), initial: ""), !all.contains(where: { $0.name == name }) else { return }
        all = all + [Tag(name: name, color: 0)]
    }

    static func dot(_ color: NSColor?) -> NSImage {
        NSImage(size: NSSize(width: 12, height: 12), flipped: false) { r in
            if let color {
                color.setFill()
                NSBezierPath(ovalIn: r.insetBy(dx: 1, dy: 1)).fill()
            } else {
                NSColor.secondaryLabelColor.setStroke()
                NSBezierPath(ovalIn: r.insetBy(dx: 1.5, dy: 1.5)).stroke()
            }
            return true
        }
    }

    /// The address of a tag's results page.
    static func url(_ name: String) -> URL {
        URL(string: "rustyfiles:tag/" + (name.addingPercentEncoding(withAllowedCharacters: .urlPathAllowed) ?? name))!
    }

    /// The tag a results page shows, if `url` is one.
    nonisolated static func name(of url: URL) -> String? {
        guard url.scheme == "rustyfiles" else { return nil }
        let spec = url.absoluteString.dropFirst("rustyfiles:".count)
        guard spec.hasPrefix("tag/") else { return nil }
        return String(spec.dropFirst(4)).removingPercentEncoding
    }
}

@MainActor
enum TagPrompt {
    static func ask(_ title: String, initial: String) -> String? {
        let alert = NSAlert()
        alert.messageText = title
        let field = NSTextField(string: initial)
        field.frame = NSRect(x: 0, y: 0, width: 240, height: 24)
        alert.accessoryView = field
        alert.addButton(withTitle: String(localized: "OK"))
        alert.addButton(withTitle: String(localized: "Cancel"))
        alert.window.initialFirstResponder = field
        guard alert.runModal() == .alertFirstButtonReturn else { return nil }
        let name = field.stringValue.trimmingCharacters(in: .whitespaces)
        return name.isEmpty ? nil : name
    }
}

extension SettingsContent {
    static func tagRows() -> [SettingsRow] {
        let tags = TagStore.all
        return [
            .table(
                title: String(localized: "Tags"),
                detail: String(localized: "Finder’s tags, shared with every app on this Mac. Renaming or deleting a tag changes it on every file that has it."),
                icon: "tag",
                entries: tags.map { ($0.name, nil, TagStore.color($0.color)) },
                empty: String(localized: "No tags"),
                rowActions: [
                    (String(localized: "Rename…"), { TagStore.rename($0) }),
                    (String(localized: "Colour"), { TagStore.recolor($0) }),
                    (String(localized: "Delete"), { TagStore.delete($0) }),
                ],
                buttons: [(String(localized: "New tag…"), { TagStore.add() })]),
        ]
    }
}


/// A search for tags: "tag:red", "tag:red AND work", "tag:red OR blue NOT done", read left to
/// right as on Windows (tags.rs parse_query / eval_query); "etiket:" and "ve / veya / değil" too.
enum TagQuery {
    enum Join: Equatable { case and, or, not }

    /// The expression after "tag:", or nil when the search is not one for tags.
    static func expression(_ query: String) -> String? {
        let q = query.trimmingCharacters(in: .whitespaces)
        for prefix in ["tag:", "etiket:"] where q.lowercased().hasPrefix(prefix) {
            let rest = String(q.dropFirst(prefix.count)).trimmingCharacters(in: .whitespaces)
            return rest.isEmpty ? nil : rest
        }
        return nil
    }

    static func parse(_ text: String) -> [(Join, String)] {
        var out: [(Join, String)] = []
        var join = Join.or
        var name = ""
        func flush() {
            if !name.isEmpty { out.append((join, name)); name = "" }
        }
        for word in text.split(whereSeparator: \.isWhitespace).map(String.init) {
            switch word.lowercased() {
            case "and", "ve", "&", "&&": flush(); join = .and
            case "or", "veya", "|", "||": flush(); join = .or
            case "not", "değil", "degil", "!": flush(); join = .not
            default: name += (name.isEmpty ? "" : " ") + word
            }
        }
        flush()
        return out
    }

    static func eval(_ terms: [(Join, String)], with: (String) -> Set<String>, all: () -> Set<String>) -> Set<String> {
        var set = Set<String>()
        for (i, (join, name)) in terms.enumerated() {
            let tagged = with(name)
            switch join {
            case .or: set.formUnion(tagged)
            case .and: set.formIntersection(tagged)
            case .not:
                if i == 0 { set = all() }
                set.subtract(tagged)
            }
        }
        return set
    }

    /// The paths under `root` that the expression asks for; a tag is named as in `known`,
    /// whatever its letter case.
    nonisolated static func run(_ expr: String, under root: String, known: [String]) -> [String] {
        let inside = root == "/" ? "/" : root + "/"
        func tagged(_ name: String) -> Set<String> {
            let real = known.first { $0.compare(name, options: [.caseInsensitive, .diacriticInsensitive]) == .orderedSame } ?? name
            return Set(TagStore.files(tagged: real).filter { $0.hasPrefix(inside) })
        }
        let result = eval(parse(expr), with: tagged, all: { known.reduce(into: Set<String>()) { $0.formUnion(tagged($1)) } })
        return result.sorted()
    }
}
