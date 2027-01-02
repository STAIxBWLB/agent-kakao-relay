import AppKit
import ApplicationServices
import DriverCore
import Foundation

private typealias View = ExportNode<AXUIElement>

// The relay supplies the wording for these fixed step codes.
private extension ExportStep {
    func error(_ kind: String = "[REFUSED]") -> String { "\(kind) export-step:\(rawValue)" }
}

private let missingFile = "[REFUSED] export missing. Check for another folder with the same name. Nothing was deleted."

private func exportView(_ root: AXUIElement, folderName: String? = nil) throws -> View {
    try readExportView(root, folderName: folderName, read: strictAttrs, frameOf: { frame($0)?.rect })
}

/// Wait only for observations. Every input is outside the wait closures.
private func awaitExport<T>(_ step: ExportStep, _ seconds: Double, _ read: @escaping () throws -> T) -> T {
    switch waitForExport(until: { waitFor(seconds, $0) }, read: read) {
    case .ready(let value): return value
    case .refuse: fail(step.error())
    case .notReady: fail(step.error("[TIMEOUT]"))
    }
}

/// A fresh read outside the wait must still identify the same target.
private func verifiedTarget<T: Equatable>(_ step: ExportStep, _ read: @escaping () throws -> T) -> T {
    let target = awaitExport(step, 3, read)
    guard confirmExportTarget(target, read: read) else { fail(step.error()) }
    return target
}

/// A pending export can leave controls open. Never activate or launch the
/// app, post input, or try to dismiss anything on this path.
func commandExportCheck(_ arguments: [String]) -> Never {
    let refusal = "[REFUSED] Cannot confirm that settings, sheets and menus are closed."
    guard arguments.isEmpty, AXIsProcessTrusted() else { fail(refusal) }
    let running = runningKakao()
    let app = running.map { appElement($0, timeout: nativeMessagingTimeout) }
    let walk = exportCheck(app: app, read: strictAttrs, decode: { axElement($0) })
    let result = exportCheckWithPopups(walk, pid: running.map { Int($0.processIdentifier) }) {
        CGWindowListCopyWindowInfo(.optionOnScreenOnly, kCGNullWindowID) as? [[String: Any]]
    }
    switch result {
    case .clear: emit(["clear": true])
    case .open: emit(["clear": false])
    case .backgroundEmpty: emit(["background_empty": true])
    case .incomplete: fail(refusal)
    }
    exit(0)
}

func commandExportText(_ arguments: [String]) -> Never {
    var attempted = false
    var step = ExportStep.menu
    var okSucceeded = false
    func refuse(_ message: String) -> Never {
        if attempted { fail(message) }
        emit(["error": message, "pressed": false])
        exit(0)
    }
    guard let request = TextExportRequest(arguments) else {
        refuse("[REFUSED] export-text needs TITLE --folder ABSOLUTE_PATH [--window N].")
    }
    guard let folder = try? ExportFolder(path: request.folder) else {
        refuse("[REFUSED] Check that the export folder belongs to you, has mode 0700 and is not linked.")
    }
    guard AXIsProcessTrusted(), let running = runningKakao() else {
        refuse("[REFUSED] Check Accessibility permission and open the room first.")
    }
    let app = appElement(running, timeout: nativeMessagingTimeout)
    func front() {
        guard step.allowsFront(kakaoFrontmost: kakaoFrontmost(running), okSucceeded: okSucceeded) else {
            refuse(step.error("[NOT_FRONTMOST]"))
        }
    }
    func windows() -> [AXUIElement]? {
        front()
        return strictAttrs(app, ["AXWindows"])?["AXWindows"] as? [AXUIElement]
    }
    guard let baseline = windows(), !baseline.isEmpty else { refuse(step.error()) }
    guard baseline.allSatisfy({ window in
        guard let attrs = strictAttrs(window, ["AXRole", "AXSubrole"]),
            attrs["AXRole"] as? String == "AXWindow",
            let kind = attrs["AXSubrole"] as? String,
            kind != "AXDialog", kind != "AXSystemDialog", sheetState(of: window) == false
        else { return false }
        return true
    }) else { refuse("[REFUSED] Close any existing settings window or dialog before exporting.") }

    let rooms = roomWindows(request.room, number: request.window, among: baseline, in: app)
    guard rooms.count == 1, let room = rooms.first, let summary = probeWindowSummary(room),
        roomWindowRefusal([summary]) == nil, let originalTitle = summary.title
    else { refuse("[REFUSED] Select exactly one open room before exporting.") }

    func roomView() throws -> View {
        guard let current = windows() else { throw ExportReadError.incomplete }
        _ = try exportDialog(baseline: baseline, windows: current, phase: .room)
        let summaries = current.map(modalSummary)
        guard let sheet = sheetState(of: room), !summaries.contains(where: { $0 == nil })
        else { throw ExportReadError.incomplete }
        guard dialogRefusal(roomHasSheet: sheet, windows: summaries) == nil
        else { throw ExportReadError.mismatch }
        let view = try exportView(room)
        guard let title = view.title, let subrole = view.subrole else { throw ExportReadError.incomplete }
        guard title == originalTitle, subrole == "AXStandardWindow", view.role == "AXWindow"
        else { throw ExportReadError.mismatch }
        return view
    }

    func press(_ action: ExportPress, _ element: AXUIElement) -> Int32 {
        // Re-resolve the pinned chat at the point of input. A failed lookup
        // here is final, including a missing window-server frame.
        if action == .menu || action == .settings {
            guard let current = roomWindows(request.room, number: request.window, in: app).only,
                CFEqual(current, room), isKeyWindow(room, of: app)
            else { refuse(step.error()) }
        }
        guard let target = try? exportView(element, folderName: request.folderName),
            target.allows(action, folderName: request.folderName),
            action != .menu || target.menuButton(open: false) != nil
        else { refuse(step.error()) }
        front()
        // The call itself can time out after delivering the press.
        attempted = true
        let status = AXUIElementPerformAction(element, "AXPress" as CFString)
        guard status == .success || (action == .menu && status == .cannotComplete) else {
            if status == .cannotComplete { fail(step.error("[TIMEOUT]")) }
            fail(step.error())
        }
        return status.rawValue
    }

    guard let initial = try? roomView(), let menu = initial.menuButton(open: false)
    else { refuse(step.error()) }
    let menuStatus = press(.menu, menu.element)
    func focusedWindow() -> AXUIElement? {
        axElement(strictAttrs(app, ["AXFocusedWindow"])?["AXFocusedWindow"])
    }
    // A transient observation may recover for the ordinary settings press.
    // It cannot authorize an app-wide key after losing sight of the menu.
    var mayDismiss = true
    func selection() throws -> (View, ExportMenuTarget<AXUIElement>) {
        let view: View
        do { view = try roomView() }
        catch {
            mayDismiss = false
            throw error
        }
        let key = focusedWindow()
        if key != room { mayDismiss = false }
        let target = try view.focusedTarget(focus: { key }) {
            try $0.observeMenuItem(button: menu.element, status: menuStatus)
        }
        return (view, target)
    }
    let (opened, choice) = awaitExport(step, 3, selection)
    step = .settings
    switch choice {
    case .settings(let item):
        guard confirmExportTarget(choice, read: { try selection().1 }) else { fail(step.error()) }
        _ = press(.settings, item)
    case .unavailable:
        guard mayDismiss else { fail(step.error()) }
        step = .menuClose
        // Prepare both events before the final read. Escape targets the process
        // and could hide the room if the menu has already gone.
        guard let source = CGEventSource(stateID: .combinedSessionState),
            let down = CGEvent(keyboardEventSource: source, virtualKey: 53, keyDown: true),
            let up = CGEvent(keyboardEventSource: source, virtualKey: 53, keyDown: false)
        else { fail(step.error()) }
        down.flags = []
        up.flags = []
        let closed = closeExportMenu(
            before: initial, opened: opened, button: menu.element, status: menuStatus, baseline: baseline,
            screen: { allowed in
                exportCheck(app: app, read: strictAttrs, decode: { axElement($0) },
                    expectedWindows: baseline, allowing: allowed.map { (menu.element, $0) })
            },
            read: {
                guard let current = windows(), current == baseline,
                    current.allSatisfy({ sheetState(of: $0) == false }),
                    let pinned = roomWindows(request.room, number: request.window, among: current, in: app).only,
                    let view = try? roomView(), let latest = windows(),
                    let owner = try? exportView(menu.element)
                else { return nil }
                // The button may have changed during the room walk.
                if view.menuButton(open: false) != nil {
                    guard owner.menuButton(open: false)?.element == menu.element else { return nil }
                } else if !confirmExportTarget(choice, read: {
                    try owner.observeMenuItem(button: menu.element, status: menuStatus)
                }) { return nil }
                return (view, latest, pinned, focusedWindow(), kakaoFrontmost(running))
            },
            escape: {
                down.postToPid(running.processIdentifier)
                up.postToPid(running.processIdentifier)
            }, until: { done in
                let deadline = ProcessInfo.processInfo.systemUptime + 3
                return waitFor(3, done) && ProcessInfo.processInfo.systemUptime <= deadline
            })
        guard closed else { fail(step.error()) }
        emit(["menu_closed": true])
        exit(0)
    }

    step = .dialog
    let dialog: AXUIElement = awaitExport(step, 3) {
        guard let added = try exportDialog(baseline: baseline, windows: windows(), phase: .opening)
        else { throw ExportReadError.incomplete }
        return added
    }
    func settings<T>(_ select: (View) throws -> T) throws -> T {
        _ = try exportDialog(baseline: baseline, windows: windows(), phase: .settings(dialog))
        guard let sheet = sheetState(of: room) else { throw ExportReadError.incomplete }
        guard !sheet else { throw ExportReadError.mismatch }
        return try exportView(dialog, folderName: request.folderName)
            .focusedTarget(focus: focusedWindow, select: select)
    }

    step = .pane
    let pane = verifiedTarget(step) { try settings { try $0.observePane(room: request.room) } }
    _ = press(.pane, pane)
    step = .document
    let document = verifiedTarget(step) { try settings { try $0.observeDocument() } }
    _ = press(.document, document)

    step = .panel
    let (initialPanel, target) = awaitExport(step, 3) {
        try settings { ($0, try $0.observePanel(request)) }
    }
    if case .cancel = target { step = .folderOpen }
    var listing: (name: String, files: Set<String>)?
    func panelAction(_ action: ExportFolderAction<AXUIElement>) -> Bool {
        switch action {
        case .open(let popup):
            step = .folderOpen
            _ = press(.folderPopup, popup)
        case .choose(let item):
            step = .folderChoose
            _ = press(.folderItem, item)
        case .dismiss(let menu, let reason):
            step = .folderClose
            // AXCancel is confined to the popup's own freshly checked menu.
            guard let list = try? exportView(menu, folderName: request.folderName),
                (try? list.folderChoice(named: request.folderName)) == .dismiss(reason)
            else { return false }
            front()
            return AXUIElementPerformAction(menu, "AXCancel" as CFString) == .success
        case .cancel(let cancel):
            step = .cancel
            _ = press(.cancel, cancel)
        case .save(let save):
            step = .save
            guard let listing, (try? folder.beforeSaving(listing.name)) == listing.files else { return false }
            _ = press(.save, save)
        }
        return true
    }
    let outcome: ExportPanelOutcome
    do {
        outcome = try selectExportFolder(
            request: request, initial: initialPanel, read: { try settings { $0 } },
            prepareSave: { name in
                step = .save
                guard let files = try? folder.beforeSaving(name) else { return false }
                listing = (name, files)
                return true
            }, perform: panelAction, until: { done in
                let deadline = ProcessInfo.processInfo.systemUptime + 3
                return waitFor(3, done) && ProcessInfo.processInfo.systemUptime <= deadline
            })
    } catch ExportReadError.timeout { fail(step.error("[TIMEOUT]")) }
    catch { fail(step.error()) }
    if case .cancelled(let reason) = outcome {
        fail("[REFUSED] export-folder:\(reason.rawValue)")
    }
    guard case .saved(let filename) = outcome, let before = listing?.files else { fail(step.error()) }

    // No OK or close on an unverified save. The panel cannot tell two
    // equally named folders apart. Never look outside the configured one.
    func readOK() throws -> AXUIElement {
        try settings { try $0.observeCompletion() }
    }
    step = .completion
    let ok = awaitExport(step, 60, readOK)
    step = .file
    var sample: ExportFolder.File?
    var since = ProcessInfo.processInfo.systemUptime
    let stable = waitFor(3) {
        front()
        do {
            let file = try folder.saved(filename, after: before)
            let now = ProcessInfo.processInfo.systemUptime
            if sample != file {
                sample = file
                since = now
            }
            return now - since >= 1
        } catch ExportFolder.Failure.missing {
            sample = nil
            return false
        } catch { fail(step.error()) }
    }
    guard let file = sample else { fail(missingFile) }
    guard stable else { fail(step.error("[TIMEOUT]")) }
    step = .ok
    guard confirmExportTarget(ok, read: readOK), (try? folder.saved(filename, after: before)) == file
    else { fail(step.error()) }
    okSucceeded = press(.ok, ok) == 0
    step = .close
    let close = verifiedTarget(step) { try settings { try $0.observeClose() } }
    _ = press(.close, close)
    awaitExport(step, 3) {
        _ = try exportDialog(baseline: baseline, windows: windows(), phase: .closing(dialog))
    }
    guard (try? folder.saved(filename, after: before)) == file else { fail(ExportStep.file.error()) }
    emit(["file": filename, "device": file.device, "inode": file.inode, "size": file.size])
    exit(0)
}

private extension Array {
    var only: Element? { count == 1 ? first : nil }
}
