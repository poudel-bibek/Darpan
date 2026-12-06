import CoreGraphics
import CoreMedia
import CoreVideo
import DarpanCore
import Foundation

/// Deterministic synthetic video + audio source for headless macOS CI and `SelfTest` (no Screen
/// Recording TCC required). Emits zero work when stopped.
public final class SyntheticCapture: CaptureSource, @unchecked Sendable {
    public var onVideoFrame: ((CVPixelBuffer, CMTime, UInt64) -> Void)?
    public var onAudioSample: ((CMSampleBuffer, UInt64) -> Void)?
    public var onAudioPCM: (([Float], [Float], UInt64) -> Void)?
    public var onStopped: ((Error) -> Void)?

    private let queue = DispatchQueue(label: "dev.darpan.host.synthetic", qos: .userInteractive)
    private let genLock = NSLock()
    private var generation: UInt64 = 0
    private var videoTimer: DispatchSourceTimer?
    private var audioTimer: DispatchSourceTimer?
    private var frameCount = 0
    private var audioSampleIndex: Int64 = 0

    public init() {}

    deinit {
        videoTimer?.cancel()
        audioTimer?.cancel()
    }

    public func start(displayID: CGDirectDisplayID, width: Int, height: Int, fps: Int, captureAudio: Bool) async throws {
        let myGen: UInt64 = genLock.withLock {
            generation &+= 1
            return generation
        }

        let w = max(64, width & ~1)
        let h = max(64, height & ~1)
        let clampedFps = max(1, min(60, fps))

        await withCheckedContinuation { (c: CheckedContinuation<Void, Never>) in
            queue.async { [weak self] in
                defer { c.resume() }
                guard let self else { return }
                self.videoTimer?.cancel()
                self.videoTimer = nil
                self.audioTimer?.cancel()
                self.audioTimer = nil

                self.genLock.lock()
                let current = (self.generation == myGen)
                self.genLock.unlock()
                guard current else { return }

                self.frameCount = 0
                self.audioSampleIndex = 0

                let vt = DispatchSource.makeTimerSource(flags: .strict, queue: self.queue)
                vt.schedule(deadline: .now(), repeating: 1.0 / Double(clampedFps), leeway: .milliseconds(2))
                vt.setEventHandler { [weak self] in
                    guard let self else { return }
                    let idx = self.frameCount
                    self.frameCount += 1
                    guard let pb = Self.renderPattern(width: w, height: h, frame: idx) else { return }
                    let pts = CMTime(value: CMTimeValue(idx), timescale: CMTimeScale(clampedFps))
                    let nowUs = UInt64(Clock.nowMs() * 1000)
                    self.onVideoFrame?(pb, pts, nowUs)
                }
                vt.resume()
                self.videoTimer = vt

                if captureAudio {
                    let at = DispatchSource.makeTimerSource(flags: .strict, queue: self.queue)
                    at.schedule(deadline: .now(), repeating: .milliseconds(10), leeway: .microseconds(500))
                    at.setEventHandler { [weak self] in
                        guard let self else { return }
                        let n = AudioEncoder.frameSamples
                        var left = [Float](repeating: 0, count: n)
                        var right = [Float](repeating: 0, count: n)
                        let base = self.audioSampleIndex
                        self.audioSampleIndex += Int64(n)
                        for i in 0..<n {
                            let phase = 2.0 * Double.pi * 440.0 * Double(base + Int64(i)) / AudioEncoder.sampleRate
                            let s = Float(0.35 * sin(phase))
                            left[i] = s
                            right[i] = s
                        }
                        self.onAudioPCM?(left, right, UInt64(Clock.nowMs() * 1000))
                    }
                    at.resume()
                    self.audioTimer = at
                }
            }
        }
    }

    public func stop() async {
        genLock.withLock {
            generation &+= 1
        }
        await withCheckedContinuation { (c: CheckedContinuation<Void, Never>) in
            queue.async { [weak self] in
                self?.videoTimer?.cancel()
                self?.videoTimer = nil
                self?.audioTimer?.cancel()
                self?.audioTimer = nil
                c.resume()
            }
        }
    }

    /// Renders a deterministic high-contrast 32BGRA test frame tagged with BT.709 colorimetry
    /// so VideoToolbox RGB->YUV conversion matches BT.709 VUI tags cleanly.
    public static func renderPattern(width: Int, height: Int, frame: Int) -> CVPixelBuffer? {
        let w = max(2, width & ~1)
        let h = max(2, height & ~1)
        let attrs: [CFString: Any] = [
            kCVPixelBufferIOSurfacePropertiesKey: [CFString: Any](),
        ]
        var pb: CVPixelBuffer?
        guard CVPixelBufferCreate(nil, w, h, kCVPixelFormatType_32BGRA, attrs as CFDictionary, &pb) == kCVReturnSuccess,
              let pb else { return nil }

        CVBufferSetAttachment(pb, kCVImageBufferColorPrimariesKey, kCVImageBufferColorPrimaries_ITU_R_709_2, .shouldPropagate)
        CVBufferSetAttachment(pb, kCVImageBufferTransferFunctionKey, kCVImageBufferTransferFunction_ITU_R_709_2, .shouldPropagate)
        CVBufferSetAttachment(pb, kCVImageBufferYCbCrMatrixKey, kCVImageBufferYCbCrMatrix_ITU_R_709_2, .shouldPropagate)

        CVPixelBufferLockBaseAddress(pb, [])
        defer { CVPixelBufferUnlockBaseAddress(pb, []) }
        guard let ctx = CGContext(
            data: CVPixelBufferGetBaseAddress(pb),
            width: w,
            height: h,
            bitsPerComponent: 8,
            bytesPerRow: CVPixelBufferGetBytesPerRow(pb),
            space: CGColorSpace(name: CGColorSpace.sRGB)!,
            bitmapInfo: CGImageAlphaInfo.premultipliedFirst.rawValue | CGBitmapInfo.byteOrder32Little.rawValue
        ) else { return nil }

        let wf = CGFloat(w), hf = CGFloat(h)
        ctx.setFillColor(color(0x1f242b))
        ctx.fill(CGRect(x: 0, y: 0, width: wf, height: hf))

        let bars: [UInt32] = [0xeb3b3b, 0x2ecc71, 0x3498db, 0xf5f6fa, 0x95a5a6, 0x9b59b6, 0xf1c40f, 0x1abc9c]
        let bw = wf / CGFloat(bars.count)
        for (i, c) in bars.enumerated() {
            ctx.setFillColor(color(c))
            ctx.fill(CGRect(x: CGFloat(i) * bw, y: hf * 0.5, width: bw, height: hf * 0.5))
        }

        // Moving high-contrast marker bar in the lower half.
        let barW = max(16.0, wf * 0.06)
        let x = CGFloat((frame * 12) % max(1, w - Int(barW)))
        ctx.setFillColor(color(0xffffff))
        ctx.fill(CGRect(x: x, y: hf * 0.18, width: barW, height: hf * 0.18))

        // Crisp 2 px frame border so cropping or pitch bugs show up immediately in PSNR.
        ctx.setStrokeColor(color(0xe74c3c))
        ctx.setLineWidth(2)
        ctx.stroke(CGRect(x: 1, y: 1, width: wf - 2, height: hf - 2))
        return pb
    }

    private static func color(_ hex: UInt32) -> CGColor {
        CGColor(
            srgbRed: CGFloat((hex >> 16) & 0xFF) / 255.0,
            green: CGFloat((hex >> 8) & 0xFF) / 255.0,
            blue: CGFloat(hex & 0xFF) / 255.0,
            alpha: 1.0)
    }
}
