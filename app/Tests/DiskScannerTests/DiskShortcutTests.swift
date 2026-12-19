import Testing
@testable import DiskScanner

struct DiskShortcutTests {
    private let startup = DiskShortcut.Volume(
        name: "Macintosh HD", path: "/", type: "apfs", isLocal: true, isInternal: true
    )

    @Test func unsupportedAndRemoteVolumesKeepWholeDiskFallback() {
        let volumes: [DiskShortcut.Volume] = [
            startup,
            .init(name: "USB", path: "/Volumes/USB", type: "msdos", isLocal: true, isInternal: false),
            .init(name: "NAS", path: "/Volumes/NAS", type: "apfs", isLocal: false, isInternal: false),
            .init(name: "Unknown", path: "/Volumes/Unknown", type: nil, isLocal: true, isInternal: false),
        ]
        let disks = DiskShortcut.shortcuts(for: volumes)
        #expect(disks.map(\.name) == ["Whole disk"])
        #expect(disks.map(\.path) == ["/"])
    }

    @Test func startupFirstThenLocalAPFSVolumesByName() {
        let disks = DiskShortcut.shortcuts(for: [
            .init(name: "Dev", path: "/Volumes/Dev", type: "apfs", isLocal: true, isInternal: false),
            startup,
            .init(name: "Apps", path: "/Volumes/Apps", type: "apfs", isLocal: true, isInternal: true),
        ])
        #expect(disks.map(\.name) == ["Macintosh HD", "Apps", "Dev"])
        #expect(disks.map(\.path) == ["/", "/Volumes/Apps", "/Volumes/Dev"])
        #expect(disks.map(\.icon) == ["internaldrive", "internaldrive", "externaldrive"])
    }
}
