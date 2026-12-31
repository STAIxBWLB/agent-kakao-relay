// swift-tools-version:5.9
// agent-kakao-driver: the executable is the AX shell (Sources/agent-kakao-driver);
// DriverCore holds the pure decisions it takes before any input, so
// `swift test` can cover them without KakaoTalk. ReaderCore is the same for the
// read-only helper of docs/reader-protocol.md, which has no executable yet.
import PackageDescription

let package = Package(
    name: "agent-kakao-driver",
    platforms: [.macOS(.v13)],
    products: [.executable(name: "agent-kakao-driver", targets: ["agent-kakao-driver"])],
    targets: [
        .target(name: "DriverCore"),
        .executableTarget(name: "agent-kakao-driver", dependencies: ["DriverCore"]),
        .target(name: "ReaderCore", dependencies: ["DriverCore"]),
        .testTarget(name: "DriverCoreTests", dependencies: ["DriverCore"]),
        .testTarget(name: "ReaderCoreTests", dependencies: ["ReaderCore"]),
    ]
)
