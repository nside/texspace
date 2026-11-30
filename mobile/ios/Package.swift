// swift-tools-version: 5.9
import PackageDescription

let package = Package(
    name: "Texspace",
    platforms: [
        .iOS(.v15),
        .macOS(.v13),
    ],
    products: [
        .library(name: "Texspace", targets: ["Texspace"]),
    ],
    targets: [
        .target(
            name: "CTexspace",
            path: "Sources/CTexspace",
            publicHeadersPath: "include"
        ),
        .target(
            name: "Texspace",
            dependencies: ["CTexspace"],
            path: "Sources/Texspace",
            linkerSettings: [
                // Link libtexspace_ffi.a (or TexspaceFFI.xcframework) + system SQLite/Foundation deps.
                .linkedLibrary("z"),
            ]
        ),
    ]
)
