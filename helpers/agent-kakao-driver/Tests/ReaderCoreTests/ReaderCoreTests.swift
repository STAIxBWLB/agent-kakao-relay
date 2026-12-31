// Invented titles and messages only.
import DriverCore
import Foundation
import Testing

@testable import ReaderCore

struct Sample: Decodable {
    let name: String, args: [String], exit: Int32, stdout: String
}

func samples() throws -> [Sample] {
    struct File: Decodable { let cases: [Sample] }
    let file = URL(fileURLWithPath: #filePath).deletingLastPathComponent()
        .appendingPathComponent("../Fixtures/reader-v1/cases.json")
    return try JSONDecoder().decode(File.self, from: Data(contentsOf: file)).cases
}

func object(_ text: String) throws -> NSDictionary {
    try #require(JSONSerialization.jsonObject(with: Data(text.utf8)) as? NSDictionary)
}

func refusal(_ arguments: [String]) -> Refusal? {
    do {
        _ = try Request(arguments)
        return nil
    } catch { return error as? Refusal }
}

let token = "7.0011.o"
let area = Frame(x: 0, y: 0, w: 400, h: 640)!
let date = Date(timeIntervalSince1970: 1_768_013_101)

func message(_ index: Int, _ text: String?, y: Double = 0) -> Row {
    let frame = Frame(x: 0, y: y, w: 400, h: 60)
    return Row(
        index: index, frame: frame,
        contents: [
            Node(Item(role: "AXStaticText", frame: frame, value: "Reed")),
            Node(Item(role: "AXTextArea", frame: frame, value: text)),
        ])
}

@Test func argumentsAreAcceptedOrRefusedAsInTheSamples() throws {
    for sample in try samples() {
        let refused = refusal(sample.args)
        #expect(refused?.exitCode ?? 0 == (sample.exit == 64 ? 64 : 0), "\(sample.name)")
        if let refused {
            #expect(try object(refused.line) == object(sample.stdout), "\(sample.name)")
        }
    }
}

@Test func everyRefusalHasASampleAndEverySampleARefusal() throws {
    let known = Set(try samples().filter { $0.exit != 0 }.map { "\($0.exit) \($0.stdout)" })
    #expect(known == Set(Refusal.allCases.map { "\($0.exitCode) \($0.line)\n" }))
}

@Test func argumentLimitsAreExact() throws {
    let longest = String(repeating: "a", count: 256)
    #expect(try Request(["open", "--title=" + longest]) == .open(title: longest))
    #expect(refusal(["open", "--title=a" + longest]) == .invalidTitle)
    for title in ["", "\u{3000}", "a\nb", "a\u{7f}", "a\u{85}"] {
        #expect(refusal(["open", "--title=" + title]) == .invalidTitle)
    }
    for window in ["", String(repeating: "a", count: 129), "é", "a/b"] {
        #expect(refusal(["close", "--title=a", "--window=" + window]) == .invalidWindow)
    }
    #expect(refusal([]) == .unknownAction)
    #expect(refusal(["check", "--title=a"]) == .unknownArgument)
    #expect(refusal(["open", "a"]) == .unknownArgument)
    // The order is free, and the bytes of a title stay as they came.
    let mark = "\u{301}=--window=b"
    guard case .read(let title, let window) = try Request(["read", "--window=w", "--title=" + mark])
    else { throw Refusal.unknownAction }
    #expect(Array(title.utf8) == Array(mark.utf8) && window == "w")
}

@Test func aTokenFitsOnlyTheSameWindowProcessTitleAndOrigin() throws {
    let opened = WindowIdentity(
        number: 7, process: 42, processStarted: 1_000, title: "Caf\u{e9}", windowTitle: "Reed",
        openedByHelper: true)
    #expect(isWindow(opened.token))
    #expect(!opened.token.contains("Reed"))
    var same = opened
    same.title = "Cafe\u{301}"
    #expect(same.token == opened.token)
    let changes: [(inout WindowIdentity) -> Void] = [
        { $0.number = 8 }, { $0.process = 43 }, { $0.processStarted = 1_001 },
        { $0.title = "Garden" }, { $0.windowTitle = "Reed 2" }, { $0.openedByHelper = false },
    ]
    for change in changes {
        var other = opened
        change(&other)
        #expect(other.token != opened.token)
        // Nor does a token whose ends were swapped with those of the other.
        let digest = opened.token.split(separator: ".")[1]
        let forged = "\(other.number).\(digest).\(other.openedByHelper ? "o" : "a")"
        #expect(throws: Refusal.windowChanged) { try WindowIdentity.of(forged) { _ in other } }
        // Only the number and the origin stand outside the digest; for the others it is the real one.
        if forged != opened.token {
            #expect(throws: Refusal.windowChanged) { try WindowIdentity.of(forged) { _ in opened } }
        }
        // Who opened it comes from the token, so that one change does not count here.
        if other.openedByHelper {
            #expect(throws: Refusal.windowChanged) { try WindowIdentity.of(opened.token) { _ in other } }
        }
    }
    for byHelper in [true, false] {
        var made = opened
        made.openedByHelper = byHelper
        let found = try WindowIdentity.of(made.token) { number in
            #expect(number == 7)
            return opened
        }
        #expect(found.openedByHelper == byHelper)
    }
    #expect(throws: Refusal.windowGone) { try WindowIdentity.of(opened.token) { _ in nil } }
    #expect(throws: Refusal.windowChanged) { try WindowIdentity.of("k1.4f2a.7.o") { _ in opened } }
    #expect(WindowIdentity.parts(of: opened.token)! == (7, true))
    #expect(WindowIdentity.parts(of: "7.00.a")! == (7, false))
    for foreign in ["", "7", "x.00.o", "7.00.b", "7.00.o.o", "k1.4f2a.7.o"] {
        #expect(WindowIdentity.parts(of: foreign) == nil)
    }
}

@Test func scanNumbersRiseWithinTheirRange() {
    let first = nextScanID()
    usleep(10)
    let second = nextScanID()
    #expect(first > 0 && second > first && second < 1 << 53)
}

@Test func shortAnswersAreThoseOfTheSamples() throws {
    let all = try samples()
    func expect(_ name: String, _ line: String) throws {
        let sample = try #require(all.first { $0.name == name })
        #expect(try object(line) == object(sample.stdout), "\(name)")
        #expect(!line.contains("\n"))
    }
    try expect("check", checkLine(version: "1.0.0", accessibility: true))
    try expect("missing-permission", checkLine(version: "1.0.0", accessibility: false))
    try expect("status", statusLine(running: true, protectedDialog: nil))
    try expect("not-running", statusLine(running: false, protectedDialog: nil))
    try expect(
        "chats",
        chatsLine(
            rows: [.title("Fixture A"), .title("Fixture B")], reachedEnd: true,
            fetchedAt: date.addingTimeInterval(-1)))
    try expect("open", openLine(windowID: "k1.4f2a.7.o"))
    try expect("close", closeLine(windowID: "k1.4f2a.7.o", scanID: 1002, closed: true))
    try expect("close-user-window", closeLine(windowID: "k1.4f2a.7.a", scanID: 1003, closed: false))
    #expect(try statusLine(running: true, protectedDialog: true).contains("\"protected_dialog\":true"))
}

@Test func chatsListsOnlyWhatOpenTakes() throws {
    func result(_ rows: [RowRead], reachedEnd: Bool = true) throws -> (Bool, [Int]) {
        let line = try chatsLine(rows: rows, reachedEnd: reachedEnd, fetchedAt: date)
        #expect(line.utf8.count < 256 * 1024)
        let result = try #require(object(line)["result"] as? NSDictionary)
        let listed = try #require(result["rows"] as? [NSDictionary])
        return (result["complete"] as! Bool, listed.map { $0["index"] as! Int })
    }
    #expect(try result([.title("Reed"), .untitled, .title("Reed")]) == (false, [0, 2]))
    #expect(try result([.title("Reed")], reachedEnd: false) == (false, [0]))
    #expect(try result([.unreadable, .title("Reed")]) == (false, [1]))
    #expect(try result([.title("a\nb"), .title("Reed")]) == (false, [1]))
    let worst = RowRead.title(String(repeating: "\"", count: 256))
    #expect(try result(Array(repeating: worst, count: 200)) == (true, Array(0..<200)))
    #expect(try result(Array(repeating: worst, count: 201)) == (false, Array(0..<200)))
    #expect(try result(Array(repeating: worst, count: 200) + [.untitled]) == (false, Array(0..<200)))
}

/// Builds each sample dump again from its rows. Where the sample shows a consumer that must
/// not trust `ready`, this helper has to say false.
@Test func dumpsAreThoseOfTheSamples() throws {
    struct Capture: Decodable { let fetchedAt: String, scanId: UInt64, transcript: Frame, rows: [Row] }
    let untrue: Set = ["ready-without-frame", "ready-without-items", "no-rows", "blank-message"]
    // These answers break the agreement on purpose.
    let broken = ["changed-", "unknown-field-"]
    let formatter = ISO8601DateFormatter()
    formatter.formatOptions = [.withInternetDateTime, .withFractionalSeconds]
    let decoder = JSONDecoder()
    decoder.keyDecodingStrategy = .convertFromSnakeCase
    var built = 0
    for sample in try samples() where sample.exit == 0 {
        guard case .read(let title, let window) = try Request(sample.args),
            !broken.contains(where: sample.name.hasPrefix)
        else { continue }
        let answer = try object(sample.stdout).mutableCopy() as! NSMutableDictionary
        let result = (answer["result"] as! NSDictionary).mutableCopy() as! NSMutableDictionary
        let text = result["dump"] as! String
        let capture = try decoder.decode(Capture.self, from: Data(text.utf8))
        let line = try readLine(
            title: title, windowID: window, scanID: capture.scanId,
            fetchedAt: #require(formatter.date(from: capture.fetchedAt)),
            transcript: capture.transcript, rows: capture.rows, disturbed: false)
        let made = try object(line).mutableCopy() as! NSMutableDictionary
        let madeResult = (made["result"] as! NSDictionary).mutableCopy() as! NSMutableDictionary
        let dump = try object(text).mutableCopy() as! NSMutableDictionary
        if untrue.contains(sample.name) { dump["ready"] = false }
        #expect(try object(madeResult["dump"] as! String) == dump, "\(sample.name)")
        // The rest of the line, without the dump, whose order of fields is free.
        for pair in [(made, madeResult), (answer, result)] {
            pair.1["dump"] = nil
            pair.0["result"] = pair.1
        }
        #expect(made == answer, "\(sample.name)")
        built += 1
    }
    #expect(built > untrue.count)
}

@Test func readyNeedsDrawnRows() {
    let last = Row(index: 9, frame: area, contents: [])
    #expect(isReady([message(1, "Seeds"), message(2, "Soil", y: 60), last], transcript: area))
    #expect(!isReady([message(1, " \n"), last], transcript: area))
    #expect(!isReady([message(1, nil), last], transcript: area))
    // Out of view a blank text says nothing, but a missing frame or role still does.
    #expect(isReady([message(1, nil, y: -60), last], transcript: area))
    var gone = message(1, "Seeds", y: -60)
    gone.items[0].role = ""
    #expect(!isReady([gone, last], transcript: area))
    gone = message(1, "Seeds", y: -60)
    gone.items[0].frame = nil
    #expect(!isReady([gone, last], transcript: area))
    #expect(!isReady([last, message(10, "Seeds")], transcript: area))
    #expect(!isReady([], transcript: area))
    // A photo has no text area. Its labels are enough.
    let photo = Row(index: 1, frame: area, contents: [Node(Item(role: "AXImage", frame: area, description: "Photo"))])
    #expect(isReady([photo], transcript: area))
    #expect(Frame(x: 0, y: 0, w: 0, h: 5) == nil)
    #expect(Frame(x: .nan, y: 0, w: 5, h: 5) == nil)
    #expect(throws: DecodingError.self) {
        try JSONDecoder().decode(Frame.self, from: Data(#"{"x":0,"y":0,"w":0,"h":5}"#.utf8))
    }
}

@Test func emptyTextsAreLeftOut() {
    let item = Item(role: "AXTextArea", frame: area, value: "", title: "", description: " ", help: "")
    #expect(item == Item(role: "AXTextArea", frame: area, description: " "))
}

@Test func containersAreLeftOutAndTheirContentsKept() {
    let leaf = Node(Item(role: "AXStaticText", frame: area, value: "Reed"))
    let group = Node(Item(role: "AXGroup", frame: area), children: [leaf])
    let cell = Node(Item(role: "AXCell", frame: area), children: [leaf, group])
    let row = Row(index: 0, frame: area, contents: [Node(Item(role: "AXRow", frame: area), children: [cell]), leaf])
    #expect(row.items.map(\.role) == ["AXStaticText", "AXGroup", "AXStaticText", "AXStaticText"])
}

@Test func aReadOverTheLimitIsRefusedAndTheLargestOneFitsItsLine() throws {
    func line(_ count: Int, of text: String = "a", disturbed: Bool = false) throws -> String {
        try readLine(
            title: "Reed", windowID: token, scanID: 1, fetchedAt: date, transcript: area,
            rows: [message(1, String(repeating: text, count: count))], disturbed: disturbed)
    }
    func size(_ line: String) throws -> Int {
        ((try object(line)["result"] as! NSDictionary)["dump"] as! String).utf8.count
    }
    let limit = 1024 * 1024
    let room = limit - (try size(line(1))) + 1
    #expect(try size(line(room)) == limit)
    #expect(throws: Refusal.dumpTooLarge) { try line(room + 1) }
    // Every quote takes two bytes in the dump and four in the line.
    #expect(try line(room / 2, of: "\"").utf8.count <= 2 * limit + 4096)
    #expect(try line(1).contains("\\\"ready\\\":true"))
    #expect(try line(1, disturbed: true).contains("\\\"ready\\\":false"))
}

@Test func timesAreNeverRoundedUp() {
    #expect(timestamp(date) == "2026-01-10T02:45:01.000Z")
    #expect(timestamp(date.addingTimeInterval(0.9999)) == "2026-01-10T02:45:01.999Z")
}

@Test func aListWithAnUnknownChildIsNotTheWholeList() {
    let roles = [1: "AXRow", 2: "AXColumn", 3: "AXRow"]
    #expect(rowsAmong([1, 2, 3]) { roles[$0] } == [1, 3])
    #expect(rowsAmong([1, 4, 3]) { roles[$0] } == nil)
    #expect(rowsAmong([Int]()) { roles[$0] } == [])
}

@Test func aRowTitleIsOnlyWhatTheRowShows() {
    let value = "Team Chat, Garden Club"
    #expect(shownTitle(value, characters: 11) { "Garden Club" } == "Garden Club")
    // Shown as a whole, so the label is part of the title. The text is not asked for.
    #expect(shownTitle(value, characters: value.utf16.count) { nil } == value)
    #expect(shownTitle("Garden Club", characters: nil) { nil } == "Garden Club")
    #expect(shownTitle("Team Chat, Marketing 2", characters: 11) { "Marketing 2" } == "Marketing 2")
    // Not known: no text, one of another length or that is not the ending, and no number or one
    // that is too large.
    #expect(shownTitle(value, characters: 11) { nil } == nil)
    #expect(shownTitle(value, characters: 11) { "Club" } == nil)
    #expect(shownTitle(value, characters: 11) { "Garden Clan" } == nil)
    #expect(shownTitle(value, characters: 4) { "Club" } == nil)
    #expect(shownTitle(value, characters: 4) { "Garden Club" } == nil)
    #expect(shownTitle(value, characters: nil) { "Garden Club" } == nil)
    #expect(shownTitle(value, characters: 0) { "" } == nil)
    #expect(shownTitle(value, characters: value.utf16.count + 1) { value } == nil)
}

@Test func onlyAWholeCountOrDateIsNotATitle() {
    for label in [
        "2026", " 71 ", "Yesterday", "어제", "monday", "월요일", "9:15 AM", "9:15\u{202f}pm", "오후 3:22", "15:22",
        "Sep 16", "sept. 6", "March 2", "May 5, 2026", "9월 16일", "2026년 9월 16일", "2026-09-16", "2026. 9. 16.",
        "9/16/26", "16/9/2026", "16.9.26.", "26-1-31", "0:00", "23:59", "12:59 AM", "Dec 31", "12월 31일",
        "9월 16일".decomposedStringWithCanonicalMapping,
    ] { #expect(isCountOrDate(label), "\(label)") }
    // The labels that the driver's tests and the relay's time reader know, on both sides of a time.
    for label in ["2026-08-14", "2026.08.14", "Aug 14", "오늘", "Monday", "Yesterday", "8월 14일", "23:59"] {
        #expect(looksLikeTimestampOrDate(label) && isCountOrDate(label), "\(label)")
    }
    for marker in ["AM", "PM", "am", "pm", "오전", "오후", "오후".decomposedStringWithCanonicalMapping] {
        for hour in 0...12 {
            for space in [" ", "", "\u{202f}"] {
                for time in ["\(hour):00", "\(hour):59"] {
                    #expect(isCountOrDate(marker + space + time), "\(marker)\(space)\(time)")
                    #expect(isCountOrDate(time + space + marker), "\(time)\(space)\(marker)")
                }
            }
        }
    }
    for title in [
        "Marketing 2", "Marketing 2026", "Junior 3", "1팀 월간 일정", "9월 16일 모임", "Sep 16 trip", "Team 3:4",
        "3:4", "Book club 9:15", "2026 class", "Monday club", "월요일 모임", "v 1.2.3", "1.2-3", "300+", "March",
        "Mayor 5", "Friday 5", "", "2.0.0", "2.1.1", "25:61", "24:00", "9:60", "13:05 PM", "오후 13:05", "13:05 오후", "1:59 오후 모임",
        "2026/14/5", "2026. 0. 9.", "2026/6/32", "13/13/26", "9/0/26", "9/16-26", "123.4.5", "Sep 0",
        "Sep 32", "0월 1일", "13월 1일", "9월 32일", "202년 9월 16일",
    ] { #expect(!isCountOrDate(title), "\(title)") }
}

@Test func theTitleOfARowIsItsFirstTextOrNotKnown() {
    // The shape of a captured row: the title, the members, the date, the preview and the badge.
    func text(
        _ value: String?, characters: Int? = nil, shown: @escaping () -> String? = { nil }
    ) -> RowPart<Int> {
        RowPart(role: "AXStaticText", value: value, characters: characters, children: [], shown: shown)
    }
    func other(_ role: String, _ children: [Int] = []) -> RowPart<Int> {
        RowPart(role: role, value: nil, characters: nil, children: children) { nil }
    }
    func read(_ title: RowPart<Int>?, badge: String = "300+") -> RowRead {
        let parts: [Int: RowPart<Int>?] = [
            0: other("AXCell", [1, 2, 3, 4, 5, 6]), 1: other("AXButton", [9]), 2: title, 3: text("10"),
            4: text("Sep 16"), 5: other("AXTextArea"), 6: text(badge), 9: text("Not a title"),
        ]
        return rowTitle([0]) { parts[$0]! }
    }
    #expect(read(text("Garden  Club ")) == .title("Garden Club"))
    #expect(read(text("Marketing 2")) == .title("Marketing 2"))
    #expect(read(text("2.0.0")) == .title("2.0.0"))
    #expect(read(text("Team Chat, 25:61", characters: 5) { "25:61" }) == .title("25:61"))
    #expect(read(text("1팀 월간 일정")) == .title("1팀 월간 일정"))
    #expect(read(text("Team Chat, 2026", characters: 4) { "2026" }) == .unreadable)
    #expect(read(text("1:59 오후")) == .unreadable)
    #expect(read(text("Team Chat, 1:59 오후", characters: 7) { "1:59 오후" }) == .unreadable)
    #expect(read(text("Team Chat,  ", characters: 1) { " " }) == .unreadable)
    // With and without a later text that reads as a title.
    for badge in ["300+", "71"] {
        for title in ["2026", "300", "Sep 16", " ", nil] {
            #expect(read(text(title), badge: badge) == .unreadable, "\(title ?? "nil"), \(badge)")
        }
        #expect(read(text("Team Chat, 2026", characters: 4), badge: badge) == .unreadable)
        #expect(read(nil, badge: badge) == .unreadable)
    }
    // An element that could not be read, or one that is nested deeper than the walk goes, before a
    // text that reads as a title.
    #expect(rowTitle([1, 2]) { $0 == 1 ? nil : text("300+") } == .unreadable)
    #expect(rowTitle([1, 2]) { $0 == 1 ? other("AXGroup", [1]) : text("300+") } == .unreadable)
    // No text at all.
    #expect(rowTitle([0]) { _ in other("AXImage") } == .unreadable)
    #expect(rowTitle([Int]()) { _ in nil } == .unreadable)
    let described = RowPart<Int>(
        role: "AXStaticText", value: "", otherLabels: ["", "Garden Club"], characters: 0, children: []
    ) { nil }
    #expect(rowTitle([0]) { _ in described } == .title("Garden Club"))
}

@Test func aSearchIsRuledOutOnlyByACompleteLook() {
    // Window 0 with 1 and 2 in it, 3 in 2 and 4 in 3.
    func searching(_ field: Int?, unread: Int? = nil, noRole: Int? = nil) -> Bool {
        let children = [0: [1, 2], 2: [3], 3: [4]]
        return mayBeSearching(
            0, children: { $0 == unread ? nil : children[$0] ?? [] },
            role: { $0 == noRole ? nil : $0 == field ? "AXTextField" : "AXGroup" })
    }
    #expect(!searching(nil))
    for level in 1...3 {
        #expect(searching(level))
        #expect(searching(nil, noRole: level))
    }
    for level in 0...2 { #expect(searching(nil, unread: level)) }
    // Not so deep: every row would be visited.
    #expect(!searching(4))
}

@Test func spacesInATitleCountAsOne() {
    #expect(exactTitleRows([normalizedTitle("Book  club ")], title: "Book club") == [0])
    #expect(exactTitleRows(["Book club"], title: " Book  club") == [0])
}
