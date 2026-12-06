import AppKit
import Foundation

/// A captured cursor shape ready to send in a `cur` message (PROTOCOL.md §4).
public struct HostCursor: Equatable {
    public let id: Int
    public let width: Int
    public let height: Int
    public let hotX: Int
    public let hotY: Int
    public let png: Data

    public init(id: Int, width: Int, height: Int, hotX: Int, hotY: Int, png: Data) {
        self.id = id
        self.width = width
        self.height = height
        self.hotX = hotX
        self.hotY = hotY
        self.png = png
    }

    public func message(full: Bool) -> [String: Any] {
        if !full || id == 0 {
            return ["t": "cur", "id": id]
        }
        return [
            "t": "cur",
            "id": id,
            "w": width,
            "h": height,
            "hx": hotX,
            "hy": hotY,
            "png": png.base64EncodedString(),
        ]
    }
}

/// Polls `NSCursor.currentSystem` at 20 Hz on the main queue ONLY while at least one viewer is
/// connected (0 Hz idle). Fingerprints hotspot + point size + smallest bitmap rep so unchanged
/// polls cost microseconds, and caches shapes by fingerprint to avoid re-encoding PNGs.
public final class CursorWatcher {
    public var onChange: ((HostCursor) -> Void)?
    public private(set) var current: HostCursor?

    private var timer: DispatchSourceTimer?
    private var lastHash: Int?
    private var nextID = 1
    private var cache: [Int: HostCursor] = [:]

    public init() {}

    deinit {
        stop()
    }

    public func start() {
        DispatchQueue.main.async { [weak self] in
            guard let self, self.timer == nil else { return }
            let t = DispatchSource.makeTimerSource(queue: .main)
            t.schedule(deadline: .now(), repeating: .milliseconds(50), leeway: .milliseconds(10))
            t.setEventHandler { [weak self] in self?.poll() }
            t.resume()
            self.timer = t
        }
    }

    public func stop() {
        if Thread.isMainThread {
            timer?.cancel()
            timer = nil
            lastHash = nil
        } else {
            DispatchQueue.main.async { [weak self] in
                self?.timer?.cancel()
                self?.timer = nil
                self?.lastHash = nil
            }
        }
    }

    /// Generates a deterministic 24×24 arrow cursor PNG for synthetic / headless CI hosts.
    public static func defaultSyntheticCursor() -> HostCursor {
        let w = 24, h = 24
        guard let ctx = CGContext(data: nil, width: w, height: h, bitsPerComponent: 8, bytesPerRow: 0,
                                  space: CGColorSpace(name: CGColorSpace.sRGB)!,
                                  bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue) else {
            return HostCursor(id: 1, width: 1, height: 1, hotX: 0, hotY: 0, png: Data())
        }
        ctx.translateBy(x: 0, y: CGFloat(h))
        ctx.scaleBy(x: 1, y: -1)
        let path = CGMutablePath()
        path.addLines(between: [
            CGPoint(x: 1, y: 1), CGPoint(x: 1, y: 18), CGPoint(x: 5.5, y: 14),
            CGPoint(x: 9, y: 21), CGPoint(x: 12, y: 20), CGPoint(x: 8.5, y: 13), CGPoint(x: 14, y: 13),
        ])
        path.closeSubpath()
        ctx.addPath(path)
        ctx.setFillColor(CGColor(srgbRed: 1, green: 1, blue: 1, alpha: 1))
        ctx.fillPath()
        ctx.addPath(path)
        ctx.setStrokeColor(CGColor(srgbRed: 0, green: 0, blue: 0, alpha: 1))
        ctx.setLineWidth(1.2)
        ctx.strokePath()
        guard let cg = ctx.makeImage(),
              let png = NSBitmapImageRep(cgImage: cg).representation(using: .png, properties: [:]) else {
            return HostCursor(id: 1, width: w, height: h, hotX: 1, hotY: 1, png: Data())
        }
        return HostCursor(id: 1, width: w, height: h, hotX: 1, hotY: 1, png: png)
    }

    private func poll() {
        guard let cursor = NSCursor.currentSystem else { return }
        let image = cursor.image
        let hash = Self.fingerprint(of: image, hotspot: cursor.hotSpot)
        guard hash != lastHash else { return }

        if let cached = cache[hash] {
            lastHash = hash
            current = cached
            onChange?(cached)
            return
        }

        let wanted = image.size.width * 2
        guard let rep = image.representations.min(by: {
            abs(CGFloat($0.pixelsWide) - wanted) < abs(CGFloat($1.pixelsWide) - wanted)
        }), let png = Self.png(of: rep) else { return }

        let pw = max(1, rep.pixelsWide)
        let ph = max(1, rep.pixelsHigh)
        let sx = image.size.width > 0 ? CGFloat(pw) / image.size.width : 1
        let sy = image.size.height > 0 ? CGFloat(ph) / image.size.height : 1
        let hx = max(0, min(pw - 1, Int((cursor.hotSpot.x * sx).rounded())))
        let hy = max(0, min(ph - 1, Int((cursor.hotSpot.y * sy).rounded())))

        let id = nextID
        nextID += 1
        let item = HostCursor(id: id, width: pw, height: ph, hotX: hx, hotY: hy, png: png)
        if cache.count >= 128 { cache.removeAll(keepingCapacity: true) }
        cache[hash] = item
        lastHash = hash
        current = item
        onChange?(item)
    }

    private static func fingerprint(of image: NSImage, hotspot: NSPoint) -> Int {
        var hasher = Hasher()
        hasher.combine(hotspot.x)
        hasher.combine(hotspot.y)
        hasher.combine(image.size.width)
        hasher.combine(image.size.height)
        let bitmaps = image.representations.compactMap { $0 as? NSBitmapImageRep }
        if let small = bitmaps.min(by: { $0.pixelsWide < $1.pixelsWide }), let bytes = small.bitmapData {
            hasher.combine(bytes: UnsafeRawBufferPointer(start: bytes, count: small.bytesPerRow * small.pixelsHigh))
        } else if let tiff = image.tiffRepresentation {
            hasher.combine(tiff)
        }
        return hasher.finalize()
    }

    private static func png(of rep: NSImageRep) -> Data? {
        if let bitmap = rep as? NSBitmapImageRep {
            return bitmap.representation(using: .png, properties: [:])
        }
        guard let cg = rep.cgImage(forProposedRect: nil, context: nil, hints: nil) else { return nil }
        return NSBitmapImageRep(cgImage: cg).representation(using: .png, properties: [:])
    }
}
