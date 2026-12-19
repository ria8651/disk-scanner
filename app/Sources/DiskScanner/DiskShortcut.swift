import Foundation

struct DiskShortcut {
    let name: String
    let path: String
    let icon: String

    static func mounted() -> [DiskShortcut] {
        let keys: Set<URLResourceKey> = [
            .volumeLocalizedNameKey, .volumeIsLocalKey, .volumeIsInternalKey,
        ]
        let volumes = FileManager.default.mountedVolumeURLs(
            includingResourceValuesForKeys: Array(keys), options: .skipHiddenVolumes
        ) ?? []
        var startupName = "Startup disk"
        var others: [DiskShortcut] = []
        for url in volumes {
            guard let values = try? url.resourceValues(forKeys: keys) else { continue }
            if url.path == "/" {
                startupName = values.volumeLocalizedName ?? startupName
            } else if values.volumeIsLocal == true {
                others.append(DiskShortcut(
                    name: values.volumeLocalizedName ?? url.lastPathComponent,
                    path: url.path,
                    icon: values.volumeIsInternal == true ? "internaldrive" : "externaldrive"
                ))
            }
        }
        let startup = DiskShortcut(
            name: others.isEmpty ? "Whole disk" : startupName, path: "/", icon: "internaldrive"
        )
        return [startup] + others.sorted { $0.name.localizedStandardCompare($1.name) == .orderedAscending }
    }
}
