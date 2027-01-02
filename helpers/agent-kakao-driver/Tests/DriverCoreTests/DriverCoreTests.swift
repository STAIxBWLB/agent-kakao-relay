// Invented titles only.
import CoreGraphics
import Foundation
import Testing

@testable import DriverCore

let title = "Garden Club"

@Test func rowChildrenPreserveStrictReadFailuresAndAcceptChildlessRows() {
    #expect(rowChildren(nil, as: String.self) == nil)
    #expect(rowChildren(["AXChildren": "wrong" as NSString], as: String.self) == nil)
    #expect(rowChildren([:], as: String.self) == [])
    #expect(rowChildren(["AXChildren": [] as NSArray], as: String.self) == [])
    #expect(rowChildren(["AXChildren": ["leaf"] as NSArray], as: String.self) == ["leaf"])
}

private typealias FileRowRead = Result<AXAttributeBatch, AXReadFailure>

private func rowReply(_ values: [String: AnyObject], _ failures: [AXReadFailure] = []) -> FileRowRead {
    .success(AXAttributeBatch(values: values, failures: failures))
}

@Test func rowChildrenFailuresIdentifyTheRootRead() {
    let failures: [(FileRowRead, String, String?)] = [
        (.failure(AXReadFailure(kind: "invalid element")), "row_children_request_failed", "invalid element"),
        (rowReply([:], [AXReadFailure(kind: "malformed AX error", attribute: "AXChildren")]),
         "row_children_attribute_failed", "malformed AX error"),
        (rowReply(["AXChildren": "wrong" as NSString]), "row_children_invalid", nil),
    ]
    for (result, reason, error) in failures {
        let info = readFileRow("root") { _, names in
            #expect(names == ["AXChildren"])
            return result
        }
        var expected = ["reason": reason, "role": "AXRow", "attribute": "AXChildren"]
        expected["error"] = error
        #expect(!info.complete)
        #expect(info.incomplete == expected)
    }
    let empty = readFileRow("root") { _, _ in rowReply([:]) }
    #expect(empty.complete)
    #expect(empty.incomplete == nil)
}

@Test func rowFailuresReportOnlyKnownMetadata() {
    let cases: [(FileRowRead, [String: String])] = [
        (.failure(AXReadFailure(kind: "malformed reply")),
         ["reason": "request_failed", "error": "malformed reply"]),
        (rowReply([:], [AXReadFailure(kind: "cannot complete", attribute: "AXRole")]),
         ["reason": "attribute_failed", "attribute": "AXRole", "error": "cannot complete"]),
        (rowReply(["AXValue": "sample-z" as NSString]),
         ["reason": "missing_role", "attribute": "AXRole"]),
        (rowReply(["AXRole": "AXGroup" as NSString, "AXChildren": NSNull()]),
         ["reason": "invalid_children", "role": "AXGroup", "attribute": "AXChildren"]),
        (rowReply(["AXRole": "sample-b" as NSString], [AXReadFailure(kind: "other code 1234", attribute: "sample-a")]),
         ["reason": "attribute_failed", "error": "other"]),
    ]
    for (result, expected) in cases {
        let info = readFileRow("root") { node, _ in
            node == "root" ? rowReply(["AXChildren": ["child"] as NSArray]) : result
        }
        #expect(!info.complete)
        #expect(info.incomplete == expected)
    }
}

@Test func rowKeepsFirstFailureAndPartialDataWithoutAllowingSave() {
    var visits: [String] = []
    let info = readFileRow("root") { node, names -> FileRowRead in
        visits.append(node)
        if node == "root" {
            return rowReply(["AXChildren": ["text", "failed", "button", "group", "image"] as NSArray])
        }
        #expect(names == ["AXRole", "AXValue", "AXTitle", "AXDescription", "AXChildren"])
        switch node {
        case "text": return rowReply(["AXRole": "AXStaticText" as NSString, "AXValue": "sample-a" as NSString])
        case "failed":
            return rowReply(["AXRole": "AXTextArea" as NSString], [
                AXReadFailure(kind: "cannot complete", attribute: "AXValue"),
            ])
        case "button": return rowReply(["AXRole": "AXButton" as NSString, "AXTitle": "Save" as NSString])
        case "group": return rowReply(["AXRole": "AXGroup" as NSString, "AXChildren": NSNull()])
        default: return rowReply(["AXRole": "AXImage" as NSString])
        }
    }
    #expect(visits == ["root", "text", "failed", "button", "group", "image"])
    #expect(info.incomplete == [
        "reason": "attribute_failed", "role": "AXTextArea", "attribute": "AXValue", "error": "cannot complete",
    ])
    #expect(!info.complete)
    #expect(info.texts == ["sample-a"])
    #expect(info.image)
    #expect(info.buttons == ["Save"])
    #expect(info.saveButtons == ["button"])
    #expect(info.saveButton == nil)
}

@Test func rowDepthLimitRequiresUnvisitedChildren() {
    for last in [6, 7] {
        var visits: [Int] = []
        let info = readFileRow(-1) { index, _ -> FileRowRead in
            visits.append(index)
            var attrs: [String: AnyObject] = ["AXRole": "AXGroup" as NSString]
            if index < last { attrs["AXChildren"] = [index + 1] as NSArray }
            return rowReply(attrs)
        }
        #expect(visits == Array(-1...6))
        #expect(info.complete == (last == 6))
        #expect(info.incomplete == (last == 6 ? nil : ["reason": "depth_limit"]))
    }
}

@Test func completeRowSkipsNestedRowsAndAcceptsBlankLabels() {
    let info = readFileRow("root") { node, _ -> FileRowRead in
        switch node {
        case "root": return rowReply(["AXChildren": ["blank", "nested", "button"] as NSArray])
        case "blank": return rowReply(["AXRole": "AXStaticText" as NSString, "AXValue": "" as NSString])
        case "nested": return rowReply(["AXRole": "AXRow" as NSString, "AXChildren": ["ignored"] as NSArray])
        case "button": return rowReply(["AXRole": "AXButton" as NSString, "AXDescription": "Save" as NSString])
        default: return .failure(AXReadFailure(kind: "failure"))
        }
    }
    #expect(info.complete)
    #expect(info.incomplete == nil)
    #expect(info.texts.isEmpty)
    #expect(info.saveButton == "button")
}

private let rowLabels = ["AXValue", "AXTitle", "AXDescription"]

@Test func rowVisitsChildrenOnceAfterUnusedLabelFailure() {
    for role in ["AXTextArea", "AXGroup"] {
        for label in rowLabels {
            var visits: [String] = []
            let info = readFileRow("root") { node, names -> FileRowRead in
                visits.append(node)
                if node == "root" {
                    #expect(names == ["AXChildren"])
                    return rowReply(["AXChildren": ["area"] as NSArray])
                }
                #expect(names == ["AXRole", "AXValue", "AXTitle", "AXDescription", "AXChildren"])
                switch node {
                case "area":
                    return rowReply([
                        "AXRole": role as NSString, "AXChildren": ["text", "nested"] as NSArray,
                    ], [AXReadFailure(kind: "failure", attribute: label)])
                case "text":
                    return rowReply(["AXRole": "AXStaticText" as NSString, "AXValue": "sample" as NSString])
                case "nested":
                    return rowReply(["AXRole": "AXRow" as NSString, "AXChildren": ["ignored"] as NSArray])
                default: return .failure(AXReadFailure(kind: "failure"))
                }
            }
            #expect(visits == ["root", "area", "text", "nested"])
            #expect(info.complete)
            #expect(info.texts == ["sample"])
        }
    }
}

@Test func rowKeepsStrictLabelsAndOtherErrors() {
    for label in rowLabels {
        for (role, error) in [
            ("AXStaticText", "failure"), ("AXButton", "failure"), (nil, "failure"),
            ("AXTextArea", "cannot complete"), ("AXTextArea", "invalid element"),
            ("AXGroup", "malformed AX error"), ("AXGroup", "other code 1234"),
        ] as [(String?, String)] {
            let info = readFileRow("root") { node, _ -> FileRowRead in
                if node == "root" { return rowReply(["AXChildren": ["child"] as NSArray]) }
                var values: [String: AnyObject] = [:]
                values["AXRole"] = role as NSString?
                return rowReply(values, [AXReadFailure(kind: error, attribute: label)])
            }
            var expected = [
                "reason": "attribute_failed", "attribute": label,
                "error": error == "other code 1234" ? "other" : error,
            ]
            expected["role"] = role
            #expect(info.incomplete == expected)
        }
    }
}

@Test func rowReportsFirstRemainingFailureInRequestOrder() {
    let area = ["AXRole": "AXTextArea" as NSString]
    let unused = rowLabels.map { AXReadFailure(kind: "failure", attribute: $0) }
    let children = AXReadFailure(kind: "failure", attribute: "AXChildren")
    let timeout = AXReadFailure(kind: "cannot complete", attribute: "AXTitle")
    let cases: [(FileRowRead, [String: String])] = [
        (.failure(AXReadFailure(kind: "failure")), ["reason": "request_failed", "error": "failure"]),
        (rowReply([:], [AXReadFailure(kind: "failure", attribute: "AXRole")] + unused),
         ["reason": "attribute_failed", "attribute": "AXRole", "error": "failure"]),
        (rowReply(area, unused + [children]),
         ["reason": "attribute_failed", "role": "AXTextArea", "attribute": "AXChildren", "error": "failure"]),
        (rowReply(area, [unused[0], timeout, children]),
         ["reason": "attribute_failed", "role": "AXTextArea", "attribute": "AXTitle", "error": "cannot complete"]),
        (rowReply(["AXRole": "AXTextArea" as NSString, "AXChildren": NSNull()], unused),
         ["reason": "invalid_children", "role": "AXTextArea", "attribute": "AXChildren"]),
    ]
    for (reply, expected) in cases {
        let info = readFileRow("root") { node, _ -> FileRowRead in
            switch node {
            case "root": return rowReply(["AXChildren": ["area", "button"] as NSArray])
            case "button": return rowReply(["AXRole": "AXButton" as NSString, "AXTitle": "Save" as NSString])
            default: return reply
            }
        }
        #expect(info.incomplete == expected)
        #expect(info.saveButtons == ["button"])
        #expect(info.saveButton == nil)
    }
}

@Test func rowChecksFileLabelsAndSaveButtonsAcrossTextArea() {
    for (inside, beside) in [(true, false), (false, true), (true, true)] {
        let info = readFileRow("root") { node, _ -> FileRowRead in
            switch node {
            case "root":
                let kids = ["sender", "area", "size"] + (beside ? ["outside"] : [])
                return rowReply(["AXChildren": kids as NSArray])
            case "area":
                let kids = ["sample.pdf", "open"] + (inside ? ["inside"] : [])
                return rowReply([
                    "AXRole": "AXTextArea" as NSString, "AXChildren": kids as NSArray,
                ], [AXReadFailure(kind: "failure", attribute: "AXDescription")])
            case "open", "inside", "outside":
                let title = node == "open" ? "Open" : "Save"
                return rowReply(["AXRole": "AXButton" as NSString, "AXTitle": title as NSString])
            default:
                let text = node == "size" ? "Size: 4 KB" : node
                return rowReply(["AXRole": "AXStaticText" as NSString, "AXValue": text as NSString])
            }
        }
        #expect(info.complete)
        #expect(info.texts == ["sender", "sample.pdf", "Size: 4 KB"])
        #expect(matchesSaveTarget(texts: info.texts, name: "sample.pdf", size: "4 KB"))
        #expect(!matchesSaveTarget(texts: info.texts, name: "other.pdf", size: "4 KB"))
        #expect(!matchesSaveTarget(texts: info.texts, name: "sample.pdf", size: "5 KB"))
        if inside && beside {
            #expect(info.buttons == ["Open", "Save", "Save"])
            #expect(info.saveButton == nil)
        } else {
            #expect(info.buttons == ["Open", "Save"])
            #expect(info.saveButton == (inside ? "inside" : "outside"))
        }
    }
}

@Test func saveChecksBothFileLabelsAndRejectsLegacyArguments() {
    #expect(checkedSaveIndex("v2:3") == 3)
    #expect(checkedSaveIndex("3") == nil)
    #expect(checkedSaveIndex("v2:-1") == nil)
    #expect(Int("v2:3") == nil)
    let name = "résumé.pdf"
    let row = ["Author", name.decomposedStringWithCanonicalMapping, "Expiry : ~8/26/2026", "Size: 4 KB"]
    #expect(matchesSaveTarget(texts: row, name: name, size: "4 KB"))
    #expect(matchesSaveTarget(texts: [name, "크기: 4 KB"], name: name, size: "4 KB"))
    #expect(!matchesSaveTarget(texts: row, name: "other.pdf", size: "4 KB"))
    #expect(!matchesSaveTarget(texts: row, name: name, size: "5 KB"))
    #expect(!matchesSaveTarget(texts: [name, "other.pdf", "Size: 4 KB"], name: name, size: "4 KB"))
    #expect(!matchesSaveTarget(texts: [name], name: name, size: "4 KB"))
    #expect(!matchesSaveTarget(texts: row + ["Size: 4 KB"], name: name, size: "4 KB"))
}

@Test func saveChecksTheFilePositionEvenWhenTheSenderHasTheSameName() {
    let same = ["Reed", "Reed", "Size: 4 KB"]
    #expect(matchesSaveTarget(texts: same, name: "Reed", size: "4 KB"))
    for file in ["Sprout", "~draft", "Expiry : notes", "만료 : 계획"] {
        let shifted = ["Reed", file, "Size: 4 KB"]
        #expect(!matchesSaveTarget(texts: shifted, name: "Reed", size: "4 KB"))
        #expect(matchesSaveTarget(texts: shifted, name: file, size: "4 KB"))
    }
    for expiry in ["Expiry : ~13/40/2026", "만료 : ~2026.8.26", "~2026-08-26"] {
        let row = ["Reed", "Sprout", expiry, "크기: 4 KB"]
        #expect(!matchesSaveTarget(texts: row, name: "Reed", size: "4 KB"))
        #expect(matchesSaveTarget(texts: row, name: "Sprout", size: "4 KB"))
    }
}

@Test func saveLabelsMatchTheRelay() throws {
    struct Example: Decodable {
        let label: String
        let texts: [String]
        let name: String
        let size: String
    }
    let root = URL(fileURLWithPath: #filePath).deletingLastPathComponent()
    let data = try Data(contentsOf: root.appendingPathComponent("../../../../tests/fixtures/save-labels.json"))
    for example in try JSONDecoder().decode([Example].self, from: data) {
        #expect(matchesSaveTarget(texts: example.texts, name: example.name, size: example.size),
            "Expected file in \(example.label)")
        if let sender = example.texts.first, sender != example.name {
            #expect(!matchesSaveTarget(texts: example.texts, name: sender, size: example.size),
                "Picked the sender in \(example.label)")
        }
    }
}

@Test func roomTitlesAreReservedBeforeOptionParsing() {
    let parsed = leadingRoomTitle(command: "send", arguments: ["--limit", "--kind", "group"])
    #expect(parsed.title == "--limit")
    #expect(parsed.remaining == ["--kind", "group"])

    let open = leadingRoomTitle(command: "open", arguments: ["--kind", "direct"])
    #expect(open.title == "--kind")
    #expect(open.remaining == ["direct"])

    let noTitle = leadingRoomTitle(command: "chats", arguments: ["--limit", "20"])
    #expect(noTitle.title == nil)
    #expect(noTitle.remaining == ["--limit", "20"])
}

/// A snapshot in which every check passes for the row at index 3.
func ready(_ edit: (inout InputSnapshot) -> Void = { _ in }) -> InputSnapshot {
    var snapshot = InputSnapshot(
        kakaoFrontmost: true, keyWindowIsMain: true, onChatsTab: true, focusOnTable: true,
        targetRow: 3,
        targetRowTitle: title, selectedRows: [3], titledWindowPresent: false,
        returnPosted: false)
    edit(&snapshot)
    return snapshot
}

func refused(_ decision: InputDecision) -> Bool {
    if case .refuse = decision { return true }
    return false
}

@Test func bothInputsPostWhenEveryCheckPasses() {
    #expect(guardedInput(.select, ready(), title: title) == .post)
    #expect(guardedInput(.returnKey, ready(), title: title) == .post)
}

@Test func refusesWhenKakaoTalkIsNotFrontmost() {
    for input in [ChatListInput.select, .returnKey] {
        #expect(refused(guardedInput(input, ready { $0.kakaoFrontmost = false }, title: title)))
        // The refusal names what held focus.
        let held = ready {
            $0.kakaoFrontmost = false
            $0.focusedApp = "Finder com.apple.finder"
        }
        #expect(
            guardedInput(input, held, title: title)
                == .refuse("KakaoTalk is not frontmost (focused: Finder com.apple.finder)"))
    }
}

/// The not-frontmost reason keeps its prefix and names the focused
/// app, or says unknown when that could not be read.
@Test func theNotFrontmostReasonNamesTheFocusedApp() {
    #expect(
        notFrontmostReason(focused: "Finder com.apple.finder")
            == "KakaoTalk is not frontmost (focused: Finder com.apple.finder)")
    #expect(notFrontmostReason(focused: nil) == "KakaoTalk is not frontmost (focused: unknown)")
}

/// The pre-scan check fails on a not-frontmost snapshot with its own
/// tag, naming the holder (or unknown), and passes a frontmost one; the
/// input guard's refusal keeps its untagged reason.
@Test func thePreScanFocusCheckFailsWithItsOwnTag() {
    #expect(
        preScanFocusFailure(kakaoFrontmost: false, focusedApp: "Mail com.apple.mail")
            == "[NOT_FRONTMOST] KakaoTalk is not frontmost (focused: Mail com.apple.mail): quit or dismiss the app holding focus, then retry")
    #expect(
        preScanFocusFailure(kakaoFrontmost: false, focusedApp: nil)
            == "[NOT_FRONTMOST] KakaoTalk is not frontmost (focused: unknown): quit or dismiss the app holding focus, then retry")
    #expect(preScanFocusFailure(kakaoFrontmost: true, focusedApp: "Mail com.apple.mail") == nil)
    let held = ready {
        $0.kakaoFrontmost = false
        $0.focusedApp = "Mail com.apple.mail"
    }
    #expect(
        guardedInput(.select, held, title: title)
            == .refuse("KakaoTalk is not frontmost (focused: Mail com.apple.mail)"))
}

@Test func refusesAWrongKeyWindow() {
    for input in [ChatListInput.select, .returnKey] {
        #expect(refused(guardedInput(input, ready { $0.keyWindowIsMain = false }, title: title)))
    }
}

private func reader(
    _ read: @escaping (String, [String]) -> [String: AnyObject]?
) -> TabReader<String> {
    TabReader(read: read, decodeElement: { $0 as? String }) { attrs in
        guard let origin = attrs["AXPosition"] as? CGPoint, let size = attrs["AXSize"] as? CGSize
        else { return nil }
        return CGRect(origin: origin, size: size)
    }
}

@Test func tabReadsSeparateAbsenceFromFailureForEveryField() {
    let point = CGPoint(x: 20, y: 15)
    let size = CGSize(width: 20, height: 18)
    let good: [String: AnyObject] = [
        "AXRole": "AXButton" as NSString, "AXValue": "Chats" as NSString, "AXTitle": "Chats" as NSString,
        "AXDescription": "Chats" as NSString, "AXChildren": ["child"] as NSArray, "AXWindows": ["window"] as NSArray,
        "AXSubrole": "AXStandardWindow" as NSString, "AXPosition": point as AnyObject, "AXSize": size as AnyObject,
    ]
    for key in good.keys {
        func check(_ reply: [String: AnyObject]?, _ expected: TabAttribute<Bool>) {
            let source = reader { _, _ in reply }
            func state<T: Equatable>(_ field: TabAttribute<T>, _ value: T) -> TabAttribute<Bool> {
                switch field {
                case .present(let found): return .present(found == value)
                case .absent: return .absent
                case .failed: return .failed
                }
            }
            let result: TabAttribute<Bool>
            switch key {
            case "AXPosition", "AXSize":
                result = state(source.bounds("node"), CGRect(origin: point, size: size))
            case "AXChildren", "AXWindows":
                result = state(source.elements("node", key), key == "AXChildren" ? ["child"] : ["window"])
            default:
                result = state(source.attribute("node", key, as: String.self), good[key] as! String)
            }
            #expect(result == expected, "Attribute \(key)")
        }
        check(good, .present(true))
        check(good.filter { $0.key != key }, .absent)
        var changed = good
        changed[key] = kCFNull
        check(changed, .absent)
        changed[key] = NSNumber(value: 4)
        check(changed, .failed)
        check(nil, .failed)
    }
}

@Test func legacyTabsUseOnlyExactStaticText() {
    for (labels, tab, language) in [
        ([], ChatTab.unknown, "unknown"),
        (["Friends", "Garden Club", "Chats (1)", "chats", "채팅방"], .other, "unknown"),
        (["더보기"], .other, "unknown"),
        (["친구"], .other, "unknown"),
        (["More"], .other, "unknown"),
        (["43", "999+"], .unknown, "unknown"),
        (["Garden Club", "Chats"], .chats, "en"),
        (["채팅"], .chats, "ko"),
    ] as [([String], ChatTab, String)] {
        let elements = labels.map { TabChild(role: .present("AXStaticText"), label: .present($0)) }
        let info = chatTab(children: elements, firstListRole: .absent)
        #expect(info.tab == tab)
        #expect(info.language == language)
    }
}

@Test func regularListRequiresOneUnambiguousMarkerAndATable() {
    let regular = TabChild(
        role: .present("AXButton"), description: .present("Chats"),
        frame: .present(CGRect(x: 20, y: 40, width: 48, height: 24)))
    let open = TabChild(
        role: .present("AXButton"), description: .present("OpenChat"),
        frame: .present(CGRect(x: 91, y: 40, width: 74, height: 24)))
    let label = TabChild(role: .present("AXStaticText"), label: .present("Chats"))
    func image(_ x: CGFloat, y: CGFloat = 44, side: CGFloat = 16) -> TabChild {
        TabChild(role: .present("AXImage"), frame: .present(CGRect(x: x, y: y, width: side, height: side)))
    }
    func decide(_ children: [TabChild], list: TabAttribute<String> = .present("AXTable")) -> ChatTab {
        chatTab(children: children, firstListRole: list).tab
    }
    let header = [regular, open]
    let dots = [image(20, side: 7), image(91, side: 7)]
    let good = header + dots + [image(66)]
    #expect(decide(good) == .chats)
    #expect(decide(header + [image(72)]) == .chats)
    #expect(decide(header + [image(164), label]) == .openChat)
    #expect(decide(header + [label]) == .unknown)
    #expect(decide([open, label, image(66)]) == .unknown)
    #expect(decide(header + dots) == .unknown)
    #expect(decide(header + [image(66, side: 7)]) == .unknown)
    #expect(decide(header + [image(66, y: 64)]) == .unknown)
    #expect(decide(header + [image(80)]) == .unknown)
    for extra in [open, regular, image(65), image(164), TabChild(role: .present("AXImage"))] {
        #expect(decide(good + [extra]) == .unknown)
    }
    for role in [TabAttribute<String>.absent, .failed, .present("AXOutline"), .present("AXList")] {
        #expect(decide(good, list: role) == .unknown)
    }
    var ambiguous = open
    ambiguous.frame = .present(CGRect(x: 55, y: 40, width: 15, height: 24))
    #expect(decide([regular, ambiguous, image(69)]) == .unknown)
    ambiguous.frame = .present(CGRect(x: 91, y: 105, width: 74, height: 24))
    #expect(decide([regular, ambiguous, image(66)]) == .unknown)
    var missing = regular
    missing.frame = .absent
    #expect(decide([missing, open, image(66)]) == .unknown)
    var unread = open
    unread.description = .failed
    #expect(decide([label, unread]) == .unknown)
    #expect(decide([label, TabChild(role: .failed)]) == .unknown)
    // Without an OpenChat header the exact static label still decides.
    #expect(decide([label, regular], list: .failed) == .chats)
}

@Test func setupAndTabUseTheSameDirectChildrenAfterMovingAndResizing() {
    func inspect(
        korean: Bool = false, moved: Bool = false, open: Bool = false,
        failure: String? = nil, firstList: String = "AXTable"
    ) -> (TabInspection, String?) {
        let x: CGFloat = moved ? -415 : 37
        let y: CGFloat = moved ? 530 : 24
        let width: CGFloat = moved ? 88 : 47
        let roles = [
            "regular": "AXButton", "open": "AXButton", "marker": "AXImage", "old": "AXStaticText",
            "area": "AXScrollArea", "second": "AXScrollArea", "list": firstList, "later": "AXTable",
        ]
        let source = reader { node, keys in
            if keys.contains(where: { "\(node).\($0)" == failure }) { return nil }
            switch node {
            case "app": return ["AXWindows": ["window"] as NSArray]
            case "window":
                return [
                    "AXTitle": "KakaoTalk" as NSString, "AXSubrole": "AXStandardWindow" as NSString,
                    "AXChildren": ["regular", "open", "old", "marker", "area", "second"] as NSArray,
                ]
            default: break
            }
            if keys == ["AXRole"] { return ["AXRole": roles[node]! as NSString] }
            if node == "old" { return ["AXValue": "Chats" as NSString] }
            if node == "area" { return ["AXChildren": ["list"] as NSArray] }
            if node == "second" { return ["AXChildren": ["later"] as NSArray] }
            if keys == ["AXDescription"] {
                let name = node == "regular" ? (korean ? "채팅" : "Chats") : (korean ? "오픈채팅" : "OpenChat")
                return ["AXDescription": name as NSString]
            }
            let marker = node == "marker"
            let left = marker ? x + width + (open ? 23 + 74 : 0) - 2 : (node == "regular" ? x : x + width + 23)
            let size = marker ? CGSize(width: 16, height: 16) : CGSize(width: node == "regular" ? width : 74, height: 24)
            return ["AXPosition": CGPoint(x: left, y: y) as AnyObject, "AXSize": size as AnyObject]
        }
        let info = source.setupWindowInfo(app: "app")
        let direct = source.inspect(window: "window")
        #expect(info.tab == direct.info.tab)
        #expect(info.tabReply == (info.reason == .inspectionFailed ? nil : info.tab))
        return (info, direct.table)
    }
    for korean in [false, true] {
        for moved in [false, true] {
            let (regular, table) = inspect(korean: korean, moved: moved)
            #expect(regular.reason == .ready && regular.tab == .chats)
            #expect(regular.language == (korean ? "ko" : "en"))
            #expect(table == "list")
            let (open, blocked) = inspect(korean: korean, moved: moved, open: true)
            #expect(open.reason.rawValue == "open_chat" && open.tab == .openChat)
            #expect(open.language == (korean ? "ko" : "en"))
            #expect(blocked == nil)
        }
    }
    for key in ["window.AXChildren", "open.AXRole", "regular.AXDescription", "open.AXDescription",
                "marker.AXPosition", "regular.AXSize", "open.AXPosition", "area.AXChildren", "list.AXRole"] {
        let (info, table) = inspect(failure: key)
        #expect(info.tab == .unknown && info.reason == .inspectionFailed)
        #expect(table == nil)
    }
    #expect(inspect(firstList: "AXOutline").0.tab == .unknown)
    #expect(inspect(failure: "old.AXValue").0.tab == .chats)
}

@Test func setupWindowInspectionPreservesReadFailures() {
    // Exercise the same window and direct-child reads as setup-info. A
    // successful read may omit an optional value. A failed read returns nil.
    func inspect(
        windows: [String] = ["window"], children: [String] = ["label"],
        value: String = "Chats", title: String? = nil, failure: String? = nil, absent: String? = nil,
        override: (key: String, value: AnyObject)? = nil
    ) -> SetupInfoReason {
        let nodes: [String: [String: AnyObject]] = [
            "app": ["AXWindows": windows as NSArray],
            "window": [
                "AXTitle": "KakaoTalk" as NSString, "AXSubrole": "AXStandardWindow" as NSString,
                "AXChildren": children as NSArray,
            ],
            "other": ["AXTitle": "Garden Club" as NSString, "AXSubrole": "AXStandardWindow" as NSString],
            "label": ["AXRole": "AXStaticText" as NSString, "AXValue": value as NSString],
            "button": ["AXRole": "AXButton" as NSString, "AXTitle": "Chats" as NSString],
            "another": ["AXRole": "AXStaticText" as NSString],
        ]
        return reader { node, keys in
            if keys.contains(where: { "\(node).\($0)" == failure }) { return nil }
            var attrs = nodes[node] ?? [:]
            if node == "label" { attrs["AXTitle"] = title as NSString? }
            if let override, let key = keys.first(where: { "\(node).\($0)" == override.key }) {
                attrs[key] = override.value
            }
            return attrs.filter { keys.contains($0.key) && "\(node).\($0.key)" != absent }
        }.setupWindowInfo(app: "app").reason
    }

    for failure in [
        "app.AXWindows", "window.AXTitle", "window.AXSubrole", "window.AXChildren",
        "label.AXRole", "label.AXValue", "label.AXTitle",
    ] {
        #expect(inspect(value: "", title: "Chats", failure: failure) == .inspectionFailed)
    }
    #expect(inspect(children: ["button", "label"], value: "Friends", failure: "button.AXRole") == .inspectionFailed)
    // A failed role could hide OpenChat. A second static label cannot.
    #expect(inspect(children: ["button", "label"], failure: "button.AXRole") == .inspectionFailed)
    #expect(inspect(children: ["label", "button"], failure: "button.AXRole") == .inspectionFailed)
    #expect(inspect(children: ["another", "label"], failure: "another.AXValue") == .ready)
    #expect(inspect(children: ["label", "another"], failure: "another.AXValue") == .ready)
    #expect(inspect(failure: "label.AXTitle") == .ready)
    #expect(inspect(windows: ["other", "window"], failure: "other.AXTitle") == .ready)
    #expect(inspect(windows: ["other", "window"], children: [], failure: "other.AXTitle") == .inspectionFailed)

    // Strict reads omit unsupported attributes and attributes with no value.
    for key in ["app.AXWindows", "window.AXTitle", "window.AXSubrole"] {
        #expect(inspect(absent: key) == .noMainWindow)
    }
    for key in ["window.AXChildren", "label.AXRole", "label.AXValue"] {
        #expect(inspect(absent: key) == .chatsLabelNotFound)
    }
    #expect(inspect(title: "채팅", absent: "label.AXValue") == .ready)

    // AX multi-attribute replies can contain CFNull in place of an omitted key.
    #expect(inspect(title: "Chats", override: ("label.AXValue", kCFNull!)) == .ready)
    #expect(inspect(value: "채팅", override: ("label.AXTitle", NSNull())) == .ready)
    #expect(inspect(override: ("label.AXValue", NSNull())) == .chatsLabelNotFound)
    #expect(inspect(override: ("window.AXTitle", NSNull())) == .noMainWindow)
    #expect(inspect(override: ("window.AXChildren", NSNull())) == .chatsLabelNotFound)
    #expect(inspect(title: "Chats", override: ("label.AXValue", NSNumber(value: 1))) == .inspectionFailed)
    #expect(inspect(override: ("window.AXChildren", "wrong" as NSString)) == .inspectionFailed)
    #expect(inspect(override: ("window.AXChildren", ["label", NSNull()] as NSArray)) == .inspectionFailed)
    #expect(inspect(override: ("app.AXWindows", [NSNumber(value: 1)] as NSArray)) == .inspectionFailed)
    #expect(validatedProbeAttributes(["AXTitle": NSNull()]) == nil)

    #expect(inspect(windows: []) == .noMainWindow)
    #expect(inspect(windows: ["other"]) == .noMainWindow)
    #expect(inspect(children: []) == .chatsLabelNotFound)
    #expect(inspect(children: ["button"]) == .chatsLabelNotFound)
    #expect(inspect(value: "Friends", title: "Chats") == .chatsLabelNotFound)
    #expect(inspect(value: "", title: "채팅") == .ready)
    #expect(inspect() == .ready)
}

@Test func tabReplyDistinguishesReadFailureFromAnUnknownLayout() {
    let failed = reader { _, _ in nil }
    let missing = reader { _, _ in ["AXWindows": [] as NSArray] }
    #expect(failed.setupWindowInfo(app: "app").tabReply == nil)
    #expect(missing.setupWindowInfo(app: "app").tabReply == nil)
    let unknown = chatTab(children: [], firstListRole: .absent)
    #expect(unknown.tabReply == .unknown)
    let header = TabChild(role: .present("AXButton"), description: .present("OpenChat"))
    #expect(chatTab(children: [header], firstListRole: .absent).tabReply == .unknown)
    #expect(chatTab(children: [TabChild(role: .failed)], firstListRole: .absent).tabReply == nil)
}

@Test func setupRetriesUntilReadyOrReportsTheLastObservation() {
    for (attempts, expected) in [
        ([.inspectionFailed, .noMainWindow, .chatsLabelNotFound, .ready, .inspectionFailed], .ready),
        ([.inspectionFailed, .chatsLabelNotFound], .chatsLabelNotFound),
        ([.chatsLabelNotFound, .noMainWindow], .noMainWindow),
        ([.noMainWindow, .inspectionFailed], .inspectionFailed),
    ] as [([SetupInfoReason], SetupInfoReason)] {
        var current = SetupInfoReason.inspectionFailed
        let info = waitForSetupInfo(
            waitFor: { seconds, done in
                #expect(seconds == 3)
                for attempt in attempts {
                    current = attempt
                    if done() { return true }
                }
                return false
            },
            inspect: { (current, current == .ready ? "en" : "unknown") })
        #expect(info.reason == expected)
        #expect(info.language == (expected == .ready ? "en" : "unknown"))
    }
}

/// On the Friends tab a 1:1 title can match a friend row.
@Test func refusesOffTheChatsTab() {
    for input in [ChatListInput.select, .returnKey] {
        let decision = guardedInput(input, ready { $0.onChatsTab = false }, title: title)
        #expect(decision == .refuse("main window is not on the Chats tab"))
    }
    let late = ready {
        $0.onChatsTab = false
        $0.titledWindowPresent = true
    }
    #expect(refused(guardedInput(.select, late, title: title)))
}

@Test func refusesWrongFocus() {
    for input in [ChatListInput.select, .returnKey] {
        #expect(refused(guardedInput(input, ready { $0.focusOnTable = false }, title: title)))
    }
}

@Test func anOpenTargetWindowStopsAllInputWithoutARefusal() {
    for input in [ChatListInput.select, .returnKey] {
        let decision = guardedInput(input, ready { $0.titledWindowPresent = true }, title: title)
        #expect(decision == .adoptLate)
    }
    // Even with every other check failing, nothing is posted.
    let broken = ready {
        $0.titledWindowPresent = true
        $0.kakaoFrontmost = false
        $0.returnPosted = true
    }
    #expect(guardedInput(.returnKey, broken, title: title) == .adoptLate)
}

@Test func refusesReturnWhenTheSelectedRowIsNotTheTarget() {
    #expect(refused(guardedInput(.returnKey, ready { $0.selectedRows = [4] }, title: title)))
    #expect(refused(guardedInput(.returnKey, ready { $0.selectedRows = [] }, title: title)))
    #expect(refused(guardedInput(.returnKey, ready { $0.selectedRows = [3, 4] }, title: title)))
    // Selecting is what makes the selection, so it does not need one yet.
    #expect(guardedInput(.select, ready { $0.selectedRows = [] }, title: title) == .post)
}

@Test func refusesARowThatOnlyContainsTheTitle() {
    for text in ["Garden Club Alumni", "The Garden Club", "garden club", nil] {
        for input in [ChatListInput.select, .returnKey] {
            #expect(refused(guardedInput(input, ready { $0.targetRowTitle = text }, title: title)))
        }
    }
}

@Test func neverPostsReturnTwice() {
    #expect(refused(guardedInput(.returnKey, ready { $0.returnPosted = true }, title: title)))
}

@Test func titlesCompareInNFC() {
    let composed = "가든 모임"
    let decomposed = composed.decomposedStringWithCanonicalMapping
    #expect(Array(composed.unicodeScalars) != Array(decomposed.unicodeScalars))
    #expect(
        guardedInput(.returnKey, ready { $0.targetRowTitle = decomposed }, title: composed) == .post)
    #expect(exactTitleRows([decomposed, "Other"], title: composed) == [0])
}

@Test func ambiguityCountsOnlyExactRowTitles() {
    // 0 exact rows: the relay treats the miss as a refusal too.
    #expect(
        planOpen(rows: reads(["Garden Club Alumni", nil, "Chess"]), title: title, windowPresent: false)
            == .searchMiss)
    // 1 exact row, wherever it is in the list.
    #expect(
        planOpen(rows: reads(["Chess", "Garden Club Alumni", nil, title]), title: title, windowPresent: false)
            == .listSelect(row: 3))
    // 2 exact rows: ambiguous, however far apart.
    let twins = [title] + Array(repeating: "Chess", count: 900) + [title]
    #expect(planOpen(rows: reads(twins), title: title, windowPresent: false) == .ambiguous("2 chat-list rows are titled 'Garden Club'"))
}

/// Rows as tests write them: a title, or nil for a row with no title.
func reads(_ titles: [String?]) -> [RowRead] { titles.map { $0.map(RowRead.title) ?? .untitled } }

@Test func aRowWithNoTitleIsNotAMatch() {
    #expect(planOpen(rows: reads([nil, nil, title]), title: title, windowPresent: false) == .listSelect(row: 2))
    #expect(planOpen(rows: reads([nil, nil]), title: title, windowPresent: false) == .searchMiss)
}

/// A row still unreadable after its second read may be a twin: refuse,
/// whether or not another row carries the title.
@Test func aRowStillUnreadableRefuses() {
    let unreadable = "1 chat-list rows could not be read"
    #expect(
        planOpen(rows: [.untitled, .unreadable, .title(title)], title: title, windowPresent: false)
            == .ambiguous(unreadable))
    #expect(planOpen(rows: [.unreadable], title: title, windowPresent: false) == .ambiguous(unreadable))
    #expect(
        planOpen(rows: [.title(title), .unreadable], rowKinds: [.direct], title: title, kind: .direct, windowPresent: true)
            == .ambiguous(unreadable))
    // Two rows titled so already settle it.
    if case .ambiguous(let reason) = planOpen(
        rows: [.title(title), .unreadable, .title(title)], title: title, windowPresent: false)
    {
        #expect(reason.hasPrefix("2 chat-list rows are titled"))
    } else {
        Issue.record("two rows titled so must refuse")
    }
}

/// Rows still unreadable make `open` read the whole list once
/// more, and the plan uses that pass alone.
func planned(_ first: ChatListPass, rescan fresh: ChatListPass, kind: RowKind? = nil)
    -> (plan: OpenPlan, rescans: Int, calls: Int)
{
    var calls = 0
    let (plan, _, rescans) = planChatList(
        first, rescan: { calls += 1; return fresh }, title: title, kind: kind, windowPresent: { false })
    return (plan, rescans, calls)
}

@Test func aTwinFoundOnTheRescanRefuses() {
    let first = ChatListPass(reads: [.title(title), .unreadable], unreadable: 1)
    let fresh = ChatListPass(reads: [.title(title), .title(title)])
    let (plan, rescans, calls) = planned(first, rescan: fresh)
    #expect(plan == .ambiguous("2 chat-list rows are titled 'Garden Club'"))
    #expect(rescans == 1 && calls == 1)
}

@Test func rowsThatReadOnTheRescanDoNotRefuse() {
    // The list moved: the fresh pass's index is the one acted on.
    let first = ChatListPass(reads: [.title(title), .unreadable, .unreadable], unreadable: 2)
    let fresh = ChatListPass(reads: [.untitled, .title("Chess"), .title(title)])
    let (plan, rescans, _) = planned(first, rescan: fresh)
    #expect(plan == .listSelect(row: 2))
    #expect(rescans == 1)
    // With a kind, the fresh pass's kinds count.
    let kinded = ChatListPass(reads: [.title(title), .title(title)], kinds: [.group, .direct])
    #expect(planned(first, rescan: kinded, kind: .direct).plan == .listSelect(row: 1))
    // A row gone from the fresh pass is a miss, not the first pass's match.
    #expect(planned(first, rescan: ChatListPass(reads: [.title("Chess")])).plan == .searchMiss)
}

@Test func rowsStillUnreadableOnTheRescanRefuse() {
    let first = ChatListPass(reads: [.unreadable, .title(title)], unreadable: 1)
    let fresh = ChatListPass(
        reads: [.title(title), .unreadable], unreadable: 1, failures: ["invalid element"])
    let (plan, rescans, _) = planned(first, rescan: fresh)
    #expect(plan == .ambiguous("1 chat-list rows could not be read"))
    #expect(rescans == 1)
}

@Test func noRescanWithoutUnreadableRowsOrWhenTwoRowsSettleIt() {
    let clean = ChatListPass(reads: [.untitled, .title(title)])
    let anything = ChatListPass(reads: [.title("Chess")])
    #expect(planned(clean, rescan: anything) == (.listSelect(row: 1), 0, 0))
    let twins = ChatListPass(reads: [.title(title), .unreadable, .title(title)], unreadable: 1)
    let (plan, rescans, calls) = planned(twins, rescan: anything)
    #expect(plan == .ambiguous("2 chat-list rows are titled 'Garden Club'"))
    #expect(rescans == 0 && calls == 0)
    // With a kind, rows of the other kind do not settle it.
    let kinded = ChatListPass(
        reads: [.title(title), .unreadable, .title(title)], kinds: [.group, nil, .direct], unreadable: 1)
    #expect(planned(kinded, rescan: anything, kind: .direct).calls == 1)
}

/// With a kind, a title match whose kind could not be
/// read makes `open` rescan too, and the plan uses the fresh pass alone.
@Test func anUnreadableKindTriggersTheRescan() {
    let first = ChatListPass(reads: [.untitled, .title(title)], kinds: [nil, nil])
    #expect(unreadableKinds(first, title: title, kind: .direct) == 1)
    let fresh = ChatListPass(reads: [.title(title), .untitled], kinds: [.direct, nil])
    let (plan, rescans, calls) = planned(first, rescan: fresh, kind: .direct)
    #expect(plan == .listSelect(row: 0))
    #expect(rescans == 1 && calls == 1)
}

@Test func aKindStillUnreadableOnTheRescanRefuses() {
    let first = ChatListPass(reads: [.title(title)], kinds: [nil])
    let (plan, rescans, _) = planned(first, rescan: first, kind: .direct)
    #expect(plan == .ambiguous("the kind of the chat-list row titled 'Garden Club' (direct) cannot be read"))
    #expect(rescans == 1)
}

@Test func noKindRescanWithoutAKindOrWhenTwoRowsSettleIt() {
    let anything = ChatListPass(reads: [.title("Chess")])
    // Without a kind, kinds are never read: nothing to recover.
    let plain = ChatListPass(reads: [.title(title)], kinds: [nil])
    #expect(unreadableKinds(plain, title: title, kind: nil) == 0)
    #expect(planned(plain, rescan: anything) == (.listSelect(row: 0), 0, 0))
    // Two candidates (one of the kind, one unreadable) already refuse.
    let twins = ChatListPass(reads: [.title(title), .title(title)], kinds: [nil, .direct])
    let (plan, rescans, calls) = planned(twins, rescan: anything, kind: .direct)
    #expect(plan == .ambiguous("2 chat-list rows are titled 'Garden Club' (direct)"))
    #expect(rescans == 0 && calls == 0)
}

/// A rescan that reads no rows (the table went invalid)
/// is an unreadable list, never a search miss.
@Test func aRescanThatReadsNoRowsRefusesAsAmbiguous() {
    let first = ChatListPass(reads: [.title(title), .unreadable], unreadable: 1)
    let (plan, rescans, _) = planned(first, rescan: ChatListPass(reads: []))
    #expect(plan == .ambiguous("the chat list read 0 rows on the rescan after 2 on the first pass"))
    #expect(rescans == 1)
}

/// Whether another row shares the title comes from the
/// pass the plan used (a twin may show up only in the re-plan).
@Test func aSharedTitleIsReadFromThePassGiven() {
    #expect(titleIsShared([.title(title), .untitled, .title(title)], title: title))
    #expect(titleIsShared([.title("Garden  Club"), .title(title.decomposedStringWithCanonicalMapping)], title: title))
    #expect(!titleIsShared([.title(title), .unreadable, .title("Garden Club Alumni")], title: title))
    #expect(!titleIsShared([], title: title))
}

/// An `[AMBIGUOUS]` refusal counts the rows titled exactly the room
/// and, with a kind, their kinds; never a title.
@Test func titledRowsCountsMatchesAndTheirKinds() {
    // A shared title: a direct room's window open, a group row shares the title.
    let shared = ChatListPass(
        reads: [.title(title), .title("Chess"), .title(title)], kinds: [.direct, nil, .group])
    #expect(titledRows(shared, title: title, kind: .direct) == "2 rows titled; direct 1, group 1")
    let unread = ChatListPass(reads: [.title(title), .unreadable, .title(title)], kinds: [nil, nil, .direct])
    #expect(titledRows(unread, title: title, kind: .direct) == "2 rows titled; direct 1, unreadable kind 1")
    // Without a kind no kind is read; with no match there is nothing to split.
    #expect(titledRows(shared, title: title, kind: nil) == "2 rows titled")
    #expect(titledRows(ChatListPass(reads: []), title: title, kind: .group) == "0 rows titled")
}

/// The tally ends with the scan time the relay reads back.
@Test func theTallyCountsAXErrorsPerKindWithoutTitles() {
    #expect(
        scanTally(unreadable: 0, rescans: 0, failures: [], ms: 19020)
            == "0 rows unreadable on the first pass; scan 19020 ms")
    #expect(
        scanTally(
            unreadable: 3, rescans: 1, failures: ["invalid element", "cannot complete", "invalid element"],
            ms: 40000)
            == "3 rows unreadable on the first pass; 1 rescan; AX errors: cannot complete 1, invalid element 2; scan 40000 ms")
    #expect(
        scanTally(unreadable: 0, unreadableKinds: 1, rescans: 1, failures: [], ms: 0)
            == "0 rows unreadable on the first pass; 1 row kinds unreadable on the first pass; 1 rescan; scan 0 ms")
}

/// `read`'s viewport test is `native::is_stale_dump`'s: a row counts
/// when any part of it overlaps the viewport, an edge touch does not.
@Test func aRowIsInTheViewportWhenItOverlapsIt() {
    let inside = { (y: Double, h: Double) in inViewport(rowY: y, rowH: h, viewportY: 391, viewportH: 692) }
    #expect(inside(400, 48))
    #expect(inside(380, 48))  // straddles the top
    #expect(inside(1060, 48))  // straddles the bottom
    #expect(!inside(343, 48))  // ends at the top
    #expect(!inside(1083, 48))  // starts at the bottom
    #expect(!inside(-2000, 48))  // scrolled out above
}

/// `rows` rows, the first `framed` with a frame and the first `populated`
/// with children: the shapes the stale-dump copies showed, as counts.
func shape(_ rows: Int, framed: Int, populated: Int) -> [(framed: Bool, populated: Bool)] {
    (0..<rows).map { (framed: $0 < framed, populated: $0 < populated) }
}

/// `read` waits for the rendered shape, never a partial one: every row
/// framed, every row but the last with children, and no dead (role-less)
/// item.
@Test func onlyTheFullyRenderedShapeIsReady() {
    // The two stale copies: a skeleton, with dead items (5 and 8).
    #expect(!transcriptRendered(shape(60, framed: 3, populated: 2), deadItems: 8))
    #expect(!transcriptRendered(shape(60, framed: 2, populated: 1), deadItems: 5))
    #expect(!transcriptRendered(shape(60, framed: 2, populated: 1), deadItems: 0))
    // Rendered dumps of the same kinds of room: the aggregate, last, without children.
    #expect(transcriptRendered(shape(60, framed: 60, populated: 59), deadItems: 0))
    #expect(transcriptRendered(shape(54, framed: 54, populated: 53), deadItems: 0))
    #expect(transcriptRendered(shape(60, framed: 60, populated: 60), deadItems: 0))
    // The rendered shape with one dead item is not rendered yet.
    #expect(!transcriptRendered(shape(60, framed: 60, populated: 59), deadItems: 1))
    // One childless row that is not the last: not the aggregate, wait on.
    var early = shape(60, framed: 60, populated: 60)
    early[0].populated = false
    #expect(!transcriptRendered(early, deadItems: 0))
    #expect(transcriptRendered(shape(1, framed: 1, populated: 0), deadItems: 0))
    // Two rows still empty, one row unframed, or nothing at all: wait on.
    #expect(!transcriptRendered(shape(60, framed: 60, populated: 58), deadItems: 0))
    #expect(!transcriptRendered(shape(60, framed: 59, populated: 60), deadItems: 0))
    #expect(!transcriptRendered(shape(0, framed: 0, populated: 0), deadItems: 0))
}

/// `read` counts a strict subset of the relay's readable rows; a
/// skeleton row's name and time labels alone are not readable, nor are a
/// downloaded file's Open and Show in Finder.
@Test func aRowIsReadableOnlyWithABodyOrASaveButton() {
    let skeleton = [("AXCell", ""), ("AXStaticText", "Hana Seo"), ("AXStaticText", "6:52 PM")]
    #expect(!rowReadable(skeleton.map { (role: $0.0, text: $0.1) }))
    #expect(!rowReadable([(role: "AXTextArea", text: "  \n")]))
    #expect(rowReadable([(role: "AXStaticText", text: "Hana Seo"), (role: "AXTextArea", text: "See you then.")]))
    for title in ["Save", "저장", "Save As", "다른 이름으로 저장"] {
        #expect(rowReadable([(role: "AXButton", text: title)]), "\(title)")
    }
    #expect(!rowReadable([(role: "AXButton", text: "Open")]))
    #expect(!rowReadable([(role: "AXButton", text: "Open"), (role: "AXButton", text: "Show in Finder")]))
    // A Save label on anything but a button is not a control.
    #expect(!rowReadable([(role: "AXStaticText", text: "Save")]))
}

/// The relay compares titles after `normalize_ws`; so must the driver.
@Test func titlesCompareWhitespaceNormalized() {
    #expect(normalizedTitle("  Garden\u{202F}Club \n") == title)
    #expect(exactTitleRows(["Garden  Club", "Garden Club Alumni"], title: " Garden Club") == [0])
    #expect(guardedInput(.returnKey, ready { $0.targetRowTitle = "Garden  Club" }, title: title) == .post)
}

/// `native::row_title`'s filters: the first static that is not blank, an
/// unread count or a date label is the title.
@Test func rowTitleFiltersMatchTheRelay() {
    for count in ["3", " 94 ", "0"] {
        #expect(isUnreadCount(count) && !isRowTitle(count), "\(count)")
    }
    #expect(!isUnreadCount("300+") && !isUnreadCount("") && !isUnreadCount("1a"))
    // The cases `rooms::looks_like_timestamp_or_date` is tested with.
    for date in [
        "2026-08-14", "2026.08.14", "Aug 14", "10:31 AM", "AM 10:31", "오늘", "월요일", "Monday",
        "Yesterday", "Sep 16", "9/16/26", "8월 14일", "오후 3:13", "23:59",
    ] {
        #expect(looksLikeTimestampOrDate(date) && !isRowTitle(date), "\(date)")
    }
    for name in ["2031-2학기 정원 가꾸기", title, "Team 10 standup notes", "Mayday", "  ", "24:00"] {
        #expect(!looksLikeTimestampOrDate(name) || name.trimmingCharacters(in: .whitespaces).isEmpty, "\(name)")
    }
    #expect(isRowTitle(title) && isRowTitle("2031-2학기 정원 가꾸기") && !isRowTitle("  "))
}

@Test func anOpenWindowIsAdoptedOnlyAfterTheAmbiguityCheck() {
    #expect(planOpen(rows: reads(["Chess", title]), title: title, windowPresent: true) == .existing)
    #expect(
        planOpen(rows: reads([title, "Chess", title]), title: title, windowPresent: true)
            == .ambiguous("2 chat-list rows are titled 'Garden Club'"))
    #expect(planOpen(rows: reads(["Chess"]), title: title, windowPresent: true) == .searchMiss)
}

// Files pass scrolling: the scroll bar of the room's own window only.
func roomWindow(_ edit: (inout WindowSummary) -> Void) -> WindowSummary {
    var window = chatWindow
    edit(&window)
    return window
}

@Test func scrollingNeedsExactlyOneStandardRoomWindow() {
    let refusal = { (windows: [WindowSummary]) in scrollRefusal(windows, kakaoFrontmost: true) }
    #expect(refusal([chatWindow]) == nil)
    #expect(refusal([chatWindow, chatWindow]) == "2 windows have the room's title")
    #expect(refusal([roomWindow { $0.subrole = "AXDialog" }]) != nil)
    #expect(refusal([roomWindow { $0.subrole = nil }]) != nil)
    // A room titled like the main window, or the main window by identifier.
    #expect(refusal([roomWindow { $0.title = "KakaoTalk" }]) != nil)
    #expect(refusal([roomWindow { $0.identifier = "Main Window" }]) != nil)
}

@Test func noRoomWindowSaysWhetherKakaoTalkWasFrontmost() {
    #expect(
        scrollRefusal([], kakaoFrontmost: true)
            == "no window has the room's title (KakaoTalk is frontmost)")
    #expect(
        scrollRefusal([], kakaoFrontmost: false)
            == "no window has the room's title (KakaoTalk is not frontmost (focused: unknown))")
    #expect(
        scrollRefusal([], kakaoFrontmost: false, focusedApp: "Finder com.apple.finder")
            == "no window has the room's title (KakaoTalk is not frontmost (focused: Finder com.apple.finder))")
    // Frontmost or not, one standard room window may be scrolled.
    #expect(scrollRefusal([chatWindow], kakaoFrontmost: false) == nil)
}

@Test func scrollMovementIsTheFirstVisibleRowChanging() {
    let bottom = ScrollMark(firstVisibleRow: 59, visibleRows: 14)
    #expect(scrollMoved(before: bottom, after: bottom) == false)
    #expect(scrollMoved(before: bottom, after: ScrollMark(firstVisibleRow: 48, visibleRows: 14)) == true)
    // Fewer rows showing, same first row: not a movement.
    #expect(scrollMoved(before: bottom, after: ScrollMark(firstVisibleRow: 59, visibleRows: 4)) == false)
    // Unreadable on either side says nothing.
    #expect(scrollMoved(before: bottom, after: ScrollMark(visibleRows: 14)) == nil)
    #expect(scrollMoved(before: ScrollMark(), after: bottom) == nil)
}

// scroll-bottom geometry, as measured.
private func transcript(
    content: Double = 694, rows: Int = 6, visible: Int? = 6, first: Int? = 0,
    lastBottom: Double? = 811, bar: Bool = false
) -> TranscriptGeometry {
    TranscriptGeometry(
        viewportTop: 193, viewportHeight: 692, contentHeight: content, rowCount: rows,
        visibleRows: visible, firstVisibleRow: first, lastRowBottom: lastBottom, hasScrollBar: bar)
}

@Test func aShortTranscriptWithoutABarFits() {
    #expect(scrollDecision(transcript()) == .fits)
}

@Test func contentWithinTheViewportFitsBeforeTheBarIsConsidered() {
    #expect(scrollDecision(transcript(content: 692)) == .fits)
    #expect(scrollDecision(transcript(content: 692, bar: true)) == .fits)
}

@Test func aLongTranscriptWithABarScrolls() {
    #expect(
        scrollDecision(transcript(content: 7332, rows: 65, visible: 8, first: 57, lastBottom: nil, bar: true))
            == .scroll)
}

@Test func aTranscriptWithoutABarFailsUnlessEveryRowShows() {
    func isFail(_ d: ScrollDecision) -> Bool {
        if case .fail(let m) = d { return m.hasPrefix("the transcript has no vertical scroll bar") }
        return false
    }
    #expect(isFail(scrollDecision(transcript(rows: 65, visible: 8, first: 57))))
    #expect(isFail(scrollDecision(transcript(rows: 0, visible: 0, first: nil, lastBottom: nil))))
    #expect(isFail(scrollDecision(transcript(lastBottom: 887.5))))
    #expect(scrollDecision(transcript(lastBottom: 887)) == .fits)
    #expect(isFail(scrollDecision(transcript(visible: nil))))
    #expect(isFail(scrollDecision(transcript(first: nil))))
}

// Row kind: the shapes of a full chat-list dump,
// labels in reading order.
@Test func aOneToOneRowIsDirect() {
    #expect(rowKind([title, "8:05 PM"]) == .direct)
    #expect(rowKind([title]) == .direct)
}

@Test func aMemberCountRightAfterTheTitleMakesAGroup() {
    #expect(rowKind([title, "114", "8:05 PM"]) == .group)
}

@Test func aGroupWithAnUnreadCountIsStillAGroup() {
    #expect(rowKind([title, "114", "8:05 PM", "228"]) == .group)
}

/// A long title pushes the member count far right (x about 700 in a
/// 740-wide row): position must not decide.
@Test func aLongTitledGroupIsAGroup() {
    let long = "Garden Club spring planting and seed exchange working group 2026"
    #expect(rowKind([long, "57", "Sep 16"]) == .group)
}

@Test func anUnreadCountAfterTheDateKeepsAOneToOneRowDirect() {
    #expect(rowKind([title, "Yesterday", "3"]) == .direct)
    // "300+" is an overflow label, not a member count; a count before the
    // title is not after it.
    #expect(rowKind([title, "300+", "Sep 16"]) == .direct)
    #expect(rowKind(["5", title, "Sep 16"]) == .direct)
}

@Test func aRowWithoutATitleHasNoKind() {
    #expect(rowKind(["Sep 16", "3"]) == nil)
    #expect(rowKind([]) == nil)
}

@Test func aKindTellsSameTitledRowsApart() {
    let titles: [String?] = [title, "Chess", title]
    let kinds: [RowKind?] = [.group, nil, .direct]
    #expect(planOpen(rows: reads(titles), rowKinds: kinds, title: title, kind: .direct, windowPresent: false) == .listSelect(row: 2))
    #expect(planOpen(rows: reads(titles), rowKinds: kinds, title: title, kind: .group, windowPresent: false) == .listSelect(row: 0))
    // Without a kind, the strict rule stands.
    if case .ambiguous = planOpen(rows: reads(titles), rowKinds: kinds, title: title, windowPresent: false) {} else {
        Issue.record("two same-titled rows without a kind must refuse")
    }
    // Two rows of the same title and kind, a row whose kind cannot be read,
    // or no row of that kind: refuse.
    let refusals: [([RowKind?], RowKind)] = [([.direct, nil, .direct], .direct), ([.group, nil, nil], .direct)]
    for (rowKinds, kind) in refusals {
        if case .ambiguous = planOpen(rows: reads(titles), rowKinds: rowKinds, title: title, kind: kind, windowPresent: false) {} else {
            Issue.record("\(rowKinds) as \(kind) must refuse")
        }
    }
    #expect(planOpen(rows: reads([title, "Chess"]), rowKinds: [.group, nil], title: title, kind: .direct, windowPresent: false) == .searchMiss)
}

@Test func anOpenWindowIsNotAdoptedWhileAnotherRowSharesTheTitle() {
    if case .ambiguous = planOpen(
        rows: reads([title, title]), rowKinds: [.group, .direct], title: title, kind: .direct, windowPresent: true) {} else {
        Issue.record("an open window may belong to the same-titled room")
    }
    #expect(planOpen(rows: reads([title]), rowKinds: [.direct], title: title, kind: .direct, windowPresent: true) == .existing)
}

@Test func theGuardChecksTheKindAndASharedTitle() {
    #expect(guardedInput(.returnKey, ready { $0.targetKind = .direct }, title: title, kind: .direct) == .post)
    #expect(refused(guardedInput(.returnKey, ready { $0.targetKind = .group }, title: title, kind: .direct)))
    #expect(refused(guardedInput(.select, ready { $0.targetKind = nil }, title: title, kind: .direct)))
    let shared = ready {
        $0.titledWindowPresent = true
        $0.titleShared = true
    }
    #expect(refused(guardedInput(.select, shared, title: title, kind: .direct)))
}

// MARK: - files pass dialogs

@Test func aSheetOrAnyModalWindowRefusesInput() {
    let refusal = "a dialog is open on the room's window"
    #expect(dialogRefusal(roomHasSheet: true, windows: [mainWindow(), chatWindow]) == refusal)
    #expect(dialogRefusal(roomHasSheet: false, windows: [mainWindow(), chatWindow]) == nil)
    // A dialog that is its own window, titled anything, holds every room.
    let dialog = WindowSummary(subrole: "AXDialog", title: "Another Room")
    #expect(dialogRefusal(roomHasSheet: false, windows: [mainWindow(), chatWindow, dialog]) == refusal)
    #expect(dialogRefusal(roomHasSheet: false, windows: [WindowSummary(role: "AXSheet")]) == refusal)
    // An untitled AXDialog (the sharing accessory's shape) counts too.
    #expect(dialogRefusal(roomHasSheet: false, windows: [chatWindow, WindowSummary(subrole: "AXDialog")]) == refusal)
    // A room window whose children could not be read counts as under a
    // sheet, and a window list or a window role that could not be read as a
    // modal window; the text says a read failed.
    let unread = refusal + " (a read failed)"
    #expect(dialogRefusal(roomHasSheet: nil, windows: [mainWindow(), chatWindow]) == unread)
    #expect(dialogRefusal(roomHasSheet: false, windows: nil) == unread)
    #expect(dialogRefusal(roomHasSheet: false, windows: [mainWindow(), nil, chatWindow]) == unread)
    // A dialog that was seen keeps the plain text.
    #expect(dialogRefusal(roomHasSheet: true, windows: nil) == refusal)
    #expect(dialogRefusal(roomHasSheet: nil, windows: [nil, dialog]) == refusal)
}

/// `press-save` and `scroll-bottom` read `dialogRefusal` through
/// `dialogGuard` right before their input: a long message's window left
/// open, or any untitled AXDialog, which `isModal` does not count, refuses
/// both; an untitled system dialog still does not.
@Test func anyKakaoTalkDialogWindowRefusesPressSaveAndScrollBottom() {
    let refusal = "a dialog is open on the room's window"
    for dialog in [WindowSummary(subrole: "AXDialog", title: "Window"), WindowSummary(subrole: "AXDialog")] {
        #expect(dialogRefusal(roomHasSheet: false, windows: [mainWindow(), chatWindow, dialog]) == refusal)
    }
    #expect(!isModal(WindowSummary(subrole: "AXDialog")))
    #expect(dialogRefusal(roomHasSheet: false, windows: [mainWindow(), chatWindow, WindowSummary(subrole: "AXSystemDialog")]) == nil)
    // `close` reads no window list: a dialog elsewhere never holds it.
    #expect(dialogRefusal(roomHasSheet: false, windows: []) == nil)
}

@Test func aFailedReadIsNeverNoSheet() {
    #expect(sheetPresent(childRoles: ["AXButton", "AXSheet"]) == true)
    #expect(sheetPresent(childRoles: ["AXSheet", nil]) == true)
    #expect(sheetPresent(childRoles: ["AXButton", "AXScrollArea"]) == false)
    #expect(sheetPresent(childRoles: []) == false)
    #expect(sheetPresent(childRoles: nil) == nil)
    #expect(sheetPresent(childRoles: ["AXButton", nil]) == nil)
    // The accepted warning's effect needs a read that found no sheet.
    #expect(sheetGone(sheetPresent(childRoles: ["AXButton"])))
    #expect(!sheetGone(sheetPresent(childRoles: nil)))
    #expect(!sheetGone(sheetPresent(childRoles: ["AXButton", nil])))
    #expect(!sheetGone(true))
}

@Test func aSavePressNeedsExactlyOneStandardRoomWindow() {
    #expect(roomWindowRefusal([chatWindow]) == nil)
    #expect(roomWindowRefusal([]) == "no window has the room's title")
    #expect(roomWindowRefusal([chatWindow, chatWindow]) == "2 windows have the room's title")
    #expect(roomWindowRefusal([mainWindow()]) == "the window with the room's title is KakaoTalk's main window")
    #expect(
        roomWindowRefusal([WindowSummary(subrole: "AXDialog", title: title)])
            == "the window with the room's title is not a standard window")
}

@Test func aNewWindowIsADialogOnlyUnderIsModalsRule() {
    #expect(isModal(WindowSummary(subrole: "AXDialog", title: "Download")))
    #expect(isModal(WindowSummary(subrole: "AXSystemDialog", title: "Download")))
    #expect(isModal(WindowSummary(role: "AXSheet")))
    // The sharing accessory's shape, and windows with no dialog subrole.
    #expect(!isModal(WindowSummary(subrole: "AXDialog")))
    #expect(!isModal(WindowSummary(subrole: "AXDialog", title: "  ")))
    #expect(!isModal(WindowSummary(subrole: nil, title: "Download")))
    #expect(!isModal(chatWindow))
}

@Test func onlyWindowsAbsentBeforeThePressAreNew() {
    let same = { (a: Int, b: Int) in a == b }
    #expect(newWindows(before: [1, 2], after: [2, 1], same: same) == [])
    #expect(newWindows(before: [1, 2], after: [3, 1, 2, 4], same: same) == [3, 4])
    // A window gone after the press is not new; one that stayed is not either.
    #expect(newWindows(before: [1, 2], after: [2], same: same) == [])
    #expect(newWindows(before: [], after: [5], same: same) == [5])
}

/// The sheet observed in the English UI, as its direct children read.
let warningSheet: [(role: String, text: String)] = [
    ("AXStaticText", nonFriendWarning), ("AXButton", "Cancel"), ("AXButton", "OK"),
]

func okIndex(
    role: String = "AXSheet", onPressedWindow: Bool = true, presentBefore: Bool = false,
    _ children: [(role: String, text: String)] = warningSheet
) -> Int? {
    nonFriendWarningOK(
        role: role, onPressedWindow: onPressedWindow, presentBefore: presentBefore,
        children: children)
}

@Test func onlyTheObservedNonFriendWarningIsAccepted() {
    #expect(okIndex() == 2)
    // NFC and surrounding whitespace do not matter for the text.
    #expect(okIndex([("AXStaticText", " \(nonFriendWarning)\n"), warningSheet[1], warningSheet[2]]) == 2)
}

@Test func anyOtherShapeIsNotAccepted() {
    let (text, cancel, ok) = (warningSheet[0], warningSheet[1], warningSheet[2])
    let shapes: [[(role: String, text: String)]] = [
        [("AXStaticText", "Do you want to download this file?"), cancel, ok],
        [("AXStaticText", "친구가 아닌 사용자입니다. 파일을 다운로드하시겠습니까?"), cancel, ok],
        [text, cancel, ok, ("AXButton", "Report")],
        [text, cancel, ok, ("AXStaticText", "")],
        [text, ok, cancel],
        [text, ok],
        [text, ("AXButton", "Cancel "), ok],
        [("AXTextArea", nonFriendWarning), cancel, ok],
        [],
    ]
    for shape in shapes { #expect(okIndex(shape) == nil) }
    // A window of its own, a sheet already there, a sheet on another window.
    #expect(okIndex(role: "AXWindow") == nil)
    #expect(okIndex(presentBefore: true) == nil)
    #expect(okIndex(onPressedWindow: false) == nil)
}

// MARK: - status

/// The main window as observed on the normal chat UI.
func mainWindow(_ edit: (inout WindowSummary) -> Void = { _ in }) -> WindowSummary {
    var window = WindowSummary(
        subrole: "AXStandardWindow", identifier: "Main Window", title: "KakaoTalk",
        buttons: ["friends", "chatrooms", "more", "_NS:12"])
    edit(&window)
    return window
}

let chatWindow = WindowSummary(subrole: "AXStandardWindow", title: title)
let normalUI = Readiness(chatUI: true, loggedIn: true, locked: false)
let unknown = Readiness(chatUI: nil, loggedIn: nil, locked: nil)
let unrecognized = Readiness(chatUI: false, loggedIn: nil, locked: nil)

@Test func idleProbeRequiresEveryWindowToBeReadable() {
    let main = mainWindow()
    #expect(probeReady([main]))
    #expect(probeReady([chatWindow, main]))
    #expect(!probeReady(nil))
    #expect(!probeReady([]))
    #expect(!probeReady([nil, chatWindow]))
    #expect(!probeReady([main, nil]))
    #expect(!probeReady([nil, main]))
    #expect(!probeReady([main, WindowSummary(role: "")]))
    #expect(!probeReady([main, WindowSummary(subrole: nil)]))
    #expect(!probeReady([mainWindow { $0.role = "" }]))
}

@Test func idleProbeRejectsAnUnreadableChildEvenAfterAllTabs() {
    let main = mainWindow { $0.buttons = [] }
    var children: [(role: String, identifier: String?)?] = chatTabButtons.map { ("AXButton", $0) }
    #expect(probeReady([probeWindow(main, children: children)]))
    children.append(nil)
    #expect(!probeReady([probeWindow(main, children: children)]))
    #expect(!probeReady([probeWindow(main, children: nil)]))
}

@Test func onlyAConfirmedEmptyBackgroundListCanRequestActivation() {
    #expect(probeNeedsActivation([], frontmost: false))
    #expect(!probeNeedsActivation([], frontmost: nil))
    #expect(!probeNeedsActivation([], frontmost: true))
    #expect(!probeNeedsActivation(nil, frontmost: false))
    #expect(!probeNeedsActivation([nil], frontmost: false))
    #expect(!probeNeedsActivation([mainWindow()], frontmost: false))
}

@Test func idleProbeRejectsSheetsDialogsAndPartialChatUI() {
    let main = mainWindow()
    #expect(!probeReady([mainWindow { $0.buttons = ["friends", "more"] }]))
    #expect(!probeReady([mainWindow { $0.hasSheet = true }]))
    var room = chatWindow
    room.hasSheet = true
    #expect(!probeReady([main, room]))
    #expect(!probeReady([main, WindowSummary(subrole: "AXDialog", title: "Notice")]))
}

@Test func theNormalChatUIIsReady() {
    #expect(readiness([mainWindow()]) == normalUI)
    // Chat windows and an untitled dialog (the Siri overlay, KakaoTalk's
    // sharing accessory) do not change it.
    let untitled = WindowSummary(subrole: "AXDialog")
    #expect(readiness([chatWindow, mainWindow(), untitled]) == normalUI)
    // Found by its title alone, as the other subcommands find it.
    #expect(readiness([mainWindow { $0.identifier = nil }]) == normalUI)
}

/// The Friends tab lists an AXOutline and the More tab no list
/// at all, so the tab bar alone is the evidence, on every tab; a tab bar
/// missing any of its buttons is not.
@Test func theTabBarWithoutATableIsReady() {
    #expect(readiness([mainWindow { $0.buttons = chatTabButtons }]) == normalUI)
    for missing in chatTabButtons {
        let partial = mainWindow { $0.buttons = chatTabButtons.filter { $0 != missing } }
        #expect(readiness([partial]) == unrecognized, "\(missing)")
    }
}

@Test func noMainWindowIsUnknown() {
    #expect(readiness([]) == unknown)
    #expect(readiness([chatWindow]) == unknown)
    // A window identified as the main one but not a standard window.
    #expect(readiness([mainWindow { $0.subrole = "AXDialog" }]) == unknown)
}

/// The login form's shape as observed (identifiers invented):
/// the main window titled for logging in, an account field, a password
/// field, buttons without the tab bar, no list.
let loginForm = WindowSummary(
    subrole: "AXStandardWindow", identifier: "Main Window", title: "Log in",
    buttons: ["_NS:1", "_NS:2", "_NS:3", "_NS:4", "_NS:5"], textFields: 1, secureFields: 1)
let loggedOut = Readiness(chatUI: false, loggedIn: false, locked: nil)

@Test func theLoginFormIsLoggedOut() {
    #expect(isLoginForm(loginForm))
    #expect(readiness([loginForm]) == loggedOut)
    #expect(readiness([chatWindow, loginForm, WindowSummary(subrole: "AXDialog")]) == loggedOut)
}

@Test func onlyTheLoginShapeIsLoggedOut() {
    // A passcode field alone (a guessed lock screen) is not the login form.
    var passcodeOnly = loginForm
    passcodeOnly.textFields = 0
    #expect(readiness([passcodeOnly]) == unrecognized)
    // Nor is a login-like window that also holds a list.
    var withList = loginForm
    withList.hasList = true
    #expect(readiness([withList]) == unrecognized)
    // Nor two account fields, or no password field.
    var twoFields = loginForm
    twoFields.textFields = 2
    #expect(readiness([twoFields]) == unrecognized)
    var noPassword = loginForm
    noPassword.secureFields = 0
    #expect(readiness([noPassword]) == unrecognized)
    // The tab bar wins: the normal UI with a field and a secure field.
    #expect(readiness([mainWindow { $0.textFields = 1; $0.secureFields = 1 }]) == normalUI)
}

@Test func aModalOrAMissingTabBarIsNotTheChatUI() {
    #expect(readiness([mainWindow { $0.hasSheet = true }]) == unrecognized)
    #expect(readiness([mainWindow { $0.buttons = ["friends", "more"] }]) == unrecognized)
    #expect(readiness([mainWindow { $0.buttons = [] }]) == unrecognized)
    let notice = WindowSummary(subrole: "AXDialog", title: "Notice")
    #expect(readiness([mainWindow(), notice]) == unrecognized)
    #expect(readiness([mainWindow(), WindowSummary(role: "AXSheet")]) == unrecognized)
}

/// No lock screen has been captured, so no summary is ever locked; only
/// the login form's shape is logged out.
@Test func noSummaryIsLockedAndOnlyTheLoginFormIsLoggedOut() {
    var passcodeOnly = loginForm
    passcodeOnly.textFields = 0
    var withList = loginForm
    withList.hasList = true
    let mains: [WindowSummary?] = [
        nil, mainWindow(), mainWindow { $0.hasSheet = true }, mainWindow { $0.buttons = [] },
        mainWindow { $0.buttons = ["friends"] }, mainWindow { $0.identifier = "Lock" },
        mainWindow { $0.title = nil; $0.identifier = nil }, loginForm, passcodeOnly, withList,
        mainWindow { $0.secureFields = 1 },
    ]
    let others: [[WindowSummary]] = [
        [], [chatWindow], [WindowSummary(subrole: "AXDialog", title: "Passcode")],
        [WindowSummary(subrole: "AXSystemDialog", title: "Log in")], [WindowSummary(role: "AXSheet")],
    ]
    for main in mains {
        for extra in others {
            let result = readiness((main.map { [$0] } ?? []) + extra)
            let login = main.map { isMainWindow($0) && isLoginForm($0) } ?? false
            #expect(result.locked != true, "\(String(describing: main)) \(extra)")
            #expect((result.loggedIn == false) == login, "\(String(describing: main)) \(extra)")
        }
    }
}

@Test func aSavedSnapshotRedactsFieldValuesAndListContents() {
    let secrets = [
        "Garden Club", "see you at nine", "hunter2", "draft reply", "Hana Seo", "Chess Circle",
        "Sample Buddy profile", "Weekend plans",
    ]
    let tree = SnapshotNode(
        role: "AXWindow", identifier: "Main Window", title: "KakaoTalk",
        children: [
            SnapshotNode(role: "AXButton", identifier: "chatrooms", description: "Chats"),
            SnapshotNode(role: "AXStaticText", value: "Notice"),
            SnapshotNode(role: "AXTextField", value: "draft reply", description: "Search"),
            SnapshotNode(role: "AXTextField", subrole: "AXSecureTextField", value: "hunter2"),
            SnapshotNode(role: "AXTextArea", value: "see you at nine"),
            SnapshotNode(
                role: "AXScrollArea",
                children: [
                    SnapshotNode(
                        role: "AXTable", identifier: "_NS:63",
                        children: [
                            SnapshotNode(
                                role: "AXRow",
                                children: [
                                    SnapshotNode(role: "AXStaticText", value: "Garden Club"),
                                    SnapshotNode(role: "AXStaticText", title: "Hana Seo"),
                                    // Not only static texts: every element in a list.
                                    SnapshotNode(role: "AXButton", description: "Sample Buddy profile"),
                                    SnapshotNode(role: "AXImage", title: "Weekend plans"),
                                ])
                        ])
                ]),
            // The Friends tab lists an outline.
            SnapshotNode(
                role: "AXOutline",
                children: [
                    SnapshotNode(
                        role: "AXRow",
                        children: [SnapshotNode(role: "AXCell", title: "Chess Circle")])
                ]),
        ])
    let saved = redacted(tree)
    let data = try! JSONSerialization.data(withJSONObject: saved.json, options: [.sortedKeys])
    let text = String(data: data, encoding: .utf8)!
    for secret in secrets {
        #expect(!text.contains(secret), "\(secret) leaked")
    }
    // Labels outside tables and fields stay, so the snapshot still tells
    // what KakaoTalk showed.
    for kept in ["Notice", "Chats", "Search", "chatrooms", "_NS:63", "Main Window"] {
        #expect(text.contains(kept), "\(kept) missing")
    }
    #expect(saved.children[2].value == redactedText)
    #expect(saved.children[0] == tree.children[0])
}

@Test func anObservedWindowsSnapshotHidesItsTitle() {
    let window = SnapshotNode(
        role: "AXWindow", title: title, children: [SnapshotNode(role: "AXButton", title: "OK")])
    let hidden = redacted(window, hideTitle: true)
    #expect(hidden.title == redactedText)
    #expect(hidden.children[0].title == "OK")
    #expect(redacted(window).title == title)
}

@Test func onlyTheNewestSnapshotsAreKept() {
    let names = (1...23).map { String(format: "status-20261004-0300%02d-000.json", $0) }
    let pruned = snapshotsToPrune(names.shuffled() + ["notes.txt"])
    #expect(pruned == Array(names.prefix(3)))
    #expect(snapshotsToPrune(Array(names.prefix(20))).isEmpty)
    // The dialog pool is pruned on its own; status files are left.
    let dialogs = (1...21).map { String(format: "dialog-20261004-0300%02d-000.json", $0) }
    #expect(snapshotsToPrune(names + dialogs, prefix: "dialog") == [dialogs[0]])
    #expect(snapshotsToPrune(Array(names.prefix(20)) + dialogs) == [])
}

// MARK: - send

let message = "See you at the gate at nine"

/// A snapshot in which every check passes for writing: the input is empty.
func sendReady(_ edit: (inout SendSnapshot) -> Void = { _ in }) -> SendSnapshot {
    var snapshot = SendSnapshot(
        kakaoFrontmost: true, keyWindowIsTarget: true, inputFocused: true, inputValue: "",
        sendButtonReady: true, pressed: false)
    edit(&snapshot)
    return snapshot
}

/// The same, once the text is in the input: every check passes for the press.
func pressReady(_ edit: (inout SendSnapshot) -> Void = { _ in }) -> SendSnapshot {
    sendReady {
        $0.inputValue = message
        edit(&$0)
    }
}

@Test func sendInputsGoOutWhenEveryCheckPasses() {
    #expect(sendRefusal(.write, sendReady(), text: message) == nil)
    #expect(sendRefusal(.clear, pressReady { $0.inputValue = "See you" }, text: message) == nil)
    #expect(sendRefusal(.press, pressReady(), text: message) == nil)
}

@Test func sendRefusesAWrongKeyWindow() {
    for input in [SendInput.write, .clear, .press] {
        let snapshot = pressReady { $0.keyWindowIsTarget = false }
        #expect(sendRefusal(input, snapshot, text: message) == "the key window is not the room's chat window")
    }
}

/// Focus moved away from the message input, or KakaoTalk lost the front
/// (another app activated during `--pause-before-press`).
@Test func sendRefusesAFocusChange() {
    for input in [SendInput.write, .clear, .press] {
        #expect(sendRefusal(input, pressReady { $0.inputFocused = false }, text: message) != nil)
        #expect(
            sendRefusal(input, pressReady { $0.kakaoFrontmost = false }, text: message)
                == "KakaoTalk is not frontmost (focused: unknown)")
        let held = pressReady {
            $0.kakaoFrontmost = false
            $0.focusedApp = "Finder com.apple.finder"
        }
        #expect(
            sendRefusal(input, held, text: message)
                == "KakaoTalk is not frontmost (focused: Finder com.apple.finder)")
    }
}

@Test func sendRefusesToWriteOverADraft() {
    for draft in ["half a sentence", " ", "\n", message] {
        #expect(
            sendRefusal(.write, sendReady { $0.inputValue = draft }, text: message)
                == "the message input is not empty (a draft is present)", "\(draft)")
    }
    #expect(sendRefusal(.write, sendReady { $0.inputValue = nil }, text: message) == "the message input cannot be read")
}

@Test func sendRefusesToPressUnlessTheInputHoldsExactlyTheText() {
    for value in ["See you at the gate", message + " ", message + "!", "", nil] {
        #expect(
            sendRefusal(.press, pressReady { $0.inputValue = value }, text: message)
                == "the message input does not hold exactly the requested text", "\(String(describing: value))")
    }
    #expect(!inputHolds("See you at the gate", message) && !inputHolds(nil, message))
    // Compared in NFC.
    let composed = "정원에서 만나요"
    #expect(inputHolds(composed.decomposedStringWithCanonicalMapping, composed))
    #expect(sendRefusal(.press, pressReady { $0.sendButtonReady = false }, text: message) != nil)
}

@Test func noInputGoesOutAfterThePress() {
    for input in [SendInput.write, .clear, .press] {
        let snapshot = pressReady { $0.pressed = true }
        #expect(sendRefusal(input, snapshot, text: message) == "the Send button was already pressed; no further input")
    }
}

@Test func theRequestedTextDropsOneTrailingNewlineOnly() {
    #expect(requestedText(message + "\n") == message)
    #expect(requestedText("first line\nsecond line\n\n") == "first line\nsecond line\n")
    #expect(requestedText("first line\nsecond line") == "first line\nsecond line")
    #expect(requestedText("") == nil && requestedText("\n") == nil && requestedText(" \n \n") == nil)
    let composed = "정원에서 만나요"
    #expect(requestedText(composed.decomposedStringWithCanonicalMapping) == composed)
}

/// Transcript texts as `send` reads them: the table's midpoint at x 400.
let tableMid = 400.0
func mine(_ text: String) -> TranscriptText { TranscriptText(text: text, midX: 600) }
func theirs(_ text: String) -> TranscriptText { TranscriptText(text: text, midX: 200) }

@Test func aNewMatchingRightSideRowAndAnEmptyInputVerifyTheSend() {
    let before = [theirs("Are we still on?"), mine("Yes")]
    #expect(sendVerified(before: before, after: before + [mine(message)], inputValue: "", text: message, tableMidX: tableMid))
    // A reply from the other side right after ours still verifies.
    #expect(sendVerified(before: before, after: before + [mine(message), theirs("Great")], inputValue: "", text: message, tableMidX: tableMid))
    // NFC, trimmed; the two-line text keeps its inner newline.
    let lines = "first line\nsecond line"
    #expect(sendVerified(before: before, after: before + [mine(" \(lines)\n")], inputValue: "", text: lines, tableMidX: tableMid))
    let composed = "정원에서 만나요"
    let decomposed = TranscriptText(text: composed.decomposedStringWithCanonicalMapping, midX: 600)
    #expect(sendVerified(before: before, after: before + [decomposed], inputValue: "", text: composed, tableMidX: tableMid))
    // Only texts are compared, so rows KakaoTalk rebuilt after the send
    // count like any other; a row above the window falling out does not
    // matter when it is not a match.
    #expect(sendVerified(before: before, after: Array(before.dropFirst()) + [mine(message)], inputValue: "", text: message, tableMidX: tableMid))
}

/// The input still holding the text means the press
/// sent nothing, whatever the transcript shows.
@Test func aNonEmptyInputIsUnverifiedEvenWhenTheCountRose() {
    let before = [theirs("Are we still on?"), mine("Yes")]
    let after = before + [mine(message)]
    #expect(!sendVerified(before: before, after: after, inputValue: message, text: message, tableMidX: tableMid))
    #expect(!sendVerified(before: before, after: after, inputValue: " ", text: message, tableMidX: tableMid))
    #expect(!sendVerified(before: before, after: after, inputValue: nil, text: message, tableMidX: tableMid))
}

@Test func aCountThatDidNotRiseIsUnverified() {
    let before = [theirs("Are we still on?"), mine("Yes")]
    #expect(!sendVerified(before: before, after: before, inputValue: "", text: message, tableMidX: tableMid))
    // A repeated text needs a new row: the one already there does not count.
    let sentBefore = before + [mine(message)]
    #expect(!sendVerified(before: sentBefore, after: sentBefore, inputValue: "", text: message, tableMidX: tableMid))
    #expect(sendVerified(before: sentBefore, after: sentBefore + [mine(message)], inputValue: "", text: message, tableMidX: tableMid))
    // The same text on the left side is not ours.
    #expect(!sendVerified(before: before, after: before + [theirs(message)], inputValue: "", text: message, tableMidX: tableMid))
    #expect(!sendVerified(before: [], after: [], inputValue: "", text: message, tableMidX: tableMid))
}

@Test func aNewestRightSideTextThatDiffersIsUnverified() {
    let before = [theirs("Are we still on?"), mine("Yes")]
    #expect(!sendVerified(before: before, after: before + [mine("See you")], inputValue: "", text: message, tableMidX: tableMid))
    // An older matching row loading above is not the newest right-side text.
    #expect(!sendVerified(before: before, after: [mine(message)] + before, inputValue: "", text: message, tableMidX: tableMid))
    #expect(!sendVerified(before: before, after: before + [mine(message), mine("Also")], inputValue: "", text: message, tableMidX: tableMid))
}

// MARK: - send's window

@Test func sendOpensTheRoomOnlyWithNoWindowOfItsTitle() {
    #expect(sendWindowStep(titled: 0, closed: false) == .open)
    #expect(sendWindowStep(titled: 0, closed: true) == .open)
    // One open window is closed first, once.
    #expect(sendWindowStep(titled: 1, closed: false) == .close)
    #expect(sendWindowStep(titled: 1, closed: true) == .refuse("a window with the room's title is still open after it was closed"))
    // Several: refuse, closed or not.
    #expect(sendWindowStep(titled: 2, closed: false) == .refuse("2 windows have the room's title"))
    #expect(sendWindowStep(titled: 3, closed: true) == .refuse("3 windows have the room's title"))
}

@Test func sendWritesOnlyToAWindowItOpenedFromTheRow() {
    #expect(openedWindowRefusal(openedFromRow: true, titled: 1) == nil)
    // Adopted (`existing`, or a window that appeared before any input).
    #expect(openedWindowRefusal(openedFromRow: false, titled: 1) == "the room's window was not opened from its chat-list row")
    #expect(openedWindowRefusal(openedFromRow: true, titled: 2) == "2 windows have the room's title")
    #expect(openedWindowRefusal(openedFromRow: true, titled: 0) != nil)
    // And right before writing, it is still the only one.
    #expect(sendRefusal(.write, sendReady { $0.titledWindows = 2 }, text: message) == "2 windows have the room's title")
    #expect(sendRefusal(.write, sendReady { $0.titledWindows = 0 }, text: message) != nil)
}

// MARK: - long messages

/// A 501-character preview: 500 invented characters and the ellipsis.
let longPreview: String = String(String(repeating: "Workshop plan. ", count: 40).prefix(500)) + "…"

/// Real frames, invented text: a long message's row
/// (profile, time, share, name, bubble image, text area, the button below).
func longRow(preview: String = longPreview) -> [RowItem] {
    [
        RowItem(role: "AXCell", frame: (1032, -6971, 743, 252)),
        RowItem(role: "AXButton", description: "Profile", frame: (1042, -6961, 36, 36)),
        RowItem(role: "AXStaticText", value: "3\n12:50\u{202F}PM", frame: (1702, -6748, 50, 30)),
        RowItem(role: "AXButton", description: "Share", frame: (1717, -6843.5, 31, 31)),
        RowItem(role: "AXStaticText", value: "Minji Han", frame: (1087, -6962, 36, 18)),
        RowItem(role: "AXImage", frame: (1084, -6937, 614, 218)),
        RowItem(role: "AXTextArea", value: preview, frame: (1092, -6929, 601, 176)),
        RowItem(role: "AXButton", frame: (1086, -6753, 613, 35)),
    ]
}

let longHash = sha256Hex(longPreview)

@Test func thePreviewIsKnownByItsHash() {
    #expect(sha256Hex("abc") == "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
    // The hash is of the NFC text, as the relay sends it.
    #expect(sha256Hex("공지".decomposedStringWithCanonicalMapping) == sha256Hex("공지"))
    #expect(longHash.count == 64)
    // The value the relay's own test expects for the same text.
    #expect(sha256Hex("공지 내용…") == "8ae1dbc8d3a4270abc479f3775cdbda00c93e8b1918f550e18e1ac2f584fcbed")
}

@Test func theLongMessageButtonIsTheTarget() {
    #expect(expandTarget(longRow(), previewSHA256: longHash) == .press(textArea: 6, button: 7))
    // The relay hashes NFC; a decomposed value in the tree still matches.
    let korean = "공지 내용…"
    let decomposed = korean.decomposedStringWithCanonicalMapping
    #expect(expandTarget(longRow(preview: decomposed), previewSHA256: sha256Hex(korean)) == .press(textArea: 6, button: 7))
    // Reaction buttons (24 x 24, real frames) below the bubble do not count.
    var reactions = longRow()
    reactions += [
        RowItem(role: "AXButton", frame: (1127.1669921875, -6464, 24, 24)),
        RowItem(role: "AXButton", frame: (1153.1669921875, -6464, 24, 24)),
    ]
    #expect(expandTarget(reactions, previewSHA256: longHash) == .press(textArea: 6, button: 7))
}

@Test func otherRowShapesAreRefused() {
    func refusedTarget(_ items: [RowItem], _ preview: String = longPreview) -> Bool {
        if case .refuse = expandTarget(items, previewSHA256: sha256Hex(preview)) { return true }
        return false
    }
    // A different preview, or none ending with the ellipsis.
    #expect(refusedTarget(longRow(), String(longPreview.dropLast()) + "x…"))
    #expect(refusedTarget(longRow(preview: String(longPreview.dropLast())), String(longPreview.dropLast())))
    // The button titled, described, too short, too tall, narrower, or apart.
    let edits: [(inout RowItem) -> Void] = [
        { $0.title = "Button" },
        { $0.description = "Share" },
        { $0.frame = (1086, -6753, 613, 29) },
        { $0.frame = (1086, -6753, 613, 41) },
        { $0.frame = (1093, -6753, 600, 35) },
        { $0.frame = (1086, -6750, 613, 35) },
    ]
    for edit in edits {
        var row = longRow()
        edit(&row[7])
        #expect(refusedTarget(row))
    }
    // Two buttons of the shape, or two text areas holding the preview.
    #expect(refusedTarget(longRow() + [RowItem(role: "AXButton", frame: (1080, -6754, 620, 36))]))
    #expect(refusedTarget(longRow() + [longRow()[6]]))
    // A link preview whose title ends with the ellipsis (real frames): its
    // untitled buttons are reaction buttons, not below the text area.
    let link = [
        RowItem(role: "AXButton", frame: (1168.333984375, -1945, 24, 24)),
        RowItem(role: "AXButton", title: "Button", frame: (1086, -2238, 212, 291)),
        RowItem(role: "AXTextArea", value: "Spring workshop venue announced…", frame: (1097, -2087, 190, 30)),
        RowItem(role: "AXTextArea", value: "example.org", frame: (1097, -2051, 190, 15)),
        RowItem(role: "AXButton", title: "Button", frame: (1087, -2027, 210, 38)),
    ]
    #expect(refusedTarget(link, "Spring workshop venue announced…"))
}

@Test func expandArgumentsParse() {
    let hash = longHash
    let rows = sha256Hex("rows")
    let args = { (extra: [String]) in ["Sample Room", "--index", "12", "--limit", "30"] + extra }
    let ok = parseExpandArguments(args(["--rows-sha256", rows, "--preview-sha256", hash]))
    #expect(
        ok == .success(ExpandRequest(title: "Sample Room", index: 12, limit: 30, rowsSHA256: rows, previewSHA256: hash)))
    for bad in [
        ["Sample Room", "--index", "12", "--limit", "30"],
        // Both hashes are required.
        args(["--preview-sha256", hash]),
        args(["--rows-sha256", rows]),
        args(["--rows-sha256", "x", "--preview-sha256", hash]),
        ["Sample Room", "--index", "-1", "--limit", "30", "--rows-sha256", rows, "--preview-sha256", hash],
        ["Sample Room", "--index", "1", "--limit", "0", "--rows-sha256", rows, "--preview-sha256", hash],
        ["Sample Room", "--index", "x", "--limit", "30", "--rows-sha256", rows, "--preview-sha256", hash],
        ["--index", "1", "--limit", "30", "--rows-sha256", rows, "--preview-sha256", hash],
        ["A", "B", "--index", "1", "--limit", "30", "--rows-sha256", rows, "--preview-sha256", hash],
        args(["--index", "2", "--rows-sha256", rows, "--preview-sha256", hash]),
        args(["--rows-sha256", rows, "--preview-sha256", hash.uppercased()]),
        args(["--rows-sha256", rows, "--preview-sha256", String(hash.dropLast())]),
        args(["--rows-sha256", rows, "--preview-sha256"]),
        // The text itself is no longer an argument.
        args(["--rows-sha256", rows, "--preview", "abc…"]),
    ] {
        guard case .failure = parseExpandArguments(bad) else {
            Issue.record("accepted \(bad)")
            continue
        }
    }
}

/// The rows fingerprint `read` prints and `expand` checks: the same
/// rows give the same hex; a row added at the end, a text area's value, or
/// the same values split into other rows change it; an unread count or a
/// time (static texts) and a decomposed value do not.
@Test func theRowsFingerprintCountsTextAreasOnly() {
    let other = [RowItem(role: "AXTextArea", value: "See you then."), RowItem(role: "AXStaticText", value: "7:01\u{202F}PM")]
    let rows = [longRow(), other]
    let print = rowsFingerprint(rows)
    #expect(print.count == 64)
    #expect(rowsFingerprint([longRow(), other]) == print)
    #expect(rowsFingerprint(rows + [other]) != print)
    #expect(rowsFingerprint(Array(rows.dropFirst())) != print)
    var unread = longRow()
    unread[2].value = "7:01\u{202F}PM"
    #expect(rowsFingerprint([unread, other]) == print)
    var edited = other
    edited[0].value = "See you soon."
    #expect(rowsFingerprint([longRow(), edited]) != print)
    let decomposed = [[RowItem(role: "AXTextArea", value: "공지".decomposedStringWithCanonicalMapping)]]
    #expect(rowsFingerprint(decomposed) == rowsFingerprint([[RowItem(role: "AXTextArea", value: "공지")]]))
    let a = RowItem(role: "AXTextArea", value: "a")
    let b = RowItem(role: "AXTextArea", value: "b")
    #expect(rowsFingerprint([[a, b], [a]]) != rowsFingerprint([[a], [b, a]]))
    // An unset value and an empty one are the same (the dump omits empty values).
    #expect(rowsFingerprint([[RowItem(role: "AXTextArea")]]) == rowsFingerprint([[RowItem(role: "AXTextArea", value: "")]]))
}

@Test func expandReadsTheReadsRows() {
    #expect(readRowCount(limit: 30) == 60)
    #expect(readRowCount(limit: 40) == 80)
    #expect(readRowCount(limit: 0) == 60)
}

@Test func expandRefusesUnderAnyDialog() {
    let room = WindowSummary(subrole: "AXStandardWindow", title: "Sample Room")
    let main = WindowSummary(subrole: "AXStandardWindow", identifier: "Main Window", title: "KakaoTalk")
    #expect(expandRefusal(titled: [room], roomHasSheet: false, windows: [main, room]) == nil)
    #expect(expandRefusal(titled: [], roomHasSheet: false, windows: [main]) != nil)
    #expect(expandRefusal(titled: [room, room], roomHasSheet: false, windows: [main, room, room]) != nil)
    #expect(expandRefusal(titled: [room], roomHasSheet: true, windows: [main, room]) != nil)
    #expect(expandRefusal(titled: [room], roomHasSheet: nil, windows: [main, room]) != nil)
    #expect(expandRefusal(titled: [room], roomHasSheet: false, windows: nil) != nil)
    // An open long-message dialog, and an untitled AXDialog, refuse too.
    let dialog = WindowSummary(subrole: "AXDialog", title: "Window")
    #expect(expandRefusal(titled: [room], roomHasSheet: false, windows: [main, room, dialog]) != nil)
    let untitled = WindowSummary(subrole: "AXDialog")
    #expect(expandRefusal(titled: [room], roomHasSheet: false, windows: [main, room, untitled]) != nil)
}

@Test func theDialogAndItsTextAreJudgedByShape() {
    #expect(isExpandDialog(WindowSummary(subrole: "AXDialog", title: "Window")))
    #expect(!isExpandDialog(WindowSummary(subrole: "AXDialog", title: "Sample Room")))
    #expect(!isExpandDialog(WindowSummary(subrole: "AXStandardWindow", title: "Window")))
    #expect(!isExpandDialog(nil))
    let full = String(longPreview.dropLast()) + " and the rest of the message."
    #expect(expandedText(preview: longPreview, dialogText: full) == full)
    // A leading newline stays in both.
    #expect(expandedText(preview: "\nabc…", dialogText: "\nabcdef") == "\nabcdef")
    #expect(expandedText(preview: longPreview, dialogText: String(longPreview.dropLast())) == nil)
    #expect(expandedText(preview: longPreview, dialogText: "Another message entirely.") == nil)
    #expect(expandedText(preview: longPreview, dialogText: nil) == nil)
}

/// What a press came to, over (a read after it failed, the dialog
/// seen, then seen gone). Only seen and then gone is certain; every other
/// row may have left a window open and blocks the relay's cycle.
@Test func onlyADialogSeenAndThenGoneIsCertain() {
    let table: [(readFailed: Bool, seen: Bool, gone: Bool, tag: String?)] = [
        (false, true, true, nil),
        (true, true, true, nil),
        (false, true, false, "[DIALOG_LEFT_OPEN]"),
        (true, true, false, "[DIALOG_LEFT_OPEN]"),
        (false, false, false, "[EXPAND_UNCERTAIN]"),
        (true, false, false, "[EXPAND_UNCERTAIN]"),
        // Gone without seen cannot happen (no close press); still uncertain.
        (false, false, true, "[EXPAND_UNCERTAIN]"),
        (true, false, true, "[EXPAND_UNCERTAIN]"),
    ]
    for row in table {
        let outcome = expandOutcome(seen: row.seen, gone: row.gone, readFailed: row.readFailed)
        guard let tag = row.tag else {
            #expect(outcome == nil, "\(row)")
            continue
        }
        #expect(outcome?.hasPrefix(tag) == true, "\(row): \(outcome ?? "nil")")
        #expect(outcome?.contains("(a window read failed)") == row.readFailed, "\(row)")
        #expect(outcome?.contains("TIMEOUT") == false)
    }
}

@Test func photoDownloadChecksTheWholeSnapshotAndOneImageOnly() {
    let image = RowItem(role: "AXImage", frame: (30, 20, 150, 100))
    let avatar = RowItem(role: "AXImage", frame: (10, 10, 48, 48))
    #expect(singlePhotoIndex([avatar, image]) == 1)
    #expect(singlePhotoIndex([image, image]) == nil)
    #expect(singlePhotoIndex([avatar]) == nil)
    #expect(singlePhotoIndex([image, RowItem(role: "AXTextArea", value: "caption")]) == nil)
    #expect(singlePhotoIndex([image, RowItem(role: "AXButton", title: "Save")]) == nil)
    let original = photoFingerprint([["index": 7, "role": "AXImage", "y": 20]])
    #expect(original != nil)
    #expect(original != photoFingerprint([["index": 7, "role": "AXImage", "y": 30]]))
    #expect(original != photoFingerprint([["index": 8, "role": "AXImage", "y": 20]]))
}

private func photoEntries(_ items: [(String, Bool)]) -> [PhotoMenuItem] {
    items.map { PhotoMenuItem($0.0, enabled: $0.1, leaf: true) }
}

private typealias MenuState = PhotoMenuState<String>

private func photoStateRead(_ state: MenuState?) -> Result<MenuState, PhotoCheck> {
    guard let state else { return .failure(.rowRead) }
    return .success(state)
}

@Test func photoStartAcceptsOnlyKakaoTalkOrTheExactFinderIdentifier() {
    let cases: [(PhotoFocus, PhotoStart)] = [
        (.kakao, .proceed),
        (.other("com.apple.finder"), .activate),
        (.other("org.example.editor"), .refuse),
        (.other("com.apple.finder.helper"), .refuse),
        (.other("org.example.com.apple.finder"), .refuse),
        (.other("com.apple.Finder"), .refuse),
        (.other("Finder"), .refuse),
        (.unreadable, .refuse),
    ]
    for (focus, expected) in cases {
        #expect(photoStart(focus) == expected)
        var calls: [String] = []
        let failure = photoForegroundFailure(
            focus, activate: { calls.append("activate") },
            wait: { seconds in
                #expect(seconds == 2)
                calls.append("wait")
                return true
            })
        #expect(calls == (expected == .activate ? ["activate", "wait"] : []))
        #expect(failure == (expected == .refuse ? PhotoCheck.foreground : nil))
    }
}

@Test func photoSystemFocusIsFinalEvenWhenTheBundleIsMissing() {
    let cases: [(pid_t, String?, PhotoStart)] = [
        (1, nil, .proceed),
        (2, "com.apple.finder", .activate),
        (3, "org.example.editor", .refuse),
        (3, nil, .refuse),
    ]
    for (pid, bundle, expected) in cases {
        var reads: [String] = []
        let focus = PhotoFocus.identify(
            kakaoPID: 1,
            focusedPID: { reads.append("focus"); return pid },
            bundleID: { app in
                #expect(app == pid)
                reads.append("bundle")
                return bundle
            },
            finderPID: { _ in reads.append("lookup"); return 2 },
            frontmost: { _ in reads.append("front"); return true as NSNumber })
        #expect(photoStart(focus) == expected)
        #expect(reads == (pid == 1 ? ["focus"] : ["focus", "bundle"]))
    }
}

@Test func photoFallbackRequiresStrictFrontmostValuesInOrder() {
    let yes = true as NSNumber
    let no = false as NSNumber
    func check(
        _ kakao: AnyObject?, _ finder: AnyObject?, running: Bool = true,
        expected: PhotoStart, reads: [String]
    ) {
        var trace: [String] = []
        let focus = PhotoFocus.identify(
            kakaoPID: 1,
            focusedPID: { trace.append("focus"); return nil },
            bundleID: { _ in trace.append("bundle"); return nil },
            finderPID: { identifier in
                #expect(identifier == "com.apple.finder")
                trace.append("lookup")
                return running ? 2 : nil
            },
            frontmost: { pid in
                #expect(pid == 1 || pid == 2)
                trace.append(pid == 1 ? "kakao" : "finder")
                return pid == 1 ? kakao : finder
            })
        #expect(trace == reads)
        var actions: [String] = []
        let failure = photoForegroundFailure(
            focus, activate: { actions.append("activate") },
            wait: { _ in actions.append("wait"); return true })
        #expect(failure == (expected == .refuse ? PhotoCheck.foreground : nil))
        #expect(actions == (expected == .activate ? ["activate", "wait"] : []))
    }
    let kakaoOnly = ["focus", "kakao"]
    let both = kakaoOnly + ["lookup", "finder"]
    check(yes, yes, expected: .proceed, reads: kakaoOnly)
    check(no, yes, expected: .activate, reads: both)
    check(no, no, expected: .refuse, reads: both)
    check(no, yes, running: false, expected: .refuse, reads: kakaoOnly + ["lookup"])
    // NSNumber 0 and 1 can bridge to Bool, but neither is a CFBoolean.
    for invalid: AnyObject? in [nil, 0 as NSNumber, 1 as NSNumber, "true" as NSString] {
        check(invalid, yes, expected: .refuse, reads: kakaoOnly)
        check(no, invalid, expected: .refuse, reads: both)
    }
}

@Test func photoReturnFromFinderTimesOutWithoutTryingAgain() {
    var activations = 0
    var waits: [Double] = []
    let failure = photoForegroundFailure(
        .other("com.apple.finder"), activate: { activations += 1 },
        wait: { waits.append($0); return false })
    #expect(activations == 1)
    #expect(waits == [2])
    #expect(failure == .returnFromFinder)
    let sentence = "[REFUSED] KakaoTalk must be frontmost"
    #expect(failure?.appending(to: sentence) ==
        "[REFUSED] KakaoTalk must be frontmost. Failed check: return from Finder.")
    #expect(PhotoCheck.foreground.appending(to: sentence) ==
        "[REFUSED] KakaoTalk must be frontmost. Failed check: foreground app.")
}

@Test func photoMenuTargetsOnlyTheVerifiedPhotoOrItsDirectCell() {
    let image = RowItem(role: "AXImage", frame: (30, 20, 150, 100))
    let show = ["AXShowMenu"]
    func target(_ imageActions: [String]?, _ parent: String?, _ cellActions: [String]?,
        extra: [RowItem] = []) -> PhotoMenuTarget?
    {
        photoMenuTarget(
            items: [image] + extra, imageActions: imageActions,
            parentRole: parent, parentActions: cellActions)
    }
    #expect(target(show, nil, nil) == .image)
    #expect(target(show, "AXCell", show) == .image)
    #expect(target([], "AXCell", show, extra: [RowItem(role: "AXStaticText")]) == .cell)
    #expect(target(nil, "AXCell", show) == nil)
    #expect(target([], "AXCell", []) == nil)
    #expect(target([], "AXGroup", show) == nil)
    #expect(target([], "AXCell", show, extra: [image]) == nil)
    #expect(target([], "AXCell", show, extra: [RowItem(role: "AXTextArea")]) == nil)
}

@Test func photoMenuRoomProofRequiresThePinnedMainWindowAndAnUnambiguousFocusRead() {
    let room = "room" as NSString
    let other = "other" as NSString
    let cases: [([String: AnyObject]?, Bool)] = [
        (["AXMainWindow": room], true),  // Strict read returned no value for focus.
        (["AXMainWindow": room, "AXFocusedWindow": room], true),
        (["AXMainWindow": room, "AXFocusedWindow": other], false),
        (["AXMainWindow": room, "AXFocusedWindow": NSNull()], false),
        (["AXMainWindow": other, "AXFocusedWindow": room], false),
        (["AXMainWindow": other], false),
        (["AXFocusedWindow": room], false),
        (["AXMainWindow": NSNull()], false),
        (nil, false),  // Either window read failed.
    ]
    for (attributes, allowed) in cases {
        let matches = photoMenuRoomMatches(
            room: "room", menuOpen: true, isKey: {
                Issue.record("The open menu requires a strict read of both window links")
                return true
            }, read: { attributes }, decode: { $0 as? String })
        #expect(matches == allowed)
    }
}

@Test func photoMenuRequestStillNeedsTheFocusedRoomBeforeOpening() {
    for key in [nil, "other", "room"] as [String?] {
        let matches = photoMenuRoomMatches(
            room: "room", menuOpen: false, isKey: { key == "room" }, read: {
                Issue.record("A main window cannot authorize the initial menu request")
                return ["AXMainWindow": "room" as NSString]
            }, decode: { $0 as? String })
        #expect(matches == (key == "room"))
    }
}

@Test func photoDownloadWithNoFocusedWindowWhileTheMenuIsOpen() throws {
    let clear = try #require(MenuState(menus: [], popups: []))
    let open = try #require(MenuState(menus: ["menu"], popups: [2]))
    for staysOpen in [false, true] {
        var state = clear
        var inputs: [String] = []
        var proofs = 0
        func safe(menuOpen: Bool) -> Bool {
            let verified = photoMenuRoomMatches(
                room: "room", menuOpen: menuOpen, isKey: { state.clear }, read: {
                    proofs += 1
                    return ["AXMainWindow": "room" as NSString]
                }, decode: { $0 as? String })
            return photoInputFailure(
                sameRoom: true, dialogFree: true, focused: verified, front: true, menuOpen: menuOpen) == nil
        }
        try #require(safe(menuOpen: false))
        var opened: MenuState?
        let result = usePhotoMenu(
            show: {
                inputs.append("AXShowMenu")
                state = open
                opened = try? openedPhotoMenu(read: { .success(state) }, until: { $0() }).get()
                return opened == open ? nil : .opening
            },
            items: { photoEntries([("Download", true)]) },
            press: { index in
                guard index == 0, state == opened, safe(menuOpen: true) else { return .notPressed(.mainRoom) }
                inputs.append("Download")
                if !staysOpen { state = clear }
                return .succeeded
            },
            closeAndVerify: {
                guard let opened else { return .closure }
                return closePhotoMenu(
                    opened: opened, read: { .success(state) }, escapeFailure: { safe(menuOpen: true) ? nil : .mainRoom },
                    escape: { inputs.append("Escape"); state = clear }, until: { _, done in done() })
            })
        #expect(result == .downloaded)
        #expect(state.clear)
        #expect(inputs == (staysOpen ? ["AXShowMenu", "Download", "Escape"] : ["AXShowMenu", "Download"]))
        #expect(proofs == (staysOpen ? 2 : 1))
    }
}

@Test func photoMenuUsesOnlyOnScreenPopupIdentifiersForThisProcess() {
    func window(_ owner: Int, _ layer: Int, _ number: Int) -> [String: Any] {
        [kCGWindowOwnerPID as String: owner, kCGWindowLayer as String: layer,
         kCGWindowNumber as String: number]
    }
    let room = window(7, 0, 1)
    let popup = window(7, 101, 2)
    let other = window(8, 101, 3)
    #expect(photoPopupNumbers([room, other], pid: 7) == [])
    #expect(photoPopupNumbers([room, other, popup], pid: 7) == [2])
    #expect(photoPopupNumbers(nil, pid: 7) == nil)
    #expect(photoPopupNumbers([], pid: 7) == nil)
    #expect(photoPopupNumbers([room, [:]], pid: 7) == nil)
    var incomplete = popup
    incomplete.removeValue(forKey: kCGWindowNumber as String)
    #expect(photoPopupNumbers([room, incomplete], pid: 7) == nil)
    let existing = MenuState(menus: [], popups: photoPopupNumbers([room, popup], pid: 7))
    #expect(existing?.clear == false)
    #expect(!photoMenuDefinitelyAbsent(actionUnsupported: true, state: existing))
    #expect(MenuState(menus: ["menu"], popups: [2, 3])?.ambiguous == true)
    #expect(MenuState(menus: ["menu", "other"], popups: [2])?.ambiguous == true)
    #expect(MenuState(menus: ["menu"], popups: nil) == nil)
    #expect(MenuState(menus: nil, popups: []) == nil)
}

@Test func photoMenuFindsTheMenuBelowTheCellEvenWithApplicationFocus() {
    let tree: [String: (String, [String])] = [
        "row": ("AXRow", ["cell"]), "cell": ("AXCell", ["image", "time", "menu"]),
        "image": ("AXImage", []), "time": ("AXStaticText", []), "menu": ("AXMenu", []),
    ]
    for focus in [nil, "menu"] as [String?] {
        #expect(photoMenus(row: "row", focusedMenu: focus, read: { tree[$0] }) == .success(["menu"]))
    }
    let two = try? photoMenus(row: "row", focusedMenu: "other", read: { tree[$0] }).get()
    #expect(MenuState(menus: two, popups: [1])?.ambiguous == true)
    let missing = photoMenus(row: "row", focusedMenu: "menu", read: { $0 == "time" ? nil : tree[$0] })
    #expect(missing == .failure(.rowRead))
    var plain = tree
    plain["cell"] = ("AXCell", ["image", "time"])
    #expect(photoMenus(row: "row", focusedMenu: "menu", read: { plain[$0] }) == .success(["menu"]))
}

@Test func photoMenuFocusRequiresReadableParentAndDirectMembership() {
    let tree: [String: (String, [String])] = [
        "row": ("AXRow", ["cell"]), "cell": ("AXCell", ["image", "menu"]),
        "image": ("AXImage", []), "menu": ("AXMenu", ["entry"]),
        "entry": ("AXMenuItem", ["nested"]),
    ]
    func menus(_ item: String?, _ parent: String?) -> Result<[String], PhotoCheck> {
        photoMenus(row: "row", focusedMenu: parent, focusedItem: item) { tree[$0] }
    }
    #expect(menus("entry", "parent") == .success(["menu"]))
    #expect(menus("unrelated", "other") == .success(["menu", "other"]))
    #expect(menus("nested", "parent") == .success(["menu", "parent"]))
    #expect(menus("entry", nil) == .failure(.focusedParent))
    #expect(menus(nil, nil) == .success(["menu"]))
    // A reverse link to the same handle cannot compensate for a missing child.
    let missing = try? menus("unrelated", "menu").get()
    #expect(MenuState(menus: missing, popups: [1])?.ambiguous == true)
}

@Test func photoPressUsesOnlyTheFreshDirectChildEvenWithADifferentParent() throws {
    // The two representations of an item compare equal but are distinct objects.
    final class Item: Equatable {
        let id: Int
        init(_ id: Int) { self.id = id }
        static func == (lhs: Item, rhs: Item) -> Bool { lhs.id == rhs.id }
    }
    let row = Item(1), menu = Item(2), parent = Item(3), entry = Item(4), fresh = Item(4)
    let menus = try photoMenus(row: row, focusedMenu: parent, focusedItem: entry) { node in
        if node == row { return ("AXRow", [menu]) }
        if node == menu { return ("AXMenu", [entry]) }
        return nil
    }.get()
    let opened = try #require(PhotoMenuState(menus: menus, popups: [1]))
    let list = photoEntries([("Download", true)])
    var pressed: [Item] = []
    let result = usePhotoMenu(
        show: { nil }, items: { list },
        press: { index in
            let target = photoPressTarget(
                index: index, opened: opened, current: .success(opened), listed: ([entry], list),
                reread: { $0 == menu ? ([fresh], list) : nil }, inputFailure: nil, popups: [1])
            switch target {
            case .failure(let check): return .notPressed(check)
            case .success(let button): pressed.append(button); return .succeeded
            }
        }, closeAndVerify: { nil })
    #expect(result == .downloaded)
    #expect(pressed.count == 1)
    #expect(pressed.first === fresh)
}

@Test func photoPressRejectsAnyChangeAndStopsAtTheFirstFailedCheck() throws {
    let open = try #require(MenuState(menus: ["menu"], popups: [1]))
    let other = try #require(MenuState(menus: ["other"], popups: [1]))
    let moved = try #require(MenuState(menus: ["menu"], popups: [2]))
    let entries = photoEntries([("Download", true), ("Other", true)])
    let buttons = ["target", "sibling"]
    let listed: PhotoEntries<String> = (buttons, entries)
    func check(
        _ expected: PhotoCheck, state: Result<MenuState, PhotoCheck>, fresh: PhotoEntries<String>?,
        room: PhotoCheck? = nil, popup: Set<Int>? = [1], reads: [String]
    ) {
        var attempts: [String] = []
        var observations: [String] = []
        func proof() -> PhotoCheck? { observations.append("room"); return room }
        func popups() -> Set<Int>? { observations.append("popup"); return popup }
        let result = usePhotoMenu(
            show: { attempts.append("show"); return nil }, items: { entries },
            press: { index in
                let target = photoPressTarget(
                    index: index, opened: open, current: state, listed: listed,
                    reread: { observations.append($0); return fresh }, inputFailure: proof(), popups: popups())
                switch target {
                case .failure(let check): return .notPressed(check)
                case .success(let button): attempts.append(button); return .succeeded
                }
            }, closeAndVerify: { attempts.append("cleanup"); return nil })
        #expect(result == .refused(expected))
        #expect(attempts == ["show", "cleanup"])
        #expect(observations == reads)
    }
    check(.rowRead, state: .failure(.rowRead), fresh: nil, reads: [])
    check(.menuChanged, state: .success(other), fresh: nil, reads: [])
    check(.popupChanged, state: .success(moved), fresh: nil, reads: [])
    check(.itemsReread, state: .success(open), fresh: nil, reads: ["menu"])
    let altered = [
        photoEntries([("Changed", true), ("Other", true)]),
        photoEntries([("Download", false), ("Other", true)]),
        [PhotoMenuItem("Download", enabled: true, leaf: false), entries[1]],
        [entries[0]],
    ]
    for items in altered {
        check(.itemsChanged, state: .success(open), fresh: (Array(buttons.prefix(items.count)), items),
            room: .dialog, popup: nil, reads: ["menu"])
    }
    for changed in [["replacement", "sibling"], ["target", "different"], ["sibling", "target"]] {
        check(.elementsChanged, state: .success(open), fresh: (changed, entries), reads: ["menu"])
    }
    check(.mainRoom, state: .success(open), fresh: listed, room: .mainRoom, popup: nil, reads: ["menu", "room"])
    for popup: Set<Int>? in [nil, [], [2], [1, 2]] {
        check(.pressPopup, state: .success(open), fresh: listed, popup: popup, reads: ["menu", "room", "popup"])
    }
}

@Test func photoFailureNamesStayFixedAndPreserveTheFirstFailureDuringCleanup() throws {
    let prefix = "[REFUSED] could not verify the active photo menu and Download item. Menu closed without pressing."
    let names = PhotoCheck.allCases.map(\.rawValue)
    #expect(Set(names).count == names.count)
    for check in PhotoCheck.allCases {
        #expect(PhotoMenuResult.refused(check).error == prefix + " Failed check: " + check.rawValue + ".")
    }
    var calls: [String] = []
    let refused = usePhotoMenu(
        show: { calls.append("show"); return .show },
        items: { calls.append("items"); return nil },
        press: { _ in calls.append("press"); return .failed },
        closeAndVerify: { calls.append("cleanup"); return .popupRead })
    #expect(calls == ["show", "cleanup"])
    #expect(refused.error ==
        "[PHOTO_UNKNOWN] cannot confirm menu closure. Inspect the room before continuing. Failed check: show menu. Closure check: popup list read.")
    let absent = usePhotoMenu(
        show: { nil }, items: { photoEntries([("Synthetic label", true)]) },
        press: { _ in .failed }, closeAndVerify: { nil })
    #expect(absent.error == PhotoMenuResult.noDownload.error)
    let both = try #require(MenuState(menus: ["menu"], popups: [1]))
    for failure in [PhotoCheck.escapeEvent, .mainRoom, .escapePopup] {
        let reason = closePhotoMenu(
            opened: both, read: { .success(both) }, escapeFailure: { failure },
            escape: { Issue.record("unexpected Escape") }, until: { _, done in done() })
        #expect(reason == failure)
    }
}

@Test func photoMenuSearchStopsAtTheMenuAndDoesNotRequireAnImageAfterDownload() {
    for child in ["unreadable", "submenu"] {
        var tree: [String: (String, [String])] = [
            "row": ("AXRow", ["cell"]), "cell": ("AXCell", ["image", "menu"]),
            "image": ("AXImage", []), "menu": ("AXMenu", ["heading"]),
            "heading": ("AXMenuItem", [child]), "submenu": ("AXMenu", []),
        ]
        var seen: [String] = []
        func search(_ requireImage: Bool) -> Result<[String], PhotoCheck> {
            photoMenus(
                row: "row", focusedMenu: nil, requiredImage: requireImage ? "image" : nil,
                parentCell: requireImage ? "cell" : nil
            ) { node in
                seen.append(node)
                return tree[node]
            }
        }
        #expect(search(true) == .success(["menu"]))
        #expect(seen == ["row", "cell", "image", "menu"])
        tree["cell"] = ("AXCell", [])
        #expect(search(true) == .failure(.image))
        #expect(search(false) == .success([]))
        tree["row"] = ("AXRow", ["cell", "image"])
        #expect(search(true) == .failure(.ownership))
        tree.removeValue(forKey: "cell")
        #expect(search(false) == .failure(.rowRead))
    }
}

@Test func photoMenuAllowsUntitledHeadingsAndSeparatorsButRefusesMalformedFields() {
    let role = "AXMenuItem" as NSString
    let separator = PhotoMenuItem(attributes: ["AXRole": role], leaf: true)
    let heading = PhotoMenuItem(attributes: ["AXRole": role, "AXEnabled": true as NSNumber], leaf: false)
    #expect(separator == PhotoMenuItem("", enabled: false, leaf: true))
    #expect(heading == PhotoMenuItem("", enabled: true, leaf: false))
    let missing = PhotoMenuItem(attributes: ["AXRole": role, "AXTitle": "Download" as NSString], leaf: true)
    #expect(missing?.enabled == false)
    #expect(PhotoMenuItem(attributes: ["AXRole": role, "AXTitle": NSNull()], leaf: true) == nil)
    #expect(PhotoMenuItem(attributes: ["AXRole": role, "AXEnabled": "yes" as NSString], leaf: true) == nil)
}

@Test func photoMenuWaitsThroughARefreshButNeverUsesStaleProofForEscape() throws {
    let both = try #require(MenuState(menus: ["menu"], popups: [1]))
    let clear = try #require(MenuState(menus: [], popups: []))
    let changed = try #require(MenuState(menus: ["menu"], popups: [2]))
    let extra = try #require(MenuState(menus: ["menu", "extra"], popups: [1]))
    func check(_ states: [MenuState?], keys: Int, closed: Bool) {
        var reads = states.makeIterator()
        var sent = 0
        let result = closePhotoMenu(
            opened: both, read: { photoStateRead(reads.next() ?? nil) }, escapeFailure: { nil },
            escape: { sent += 1 }, until: { _, done in done() || done() })
        #expect((result == nil) == closed)
        #expect(sent == keys)
    }
    check([nil, clear], keys: 0, closed: true)
    check([both, both, both, nil, clear], keys: 1, closed: true)
    check([both, nil, both], keys: 0, closed: false)
    check([nil, nil, both], keys: 0, closed: false)
    check([both, both, nil, clear], keys: 0, closed: false)
    check([changed, clear], keys: 0, closed: false)
    check([extra, clear], keys: 0, closed: false)
    check([both, both, both, changed, clear], keys: 1, closed: false)
}

@Test func photoMenuOpenNeedsOneStablePair() throws {
    let clear = try #require(MenuState(menus: [], popups: []))
    let tree = try #require(MenuState(menus: ["menu"], popups: []))
    let popup = try #require(MenuState(menus: [], popups: [1]))
    let both = try #require(MenuState(menus: ["menu"], popups: [1]))
    func opening(_ states: [MenuState?]) -> Result<MenuState, PhotoCheck> {
        var reads = states.makeIterator()
        return openedPhotoMenu(read: { photoStateRead(reads.next() ?? nil) }, until: { done in
            states.contains { _ in done() }
        })
    }
    func open(_ states: [MenuState?]) -> MenuState? { try? opening(states).get() }
    #expect(opening([nil, nil]) == .failure(.rowRead))
    #expect(opening([popup]) == .failure(.opening))
    #expect(opening([tree, clear, both]) == .failure(.menuChanged))
    #expect(opening([popup, clear, both]) == .failure(.popupChanged))
    #expect(opening([MenuState(menus: ["one", "two"], popups: [1])]) == .failure(.ambiguous))
    #expect(open([clear, tree, both]) == both)
    #expect(open([clear, popup, both]) == both)
    #expect(open([popup, MenuState(menus: ["menu"], popups: [2])]) == nil)
    #expect(open([tree, MenuState(menus: ["other"], popups: [1])]) == nil)
    #expect(open([tree, nil, both]) == both)
    #expect(open([nil, both]) == both)
    #expect(open([nil, nil]) == nil)
    #expect(open([MenuState(menus: ["one", "two"], popups: [1]), both]) == nil)
    #expect(open([popup, nil, MenuState(menus: ["menu"], popups: [2]), both]) == nil)
    #expect(open([tree]) == nil)
    #expect(open([popup]) == nil)
}

@Test func photoMenuClosureNeedsBothViewsAndGuardsTheOnlyEscape() throws {
    let clear = try #require(MenuState(menus: [], popups: []))
    let tree = try #require(MenuState(menus: ["menu"], popups: []))
    let popup = try #require(MenuState(menus: [], popups: [1]))
    let both = try #require(MenuState(menus: ["menu"], popups: [1]))
    // One poll per wait, with a separate fresh observation before Escape.
    func check(_ states: [MenuState?], allowed: Bool = true, keys: Int, closed: Bool) {
        var reads = states.makeIterator()
        var sent = 0
        let result = closePhotoMenu(
            opened: both, read: { photoStateRead(reads.next() ?? nil) }, escapeFailure: { allowed ? nil : .mainRoom },
            escape: { sent += 1 }, until: { _, done in done() })
        #expect((result == nil) == closed)
        #expect(sent == keys)
    }
    check([clear], keys: 0, closed: true)
    check([both, clear], keys: 0, closed: true)
    check([both, both, clear], keys: 1, closed: true)
    check([both, popup, clear], keys: 1, closed: true)
    check([tree, tree], keys: 0, closed: false)
    check([both, tree], keys: 0, closed: false)
    check([both, nil], keys: 0, closed: false)
    check([both, MenuState(menus: ["other"], popups: [1])], keys: 0, closed: false)
    check([both, MenuState(menus: ["menu"], popups: [2])], keys: 0, closed: false)
    for stale in [nil, both, tree, popup] as [MenuState?] {
        check([both, both, stale], keys: 1, closed: false)
    }
    for (missing, expected) in [PhotoCheck.title, .dialog, .mainRoom, .foreground].enumerated() {
        let checkFailure = photoInputFailure(
            sameRoom: missing != 0, dialogFree: missing != 1, focused: missing != 2, front: missing != 3,
            menuOpen: true)
        #expect(checkFailure == expected)
        check([both, both], allowed: checkFailure == nil, keys: 0, closed: false)
    }
}

@Test func photoMenuSeparatorsAndHeadingsAreHarmlessAndMissingDownloadIsDistinct() throws {
    let heading = PhotoMenuItem("", enabled: true, leaf: false)
    let separator = PhotoMenuItem("", enabled: false, leaf: true)
    let download = PhotoMenuItem("Download", enabled: true, leaf: true)
    let submenu = PhotoMenuItem("Download", enabled: true, leaf: false)
    let cases: [([PhotoMenuItem]?, PhotoMenuResult)] = [
        ([heading, separator, download], .downloaded), ([heading, separator], .noDownload),
        ([heading, separator, submenu], .refused(.submenu)), ([submenu, download], .refused(.duplicate)),
        (nil, .refused(.itemsRead)), ([], .refused(.empty)),
        ([PhotoMenuItem("Download", enabled: false, leaf: false)], .refused(.disabled)),
    ]
    let opened = try #require(MenuState(menus: ["menu"], popups: [1]))
    for (entries, expected) in cases {
        for closes in [false, true] {
            var shows = 0
            var presses: [Int] = []
            var keys = 0
            let result = usePhotoMenu(
                show: { shows += 1; return nil }, items: { entries },
                press: { presses.append($0); return .succeeded },
                closeAndVerify: {
                    closePhotoMenu(
                        opened: opened,
                        read: { photoStateRead(keys == 1 && closes ? MenuState(menus: [], popups: []) : opened) },
                        escapeFailure: { nil }, escape: { keys += 1 }, until: { _, done in done() })
                })
            #expect(shows == 1)
            #expect(presses == (expected == .downloaded ? [2] : []))
            #expect(keys == 1)
            #expect(result == (closes ? expected : .stuck(first: expected.failedCheck, closure: .popupRemains)))
        }
    }
    #expect(PhotoMenuResult.noDownload.error ==
        "[REFUSED] photo menu has no Download item. Menu closed without pressing. Failed check: Download missing.")
    #expect(PhotoMenuResult.refused(.elementsChanged).error ==
        "[REFUSED] could not verify the active photo menu and Download item. Menu closed without pressing. Failed check: menu elements changed.")
    #expect(PhotoMenuResult.uncertain.error ==
        "[PHOTO_UNKNOWN] verify the download before collecting again. Failed check: Download press.")
    #expect(PhotoMenuResult.stuck(first: nil, closure: .popupRemains).error ==
        "[PHOTO_UNKNOWN] cannot confirm menu closure. Inspect the room before continuing. Failed check: popup still on screen.")
}

@Test func photoMenuRefusesAnyAmbiguousDownloadAndAlwaysRunsCleanup() {
    let menus: [([(String, Bool)]?, PhotoMenuResult)] = [
        (nil, .refused(.itemsRead)), ([], .refused(.empty)), ([("Delete", true)], .noDownload),
        ([("Download", false)], .refused(.disabled)), ([("Download…", true)], .noDownload),
        ([("Download", true), ("Download", false)], .refused(.duplicate)), ([("download", true)], .noDownload),
    ]
    for (menu, expected) in menus {
        var open = false
        var presses = 0
        let result = usePhotoMenu(
            show: { open = true; return nil }, items: { menu.map(photoEntries) },
            press: { _ in presses += 1; return .succeeded },
            closeAndVerify: { open = false; return nil })
        #expect(result.error?.hasPrefix("[REFUSED]") == true)
        #expect(result == expected)
        #expect(!open)
        #expect(presses == 0)
    }
}

@Test func onlyUnsupportedShowWithAVerifiedEmptyMenuCanSkip() {
    for unsupported in [false, true] {
        for count in [nil, 0, 1] as [Int?] {
            var presses = 0
            let result = usePhotoMenu(
                show: { .show }, items: { photoEntries([("Download", true)]) },
                press: { _ in presses += 1; return .succeeded },
                closeAndVerify: {
                    let state = MenuState(menus: count.map { Array(repeating: "menu", count: $0) }, popups: [])
                    return photoMenuDefinitelyAbsent(actionUnsupported: unsupported, state: state) ? nil : .closure
                })
            #expect(presses == 0)
            if unsupported && count == 0 {
                #expect(result == .refused(.show))
            } else {
                #expect(result == .stuck(first: .show, closure: .closure))
            }
        }
    }
}

@Test func photoMenuPressAndClosureFailuresNeverTriggerAnotherPress() {
    for showOK in [true, false] {
        let actions: [(PhotoPress, PhotoMenuResult)] = [
            (.notPressed(.itemsChanged), .refused(.itemsChanged)), (.failed, .uncertain), (.succeeded, .downloaded),
        ]
        for (action, outcome) in actions {
            for closureConfirmed in [true, false] {
                var open = false
                var attempts: [Int] = []
                var cleanups = 0
                let result = usePhotoMenu(
                    show: { open = true; return showOK ? nil : .show },
                    items: { photoEntries([("Delete", true), ("Download", true), ("Forward", true)]) },
                    press: { index in
                        if action != .notPressed(.itemsChanged) { attempts.append(index) }
                        return action
                    },
                    closeAndVerify: { cleanups += 1; open = false; return closureConfirmed ? nil : .closure })
                #expect(!open)
                #expect(cleanups == 1)
                #expect(attempts == (showOK && action != .notPressed(.itemsChanged) ? [1] : []))
                let expected: PhotoMenuResult = showOK ? outcome : .refused(.show)
                if !closureConfirmed { #expect(result == .stuck(first: expected.failedCheck, closure: .closure)) }
                else { #expect(result == expected) }
            }
        }
    }
}

// MARK: - window titles that differ from the chat list

@Test func aWindowTitleFitsTheListTitleItCanBelongTo() {
    let title = "Alpha Kim, Beta Lee"
    for shown in ["Beta Lee", "Alpha Kim", "Alpha  Kim, Beta Lee "] {
        #expect(windowTitleFits(shown, title: title), "\(shown)")
    }
    #expect(!windowTitleFits(nil, title: title), "a title that could not be read")
    for shown in ["", " ", "Beta", "Lee", "Kim, Beta", "Gamma Park", "Alpha Kim, Beta Lee, Gamma Park"] {
        #expect(!windowTitleFits(shown, title: title), "\(shown)")
    }
    #expect(!windowTitleFits("Beta Lee", title: "Beta"))
}

@Test func aTitleThatIsPartOfAnotherRowsTitleIsNotAdoptedByWindowTitle() {
    let rows: [RowRead] = [.title("Alpha Kim, Beta Lee"), .title("Beta Lee"), .untitled]
    #expect(titleIsPart(rows, title: "Beta Lee"))
    #expect(!titleIsPart(rows, title: "Alpha Kim, Beta Lee"))
    #expect(!titleIsPart([.title("Beta Lee"), .title("Beta Lee Alumni")], title: "Beta Lee"))
    #expect(planOpen(rows: rows, title: "Beta Lee", windowPresent: true) == .listSelect(row: 1))
    #expect(
        planOpen(rows: [.title("Gamma Park"), .title("Beta Lee")], title: "Beta Lee", windowPresent: true)
            == .existing)
}

@Test func theReturnDecidesWhichWindowIsTheRooms() {
    func window(_ title: String?, chat: Bool = true, new: Bool = false, key: Bool = false) -> WindowAfterReturn {
        WindowAfterReturn(title: title, isChat: chat, isNew: new, isKey: key)
    }
    let title = "Alpha Kim, Beta Lee"
    let main = window("KakaoTalk", chat: false, key: true)
    let other = window("Beta Lee")
    // Another room's window with the fitting title was there and stays behind.
    #expect(windowAfterReturn([main, other], title: title) == .nothingYet)
    #expect(windowAfterReturn([main, other, window("Beta Lee", new: true)], title: title) == .window(2))
    // A failed title read is not an empty title: a new window, or the main
    // window still key after the Return, is not the room's on that evidence.
    #expect(windowAfterReturn([main, other, window(nil, new: true)], title: title) == .nothingYet)
    #expect(windowAfterReturn([window(nil, key: true), other], title: title) == .nothingYet)
    // Already open: the Return brought it forward.
    let mainBehind = window("KakaoTalk", chat: false)
    #expect(windowAfterReturn([mainBehind, other, window("Beta Lee", key: true)], title: title) == .window(2))
    // A dialog or panel is never the room.
    #expect(windowAfterReturn([mainBehind, window(nil, chat: false, new: true, key: true)], title: title) == .nothingYet)
    for windows in [
        [main, window("Gamma Park", new: true)],
        [mainBehind, window("Gamma Park", key: true)],
        [main, other, window("", new: true)],
        [mainBehind, window(" ", key: true)],
        [main, window("Beta Lee", new: true), window("Beta Lee", new: true)],
    ] {
        guard case .refuse = windowAfterReturn(windows, title: title) else {
            Issue.record("accepted \(windows)")
            continue
        }
    }
}

@Test func aRoomRenamedWhileOpeningIsNamedInTheRefusal() {
    #expect(renamedRefusal(title: "Old Name, Sam", rowTitle: "New Name, Sam")?.contains("'New Name, Sam'") == true)
    #expect(renamedRefusal(title: "Room", rowTitle: "Room") == nil)
    #expect(renamedRefusal(title: "Room", rowTitle: nil) == nil)
    #expect(renamedRefusal(title: "Room", rowTitle: "") == nil)
    // The new title is a part of the old one, so the window fits both.
    #expect(windowTitleFits("Sam", title: "Old Name, Sam"))
    #expect(renamedRefusal(title: "Old Name, Sam", rowTitle: "Sam", windowTitle: "Sam")?.contains("'Sam'") == true)
    #expect(renamedRefusal(title: "Old Name, Sam", rowTitle: "Old Name, Sam", windowTitle: "Sam") == nil)
    #expect(renamedRefusal(title: "Old Name, Sam", rowTitle: "Another Room", windowTitle: "Sam") == nil)
}

@Test func aWindowNumberNeedsOneWindowWithTheFrame() {
    let frame = CGRect(x: 100, y: 80, width: 760, height: 900)
    let near = frame.offsetBy(dx: 0.5, dy: -0.5)
    let away = frame.offsetBy(dx: 22, dy: 22)
    #expect(windowNumber([(7, near), (8, away)], frame: frame, known: [7]) == 7)
    #expect(windowNumber([(8, away)], frame: frame, known: []) == nil)
    #expect(windowNumber([(7, near), (9, frame)], frame: frame, known: [7]) == 9)
    #expect(windowNumber([(7, near), (9, frame)], frame: frame, known: [7, 9]) == nil)
    #expect(windowNumber([(7, near), (9, frame)], frame: frame, known: []) == nil)
}

@Test func expandTakesAnOptionalWindowNumber() {
    let hex = String(repeating: "a", count: 64)
    let base = ["Room", "--index", "1", "--limit", "30", "--rows-sha256", hex, "--preview-sha256", hex]
    func number(_ arguments: [String]) -> Int?? {
        guard case .success(let request) = parseExpandArguments(arguments) else { return nil }
        return .some(request.window)
    }
    #expect(number(base) == .some(nil))
    #expect(number(base + ["--window", "42"]) == .some(42))
    #expect(number(base + ["--window", "x"]) == nil)
    #expect(number(base + ["--window"]) == nil)
}

// MARK: - Room-kind labels in chat-list titles (#91)

/// A row as KakaoTalk 26.11 exposes it: the value and the shown text.
private func labelledRead(_ value: String, shown: String) -> RowRead {
    let labelled = valueHasLabel(value, characters: shown.utf16.count)
    return .title(normalizedTitle(labelled ? titleWithoutLabel(value, shown: shown) : value))
}

@Test func aRoomKindLabelIsNotPartOfTheTitle() {
    #expect(labelledRead("Team Chat, Garden Club", shown: "Garden Club") == .title("Garden Club"))
    #expect(labelledRead("Open Chat, Alpha, Beta", shown: "Alpha, Beta") == .title("Alpha, Beta"))
    // The wording plays no part, and an emoji counts in UTF-16 units.
    #expect(labelledRead("팀 채팅, 정원 모임 🌱", shown: "정원 모임 🌱") == .title("정원 모임 🌱"))
}

@Test func aRealTitleThatStartsLikeALabelStaysWhole() {
    let title = "Team Chat, Garden Club"
    #expect(!valueHasLabel(title, characters: title.utf16.count))
    #expect(labelledRead(title, shown: title) == .title(title))
    #expect(
        planOpen(rows: [labelledRead(title, shown: title)], title: "Garden Club", windowPresent: false)
            == .searchMiss)
}

@Test func anUnprovenLabelStaysInTheTitle() {
    let value = "Team Chat, Garden Club"
    #expect(!valueHasLabel(value, characters: nil))
    #expect(!valueHasLabel(value, characters: 0))
    #expect(titleWithoutLabel(value, shown: nil) == value)
    #expect(titleWithoutLabel(value, shown: "") == value)
    #expect(titleWithoutLabel(value, shown: "Club") == value)
    #expect(titleWithoutLabel(value, shown: "Garden") == value)
    // Digits alone read as a count: the relay would find no title in them.
    #expect(titleWithoutLabel("Team Chat, 2026", shown: "2026") == "Team Chat, 2026")
}

@Test func aPlainAndALabelledRowWithOneTitleNeedTheKind() {
    let rows = [
        labelledRead("Garden Club", shown: "Garden Club"),
        labelledRead("Team Chat, Garden Club", shown: "Garden Club"),
    ]
    guard case .ambiguous = planOpen(rows: rows, title: "Garden Club", windowPresent: false) else {
        Issue.record("two rows with one title must refuse")
        return
    }
    #expect(
        planOpen(
            rows: rows, rowKinds: [.direct, .group], title: "Garden Club", kind: .group, windowPresent: false)
            == .listSelect(row: 1))
    #expect(titleIsShared(rows, title: "Garden Club"))
}

@Test func aLabelIsNotATitlePart() {
    let rows = [labelledRead("Team Chat, Garden Club", shown: "Garden Club")]
    #expect(!titleIsPart(rows, title: "Garden Club"))
    #expect(!titleIsPart(rows, title: "Team Chat"))
    #expect(planOpen(rows: rows, title: "Garden Club", windowPresent: true) == .existing)
}
