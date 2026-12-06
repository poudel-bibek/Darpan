import CoreMedia
import CoreVideo
import DarpanCore
import Foundation
import VideoToolbox

/// Real-time H.264 encoder backed by `VTCompressionSession`, outputting Annex-B access units
/// with in-band SPS/PPS on every keyframe (PROTOCOL.md §3.2).
///
/// Key AppleAVE2 safety properties:
/// - Never sets `RequireHardwareAcceleratedVideoEncoder` so headless VMs (including macOS CI)
///   automatically fall back to Apple's software H.264 encoder.
/// - Keeps at most 1 frame in flight inside VideoToolbox + a 1-slot latest-frame mailbox so
///   capture queues never block and stale frames are dropped rather than queued.
/// - Enforces strictly monotonic PTS (preventing backward PTS jumps on `requestKeyFrame()`)
///   and retries dropped forced keyframes up to 3 times.
/// - Safely copies non-contiguous `CMBlockBuffer`s via `CMBlockBufferCopyDataBytes`.
/// - Serializes healthy teardown through `encodeQueue` -> `teardownQueue` (`CompleteFrames`
///   then `Invalidate`) so `Invalidate` never races `EncodeFrame`, while wedged sessions skip
///   `CompleteFrames` directly on `teardownQueue`.
public final class H264Encoder {
    public enum EncoderError: Error, CustomStringConvertible {
        case createFailed(OSStatus)
        public var description: String {
            switch self {
            case .createFailed(let st): return "VTCompressionSessionCreate failed (\(st))"
            }
        }
    }

    /// Output callback: (annexBData, isKeyFrame, captureUs, encodeMs).
    public typealias Output = (_ data: Data, _ isKey: Bool, _ captureUs: UInt64, _ encodeMs: Double) -> Void

    public let width: Int
    public let height: Int
    public let softwareOnly: Bool

    public var onHung: (() -> Void)?

    public var isHardwareAccelerated: Bool {
        lock.lock()
        let s = session
        lock.unlock()
        guard let s else { return false }
        var val: CFBoolean?
        let st = withUnsafeMutablePointer(to: &val) {
            VTSessionCopyProperty(s, key: kVTCompressionPropertyKey_UsingHardwareAcceleratedVideoEncoder,
                                  allocator: nil, valueOut: $0)
        }
        return st == noErr && val == kCFBooleanTrue
    }

    private let output: Output
    private let lock = NSLock()
    private var session: VTCompressionSession?
    private var fps: Int
    private var kbps: Int
    private var inFlight = false
    private var inFlightSince: Double = 0
    private var pending: (buffer: CVPixelBuffer, pts: CMTime, captureUs: UInt64)?
    private var lastFrame: CVPixelBuffer?
    private var forceKeyNext = true
    private var forcedKeyRetries = 0
    private var lastPTS: CMTime = .invalid
    private var dead = false
    private var hung = false
    private var frameIndex: Int64 = 0

    private let encodeQueue = DispatchQueue(label: "dev.darpan.host.h264.encode", qos: .userInteractive)
    private let watchdogQueue = DispatchQueue(label: "dev.darpan.host.h264.watchdog", qos: .utility)
    private static let teardownQueue = DispatchQueue(label: "dev.darpan.host.h264.teardown", qos: .utility)
    private var watchdog: DispatchSourceTimer?

    private static let hangThresholdMs: Double = 1500
    private static let maxForcedKeyRetries = 3

    public init(width: Int, height: Int, fps: Int, kbps: Int, softwareOnly: Bool = false,
                output: @escaping Output) throws {
        self.width = max(2, width & ~1)
        self.height = max(2, height & ~1)
        self.fps = max(1, min(120, fps))
        self.kbps = kbps
        self.softwareOnly = softwareOnly
        self.output = output

        var spec: [CFString: Any] = [:]
        if softwareOnly {
            spec[kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder] = false
        }
        var created: VTCompressionSession?
        let st = VTCompressionSessionCreate(
            allocator: nil,
            width: Int32(self.width),
            height: Int32(self.height),
            codecType: kCMVideoCodecType_H264,
            encoderSpecification: spec.isEmpty ? nil : spec as CFDictionary,
            imageBufferAttributes: nil,
            compressedDataAllocator: nil,
            outputCallback: nil,
            refcon: nil,
            compressionSessionOut: &created)
        guard st == noErr, let s = created else { throw EncoderError.createFailed(st) }

        VTSessionSetProperty(s, key: kVTCompressionPropertyKey_RealTime, value: kCFBooleanTrue)
        VTSessionSetProperty(s, key: kVTCompressionPropertyKey_AllowFrameReordering, value: kCFBooleanFalse)
        VTSessionSetProperty(s, key: kVTCompressionPropertyKey_ProfileLevel, value: kVTProfileLevel_H264_High_AutoLevel)
        VTSessionSetProperty(s, key: kVTCompressionPropertyKey_MaxKeyFrameInterval, value: 100_000 as CFNumber)
        VTSessionSetProperty(s, key: kVTCompressionPropertyKey_ColorPrimaries, value: kCVImageBufferColorPrimaries_ITU_R_709_2)
        VTSessionSetProperty(s, key: kVTCompressionPropertyKey_TransferFunction, value: kCVImageBufferTransferFunction_ITU_R_709_2)
        VTSessionSetProperty(s, key: kVTCompressionPropertyKey_YCbCrMatrix, value: kCVImageBufferYCbCrMatrix_ITU_R_709_2)
        Self.applyRate(session: s, fps: self.fps, kbps: self.kbps)
        VTCompressionSessionPrepareToEncodeFrames(s)
        self.session = s

        let timer = DispatchSource.makeTimerSource(queue: watchdogQueue)
        timer.schedule(deadline: .now() + 0.5, repeating: 0.5, leeway: .milliseconds(100))
        timer.setEventHandler { [weak self] in self?.checkWatchdog() }
        timer.resume()
        self.watchdog = timer
    }

    deinit {
        invalidate()
    }

    private static func applyRate(session: VTCompressionSession, fps: Int, kbps: Int) {
        let clampedFps = max(1, min(120, fps))
        let targetKbps = kbps > 0 ? max(500, min(80_000, kbps)) : 12_000
        let bps = targetKbps * 1000
        let maxBytesPerSec = max(125_000, (bps / 8) * 3 / 2)
        VTSessionSetProperty(session, key: kVTCompressionPropertyKey_ExpectedFrameRate, value: clampedFps as CFNumber)
        VTSessionSetProperty(session, key: kVTCompressionPropertyKey_AverageBitRate, value: bps as CFNumber)
        VTSessionSetProperty(session, key: kVTCompressionPropertyKey_DataRateLimits,
                             value: [maxBytesPerSec as NSNumber, 1 as NSNumber] as CFArray)
    }

    public func update(fps: Int, kbps: Int) {
        lock.lock()
        guard !dead else { lock.unlock(); return }
        self.fps = max(1, min(120, fps))
        self.kbps = kbps
        let f = self.fps, b = self.kbps
        lock.unlock()
        encodeQueue.async { [weak self] in
            guard let self else { return }
            self.lock.lock()
            let s = self.dead ? nil : self.session
            self.lock.unlock()
            if let s { Self.applyRate(session: s, fps: f, kbps: b) }
        }
    }

    /// Submits a frame without blocking the caller. If VT is busy, the latest frame waits in a 1-slot mailbox.
    public func encode(_ pixelBuffer: CVPixelBuffer, pts: CMTime = .invalid,
                       captureUs: UInt64 = UInt64(Clock.nowMs() * 1000)) {
        lock.lock()
        guard !dead else { lock.unlock(); return }
        lastFrame = pixelBuffer
        if inFlight {
            pending = (pixelBuffer, pts, captureUs)
            lock.unlock()
            return
        }
        inFlight = true
        inFlightSince = Clock.nowMs()
        let forceKey = forceKeyNext
        forceKeyNext = false
        lock.unlock()
        encodeQueue.async { [weak self] in
            self?.submit(pixelBuffer: pixelBuffer, pts: pts, captureUs: captureUs, forceKey: forceKey)
        }
    }

    /// Requests a keyframe. If the encoder is idle and has a cached frame (static desktop),
    /// re-encodes it immediately without waiting for ScreenCaptureKit.
    public func requestKeyFrame() {
        lock.lock()
        guard !dead else { lock.unlock(); return }
        forceKeyNext = true
        forcedKeyRetries = 0
        guard !inFlight, let cached = lastFrame else {
            lock.unlock()
            return
        }
        inFlight = true
        inFlightSince = Clock.nowMs()
        forceKeyNext = false
        lock.unlock()
        let nowUs = UInt64(Clock.nowMs() * 1000)
        encodeQueue.async { [weak self] in
            self?.submit(pixelBuffer: cached, pts: .invalid, captureUs: nowUs, forceKey: true)
        }
    }

    /// Synchronously drains queued and in-flight frames (used by `SelfTest`).
    public func flush() {
        encodeQueue.sync {}
        lock.lock()
        let s = (dead || hung) ? nil : session
        lock.unlock()
        if let s {
            VTCompressionSessionCompleteFrames(s, untilPresentationTimeStamp: .invalid)
        }
        encodeQueue.sync {}
    }

    /// Safely tears down the compression session without racing `VTCompressionSessionEncodeFrame`.
    public func invalidate() {
        lock.lock()
        let s = session
        let wasHung = hung
        let timer = watchdog
        session = nil
        watchdog = nil
        pending = nil
        lastFrame = nil
        dead = true
        lock.unlock()

        timer?.cancel()
        guard let s else { return }
        if wasHung {
            Self.teardownQueue.async {
                VTCompressionSessionInvalidate(s)
            }
        } else {
            // Drain any in-progress `submit` on `encodeQueue` first so `Invalidate` never races `EncodeFrame`.
            encodeQueue.async {
                Self.teardownQueue.async {
                    VTCompressionSessionCompleteFrames(s, untilPresentationTimeStamp: .invalid)
                    VTCompressionSessionInvalidate(s)
                }
            }
        }
    }

    private func checkWatchdog() {
        var triggerHung = false
        lock.lock()
        if !dead && inFlight && (Clock.nowMs() - inFlightSince) > Self.hangThresholdMs {
            dead = true
            hung = true
            triggerHung = true
        }
        let cb = triggerHung ? onHung : nil
        lock.unlock()
        if triggerHung {
            invalidate()
            cb?()
        }
    }

    private func submit(pixelBuffer: CVPixelBuffer, pts: CMTime, captureUs: UInt64, forceKey: Bool) {
        lock.lock()
        guard !dead, let s = session else {
            inFlight = false
            lock.unlock()
            return
        }
        frameIndex += 1
        let idx = frameIndex
        let currentFps = max(1, fps)
        var candidate = pts.isValid ? pts : CMTime(value: CMTimeValue(idx), timescale: CMTimeScale(currentFps))
        // Clamp monotonically so `requestKeyFrame()` on a static desktop never produces a backward PTS jump.
        if lastPTS.isValid && CMTimeCompare(candidate, lastPTS) <= 0 {
            candidate = CMTimeAdd(lastPTS, CMTime(value: 1, timescale: 1000))
        }
        lastPTS = candidate
        lock.unlock()

        let frameProps: CFDictionary? = forceKey ? ([kVTEncodeFrameOptionKey_ForceKeyFrame: true] as CFDictionary) : nil
        let submittedMs = Clock.nowMs()

        let st = VTCompressionSessionEncodeFrame(
            s,
            imageBuffer: pixelBuffer,
            presentationTimeStamp: candidate,
            duration: .invalid,
            frameProperties: frameProps,
            infoFlagsOut: nil
        ) { [weak self] status, _, sample in
            guard let self else { return }
            let encodeMs = Clock.nowMs() - submittedMs
            let extracted: (Data, Bool)? = (status == noErr && sample != nil) ? Self.extractAnnexB(sample!) : nil

            self.lock.lock()
            let isDead = self.dead
            if !isDead {
                if forceKey {
                    if extracted?.1 == true {
                        self.forcedKeyRetries = 0
                    } else if self.forcedKeyRetries < Self.maxForcedKeyRetries {
                        self.forcedKeyRetries += 1
                        self.forceKeyNext = true
                    }
                }
            }
            self.lock.unlock()

            if !isDead, let (annexB, isKey) = extracted {
                self.output(annexB, isKey, captureUs, encodeMs)
            }
            self.finishFrame()
        }

        if st != noErr {
            if forceKey {
                lock.lock()
                if !dead && forcedKeyRetries < Self.maxForcedKeyRetries {
                    forcedKeyRetries += 1
                    forceKeyNext = true
                }
                lock.unlock()
            }
            finishFrame()
        }
    }

    private func finishFrame() {
        var next: (buffer: CVPixelBuffer, pts: CMTime, captureUs: UInt64, forceKey: Bool)?
        lock.lock()
        if !dead, let p = pending {
            pending = nil
            inFlight = true
            inFlightSince = Clock.nowMs()
            let fk = forceKeyNext
            forceKeyNext = false
            next = (p.buffer, p.pts, p.captureUs, fk)
        } else {
            inFlight = false
        }
        lock.unlock()

        if let n = next {
            encodeQueue.async { [weak self] in
                self?.submit(pixelBuffer: n.buffer, pts: n.pts, captureUs: n.captureUs, forceKey: n.forceKey)
            }
        }
    }

    private static func extractAnnexB(_ sample: CMSampleBuffer) -> (Data, Bool)? {
        guard let fd = CMSampleBufferGetFormatDescription(sample),
              let bb = CMSampleBufferGetDataBuffer(sample) else { return nil }
        let atts = CMSampleBufferGetSampleAttachmentsArray(sample, createIfNecessary: false) as? [[CFString: Any]]
        let isKey = !(atts?.first?[kCMSampleAttachmentKey_NotSync] as? Bool ?? false)

        let totalLen = CMBlockBufferGetDataLength(bb)
        guard totalLen > 0 else { return nil }

        let avcc: Data
        if CMBlockBufferIsRangeContiguous(bb, atOffset: 0, length: totalLen) {
            var lenAtOffset = 0
            var ptr: UnsafeMutablePointer<CChar>?
            guard CMBlockBufferGetDataPointer(bb, atOffset: 0, lengthAtOffsetOut: &lenAtOffset,
                                              totalLengthOut: nil, dataPointerOut: &ptr) == kCMBlockBufferNoErr,
                  let ptr, lenAtOffset >= totalLen else { return nil }
            avcc = Data(bytes: ptr, count: totalLen)
        } else {
            var copy = Data(count: totalLen)
            let rc: OSStatus = copy.withUnsafeMutableBytes { raw in
                guard let base = raw.baseAddress else { return kCMBlockBufferBadLengthParameterErr }
                return CMBlockBufferCopyDataBytes(bb, atOffset: 0, dataLength: totalLen, destination: base)
            }
            guard rc == kCMBlockBufferNoErr else { return nil }
            avcc = copy
        }

        var params: [Data] = []
        var nalLen: Int32 = 4
        if isKey {
            var count = 0
            CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                fd, parameterSetIndex: 0, parameterSetPointerOut: nil,
                parameterSetSizeOut: nil, parameterSetCountOut: &count,
                nalUnitHeaderLengthOut: &nalLen)
            for k in 0..<count {
                var p: UnsafePointer<UInt8>?
                var n = 0
                CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                    fd, parameterSetIndex: k, parameterSetPointerOut: &p,
                    parameterSetSizeOut: &n, parameterSetCountOut: nil,
                    nalUnitHeaderLengthOut: nil)
                if let p, n > 0 { params.append(Data(bytes: p, count: n)) }
            }
            // Keyframes MUST carry both SPS and PPS in-band (PROTOCOL.md §3.2).
            guard params.count >= 2 else { return nil }
        } else {
            CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                fd, parameterSetIndex: 0, parameterSetPointerOut: nil,
                parameterSetSizeOut: nil, parameterSetCountOut: nil,
                nalUnitHeaderLengthOut: &nalLen)
        }

        let annexB = AnnexB.fromAVCC(avcc, lengthSize: Int(max(1, nalLen)), prepend: params)
        guard !annexB.isEmpty else { return nil }
        return (annexB, isKey)
    }
}
