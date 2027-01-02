// agent-kakao-driver — the relay's KakaoTalk accessibility driver.
//
// The file pass used to walk KakaoTalk's message table through
// AppleScript/System Events. As measured, enumerating ~40 rows
// at depth 5 that way takes over four minutes and times out; the same walk
// through the AX API directly takes seconds, because every System Events
// element access is its own Apple event round trip while
// `AXUIElementCopyAttributeValue` is one call.
//
// Every subcommand prints one JSON object per line on stdout and exits 0, or
// prints a single `{"error": "..."}` object and exits non-zero.
//
//   agent-kakao-driver rows <window title> [--last N]
//   agent-kakao-driver press-save <window title> v2:<row index> [--snapshot-dir DIR]
//                                [--accept-nonfriend-warning] < JSON {name,size_label}
//   agent-kakao-driver scroll-bottom <window title>
//   agent-kakao-driver close <window title>
//   agent-kakao-driver close-strays
//   agent-kakao-driver tab   -> {"tab":"chats"|"open_chat"|"other"|"unknown"}
//   agent-kakao-driver press-chats [window title]
//   agent-kakao-driver open <window title> [--kind direct|group]
//   agent-kakao-driver read <window title> --limit N [--keep-window] [--pin-photos]
//   agent-kakao-driver download-photo <window title> INDEX PHOTO_SHA256 --limit N
//   agent-kakao-driver export-text <window title> --folder DIR [--window N]
//   agent-kakao-driver export-check
//     Read only. Prints {"clear":true} for unobstructed windows or an absent app,
//     {"clear":false} for a confirmed open dialog, sheet or menu, or
//     {"background_empty":true} for an empty window list in the background.
//     Incomplete reads fail.
//     An export-text refusal proven to precede the first AXPress exits 0
//     with {"error":..,"pressed":false}. A verified dismissal of this
//     call's own room menu by one Escape returns {"menu_closed":true}.
//     All other failures exit nonzero.
//   agent-kakao-driver chats [--limit N]
//   agent-kakao-driver check
//   agent-kakao-driver probe [--activate]
//   agent-kakao-driver permissions
//   agent-kakao-driver setup-info
//   agent-kakao-driver status [--snapshot-dir DIR]
//   agent-kakao-driver send <window title> [--kind direct|group] < text
//   agent-kakao-driver send-image ...
//   agent-kakao-driver expand <window title> --index N --limit N --rows-sha256 HEX --preview-sha256 HEX
//
// A room is named by its chat-list title, but KakaoTalk may title its window
// differently: a two-person group can show one of the names, or nothing. When
// the title does not single out the window, `open` adds "window":N, the
// WindowServer number of the room's window, and `rows`, `press-save`,
// `scroll-bottom`, `close`, `read`, `download-photo`, `export-text` and `expand` take it as
// `--window N`. With it, "the window titled exactly the room" below is the
// one standard window, not the main window, whose frame is that window's now
// (a number has no public link to an accessibility element) and whose title
// still fits the room's as for `open` below; none, or more than one, is
// refused. `read` then prints the given title as "chat".
// `open` ties a window to the room only by its own Return on the one matching
// row: the single chat window that appears after it, else the chat window
// that becomes the key window; its title must be the row's, one of the row's
// comma-separated parts, and hold for a second. More than one new
// window or any other title is `[REFUSED]`, and nothing more is posted. Opening
// a room can also make KakaoTalk rename its chat-list row (seen on groups not
// opened for a long time); that refusal names the row's new title. A
// window that was already open is taken by title alone only when it has the
// exact title and that title is not one part of another row's.
// `send` takes no `--window` and still needs the exact window title.
//
// `open <title> [--kind direct|group]` prints {"ok":true,"title":..,
// "opened":bool,"strategy":..,"tried":[..],"unreadable_rows":N,"rescans":N,
// "scan_ms":N,"passes_ms":[N,..],"list_rows":N,"activation_ms":N[,"kind":..]}
// (unreadable_rows:
// rows whose first read failed and had to be read again; rescans: 1 when
// rows still unreadable made it read the whole chat list once more;
// scan_ms: time in whole-list passes, all summed; passes_ms: each
// pass's time in order, the first, the rescan, the re-plan; list_rows: the
// rows in the list the plan used; activation_ms: from the first
// activation call that ran to the last read that found KakaoTalk
// frontmost); every refusal or failure raised
// after the first pass ends with `(…; scan N ms)` or `(scan N ms)`;
// `open`'s focus check (`send` makes it too, before its window list
// and its close press, and then opens the same way): `requireFrontmost`
// after each activation call: when KakaoTalk is running, right after the
// first `activate`, before the main-window lookup; and again after the
// AXRaise of the main window and the second `activate` (the only one when
// the lookup had to launch KakaoTalk). Both come before any chat-list pass
// and any input, the search dismissal included. Window: none for the first
// (the window list may read empty while KakaoTalk is not frontmost), the
// main window just raised for the second. Focus: KakaoTalk frontmost, read
// with `kakaoFrontmost` every 100 ms for up to 2 s. Input: none; reads
// only. Effect: frontmost goes on; otherwise it fails with
// `[NOT_FRONTMOST] KakaoTalk is not frontmost (focused: <name> <bundle id>):
// quit or dismiss the app holding focus, then retry` (`unknown` when the
// holder cannot be read): nothing about the room was read or acted on, so
// it is an environment block the relay retries and then blocks the cycle
// on, not a refusal. Never: activate again, post any
// input, or read the window or chat list after it. The check at the input
// guard is unchanged: `[REFUSED] KakaoTalk is not frontmost (...)`, final
// for the room;
// `read <title> --limit N` waits, with no input, up to 4 s for the rendered
// transcript and prints {"chat":..,"fetched_at":..,"rows":[..],
// "transcript":{..},"viewport_rows":N,"viewport_readable":N,"ready":bool,
// "ready_wait_ms":N,"polls":N,"framed_rows":N,"populated_rows":N,
// "dead_items":N,"rows_sha256":HEX} (the dumped rows inside the
// viewport and the readable ones among them; whether the printed dump has
// the rendered shape, the wait after the first dump (0 when it was
// rendered), the dumps made, and the printed dump's counts; the
// printed rows' `rowsFingerprint`, over their AXTextArea values only);
// `send` opens the room the same way, writes the text (stdin, UTF-8) into
// its message input, presses Send once and prints {"ok":true,"sent":true,
// "title":..,"strategy":..} once the transcript shows the new row, else
// `[SEND_UNVERIFIED]`. `send-image` is not implemented
// (`[UNSUPPORTED]`).
// `scroll-bottom` prints {"ok":true,"moved":true|false|null,"scrollable":bool}
// (scrollable false: the transcript fits, nothing was sent). Refusals (an input
// guard's, or not exactly one matching row)
// are `[REFUSED]`, `[AMBIGUOUS]`, `[SEARCH_MISS]` (no row) and
// `[SEARCH_ACTIVE]` errors: final for the room in the relay's cycle.
// `press-save` prints {"ok":true}, or {"ok":true,"dialog":{"owner":"sheet"|
// "window","role":..,"subrole":..,"titled":..,"texts":[..],"buttons":[..]},
// "snapshot":..} when a sheet on the room window or a new window `isModal`
// accepts (a sheet, or a titled AXDialog) showed within 1.5 s of the press.
// A new window or a new main-window sheet that is not a dialog is
// reported the same way as "observed" instead, for the record only. With
// `--snapshot-dir` a redacted `dialog-*` snapshot of it is saved there (2 s
// at most, newest 20 kept; an observed one's title is redacted too). Nothing
// in it is pressed, cancelled or closed, with one exception:
// `--accept-nonfriend-warning` answers the non-friend download warning
// observed in the English UI. Window: the room window this call pressed
// Save in (the one standard window titled exactly the room). Precondition:
// the dialog is an AXSheet of that window, absent before the press (the
// Save is pressed only after a read of that window succeeded and found no
// sheet), whose direct children are exactly the AXStaticText "This user is
// not on your friends list. Do you still want to download this file?" (NFC,
// trimmed), an AXButton `Cancel` and an AXButton `OK`, in that order
// (`nonFriendWarningOK`, read again right before the input). Input: one
// AXPress on that `OK`. Focus: none needed (AXPress acts on the element;
// `press-save` does not activate KakaoTalk). Effect: a read of the window
// finds no sheet within 2 s (polled, no input; a failed read is not "gone");
// the reply adds "confirmed":true and no snapshot is taken, or
// "confirmed":false when the press failed or the sheet was not seen gone.
// Never: press `Cancel`, press anything on any other shape (no "confirmed"
// then), press twice or press anything more after a false.
// `press-save` and `scroll-bottom` refuse with `[REFUSED] a dialog is open on
// the room's window` right before their input while the room window has a
// sheet, any KakaoTalk window counts under `isModal` or any KakaoTalk window
// is an AXDialog, titled or not (`dialogRefusal`); `close` refuses the
// same way while the window it would close has a sheet. A window whose
// children cannot be read counts as having one, and a window list or a
// window role that cannot be read as a modal window; when only such a
// failed read refuses, the text adds ` (a read failed)`. `press-save` also
// refuses (`[REFUSED]`, `roomWindowRefusal`) unless exactly one standard
// window, not the main window, is titled exactly the room.
// `expand <title> --index N --limit N --rows-sha256 HEX --preview-sha256 HEX`
// reads a long message's whole text. KakaoTalk shows a long text
// message as its first 500 characters plus `…`; the rest shows only in a
// window opened from the bubble. Run only on the window a `read
// --keep-window` left open, with that read's `--limit` and `rows_sha256` and
// a row `index` from its dump. `--preview-sha256` is the lowercase hex
// SHA-256 of the preview's NFC UTF-8 (`sha256Hex`): no message text goes in
// the arguments, and none in any error. Every error before the press is
// `[REFUSED]` (bad arguments included). Rows: the read's rows
// (`readRowCount`), walked as `read` dumps them, must give `--rows-sha256`
// (`rowsFingerprint`), else `[REFUSED] the room's rows changed since the
// read`, no input: two long messages may share a preview, and a row added
// or removed since the read moves `index`. Window: the one
// standard window titled exactly the room (`roomWindowRefusal`, before the
// target is read), with no sheet, no KakaoTalk window under `isModal` and no
// KakaoTalk AXDialog window at all (`expandRefusal`, read again with checked
// reads right before the press); else `[REFUSED]`, no input. Focus: none
// needed (AXPress acts on the element; nothing activates KakaoTalk). Target:
// row `index` of those rows, whose one AXTextArea
// ending with `…` has a value (NFC) whose hash is HEX, and exactly one
// untitled, undescribed AXButton whose top is within 2 points of that text
// area's bottom, whose x range contains the text area's and which is 30 to
// 40 points high (`expandTarget`); any mismatch is `[REFUSED]`, no input.
// Input 1: one AXPress on that button. Expected: within 2 s exactly one new
// window of the process, an AXWindow with subrole AXDialog titled `Window`
// (`isExpandDialog`), whose AXTextArea value starts with that text area's
// value without its `…` and is longer (`expandedText`). Input 2: one AXPress
// on that dialog's AXCloseButton, whether its text matched or not. Expected:
// within 1 s the dialog is gone and the window count is what it was before
// the press. Every window read after the press is checked: a failed read is
// never "no new window" or "gone". Output: {"ok":true,"text":<full text,
// NFC>,"dialog_ms":N} (N: from the press to the dialog seen). A dialog seen
// gone whose text did not match is `[EXPAND_MISMATCH]`, never returned. Any
// other outcome after the press (`expandOutcome`) may have left a window
// open: a dialog not seen gone is `[DIALOG_LEFT_OPEN]`; no dialog seen
// (nothing new, new windows of any other shape or number, or failed reads;
// nothing is pressed on those) is `[EXPAND_UNCERTAIN]`. The relay treats
// only `[REFUSED]` and `[EXPAND_MISMATCH]` as certain: every other failure
// (those two tags, any other or none, a crash, a timeout) blocks the cycle,
// and its chats-tab guard keeps it blocked while any KakaoTalk AXDialog
// window is open.
// Never: press any other button (the dialog's two 32 x 32 buttons
// included), post a key (Escape hides the main window), press twice,
// retry after a refusal, an uncertain outcome or a mismatch, or act on a
// window this press did not open.
// `status` prints {"ok":true,"granted":..,"running":..,"launched":..,
// "main_window":..,"chat_ui":..,"logged_in":..,"locked":..,"snapshot":..}
// (only {"ok":true,"granted":false} when ungranted) and exits 0 whatever
// state KakaoTalk is in.
//
// Build: helpers/agent-kakao-driver/build.sh (a Swift package: this executable
// is the AX shell, DriverCore holds the pure decisions, `swift test` tests them).

import AppKit
import ApplicationServices
import CoreServices
import DriverCore
import Foundation

// MARK: - Output

func emit(_ object: [String: Any]) {
    guard
        let data = try? JSONSerialization.data(
            withJSONObject: object, options: [.sortedKeys, .withoutEscapingSlashes]),
        let line = String(data: data, encoding: .utf8)
    else { return }
    print(line)
}

/// Diagnostics that must not pollute the single stdout JSON line.
func note(_ message: String) {
    FileHandle.standardError.write(Data("agent-kakao-driver: \(message)\n".utf8))
}

func fail(_ message: String) -> Never {
    emit(["error": message])
    exit(1)
}

// MARK: - Arguments

/// Positional arguments plus the flags the subcommands take.
struct Args {
    let command: String
    let positional: [String]
    let last: Int?
    let limit: Int?
    let keepWindow: Bool
    let kind: String?
    let snapshotDir: String?
    /// `press-save`: answer the observed non-friend download warning.
    let acceptNonfriendWarning: Bool
    /// `open`'s window number, for a room whose window has another title.
    let window: Int?
    /// `send`, test only: seconds to sleep right before the last guard read
    /// before the press.
    let pauseBeforePress: Double?

    static func parse(_ argv: [String]) -> Args {
        let command = argv.count > 1 ? argv[1] : ""
        let leading = leadingRoomTitle(command: command, arguments: Array(argv.dropFirst().dropFirst()))
        var positional = leading.title.map { [$0] } ?? []
        var last: Int?
        var limit: Int?
        var keepWindow = false
        var kind: String?
        var snapshotDir: String?
        var acceptNonfriendWarning = false
        var window: Int?
        var pauseBeforePress: Double?
        var rest = leading.remaining.makeIterator()
        while let arg = rest.next() {
            switch arg {
            case "--last": last = rest.next().flatMap(Int.init)
            case "--limit": limit = rest.next().flatMap(Int.init)
            case "--keep-window": keepWindow = true
            case "--kind": kind = rest.next() ?? ""
            case "--snapshot-dir":
                guard let dir = rest.next() else { fail("--snapshot-dir needs a directory") }
                snapshotDir = dir
            case "--accept-nonfriend-warning": acceptNonfriendWarning = true
            case "--window":
                guard let number = rest.next().flatMap(Int.init) else {
                    fail("[REFUSED] --window needs a window number")
                }
                window = number
            case "--pause-before-press":
                guard let seconds = rest.next().flatMap(Double.init), seconds >= 0 else {
                    fail("--pause-before-press needs a number of seconds")
                }
                pauseBeforePress = seconds
            default: positional.append(arg)
            }
        }
        return Args(
            command: command, positional: positional, last: last, limit: limit,
            keepWindow: keepWindow, kind: kind, snapshotDir: snapshotDir,
            acceptNonfriendWarning: acceptNonfriendWarning, window: window,
            pauseBeforePress: pauseBeforePress)
    }

    /// `--kind`, for `open` and `send`.
    func roomKind() -> RowKind? {
        guard let raw = kind else { return nil }
        guard let parsed = RowKind(rawValue: raw) else { fail("\(command): --kind must be direct or group") }
        return parsed
    }

    func title(_ index: Int = 0, default fallback: String? = nil) -> String {
        if index < positional.count { return positional[index] }
        guard let fallback else { fail("\(command): missing window title") }
        return fallback
    }
}

// MARK: - Accessibility basics

/// Read-only attribute access. Only role/title/value/description/children are
/// ever asked for on the hot path: a size or action query per element is what
/// made the AppleScript walk minutes long.
func attribute(_ element: AXUIElement, _ name: String) -> CFTypeRef? {
    var value: CFTypeRef?
    guard AXUIElementCopyAttributeValue(element, name as CFString, &value) == .success else {
        return nil
    }
    return value
}

func text(_ element: AXUIElement, _ name: String) -> String? {
    guard let value = attribute(element, name) as? String, !value.isEmpty else { return nil }
    return value
}

func elements(_ element: AXUIElement, _ name: String) -> [AXUIElement] {
    attribute(element, name) as? [AXUIElement] ?? []
}

/// One IPC round trip for a whole attribute set. Reading role + value +
/// description + geometry + children one attribute at a time is what makes a
/// full transcript walk take half a minute; here it is one call per element.
/// Attributes the element does not have come back as an `AXValue` holding an
/// `AXError` and are dropped.
func multiAttrs(_ element: AXUIElement, _ names: [String]) -> [String: AnyObject] {
    checkedAttrs(element, names, timeoutFails: false) ?? [:]
}

/// `multiAttrs` that tells a failed read from an element lacking an
/// attribute: nil when the call itself failed (a timeout, an invalid element)
/// or, with `timeoutFails`, one attribute came back as a timeout.
func checkedAttrs(_ element: AXUIElement, _ names: [String], timeoutFails: Bool = true)
    -> [String: AnyObject]?
{
    try? readAttrs(element, names, timeoutFails: timeoutFails).get()
}

/// A strict read tolerates only absent or unsupported optional attributes.
/// The caller must still check required values and their types.
func readAttrs(
    _ element: AXUIElement, _ names: [String], timeoutFails: Bool = true, strict: Bool = false
) -> Result<[String: AnyObject], AXReadFailure>
{
    readAttributeBatch(element, names, timeoutFails: timeoutFails, strict: strict, collectFailures: false)
        .map(\.values)
}

/// Only the file row walk needs the successful values alongside any failed
/// attributes. All other reads still stop at the first error.
private func readAttributeBatch(
    _ element: AXUIElement, _ names: [String], timeoutFails: Bool = true,
    strict: Bool, collectFailures: Bool, allowUnsupported: Bool = true
) -> Result<AXAttributeBatch, AXReadFailure> {
    var raw: CFArray?
    let status = AXUIElementCopyMultipleAttributeValues(
        element, names as CFArray, AXCopyMultipleAttributeOptions(), &raw)
    guard status == .success else { return .failure(AXReadFailure(kind: axErrorName(status))) }
    guard let values = raw as? [AnyObject], values.count == names.count else {
        return .failure(AXReadFailure(kind: "malformed reply"))
    }
    var out: [String: AnyObject] = [:]
    var failures: [AXReadFailure] = []
    for (index, name) in names.enumerated() {
        let value = values[index]
        if CFGetTypeID(value) == AXValueGetTypeID() {
            let boxed = unsafeBitCast(value, to: AXValue.self)
            if AXValueGetType(boxed) == .axError {
                var error = AXError.success
                let decoded = AXValueGetValue(boxed, .axError, &error)
                let absent = error == .noValue || (allowUnsupported && error == .attributeUnsupported)
                if (strict && (!decoded || !absent)) || (timeoutFails && error == .cannotComplete)
                {
                    let kind = strict && !decoded ? "malformed AX error" : axErrorName(error)
                    let failure = AXReadFailure(kind: kind, attribute: name)
                    guard collectFailures else { return .failure(failure) }
                    failures.append(failure)
                }
                continue
            }
        }
        out[name] = value
    }
    return .success(AXAttributeBatch(values: out, failures: failures))
}

/// A short name for an AX error, for refusals and logs.
func axErrorName(_ error: AXError) -> String {
    switch error {
    case .invalidUIElement: return "invalid element"
    case .cannotComplete: return "cannot complete"
    case .failure: return "failure"
    case .illegalArgument: return "illegal argument"
    case .attributeUnsupported: return "attribute unsupported"
    case .noValue: return "no value"
    case .notImplemented: return "not implemented"
    case .apiDisabled: return "api disabled"
    default: return "other code \(error.rawValue)"
    }
}

func role(_ element: AXUIElement) -> String { text(element, "AXRole") ?? "" }
func subrole(_ element: AXUIElement) -> String { text(element, "AXSubrole") ?? "" }
func children(_ element: AXUIElement) -> [AXUIElement] { elements(element, "AXChildren") }

func axElement(_ value: CFTypeRef?) -> AXUIElement? {
    guard let value, CFGetTypeID(value) == AXUIElementGetTypeID() else { return nil }
    return (value as! AXUIElement)
}

/// Poll `done` every 100 ms for up to `seconds`.
func waitFor(_ seconds: Double, _ done: () -> Bool) -> Bool {
    let deadline = Date().addingTimeInterval(seconds)
    while !done() {
        if Date() >= deadline { return false }
        usleep(100_000)
    }
    return true
}

struct Frame {
    let x: Double, y: Double, w: Double, h: Double
    var json: [String: Any] { ["x": x, "y": y, "w": w, "h": h] }
    var center: CGPoint { CGPoint(x: x + w / 2, y: y + h / 2) }
}

func boxedValue(_ value: AnyObject?, _ type: AXValueType) -> AXValue? {
    guard let value, CFGetTypeID(value) == AXValueGetTypeID() else { return nil }
    let boxed = unsafeBitCast(value, to: AXValue.self)
    return AXValueGetType(boxed) == type ? boxed : nil
}

extension Frame {
    var rect: CGRect { CGRect(x: x, y: y, width: w, height: h) }
}

func frame(_ attrs: [String: AnyObject]) -> Frame? {
    var origin = CGPoint.zero
    var size = CGSize.zero
    guard let position = boxedValue(attrs["AXPosition"], .cgPoint),
        let extent = boxedValue(attrs["AXSize"], .cgSize),
        AXValueGetValue(position, .cgPoint, &origin), AXValueGetValue(extent, .cgSize, &size)
    else { return nil }
    return Frame(
        x: Double(origin.x), y: Double(origin.y), w: Double(size.width), h: Double(size.height))
}

func frame(_ element: AXUIElement) -> Frame? {
    frame(multiAttrs(element, ["AXPosition", "AXSize"]))
}

func runningKakao() -> NSRunningApplication? {
    NSWorkspace.shared.runningApplications.first {
        $0.bundleIdentifier?.lowercased().contains("kakaotalk") == true
            || $0.localizedName == "KakaoTalk"
    }
}

func kakaoApp() -> NSRunningApplication {
    guard let app = runningKakao() else { fail("KakaoTalk is not running") }
    return app
}

/// Whether KakaoTalk is frontmost, read live through AX: NSWorkspace's answer
/// goes stale in a process with no run loop, and the system-wide
/// AXFocusedApplication can read nil, in which case KakaoTalk's own
/// AXFrontmost answers.
func kakaoFrontmost(_ running: NSRunningApplication) -> Bool {
    var pid: pid_t = 0
    if let focused = axElement(attribute(AXUIElementCreateSystemWide(), "AXFocusedApplication")),
        AXUIElementGetPid(focused, &pid) == .success
    {
        return pid == running.processIdentifier
    }
    let app = AXUIElementCreateApplication(running.processIdentifier)
    return (attribute(app, "AXFrontmost") as? Bool) == true
}

/// What holds focus, for a not-frontmost refusal: the system-wide
/// AXFocusedApplication's name and bundle id; nil when it cannot be read.
/// A read only, never an input.
func focusedAppDescription() -> String? {
    var pid: pid_t = 0
    guard let focused = axElement(attribute(AXUIElementCreateSystemWide(), "AXFocusedApplication")),
        AXUIElementGetPid(focused, &pid) == .success,
        let app = NSRunningApplication(processIdentifier: pid)
    else { return nil }
    let parts = [app.localizedName, app.bundleIdentifier].compactMap { $0 }.filter { !$0.isEmpty }
    return parts.isEmpty ? nil : parts.joined(separator: " ")
}

/// Whether `window` is `app`'s key window.
func isKeyWindow(_ window: AXUIElement, of app: AXUIElement) -> Bool {
    axElement(attribute(app, "AXFocusedWindow")).map { CFEqual($0, window) } ?? false
}

/// After an activation, read (no input, no activation of its own)
/// whether KakaoTalk is frontmost every 100 ms for up to 2 s, and fail with
/// `[NOT_FRONTMOST]` if it never is.
func requireFrontmost(_ running: NSRunningApplication) {
    let frontmost = waitFor(2) { kakaoFrontmost(running) }
    if let failure = preScanFocusFailure(
        kakaoFrontmost: frontmost, focusedApp: frontmost ? nil : focusedAppDescription())
    {
        fail(failure)
    }
}

func activate(_ app: NSRunningApplication) {
    if #available(macOS 14.0, *) {
        app.activate()
    } else {
        app.activate(options: [.activateIgnoringOtherApps])
    }
    usleep(150_000)
}

/// Per-message timeout for `open` and `read`: a stalled KakaoTalk (15-60 s AX
/// freezes are routine here) then costs one call, not the whole run. It is
/// deliberately NOT applied to the file-pass commands: there a timed-out
/// `AXChildren` reads back as an empty row list, and silently reporting "no
/// files in this room" is worse than waiting.
let nativeMessagingTimeout: Float = 2.0

func appElement(_ app: NSRunningApplication, timeout: Float = 0) -> AXUIElement {
    let element = AXUIElementCreateApplication(app.processIdentifier)
    if timeout > 0 { AXUIElementSetMessagingTimeout(element, timeout) }
    return element
}

func kakaoElement(timeout: Float = 0) -> AXUIElement {
    guard AXIsProcessTrusted() else {
        fail("accessibility permission is not granted for agent-kakao-driver")
    }
    return appElement(kakaoApp(), timeout: timeout)
}

func window(titled title: String, in app: AXUIElement) -> AXUIElement? {
    let wanted = nfc(title)
    return elements(app, "AXWindows").first { nfc(text($0, "AXTitle") ?? "") == wanted }
}

func isStandardWindow(_ element: AXUIElement) -> Bool {
    subrole(element) == "AXStandardWindow"
}

func mainWindow(in app: AXUIElement) -> AXUIElement? {
    elements(app, "AXWindows").first {
        text($0, "AXTitle") == "KakaoTalk" && isStandardWindow($0)
    }
}

/// KakaoTalk's on-screen windows as the window server lists them: number and
/// frame, which need no Screen Recording permission.
func serverWindows(of app: AXUIElement) -> [(number: Int, frame: CGRect)] {
    var pid: pid_t = 0
    guard AXUIElementGetPid(app, &pid) == .success else { return [] }
    let options: CGWindowListOption = [.optionOnScreenOnly, .excludeDesktopElements]
    let list = CGWindowListCopyWindowInfo(options, kCGNullWindowID) as? [[String: Any]] ?? []
    return list.compactMap { info in
        guard info[kCGWindowOwnerPID as String] as? Int == Int(pid),
            info[kCGWindowLayer as String] as? Int == 0,
            let number = info[kCGWindowNumber as String] as? Int,
            let bounds = info[kCGWindowBounds as String] as? NSDictionary,
            let frame = CGRect(dictionaryRepresentation: bounds)
        else { return nil }
        return (number, frame)
    }
}

/// A window's title: empty when it has none, nil when it cannot be read.
/// `text` returns nil for both.
func readWindowTitle(_ window: AXUIElement) -> String? {
    attribute(window, "AXTitle") as? String
}

/// The windows among `windows` that are the room's: those titled exactly
/// `title`, or with `number` (from `open`) the chat windows with that
/// window's frame and a title that fits. Callers act only on exactly one.
func roomWindows(
    _ title: String, number: Int?, among windows: [AXUIElement], in app: AXUIElement
) -> [AXUIElement] {
    guard let number else {
        let wanted = nfc(title)
        return windows.filter { nfc(text($0, "AXTitle") ?? "") == wanted }
    }
    guard let wanted = serverWindows(of: app).first(where: { $0.number == number })?.frame else { return [] }
    return windows.filter { window in
        let shown = readWindowTitle(window)
        return isStandardWindow(window) && shown != "KakaoTalk" && windowTitleFits(shown, title: title)
            && frame(window).map { sameFrame($0.rect, wanted) } ?? false
    }
}

func roomWindows(_ title: String, number: Int?, in app: AXUIElement) -> [AXUIElement] {
    roomWindows(title, number: number, among: elements(app, "AXWindows"), in: app)
}

func requireWindow(_ title: String, in app: AXUIElement) -> AXUIElement {
    guard let window = window(titled: title, in: app) else {
        fail("no KakaoTalk window titled \"\(title)\"")
    }
    return window
}

/// Depth-bounded search for the first descendant with `wanted` as its role.
func firstDescendant(of element: AXUIElement, role wanted: String, depth: Int = 0)
    -> AXUIElement?
{
    if depth > 8 { return nil }
    for child in children(element) {
        if role(child) == wanted { return child }
        if let found = firstDescendant(of: child, role: wanted, depth: depth + 1) { return found }
    }
    return nil
}

/// The first `AXTable` under the window's first scroll area: the transcript in
/// a chat window, the chat list (or the search results) in the main window.
func firstTable(in window: AXUIElement) -> AXUIElement? {
    guard let scroll = firstDescendant(of: window, role: "AXScrollArea") else { return nil }
    return firstDescendant(of: scroll, role: "AXTable")
}

func messageTable(_ window: AXUIElement) -> AXUIElement {
    guard let table = firstTable(in: window) else {
        fail("no message table in this window")
    }
    return table
}

// MARK: - Rows

/// Rows in tree order, parent before its nested rows, each nested row its own
/// entry — the index is the position in this flattened list and is the handle
/// `press-save` takes.
func flattenRows(_ element: AXUIElement, depth: Int = 0) -> [AXUIElement] {
    if depth > 6 { return [] }
    var out: [AXUIElement] = []
    for child in children(element) where role(child) == "AXRow" {
        out.append(child)
        out.append(contentsOf: flattenRows(child, depth: depth + 1))
    }
    return out
}

func rowInfo(_ row: AXUIElement) -> RowInfo<AXUIElement> {
    readFileRow(row) { readAttributeBatch($0, $1, strict: true, collectFailures: true) }
}

// MARK: - Subcommands

func commandRows(_ args: Args) {
    let app = kakaoElement()
    let window: AXUIElement
    if args.window == nil {
        window = requireWindow(args.title(), in: app)
    } else {
        let found = roomWindows(args.title(), number: args.window, in: app)
        if let problem = roomWindowRefusal(found.map(windowSummary)) { fail(problem) }
        window = found[0]
    }
    let table = messageTable(window)
    let transcript = firstDescendant(of: window, role: "AXScrollArea").flatMap { frame($0) }
    let roots = children(table).filter { role($0) == "AXRow" }
    let groups = roots.map { [$0] + flattenRows($0) }
    let count = groups.reduce(0) { $0 + $1.count }
    let start = args.last.map { max(0, count - max(0, $0)) } ?? 0
    var index = 0
    for (messageIndex, group) in groups.enumerated() {
        let root = group[0]
        // Same logical message boundary as read: nested attachment rows are
        // part of their parent. Each Save still uses its own flattened index.
        var items: [[String: Any]] = []
        dumpItems(children(root), depth: 1, into: &items)
        for row in group {
            defer { index += 1 }
            if index < start { continue }
            let info = rowInfo(row)
            var payload: [String: Any] = [
                "index": index,
                "texts": info.texts,
                "buttons": info.buttons,
                "has_save": !info.saveButtons.isEmpty,
                "complete": info.complete,
                "image": info.image,
                "message_index": messageIndex,
                "items": items,
            ]
            if let incomplete = info.incomplete { payload["incomplete"] = incomplete }
            if let box = frame(root) { payload["frame"] = box.json }
            if let box = transcript { payload["transcript"] = box.json }
            emit(payload)
        }
    }
}

func commandPressSave(_ args: Args) {
    struct ExpectedFile: Decodable {
        let name: String
        let size_label: String
    }
    guard args.positional.count == 2, let index = checkedSaveIndex(args.positional[1]),
        let expected = try? JSONDecoder().decode(
            ExpectedFile.self, from: FileHandle.standardInput.readDataToEndOfFile()),
        !expected.name.isEmpty, !expected.size_label.isEmpty
    else {
        fail("[REFUSED] press-save requires v2:INDEX and file name and size on stdin. Update the relay.")
    }
    let title = nfc(args.title())
    let app = kakaoElement()
    // The window list the room's window is found in is also what tells a
    // window the press opens apart from the ones already there. The
    // Save goes only to the one standard window titled exactly the room.
    let before = elements(app, "AXWindows")
    let titled = roomWindows(title, number: args.window, among: before, in: app)
    if let problem = roomWindowRefusal(titled.map(windowSummary)) {
        fail("[REFUSED] \(problem) ('\(title)')")
    }
    let window = titled[0]
    let main = mainWindow(in: app)
    let mainHadSheet = main.map { sheet(of: $0) != nil } ?? false
    let rows = flattenRows(messageTable(window))
    let changed = "[SAVE_ROW_CHANGED] file row no longer matches"
    guard index < rows.count else { fail(changed) }
    let info = rowInfo(rows[index])
    guard let button = info.saveButton,
        matchesSaveTarget(texts: info.texts, name: expected.name, size: expected.size_label)
    else { fail(changed) }
    if let problem = dialogGuard(window, in: app) { fail("[REFUSED] \(problem) ('\(title)')") }
    // The last read before the Save: a room window read with no sheet, so
    // any sheet seen after the press is new (the warning's precondition).
    if let problem = dialogRefusal(roomHasSheet: sheetState(of: window), windows: []) {
        fail("[REFUSED] \(problem) ('\(title)')")
    }
    let result = AXUIElementPerformAction(button, "AXPress" as CFString)
    if result == .cannotComplete { fail("[TIMEOUT] Save may have been pressed") }
    guard result == .success else { fail("pressing Save on row \(index) failed") }
    // A Save on a file from a non-friend can open a confirmation dialog,
    // observed as a sheet on the room's window; a new window `isModal`
    // accepts counts too. Any other new window, or a new sheet on the main
    // window, is recorded as "observed" in case a dialog has that shape.
    // Only read, with no input; the operator answers it, unless it is the
    // observed warning and the flag is on (`acceptNonFriendWarning`).
    // ponytail: fixed 1.5 s watch; lengthen it if a dialog is seen to show later.
    var dialog: (owner: String, element: AXUIElement)?
    var observed: (owner: String, element: AXUIElement)?
    _ = waitFor(1.5) {
        if let attached = sheet(of: window) {
            dialog = ("sheet", attached)
            return true
        }
        for opened in newWindows(
            before: before, after: elements(app, "AXWindows"), same: { CFEqual($0, $1) })
        {
            if isModal(windowSummary(opened)) {
                dialog = ("window", opened)
                return true
            }
            if observed == nil { observed = ("window", opened) }
        }
        if observed == nil, !mainHadSheet, let main, let attached = sheet(of: main) {
            observed = ("main_sheet", attached)
        }
        return false
    }
    let shown = dialog.map { ("dialog", $0) } ?? observed.map { ("observed", $0) }
    guard let shown else { return emit(["ok": true]) }
    var reply: [String: Any] = ["ok": true, shown.0: dialogSummary(shown.1.element, owner: shown.1.owner)]
    if args.acceptNonfriendWarning, shown.0 == "dialog",
        let confirmed = acceptNonFriendWarning(shown.1, on: window)
    {
        reply["confirmed"] = confirmed
    }
    // Short: the relay bounds the whole press-save call. An accepted
    // warning gets none, so the newest-20 pool keeps the dialogs that wait.
    if reply["confirmed"] as? Bool != true, let dir = args.snapshotDir,
        let path = saveSnapshot(
            [shown.1.element], in: dir, seconds: 2, prefix: "dialog", hideTitles: shown.0 == "observed")
    {
        reply["snapshot"] = path
    }
    emit(reply)
}

/// `press-save --accept-nonfriend-warning`, after the dialog's summary
/// is read (its snapshot is taken after, unless this returns true). Window:
/// `window`, the room window the Save was pressed in. Focus: none needed,
/// AXPress acts on the element, and nothing activates KakaoTalk.
/// Precondition: `dialog` is that window's sheet, still attached now (new:
/// `press-save` read the window with no sheet right before the Save), and
/// its direct children, read now, match `nonFriendWarningOK`; nil otherwise,
/// with nothing pressed. Input: one AXPress on its `OK`. Effect: true once a
/// read of the window succeeds and finds no sheet (`sheetGone`), polled for
/// 2 s with no input; false if the press failed or no such read came. Never
/// `Cancel`, never a second press.
func acceptNonFriendWarning(_ dialog: (owner: String, element: AXUIElement), on window: AXUIElement)
    -> Bool?
{
    let attached = sheet(of: window).map { CFEqual($0, dialog.element) } ?? false
    let items = children(dialog.element)
    let pairs = items.map { child -> (role: String, text: String) in
        let attrs = multiAttrs(child, ["AXRole", "AXValue", "AXTitle"])
        let childRole = attrs["AXRole"] as? String ?? ""
        return (childRole, attrs[childRole == "AXStaticText" ? "AXValue" : "AXTitle"] as? String ?? "")
    }
    guard
        let ok = nonFriendWarningOK(
            role: role(dialog.element), onPressedWindow: dialog.owner == "sheet" && attached,
            presentBefore: false, children: pairs)
    else { return nil }
    return AXUIElementPerformAction(items[ok], "AXPress" as CFString) == .success
        && waitFor(2) { sheetGone(sheetState(of: window)) }
}

/// `dialogRefusal` read now: `window`'s sheet and every KakaoTalk
/// window's shape, with checked reads (a failed one refuses). Each input
/// command calls it right before its input.
func dialogGuard(_ window: AXUIElement, in app: AXUIElement) -> String? {
    let windows = checkedAttrs(app, ["AXWindows"])?["AXWindows"] as? [AXUIElement]
    return dialogRefusal(roomHasSheet: sheetState(of: window), windows: windows?.map(modalSummary))
}

/// What `isModal` reads of a window (role, subrole, title), or nil when the
/// read failed or came back without a role.
func modalSummary(_ window: AXUIElement) -> WindowSummary? {
    guard let attrs = checkedAttrs(window, ["AXRole", "AXSubrole", "AXTitle"]),
        let role = attrs["AXRole"] as? String
    else { return nil }
    return WindowSummary(
        role: role, subrole: attrs["AXSubrole"] as? String, title: attrs["AXTitle"] as? String)
}

/// A window's attached sheet: its first direct AXSheet child, where
/// `windowSummary` looks for the main window's. Finding one only: a
/// failed read is nil here too, so gates read `sheetState` instead.
func sheet(of window: AXUIElement) -> AXUIElement? {
    children(window).first { role($0) == "AXSheet" }
}

/// `sheetPresent` read now: nil when `window`'s children or one of
/// their roles could not be read, which no gate may take as "no sheet".
func sheetState(of window: AXUIElement) -> Bool? {
    guard let kids = checkedAttrs(window, ["AXChildren"])?["AXChildren"] as? [AXUIElement] else {
        return sheetPresent(childRoles: nil)
    }
    return sheetPresent(childRoles: kids.map { checkedAttrs($0, ["AXRole"])?["AXRole"] as? String })
}

/// What a dialog shows: its role and subrole, whether it has a title
/// (not the title: it may be a room's), the values of its static texts and
/// text areas, and its buttons' titles (else descriptions), in tree order;
/// depth 6, 200 elements and 20 of each at most. Tables, lists and outlines
/// are not entered: their contents are room titles and messages.
func dialogSummary(_ dialog: AXUIElement, owner: String) -> [String: Any] {
    let attrs = multiAttrs(dialog, ["AXRole", "AXSubrole", "AXTitle"])
    var texts: [String] = []
    var buttons: [String] = []
    var budget = 200
    func walk(_ element: AXUIElement, depth: Int) {
        guard depth <= 6 else { return }
        for child in children(element) {
            guard budget > 0, texts.count < 20 || buttons.count < 20 else { return }
            budget -= 1
            let childAttrs = multiAttrs(child, ["AXRole", "AXValue", "AXTitle", "AXDescription"])
            let label = { (name: String) in (childAttrs[name] as? String).flatMap { $0.isEmpty ? nil : $0 } }
            switch childAttrs["AXRole"] as? String {
            case "AXStaticText", "AXTextArea":
                if let value = label("AXValue"), texts.count < 20 { texts.append(value) }
            case "AXButton":
                if let name = label("AXTitle") ?? label("AXDescription"), buttons.count < 20 {
                    buttons.append(name)
                }
            case "AXTable", "AXList", "AXOutline": continue
            default: break
            }
            walk(child, depth: depth + 1)
        }
    }
    walk(dialog, depth: 0)
    return [
        "owner": owner, "role": attrs["AXRole"] as? String ?? "",
        "subrole": (attrs["AXSubrole"] as? String).map { $0 as Any } ?? NSNull(),
        "titled": !((attrs["AXTitle"] as? String) ?? "").trimmingCharacters(in: .whitespaces).isEmpty,
        "texts": texts, "buttons": buttons,
    ]
}

/// `scroll-bottom`: set the transcript's vertical scroll bar
/// `AXValue` to 1 (the bottom; 0 is the top), never a key. As
/// measured, that moves the transcript; End posted to the
/// process did not, because the message input has focus. Nothing is set
/// when the transcript fits (`moved` false, `scrollable` false; a no-bar
/// transcript counts as fitting only when every row is visible and the last
/// row ends inside the viewport, else it is an error). Only the one standard
/// window titled exactly the room is touched (`scrollRefusal`). After the
/// set the transcript re-renders, briefly showing fewer rows, so the command
/// returns once its first visible row and visible count read the same twice
/// 250 ms apart (2 s at most). `moved` is whether the first visible row
/// changed, null when it could not be read. A write KakaoTalk rejects is an
/// error, with what the transcript did, never a silent success. There is no page-up: `rows` lists every loaded row whatever
/// the scroll position, and loading older history would relist rows the
/// files pass has handled.
func commandScrollBottom(_ args: Args) {
    let title = nfc(args.title())
    let app = kakaoElement()
    let running = kakaoApp()
    // KakaoTalk's AX window list reads empty while it is not frontmost.
    activate(running)
    _ = waitFor(1) { !roomWindows(title, number: args.window, in: app).isEmpty }
    let windows = roomWindows(title, number: args.window, in: app)
    let front = kakaoFrontmost(running)
    if let problem = scrollRefusal(
        windows.map(windowSummary), kakaoFrontmost: front,
        focusedApp: front ? nil : focusedAppDescription())
    {
        fail("[REFUSED] \(problem) ('\(title)')")
    }
    guard let area = firstDescendant(of: windows[0], role: "AXScrollArea"),
        let table = firstDescendant(of: area, role: "AXTable")
    else { fail("no message table in this window") }
    guard let view = frame(area), let content = frame(table)?.h else {
        fail("cannot read the transcript's size")
    }
    let before = scrollMark(table)
    let bar = verticalScrollBar(area)
    let rows = tableRows(table)
    let geometry = TranscriptGeometry(
        viewportTop: view.y, viewportHeight: view.h, contentHeight: content,
        rowCount: rows.count, visibleRows: before.visibleRows,
        firstVisibleRow: before.firstVisibleRow,
        lastRowBottom: rows.last.flatMap { frame($0) }.map { $0.y + $0.h },
        hasScrollBar: bar != nil)
    let done = { (moved: Bool?, scrollable: Bool) in
        emit(["ok": true, "moved": moved.map { $0 as Any } ?? NSNull(), "scrollable": scrollable])
    }
    switch scrollDecision(geometry) {
    case .fits: return done(false, false)
    case .fail(let reason): fail(reason)
    case .scroll: break
    }
    guard let bar else { fail("the transcript has no vertical scroll bar") }
    // Right before the input: none under a dialog.
    if let problem = dialogGuard(windows[0], in: app) { fail("[REFUSED] \(problem) ('\(title)')") }
    let status = AXUIElementSetAttributeValue(
        bar, "AXValue" as CFString, NSNumber(value: 1.0) as CFNumber)
    var after = scrollMark(table)
    for _ in 0..<8 {
        usleep(250_000)
        let again = scrollMark(table)
        if again == after { break }
        after = again
    }
    let moved = scrollMoved(before: before, after: after)
    if status != .success {
        fail(
            "setting the transcript's scroll bar to the bottom returned AX error \(status.rawValue)"
                + " (moved: \(moved.map { String($0) } ?? "unknown"))")
    }
    done(moved, true)
}

/// The scroll area's vertical scroll bar: `AXVerticalScrollBar`, else its
/// one vertical `AXScrollBar` child.
func verticalScrollBar(_ area: AXUIElement) -> AXUIElement? {
    axElement(attribute(area, "AXVerticalScrollBar"))
        ?? children(area).first {
            role($0) == "AXScrollBar" && text($0, "AXOrientation") == "AXVerticalOrientation"
        }
}

/// The transcript's first visible row (`AXIndex`) and visible row count.
func scrollMark(_ table: AXUIElement) -> ScrollMark {
    guard let visible = attribute(table, "AXVisibleRows") as? [AXUIElement] else {
        return ScrollMark()
    }
    let first = visible.first.flatMap { (attribute($0, "AXIndex") as? NSNumber)?.intValue }
    return ScrollMark(firstVisibleRow: first, visibleRows: visible.count)
}

/// Press a window's close button and report whether the window went away.
func pressClose(_ window: AXUIElement) -> Bool {
    for child in children(window)
    where role(child) == "AXButton" && text(child, "AXSubrole") == "AXCloseButton" {
        return AXUIElementPerformAction(child, "AXPress" as CFString) == .success
    }
    // Never use AXCancel here: KakaoTalk exposes a generic sharing accessory
    // as an AXWindow/AXDialog, and cancelling it can close the main window.
    return false
}

/// Close one chat window. `closed == 0` with no error means it was already
/// gone, which is the outcome the caller wanted. A window with a sheet, or
/// whose children cannot be read, is not closed: the dialog is the
/// operator's to answer. Only that window's
/// own sheet counts here: a dialog elsewhere would leave every later room's
/// window open, and closing another room's window cannot reach it; the
/// relay skips closing a room still awaiting a confirmation.
func closeWindow(titled title: String, number: Int? = nil, in app: AXUIElement) -> (closed: Int, error: String?) {
    if nfc(title) == "KakaoTalk" {
        return (0, "refusing to close KakaoTalk's main window")
    }
    let found = roomWindows(title, number: number, in: app)
    guard let target = found.first else { return (0, nil) }
    if found.count > 1 {
        return (0, "[REFUSED] \(found.count) windows match the room's ('\(title)')")
    }
    guard isStandardWindow(target) else {
        return (0, "refusing to close non-standard KakaoTalk window \"\(title)\"")
    }
    if let problem = dialogRefusal(roomHasSheet: sheetState(of: target), windows: []) {
        return (0, "[REFUSED] \(problem) ('\(title)')")
    }
    guard pressClose(target) else {
        return (0, "window \"\(title)\" has no close button")
    }
    for _ in 0..<10 {
        if !elements(app, "AXWindows").contains(where: { CFEqual($0, target) }) { return (1, nil) }
        usleep(200_000)
    }
    return (0, "window \"\(title)\" is still open after pressing its close button")
}

func commandClose(_ args: Args) {
    let result = closeWindow(titled: args.title(), number: args.window, in: kakaoElement())
    if let problem = result.error { fail(problem) }
    emit(["ok": true, "closed": result.closed])
}

func searchButton(in main: AXUIElement) -> AXUIElement? {
    children(main).first {
        role($0) == "AXButton" && ["Search", "검색"].contains(text($0, "AXDescription") ?? "")
    }
}

/// The main window's search field, and with it the only reliable "is this
/// window in search mode?" signal: KakaoTalk adds the field to the window
/// only in search mode. It sits directly under the window (measured on
/// KakaoTalk 26.7), so the scan stops at depth 2 — an unbounded
/// `firstDescendant` walk here costs minutes, because when there is no field
/// it visits every chat-list row and every element inside it.
func searchField(in main: AXUIElement, depth: Int = 0) -> AXUIElement? {
    var best: AXUIElement?
    var bestY = Double.infinity
    for child in children(main) {
        let candidate: AXUIElement? =
            role(child) == "AXTextField"
            ? child : (depth < 1 ? searchField(in: child, depth: depth + 1) : nil)
        guard let candidate, (attribute(candidate, "AXEnabled") as? Bool) != false else { continue }
        let y = frame(candidate)?.y ?? .infinity
        if y < bestY {
            best = candidate
            bestY = y
        }
    }
    return best
}

/// Toggle the main window out of search mode. Returns nil when no search
/// field is left, else why it could not be dismissed. Both `close-strays` and
/// `open` end here: a search left open keeps filtering the chat list. Only
/// the Search button is used — Escape can close the whole main window, even
/// when a search field exists.
func dismissSearch(_ main: AXUIElement) -> String? {
    guard searchField(in: main) != nil else { return nil }
    guard let search = searchButton(in: main) else {
        return "cannot dismiss KakaoTalk search safely"
    }
    guard AXUIElementPerformAction(search, "AXPress" as CFString) == .success else {
        return "pressing KakaoTalk Search button failed"
    }
    for _ in 0..<5 {
        if searchField(in: main) == nil { return nil }
        usleep(100_000)
    }
    return "KakaoTalk search field is still open"
}

/// Close every KakaoTalk window except the main one, then leave search mode
/// so a stale search does not keep filtering the chat list. A stray chat or
/// Settings window left behind by a timed-out read can end up frontmost and
/// intercept what the next read does. `search_cleared` is reported for the
/// relay, which has always read it; a search that will not close fails.
func commandCloseStrays() {
    let app = kakaoElement()
    // Measured on KakaoTalk 26.7: for a second or two after a chat window
    // closes the app reports no windows at all, so the guard waits instead of
    // refusing — otherwise every `read` that closes its window is followed by
    // a spurious "no main window" failure.
    var main = mainWindow(in: app)
    var waited = 0
    while main == nil && waited < 15 {
        usleep(200_000)
        main = mainWindow(in: app)
        waited += 1
    }
    guard let main else {
        fail("no standard KakaoTalk main window; refusing to close windows")
    }
    var closed = 0
    for stray in elements(app, "AXWindows")
    where (text(stray, "AXTitle") ?? "") != "KakaoTalk" && isStandardWindow(stray) {
        if pressClose(stray) { closed += 1 }
    }
    if let problem = dismissSearch(main) { fail(problem) }
    emit(["closed": closed, "search_cleared": true])
}

/// A passive check. Never return window titles, labels or raw errors.
func commandTab() {
    guard AXIsProcessTrusted(), let running = runningKakao() else { fail("inspection_failed") }
    let app = appElement(running, timeout: nativeMessagingTimeout)
    guard let tab = tabReader.setupWindowInfo(app: app).tabReply else { fail("inspection_failed") }
    emit(["tab": tab.rawValue])
}

func commandPressChats(_ args: Args) {
    let window = requireWindow(args.title(default: "KakaoTalk"), in: kakaoElement())
    for child in children(window)
    where role(child) == "AXButton" && text(child, "AXIdentifier") == "chatrooms" {
        guard AXUIElementPerformAction(child, "AXPress" as CFString) == .success else {
            fail("pressing the Chats tab failed")
        }
        emit(["ok": true])
        return
    }
    fail("no button with AXIdentifier \"chatrooms\" in \"\(args.title(default: "KakaoTalk"))\"")
}

// MARK: - open

/// A chat-list row's title, read the way the relay reads the `chats` dump
/// (`native::row_title` plus `normalize_ws`): the same walk as `dumpItems`
/// (row children at depth 1 to 4, never inside a button, link or image), and
/// the first static text whose label (value, else title, else description)
/// is not blank, an unread count or a date label, without the room-kind label
/// KakaoTalk 26.11 adds (`shownTitle`); normalized. `untitled`
/// when the row has none, `unreadable` when an AX read failed before the
/// title was found (that row may be anything, a twin too), with the AX
/// error's short name as `failure`. The walk stops at the title, so scanning
/// the whole list (over 1,000 rows) costs a few round trips per row.
func rowTitle(_ row: AXUIElement) -> (read: RowRead, failure: String?) {
    var failure: String?
    func fetch(_ element: AXUIElement, _ names: [String]) -> [String: AnyObject]? {
        switch readAttrs(element, names) {
        case .success(let attrs): return attrs
        case .failure(let error):
            failure = error.kind
            return nil
        }
    }
    func walk(_ elements: [AXUIElement], depth: Int) -> RowRead {
        if depth > 4 { return .untitled }
        for element in elements {
            guard
                let attrs = fetch(
                    element,
                    ["AXRole", "AXValue", "AXTitle", "AXDescription", "AXNumberOfCharacters", "AXChildren"])
            else { return .unreadable }
            let elementRole = attrs["AXRole"] as? String ?? ""
            if elementRole == "AXStaticText", let label = staticLabel(attrs), isRowTitle(label) {
                switch shownTitle(element, attrs, label: label) {
                case .success(let title): return .title(normalizedTitle(title))
                case .failure(let error):
                    failure = error.kind
                    return .unreadable
                }
            }
            if opaqueRoles.contains(elementRole) { continue }
            let inner = walk(attrs["AXChildren"] as? [AXUIElement] ?? [], depth: depth + 1)
            if inner != .untitled { return inner }
        }
        return .untitled
    }
    guard let attrs = fetch(row, ["AXChildren"]) else { return (.unreadable, failure) }
    return (walk(attrs["AXChildren"] as? [AXUIElement] ?? [], depth: 1), failure)
}

/// The title a row's static text shows, without the label in its value
/// (`titleWithoutLabel`). Only a value longer than the shown text costs the
/// extra read. An app that does not offer the shown text keeps the whole
/// value; any other failed read is a failure, since the row may be a twin.
func shownTitle(_ element: AXUIElement, _ attrs: [String: AnyObject], label: String)
    -> Result<String, AXReadFailure>
{
    let characters = attrs["AXNumberOfCharacters"] as? Int
    var range = CFRange(location: 0, length: characters ?? 0)
    guard attrs["AXValue"] as? String == label, valueHasLabel(label, characters: characters),
        let argument = AXValueCreate(.cfRange, &range)
    else { return .success(label) }
    var shown: CFTypeRef?
    let status = AXUIElementCopyParameterizedAttributeValue(
        element, "AXStringForRange" as CFString, argument, &shown)
    switch status {
    case .success: return .success(titleWithoutLabel(label, shown: shown as? String))
    case .attributeUnsupported, .parameterizedAttributeUnsupported, .noValue: return .success(label)
    default: return .failure(AXReadFailure(kind: axErrorName(status)))
    }
}

/// A static text's label as the `chats` dump reads it: its value, else its
/// title, else its description, whichever is first not blank.
func staticLabel(_ attrs: [String: AnyObject]) -> String? {
    ["AXValue", "AXTitle", "AXDescription"].lazy
        .compactMap { attrs[$0] as? String }
        .first { !$0.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty }
}

/// A chat-list row's kind (`rowKind`): the row's static texts in reading
/// order, same walk as `rowTitle`, up to the first one after the title. Nil
/// when a read failed first: a missed member count would make a group look
/// 1:1. Read only for rows whose title matched, so it stays cheap.
func rowKindOf(_ row: AXUIElement) -> RowKind? {
    var labels: [String] = []
    var title: Int?
    /// false when a read failed; stops once the label after the title is in.
    func walk(_ elements: [AXUIElement], depth: Int) -> Bool {
        if depth > 4 { return true }
        for element in elements {
            if let title, labels.count > title + 1 { return true }
            guard
                let attrs = checkedAttrs(
                    element, ["AXRole", "AXValue", "AXTitle", "AXDescription", "AXChildren"])
            else { return false }
            let elementRole = attrs["AXRole"] as? String ?? ""
            if elementRole == "AXStaticText", let label = staticLabel(attrs) {
                if title == nil && isRowTitle(label) { title = labels.count }
                labels.append(label)
            }
            if opaqueRoles.contains(elementRole) { continue }
            if !walk(attrs["AXChildren"] as? [AXUIElement] ?? [], depth: depth + 1) { return false }
        }
        return true
    }
    guard let attrs = checkedAttrs(row, ["AXChildren"]),
        walk(attrs["AXChildren"] as? [AXUIElement] ?? [], depth: 1)
    else { return nil }
    return rowKind(labels)
}

let tabReader = TabReader<AXUIElement>(read: strictAttrs, decodeElement: { axElement($0) }) { attrs in
    guard let box = frame(attrs) else { return nil }
    return CGRect(x: box.x, y: box.y, width: box.w, height: box.h)
}

/// On the two-button layout use the table whose role was checked. On the
/// old layout retain the existing table lookup after checking the label.
func regularList(in main: AXUIElement, scanMs: Int? = nil) -> AXUIElement? {
    let result = tabReader.inspect(window: main)
    guard result.info.tab == .chats else {
        let reason = result.info.tab == .openChat
            ? "OpenChat is selected. Select Chats in KakaoTalk."
            : "Cannot confirm the regular Chats list. Select Chats in KakaoTalk and check the app version."
        fail("[REFUSED] " + reason + (scanMs.map { " (scan \($0) ms)" } ?? ""))
    }
    return result.table ?? firstTable(in: main)
}

func tableRows(_ table: AXUIElement) -> [AXUIElement] {
    let rows = elements(table, "AXRows")
    return rows.isEmpty ? children(table).filter { role($0) == "AXRow" } : rows
}

/// The main window, launching KakaoTalk if it is not up yet.
func ensureMainWindow() -> (NSRunningApplication, AXUIElement, AXUIElement) {
    guard AXIsProcessTrusted() else {
        fail("accessibility permission is not granted for agent-kakao-driver")
    }
    func look() -> (NSRunningApplication, AXUIElement, AXUIElement)? {
        guard let running = runningKakao() else { return nil }
        let app = appElement(running, timeout: nativeMessagingTimeout)
        guard let main = mainWindow(in: app) else { return nil }
        return (running, app, main)
    }
    if let found = look() { return found }
    let launch = Process()
    launch.executableURL = URL(fileURLWithPath: "/usr/bin/open")
    launch.arguments = ["-a", "KakaoTalk"]
    try? launch.run()
    launch.waitUntilExit()
    for _ in 0..<15 {
        usleep(200_000)
        if let found = look() { return found }
    }
    fail("[WINDOW_NOT_READY] no standard KakaoTalk main window")
}

/// Chat windows below this size virtualize their transcript and only a
/// handful of rows exist in the tree at a time.
let minimumChatSize = CGSize(width: 760, height: 900)

/// What `open` produced: the room's window (nil only when it went away
/// right after appearing), how it got there, and the handles `send` goes
/// on with.
struct OpenedRoom {
    let chat: AXUIElement?
    let title: String
    /// The window's number, when its title alone does not single it out.
    var number: Int?
    let strategy: String
    /// The window appeared after this call's Return on the room's row (not
    /// an adopted `existing` window, nor one that appeared before any input).
    let openedFromRow: Bool
    let tried: [String]
    let scan: ScanStats
    let kind: RowKind?
    let app: AXUIElement
    let running: NSRunningApplication
    /// From the activation call to the read that found KakaoTalk frontmost.
    var activationMs = 0
}

/// `open`'s result for `chat`. A window this call opened is grown to
/// `minimumChatSize` first.
func finishOpen(
    _ chat: AXUIElement?, title: String, strategy: String, openedFromRow: Bool, tried: [String],
    scan: ScanStats, kind: RowKind?, app: AXUIElement, running: NSRunningApplication
) -> OpenedRoom {
    if strategy != "existing", let chat, let box = frame(chat),
        box.w < minimumChatSize.width || box.h < minimumChatSize.height
    {
        var wanted = CGSize(
            width: max(box.w, minimumChatSize.width), height: max(box.h, minimumChatSize.height))
        if let value = AXValueCreate(.cgSize, &wanted) {
            AXUIElementSetAttributeValue(chat, "AXSize" as CFString, value)
        }
    }
    return OpenedRoom(
        chat: chat, title: title, strategy: strategy, openedFromRow: openedFromRow, tried: tried,
        scan: scan, kind: kind, app: app, running: running)
}

/// What `open`'s whole-list passes cost: the chat-list rows whose
/// first read failed on the first pass (each was read again before any
/// decision), the rescans (0 or 1, `planChatList`), and the milliseconds
/// spent in the passes, all summed. Each pass's time is kept, in order (the
/// first, the rescan, the re-plan in `openBySelecting`), and the rows in the
/// list the plan used, to tell a slow pass from an extra one.
struct ScanStats {
    var unreadable = 0
    var rescans = 0
    var passes: [Int] = []
    var listRows = 0
    var ms: Int { passes.reduce(0, +) }
}

/// `pass()`, with its wall time appended to `passes`.
func timed<T>(_ passes: inout [Int], _ pass: () -> T) -> T {
    let start = DispatchTime.now().uptimeNanoseconds
    defer { passes.append(Int((DispatchTime.now().uptimeNanoseconds - start) / 1_000_000)) }
    return pass()
}

/// The title KakaoTalk shows on the room's window, else the one asked for.
/// With a number, the chat-list title: the window's own differs.
func windowTitle(_ room: OpenedRoom) -> String {
    room.number == nil ? nfc(room.chat.flatMap { text($0, "AXTitle") } ?? room.title) : room.title
}

func commandOpen(_ args: Args) {
    let room = openRoom(title: nfc(args.title()), kind: args.roomKind(), exactTitleOnly: false)
    var reply: [String: Any] = [
        "ok": true, "title": windowTitle(room), "opened": room.strategy != "existing",
        "strategy": room.strategy, "tried": room.tried, "unreadable_rows": room.scan.unreadable,
        "rescans": room.scan.rescans, "scan_ms": room.scan.ms, "passes_ms": room.scan.passes,
        "list_rows": room.scan.listRows, "activation_ms": room.activationMs,
    ]
    if let kind = room.kind { reply["kind"] = kind.rawValue }
    if let number = room.number { reply["window"] = number }
    emit(reply)
}

/// `open <title>`: adopt a window with the exact title
/// (`existing`), else select the room's row in the main window's chat list and
/// post Return to KakaoTalk (`list_select`). Both only after the whole chat
/// list holds exactly one row titled exactly so. Search is never
/// used: its field does not filter the list, so the old search-and-click path
/// could not reach a row off screen. Refusals and failures exit
/// here; `send` goes on with the window returned. `exactTitleOnly` (`send`)
/// accepts only a window titled exactly the room; otherwise a window with
/// another title is accepted on `windowAfterReturn`'s evidence and numbered.
func openRoom(title: String, kind: RowKind?, exactTitleOnly: Bool) -> OpenedRoom {
    // KakaoTalk's AX window list reads empty while it is not frontmost, so
    // the focus check comes before the main-window lookup too.
    var activated: UInt64?
    if let running = runningKakao() {
        activated = DispatchTime.now().uptimeNanoseconds
        activate(running)
        requireFrontmost(running)
    }
    let (running, app, main) = ensureMainWindow()
    _ = regularList(in: main)
    AXUIElementPerformAction(main, "AXRaise" as CFString)
    // Launched by `ensureMainWindow`: this is the first activation call.
    let start = activated ?? DispatchTime.now().uptimeNanoseconds
    activate(running)
    requireFrontmost(running)
    let activationMs = Int((DispatchTime.now().uptimeNanoseconds - start) / 1_000_000)
    // Housekeeping on the main window: a search left with a value is the one
    // state in which the list may not be the plain chat list.
    var dismissed = false
    if let field = searchField(in: main), !(text(field, "AXValue") ?? "").isEmpty {
        if let problem = dismissSearch(main) { fail("[SEARCH_ACTIVE] \(problem)") }
        dismissed = true
    }
    // On another tab a 1:1 title can match a friend row.
    guard var table = regularList(in: main) else {
        // After a search was dismissed, UI input has happened: final.
        fail(
            (dismissed ? "[REFUSED]" : "[WINDOW_NOT_READY]")
                + " no chat-list table in the KakaoTalk main window")
    }
    var rows = tableRows(table)
    var scan = ScanStats()
    let first = timed(&scan.passes) { scanChatList(rows, title: title, kind: kind) }
    scan.unreadable = first.unreadable
    let (plan, pass, rescans) = planChatList(
        first,
        rescan: {
            // Fresh row elements from the table found again, as the first
            // pass found it: the list may have moved under the first pass and
            // left the old table element invalid. Off the Chats tab that
            // table is another list (a 1:1 title can match a friend row):
            // final, as the first check. No table reads no rows, which
            // `planChatList` refuses. After the first pass, so with its time.
            let found = regularList(in: main, scanMs: scan.ms)
            if let found { table = found }
            rows = found.map(tableRows) ?? []
            return timed(&scan.passes) { scanChatList(rows, title: title, kind: kind) }
        }, title: title, kind: kind, windowPresent: { window(titled: title, in: app) != nil })
    scan.rescans = rescans
    scan.listRows = rows.count
    let tally = scanTally(
        unreadable: scan.unreadable, unreadableKinds: unreadableKinds(first, title: title, kind: kind),
        rescans: rescans, failures: pass.failures, ms: scan.ms)
    var room: OpenedRoom
    switch plan {
    case .ambiguous(let reason):
        fail("[AMBIGUOUS] \(reason) (\(tally); \(titledRows(pass, title: title, kind: kind)))")
    case .searchMiss:
        fail(
            "[SEARCH_MISS] no chat-list row is titled '\(title)'"
                + (kind.map { " (\($0.rawValue))" } ?? "") + " (\(rows.count) rows, \(tally))")
    case .existing:
        _ = regularList(in: main, scanMs: scan.ms)
        room = finishOpen(
            window(titled: title, in: app), title: title, strategy: "existing", openedFromRow: false,
            tried: ["existing"], scan: scan, kind: kind, app: app, running: running)
    case .listSelect(let index):
        room = openBySelecting(
            table: table, main: main, app: app, running: running, title: title, kind: kind,
            scannedRow: index, titleShared: titleIsShared(pass.reads, title: title),
            titlePart: titleIsPart(pass.reads, title: title), exactTitleOnly: exactTitleOnly, scan: scan)
    }
    room.activationMs = activationMs
    return room
}

/// Every chat-list row's title (and, with a `kind`, the kind of each title
/// match), for `planOpen`. Every row, not a prefix; a second candidate
/// already settles it. A failed read may hide a twin, so each such row is
/// read once more; one still unreadable makes `planOpen` refuse. The pass
/// also counts the rows unreadable on their first read and names the AX
/// error of each row still unreadable.
func scanChatList(_ rows: [AXUIElement], title: String, kind: RowKind?) -> ChatListPass {
    let wanted = normalizedTitle(title)
    func read(_ row: AXUIElement) -> (RowRead, RowKind?, String?) {
        let (rowRead, failure) = rowTitle(row)
        // A failed kind read is retried once, like a title read.
        guard kind != nil && rowRead == .title(wanted) else { return (rowRead, nil, failure) }
        return (rowRead, rowKindOf(row) ?? rowKindOf(row), failure)
    }
    var reads: [RowRead] = []
    var kinds: [RowKind?] = []
    var failures: [String?] = []
    var candidates = 0
    for row in rows {
        let (rowRead, rowKind, failure) = read(row)
        reads.append(rowRead)
        kinds.append(rowKind)
        failures.append(failure)
        if rowRead == .title(wanted) && (kind == nil || rowKind == nil || rowKind == kind) {
            candidates += 1
        }
        if candidates > 1 { break }
    }
    let unreadable = reads.filter { $0 == .unreadable }.count
    if candidates < 2 {
        for index in reads.indices where reads[index] == .unreadable {
            (reads[index], kinds[index], failures[index]) = read(rows[index])
        }
    }
    return ChatListPass(
        reads: reads, kinds: kinds, unreadable: unreadable, failures: failures.compactMap { $0 })
}

/// `list_select`: focus the chat list, select the target row, post Return to
/// KakaoTalk's process once, and wait for the room's window. Each input goes
/// out only when `guardedInput` passes on a snapshot read right before it.
func openBySelecting(
    table: AXUIElement, main: AXUIElement, app: AXUIElement, running: NSRunningApplication,
    title: String, kind: RowKind?, scannedRow: Int, titleShared: Bool, titlePart: Bool,
    exactTitleOnly: Bool, scan: ScanStats
) -> OpenedRoom {
    let tried = ["existing", "list_select"]
    // The whole-list scan takes seconds (15 to 30 s for a list of over
    // 1,000 rows), and the list reorders whenever a message arrives, so the
    // index it found may since hold another room. Right before any input,
    // check that row still matches by title and, when given, kind; if it
    // moved, run the whole plan again over the whole list and require
    // exactly one match again. That re-plan is the one whole-list pass `open`
    // may add to its first: after a rescan it would be a third, past
    // the relay's 90 s bound, so it refuses; and a row still unreadable in it
    // refuses with no rescan on top.
    let wanted = normalizedTitle(title)
    let rows = tableRows(table)
    var index = scannedRow
    var scan = scan
    var titleShared = titleShared
    var titlePart = titlePart
    let stillThere =
        scannedRow < rows.count && rowTitle(rows[scannedRow]).read == .title(wanted)
        // A failed kind read is retried once, as the scan does.
        && (kind == nil || (rowKindOf(rows[scannedRow]) ?? rowKindOf(rows[scannedRow])) == kind)
    if !stillThere {
        // The scan time rides along on both refusals.
        if scan.rescans > 0 {
            fail(
                "[REFUSED] the chat-list row titled '\(title)' moved after a rescan; no time left for another pass"
                    + " (scan \(scan.ms) ms)")
        }
        let pass = timed(&scan.passes) { scanChatList(rows, title: title, kind: kind) }
        scan.listRows = rows.count
        guard
            case .listSelect(let again) = planOpen(
                rows: pass.reads, rowKinds: pass.kinds, title: title, kind: kind, windowPresent: false)
        else {
            fail(
                "[REFUSED] the chat-list row titled '\(title)' moved and was not found exactly once again ("
                    + (pass.failures.isEmpty ? "" : "AX errors: \(axErrorCounts(pass.failures)); ")
                    + "scan \(scan.ms) ms)")
        }
        index = again
        // From the pass this plan used: a same-titled row may show up only now.
        titleShared = titleIsShared(pass.reads, title: title)
        titlePart = titleIsPart(pass.reads, title: title)
    }
    // A window titled like the room proves nothing when the title is also a
    // part of another room's; the Return on the row then decides alone.
    let trustTitle = exactTitleOnly || !titlePart
    let target = rows[index]
    var returnPosted = false
    func stillOnList() -> Bool {
        let result = tabReader.inspect(window: main)
        return result.info.tab == .chats && (result.table.map { CFEqual($0, table) } ?? true)
    }
    func snapshot() -> InputSnapshot {
        let focused = axElement(attribute(app, "AXFocusedUIElement"))
        // A selected row outside the cached list maps to -1, never the target.
        let selected = elements(table, "AXSelectedRows").map { pick in
            rows.firstIndex { CFEqual($0, pick) } ?? -1
        }
        let front = kakaoFrontmost(running)
        return InputSnapshot(
            kakaoFrontmost: front, keyWindowIsMain: isKeyWindow(main, of: app),
            onChatsTab: stillOnList(),
            focusOnTable: focused.map { CFEqual($0, table) } ?? false, targetRow: index,
            targetRowTitle: rowTitle(target).read.title, selectedRows: selected,
            titledWindowPresent: trustTitle && window(titled: title, in: app) != nil, returnPosted: returnPosted,
            targetKind: kind == nil ? nil : rowKindOf(target), titleShared: titleShared,
            focusedApp: front ? nil : focusedAppDescription())
    }
    func passes(_ input: ChatListInput) -> Bool {
        if case .refuse = guardedInput(input, snapshot(), title: title, kind: kind) { return false }
        return true
    }
    func finish(_ chat: AXUIElement?, _ strategy: String, fromRow: Bool) -> OpenedRoom {
        finishOpen(
            chat, title: title, strategy: strategy, openedFromRow: fromRow, tried: tried,
            scan: scan, kind: kind, app: app, running: running)
    }
    /// Re-read and decide immediately before `input`: nil to post it, the
    /// room when its window appeared meanwhile (`late`, no input).
    func guardInput(_ input: ChatListInput) -> OpenedRoom? {
        switch guardedInput(input, snapshot(), title: title, kind: kind) {
        case .post: return nil
        case .adoptLate: return finish(window(titled: title, in: app), "late", fromRow: false)
        // After the scan: with its time, as the tally refusals.
        case .refuse(let reason): fail("[REFUSED] \(reason) (scan \(scan.ms) ms)")
        }
    }

    guard stillOnList() else {
        fail("[REFUSED] regular Chats list changed before focus (scan \(scan.ms) ms)")
    }
    AXUIElementSetAttributeValue(table, "AXFocused" as CFString, kCFBooleanTrue)
    _ = waitFor(1) { passes(.select) }
    if let late = guardInput(.select) { return late }
    if AXUIElementSetAttributeValue(target, "AXSelected" as CFString, kCFBooleanTrue) != .success {
        if let late = guardInput(.select) { return late }
        AXUIElementSetAttributeValue(table, "AXSelectedRows" as CFString, [target] as CFArray)
    }
    _ = waitFor(1) { passes(.returnKey) }
    if let late = guardInput(.returnKey) { return late }
    guard let source = CGEventSource(stateID: .combinedSessionState) else {
        fail("cannot create a keyboard event source (scan \(scan.ms) ms)")
    }
    let before = elements(app, "AXWindows")
    let knownNumbers = Set(serverWindows(of: app).map(\.number))
    for down in [true, false] {
        CGEvent(keyboardEventSource: source, virtualKey: 36, keyDown: down)?  // Return
            .postToPid(running.processIdentifier)
    }
    returnPosted = true
    // No further input from here: the window appears or the step fails. When
    // the title is trusted, no window with it existed right before the
    // Return, so the one that appears is the target's even when another row
    // shares the title.
    var chat: AXUIElement?
    let titled = { () -> Bool in
        chat = trustTitle ? window(titled: title, in: app) : nil
        return chat != nil
    }
    // Else the window this Return opened or brought forward, once it has kept
    // its title for `titleSettleSeconds`.
    var outcome = ReturnOutcome.nothingYet
    var candidate: (window: AXUIElement, title: String?, isNew: Bool, since: Date)?
    func settled() -> Bool {
        let windows = elements(app, "AXWindows")
        let reads = windows.map { window in
            let shown = readWindowTitle(window)
            return WindowAfterReturn(
                title: shown,
                isChat: isStandardWindow(window) && !CFEqual(window, main) && shown != "KakaoTalk",
                isNew: !before.contains { CFEqual($0, window) }, isKey: isKeyWindow(window, of: app))
        }
        outcome = windowAfterReturn(reads, title: title)
        guard case .window(let index) = outcome else {
            candidate = nil
            return false
        }
        if let held = candidate, CFEqual(held.window, windows[index]), held.title == reads[index].title {
            return Date().timeIntervalSince(held.since) >= titleSettleSeconds
        }
        candidate = (windows[index], reads[index].title, reads[index].isNew, Date())
        return false
    }
    let opened = { titled() || (!exactTitleOnly && settled()) }
    let inTime = waitFor(3, opened)
    if inTime || waitFor(1 + (exactTitleOnly ? 0 : titleSettleSeconds), opened) {
        if chat != nil { return finish(chat, inTime ? "list_select" : "late", fromRow: true) }
        if let candidate {
            // The new title can fit the old one as a part of it, so the row
            // is read again before this window counts as the room's.
            let row = rowTitle(target).read.title ?? rowTitle(target).read.title
            if let reason = renamedRefusal(title: title, rowTitle: row, windowTitle: candidate.title) {
                fail("[REFUSED] \(reason) ('\(title)', scan \(scan.ms) ms)")
            }
            var room = finish(
                candidate.window, candidate.isNew ? "list_select" : "existing", fromRow: candidate.isNew)
            if nfc(candidate.title ?? "") == title && titledWindows(title, in: app).count == 1 { return room }
            // The resize may still be on its way to the window server.
            let numbered = waitFor(1) {
                room.number = frame(candidate.window).flatMap {
                    windowNumber(serverWindows(of: app), frame: $0.rect, known: knownNumbers)
                }
                return room.number != nil
                    && roomWindows(title, number: room.number, in: app).elementsEqual(
                        [candidate.window], by: { CFEqual($0, $1) })
            }
            guard numbered else {
                fail("[REFUSED] the window opened for '\(title)' cannot be told apart from another (scan \(scan.ms) ms)")
            }
            return room
        }
    }
    if exactTitleOnly {
        _ = settled()
        if case .window = outcome {
            fail(
                "[REFUSED] the window opened for '\(title)' does not have that title; sending needs it (scan \(scan.ms) ms)")
        }
    }
    if case .refuse(let reason) = outcome {
        fail("[REFUSED] \(renamedRefusal(title: title, rowTitle: rowTitle(target).read.title) ?? reason) ('\(title)', scan \(scan.ms) ms)")
    }
    fail("[WINDOW_NOT_READY] chat window for '\(title)' did not open (scan \(scan.ms) ms)")
}

/// How long a window accepted on other evidence than its title must keep that
/// title: a title still being filled in would otherwise pass as one part of it.
let titleSettleSeconds = 1.0

// MARK: - send

/// The message input's accessibility description in the English UI.
let messageInputDescription = "Enter a message"
/// Bottom transcript rows read before and after the press.
let sentRowsWindow = 30

/// Elements under `element` that `matches`, depth-bounded, never inside a
/// table (the transcript: its rows hold text areas and buttons of their
/// own) or a button, link or image.
func chatControls(
    in element: AXUIElement, depth: Int = 0, _ matches: ([String: AnyObject]) -> Bool
) -> [AXUIElement] {
    if depth > 5 { return [] }
    var found: [AXUIElement] = []
    for child in children(element) {
        let attrs = multiAttrs(child, ["AXRole", "AXTitle", "AXDescription"])
        if matches(attrs) {
            found.append(child)
            continue
        }
        let childRole = attrs["AXRole"] as? String ?? ""
        if childRole == "AXTable" || opaqueRoles.contains(childRole) { continue }
        found += chatControls(in: child, depth: depth + 1, matches)
    }
    return found
}

/// The chat window's message input: an AXTextArea described
/// `Enter a message`, in its own scroll area beside the transcript's.
func messageInputs(in chat: AXUIElement) -> [AXUIElement] {
    chatControls(in: chat) {
        $0["AXRole"] as? String == "AXTextArea"
            && $0["AXDescription"] as? String == messageInputDescription
    }
}

/// The chat window's Send buttons: plain AXButtons titled or described
/// `Send` (labelled only once the input holds text).
func sendButtons(in chat: AXUIElement) -> [AXUIElement] {
    chatControls(in: chat) {
        $0["AXRole"] as? String == "AXButton"
            && ($0["AXTitle"] as? String == "Send" || $0["AXDescription"] as? String == "Send")
    }
}

/// The text areas in transcript `rows`, in order (the same walk as
/// `dumpItems`).
func transcriptTexts(_ rows: ArraySlice<AXUIElement>) -> [TranscriptText] {
    var out: [TranscriptText] = []
    func walk(_ elements: [AXUIElement], depth: Int) {
        if depth > 4 { return }
        for element in elements {
            let attrs = multiAttrs(element, ["AXRole", "AXValue", "AXPosition", "AXSize", "AXChildren"])
            let elementRole = attrs["AXRole"] as? String ?? ""
            if elementRole == "AXTextArea", let value = attrs["AXValue"] as? String,
                let box = frame(attrs)
            {
                out.append(TranscriptText(text: value, midX: box.x + box.w / 2))
            }
            if opaqueRoles.contains(elementRole) { continue }
            walk(attrs["AXChildren"] as? [AXUIElement] ?? [], depth: depth + 1)
        }
    }
    for row in rows {
        walk(children(row), depth: 1)
    }
    return out
}

/// The chat windows titled exactly `title` (NFC, as `window(titled:)`).
func titledWindows(_ title: String, in app: AXUIElement) -> [AXUIElement] {
    roomWindows(title, number: nil, in: app)
}

/// `send <title> [--kind direct|group]`, the text on stdin: close a
/// window already titled like the room, open the room from its row as
/// `open` does, write the text into the window's message input through
/// AXValue, check it reads back, press the window's Send button once, and
/// succeed only on a new right-side transcript row with the text. Every
/// input re-reads `sendRefusal`'s snapshot right before it. No pasteboard,
/// no keys; nothing after the press but reading.
func commandSend(_ args: Args) {
    let title = nfc(args.title())
    let kind = args.roomKind()
    guard let raw = String(data: FileHandle.standardInput.readDataToEndOfFile(), encoding: .utf8)
    else { fail("[REFUSED] send: the text on stdin is not UTF-8") }
    guard let text = requestedText(raw) else { fail("[REFUSED] send: no text on stdin") }

    // Never adopt a window this call did not open from the room's row: an open one may be a same-titled twin's. KakaoTalk
    // lists its windows only while frontmost: the focus check comes
    // before that list and before the close press below.
    if let running = runningKakao() {
        activate(running)
        requireFrontmost(running)
    }
    let (_, mainApp, main) = ensureMainWindow()
    _ = regularList(in: main)
    var closed = false
    closing: while true {
        switch sendWindowStep(titled: titledWindows(title, in: mainApp).count, closed: closed) {
        case .open: break closing
        case .close:
            if let problem = closeWindow(titled: title, in: mainApp).error {
                fail("[REFUSED] closing the open window titled '\(title)' failed: \(problem)")
            }
            closed = true
            // KakaoTalk lists no windows for a moment after one closes.
            _ = waitFor(3) { mainWindow(in: mainApp) != nil }
        case .refuse(let reason): fail("[REFUSED] \(reason) ('\(title)')")
        }
    }

    let room = openRoom(title: title, kind: kind, exactTitleOnly: true)
    let (app, running) = (room.app, room.running)
    if let problem = openedWindowRefusal(
        openedFromRow: room.openedFromRow, titled: titledWindows(title, in: app).count)
    {
        fail("[REFUSED] \(problem) ('\(title)', strategy \(room.strategy))")
    }
    guard let chat = room.chat else {
        fail("[WINDOW_NOT_READY] the window for '\(title)' went away after it opened")
    }
    let inputs = messageInputs(in: chat)
    guard inputs.count == 1, let input = inputs.first else {
        fail("[REFUSED] the window for '\(title)' has \(inputs.count) message inputs, not one")
    }
    guard let table = firstTable(in: chat), let tableFrame = frame(table) else {
        fail("[REFUSED] no transcript table in the window for '\(title)'")
    }
    let tableMidX = tableFrame.x + tableFrame.w / 2
    /// The transcript's row count and its bottom rows' texts.
    func bottom() -> (rows: Int, texts: [TranscriptText]) {
        let rows = children(table)
        return (rows.count, transcriptTexts(rows.suffix(sentRowsWindow)))
    }

    var pressed = false
    var button: AXUIElement?
    func snapshot() -> SendSnapshot {
        let buttons = sendButtons(in: chat)
        button = buttons.count == 1 ? buttons[0] : nil
        let focused = axElement(attribute(app, "AXFocusedUIElement"))
        let front = kakaoFrontmost(running)
        return SendSnapshot(
            kakaoFrontmost: front, keyWindowIsTarget: isKeyWindow(chat, of: app),
            titledWindows: titledWindows(title, in: app).count,
            inputFocused: focused.map { CFEqual($0, input) } ?? false,
            inputValue: attribute(input, "AXValue") as? String,
            sendButtonReady: button.map { (attribute($0, "AXEnabled") as? Bool) == true } ?? false,
            pressed: pressed, focusedApp: front ? nil : focusedAppDescription())
    }
    func refusal(_ step: SendInput) -> String? { sendRefusal(step, snapshot(), text: text) }
    /// Put the input back to empty under the `.clear` guard and say what was
    /// read back afterwards.
    func clearInput() -> String {
        if let problem = refusal(.clear) {
            return "the text was left in the message input (not cleared: \(problem))"
        }
        AXUIElementSetAttributeValue(input, "AXValue" as CFString, "" as CFString)
        if waitFor(1, { (attribute(input, "AXValue") as? String) == "" }) {
            return "the message input was cleared"
        }
        return "the message input did not read back empty after clearing; text may be left in it"
    }

    AXUIElementPerformAction(chat, "AXRaise" as CFString)
    activate(running)
    AXUIElementSetAttributeValue(input, "AXFocused" as CFString, kCFBooleanTrue)
    // `before` only once the transcript has settled after `open` (its resize
    // re-renders rows): the same bottom texts on two reads 250 ms apart, for
    // up to 2 s; an unsettled one can only make the send read unverified.
    var before = bottom()
    for _ in 0..<8 {
        usleep(250_000)
        let again = bottom()
        if again == before { break }
        before = again
    }
    _ = waitFor(1) { refusal(.write) == nil }
    if let problem = refusal(.write) { fail("[REFUSED] \(problem)") }
    AXUIElementSetAttributeValue(input, "AXValue" as CFString, text as CFString)
    if !waitFor(1, { inputHolds(attribute(input, "AXValue") as? String, text) }) {
        fail("[REFUSED] the message input did not read back the text; \(clearInput())")
    }
    _ = waitFor(1) { refusal(.press) == nil }
    if let pause = args.pauseBeforePress { Thread.sleep(forTimeInterval: pause) }
    if let problem = refusal(.press) { fail("[REFUSED] \(problem); \(clearInput())") }
    guard let send = button else { fail("[REFUSED] the Send button went away; \(clearInput())") }
    // Returns -25200 even when it sends: only the new row counts.
    AXUIElementPerformAction(send, "AXPress" as CFString)
    pressed = true
    // KakaoTalk rebuilds its row elements after a send, so no element can
    // anchor the check: the emptied input and the bottom texts do.
    let verified = waitFor(5) {
        let rows = children(table)
        let appended = min(max(0, rows.count - before.rows), 20)
        return sendVerified(
            before: before.texts, after: transcriptTexts(rows.suffix(sentRowsWindow + appended)),
            inputValue: attribute(input, "AXValue") as? String, text: text, tableMidX: tableMidX)
    }
    guard verified else {
        let emptied = (attribute(input, "AXValue") as? String)?.isEmpty == true
        fail(
            "[SEND_UNVERIFIED] Send was pressed once but within 5 s "
                + (emptied
                    ? "no new right-side row with the text became the newest"
                    : "the message input did not empty"))
    }
    emit(["ok": true, "sent": true, "title": windowTitle(room), "strategy": room.strategy])
}

// MARK: - read

let dumpAttributes = [
    "AXRole", "AXValue", "AXDescription", "AXTitle", "AXHelp", "AXPosition", "AXSize", "AXChildren",
]
/// Their own label and frame is all the extractor needs; their subtrees are
/// pure decoration and cost one round trip each.
let opaqueRoles: Set<String> = ["AXButton", "AXLink", "AXImage"]

func dumpItems(_ elements: [AXUIElement], depth: Int, into items: inout [[String: Any]]) {
    if depth > 4 { return }
    for element in elements {
        let attrs = multiAttrs(element, dumpAttributes)
        let elementRole = attrs["AXRole"] as? String ?? ""
        var item: [String: Any] = ["role": elementRole]
        for (key, name) in [
            ("value", "AXValue"), ("title", "AXTitle"), ("description", "AXDescription"),
            ("help", "AXHelp"),
        ] {
            if let value = attrs[name] as? String, !value.isEmpty { item[key] = value }
        }
        if let box = frame(attrs) { item["frame"] = box.json }
        items.append(item)
        if opaqueRoles.contains(elementRole) { continue }
        dumpItems(attrs["AXChildren"] as? [AXUIElement] ?? [], depth: depth + 1, into: &items)
    }
}

let iso8601: ISO8601DateFormatter = {
    let formatter = ISO8601DateFormatter()
    formatter.formatOptions = [.withInternetDateTime, .withFractionalSeconds]
    formatter.timeZone = TimeZone(identifier: "UTC")
    return formatter
}()

/// The rendered-shape wait's bound and poll interval.
/// ponytail: fixed 4 s bound polled every 250 ms; tune both from the
/// nightly `ready_wait_ms` (and how often `ready` stays false) once
/// scheduled cycles have run with it.
let readyWaitSeconds = 4.0
let readyPollSeconds = 0.25

/// A dumped item's role and its text as `DumpItem::text` reads it: the
/// value, else the title, else the description, the first not blank.
func roleAndText(_ item: [String: Any]) -> (role: String, text: String) {
    let text = ["value", "title", "description"].lazy.compactMap { item[$0] as? String }
        .first { !$0.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty }
    return (item["role"] as? String ?? "", text ?? "")
}

/// One dump of the transcript rows: the rows as printed, each row's
/// shape (`framed`, `populated`), the dead items (no AXRole) and the
/// viewport counts.
struct TranscriptDump {
    var rows: [[String: Any]] = []
    var shape: [(framed: Bool, populated: Bool)] = []
    var deadItems = 0
    var viewportRows = 0
    var viewportReadable = 0

    var ready: Bool { transcriptRendered(shape, deadItems: deadItems) }
}

/// Dump `rows`, no interpretation: recognizing authors, times and
/// attachments happens in Rust where it can be unit-tested against
/// fixtures. Rows are the table's direct children — a nested row (an
/// attachment) shows up inside its parent's items, so nothing is counted
/// twice. Also counts the rows inside `viewport` (`inViewport`, every row
/// with a frame when the viewport cannot be read, as the relay judges a
/// dump without one) and the readable ones among them (`rowReadable`).
func dumpTranscript(_ rows: [AXUIElement], viewport: Frame?) -> TranscriptDump {
    var dump = TranscriptDump()
    for (index, row) in rows.enumerated() {
        let attrs = multiAttrs(row, dumpAttributes)
        let children = attrs["AXChildren"] as? [AXUIElement] ?? []
        var items: [[String: Any]] = []
        dumpItems(children, depth: 1, into: &items)
        var entry: [String: Any] = ["index": index, "items": items]
        let box = frame(attrs)
        dump.shape.append((framed: box != nil, populated: !children.isEmpty))
        dump.deadItems += items.filter { ($0["role"] as? String ?? "").isEmpty }.count
        if let box {
            entry["frame"] = box.json
            if viewport.map({ inViewport(rowY: box.y, rowH: box.h, viewportY: $0.y, viewportH: $0.h) })
                ?? true
            {
                dump.viewportRows += 1
                if rowReadable(items.map(roleAndText)) { dump.viewportReadable += 1 }
            }
        }
        dump.rows.append(entry)
    }
    return dump
}

/// `read`: dump the transcript's last rows and print the dump.
///
/// It waits, with no input, for the rendered transcript: it dumps the
/// rows it would print and checks that dump (`transcriptRendered`: every
/// row framed, every row but the last with children, no dead item), and
/// while it is not rendered sleeps and dumps again, finding the transcript
/// again each poll (KakaoTalk may replace it while it renders) and keeping
/// the last one found when that fails. It prints the last dump; one not
/// rendered by the bound is printed anyway (`ready` false), and the relay's
/// `is_stale_dump`, which rejects dead items and mixed frames too, stays
/// the judge. `ready_wait_ms` is the time after the first dump.
/// A rendered transcript is dumped once, as before the wait; a skeleton's
/// dump is cheap (few rows have children).
func commandRead(_ args: Args) {
    let title = nfc(args.title())
    let limit = max(1, args.limit ?? 30)
    let app = kakaoElement(timeout: nativeMessagingTimeout)
    let found = roomWindows(title, number: args.window, in: app)
    guard let chat = found.first, args.window == nil || found.count == 1 else {
        fail(
            args.window == nil
                ? "[WINDOW_NOT_READY] no window titled '\(title)'"
                : "[WINDOW_NOT_READY] \(found.count) windows match the one opened for '\(title)'")
    }
    guard var scroll = firstDescendant(of: chat, role: "AXScrollArea"),
        var table = firstDescendant(of: scroll, role: "AXTable")
    else {
        fail("[WINDOW_NOT_READY] no transcript table in '\(title)'")
    }

    let deadline = Date().addingTimeInterval(readyWaitSeconds)
    var polls = 0
    var firstDumped: UInt64 = 0
    var viewport: Frame?
    var dump = TranscriptDump()
    while true {
        polls += 1
        viewport = frame(scroll)
        dump = dumpTranscript(Array(children(table).suffix(readRowCount(limit: limit))), viewport: viewport)
        if polls == 1 { firstDumped = DispatchTime.now().uptimeNanoseconds }
        let left = deadline.timeIntervalSinceNow
        if dump.ready || left <= 0 { break }
        usleep(UInt32(min(readyPollSeconds, left) * 1_000_000))
        if let area = firstDescendant(of: chat, role: "AXScrollArea"),
            let found = firstDescendant(of: area, role: "AXTable")
        {
            (scroll, table) = (area, found)
        }
    }
    // The wait itself, after the first dump: 0 when that one was rendered.
    let readyWaitMs =
        polls == 1 ? 0 : Int((DispatchTime.now().uptimeNanoseconds - firstDumped) / 1_000_000)

    var payload: [String: Any] = [
        // NFC on the way out: the relay compares this against the configured
        // room name to catch a wrong-room open. With `--window` the title was
        // checked by `open` on the chat-list row; the window's own differs.
        "chat": args.window == nil ? nfc(text(chat, "AXTitle") ?? title) : title,
        "fetched_at": iso8601.string(from: Date()),
        "rows": dump.rows,
        "viewport_rows": dump.viewportRows,
        "viewport_readable": dump.viewportReadable,
        // The printed dump's shape and the wait, numbers only.
        "ready": dump.ready,
        "ready_wait_ms": readyWaitMs,
        "polls": polls,
        "framed_rows": dump.shape.filter(\.framed).count,
        "populated_rows": dump.shape.filter(\.populated).count,
        "dead_items": dump.deadItems,
        // What `expand` checks the rows against: text areas only.
        "rows_sha256": rowsFingerprint(
            dump.rows.map { row in
                (row["items"] as? [[String: Any]] ?? []).map {
                    RowItem(role: $0["role"] as? String ?? "", value: $0["value"] as? String)
                }
            }),
    ]
    if let box = viewport { payload["transcript"] = box.json }
    if args.keepWindow, args.positional.dropFirst().contains("--pin-photos"), dump.ready,
        let pin = photoFingerprint(dump.rows)
    {
        payload["photo_sha256"] = pin
    }
    emit(payload)

    if !args.keepWindow, let problem = closeWindow(titled: title, number: args.window, in: app).error {
        note(problem)
    }
}

// MARK: - expand

/// A transcript row's elements in `dumpItems`' walk (depth 4, buttons,
/// links and images not entered), each with what `expandTarget` reads.
func rowItems(
    _ elements: [AXUIElement], depth: Int, into items: inout [(element: AXUIElement, item: RowItem)]
) {
    if depth > 4 { return }
    for element in elements {
        let attrs = multiAttrs(element, dumpAttributes)
        let elementRole = attrs["AXRole"] as? String ?? ""
        let item = RowItem(
            role: elementRole, value: attrs["AXValue"] as? String, title: attrs["AXTitle"] as? String,
            description: attrs["AXDescription"] as? String,
            frame: frame(attrs).map { (x: $0.x, y: $0.y, w: $0.w, h: $0.h) })
        items.append((element, item))
        if opaqueRoles.contains(elementRole) { continue }
        rowItems(attrs["AXChildren"] as? [AXUIElement] ?? [], depth: depth + 1, into: &items)
    }
}

private func photoPopups(_ pid: pid_t) -> Set<Int>? {
    let windows = CGWindowListCopyWindowInfo(.optionOnScreenOnly, kCGNullWindowID)
    return photoPopupNumbers(windows as? [[String: Any]], pid: Int(pid))
}

private func photoActions(_ element: AXUIElement) -> [String]? {
    var names: CFArray?
    guard AXUIElementCopyActionNames(element, &names) == .success else { return nil }
    return names as? [String]
}

/// Build both events before the last checks. Escape can hide a room when
/// its popup has already closed. Never post to the global event stream.
private func photoEscape(_ pid: pid_t) -> (() -> Void)? {
    guard let source = CGEventSource(stateID: .combinedSessionState),
        let down = CGEvent(keyboardEventSource: source, virtualKey: 53, keyDown: true),
        let up = CGEvent(keyboardEventSource: source, virtualKey: 53, keyDown: false)
    else { return nil }
    down.flags = []
    up.flags = []
    return {
        down.postToPid(pid)
        up.postToPid(pid)
    }
}

/// The system-wide focus read can fail while Finder is in front.
/// Fall back to live AX flags only when no focused PID was readable.
private func initialPhotoFocus(_ running: NSRunningApplication) -> PhotoFocus {
    PhotoFocus.identify(
        kakaoPID: running.processIdentifier,
        focusedPID: {
            var pid: pid_t = 0
            guard let focused = axElement(attribute(AXUIElementCreateSystemWide(), "AXFocusedApplication")),
                AXUIElementGetPid(focused, &pid) == .success
            else { return nil }
            return pid
        },
        bundleID: { NSRunningApplication(processIdentifier: $0)?.bundleIdentifier },
        finderPID: { identifier in
            NSRunningApplication.runningApplications(withBundleIdentifier: identifier)
                .first { $0.bundleIdentifier == identifier }?.processIdentifier
        },
        frontmost: { attribute(AXUIElementCreateApplication($0), "AXFrontmost") })
}

/// Menu input is scoped to a single, reverified image. No coordinate click,
/// global shortcut, warning acceptance, retry, or search for another image.
func commandDownloadPhoto(_ args: Args) {
    func refuse(_ check: PhotoCheck, _ sentence: String) -> Never {
        fail(check.appending(to: "[REFUSED] " + sentence))
    }
    guard args.positional.count == 3, let index = Int(args.positional[1]), index >= 0,
        let limit = args.limit, (1...100).contains(limit), args.positional[2].utf8.count == 64
    else { refuse(.arguments, "download-photo needs TITLE INDEX PHOTO_SHA256 --limit N") }
    let title = nfc(args.title())
    let foregroundProblem = "KakaoTalk must be frontmost"
    guard let running = runningKakao() else { refuse(.foreground, foregroundProblem) }
    if let check = photoForegroundFailure(
        initialPhotoFocus(running), activate: { activate(running) },
        wait: { seconds in waitFor(seconds) { kakaoFrontmost(running) } })
    {
        refuse(check, foregroundProblem)
    }
    let app = appElement(running, timeout: nativeMessagingTimeout)
    let titled = roomWindows(title, number: args.window, in: app)
    let roomProblem = "check the active room window and dismiss any dialog"
    guard roomWindowRefusal(titled.map(windowSummary)) == nil, let window = titled.first
    else { refuse(.room, roomProblem) }
    guard isKeyWindow(window, of: app) else { refuse(.focus, roomProblem) }
    guard dialogGuard(window, in: app) == nil else { refuse(.dialog, roomProblem) }
    guard let area = firstDescendant(of: window, role: "AXScrollArea") else { refuse(.scroll, roomProblem) }
    guard let viewport = frame(area) else { refuse(.viewport, roomProblem) }
    guard let table = firstDescendant(of: area, role: "AXTable") else { refuse(.table, roomProblem) }
    let rows = Array(children(table).suffix(readRowCount(limit: limit)))
    guard index < rows.count else { refuse(.row, "photo row disappeared") }
    var items: [(element: AXUIElement, item: RowItem)] = []
    rowItems(children(rows[index]), depth: 1, into: &items)
    guard let found = singlePhotoIndex(items.map(\.item)) else {
        refuse(.singlePhoto, "expected one photo-only bubble")
    }
    let image = items[found].element
    let fresh = dumpTranscript(rows, viewport: viewport)
    let changed = "photo transcript changed since the read"
    guard fresh.ready else { refuse(.ready, changed) }
    guard photoFingerprint(fresh.rows) == args.positional[2] else { refuse(.fingerprint, changed) }
    guard let current = checkedAttrs(table, ["AXChildren"])?["AXChildren"] as? [AXUIElement]
    else { refuse(.rowsRead, changed) }
    guard Array(current.suffix(readRowCount(limit: limit))).elementsEqual(rows, by: { CFEqual($0, $1) })
    else { refuse(.rowsChanged, changed) }

    guard let shownTitle = readWindowTitle(window) else { refuse(.title, "the room window's title cannot be read") }
    let pid = running.processIdentifier
    let actions = photoActions(image)
    // Cross-check the reverse link here and direct child membership in
    // each subsequent row read. Never walk up to a more distant ancestor.
    let parent = actions?.contains("AXShowMenu") == false ? axElement(attribute(image, "AXParent")) : nil
    let cell = parent.flatMap { parent in items.first { CFEqual($0.element, parent) && $0.item.role == "AXCell" } }
    let target: AXUIElement
    switch photoMenuTarget(
        items: items.map(\.item), imageActions: actions, parentRole: cell?.item.role,
        parentActions: cell.flatMap { photoActions($0.element) })
    {
    case .image: target = image
    case .cell:
        guard let cell else { refuse(.cell, "cannot verify the photo cell") }
        target = cell.element
    case nil: refuse(actions == nil ? .actions : (cell == nil ? .cell : .target), "no verified photo menu action")
    }

    func inputFailure(menuOpen: Bool) -> PhotoCheck? {
        let sameRoom = readWindowTitle(window) == shownTitle
        let dialogFree = dialogGuard(window, in: app) == nil
        let verified = photoMenuRoomMatches(
            room: window, menuOpen: menuOpen, isKey: { isKeyWindow(window, of: app) },
            read: {
                // Read both window links together. Only noValue may omit
                // focus. An unsupported attribute must also refuse input.
                try? readAttributeBatch(
                    app, ["AXMainWindow", "AXFocusedWindow"], strict: true,
                    collectFailures: false, allowUnsupported: false
                ).get().values
            }, decode: { axElement($0) })
        return photoInputFailure(
            sameRoom: sameRoom, dialogFree: dialogFree, focused: verified, front: kakaoFrontmost(running),
            menuOpen: menuOpen)
    }
    typealias State = PhotoMenuState<AXUIElement>
    func menuState(requireImage: Bool = false) -> Result<State, PhotoCheck> {
        guard let focus = strictAttrs(app, ["AXFocusedUIElement"]) else { return .failure(.focusRead) }
        var focusedMenu: AXUIElement?
        var focusedItem: AXUIElement?
        if let value = focus["AXFocusedUIElement"] {
            guard let focused = axElement(value), let kind = text(focused, "AXRole") else { return .failure(.focusRead) }
            switch kind {
            case "AXMenu": focusedMenu = focused
            case "AXMenuItem":
                guard let parent = axElement(attribute(focused, "AXParent")), role(parent) == "AXMenu"
                else { return .failure(.focusedParent) }
                focusedMenu = parent
                focusedItem = focused
            default: break
            }
        }
        let menus = photoMenus(
            row: rows[index], focusedMenu: focusedMenu, focusedItem: focusedItem,
            requiredImage: requireImage ? image : nil, parentCell: requireImage ? cell?.element : nil
        ) { element in
            guard let attrs = strictAttrs(element, ["AXRole", "AXChildren"]),
                let kind = attrs["AXRole"] as? String,
                !CFEqual(element, rows[index]) || attrs["AXChildren"] != nil,
                let kids = rowChildren(attrs, as: AXUIElement.self)
            else { return nil }
            return (kind, kids)
        }
        return menus.flatMap { found in
            guard let state = State(menus: found, popups: photoPopups(pid)) else { return .failure(.popupRead) }
            return .success(state)
        }
    }

    // Read direct entries, including separators and non-leaf headings.
    // A failed read or wrong type cannot establish that Download is absent.
    func entries(_ menu: AXUIElement) -> PhotoEntries<AXUIElement>? {
        guard let buttons = strictAttrs(menu, ["AXChildren"])?["AXChildren"] as? [AXUIElement]
        else { return nil }
        var items: [PhotoMenuItem] = []
        for button in buttons {
            guard let attrs = strictAttrs(button, ["AXRole", "AXTitle", "AXEnabled", "AXChildren"]),
                let kids = rowChildren(attrs, as: AXUIElement.self),
                let item = PhotoMenuItem(attributes: attrs, leaf: kids.isEmpty)
            else { return nil }
            items.append(item)
        }
        return (buttons, items)
    }

    let menuProblem = "a menu or dialog may be open"
    switch menuState(requireImage: true) {
    case .failure(let check): refuse(check, menuProblem)
    case .success(let state):
        guard state.clear else { refuse(.clear, menuProblem) }
    }
    if let check = inputFailure(menuOpen: false) { refuse(check, menuProblem) }
    guard photoPopups(pid)?.isEmpty == true else { refuse(.initialPopup, menuProblem) }
    var opened: State?
    var verifiedAbsent = false
    var listed: PhotoEntries<AXUIElement>?
    let result = usePhotoMenu(
        show: {
            let status = AXUIElementPerformAction(target, "AXShowMenu" as CFString)
            if status == .actionUnsupported {
                verifiedAbsent = photoMenuDefinitelyAbsent(actionUnsupported: true, state: try? menuState().get())
                return .show
            }
            // Even a failed request can leave a menu to clean up.
            switch openedPhotoMenu(read: { menuState() }, until: { waitFor(1, $0) }) {
            case .failure(let check): return status == .success ? check : .show
            case .success(let state): opened = state
            }
            return status == .success ? nil : .show
        },
        items: {
            guard let menu = opened?.menu else { return nil }
            listed = entries(menu)
            return listed?.items
        },
        press: { index in
            guard let opened, let listed else { return .notPressed(.itemsRead) }
            switch photoPressTarget(
                index: index, opened: opened, current: menuState(requireImage: true), listed: listed,
                reread: entries, inputFailure: inputFailure(menuOpen: true), popups: photoPopups(pid))
            {
            case .failure(let check): return .notPressed(check)
            case .success(let button):
                return AXUIElementPerformAction(button, "AXPress" as CFString) == .success
                    ? .succeeded : .failed
            }
        },
        closeAndVerify: {
            guard let opened, let popup = opened.popup else { return verifiedAbsent ? nil : .closure }
            let send = photoEscape(pid)
            return closePhotoMenu(
                opened: opened, read: { menuState() },
                escapeFailure: {
                    guard send != nil else { return .escapeEvent }
                    if let check = inputFailure(menuOpen: true) { return check }
                    return photoPopups(pid) == [popup] ? nil : .escapePopup
                },
                escape: { send?() }, until: waitFor)
        })
    if let error = result.error { fail(error) }
    guard dialogGuard(window, in: app) == nil else {
        fail(PhotoCheck.warning.appending(to: "[PHOTO_UNKNOWN] check the download warning. No dialog was answered."))
    }
    emit(["ok": true, "menu_closed": true])
}

/// `expand`: the contract is in the header comment above.
func commandExpand(_ argv: [String]) {
    let request: ExpandRequest
    switch parseExpandArguments(Array(argv.dropFirst(2))) {
    case .success(let parsed): request = parsed
    // Before any input, like every refusal here.
    case .failure(let error): fail("[REFUSED] \(error.message)")
    }
    let title = nfc(request.title)
    let app = kakaoElement()
    let titledIn = { (windows: [AXUIElement]) in
        roomWindows(title, number: request.window, among: windows, in: app)
    }
    let titled = titledIn(elements(app, "AXWindows"))
    if let problem = roomWindowRefusal(titled.map(windowSummary)) {
        fail("[REFUSED] \(problem) ('\(title)')")
    }
    let window = titled[0]
    guard let table = firstTable(in: window) else {
        fail("[REFUSED] no transcript table in '\(title)'")
    }
    // The read's rows, as its dump walked them: unless they give its
    // fingerprint, `index` may name another message.
    let rows = children(table).suffix(readRowCount(limit: request.limit)).map { row in
        var items: [(element: AXUIElement, item: RowItem)] = []
        rowItems(children(row), depth: 1, into: &items)
        return items
    }
    guard rowsFingerprint(rows.map { $0.map(\.item) }) == request.rowsSHA256 else {
        fail("[REFUSED] the room's rows changed since the read ('\(title)')")
    }
    guard request.index < rows.count else {
        fail("[REFUSED] row \(request.index) of the read is gone ('\(title)'): the transcript changed since the read")
    }
    let items = rows[request.index]
    let button: AXUIElement
    let preview: String
    switch expandTarget(items.map(\.item), previewSHA256: request.previewSHA256) {
    case .refuse(let reason): fail("[REFUSED] \(reason) (row \(request.index), '\(title)')")
    case .press(let area, let found):
        button = items[found].element
        preview = items[area].item.value ?? ""
    }
    // The last read before the press, with checked reads: what any later
    // window is new against.
    let before = checkedAttrs(app, ["AXWindows"])?["AXWindows"] as? [AXUIElement]
    if let problem = expandRefusal(
        titled: titledIn(before ?? []).map(windowSummary), roomHasSheet: sheetState(of: window),
        windows: before?.map(modalSummary))
    {
        fail("[REFUSED] \(problem) ('\(title)')")
    }
    let baseline = before ?? []
    // After the press every window read is checked: a failed one is never
    // "no new window" or "gone" (`expandOutcome`).
    var readFailed = false
    func windowsNow() -> [AXUIElement]? {
        let now = checkedAttrs(app, ["AXWindows"])?["AXWindows"] as? [AXUIElement]
        if now == nil { readFailed = true }
        return now
    }
    let pressed = DispatchTime.now().uptimeNanoseconds
    let status = AXUIElementPerformAction(button, "AXPress" as CFString)
    var opened: [AXUIElement] = []
    let seen = waitFor(2) {
        guard let now = windowsNow() else { return false }
        opened = newWindows(before: baseline, after: now, same: { CFEqual($0, $1) })
        guard opened.count == 1 else { return false }
        guard let summary = modalSummary(opened[0]) else {
            readFailed = true
            return false
        }
        return isExpandDialog(summary)
    }
    let dialogMs = Int((DispatchTime.now().uptimeNanoseconds - pressed) / 1_000_000)
    var full: String?
    var gone = false
    if seen {
        let dialog = opened[0]
        full = expandedText(
            preview: preview,
            dialogText: firstDescendant(of: dialog, role: "AXTextArea").flatMap { text($0, "AXValue") })
        gone =
            pressClose(dialog)
            && waitFor(1) {
                guard let now = windowsNow() else { return false }
                return now.count == baseline.count && !now.contains { CFEqual($0, dialog) }
            }
    }
    if let problem = expandOutcome(seen: seen, gone: gone, readFailed: readFailed) {
        let press = status == .success ? "" : "; the press returned AX error \(axErrorName(status))"
        fail(
            "\(problem)\(press) ('\(title)'): close any KakaoTalk window titled 'Window'; the relay blocks collection until no KakaoTalk dialog is open")
    }
    guard let full else {
        fail("[EXPAND_MISMATCH] the dialog's text does not start with the preview; it was closed and nothing is returned ('\(title)'); the relay files the preview")
    }
    emit(["ok": true, "text": full, "dialog_ms": dialogMs])
}

/// `doctor`'s cheap Accessibility probe: report whether macOS has granted
/// this binary Accessibility, with no KakaoTalk window (or KakaoTalk running
/// at all) required.
func commandCheck() {
    emit(["trusted": AXIsProcessTrusted()])
}

// No event is sent. A stopped target or a decision that needs a dialog
// tells us nothing about consent. Never call the activating status path.
func automationGrant() -> String {
    let identifier = "com.apple.systemevents"
    guard !NSRunningApplication.runningApplications(withBundleIdentifier: identifier).isEmpty
    else { return "unknown" }
    let target = NSAppleEventDescriptor(bundleIdentifier: identifier)
    let wildcard = AEEventClass(typeWildCard)
    switch AEDeterminePermissionToAutomateTarget(target.aeDesc, wildcard, wildcard, false) {
    case noErr: return "granted"
    case OSStatus(errAEEventNotPermitted): return "denied"
    default: return "unknown"
    }
}

func commandPermissions() {
    emit([
        "accessibility": AXIsProcessTrusted() ? "granted" : "denied",
        "automation": automationGrant(),
    ])
}

// Only after confirmation. Inspect the installed version of the running
// app and the selected chat list. The matching label or button gives the language.
func commandSetupInfo() {
    let running = runningKakao()
    var info = (reason: SetupInfoReason.notRunning, language: "unknown")
    var reply: [String: Any] = ["os_major": ProcessInfo.processInfo.operatingSystemVersion.majorVersion]
    if let running {
        let bundle = running.bundleURL.flatMap { Bundle(url: $0) }
        let version = bundle?.object(forInfoDictionaryKey: "CFBundleShortVersionString") as? String
        reply["app_version"] = version
        if AXIsProcessTrusted(), version != nil {
            activate(running)
            let app = appElement(running, timeout: nativeMessagingTimeout)
            info = waitForSetupInfo(waitFor: waitFor) {
                let result = tabReader.setupWindowInfo(app: app)
                return (result.reason, result.language)
            }
        } else {
            info.reason = .inspectionFailed
        }
    }
    reply["reason"] = info.reason.rawValue
    reply["ui_language"] = info.language
    emit(reply)
}

func strictAttrs(_ element: AXUIElement, _ names: [String]) -> [String: AnyObject]? {
    try? readAttrs(element, names, strict: true).get()
}

// MARK: - status

func probeAttrs(_ element: AXUIElement, _ names: [String]) -> [String: AnyObject]? {
    strictAttrs(element, names).flatMap(validatedProbeAttributes)
}

/// Unlike the diagnostic snapshot, the probe must preserve read failures.
/// Only direct children are needed for the tab bar and attached sheets.
func probeWindowSummary(_ window: AXUIElement) -> WindowSummary? {
    let keys = ["AXRole", "AXSubrole", "AXIdentifier", "AXTitle", "AXChildren"]
    guard let attrs = probeAttrs(window, keys),
        let role = attrs["AXRole"] as? String,
        let children = attrs["AXChildren"] as? [AXUIElement]
    else { return nil }
    let summary = WindowSummary(
        role: role, subrole: attrs["AXSubrole"] as? String,
        identifier: attrs["AXIdentifier"] as? String, title: attrs["AXTitle"] as? String)
    let names = isMainWindow(summary) ? ["AXRole", "AXIdentifier"] : ["AXRole"]
    let details = children.map { child -> (role: String, identifier: String?)? in
        guard let childAttrs = probeAttrs(child, names),
            let role = childAttrs["AXRole"] as? String
        else { return nil }
        return (role, childAttrs["AXIdentifier"] as? String)
    }
    return probeWindow(summary, children: details)
}

/// The first probe is passive. For a pending send only, the relay can
/// request one activation of an already running app whose window list
/// still reads empty in the background. Never launch, open a room, press
/// a control, read a transcript or save a snapshot.
func commandProbe(allowActivation: Bool) {
    let blocked = ["ok": true, "ready": false, "background_empty": false]
    guard AXIsProcessTrusted(), let running = runningKakao() else {
        emit(blocked)
        return
    }
    let app = appElement(running, timeout: nativeMessagingTimeout)
    func summaries() -> [WindowSummary?]? {
        let windows = probeAttrs(app, ["AXWindows"])?["AXWindows"] as? [AXUIElement]
        return windows?.map(probeWindowSummary)
    }
    let windows = summaries()
    if windows?.isEmpty == true {
        let frontmost = checkedAttrs(app, ["AXFrontmost"])?["AXFrontmost"] as? Bool
        if probeNeedsActivation(windows, frontmost: frontmost) {
            guard allowActivation else {
                emit(["ok": true, "ready": false, "background_empty": true])
                return
            }
            activate(running)
            let ready = waitFor(2) { kakaoFrontmost(running) } && probeReady(summaries())
            emit(["ok": true, "ready": ready, "background_empty": false])
            return
        }
    }
    emit(["ok": true, "ready": probeReady(windows), "background_empty": false])
}

/// `status [--snapshot-dir DIR]`: the driver's Accessibility grant,
/// whether KakaoTalk runs (launching it if not), its main window, and the
/// readiness `DriverCore.readiness` decides over the window summaries. A
/// state is a field, never an error. When the main window is up but shows
/// neither the normal chat UI nor the login form, a redacted snapshot of the
/// windows that decision read is saved under `--snapshot-dir` (local only,
/// newest 20 kept).
func commandStatus(_ args: Args) {
    guard AXIsProcessTrusted() else {
        emit(["ok": true, "granted": false])
        return
    }
    var reply: [String: Any] = [
        "ok": true, "granted": true, "running": false, "launched": false, "main_window": false,
        "chat_ui": NSNull(), "logged_in": NSNull(), "locked": NSNull(), "snapshot": NSNull(),
    ]
    if runningKakao() == nil {
        let launch = Process()
        launch.executableURL = URL(fileURLWithPath: "/usr/bin/open")
        launch.arguments = ["-a", "KakaoTalk"]
        try? launch.run()
        launch.waitUntilExit()
        reply["launched"] = true
        // NSWorkspace's list of running apps only changes while the main run
        // loop runs, and this process has none otherwise.
        let deadline = Date().addingTimeInterval(5)
        while runningKakao() == nil && Date() < deadline {
            RunLoop.main.run(until: Date().addingTimeInterval(0.1))
        }
    }
    guard let running = runningKakao() else {
        emit(reply)
        return
    }
    reply["running"] = true
    let app = appElement(running, timeout: nativeMessagingTimeout)
    var windows: [(AXUIElement, WindowSummary)] = []
    // Until the normal chat UI shows, or briefly: a main window can appear
    // before its tab bar does, a freshly launched one most of all.
    _ = waitFor(reply["launched"] as? Bool == true ? 8 : 3) {
        // KakaoTalk's AX window list reads empty while it is not frontmost,
        // and a KakaoTalk launched just now may miss a first activation.
        activate(running)
        windows = elements(app, "AXWindows").map { ($0, windowSummary($0)) }
        return readiness(windows.map(\.1)).chatUI == true
    }
    let state = readiness(windows.map(\.1))
    reply["main_window"] = windows.contains { isMainWindow($0.1) }
    for (key, value) in [("chat_ui", state.chatUI), ("logged_in", state.loggedIn), ("locked", state.locked)] {
        if let value { reply[key] = value }
    }
    // The login form is recognized now; only states nothing recognizes are
    // saved, so they are not crowded out of the newest 20.
    if state.chatUI == false, state.loggedIn == nil, let dir = args.snapshotDir {
        // The main window and the modals the decision counted; chat windows
        // (whose titles are room names) and other windows are left out.
        let shown = windows.filter { isMainWindow($0.1) || isModal($0.1) }
        if let path = saveSnapshot(shown.map(\.0), in: dir) { reply["snapshot"] = path }
    }
    emit(reply)
}

/// A window's role, subrole, identifier and title; for the main window also
/// what its direct children hold: button identifiers, an attached sheet,
/// plain and secure text fields, and a list.
func windowSummary(_ window: AXUIElement) -> WindowSummary {
    let attrs = multiAttrs(window, ["AXRole", "AXSubrole", "AXIdentifier", "AXTitle"])
    var summary = WindowSummary(
        role: attrs["AXRole"] as? String ?? "", subrole: attrs["AXSubrole"] as? String,
        identifier: attrs["AXIdentifier"] as? String, title: attrs["AXTitle"] as? String)
    guard isMainWindow(summary) else { return summary }
    for child in children(window) {
        let childAttrs = multiAttrs(child, ["AXRole", "AXSubrole", "AXIdentifier"])
        let childRole = childAttrs["AXRole"] as? String
        switch childRole {
        case "AXButton":
            if let id = childAttrs["AXIdentifier"] as? String { summary.buttons.append(id) }
        case "AXSheet": summary.hasSheet = true
        case "AXTextField", "AXSecureTextField":
            if childRole == "AXSecureTextField"
                || childAttrs["AXSubrole"] as? String == "AXSecureTextField"
            {
                summary.secureFields += 1
            } else {
                summary.textFields += 1
            }
        case "AXScrollArea", "AXTable", "AXOutline": summary.hasList = true
        default: break
        }
    }
    return summary
}

/// The AX tree under `element`, bounded: a sheet over the main window still
/// leaves the chat list (over 1,000 rows) in the tree.
/// ponytail: fixed caps (depth 12, 40 children per element, 3,000 elements,
/// 10 s, 2 s for a Save dialog); raise them if a saved snapshot turns out to
/// miss the part that matters.
func snapshotNode(_ element: AXUIElement, depth: Int, budget: inout Int, deadline: Date)
    -> SnapshotNode
{
    let attrs = multiAttrs(
        element,
        ["AXRole", "AXSubrole", "AXIdentifier", "AXTitle", "AXValue", "AXDescription", "AXChildren"])
    budget -= 1
    var node = SnapshotNode(
        role: attrs["AXRole"] as? String ?? "", subrole: attrs["AXSubrole"] as? String,
        identifier: attrs["AXIdentifier"] as? String, title: attrs["AXTitle"] as? String,
        value: attrs["AXValue"] as? String, description: attrs["AXDescription"] as? String)
    guard depth < 12 else { return node }
    for child in (attrs["AXChildren"] as? [AXUIElement] ?? []).prefix(40) {
        guard budget > 0, Date() < deadline else { break }
        node.children.append(snapshotNode(child, depth: depth + 1, budget: &budget, deadline: deadline))
    }
    return node
}

/// Save one redacted snapshot of `windows` as `<prefix>-<timestamp>.json` in
/// `dir`, keep the newest 20, and return its path; nil (with a note) when it
/// cannot be written. The walk stops after `seconds`; `prefix` names the pool
/// (`dialog` for press-save's); `hideTitles` redacts each root's title.
func saveSnapshot(
    _ windows: [AXUIElement], in dir: String, seconds: Double = 10, prefix: String = "status",
    hideTitles: Bool = false
) -> String? {
    var budget = 3000
    let deadline = Date().addingTimeInterval(seconds)
    let nodes = windows.map {
        redacted(snapshotNode($0, depth: 0, budget: &budget, deadline: deadline), hideTitle: hideTitles)
            .json
    }
    let stamp = DateFormatter()
    stamp.locale = Locale(identifier: "en_US_POSIX")
    stamp.timeZone = TimeZone(identifier: "UTC")
    stamp.dateFormat = "yyyyMMdd-HHmmss-SSS"
    let folder = URL(fileURLWithPath: dir, isDirectory: true)
    let file = folder.appendingPathComponent("\(prefix)-\(stamp.string(from: Date())).json")
    let body: [String: Any] = ["taken_at": iso8601.string(from: Date()), "windows": nodes]
    do {
        try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
        let data = try JSONSerialization.data(
            withJSONObject: body, options: [.prettyPrinted, .sortedKeys, .withoutEscapingSlashes])
        try data.write(to: file, options: .atomic)
        let names = try FileManager.default.contentsOfDirectory(atPath: folder.path)
        for name in snapshotsToPrune(names, prefix: prefix) {
            try? FileManager.default.removeItem(at: folder.appendingPathComponent(name))
        }
        return file.path
    } catch {
        note("cannot save the \(prefix) snapshot in \(dir): \(error)")
        return nil
    }
}

// MARK: - chats

/// One pass over the main window's chat-list table, no interpretation: the
/// per-row items carry the room title, its preview, and its date/unread
/// labels, and recognizing which is which happens in Rust where it can be
/// unit-tested against fixtures. Unlike `read` this has
/// no window to open. Recheck the list here in case it changed after
/// the relay's guard.
func commandChats(_ args: Args) {
    let limit = max(1, args.limit ?? 200)
    let (_, _, main) = ensureMainWindow()
    guard let table = regularList(in: main) else {
        fail("[WINDOW_NOT_READY] no chat-list table in the main window")
    }
    let rows = Array(children(table).prefix(limit))
    var dumped: [[String: Any]] = []
    for (index, row) in rows.enumerated() {
        let attrs = multiAttrs(row, dumpAttributes)
        var items: [[String: Any]] = []
        dumpItems(attrs["AXChildren"] as? [AXUIElement] ?? [], depth: 1, into: &items)
        // The title as `open` matches it, so no room is registered with the
        // label. Only a title with a separator can carry one.
        if let at = items.firstIndex(where: {
            let item = roleAndText($0)
            return item.role == "AXStaticText" && isRowTitle(item.text)
        }) {
            let text = roleAndText(items[at]).text
            if text.contains(", ") {
                if let title = rowTitle(row).read.title ?? rowTitle(row).read.title {
                    if title != normalizedTitle(text) { items[at]["value"] = title }
                } else {
                    // The label may be in there: an empty row counts as
                    // unnamed and is never offered as a room.
                    items = []
                }
            }
        }
        var entry: [String: Any] = ["index": index, "items": items]
        if let box = frame(attrs) { entry["frame"] = box.json }
        dumped.append(entry)
    }
    emit([
        "fetched_at": iso8601.string(from: Date()),
        "rows": dumped,
    ])
}

// MARK: - Entry point

// Parse the raw arguments before the permissive legacy flags parser.
if CommandLine.arguments.dropFirst().first == "export-text" {
    commandExportText(Array(CommandLine.arguments.dropFirst(2)))
}
if CommandLine.arguments.dropFirst().first == "export-check" {
    commandExportCheck(Array(CommandLine.arguments.dropFirst(2)))
}

let args = Args.parse(CommandLine.arguments)
switch args.command {
case "rows": commandRows(args)
case "press-save": commandPressSave(args)
case "download-photo": commandDownloadPhoto(args)
case "scroll-bottom": commandScrollBottom(args)
case "close": commandClose(args)
case "close-strays": commandCloseStrays()
case "tab": commandTab()
case "press-chats": commandPressChats(args)
case "open": commandOpen(args)
case "read": commandRead(args)
case "chats": commandChats(args)
case "check": commandCheck()
case "probe": commandProbe(allowActivation: CommandLine.arguments.dropFirst(2).elementsEqual(["--activate"]))
case "permissions": commandPermissions()
case "setup-info": commandSetupInfo()
case "status": commandStatus(args)
case "send": commandSend(args)
case "expand": commandExpand(CommandLine.arguments)
// No way to send an image is known: fail before touching KakaoTalk.
case "send-image": fail("[UNSUPPORTED] send-image is not implemented; no image send path has been observed")
default:
    fail(
        "unknown command \"\(args.command)\"; expected rows, press-save, scroll-bottom, close, "
            + "close-strays, tab, press-chats, open, read, chats, check, probe, permissions, setup-info, status, "
            + "send, send-image, export-text, export-check or expand")
}
