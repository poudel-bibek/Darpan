import AppKit
import Combine
import CoreGraphics
import CoreMedia
import CoreVideo
import DarpanCore
import Foundation

/// Coordinates the macOS Darpan host engine: loopback `HostServer`, optional `TailnetNode` `:443`
/// HTTPS Serve, `CaptureSource` (ScreenCaptureKit or `SyntheticCapture`), `H264Encoder`,
/// `AudioEncoder`, `CursorWatcher`, `InputInjector`, `HostClipboard`, `DisplayManager`, and `FsServer`.
///
/// Zero-idle guarantees:
/// - While sharing is OFF: no listener, no serve, no capture, no encoder, no timers.
/// - While sharing is ON with 0 viewers: only the loopback TCP listener + Tailscale `:443` serve
///   sleep waiting for connections; 0 SCStreams, 0 encoders, 0 audio/cursor/clipboard timers.
public final class HostController: ObservableObject, @unchecked Sendable {
    public static let shared = HostController()

    public static let maxSessions = 2
    private static let maxPendingSessions = 32
    private static let maxPendingPerSource = 4
    private static let maxPendingAudioSockets = 16
    private static let sharingEnabledKey = "darpanHostSharingEnabled"

    @Published public private(set) var isSharing = false
    @Published public private(set) var localPort: UInt16 = 0
    @Published public private(set) var sessions: [HostSessionSummary] = []
    @Published public private(set) var serveStatus: TailnetNode.ServeStatus = .off
    @Published public private(set) var password: String
    @Published public private(set) var lastError: String?

    public let auth: HostAuth
    public let useTailnet: Bool
    public let synthetic: Bool
    public let inboxPath: String

    /// Convenience canonical address: Tailscale HTTPS URL when serving, else local loopback URL.
    public var shareURL: String? {
        currentShareURL()
    }

    public var hostName: String {
        Host.current().localizedName ?? ProcessInfo.processInfo.hostName
    }

    private let queue = DispatchQueue(label: "dev.darpan.host.controller", qos: .userInteractive)
    private let assets: WebAssets
    private let fs = FsServer()
    private let server: HostServer
    private let capture: CaptureSource
    private let displays = DisplayManager()
    private let input: InputInjector
    private let clipboard: HostClipboard
    private let cursorWatcher: CursorWatcher?
    private let syntheticCursor: HostCursor

    // Accessed on `queue` only.
    private var activeSessions: [HostSession] = []
    private var pendingSessions: [HostSession] = []
    private var pendingAudioSockets: [ObjectIdentifier: HostWebSocket] = [:]
    private var encoder: H264Encoder?
    private var audioEncoder: AudioEncoder?
    private var captureActive = false
    private var captureTask: Task<Void, Never>?
    private var captureDisplay: DisplaySnapshot
    private var captureWidth: Int
    private var captureHeight: Int
    private var captureFps = 60
    private var captureAudio = false
    private var encoderSoftwareOnly = false
    private var pipelineGeneration = 0
    private var idleEncoderTimer: DispatchSourceTimer?
    private var restoreModeTimer: DispatchSourceTimer?
    private var currentCursor: HostCursor?

    private var serveSub: AnyCancellable?
    private let sleepLock = NSLock()
    private var sleepAssertion: NSObjectProtocol?
    private let urlLock = NSLock()
    private var cachedServeURL: String?
    private var cachedLocalPort: UInt16 = 0
    private var stopping = false

    public init(auth: HostAuth? = nil,
                useTailnet: Bool = true,
                synthetic: Bool = false,
                syntheticSize: (Int, Int) = (640, 360),
                webAssetsDirectory: URL? = WebAssets.defaultDirectory(),
                inboxPath: String? = nil) {
        let resolvedAuth = auth ?? (synthetic ? HostAuth(ephemeralPassword: HostAuth.generatePassword()) : HostAuth.loadOrCreate())
        self.auth = resolvedAuth
        self.password = resolvedAuth.password
        self.useTailnet = useTailnet
        self.synthetic = synthetic
        self.inboxPath = inboxPath ?? (NSHomeDirectory() + "/Desktop")
        self.assets = WebAssets(directory: webAssetsDirectory)
        self.server = HostServer(assets: self.assets, fs: self.fs)
        self.capture = synthetic ? SyntheticCapture() : CaptureEngine()
        self.input = InputInjector(dryRun: synthetic)
        self.clipboard = HostClipboard(isolatedName: synthetic ? "dev.darpan.host.test.\(UUID().uuidString)" : nil)
        self.cursorWatcher = synthetic ? nil : CursorWatcher()
        self.syntheticCursor = CursorWatcher.defaultSyntheticCursor()

        let initialDisplay: DisplaySnapshot
        if synthetic {
            initialDisplay = DisplaySnapshot(
                id: 0,
                name: "Display 1",
                boundsPoints: CGRect(x: 0, y: 0, width: syntheticSize.0, height: syntheticSize.1),
                pixelWidth: syntheticSize.0 & ~1,
                pixelHeight: syntheticSize.1 & ~1,
                primary: true)
        } else if let d = displays.display(named: nil) {
            initialDisplay = d
        } else {
            initialDisplay = DisplaySnapshot(
                id: CGMainDisplayID(),
                name: "Display 1",
                boundsPoints: CGRect(x: 0, y: 0, width: 1920, height: 1080),
                pixelWidth: 1920,
                pixelHeight: 1080,
                primary: true)
        }
        self.captureDisplay = initialDisplay
        self.captureWidth = initialDisplay.pixelWidth
        self.captureHeight = initialDisplay.pixelHeight
        if synthetic {
            self.currentCursor = syntheticCursor
        }
        updateCursorScale()
        wireCallbacks()
    }

    deinit {
        // Never call `queue.sync` or capture strong `self` in deinit (avoids deadlocks/resurrection).
        idleEncoderTimer?.cancel()
        restoreModeTimer?.cancel()
        encoder?.invalidate()
        cursorWatcher?.stop()
        clipboard.stop()
        endSleepAssertion()
    }

    /// True if the user left sharing enabled on the previous run (Full App).
    public static var savedSharingEnabled: Bool {
        get { UserDefaults.standard.bool(forKey: sharingEnabledKey) }
        set { UserDefaults.standard.set(newValue, forKey: sharingEnabledKey) }
    }

    private func currentShareURL() -> String? {
        urlLock.lock()
        let serve = cachedServeURL
        let lp = cachedLocalPort
        urlLock.unlock()
        if let serve, !serve.isEmpty { return serve }
        if lp > 0 { return "http://127.0.0.1:\(lp)" }
        return nil
    }

    private func updateCursorScale() {
        let scale = CGFloat(captureWidth) / max(1, captureDisplay.boundsPoints.width)
        cursorWatcher?.setStreamScale(scale)
    }

    private func wireCallbacks() {
        server.infoProvider = { [weak self] in
            guard let self else { return [:] }
            var info: [String: Any] = [
                "app": "darpan",
                "ver": DarpanVersion.string,
                "proto": DarpanVersion.proto,
                "host": self.hostName,
                "os": "macos",
            ]
            self.urlLock.lock()
            let url = self.cachedServeURL
            self.urlLock.unlock()
            if let url, !url.isEmpty {
                info["url"] = url
            } else {
                info["url"] = NSNull()
            }
            return info
        }

        server.onWebSocket = { [weak self] ws in
            self?.queue.async { self?.acceptWebSocket(ws) }
        }

        server.onAudioSocket = { [weak self] ws in
            self?.queue.async { self?.acceptAudioSocket(ws) }
        }

        capture.onVideoFrame = { [weak self] pb, pts, captureUs in
            self?.queue.async {
                guard let self, let enc = self.encoder else { return }
                guard self.activeSessions.contains(where: {
                    $0.canAcceptVideoFrame(isKey: false) || ($0.needsKeyFrame && $0.canAcceptVideoFrame(isKey: true))
                }) else {
                    return
                }
                enc.encode(pb, pts: pts, captureUs: captureUs)
            }
        }

        capture.onAudioSample = { [weak self] sampleBuffer, captureUs in
            self?.queue.async {
                self?.audioEncoder?.push(sampleBuffer, captureUs: captureUs)
            }
        }

        capture.onAudioPCM = { [weak self] left, right, captureUs in
            self?.queue.async {
                self?.audioEncoder?.push(left: left, right: right, captureUs: captureUs)
            }
        }

        capture.onStopped = { [weak self] error in
            self?.queue.async {
                guard let self else { return }
                self.captureActive = false
                for s in self.activeSessions where s.watching {
                    s.sendJSON(["t": "notice", "level": "error", "text": "Screen capture stopped: \(error.localizedDescription)"])
                }
            }
        }

        clipboard.onLocalChange = { [weak self] text in
            self?.queue.async {
                guard let self else { return }
                for s in self.activeSessions {
                    s.sendJSON(["t": "clip", "text": text])
                }
            }
        }

        cursorWatcher?.onChange = { [weak self] cur in
            self?.queue.async {
                guard let self else { return }
                self.currentCursor = cur
                for s in self.activeSessions {
                    s.sendCursor(cur)
                }
            }
        }

        if useTailnet {
            serveSub = TailnetNode.shared.$serveStatus
                .receive(on: DispatchQueue.main)
                .sink { [weak self] status in
                    guard let self else { return }
                    self.urlLock.lock()
                    self.cachedServeURL = status.url
                    self.urlLock.unlock()
                    self.serveStatus = status
                }
        }
    }

    // MARK: - Public Lifecycle

    /// Starts the loopback host server (and arms `TailnetNode` `:443` serve when `useTailnet` is true).
    public func startSharing(port requestedPort: UInt16 = 0, completion: ((Result<UInt16, Error>) -> Void)? = nil) {
        queue.sync { stopping = false }
        server.start(port: requestedPort) { [weak self] result in
            guard let self else { return }
            switch result {
            case .failure(let err):
                DispatchQueue.main.async {
                    self.lastError = err.localizedDescription
                    self.isSharing = false
                    completion?(.failure(err))
                }
            case .success(let boundPort):
                self.urlLock.lock()
                self.cachedLocalPort = boundPort
                self.urlLock.unlock()
                if self.useTailnet {
                    TailnetNode.shared.startServe(
                        upstream: "http://127.0.0.1:\(boundPort)",
                        proxySecret: self.server.proxySecret)
                }
                DispatchQueue.main.async {
                    self.localPort = boundPort
                    self.lastError = nil
                    self.isSharing = true
                    completion?(.success(boundPort))
                }
            }
        }
    }

    /// Stops all sessions, releases held input, tears down capture/encoders/timers, restores
    /// displays, disarms Tailscale serve, and stops the loopback server.
    public func stopSharing() {
        queue.sync {
            stopping = true
            pipelineGeneration += 1
            idleEncoderTimer?.cancel(); idleEncoderTimer = nil
            restoreModeTimer?.cancel(); restoreModeTimer = nil

            let all = activeSessions + pendingSessions
            activeSessions.removeAll()
            pendingSessions.removeAll()
            for s in all {
                fs.forget(sessionID: s.id)
                auth.revokeAudioTokens(for: s.id)
                s.kick(reason: "host stopped sharing", code: 4004)
            }
            let pendingAudio = Array(pendingAudioSockets.values)
            pendingAudioSockets.removeAll()
            for aws in pendingAudio {
                aws.onClose = nil
                aws.close(code: 4004)
            }

            idleEncoderTimer?.cancel(); idleEncoderTimer = nil
            restoreModeTimer?.cancel(); restoreModeTimer = nil
            input.releaseAll()
            stopMediaPipelineOnQueue()
            cursorWatcher?.stop()
            clipboard.stop()
            displays.restoreAll()
            endSleepAssertion()
        }

        urlLock.lock()
        cachedServeURL = nil
        cachedLocalPort = 0
        urlLock.unlock()

        if useTailnet {
            TailnetNode.shared.stopServe()
        }
        server.stop()

        let publishStop = { [weak self] in
            guard let self else { return }
            self.isSharing = false
            self.localPort = 0
            self.sessions = []
            self.serveStatus = .off
        }
        if Thread.isMainThread {
            publishStop()
        } else {
            DispatchQueue.main.async(execute: publishStop)
        }
    }

    public func disconnectAllViewers() {
        queue.async { [weak self] in
            guard let self else { return }
            let list = self.activeSessions
            for s in list {
                s.kick(reason: "disconnected by host", code: 4003)
            }
        }
    }

    public func disconnectViewer(id: String) {
        queue.async { [weak self] in
            guard let self, let s = self.activeSessions.first(where: { $0.id == id }) else { return }
            s.kick(reason: "disconnected by host", code: 4003)
        }
    }

    @discardableResult
    public func rotatePassword() throws -> String {
        let next = try auth.rotatePassword()
        DispatchQueue.main.async { self.password = next }
        return next
    }

    @discardableResult
    public func setPassword(_ newPassword: String) throws -> String {
        let next = try auth.setPassword(newPassword)
        DispatchQueue.main.async { self.password = next }
        return next
    }

    // MARK: - Session & Connection Handling (queue only)

    private func acceptWebSocket(_ ws: HostWebSocket) {
        let perSource = pendingSessions.filter { $0.ws.source == ws.source }.count
        guard !stopping, pendingSessions.count < Self.maxPendingSessions, perSource < Self.maxPendingPerSource else {
            ws.close(code: 4005)
            return
        }
        let s = HostSession(ws: ws, host: self, queue: queue)
        pendingSessions.append(s)
        s.start(hostName: hostName, kdf: auth.kdf)
    }

    private func acceptAudioSocket(_ ws: HostWebSocket) {
        guard !stopping, pendingAudioSockets.count < Self.maxPendingAudioSockets else {
            ws.close(code: 4005)
            return
        }
        let key = ObjectIdentifier(ws)
        pendingAudioSockets[key] = ws

        var authed = false
        let timer = DispatchSource.makeTimerSource(queue: queue)
        timer.schedule(deadline: .now() + 5)
        timer.setEventHandler { [weak self, weak ws] in
            guard let self, !authed else { return }
            self.pendingAudioSockets.removeValue(forKey: key)
            ws?.close(code: 4001)
        }
        timer.resume()

        // Wire handlers BEFORE calling `ws.start()` so early auth frames are never missed.
        ws.onText = { [weak self, weak ws] data in
            self?.queue.async {
                guard let self, let ws, !authed else { return }
                timer.cancel()
                self.pendingAudioSockets.removeValue(forKey: key)
                guard let msg = (try? JSONSerialization.jsonObject(with: data)) as? [String: Any],
                      msg["t"] as? String == "auth",
                      let token = msg["token"] as? String,
                      let sid = self.auth.consumeAudioToken(token),
                      let owner = self.activeSessions.first(where: { $0.id == sid && !$0.closed }) else {
                    ws.close(code: 4001)
                    return
                }
                authed = true
                ws.onText = nil
                owner.attachAudio(ws)
            }
        }
        ws.onClose = { [weak self] _ in
            self?.queue.async {
                timer.cancel()
                self?.pendingAudioSockets.removeValue(forKey: key)
            }
        }
        ws.start()
    }

    func canAcceptAuthenticatedSession() -> Bool {
        activeSessions.count < Self.maxSessions
    }

    func sessionDidAuthenticate(_ session: HostSession) {
        pendingSessions.removeAll { $0 === session }
        activeSessions.append(session)
        restoreModeTimer?.cancel(); restoreModeTimer = nil

        if activeSessions.count == 1 {
            updateCursorScale()
            cursorWatcher?.start()
            clipboard.start()
            beginSleepAssertion()
        }

        // Align joining viewers with the currently shared display when another viewer is active
        // (or capture is still running on a non-primary monitor) instead of snapping back to primary.
        let preferredMonitor = session.selectedMonitor ?? ((activeSessions.count > 1 || captureActive) ? captureDisplay.name : nil)
        let d = currentDisplaySnapshot(for: preferredMonitor)
        session.selectedMonitor = d.name
        let encGPU = synthetic ? "Synthetic" : "Apple"

        var ok: [String: Any] = [
            "t": "ok",
            "sid": session.id,
            "screen": ["w": d.pixelWidth, "h": d.pixelHeight],
            "codecs": ["h264"],
            "caps": ["clip", "files", "text", "cursor", "res", "fs", "audio"],
            "enc": "videotoolbox",
            "gpu": encGPU,
        ]
        if let url = currentShareURL() {
            ok["url"] = url
        }
        session.sendJSON(ok)
        sendModes(to: session)
        if let cur = currentCursor ?? (synthetic ? syntheticCursor : nil) {
            session.sendCursor(cur)
        }
        session.sendJSON(["t": "clip", "text": clipboard.currentText()])
        publishSessions()
    }

    func sessionDidEnd(_ session: HostSession) {
        pendingSessions.removeAll { $0 === session }
        let wasActive = activeSessions.contains { $0 === session }
        let wasWatching = session.watching
        activeSessions.removeAll { $0 === session }
        fs.forget(sessionID: session.id)
        auth.revokeAudioTokens(for: session.id)

        if wasActive {
            input.releaseAll()
        }
        if activeSessions.isEmpty {
            cursorWatcher?.stop()
            clipboard.stop()
            endSleepAssertion()
            stopMediaPipelineOnQueue()
            scheduleDisplayRestore(afterSeconds: 10)
        } else {
            if wasActive && wasWatching && !activeSessions.contains(where: \.watching) {
                scheduleDisplayRestore(afterSeconds: 10)
            }
            reconcileMediaPipelineOnQueue()
        }
        publishSessions()
    }

    func sessionStartedWatching(_ session: HostSession) {
        idleEncoderTimer?.cancel(); idleEncoderTimer = nil
        restoreModeTimer?.cancel(); restoreModeTimer = nil
        publishSessions()

        let d = currentDisplaySnapshot(for: session.selectedMonitor)
        let newFps = effectiveFps()
        let displayChanged = captureDisplay.id != d.id || captureWidth != d.pixelWidth || captureHeight != d.pixelHeight
        let needRestart = !captureActive || encoder == nil || displayChanged || captureFps != newFps
        if needRestart {
            captureDisplay = d
            captureWidth = d.pixelWidth
            captureHeight = d.pixelHeight
            captureFps = newFps
            updateCursorScale()
            if displayChanged {
                for s in activeSessions {
                    s.selectedMonitor = d.name
                    if s !== session {
                        s.sendJSON(["t": "screen", "w": d.pixelWidth, "h": d.pixelHeight])
                        sendModes(to: s)
                    }
                }
            }
            startMediaPipelineOnQueue()
        } else {
            let api = (encoder?.isHardwareAccelerated ?? false) ? "videotoolbox" : "software"
            session.announceStream(width: captureWidth, height: captureHeight, fps: captureFps, api: api)
            encoder?.update(fps: newFps, kbps: effectiveKbps())
            encoder?.requestKeyFrame()
        }
    }

    func sessionStoppedWatching(_ session: HostSession) {
        publishSessions()
        if !activeSessions.contains(where: \.watching) {
            // Keep the video encoder warm for 15 s for instant resume, then tear down ONLY video
            // (preserving active `/audio` capture if any viewer is still listening).
            idleEncoderTimer?.cancel()
            let t = DispatchSource.makeTimerSource(queue: queue)
            t.schedule(deadline: .now() + 15)
            t.setEventHandler { [weak self] in
                guard let self, !self.activeSessions.contains(where: \.watching) else { return }
                self.encoder?.invalidate()
                self.encoder = nil
                if !self.activeSessions.contains(where: { $0.audioWS != nil }) {
                    self.stopMediaPipelineOnQueue()
                }
            }
            t.resume()
            idleEncoderTimer = t
            scheduleDisplayRestore(afterSeconds: 300)
        } else {
            encoder?.update(fps: effectiveFps(), kbps: effectiveKbps())
        }
    }

    func sessionUpdatedConfig(_ session: HostSession) {
        let newFps = effectiveFps()
        let newKbps = effectiveKbps()
        encoder?.update(fps: newFps, kbps: newKbps)
        if captureActive && newFps != captureFps {
            captureFps = newFps
            startMediaPipelineOnQueue()
        }
    }

    func rateControlAdjusted() {
        encoder?.update(fps: effectiveFps(), kbps: effectiveKbps())
    }

    func sessionAudioChanged() {
        let wantAudio = activeSessions.contains { $0.audioWS != nil }
        guard wantAudio != captureAudio || (wantAudio && audioEncoder == nil) else { return }
        captureAudio = wantAudio
        if wantAudio {
            ensureAudioEncoderOnQueue()
        } else {
            audioEncoder = nil
        }
        if captureActive || wantAudio {
            startMediaPipelineOnQueue()
        }
    }

    func requestKeyFrame(from session: HostSession) {
        encoder?.requestKeyFrame()
    }

    func handleFsRequest(session: HostSession) {
        session.sendJSON(fs.hello(sessionID: session.id, inbox: inboxPath))
    }

    func handleAudioOn(session: HostSession) {
        ensureAudioEncoderOnQueue()
        guard let enc = audioEncoder else {
            session.sendJSON(["t": "audio", "error": "unavailable"])
            return
        }
        let token = auth.issueAudioToken(sessionID: session.id)
        session.sendJSON([
            "t": "audio",
            "token": token,
            "codec": "opus",
            "rate": Int(AudioEncoder.sampleRate),
            "channels": Int(AudioEncoder.channels),
            "frame_ms": 10,
            "pre_skip": enc.preSkip,
        ])
    }

    // MARK: - Input & Clipboard (queue only)

    func handlePointerMove(x: Int, y: Int, session: HostSession) {
        input.move(x: x, y: y, streamWidth: captureWidth, streamHeight: captureHeight,
                   displayBounds: captureDisplay.boundsPoints)
    }

    func handleMouseButton(_ b: Int, down: Bool, x: Int?, y: Int?, session: HostSession) {
        input.button(b, down: down, x: x, y: y, streamWidth: captureWidth, streamHeight: captureHeight,
                     displayBounds: captureDisplay.boundsPoints)
    }

    func handleWheel(dx: Int, dy: Int, session: HostSession) {
        input.wheel(dx: dx, dy: dy)
    }

    func handleKey(code: String, down: Bool, session: HostSession) {
        input.key(code: code, down: down)
    }

    func handleReleaseInput() {
        input.releaseAll()
    }

    func handleText(_ text: String) {
        input.typeText(text)
    }

    func handleRemoteClipboard(_ text: String, from sender: HostSession) {
        clipboard.applyRemote(text)
        for other in activeSessions where other !== sender {
            other.sendJSON(["t": "clip", "text": text])
        }
    }

    // MARK: - Displays & Resolution (queue only)

    func sendModes(to session: HostSession) {
        let all = allDisplays()
        let selected = all.first(where: { $0.name == session.selectedMonitor }) ?? all.first ?? captureDisplay
        session.sendJSON(displays.modesPayload(selected: selected, all: all))
    }

    func handleMonitorSelect(name: String, session: HostSession) {
        let all = allDisplays()
        guard let target = all.first(where: { $0.name == name }) ?? all.first else { return }
        captureDisplay = target
        captureWidth = target.pixelWidth
        captureHeight = target.pixelHeight
        updateCursorScale()
        // Keep all connected sessions aligned on the shared capture display.
        for s in activeSessions {
            s.selectedMonitor = target.name
            s.sendJSON(["t": "screen", "w": target.pixelWidth, "h": target.pixelHeight])
            sendModes(to: s)
        }
        if activeSessions.contains(where: \.watching) {
            startMediaPipelineOnQueue()
        }
    }

    func handleSetResolution(width: Int, height: Int, session: HostSession) {
        guard !synthetic else {
            session.sendJSON(["t": "notice", "level": "info", "text": "Synthetic display resolution is fixed."])
            return
        }
        guard session.watching else { return }
        guard displays.setMode(displayID: captureDisplay.id, width: width, height: height) else {
            session.sendJSON(["t": "notice", "level": "error", "text": "Resolution change failed: no mode \(width)×\(height)"])
            return
        }
        refreshAfterResolutionChange()
    }

    func handleRestoreResolution(session: HostSession) {
        guard !synthetic else { return }
        _ = displays.restoreNative(displayID: captureDisplay.id)
        refreshAfterResolutionChange()
    }

    private func refreshAfterResolutionChange() {
        let updated = currentDisplaySnapshot(for: captureDisplay.name)
        captureDisplay = updated
        captureWidth = updated.pixelWidth
        captureHeight = updated.pixelHeight
        updateCursorScale()
        for s in activeSessions {
            s.sendJSON(["t": "screen", "w": updated.pixelWidth, "h": updated.pixelHeight])
            sendModes(to: s)
        }
        if activeSessions.contains(where: \.watching) {
            startMediaPipelineOnQueue()
        }
    }

    private func scheduleDisplayRestore(afterSeconds: Double) {
        guard !synthetic, !stopping else { return }
        restoreModeTimer?.cancel()
        let t = DispatchSource.makeTimerSource(queue: queue)
        t.schedule(deadline: .now() + afterSeconds)
        t.setEventHandler { [weak self] in
            guard let self, !self.activeSessions.contains(where: \.watching) else { return }
            self.displays.restoreAll()
        }
        t.resume()
        restoreModeTimer = t
    }

    // MARK: - Media Pipeline (queue only)

    private func ensureAudioEncoderOnQueue() {
        guard audioEncoder == nil else { return }
        audioEncoder = AudioEncoder { [weak self] opus, slot, afterSilence, captureUs in
            self?.queue.async {
                guard let self else { return }
                for s in self.activeSessions where s.audioWS != nil {
                    s.sendAudioPacket(opus: opus, slot: slot, afterSilence: afterSilence, captureUs: captureUs)
                }
            }
        }
    }

    private func reconcileMediaPipelineOnQueue() {
        let wantVideo = activeSessions.contains(where: \.watching)
        let wantAudio = activeSessions.contains { $0.audioWS != nil }
        if !wantVideo && !wantAudio {
            stopMediaPipelineOnQueue()
        } else if wantAudio != captureAudio {
            captureAudio = wantAudio
            if !wantAudio { audioEncoder = nil }
            startMediaPipelineOnQueue()
        }
    }

    private func startMediaPipelineOnQueue() {
        pipelineGeneration += 1
        let gen = pipelineGeneration
        let w = max(2, captureWidth & ~1)
        let h = max(2, captureHeight & ~1)
        let fps = effectiveFps()
        let kbps = effectiveKbps()
        let wantVideo = activeSessions.contains(where: \.watching)
        let wantAudio = activeSessions.contains { $0.audioWS != nil }
        let displayID = captureDisplay.id
        let swOnly = encoderSoftwareOnly

        captureFps = fps
        captureAudio = wantAudio
        encoder?.invalidate()
        encoder = nil

        if wantVideo {
            do {
                let enc = try H264Encoder(width: w, height: h, fps: fps, kbps: kbps, softwareOnly: swOnly) {
                    [weak self] annexB, isKey, captureUs, encodeMs in
                    self?.queue.async {
                        guard let self, self.pipelineGeneration == gen else { return }
                        let nowMs = Clock.nowMs()
                        var needKFFor: HostSession?
                        for s in self.activeSessions where s.authed && s.watching && !s.closed && s.streamID != 0 {
                            if s.canAcceptVideoFrame(isKey: isKey) {
                                s.sendVideoFrame(annexB: annexB, isKey: isKey, captureUs: captureUs,
                                                 encodeMs: encodeMs, nowMs: nowMs)
                            } else {
                                // Dropping an already-encoded frame breaks this viewer's H.264 reference chain:
                                // withhold subsequent P-frames until a fresh IDR arrives, and request one cleanly.
                                let alreadyWaiting = s.needsKeyFrame
                                s.needsKeyFrame = true
                                if !alreadyWaiting && needKFFor == nil {
                                    needKFFor = s
                                }
                            }
                        }
                        if let s = needKFFor {
                            self.requestKeyFrame(from: s)
                        }
                    }
                }
                enc.onHung = { [weak self] in
                    self?.queue.async {
                        guard let self, self.pipelineGeneration == gen, !self.encoderSoftwareOnly else { return }
                        self.encoderSoftwareOnly = true
                        self.startMediaPipelineOnQueue()
                    }
                }
                encoder = enc
                let api = enc.isHardwareAccelerated ? "videotoolbox" : "software"
                for s in activeSessions where s.watching {
                    s.announceStream(width: w, height: h, fps: fps, api: api)
                }
            } catch {
                for s in activeSessions where s.watching {
                    s.sendJSON(["t": "notice", "level": "error", "text": "Video encoder unavailable: \(error)"])
                }
                return
            }
        }

        if wantAudio { ensureAudioEncoderOnQueue() }

        guard wantVideo || wantAudio else {
            stopMediaPipelineOnQueue()
            return
        }

        captureActive = true
        let src = capture
        let previous = captureTask
        captureTask = Task.detached(priority: .userInitiated) { [weak self] in
            await previous?.value
            guard let self else { return }
            let stillCurrent: Bool = await withCheckedContinuation { c in
                self.queue.async { c.resume(returning: self.pipelineGeneration == gen && !self.stopping) }
            }
            guard stillCurrent else { return }
            do {
                try await src.start(displayID: displayID, width: w, height: h, fps: fps, captureAudio: wantAudio)
            } catch {
                self.queue.async {
                    guard self.pipelineGeneration == gen else { return }
                    self.captureActive = false
                    for s in self.activeSessions where s.watching {
                        s.sendJSON(["t": "notice", "level": "error", "text": error.localizedDescription])
                    }
                }
            }
        }
    }

    private func stopMediaPipelineOnQueue() {
        pipelineGeneration += 1
        encoder?.invalidate()
        encoder = nil
        audioEncoder = nil
        captureAudio = false
        let wasActive = captureActive || captureTask != nil
        captureActive = false
        if wasActive {
            let src = capture
            let previous = captureTask
            captureTask = Task.detached(priority: .utility) {
                await previous?.value
                await src.stop()
            }
        }
    }

    private func effectiveFps() -> Int {
        activeSessions.filter(\.watching).map(\.fps).max() ?? 60
    }

    private func effectiveKbps() -> Int {
        let targets = activeSessions.filter(\.watching).map { $0.rateControl.kbps }
        return targets.min() ?? HostSession.defaultStartKbps
    }

    private func allDisplays() -> [DisplaySnapshot] {
        if synthetic { return [captureDisplay] }
        let list = displays.activeDisplays()
        return list.isEmpty ? [captureDisplay] : list
    }

    private func currentDisplaySnapshot(for name: String?) -> DisplaySnapshot {
        let all = allDisplays()
        if let name, let found = all.first(where: { $0.name == name }) { return found }
        return all.first(where: \.primary) ?? all.first ?? captureDisplay
    }

    private func publishSessions() {
        let list = activeSessions.map(\.summary)
        DispatchQueue.main.async {
            self.sessions = list
        }
    }

    private func beginSleepAssertion() {
        sleepLock.lock()
        defer { sleepLock.unlock() }
        guard sleepAssertion == nil else { return }
        sleepAssertion = ProcessInfo.processInfo.beginActivity(
            options: [.userInitiated, .idleDisplaySleepDisabled, .latencyCritical],
            reason: "Darpan remote desktop host session")
    }

    private func endSleepAssertion() {
        sleepLock.lock()
        let a = sleepAssertion
        sleepAssertion = nil
        sleepLock.unlock()
        if let a {
            ProcessInfo.processInfo.endActivity(a)
        }
    }
}
