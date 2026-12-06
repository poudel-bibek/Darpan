// swift-tools-version:5.9
// Darpan for Mac — native viewer and host for the Darpan remote desktop (PROTOCOL.md).
// Apple frameworks, plus libtailscale (BSD-3) for the built-in tailnet connection and HTTPS Serve.
// Build everything with `bash build.sh`; `swift build` needs `bash tailscale/build-libtailscale.sh` first.
import PackageDescription

let libtailscale = Context.packageDirectory + "/.build/libtailscale"

let tailscaleLinker: [LinkerSetting] = [
    .unsafeFlags(["-L", libtailscale]),
    .linkedFramework("CoreFoundation"), .linkedFramework("Security"),
    .linkedFramework("SystemConfiguration"), .linkedFramework("IOKit"),
    .linkedLibrary("resolv"),
]

let package = Package(
    name: "Darpan",
    platforms: [.macOS(.v14)],
    products: [
        .library(name: "DarpanHost", targets: ["DarpanHost"]),
        .executable(name: "Darpan", targets: ["Darpan"]),
        .executable(name: "DarpanHostApp", targets: ["DarpanHostApp"]),
        .executable(name: "SelfTest", targets: ["SelfTest"]),
    ],
    targets: [
        // Protocol, auth, H.264 plumbing, key map: no UI, exercised by SelfTest.
        .target(name: "DarpanCore", path: "Sources/DarpanCore"),
        // tsnet as a C library, built by tailscale/build-libtailscale.sh.
        .systemLibrary(name: "CTailscale", path: "Sources/CTailscale"),
        // macOS system libz for RFC 1952 gzip pre-compression of embedded web client assets.
        .systemLibrary(name: "CZlib", path: "Sources/CZlib"),
        // Native macOS host engine (ScreenCaptureKit, VideoToolbox, AudioToolbox, CGEvent, /fs/*, Tailscale Serve).
        .target(
            name: "DarpanHost",
            dependencies: ["DarpanCore", "CTailscale", "CZlib"],
            path: "Sources/DarpanHost",
            linkerSettings: [
                .linkedFramework("AppKit"),
                .linkedFramework("AVFoundation"),
                .linkedFramework("AudioToolbox"),
                .linkedFramework("CoreGraphics"),
                .linkedFramework("CoreMedia"),
                .linkedFramework("CoreVideo"),
                .linkedFramework("IOKit"),
                .linkedFramework("Network"),
                .linkedFramework("ScreenCaptureKit"),
                .linkedFramework("Security"),
                .linkedFramework("ServiceManagement"),
                .linkedFramework("VideoToolbox"),
                .linkedLibrary("z"),
            ]),
        .executableTarget(
            name: "Darpan",
            dependencies: ["DarpanCore", "DarpanHost", "CTailscale"],
            path: "Sources/Darpan",
            linkerSettings: tailscaleLinker),
        .executableTarget(
            name: "DarpanHostApp",
            dependencies: ["DarpanCore", "DarpanHost", "CTailscale"],
            path: "Sources/DarpanHostApp",
            linkerSettings: tailscaleLinker),
        .executableTarget(
            name: "SelfTest",
            dependencies: ["DarpanCore", "DarpanHost"],
            path: "Sources/SelfTest",
            linkerSettings: tailscaleLinker),
        // A stand-in for the Linux host on this Mac, for testing the app end to end.
        .executableTarget(name: "FakeHost", dependencies: ["DarpanCore"], path: "tools/FakeHost"),
    ]
)
