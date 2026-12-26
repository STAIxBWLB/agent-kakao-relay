// swift-tools-version:5.9
// maru-kakao-driver: the executable is the AX shell (Sources/maru-kakao-driver);
// DriverCore holds the pure decisions it takes before any input, so
// `swift test` can cover them without KakaoTalk.
import PackageDescription

let package = Package(
    name: "maru-kakao-driver",
    platforms: [.macOS(.v13)],
    products: [.executable(name: "maru-kakao-driver", targets: ["maru-kakao-driver"])],
    targets: [
        .target(name: "DriverCore"),
        .executableTarget(name: "maru-kakao-driver", dependencies: ["DriverCore"]),
        .testTarget(name: "DriverCoreTests", dependencies: ["DriverCore"]),
    ]
)
