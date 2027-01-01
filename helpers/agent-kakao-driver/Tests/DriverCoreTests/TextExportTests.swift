import Foundation
import Testing

@testable import DriverCore

private typealias Node = ExportNode<String>
private let room = "Sample Z"
private let stem = "KakaoTalk_Chat_Sample Z_2026-09-11-09-05-04"
private let folder = "/exports/test-z"
private let request = TextExportRequest([room, "--folder", folder])!

private func button(_ label: String) -> Node {
    Node(label, "AXButton", title: label, enabled: true)
}

private func label(_ text: String, y: CGFloat = 0) -> Node {
    Node(text, "AXStaticText", value: text, frame: CGRect(x: 150, y: y, width: 200, height: 20))
}

private func settings(_ content: [Node]) -> Node {
    Node("settings", "AXWindow", subrole: "AXDialog", title: "Window",
        frame: CGRect(x: 0, y: 0, width: 580, height: 480), children: [
            label("Chatroom Settings"),
            Node("close", "AXButton", subrole: "AXCloseButton", enabled: true),
        ] + content)
}

@Test func exportRequiresOneExactRoomAndAnAbsoluteFolder() {
    let parsed = TextExportRequest(["--window", "--folder", folder, "--window", "5"])
    #expect(parsed?.room == "--window")
    #expect(parsed?.window == 5)
    for invalid in [
        [room, "--folder", "relative"], [room, "--folder", "/exports/../other"],
        [room, "--folder", "/"], [room, "--folder", folder, "--folder", folder],
        [room, "--folder", folder, "--window", "-1"], [room, "--folder", folder, "extra"],
        [" ", "--folder", folder],
    ] {
        #expect(TextExportRequest(invalid) == nil)
    }
    #expect(request.filename(stem) == stem + ".csv")
    for invalid in [
        stem + ".csv", stem + "/extra", stem + " (1)", stem.replacingOccurrences(of: room, with: "Sample Y"),
        stem.replacingOccurrences(of: "09-11", with: "02-30"),
    ] {
        #expect(request.filename(invalid) == nil)
    }
}

@Test func aSlashInTheTitleHasTwoPanelSpellingsAndOneDiskName() throws {
    let title = "One/Two/Three"
    let request = try #require(TextExportRequest([title, "--folder", folder]))
    #expect(request.room == title)
    let disk = stem.replacingOccurrences(of: room, with: "One:Two:Three")
    for spelling in [title, "One:Two:Three"] {
        let panel = stem.replacingOccurrences(of: room, with: spelling)
        #expect(request.filename(panel) == disk + ".csv")
    }
    for spelling in ["One/Two:Three", "One:Two/Three", "One/Two/Other"] {
        #expect(request.filename(stem.replacingOccurrences(of: room, with: spelling)) == nil)
    }
    let pane = settings([
        label("Chatroom Information"), label(title),
        Node("upper", "AXButton", enabled: true, frame: CGRect(x: 12, y: 50, width: 60, height: 30)),
        Node("lower", "AXButton", enabled: true, frame: CGRect(x: 12, y: 100, width: 60, height: 30)),
    ])
    #expect(pane.paneButton(room: title) == "lower")
    #expect(pane.paneButton(room: "One:Two:Three") == nil)
}

private typealias Tree = [String: [String: AnyObject]]

private func check(_ tree: Tree) -> ExportCheck {
    exportCheck(app: "app", read: { node, keys in
        tree[node]?.filter { keys.contains($0.key) }
    }, decode: { $0 as? String })
}

@Test func exportCheckRequiresACompleteUnobstructedReadOfEveryWindow() {
    let standard: [String: AnyObject] = [
        "AXRole": "AXWindow" as NSString, "AXSubrole": "AXStandardWindow" as NSString,
        "AXChildren": ["button"] as NSArray,
    ]
    let clear: Tree = [
        "app": [
            "AXRole": "AXApplication" as NSString, "AXWindows": ["main", "room"] as NSArray,
            "AXChildren": ["main", "room", "bar"] as NSArray, "AXFocusedUIElement": "button" as NSString,
        ],
        "main": standard, "room": standard,
        "button": ["AXRole": "AXButton" as NSString],
        "bar": ["AXRole": "AXMenuBar" as NSString, "AXChildren": ["heading"] as NSArray],
        "heading": ["AXRole": "AXMenuBarItem" as NSString, "AXSelected": false as NSNumber],
        "menu": ["AXRole": "AXMenu" as NSString],
        "sheet": ["AXRole": "AXSheet" as NSString],
    ]
    #expect(check(clear) == .clear)
    var unfocused = clear
    unfocused["app"]?["AXFocusedUIElement"] = nil
    #expect(check(unfocused) == .clear)
    var changed = clear
    let unstable = exportCheck(app: "app", read: { node, keys in
        let result = changed[node]?.filter { keys.contains($0.key) }
        if node == "room" { changed["app"]?["AXWindows"] = ["main"] as NSArray }
        return result
    }, decode: { $0 as? String })
    #expect(unstable == .incomplete)
    var interrupted = unfocused
    let opened = exportCheck(app: "app", read: { node, keys in
        let result = interrupted[node]?.filter { keys.contains($0.key) }
        if node == "room" { interrupted["app"]?["AXFocusedUIElement"] = "menu" as NSString }
        return result
    }, decode: { $0 as? String })
    #expect(opened == .open)
    for node in ["app", "main", "room", "button", "bar", "heading"] {
        var broken = clear
        broken[node] = nil
        #expect(check(broken) == .incomplete)
    }
    for (node, key, value) in [
        ("app", "AXFocusedUIElement", "sheet" as NSString), ("app", "AXFocusedUIElement", "menu" as NSString),
        ("app", "AXShownMenuUIElement", "menu" as NSString), ("heading", "AXSelected", true as NSNumber),
        ("room", "AXSubrole", "AXDialog" as NSString), ("main", "AXChildren", ["sheet"] as NSArray),
        ("button", "AXChildren", ["menu"] as NSArray), ("button", "AXChildren", ["sheet"] as NSArray),
    ] as [(String, String, AnyObject)] {
        var blocked = clear
        blocked[node]?[key] = value
        #expect(check(blocked) == .open)
    }
    for (node, key, value) in [
        ("app", "AXWindows", [] as NSArray), ("app", "AXWindows", ["room", 1] as NSArray),
        ("app", "AXChildren", ["main"] as NSArray), ("app", "AXShownMenuUIElement", NSNull()),
        ("app", "AXFocusedUIElement", "unreadable" as NSString), ("app", "AXFocusedUIElement", NSNull()),
        ("room", "AXSubrole", "AXUnknown" as NSString), ("heading", "AXSelected", NSNull()),
        ("button", "AXChildren", ["unreadable"] as NSArray), ("room", "AXChildren", [] as NSArray),
        ("button", "AXChildren", "malformed" as NSString), ("button", "AXRole", "AXUnknown" as NSString),
    ] as [(String, String, AnyObject)] {
        var broken = clear
        broken[node]?[key] = value
        #expect(check(broken) == .incomplete)
    }
    var tooDeep = clear
    tooDeep["button"]?["AXChildren"] = ["button"] as NSArray
    #expect(check(tooDeep) == .incomplete)
    var tooMany = clear
    tooMany["room"]?["AXChildren"] = Array(repeating: "button", count: 12_000) as NSArray
    #expect(check(tooMany) == .incomplete)
}

@Test func exportCheckSkipsLargeChatAndTranscriptTablesButStillChecksWindowControls() {
    func window(_ content: [String]) -> [String: AnyObject] {
        ["AXRole": "AXWindow" as NSString, "AXSubrole": "AXStandardWindow" as NSString,
         "AXChildren": content as NSArray]
    }
    func table(_ count: Int) -> [String: AnyObject] {
        ["AXRole": "AXTable" as NSString, "AXChildren": Array(repeating: "row", count: count) as NSArray]
    }
    var tree: Tree = [
        "app": ["AXRole": "AXApplication" as NSString, "AXWindows": ["main", "room"] as NSArray,
                "AXChildren": ["main", "room"] as NSArray],
        "main": window(["list"]),
        "list": ["AXRole": "AXScrollArea" as NSString, "AXChildren": ["chats"] as NSArray],
        "chats": table(1_500),
        "room": window(["transcript", "button"]),
        "transcript": table(60),
        "row": ["AXRole": "AXRow" as NSString, "AXChildren": Array(repeating: "cell", count: 8) as NSArray],
        "cell": ["AXRole": "AXStaticText" as NSString],
        "button": ["AXRole": "AXButton" as NSString],
        "menu": ["AXRole": "AXMenu" as NSString],
        "sheet": ["AXRole": "AXSheet" as NSString],
    ]
    var rowReads = 0
    var tableChildReads = 0
    let result = exportCheck(app: "app", read: { node, keys in
        if node == "row" || node == "cell" { rowReads += 1 }
        if ["chats", "transcript"].contains(node) && keys.contains("AXChildren") {
            tableChildReads += 1
        }
        return tree[node]?.filter { keys.contains($0.key) }
    }, decode: { $0 as? String })
    #expect(result == .clear)
    #expect(rowReads == 0)
    #expect(tableChildReads == 0)

    tree["button"]?["AXChildren"] = ["menu"] as NSArray
    #expect(check(tree) == .open)
    tree["button"]?["AXChildren"] = nil
    tree["main"] = window(["list", "sheet"])
    #expect(check(tree) == .open)
    tree["main"] = window(["list"])
    tree["transcript"]?["AXShownMenuUIElement"] = "menu" as NSString
    #expect(check(tree) == .open)
    tree["transcript"]?["AXShownMenuUIElement"] = nil
    tree["app"]?["AXFocusedUIElement"] = "menu" as NSString
    #expect(check(tree) == .open)
    tree["app"]?["AXFocusedUIElement"] = nil
    tree["chats"] = nil
    #expect(check(tree) == .incomplete)
}

@Test func anEmptyBackgroundWindowListRequestsAnotherCheckOnlyAfterStrictReads() {
    let absent = exportCheck(app: nil as String?, read: { _, _ in
        Issue.record("An absent app must not receive an AX read")
        return nil
    }, decode: { $0 as? String })
    #expect(absent == .clear)
    let background: Tree = [
        "app": [
            "AXRole": "AXApplication" as NSString, "AXWindows": [] as NSArray,
            "AXChildren": [] as NSArray, "AXFrontmost": false as NSNumber,
        ],
        "menu": ["AXRole": "AXMenu" as NSString],
        "sheet": ["AXRole": "AXSheet" as NSString],
    ]
    #expect(check(background) == .backgroundEmpty)
    for key in ["AXWindows", "AXChildren", "AXFrontmost"] {
        var missing = background
        missing["app"]?[key] = nil
        #expect(check(missing) == .incomplete)
    }
    for (key, value) in [
        ("AXFrontmost", true as NSNumber), ("AXFrontmost", "false" as NSString), ("AXFrontmost", 0 as NSNumber),
        ("AXWindows", [1] as NSArray), ("AXWindows", "invalid" as NSString),
        ("AXChildren", ["unreadable"] as NSArray), ("AXFocusedUIElement", NSNull()),
        ("AXFocusedUIElement", "unreadable" as NSString),
    ] as [(String, AnyObject)] {
        var broken = background
        broken["app"]?[key] = value
        #expect(check(broken) == .incomplete)
    }
    for (key, value) in [
        ("AXShownMenuUIElement", "menu" as NSString), ("AXFocusedUIElement", "sheet" as NSString),
        ("AXChildren", ["menu"] as NSArray), ("AXChildren", ["sheet"] as NSArray),
    ] as [(String, AnyObject)] {
        var blocked = background
        blocked["app"]?[key] = value
        #expect(check(blocked) == .open)
    }
}

@Test func menuTimeoutExceptionRequiresExactlyOneMenuUnderTheSameButton() {
    let item = Node("settings", "AXMenuItem", title: "Chatroom Settings", enabled: true)
    let menu = Node("opened", "AXMenu", children: [item])
    var control = button("Menu")
    #expect(control.menuButton(open: false) != nil)
    #expect(control.settingsItem(afterMenu: -25204) == nil)
    control.children = [menu]
    #expect(control.menuButton(open: false) == nil)
    #expect(control.settingsItem(afterMenu: 0) == "settings")
    #expect(control.settingsItem(afterMenu: -25204) == "settings")
    #expect(control.settingsItem(afterMenu: -25205) == nil)
    control.children[0].children[0].enabled = false
    #expect(control.settingsItem(afterMenu: 0) == nil)
    control.children[0].children.append(item)
    #expect(control.settingsItem(afterMenu: 0) == nil)
    control.children = [menu, menu]
    #expect(control.settingsItem(afterMenu: -25204) == nil)
    let unrelated = Node("room", "AXWindow", children: [button("Menu"), menu])
    #expect(unrelated.settingsItem(afterMenu: 0) == nil)
}

private func menuRoom(_ items: [Node]?, menu: String = "opened", id: String = "Menu") -> Node {
    let menus = items.map { [Node(menu, "AXMenu", children: $0)] } ?? []
    return Node("chat", "AXWindow", subrole: "AXStandardWindow", title: room, children: [
        Node(id, "AXButton", title: "Menu", enabled: true, children: menus)
    ])
}

@Test func onlyDirectSettingsItemsCompeteInTheRoomMenu() {
    let direct = Node("settings", "AXMenuItem", title: "Chatroom Settings", enabled: true)
    let nested = Node("nested", "AXMenuItem", title: "Chatroom Settings", enabled: true)
    let more = Node("more", "AXMenuItem", title: "More", enabled: true, children: [
        Node("submenu", "AXMenu", children: [nested])
    ])
    let view = menuRoom([more, direct])
    #expect(view.menuButton(open: true)?.element == "Menu")
    for status: Int32 in [0, -25204] {
        #expect(view.settingsItem(afterMenu: status) == "settings")
        #expect(menuRoom([more]).settingsItem(afterMenu: status) == nil)
    }
    #expect(menuRoom([more, direct, direct]).settingsItem(afterMenu: 0) == nil)
    var parent = direct
    parent.children = more.children
    #expect(menuRoom([parent]).settingsItem(afterMenu: 0) == nil)
    #expect(!parent.allows(.settings))
    #expect(ExportObservation { try menuRoom([more]).observeMenuItem(button: "Menu", status: 0) }
        == .ready(.unavailable("opened")))
    #expect(ExportObservation { try view.observeMenuItem(button: "Menu", status: -25204) }
        == .ready(.settings("settings")))
    var outside = view
    outside.children.append(Node("other", "AXMenu", children: [direct]))
    #expect(outside.menuButton(open: true) == nil)
    #expect(outside.settingsItem(afterMenu: 0) == nil)
    #expect(ExportObservation { try outside.observeMenuItem(button: "Menu", status: 0) } == .refuse)
}

@Test func anUnreadableSettingsItemCannotQualifyForEscape() {
    for enabled in [nil, "unknown" as NSString, 1 as NSNumber] as [AnyObject?] {
        let result = ExportObservation {
            try readExportView("item", read: { _, _ in
                var attrs: [String: AnyObject] = [
                    "AXRole": "AXMenuItem" as NSString, "AXTitle": "Chatroom Settings" as NSString,
                ]
                attrs["AXEnabled"] = enabled
                return attrs
            }, frameOf: { _ in nil }).element
        }
        #expect(result == .notReady)
    }
}

@Test func menuCheckOnlyExemptsTheIdentifiedRoomMenu() {
    let menu = Node("opened", "AXMenu", children: [Node("item", "AXMenuItem", title: "More")])
    let tree: Tree = [
        "app": [
            "AXRole": "AXApplication" as NSString, "AXWindows": ["main", "chat"] as NSArray,
            "AXChildren": ["main", "chat"] as NSArray, "AXFocusedUIElement": "item" as NSString,
        ],
        "chat": [
            "AXRole": "AXWindow" as NSString, "AXSubrole": "AXStandardWindow" as NSString,
            "AXChildren": ["button"] as NSArray,
        ],
        "main": [
            "AXRole": "AXWindow" as NSString, "AXSubrole": "AXStandardWindow" as NSString,
            "AXChildren": ["list"] as NSArray,
        ],
        "list": ["AXRole": "AXTable" as NSString],
        "button": [
            "AXRole": "AXButton" as NSString, "AXChildren": ["opened"] as NSArray,
            "AXShownMenuUIElement": "opened" as NSString,
        ],
        "opened": ["AXRole": "AXMenu" as NSString],
        "item": ["AXRole": "AXMenuItem" as NSString],
        "other": ["AXRole": "AXMenu" as NSString],
        "sheet": ["AXRole": "AXSheet" as NSString],
    ]
    func rest(_ tree: Tree) -> ExportCheck {
        exportCheck(app: "app", read: { node, keys in
            tree[node]?.filter { keys.contains($0.key) }
        }, decode: { $0 as? String }, expectedWindows: ["main", "chat"], allowing: ("button", menu))
    }
    #expect(check(tree) == .open)
    #expect(rest(tree) == .clear)
    for (node, key, value) in [
        ("app", "AXWindows", ["chat"] as NSArray), ("app", "AXFocusedUIElement", "other" as NSString),
        ("main", "AXChildren", ["sheet"] as NSArray), ("main", "AXChildren", ["opened"] as NSArray),
        ("main", "AXChildren", ["other"] as NSArray), ("list", "AXShownMenuUIElement", "other" as NSString),
        ("button", "AXChildren", [] as NSArray), ("button", "AXChildren", ["opened", "other"] as NSArray),
        ("button", "AXShownMenuUIElement", "other" as NSString),
    ] as [(String, String, AnyObject)] {
        var changed = tree
        changed[node]?[key] = value
        #expect(rest(changed) != .clear)
    }
}

@Test func escapeRequiresTheSameIneligibleMenuAndProofOfClosure() {
    let other = Node("item", "AXMenuItem", title: "More", enabled: true)
    let eligible = Node("settings", "AXMenuItem", title: "Chatroom Settings", enabled: true)
    let opened = menuRoom([other])
    let closed = menuRoom(nil)
    let baseline = ["main", "chat"]
    typealias Read = (view: Node, windows: [String], pinned: String?, key: String?, front: Bool)
    func read(_ view: Node) -> Read { (view, baseline, "chat", "chat", true) }
    func attempt(
        _ initial: Node, _ before: Read?, _ after: [Read?], screen: ExportCheck = .clear,
        finalScreen: ExportCheck = .clear, prior: Node = menuRoom(nil), status: Int32 = 0,
        keys: Int, success: Bool = false
    ) {
        var sent = 0
        var index = 0
        let result = closeExportMenu(
            before: prior, opened: initial, button: "Menu", status: status, baseline: baseline,
            screen: { $0 == nil ? finalScreen : screen },
            read: {
                if sent == 0 { return before }
                defer { index += 1 }
                return after[min(index, after.count - 1)]
            },
            escape: { sent += 1 }, until: threeObservations)
        #expect(result == success)
        #expect(sent == keys)
    }

    attempt(opened, read(opened), [read(opened), read(closed)], keys: 1, success: true)
    attempt(opened, read(opened), [read(closed)], status: -25204, keys: 1, success: true)
    attempt(opened, read(opened), [read(closed)], prior: opened, status: -25204, keys: 0)
    attempt(opened, read(opened), [read(closed)], status: -25205, keys: 0)
    attempt(opened, read(opened), [read(opened)], keys: 1)
    attempt(opened, read(opened), [nil, read(closed)], keys: 1)
    for check in [ExportCheck.open, .incomplete, .backgroundEmpty] {
        attempt(opened, read(opened), [read(closed)], screen: check, keys: 0)
        attempt(opened, read(opened), [read(closed)], finalScreen: check, keys: 1)
    }
    var wrongTitle = opened
    wrongTitle.title = "Sample Y"
    var sheet = opened
    sheet.children.append(Node("sheet", "AXSheet"))
    var outside = opened
    outside.children.append(Node("elsewhere", "AXMenu"))
    for changed in [
        wrongTitle, sheet, outside, menuRoom([eligible]), menuRoom([]),
        menuRoom([other], menu: "replacement"), menuRoom([other], id: "replacement"),
    ] {
        attempt(opened, read(changed), [read(closed)], keys: 0)
        attempt(opened, read(opened), [read(changed), read(closed)], keys: 1)
    }
    attempt(menuRoom([eligible]), read(opened), [read(closed)], keys: 0)
    attempt(closed, read(opened), [read(closed)], keys: 0)
    attempt(opened, read(closed), [read(closed)], keys: 0)
    attempt(opened, nil, [read(closed)], keys: 0)
    for view in [opened, closed] {
        for bad in [
            (view, baseline + ["extra"], "chat", "chat", true),
            (view, ["chat"], "chat", "chat", true),
            (view, baseline, "different", "chat", true),
            (view, baseline, "chat", "main", true),
            (view, baseline, "chat", "chat", false),
        ] as [Read] {
            attempt(opened, bad, [read(closed)], keys: 0)
            attempt(opened, read(opened), [bad, read(closed)], keys: 1)
        }
    }
}

@Test func settingsPaneRequiresTheRoomAndExactlyTwoUnlabelledSideButtons() {
    let upper = Node("upper", "AXButton", enabled: true, frame: CGRect(x: 12, y: 50, width: 60, height: 30))
    let lower = Node("lower", "AXButton", enabled: true, frame: CGRect(x: 12, y: 100, width: 60, height: 30))
    let info = [label("Chatroom Information"), label(room)]
    let first = settings(info + [lower, upper])
    #expect(first.paneButton(room: room) == "lower")
    #expect(first.paneButton(room: "Sample Y") == nil)
    #expect(settings(info + [lower]).paneButton(room: room) == nil)
    #expect(settings(info + [lower, upper, upper]).paneButton(room: room) == nil)
    #expect(settings(info + [lower, lower]).paneButton(room: room) == nil)
    #expect(settings([label(room), lower, upper]).paneButton(room: room) == nil)
    var disabled = lower
    disabled.enabled = false
    let pending = settings(info + [disabled, upper])
    #expect(pending.paneButton(room: room) == nil)
    #expect(ExportObservation { try pending.observePane(room: room) } == .notReady)
    #expect(ExportObservation { try pending.observePane(room: "Sample Y") } == .notReady)
    for forbidden in ["Restore", "Manage", "Chat Storage"] {
        var named = lower
        named.detail = forbidden
        #expect(settings(info + [named, upper]).paneButton(room: room) == nil)
    }
}

@Test func aChangedTargetCannotReceiveAnExportPress() {
    for action in [ExportPress.menu, .settings, .pane, .document, .save, .cancel, .ok, .close] {
        var target = Node("candidate", action == .settings ? "AXMenuItem" : "AXButton",
            subrole: action == .close ? "AXCloseButton" : nil,
            identifier: action == .save ? "OKButton" : nil,
            title: action == .pane || action == .close ? nil : action.rawValue, enabled: true)
        #expect(target.allows(action))
        target.enabled = false
        #expect(!target.allows(action))
        target.enabled = true
        for other in ["Restore", "Chat Storage", "Manage"] {
            target.title = other
            #expect(!target.allows(action))
        }
    }
}

@Test func onlyTheDocumentActionUnderItsHeadingMayBePressed() {
    let marker = label("Save Messages as Documents", y: 100)
    var export = button("Save as a text file")
    export.frame = CGRect(x: 130, y: 140, width: 150, height: 30)
    let neighbors = [button("Restore"), button("Chat Storage"), button("Manage")]
    func pane(_ controls: [Node]) -> Node {
        settings([Node("pane", "AXScrollArea", children: neighbors + controls)])
    }
    #expect(pane([marker, export]).documentButton() == export.element)
    #expect(pane([marker]).documentButton() == nil)
    #expect(pane([export]).documentButton() == nil)
    #expect(pane([marker, export, export]).documentButton() == nil)
    #expect(settings([marker, export]).documentButton() == nil)
    export.detail = "Manage"
    #expect(pane([marker, export]).documentButton() == nil)
    #expect(ExportObservation { try pane([marker, export]).observeDocument() } == .refuse)
    export.detail = nil
    export.enabled = false
    #expect(pane([marker, export]).documentButton() == nil)
    #expect(ExportObservation { try pane([marker, export]).observeDocument() } == .notReady)
    var reads = 0
    let result = waitForExport(until: threeObservations) {
        reads += 1
        export.enabled = reads > 1
        return try pane([marker, export]).observeDocument()
    }
    #expect(result == .ready(export.element))
    #expect(reads == 2)
}

@Test func savePanelConfirmsTheNameAndFolderAndOnlyCancelsAMismatch() {
    let name = Node("name", "AXTextField", identifier: "saveAsNameTextField", value: stem)
    let popup = Node("folder", "AXPopUpButton", identifier: "where popup", value: "test-z")
    var save = button("Save")
    save.identifier = "OKButton"
    let cancel = button("Cancel")
    func view(_ items: [Node]) -> Node {
        settings([Node("panel", "AXSheet", identifier: "save-panel", children: items)])
    }
    func panel(_ items: [Node]) -> ExportPanel<String>? { view(items).panel(request) }
    guard case .save("Save", let file) = panel([name, popup, save, cancel]) else {
        Issue.record("The verified save panel was refused")
        return
    }
    #expect(file == stem + ".csv")
    var other = popup
    other.value = "elsewhere"
    guard case .cancel("Cancel") = panel([name, other, save, cancel]) else {
        Issue.record("Wrong folder did not select Cancel")
        return
    }
    #expect(panel([name, other, save]) == nil)
    #expect(panel([name, other, save, cancel, cancel]) == nil)
    #expect(panel([name, popup, save, save]) == nil)
    #expect(panel([name, popup, popup, save]) == nil)
    #expect(panel([name, popup, button("Save")]) == nil)
    var wrong = name
    wrong.value = "KakaoTalk_Chat_Other_2026-09-11-09-05-04"
    #expect(panel([wrong, popup, save]) == nil)
    var disabledSave = save
    disabledSave.enabled = false
    var disabledCancel = cancel
    disabledCancel.enabled = false
    for partial in [
        [name, popup, cancel], [name, popup, disabledSave, cancel],
        [name, other, save], [name, other, save, disabledCancel],
    ] {
        #expect(panel(partial) == nil)
        #expect(ExportObservation { try view(partial).observePanel(request) } == .notReady)
    }
    let stages = [[name, popup, cancel], [name, popup, disabledSave, cancel], [name, popup, save, cancel]]
    var reads = 0
    let result = waitForExport(until: threeObservations) {
        defer { reads += 1 }
        return try view(stages[reads]).observePanel(request)
    }
    #expect(result == .ready(.save("Save", filename: stem + ".csv")))
    #expect(reads == 3)
    for invalid in [
        [name, popup, save, disabledSave], [name, other, cancel, cancel],
        [name, popup, button("Save")], [wrong, popup, disabledSave],
    ] {
        #expect(ExportObservation { try view(invalid).observePanel(request) } == .refuse)
    }
}

@Test func completionAndCloseRequireDifferentReadsOfTheSameDialog() {
    let done = label("Successfully exported your chat history.")
    let ok = button("OK")
    let sheet = Node("done", "AXSheet", children: [label("100%"), done, ok])
    #expect(settings([sheet]).completionButton() == "OK")
    #expect(settings([sheet]).closeButton() == nil)
    #expect(settings([sheet, sheet]).completionButton() == nil)
    for invalid in [[done, ok], [label("100%"), ok], sheet.children + [button("Cancel")]] {
        #expect(settings([Node("sheet", "AXSheet", children: invalid)]).completionButton() == nil)
    }
    let window = settings([])
    #expect(window.closeButton() == "close")
    let close = window.children[1]
    #expect(settings([close]).closeButton() == nil)
    var disabled = window
    disabled.children[1].enabled = false
    #expect(disabled.closeButton() == nil)
    var nested = window
    nested.children[1] = Node("group", "AXGroup", children: [close])
    #expect(nested.closeButton() == nil)
}

@Test func exportFolderRejectsOccupiedReplacedLinkedAndExtraFiles() throws {
    let fs = FileManager.default
    let root = fs.temporaryDirectory.resolvingSymlinksInPath().appendingPathComponent(UUID().uuidString)
    let mode: [FileAttributeKey: Any] = [.posixPermissions: 0o700]
    try fs.createDirectory(at: root, withIntermediateDirectories: false, attributes: mode)
    defer { try? fs.removeItem(at: root) }
    let dir = root.appendingPathComponent("test-z")
    try fs.createDirectory(at: dir, withIntermediateDirectories: false, attributes: mode)
    // Foundation may abbreviate /private/var back to the /var symlink.
    let resolved = try #require(realpath(dir.path, nil))
    defer { free(resolved) }
    let absolute = String(cString: resolved)
    let folder = try #require(try? ExportFolder(path: absolute))
    #expect(throws: ExportFolder.Failure.invalid) { try folder.beforeSaving("nested/name.csv") }
    let name = stem + ".csv"
    let file = dir.appendingPathComponent(name)
    let prior = try #require(try? folder.beforeSaving(name))
    #expect(throws: ExportFolder.Failure.missing) { try folder.saved(name, after: prior) }
    try Data("first".utf8).write(to: file)
    #expect(throws: ExportFolder.Failure.occupied) { try folder.beforeSaving(name) }
    let initial = try #require(try? folder.saved(name, after: prior))
    #expect(initial.size == 5)
    #expect(try folder.saved(name, after: prior) == initial)
    try Data("extended".utf8).write(to: file)
    #expect(try folder.saved(name, after: prior) != initial)
    let extra = dir.appendingPathComponent("other.csv")
    try Data("another".utf8).write(to: extra)
    #expect(throws: ExportFolder.Failure.unexpected) { try folder.saved(name, after: prior) }
    try fs.removeItem(at: extra)
    try fs.removeItem(at: file)
    try fs.createSymbolicLink(at: file, withDestinationURL: extra)
    #expect(throws: ExportFolder.Failure.occupied) { try folder.beforeSaving(name) }
    #expect(throws: ExportFolder.Failure.unexpected) { try folder.saved(name, after: prior) }
    try fs.setAttributes([.posixPermissions: 0o755], ofItemAtPath: dir.path)
    #expect(throws: ExportFolder.Failure.invalid) { try ExportFolder(path: absolute) }
    try fs.moveItem(at: dir, to: root.appendingPathComponent("previous"))
    try fs.createDirectory(at: dir, withIntermediateDirectories: false, attributes: mode)
    #expect(throws: ExportFolder.Failure.invalid) { try folder.beforeSaving(name) }
}

private func threeObservations(_ done: () -> Bool) -> Bool {
    for _ in 0..<3 where done() { return true }
    return false
}

private func exportTargets() -> [(ExportPress, () throws -> String)] {
    let info = settings([
        label("Chatroom Information"), label(room),
        Node("upper", "AXButton", enabled: true, frame: CGRect(x: 12, y: 50, width: 60, height: 30)),
        Node("lower", "AXButton", enabled: true, frame: CGRect(x: 12, y: 100, width: 60, height: 30)),
    ])
    var menu = button("Menu")
    menu.children = [Node("menu", "AXMenu", children: [
        Node("item", "AXMenuItem", title: "Chatroom Settings", enabled: true)
    ])]
    var document = button("Save as a text file")
    document.frame = CGRect(x: 130, y: 140, width: 150, height: 30)
    let pane = settings([Node("pane", "AXScrollArea", children: [
        label("Save Messages as Documents", y: 100), document,
    ])])
    func panel(_ directory: String) -> Node {
        settings([Node("save", "AXSheet", identifier: "save-panel", children: [
            Node("name", "AXTextField", identifier: "saveAsNameTextField", value: stem),
            Node("folder", "AXPopUpButton", identifier: "where popup", value: directory),
            Node("save", "AXButton", identifier: "OKButton", title: "Save", enabled: true),
            button("Cancel"),
        ])])
    }
    let complete = settings([Node("done", "AXSheet", children: [
        label("100%"), label("Successfully exported your chat history."), button("OK")
    ])])
    return [
        (.settings, {
            guard case .settings(let item) = try menu.observeMenuItem(button: "Menu", status: -25204)
            else { throw ExportReadError.mismatch }
            return item
        }),
        (.pane, { try info.observePane(room: room) }),
        (.document, { try pane.observeDocument() }),
        (.save, {
            guard case .save(let target, _) = try panel("test-z").observePanel(request)
            else { throw ExportReadError.mismatch }
            return target
        }),
        (.cancel, {
            guard case .cancel(let target) = try panel("another").observePanel(request)
            else { throw ExportReadError.mismatch }
            return target
        }),
        (.ok, { try complete.observeCompletion() }),
        (.close, { try settings([]).observeClose() }),
    ]
}

@Test func exportWaitsRetryOnlyObservationsAndRequireOneFreshReadBeforeEachPress() {
    for (action, select) in exportTargets() {
        var attempts = 0
        var presses: [ExportPress] = []
        let observed = waitForExport(until: threeObservations) {
            attempts += 1
            if attempts == 1 {
                // A sheet vanishes while its parent is being read.
                _ = try readExportView("window", read: { node, _ in
                    guard node == "window" else { return nil }
                    return ["AXRole": "AXWindow" as NSString, "AXChildren": ["sheet"] as NSArray]
                }, frameOf: { _ in nil })
            }
            return try select()
        }
        guard case .ready(let target) = observed else {
            Issue.record("Did not recover the \(action) observation")
            continue
        }
        #expect(attempts == 2)
        if confirmExportTarget(target, read: select) { presses.append(action) }
        #expect(presses == [action])

        var beforePress = 0
        if confirmExportTarget(target, read: {
            beforePress += 1
            if beforePress == 1 { throw ExportReadError.incomplete }
            return try select()
        }) { presses.append(action) }
        #expect(beforePress == 1)
        #expect(presses == [action])
        #expect(!confirmExportTarget(target, read: { "replaced" }))

        attempts = 0
        let expired: ExportObservation<String> = waitForExport(until: threeObservations) {
            attempts += 1
            throw ExportReadError.incomplete
        }
        #expect(expired == .notReady)
        #expect(attempts == 3)
    }
}

@Test func exportWindowWaitsNeedReadableListsAndTheSameDialog() {
    let baseline = ["main", "room"]
    let opened = baseline + ["settings"]
    let cases: [(ExportWindowPhase<String>, [String], String?)] = [
        (.room, baseline, nil), (.opening, opened, "settings"),
        (.settings("settings"), opened, "settings"), (.closing("settings"), baseline, nil),
    ]
    for (phase, windows, expected) in cases {
        var attempts = 0
        let observed = waitForExport(until: threeObservations) {
            attempts += 1
            return try exportDialog(baseline: baseline, windows: attempts == 1 ? nil : windows, phase: phase)
        }
        #expect(observed == .ready(expected))
        #expect(attempts == 2)
        #expect(waitForExport(until: threeObservations) {
            try exportDialog(baseline: baseline, windows: nil, phase: phase)
        } == .notReady)
        attempts = 0
        let wrong = waitForExport(until: threeObservations) {
            attempts += 1
            return try exportDialog(baseline: baseline, windows: attempts == 1 ? opened + ["extra"] : windows, phase: phase)
        }
        #expect(wrong == .refuse)
        #expect(attempts == 1)
    }
    for phase in [ExportWindowPhase.settings("settings"), .closing("settings")] {
        #expect(ExportObservation {
            try exportDialog(baseline: baseline, windows: baseline + ["other"], phase: phase)
        } == .refuse)
    }
    #expect(ExportObservation {
        try exportDialog(baseline: baseline, windows: opened, phase: .closing("settings"))
    } == .notReady)
    #expect(ExportObservation {
        try exportDialog(baseline: baseline, windows: ["main"], phase: .closing("settings"))
    } == .refuse)
}

@Test func exportWaitsRefuseKnownMismatchesWithoutWaitingForAnotherRead() {
    let duplicates = settings([button("Save as a text file"), button("Save as a text file")])
    let wrongFile = settings([Node("sheet", "AXSheet", identifier: "save-panel", children: [
        Node("field", "AXTextField", identifier: "saveAsNameTextField", value: "KakaoTalk_Chat_Other_2026-09-11-09-05-04"),
    ])])
    let duplicateOK = settings([Node("sheet", "AXSheet", children: [button("OK"), button("OK")])])
    let duplicateClose = settings([Node("second", "AXButton", subrole: "AXCloseButton", enabled: true)])
    let readers: [() throws -> String] = [
        { _ = try button("Menu").observeMenuItem(button: "original", status: 0); return "unexpected" },
        { try settings([Node("unexpected", "AXSheet")]).observePane(room: room) },
        { try duplicates.observeDocument() },
        { _ = try wrongFile.observePanel(request); return "save" },
        { try duplicateOK.observeCompletion() },
        { try duplicateClose.observeClose() },
    ]
    for read in readers {
        var attempts = 0
        let observed = waitForExport(until: threeObservations) {
            attempts += 1
            return attempts == 1 ? try read() : "unexpected retry"
        }
        #expect(observed == .refuse)
        #expect(attempts == 1)
    }
}

@Test func exportWaitsAllowTransitionsWithoutSelectingAControl() {
    let panel = settings([Node("panel", "AXSheet", identifier: "save-panel")])
    #expect(ExportObservation { try panel.observeCompletion() } == .notReady)
    #expect(ExportObservation { try settings([]).observePanel(request) } == .notReady)
    #expect(ExportObservation { try settings([]).observePane(room: room) } == .notReady)
    #expect(ExportObservation { try settings([]).observeDocument() } == .notReady)
    #expect(ExportObservation { try panel.observeClose() } == .notReady)
    #expect(ExportObservation { try button("Menu").observeMenuItem(button: "Menu", status: 0) } == .notReady)
}

@Test func firstPaneWaitsForTheExactTitleAndNeverSelectsFromOtherTextAlone() {
    let wrongRoom = settings([
        label("Chatroom Information"), label("Another room"),
        Node("upper", "AXButton", enabled: true, frame: CGRect(x: 12, y: 50, width: 60, height: 30)),
        Node("lower", "AXButton", enabled: true, frame: CGRect(x: 12, y: 100, width: 60, height: 30)),
    ])
    var reads = 0
    let expired = waitForExport(until: threeObservations) {
        reads += 1
        return try wrongRoom.observePane(room: room)
    }
    #expect(expired == .notReady)
    #expect(reads == 3)
    #expect(wrongRoom.paneButton(room: room) == nil)
    #expect(!confirmExportTarget("lower") { try wrongRoom.observePane(room: room) })

    var complete = wrongRoom
    complete.children.append(label(room))
    reads = 0
    let result = waitForExport(until: threeObservations) {
        reads += 1
        return try (reads == 1 ? wrongRoom : complete).observePane(room: room)
    }
    #expect(result == .ready("lower"))
    #expect(reads == 2)
    #expect(confirmExportTarget("lower") { try complete.observePane(room: room) })
}

@Test func completionWaitNeedsTheSuccessTextAndAnEnabledOKEvenAt100Percent() {
    let done = label("Successfully exported your chat history.")
    let ok = button("OK")
    var disabled = ok
    disabled.enabled = false
    func sheet(_ controls: [Node]) -> Node {
        settings([Node("progress", "AXSheet", children: [label("100%")] + controls)])
    }
    let finished = sheet([done, ok])
    for partial in [[button("Cancel")], [done, button("Cancel")], [ok], [done], [done, disabled]] {
        let pending = sheet(partial)
        var reads = 0
        let result = waitForExport(until: threeObservations) {
            reads += 1
            return try (reads == 1 ? pending : finished).observeCompletion()
        }
        #expect(result == .ready("OK"))
        #expect(reads == 2)
        #expect(waitForExport(until: threeObservations) { try pending.observeCompletion() } == .notReady)
        #expect(!confirmExportTarget("OK") { try pending.observeCompletion() })
    }
    var reads = 0
    let ambiguous = waitForExport(until: threeObservations) {
        reads += 1
        return try sheet([done, ok, button("Cancel")]).observeCompletion()
    }
    #expect(ambiguous == .refuse)
    #expect(reads == 1)
}

@Test func exportWaitsRespectFocusTransitionsAndNeverHideAKnownMismatch() {
    let complete = settings([Node("sheet", "AXSheet", children: [
        label("100%"), label("Successfully exported your chat history."), button("OK")
    ])])
    var reads = 0
    let result = waitForExport(until: threeObservations) {
        reads += 1
        return try complete.focusedTarget(focus: { reads == 1 ? nil : "sheet" }) {
            try $0.observeCompletion()
        }
    }
    #expect(result == .ready("OK"))
    #expect(reads == 2)
    #expect(!confirmExportTarget("OK") {
        try complete.focusedTarget(focus: { nil }) { try $0.observeCompletion() }
    })
    let duplicate = settings([Node("sheet", "AXSheet", children: [button("OK"), button("OK")])])
    #expect(ExportObservation {
        try duplicate.focusedTarget(focus: { nil }) { try $0.observeCompletion() }
    } == .refuse)
}
