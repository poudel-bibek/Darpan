import Foundation

/// Pure ordering helpers for the Mac app's "Your computers" list (drag-to-reorder + persistence).
public enum ComputerOrder {
    /// Key used in `UserDefaults` for the persisted origin order.
    public static let defaultsKey = "computerOrder"

    /// Drops empty strings and duplicates while preserving first-seen order.
    public static func normalize(_ origins: [String]) -> [String] {
        var seen: Set<String> = []
        var out: [String] = []
        out.reserveCapacity(origins.count)
        for origin in origins where !origin.isEmpty && seen.insert(origin).inserted {
            out.append(origin)
        }
        return out
    }

    /// Orders `items` according to `order`, placing ranked origins first in stored order and
    /// appending newly discovered / unranked items afterward in their original relative order.
    public static func apply<T>(_ items: [T], id: (T) -> String, order: [String]) -> [T] {
        let normalized = normalize(order)
        guard !normalized.isEmpty, items.count > 1 else { return items }
        var rank: [String: Int] = [:]
        rank.reserveCapacity(normalized.count)
        for (i, origin) in normalized.enumerated() { rank[origin] = i }
        return items.enumerated().sorted { a, b in
            let ra = rank[id(a.element)]
            let rb = rank[id(b.element)]
            switch (ra, rb) {
            case (let x?, let y?): return x < y
            case (_?, nil): return true
            case (nil, _?): return false
            case (nil, nil): return a.offset < b.offset
            }
        }.map(\.element)
    }

    /// Moves `source` to `target`'s slot within `visible` and returns the updated persisted order.
    /// Any currently offline/hidden origins in `stored` keep their relative slots so they return
    /// in place when they come back online.
    public static func move(_ source: String, to target: String, visible: [String], stored: [String]) -> [String] {
        var reordered = normalize(visible)
        let base = normalize(stored)
        guard let from = reordered.firstIndex(of: source),
              let to = reordered.firstIndex(of: target),
              from != to else {
            return base
        }
        let item = reordered.remove(at: from)
        reordered.insert(item, at: to)

        let visibleSet = Set(reordered)
        var combined = base
        for origin in reordered where !combined.contains(origin) {
            combined.append(origin)
        }
        var nextIdx = 0
        for i in combined.indices where visibleSet.contains(combined[i]) {
            combined[i] = reordered[nextIdx]
            nextIdx += 1
        }
        return combined
    }

    /// Moves `origin` by `delta` (`-1` up, `+1` down) within `visible`.
    public static func step(_ origin: String, by delta: Int, visible: [String], stored: [String]) -> [String] {
        let vis = normalize(visible)
        guard delta != 0, let idx = vis.firstIndex(of: origin) else { return normalize(stored) }
        let targetIdx = idx + delta
        guard vis.indices.contains(targetIdx) else { return normalize(stored) }
        return move(origin, to: vis[targetIdx], visible: vis, stored: stored)
    }

    /// Removes a forgotten computer from the stored order.
    public static func remove(_ origin: String, from stored: [String]) -> [String] {
        normalize(stored).filter { $0 != origin }
    }

    /// Reads the stored order from a UserDefaults-style dictionary.
    public static func load(from plist: [String: Any]) -> [String] {
        normalize((plist[defaultsKey] as? [String]) ?? [])
    }
}
