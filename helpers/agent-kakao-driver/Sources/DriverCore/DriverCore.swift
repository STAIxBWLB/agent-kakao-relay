// The decisions the driver takes before any input, as pure functions over
// plain snapshots. The AX shell in
// Sources/agent-kakao-driver reads the snapshots and acts on the answer;
// nothing here touches the accessibility API, so `swift test` covers it.

import CryptoKit
import CoreGraphics
import Foundation

/// KakaoTalk reports Korean titles in either normalization form and the relay
/// hands us NFC; compare after normalizing both sides or every Korean room
/// title misses.
public func nfc(_ value: String) -> String { value.precomposedStringWithCanonicalMapping }

/// Reserve the first argument as the room title for commands whose syntax
/// puts a title before any flags. Room titles may begin with `--`.
public func leadingRoomTitle(command: String, arguments: [String]) -> (
    title: String?, remaining: [String]
) {
    let titleCommands: Set<String> = [
        "rows", "press-save", "scroll-bottom", "close", "tab", "press-chats", "open", "read", "send",
        "download-photo",
    ]
    guard titleCommands.contains(command), let title = arguments.first else {
        return (nil, arguments)
    }
    return (title, Array(arguments.dropFirst()))
}

/// A title as the relay compares it: whitespace runs collapsed to one space
/// and trimmed (`native::normalize_ws`), then NFC.
public func normalizedTitle(_ text: String) -> String {
    nfc(text.split(whereSeparator: \.isWhitespace).joined(separator: " "))
}

/// A bubble's or row's numeric count (`kakao::is_unread_number`): trimmed,
/// non-empty, ASCII digits only.
public func isUnreadCount(_ text: String) -> Bool {
    let trimmed = text.trimmingCharacters(in: .whitespacesAndNewlines)
    return !trimmed.isEmpty && trimmed.unicodeScalars.allSatisfy { ("0"..."9").contains($0) }
}

private let dayLabels: Set<String> = [
    "today", "yesterday", "오늘", "어제", "월요일", "화요일", "수요일", "목요일", "금요일", "토요일",
    "일요일", "monday", "tuesday", "wednesday", "thursday", "friday", "saturday", "sunday",
]
private let months = ["jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec"]

/// `rooms::looks_like_timestamp_or_date`, ported as is: a chat-list date or
/// time label, never a room title.
public func looksLikeTimestampOrDate(_ text: String) -> Bool {
    var lowered = String.UnicodeScalarView()
    for scalar in text.trimmingCharacters(in: .whitespacesAndNewlines).unicodeScalars {
        lowered.append(("A"..."Z").contains(scalar) ? UnicodeScalar(scalar.value + 32)! : scalar)
    }
    let value = String(lowered)
    if value.isEmpty || dayLabels.contains(value) { return true }
    // Rust's `trim_matches(|c| !c.is_ascii_digit()).parse::<u32>()`.
    func number(_ part: Substring) -> UInt32? {
        let scalars = Array(part.unicodeScalars)
        let digit: (Unicode.Scalar) -> Bool = { ("0"..."9").contains($0) }
        guard let first = scalars.firstIndex(where: digit), let last = scalars.lastIndex(where: digit)
        else { return nil }
        var kept = String.UnicodeScalarView()
        kept.append(contentsOf: scalars[first...last])
        return UInt32(String(kept))
    }
    func clock(_ token: Substring) -> Bool {
        guard let colon = token.firstIndex(of: ":") else { return false }
        let hour = number(token[..<colon]), minute = number(token[token.index(after: colon)...])
        return (hour.map { $0 <= 23 } ?? false) && (minute.map { $0 <= 59 } ?? false)
    }
    let words = value.split(whereSeparator: \.isWhitespace)
    let marker = ["am", "pm", "오전", "오후"].contains { value.contains($0) }
    if words.contains(where: clock) && (marker || words.count <= 2) { return true }
    if let first = words.first, months.contains(where: { first.hasPrefix($0) }), words.count > 1,
        number(words[1]) != nil
    {
        return true
    }
    for separator: Character in ["-", ".", "/"] {
        let parts = value.split(separator: separator, omittingEmptySubsequences: false)
        if parts.count == 3 && parts.allSatisfy({ !$0.isEmpty && UInt32($0) != nil }) { return true }
    }
    return value.contains("월") && value.contains("일")
        && value.unicodeScalars.contains { ("0"..."9").contains($0) }
}

/// Whether a chat-list row's static text is its title (`native::row_title`):
/// not blank, not an unread count, not a date label.
public func isRowTitle(_ text: String) -> Bool {
    !text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty && !isUnreadCount(text)
        && !looksLikeTimestampOrDate(text)
}

/// Whether a text shows fewer characters than its Accessibility `value` has.
/// KakaoTalk 26.11 names the kind of some rooms in the value only: it reads
/// `Team Chat, X` where the list shows `X`. `characters` is
/// `AXNumberOfCharacters`, which counts the shown text in UTF-16 units.
public func valueHasLabel(_ value: String, characters: Int?) -> Bool {
    characters.map { $0 > 0 && $0 < value.utf16.count } ?? false
}

/// A chat-list title without that label. The `shown` text is the evidence,
/// not the label's wording: a room whose own title starts with `Team Chat, `
/// shows all of it and keeps it. The value stays as it is when it does not
/// end with the shown text, or when that text alone would not read as a title
/// (a room titled with digits only).
public func titleWithoutLabel(_ value: String, shown: String?) -> String {
    guard let shown, isRowTitle(shown), value.hasSuffix(", " + shown) else { return value }
    return shown
}

/// One chat-list row as `open` read it: its title, no title at all (a row of
/// only count and date labels), or a read that failed (an AX call that
/// errored or timed out), which may hide anything, a same-titled twin too.
public enum RowRead: Equatable {
    case title(String)
    case untitled
    case unreadable

    public var title: String? {
        if case .title(let text) = self { return text }
        return nil
    }
}

/// Indices of the chat-list rows titled exactly `title` (normalized as the
/// relay does). A row that only contains the title, or carries it in a later
/// text such as its preview, is not one; an unreadable row (nil) is not one.
public func exactTitleRows(_ rowTitles: [String?], title: String) -> [Int] {
    let wanted = normalizedTitle(title)
    return rowTitles.indices.filter { rowTitles[$0].map(normalizedTitle) == wanted }
}

/// What `open` does once the chat list is scanned.
/// A chat-list room's kind: 1:1 (`direct`) or `group`.
public enum RowKind: String { case direct, group }

/// A chat-list row's kind, as a full chat-list dump shows it: a group row's first static text after the title, in reading
/// order, is its member count, digits only (never `300+`); a 1:1 row's is
/// the date label, and any unread count follows the date, so it is never
/// first. Position plays no part: a long title pushes the member count far
/// right. `labels` are the row's static texts in reading order; nil when
/// the row has no title.
public func rowKind(_ labels: [String]) -> RowKind? {
    guard let title = labels.firstIndex(where: isRowTitle) else { return nil }
    let next = labels.dropFirst(title + 1).first
    return next.map(isUnreadCount) == true ? .group : .direct
}

/// Strict AX reads omit unsupported attributes and noValue. A null slot
/// means the same thing. Keep a failed request or invalid value distinct.
enum TabAttribute<Value> {
    case present(Value), absent, failed

    var value: Value? {
        if case .present(let value) = self { return value }
        return nil
    }

    var didFail: Bool {
        if case .failed = self { return true }
        return false
    }
}

extension TabAttribute: Equatable where Value: Equatable {}

/// The one boundary for setup and the regular-list guard. The AX shell
/// supplies strict reads and decodes native point and size boxes.
public struct TabReader<Element> {
    private let strictRead: (Element, [String]) -> [String: AnyObject]?
    private let decodeElement: (AnyObject) -> Element?
    private let decodeFrame: ([String: AnyObject]) -> CGRect?

    public init(
        read: @escaping (Element, [String]) -> [String: AnyObject]?,
        decodeElement: @escaping (AnyObject) -> Element?,
        decodeFrame: @escaping ([String: AnyObject]) -> CGRect?
    ) {
        self.strictRead = read
        self.decodeElement = decodeElement
        self.decodeFrame = decodeFrame
    }

    private func read<T>(
        _ element: Element, _ keys: [String], decode: ([String: AnyObject]) -> T?
    ) -> TabAttribute<T> {
        guard let attrs = strictRead(element, keys) else { return .failed }
        for key in keys {
            guard let value = attrs[key], !(value is NSNull) else { return .absent }
        }
        guard let value = decode(attrs) else { return .failed }
        return .present(value)
    }

    func attribute<T>(_ element: Element, _ key: String, as _: T.Type) -> TabAttribute<T> {
        read(element, [key]) { $0[key] as? T }
    }

    // A generic array cast alone cannot check a Core Foundation type ID.
    // Never discard a malformed child that could hide a header or marker.
    func elements(_ element: Element, _ key: String) -> TabAttribute<[Element]> {
        read(element, [key]) { attrs in
            guard let raw = attrs[key] as? [AnyObject] else { return nil }
            let children = raw.compactMap(decodeElement)
            return children.count == raw.count ? children : nil
        }
    }

    func bounds(_ element: Element) -> TabAttribute<CGRect> {
        read(element, ["AXPosition", "AXSize"]) { attrs in
            guard let rect = decodeFrame(attrs),
                rect.origin.x.isFinite, rect.origin.y.isFinite,
                rect.size.width.isFinite, rect.size.height.isFinite,
                rect.size.width > 0, rect.size.height > 0
            else { return nil }
            return rect
        }
    }
}

public enum ChatTab: String {
    case chats, openChat = "open_chat", other, unknown
}

public enum SetupInfoReason: String {
    case notRunning = "not_running"
    case noMainWindow = "no_main_window"
    case chatsLabelNotFound = "chats_label_not_found"
    case openChat = "open_chat"
    case unknownTab = "unknown_tab"
    case inspectionFailed = "inspection_failed"
    case ready
}

public struct TabInspection {
    public let tab: ChatTab
    public let language: String
    public let reason: SetupInfoReason

    static let failed = TabInspection(tab: .unknown, language: "unknown", reason: .inspectionFailed)

    /// A missing window or failed read warrants another observation. Only
    /// a completed inspection can report an unrecognized layout.
    public var tabReply: ChatTab? {
        switch reason {
        case .notRunning, .noMainWindow, .inspectionFailed: return nil
        case .ready, .openChat, .chatsLabelNotFound, .unknownTab: return tab
        }
    }
}

struct TabChild {
    let role: TabAttribute<String>
    var label: TabAttribute<String> = .absent
    var description: TabAttribute<String> = .absent
    var frame: TabAttribute<CGRect> = .absent

    var isOpenHeader: Bool {
        role.value == "AXButton" && (description.value == "OpenChat" || description.value == "오픈채팅")
    }

    var isChatsHeader: Bool {
        role.value == "AXButton" && (description.value == "Chats" || description.value == "채팅")
    }
}

/// Only direct children identify the header. A failed role or button
/// description could hide an OpenChat button and invalidate the old rule.
func chatTab(children: [TabChild], firstListRole: TabAttribute<String>) -> TabInspection {
    guard !children.contains(where: {
        $0.role.didFail || ($0.role.value == "AXButton" && $0.description.didFail)
    }) else { return .failed }

    let open = children.filter(\.isOpenHeader)
    if open.isEmpty {
        let labels = children.filter { $0.role.value == "AXStaticText" }.map(\.label)
        let text = labels.compactMap(\.value)
        if text.contains("Chats") || text.contains("채팅") {
            return TabInspection(tab: .chats, language: text.contains("채팅") ? "ko" : "en", reason: .ready)
        }
        if labels.contains(where: \.didFail) { return .failed }
        let other = text.contains { ["Friends", "친구", "More", "더보기"].contains($0) }
        return TabInspection(tab: other ? .other : .unknown, language: "unknown", reason: .chatsLabelNotFound)
    }

    let chats = children.filter(\.isChatsHeader)
    let language = chats.count == 1 ? (chats[0].description.value == "채팅" ? "ko" : "en") : "unknown"
    let unknown = TabInspection(tab: .unknown, language: language, reason: .unknownTab)
    guard chats.count == 1, open.count == 1 else { return unknown }
    let images = children.filter { $0.role.value == "AXImage" }
    if firstListRole.didFail || chats[0].frame.didFail || open[0].frame.didFail
        || images.contains(where: { $0.frame.didFail })
    {
        return TabInspection(tab: .unknown, language: language, reason: .inspectionFailed)
    }
    guard firstListRole.value == "AXTable", let regular = chats[0].frame.value,
        let other = open[0].frame.value
    else { return unknown }

    // A small unread dot at the left edge is not the selection marker.
    // The two lists share the same buttons and table. Only the marker moves.
    var selected: ChatTab?
    for image in images {
        guard let box = image.frame.value else { return unknown }
        func overlaps(_ button: CGRect) -> Bool {
            box.minY < button.maxY && box.maxY > button.minY && box.height >= button.height / 2
        }
        guard overlaps(regular), overlaps(other) else { continue }
        let onChats = abs(box.minX - regular.maxX) <= 4
        let onOpen = abs(box.minX - other.maxX) <= 4
        guard onChats || onOpen else { continue }
        guard onChats != onOpen, selected == nil else { return unknown }
        selected = onChats ? .chats : .openChat
    }
    guard let selected else { return unknown }
    return TabInspection(tab: selected, language: language, reason: selected == .chats ? .ready : .openChat)
}

/// The app may still be rendering after activation. Only a positive match
/// ends the wait early. Otherwise report the last observation.
public func waitForSetupInfo(
    waitFor: (Double, () -> Bool) -> Bool,
    inspect: @escaping () -> (reason: SetupInfoReason, language: String)
) -> (reason: SetupInfoReason, language: String) {
    var info = (reason: SetupInfoReason.inspectionFailed, language: "unknown")
    _ = waitFor(3) {
        info = inspect()
        return info.reason == .ready
    }
    return info
}

/// The caller checks the element lists. Every other requested attribute
/// must be a string when present.
public func validatedProbeAttributes(_ attrs: [String: AnyObject]) -> [String: AnyObject]? {
    for (name, value) in attrs where name != "AXChildren" && name != "AXWindows" {
        guard value is String else { return nil }
    }
    return attrs
}

extension TabReader {
    /// Search only the first scroll area's own children, without reading any
    /// rows. Keep the table handle so the caller can use the list we verified.
    private func firstList(in scroll: Element) -> (TabAttribute<String>, Element?) {
        let children = elements(scroll, "AXChildren")
        if children.didFail { return (.failed, nil) }
        for child in children.value ?? [] {
            let role = attribute(child, "AXRole", as: String.self)
            if role.didFail { return (.failed, nil) }
            if let name = role.value, ["AXTable", "AXOutline", "AXList"].contains(name) {
                return (role, name == "AXTable" ? child : nil)
            }
        }
        return (.absent, nil)
    }

    public func inspect(window: Element) -> (info: TabInspection, table: Element?) {
        let children = self.elements(window, "AXChildren")
        if children.didFail { return (.failed, nil) }
        let elements = children.value ?? []
        var summary = elements.map { element in
            let role = attribute(element, "AXRole", as: String.self)
            var child = TabChild(role: role)
            if role.value == "AXButton" {
                child.description = attribute(element, "AXDescription", as: String.self)
            }
            return child
        }

        var list: TabAttribute<String> = .absent
        var table: Element?
        if summary.contains(where: \.isOpenHeader) {
            for (index, child) in summary.enumerated()
            where child.isChatsHeader || child.isOpenHeader || child.role.value == "AXImage" {
                summary[index].frame = bounds(elements[index])
            }
            if let index = summary.firstIndex(where: { $0.role.value == "AXScrollArea" }) {
                (list, table) = firstList(in: elements[index])
            }
        } else {
            for index in summary.indices where summary[index].role.value == "AXStaticText" {
                let value = attribute(elements[index], "AXValue", as: String.self)
                // An unread value might mask a different title. Only a
                // genuinely absent or empty value permits the title fallback.
                if value.didFail || value.value?.isEmpty == false {
                    summary[index].label = value
                } else {
                    summary[index].label = attribute(elements[index], "AXTitle", as: String.self)
                }
            }
        }
        let info = chatTab(children: summary, firstListRole: list)
        return (info, info.tab == .chats ? table : nil)
    }

    /// Setup and the tab command share this lookup and never expose labels.
    public func setupWindowInfo(app: Element) -> TabInspection {
        let windows = elements(app, "AXWindows")
        if windows.didFail { return .failed }
        var incomplete = false
        for window in windows.value ?? [] {
            let title = attribute(window, "AXTitle", as: String.self)
            if title.didFail { incomplete = true }
            guard title.value == "KakaoTalk" else { continue }
            let subrole = attribute(window, "AXSubrole", as: String.self)
            if subrole.didFail { incomplete = true }
            guard subrole.value == "AXStandardWindow" else { continue }
            let info = inspect(window: window).info
            return incomplete && info.tab == .unknown ? .failed : info
        }
        return incomplete ? .failed : TabInspection(tab: .unknown, language: "unknown", reason: .noMainWindow)
    }
}

/// What `open` does once the chat list is scanned.
public enum OpenPlan: Equatable {
    /// Not exactly one row to act on (several rows, a row whose kind cannot
    /// be read, or an open window that may belong to a same-titled room):
    /// refuse with this reason.
    case ambiguous(String)
    /// No row carries the title (and kind): refuse too (exactly one
    /// row or nothing).
    case searchMiss
    /// A window with the title is already open: adopt it, no input.
    case existing
    /// Open the room through this row (`list_select`).
    case listSelect(row: Int)
}

/// The strategy order: `existing` before `list_select`, and either one only
/// after the ambiguity check over every scanned row has passed. Without a
/// `kind`, exactly one row may carry the title. With one, only rows of that
/// title and kind count (a row whose kind cannot be read counts as a
/// possible match, never as the target), and a window with the title is not
/// adopted while another row shares the title: it may be that room's. A row
/// still unreadable (the caller reads each one twice) refuses: it may be a
/// twin. `rowKinds` is aligned with `rows`; only title matches need one.
public func planOpen(
    rows: [RowRead], rowKinds: [RowKind?] = [], title: String, kind: RowKind? = nil,
    windowPresent: Bool
) -> OpenPlan {
    let titled = exactTitleRows(rows.map(\.title), title: title)
    let kindOf = { (row: Int) -> RowKind? in row < rowKinds.count ? rowKinds[row] : nil }
    let candidates = candidateRows(rows, rowKinds: rowKinds, title: title, kind: kind)
    let named = "'\(normalizedTitle(title))'" + (kind.map { " (\($0.rawValue))" } ?? "")
    if candidates.count > 1 {
        return .ambiguous("\(candidates.count) chat-list rows are titled \(named)")
    }
    let unreadable = rows.filter { $0 == .unreadable }.count
    if unreadable > 0 { return .ambiguous("\(unreadable) chat-list rows could not be read") }
    guard let row = candidates.first else { return .searchMiss }
    if let kind, kindOf(row) != kind {
        return .ambiguous("the kind of the chat-list row titled \(named) cannot be read")
    }
    if windowPresent && titled.count > 1 {
        return .ambiguous("a window titled \(named) is open and another chat-list row shares the title")
    }
    // A window titled like this may belong to a room whose title only
    // contains this one: no adoption by title, the row decides.
    return windowPresent && !titleIsPart(rows, title: title) ? .existing : .listSelect(row: row)
}

/// The `, `-separated parts of a chat-list title, normalized; one part when
/// the title has no separator.
func titleParts(_ title: String) -> [String] {
    normalizedTitle(title).components(separatedBy: ", ")
}

/// Whether `title` is one part of another row's title. KakaoTalk 26.11 may
/// title the window of the room listed as `X, Y` just `Y`, so a window
/// titled `Y` is then no proof of the room listed as `Y`.
public func titleIsPart(_ rows: [RowRead], title: String) -> Bool {
    let wanted = normalizedTitle(title)
    return rows.contains { row in
        guard let other = row.title else { return false }
        let parts = titleParts(other)
        return parts.count > 1 && parts.contains(wanted)
    }
}

/// Whether a window titled `windowTitle` can be the window of the room
/// listed as `title`: the same title or one part of it (measured on KakaoTalk
/// 26.11). This only narrows a choice made on other evidence; the same part is
/// often another room's whole title. An empty title never fits: it names no
/// room, and the start screen of an open chat has it. Neither does nil, a
/// title that could not be read: it could be any window's, the main one
/// included.
public func windowTitleFits(_ windowTitle: String?, title: String) -> Bool {
    guard let shown = windowTitle.map(normalizedTitle), !shown.isEmpty else { return false }
    return shown == normalizedTitle(title) || titleParts(title).contains(shown)
}

/// One KakaoTalk window as read after `open` posted Return.
public struct WindowAfterReturn: Equatable {
    /// Empty when the window has no title, nil when the read failed.
    public var title: String?
    /// A standard window other than the main window.
    public var isChat: Bool
    /// Not in the window list read right before the Return.
    public var isNew: Bool
    public var isKey: Bool

    public init(title: String?, isChat: Bool, isNew: Bool, isKey: Bool) {
        self.title = title
        self.isChat = isChat
        self.isNew = isNew
        self.isKey = isKey
    }
}

public enum ReturnOutcome: Equatable {
    /// Nothing opened and no chat window became key yet.
    case nothingYet
    case window(Int)
    case refuse(String)
}

/// The window the Return on the room's row led to: the one new chat window,
/// or, with none, the chat window that is key now (the main window was key
/// right before the Return, so the Return brought it forward). Its title must
/// also fit the room's; until that title can be read there is no window yet.
public func windowAfterReturn(_ windows: [WindowAfterReturn], title: String) -> ReturnOutcome {
    let chats = windows.indices.filter { windows[$0].isChat }
    let new = chats.filter { windows[$0].isNew }
    if new.count > 1 { return .refuse("\(new.count) windows opened") }
    guard let found = new.first ?? chats.first(where: { windows[$0].isKey }) else { return .nothingYet }
    guard let shown = windows[found].title else { return .nothingYet }
    if normalizedTitle(shown).isEmpty {
        return .refuse("the window that opened has no title; an open chat without a conversation looks like this")
    }
    guard windowTitleFits(shown, title: title) else {
        return .refuse("the window that opened has another room's title")
    }
    return .window(found)
}

/// Why the opened window is not the room's when KakaoTalk renamed the room's
/// own row as it opened; nil when the row still has `title` or cannot be read.
/// `windowTitle` is given for a window that fits `title`: it must then fit the
/// row's new title too, or the list may only have moved another row there.
public func renamedRefusal(title: String, rowTitle: String?, windowTitle: String? = nil) -> String? {
    guard let now = rowTitle.map(normalizedTitle), !now.isEmpty, now != normalizedTitle(title) else { return nil }
    if let windowTitle, !windowTitleFits(windowTitle, title: now) { return nil }
    return "KakaoTalk renamed the room in the chat list when it opened; its title is now '\(now)'"
}

/// Same frame to the point: Accessibility and the window server report a
/// window's frame in the same coordinates.
public func sameFrame(_ a: CGRect, _ b: CGRect) -> Bool {
    abs(a.minX - b.minX) <= 1 && abs(a.minY - b.minY) <= 1
        && abs(a.width - b.width) <= 1 && abs(a.height - b.height) <= 1
}

/// The number of the one window-server window with `frame`. When several
/// share it, the one not in `known` (the numbers read before it opened); nil
/// when that is not exactly one either.
public func windowNumber(
    _ windows: [(number: Int, frame: CGRect)], frame: CGRect, known: Set<Int>
) -> Int? {
    let same = windows.filter { sameFrame($0.frame, frame) }.map(\.number)
    if same.count == 1 { return same[0] }
    let new = same.filter { !known.contains($0) }
    return new.count == 1 ? new[0] : nil
}

/// The rows `planOpen` counts: titled exactly `title` and, with a `kind`,
/// of that kind or of a kind that cannot be read.
func candidateRows(_ rows: [RowRead], rowKinds: [RowKind?], title: String, kind: RowKind?) -> [Int] {
    exactTitleRows(rows.map(\.title), title: title).filter { row in
        let rowKind = row < rowKinds.count ? rowKinds[row] : nil
        return kind == nil || rowKind == nil || rowKind == kind
    }
}

/// One whole-list pass of `open`'s scan: each row's read and, for a title
/// match when `open` has a kind, that row's kind (aligned with `reads`).
public struct ChatListPass: Equatable {
    public var reads: [RowRead]
    public var kinds: [RowKind?]
    /// Rows whose first read in this pass failed (each was read again).
    public var unreadable: Int
    /// The AX error kind of each row still unreadable at the end of the
    /// pass (short names, never a title).
    public var failures: [String]

    public init(reads: [RowRead], kinds: [RowKind?] = [], unreadable: Int = 0, failures: [String] = []) {
        self.reads = reads
        self.kinds = kinds
        self.unreadable = unreadable
        self.failures = failures
    }
}

/// With a `kind`, the rows titled exactly `title` whose kind could not be
/// read (after its retry): each may be the target or its same-titled twin.
public func unreadableKinds(_ pass: ChatListPass, title: String, kind: RowKind?) -> Int {
    guard kind != nil else { return 0 }
    return exactTitleRows(pass.reads.map(\.title), title: title)
        .filter { $0 >= pass.kinds.count || pass.kinds[$0] == nil }.count
}

/// `open`'s plan over the chat list. A row still unreadable after its
/// second read refuses (it may hide a twin), and so does, with
/// a `kind`, a title match whose kind could not be read; but first, unless
/// two candidate rows already settle the plan, the whole list is read once
/// more (`rescan`, on fresh row elements: a list that reordered during the
/// pass can leave the old ones invalid, and an index into it unsound). The
/// plan then uses that pass alone. One rescan at most: a pass takes 15-30 s
/// on a list of over 1,000 rows, and the relay cuts `open` off at 90 s.
/// A rescan that reads no rows after a first pass that had some refuses as
/// ambiguous: the list could not be read, which says nothing about a miss.
/// `windowPresent` is read after the last pass.
public func planChatList(
    _ first: ChatListPass, rescan: () -> ChatListPass, title: String, kind: RowKind? = nil,
    windowPresent: () -> Bool
) -> (plan: OpenPlan, pass: ChatListPass, rescans: Int) {
    var pass = first
    var rescans = 0
    let unsettled =
        pass.reads.contains(.unreadable) || unreadableKinds(pass, title: title, kind: kind) > 0
    if unsettled && candidateRows(pass.reads, rowKinds: pass.kinds, title: title, kind: kind).count < 2
    {
        pass = rescan()
        rescans = 1
        if pass.reads.isEmpty && !first.reads.isEmpty {
            let reason = "the chat list read 0 rows on the rescan after \(first.reads.count) on the first pass"
            return (.ambiguous(reason), pass, rescans)
        }
    }
    let plan = planOpen(
        rows: pass.reads, rowKinds: pass.kinds, title: title, kind: kind, windowPresent: windowPresent())
    return (plan, pass, rescans)
}

/// Whether more than one row carries `title` (only possible with a kind):
/// a window with the title may then be the other row's room. Read from the
/// pass the plan used.
public func titleIsShared(_ rows: [RowRead], title: String) -> Bool {
    exactTitleRows(rows.map(\.title), title: title).count > 1
}

/// The rows titled exactly `title` in a pass, counts only: how many
/// and, with a `kind`, how many of them read as direct, group or of a kind
/// that could not be read (`2 rows titled; direct 1, group 1`), so an
/// `[AMBIGUOUS]` refusal says which rows matched without naming any. The
/// scan stops at a second candidate, so the counts are a floor.
public func titledRows(_ pass: ChatListPass, title: String, kind: RowKind?) -> String {
    let titled = exactTitleRows(pass.reads.map(\.title), title: title)
    guard kind != nil, !titled.isEmpty else { return "\(titled.count) rows titled" }
    let kinds = titled.map { $0 < pass.kinds.count ? pass.kinds[$0] : nil }
    let named: [(String, RowKind?)] = [("direct", .direct), ("group", .group), ("unreadable kind", nil)]
    let counts = named.map { name, wanted in (name, kinds.filter { $0 == wanted }.count) }
        .filter { $0.1 > 0 }
        .map { "\($0.0) \($0.1)" }
    return "\(titled.count) rows titled; " + counts.joined(separator: ", ")
}

/// AX error kinds counted per kind, in name order (`cannot complete 1,
/// invalid element 2`), for a refusal.
public func axErrorCounts(_ failures: [String]) -> String {
    Dictionary(failures.map { ($0, 1) }, uniquingKeysWith: +)
        .sorted { $0.key < $1.key }
        .map { "\($0.key) \($0.value)" }
        .joined(separator: ", ")
}

/// The scan's tally in a refusal: rows unreadable on the first pass,
/// title matches whose kind was unreadable on it (`unreadableKinds`), the
/// rescan when there was one, the AX error kinds of the rows still
/// unreadable in the pass the plan used, and the milliseconds the passes
/// took, summed (the relay counts a refused open's scan from it).
public func scanTally(
    unreadable: Int, unreadableKinds: Int = 0, rescans: Int, failures: [String], ms: Int
) -> String {
    var parts = ["\(unreadable) rows unreadable on the first pass"]
    if unreadableKinds > 0 { parts.append("\(unreadableKinds) row kinds unreadable on the first pass") }
    if rescans > 0 { parts.append("\(rescans) rescan") }
    if !failures.isEmpty { parts.append("AX errors: \(axErrorCounts(failures))") }
    parts.append("scan \(ms) ms")
    return parts.joined(separator: "; ")
}

// MARK: - read readiness

/// Whether a transcript row's frame overlaps the viewport, the test
/// `native::is_stale_dump` makes: the row ends below the viewport's top and
/// starts above its bottom.
public func inViewport(rowY: Double, rowH: Double, viewportY: Double, viewportH: Double) -> Bool {
    rowY + rowH > viewportY && rowY < viewportY + viewportH
}

/// Whether the dump `read` is about to print shows the rendered transcript:
/// every row has a frame, every row but the last has children (the
/// last may be the childless viewport-sized aggregate, where every rendered
/// dump has it), and no dumped item is dead (has no AXRole). As observed:
/// the three stale skeletons on hand had 2, 3 and 6 of 60
/// rows framed, 1, 2 and 5 with children, and 5, 8 and 1 dead items; the 30 rendered dumps on hand had
/// every row framed, all but one with children (54/54/53, 60/60/59) and no
/// dead item. The rule ends only on that whole shape, never on a content
/// threshold; the relay's `is_stale_dump` rejects dead items too. Each pair
/// is a row's (`framed`: AXPosition and AXSize read, `populated`: non-empty
/// AXChildren).
public func transcriptRendered(_ rows: [(framed: Bool, populated: Bool)], deadItems: Int) -> Bool {
    !rows.isEmpty && rows.allSatisfy(\.framed) && rows.dropLast().allSatisfy(\.populated)
        && deadItems == 0
}

/// A successful strict read can omit AXChildren for a leaf, including
/// the final transcript row. A failed read or malformed value is unsafe.
public func rowChildren<Element>(
    _ attributes: [String: AnyObject]?, as _: Element.Type
) -> [Element]? {
    elementList(attributes, key: "AXChildren")
}

/// Strict reads omit unsupported attributes and those with no value.
private func elementList<Element>(_ attributes: [String: AnyObject]?, key: String) -> [Element]? {
    guard let attributes else { return nil }
    guard let items = attributes[key] else { return [] }
    return items as? [Element]
}

/// A failed AX request, or one failed attribute in a successful request.
public struct AXReadFailure: Error {
    public let kind: String
    let attribute: String?

    public init(kind: String, attribute: String? = nil) {
        self.kind = kind
        self.attribute = attribute
    }
}

/// Values and per-attribute errors in request order from one successful AX call.
public struct AXAttributeBatch {
    public let values: [String: AnyObject]
    private let failures: [AXReadFailure]

    public init(values: [String: AnyObject], failures: [AXReadFailure]) {
        self.values = values
        self.failures = failures
    }

    // Only static text and buttons supply labels. Keep looking for a later
    // error in the same reply, especially a failed child list.
    fileprivate var firstRowFailure: AXReadFailure? {
        guard let role = values["AXRole"] as? String, !role.isEmpty,
            role != "AXStaticText", role != "AXButton"
        else { return failures.first }
        return failures.first { failure in
            guard failure.kind == "failure" else { return true }
            switch failure.attribute {
            case "AXValue", "AXTitle", "AXDescription": return false
            default: return true
            }
        }
    }
}

private let rowAttributes = ["AXRole", "AXValue", "AXTitle", "AXDescription", "AXChildren"]
private let rowRoles = [
    "AXRow", "AXCell", "AXGroup", "AXStaticText", "AXTextArea", "AXTextField", "AXButton", "AXLink",
    "AXImage", "AXScrollArea", "AXScrollBar", "AXTable", "AXList", "AXOutline", "AXUnknown",
]
private let rowErrors = [
    "invalid element", "cannot complete", "failure", "illegal argument", "attribute unsupported",
    "no value", "not implemented", "api disabled", "malformed reply", "malformed AX error",
]

public struct RowInfo<Element> {
    public fileprivate(set) var texts: [String] = []
    public fileprivate(set) var buttons: [String] = []
    public fileprivate(set) var saveButtons: [Element] = []
    public fileprivate(set) var image = false
    public private(set) var incomplete: [String: String]?
    public var complete: Bool { incomplete == nil }

    public var saveButton: Element? {
        complete && saveButtons.count == 1 ? saveButtons.first : nil
    }

    // Keep only the first failure. Never copy free-form AX strings into the diagnostic.
    fileprivate mutating func fail(
        _ reason: String, role: String? = nil, attribute: String? = nil, error: String? = nil
    ) {
        guard incomplete == nil else { return }
        var fields = ["reason": reason]
        if let role { fields["role"] = rowRoles.first { $0 == role } }
        if let attribute { fields["attribute"] = rowAttributes.first { $0 == attribute } }
        if let error { fields["error"] = rowErrors.first { $0 == error } ?? "other" }
        incomplete = fields
    }
}

/// Collect one row's own texts and buttons. A nested row is skipped: it is its
/// own entry in the flattened list and owns its texts and its Save button, so
/// crediting them to the parent too would double-count the attachment.
public func readFileRow<Element>(
    _ row: Element, read: (Element, [String]) -> Result<AXAttributeBatch, AXReadFailure>
) -> RowInfo<Element> {
    var info = RowInfo<Element>()
    func attributes(_ element: Element, root: Bool = false) -> [String: AnyObject]? {
        switch read(element, root ? ["AXChildren"] : rowAttributes) {
        case .success(let batch):
            guard let failure = batch.firstRowFailure else { return batch.values }
            info.fail(
                root ? "row_children_attribute_failed" : "attribute_failed",
                role: root ? "AXRow" : batch.values["AXRole"] as? String,
                attribute: root ? "AXChildren" : failure.attribute, error: failure.kind)
        case .failure(let failure):
            info.fail(
                root ? "row_children_request_failed" : "request_failed", role: root ? "AXRow" : nil,
                attribute: root ? "AXChildren" : nil, error: failure.kind)
        }
        return nil
    }
    func walk(_ elements: [Element], depth: Int) {
        if depth > 6 {
            if !elements.isEmpty { info.fail("depth_limit") }
            return
        }
        for child in elements {
            // A missing filename could put a matching sender immediately
            // before the size. Never press from a partial row.
            guard let attrs = attributes(child) else { continue }
            guard let role = attrs["AXRole"] as? String else {
                info.fail("missing_role", attribute: "AXRole")
                continue
            }
            func label(_ key: String) -> String? {
                guard let value = attrs[key] as? String, !value.isEmpty else { return nil }
                return value
            }
            switch role {
            case "AXRow":
                continue
            case "AXStaticText":
                // A successfully read blank label is decoration. A failed
                // attribute read above still makes the row unsafe to press.
                if let value = label("AXValue") ?? label("AXTitle") {
                    info.texts.append(value)
                }
            case "AXButton":
                if let title = label("AXTitle") ?? label("AXDescription") {
                    info.buttons.append(title)
                    if title == "Save" { info.saveButtons.append(child) }
                }
            case "AXImage":
                info.image = true
            default:
                break
            }
            guard let kids = rowChildren(attrs, as: Element.self) else {
                info.fail("invalid_children", role: role, attribute: "AXChildren")
                continue
            }
            walk(kids, depth: depth + 1)
        }
    }
    guard let attrs = attributes(row, root: true) else { return info }
    guard let kids = rowChildren(attrs, as: Element.self) else {
        info.fail("row_children_invalid", role: "AXRow", attribute: "AXChildren")
        return info
    }
    walk(kids, depth: 0)
    return info
}

/// Button titles that mark a file bubble (`native::SAVE_TITLES`).
public let saveTitles: Set<String> = ["Save", "저장", "Save As", "다른 이름으로 저장"]

/// The row number alone is unsafe: an older driver must also reject the new
/// invocation before touching the UI. Its parser requires a bare integer.
public func checkedSaveIndex(_ token: String) -> Int? {
    guard token.hasPrefix("v2:"), let index = Int(token.dropFirst(3)), index >= 0 else { return nil }
    return index
}

/// The last non-metadata label owns the filename, even when the sender
/// looks like a file. Keep these rules paired with files::parse_rows via
/// tests/fixtures/save-labels.json.
public func matchesSaveTarget(texts: [String], name: String, size: String) -> Bool {
    guard !name.isEmpty, !size.isEmpty else { return false }
    let clock = #"^(?:[0-9]+\s*\n\s*)?(?:오전|오후)?\s*[0-9]{1,2}:[0-9]{2}\s*(?:AM|PM|am|pm|오전|오후)?$"#
    // Joined English counts require a native time label. The older file
    // clock filter above also accepts strings that could be filenames here.
    let english = #"(?:[01]?[0-9]|2[0-3]):[0-5][0-9](?:\s*(?:AM|PM))?"#
    let korean = #"(?:오전|오후)\s*(?:[1-9]|1[0-2]):[0-5][0-9]"#
    let unread = #"^(?:(?:\#(english)|\#(korean)), )?Unread [0-9]+$"#
    // expiry_parts permits a trailing separator and counts only nonempty parts.
    let expiry = #"^(?:(?:Expiry|만료)\s*[:~]\s*~?|~)\s*[./-]*[0-9]+(?:[./-]+[0-9]+){2}[./-]*$"#
    var filename: String?
    var sizeLabel: String?
    for text in texts {
        let label = nfc(text.trimmingCharacters(in: .whitespacesAndNewlines))
        if label.isEmpty || label == "·" || isUnreadCount(label)
            || label.range(of: clock, options: .regularExpression) != nil
            || label.range(of: unread, options: .regularExpression) != nil
            || label.range(of: expiry, options: .regularExpression) != nil
        { continue }
        var value = label
        if let colon = label.firstIndex(of: ":") {
            let header = label[..<colon].trimmingCharacters(in: .whitespacesAndNewlines)
            if header.lowercased() == "size" || header == "크기" {
                value = label[label.index(after: colon)...].trimmingCharacters(in: .whitespacesAndNewlines)
            }
        }
        if value != label || isBareFileSize(value) {
            guard sizeLabel == nil else { return false }
            sizeLabel = value
        } else {
            filename = label
        }
    }
    return filename == nfc(name) && sizeLabel == nfc(size)
}

private func isBareFileSize(_ text: String) -> Bool {
    guard let unit = text.firstIndex(where: { $0.isASCII && $0.isLetter }),
        ["B", "KB", "MB", "GB"].contains(text[unit...].uppercased()),
        let number = Double(text[..<unit].trimmingCharacters(in: .whitespacesAndNewlines))
    else { return false }
    return number.isFinite && number >= 0
}

/// Whether a transcript row counts as readable in `read`'s viewport counts:
/// a non-empty text area (a message body) or a Save-family button.
/// A strict subset of the relay's `native::has_readable_item`: Open plus
/// Show in Finder alone does not count (the relay also needs the filename
/// and metadata), and neither do static texts alone (a skeleton row keeps
/// its sender name and time label).
/// `items` are the row's elements in the `dumpItems` walk, each with its
/// text (value, else title, else description, the first not blank, as
/// `DumpItem::text`).
public func rowReadable(_ items: [(role: String, text: String)]) -> Bool {
    items.contains { item in
        let text = item.text.trimmingCharacters(in: .whitespacesAndNewlines)
        return (item.role == "AXTextArea" && !text.isEmpty)
            || (item.role == "AXButton" && saveTitles.contains(text))
    }
}

/// What the driver re-reads immediately before an input on the chat list.
public struct InputSnapshot: Equatable {
    public var kakaoFrontmost: Bool
    public var keyWindowIsMain: Bool
    /// The regular chat list was confirmed again before this input.
    public var onChatsTab: Bool
    public var focusOnTable: Bool
    /// The row picked, and its title read again now: the list reorders when
    /// a message arrives, so the row at that index may since hold another
    /// room.
    public var targetRow: Int
    public var targetRowTitle: String?
    /// The table's selected rows, as indices into the same row list.
    public var selectedRows: [Int]
    public var titledWindowPresent: Bool
    /// Return was already posted in this step.
    public var returnPosted: Bool
    /// The target row's kind read again now, when `open` was given one.
    public var targetKind: RowKind?
    /// Another chat-list row carries the same title (only possible with a
    /// kind): a window with the title may then be that room's.
    public var titleShared: Bool
    /// What held focus while KakaoTalk was not frontmost, for the
    /// refusal; nil when it was not or could not be read.
    public var focusedApp: String?

    public init(
        kakaoFrontmost: Bool, keyWindowIsMain: Bool, onChatsTab: Bool, focusOnTable: Bool,
        targetRow: Int,
        targetRowTitle: String?, selectedRows: [Int], titledWindowPresent: Bool,
        returnPosted: Bool, targetKind: RowKind? = nil, titleShared: Bool = false,
        focusedApp: String? = nil
    ) {
        self.focusedApp = focusedApp
        self.targetKind = targetKind
        self.titleShared = titleShared
        self.kakaoFrontmost = kakaoFrontmost
        self.keyWindowIsMain = keyWindowIsMain
        self.onChatsTab = onChatsTab
        self.focusOnTable = focusOnTable
        self.targetRow = targetRow
        self.targetRowTitle = targetRowTitle
        self.selectedRows = selectedRows
        self.titledWindowPresent = titledWindowPresent
        self.returnPosted = returnPosted
    }
}

/// The two inputs `list_select` makes: AXSelected on the target row, then
/// Return to KakaoTalk's process.
public enum ChatListInput { case select, returnKey }

public enum InputDecision: Equatable {
    case post
    /// The room's window is there: no further input; the caller adopts it as
    /// `late`. Not a refusal.
    case adoptLate
    case refuse(String)
}

/// guardedInput: an input on the chat list is made only when
/// KakaoTalk is frontmost, the main window is key, focus is on the chat-list
/// table and the target row still carries the exact title; Return also needs
/// that row, and only it, selected, and is never posted twice. A window with
/// the title stops all input. With a `kind`, the row must also be of that
/// kind, and a window with a title another row shares is refused, not adopted.
public func guardedInput(
    _ input: ChatListInput, _ snapshot: InputSnapshot, title: String, kind: RowKind? = nil
) -> InputDecision {
    if !snapshot.onChatsTab { return .refuse("main window is not on the Chats tab") }
    if snapshot.titledWindowPresent {
        if snapshot.titleShared {
            return .refuse("a window titled '\(normalizedTitle(title))' is open and another row shares the title")
        }
        return .adoptLate
    }
    if input == .returnKey && snapshot.returnPosted {
        return .refuse("Return was already posted for this room")
    }
    if !snapshot.kakaoFrontmost { return .refuse(notFrontmostReason(focused: snapshot.focusedApp)) }
    if !snapshot.keyWindowIsMain { return .refuse("the key window is not the KakaoTalk main window") }
    if !snapshot.focusOnTable { return .refuse("focus is not on the chat list") }
    if snapshot.targetRowTitle.map(normalizedTitle) != normalizedTitle(title) {
        return .refuse("the target row is not titled exactly '\(normalizedTitle(title))'")
    }
    if let kind, snapshot.targetKind != kind {
        return .refuse("the target row is not a \(kind.rawValue) room")
    }
    if input == .returnKey && snapshot.selectedRows != [snapshot.targetRow] {
        return .refuse("the selected row is not the target row")
    }
    return .post
}

/// The not-frontmost refusal, naming what held focus: `focused` is
/// the focused app's "<name> <bundle id>", nil when it cannot be read.
public func notFrontmostReason(focused: String?) -> String {
    "KakaoTalk is not frontmost (focused: \(focused ?? "unknown"))"
}

/// `open`'s focus check, taken after each activation and before the
/// main-window lookup, any chat-list pass and any input (the search
/// dismissal included): nil when KakaoTalk is frontmost, else the
/// `[NOT_FRONTMOST]` failure naming what held focus and the step. Nothing
/// about the room has been read or acted on by then, so it is an
/// environment block, not a refusal; the input-guard
/// check in `guardedInput` stays a `[REFUSED]`, final.
public func preScanFocusFailure(kakaoFrontmost: Bool, focusedApp: String?) -> String? {
    kakaoFrontmost
        ? nil
        : "[NOT_FRONTMOST] " + notFrontmostReason(focused: focusedApp)
            + ": quit or dismiss the app holding focus, then retry"
}

// MARK: - files pass scrolling

/// `scroll-bottom` (housekeeping, not a guarded input) sets the scroll bar of
/// one window only: `roomWindowRefusal`'s. With no window titled the room,
/// the reason says whether KakaoTalk was frontmost (its window list reads
/// empty otherwise), and if not, what held focus. Nil when that
/// window may be scrolled.
public func scrollRefusal(
    _ windows: [WindowSummary], kakaoFrontmost: Bool, focusedApp: String? = nil
) -> String? {
    if windows.isEmpty {
        return "no window has the room's title ("
            + (kakaoFrontmost ? "KakaoTalk is frontmost" : notFrontmostReason(focused: focusedApp))
            + ")"
    }
    return roomWindowRefusal(windows)
}

/// The one window a files-pass input (`scroll-bottom`, `press-save`) may
/// go to: the one window titled exactly the room, a standard window, never the main window. `windows` summarizes every window titled
/// exactly the room. Nil when that window may get the input.
public func roomWindowRefusal(_ windows: [WindowSummary]) -> String? {
    if windows.isEmpty { return "no window has the room's title" }
    guard windows.count == 1, let window = windows.first else {
        return "\(windows.count) windows have the room's title"
    }
    if isMainWindow(window) { return "the window with the room's title is KakaoTalk's main window" }
    if window.subrole != "AXStandardWindow" {
        return "the window with the room's title is not a standard window"
    }
    return nil
}

/// Where a transcript is scrolled: its first visible row (AXIndex) and how
/// many rows show, each nil when unreadable. Right after a scroll bar set
/// fewer rows read as visible for a moment, so the driver waits until two
/// reads agree.
public struct ScrollMark: Equatable {
    public var firstVisibleRow: Int?
    public var visibleRows: Int?

    public init(firstVisibleRow: Int? = nil, visibleRows: Int? = nil) {
        self.firstVisibleRow = firstVisibleRow
        self.visibleRows = visibleRows
    }
}

/// Whether a scroll moved the transcript: its first visible row changed. Nil
/// when it could not be read before or after, so "no movement" is reported
/// only when it was observed.
public func scrollMoved(before: ScrollMark, after: ScrollMark) -> Bool? {
    guard let old = before.firstVisibleRow, let new = after.firstVisibleRow else { return nil }
    return old != new
}

/// What a transcript's geometry says about `scroll-bottom`.
public struct TranscriptGeometry: Equatable {
    public var viewportTop: Double
    public var viewportHeight: Double
    public var contentHeight: Double
    public var rowCount: Int
    public var visibleRows: Int?
    public var firstVisibleRow: Int?
    public var lastRowBottom: Double?
    public var hasScrollBar: Bool

    public init(
        viewportTop: Double, viewportHeight: Double, contentHeight: Double, rowCount: Int,
        visibleRows: Int? = nil, firstVisibleRow: Int? = nil, lastRowBottom: Double? = nil,
        hasScrollBar: Bool
    ) {
        self.viewportTop = viewportTop
        self.viewportHeight = viewportHeight
        self.contentHeight = contentHeight
        self.rowCount = rowCount
        self.visibleRows = visibleRows
        self.firstVisibleRow = firstVisibleRow
        self.lastRowBottom = lastRowBottom
        self.hasScrollBar = hasScrollBar
    }
}

public enum ScrollDecision: Equatable {
    case fits
    case scroll
    case fail(String)
}

/// Whether `scroll-bottom` has nothing to scroll (`fits`), should set the
/// scroll bar (`scroll`) or must fail. A short transcript can be a
/// pixel or two taller than its viewport (measured: content 694, viewport
/// 692, 6 of 6 rows visible, no scroll bar), so `content <= viewport` alone
/// calls it scrollable. Without a bar it fits only when every row is
/// provably on screen; anything unreadable or hidden stays an error, never
/// a no-op.
public func scrollDecision(_ g: TranscriptGeometry) -> ScrollDecision {
    if g.contentHeight <= g.viewportHeight { return .fits }
    if g.hasScrollBar { return .scroll }
    let viewportBottom = g.viewportTop + g.viewportHeight
    if g.rowCount > 0, g.visibleRows == g.rowCount, g.firstVisibleRow == 0,
        let last = g.lastRowBottom, last <= viewportBottom + 2
    {
        return .fits
    }
    let visible = g.visibleRows.map(String.init) ?? "unreadable"
    let bottom = g.lastRowBottom.map { String(Int($0.rounded())) } ?? "unreadable"
    return .fail(
        "the transcript has no vertical scroll bar (visible \(visible) of \(g.rowCount) rows, "
            + "first visible \(g.firstVisibleRow.map(String.init) ?? "unreadable"), "
            + "last row bottom \(bottom) vs viewport bottom \(Int(viewportBottom.rounded())))")
}

// MARK: - files pass dialogs

/// Why no input may go to a room's window: it has an AXSheet child, or
/// any KakaoTalk window counts under `isModal`, whatever its title: a dialog
/// nobody has answered (a Save on a file from a non-friend can open one, as
/// a sheet or as its own window), or is an AXDialog at all, titled or not
/// (a long message's window may have been left open). `scroll-bottom`,
/// `press-save`, `expand` and `close`
/// read it right before their input, whatever the relay knows; nil when
/// neither holds. A failed read refuses too: `roomHasSheet` nil (unreadable,
/// `sheetPresent`) counts as a sheet, and a nil `windows` (the window list
/// could not be read) or a nil entry (that window's role could not be read)
/// as a modal window; when nothing but a failed read refuses, the text ends
/// in " (a read failed)". The relay matches the text without that suffix.
public func dialogRefusal(roomHasSheet: Bool?, windows: [WindowSummary?]?) -> String? {
    let refusal = "a dialog is open on the room's window"
    let dialog = { (window: WindowSummary) in isModal(window) || window.subrole == "AXDialog" }
    if roomHasSheet == true || (windows ?? []).contains(where: { $0.map(dialog) == true }) {
        return refusal
    }
    let unread = roomHasSheet == nil || (windows?.contains(where: { $0 == nil }) ?? true)
    return unread ? refusal + " (a read failed)" : nil
}

/// Whether a window has an AXSheet child, from its direct children's roles:
/// nil when the children (nil list) or a role (nil entry) could not
/// be read and no child is a sheet. A failed read never counts as "no
/// sheet": `dialogRefusal` refuses on nil, and `press-save` neither accepts
/// a warning nor counts it gone on nil (`sheetGone`).
public func sheetPresent(childRoles: [String?]?) -> Bool? {
    guard let roles = childRoles else { return nil }
    if roles.contains("AXSheet") { return true }
    return roles.contains(nil) ? nil : false
}

/// The effect `press-save --accept-nonfriend-warning` waits for: a
/// read of the room window that succeeded and found no sheet.
public func sheetGone(_ present: Bool?) -> Bool { present == false }

/// The windows in `after` that are not in `before`, by identity (`same`: the
/// AX shell compares elements with CFEqual), in `after`'s order. One
/// of them is the dialog a Save press opened only when `isModal` says so: an
/// untitled AXDialog such as KakaoTalk's sharing accessory is not one.
public func newWindows<Window>(before: [Window], after: [Window], same: (Window, Window) -> Bool)
    -> [Window]
{
    after.filter { window in !before.contains { same($0, window) } }
}

/// The wording of KakaoTalk's non-friend download warning, as observed in the
/// English UI. The Korean wording has not been
/// observed and never matches.
public let nonFriendWarning =
    "This user is not on your friends list. Do you still want to download this file?"

/// The index of the `OK` button among a sheet's direct `children` ((role,
/// text) pairs: an AXStaticText's value, else the title) when the sheet is
/// exactly the observed non-friend download warning, the one dialog
/// `press-save --accept-nonfriend-warning` answers: an `AXSheet` on the window
/// the Save was pressed in (`onPressedWindow`), absent before the press, whose
/// children are exactly the warning text (NFC, trimmed), then an AXButton
/// `Cancel`, then an AXButton `OK`. Anything else (other wording or language,
/// other or extra children, another order, a window, a sheet elsewhere or one
/// already there) is nil: nothing is pressed.
public func nonFriendWarningOK(
    role: String, onPressedWindow: Bool, presentBefore: Bool,
    children: [(role: String, text: String)]
) -> Int? {
    let shape = [
        ("AXStaticText", nonFriendWarning), ("AXButton", "Cancel"), ("AXButton", "OK"),
    ]
    guard role == "AXSheet", onPressedWindow, !presentBefore, children.count == shape.count
    else { return nil }
    for (child, expected) in zip(children, shape) {
        let text =
            child.role == "AXStaticText"
            ? nfc(child.text).trimmingCharacters(in: .whitespacesAndNewlines) : child.text
        guard child.role == expected.0, text == expected.1 else { return nil }
    }
    return 2
}

// MARK: - send

/// The text `send` was asked for, from its stdin: NFC, one trailing newline
/// dropped (what `echo` adds); nil when nothing but whitespace is left.
public func requestedText(_ stdin: String) -> String? {
    var text = nfc(stdin)
    if text.unicodeScalars.last == "\n" { text.unicodeScalars.removeLast() }
    return text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty ? nil : text
}

/// What `send` does about chat windows already titled like the room,
/// before it opens the room: it never adopts a
/// window it did not open from the room's chat-list row.
public enum SendWindowStep: Equatable {
    /// None is open: open the room from its row.
    case open
    /// One is open: close it first (housekeeping on that exact-title window).
    case close
    case refuse(String)
}

/// `titled` counts the windows with the exact title now; `closed` is true
/// once this send closed one. One close at most: a window still (or again)
/// there after it refuses, and so do several.
public func sendWindowStep(titled: Int, closed: Bool) -> SendWindowStep {
    if titled > 1 { return .refuse("\(titled) windows have the room's title") }
    if titled == 1 {
        return closed ? .refuse("a window with the room's title is still open after it was closed") : .close
    }
    return .open
}

/// After `open`: the window `send` writes to must be one this call
/// opened from the room's row (`list_select`, or the window that appeared
/// after its Return), and the only window with the title. Nil when it is.
public func openedWindowRefusal(openedFromRow: Bool, titled: Int) -> String? {
    if !openedFromRow { return "the room's window was not opened from its chat-list row" }
    if titled != 1 { return "\(titled) windows have the room's title" }
    return nil
}

/// What `send` re-reads immediately before each of its inputs.
public struct SendSnapshot: Equatable {
    public var kakaoFrontmost: Bool
    /// The room's chat window (the one `open` returned) is KakaoTalk's key
    /// window.
    public var keyWindowIsTarget: Bool
    /// Windows with the room's title; writing needs exactly one (ours).
    public var titledWindows: Int
    /// The focused element is that window's message input.
    public var inputFocused: Bool
    /// The message input's value read now; nil when it could not be read.
    public var inputValue: String?
    /// The window holds exactly one Send button and it is enabled.
    public var sendButtonReady: Bool
    /// The Send button was already pressed in this send.
    public var pressed: Bool
    /// What held focus while KakaoTalk was not frontmost, for the
    /// refusal; nil when it was not or could not be read.
    public var focusedApp: String?

    public init(
        kakaoFrontmost: Bool, keyWindowIsTarget: Bool, titledWindows: Int = 1, inputFocused: Bool,
        inputValue: String?, sendButtonReady: Bool, pressed: Bool, focusedApp: String? = nil
    ) {
        self.focusedApp = focusedApp
        self.kakaoFrontmost = kakaoFrontmost
        self.keyWindowIsTarget = keyWindowIsTarget
        self.titledWindows = titledWindows
        self.inputFocused = inputFocused
        self.inputValue = inputValue
        self.sendButtonReady = sendButtonReady
        self.pressed = pressed
    }
}

/// `send`'s inputs: write the text into the message input, put the input
/// back to empty after a read-back that differs, press the Send button.
public enum SendInput { case write, clear, press }

/// Whether the message input holds exactly `text` (both NFC).
public func inputHolds(_ value: String?, _ text: String) -> Bool {
    value.map(nfc) == nfc(text)
}

/// guardedInput for `send`: nil when `input` may go out now,
/// else why not. Every input needs KakaoTalk frontmost, the room's window
/// key and focus on its message input, and none goes out once the Send
/// button was pressed. Writing needs the input empty (anything else is a
/// draft) and the room's window the only one with its title; the press
/// needs the input to hold exactly the text and the window's one Send
/// button enabled.
public func sendRefusal(_ input: SendInput, _ snapshot: SendSnapshot, text: String) -> String? {
    if snapshot.pressed { return "the Send button was already pressed; no further input" }
    if !snapshot.kakaoFrontmost { return notFrontmostReason(focused: snapshot.focusedApp) }
    if !snapshot.keyWindowIsTarget { return "the key window is not the room's chat window" }
    if !snapshot.inputFocused { return "focus is not on the room's message input" }
    switch input {
    case .write:
        if snapshot.titledWindows != 1 {
            return "\(snapshot.titledWindows) windows have the room's title"
        }
        guard let value = snapshot.inputValue else { return "the message input cannot be read" }
        if !value.isEmpty { return "the message input is not empty (a draft is present)" }
    case .clear:
        break
    case .press:
        if !inputHolds(snapshot.inputValue, text) {
            return "the message input does not hold exactly the requested text"
        }
        if !snapshot.sendButtonReady { return "the window has no single enabled Send button" }
    }
    return nil
}

/// One message text in a transcript: a row's text area value and the
/// area's horizontal midpoint.
public struct TranscriptText: Equatable {
    public var text: String
    public var midX: Double

    public init(text: String, midX: Double) {
        self.text = text
        self.midX = midX
    }
}

/// A message text as `send` compares it: NFC, trimmed.
public func messageText(_ text: String) -> String {
    nfc(text).trimmingCharacters(in: .whitespacesAndNewlines)
}

/// Whether the press sent `text` (anchored on what survives
/// KakaoTalk re-rendering its transcript rows after a send): the message input reads back empty (KakaoTalk empties it on
/// send; a press that sent nothing leaves the text there), the transcript's
/// bottom rows hold one more right-side text equal to it than before the
/// press (so a matching row already there never counts, and a repeated text
/// still needs a new row), and the newest right-side text is that one
/// (older rows loading at the top cannot pass). Right side: the text's
/// midpoint lies right of the table's (the user's own messages). `before`
/// and `after` are in transcript order; `after` reaches as far up as
/// `before` did. An unreadable input (nil) never verifies.
public func sendVerified(
    before: [TranscriptText], after: [TranscriptText], inputValue: String?, text: String,
    tableMidX: Double
) -> Bool {
    guard inputValue?.isEmpty == true else { return false }
    let wanted = messageText(text)
    let ours = { (texts: [TranscriptText]) in texts.filter { $0.midX > tableMidX } }
    let matches = { (texts: [TranscriptText]) in
        ours(texts).filter { messageText($0.text) == wanted }.count
    }
    guard let newest = ours(after).last, messageText(newest.text) == wanted else { return false }
    return matches(after) > matches(before)
}

// MARK: - status

/// One KakaoTalk window as `status` reads it. The buttons, sheet, fields and
/// lists are read only for the main window, from its direct children.
public struct WindowSummary: Equatable {
    public var role: String
    public var subrole: String?
    public var identifier: String?
    public var title: String?
    /// AXIdentifiers of the window's direct AXButton children.
    public var buttons: [String]
    /// An AXSheet attached to the window (a direct child).
    public var hasSheet: Bool
    /// Direct AXTextField children that are not secure fields.
    public var textFields: Int
    /// Direct secure text fields (role or subrole AXSecureTextField).
    public var secureFields: Int
    /// A direct AXScrollArea, AXTable or AXOutline child.
    public var hasList: Bool

    public init(
        role: String = "AXWindow", subrole: String? = nil, identifier: String? = nil,
        title: String? = nil, buttons: [String] = [], hasSheet: Bool = false,
        textFields: Int = 0, secureFields: Int = 0, hasList: Bool = false
    ) {
        self.role = role
        self.subrole = subrole
        self.identifier = identifier
        self.title = title
        self.buttons = buttons
        self.hasSheet = hasSheet
        self.textFields = textFields
        self.secureFields = secureFields
        self.hasList = hasList
    }
}

/// The main window: a standard window, identified as `Main Window`
/// or titled `KakaoTalk` (how the other subcommands find it).
public func isMainWindow(_ window: WindowSummary) -> Bool {
    window.subrole == "AXStandardWindow"
        && (window.identifier == "Main Window" || window.title == "KakaoTalk")
}

/// A window over the main window: a sheet, or a dialog with a title. An
/// untitled AXDialog does not count: the macOS Siri overlay has that shape, and KakaoTalk lists a sharing accessory as an AXDialog too.
public func isModal(_ window: WindowSummary) -> Bool {
    if window.role == "AXSheet" || window.subrole == "AXSheet" { return true }
    guard ["AXDialog", "AXSystemDialog"].contains(window.subrole ?? "") else { return false }
    return !(window.title ?? "").trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
}

/// The tab bar the normal chat UI shows, whichever tab is selected.
public let chatTabButtons = ["friends", "chatrooms", "more"]

/// The login form (as KakaoTalk shows it when relaunched without "Keep me
/// logged in"): the main window holds exactly one plain text field (the
/// account) and one secure field (the password) among its direct children,
/// no list, and not the tab bar. Shallow and independent of any label. The
/// plain field keeps a lock screen, which would likely show a passcode field
/// alone, from matching.
public func isLoginForm(_ main: WindowSummary) -> Bool {
    main.textFields == 1 && main.secureFields == 1 && !main.hasList
        && !chatTabButtons.allSatisfy(main.buttons.contains)
}

public struct Readiness: Equatable {
    /// Nil without a main window; true on the normal chat UI; false otherwise.
    public var chatUI: Bool?
    /// True on the normal chat UI, false on the login form, else nil.
    public var loggedIn: Bool?
    /// False on the normal chat UI, else nil. Never true: no lock screen has
    /// been captured.
    public var locked: Bool?

    public init(chatUI: Bool?, loggedIn: Bool?, locked: Bool?) {
        self.chatUI = chatUI
        self.loggedIn = loggedIn
        self.locked = locked
    }
}

/// `status`'s decision over the window summaries: the normal chat UI
/// is the main window with the tab bar, whichever tab is selected, no sheet
/// attached and no modal window. No list counts: the Chats tab shows a
/// table, the Friends tab an outline and the More tab none.
/// It alone sets `logged_in` true and `locked` false; the login form sets
/// `logged_in` false. No lock screen has been captured, so nothing sets
/// `locked` true.
public func readiness(_ windows: [WindowSummary]) -> Readiness {
    guard let main = windows.first(where: isMainWindow) else {
        return Readiness(chatUI: nil, loggedIn: nil, locked: nil)
    }
    let normal =
        chatTabButtons.allSatisfy(main.buttons.contains) && !main.hasSheet
        && !windows.contains(where: isModal)
    if normal { return Readiness(chatUI: true, loggedIn: true, locked: false) }
    return Readiness(chatUI: false, loggedIn: isLoginForm(main) ? false : nil, locked: nil)
}

/// An unreadable child can hide a sheet even after all tabs were found.
public func probeWindow(
    _ window: WindowSummary, children: [(role: String, identifier: String?)?]?
) -> WindowSummary? {
    guard let children else { return nil }
    var summary = window
    for child in children {
        guard let child, !child.role.isEmpty else { return nil }
        if child.role == "AXSheet" { summary.hasSheet = true }
        if child.role == "AXButton", let id = child.identifier { summary.buttons.append(id) }
    }
    return summary
}

/// Only an observed empty list and a confirmed background app justify
/// requesting a second check. A failed read supplies neither fact.
public func probeNeedsActivation(_ windows: [WindowSummary?]?, frontmost: Bool?) -> Bool {
    windows?.isEmpty == true && frontmost == false
}

/// A probe can release queued sends. A partial window list cannot
/// establish that the chat UI is unobstructed, even with a readable main window.
public func probeReady(_ windows: [WindowSummary?]?) -> Bool {
    guard let windows else { return false }
    var readable: [WindowSummary] = []
    for window in windows {
        guard let window, window.role == "AXWindow", let subrole = window.subrole,
            !subrole.isEmpty, !window.hasSheet
        else { return false }
        readable.append(window)
    }
    return readiness(readable).chatUI == true
}

/// One AX element in a saved snapshot.
public struct SnapshotNode: Equatable {
    public var role: String
    public var subrole: String?
    public var identifier: String?
    public var title: String?
    public var value: String?
    public var description: String?
    public var children: [SnapshotNode]

    public init(
        role: String, subrole: String? = nil, identifier: String? = nil, title: String? = nil,
        value: String? = nil, description: String? = nil, children: [SnapshotNode] = []
    ) {
        self.role = role
        self.subrole = subrole
        self.identifier = identifier
        self.title = title
        self.value = value
        self.description = description
        self.children = children
    }

    public var json: [String: Any] {
        var out: [String: Any] = ["role": role]
        for (key, text) in [
            ("subrole", subrole), ("identifier", identifier), ("title", title), ("value", value),
            ("description", description),
        ] {
            if let text { out[key] = text }
        }
        if !children.isEmpty { out["children"] = children.map(\.json) }
        return out
    }
}

public let redactedText = "<redacted>"
private let fieldRoles: Set<String> = ["AXTextField", "AXTextArea", "AXSecureTextField"]
private let listRoles: Set<String> = ["AXTable", "AXList", "AXOutline"]

/// The value of every text field, text area and secure
/// field, and the title, value and description of every element inside a
/// table, list or outline (room titles, previews, names, profile buttons),
/// become `<redacted>` before a snapshot is saved. `hideTitle` redacts the
/// root's own title too: a window seen after a Save that is not a dialog may
/// be titled with a room's name.
public func redacted(_ node: SnapshotNode, inList: Bool = false, hideTitle: Bool = false)
    -> SnapshotNode
{
    var out = node
    if hideTitle { out.title = node.title.map { _ in redactedText } }
    let hide = { (text: String?) in text.map { _ in redactedText } }
    if fieldRoles.contains(node.role) || node.subrole == "AXSecureTextField" {
        out.value = hide(node.value)
    }
    if inList {
        out.value = hide(node.value)
        out.title = hide(node.title)
        out.description = hide(node.description)
    }
    let nested = inList || listRoles.contains(node.role)
    out.children = node.children.map { redacted($0, inList: nested) }
    return out
}

/// The saved snapshots (`<prefix>-<timestamp>.json`, so name order is time
/// order) to delete so that the newest `keep` remain. Each prefix (`status`,
/// `dialog`) is its own pool; other files are left.
public func snapshotsToPrune(_ names: [String], keep: Int = 20, prefix: String = "status") -> [String] {
    let ours = names.filter { $0.hasPrefix("\(prefix)-") && $0.hasSuffix(".json") }.sorted()
    return Array(ours.dropLast(keep))
}

// MARK: - long messages

/// How many of the transcript's last rows `read --limit N` dumps, so `expand`
/// finds the row a read's `index` names in the same list.
public func readRowCount(limit: Int) -> Int { max(2 * max(1, limit), 60) }

/// What KakaoTalk ends a long message's 500-character preview with.
public let previewEllipsis: Character = "…"

/// One element of a transcript row as the `read` dump walks it: its role,
/// value, title, description and frame (x, y, w, h).
public struct RowItem: Equatable {
    public var role: String
    public var value: String?
    public var title: String?
    public var description: String?
    public var frame: (x: Double, y: Double, w: Double, h: Double)?

    public init(
        role: String, value: String? = nil, title: String? = nil, description: String? = nil,
        frame: (x: Double, y: Double, w: Double, h: Double)? = nil
    ) {
        self.role = role
        self.value = value
        self.title = title
        self.description = description
        self.frame = frame
    }

    public static func == (lhs: RowItem, rhs: RowItem) -> Bool {
        lhs.role == rhs.role && lhs.value == rhs.value && lhs.title == rhs.title
            && lhs.description == rhs.description
            && lhs.frame.map { [$0.x, $0.y, $0.w, $0.h] } == rhs.frame.map { [$0.x, $0.y, $0.w, $0.h] }
    }
}

/// Whether `button` is the long-message button of a text area framed `area`
/// (as observed; `native::is_expand_button`): an AXButton with
/// no title and no description, its top within 2 points of the text area's
/// bottom, its x range containing the text area's, 30 to 40 points high.
public func isExpandButton(_ button: RowItem, below area: (x: Double, y: Double, w: Double, h: Double))
    -> Bool
{
    let blank = { (text: String?) in (text ?? "").trimmingCharacters(in: .whitespacesAndNewlines).isEmpty }
    guard button.role == "AXButton", blank(button.title), blank(button.description),
        let box = button.frame
    else { return false }
    return abs(box.y - (area.y + area.h)) <= 2 && box.x <= area.x && box.x + box.w >= area.x + area.w
        && (30...40).contains(box.h)
}

public enum ExpandTarget: Equatable {
    /// The positions in the row's items of the text area and of the button to press.
    case press(textArea: Int, button: Int)
    case refuse(String)
}

/// The lowercase hex SHA-256 of `text`'s NFC UTF-8, how `expand` is told
/// which preview to look for without the text in its arguments.
public func sha256Hex(_ text: String) -> String {
    SHA256.hash(data: Data(nfc(text).utf8)).map { String(format: "%02x", $0) }.joined()
}

/// Text-only fingerprints cannot distinguish adjacent photo-only bubbles.
/// Include the exact rendered labels, roles, order and geometry of every row.
public func photoFingerprint(_ rows: [[String: Any]]) -> String? {
    guard JSONSerialization.isValidJSONObject(rows),
        let data = try? JSONSerialization.data(withJSONObject: rows, options: [.sortedKeys])
    else { return nil }
    return SHA256.hash(data: data).map { String(format: "%02x", $0) }.joined()
}

public func singlePhotoIndex(_ items: [RowItem]) -> Int? {
    guard items.allSatisfy({ item in
        !item.role.isEmpty && !["AXTextArea", "AXLink"].contains(item.role)
            && ![item.title, item.description].compactMap({ $0 }).contains(where: saveTitles.contains)
    }) else { return nil }
    let indices = items.indices.filter { index in
        guard items[index].role == "AXImage", let box = items[index].frame else { return false }
        return box.w >= 48 && box.h >= 48 && (box.w > 72 || box.h > 72)
    }
    return indices.count == 1 ? indices.first : nil
}

public enum PhotoMenuTarget: Equatable {
    case image, cell
}

/// The caller has pinned the image in this row. Only its direct parent can
/// stand in for it, and only after a successful read of the image's actions.
public func photoMenuTarget(
    items: [RowItem], imageActions: [String]?, parentRole: String?, parentActions: [String]?
) -> PhotoMenuTarget? {
    guard singlePhotoIndex(items) != nil, let imageActions else { return nil }
    if imageActions.contains("AXShowMenu") { return .image }
    guard parentRole == "AXCell", parentActions?.contains("AXShowMenu") == true else { return nil }
    return .cell
}

/// A missing or incomplete window list cannot prove a popup is gone. Read
/// only the process, layer and window number from the on-screen list.
public func photoPopupNumbers(_ windows: [[String: Any]]?, pid: Int) -> Set<Int>? {
    popupNumbers(windows, pid: pid, forPhoto: true)
}

/// A photo operation needs an on-screen app window. A clear export-check
/// can also describe a minimized app, but must validate every owned entry.
func popupNumbers(_ windows: [[String: Any]]?, pid: Int, forPhoto: Bool) -> Set<Int>? {
    guard let windows else { return nil }
    func integer(_ value: Any?) -> Int? {
        // CFBoolean also bridges to NSNumber. It cannot identify a window.
        guard let number = value as? NSNumber, CFGetTypeID(number) == CFNumberGetTypeID() else { return nil }
        return number as? Int
    }
    var seenApp = false
    var popups = Set<Int>()
    for window in windows {
        guard let owner = integer(window[kCGWindowOwnerPID as String]) else { return nil }
        guard owner == pid else { continue }
        guard let layer = integer(window[kCGWindowLayer as String]) else { return nil }
        seenApp = true
        if forPhoto && layer != 101 { continue }
        guard let number = integer(window[kCGWindowNumber as String]), number > 0 else { return nil }
        if layer == 101 && !popups.insert(number).inserted { return nil }
    }
    return forPhoto && !seenApp ? nil : popups
}

/// Only these fixed names can appear in a diagnostic. Never include AX values.
public enum PhotoCheck: String, Error, CaseIterable {
    case arguments = "photo arguments"
    case foreground = "foreground app"
    case returnFromFinder = "return from Finder"
    case room = "room window"
    case focus = "focused room"
    case dialog = "dialog guard"
    case scroll = "transcript area"
    case viewport = "transcript viewport"
    case table = "transcript table"
    case row = "photo row"
    case singlePhoto = "single photo"
    case ready = "transcript ready"
    case fingerprint = "transcript fingerprint"
    case rowsRead = "transcript rows read"
    case rowsChanged = "transcript rows changed"
    case title = "room title"
    case actions = "image actions"
    case cell = "photo cell"
    case target = "menu action"
    case focusRead = "focused element read"
    case focusedParent = "focused item parent"
    case rowRead = "row menu read"
    case image = "photo in row"
    case ownership = "cell ownership"
    case popupRead = "popup list read"
    case clear = "initial menu state"
    case initialPopup = "initial popup check"
    case show = "show menu"
    case opening = "menu opening"
    case ambiguous = "ambiguous menu or popup"
    case menuChanged = "menu changed"
    case popupChanged = "popup changed"
    case itemsRead = "menu items read"
    case empty = "empty menu"
    case missing = "Download missing"
    case duplicate = "multiple Download items"
    case disabled = "Download disabled"
    case submenu = "Download submenu"
    case itemsReread = "menu items reread"
    case itemsChanged = "menu items changed"
    case elementsChanged = "menu elements changed"
    case mainRoom = "menu room proof"
    case pressPopup = "popup before press"
    case press = "Download press"
    case closure = "menu closure proof"
    case menuRemains = "menu still in tree"
    case popupRemains = "popup still on screen"
    case escapeEvent = "Escape event"
    case escapePopup = "popup before Escape"
    case warning = "download warning"

    public func appending(to sentence: String) -> String {
        let separator = sentence.hasSuffix(".") ? " " : ". "
        return sentence + separator + "Failed check: " + rawValue + "."
    }
}

public enum PhotoFocus {
    case kakao, other(String), unreadable

    fileprivate static let finderID = "com.apple.finder"

    /// A readable focused PID is decisive. Only a missing PID permits
    /// app-specific reads, and only an explicit false permits checking Finder.
    public static func identify(
        kakaoPID: pid_t, focusedPID: () -> pid_t?, bundleID: (pid_t) -> String?,
        finderPID: (String) -> pid_t?, frontmost: (pid_t) -> AnyObject?
    ) -> PhotoFocus {
        if let pid = focusedPID() {
            if pid == kakaoPID { return .kakao }
            guard let bundle = bundleID(pid) else { return .unreadable }
            return .other(bundle)
        }

        func flag(_ pid: pid_t) -> Bool? {
            guard let value = frontmost(pid), CFGetTypeID(value) == CFBooleanGetTypeID() else { return nil }
            return value as? Bool
        }
        guard let kakao = flag(kakaoPID) else { return .unreadable }
        if kakao { return .kakao }
        guard let pid = finderPID(finderID), flag(pid) == true else { return .unreadable }
        return .other(finderID)
    }
}

enum PhotoStart {
    case proceed, activate, refuse
}

func photoStart(_ focus: PhotoFocus) -> PhotoStart {
    switch focus {
    case .kakao: return .proceed
    case .other(PhotoFocus.finderID): return .activate
    case .other, .unreadable: return .refuse
    }
}

/// Only the initial focus observation may authorize an activation. The
/// wait only observes, even if Finder stays in front.
public func photoForegroundFailure(
    _ focus: PhotoFocus, activate: () -> Void, wait: (Double) -> Bool
) -> PhotoCheck? {
    switch photoStart(focus) {
    case .proceed: return nil
    case .refuse: return .foreground
    case .activate:
        activate()
        return wait(2) ? nil : .returnFromFinder
    }
}

/// Inspect the selected row, including the cell and image subtrees. A
/// focused item's parent can be a different AX handle for the same menu.
/// Use the direct children already read during the walk to resolve it.
public func photoMenus<Element: Equatable>(
    row: Element, focusedMenu: Element?, focusedItem: Element? = nil,
    requiredImage: Element? = nil, parentCell: Element? = nil,
    read: (Element) -> (role: String, children: [Element])?
) -> Result<[Element], PhotoCheck> {
    guard focusedItem == nil || focusedMenu != nil else { return .failure(.focusedParent) }
    var found: [Element] = []
    var containsFocus = false
    // Verify ownership before input. Download can redraw the bubble, so
    // closure needs only a complete menu search, even if the image is gone.
    var imageInRow = requiredImage == nil
    var cellOwnsImage = parentCell == nil
    var remaining = 256
    func visit(_ element: Element, _ depth: Int) -> Bool {
        guard depth <= 12, remaining > 0, let node = read(element), !node.role.isEmpty else { return false }
        remaining -= 1
        if depth == 0 && node.role != "AXRow" { return false }
        if node.role == "AXMenu" {
            found.append(element)
            if let focusedItem, node.children.contains(focusedItem) { containsFocus = true }
            return true  // Direct items are checked separately. Do not enter submenus.
        }
        if let requiredImage {
            if element == requiredImage { imageInRow = node.role == "AXImage" }
            if element == parentCell {
                cellOwnsImage = node.role == "AXCell" && node.children.contains(requiredImage)
            }
        }
        return node.children.allSatisfy { visit($0, depth + 1) }
    }
    guard visit(row, 0) else { return .failure(.rowRead) }
    guard imageInRow else { return .failure(.image) }
    guard cellOwnsImage else { return .failure(.ownership) }
    if let focusedMenu, focusedItem != nil ? !containsFocus : !found.contains(focusedMenu) {
        found.append(focusedMenu)
    }
    return .success(found)
}

/// More than one menu or popup makes ownership ambiguous. Never choose by position.
public struct PhotoMenuState<Element: Equatable>: Equatable {
    private let menus: [Element]
    private let popups: Set<Int>
    public var menu: Element? { menus.count == 1 ? menus.first : nil }
    public var popup: Int? { popups.count == 1 ? popups.first : nil }
    public var clear: Bool { menus.isEmpty && popups.isEmpty }
    public var open: Bool { menu != nil && popup != nil }
    public var ambiguous: Bool { menus.count > 1 || popups.count > 1 }

    public init?(menus: [Element]?, popups: Set<Int>?) {
        guard let menus, let popups else { return nil }
        self.menus = menus
        self.popups = popups
    }
}

/// The AX tree and WindowServer may update in either order. Once an identity
/// appears it must stay the same until the matching pair has been observed.
public func openedPhotoMenu<Element: Equatable>(
    read: @escaping () -> Result<PhotoMenuState<Element>, PhotoCheck>, until poll: (() -> Bool) -> Bool
) -> Result<PhotoMenuState<Element>, PhotoCheck> {
    var previous: PhotoMenuState<Element>?
    var result: Result<PhotoMenuState<Element>, PhotoCheck> = .failure(.opening)
    _ = poll {
        switch read() {
        case .failure(let check):
            result = .failure(check)
            return false  // A transient read failure is not a refusal.
        case .success(let state):
            if state.ambiguous { result = .failure(.ambiguous) }
            else if let menu = previous?.menu, state.menu != menu { result = .failure(.menuChanged) }
            else if let popup = previous?.popup, state.popup != popup { result = .failure(.popupChanged) }
            else {
                previous = state
                result = state.open ? .success(state) : .failure(.opening)
                return state.open
            }
            return true
        }
    }
    return result
}

/// Opening the menu still requires keyboard focus. While it is open
/// KakaoTalk can report no focused window. Only a successful strict read
/// with the pinned window as AXMainWindow can authorize input then.
public func photoMenuRoomMatches<Element: Equatable>(
    room: Element, menuOpen: Bool, isKey: () -> Bool,
    read: () -> [String: AnyObject]?, decode: (AnyObject) -> Element?
) -> Bool {
    guard menuOpen else { return isKey() }
    guard let attributes = read(), let main = attributes["AXMainWindow"], decode(main) == room
    else { return false }
    guard let focused = attributes["AXFocusedWindow"] else { return true }
    return decode(focused) == room
}

public func photoInputFailure(
    sameRoom: Bool, dialogFree: Bool, focused: Bool, front: Bool, menuOpen: Bool
) -> PhotoCheck? {
    if !sameRoom { return .title }
    if !dialogFree { return .dialog }
    if !focused { return menuOpen ? .mainRoom : .focus }
    return front ? nil : .foreground
}

/// Wait for both observations to clear. A disappearing AX menu can leave
/// its popup on screen. A disappearing popup must disarm Escape, even if
/// the AX menu lingers. Never post a key from inside a polling loop.
public func closePhotoMenu<Element: Equatable>(
    opened: PhotoMenuState<Element>, read: @escaping () -> Result<PhotoMenuState<Element>, PhotoCheck>,
    escapeFailure: () -> PhotoCheck?, escape: () -> Void, until poll: (Double, () -> Bool) -> Bool
) -> PhotoCheck? {
    guard opened.open else { return .closure }
    var last = opened
    var failure: PhotoCheck? = .closure
    var popupVerified = false
    func observe() -> Bool {
        popupVerified = false
        switch read() {
        case .failure(let check):
            failure = check
            return false
        case .success(let state):
            if state.ambiguous { failure = .ambiguous }
            else if let menu = state.menu, menu != last.menu { failure = .menuChanged }
            else if let popup = state.popup, popup != last.popup { failure = .popupChanged }
            else {
                last = state
                popupVerified = state.popup == opened.popup
                failure = state.clear ? nil : (state.popup == nil ? .menuRemains : .popupRemains)
                return state.clear
            }
            return true
        }
    }
    if poll(0.3, observe) { return failure }
    // Both the last poll and the fresh one-shot read must prove the same
    // popup. An unreadable state never carries over an earlier proof.
    guard popupVerified, !observe(), popupVerified else { return failure }
    if let check = escapeFailure() { return check }
    escape()
    _ = poll(1, observe)
    return failure
}

public enum PhotoPress: Equatable {
    case notPressed(PhotoCheck), failed, succeeded
}

/// An empty snapshot alone cannot rule out a late menu after a timeout.
public func photoMenuDefinitelyAbsent<Element: Equatable>(
    actionUnsupported: Bool, state: PhotoMenuState<Element>?
) -> Bool {
    actionUnsupported && state?.clear == true
}

public struct PhotoMenuItem: Equatable {
    public let title: String
    public let enabled: Bool
    public let leaf: Bool

    public init(_ title: String, enabled: Bool, leaf: Bool) {
        self.title = title
        self.enabled = enabled
        self.leaf = leaf
    }

    /// Separators and headings can have no title. Missing enablement
    /// never authorizes a press. Values of the wrong type refuse the list.
    public init?(attributes: [String: AnyObject], leaf: Bool) {
        guard attributes["AXRole"] as? String == "AXMenuItem" else { return nil }
        if let title = attributes["AXTitle"], !(title is String) { return nil }
        if let flag = attributes["AXEnabled"], CFGetTypeID(flag) != CFBooleanGetTypeID() { return nil }
        self.init(attributes["AXTitle"] as? String ?? "",
            enabled: attributes["AXEnabled"] as? Bool ?? false, leaf: leaf)
    }
}

public typealias PhotoEntries<Element> = (buttons: [Element], items: [PhotoMenuItem])

/// The selected index comes from usePhotoMenu. Only a direct child from
/// the verified menu's fresh, unchanged list can be pressed. Never use the
/// item's reverse AXParent link as proof. Later checks stay short-circuited.
public func photoPressTarget<Element: Equatable>(
    index: Int, opened: PhotoMenuState<Element>, current: Result<PhotoMenuState<Element>, PhotoCheck>,
    listed: PhotoEntries<Element>, reread: (Element) -> PhotoEntries<Element>?,
    inputFailure: @autoclosure () -> PhotoCheck?, popups: @autoclosure () -> Set<Int>?
) -> Result<Element, PhotoCheck> {
    let state: PhotoMenuState<Element>
    switch current {
    case .failure(let check): return .failure(check)
    case .success(let value): state = value
    }
    guard let menu = opened.menu, state.menu == menu else { return .failure(.menuChanged) }
    guard let popup = opened.popup, state.popup == popup else { return .failure(.popupChanged) }
    guard let fresh = reread(menu) else { return .failure(.itemsReread) }
    guard fresh.items == listed.items else { return .failure(.itemsChanged) }
    guard fresh.buttons == listed.buttons, fresh.buttons.count == fresh.items.count,
        fresh.buttons.indices.contains(index)
    else { return .failure(.elementsChanged) }
    if let check = inputFailure() { return .failure(check) }
    guard popups() == [popup] else { return .failure(.pressPopup) }
    return .success(fresh.buttons[index])
}

public enum PhotoMenuResult: Equatable {
    case downloaded, refused(PhotoCheck), noDownload, uncertain
    case stuck(first: PhotoCheck?, closure: PhotoCheck)

    var failedCheck: PhotoCheck? {
        switch self {
        case .downloaded: return nil
        case .noDownload: return .missing
        case .refused(let reason): return reason
        case .uncertain: return .press
        case .stuck(let first, let closure): return first ?? closure
        }
    }

    public var error: String? {
        guard let check = failedCheck else { return nil }
        switch self {
        case .downloaded: return nil
        case .noDownload:
            return check.appending(to: "[REFUSED] photo menu has no Download item. Menu closed without pressing.")
        case .refused:
            return check.appending(to: "[REFUSED] could not verify the active photo menu and Download item. Menu closed without pressing.")
        case .uncertain:
            return check.appending(to: "[PHOTO_UNKNOWN] verify the download before collecting again")
        case .stuck(let first, let closure):
            let message = check.appending(to: "[PHOTO_UNKNOWN] cannot confirm menu closure. Inspect the room before continuing.")
            return first == nil ? message : message + " Closure check: " + closure.rawValue + "."
        }
    }
}

/// All paths after ShowMenu run cleanup, including a failed show or press.
/// Destructive siblings are never selected by position or partial title.
public func usePhotoMenu(
    show: () -> PhotoCheck?, items: () -> [PhotoMenuItem]?,
    press: (Int) -> PhotoPress, closeAndVerify: () -> PhotoCheck?
) -> PhotoMenuResult {
    func attempt() -> PhotoMenuResult {
        if let check = show() { return .refused(check) }
        guard let entries = items() else { return .refused(.itemsRead) }
        guard !entries.isEmpty else { return .refused(.empty) }
        let matches = entries.indices.filter { entries[$0].title == "Download" }
        guard let index = matches.first else { return .noDownload }
        guard matches.count == 1 else { return .refused(.duplicate) }
        guard entries[index].enabled else { return .refused(.disabled) }
        guard entries[index].leaf else { return .refused(.submenu) }
        switch press(index) {
        case .notPressed(let check): return .refused(check)
        case .failed: return .uncertain
        case .succeeded: return .downloaded
        }
    }
    let result = attempt()
    if let closure = closeAndVerify() { return .stuck(first: result.failedCheck, closure: closure) }
    return result
}

/// The fingerprint of a transcript's dumped rows: `read` prints it as
/// `rows_sha256` and `expand` refuses unless the rows it finds give the same
/// one, so a row index never lands on another message. The SHA-256 over
/// the row count, then each row's AXTextArea values in order (NFC, an
/// unset value as empty), each value ended by U+0000 and each row by
/// U+0001; static texts (unread counts, times) do not count.
public func rowsFingerprint(_ rows: [[RowItem]]) -> String {
    var text = "\(rows.count)\u{1}"
    for row in rows {
        for item in row where item.role == "AXTextArea" { text += nfc(item.value ?? "") + "\u{0}" }
        text += "\u{1}"
    }
    return sha256Hex(text)
}

/// `expand`'s target check over the row's items: exactly one
/// AXTextArea whose value ends with `…` and whose `sha256Hex` is
/// `previewSHA256`, and exactly one `isExpandButton` below it. Anything else
/// refuses, with nothing pressed. The reasons name no message text.
public func expandTarget(_ items: [RowItem], previewSHA256: String) -> ExpandTarget {
    let areas = items.indices.filter {
        let value = nfc(items[$0].value ?? "")
        return items[$0].role == "AXTextArea" && value.last == previewEllipsis
            && sha256Hex(value) == previewSHA256
    }
    guard areas.count == 1, let area = areas.first else {
        return .refuse("\(areas.count) text areas in the row hold the preview, not 1")
    }
    guard let box = items[area].frame else { return .refuse("the preview's text area has no frame") }
    let buttons = items.indices.filter { isExpandButton(items[$0], below: box) }
    guard buttons.count == 1, let button = buttons.first else {
        return .refuse("\(buttons.count) buttons below the preview have the long-message shape, not 1")
    }
    return .press(textArea: area, button: button)
}

/// `expand <room> --index N --limit L --rows-sha256 HEX --preview-sha256
/// HEX`, the arguments after the command.
public struct ExpandRequest: Equatable {
    public var title: String
    public var index: Int
    public var limit: Int
    public var rowsSHA256: String
    public var previewSHA256: String
    /// `open`'s window number, for a room whose window has another title.
    public var window: Int?
}

public struct ArgumentError: Error, Equatable {
    public let message: String
}

/// Parse `expand`'s arguments: one room title, `--index` (0 or more),
/// `--limit` (1 or more, the read's), `--rows-sha256` (the read's
/// `rows_sha256`) and `--preview-sha256`, both 64 lowercase hex digits, and
/// optionally `--window` (`open`'s window number), each once.
public func parseExpandArguments(_ arguments: [String]) -> Result<ExpandRequest, ArgumentError> {
    let usage = "expand needs <room> --index N --limit N --rows-sha256 HEX --preview-sha256 HEX [--window N]"
    var positional: [String] = []
    var values: [String: String] = [:]
    var rest = arguments.makeIterator()
    while let argument = rest.next() {
        guard ["--index", "--limit", "--rows-sha256", "--preview-sha256", "--window"].contains(argument) else {
            positional.append(argument)
            continue
        }
        guard values[argument] == nil, let value = rest.next() else {
            return .failure(ArgumentError(message: "\(usage) (\(argument) given twice or without a value)"))
        }
        values[argument] = value
    }
    guard positional.count == 1, let title = positional.first,
        let index = values["--index"].flatMap(Int.init), index >= 0,
        let limit = values["--limit"].flatMap(Int.init), limit >= 1,
        let rows = values["--rows-sha256"], let hash = values["--preview-sha256"]
    else { return .failure(ArgumentError(message: usage)) }
    let hex = { (value: String) in value.count == 64 && value.allSatisfy { "0123456789abcdef".contains($0) } }
    guard hex(rows), hex(hash) else {
        return .failure(ArgumentError(message: "\(usage) (each hash must be 64 lowercase hex digits)"))
    }
    let window = values["--window"].flatMap(Int.init)
    guard values["--window"] == nil || window != nil else {
        return .failure(ArgumentError(message: "\(usage) (--window must be a number)"))
    }
    return .success(
        ExpandRequest(
            title: title, index: index, limit: limit, rowsSHA256: rows, previewSHA256: hash,
            window: window))
}

/// Why `expand` may not press: the room window is not exactly one
/// standard window titled the room (`roomWindowRefusal`), or a dialog is
/// open (`dialogRefusal`, which counts any AXDialog: the dialog the press
/// opens is told apart only as a new one). Nil when the press may go ahead.
public func expandRefusal(titled: [WindowSummary], roomHasSheet: Bool?, windows: [WindowSummary?]?)
    -> String?
{
    roomWindowRefusal(titled) ?? dialogRefusal(roomHasSheet: roomHasSheet, windows: windows)
}

/// The window the long-message press opens, as observed: an AXWindow with
/// subrole AXDialog titled exactly `Window`.
public func isExpandDialog(_ window: WindowSummary?) -> Bool {
    window?.role == "AXWindow" && window?.subrole == "AXDialog" && window?.title == "Window"
}

/// The full message from the dialog's text area: returned only when
/// it starts with the preview without its `…` (NFC both) and is longer than
/// that; nil otherwise (`[EXPAND_MISMATCH]`).
public func expandedText(preview: String, dialogText: String?) -> String? {
    let prefix = String(nfc(preview).dropLast())
    guard let dialogText else { return nil }
    let full = nfc(dialogText)
    return full.hasPrefix(prefix) && full.count > prefix.count ? full : nil
}

/// What a long-message press came to, from the window reads after it:
/// `seen`, a read that succeeded found exactly one new window and a read of
/// it found `isExpandDialog`'s shape; `gone`, after its close button was
/// pressed, a read that succeeded found it gone and the window count back;
/// `readFailed`, any read after the press failed. Only seen and then gone is
/// certain (nil). Anything else may have left a window open: the tagged
/// error, which the relay takes as a block of the cycle. A failed read is
/// never "no window" or "gone"; it only adds to the text.
public func expandOutcome(seen: Bool, gone: Bool, readFailed: Bool) -> String? {
    if seen && gone { return nil }
    let read = readFailed ? " (a window read failed)" : ""
    if seen {
        return "[DIALOG_LEFT_OPEN] the long message's window (titled 'Window') was not seen gone within 1 s of pressing its close button\(read)"
    }
    return "[EXPAND_UNCERTAIN] the long message's window was not seen within 2 s of the press\(read); nothing more was pressed, and a window may still open"
}
