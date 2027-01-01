import AppKit
import ApplicationServices
import DriverCore
import Foundation

private typealias View = ExportNode<AXUIElement>
private let uncertain = "[REFUSED] Cannot verify the export controls. Inspect the room and any open dialog before continuing."
private let wrongFolder = "[REFUSED] folder mismatch. Save once by hand in the configured private export folder."
private let missingFile = "[REFUSED] export missing. Check for another folder with the same name. Nothing was deleted."

private func exportView(_ root: AXUIElement) throws -> View {
    try readExportView(root, read: strictAttrs, frameOf: { frame($0)?.rect })
}

/// Wait only for observations. Every input is outside the wait closures.
private func awaitExport<T>(_ seconds: Double, _ read: @escaping () throws -> T) -> T {
    switch waitForExport(until: { waitFor(seconds, $0) }, read: read) {
    case .ready(let value): return value
    case .refuse: fail(uncertain)
    case .notReady:
        fail("[TIMEOUT] Cannot confirm the export step. Inspect the open window and export folder.")
    }
}

/// A fresh read outside the wait must still identify the same target.
private func verifiedTarget<T: Equatable>(_ read: @escaping () throws -> T) -> T {
    let target = awaitExport(3, read)
    guard confirmExportTarget(target, read: read) else { fail(uncertain) }
    return target
}

/// A pending export can leave controls open. Never activate or launch the
/// app, post input, or try to dismiss anything on this path.
func commandExportCheck(_ arguments: [String]) -> Never {
    let refusal = "[REFUSED] Cannot confirm that settings, sheets and menus are closed."
    guard arguments.isEmpty, AXIsProcessTrusted() else { fail(refusal) }
    let app = runningKakao().map { appElement($0, timeout: nativeMessagingTimeout) }
    switch exportCheck(app: app, read: strictAttrs, decode: { axElement($0) }) {
    case .clear: emit(["clear": true])
    case .open: emit(["clear": false])
    case .backgroundEmpty: emit(["background_empty": true])
    case .incomplete: fail(refusal)
    }
    exit(0)
}

func commandExportText(_ arguments: [String]) -> Never {
    var attempted = false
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
        guard kakaoFrontmost(running) else {
            refuse("[NOT_FRONTMOST] Bring KakaoTalk to the front and inspect any open dialog.")
        }
    }
    func windows() -> [AXUIElement]? {
        front()
        return strictAttrs(app, ["AXWindows"])?["AXWindows"] as? [AXUIElement]
    }
    guard let baseline = windows(), !baseline.isEmpty else { refuse(uncertain) }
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
            else { refuse(uncertain) }
        }
        guard let target = try? exportView(element), target.allows(action) else { refuse(uncertain) }
        front()
        // The call itself can time out after delivering the press.
        attempted = true
        let status = AXUIElementPerformAction(element, "AXPress" as CFString)
        guard status == .success || (action == .menu && status == .cannotComplete) else {
            if status == .cannotComplete { fail("[TIMEOUT] The press may have worked. Inspect the room and export folder.") }
            fail(uncertain)
        }
        return status.rawValue
    }

    guard let initial = try? roomView(), let menu = initial.menuButton(open: false)
    else { refuse(uncertain) }
    let menuStatus = press(.menu, menu.element)
    func focusedWindow() -> AXUIElement? {
        axElement(strictAttrs(app, ["AXFocusedWindow"])?["AXFocusedWindow"])
    }
    let item = verifiedTarget {
        try roomView().focusedTarget(focus: focusedWindow) {
            try $0.observeMenuItem(button: menu.element, status: menuStatus)
        }
    }
    _ = press(.settings, item)

    let dialog: AXUIElement = awaitExport(3) {
        guard let added = try exportDialog(baseline: baseline, windows: windows(), phase: .opening)
        else { throw ExportReadError.incomplete }
        return added
    }
    func settings<T>(_ select: (View) throws -> T) throws -> T {
        _ = try exportDialog(baseline: baseline, windows: windows(), phase: .settings(dialog))
        guard let sheet = sheetState(of: room) else { throw ExportReadError.incomplete }
        guard !sheet else { throw ExportReadError.mismatch }
        return try exportView(dialog).focusedTarget(focus: focusedWindow, select: select)
    }

    let pane = verifiedTarget { try settings { try $0.observePane(room: request.room) } }
    _ = press(.pane, pane)
    let document = verifiedTarget { try settings { try $0.observeDocument() } }
    _ = press(.document, document)

    func readPanel() throws -> ExportPanel<AXUIElement> {
        try settings { try $0.observePanel(request) }
    }
    let panel = awaitExport(3, readPanel)
    let filename: String
    let before: Set<String>
    switch panel {
    case .cancel(let cancel):
        guard confirmExportTarget(panel, read: readPanel) else { fail(uncertain) }
        _ = press(.cancel, cancel)
        fail(wrongFolder)
    case .save(let button, let name):
        filename = name
        do { before = try folder.beforeSaving(name) }
        catch { fail("[REFUSED] Check the private folder and make sure the proposed export does not already exist.") }
        switch try? readPanel() {
        case .cancel(let cancel):
            _ = press(.cancel, cancel)
            fail(wrongFolder)
        case .save(let fresh, let sameName):
            guard CFEqual(fresh, button), sameName == name,
                (try? folder.beforeSaving(name)) == before
            else { fail(uncertain) }
            _ = press(.save, fresh)
        case nil: fail(uncertain)
        }
    }

    // No OK or close on an unverified save. The panel cannot tell two
    // equally named folders apart. Never look outside the configured one.
    func readOK() throws -> AXUIElement {
        try settings { try $0.observeCompletion() }
    }
    let ok = awaitExport(60, readOK)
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
        } catch { fail(uncertain) }
    }
    guard let file = sample else { fail(missingFile) }
    guard stable else { fail("[TIMEOUT] Export is not stable. Check the file and completion sheet.") }
    guard confirmExportTarget(ok, read: readOK), (try? folder.saved(filename, after: before)) == file
    else { fail(uncertain) }
    _ = press(.ok, ok)
    let close = verifiedTarget { try settings { try $0.observeClose() } }
    _ = press(.close, close)
    awaitExport(3) {
        _ = try exportDialog(baseline: baseline, windows: windows(), phase: .closing(dialog))
    }
    guard (try? folder.saved(filename, after: before)) == file else { fail(uncertain) }
    emit(["file": filename, "device": file.device, "inode": file.inode, "size": file.size])
    exit(0)
}

private extension Array {
    var only: Element? { count == 1 ? first : nil }
}
