// The order of the checks in each action of docs/reader-protocol.md. Everything it knows about
// KakaoTalk comes through `Screen`, so the order is tested without KakaoTalk.
import CoreGraphics
import DriverCore
import Foundation

/// What the flow can see of KakaoTalk and do to it. Reads answer nil when they failed, which is
/// never the same as "nothing there".
public protocol Screen {
    associatedtype Element: Equatable

    func isTrusted() -> Bool
    /// Whether KakaoTalk itself answers that Accessibility is not allowed. The permission can be
    /// missing for one app only. Asked only while exactly one copy is running.
    func isDenied() -> Bool
    /// How many copies of KakaoTalk are running. The rest is about the first.
    func copies() -> Int
    /// nil when KakaoTalk is not running.
    func process() -> (id: Int32, started: UInt64)?
    func isFront() -> Bool
    /// A dialog on `window` or anywhere else in KakaoTalk.
    func hasDialog(on window: Element?) -> Bool?
    func windows() -> [Element]?
    func focusedWindow() -> Element?
    func mainWindow() -> Element?
    func title(of window: Element) -> String?
    func frame(of window: Element) -> CGRect?
    /// The windows on the screen as the window server lists them, front to back.
    func shownWindows() -> [(number: Int, layer: Int, frame: CGRect)]?
    /// The layer of each of its windows by number, also of those that are hidden or in another
    /// Space. Ordinary windows are on layer 0.
    func windowLayers() -> [Int: Int]?
    /// The regular chat list, or nil when it may be another list or not the whole one.
    func chatList(in main: Element) -> Element?
    func rows(of list: Element) -> [Element]?
    func title(ofRow row: Element) -> RowRead
    func hasFocus(_ list: Element) -> Bool
    func selectedRows(of list: Element) -> [Element]?
    func messageArea(of window: Element) -> Capture?

    // All that the reader does to KakaoTalk.
    func activate()
    func raise(_ main: Element)
    func focus(_ list: Element)
    func select(_ row: Element, in list: Element)
    func pressReturn()
    func pressClose(_ window: Element)

    func date() -> Date
    /// Seconds from any fixed point.
    func clock() -> Double
    func wait(_ seconds: Double)
}

public struct Capture {
    public var transcript: Frame, rows: [Row], disturbed: Bool

    public init(transcript: Frame, rows: [Row], disturbed: Bool) {
        (self.transcript, self.rows, self.disturbed) = (transcript, rows, disturbed)
    }

    var isReady: Bool { !disturbed && ReaderCore.isReady(rows, transcript: transcript) }
}

extension Request {
    /// Seconds after which the helper gives up, shorter than the consumer's limits.
    public var deadline: Double {
        switch self {
        case .check, .status, .close: return 8
        case .read: return 45
        case .chats, .open: return 75
        }
    }
}

public struct Flow<S: Screen> {
    let screen: S
    let started: Double

    /// `started` is when the deadline began, on the clock of `screen`.
    public init(_ screen: S, started: Double? = nil) {
        self.screen = screen
        self.started = started ?? screen.clock()
    }

    public func answer(_ request: Request, version: String) throws -> String {
        do {
            return try act(request, version: version)
        } catch where error as? Refusal != .windowLeftOpen && error as? Refusal != .severalCopies {
            // Without the permission every read fails, and each one looks like something else.
            throw isAllowed ? error : Refusal.accessibilityDenied
        }
    }

    func act(_ request: Request, version: String) throws -> String {
        switch request {
        case .check: return try checkLine(version: version, accessibility: isAllowed)
        case .status: return try status()
        case .chats: return try chats()
        case .open(let title): return try open(title)
        case .read(let title, let window): return try read(title, window)
        case .close(let title, let window): return try close(title, window)
        }
    }

    // MARK: - actions

    func status() throws -> String {
        // The first of several copies says nothing about the others.
        let running = screen.copies() > 1 || screen.process() != nil
        let readable = running && screen.copies() == 1 && isAllowed && screen.isFront()
        return try statusLine(
            running: running,
            protectedDialog: readable ? screen.hasDialog(on: screen.focusedWindow()) : nil)
    }

    func chats() throws -> String {
        let (main, list) = try chatWindow()
        let (rows, reads) = try settledRows(of: list, in: main, limit: 200)
        try check(focus: main)
        return try chatsLine(rows: reads, reachedEnd: rows.count <= 200, fetchedAt: screen.date())
    }

    func open(_ title: String) throws -> String {
        let (main, list) = try chatWindow()
        let (row, rows) = try match(title, in: list, of: main)

        try check(focus: main)
        // The driver waits one second for the focus and for the selection too, in daily use.
        // Nothing is open yet, so an answer that comes later only skips the room.
        screen.focus(list)
        try waitOneSecond { screen.hasFocus(list) }
        screen.select(row, in: list)
        try waitOneSecond { screen.selectedRows(of: list) == [row] }

        // The same rows as in the last pass: one that came in since can have the same title.
        guard screen.chatList(in: main) == list, isTitled(row, title), screen.rows(of: list) == rows
        else { throw Refusal.selectionChanged }
        // Without it nothing could tell afterwards which window the Return opened.
        guard let before = windowsNow(main: main) else { throw Refusal.windowNotReady }
        try check(focus: main)
        // The Return goes to what has the focus now, and the reads above can take seconds.
        guard screen.selectedRows(of: list) == [row], screen.hasFocus(list) else {
            throw Refusal.selectionChanged
        }
        // What follows the Return has to fit before the deadline, or a window would stay open.
        // Last, because each check above can take seconds.
        guard screen.clock() - started < Request.open(title: title).deadline - 25 else {
            throw Refusal.timeout
        }
        screen.pressReturn()

        do {
            let (window, number, windowTitle) = try roomWindow(since: before)
            guard let process = screen.process() else { throw Refusal.appNotRunning }
            try check(focus: window)
            return try openLine(
                windowID: WindowIdentity(
                    number: number, process: process.id, processStarted: process.started,
                    title: title, windowTitle: windowTitle,
                    openedByHelper: before.lacks(window, number: number)
                ).token)
        } catch {
            guard closeOpened(since: before) else { throw Refusal.windowLeftOpen }
            throw error
        }
    }

    func read(_ title: String, _ token: String) throws -> String {
        let (window, _) = try confirmed(token, title: title)
        var last: (capture: Capture, date: Date)?
        _ = poll(4, every: 0.25) {
            last = screen.messageArea(of: window).map { ($0, screen.date()) }
            return last?.capture.isReady ?? false
        }
        // Before the capture is looked at: that there is none can be because the window changed.
        _ = try confirmed(token, title: title)
        guard let (capture, date) = last else { throw Refusal.windowNotReady }
        return try readLine(
            title: title, windowID: token, scanID: nextScanID(), fetchedAt: date,
            transcript: capture.transcript, rows: capture.rows, disturbed: capture.disturbed)
    }

    func close(_ title: String, _ token: String) throws -> String {
        let (window, identity) = try confirmed(token, title: title)
        if identity.openedByHelper {
            guard close(window, number: identity.number) else { throw Refusal.windowLeftOpen }
        }
        return try closeLine(windowID: token, scanID: nextScanID(), closed: identity.openedByHelper)
    }

    // MARK: - checks

    /// True as soon as `done` is, false after `seconds`. It is asked at least once, and not again
    /// once the time is over.
    func poll(_ seconds: Double, every step: Double = 0.1, _ done: () -> Bool) -> Bool {
        let end = screen.clock() + seconds
        while !done() {
            let left = end - screen.clock()
            if left > 0 { screen.wait(min(step, left)) }
            if screen.clock() >= end { return false }
        }
        return true
    }

    /// For the focus and the selection. One read can take longer than the second, and what it
    /// says is then too late as well.
    func waitOneSecond(_ done: () -> Bool) throws {
        let end = screen.clock() + 1
        guard poll(1, done), screen.clock() < end else { throw Refusal.selectionChanged }
    }

    func check(focus window: S.Element) throws {
        guard screen.isFront() else { throw Refusal.otherApp }
        guard screen.hasDialog(on: window) == false else { throw Refusal.dialog }
        guard screen.focusedWindow() == window else { throw Refusal.otherWindow }
    }

    /// Of several copies none is asked, not even for this.
    var isAllowed: Bool { screen.isTrusted() && !(screen.copies() == 1 && screen.isDenied()) }

    func checkRunning() throws {
        guard screen.copies() <= 1 else { throw Refusal.severalCopies }
        guard isAllowed else { throw Refusal.accessibilityDenied }
        guard screen.process() != nil else { throw Refusal.appNotRunning }
    }

    /// Brings KakaoTalk's main window forward.
    func chatWindow() throws -> (main: S.Element, list: S.Element) {
        try checkRunning()
        screen.activate()
        // Before the lookup, because its windows can read as empty in the background.
        guard poll(2, { screen.isFront() }) else { throw Refusal.otherApp }
        guard screen.hasDialog(on: nil) == false else { throw Refusal.dialog }
        guard let main = screen.mainWindow() else { throw Refusal.windowNotReady }
        screen.raise(main)
        _ = poll(1) { screen.focusedWindow() == main }
        try check(focus: main)
        guard let list = screen.chatList(in: main) else { throw Refusal.listUnreadable }
        return (main, list)
    }

    func rows(of list: S.Element) throws -> [S.Element] {
        guard let rows = screen.rows(of: list), !rows.isEmpty else { throw Refusal.listUnreadable }
        return rows
    }

    /// Read once more after a failure: one slow answer would otherwise spoil the whole list.
    func titleRead(_ row: S.Element) -> RowRead {
        let read = screen.title(ofRow: row)
        return read == .unreadable ? screen.title(ofRow: row) : read
    }

    func isTitled(_ row: S.Element, _ title: String) -> Bool {
        !exactTitleRows([titleRead(row).title], title: title).isEmpty
    }

    /// The rows of the list and the titles of the first `limit`, once two passes in a row were
    /// the same. A room that moves during a pass can be missed by it, and with it a second room of
    /// the same title. So every other pass reads upwards: a move that hides a room from one
    /// direction shows it twice to the other.
    func settledRows(
        of list: S.Element, in main: S.Element, limit: Int = .max
    ) throws -> (rows: [S.Element], reads: [RowRead]) {
        /// nil if the rows changed meanwhile.
        func pass(upwards: Bool) throws -> (rows: [S.Element], reads: [RowRead])? {
            let rows = try self.rows(of: list)
            let part = Array(rows.prefix(limit))
            let reads = upwards ? part.reversed().map(titleRead).reversed() : part.map(titleRead)
            return try self.rows(of: list) == rows ? (rows, reads) : nil
        }
        var last = try pass(upwards: false)
        for number in 1...3 {
            let next = try pass(upwards: number % 2 == 1)
            if let next, let last, next == last {
                // A search that began meanwhile would leave rows out.
                guard screen.chatList(in: main) == list else { throw Refusal.listUnreadable }
                return next
            }
            last = next
        }
        throw Refusal.listUnreadable
    }

    /// The one row of the whole list with this title, and all rows.
    func match(
        _ title: String, in list: S.Element, of main: S.Element
    ) throws -> (row: S.Element, rows: [S.Element]) {
        let (rows, reads) = try settledRows(of: list, in: main)
        let matches = exactTitleRows(reads.map(\.title), title: title)
        // A row without a known title can be the room or a second one with its title. It stops every
        // room, so it comes before what is wrong with this one.
        if reads.contains(where: { $0.title == nil }) { throw Refusal.listUnreadable }
        if matches.count > 1 { throw Refusal.ambiguous }
        guard let index = matches.first else { throw Refusal.notFound }
        return (rows[index], rows)
    }

    /// The number of the window that has the focus. Another one with the same frame is behind it.
    /// nil if the one in front is not an ordinary window: the number behind it would be a guess.
    func number(ofFocused window: S.Element) -> Int? {
        guard let frame = screen.frame(of: window),
            let shown = screen.shownWindows()?.first(where: { sameFrame($0.frame, frame) }), shown.layer == 0
        else { return nil }
        return shown.number
    }

    /// Whether the window is certainly on another layer than ordinary ones.
    func isOnOtherLayer(_ window: S.Element) -> Bool {
        guard let frame = screen.frame(of: window), let shown = screen.shownWindows() else { return false }
        let layers = shown.filter { sameFrame($0.frame, frame) }.map(\.layer)
        return !layers.isEmpty && !layers.contains(0)
    }

    /// The window that got the focus after the Return, once it has kept its number and its own
    /// title for a second. A window can show another title first.
    func roomWindow(since before: Windows) throws -> (window: S.Element, number: Int, title: String) {
        var seen: (window: S.Element, number: Int, title: String)?
        var since = screen.clock()
        let settled = poll(6) {
            guard let window = screen.focusedWindow(), window != before.main,
                let number = number(ofFocused: window), let now = windowsNow(main: before.main),
                before.allows(window, number: number, now: now, except: isOnOtherLayer),
                let title = screen.title(of: window), !title.isEmpty
            else {
                seen = nil
                return false
            }
            if let seen, seen == (window, number, title) { return screen.clock() - since >= 1 }
            seen = (window, number, title)
            since = screen.clock()
            return false
        }
        guard settled, let seen else {
            guard screen.isFront() else { throw Refusal.otherApp }
            throw Refusal.selectionChanged
        }
        return seen
    }

    /// The window of `token`, if it is unchanged, has the focus and no dialog covers it.
    func confirmed(_ token: String, title: String) throws -> (S.Element, WindowIdentity) {
        try checkRunning()
        guard screen.isFront() else { throw Refusal.otherApp }
        let focused = screen.focusedWindow()
        guard screen.hasDialog(on: focused) == false else { throw Refusal.dialog }
        let identity = try WindowIdentity.of(token) { number in
            // Of all windows: one that is minimised or in another Space is not gone.
            guard let layers = screen.windowLayers(), screen.shownWindows() != nil else {
                throw Refusal.windowNotReady
            }
            guard layers[number] != nil else { return nil }
            guard let focused, self.number(ofFocused: focused) == number else {
                throw Refusal.otherWindow
            }
            guard let process = screen.process() else { throw Refusal.appNotRunning }
            guard let windowTitle = screen.title(of: focused) else { throw Refusal.windowNotReady }
            return WindowIdentity(
                number: number, process: process.id, processStarted: process.started, title: title,
                windowTitle: windowTitle, openedByHelper: false)
        }
        guard let focused else { throw Refusal.otherWindow }
        try check(focus: focused)
        return (focused, identity)
    }

    // MARK: - closing

    /// The windows at one moment: the ones that Accessibility lists, and the layers of all by
    /// number, also of hidden ones.
    struct Windows {
        let listed: [S.Element], layers: [Int: Int], main: S.Element

        /// Whether the window was certainly not there. A window that was is never closed.
        func lacks(_ window: S.Element, number: Int) -> Bool {
            !listed.contains(window) && layers[number] == nil
        }

        /// The ones that are there `now` and were not before.
        func added(_ now: Windows) -> (listed: [S.Element], numbers: Set<Int>) {
            (now.listed.filter { !listed.contains($0) }, Set(now.layers.keys).subtracting(layers.keys))
        }

        /// Whether the window can be the one of the row. If a window was added, it is that one and
        /// not another that took the focus. KakaoTalk also has small windows of its own on other
        /// layers. They do not count here, or one of them would refuse a good room.
        func allows(
            _ window: S.Element, number: Int, now: Windows, except isOnOtherLayer: (S.Element) -> Bool
        ) -> Bool {
            let added = added(now)
            let numbers = added.numbers.filter { now.layers[$0] == 0 }
            let listed = added.listed.filter { !isOnOtherLayer($0) }
            return (listed.isEmpty || listed == [window])
                && (numbers.isEmpty || numbers == [number])
        }
    }

    /// nil if they could not be read. A list without the main window was not read properly.
    func windowsNow(main: S.Element) -> Windows? {
        guard let listed = screen.windows(), listed.contains(main), let layers = screen.windowLayers(),
            layers.values.contains(0)
        else { return nil }
        return Windows(listed: listed, layers: layers, main: main)
    }

    /// Closes the window that a refused `open` opened. True when none is left.
    func closeOpened(since before: Windows) -> Bool {
        guard let now = windowsNow(main: before.main) else { return false }
        let added = before.added(now)
        if added.listed.isEmpty && added.numbers.isEmpty { return true }
        // A second new one can be hidden or on another layer, and then either can be the room's. A
        // dialog is for the user to answer.
        guard added.numbers.count == 1, added.listed.count == 1, let window = added.listed.first,
            let new = screen.shownWindows()?.first(where: { $0.layer == 0 && added.numbers.contains($0.number) }),
            let frame = screen.frame(of: window), sameFrame(frame, new.frame),
            screen.hasDialog(on: window) == false
        else { return false }
        return close(window, number: new.number)
    }

    /// True once the window has disappeared, and not only from the screen.
    func close(_ window: S.Element, number: Int) -> Bool {
        screen.pressClose(window)
        return poll(3) {
            guard let layers = screen.windowLayers(), let windows = screen.windows() else { return false }
            return layers[number] == nil && !windows.contains(window)
        }
    }
}
