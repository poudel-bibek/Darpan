import CoreGraphics
import DarpanCore
import Foundation

/// Snapshot of an active macOS display (points and backing pixels).
public struct DisplaySnapshot: Equatable {
    public let id: CGDirectDisplayID
    public let name: String
    public let boundsPoints: CGRect
    public let pixelWidth: Int
    public let pixelHeight: Int
    public let primary: Bool

    public var pointWidth: Int { max(1, Int(boundsPoints.width.rounded())) }
    public var pointHeight: Int { max(1, Int(boundsPoints.height.rounded())) }

    public var monitorInfo: MonitorInfo {
        MonitorInfo(
            name: name,
            x: Int(boundsPoints.origin.x.rounded()),
            y: Int(boundsPoints.origin.y.rounded()),
            w: pixelWidth,
            h: pixelHeight,
            primary: primary)
    }

    public init(id: CGDirectDisplayID, name: String, boundsPoints: CGRect,
                pixelWidth: Int, pixelHeight: Int, primary: Bool) {
        self.id = id
        self.name = name
        self.boundsPoints = boundsPoints
        self.pixelWidth = pixelWidth
        self.pixelHeight = pixelHeight
        self.primary = primary
    }
}

/// Enumerates macOS displays and usable desktop modes, and switches resolutions safely with
/// `.forAppOnly` so macOS automatically reverts any mode change if the host exits or crashes.
public final class DisplayManager {
    private let lock = NSLock()
    private var nativeModes: [CGDirectDisplayID: CGDisplayMode] = [:]

    public init() {}

    public func activeDisplays() -> [DisplaySnapshot] {
        var count: UInt32 = 0
        guard CGGetActiveDisplayList(0, nil, &count) == .success, count > 0 else { return [] }
        var ids = [CGDirectDisplayID](repeating: 0, count: Int(count))
        guard CGGetActiveDisplayList(count, &ids, &count) == .success else { return [] }

        var result: [DisplaySnapshot] = []
        for (idx, id) in ids.prefix(Int(count)).enumerated() {
            let bounds = CGDisplayBounds(id)
            let mode = CGDisplayCopyDisplayMode(id)
            let pw = mode?.pixelWidth ?? max(2, Int(bounds.width.rounded()))
            let ph = mode?.pixelHeight ?? max(2, Int(bounds.height.rounded()))
            let isMain = CGDisplayIsMain(id) != 0
            let name = isMain ? "Display 1" : "Display \(idx + 1)"
            result.append(DisplaySnapshot(id: id, name: name, boundsPoints: bounds,
                                          pixelWidth: max(2, pw & ~1), pixelHeight: max(2, ph & ~1), primary: isMain))
        }
        var seen = Set<String>()
        return result.enumerated().map { idx, d in
            let unique = seen.insert(d.name).inserted ? d.name : "Display \(idx + 1)-\(d.id)"
            seen.insert(unique)
            return DisplaySnapshot(id: d.id, name: unique, boundsPoints: d.boundsPoints,
                                   pixelWidth: d.pixelWidth, pixelHeight: d.pixelHeight, primary: d.primary)
        }
    }

    public func display(named name: String?) -> DisplaySnapshot? {
        let all = activeDisplays()
        if let name, let found = all.first(where: { $0.name == name }) { return found }
        return all.first(where: \.primary) ?? all.first
    }

    /// Usable desktop modes for `displayID`, preferring HiDPI (`2×`) over `1×` at identical pixel size
    /// and accepting `refreshRate == 0` (ProMotion / Apple Silicon internal displays).
    public func usableModes(for displayID: CGDirectDisplayID) -> [(mode: DisplayMode, cgMode: CGDisplayMode)] {
        let opts: [CFString: Any] = [kCGDisplayShowDuplicateLowResolutionModes: kCFBooleanTrue as Any]
        guard let raw = CGDisplayCopyAllDisplayModes(displayID, opts as CFDictionary) as? [CGDisplayMode] else { return [] }

        var bestByPixels: [DisplayMode: CGDisplayMode] = [:]
        for m in raw where m.isUsableForDesktopGUI() {
            let pw = m.pixelWidth & ~1
            let ph = m.pixelHeight & ~1
            guard pw >= 640, ph >= 480, pw <= 4096, ph <= 4096 else { continue }
            let key = DisplayMode(pw, ph)
            if let existing = bestByPixels[key] {
                let newHiDPI = m.pixelWidth > m.width
                let oldHiDPI = existing.pixelWidth > existing.width
                if newHiDPI && !oldHiDPI {
                    bestByPixels[key] = m
                } else if newHiDPI == oldHiDPI {
                    let newHz = m.refreshRate == 0 ? 60.0 : m.refreshRate
                    let oldHz = existing.refreshRate == 0 ? 60.0 : existing.refreshRate
                    if newHz > oldHz { bestByPixels[key] = m }
                }
            } else {
                bestByPixels[key] = m
            }
        }
        return bestByPixels
            .map { (mode: $0.key, cgMode: $0.value) }
            .sorted { a, b in
                let areaA = a.mode.w * a.mode.h
                let areaB = b.mode.w * b.mode.h
                return areaA != areaB ? areaA > areaB : a.mode.w > b.mode.w
            }
    }

    /// Applies `(width, height)` on `displayID` using `.forAppOnly` so macOS reverts automatically on exit.
    /// Mutates `nativeModes` ONLY after `CGCompleteDisplayConfiguration` succeeds.
    @discardableResult
    public func setMode(displayID: CGDirectDisplayID, width: Int, height: Int) -> Bool {
        let candidates = usableModes(for: displayID)
        guard let target = candidates.first(where: { $0.mode.w == width && $0.mode.h == height })?.cgMode else {
            return false
        }
        let priorMode = CGDisplayCopyDisplayMode(displayID)

        var cfg: CGDisplayConfigRef?
        guard CGBeginDisplayConfiguration(&cfg) == .success, let cfg else { return false }
        guard CGConfigureDisplayWithDisplayMode(cfg, displayID, target, nil) == .success else {
            CGCancelDisplayConfiguration(cfg)
            return false
        }
        guard CGCompleteDisplayConfiguration(cfg, .forAppOnly) == .success else {
            return false
        }
        lock.lock()
        if nativeModes[displayID] == nil, let priorMode {
            nativeModes[displayID] = priorMode
        }
        lock.unlock()
        return true
    }

    @discardableResult
    public func restoreNative(displayID: CGDirectDisplayID) -> Bool {
        lock.lock()
        let orig = nativeModes[displayID]
        lock.unlock()
        guard let orig else { return true }
        var cfg: CGDisplayConfigRef?
        guard CGBeginDisplayConfiguration(&cfg) == .success, let cfg else { return false }
        guard CGConfigureDisplayWithDisplayMode(cfg, displayID, orig, nil) == .success else {
            CGCancelDisplayConfiguration(cfg)
            return false
        }
        guard CGCompleteDisplayConfiguration(cfg, .forAppOnly) == .success else {
            return false
        }
        lock.lock()
        nativeModes.removeValue(forKey: displayID)
        lock.unlock()
        return true
    }

    public func restoreAll() {
        lock.lock()
        let saved = nativeModes
        lock.unlock()
        guard !saved.isEmpty else { return }
        var cfg: CGDisplayConfigRef?
        guard CGBeginDisplayConfiguration(&cfg) == .success, let cfg else { return }
        for (id, mode) in saved {
            _ = CGConfigureDisplayWithDisplayMode(cfg, id, mode, nil)
        }
        if CGCompleteDisplayConfiguration(cfg, .forAppOnly) == .success {
            lock.lock()
            for id in saved.keys { nativeModes.removeValue(forKey: id) }
            lock.unlock()
        }
    }

    public func isChanged(displayID: CGDirectDisplayID) -> Bool {
        lock.lock(); defer { lock.unlock() }
        return nativeModes[displayID] != nil
    }

    public func nativeSize(for display: DisplaySnapshot) -> DisplayMode {
        lock.lock()
        let orig = nativeModes[display.id]
        lock.unlock()
        if let orig {
            return DisplayMode(orig.pixelWidth & ~1, orig.pixelHeight & ~1)
        }
        return DisplayMode(display.pixelWidth, display.pixelHeight)
    }

    /// Builds the `PROTOCOL.md §8` `modes` payload (deliberately omitting `fit_scales`).
    public func modesPayload(selected: DisplaySnapshot, all: [DisplaySnapshot]) -> [String: Any] {
        let cur = DisplayMode(selected.pixelWidth, selected.pixelHeight)
        let nat = nativeSize(for: selected)
        var list = usableModes(for: selected.id).map { [$0.mode.w, $0.mode.h] }
        if !list.contains(where: { $0 == [cur.w, cur.h] }) {
            list.insert([cur.w, cur.h], at: 0)
        }
        let monitors: [[String: Any]] = all.map { d in
            [
                "name": d.name,
                "x": Int(d.boundsPoints.origin.x.rounded()),
                "y": Int(d.boundsPoints.origin.y.rounded()),
                "w": d.pixelWidth,
                "h": d.pixelHeight,
                "primary": d.primary,
            ]
        }
        return [
            "t": "modes",
            "output": selected.name,
            "current": [cur.w, cur.h],
            "native": [nat.w, nat.h],
            "modes": list,
            "changed": isChanged(displayID: selected.id),
            "monitors": monitors,
            "monitor": selected.name,
        ]
    }
}
