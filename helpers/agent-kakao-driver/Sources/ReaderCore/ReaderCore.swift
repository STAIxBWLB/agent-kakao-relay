// The parts of the read-only helper that need no Accessibility: its arguments, its answer
// lines, the window token and the dump. The agreement is docs/reader-protocol.md.
import CryptoKit
import DriverCore
import Foundation

// MARK: - refusals

/// Every refusal with its fixed text, so that no title, name or message can get into one.
public enum Refusal: String, Error, CaseIterable {
    case ambiguous = "[AMBIGUOUS] more than one chat list row has this title"
    case notFound = "[NOT_FOUND] no chat list row has this title"
    case selectionChanged = "[REFUSED] the selection changed before the room was opened"
    case listUnreadable = "[LIST_UNREADABLE] the chat list could not be read to its end"
    case windowGone = "[WINDOW_CHANGED] the window is gone"
    case windowChanged = "[WINDOW_CHANGED] the token does not fit the title, the window or the KakaoTalk process"
    case accessibilityDenied = "[ACCESSIBILITY_DENIED] Accessibility is not allowed for this program"
    case appNotRunning = "[APP_NOT_RUNNING] KakaoTalk is not running"
    case severalCopies = "[APP_NOT_READY] more than one KakaoTalk is running, quit all but one and try again"
    case dialog = "[APP_NOT_READY] a dialog covers the chat window"
    case windowNotReady = "[WINDOW_NOT_READY] the message area could not be read"
    case otherApp = "[NOT_FRONTMOST] another app is in front"
    case otherWindow = "[NOT_FRONTMOST] another KakaoTalk window has the focus"
    case windowLeftOpen = "[WINDOW_LEFT_OPEN] the window could not be closed after a failure"
    case dumpTooLarge = "[DUMP_TOO_LARGE] the read is over 1 MiB"
    case timeout = "[TIMEOUT] the deadline passed"
    case unknownAction = "[USAGE] unknown action"
    case unknownArgument = "[USAGE] unknown argument"
    case repeatedArgument = "[USAGE] repeated argument"
    case missingArgument = "[USAGE] missing argument"
    case invalidTitle = "[USAGE] invalid title"
    case invalidWindow = "[USAGE] invalid window"

    public var exitCode: Int32 { rawValue.hasPrefix("[USAGE]") ? 64 : 1 }
    /// The line to print, without its line break. The fixed texts need no escaping.
    public var line: String { "{\"error\":\"\(rawValue)\"}" }
}

// MARK: - arguments

public enum Request: Equatable {
    case check, status, chats
    case open(title: String)
    case read(title: String, window: String)
    case close(title: String, window: String)

    /// `arguments` are the ones after the program name.
    public init(_ arguments: [String]) throws {
        let action = arguments.first ?? ""
        let names: [String]
        switch action {
        case "check", "status", "chats": names = []
        case "open": names = ["--title="]
        case "read", "close": names = ["--title=", "--window="]
        default: throw Refusal.unknownAction
        }
        var values: [String: String] = [:]
        for argument in arguments.dropFirst() {
            // By bytes: as characters, a title that starts with a combining mark would
            // merge with the equals sign.
            guard let name = names.first(where: { argument.utf8.starts(with: $0.utf8) }) else {
                throw Refusal.unknownArgument
            }
            guard values[name] == nil else { throw Refusal.repeatedArgument }
            values[name] = String(decoding: argument.utf8.dropFirst(name.utf8.count), as: UTF8.self)
        }
        guard values.count == names.count else { throw Refusal.missingArgument }
        let title = values["--title="] ?? ""
        let window = values["--window="] ?? ""
        if names.contains("--title="), !isTitle(title) { throw Refusal.invalidTitle }
        if names.contains("--window="), !isWindow(window) { throw Refusal.invalidWindow }
        switch action {
        case "check": self = .check
        case "status": self = .status
        case "chats": self = .chats
        case "open": self = .open(title: title)
        case "read": self = .read(title: title, window: window)
        default: self = .close(title: title, window: window)
        }
    }
}

func isTitle(_ value: String) -> Bool {
    value.utf8.count <= 256
        && !value.unicodeScalars.allSatisfy(\.properties.isWhitespace)
        && !value.unicodeScalars.contains { $0.properties.generalCategory == .control }
}

func isWindow(_ value: String) -> Bool {
    (1...128).contains(value.utf8.count)
        && value.unicodeScalars.allSatisfy {
            ("A"..."Z").contains($0) || ("a"..."z").contains($0) || ("0"..."9").contains($0)
                || "._-".unicodeScalars.contains($0)
        }
}

// MARK: - window and scan identity

/// What a `window_id` stands for. A later call builds this again from what it sees and
/// compares the tokens.
public struct WindowIdentity {
    public var number: Int
    public var process: Int32
    /// When the KakaoTalk process started, because macOS reuses process numbers.
    public var processStarted: UInt64
    public var title: String
    public var windowTitle: String
    public var openedByHelper: Bool

    public init(
        number: Int, process: Int32, processStarted: UInt64, title: String, windowTitle: String,
        openedByHelper: Bool
    ) {
        self.number = number
        self.process = process
        self.processStarted = processStarted
        self.title = title
        self.windowTitle = windowTitle
        self.openedByHelper = openedByHelper
    }

    /// `<number>.<digest>.<o|a>`: opened by this helper, or already open before.
    public var token: String {
        let origin = openedByHelper ? "o" : "a"
        // Unambiguous: only the last field can hold a line break.
        let fields = "\(number)\n\(process)\n\(processStarted)\n\(origin)\n\(nfc(title))\n\(nfc(windowTitle))"
        let digest = SHA256.hash(data: Data(fields.utf8)).prefix(16)
            .map { String(format: "%02x", $0) }.joined()
        return "\(number).\(digest).\(origin)"
    }

    /// The window of `token`, if it is still the same one. `seen` gives what is there now under
    /// a window number, or nil when there is no such window. Its `openedByHelper` is not used:
    /// only the token knows that.
    public static func of(_ token: String, seen: (Int) throws -> WindowIdentity?) throws -> WindowIdentity {
        guard let parts = parts(of: token) else { throw Refusal.windowChanged }
        guard var now = try seen(parts.number) else { throw Refusal.windowGone }
        now.openedByHelper = parts.openedByHelper
        guard now.token == token else { throw Refusal.windowChanged }
        return now
    }

    /// The parts of a token that are not in its digest alone. They prove nothing before the
    /// whole token was compared. nil: this helper did not make the token.
    static func parts(of token: String) -> (number: Int, openedByHelper: Bool)? {
        let parts = token.split(separator: ".", omittingEmptySubsequences: false)
        guard parts.count == 3, let number = Int(parts[0]), ["o", "a"].contains(parts[2]) else {
            return nil
        }
        return (number, parts[2] == "o")
    }
}

/// Microseconds since the Mac started, sleep included.
public func nextScanID() -> UInt64 { clock_gettime_nsec_np(CLOCK_MONOTONIC_RAW) / 1000 }

// MARK: - answers

/// A yes, a no or `null` for not known. A plain optional would be left out of the JSON.
struct Known: Encodable {
    let value: Bool?

    func encode(to encoder: Encoder) throws {
        var container = encoder.singleValueContainer()
        if let value { try container.encode(value) } else { try container.encodeNil() }
    }
}

struct Answer<Result: Encodable>: Encodable {
    let `protocol` = "agent-kakao-reader/v1"
    let action: String
    let result: Result
}

func json(_ value: some Encodable) throws -> String {
    let encoder = JSONEncoder()
    encoder.keyEncodingStrategy = .convertToSnakeCase
    encoder.outputFormatting = [.sortedKeys, .withoutEscapingSlashes]
    return String(decoding: try encoder.encode(value), as: UTF8.self)
}

/// UTC with milliseconds, rounded down: a time in the future ends the consumer's cycle.
func timestamp(_ date: Date) -> String {
    let formatter = ISO8601DateFormatter()
    formatter.formatOptions = [.withInternetDateTime, .withFractionalSeconds]
    return formatter.string(
        from: Date(timeIntervalSince1970: (date.timeIntervalSince1970 * 1000).rounded(.down) / 1000))
}

// Each of these returns the line to print, without its line break.

public func checkLine(version: String, accessibility: Bool) throws -> String {
    struct Result: Encodable { let version: String, accessibility: Bool }
    return try json(
        Answer(action: "check", result: Result(version: version, accessibility: accessibility)))
}

/// `locked` is always null in v1: no reliable signal is known.
public func statusLine(running: Bool, protectedDialog: Bool?) throws -> String {
    struct Result: Encodable { let running: Bool, locked: Known, protectedDialog: Known }
    return try json(
        Answer(
            action: "status",
            result: Result(
                running: running, locked: Known(value: nil),
                protectedDialog: Known(value: protectedDialog))))
}

/// `rows` are the chat list from its top, without KakaoTalk's room-kind labels. A title that
/// `open` would not take as an argument is left out, and the list is then not complete.
public func chatsLine(rows: [RowRead], reachedEnd: Bool, fetchedAt: Date) throws -> String {
    struct Row: Encodable { let index: Int, title: String }
    struct Result: Encodable { let fetchedAt: String, complete: Bool, rows: [Row] }
    var complete = reachedEnd && rows.count <= 200
    var listed: [Row] = []
    for (index, row) in rows.enumerated() {
        if let title = row.title, isTitle(title), listed.count < 200 {
            listed.append(Row(index: index, title: title))
        } else {
            complete = false
        }
    }
    return try json(
        Answer(
            action: "chats",
            result: Result(fetchedAt: timestamp(fetchedAt), complete: complete, rows: listed)))
}

public func openLine(windowID: String) throws -> String {
    struct Result: Encodable { let windowId: String }
    return try json(Answer(action: "open", result: Result(windowId: windowID)))
}

public func closeLine(windowID: String, scanID: UInt64, closed: Bool) throws -> String {
    struct Result: Encodable { let windowId: String, scanId: UInt64, closed: Bool }
    return try json(
        Answer(action: "close", result: Result(windowId: windowID, scanId: scanID, closed: closed)))
}

// MARK: - dump

public struct Frame: Codable, Equatable {
    public let x: Double, y: Double, w: Double, h: Double

    /// nil when the frame counts as not known: no width, no height or not a number.
    public init?(x: Double, y: Double, w: Double, h: Double) {
        guard [x, y, w, h].allSatisfy(\.isFinite), w > 0, h > 0 else { return nil }
        (self.x, self.y, self.w, self.h) = (x, y, w, h)
    }

    public init(from decoder: Decoder) throws {
        let fields = try decoder.container(keyedBy: CodingKeys.self)
        func field(_ key: CodingKeys) throws -> Double { try fields.decode(Double.self, forKey: key) }
        guard let frame = Frame(x: try field(.x), y: try field(.y), w: try field(.w), h: try field(.h))
        else {
            throw DecodingError.dataCorrupted(
                .init(codingPath: decoder.codingPath, debugDescription: "a frame without a size"))
        }
        self = frame
    }
}

/// One element as KakaoTalk exposes it. A field that is not known is left out of the JSON,
/// except the role, which is then empty.
public struct Item: Codable, Equatable {
    public var role: String
    public var frame: Frame?
    public var value: String?
    public var title: String?
    public var description: String?
    public var help: String?

    public init(
        role: String?, frame: Frame?, value: String? = nil, title: String? = nil,
        description: String? = nil, help: String? = nil
    ) {
        // An empty text says no more than a missing one.
        func shown(_ text: String?) -> String? { text?.isEmpty == false ? text : nil }
        self.role = role ?? ""
        self.frame = frame
        self.value = shown(value)
        self.title = shown(title)
        self.description = shown(description)
        self.help = shown(help)
    }

    var hasText: Bool {
        [value, title, description].contains {
            $0?.unicodeScalars.contains { !$0.properties.isWhitespace } ?? false
        }
    }
}

public struct Node {
    public var item: Item
    public var children: [Node]

    public init(_ item: Item, children: [Node] = []) {
        self.item = item
        self.children = children
    }

    /// The element and everything in it in reading order, without the containers.
    var items: [Item] {
        (["AXRow", "AXCell"].contains(item.role) ? [] : [item]) + children.flatMap(\.items)
    }
}

public struct Row: Codable, Equatable {
    public var index: Int
    public var frame: Frame?
    public var items: [Item]

    public init(index: Int, frame: Frame?, contents: [Node]) {
        self.index = index
        self.frame = frame
        items = contents.flatMap(\.items)
    }
}

/// Whether KakaoTalk had drawn the rows. Every row and item needs a frame, every item a
/// role, and every row contents, except a last one that fills the message area. A row in
/// view also needs a text, and none of its text areas may be blank: a row that is not drawn
/// yet can already show its sender and time.
func isReady(_ rows: [Row], transcript: Frame) -> Bool {
    !rows.isEmpty
        && rows.enumerated().allSatisfy { at, row in
            guard let frame = row.frame else { return false }
            if row.items.isEmpty { return at == rows.count - 1 && frame == transcript }
            guard row.items.allSatisfy({ !$0.role.isEmpty && $0.frame != nil }) else { return false }
            return !inViewport(
                rowY: frame.y, rowH: frame.h, viewportY: transcript.y, viewportH: transcript.h)
                || row.items.contains(where: \.hasText)
                    && row.items.allSatisfy { $0.role != "AXTextArea" || $0.hasText }
        }
}

/// The dump and the line around it. `disturbed`: an element disappeared or could not be read
/// during the capture. A dump over 1 MiB is refused and never cut.
public func readLine(
    title: String, windowID: String, scanID: UInt64, fetchedAt: Date, transcript: Frame,
    rows: [Row], disturbed: Bool
) throws -> String {
    struct Dump: Encodable {
        let chat: String, windowId: String, scanId: UInt64, fetchedAt: String, ready: Bool
        let firstMinuteComplete = Known(value: nil)
        let transcript: Frame, rows: [Row]
    }
    struct Result: Encodable { let windowId: String, scanId: UInt64, dump: String }
    let dump = try json(
        Dump(
            chat: title, windowId: windowID, scanId: scanID, fetchedAt: timestamp(fetchedAt),
            ready: !disturbed && isReady(rows, transcript: transcript), transcript: transcript,
            rows: rows))
    guard dump.utf8.count <= 1024 * 1024 else { throw Refusal.dumpTooLarge }
    return try json(
        Answer(action: "read", result: Result(windowId: windowID, scanId: scanID, dump: dump)))
}

// MARK: - the chat list

/// The title that a row shows, or nil when it is not certain. KakaoTalk puts the kind of some rooms
/// before the title, in the value only (see `valueHasLabel`). `characters` is how many are shown, and
/// `shown` reads them. The driver keeps the whole value when it cannot tell. Here that would hide a
/// second room of the same title.
public func shownTitle(_ value: String, characters: Int?, shown: () -> String?) -> String? {
    guard let characters, characters > 0 else { return value.contains(", ") ? nil : value }
    if characters == value.utf16.count { return value }
    guard let shown = shown(), shown.utf16.count == characters, value.hasSuffix(", " + shown) else {
        return nil
    }
    return shown
}

/// Whether a text is as a whole a count or a date as the chat list shows it, so that it could be
/// the member count or the date of a row without a title. The driver's `looksLikeTimestampOrDate`
/// also takes titles such as `Marketing 2`. It can go on to the next text. Here a title that is not
/// known stops the whole list.
public func isCountOrDate(_ text: String) -> Bool {
    let hour = "(?:[01]?[0-9]|2[0-3])", hour12 = "(?:0?[0-9]|1[0-2])", minute = "[0-5][0-9]"
    let month = "(?:0?[1-9]|1[0-2])", day = "(?:0?[1-9]|[12][0-9]|3[01])", year = "(?:[0-9]{2}|[0-9]{4})"
    let marker = "(?:am|pm|오전|오후)"
    let clock = "\(hour):\(minute)|\(marker)\\s*\(hour12):\(minute)|\(hour12):\(minute)\\s*\(marker)"
    let dayName = "today|yesterday|(?:mon|tues|wednes|thurs|fri|satur|sun)day|오늘|어제|[월화수목금토일]요일"
    let monthName =
        "(?:jan(?:uary)?|feb(?:ruary)?|mar(?:ch)?|apr(?:il)?|may|june?|july?|aug(?:ust)?"
        + "|sept?(?:ember)?|oct(?:ober)?|nov(?:ember)?|dec(?:ember)?)\\.?"
    let date =
        "\(monthName)\\s+\(day)(?:,\\s*[0-9]{4})?|(?:\(year)년\\s*)?\(month)월\\s*\(day)일"
        + "|\(year)([-./])\\s*\(month)\\1\\s*\(day)\\.?"
        + "|(?:\(month)([-./])\\s*\(day)|\(day)([-./])\\s*\(month))(?:\\2|\\3)\\s*\(year)\\.?"
    return text.precomposedStringWithCanonicalMapping.range(
        of: "^\\s*(?:[0-9]+|\(clock)|\(dayName)|\(date))\\s*$",
        options: [.regularExpression, .caseInsensitive]) != nil
}

/// KakaoTalk answers for these with attributes of their own. Nothing in them is a text to read.
public let opaqueRoles: Set = ["AXButton", "AXLink", "AXImage"]

/// One element inside a row of the chat list.
public struct RowPart<E> {
    let role: String, value: String?, otherLabels: [String], characters: Int?, children: [E]
    let shown: () -> String?

    public init(
        role: String, value: String?, otherLabels: [String] = [], characters: Int?, children: [E],
        shown: @escaping () -> String?
    ) {
        (self.role, self.value, self.otherLabels) = (role, value, otherLabels)
        (self.characters, self.children, self.shown) = (characters, children, shown)
    }
}

/// The title of a row, from the elements in it. It is the first text of the row. When that one is
/// not certain to be a title, no later one is taken: a member count, a date or a badge such as
/// `300+` follows. `part` is nil for an element that could not be read.
public func rowTitle<E>(_ elements: [E], part: (E) -> RowPart<E>?) -> RowRead {
    /// nil if there is no text.
    func first(_ elements: [E], depth: Int) -> RowRead? {
        // What is left out can be the title.
        if depth > 4 { return elements.isEmpty ? nil : .unreadable }
        for element in elements {
            guard let part = part(element) else { return .unreadable }
            if part.role == "AXStaticText" {
                let blank = { (text: String) in text.allSatisfy(\.isWhitespace) }
                // The room-kind label is in the value only.
                let title =
                    if let value = part.value, !blank(value) {
                        shownTitle(value, characters: part.characters, shown: part.shown)
                    } else {
                        part.otherLabels.first { !blank($0) }
                    }
                guard let title, !blank(title), !isCountOrDate(title) else { return .unreadable }
                return .title(normalizedTitle(title))
            }
            if opaqueRoles.contains(part.role) { continue }
            if let read = first(part.children, depth: depth + 1) { return read }
        }
        return nil
    }
    return first(elements, depth: 1) ?? .unreadable
}

/// The rows among the children of a list, or nil when the role of one is not known. It could be a
/// row, and a list that lacks one is not the whole list.
public func rowsAmong<E>(_ children: [E], role: (E) -> String?) -> [E]? {
    let roles = children.map(role)
    return roles.contains(nil) ? nil : zip(children, roles).filter { $1 == "AXRow" }.map(\.0)
}

/// Whether the chat window can be in a search. KakaoTalk has the field only then, also while it
/// is empty, as a child of the window or one level deeper. Looking further would visit every row.
public func mayBeSearching<E>(
    _ window: E, children: (E) -> [E]?, role: (E) -> String?, depth: Int = 0
) -> Bool {
    guard let inner = children(window) else { return true }
    return inner.contains { child in
        guard let found = role(child) else { return true }
        return found == "AXTextField"
            || depth < 1 && mayBeSearching(child, children: children, role: role, depth: depth + 1)
    }
}
