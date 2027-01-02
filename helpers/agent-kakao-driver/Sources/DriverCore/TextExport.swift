import CoreFoundation
import Foundation

/// The room is positional even if its title looks like a flag.
public struct TextExportRequest {
    public let room: String
    public let folder: String
    public let window: Int?
    public var folderName: String { (folder as NSString).lastPathComponent }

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

/// The standalone check skips transcript rows, where a photo menu can remain open.
public func exportCheckWithPopups(
    _ walk: ExportCheck, pid: Int?, windows: () -> [[String: Any]]?
) -> ExportCheck {
    guard walk == .clear, let pid else { return walk }
    guard let popups = popupNumbers(windows(), pid: pid, forPhoto: false) else { return .incomplete }
    return popups.isEmpty ? .clear : .open
}

/// Inspect roles and child links only. In particular, a Menu button can own
/// an AXMenu without adding a window or changing the focused element.
public func exportCheck<Element: Equatable>(
    app: Element?, read: (Element, [String]) -> [String: AnyObject]?,
    decode: (AnyObject) -> Element?,
    expectedWindows: [Element]? = nil,
    allowing: (button: Element, menu: ExportNode<Element>)? = nil
) -> ExportCheck {
    // nil means the app is not running. A failed AX read is never passed as nil here.
    guard let app else { return expectedWindows == nil ? .clear : .incomplete }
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
    func checkedRole(_ attrs: Attributes, of element: Element) -> String? {
        guard let role = attrs["AXRole"] as? String, role.hasPrefix("AX"), role != "AXUnknown"
        else { return nil }
        var open = dialogs.contains(role)
        if role == "AXMenu" || role == "AXMenuItem" {
            // Focus can point into the one room menu read separately before Escape.
            open = allowing?.menu.all.contains { $0.element == element && $0.role == role } != true
        }
        if let raw = attrs["AXSubrole"] {
            guard let kind = raw as? String, !kind.isEmpty else { return nil }
            if dialogs.contains(kind) { open = true }
        }
        if let shown = attrs["AXShownMenuUIElement"] {
            guard let menu = decode(shown) else { return nil }
            if element != allowing?.button || menu != allowing?.menu.element { open = true }
        }
        if open { foundOpen = true }
        return role
    }

    let keys = ["AXRole", "AXSubrole", "AXShownMenuUIElement"]
    func roots() -> (windows: [Element], children: [Element])? {
        guard let root = read(app, keys + ["AXWindows", "AXChildren", "AXFocusedUIElement", "AXFrontmost"]),
            checkedRole(root, of: app) == "AXApplication",
            let windows = elements(root, "AXWindows"), expectedWindows == nil || windows == expectedWindows,
            let children = elements(root, "AXChildren"), windows.allSatisfy(children.contains)
        else { return nil }
        if windows.isEmpty && flag(root["AXFrontmost"]) != false { return nil }
        // A strict read can omit focus. A present link must be readable.
        if let raw = root["AXFocusedUIElement"] {
            guard let focus = decode(raw), let focused = read(focus, keys),
                let role = checkedRole(focused, of: focus)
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
    var seenRoomMenu = false
    func inspect(_ element: Element, parent: String, depth: Int) -> Bool {
        guard depth <= 32, remaining > 0,
            let attrs = read(element, keys), let role = checkedRole(attrs, of: element)
        else { return false }
        remaining -= 1
        if foundOpen { return false }
        // Only the identified button may own that menu. Its own complete
        // tree is re-read separately at the point of input.
        if role == "AXMenu" || role == "AXMenuItem" { return false }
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
        return items.allSatisfy { child in
            if let allowing, element == allowing.button, child == allowing.menu.element {
                guard role == "AXButton", !seenRoomMenu else { return false }
                seenRoomMenu = true
                return true
            }
            return inspect(child, parent: role, depth: depth + 1)
        }
    }
    guard children.allSatisfy({ inspect($0, parent: "AXApplication", depth: 1) }) else {
        return foundOpen ? .open : .incomplete
    }
    guard allowing == nil || seenRoomMenu,
        let after = roots(), windows == after.windows, children == after.children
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
    case folderPopup, folderItem
    case save = "Save"
    case cancel = "Cancel"
    case ok = "OK"
    case close
}

public enum ExportPanel<Element> {
    case save(Element, filename: String)
    case cancel(Element)
}

public enum ExportFolderProblem: String {
    case unavailable, repeated
}

public enum ExportFolderChoice<Element: Equatable>: Equatable {
    case choose(Element)
    case dismiss(ExportFolderProblem)
}

public enum ExportFolderAction<Element: Equatable>: Equatable {
    case open(Element), choose(Element), dismiss(Element, ExportFolderProblem)
    case save(Element), cancel(Element)
}

public enum ExportPanelOutcome: Equatable {
    case saved(String), cancelled(ExportFolderProblem)
}

fileprivate struct ExportPanelState<Element> {
    let sheet: Element
    let field: Element
    let stem: String
    let popup: ExportNode<Element>
    let folder: String
    let menu: ExportNode<Element>?
    let save: ExportNode<Element>?
    let target: ExportPanel<Element>?

    func agreesWithClosedPanel(_ other: Self) -> Bool where Element: Equatable {
        target != nil && target == other.target && folder == other.folder
            && popup.enabled == other.popup.enabled && save?.element == other.save?.element
            && save?.enabled == other.save?.enabled
    }

    func closedTarget() throws -> ExportPanel<Element> {
        guard let target else { throw ExportReadError.mismatch }
        return target
    }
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

    fileprivate var all: [Self] { [self] + children.flatMap(\.all) }
    private var labels: Set<String> {
        Set([title, detail, value].compactMap { $0 }.filter { !$0.isEmpty })
    }

    /// Recheck the actual element immediately before AXPress. An element
    /// can be reused by the application while its neighbours are read.
    public func allows(_ action: ExportPress, folderName: String? = nil) -> Bool {
        guard enabled else { return false }
        switch action {
        case .folderPopup:
            guard let folderName, let shown = value ?? title, !shown.isEmpty else { return false }
            return role == "AXPopUpButton" && identifier == "where popup" && shown != folderName
                && !all.contains(where: { $0.role == "AXMenu" })
        case .folderItem:
            return role == "AXMenuItem" && folderName != nil && title == folderName && children.isEmpty
        default: return matches(action)
        }
    }

    private func matches(_ action: ExportPress) -> Bool {
        guard role == (action == .settings ? "AXMenuItem" : "AXButton") else {
            return false
        }
        if subrole == "AXCloseButton" { return action == .close && labels.isEmpty }
        switch action {
        case .close, .folderPopup, .folderItem: return false
        case .pane: return labels.isEmpty
        case .settings: return labels == [action.rawValue] && children.isEmpty
        case .save: return labels == [action.rawValue] && identifier == "OKButton"
        default: return labels == [action.rawValue]
        }
    }

    private func candidates(_ action: ExportPress) -> [Self] {
        let role = action == .settings ? "AXMenuItem" : "AXButton"
        return all.filter { $0.role == role && $0.labels.contains(action.rawValue) }
    }

    private func control(_ action: ExportPress) -> Self? {
        let targets = candidates(action)
        guard targets.count == 1, let target = targets.first, target.allows(action) else { return nil }
        return target
    }

    /// A correctly identified button can still be disabled while the pane loads.
    private func readyTarget(_ action: ExportPress) throws -> Element {
        guard matches(action) else { throw ExportReadError.mismatch }
        guard enabled else { throw ExportReadError.incomplete }
        return element
    }

    private func shows(_ label: String) -> Bool {
        all.contains { $0.role == "AXStaticText" && ($0.value ?? $0.title) == label }
    }

    /// Every menu in the window must belong to the one direct menu's subtree.
    public func menuButton(open: Bool) -> Self? {
        guard let button = control(.menu), sheets.isEmpty else { return nil }
        let menus = all.filter { $0.role == "AXMenu" }
        if !open { return menus.isEmpty ? button : nil }
        let direct = button.children.filter { $0.role == "AXMenu" }
        guard direct.count == 1, direct[0].all.filter({ $0.role == "AXMenu" }).count == menus.count
        else { return nil }
        return button
    }

    private var directSettingsItem: Element? {
        let items = children.filter { $0.role == "AXMenuItem" && $0.labels.contains(ExportPress.settings.rawValue) }
        guard items.count == 1, let item = items.first, item.allows(.settings)
        else { return nil }
        return item.element
    }

    /// -25204 is tolerable only for Menu, and only with the observed result.
    public func settingsItem(afterMenu status: Int32) -> Element? {
        guard status == 0 || status == -25204 else { return nil }
        return menuButton(open: true)?.children.first(where: { $0.role == "AXMenu" })?.directSettingsItem
    }

    private var isSettings: Bool {
        role == "AXWindow" && subrole == "AXDialog" && title == "Window"
            && shows("Chatroom Settings")
    }

    private var sheets: [Self] { all.filter { $0.role == "AXSheet" } }

    // A one-shot caller can only use a verified target. Waits below
    // also need to know why the same selection did not succeed.
    public func paneButton(room: String) -> Element? { try? observePane(room: room) }
    public func documentButton() -> Element? { try? observeDocument() }
    public func panel(_ request: TextExportRequest) -> ExportPanel<Element>? { try? observePanel(request) }
    public func completionButton() -> Element? { try? observeCompletion() }
    public func closeButton() -> Element? { try? observeClose() }
}

/// Bound the walk, skip transcripts and directory listings, and never treat
/// a partial read as evidence that a control or sheet is absent.
public func readExportView<Element>(
    _ root: Element, folderName: String? = nil,
    read: (Element, [String]) -> [String: AnyObject]?,
    frameOf: ([String: AnyObject]) -> CGRect?
) throws -> ExportNode<Element> {
    var remaining = 500
    func visit(_ element: Element, depth: Int) throws -> ExportNode<Element> {
        guard depth <= 16, remaining > 0, let attrs = read(element, [
            "AXRole", "AXSubrole", "AXTitle", "AXDescription", "AXValue", "AXIdentifier",
            "AXEnabled", "AXChildren", "AXPosition", "AXSize",
        ]), let role = attrs["AXRole"] as? String, !role.isEmpty,
            let children = rowChildren(attrs, as: Element.self)
        else { throw ExportReadError.incomplete }
        remaining -= 1
        if ["AXWindow", "AXSheet", "AXMenu"].contains(role) && attrs["AXChildren"] == nil {
            throw ExportReadError.incomplete
        }
        for key in ["AXSubrole", "AXTitle", "AXDescription", "AXIdentifier"] {
            if let value = attrs[key], !(value is String) { throw ExportReadError.incomplete }
        }
        if ["AXButton", "AXMenuItem", "AXPopUpButton", "AXTextField"].contains(role),
            let value = attrs["AXValue"], !(value is String)
        {
            throw ExportReadError.incomplete
        }
        // A missing enabled state on the target is not proof of a
        // disabled item and must never authorize a dismissal.
        if role == "AXPopUpButton", attrs["AXIdentifier"] as? String == "where popup",
            let enabled = attrs["AXEnabled"], CFGetTypeID(enabled) != CFBooleanGetTypeID()
        {
            throw ExportReadError.incomplete
        }
        let folderItem = folderName != nil && attrs["AXTitle"] as? String == folderName
        if role == "AXMenuItem", folderItem || ["AXTitle", "AXDescription", "AXValue"].contains(where: {
            attrs[$0] as? String == ExportPress.settings.rawValue
        }) {
            guard let enabled = attrs["AXEnabled"], CFGetTypeID(enabled) == CFBooleanGetTypeID()
            else { throw ExportReadError.incomplete }
        }
        let opaque = ["AXTable", "AXOutline", "AXList", "AXBrowser", "AXTextArea", "AXImage", "AXLink"]
        return ExportNode(
            element, role, subrole: attrs["AXSubrole"] as? String,
            identifier: attrs["AXIdentifier"] as? String, title: attrs["AXTitle"] as? String,
            detail: attrs["AXDescription"] as? String, value: attrs["AXValue"] as? String,
            enabled: attrs["AXEnabled"] as? Bool == true, frame: frameOf(attrs),
            children: opaque.contains(role) ? [] : try children.map { try visit($0, depth: depth + 1) })
    }
    return try visit(root, depth: 0)
}

/// An incomplete observation may be retried only inside a bounded wait.
/// A mismatch is final even if a later observation might look different.
public enum ExportReadError: Error { case incomplete, mismatch, timeout }

public enum ExportObservation<Value> {
    case ready(Value), notReady, refuse

    public init(_ read: () throws -> Value) {
        do { self = .ready(try read()) }
        catch ExportReadError.incomplete { self = .notReady }
        catch { self = .refuse }
    }
}

extension ExportObservation: Equatable where Value: Equatable {}
extension ExportPanel: Equatable where Element: Equatable {}

/// The shell supplies its existing deadline and sleep. The predicate only
/// reads. A refusal ends polling immediately and a deadline never authorizes input.
public func waitForExport<Value>(
    until poll: (() -> Bool) -> Bool, read: @escaping () throws -> Value
) -> ExportObservation<Value> {
    var outcome: ExportObservation<Value> = .notReady
    let finished = poll {
        outcome = ExportObservation(read)
        if case .notReady = outcome { return false }
        return true
    }
    return finished ? outcome : .notReady
}

/// One fresh observation outside the wait. Neither a failed read nor a
/// different target is allowed to reach the press.
public func confirmExportTarget<Value: Equatable>(
    _ expected: Value, read: () throws -> Value
) -> Bool {
    (try? read()) == expected
}

extension ExportNode where Element: Equatable {
    /// The popup exposes titles, never paths. Count direct matches before
    /// checking eligibility, including disabled items and submenu parents.
    public func folderChoice(named name: String) throws -> ExportFolderChoice<Element> {
        guard role == "AXMenu" else { throw ExportReadError.mismatch }
        guard !children.isEmpty else { throw ExportReadError.incomplete }
        let matches = children.filter { $0.role == "AXMenuItem" && $0.title == name }
        guard matches.count <= 1 else { return .dismiss(.repeated) }
        guard let item = matches.first, item.allows(.folderItem, folderName: name)
        else { return .dismiss(.unavailable) }
        return .choose(item.element)
    }
}

/// One save-panel visit. A complete read can show the list or its items
/// still loading, or a popup value still changing. Only reads repeat.
public func selectExportFolder<Element: Equatable>(
    request: TextExportRequest, initial: ExportNode<Element>,
    read: @escaping () throws -> ExportNode<Element>,
    prepareSave: (String) -> Bool, perform: (ExportFolderAction<Element>) -> Bool,
    until poll: (() -> Bool) -> Bool
) throws -> ExportPanelOutcome {
    let original = try initial.panelState(request)
    func snapshot() throws -> ExportPanelState<Element> {
        let view = try read()
        let state = try view.panelState(request)
        guard view.element == initial.element, state.sheet == original.sheet, state.field == original.field,
            state.stem == original.stem, state.popup.element == original.popup.element
        else { throw ExportReadError.mismatch }
        return state
    }
    func waitForList(closing menu: Element? = nil, afterChoice: Bool = false) throws -> ExportPanelState<Element> {
        var result: ExportPanelState<Element>?
        var wrongFolder: ExportPanelState<Element>?
        let finished = poll {
            // Only the latest complete read can support a later Cancel.
            wrongFolder = nil
            guard let state = try? snapshot() else { return true }
            if let menu {
                if let visible = state.menu { return visible.element != menu }
                if afterChoice && state.folder != request.folderName {
                    // The popup value can lag behind the list disappearing.
                    wrongFolder = state
                    return false
                }
            } else {
                guard state.folder == original.folder else { return true }
                guard let list = state.menu, !list.children.isEmpty else { return false }
            }
            result = state
            return true
        }
        if !finished {
            // A closed list with a different folder is a known outcome only
            // if confirm() still sees that exact panel at the deadline.
            guard let wrongFolder else { throw ExportReadError.timeout }
            return wrongFolder
        }
        guard let result else { throw ExportReadError.mismatch }
        return result
    }
    func confirm(_ expected: ExportPanelState<Element>) throws -> ExportPanelState<Element> {
        let fresh = try snapshot()
        guard fresh.agreesWithClosedPanel(expected) else { throw ExportReadError.mismatch }
        return fresh
    }

    var panel = original
    var problem = ExportFolderProblem.unavailable
    if case .cancel = try original.closedTarget() {
        let fresh = try confirm(original)
        guard fresh.popup.allows(.folderPopup, folderName: request.folderName),
            perform(.open(fresh.popup.element))
        else { throw ExportReadError.mismatch }
        let shown = try waitForList()
        guard let menu = shown.menu else { throw ExportReadError.mismatch }
        let choice = try menu.folderChoice(named: request.folderName)
        let checked = try snapshot()
        guard checked.folder == original.folder, let current = checked.menu, current.element == menu.element,
            try current.folderChoice(named: request.folderName) == choice
        else { throw ExportReadError.mismatch }
        switch choice {
        case .choose(let item):
            guard perform(.choose(item)) else { throw ExportReadError.mismatch }
            panel = try waitForList(closing: menu.element, afterChoice: true)
        case .dismiss(let reason):
            problem = reason
            guard perform(.dismiss(menu.element, reason)) else { throw ExportReadError.mismatch }
            panel = try waitForList(closing: menu.element)
            guard panel.agreesWithClosedPanel(original) else { throw ExportReadError.mismatch }
        }
    }
    switch try panel.closedTarget() {
    case .cancel(let cancel):
        _ = try confirm(panel)
        guard perform(.cancel(cancel)) else { throw ExportReadError.mismatch }
        return .cancelled(problem)
    case .save(let save, let filename):
        guard prepareSave(filename) else { throw ExportReadError.mismatch }
        _ = try confirm(panel)
        guard perform(.save(save)) else { throw ExportReadError.mismatch }
        return .saved(filename)
    }
}

public enum ExportMenuTarget<Element: Equatable>: Equatable {
    case settings(Element), unavailable(Element)
}

/// The caller has just pressed Menu. Inspect the rest of the app first,
/// then re-read the pinned room immediately before the sole Escape. Only
/// the post-key observation can repeat, and only while that menu remains.
public func closeExportMenu<Element: Equatable>(
    before: ExportNode<Element>, opened: ExportNode<Element>, button: Element, status: Int32, baseline: [Element],
    screen: @escaping (ExportNode<Element>?) -> ExportCheck,
    read: @escaping () -> (view: ExportNode<Element>, windows: [Element], pinned: Element?, key: Element?, front: Bool)?,
    escape: () -> Void, until poll: (() -> Bool) -> Bool
) -> Bool {
    guard baseline.contains(before.element), before.element == opened.element,
        let title = before.title, opened.title == title,
        before.menuButton(open: false)?.element == button,
        let owner = opened.menuButton(open: true), owner.element == button,
        let menu = owner.children.first(where: { $0.role == "AXMenu" }),
        (try? opened.observeMenuItem(button: button, status: status)) == .unavailable(menu.element),
        screen(menu) == .clear
    else { return false }

    func currentRoom() -> ExportNode<Element>? {
        guard let current = read(), current.front, current.windows == baseline,
            current.pinned == opened.element, current.key == opened.element,
            current.view.element == opened.element, current.view.title == title,
            current.view.role == "AXWindow", current.view.subrole == "AXStandardWindow"
        else { return nil }
        return current.view
    }
    func stillOpen(_ view: ExportNode<Element>) -> Bool {
        (try? view.observeMenuItem(button: button, status: status)) == .unavailable(menu.element)
    }

    guard let fresh = currentRoom(), stillOpen(fresh) else { return false }
    escape()
    var closed = false
    let finished = poll {
        guard let view = currentRoom() else { return true }
        if stillOpen(view) { return false }
        closed = view.menuButton(open: false)?.element == button && screen(nil) == .clear
        return true
    }
    return finished && closed
}

public enum ExportStep: String, CaseIterable {
    case menu, settings, dialog, pane, document, panel, cancel, save, completion, file, ok, close
    case menuClose = "menu-close"
    case folderOpen = "folder-open"
    case folderChoose = "folder-choose"
    case folderClose = "folder-close"

    /// The pinned dialog must still have KakaoTalk's own focus when closing.
    public func allowsFront(kakaoFrontmost: Bool, okSucceeded: Bool) -> Bool {
        kakaoFrontmost || (self == .close && okSucceeded)
    }
}

public enum ExportWindowPhase<Element> {
    case room, opening, settings(Element), closing(Element)
}

/// A successful observation of the original window set is the only proof
/// of closure. Keep the first new window pinned through every later step.
public func exportDialog<Element: Equatable>(
    baseline: [Element], windows: [Element]?, phase: ExportWindowPhase<Element>
) throws -> Element? {
    guard let windows else { throw ExportReadError.incomplete }
    let added = newWindows(before: baseline, after: windows, same: ==)
    guard added.count <= 1, windows.count == baseline.count + added.count,
        baseline.allSatisfy(windows.contains)
    else { throw ExportReadError.mismatch }
    switch phase {
    case .room:
        guard added.isEmpty else { throw ExportReadError.mismatch }
    case .opening:
        guard !added.isEmpty else { throw ExportReadError.incomplete }
    case .settings(let expected):
        guard added.first == expected else { throw ExportReadError.mismatch }
    case .closing(let expected):
        if let current = added.first {
            throw current == expected ? ExportReadError.incomplete : ExportReadError.mismatch
        }
    }
    return added.first
}

extension ExportNode where Element: Equatable {
    /// Validate the observed controls before checking for a focus transition.
    /// Missing focus must never hide a known mismatch in that observation.
    public func focusedTarget<Value>(
        focus: () -> Element?, select: (Self) throws -> Value
    ) throws -> Value {
        let target = try select(self)
        guard let key = focus(),
            key == element || children.contains(where: { $0.role == "AXSheet" && $0.element == key })
        else { throw ExportReadError.incomplete }
        return target
    }

    public func observeMenuItem(button: Element, status: Int32) throws -> ExportMenuTarget<Element> {
        guard status == 0 || status == -25204 else { throw ExportReadError.mismatch }
        if let closed = menuButton(open: false) {
            throw closed.element == button ? ExportReadError.incomplete : ExportReadError.mismatch
        }
        guard let current = menuButton(open: true), current.element == button,
            let menu = current.children.first(where: { $0.role == "AXMenu" })
        else { throw ExportReadError.mismatch }
        guard !menu.children.isEmpty else { throw ExportReadError.incomplete }
        if let item = menu.directSettingsItem { return .settings(item) }
        return .unavailable(menu.element)
    }
}

extension ExportNode {
    /// Reject a different window even while waiting for focus or for its
    /// controls to appear. A disappearing sheet can leave a partial tree.
    private func checkSettings() throws {
        guard role == "AXWindow", sheets.count <= 1,
            sheets.isEmpty || children.contains(where: { $0.role == "AXSheet" })
        else { throw ExportReadError.mismatch }
        if let subrole, subrole != "AXDialog" { throw ExportReadError.mismatch }
        if let title, !title.isEmpty, title != "Window" { throw ExportReadError.mismatch }
        guard isSettings else { throw ExportReadError.incomplete }
    }

    public func observePane(room: String) throws -> Element {
        try checkSettings()
        let panes = all.filter {
            $0.role == "AXButton" && $0.subrole != "AXCloseButton" && $0.labels.isEmpty
        }
        guard sheets.isEmpty, panes.count <= 2, room != "Chatroom Information", room != "Chatroom Settings"
        else { throw ExportReadError.mismatch }
        guard shows("Chatroom Information") else { throw ExportReadError.incomplete }
        // There is no verified title field. Other labels may load first.
        guard all.contains(where: {
            ["AXStaticText", "AXTextField"].contains($0.role) && ($0.value ?? $0.title) == room
        }) else { throw ExportReadError.incomplete }
        guard panes.count == 2, let window = frame,
            let first = panes[0].frame, let second = panes[1].frame
        else { throw ExportReadError.incomplete }
        let bounds = window.insetBy(dx: -4, dy: -4)
        let (upper, lower) = first.minY < second.minY ? (first, second) : (second, first)
        guard !window.isEmpty, !upper.isEmpty, !lower.isEmpty,
            bounds.contains(upper), bounds.contains(lower),
            upper.maxX <= window.midX, lower.maxX <= window.midX,
            upper.minX < lower.maxX, lower.minX < upper.maxX,
            upper.maxY - lower.minY <= 4,
            upper.midY < lower.minY, lower.midY > upper.maxY
        else { throw ExportReadError.mismatch }
        return try panes[first.minY < second.minY ? 1 : 0].readyTarget(.pane)
    }

    public func observeDocument() throws -> Element {
        try checkSettings()
        let buttons = candidates(.document)
        let headings = all.filter { $0.role == "AXStaticText" && ($0.value ?? $0.title) == "Save Messages as Documents" }
        guard sheets.isEmpty, buttons.count <= 1, headings.count <= 1 else { throw ExportReadError.mismatch }
        guard let box = buttons.first?.frame, let heading = headings.first?.frame
        else { throw ExportReadError.incomplete }
        let areas = all.filter { $0.role == "AXScrollArea" && $0.shows("Save Messages as Documents") }
        guard areas.count == 1, !box.isEmpty, !heading.isEmpty, box.minY >= heading.minY,
            let button = areas[0].candidates(.document).first
        else { throw ExportReadError.mismatch }
        return try button.readyTarget(.document)
    }

    public func observePanel(_ request: TextExportRequest) throws -> ExportPanel<Element> {
        try panelState(request).closedTarget()
    }

    fileprivate func panelState(_ request: TextExportRequest) throws -> ExportPanelState<Element> {
        try checkSettings()
        guard let sheet = sheets.first, let identifier = sheet.identifier else { throw ExportReadError.incomplete }
        guard identifier == "save-panel" else { throw ExportReadError.mismatch }
        let fields = sheet.all.filter { $0.identifier == "saveAsNameTextField" }
        let folders = sheet.all.filter { $0.identifier == "where popup" }
        guard fields.count <= 1, folders.count <= 1 else { throw ExportReadError.mismatch }
        if let field = fields.first, field.role != "AXTextField" { throw ExportReadError.mismatch }
        if let popup = folders.first, popup.role != "AXPopUpButton" { throw ExportReadError.mismatch }
        let saves = sheet.candidates(.save)
        let cancels = sheet.candidates(.cancel)
        guard saves.count <= 1, cancels.count <= 1 else { throw ExportReadError.mismatch }
        guard let field = fields.first, let stem = field.value, !stem.isEmpty else { throw ExportReadError.incomplete }
        guard let filename = request.filename(stem) else { throw ExportReadError.mismatch }
        guard let popup = folders.first, let folder = popup.value ?? popup.title, !folder.isEmpty
        else { throw ExportReadError.incomplete }
        let menus = all.filter { $0.role == "AXMenu" }
        let direct = popup.children.filter { $0.role == "AXMenu" }
        guard direct.count <= 1, menus.count == (direct.first?.all.filter { $0.role == "AXMenu" }.count ?? 0)
        else { throw ExportReadError.mismatch }
        let target: ExportPanel<Element>?
        if !menus.isEmpty {
            target = nil
        } else if folder != request.folderName {
            guard let cancel = cancels.first else { throw ExportReadError.incomplete }
            target = .cancel(try cancel.readyTarget(.cancel))
        } else {
            guard let save = saves.first else { throw ExportReadError.incomplete }
            target = .save(try save.readyTarget(.save), filename: filename)
        }
        return ExportPanelState(sheet: sheet.element, field: field.element, stem: stem,
            popup: popup, folder: folder, menu: direct.first, save: saves.first, target: target)
    }

    public func observeCompletion() throws -> Element {
        try checkSettings()
        // At 100% the sheet may still show Cancel or be waiting for the
        // success text and an enabled OK. Only the final state permits OK.
        guard let sheet = sheets.first, sheet.identifier != "save-panel" else { throw ExportReadError.incomplete }
        let buttons = sheet.all.filter { $0.role == "AXButton" }
        guard buttons.count <= 1 else { throw ExportReadError.mismatch }
        guard sheet.shows("100%"), sheet.shows("Successfully exported your chat history."),
            let ok = sheet.control(.ok)
        else { throw ExportReadError.incomplete }
        return ok.element
    }

    public func observeClose() throws -> Element {
        try checkSettings()
        let buttons = all.filter { $0.role == "AXButton" && $0.subrole == "AXCloseButton" }
        guard buttons.count <= 1 else { throw ExportReadError.mismatch }
        guard sheets.isEmpty, let button = buttons.first, button.enabled else {
            throw ExportReadError.incomplete
        }
        guard children.contains(where: { $0.role == "AXButton" && $0.subrole == "AXCloseButton" }),
            button.allows(.close)
        else { throw ExportReadError.mismatch }
        return button.element
    }
}
