// swift-tools-version:5.9
// agent-kakao-driver: the executable is the AX shell (Sources/agent-kakao-driver);
// DriverCore holds the pure decisions it takes before any input, so
// `swift test` can cover them without KakaoTalk.
import PackageDescription

let package = Package(
    name: "agent-kakao-driver",
    platforms: [.macOS(.v13)],
    products: [.executable(name: "agent-kakao-driver", targets: ["agent-kakao-driver"])],
    targets: [
        .target(name: "DriverCore"),
        .executableTarget(name: "agent-kakao-driver", dependencies: ["DriverCore"]),
        .testTarget(name: "DriverCoreTests", dependencies: ["DriverCore"]),
    ]
)
