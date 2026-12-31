// The read-only helper of docs/reader-protocol.md: one action, one line, then it exits.
// ReaderCore holds the order of the checks. This file reads KakaoTalk through Accessibility, with
// small copies of what agent-kakao-driver does, and has the only calls that change something in it.
import AppKit
import ApplicationServices
import DriverCore
import ReaderCore

/// Not released.
let version = "1.0.0"

// MARK: - the one line

/// Only the first line is printed, from whichever thread comes first.
final class Output: @unchecked Sendable {
    private let lock = NSLock()
    private var afterDeadline = Refusal.timeout

    func finish(_ line: String, _ code: Int32) -> Never {
        lock.lock()  // never unlocked: the process ends here
        let bytes = Array((line + "\n").utf8)
        var sent = 0
        while sent < bytes.count {
            // A pipe can take less than it is given.
            let count = bytes[sent...].withUnsafeBytes { write(STDOUT_FILENO, $0.baseAddress, $0.count) }
            if count < 0 && errno == EINTR { continue }
            if count <= 0 { exit(1) }
            sent += count
        }
        exit(code)
    }

    func finish(_ refusal: Refusal) -> Never { finish(refusal.line, refusal.exitCode) }

    /// From here on a window can be open that nobody would close.
    func returnIsPressed() {
        lock.lock()
        afterDeadline = .windowLeftOpen
        lock.unlock()
    }

    func startDeadline(_ seconds: Double) {
        Thread.detachNewThread { [self] in
            Thread.sleep(forTimeInterval: seconds)
            lock.lock()
            let refusal = afterDeadline
            lock.unlock()
            finish(refusal)
        }
    }
}

// MARK: - reading Accessibility

/// The attributes the element has, or nil when one of them could not be read.
func attributes(_ element: AXUIElement, _ names: [String]) -> [String: AnyObject]? {
    var raw: CFArray?
    guard
        AXUIElementCopyMultipleAttributeValues(
            element, names as CFArray, AXCopyMultipleAttributeOptions(), &raw) == .success,
        let values = raw as? [AnyObject], values.count == names.count
    else { return nil }
    var found: [String: AnyObject] = [:]
    for (name, value) in zip(names, values) {
        // A missing attribute comes as an error in a box.
        if let boxed = boxed(value, .axError) {
            var error = AXError.success
            guard AXValueGetValue(boxed, .axError, &error),
                error == .attributeUnsupported || error == .noValue
            else { return nil }
        } else {
            found[name] = value
        }
    }
    return found
}

func boxed(_ value: AnyObject?, _ type: AXValueType) -> AXValue? {
    guard let value, CFGetTypeID(value) == AXValueGetTypeID() else { return nil }
    let boxed = unsafeBitCast(value, to: AXValue.self)
    return AXValueGetType(boxed) == type ? boxed : nil
}

func element(_ value: AnyObject?) -> AXUIElement? {
    guard let value, CFGetTypeID(value) == AXUIElementGetTypeID() else { return nil }
    return unsafeBitCast(value, to: AXUIElement.self)
}

/// An empty list when the element has none, nil when the read failed.
func elements(_ element: AXUIElement, _ name: String) -> [AXUIElement]? {
    guard let found = attributes(element, [name]) else { return nil }
    guard let value = found[name] else { return [] }
    return value as? [AXUIElement]
}

func text(_ element: AXUIElement, _ name: String) -> String? {
    attributes(element, [name])?[name] as? String
}

func rect(_ attributes: [String: AnyObject]) -> CGRect? {
    var origin = CGPoint.zero
    var size = CGSize.zero
    guard let position = boxed(attributes["AXPosition"], .cgPoint),
        let extent = boxed(attributes["AXSize"], .cgSize),
        AXValueGetValue(position, .cgPoint, &origin), AXValueGetValue(extent, .cgSize, &size)
    else { return nil }
    return CGRect(origin: origin, size: size)
}

func rect(_ element: AXUIElement) -> CGRect? {
    attributes(element, ["AXPosition", "AXSize"]).flatMap(rect)
}

func frame(_ rect: CGRect?) -> ReaderCore.Frame? {
    rect.flatMap { Frame(x: $0.origin.x, y: $0.origin.y, w: $0.width, h: $0.height) }
}

func firstDescendant(of element: AXUIElement, role: String, depth: Int = 0) -> AXUIElement? {
    if depth > 8 { return nil }
    for child in elements(element, "AXChildren") ?? [] {
        if text(child, "AXRole") == role { return child }
        if let found = firstDescendant(of: child, role: role, depth: depth + 1) { return found }
    }
    return nil
}

func tableRows(_ table: AXUIElement) -> [AXUIElement]? {
    guard let rows = elements(table, "AXRows") else { return nil }
    if !rows.isEmpty { return rows }
    return elements(table, "AXChildren")?.filter { text($0, "AXRole") == "AXRow" }
}

/// KakaoTalk answers for these with attributes of their own. Nothing in them is a text to read.
let opaqueRoles: Set = ["AXButton", "AXLink", "AXImage"]

// MARK: - KakaoTalk

struct KakaoTalk: Screen {
    let app: NSRunningApplication?
    let root: AXUIElement
    let output: Output

    init(output: Output) {
        self.output = output
        app = NSWorkspace.shared.runningApplications.first {
            $0.bundleIdentifier?.lowercased().contains("kakaotalk") == true
                || $0.localizedName == "KakaoTalk"
        }
        root = AXUIElementCreateApplication(app?.processIdentifier ?? 0)
        // For every element of this process: a stalled KakaoTalk then costs one call.
        AXUIElementSetMessagingTimeout(AXUIElementCreateSystemWide(), 2)
    }

    /// Does not ask for the permission.
    func isTrusted() -> Bool { AXIsProcessTrusted() }

    func process() -> (id: Int32, started: UInt64)? {
        guard let id = app?.processIdentifier else { return nil }
        var info = proc_bsdinfo()
        let size = Int32(MemoryLayout<proc_bsdinfo>.size)
        guard proc_pidinfo(id, PROC_PIDTBSDINFO, 0, &info, size) == size else { return nil }
        return (id, info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec)
    }

    /// Asked through Accessibility: the answer of NSWorkspace gets old without a run loop.
    func isFront() -> Bool {
        guard let app else { return false }
        var id: pid_t = 0
        let system = attributes(AXUIElementCreateSystemWide(), ["AXFocusedApplication"])
        if let focused = element(system?["AXFocusedApplication"]),
            AXUIElementGetPid(focused, &id) == .success
        {
            return id == app.processIdentifier
        }
        return attributes(root, ["AXFrontmost"])?["AXFrontmost"] as? Bool == true
    }

    func hasDialog(on window: AXUIElement?) -> Bool? {
        guard var all = windows() else { return nil }
        // The focus can be on a sheet, which is not in the list of windows.
        if let window, !all.contains(window) { all.append(window) }
        let shapes = all.map { window -> WindowSummary? in
            guard let found = attributes(window, ["AXRole", "AXSubrole", "AXTitle"]),
                let role = found["AXRole"] as? String
            else { return nil }
            return WindowSummary(
                role: role, subrole: found["AXSubrole"] as? String,
                title: found["AXTitle"] as? String)
        }
        // No window asked about: no sheet to look for.
        let sheet = window.map { window in
            sheetPresent(
                childRoles: elements(window, "AXChildren")?.map { text($0, "AXRole") })
        } ?? false
        guard let refusal = dialogRefusal(roomHasSheet: sheet, windows: shapes) else { return false }
        // The ending of a refusal for which there was only a failed read, and no dialog.
        return refusal.hasSuffix("(a read failed)") ? nil : true
    }

    func windows() -> [AXUIElement]? { elements(root, "AXWindows") }

    func focusedWindow() -> AXUIElement? {
        element(attributes(root, ["AXFocusedWindow"])?["AXFocusedWindow"])
    }

    func mainWindow() -> AXUIElement? {
        windows()?.first {
            text($0, "AXTitle") == "KakaoTalk" && text($0, "AXSubrole") == "AXStandardWindow"
        }
    }

    /// An empty title when the window has none.
    func title(of window: AXUIElement) -> String? {
        attributes(window, ["AXTitle"]).map { $0["AXTitle"] as? String ?? "" }
    }

    func frame(of window: AXUIElement) -> CGRect? { rect(window) }

    /// Needs no Screen Recording permission: only titles would.
    func serverWindows(_ options: CGWindowListOption) -> [[String: Any]]? {
        guard let app, let all = CGWindowListCopyWindowInfo(options, kCGNullWindowID) as? [[String: Any]]
        else { return nil }
        return all.filter {
            $0[kCGWindowOwnerPID as String] as? Int32 == app.processIdentifier
                && $0[kCGWindowLayer as String] as? Int == 0
        }
    }

    func shownWindows() -> [(number: Int, frame: CGRect)]? {
        serverWindows([.optionOnScreenOnly, .excludeDesktopElements])?.compactMap { info in
            guard let number = info[kCGWindowNumber as String] as? Int,
                let bounds = info[kCGWindowBounds as String] as? NSDictionary,
                let frame = CGRect(dictionaryRepresentation: bounds)
            else { return nil }
            return (number, frame)
        }
    }

    func windowNumbers() -> Set<Int>? {
        serverWindows(.optionAll).map { Set($0.compactMap { $0[kCGWindowNumber as String] as? Int }) }
    }

    func chatList(in main: AXUIElement) -> AXUIElement? {
        let reader = TabReader<AXUIElement>(read: attributes, decodeElement: { element($0) }) {
            rect($0)
        }
        let result = reader.inspect(window: main)
        guard result.info.tab == .chats, !isSearching(main) else { return nil }
        return result.table
            ?? firstDescendant(of: main, role: "AXScrollArea").flatMap {
                firstDescendant(of: $0, role: "AXTable")
            }
    }

    /// Whether the search field over the list has a text, or could not be read. The field is a
    /// child of the window or one level deeper; looking further would visit every row.
    func isSearching(_ element: AXUIElement, depth: Int = 0) -> Bool {
        guard let children = elements(element, "AXChildren") else { return true }
        return children.contains { child in
            guard let found = attributes(child, ["AXRole", "AXValue"]) else { return true }
            if found["AXRole"] as? String == "AXTextField" {
                return (found["AXValue"] as? String)?.isEmpty == false
            }
            return depth < 1 && isSearching(child, depth: depth + 1)
        }
    }

    func rows(of list: AXUIElement) -> [AXUIElement]? { tableRows(list) }

    func title(ofRow row: AXUIElement) -> RowRead {
        func walk(_ elements: [AXUIElement], depth: Int) -> RowRead {
            if depth > 4 { return .untitled }
            for element in elements {
                guard
                    let found = attributes(
                        element,
                        [
                            "AXRole", "AXValue", "AXTitle", "AXDescription", "AXNumberOfCharacters",
                            "AXChildren",
                        ])
                else { return .unreadable }
                let role = found["AXRole"] as? String ?? ""
                let label = ["AXValue", "AXTitle", "AXDescription"].lazy
                    .compactMap { found[$0] as? String }
                    .first { !$0.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty }
                if role == "AXStaticText", let label, isRowTitle(label) {
                    guard let shown = shownTitle(element, found, label: label) else { return .unreadable }
                    return .title(normalizedTitle(shown))
                }
                if opaqueRoles.contains(role) { continue }
                let inner = walk(found["AXChildren"] as? [AXUIElement] ?? [], depth: depth + 1)
                if inner != .untitled { return inner }
            }
            return .untitled
        }
        return elements(row, "AXChildren").map { walk($0, depth: 1) } ?? .unreadable
    }

    /// The title without KakaoTalk's room-kind label, which is in the value but not shown. nil
    /// when the shown text could not be read.
    func shownTitle(_ element: AXUIElement, _ found: [String: AnyObject], label: String) -> String? {
        let characters = found["AXNumberOfCharacters"] as? Int
        var range = CFRange(location: 0, length: characters ?? 0)
        guard found["AXValue"] as? String == label, valueHasLabel(label, characters: characters),
            let argument = AXValueCreate(.cfRange, &range)
        else { return label }
        var shown: CFTypeRef?
        switch AXUIElementCopyParameterizedAttributeValue(
            element, "AXStringForRange" as CFString, argument, &shown)
        {
        case .success: return titleWithoutLabel(label, shown: shown as? String)
        case .attributeUnsupported, .parameterizedAttributeUnsupported, .noValue: return label
        default: return nil
        }
    }

    func hasFocus(_ list: AXUIElement) -> Bool {
        element(attributes(root, ["AXFocusedUIElement"])?["AXFocusedUIElement"]) == list
    }

    func selectedRows(of list: AXUIElement) -> [AXUIElement]? { elements(list, "AXSelectedRows") }

    func messageArea(of window: AXUIElement) -> Capture? {
        guard let area = firstDescendant(of: window, role: "AXScrollArea"),
            let transcript = agent_kakao_reader.frame(rect(area)),
            let table = firstDescendant(of: area, role: "AXTable"),
            let all = elements(table, "AXChildren")
        else { return nil }
        var disturbed = false
        func nodes(_ elements: [AXUIElement], depth: Int) -> [Node] {
            if depth > 4 { return [] }
            return elements.map { element in
                let found = attributes(
                    element,
                    [
                        "AXRole", "AXValue", "AXTitle", "AXDescription", "AXHelp", "AXPosition",
                        "AXSize", "AXChildren",
                    ])
                if found == nil { disturbed = true }
                let role = found?["AXRole"] as? String
                let children = found?["AXChildren"] as? [AXUIElement] ?? []
                return Node(
                    Item(
                        role: role, frame: agent_kakao_reader.frame(found.flatMap(rect)),
                        value: found?["AXValue"] as? String, title: found?["AXTitle"] as? String,
                        description: found?["AXDescription"] as? String,
                        help: found?["AXHelp"] as? String),
                    children: opaqueRoles.contains(role ?? "") ? [] : nodes(children, depth: depth + 1))
            }
        }
        // As many of the last rows as the driver reads.
        let first = max(0, all.count - readRowCount(limit: 30))
        let rows = all.indices.dropFirst(first).map { index -> Row in
            let found = attributes(all[index], ["AXPosition", "AXSize", "AXChildren"])
            if found == nil { disturbed = true }
            return Row(
                index: index, frame: agent_kakao_reader.frame(found.flatMap(rect)),
                contents: nodes(found?["AXChildren"] as? [AXUIElement] ?? [], depth: 1))
        }
        return Capture(transcript: transcript, rows: rows, disturbed: disturbed)
    }

    // MARK: all that the reader does to KakaoTalk

    func activate() {
        if #available(macOS 14.0, *) {
            app?.activate()
        } else {
            app?.activate(options: [.activateIgnoringOtherApps])
        }
    }

    func raise(_ main: AXUIElement) { AXUIElementPerformAction(main, "AXRaise" as CFString) }

    func focus(_ list: AXUIElement) {
        AXUIElementSetAttributeValue(list, "AXFocused" as CFString, kCFBooleanTrue)
    }

    func select(_ row: AXUIElement, in list: AXUIElement) {
        if AXUIElementSetAttributeValue(row, "AXSelected" as CFString, kCFBooleanTrue) != .success {
            AXUIElementSetAttributeValue(list, "AXSelectedRows" as CFString, [row] as CFArray)
        }
    }

    func pressReturn() {
        guard let app, let source = CGEventSource(stateID: .combinedSessionState),
            let down = CGEvent(keyboardEventSource: source, virtualKey: 36, keyDown: true),
            let up = CGEvent(keyboardEventSource: source, virtualKey: 36, keyDown: false)
        else { return }
        output.returnIsPressed()
        down.postToPid(app.processIdentifier)
        up.postToPid(app.processIdentifier)
    }

    /// Only the close button. The cancel action of one of KakaoTalk's windows closes another.
    func pressClose(_ window: AXUIElement) {
        let button = elements(window, "AXChildren")?.first {
            text($0, "AXRole") == "AXButton" && text($0, "AXSubrole") == "AXCloseButton"
        }
        if let button { AXUIElementPerformAction(button, "AXPress" as CFString) }
    }

    // MARK: time

    func date() -> Date { Date() }
    func clock() -> Double { Double(clock_gettime_nsec_np(CLOCK_MONOTONIC_RAW)) / 1e9 }
    func wait(_ seconds: Double) { Thread.sleep(forTimeInterval: seconds) }
}

// MARK: - run

let output = Output()
do {
    // CommandLine.arguments would repair bytes that are not UTF-8 and so change a title.
    let arguments = try (1..<max(1, Int(CommandLine.argc))).map { index -> String in
        guard let raw = CommandLine.unsafeArgv[index], let text = String(validatingUTF8: raw) else {
            throw Refusal.invalidTitle
        }
        return text
    }
    let request = try Request(arguments)
    output.startDeadline(request.deadline)
    output.finish(try Flow(KakaoTalk(output: output)).answer(request, version: version), 0)
} catch {
    // Anything but a refusal would be an answer that could not be encoded.
    output.finish(error as? Refusal ?? .windowNotReady)
}
