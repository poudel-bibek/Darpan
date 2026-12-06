import AVFoundation
import CoreMedia
import DarpanCore
import Foundation

/// Encodes 48 kHz stereo Float32 PCM (from ScreenCaptureKit `.audio` or synthetic sources) into
/// 10 ms (`480` frames) Opus packets at 128 kbit/s via `AVAudioConverter` (PROTOCOL.md §12).
///
/// Digital silence (`peak < 1e-5`) is skipped: `slot` still advances per 10 ms frame, the encoder
/// resets on silence transitions, and the first emitted non-silent packet carries `flagAfterSilence`
/// even when AudioToolbox buffers lookahead priming across chunk boundaries.
public final class AudioEncoder {
    /// Callback invoked on the encoder's serial queue for each non-silent Opus packet.
    public typealias Output = (_ opus: Data, _ slot: UInt32, _ afterSilence: Bool, _ captureUs: UInt64) -> Void

    public static let sampleRate: Double = 48_000
    public static let channels: UInt32 = 2
    public static let frameSamples: Int = 480          // 10 ms @ 48 kHz
    public static let bitRate: Int = 128_000
    private static let silencePeak: Float = 1e-5

    public let preSkip: Int

    private let pcmFormat: AVAudioFormat
    private let opusFormat: AVAudioFormat
    private let converter: AVAudioConverter
    private let maxPacketBytes: Int
    private let output: Output
    private let queue = DispatchQueue(label: "dev.darpan.host.audio.enc", qos: .userInteractive)

    // Accessed on `queue` only.
    private var leftBuf: [Float] = []
    private var rightBuf: [Float] = []
    private var slot: UInt32 = 0
    private var inSilence = true
    private var needsFirstFlag = true

    public init?(output: @escaping Output) {
        guard let pcm = AVAudioFormat(commonFormat: .pcmFormatFloat32, sampleRate: Self.sampleRate,
                                      channels: Self.channels, interleaved: false) else { return nil }
        var desc = AudioStreamBasicDescription(
            mSampleRate: Self.sampleRate,
            mFormatID: kAudioFormatOpus,
            mFormatFlags: 0,
            mBytesPerPacket: 0,
            mFramesPerPacket: UInt32(Self.frameSamples),
            mBytesPerFrame: 0,
            mChannelsPerFrame: Self.channels,
            mBitsPerChannel: 0,
            mReserved: 0)
        guard let opus = AVAudioFormat(streamDescription: &desc),
              let conv = AVAudioConverter(from: pcm, to: opus) else { return nil }
        conv.bitRate = Self.bitRate
        let lead = Int(conv.primeInfo.leadingFrames)
        self.preSkip = lead > 0 ? lead : 312
        self.pcmFormat = pcm
        self.opusFormat = opus
        self.converter = conv
        self.maxPacketBytes = max(1500, Int(conv.maximumOutputPacketSize))
        self.output = output
    }

    /// Feeds raw planar stereo Float32 samples (48 kHz).
    public func push(left: [Float], right: [Float], captureUs: UInt64 = UInt64(Clock.nowMs() * 1000)) {
        let count = min(left.count, right.count)
        guard count > 0 else { return }
        queue.async { [weak self] in
            self?.appendAndEncode(left: left, right: right, count: count, captureUs: captureUs)
        }
    }

    /// Feeds a ScreenCaptureKit `.audio` `CMSampleBuffer` (48 kHz stereo Float32, planar or interleaved).
    public func push(_ sampleBuffer: CMSampleBuffer, captureUs: UInt64 = UInt64(Clock.nowMs() * 1000)) {
        guard let formatDesc = CMSampleBufferGetFormatDescription(sampleBuffer),
              let asbdPtr = CMAudioFormatDescriptionGetStreamBasicDescription(formatDesc) else { return }
        let asbd = asbdPtr.pointee
        let numSamples = CMSampleBufferGetNumSamples(sampleBuffer)
        guard numSamples > 0, asbd.mFormatID == kAudioFormatLinearPCM,
              (asbd.mFormatFlags & kAudioFormatFlagIsFloat) != 0,
              asbd.mBitsPerChannel == 32 else { return }

        var blockBuffer: CMBlockBuffer?
        let isNonInterleaved = (asbd.mFormatFlags & kAudioFormatFlagIsNonInterleaved) != 0
        let listCount = isNonInterleaved ? Int(max(1, asbd.mChannelsPerFrame)) : 1
        let listSize = MemoryLayout<AudioBufferList>.size + max(0, listCount - 1) * MemoryLayout<AudioBuffer>.size
        let rawList = UnsafeMutableRawPointer.allocate(byteCount: listSize, alignment: MemoryLayout<AudioBufferList>.alignment)
        defer { rawList.deallocate() }
        let abl = rawList.bindMemory(to: AudioBufferList.self, capacity: 1)

        let st = CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(
            sampleBuffer,
            bufferListSizeNeededOut: nil,
            bufferListOut: abl,
            bufferListSize: listSize,
            blockBufferAllocator: nil,
            blockBufferMemoryAllocator: nil,
            flags: kCMSampleBufferFlag_AudioBufferList_Assure16ByteAlignment,
            blockBufferOut: &blockBuffer)
        guard st == noErr else { return }

        // Keep `blockBuffer` alive across all reads from `buffers[i].mData` under `-O`.
        let samples: ([Float], [Float])? = withExtendedLifetime(blockBuffer) {
            let buffers = UnsafeMutableAudioBufferListPointer(abl)
            var left = [Float](repeating: 0, count: numSamples)
            var right = [Float](repeating: 0, count: numSamples)

            if isNonInterleaved {
                guard !buffers.isEmpty, let lPtr = buffers[0].mData?.assumingMemoryBound(to: Float.self) else { return nil }
                let lCount = min(numSamples, Int(buffers[0].mDataByteSize) / MemoryLayout<Float>.size)
                for i in 0..<lCount { left[i] = lPtr[i] }
                if buffers.count >= 2, let rPtr = buffers[1].mData?.assumingMemoryBound(to: Float.self) {
                    let rCount = min(numSamples, Int(buffers[1].mDataByteSize) / MemoryLayout<Float>.size)
                    for i in 0..<rCount { right[i] = rPtr[i] }
                } else {
                    right = left
                }
            } else {
                guard let ptr = buffers.first?.mData?.assumingMemoryBound(to: Float.self) else { return nil }
                let ch = max(1, Int(asbd.mChannelsPerFrame))
                let availFrames = min(numSamples, Int(buffers[0].mDataByteSize) / (MemoryLayout<Float>.size * ch))
                for i in 0..<availFrames {
                    left[i] = ptr[i * ch]
                    right[i] = ch >= 2 ? ptr[i * ch + 1] : left[i]
                }
            }
            return (left, right)
        }
        if let (left, right) = samples {
            push(left: left, right: right, captureUs: captureUs)
        }
    }

    /// Synchronously drains queued audio work (for `SelfTest`).
    public func flush() {
        queue.sync {}
    }

    private func appendAndEncode(left: [Float], right: [Float], count: Int, captureUs: UInt64) {
        leftBuf.append(contentsOf: left.prefix(count))
        rightBuf.append(contentsOf: right.prefix(count))

        while leftBuf.count >= Self.frameSamples && rightBuf.count >= Self.frameSamples {
            let chunkL = Array(leftBuf.prefix(Self.frameSamples))
            let chunkR = Array(rightBuf.prefix(Self.frameSamples))
            leftBuf.removeFirst(Self.frameSamples)
            rightBuf.removeFirst(Self.frameSamples)

            slot &+= 1
            var peak: Float = 0
            for i in 0..<Self.frameSamples {
                let al = abs(chunkL[i])
                let ar = abs(chunkR[i])
                if al > peak { peak = al }
                if ar > peak { peak = ar }
            }
            if peak < Self.silencePeak {
                if !inSilence {
                    inSilence = true
                    needsFirstFlag = true
                    converter.reset()
                }
                continue
            }

            inSilence = false

            guard let pcm = AVAudioPCMBuffer(pcmFormat: pcmFormat, frameCapacity: AVAudioFrameCount(Self.frameSamples)) else { continue }
            pcm.frameLength = AVAudioFrameCount(Self.frameSamples)
            if let ch = pcm.floatChannelData {
                for i in 0..<Self.frameSamples {
                    ch[0][i] = chunkL[i]
                    ch[1][i] = chunkR[i]
                }
            }

            let out = AVAudioCompressedBuffer(format: opusFormat, packetCapacity: 1, maximumPacketSize: maxPacketBytes)
            var fed = false
            var convErr: NSError?
            let status = converter.convert(to: out, error: &convErr) { _, outStatus in
                if fed {
                    outStatus.pointee = .noDataNow
                    return nil
                }
                fed = true
                outStatus.pointee = .haveData
                return pcm
            }
            if status == .error { continue }
            if out.packetCount > 0, let descs = out.packetDescriptions {
                let desc = descs[0]
                let pkt = Data(bytes: out.data + Int(desc.mStartOffset), count: Int(desc.mDataByteSize))
                if !pkt.isEmpty {
                    let isFirst = needsFirstFlag
                    needsFirstFlag = false
                    output(pkt, slot, isFirst, captureUs)
                }
            }
        }
    }
}
