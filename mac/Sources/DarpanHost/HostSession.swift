import DarpanCore
import Darwin
import Foundation

/// Read-only view of a connected viewer session for the Share tab and status menu.
public struct HostSessionSummary: Identifiable, Equatable {
    public let id: String
    public let clientName: String
    public let source: String
    public let watching: Bool
    public let connectedAt: Date

    public init(id: String, clientName: String, source: String, watching: Bool, connectedAt: Date) {
        self.id = id
        self.clientName = clientName
        self.source = source
        self.watching = watching
        self.connectedAt = connectedAt
    }
}

/// Delay-based AIMD rate controller matching `linux/darpan/session.py` `RateControl`.
/// Drops bitrate on queueing delay (`q > 45 ms`), probes upward when content uses the budget,
/// and climbs back to `beforeCut` after 3 s of calm so a single Wi-Fi hiccup never sticks.
public final class HostRateControl {
    public static let calmSeconds: Double = 3.0

    public private(set) var cap: Int
    public private(set) var kbps: Int
    public private(set) var floor: Int
    public private(set) var fps: Int
    public private(set) var minRTT: Double?
    public private(set) var q: Double = 0.0

    private var rttWindow: [(t: Double, rtt: Double)] = []
    private var sentBytes: Int = 0
    private var acks: Int = 0
    private var beforeCut: Int
    private var lastTick: Double
    private var calmSince: Double

    public init(start: Int, cap: Int, fps: Int, nowSec: Double = Clock.nowMs() / 1000.0) {
        self.cap = max(500, cap)
        self.kbps = min(max(500, start), self.cap)
        self.floor = min(1500, self.cap)
        self.fps = max(1, min(120, fps))
        self.beforeCut = self.kbps
        self.lastTick = nowSec
        self.calmSince = nowSec
    }

    public func reconfigure(cap newCap: Int, fps newFps: Int) {
        cap = max(500, newCap)
        floor = min(1500, cap)
        fps = max(1, min(120, newFps))
        kbps = min(kbps, cap)
        beforeCut = min(beforeCut, cap)
    }

    public func noteSent(bytes: Int) {
        sentBytes += max(0, bytes)
    }

    public func onAck(nowSec: Double, rttSec: Double, sizeBytes: Int) {
        let rtt = max(0.0, rttSec)
        while let last = rttWindow.last, last.rtt >= rtt {
            rttWindow.removeLast()
        }
        rttWindow.append((nowSec, rtt))
        while let first = rttWindow.first, nowSec - first.t > 10.0 {
            rttWindow.removeFirst()
        }
        let best = rttWindow.first?.rtt ?? rtt
        minRTT = best
        let serialTime = Double(sizeBytes) * 8.0 / (Double(max(500, kbps)) * 1000.0)
        let sampleQ = max(0.0, rtt - best - serialTime)
        q += 0.25 * (sampleQ - q)
        acks += 1
    }

    /// Periodic 0.5 s tick; returns the new bitrate (kbps) only when it changed.
    @discardableResult
    public func tick(nowSec: Double) -> Int? {
        let dt = nowSec - lastTick
        guard dt >= 0.5 else { return nil }
        let usedKbps = Double(sentBytes) * 8.0 / dt / 1000.0
        sentBytes = 0
        lastTick = nowSec
        if acks == 0 {
            q = 0.0
        }
        acks = 0
        let old = kbps
        if q >= 0.010 {
            calmSince = nowSec
        }
        if q > 0.045 {
            beforeCut = kbps
            kbps = max(floor, Int(Double(kbps) * 0.7))
        } else if q < 0.010 {
            if usedKbps > 0.6 * Double(kbps) {
                kbps = min(cap, Int(Double(kbps) * 1.15) + 250)
            } else if nowSec - calmSince >= Self.calmSeconds {
                kbps = max(kbps, min(cap, min(beforeCut, Int(Double(kbps) * 1.15) + 250)))
            }
        }
        return kbps != old ? kbps : nil
    }

    /// Dynamic in-flight frame window (3…12 frames).
    public func window() -> Int {
        guard let best = minRTT else { return 4 }
        return max(3, min(12, Int(ceil(best * Double(fps))) + 2))
    }
}

/// Sanitizes untrusted legacy `/ws` (`fput`) upload filenames (`\` -> `/`, basename, strip control/NUL, ≤200 UTF-8 bytes).
public enum HostUploadName {
    public static func sanitize(_ raw: String) -> String {
        let normalized = raw.replacingOccurrences(of: "\\", with: "/")
        let base = (normalized as NSString).lastPathComponent
        let strippedScalars = base.unicodeScalars.filter { s in
            let v = s.value
            return v >= 0x20 && v != 0x7F && s != "/"
        }
        var cleaned = String(String.UnicodeScalarView(strippedScalars)).trimmingCharacters(in: .whitespacesAndNewlines)
        if cleaned.utf8.count > 200 {
            var truncated = ""
            var used = 0
            for ch in cleaned {
                let sz = ch.utf8.count
                if used + sz > 200 { break }
                truncated.append(ch)
                used += sz
            }
            cleaned = truncated.trimmingCharacters(in: .whitespacesAndNewlines)
        }
        if cleaned.isEmpty || cleaned == "." || cleaned == ".." { return "file" }
        return cleaned
    }
}

/// One `/ws` viewer session speaking `PROTOCOL.md` v1.
/// All mutable session state runs strictly on the coordinator's serial `queue`.
final class HostSession {
    static let maxAudioPendingBytes = 32 * 1024
    static let maxLegacyUploads = 8
    static let defaultAutoCapKbps = 40_000
    static let defaultStartKbps = 12_000

    let id: String
    let ws: HostWebSocket
    let nonce: Data
    let connectedAt = Date()

    var authed = false
    var closed = false
    var clientName = "Viewer"
    var clientCaps: Set<String> = []
    var watching = false
    var fps = 60
    var kbps = 0
    var selectedMonitor: String?

    // Video stream & AIMD state
    var streamID: UInt16 = 0
    var seq: UInt32 = 0
    var needsKeyFrame = true
    var inflight: [UInt32: (sentMs: Double, bytes: Int)] = [:]
    var rttMs: Double = 0
    var rateControl = HostRateControl(start: defaultStartKbps, cap: defaultAutoCapKbps, fps: 60)
    var framesSent = 0
    var bytesSent = 0
    var encodeMsAccum = 0.0
    var lastKeyRequestMs: Double = -1e9
    var pendingKeyTimer: DispatchSourceTimer?
    var statsTimer: DispatchSourceTimer?
    var watchdogTimer: DispatchSourceTimer?
    var authTimer: DispatchSourceTimer?

    // Cursor cache (ids whose PNG has already been sent to this session)
    var cursorsSent = Set<Int>()

    // Optional `/audio` WebSocket
    var audioWS: HostWebSocket?
    var audioNeedsFirst = true

    // Legacy `/ws` file uploads (PROTOCOL.md §7.2)
    struct LegacyUpload {
        let fd: Int32
        let tmpPath: String
        let targetDir: String
        let cleanName: String
        let total: Int
        var received: Int
    }
    var legacyUploads: [UInt32: LegacyUpload] = [:]

    private weak var host: HostController?
    private let queue: DispatchQueue

    init(ws: HostWebSocket, host: HostController, queue: DispatchQueue) {
        self.id = HostAuth.randomBytes(4).map { String(format: "%02x", $0) }.joined()
        self.ws = ws
        self.nonce = HostAuth.randomBytes(32)
        self.host = host
        self.queue = queue
    }

    var summary: HostSessionSummary {
        HostSessionSummary(id: id, clientName: clientName, source: ws.source, watching: watching, connectedAt: connectedAt)
    }

    func start(hostName: String, kdf: (saltBase64: String, iterations: Int)) {
        // Wire ALL handlers before calling `ws.start()` so pipelined frames are never dropped.
        ws.onText = { [weak self] data in
            self?.queue.async { self?.onText(data) }
        }
        ws.onBinary = { [weak self] data in
            self?.queue.async { self?.onBinary(data) }
        }
        ws.onClose = { [weak self] _ in
            self?.queue.async { self?.ended() }
        }
        ws.start()

        ws.sendJSON([
            "t": "hello",
            "proto": DarpanVersion.proto,
            "app": "darpan",
            "ver": DarpanVersion.string,
            "host": hostName,
            "nonce": nonce.base64EncodedString(),
            "kdf": [
                "alg": "pbkdf2-sha256",
                "salt": kdf.saltBase64,
                "iter": kdf.iterations,
            ],
        ])

        let t = DispatchSource.makeTimerSource(queue: queue)
        t.schedule(deadline: .now() + 10)
        t.setEventHandler { [weak self] in
            guard let self, !self.authed, !self.closed else { return }
            self.host?.auth.recordFailure(source: self.ws.source)
            self.close(code: 4002)
        }
        t.resume()
        authTimer = t
    }

    func sendJSON(_ obj: [String: Any]) {
        guard !closed else { return }
        ws.sendJSON(obj)
    }

    func sendCursor(_ cursor: HostCursor) {
        guard authed, !closed else { return }
        let isNew = cursorsSent.insert(cursor.id).inserted
        ws.sendJSON(cursor.message(full: isNew))
    }

    func announceStream(width: Int, height: Int, fps: Int, api: String) {
        guard authed, !closed else { return }
        streamID = (streamID % 0xFFFF) + 1
        seq = 0
        needsKeyFrame = true
        inflight.removeAll()
        ws.sendJSON([
            "t": "stream",
            "id": Int(streamID),
            "codec": "h264",
            "w": width,
            "h": height,
            "fps": fps,
            "enc": "videotoolbox",
            "api": api,
            "chroma": 420,
        ])
    }

    /// Side-effect-free readiness check: guarantees the first frame of every stream is a keyframe
    /// (`PROTOCOL.md §3.1`) and respects `HostRateControl.window()`.
    func canAcceptVideoFrame(isKey: Bool) -> Bool {
        guard authed, watching, !closed, streamID != 0 else { return false }
        if needsKeyFrame && !isKey { return false }
        let win = rateControl.window()
        if isKey { return inflight.count < win + 2 }
        return inflight.count < win
    }

    func sendVideoFrame(annexB: Data, isKey: Bool, captureUs: UInt64, encodeMs: Double, nowMs: Double) {
        guard authed, watching, !closed, streamID != 0 else { return }
        if needsKeyFrame {
            guard isKey else { return }
            needsKeyFrame = false
        }
        let n = seq
        seq &+= 1
        var msg = VideoHeader(
            flags: isKey ? VideoHeader.flagKey : 0,
            stream: streamID,
            seq: n,
            captureUs: captureUs
        ).bytes
        msg.append(annexB)
        inflight[n] = (nowMs, msg.count)
        rateControl.noteSent(bytes: msg.count)
        ws.sendBinary(msg)
        framesSent += 1
        bytesSent += msg.count
        encodeMsAccum += encodeMs
    }

    func sendAudioPacket(opus: Data, slot: UInt32, afterSilence: Bool, captureUs: UInt64) {
        guard let aws = audioWS, !closed else { return }
        if aws.pendingBytes > Self.maxAudioPendingBytes {
            audioNeedsFirst = true
            return
        }
        let first = afterSilence || audioNeedsFirst
        audioNeedsFirst = false
        var msg = AudioHeader(
            flags: first ? AudioHeader.flagAfterSilence : 0,
            seq: slot,
            captureUs: captureUs
        ).bytes
        msg.append(opus)
        aws.sendBinary(msg)
    }

    func attachAudio(_ socket: HostWebSocket) {
        audioWS?.close(code: 1000)
        audioWS = socket
        audioNeedsFirst = true
        socket.onClose = { [weak self, weak socket] _ in
            self?.queue.async {
                guard let self, let socket, self.audioWS === socket else { return }
                self.audioWS = nil
                self.host?.sessionAudioChanged()
            }
        }
        socket.sendJSON(["t": "ok"])
        host?.sessionAudioChanged()
    }

    func detachAudio(code: UInt16 = 1000) {
        guard let aws = audioWS else { return }
        audioWS = nil
        aws.onClose = nil
        aws.close(code: code)
        host?.sessionAudioChanged()
    }

    func startStreamingTimers() {
        if statsTimer == nil {
            let t = DispatchSource.makeTimerSource(queue: queue)
            t.schedule(deadline: .now() + 1, repeating: 1, leeway: .milliseconds(100))
            t.setEventHandler { [weak self] in
                guard let self, self.authed, self.watching, !self.closed, self.framesSent > 0 else { return }
                let fpsVal = Double(self.framesSent)
                let kbpsVal = Double(self.bytesSent) * 8.0 / 1000.0
                let encAvg = (self.encodeMsAccum / fpsVal * 100.0).rounded() / 100.0
                let reportedRtt = (self.rateControl.minRTT.map { $0 * 1000.0 } ?? self.rttMs)
                self.sendJSON([
                    "t": "stats",
                    "fps": fpsVal,
                    "kbps": kbpsVal.rounded(),
                    "cap_ms": 1.0,
                    "enc_ms": encAvg,
                    "br": self.rateControl.kbps,
                    "win": self.rateControl.window(),
                    "rtt": (reportedRtt * 10.0).rounded() / 10.0,
                    "q": (self.rateControl.q * 1000.0 * 10.0).rounded() / 10.0,
                ])
                self.framesSent = 0
                self.bytesSent = 0
                self.encodeMsAccum = 0
            }
            t.resume()
            statsTimer = t
        }

        if watchdogTimer == nil {
            let w = DispatchSource.makeTimerSource(queue: queue)
            w.schedule(deadline: .now() + .milliseconds(500), repeating: .milliseconds(500), leeway: .milliseconds(50))
            w.setEventHandler { [weak self] in
                guard let self, self.authed, self.watching, !self.closed else { return }
                let nowMs = Clock.nowMs()
                if let oldest = self.inflight.values.map(\.sentMs).min(), nowMs - oldest > 3000 {
                    self.inflight.removeAll()
                    self.host?.requestKeyFrame(from: self)
                }
                if self.rateControl.tick(nowSec: nowMs / 1000.0) != nil {
                    self.host?.rateControlAdjusted()
                }
            }
            w.resume()
            watchdogTimer = w
        }
    }

    func stopStreamingTimers() {
        statsTimer?.cancel(); statsTimer = nil
        watchdogTimer?.cancel(); watchdogTimer = nil
        framesSent = 0
        bytesSent = 0
        encodeMsAccum = 0
    }

    func kick(reason: String = "disconnected by host", code: UInt16 = 4003) {
        guard !closed else { return }
        ws.sendJSON(["t": "bye", "reason": reason])
        close(code: code)
    }

    func close(code: UInt16) {
        guard !closed else { return }
        ws.close(code: code)
        ended()
    }

    private func ended() {
        guard !closed else { return }
        closed = true
        authTimer?.cancel(); authTimer = nil
        pendingKeyTimer?.cancel(); pendingKeyTimer = nil
        stopStreamingTimers()
        if let aws = audioWS {
            audioWS = nil
            aws.onClose = nil
            aws.close(code: 4003)
        }
        for u in legacyUploads.values {
            Darwin.close(u.fd)
            _ = Darwin.unlink(u.tmpPath)
        }
        legacyUploads.removeAll()
        host?.sessionDidEnd(self)
    }

    // MARK: - Message Dispatch

    private func onText(_ data: Data) {
        guard !closed, let msg = (try? JSONSerialization.jsonObject(with: data)) as? [String: Any],
              let type = msg["t"] as? String else { return }

        if !authed {
            if type == "auth" { handleAuth(msg) }
            return
        }

        switch type {
        case "start":
            fps = max(1, min(120, msg["fps"] as? Int ?? 60))
            kbps = max(0, msg["bitrate"] as? Int ?? 0)
            let cap = kbps > 0 ? kbps : Self.defaultAutoCapKbps
            let startBr = kbps > 0 ? kbps : Self.defaultStartKbps
            rateControl = HostRateControl(start: startBr, cap: cap, fps: fps)
            watching = true
            startStreamingTimers()
            host?.sessionStartedWatching(self)

        case "stop":
            watching = false
            stopStreamingTimers()
            inflight.removeAll()
            host?.sessionStoppedWatching(self)

        case "cfg":
            if let f = msg["fps"] as? Int { fps = max(1, min(120, f)) }
            if let b = msg["bitrate"] as? Int { kbps = max(0, b) }
            let cap = kbps > 0 ? kbps : Self.defaultAutoCapKbps
            rateControl.reconfigure(cap: cap, fps: fps)
            host?.sessionUpdatedConfig(self)

        case "kf":
            let now = Clock.nowMs()
            let elapsed = now - lastKeyRequestMs
            if elapsed >= 1000 {
                lastKeyRequestMs = now
                pendingKeyTimer?.cancel(); pendingKeyTimer = nil
                host?.requestKeyFrame(from: self)
            } else if pendingKeyTimer == nil {
                // Never drop a keyframe request inside the 1 s window: serve it once the second is up.
                let delayMs = max(10, Int((1000 - elapsed).rounded(.up)))
                let t = DispatchSource.makeTimerSource(queue: queue)
                t.schedule(deadline: .now() + .milliseconds(delayMs))
                t.setEventHandler { [weak self] in
                    guard let self, !self.closed else { return }
                    self.pendingKeyTimer?.cancel(); self.pendingKeyTimer = nil
                    self.lastKeyRequestMs = Clock.nowMs()
                    self.host?.requestKeyFrame(from: self)
                }
                t.resume()
                pendingKeyTimer = t
            }

        case "ack":
            guard (msg["id"] as? Int) == Int(streamID),
                  let n = (msg["n"] as? NSNumber)?.uint32Value else { return }
            let nowMs = Clock.nowMs()
            if let info = inflight[n] {
                let sampleMs = max(0, nowMs - info.sentMs)
                rttMs = rttMs == 0 ? sampleMs : (rttMs * 0.85 + sampleMs * 0.15)
                rateControl.onAck(nowSec: nowMs / 1000.0, rttSec: sampleMs / 1000.0, sizeBytes: info.bytes)
            }
            inflight = inflight.filter { $0.key > n }
            if needsKeyFrame && canAcceptVideoFrame(isKey: true) {
                host?.requestKeyFrame(from: self)
            }

        case "ping":
            ws.sendJSON([
                "t": "pong",
                "c": msg["c"] ?? 0,
                "s": Int64((Clock.nowMs() * 1000.0).rounded()),
            ])

        case "mm":
            if let x = msg["x"] as? Int, let y = msg["y"] as? Int {
                host?.handlePointerMove(x: x, y: y, session: self)
            }

        case "mb":
            if let b = msg["b"] as? Int, let d = msg["d"] as? Bool {
                host?.handleMouseButton(b, down: d, x: msg["x"] as? Int, y: msg["y"] as? Int, session: self)
            }

        case "wh":
            host?.handleWheel(dx: msg["dx"] as? Int ?? 0, dy: msg["dy"] as? Int ?? 0, session: self)

        case "key":
            if let code = msg["c"] as? String, let d = msg["d"] as? Bool {
                host?.handleKey(code: code, down: d, session: self)
            }

        case "rel":
            host?.handleReleaseInput()

        case "txt":
            if let s = msg["s"] as? String {
                host?.handleText(s)
            }

        case "clip":
            if let text = msg["text"] as? String, text.utf8.count <= HostClipboard.maxBytes {
                host?.handleRemoteClipboard(text, from: self)
            }

        case "modes":
            host?.sendModes(to: self)

        case "monitor":
            if let name = msg["name"] as? String {
                host?.handleMonitorSelect(name: name, session: self)
            }

        case "res":
            if msg["native"] as? Bool == true {
                host?.handleRestoreResolution(session: self)
            } else if let w = msg["w"] as? Int, let h = msg["h"] as? Int {
                host?.handleSetResolution(width: w, height: h, session: self)
            }

        case "fs":
            host?.handleFsRequest(session: self)

        case "audio":
            if msg["on"] as? Bool == true {
                host?.handleAudioOn(session: self)
            } else {
                detachAudio(code: 1000)
            }

        case "fput":
            handleLegacyUploadStart(msg)

        case "fabort":
            if let id = (msg["id"] as? NSNumber)?.uint32Value,
               let u = legacyUploads.removeValue(forKey: id) {
                Darwin.close(u.fd)
                _ = Darwin.unlink(u.tmpPath)
            }

        default:
            break
        }
    }

    private func handleAuth(_ msg: [String: Any]) {
        guard let host else { return }
        authTimer?.cancel(); authTimer = nil

        let proof = msg["proof"] as? String
        switch host.auth.verify(proofBase64: proof, nonce: nonce, source: ws.source) {
        case .denied(let reason, let retry):
            ws.sendJSON(["t": "denied", "reason": reason, "retry": retry])
            close(code: 4001)
            return
        case .ok:
            break
        }

        guard host.canAcceptAuthenticatedSession() else {
            ws.sendJSON(["t": "denied", "reason": "busy", "retry": 5])
            close(code: 4005)
            return
        }

        if let c = msg["client"] as? String, !c.isEmpty {
            clientName = String(c.prefix(120))
        } else if let login = ws.headers["tailscale-user-login"], !login.isEmpty {
            clientName = login
        }
        clientCaps = Set((msg["caps"] as? [Any])?.compactMap { $0 as? String } ?? [])
        authed = true
        host.sessionDidAuthenticate(self)
    }

    // MARK: - Legacy /ws Upload (PROTOCOL.md §7.2)

    private func handleLegacyUploadStart(_ msg: [String: Any]) {
        guard let id = (msg["id"] as? NSNumber)?.uint32Value,
              let total = msg["size"] as? Int, total >= 0,
              legacyUploads[id] == nil,
              legacyUploads.count < Self.maxLegacyUploads else {
            ws.sendJSON(["t": "ferr", "id": msg["id"] ?? 0, "e": "rejected"])
            return
        }
        let cleanName = HostUploadName.sanitize((msg["name"] as? String) ?? "file")
        let inboxDir = host?.inboxPath ?? (NSHomeDirectory() + "/Desktop")
        try? FileManager.default.createDirectory(atPath: inboxDir, withIntermediateDirectories: true)

        let tmpPath = (inboxDir as NSString).appendingPathComponent(".darpan-fput-\(HostAuth.randomBase64URL(9)).part")
        let fd = Darwin.open(tmpPath, O_WRONLY | O_CREAT | O_EXCL | O_CLOEXEC, 0o644)
        guard fd >= 0 else {
            ws.sendJSON(["t": "ferr", "id": Int(id), "e": "can't write"])
            return
        }
        legacyUploads[id] = LegacyUpload(fd: fd, tmpPath: tmpPath, targetDir: inboxDir,
                                         cleanName: cleanName, total: total, received: 0)
        ws.sendJSON(["t": "fok", "id": Int(id)])
        if total == 0 { finishLegacyUpload(id) }
    }

    private func onBinary(_ data: Data) {
        guard authed, !closed, data.count >= 5, data[data.startIndex] == 0x02 else { return }
        let hdr = [UInt8](data.prefix(5))
        let id = UInt32(hdr[1]) << 24 | UInt32(hdr[2]) << 16 | UInt32(hdr[3]) << 8 | UInt32(hdr[4])
        guard var upload = legacyUploads[id] else { return }
        let chunk = data.dropFirst(5)
        // Overflow-safe check against remaining expected bytes.
        guard upload.received <= upload.total && chunk.count <= upload.total - upload.received else {
            legacyUploads.removeValue(forKey: id)
            Darwin.close(upload.fd)
            _ = Darwin.unlink(upload.tmpPath)
            ws.sendJSON(["t": "ferr", "id": Int(id), "e": "too much data"])
            return
        }
        var written = 0
        let ok: Bool = chunk.withUnsafeBytes { raw in
            guard let base = raw.baseAddress else { return true }
            while written < chunk.count {
                let n = Darwin.write(upload.fd, base + written, chunk.count - written)
                if n < 0 {
                    if errno == EINTR { continue }
                    return false
                }
                if n == 0 { return false }
                written += n
            }
            return true
        }
        guard ok else {
            legacyUploads.removeValue(forKey: id)
            Darwin.close(upload.fd)
            _ = Darwin.unlink(upload.tmpPath)
            ws.sendJSON(["t": "ferr", "id": Int(id), "e": "write failed"])
            return
        }
        upload.received += chunk.count
        legacyUploads[id] = upload
        ws.sendJSON(["t": "fack", "id": Int(id), "n": upload.received])
        if upload.received == upload.total {
            finishLegacyUpload(id)
        }
    }

    private func finishLegacyUpload(_ id: UInt32) {
        guard let upload = legacyUploads.removeValue(forKey: id) else { return }
        Darwin.close(upload.fd)

        let ext = (upload.cleanName as NSString).pathExtension
        let stem = (ext.isEmpty || (upload.cleanName.hasPrefix(".") && !upload.cleanName.dropFirst().contains(".")))
            ? upload.cleanName
            : (upload.cleanName as NSString).deletingPathExtension
        let suffix = (stem == upload.cleanName) ? "" : ".\(ext)"

        var finalPath: String?
        for n in 0..<10_000 {
            let candidateName = n == 0 ? upload.cleanName : "\(stem) (\(n))\(suffix)"
            let candidate = (upload.targetDir as NSString).appendingPathComponent(candidateName)
            if Darwin.link(upload.tmpPath, candidate) == 0 {
                _ = Darwin.unlink(upload.tmpPath)
                finalPath = candidate
                break
            }
            let err = errno
            if err != EEXIST {
                if err == EPERM || err == EOPNOTSUPP || err == EMLINK {
                    var st = stat()
                    if Darwin.lstat(candidate, &st) != 0, Darwin.rename(upload.tmpPath, candidate) == 0 {
                        finalPath = candidate
                        break
                    }
                } else {
                    break
                }
            }
        }
        if let finalPath {
            ws.sendJSON(["t": "fdone", "id": Int(id), "path": finalPath])
        } else {
            _ = Darwin.unlink(upload.tmpPath)
            ws.sendJSON(["t": "ferr", "id": Int(id), "e": "failed to save"])
        }
    }
}
