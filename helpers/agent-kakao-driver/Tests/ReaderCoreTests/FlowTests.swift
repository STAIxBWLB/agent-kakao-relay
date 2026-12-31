import CoreGraphics
import DriverCore
import Foundation
import Testing

@testable import ReaderCore

/// An invented KakaoTalk. Windows are the numbers from 100, rows the ones below, the list is 99.
/// `did` has everything that was done to it.
final class Fake: Screen {
    var trusted = true, denied = false, running = true, processKnown = true, count = 1, front = true, activates = true, dialog: Bool? = false
    var started: UInt64 = 5
    var windowList: [Int]? = [100], focused: Int? = 100, main: Int? = 100
    var titles = [100: "KakaoTalk"]
    /// Windows that only the window server knows, such as one in another Space.
    var hidden: Set<Int> = [], numbersReadable = true, shownReadable = true
    /// The layers of windows that are not on layer 0, by window number.
    var layers: [Int: Int] = [:]
    var list: Int? = 99, rowTitles: [RowRead] = [.title("Lunch"), .title("Books"), .title("Trip")]
    var order: [Int]?, selected: [Int] = [], listFocus = false, closes = true
    var capture: Capture? = Capture(transcript: area, rows: [message(0, "hello")], disturbed: false)
    /// Frames of windows that are not at their usual place.
    var frames: [Int: CGRect] = [:]
    /// How long one read of the focus or of the selection takes.
    var focusReadTakes = 0.0, selectionReadTakes = 0.0
    var now = 0.0, titleReads = 0, probes = 0, did: [String] = []
    /// What the Return does, and what happens after a title was read or while time passes.
    var onReturn: (Fake) -> Void = { $0.show(101, "Room") }
    var onTitleRead: (Fake) -> Void = { _ in }, onWait: (Fake) -> Void = { _ in }
    var onFocus: (Fake) -> Void = { _ in }, onSelect: (Fake) -> Void = { _ in }
    var onCapture: (Fake) -> Void = { _ in }

    func show(_ window: Int, _ title: String) {
        if windowList?.contains(window) == false { windowList?.append(window) }
        titles[window] = title
        focused = window
    }

    func isTrusted() -> Bool { trusted }
    func isDenied() -> Bool {
        probes += 1
        return denied
    }
    func copies() -> Int { running ? count : 0 }
    func process() -> (id: Int32, started: UInt64)? { running && processKnown ? (7, started) : nil }
    func isFront() -> Bool { front }
    func hasDialog(on window: Int?) -> Bool? { dialog }
    func windows() -> [Int]? { windowList }
    func focusedWindow() -> Int? { focused }
    func mainWindow() -> Int? { main }
    func title(of window: Int) -> String? { titles[window] }
    func frame(of window: Int) -> CGRect? {
        frames[window] ?? CGRect(x: window * 50, y: 0, width: 300, height: 400)
    }
    func shownWindows() -> [(number: Int, layer: Int, frame: CGRect)]? {
        guard shownReadable else { return nil }
        return titles.keys.sorted(by: >).map { ($0 + 1000, layers[$0 + 1000] ?? 0, frame(of: $0)!) }
    }
    func windowLayers() -> [Int: Int]? {
        guard numbersReadable else { return nil }
        let numbers = Set(titles.keys.map { $0 + 1000 }).union(hidden)
        return Dictionary(uniqueKeysWithValues: numbers.map { ($0, layers[$0] ?? 0) })
    }
    func chatList(in main: Int) -> Int? { list }
    func rows(of list: Int) -> [Int]? { order ?? Array(rowTitles.indices) }
    func title(ofRow row: Int) -> RowRead {
        titleReads += 1
        defer { onTitleRead(self) }
        return rowTitles[row]
    }
    func hasFocus(_ list: Int) -> Bool {
        now += focusReadTakes
        return listFocus
    }
    func selectedRows(of list: Int) -> [Int]? {
        now += selectionReadTakes
        return selected
    }
    func messageArea(of window: Int) -> Capture? {
        defer { onCapture(self) }
        return capture
    }

    func activate() {
        did.append("activate")
        if activates { front = true }
    }
    func raise(_ main: Int) {
        did.append("raise \(main)")
        focused = main
    }
    func focus(_ list: Int) {
        did.append("focus")
        listFocus = true
        onFocus(self)
    }
    func select(_ row: Int, in list: Int) {
        did.append("select \(row)")
        selected = [row]
        onSelect(self)
    }
    func pressReturn() {
        did.append("return")
        onReturn(self)
    }
    func pressClose(_ window: Int) {
        did.append("close \(window)")
        guard closes else { return }
        titles[window] = nil
        windowList?.removeAll { $0 == window }
        focused = 100
    }

    func date() -> Date { ReaderCoreTests.date }
    func clock() -> Double { now }
    func wait(_ seconds: Double) {
        now += seconds
        onWait(self)
    }
}

/// The answer of one action, or its refusal. Every call is a new `Flow`, as in the helper.
func run(_ fake: Fake, _ request: Request) -> Result<NSDictionary, Refusal> {
    do {
        return .success(try object(Flow(fake).answer(request, version: "1.0.0")))
    } catch {
        return .failure(error as! Refusal)
    }
}

func fake(_ change: (Fake) -> Void) -> Fake {
    let fake = Fake()
    change(fake)
    return fake
}

func refusal(_ request: Request, _ change: (Fake) -> Void) -> Refusal? {
    guard case .failure(let refusal) = run(fake(change), request) else { return nil }
    return refusal
}

func windowID(_ answer: Result<NSDictionary, Refusal>) throws -> String {
    try #require((answer.get()["result"] as? NSDictionary)?["window_id"] as? String)
}

let lunch = Request.open(title: "Lunch")

@Test func checkAndStatusDoNothingToKakaoTalk() throws {
    for (running, front, trusted) in [(true, true, true), (true, false, true), (false, false, true), (true, true, false)] {
        let fake = fake { ($0.running, $0.front, $0.trusted, $0.dialog) = (running, front, trusted, true) }
        _ = try run(fake, .check).get()
        let result = try #require(try run(fake, .status).get()["result"] as? NSDictionary)
        #expect(result["running"] as? Bool == running)
        // Known only while KakaoTalk is in front and may be read.
        #expect(result["protected_dialog"] as? Bool == (running && front && trusted ? true : nil))
        #expect(fake.did.isEmpty)
    }
}

@Test func aPermissionThatIsMissingForKakaoTalkOnlyIsNotAllowed() throws {
    for change: (Fake) -> Void in [{ $0.denied = true }, { $0.trusted = false }] {
        let fake = fake { $0.dialog = true; change($0) }
        let check = try #require(try run(fake, .check).get()["result"] as? NSDictionary)
        #expect(check["accessibility"] as? Bool == false)
        let status = try #require(try run(fake, .status).get()["result"] as? NSDictionary)
        #expect(status["running"] as? Bool == true)
        #expect(status["protected_dialog"] is NSNull)
        #expect(fake.did.isEmpty)
    }
}

@Test func aPermissionThatGoesAwayIsNamed() throws {
    // Every read fails then, as if another app were in front.
    let lose: (Fake) -> Void = { ($0.denied, $0.front, $0.focused, $0.list) = (true, false, nil, nil) }
    let before = fake { $0.onSelect = lose }
    #expect(throws: Refusal.accessibilityDenied) { try run(before, lunch).get() }
    #expect(!before.did.contains("return"))
    #expect(refusal(.chats) { $0.onTitleRead = lose } == .accessibilityDenied)

    // The window that may be open is more important.
    #expect(refusal(lunch) { $0.onReturn = { $0.show(101, "Room"); lose($0); $0.windowList = nil } } == .windowLeftOpen)

    let fake = Fake()
    let token = try windowID(run(fake, lunch))
    fake.onCapture = lose
    #expect(throws: Refusal.accessibilityDenied) {
        try run(fake, .read(title: "Lunch", window: token)).get()
    }
}

@Test func ofSeveralCopiesNoneIsChosen() throws {
    let fake = Fake()
    let token = try windowID(run(fake, lunch))
    // The first one would refuse. It is not even asked for that, nor is anything known about it.
    (fake.count, fake.did, fake.dialog, fake.denied, fake.probes) = (2, [], true, true, 0)
    fake.processKnown = false
    for trusted in [false, true] {
        fake.trusted = trusted
        for request in [
            Request.chats, lunch, .read(title: "Lunch", window: token), .close(title: "Lunch", window: token),
        ] {
            #expect(throws: Refusal.severalCopies) { try run(fake, request).get() }
        }
    }
    let status = try #require(try run(fake, .status).get()["result"] as? NSDictionary)
    #expect(status["running"] as? Bool == true)
    #expect(status["protected_dialog"] is NSNull)
    let check = try #require(try run(fake, .check).get()["result"] as? NSDictionary)
    #expect(check["accessibility"] as? Bool == true)
    #expect(fake.did.isEmpty)
    #expect(fake.probes == 0)
}

@Test func theChatWindowIsCheckedInOrder() throws {
    // Each change alone is refused. Together with the ones after it, it still comes first.
    let steps: [((Fake) -> Void, Refusal)] = [
        ({ $0.count = 2 }, .severalCopies),
        ({ $0.trusted = false }, .accessibilityDenied),
        ({ $0.denied = true }, .accessibilityDenied),
        ({ $0.processKnown = false }, .appNotRunning),
        ({ ($0.front, $0.activates) = (false, false) }, .otherApp),
        ({ $0.dialog = true }, .dialog),
        ({ $0.main = nil }, .windowNotReady),
        ({ $0.list = nil }, .listUnreadable),
    ]
    for request in [Request.chats, lunch] {
        for (index, step) in steps.enumerated() {
            #expect(refusal(request, step.0) == step.1)
            #expect(refusal(request) { fake in steps[index...].forEach { $0.0(fake) } } == step.1)
        }
        #expect(refusal(request) { $0.dialog = nil } == .dialog)
        #expect(refusal(request) { $0.running = false } == .appNotRunning)
    }
    // `status` cannot tell after a failed read.
    #expect((try run(fake { $0.dialog = nil }, .status).get()["result"] as? NSDictionary)?["protected_dialog"] is NSNull)
    let closed = fake { $0.running = false }
    _ = run(closed, lunch)
    #expect(closed.did.isEmpty)
}

@Test func openNeedsExactlyOneRowInAListThatWasReadToTheEnd() {
    let cases: [([RowRead], Refusal)] = [
        ([.title("Books")], .notFound),
        ([.title("Lunch"), .title("Books"), .title("Lunch")], .ambiguous),
        ([.title("Lunch"), .unreadable], .listUnreadable),
        ([], .listUnreadable),
    ]
    for (rows, expected) in cases {
        let fake = fake { $0.rowTitles = rows }
        guard case .failure(expected) = run(fake, lunch) else {
            Issue.record("\(expected)")
            continue
        }
        #expect(!fake.did.contains("return"))
    }
}

@Test func openDoesItsStepsInOrderAndNothingElse() throws {
    let fake = Fake()
    #expect(try windowID(run(fake, lunch)).hasSuffix(".o"))
    #expect(fake.did == ["activate", "raise 100", "focus", "select 0", "return"])
}

@Test func theListCountsOnlyOnceTwoPassesAreTheSame() throws {
    // After the first pass, the elements of the rows show other rooms.
    let moved = fake {
        $0.onTitleRead = { if $0.titleReads == 3 { $0.rowTitles.swapAt(0, 1) } }
    }
    _ = try run(moved, lunch).get()
    #expect(moved.did.contains("select 1"))

    // The first row moves down past the reader, which then sees only one of the two rooms.
    let hidden = fake {
        $0.rowTitles = [.title("Lunch"), .title("Books"), .title("Lunch")]
        $0.onTitleRead = { if $0.titleReads == 1 { $0.rowTitles.swapAt(0, 1) } }
        $0.rowTitles.swapAt(0, 1)
    }
    #expect(throws: Refusal.ambiguous) { try run(hidden, lunch).get() }

    for request in [Request.chats, lunch] {
        let restless = fake { $0.onTitleRead = { if $0.titleReads % 3 == 0 { $0.rowTitles.swapAt(0, 1) } } }
        #expect(throws: Refusal.listUnreadable) { try run(restless, request).get() }
        #expect(!restless.did.contains("focus"))
    }
}

@Test func aSecondRoomWithTheTitleIsNotMissedWhileRoomsMove() {
    // Two downward passes would both see Books, Books, Lunch.
    let twice = fake {
        $0.rowTitles = [.title("Books"), .title("Lunch"), .title("Lunch")]
        $0.onTitleRead = { if [1, 3, 4].contains($0.titleReads) { $0.rowTitles.swapAt(0, 1) } }
    }
    #expect(throws: Refusal.ambiguous) { try run(twice, lunch).get() }

    // It comes in as a new row, after the last pass listed the rows or after that pass.
    for (read, expected) in [(4, Refusal.ambiguous), (6, .ambiguous), (7, .selectionChanged)] {
        let late = fake {
            $0.onTitleRead = { if $0.titleReads == read { $0.rowTitles.append(.title("Lunch")) } }
        }
        #expect(throws: expected, "read \(read)") { try run(late, lunch).get() }
        #expect(!late.did.contains("return"))
    }
}

@Test func aRowWithoutAKnownTitleIsNotPassedOver() {
    for read in [RowRead.untitled, .unreadable] {
        // Two rooms of the title do not hide that the list is not known.
        for titles in [
            [.title("Lunch"), read], [.title("Books"), read], [.title("Lunch"), read, .title("Lunch")],
        ] {
            let fake = fake { $0.rowTitles = titles }
            #expect(throws: Refusal.listUnreadable) { try run(fake, lunch).get() }
            #expect(!fake.did.contains("return"))
        }
    }
}

@Test func aSearchThatBeginsDuringThePassesCounts() {
    for request in [Request.chats, lunch, .open(title: "Missing")] {
        let fake = fake { $0.onTitleRead = { if $0.titleReads == 6 { $0.list = nil } } }
        #expect(throws: Refusal.listUnreadable) { try run(fake, request).get() }
        #expect(!fake.did.contains("return"))
    }
}

@Test func theListStillHasTheFocusAfterTheLastReads() {
    let changes: [(Fake) -> Void] = [{ $0.listFocus = false }, { $0.selected = [1] }, { $0.selected = [0, 1] }]
    for change in changes {
        let fake = fake { $0.onTitleRead = { if $0.titleReads == 7 { change($0) } } }
        #expect(throws: Refusal.selectionChanged) { try run(fake, lunch).get() }
        #expect(!fake.did.contains("return"))
    }
}

@Test func openNeedsToKnowTheWindowsBeforeTheReturn() {
    let unknown: [(Fake) -> Void] = [
        { $0.numbersReadable = false },
        { $0.onSelect = { $0.windowList = nil } },
        { $0.onSelect = { $0.windowList = [] } },
        { $0.titles = [:] },
        { $0.titles = [:]; $0.hidden = [1103]; $0.layers = [1103: 3] },
    ]
    for (index, change) in unknown.enumerated() {
        let fake = fake(change)
        #expect(throws: Refusal.windowNotReady, "case \(index)") { try run(fake, lunch).get() }
        #expect(!fake.did.contains("return"))
    }
}

@Test func anotherRoomWithTheFocusIsNotTaken() {
    // The new window is in one of the two lists only, or in both.
    let added: [(Fake) -> Void] = [
        { $0.show(101, "Room") },
        { $0.windowList?.append(101) },
        { $0.hidden = [1101] },
    ]
    for (index, add) in added.enumerated() {
        let fake = fake {
            $0.show(102, "Other")
            $0.onReturn = { add($0); $0.focused = 102 }
        }
        #expect(throws: index == 0 ? Refusal.selectionChanged : .windowLeftOpen, "case \(index)") {
            try run(fake, lunch).get()
        }
        #expect(!fake.did.contains("close 102"))
    }
}

@Test func theReturnIsNotPressedLate() throws {
    // The time runs out in the checks after the selection, or before the flow began.
    let slow = fake { $0.onSelect = { $0.now = 49.5; $0.onTitleRead = { $0.now += 1 } } }
    #expect(throws: Refusal.timeout) { try run(slow, lunch).get() }
    #expect(!slow.did.contains("return"))

    let late = fake { $0.now = 60 }
    #expect(throws: Refusal.timeout) {
        try Flow(late, started: 9).answer(lunch, version: "1.0.0")
    }
    #expect(!late.did.contains("return"))
    _ = try Flow(fake { $0.now = 60 }, started: 11).answer(lunch, version: "1.0.0")
}

@Test func openDoesNotPressReturnAfterAnyChange() {
    let changes: [((Fake) -> Void, Refusal)] = [
        ({ $0.selected = [0, 1] }, .selectionChanged),
        ({ $0.selected = [1] }, .selectionChanged),
        ({ $0.listFocus = false }, .selectionChanged),
        ({ $0.rowTitles[0] = .title("Books") }, .selectionChanged),
        ({ $0.rowTitles[0] = .unreadable }, .selectionChanged),
        ({ $0.list = 98 }, .selectionChanged),
        ({ $0.list = nil }, .selectionChanged),
        ({ $0.front = false }, .otherApp),
        ({ $0.focused = 105 }, .otherWindow),
        ({ $0.focused = nil }, .otherWindow),
        ({ $0.dialog = true }, .dialog),
        ({ $0.now = 60 }, .timeout),
    ]
    for (index, change) in changes.enumerated() {
        let fake = fake { $0.onSelect = change.0 }
        guard case .failure(change.1) = run(fake, lunch) else {
            Issue.record("change \(index)")
            continue
        }
        #expect(!fake.did.contains("return"))
    }
}

@Test func aWindowCountsAsOpenedOnlyWithoutAnyDoubt() throws {
    let doubts: [(Fake) -> Void] = [
        { $0.show(101, "Room") },  // open before
        { $0.hidden = [1101] },  // in another Space before
        {  // on another layer before
            ($0.hidden, $0.layers) = ([1101], [1101: 3])
            $0.onReturn = { $0.layers = [:]; $0.show(101, "Room") }
        },
        { $0.windowList = [100, 101] },  // before, but without a number
    ]
    for (index, doubt) in doubts.enumerated() {
        let fake = fake(doubt)
        let token = try windowID(run(fake, lunch))
        #expect(token.hasSuffix(".a"), "doubt \(index)")
        // So `close` leaves it alone.
        let result = try #require(
            try run(fake, .close(title: "Lunch", window: token)).get()["result"] as? NSDictionary)
        #expect(result["closed"] as? Bool == false)
        #expect(!fake.did.contains("close 101"))
    }
}

@Test func aNewWindowOnAnotherLayerIsNeitherTheRoomNorAReasonToRefuse() throws {
    // KakaoTalk shows a small window of its own next to the room.
    let beside = fake { $0.onReturn = { $0.show(101, "Room"); $0.hidden = [1103]; $0.layers = [1103: 3] } }
    #expect(try windowID(run(beside, lunch)).hasSuffix(".o"))

    // Accessibility lists it too.
    let small: (Fake) -> Void = {
        $0.show(103, "")
        $0.layers = [1103: 3]
        $0.show(101, "Room")
    }
    #expect(try windowID(run(fake { $0.onReturn = small }, lunch)).hasSuffix(".o"))
    // Not certainly a small one: it is not on the screen, or an ordinary one has its frame.
    #expect(refusal(lunch) { $0.onReturn = { small($0); $0.titles[103] = nil } } == .windowLeftOpen)
    #expect(
        refusal(lunch) { fake in
            fake.frames[103] = fake.frame(of: 100)
            fake.onReturn = small
        } == .windowLeftOpen)

    // One that has the focus and the frame of an ordinary one does not get its number.
    let above = fake { fake in
        fake.frames[103] = fake.frame(of: 100)
        fake.onReturn = { $0.show(103, "Room"); $0.layers = [1103: 3] }
    }
    #expect(throws: Refusal.windowLeftOpen) { try run(above, lunch).get() }

    // But then two windows are new, and none is closed.
    let two = fake {
        $0.onReturn = { $0.show(101, "Room"); $0.focused = 100; $0.hidden = [1103]; $0.layers = [1103: 3] }
    }
    #expect(throws: Refusal.windowLeftOpen) { try run(two, lunch).get() }
    #expect(!two.did.contains { $0.hasPrefix("close") })

    // The one new window is not an ordinary one, with the focus or without it.
    for focused in [100, 101] {
        let other = fake { $0.onReturn = { $0.show(101, "Room"); $0.focused = focused; $0.layers = [1101: 3] } }
        #expect(throws: Refusal.windowLeftOpen) { try run(other, lunch).get() }
        #expect(!other.did.contains { $0.hasPrefix("close") })
    }
}

@Test func theTitleOfANewWindowHasToSettle() throws {
    for first in ["", "Loading"] {
        let fake = fake {
            $0.onReturn = { $0.show(101, first) }
            $0.onWait = { if $0.now > 0.5, $0.titles[101] != nil { $0.titles[101] = "Room" } }
        }
        let token = try windowID(run(fake, lunch))
        fake.wait(1)
        _ = try run(fake, .read(title: "Lunch", window: token)).get()
    }
}

@Test func aRefusedOpenClosesOnlyTheWindowItOpened() {
    // Nothing opened: nothing to close.
    let nothing = fake { $0.onReturn = { _ in } }
    #expect(throws: Refusal.selectionChanged) { try run(nothing, lunch).get() }
    #expect(!nothing.did.contains { $0.hasPrefix("close") })

    // One window opened, but the focus went back to the main window.
    let unfocused: (Fake) -> Void = { $0.show(101, "Room"); $0.focused = 100 }
    let opened = fake { $0.onReturn = unfocused }
    #expect(throws: Refusal.selectionChanged) { try run(opened, lunch).get() }
    #expect(opened.did.last == "close 101")

    // It was open before.
    let before = fake { $0.show(101, "Room"); $0.onReturn = unfocused }
    #expect(throws: Refusal.selectionChanged) { try run(before, lunch).get() }
    #expect(!before.did.contains("close 101"))

    // Another room was open and got the focus instead of the new window.
    let other = fake {
        $0.show(102, "Other")
        $0.onReturn = { $0.show(101, "Room"); $0.focused = 102 }
    }
    #expect(throws: Refusal.selectionChanged) { try run(other, lunch).get() }
    #expect(other.did.last == "close 101")

    // Of two new windows either can be the room's, also when one is hidden.
    let two = fake { $0.onReturn = { unfocused($0); $0.hidden = [1103] } }
    #expect(throws: Refusal.windowLeftOpen) { try run(two, lunch).get() }
    #expect(!two.did.contains { $0.hasPrefix("close") })

    // It cannot be told apart, is covered, is not on the screen or does not close.
    let left: [(Fake) -> Void] = [
        { $0.onReturn = { unfocused($0); $0.titles[102] = "Other"; $0.windowList?.append(102) } },
        { $0.onReturn = { unfocused($0); $0.windowList?.append(102) } },
        { $0.onReturn = { $0.show(101, "Room"); $0.dialog = true; $0.front = false } },
        { $0.onReturn = { $0.hidden = [1101] } },
        { $0.onReturn = { $0.show(101, "Room"); $0.numbersReadable = false } },
        { $0.onReturn = { $0.show(101, "Room"); $0.windowList = nil } },
        { $0.onReturn = { unfocused($0); $0.shownReadable = false } },
        { $0.closes = false; $0.onReturn = unfocused },
    ]
    for (index, change) in left.enumerated() {
        #expect(refusal(lunch, change) == .windowLeftOpen, "case \(index)")
    }
}

@Test func readAndCloseTakeOnlyTheUnchangedWindowInFront() throws {
    let changes: [((Fake) -> Void, Refusal)] = [
        ({ $0.trusted = false }, .accessibilityDenied),
        ({ $0.running = false }, .appNotRunning),
        ({ $0.front = false }, .otherApp),
        ({ $0.dialog = true }, .dialog),
        ({ $0.dialog = nil }, .dialog),
        ({ $0.titles[101] = nil; $0.focused = 100 }, .windowGone),
        // Minimised or in another Space.
        ({ $0.titles[101] = nil; $0.focused = 100; $0.hidden = [1101] }, .otherWindow),
        ({ $0.focused = 100 }, .otherWindow),
        ({ $0.focused = nil }, .otherWindow),
        ({ $0.titles[101] = "Renamed" }, .windowChanged),
        ({ $0.started = 6 }, .windowChanged),
        ({ $0.shownReadable = false }, .windowNotReady),
        ({ $0.numbersReadable = false }, .windowNotReady),
    ]
    for (index, change) in changes.enumerated() {
        let fake = Fake()
        let token = try windowID(run(fake, lunch))
        let done = fake.did.count
        change.0(fake)
        for request in [Request.read(title: "Lunch", window: token), .close(title: "Lunch", window: token)] {
            #expect(throws: change.1, "change \(index)") { try run(fake, request).get() }
        }
        #expect(fake.did.count == done)
    }
    let fake = Fake()
    let token = try windowID(run(fake, lunch))
    #expect(throws: Refusal.windowChanged) {
        try run(fake, .close(title: "Books", window: token)).get()
    }
    // The same window as one that was open before.
    let forged = String(token.dropLast()) + "a"
    #expect(throws: Refusal.windowChanged) {
        try run(fake, .close(title: "Lunch", window: forged)).get()
    }
}

@Test func readWaitsForTheMessagesAndChecksTheWindowAgain() throws {
    func ready(_ change: (Fake) -> Void) throws -> Bool? {
        let fake = Fake()
        let token = try windowID(run(fake, lunch))
        fake.now = 0
        change(fake)
        let answer = try run(fake, .read(title: "Lunch", window: token)).get()
        #expect(fake.did.last == "return")
        let dump = try #require((answer["result"] as? NSDictionary)?["dump"] as? String)
        return try object(dump)["ready"] as? Bool
    }
    let drawn = Fake().capture
    #expect(try ready { _ in } == true)
    #expect(try ready { $0.capture = nil; $0.onWait = { if $0.now > 2 { $0.capture = drawn } } } == true)
    #expect(try ready { $0.capture?.disturbed = true } == false)
    #expect(throws: Refusal.windowNotReady) { try ready { $0.capture = nil } }
    #expect(throws: Refusal.otherWindow) {
        try ready { $0.capture = nil; $0.onWait = { $0.capture = drawn; $0.focused = 100 } }
    }
    #expect(throws: Refusal.otherWindow) {
        try ready { $0.capture = nil; $0.onWait = { $0.focused = 100 } }
    }
}

@Test func noAttemptStartsAfterTheTimeIsOver() throws {
    let fake = Fake()
    let token = try windowID(run(fake, lunch))
    var starts: [Double] = [], pauses: [Double] = []
    (fake.now, fake.capture) = (0, nil)
    fake.onCapture = { starts.append($0.now); $0.now += 1.125 }
    var last = 0.0
    fake.onWait = { pauses.append($0.now - max(last, starts.last! + 1.125)); last = $0.now }
    #expect(throws: Refusal.windowNotReady) { try run(fake, .read(title: "Lunch", window: token)).get() }
    #expect(starts == [0, 1.375, 2.75])
    #expect(pauses == [0.25, 0.25, 0.125])
    #expect(fake.now == 4)
}

@Test func aFocusOrASelectionThatComesLateSkipsTheRoom() {
    for (delay, opens) in [(0.95, true), (1.0, false)] {
        let focus = fake { fake in
            fake.onFocus = { fake in
                fake.listFocus = false
                let end = fake.now + delay
                fake.onWait = { if $0.now >= end { $0.listFocus = true } }
            }
        }
        let selection = fake { fake in
            fake.onSelect = { fake in
                fake.selected = []
                let end = fake.now + delay
                fake.onWait = { if $0.now >= end { $0.selected = [0] } }
            }
        }
        for fake in [focus, selection] {
            let answer = run(fake, lunch)
            #expect(((try? answer.get()) != nil) == opens)
            #expect(opens || answer == .failure(.selectionChanged))
            #expect(fake.did.contains("return") == opens)
        }
        #expect(focus.did.contains("select 0") == opens)
    }
    // The answer is right, but the read that brought it took too long.
    for (time, opens) in [(0.95, true), (1.0, false)] {
        for slow: (Fake) -> Void in [{ $0.focusReadTakes = time }, { $0.selectionReadTakes = time }] {
            let fake = fake(slow)
            let answer = run(fake, lunch)
            #expect(((try? answer.get()) != nil) == opens)
            #expect(opens || answer == .failure(.selectionChanged))
            #expect(fake.did.contains("return") == opens)
        }
    }
}

@Test func closeAnswersOnlyAfterTheWindowIsGone() throws {
    for closes in [true, false] {
        let fake = Fake()
        let token = try windowID(run(fake, lunch))
        fake.closes = closes
        let answer = run(fake, .close(title: "Lunch", window: token))
        #expect(fake.did.last == "close 101")
        if closes {
            #expect((try answer.get()["result"] as? NSDictionary)?["closed"] as? Bool == true)
        } else {
            #expect(throws: Refusal.windowLeftOpen) { try answer.get() }
        }
    }
    // It left the screen, but still exists.
    let fake = Fake()
    let token = try windowID(run(fake, lunch))
    fake.hidden = [1101]
    #expect(throws: Refusal.windowLeftOpen) {
        try run(fake, .close(title: "Lunch", window: token)).get()
    }
}

// MARK: - the shell

/// The shell cannot be run here, because `open` would press Return in the KakaoTalk of whoever
/// runs the tests. So its source may change something in KakaoTalk only in these lines.
@Test func theShellDoesOnlyTheFourThings() throws {
    let package = URL(fileURLWithPath: #filePath).deletingLastPathComponent()
        .deletingLastPathComponent().deletingLastPathComponent()
    let shell = try String(
        contentsOf: package.appendingPathComponent("Sources/agent-kakao-reader/main.swift"), encoding: .utf8)
    let words = [
        "SetAttributeValue", "PerformAction", "CGEvent(", "postToPid", ".post(", "activate(", "virtualKey",
        "AXPress", "AXRaise", "AXCancel", "Process(", "posix_spawn", "NSAppleScript", "openApplication",
        "NSWorkspace.shared.open", "terminate(", "hide(", "NSPasteboard", "launchApplication", "PostEvent",
        "FileManager", "URLSession", "getenv", "ProcessInfo", "readLine(",
    ]
    let found = shell.split(separator: "\n").map { $0.trimmingCharacters(in: .whitespaces) }
        .filter { line in !line.hasPrefix("//") && words.contains { line.contains($0) } }
    #expect(
        found == [
            "func activate() {",
            "app?.activate()",
            "app?.activate(options: [.activateIgnoringOtherApps])",
            #"func raise(_ main: AXUIElement) { AXUIElementPerformAction(main, "AXRaise" as CFString) }"#,
            #"AXUIElementSetAttributeValue(list, "AXFocused" as CFString, kCFBooleanTrue)"#,
            #"if AXUIElementSetAttributeValue(row, "AXSelected" as CFString, kCFBooleanTrue) != .success {"#,
            #"AXUIElementSetAttributeValue(list, "AXSelectedRows" as CFString, [row] as CFArray)"#,
            "let down = CGEvent(keyboardEventSource: source, virtualKey: 36, keyDown: true),",
            "let up = CGEvent(keyboardEventSource: source, virtualKey: 36, keyDown: false)",
            "down.postToPid(app.processIdentifier)",
            "up.postToPid(app.processIdentifier)",
            #"if let button { AXUIElementPerformAction(button, "AXPress" as CFString) }"#,
        ])
    // KakaoTalk is looked up once, by its exact identifier and not by a name.
    let lookups = shell.split(separator: "\n").map { $0.trimmingCharacters(in: .whitespaces) }
        .filter { $0.contains("unningApplications") || $0.contains("localizedName") }
    #expect(
        lookups == [
            #"apps = NSRunningApplication.runningApplications(withBundleIdentifier: "com.kakao.KakaoTalkMac")"#
        ])
}

/// Only arguments that are refused before anything is read.
@Test func theProgramRefusesBadArgumentsInOneLine() throws {
    // Next to the test bundle, wherever the build directory is.
    let program = Bundle(for: Fake.self).bundleURL.deletingLastPathComponent()
        .appendingPathComponent("agent-kakao-reader")
    let refused = try samples().filter { $0.exit == 64 }
    #expect(!refused.isEmpty)
    for sample in refused {
        // Never start the program with arguments it would accept.
        guard refusal(sample.args) != nil else {
            Issue.record("\(sample.name) is accepted")
            continue
        }
        let process = Process()
        let pipe = Pipe()
        process.executableURL = program
        process.arguments = sample.args
        process.standardOutput = pipe
        try process.run()
        let output = pipe.fileHandleForReading.readDataToEndOfFile()
        process.waitUntilExit()
        #expect(process.terminationStatus == 64)
        #expect(String(decoding: output, as: UTF8.self) == sample.stdout)
    }
}
