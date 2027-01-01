import CoreFoundation
import Foundation

/// The room is positional even if its title looks like a flag.
public struct TextExportRequest {
    public let room: String
    public let folder: String
    public let window: Int?

    public init?(_ arguments: [String]) {
        guard let title = arguments.first, !normalizedTitle(title).isEmpty, title != "KakaoTalk"
        else { return nil }
        var directory: String?
        var number: Int?
        var rest = arguments.dropFirst().makeIterator()
        while let flag = rest.next() {
            guard let value = rest.next() else { return nil }
            switch flag {
            case "--folder" where directory == nil:
                let parts = value.split(separator: "/")
                guard value.hasPrefix("/"), !parts.isEmpty,
                    !parts.contains("."), !parts.contains("..")
                else { return nil }
                directory = value
            case "--window" where number == nil:
                guard let id = Int(value), id > 0 else { return nil }
                number = id
            default: return nil
            }
        }
        guard let directory else { return nil }
        room = nfc(title)
        folder = directory
        window = number
    }

    /// The panel may show either spelling. Only the colon spelling is a
    /// basename on disk. Never pass a path from the panel to the filesystem.
    public func filename(_ stem: String) -> String? {
        let prefix = "KakaoTalk_Chat_\(room)_"
        let disk = prefix.replacingOccurrences(of: "/", with: ":", options: .literal)
        let suffix = String(stem.suffix(19))
        guard stem == prefix + suffix || stem == disk + suffix else { return nil }
        let formatter = DateFormatter()
        formatter.locale = Locale(identifier: "en_US_POSIX")
        formatter.timeZone = TimeZone(secondsFromGMT: 0)
        formatter.dateFormat = "yyyy-MM-dd-HH-mm-ss"
        guard suffix.utf8.count == 19, let date = formatter.date(from: suffix),
            formatter.string(from: date) == suffix
        else { return nil }
        return disk + suffix + ".csv"
    }
}

public enum ExportCheck: Equatable {
    case clear, open, incomplete, backgroundEmpty
}

/// Inspect roles and child links only. In particular, a Menu button can own
/// an AXMenu without adding a window or changing the focused element.
public func exportCheck<Element: Equatable>(
    app: Element?, read: (Element, [String]) -> [String: AnyObject]?,
    decode: (AnyObject) -> Element?
) -> ExportCheck {
    // nil means the app is not running. A failed AX read is never passed as nil here.
    guard let app else { return .clear }
    typealias Attributes = [String: AnyObject]
    var foundOpen = false
    func flag(_ value: AnyObject?) -> Bool? {
        guard let value, CFGetTypeID(value) == CFBooleanGetTypeID() else { return nil }
        return value as? Bool
    }
    func elements(_ attrs: Attributes, _ key: String) -> [Element]? {
        guard let raw = attrs[key] as? [AnyObject] else { return nil }
        let items = raw.compactMap(decode)
        return items.count == raw.count ? items : nil
    }
    let dialogs = ["AXSheet", "AXDialog", "AXSystemDialog"]
    func checkedRole(_ attrs: Attributes) -> String? {
        guard let role = attrs["AXRole"] as? String, role.hasPrefix("AX"), role != "AXUnknown"
        else { return nil }
        var open = dialogs.contains(role) || role == "AXMenu" || role == "AXMenuItem"
        if let raw = attrs["AXSubrole"] {
            guard let kind = raw as? String, !kind.isEmpty else { return nil }
            if dialogs.contains(kind) { open = true }
        }
        if let shown = attrs["AXShownMenuUIElement"] {
            guard decode(shown) != nil else { return nil }
            open = true
        }
        if open { foundOpen = true }
        return role
    }

    let keys = ["AXRole", "AXSubrole", "AXShownMenuUIElement"]
    func roots() -> (windows: [Element], children: [Element])? {
        guard let root = read(app, keys + ["AXWindows", "AXChildren", "AXFocusedUIElement", "AXFrontmost"]),
            checkedRole(root) == "AXApplication",
            let windows = elements(root, "AXWindows"),
            let children = elements(root, "AXChildren"), windows.allSatisfy(children.contains)
        else { return nil }
        if windows.isEmpty && flag(root["AXFrontmost"]) != false { return nil }
        // A strict read can omit focus. A present link must be readable.
        if let raw = root["AXFocusedUIElement"] {
            guard let focus = decode(raw), let focused = read(focus, keys),
                let role = checkedRole(focused)
            else { return nil }
            if role == "AXMenuBarItem" { foundOpen = true }
        }
        return (windows, children)
    }
    guard let (windows, children) = roots() else { return .incomplete }
    if foundOpen { return .open }

    // Bound the control walk. The number of chat and transcript rows
    // must not decide whether the relay can resume input.
    var remaining = 12_000
    func inspect(_ element: Element, parent: String, depth: Int) -> Bool {
        guard depth <= 32, remaining > 0,
            let attrs = read(element, keys), let role = checkedRole(attrs)
        else { return false }
        remaining -= 1
        if foundOpen { return false }
        if parent == "AXMenuBar" {
            // A closed menu bar heading can own a dormant menu definition.
            guard role == "AXMenuBarItem",
                let selected = flag(read(element, ["AXSelected"])?["AXSelected"])
            else { return false }
            if selected { foundOpen = true }
            return !selected
        }
        if role == "AXMenuBarItem" { return false }
        if role == "AXWindow" || (parent == "AXApplication" && windows.contains(element)) {
            guard parent == "AXApplication", windows.contains(element), role == "AXWindow",
                attrs["AXSubrole"] as? String == "AXStandardWindow"
            else { return false }
        }
        // The room Menu button and attached sheets live outside the
        // tables. Check the table's shown menu above and app focus in
        // roots(), without even fetching the potentially huge row array.
        if role == "AXTable" { return true }
        guard let links = read(element, ["AXChildren"]) else { return false }
        guard let items = elements(links, "AXChildren") else {
            // Strict reads can omit an unsupported attribute on a leaf.
            return links["AXChildren"] == nil
                && !["AXWindow", "AXMenuBar", "AXGroup", "AXScrollArea", "AXList", "AXOutline"].contains(role)
        }
        if items.isEmpty && (role == "AXWindow" || role == "AXMenuBar") { return false }
        return items.allSatisfy { inspect($0, parent: role, depth: depth + 1) }
    }
    guard children.allSatisfy({ inspect($0, parent: "AXApplication", depth: 1) }) else {
        return foundOpen ? .open : .incomplete
    }
    guard let after = roots(), windows == after.windows, children == after.children
    else { return .incomplete }
    if foundOpen { return .open }
    // A background app can hide its windows. Only the caller can request
    // activation and a fresh check. This observation never permits input.
    return windows.isEmpty ? .backgroundEmpty : .clear
}

public enum ExportPress: String {
    case menu = "Menu"
    case settings = "Chatroom Settings"
    case pane
    case document = "Save as a text file"
    case save = "Save"
    case cancel = "Cancel"
    case ok = "OK"
    case close
}

public enum ExportPanel<Element> {
    case save(Element, filename: String)
    case cancel(Element)
}

/// One bounded strict read. Tests use plain tokens as element identities.
public struct ExportNode<Element> {
    public let element: Element
    public let role: String
    public var subrole: String?
    public var identifier: String?
    public var title: String?
    public var detail: String?
    public var value: String?
    public var enabled: Bool
    public var frame: CGRect?
    public var children: [Self]

    public init(
        _ element: Element, _ role: String, subrole: String? = nil, identifier: String? = nil,
        title: String? = nil, detail: String? = nil, value: String? = nil,
        enabled: Bool = false, frame: CGRect? = nil, children: [Self] = []
    ) {
        self.element = element
        self.role = role
        self.subrole = subrole
        self.identifier = identifier
        self.title = title
        self.detail = detail
        self.value = value
        self.enabled = enabled
        self.frame = frame
        self.children = children
    }

    private var all: [Self] { [self] + children.flatMap(\.all) }
    private var labels: Set<String> {
        Set([title, detail, value].compactMap { $0 }.filter { !$0.isEmpty })
    }

    /// Recheck the actual element immediately before AXPress. An element
    /// can be reused by the application while its neighbours are read.
    public func allows(_ action: ExportPress) -> Bool {
        guard enabled, role == (action == .settings ? "AXMenuItem" : "AXButton") else {
            return false
        }
        if subrole == "AXCloseButton" { return action == .close && labels.isEmpty }
        switch action {
        case .close: return false
        case .pane: return labels.isEmpty
        case .save: return labels == [action.rawValue] && identifier == "OKButton"
        default: return labels == [action.rawValue]
        }
    }

    private func control(_ action: ExportPress) -> Self? {
        let role = action == .settings ? "AXMenuItem" : "AXButton"
        let matches = all.filter { $0.role == role && $0.labels.contains(action.rawValue) }
        guard matches.count == 1, let target = matches.first, target.allows(action) else { return nil }
        return target
    }

    private func shows(_ label: String) -> Bool {
        all.contains { $0.role == "AXStaticText" && ($0.value ?? $0.title) == label }
    }

    /// Never use a menu found on another window or in the app's menu bar.
    public func menuButton(open: Bool) -> Self? {
        guard let button = control(.menu),
            all.filter({ $0.role == "AXMenu" }).count == (open ? 1 : 0),
            button.children.filter({ $0.role == "AXMenu" }).count == (open ? 1 : 0)
        else { return nil }
        return button
    }

    /// -25204 is tolerable only for Menu, and only with the observed result.
    public func settingsItem(afterMenu status: Int32) -> Element? {
        guard status == 0 || status == -25204, let menu = menuButton(open: true)?.children.first(where: {
            $0.role == "AXMenu"
        }), let item = menu.control(.settings),
            menu.children.contains(where: { $0.role == "AXMenuItem" && $0.labels == ["Chatroom Settings"] }),
            item.children.isEmpty
        else { return nil }
        return item.element
    }

    private var isSettings: Bool {
        role == "AXWindow" && subrole == "AXDialog" && title == "Window"
            && shows("Chatroom Settings")
    }

    private var sheets: [Self] { all.filter { $0.role == "AXSheet" } }

    public func paneButton(room: String) -> Element? {
        guard isSettings, sheets.isEmpty, shows("Chatroom Information"),
            room != "Chatroom Information", room != "Chatroom Settings",
            all.contains(where: {
                ["AXStaticText", "AXTextField"].contains($0.role) && ($0.value ?? $0.title) == room
            })
        else { return nil }
        let panes = all.filter {
            $0.role == "AXButton" && $0.subrole != "AXCloseButton" && $0.labels.isEmpty
        }
        guard panes.count == 2, let window = frame,
            let first = panes[0].frame, let second = panes[1].frame,
            window.contains(first), window.contains(second),
            first.maxX <= window.midX, second.maxX <= window.midX,
            !first.isEmpty, !second.isEmpty, !first.intersects(second),
            first.minX < second.maxX, second.minX < first.maxX
        else { return nil }
        let lower = panes[first.minY > second.minY ? 0 : 1]
        guard lower.allows(.pane) else { return nil }
        return lower.element
    }

    public func documentButton() -> Element? {
        let areas = all.filter { $0.role == "AXScrollArea" && $0.shows("Save Messages as Documents") }
        guard isSettings, sheets.isEmpty, areas.count == 1,
            let button = areas[0].control(.document), control(.document) != nil,
            let box = button.frame
        else { return nil }
        let headings = areas[0].all.filter {
            $0.role == "AXStaticText" && ($0.value ?? $0.title) == "Save Messages as Documents"
        }
        guard headings.count == 1, let heading = headings[0].frame,
            !box.isEmpty, !heading.isEmpty, box.minY >= heading.minY
        else { return nil }
        return button.element
    }

    private var onlySheet: Self? {
        guard isSettings, sheets.count == 1 else { return nil }
        return children.first { $0.role == "AXSheet" }
    }

    public func panel(_ request: TextExportRequest) -> ExportPanel<Element>? {
        guard let sheet = onlySheet, sheet.identifier == "save-panel" else { return nil }
        let fields = sheet.all.filter { $0.identifier == "saveAsNameTextField" }
        let popups = sheet.all.filter { $0.identifier == "where popup" }
        guard fields.count == 1, fields[0].role == "AXTextField",
            let stem = fields[0].value, let filename = request.filename(stem),
            popups.count == 1, popups[0].role == "AXPopUpButton",
            let folder = popups[0].value ?? popups[0].title, !folder.isEmpty
        else { return nil }
        if folder != (request.folder as NSString).lastPathComponent {
            guard let cancel = sheet.control(.cancel) else { return nil }
            return .cancel(cancel.element)
        }
        guard let save = sheet.control(.save) else { return nil }
        return .save(save.element, filename: filename)
    }

    public func completionButton() -> Element? {
        guard let sheet = onlySheet, sheet.shows("100%"),
            sheet.shows("Successfully exported your chat history."),
            sheet.all.filter({ $0.role == "AXButton" }).count == 1
        else { return nil }
        return sheet.control(.ok)?.element
    }

    public func closeButton() -> Element? {
        let close = { (node: Self) in node.role == "AXButton" && node.subrole == "AXCloseButton" }
        guard isSettings, sheets.isEmpty, all.filter(close).count == 1,
            let button = children.first(where: close), button.allows(.close)
        else { return nil }
        return button.element
    }
}
