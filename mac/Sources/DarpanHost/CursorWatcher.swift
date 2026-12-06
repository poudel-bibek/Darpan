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
/// connected (0 Hz idle). Scales cursor image and hotspot into the active stream's pixel space
/// (`PROTOCOL.md §4`) and caches shapes by fingerprint to avoid re-encoding PNGs.
public final class CursorWatcher {
    public var onChange: ((HostCursor) -> Void)?
    public private(set) var current: HostCursor?

    private let stateLock = NSLock()
    private var running = false
    private var timer: DispatchSourceTimer?
    private var streamScale: CGFloat = 2.0

    // Accessed on main queue only.
    private var lastHash: Int?
    private var nextID = 1
    private var cache: [Int: HostCursor] = [:]

    public init() {}

    deinit {
        // Cancel directly without forming `[weak self]` or calling `DispatchQueue.main.sync`.
        stateLock.lock()
        let t = timer
        timer = nil
        running = false
        stateLock.unlock()
        t?.cancel()
    }

    /// Updates stream pixel-to-point ratio (`captureWidth / displayPointsWidth`) so cursor pixels
    /// and hotspot match `PROTOCOL.md §4` on both 1× and Retina displays.
    public func setStreamScale(_ scale: CGFloat) {
        let clamped = max(0.5, min(4.0, scale))
        stateLock.lock()
        let changed = abs(clamped - streamScale) > 0.01
        streamScale = clamped
        stateLock.unlock()
        if changed {
            DispatchQueue.main.async { [weak self] in
                self?.cache.removeAll(keepingCapacity: true)
                self?.lastHash = nil
            }
        }
    }

    public func start() {
        stateLock.lock()
        running = true
        stateLock.unlock()

        DispatchQueue.main.async { [weak self] in
            guard let self else { return }
            self.stateLock.lock()
            guard self.running, self.timer == nil else {
                self.stateLock.unlock()
                return
            }
            let t = DispatchSource.makeTimerSource(queue: .main)
            t.schedule(deadline: .now(), repeating: .milliseconds(50), leeway: .milliseconds(10))
            t.setEventHandler { [weak self] in self?.poll() }
            self.timer = t
            self.stateLock.unlock()
            t.resume()
        }
    }

    public func stop() {
        stateLock.lock()
        running = false
        let t = timer
        timer = nil
        stateLock.unlock()
        t?.cancel()

        if Thread.isMainThread {
            lastHash = nil
        } else {
            DispatchQueue.main.async { [weak self] in
                guard let self else { return }
                self.stateLock.lock()
                let stillStopped = !self.running
                self.stateLock.unlock()
                if stillStopped { self.lastHash = nil }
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
        stateLock.lock()
        let isRunning = running
        let scale = streamScale
        stateLock.unlock()
        guard isRunning, let cursor = NSCursor.currentSystem else { return }

        let image = cursor.image
        guard image.size.width > 0, image.size.height > 0 else { return }
        let hash = Self.fingerprint(of: image, hotspot: cursor.hotSpot, scale: scale)
        guard hash != lastHash else { return }

        if let cached = cache[hash] {
            lastHash = hash
            current = cached
            onChange?(cached)
            return
        }

        let targetW = max(1, Int((image.size.width * scale).rounded()))
        let targetH = max(1, Int((image.size.height * scale).rounded()))
        guard let png = Self.renderPNG(image: image, width: targetW, height: targetH) else { return }

        let hx = max(0, min(targetW - 1, Int((cursor.hotSpot.x * scale).rounded())))
        let hy = max(0, min(targetH - 1, Int((cursor.hotSpot.y * scale).rounded())))

        let id = nextID
        nextID += 1
        let item = HostCursor(id: id, width: targetW, height: targetH, hotX: hx, hotY: hy, png: png)
        if cache.count >= 128 { cache.removeAll(keepingCapacity: true) }
        cache[hash] = item
        lastHash = hash
        current = item
        onChange?(item)
    }

    private static func fingerprint(of image: NSImage, hotspot: NSPoint, scale: CGFloat) -> Int {
        var hasher = Hasher()
        hasher.combine(Int((scale * 100).rounded()))
        hasher.combine(hotspot.x)
        hasher.combine(hotspot.y)
        hasher.combine(image.size.width)
        hasher.combine(image.size.height)
        let bitmaps = image.representations.compactMap { $0 as? NSBitmapImageRep }
            .filter { $0.pixelsWide > 0 && $0.pixelsHigh > 0 }
        if let small = bitmaps.min(by: { $0.pixelsWide < $1.pixelsWide }), let bytes = small.bitmapData {
            hasher.combine(bytes: UnsafeRawBufferPointer(start: bytes, count: small.bytesPerRow * small.pixelsHigh))
        } else if let tiff = image.tiffRepresentation {
            hasher.combine(tiff)
        }
        return hasher.finalize()
    }

    private static func renderPNG(image: NSImage, width: Int, height: Int) -> Data? {
        // Fast path: if a bitmap representation already matches the stream pixel dimensions, encode directly.
        let validReps = image.representations.filter { $0.pixelsWide > 0 && $0.pixelsHigh > 0 }
        if let exact = validReps.first(where: { $0.pixelsWide == width && $0.pixelsHigh == height }) {
            if let bitmap = exact as? NSBitmapImageRep,
               let png = bitmap.representation(using: .png, properties: [:]) {
                return png
            }
            if let cg = exact.cgImage(forProposedRect: nil, context: nil, hints: nil),
               let png = NSBitmapImageRep(cgImage: cg).representation(using: .png, properties: [:]) {
                return png
            }
        }
        // Rasterize the best available representation into exact stream pixels (`width × height`).
        var rect = CGRect(origin: .zero, size: image.size)
        let sourceCG: CGImage?
        if let best = validReps.min(by: { abs($0.pixelsWide - width) < abs($1.pixelsWide - width) }),
           let cg = best.cgImage(forProposedRect: &rect, context: nil, hints: nil) {
            sourceCG = cg
        } else {
            sourceCG = image.cgImage(forProposedRect: &rect, context: nil, hints: nil)
        }
        guard let cg = sourceCG else { return nil }
        guard let ctx = CGContext(data: nil, width: width, height: height, bitsPerComponent: 8, bytesPerRow: 0,
                                  space: CGColorSpace(name: CGColorSpace.sRGB)!,
                                  bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue) else { return nil }
        ctx.interpolationQuality = .high
        ctx.draw(cg, in: CGRect(x: 0, y: 0, width: width, height: height))
        guard let scaled = ctx.makeImage() else { return nil }
        return NSBitmapImageRep(cgImage: scaled).representation(using: .png, properties: [:])
    }
}
