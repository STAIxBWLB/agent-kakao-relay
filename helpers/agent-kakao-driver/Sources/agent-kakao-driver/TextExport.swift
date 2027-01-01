import AppKit
import ApplicationServices
import DriverCore
import Foundation

private typealias View = ExportNode<AXUIElement>
private let uncertain = "[REFUSED] Cannot verify the export controls. Inspect the room and any open dialog before continuing."
private let wrongFolder = "[REFUSED] folder mismatch. Save once by hand in the configured private export folder."
private let missingFile = "[REFUSED] export missing. Check for another folder with the same name. Nothing was deleted."

/// Bound the walk, skip transcripts and directory listings, and never treat
/// a partial read as evidence that a control or sheet is absent.
private func exportView(_ root: AXUIElement, onFailure: (String) -> Never = fail) -> View {
    var remaining = 500
    func visit(_ element: AXUIElement, depth: Int) -> View {
        guard depth <= 16, remaining > 0, let attrs = strictAttrs(element, [
            "AXRole", "AXSubrole", "AXTitle", "AXDescription", "AXValue", "AXIdentifier",
            "AXEnabled", "AXChildren", "AXPosition", "AXSize",
        ]), let role = attrs["AXRole"] as? String, !role.isEmpty,
            let children = rowChildren(attrs, as: AXUIElement.self)
        else { onFailure(uncertain) }
        remaining -= 1
        if ["AXWindow", "AXSheet", "AXMenu"].contains(role) && attrs["AXChildren"] == nil {
            onFailure(uncertain)
        }
        for key in ["AXSubrole", "AXTitle", "AXDescription", "AXIdentifier"] {
            if let value = attrs[key], !(value is String) { onFailure(uncertain) }
        }
        if ["AXButton", "AXMenuItem", "AXPopUpButton", "AXTextField"].contains(role),
            let value = attrs["AXValue"], !(value is String)
        {
            onFailure(uncertain)
        }
        let opaque = ["AXTable", "AXOutline", "AXList", "AXBrowser", "AXTextArea", "AXImage", "AXLink"]
        return View(
            element, role, subrole: attrs["AXSubrole"] as? String,
            identifier: attrs["AXIdentifier"] as? String, title: attrs["AXTitle"] as? String,
            detail: attrs["AXDescription"] as? String, value: attrs["AXValue"] as? String,
            enabled: attrs["AXEnabled"] as? Bool == true, frame: frame(attrs)?.rect,
            children: opaque.contains(role) ? [] : children.map { visit($0, depth: depth + 1) })
    }
    return visit(root, depth: 0)
}

/// Wait only for observations. Every input is outside the wait closures.
private func awaitExport<T>(_ seconds: Double, _ read: () -> T?) -> T {
    var found: T?
    _ = waitFor(seconds) {
        found = read()
        return found != nil
    }
    guard let found else {
        fail("[TIMEOUT] Cannot confirm the export step. Inspect the open window and export folder.")
    }
    return found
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
    func windows() -> [AXUIElement] {
        front()
        guard let list = strictAttrs(app, ["AXWindows"])?["AXWindows"] as? [AXUIElement],
            !list.isEmpty
        else { refuse(uncertain) }
        return list
    }
    let baseline = windows()
    guard baseline.allSatisfy({ window in
        guard let attrs = strictAttrs(window, ["AXRole", "AXSubrole"]),
            attrs["AXRole"] as? String == "AXWindow",
            let kind = attrs["AXSubrole"] as? String,
            kind != "AXDialog", kind != "AXSystemDialog", sheetState(of: window) == false
        else { return false }
        return true
    }) else { refuse("[REFUSED] Close any existing settings window or dialog before exporting.") }

    func newDialog() -> AXUIElement? {
        let now = windows()
        let added = newWindows(before: baseline, after: now, same: { CFEqual($0, $1) })
        guard added.count <= 1, now.count == baseline.count + added.count,
            newWindows(before: now, after: baseline, same: { CFEqual($0, $1) }).isEmpty
        else { refuse(uncertain) }
        return added.first
    }

    let rooms = roomWindows(request.room, number: request.window, among: baseline, in: app)
    guard rooms.count == 1, let room = rooms.first, let summary = probeWindowSummary(room),
        roomWindowRefusal([summary]) == nil
    else { refuse("[REFUSED] Select exactly one open room before exporting.") }

    func roomView() -> View {
        guard newDialog() == nil, isKeyWindow(room, of: app), dialogGuard(room, in: app) == nil,
            let current = roomWindows(request.room, number: request.window, in: app).only,
            CFEqual(current, room)
        else { refuse(uncertain) }
        return exportView(room, onFailure: refuse)
    }

    func press(_ action: ExportPress, _ element: AXUIElement) -> Int32 {
        guard exportView(element, onFailure: refuse).allows(action) else { refuse(uncertain) }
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

    guard let menu = roomView().menuButton(open: false) else { refuse(uncertain) }
    let menuStatus = press(.menu, menu.element)
    let item: AXUIElement = awaitExport(3) {
        let view = roomView()
        guard let button = view.menuButton(open: true) else {
            if view.menuButton(open: false) != nil { return nil }
            fail(uncertain)
        }
        guard CFEqual(menu.element, button.element),
            let item = view.settingsItem(afterMenu: menuStatus)
        else { fail(uncertain) }
        return item
    }
    _ = press(.settings, item)

    let dialog = awaitExport(3, newDialog)
    func currentDialog() -> AXUIElement {
        guard let current = newDialog(), CFEqual(current, dialog), sheetState(of: room) == false
        else { fail(uncertain) }
        return current
    }
    func settings() -> View {
        let current = currentDialog()
        guard isExpandDialog(modalSummary(current)) else { fail(uncertain) }
        let view = exportView(current)
        guard isKeyWindow(current, of: app) || view.children.contains(where: {
            $0.role == "AXSheet" && isKeyWindow($0.element, of: app)
        }) else { fail(uncertain) }
        return view
    }
    // The new window can appear before focus and the first pane arrive.
    // Keep its identity pinned and wait only for a verified observation.
    let pane: AXUIElement = awaitExport(3) {
        let current = currentDialog()
        guard isKeyWindow(current, of: app), isExpandDialog(modalSummary(current)) else { return nil }
        let view = exportView(current)
        guard isKeyWindow(current, of: app) else { return nil }
        return view.paneButton(room: request.room)
    }
    _ = press(.pane, pane)
    let document = awaitExport(3) { settings().documentButton() }
    _ = press(.document, document)

    let panel = awaitExport(3) { settings().panel(request) }
    let filename: String
    let before: Set<String>
    switch panel {
    case .cancel(let cancel):
        _ = press(.cancel, cancel)
        fail(wrongFolder)
    case .save(let button, let name):
        filename = name
        do { before = try folder.beforeSaving(name) }
        catch { fail("[REFUSED] Check the private folder and make sure the proposed export does not already exist.") }
        switch settings().panel(request) {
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
    let ok = awaitExport(60) { settings().completionButton() }
    var sample: ExportFolder.File?
    var since = ProcessInfo.processInfo.systemUptime
    let stable = waitFor(3) {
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
    guard let fresh = settings().completionButton(), CFEqual(fresh, ok),
        (try? folder.saved(filename, after: before)) == file
    else { fail(uncertain) }
    _ = press(.ok, fresh)
    let close = awaitExport(3) { settings().closeButton() }
    _ = press(.close, close)
    guard waitFor(3, { newDialog() == nil }) else {
        fail("[TIMEOUT] Check whether the settings window closed. The export was kept.")
    }
    guard (try? folder.saved(filename, after: before)) == file else { fail(uncertain) }
    emit(["file": filename, "device": file.device, "inode": file.inode, "size": file.size])
    exit(0)
}

private extension Array {
    var only: Element? { count == 1 ? first : nil }
}
