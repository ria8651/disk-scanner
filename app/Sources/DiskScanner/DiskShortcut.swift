import Foundation

struct DiskShortcut {
    let name: String
    let path: String
    let icon: String

    struct Volume {
        let name: String
        let path: String
        let type: String?
        let isLocal: Bool
        let isInternal: Bool
    }

    static func mounted() -> [DiskShortcut] {
        let keys: Set<URLResourceKey> = [
            .volumeLocalizedNameKey, .volumeIsLocalKey, .volumeIsInternalKey, .volumeTypeNameKey,
        ]
        let volumes = FileManager.default.mountedVolumeURLs(
            includingResourceValuesForKeys: Array(keys), options: .skipHiddenVolumes
        ) ?? []
        return shortcuts(for: volumes.compactMap { url in
            guard let values = try? url.resourceValues(forKeys: keys) else { return nil }
            return Volume(
                name: values.volumeLocalizedName ?? (url.path == "/" ? "Startup disk" : url.lastPathComponent),
                path: url.path,
                type: values.volumeTypeName,
                isLocal: values.volumeIsLocal == true,
                isInternal: values.volumeIsInternal == true
            )
        })
    }

    static func shortcuts(for volumes: [Volume]) -> [DiskShortcut] {
        let startupName = volumes.first { $0.path == "/" }?.name ?? "Startup disk"
        // The scanner needs APFS private-size metadata to distinguish exclusive
        // bytes from those pinned by snapshots.
        let others = volumes.filter {
            $0.path != "/" && $0.isLocal && $0.type == "apfs"
        }.map {
            DiskShortcut(name: $0.name, path: $0.path, icon: $0.isInternal ? "internaldrive" : "externaldrive")
        }
        let startup = DiskShortcut(
            name: others.isEmpty ? "Whole disk" : startupName, path: "/", icon: "internaldrive"
        )
        return [startup] + others.sorted { $0.name.localizedStandardCompare($1.name) == .orderedAscending }
    }
}
