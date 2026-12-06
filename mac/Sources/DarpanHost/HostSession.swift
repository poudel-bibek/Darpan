import DarpanCore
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

/// One `/ws` viewer session speaking `PROTOCOL.md` v1.
/// All mutable session state runs strictly on the coordinator's serial `queue`.
final class HostSession {
    static let maxInFlight = 4
    static let maxAudioPendingBytes = 32 * 1024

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

    // Video stream state
    var streamID: UInt16 = 0
    var seq: UInt32 = 0
    var inflight: [UInt32: Double] = [:]
    var rttMs: Double = 0
    var framesSent = 0
    var bytesSent = 0
    var encodeMsAccum = 0.0
    var lastKeyRequestMs: Double = -1e9
    var pendingKeyTimer: DispatchSourceTimer?
    var statsTimer: DispatchSourceTimer?
    var authTimer: DispatchSourceTimer?

    // Cursor cache (ids whose PNG has already been sent to this session)
    var cursorsSent = Set<Int>()

    // Optional `/audio` WebSocket
    var audioWS: HostWebSocket?
    var audioNeedsFirst = true

    // Legacy `/ws` file uploads (PROTOCOL.md §7.2)
    struct LegacyUpload {
        let handle: FileHandle
        let url: URL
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
        ws.onText = { [weak self] data in
            self?.queue.async { self?.onText(data) }
        }
        ws.onBinary = { [weak self] data in
            self?.queue.async { self?.onBinary(data) }
        }
        ws.onClose = { [weak self] _ in
            self?.queue.async { self?.ended() }
        }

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

    /// Checks sliding ack window; triggers keyframe resync if oldest unacked frame > 3 s.
    func canAcceptVideoFrame(nowMs: Double, isKey: Bool) -> Bool {
        guard authed, watching, !closed, streamID != 0 else { return false }
        if let oldest = inflight.values.min(), nowMs - oldest > 3000 {
            inflight.removeAll()
            host?.requestKeyFrame(from: self)
            return false
        }
        if isKey { return inflight.count < Self.maxInFlight + 2 }
        return inflight.count < Self.maxInFlight
    }

    func sendVideoFrame(annexB: Data, isKey: Bool, captureUs: UInt64, encodeMs: Double, nowMs: Double) {
        guard authed, watching, !closed, streamID != 0 else { return }
        let n = seq
        seq &+= 1
        inflight[n] = nowMs
        var msg = VideoHeader(
            flags: isKey ? VideoHeader.flagKey : 0,
            stream: streamID,
            seq: n,
            captureUs: captureUs
        ).bytes
        msg.append(annexB)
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

    func startStatsTimer() {
        guard statsTimer == nil else { return }
        let t = DispatchSource.makeTimerSource(queue: queue)
        t.schedule(deadline: .now() + 1, repeating: 1, leeway: .milliseconds(100))
        t.setEventHandler { [weak self] in
            guard let self, self.authed, self.watching, !self.closed, self.framesSent > 0 else { return }
            let fpsVal = Double(self.framesSent)
            let kbpsVal = Double(self.bytesSent) * 8.0 / 1000.0
            let encAvg = (self.encodeMsAccum / fpsVal * 100.0).rounded() / 100.0
            let targetBr = self.kbps > 0 ? self.kbps : 12_000
            self.sendJSON([
                "t": "stats",
                "fps": fpsVal,
                "kbps": kbpsVal.rounded(),
                "cap_ms": 1.0,
                "enc_ms": encAvg,
                "br": targetBr,
                "win": Self.maxInFlight,
                "rtt": (self.rttMs * 10.0).rounded() / 10.0,
                "q": 0,
            ])
            self.framesSent = 0
            self.bytesSent = 0
            self.encodeMsAccum = 0
        }
        t.resume()
        statsTimer = t
    }

    func stopStatsTimer() {
        statsTimer?.cancel()
        statsTimer = nil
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
        stopStatsTimer()
        if let aws = audioWS {
            audioWS = nil
            aws.onClose = nil
            aws.close(code: 4003)
        }
        for u in legacyUploads.values {
            try? u.handle.close()
            try? FileManager.default.removeItem(at: u.url)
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
            watching = true
            startStatsTimer()
            host?.sessionStartedWatching(self)

        case "stop":
            watching = false
            stopStatsTimer()
            inflight.removeAll()
            host?.sessionStoppedWatching(self)

        case "cfg":
            if let f = msg["fps"] as? Int { fps = max(1, min(120, f)) }
            if let b = msg["bitrate"] as? Int { kbps = max(0, b) }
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
            let now = Clock.nowMs()
            if let sent = inflight[n] {
                let sample = max(0, now - sent)
                rttMs = rttMs == 0 ? sample : (rttMs * 0.85 + sample * 0.15)
            }
            inflight = inflight.filter { $0.key > n }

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
                try? u.handle.close()
                try? FileManager.default.removeItem(at: u.url)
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
              legacyUploads[id] == nil else {
            ws.sendJSON(["t": "ferr", "id": msg["id"] ?? 0, "e": "rejected"])
            return
        }
        let rawName = (msg["name"] as? String) ?? "file"
        let base = (rawName as NSString).lastPathComponent.replacingOccurrences(of: "/", with: "_")
        let cleanName = (base.isEmpty || base == "." || base == "..") ? "file" : base

        let inboxDir = URL(fileURLWithPath: host?.inboxPath ?? (NSHomeDirectory() + "/Desktop"), isDirectory: true)
        try? FileManager.default.createDirectory(at: inboxDir, withIntermediateDirectories: true)
        let existing = Set((try? FileManager.default.contentsOfDirectory(atPath: inboxDir.path)) ?? [])
        let finalName = FileNames.unique(cleanName, taken: existing)
        let targetURL = inboxDir.appendingPathComponent(finalName)

        guard FileManager.default.createFile(atPath: targetURL.path, contents: nil),
              let handle = try? FileHandle(forWritingTo: targetURL) else {
            ws.sendJSON(["t": "ferr", "id": Int(id), "e": "can't write"])
            return
        }
        legacyUploads[id] = LegacyUpload(handle: handle, url: targetURL, total: total, received: 0)
        ws.sendJSON(["t": "fok", "id": Int(id)])
        if total == 0 { finishLegacyUpload(id) }
    }

    private func onBinary(_ data: Data) {
        guard authed, !closed, data.count >= 5, data[data.startIndex] == 0x02 else { return }
        let hdr = [UInt8](data.prefix(5))
        let id = UInt32(hdr[1]) << 24 | UInt32(hdr[2]) << 16 | UInt32(hdr[3]) << 8 | UInt32(hdr[4])
        guard var upload = legacyUploads[id] else { return }
        let chunk = data.dropFirst(5)
        guard upload.received + chunk.count <= upload.total else {
            legacyUploads.removeValue(forKey: id)
            try? upload.handle.close()
            try? FileManager.default.removeItem(at: upload.url)
            ws.sendJSON(["t": "ferr", "id": Int(id), "e": "too much data"])
            return
        }
        do {
            try upload.handle.write(contentsOf: chunk)
        } catch {
            legacyUploads.removeValue(forKey: id)
            try? upload.handle.close()
            try? FileManager.default.removeItem(at: upload.url)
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
        try? upload.handle.close()
        ws.sendJSON(["t": "fdone", "id": Int(id), "path": upload.url.path])
    }
}
