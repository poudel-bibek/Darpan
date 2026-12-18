import AppKit
import AVFoundation
import CoreGraphics
import CoreMedia
import CoreVideo
import DarpanCore
import DarpanHost
import Foundation

/// Pumps `RunLoop.main` (which drains `DispatchQueue.main.async`, where `ClientDelegate` fires)
/// until `condition()` returns true or `timeout` elapses.
private func waitUntil(timeout: TimeInterval = 10, _ condition: () -> Bool) -> Bool {
    let deadline = Date().addingTimeInterval(timeout)
    while !condition() {
        if Date() >= deadline { return false }
        RunLoop.main.run(mode: .default, before: Date().addingTimeInterval(0.02))
    }
    return true
}

/// Computes BT.709 video-range luma PSNR of a decoded 420v `CVImageBuffer` against a 32BGRA reference.
private func bgraToYuvLumaPSNR(reference: CVPixelBuffer, decoded: CVImageBuffer) -> Double {
    let w = min(CVPixelBufferGetWidth(reference), CVPixelBufferGetWidth(decoded))
    let h = min(CVPixelBufferGetHeight(reference), CVPixelBufferGetHeight(decoded))
    guard w > 0, h > 0 else { return 0 }
    CVPixelBufferLockBaseAddress(reference, .readOnly)
    CVPixelBufferLockBaseAddress(decoded, .readOnly)
    defer {
        CVPixelBufferUnlockBaseAddress(decoded, .readOnly)
        CVPixelBufferUnlockBaseAddress(reference, .readOnly)
    }
    guard let bgraBase = CVPixelBufferGetBaseAddress(reference)?.assumingMemoryBound(to: UInt8.self),
          let yBase = CVPixelBufferGetBaseAddressOfPlane(decoded, 0)?.assumingMemoryBound(to: UInt8.self) else {
        return 0
    }
    let bgraStride = CVPixelBufferGetBytesPerRow(reference)
    let yStride = CVPixelBufferGetBytesPerRowOfPlane(decoded, 0)
    var se = 0.0
    for row in 0..<h {
        let bRow = bgraBase + row * bgraStride
        let yRow = yBase + row * yStride
        for col in 0..<w {
            let b = Double(bRow[col * 4])
            let g = Double(bRow[col * 4 + 1])
            let r = Double(bRow[col * 4 + 2])
            let refY = 16.0 + 219.0 * (0.2126 * r + 0.7152 * g + 0.0722 * b) / 255.0
            let diff = Double(yRow[col]) - refY
            se += diff * diff
        }
    }
    let mse = se / Double(w * h)
    return mse == 0 ? 99.0 : 10.0 * log10(255.0 * 255.0 / mse)
}

private final class TestVideoSink: VideoSink {
    private let lock = NSLock()
    private var _count = 0
    private var _lastSize: (Int, Int) = (0, 0)

    var count: Int { lock.lock(); defer { lock.unlock() }; return _count }
    var lastSize: (Int, Int) { lock.lock(); defer { lock.unlock() }; return _lastSize }

    func display(_ image: CVImageBuffer) {
        let w = CVPixelBufferGetWidth(image)
        let h = CVPixelBufferGetHeight(image)
        lock.lock()
        _count += 1
        _lastSize = (w, h)
        lock.unlock()
    }
}

private final class TestAudioSink: AudioSink {
    private let lock = NSLock()
    private var _packets = 0
    private var _samples = 0

    var packets: Int { lock.lock(); defer { lock.unlock() }; return _packets }
    var samples: Int { lock.lock(); defer { lock.unlock() }; return _samples }

    func play(_ samples: [Float], first: Bool, silentFrames: Int) {
        lock.lock()
        _packets += 1
        _samples += samples.count
        lock.unlock()
    }
}

private final class TestClientDelegate: ClientDelegate {
    var state: Client.State = .idle
    var welcome: Client.Welcome?
    var modes: Client.Modes?
    var cursor: Client.Cursor?
    var clipboard: String?
    var filesAccess: FilesAccess?

    func clientStateChanged(_ client: Client) {
        state = client.state
    }

    func client(_ client: Client, received event: Client.Event) {
        switch event {
        case .welcome(let w): welcome = w
        case .modes(let m): modes = m
        case .cursor(let c): cursor = c
        case .clipboard(let t, _): clipboard = t
        case .files(let f): filesAccess = f
        default: break
        }
    }
}

private func httpGetSync(_ url: URL, headers: [String: String] = [:]) -> (Int, [AnyHashable: Any], Data)? {
    var req = URLRequest(url: url)
    req.httpMethod = "GET"
    for (k, v) in headers { req.setValue(v, forHTTPHeaderField: k) }
    let cfg = URLSessionConfiguration.ephemeral
    cfg.urlCache = nil
    let session = URLSession(configuration: cfg)
    defer { session.invalidateAndCancel() }

    let sem = DispatchSemaphore(value: 0)
    var out: (Int, [AnyHashable: Any], Data)?
    session.dataTask(with: req) { data, resp, err in
        if err == nil, let http = resp as? HTTPURLResponse {
            out = (http.statusCode, http.allHeaderFields, data ?? Data())
        }
        sem.signal()
    }.resume()
    _ = sem.wait(timeout: .now() + 10)
    return out
}

func hostTests() {
    section("HostAuth: PBKDF2/HMAC, brute-force lockout, audio tokens") {
        let pw = HostAuth.generatePassword()
        eq(pw.count, 19, "generated password length XXXX-XXXX-XXXX-XXXX")
        let auth = HostAuth(ephemeralPassword: pw)
        let kdf = auth.kdf
        eq(kdf.iterations, HostAuth.defaultIterations, "PBKDF2 iterations")
        let salt = Data(base64Encoded: kdf.saltBase64)!
        let derived = try Auth.deriveKey(password: pw, salt: salt, iterations: kdf.iterations)
        let nonce = HostAuth.randomBytes(32)
        let goodProof = Auth.proof(key: derived, nonce: nonce).base64EncodedString()
        eq(auth.verify(proofBase64: goodProof, nonce: nonce, source: "peer-a", nowMs: 1000), .ok, "valid proof accepted")

        // 5 failures trigger 30 s lockout.
        for i in 1...4 {
            let res = auth.verify(proofBase64: Data(repeating: 0, count: 32).base64EncodedString(),
                                  nonce: nonce, source: "peer-b", nowMs: Double(1000 + i))
            eq(res, .denied(reason: "password", retry: 0), "failure \(i) denied without lockout")
        }
        let fifth = auth.verify(proofBase64: Data(repeating: 0, count: 32).base64EncodedString(),
                                nonce: nonce, source: "peer-b", nowMs: 1005)
        eq(fifth, .denied(reason: "password", retry: 30), "5th failure locks for 30 s")
        let locked = auth.verify(proofBase64: goodProof, nonce: nonce, source: "peer-b", nowMs: 2000)
        if case .denied(let reason, let retry) = locked {
            eq(reason, "locked", "locked out during backoff")
            check(retry >= 28 && retry <= 30, "remaining retry seconds (\(retry))")
        } else {
            check(false, "expected locked outcome")
        }
        eq(auth.verify(proofBase64: goodProof, nonce: nonce, source: "peer-b", nowMs: 35_000), .ok, "accepted after lockout")

        // Single-use audio token.
        let tok = auth.issueAudioToken(sessionID: "sess1", nowMs: 5000)
        eq(auth.consumeAudioToken(tok, nowMs: 6000), "sess1", "audio token consumed once")
        check(auth.consumeAudioToken(tok, nowMs: 6001) == nil, "audio token cannot be reused")

        // Minimum password length (8 non-whitespace chars) & pre-auth timeout accounting.
        var rejectedShort = false
        do { _ = try auth.setPassword("   1234567  ") } catch { rejectedShort = true }
        check(rejectedShort, "setPassword rejects < 8 non-whitespace chars")
        eq(try auth.setPassword("  GoodPass9  "), "GoodPass9", "setPassword trims and accepts >= 8 chars")

        for i in 1...5 {
            auth.recordFailure(source: "peer-timeout", nowMs: Double(100_000 + i))
        }
        let afterTimeouts = auth.verify(proofBase64: Data(repeating: 0, count: 32).base64EncodedString(),
                                        nonce: nonce, source: "peer-timeout", nowMs: 101_000)
        if case .denied(let reason, let retry) = afterTimeouts {
            eq(reason, "locked", "5 recorded pre-auth timeouts trigger source lockout")
            check(retry >= 28 && retry <= 30, "timeout lockout retry seconds (\(retry))")
        } else {
            check(false, "expected locked outcome after 5 timeouts")
        }
    }

    section("Protocol security helpers: HostRateControl, WS header trust, FsServer query, upload names") {
        // 1. Delay-based AIMD rate control (cut on q > 45 ms, probe under load, calm climb to beforeCut).
        let rc = HostRateControl(start: 6000, cap: 20_000, fps: 60, nowSec: 0.0)
        eq(rc.window(), 4, "default window before first RTT sample")
        // Seed baseline minRTT = 10 ms.
        for i in 0..<4 {
            rc.onAck(nowSec: 0.1 * Double(i + 1), rttSec: 0.010, sizeBytes: 5000)
        }
        eq(rc.window(), 3, "low-RTT window clamps to floor 3")
        // Probe upward when usage > 60% of 6000 kbps (> 225 KB over 0.5 s) at low queue delay.
        rc.noteSent(bytes: 320_000)
        let probed = rc.tick(nowSec: 0.6)
        check((probed ?? 0) > 6000, "probes bitrate upward under load (\(String(describing: probed)))")
        let peakBeforeCut = rc.kbps

        // Induce high queueing delay (120 ms RTT vs 10 ms minRTT) so EMA q > 45 ms.
        for i in 0..<8 {
            rc.onAck(nowSec: 0.7 + 0.05 * Double(i), rttSec: 0.120, sizeBytes: 2000)
        }
        let cut = rc.tick(nowSec: 1.2)
        check(cut != nil && rc.kbps < peakBeforeCut, "high queueing delay cuts bitrate (\(rc.kbps) < \(peakBeforeCut))")
        let afterCut = rc.kbps

        // Decay EMA queue delay cleanly with steady low-RTT acks, then verify 3 s calm climbs back to beforeCut.
        for i in 0..<16 {
            rc.onAck(nowSec: 1.25 + 0.02 * Double(i), rttSec: 0.010, sizeBytes: 1000)
        }
        var t = 1.8
        for _ in 0..<9 {
            rc.onAck(nowSec: t, rttSec: 0.010, sizeBytes: 1000)
            _ = rc.tick(nowSec: t + 0.01)
            t += 0.6
        }
        check(rc.kbps > afterCut && rc.kbps <= peakBeforeCut,
              "calm recovery climbs toward beforeCut (\(afterCut) < \(rc.kbps) <= \(peakBeforeCut))")

        // High RTT expands window up to cap 12.
        let rcSlow = HostRateControl(start: 6000, cap: 20_000, fps: 60, nowSec: 0.0)
        rcSlow.onAck(nowSec: 0.1, rttSec: 0.250, sizeBytes: 1000)
        eq(rcSlow.window(), 12, "high-RTT window clamps to ceiling 12")

        // 2. WebSocket header trust boundary.
        let rawHeaders = [
            "X-Darpan-Proxy-Secret": "super-secret",
            "Tailscale-User-Login": "spoofed@example.com",
            "X-Forwarded-For": "203.0.113.9",
            "Forwarded": "for=203.0.113.9",
            "User-Agent": "DarpanTest",
        ]
        let untrusted = HostServer.sanitizeWebSocketHeaders(rawHeaders, trustedProxy: false)
        check(untrusted["x-darpan-proxy-secret"] == nil, "proxy secret stripped on untrusted WS")
        check(untrusted["tailscale-user-login"] == nil, "tailscale-user-* stripped on untrusted WS")
        check(untrusted["x-forwarded-for"] == nil && untrusted["forwarded"] == nil, "forwarded headers stripped on untrusted WS")
        eq(untrusted["user-agent"], "DarpanTest", "normal headers preserved")

        let trusted = HostServer.sanitizeWebSocketHeaders(rawHeaders, trustedProxy: true)
        check(trusted["x-darpan-proxy-secret"] == nil, "proxy secret ALWAYS stripped even on trusted WS")
        eq(trusted["tailscale-user-login"], "spoofed@example.com", "tailscale-user-* preserved on trusted proxy WS")
        eq(trusted["x-forwarded-for"], "203.0.113.9", "x-forwarded-for preserved on trusted proxy WS")

        // 3. FsServer application/x-www-form-urlencoded query decoder (+ -> space, %2B -> literal +).
        let q = FsServer.decodeQuery("path=/tmp/my+folder/c%2B%2B+guide.txt&exists=rename")
        eq(q?["path"], "/tmp/my folder/c++ guide.txt", "decodeQuery maps + to space and %2B to literal +")
        eq(q?["exists"], "rename", "decodeQuery parses subsequent params")

        // 4. Legacy /ws upload filename sanitizer.
        eq(HostUploadName.sanitize("C:\\evil\\..\\report\0\u{07}.pdf"), "report.pdf", "strips drive/backslashes/NUL/ctrl")
        eq(HostUploadName.sanitize(".."), "file", "dotdot replaced with file")
        eq(HostUploadName.sanitize("///"), "file", "slashes replaced with file")
        let longEmoji = String(repeating: "😀", count: 80) // 320 UTF-8 bytes
        let clamped = HostUploadName.sanitize(longEmoji)
        check(clamped.utf8.count <= 200 && clamped.utf8.count >= 196, "UTF-8 clamp preserves multibyte chars (\(clamped.utf8.count) B)")
    }

    section("InputInjector: geometry, key map, wheel negation, surrogate-safe UTF-16 chunks") {
        let bounds = CGRect(x: 1440, y: 100, width: 1920, height: 1080)
        let topLeft = InputInjector.mapPoint(x: 0, y: 0, streamWidth: 3840, streamHeight: 2160, displayBounds: bounds)
        check(abs(topLeft.x - 1440.25) < 0.5 && abs(topLeft.y - 100.25) < 0.5, "origin mapped onto offset Retina display")
        let bottomRight = InputInjector.mapPoint(x: 99_999, y: 99_999, streamWidth: 3840, streamHeight: 2160, displayBounds: bounds)
        check(bottomRight.x <= bounds.maxX && bottomRight.y <= bounds.maxY, "out-of-range pointer clamped to display")

        eq(InputInjector.codeToVirtualKey["KeyA"], 0x00, "KeyA virtual keycode")
        eq(InputInjector.codeToVirtualKey["Enter"], 0x24, "Enter virtual keycode")
        eq(InputInjector.codeToVirtualKey["MetaLeft"], 0x37, "MetaLeft virtual keycode")
        eq(InputInjector.mediaKeyTypes["AudioVolumeUp"], 0, "AudioVolumeUp NX_KEYTYPE")
        eq(InputInjector.mediaKeyTypes["MediaPlayPause"], 16, "MediaPlayPause NX_KEYTYPE")

        var rem = CGPoint.zero
        let (w1, w2) = InputInjector.wheelDeltas(dx: 120, dy: 120, remainder: &rem)
        eq(w1, -50, "wheel dy=120 negated to -50 px")
        eq(w2, -50, "wheel dx=120 negated to -50 px")
        var subRem = CGPoint.zero
        var totalSub: Int32 = 0
        for _ in 0..<6 { totalSub += InputInjector.wheelDeltas(dx: 0, dy: 1, remainder: &subRem).wheel1 }
        check(totalSub <= -2, "sub-pixel wheel remainders accumulate (\(totalSub))")

        // Surrogate-pair boundary safety: 19 ASCII + 1 emoji (2 UTF-16 units) = 21 units → must NOT split surrogate pair!
        let text = String(repeating: "a", count: 19) + "😀" + "bc"
        let chunks = InputInjector.utf16Chunks(text, maxUnits: 20)
        eq(chunks.count, 2, "split into 2 chunks")
        eq(chunks[0].count, 19, "first chunk stops before high surrogate")
        eq(chunks[1].count, 4, "second chunk keeps surrogate pair intact + trailing chars")
        for c in chunks {
            if let last = c.last {
                check(!(last >= 0xD800 && last <= 0xDBFF), "no chunk ends with a lone high surrogate")
            }
        }
        let rejoined = chunks.flatMap { $0 }
        eq(String(decoding: rejoined, as: UTF16.self), text, "UTF-16 chunks round-trip exactly")

        let dry = InputInjector(dryRun: true)
        dry.key(code: "ShiftLeft", down: true)
        dry.key(code: "KeyA", down: true)
        dry.button(0, down: true, x: 10, y: 10, streamWidth: 640, streamHeight: 360, displayBounds: bounds)
        check(dry.currentFlags.contains(.maskShift), "Shift tracked in dry-run flags")
        check(dry.heldKeys.contains(0x00) && dry.heldButtons.contains(0), "held key and button tracked")
        dry.releaseAll()
        check(dry.heldKeys.isEmpty && dry.heldButtons.isEmpty && dry.currentFlags.isEmpty, "releaseAll clears all state")
    }

    section("H264Encoder -> DarpanCore.H264Decoder round-trip (luma PSNR > 30 dB)") {
        let w = 640, h = 360, count = 15
        var refs: [CVPixelBuffer] = []
        for i in 0..<count {
            guard let pb = SyntheticCapture.renderPattern(width: w, height: h, frame: i) else {
                check(false, "render synthetic frame \(i)"); return
            }
            refs.append(pb)
        }

        let encLock = NSLock()
        var encoded: [(Data, Bool, UInt64)] = []
        let enc = try H264Encoder(width: w, height: h, fps: 30, kbps: 8000) { data, isKey, capUs, _ in
            encLock.lock(); encoded.append((data, isKey, capUs)); encLock.unlock()
        }
        for (i, pb) in refs.enumerated() {
            enc.encode(pb, pts: CMTime(value: CMTimeValue(i), timescale: 30), captureUs: UInt64(1_000_000 + i * 33_333))
            // Pace slightly so mailbox does not coalesce frames inside this deterministic quality check.
            enc.flush()
        }
        enc.flush()
        let hw = enc.isHardwareAccelerated
        enc.invalidate()

        eq(encoded.count, count, "encoded frame count")
        guard let first = encoded.first else { return }
        check(first.1 == true, "first frame is IDR keyframe")
        let firstAU = AnnexB.accessUnit(first.0)
        check(firstAU.sps != nil && firstAU.pps != nil, "in-band SPS+PPS on keyframe")

        let decCollector = Collector()
        let dec = H264Decoder { decCollector.add($0, $1, $2) }
        for (i, item) in encoded.enumerated() {
            let hdr = VideoHeader(flags: item.1 ? VideoHeader.flagKey : 0, stream: 1, seq: UInt32(i), captureUs: item.2)
            let res = item.0.withUnsafeBytes { dec.decode(hdr, payload: $0) }
            eq(res, .submitted, "decode frame \(i) submitted")
        }
        dec.invalidate()

        eq(decCollector.frames.count, count, "decoded all frames")
        check(decCollector.frames.allSatisfy { $0.2 == noErr && $0.1 != nil }, "zero decode errors")
        if let lastImg = decCollector.frames.last?.1 {
            let psnr = bgraToYuvLumaPSNR(reference: refs[count - 1], decoded: lastImg)
            print(String(format: "  H264Encoder (%@) -> H264Decoder luma PSNR: %.2f dB", hw ? "hardware" : "software", psnr))
            check(psnr > 30.0, String(format: "luma PSNR > 30 dB (got %.2f dB)", psnr))
        }
    }

    section("AudioEncoder (Opus) -> DarpanCore.OpusDecoder round-trip & silence gate") {
        let pktLock = NSLock()
        var packets: [(Data, UInt32, Bool)] = []
        guard let enc = AudioEncoder(output: { opus, slot, afterSilence, _ in
            pktLock.lock(); packets.append((opus, slot, afterSilence)); pktLock.unlock()
        }) else {
            check(false, "AudioEncoder available"); return
        }
        check(enc.preSkip > 0, "preSkip > 0 (\(enc.preSkip))")

        let silence = [Float](repeating: 0, count: AudioEncoder.frameSamples)
        for _ in 0..<10 { enc.push(left: silence, right: silence) }
        enc.flush()
        eq(packets.count, 0, "digital silence emits 0 packets")

        // 50 frames (500 ms) of 440 Hz stereo sine wave
        var idx = 0
        for _ in 0..<50 {
            var l = [Float](repeating: 0, count: AudioEncoder.frameSamples)
            for i in 0..<AudioEncoder.frameSamples {
                l[i] = Float(0.4 * sin(2.0 * .pi * 440.0 * Double(idx) / 48_000.0))
                idx += 1
            }
            enc.push(left: l, right: l)
        }
        enc.flush()
        let firstBurstCount = packets.count
        check(firstBurstCount >= 45, "encoded burst (\(firstBurstCount) packets)")
        check(packets.first?.2 == true, "first packet after silence sets FIRST flag")

        // Decode through DarpanCore.OpusDecoder and verify 440 Hz pitch + amplitude.
        guard let dec = OpusDecoder() else { check(false, "OpusDecoder available"); return }
        var decoded: [Float] = []
        for p in packets {
            if let s = p.0.withUnsafeBytes({ dec.decode($0) }) { decoded.append(contentsOf: s) }
        }
        check(decoded.count / 2 >= 20_000, "decoded stereo frames (\(decoded.count / 2))")
        var crossings = 0
        var prev: Float = 0
        for i in stride(from: 0, to: decoded.count, by: 2) {
            if prev < 0 && decoded[i] >= 0 { crossings += 1 }
            prev = decoded[i]
        }
        let hz = Double(crossings) / (Double(decoded.count / 2) / 48_000.0)
        check(abs(hz - 440.0) < 10.0, String(format: "Opus round-trip pitch ~440 Hz (got %.1f Hz)", hz))
        check((decoded.map { abs($0) }.max() ?? 0) > 0.25, "Opus round-trip level preserved")

        // Re-enter silence, then start a second burst: the first emitted packet of the second burst must also set FIRST.
        for _ in 0..<10 { enc.push(left: silence, right: silence) }
        enc.flush()
        let countAfterSilence = packets.count
        for _ in 0..<20 {
            var l = [Float](repeating: 0, count: AudioEncoder.frameSamples)
            for i in 0..<AudioEncoder.frameSamples {
                l[i] = Float(0.4 * sin(2.0 * .pi * 440.0 * Double(idx) / 48_000.0))
                idx += 1
            }
            enc.push(left: l, right: l)
        }
        enc.flush()
        check(packets.count > countAfterSilence, "second burst emitted packets")
        if packets.count > countAfterSilence {
            check(packets[countAfterSilence].2 == true, "first packet of second burst after silence sets FIRST flag")
        }
    }

    section("WebAssets: embedded linux/web/ loader + RFC 1952 gzip") {
        let webDir = URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent() // SelfTest
            .deletingLastPathComponent() // Sources
            .deletingLastPathComponent() // mac
            .deletingLastPathComponent() // repo root
            .appendingPathComponent("linux/web", isDirectory: true)
            .standardized
        let assets = WebAssets(directory: webDir)
        check(assets.count >= 2, "loaded web assets (\(assets.count))")
        let index = assets.asset(for: "/")
        check(index != nil, "serves / -> index.html")
        check(index?.contentType.hasPrefix("text/html") == true, "index.html MIME")
        let appJS = assets.asset(for: "/app.js")
        check(appJS != nil, "serves /app.js")
        if let gz = appJS?.gzip {
            check(gz.count >= 10 && gz[0] == 0x1F && gz[1] == 0x8B, "app.js pre-compressed with RFC 1952 gzip magic")
            check(gz.count < (appJS?.data.count ?? 0), "gzip reduces size (\(gz.count) < \(appJS?.data.count ?? 0))")
        } else {
            check(false, "expected gzip buffer for app.js")
        }
        check(assets.asset(for: "/../etc/passwd") == nil, "path traversal refused")
    }

    section("Loopback E2E: DarpanHost (SyntheticCapture) <-> DarpanCore.Client + /api/info + web + /fs/* + /audio") {
        let tmpRoot = FileManager.default.temporaryDirectory.appendingPathComponent("darpan-host-e2e-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: tmpRoot, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: tmpRoot) }

        let webDir = URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent().deletingLastPathComponent()
            .deletingLastPathComponent().deletingLastPathComponent()
            .appendingPathComponent("linux/web", isDirectory: true).standardized

        let pw = "E2E-TEST-PASS-210"
        let host = HostController(
            auth: HostAuth(ephemeralPassword: pw),
            useTailnet: false,
            synthetic: true,
            syntheticSize: (640, 360),
            webAssetsDirectory: webDir,
            inboxPath: tmpRoot.appendingPathComponent("inbox").path)
        defer { host.stopSharing() }

        var boundPort: UInt16 = 0
        var startErr: Error?
        var started = false
        host.startSharing(port: 0) { res in
            switch res {
            case .success(let p): boundPort = p
            case .failure(let e): startErr = e
            }
            started = true
        }
        check(waitUntil(timeout: 5) { started }, "host listener started")
        check(startErr == nil && boundPort > 0, "bound ephemeral loopback port \(boundPort)")
        guard boundPort > 0 else { return }

        let originStr = "http://127.0.0.1:\(boundPort)"
        let originURL = URL(string: originStr)!

        // 1. GET /api/info + CSP headers
        if let (code, hdrs, data) = httpGetSync(originURL.appendingPathComponent("api/info")) {
            eq(code, 200, "/api/info status 200")
            let info = (try? JSONSerialization.jsonObject(with: data)) as? [String: Any]
            eq(info?["app"] as? String, "darpan", "/api/info app")
            eq(info?["os"] as? String, "macos", "/api/info os == macos")
            eq(info?["ver"] as? String, DarpanVersion.string, "/api/info version")
            let csp = hdrs.first { ($0.key as? String)?.lowercased() == "content-security-policy" }?.value as? String
            check(csp?.contains("frame-ancestors 'none'") == true, "/api/info includes CSP header")
        } else {
            check(false, "GET /api/info succeeded")
        }

        // 2. GET / (embedded browser client) + ETag 304 + security headers
        if let (code, hdrs, data) = httpGetSync(originURL) {
            eq(code, 200, "GET / status 200")
            let html = String(data: data, encoding: .utf8) ?? ""
            check(html.contains("Darpan"), "GET / returns embedded web client HTML")
            let xfo = hdrs.first { ($0.key as? String)?.lowercased() == "x-frame-options" }?.value as? String
            eq(xfo, "DENY", "X-Frame-Options: DENY")
            if let etag = hdrs.first(where: { ($0.key as? String)?.lowercased() == "etag" })?.value as? String {
                if let (c304, _, _) = httpGetSync(originURL, headers: ["If-None-Match": etag]) {
                    eq(c304, 304, "If-None-Match returns 304")
                }
            } else {
                check(false, "GET / includes ETag")
            }
        } else {
            check(false, "GET / succeeded")
        }

        let addr = try HostAddress(parsing: originStr)

        // 3. Wrong password rejected
        let badSink = TestVideoSink()
        let badDel = TestClientDelegate()
        let badClient = Client(address: addr, sink: badSink)
        badClient.delegate = badDel
        badClient.connect(password: "wrong-password", saved: nil)
        check(waitUntil(timeout: 5) {
            if case .failed(.wrongPassword) = badDel.state { return true }
            return false
        }, "wrong password rejected with .wrongPassword (got \(badDel.state))")
        badClient.disconnect()

        // 4. Full authenticated session: video + acks + cursor + modes + /fs/* + /audio + diag
        let sink = TestVideoSink()
        let audioSink = TestAudioSink()
        let del = TestClientDelegate()
        let diagLock = NSLock()
        var diagLines: [String] = []
        let client = Client(address: addr, sink: sink, diag: { line in
            diagLock.lock(); diagLines.append(line); diagLock.unlock()
        })
        client.delegate = del
        client.connect(password: pw, saved: nil)
        check(waitUntil(timeout: 6) { del.state == .connected && del.welcome != nil }, "client authenticated & connected")
        guard del.state == .connected else { client.disconnect(); return }

        check(del.welcome?.caps.contains("fs") == true, "ok.caps includes fs")
        check(del.welcome?.caps.contains("audio") == true, "ok.caps includes audio")
        check(waitUntil(timeout: 4) { del.modes != nil && del.cursor != nil && del.clipboard != nil },
              "received modes, cursor, and initial clipboard")
        check(del.modes?.fitScales.isEmpty == true, "macOS host omits fit_scales")
        check((del.cursor?.png?.isEmpty == false), "received initial cursor PNG")

        // Video streaming + automatic per-frame acks
        client.setVideoActive(true)
        check(waitUntil(timeout: 8) { sink.count >= 3 }, "decoded >= 3 live H.264 frames (got \(sink.count))")
        eq(sink.lastSize.0, 640, "decoded frame width 640")
        eq(sink.lastSize.1, 360, "decoded frame height 360")
        let statsLine = client.takeStats().logLine()
        check(statsLine.contains("api=") && statsLine.contains("frames="), "stats logLine includes api & frames: \(statsLine)")

        // Audio streaming over /audio
        client.setAudio(true, sink: audioSink)
        check(waitUntil(timeout: 6) { audioSink.packets >= 3 }, "received >= 3 decoded Opus audio packets (got \(audioSink.packets))")
        client.setAudio(false, sink: nil)

        // /fs/* round-trip through DarpanCore.FSClient
        client.requestFiles()
        check(waitUntil(timeout: 4) { del.filesAccess != nil }, "received /fs/ bearer token")
        if let access = del.filesAccess {
            let fsc = FSClient(origin: originURL, access: access, proxy: nil)
            let remoteDir = tmpRoot.appendingPathComponent("remote-sub").path
            let localSrc = tmpRoot.appendingPathComponent("upload-src.bin")
            let payload = Data((0..<8192).map { UInt8($0 & 0xFF) })
            try payload.write(to: localSrc)

            var mkdirRes: Result<String, FSError>?
            fsc.mkdir(remoteDir) { r in DispatchQueue.main.async { mkdirRes = r } }
            check(waitUntil(timeout: 5) { mkdirRes != nil }, "POST /fs/mkdir completed")
            eq(try? mkdirRes?.get(), remoteDir, "mkdir created target dir")

            let remoteFile = remoteDir + "/sample.bin"
            var putRes: Result<String, FSError>?
            fsc.upload(localSrc, to: remoteFile, exists: "fail", progress: { _ in }) { r in DispatchQueue.main.async { putRes = r } }
            check(waitUntil(timeout: 5) { putRes != nil }, "PUT /fs/file completed")
            eq(try? putRes?.get(), remoteFile, "PUT created file")

            // Conflict check: exists=fail -> 409 exists
            var conflictRes: Result<String, FSError>?
            fsc.upload(localSrc, to: remoteFile, exists: "fail", progress: { _ in }) { r in DispatchQueue.main.async { conflictRes = r } }
            check(waitUntil(timeout: 5) { conflictRes != nil }, "PUT conflict completed")
            if case .failure(.host("exists", status: 409)) = conflictRes {
                check(true, "exists=fail returned 409 exists")
            } else {
                check(false, "expected 409 exists, got \(String(describing: conflictRes))")
            }

            // Rename conflict: exists=rename -> sample (1).bin
            var renameRes: Result<String, FSError>?
            fsc.upload(localSrc, to: remoteFile, exists: "rename", progress: { _ in }) { r in DispatchQueue.main.async { renameRes = r } }
            check(waitUntil(timeout: 5) { renameRes != nil }, "PUT exists=rename completed")
            eq(try? renameRes?.get(), remoteDir + "/sample (1).bin", "exists=rename created unique name")

            // GET /fs/list
            var listRes: Result<FSClient.Listing, FSError>?
            fsc.list(remoteDir, deep: false) { r in DispatchQueue.main.async { listRes = r } }
            check(waitUntil(timeout: 5) { listRes != nil }, "GET /fs/list completed")
            let names = (try? listRes?.get().entries.map(\.name)) ?? []
            check(names.contains("sample.bin") && names.contains("sample (1).bin"), "list returned uploaded files (\(names))")

            // GET /fs/file full download + Range/If-Range resume
            let dlFull = tmpRoot.appendingPathComponent("dl-full.bin")
            var dlRes: Result<URL, FSError>?
            var dlEtag: String?
            fsc.download(remoteFile, to: dlFull, progress: { _, _ in }) { r, etag in
                DispatchQueue.main.async { dlRes = r; dlEtag = etag }
            }
            check(waitUntil(timeout: 5) { dlRes != nil }, "GET /fs/file full completed")
            eq(try? Data(contentsOf: dlFull), payload, "full download matches uploaded bytes")
            check(dlEtag != nil, "GET /fs/file returned ETag")

            // Seed half-downloaded .darpan-part file and resume via Range + If-Range
            let dlResume = tmpRoot.appendingPathComponent("dl-resume.bin")
            let partFile = FSClient.partialFile(for: dlResume)
            try payload.prefix(4096).write(to: partFile)
            var resumeRes: Result<URL, FSError>?
            fsc.download(remoteFile, to: dlResume, resume: dlEtag, progress: { _, _ in }) { r, _ in
                DispatchQueue.main.async { resumeRes = r }
            }
            check(waitUntil(timeout: 5) { resumeRes != nil }, "GET /fs/file Range resume completed")
            eq(try? Data(contentsOf: dlResume), payload, "Range/If-Range resumed download matches uploaded bytes")

            // Space + literal `+` filename round-trip AND browser-style `+`-encoded query + 416 Content-Range.
            let spacedRemote = remoteDir + "/my file + test.bin"
            var spacedPut: Result<String, FSError>?
            fsc.upload(localSrc, to: spacedRemote, exists: "fail", progress: { _ in }) { r in DispatchQueue.main.async { spacedPut = r } }
            check(waitUntil(timeout: 5) { spacedPut != nil }, "PUT /fs/file with spaces and + completed")
            eq(try? spacedPut?.get(), spacedRemote, "PUT preserved spaces and + in filename")

            var qsAllowed = CharacterSet.alphanumerics
            qsAllowed.insert(charactersIn: "/-._~")
            let plusEncoded = (spacedRemote.addingPercentEncoding(withAllowedCharacters: qsAllowed) ?? spacedRemote)
                .replacingOccurrences(of: "%20", with: "+")
            if let plusURL = URL(string: "\(originStr)/fs/file?path=\(plusEncoded)"),
               let (cPlus, _, dPlus) = httpGetSync(plusURL, headers: ["Authorization": "Bearer \(access.token)"]) {
                eq(cPlus, 200, "GET /fs/file with URLSearchParams '+' spaces returns 200")
                eq(dPlus, payload, "GET /fs/file with '+' spaces returns exact file bytes")
            } else {
                check(false, "GET /fs/file with '+' spaces succeeded")
            }
            if let rangeURL = URL(string: "\(originStr)/fs/file?path=\(plusEncoded)"),
               let (c416, h416, _) = httpGetSync(rangeURL, headers: [
                   "Authorization": "Bearer \(access.token)",
                   "Range": "bytes=999999-",
               ]) {
                eq(c416, 416, "out-of-range GET returns 416")
                let cr = h416.first { ($0.key as? String)?.lowercased() == "content-range" }?.value as? String
                eq(cr, "bytes */\(payload.count)", "416 includes RFC 9110 Content-Range: bytes */<size>")
            } else {
                check(false, "GET /fs/file 416 check succeeded")
            }
        }

        client.setVideoActive(false)
        client.disconnect()
        _ = waitUntil(timeout: 2) { host.sessions.isEmpty }
        eq(host.sessions.count, 0, "host session list returns to empty after disconnect")
        diagLock.lock()
        let diags = diagLines
        diagLock.unlock()
        check(diags.contains { $0.hasPrefix("connect:") }, "diag logged connect: \(diags)")
        check(diags.contains("ws ready"), "diag logged ws ready: \(diags)")
        check(diags.contains { $0.hasPrefix("connected:") }, "diag logged connected: \(diags)")
        check(diags.contains { $0.hasPrefix("stream:") && $0.contains("api=") }, "diag logged stream with api: \(diags)")
        check(diags.contains("disconnect: user"), "diag logged user disconnect: \(diags)")
    }

    section("menu bar template icon") {
        let icon = StatusBarIcon.make(accessibilityDescription: "Darpan")
        check(icon.isTemplate, "status bar icon is a macOS template image")
        eq(icon.size, StatusBarIcon.pointSize, "status bar icon uses 18x18 pt menu bar size")
        eq(icon.accessibilityDescription, "Darpan", "status bar icon preserves accessibility description")

        let px = 36
        var rgba = [UInt8](repeating: 0, count: px * px * 4)
        let ok: Bool = rgba.withUnsafeMutableBytes { buf in
            guard let ctx = CGContext(
                data: buf.baseAddress,
                width: px,
                height: px,
                bitsPerComponent: 8,
                bytesPerRow: px * 4,
                space: CGColorSpaceCreateDeviceRGB(),
                bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue
            ) else { return false }
            StatusBarIcon.draw(in: ctx, rect: CGRect(x: 0, y: 0, width: px, height: px))
            return true
        }
        check(ok, "status bar icon renders into a 2x RGBA bitmap")
        let opaquePixels = stride(from: 3, to: rgba.count, by: 4).reduce(0) { $0 + (rgba[$1] > 128 ? 1 : 0) }
        // Crisp silhouette should fill a balanced fraction of the 36x36 box (neither empty nor solid).
        check(opaquePixels > 200 && opaquePixels < 900, "balanced icon coverage at 2x Retina (\(opaquePixels) px)")
        eq(rgba[3], 0, "corner remains transparent")
    }
}
