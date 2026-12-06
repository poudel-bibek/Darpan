import CoreGraphics
import CoreMedia
import CoreVideo
import DarpanCore
import Foundation
import ScreenCaptureKit

/// Abstract capture backend so `HostController` can swap cleanly between real `ScreenCaptureKit`
/// (`CaptureEngine`) and deterministic headless test frames (`SyntheticCapture`).
public protocol CaptureSource: AnyObject {
    var onVideoFrame: ((CVPixelBuffer, CMTime, UInt64) -> Void)? { get set }
    var onAudioSample: ((CMSampleBuffer, UInt64) -> Void)? { get set }
    var onAudioPCM: (([Float], [Float], UInt64) -> Void)? { get set }
    var onStopped: ((Error) -> Void)? { get set }

    func start(displayID: CGDirectDisplayID, width: Int, height: Int, fps: Int, captureAudio: Bool) async throws
    func stop() async
}

/// Real macOS display + system audio capture backed by `ScreenCaptureKit`.
///
/// Safety invariants:
/// - Pre-checks `CGPreflightScreenCaptureAccess()` and wraps `SCShareableContent` with a 5 s
///   timeout so an ungranted process never hangs indefinitely.
/// - Never calls `SCStream.updateConfiguration` on a running stream (which can wedge `stopCapture()`):
///   every FPS, display, or audio change stops the stream, drains its sample-handler queues, and
///   starts a fresh `SCStream`.
/// - Tracks a monotonic generation across every `await` boundary so superseded starts stop
///   immediately without leaking orphaned streams.
/// - Tags `colorMatrix = kCVImageBufferYCbCrMatrix_ITU_R_709_2` so captured 420v matches BT.709 VUI.
public final class CaptureEngine: NSObject, CaptureSource, SCStreamOutput, SCStreamDelegate {
    public enum CaptureError: Error, LocalizedError {
        case permissionDenied
        case shareableContentTimeout
        case displayNotFound

        public var errorDescription: String? {
            switch self {
            case .permissionDenied:
                return "Screen Recording permission is required. Enable Darpan in System Settings › Privacy & Security › Screen & System Audio Recording, then relaunch."
            case .shareableContentTimeout:
                return "Timed out waiting for ScreenCaptureKit display list."
            case .displayNotFound:
                return "No active display is available to capture."
            }
        }
    }

    public var onVideoFrame: ((CVPixelBuffer, CMTime, UInt64) -> Void)?
    public var onAudioSample: ((CMSampleBuffer, UInt64) -> Void)?
    public var onAudioPCM: (([Float], [Float], UInt64) -> Void)?
    public var onStopped: ((Error) -> Void)?

    private let videoQueue = DispatchQueue(label: "dev.darpan.host.sck.video", qos: .userInteractive)
    private let audioQueue = DispatchQueue(label: "dev.darpan.host.sck.audio", qos: .userInteractive)
    private let stateLock = NSLock()
    private var stream: SCStream?
    private var generation: UInt64 = 0

    public override init() {
        super.init()
    }

    public func start(displayID: CGDirectDisplayID, width: Int, height: Int, fps: Int, captureAudio: Bool) async throws {
        let (myGen, oldStream): (UInt64, SCStream?) = stateLock.withLock {
            generation &+= 1
            let old = stream
            stream = nil
            return (generation, old)
        }

        if let oldStream {
            try? await oldStream.stopCapture()
            await drainQueues()
        }
        guard isCurrent(myGen) else { return }

        guard CGPreflightScreenCaptureAccess() else {
            throw CaptureError.permissionDenied
        }
        guard let content = await Self.fetchShareableContent(timeoutSeconds: 5.0) else {
            throw CaptureError.shareableContentTimeout
        }
        guard isCurrent(myGen) else { return }

        guard let scDisplay = content.displays.first(where: { $0.displayID == displayID }) ?? content.displays.first else {
            throw CaptureError.displayNotFound
        }

        let filter = SCContentFilter(display: scDisplay, excludingWindows: [])
        let config = SCStreamConfiguration()
        config.width = max(2, width & ~1)
        config.height = max(2, height & ~1)
        config.pixelFormat = kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
        config.minimumFrameInterval = CMTime(value: 1, timescale: CMTimeScale(max(1, min(120, fps))))
        config.queueDepth = 5
        config.showsCursor = false
        config.colorSpaceName = CGColorSpace.sRGB
        config.colorMatrix = kCVImageBufferYCbCrMatrix_ITU_R_709_2
        config.capturesAudio = captureAudio
        config.excludesCurrentProcessAudio = true
        config.sampleRate = Int(AudioEncoder.sampleRate)
        config.channelCount = Int(AudioEncoder.channels)

        let created = SCStream(filter: filter, configuration: config, delegate: self)
        try created.addStreamOutput(self, type: .screen, sampleHandlerQueue: videoQueue)
        if captureAudio {
            try created.addStreamOutput(self, type: .audio, sampleHandlerQueue: audioQueue)
        }

        let stillCurrent: Bool = stateLock.withLock {
            guard generation == myGen else { return false }
            stream = created
            return true
        }
        guard stillCurrent else { return }

        do {
            try await created.startCapture()
        } catch {
            stateLock.withLock {
                if stream === created { stream = nil }
            }
            throw error
        }

        // If `stop()` or a newer `start()` arrived while `startCapture()` was awaiting, tear down now.
        if !isCurrent(myGen) {
            stateLock.withLock {
                if stream === created { stream = nil }
            }
            try? await created.stopCapture()
            await drainQueues()
        }
    }

    public func stop() async {
        let current: SCStream? = stateLock.withLock {
            generation &+= 1
            let cur = stream
            stream = nil
            return cur
        }

        guard let current else { return }
        try? await current.stopCapture()
        await drainQueues()
    }

    private func isCurrent(_ gen: UInt64) -> Bool {
        stateLock.lock(); defer { stateLock.unlock() }
        return generation == gen
    }

    private func drainQueues() async {
        await withCheckedContinuation { (c: CheckedContinuation<Void, Never>) in
            videoQueue.async { c.resume() }
        }
        await withCheckedContinuation { (c: CheckedContinuation<Void, Never>) in
            audioQueue.async { c.resume() }
        }
    }

    public func stream(_ stream: SCStream, didOutputSampleBuffer sampleBuffer: CMSampleBuffer, of type: SCStreamOutputType) {
        stateLock.lock()
        let active = (self.stream === stream)
        stateLock.unlock()
        guard active else { return }

        let captureUs = UInt64(Clock.nowMs() * 1000)
        switch type {
        case .screen:
            guard let attachments = CMSampleBufferGetSampleAttachmentsArray(sampleBuffer, createIfNecessary: false) as? [[SCStreamFrameInfo: Any]],
                  let statusRaw = attachments.first?[.status] as? Int,
                  let status = SCFrameStatus(rawValue: statusRaw),
                  status == .complete,
                  let pixelBuffer = CMSampleBufferGetImageBuffer(sampleBuffer) else { return }
            let pts = CMSampleBufferGetPresentationTimeStamp(sampleBuffer)
            onVideoFrame?(pixelBuffer, pts, captureUs)
        case .audio:
            onAudioSample?(sampleBuffer, captureUs)
        default:
            break
        }
    }

    public func stream(_ stream: SCStream, didStopWithError error: Error) {
        stateLock.lock()
        let isCurrent = (self.stream === stream)
        if isCurrent { self.stream = nil }
        stateLock.unlock()
        guard isCurrent else { return }
        onStopped?(error)
    }

    private static func fetchShareableContent(timeoutSeconds: Double) async -> SCShareableContent? {
        await withCheckedContinuation { continuation in
            let lock = NSLock()
            var finished = false
            let finish: (SCShareableContent?) -> Void = { value in
                lock.lock()
                let first = !finished
                finished = true
                lock.unlock()
                if first { continuation.resume(returning: value) }
            }
            DispatchQueue.global(qos: .userInitiated).asyncAfter(deadline: .now() + timeoutSeconds) {
                finish(nil)
            }
            SCShareableContent.getExcludingDesktopWindows(false, onScreenWindowsOnly: true) { content, _ in
                finish(content)
            }
        }
    }
}
