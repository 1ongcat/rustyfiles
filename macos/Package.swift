// swift-tools-version: 6.0
// The macOS app. Build it with `macos/build.sh`, which first builds the Rust core
// (crates/rf-mac) and generates its Swift bindings into Sources/.

import Foundation
import PackageDescription

let repoRoot = URL(fileURLWithPath: #filePath).deletingLastPathComponent().deletingLastPathComponent().path
// The Rust core: this Mac's own build, or the one for both Apple silicon and Intel that
// build.sh makes for a release (RF_UNIVERSAL=1).
let rustLib = ProcessInfo.processInfo.environment["RF_RUST_LIB"] ?? "\(repoRoot)/target/mac/release/librf_mac.a"

let package = Package(
    name: "RustyFiles",
    platforms: [.macOS("26.0")],
    targets: [
        // The C header UniFFI generates for the Rust core (copied in by build.sh).
        .target(name: "rf_macFFI", path: "Sources/rf_macFFI"),
        .executableTarget(
            name: "RustyFiles",
            dependencies: ["rf_macFFI"],
            path: "Sources/RustyFiles",
            linkerSettings: [
                // The static library by full path, so the linker never picks the .dylib next to it.
                .unsafeFlags([rustLib]),
                .linkedFramework("Accelerate"),
                .linkedFramework("AppIntents"),
                .linkedFramework("AppKit"),
                .linkedFramework("AVFoundation"),
                .linkedFramework("ColorSync"),
                .linkedFramework("CoreGraphics"),
                .linkedFramework("ImageIO"),
                .linkedFramework("Network"),
                .linkedFramework("Quartz"),
                .linkedFramework("Vision"),
                .linkedFramework("CoreWLAN"),
                .linkedFramework("CFNetwork"),
                .linkedFramework("CoreFoundation"),
                .linkedFramework("CoreServices"),
                .linkedFramework("CoreSpotlight"),
                .linkedFramework("DiskArbitration"),
                .linkedFramework("IOKit"),
                .linkedFramework("LatentSemanticMapping"),
                .linkedFramework("LocalAuthentication"),
                .linkedFramework("NaturalLanguage"),
                .linkedFramework("Security"),
                .linkedFramework("SystemConfiguration"),
                .linkedLibrary("AppleArchive"),
                .linkedLibrary("IOReport"),
                .linkedLibrary("bsm"),
                .linkedLibrary("compression"),
                .linkedLibrary("iconv"),
                .linkedLibrary("sqlite3"),
            ]
        ),
    ],
    swiftLanguageModes: [.v5]
)
