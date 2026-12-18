import CoreMedia
import CoreVideo
import Foundation
import Network

/// Receives decoded frames. Called on a VideoToolbox thread, in decode order, the moment a
/// frame exists; must not block.
public protocol VideoSink: AnyObject {
    func display(_ image: CVImageBuffer)
}

/// Everything the UI hears from the client, on the main queue.
public protocol ClientDelegate: AnyObject {
    func clientStateChanged(_ client: Client)
    func client(_ client: Client, received event: Client.Event)
}

/// Sign-in material that may be kept in the Keychain: PBKDF2 output, never the password.
public struct SavedKey: Codable, Equatable {
    public let key: Data
    /// Base64, exactly as the host sent it.
    public let salt: String
    public let iter: Int

    public init(key: Data, salt: String, iter: Int) {
        self.key = key; self.salt = salt; self.iter = iter
    }
}

/// One Darpan session (PROTOCOL.md): sign-in, video with per-frame acks, clock sync,
/// watchdog and automatic reconnection, plus the small request/response parts (uploads).
///
/// Threads: network callbacks, parsing and decode submission run on one serial queue; decoded
/// frames are displayed and acked straight from VideoToolbox's output callback; `send` is
/// callable from any thread (input goes out from the main thread without a hop). UI-facing
/// state and events arrive on the main queue.
public final class Client {
    public enum State: Equatable {
        case idle
        /// The user pressed Connect; nothing on screen yet.
        case connecting
        case connected
        /// The connection dropped; retrying with backoff. `restarting`: the host said so (4004).
        case reconnecting(restarting: Bool)
        case failed(Failure)
    }

    public enum Failure: Equatable, CustomStringConvertible {
        case needPassword
        case wrongPassword(retry: Int)
        case locked(retry: Int)
        case noPassword
        case busy
        case passwordChanged
        case savedKeyExpired
        case denied
        case unreachable(String?)
        case offline
        case tls(String)
        case kicked(String?)
        case protocolError(String)

        public var description: String {
            switch self {
            case .needPassword: return "Enter the password."
            case .wrongPassword(let r): return r > 0 ? "Wrong password. Locked for \(r) s." : "Wrong password."
            case .locked(let r): return "Too many attempts. Try again in \(r) s."
            case .noPassword: return "No password is set on the remote computer. Run “darpan setup” there."
            case .busy: return "Too many people are connected right now."
            case .passwordChanged: return "The password on the remote computer changed — enter it again."
            case .savedKeyExpired: return "Saved sign-in expired — enter the password."
            case .denied: return "Access denied."
            case .unreachable(let d):
                return "Could not reach the remote computer. Is Tailscale running?" + (d.map { "\n(\($0))" } ?? "")
            case .offline: return "This Mac is offline."
            case .tls(let d): return "Could not set up a secure connection: \(d)"
            case .kicked: return "Disconnected by the remote computer"
            case .protocolError(let d): return "The remote computer sent something unexpected (\(d))."
            }
        }

        /// Seconds until the host accepts another attempt, for a countdown.
        public var retryAfter: Int? {
            switch self {
            case .wrongPassword(let r), .locked(let r): return r > 0 ? r : nil
            default: return nil
            }
        }

        /// The password field should be focused and cleared.
        public var wantsPassword: Bool {
            switch self {
            case .needPassword, .wrongPassword, .passwordChanged, .savedKeyExpired: return true
            default: return false
            }
        }
    }

    public struct Welcome {
        public let sid: String
        public let hostName: String?
        public let screen: DisplayMode?
        public let encoder: String?
        public let gpu: String?
        public let url: String?
        public let caps: [String]
    }

    public struct StreamInfo: Equatable {
        public let id: UInt16
        public let width: Int
        public let height: Int
        public let fps: Int
        public let encoder: String
        /// 444 for full colour (with the `h264-444` capability), else 420.
        public var chroma = 420
        /// How the host encodes: "vulkan", "cuda", "mf", "videotoolbox" or "software" (nil from hosts before 1.4.1).
        public var api: String?

        public init(id: UInt16, width: Int, height: Int, fps: Int, encoder: String, chroma: Int = 420, api: String? = nil) {
            self.id = id
            self.width = width
            self.height = height
            self.fps = fps
            self.encoder = encoder
            self.chroma = chroma
            self.api = api
        }
    }

    public struct Cursor {
        public let id: Int
        public let png: Data?
        public let width: Int
        public let height: Int
        public let hotX: Int
        public let hotY: Int
    }

    public struct Modes: Equatable {
        public let output: String?
        public let current: DisplayMode?
        public let native: DisplayMode?
        public let modes: [DisplayMode]
        public let changed: Bool
        /// The GNOME scales (%) the host can draw a desktop of any size at (`res.fit`); empty: it can't.
        public var fitScales: [Int] = []
        /// The fit in effect, if any.
        public var fitted: Fit?
        /// Active monitors reported by the host (nil on hosts before multi-monitor support).
        public var monitors: [MonitorInfo]?
        /// Currently selected monitor name, or `"all"` for the combined desktop.
        public var monitor: String?

        public init(output: String?, current: DisplayMode?, native: DisplayMode?, modes: [DisplayMode],
                    changed: Bool, fitScales: [Int] = [], fitted: Fit? = nil,
                    monitors: [MonitorInfo]? = nil, monitor: String? = nil) {
            self.output = output
            self.current = current
            self.native = native
            self.modes = modes
            self.changed = changed
            self.fitScales = fitScales
            self.fitted = fitted
            self.monitors = monitors
            self.monitor = monitor
        }

        public init(incoming m: Incoming) {
            output = m.string("output")
            current = m.mode("current")
            native = m.mode("native")
            modes = m.modes("modes")
            changed = m.bool("changed") ?? false
            fitScales = ((m["fit_scales"] as? [Any]) ?? []).compactMap { n -> Int? in
                guard let num = n as? NSNumber, CFGetTypeID(num) != CFBooleanGetTypeID() else { return nil }
                return num.intValue
            }.filter { (50...400).contains($0) }
            if let f = m["fitted"] as? [Any], f.count == 3, let size = Incoming.mode(Array(f.prefix(2))),
               let n = f[2] as? NSNumber, CFGetTypeID(n) != CFBooleanGetTypeID() {
                fitted = Fit(size.w, size.h, scale: n.intValue)
            } else {
                fitted = nil
            }
            monitors = m.monitors("monitors")
            monitor = m.string("monitor")
        }
    }

    public struct HostStats: Equatable {
        public let fps: Double
        public let kbps: Double
        public let captureMs: Double
        public let encodeMs: Double
        public let targetKbps: Double
        public let rtt: Double
        public let queueMs: Double

        public init(fps: Double, kbps: Double, captureMs: Double, encodeMs: Double,
                    targetKbps: Double, rtt: Double, queueMs: Double) {
            self.fps = fps; self.kbps = kbps; self.captureMs = captureMs; self.encodeMs = encodeMs
            self.targetKbps = targetKbps; self.rtt = rtt; self.queueMs = queueMs
        }
    }

    public enum Upload: Equatable {
        case progress(name: String, fraction: Double)
        case done(name: String, path: String)
        case failed(name: String, reason: String)
    }

    public enum Event {
        case welcome(Welcome)
        /// A new stream (first frame is a key frame). Pointer coordinates are in these pixels.
        case stream(StreamInfo)
        case screen(DisplayMode)
        case cursor(Cursor)
        /// `initial`: the first clipboard after connecting — show it, don't copy it.
        case clipboard(String, initial: Bool)
        case modes(Modes)
        case notice(String, error: Bool)
        case upload(Upload)
        /// File access for this session (PROTOCOL.md §7.1), the answer to `requestFiles()`.
        case files(FilesAccess)
        /// Sign-in with a freshly typed password worked; keep this if the user asked to be remembered.
        case authenticated(SavedKey)
        /// The saved key is no longer valid.
        case forgetKey
    }

    public struct Stats {
        public var stream: StreamInfo?
        public var fps = 0.0
        public var mbps = 0.0
        public var rtt: Double?
        /// Host capture → frame handed to the display layer (ms, clock-offset corrected).
        public var latency: Double?
        public var decodeMs = 0.0
        public var host: HostStats?
        public var hardwareDecoder = false
        public var framesTotal = 0

        public init() {}

        /// Single-line diagnostic summary for `DARPAN_LOG_STATS=1` (includes `api`, `q`, `framesTotal`).
        public func logLine(audio: String? = nil) -> String {
            func f(_ v: Double?, _ spec: String) -> String { v.map { String(format: spec, $0) } ?? "-" }
            var parts: [String] = []
            if let st = stream {
                parts.append("\(st.width)x\(st.height) \(st.encoder) api=\(st.api ?? "-")\(st.chroma == 444 ? " 4:4:4" : "") \(Int(fps.rounded()))fps")
            }
            parts.append(String(format: "video=%.2fM", mbps)
                         + (host.map { String(format: " target=%.1fM", $0.targetKbps / 1000) } ?? ""))
            parts.append("rtt=\(f(rtt, "%.1f"))ms lat=\(f(latency, "%.1f"))ms")
            parts.append(String(format: "dec=%.2fms hw=%d", decodeMs, hardwareDecoder ? 1 : 0)
                         + (host.map { String(format: " cap=%.1fms enc=%.1fms q=%.1fms", $0.captureMs, $0.encodeMs, $0.queueMs) } ?? ""))
            parts.append("frames=\(framesTotal)")
            if let audio, !audio.isEmpty { parts.append(audio) }
            return parts.joined(separator: " | ")
        }
    }

    public let address: HostAddress
    /// Set: every connection attempt goes through this proxy (the built-in tailnet node).
    public let proxy: SOCKSProxy?
    public weak var delegate: ClientDelegate?
    /// Main-thread view of the state.
    public private(set) var state: State = .idle

    // Shared with other threads: guarded by `lock`.
    private let lock = NSLock()
    private var live: WebSocket?                 // set while signed in: `send` uses it
    private var clock = ClockSync()
    private var counters = Counters()
    private weak var sink: VideoSink?

    // Everything below: `queue` only.
    private let queue = DispatchQueue(label: "dev.darpan.Darpan.io", qos: .userInteractive)
    private var socket: WebSocket?
    private var generation = 0
    private var password: String?
    private var key: SavedKey?
    private var keyIsNew = false
    private var usedPassword = false
    private var everConnected = false
    private var authed = false
    private var helloSeen = false
    private var deniedWith: Failure?
    private var byeReason: String?
    private var helloHost: String?
    private var hostRestarting = false
    private var retry = 0
    private var lastInbound = 0.0
    /// Closed for the Mac's sleep (`sleep()`); `wake()` reconnects.
    private var asleep = false
    /// The screens are dark (idle, or the lid closed): a live session goes on (sound, a transfer), but one that
    /// drops waits for a screen to come back before connecting again (`reconnectHeld`), so a dark wake never does.
    private var screensOff = false
    private var reconnectHeld = false
    private var pingTimer: DispatchSourceTimer?
    private var activity: NSObjectProtocol?
    private var sessionActive = false

    private var wantVideo = false
    private var streaming = false
    private var fps = 60
    private var fullGPU = false
    private var bitrate = 0
    private var stream: StreamInfo?
    private var decoder: H264Decoder!
    private var needKeySince = 0.0
    private var lastKeyRequest = -1e9
    private var lastDecodeError = -1e9
    private var decodeErrors: [Double] = []
    private var warnedDecoder = false
    private var lastStop = -1e9
    private var clipSeen = false
    private var wantAudio = false
    private var hostHasAudio = false
    private var audio: AudioStream?
    private var audioToast = false                  // "no sound" shown once per session
    private var audioRetry = 65.0                   // s until asking again; doubles to 10 min, reset when sound plays
    private weak var audioSink: AudioSink?

    private let uploads: Uploader
    private let diag: ((String) -> Void)?

    public init(address: HostAddress, sink: VideoSink, proxy: SOCKSProxy? = nil, diag: ((String) -> Void)? = nil) {
        self.address = address
        self.proxy = proxy
        self.sink = sink
        self.diag = diag
        uploads = Uploader()
        decoder = H264Decoder { [weak self] frame, image, status in
            self?.decoded(frame, image, status)
        }
        uploads.client = self
    }

    deinit {
        pingTimer?.cancel()
        socket?.close()
        if let a = activity { ProcessInfo.processInfo.endActivity(a) }
    }

    // MARK: - public API

    /// Start signing in. `password` wins over `saved`; with neither the host's hello is
    /// answered with `.failed(.needPassword)`.
    public func connect(password: String?, saved: SavedKey?) {
        state = .connecting
        delegate?.clientStateChanged(self)
        queue.async {
            self.password = password
            self.key = saved
            self.keyIsNew = false
            self.everConnected = false
            self.retry = 0
            self.hostRestarting = false
            self.open(initial: true)
        }
    }

    /// User-initiated: close the session, no reconnect.
    public func disconnect() {
        queue.async {
            self.diag?("disconnect: user")
            self.generation += 1
            self.teardown()
            self.publish(.idle)
        }
    }

    public var isAuthenticated: Bool {
        lock.lock(); defer { lock.unlock() }
        return live != nil
    }

    /// Sends a text message if signed in. Any thread.
    public func send(_ text: String?) {
        guard let text else { return }
        lock.lock()
        let s = live
        lock.unlock()
        s?.send(text: text)
    }

    func sendBinary(_ data: Data, completion: (() -> Void)? = nil) -> Bool {
        lock.lock()
        let s = live
        lock.unlock()
        guard let s else { return false }
        s.send(binary: data, completion: completion)
        return true
    }

    /// Capabilities this client advertises in `auth.caps` (PROTOCOL.md §2).
    public static var clientCaps: [String] { DecoderCaps.list + ["monitors"] }

    /// Visible → stream; hidden/minimised → `stop` (the host encoder idles, ~0 cost).
    public func setVideoActive(_ on: Bool) {
        queue.async {
            guard self.wantVideo != on else { return }
            self.wantVideo = on
            self.updateActivity()
            guard self.authed else { return }
            if on {
                self.lastInbound = Clock.nowMs()
                self.startPing()
                if !self.streaming { self.sendStart() }
            } else {
                self.startPing(sendNow: false)
                if self.streaming {
                    self.streaming = false
                    self.lastStop = Clock.nowMs()
                    self.socket?.send(text: Msg.stop)
                }
            }
        }
    }

    /// Maximum frame rate, bitrate ceiling (kbit/s), and whether the host may use its full GPU.
    public func setVideo(fps: Int, bitrate: Int, fullGPU: Bool = false) {
        queue.async {
            let f = max(1, min(120, fps)), b = max(0, bitrate)
            let changedFps = f != self.fps, changedBitrate = b != self.bitrate, changedGPU = fullGPU != self.fullGPU
            self.fps = f
            self.bitrate = b
            self.fullGPU = fullGPU
            if changedBitrate {
                // The host's last target is for the old choice, and a still screen sends no new stats.
                self.lock.lock()
                self.counters.host = nil
                self.lock.unlock()
            }
            if self.streaming && (changedFps || changedBitrate || changedGPU) {
                self.socket?.send(text: Msg.cfg(fps: changedFps ? f : nil, bitrate: changedBitrate ? b : nil,
                                                fullGPU: changedGPU ? fullGPU : nil))
            }
        }
    }

    /// The Mac is going to sleep: end the connection cleanly, so the host gets its desktop back at once
    /// instead of after 30 s without a reply, and don't reconnect until `wake()`. While asleep the Mac
    /// wakes for a moment about every 15 min, with the network up (a dark wake); those connect nothing.
    /// Also a first connection still signing in: it goes on after the wake. `sent` runs (on the client's
    /// queue) once the goodbye is out, or at once when there was nothing to close.
    public func sleep(sent: @escaping () -> Void = {}) {
        queue.async {
            guard !self.asleep, self.everConnected || self.socket != nil else { return sent() }
            self.asleep = true
            self.generation += 1                    // the closing socket and any scheduled reconnect are stale
            self.teardown(sent: sent)
            if self.everConnected { self.publish(.reconnecting(restarting: false)) }
        }
    }

    /// The Mac is awake again (its screens are on): reconnect after a `sleep()`, or else probe at once
    /// instead of waiting for the next ping.
    public func wake() {
        queue.async {
            let held = self.reconnectHeld
            self.screensOff = false
            self.reconnectHeld = false
            if self.asleep || held {
                self.asleep = false
                self.retry = 0
                self.open(initial: !self.everConnected)
                return
            }
            guard self.authed else { return }
            self.lastInbound = Clock.nowMs()
            self.ping()
        }
    }

    /// The screens went dark: keep a live session, but hold any reconnect until `wake()`.
    public func screensSlept() {
        queue.async { self.screensOff = true }
    }

    /// Sound on or off (PROTOCOL.md §12). Decoded audio goes to `sink`, on its own queue.
    public func setAudio(_ on: Bool, sink: AudioSink?) {
        queue.async {
            self.audioSink = sink
            guard self.wantAudio != on else { return }
            self.wantAudio = on
            guard self.authed, self.hostHasAudio else { return }
            if !on { self.audio?.close(); self.audio = nil }
            self.socket?.send(text: Msg.audio(on: on))
        }
    }

    public func upload(_ urls: [URL]) { uploads.enqueue(urls) }

    /// Asks for the session's file token; the answer arrives as `.files`.
    public func requestFiles() { send(Msg.fs) }

    public func cancelUploads() { uploads.cancelAll(reason: "cancelled") }

    /// Counters since the previous call (call it every 500 ms while the stats are shown).
    public func takeStats() -> Stats {
        let now = Clock.nowMs()
        lock.lock()
        let c = counters
        counters.frames = 0
        counters.bytes = 0
        counters.since = now
        let rtt = clock.rtt
        lock.unlock()
        let dt = max(1, now - c.since) / 1000
        var s = Stats()
        s.stream = c.stream
        s.fps = Double(c.frames) / dt
        s.mbps = Double(c.bytes) * 8 / dt / 1e6
        s.rtt = rtt
        s.latency = c.latency
        s.decodeMs = c.decodeMs
        s.host = c.host
        s.hardwareDecoder = c.hardware
        s.framesTotal = c.framesTotal
        return s
    }

    /// The host's bitrate target from its latest `stats` (kbit/s), without resetting counters.
    public var targetKbps: Double? {
        lock.lock(); defer { lock.unlock() }
        return counters.host?.targetKbps
    }

    /// Latest latency estimate for the quality dot, without resetting counters.
    public var quality: Double? {
        lock.lock(); defer { lock.unlock() }
        return counters.latency ?? clock.rtt
    }

    // MARK: - connection lifecycle (queue)

    private func open(initial: Bool) {
        generation += 1
        let gen = generation
        helloSeen = false
        deniedWith = nil
        byeReason = nil
        diag?("connect: initial=\(initial) retry=\(retry)")
        let ws = WebSocket(url: address.webSocketURL, userAgent: Self.userAgent, proxy: proxy, queue: queue) { [weak self] e in
            guard let self, self.generation == gen else { return }
            self.handle(e)
        }
        socket = ws
        ws.start()
        queue.asyncAfter(deadline: .now() + (initial ? 10 : 15)) { [weak self] in
            guard let self, self.generation == gen, !self.authed else { return }
            self.attemptFailed(.unreachable("timed out"))
        }
    }

    private func handle(_ e: WebSocket.Event) {
        switch e {
        case .ready:
            lastInbound = Clock.nowMs()
            diag?("ws ready")
        case .waiting(let err):
            // Network.framework would keep retrying; on the first attempt a definite answer
            // is better than a spinner. Reconnects wait (Wi-Fi coming back, etc.).
            guard !everConnected else { return }
            if err.isNameResolution {
                attemptFailed(.unreachable(nil))
            } else if err.isTLS {
                attemptFailed(.tls(err.localizedDescription))
            } else if err.isOffline {
                attemptFailed(.offline)
            } else if err.isRefused {
                attemptFailed(.unreachable("connection refused — is Darpan running there?"))
            }
        case .text(let d):
            lastInbound = Clock.nowMs()
            if d.count <= Msg.maxTextMessage, let m = Incoming(d) { onMessage(m) }
        case .binary(let d):
            lastInbound = Clock.nowMs()
            onVideo(d)
        case .closed(let code, let err):
            socket = nil
            ended(code: code, error: err)
        }
    }

    /// The current attempt failed before sign-in completed.
    private func attemptFailed(_ f: Failure) {
        diag?("attempt failed: \(Self.failureSummary(f)) everConnected=\(everConnected)")
        generation += 1
        teardown()
        if everConnected {
            scheduleReconnect()
        } else {
            publish(.failed(f))
        }
    }

    private func ended(code: UInt16?, error: NWError?) {
        generation += 1
        let wasAuthed = authed
        diag?("closed: code=\(code.map(String.init) ?? "-") err=\(error.map(Self.errorSummary) ?? "-") wasAuthed=\(wasAuthed) everConnected=\(everConnected)")
        teardown()
        if let f = deniedWith { publish(.failed(f)); return }
        switch code {
        case 4003?: publish(.failed(.kicked(byeReason))); return
        case 4004?: hostRestarting = true; scheduleReconnect(); return
        case 4001?: publish(.failed(.denied)); return
        case 4005?: publish(.failed(.busy)); return
        case 4000?, 4002?, 1002?, 1003?, 1007?, 1009?:
            publish(.failed(.protocolError("closed with code \(code!)"))); return
        default: break
        }
        if everConnected {
            scheduleReconnect()
        } else if let error, error.isTLS {
            publish(.failed(.tls(error.localizedDescription)))
        } else if let error, error.isOffline {
            publish(.failed(.offline))
        } else {
            let detail = error?.localizedDescription ?? (wasAuthed || helloSeen ? "the connection closed" : nil)
            publish(.failed(.unreachable(detail)))
        }
    }

    private func scheduleReconnect() {
        publish(.reconnecting(restarting: hostRestarting))
        guard !screensOff else { reconnectHeld = true; return }   // until a screen wakes
        let delay = min(10, 0.4 * pow(2, Double(min(retry, 10))))
        retry += 1
        diag?("reconnect: delay=\(String(format: "%.1f", delay))s attempt=\(retry) restarting=\(hostRestarting)")
        let gen = generation
        queue.asyncAfter(deadline: .now() + delay) { [weak self] in
            guard let self, self.generation == gen else { return }
            if self.screensOff { self.reconnectHeld = true; return }   // the screens went dark meanwhile
            self.open(initial: false)
        }
    }

    /// Drops the socket and everything that belongs to a session; `sent` once its close frame is out.
    private func teardown(sent: (() -> Void)? = nil) {
        if let s = socket { s.close(sent: sent) } else { sent?() }
        socket = nil
        lock.lock()
        live = nil
        lock.unlock()
        authed = false
        streaming = false
        stream = nil
        pingTimer?.cancel()
        pingTimer = nil
        decoder.invalidate()
        audio?.close()
        audio = nil
        hostHasAudio = false
        audioToast = false
        audioRetry = 65
        uploads.cancelAll(reason: "connection lost")
    }

    private func updateActivity() {
        let want = sessionActive && wantVideo
        if want && activity == nil {
            // Timer/IO precision while streaming; idle system sleep stays allowed
            // (a forgotten session shouldn't keep a laptop awake — it reconnects after wake).
            activity = ProcessInfo.processInfo.beginActivity(
                options: [.userInitiatedAllowingIdleSystemSleep, .latencyCritical], reason: "Remote desktop session")
        } else if !want, let a = activity {
            ProcessInfo.processInfo.endActivity(a)
            activity = nil
        }
    }

    private func publish(_ s: State) {
        switch s {
        case .connected, .reconnecting: sessionActive = true
        case .idle, .failed, .connecting: sessionActive = false
        }
        updateActivity()
        DispatchQueue.main.async { [weak self] in
            guard let self else { return }
            self.state = s
            self.delegate?.clientStateChanged(self)
        }
    }

    private func emit(_ e: Event) {
        DispatchQueue.main.async { [weak self] in
            guard let self else { return }
            self.delegate?.client(self, received: e)
        }
    }

    // MARK: - messages (queue)

    private func onMessage(_ m: Incoming) {
        switch m.type {
        case "hello": onHello(m)
        case "ok": onOK(m)
        case "denied": onDenied(m)
        case "bye": byeReason = m.string("reason")
        case "stream": onStream(m)
        case "pong":
            guard let c = m.double("c"), let s = m.double("s") else { return }
            let now = Clock.nowMs()
            lock.lock()
            clock.pong(c: c, s: s, now: now)
            lock.unlock()
        case "stats":
            let h = HostStats(fps: m.double("fps") ?? 0, kbps: m.double("kbps") ?? 0, captureMs: m.double("cap_ms") ?? 0,
                              encodeMs: m.double("enc_ms") ?? 0, targetKbps: m.double("br") ?? 0,
                              rtt: m.double("rtt") ?? 0, queueMs: m.double("q") ?? 0)
            lock.lock()
            counters.host = h
            lock.unlock()
        case "cur":
            guard let id = m.int("id") else { return }
            emit(.cursor(Cursor(id: id, png: m.data("png"), width: m.int("w") ?? 0, height: m.int("h") ?? 0,
                                hotX: m.int("hx") ?? 0, hotY: m.int("hy") ?? 0)))
        case "audio":
            onAudio(m)
        case "clip":
            guard let text = m.string("text") else { return }
            let initial = !clipSeen
            clipSeen = true
            emit(.clipboard(text, initial: initial))
        case "modes":
            emit(.modes(Modes(incoming: m)))
        case "screen":
            if let w = m.int("w"), let h = m.int("h"), w > 0, h > 0 { emit(.screen(DisplayMode(w, h))) }
        case "notice":
            if let t = m.string("text"), !t.isEmpty { emit(.notice(t, error: m.string("level") == "error")) }
        case "fs":
            if let token = m.string("token"), let home = m.string("home") {
                emit(.files(FilesAccess(token: token, home: home, inbox: m.string("inbox") ?? home)))
            }
        case "fok", "fack", "fdone", "ferr":
            uploads.handle(m)
        default:
            break                                   // unknown types are ignored (PROTOCOL.md §1)
        }
    }

    private func onHello(_ m: Incoming) {
        guard !helloSeen else { return }
        helloSeen = true
        helloHost = m.string("host")
        guard let kdf = m.object("kdf"), (kdf.string("alg") ?? "pbkdf2-sha256") == "pbkdf2-sha256",
              let saltText = kdf.string("salt"), let salt = Data(base64Encoded: saltText),
              let iter = kdf.int("iter"), let nonce = m.data("nonce"), nonce.count >= 16 else {
            fail(.protocolError("unsupported sign-in"))
            return
        }
        let k: Data
        if let pw = password {
            password = nil
            do {
                k = try Auth.deriveKey(password: pw, salt: salt, iterations: iter)
            } catch {
                fail(.protocolError("unsafe sign-in parameters"))
                return
            }
            key = SavedKey(key: k, salt: saltText, iter: iter)
            keyIsNew = true
            usedPassword = true
        } else if let saved = key {
            guard saved.salt == saltText, saved.iter == iter else {
                key = nil
                emit(.forgetKey)
                fail(.passwordChanged)
                return
            }
            k = saved.key
            usedPassword = false
        } else {
            fail(.needPassword)
            return
        }
        socket?.send(text: Msg.auth(proof: Auth.proof(key: k, nonce: nonce), client: Auth.clientName(), caps: Self.clientCaps) ?? "")
    }

    private func onOK(_ m: Incoming) {
        guard helloSeen, !authed, let s = socket else { return }
        authed = true
        everConnected = true
        retry = 0
        hostRestarting = false
        clipSeen = false
        lock.lock()
        live = s
        clock = ClockSync()
        counters = Counters()
        counters.since = Clock.nowMs()
        lock.unlock()
        let screen = m.object("screen").flatMap { o -> DisplayMode? in
            guard let w = o.int("w"), let h = o.int("h"), w > 0, h > 0 else { return nil }
            return DisplayMode(w, h)
        }
        let caps = (m["caps"] as? [Any])?.compactMap { $0 as? String } ?? []
        diag?("connected: enc=\(m.string("enc") ?? "-") caps=\(caps.joined(separator: ","))")
        emit(.welcome(Welcome(sid: m.string("sid") ?? "", hostName: helloHost, screen: screen, encoder: m.string("enc"),
                              gpu: m.string("gpu"), url: m.string("url"),
                              caps: caps)))
        if keyIsNew, let key {
            keyIsNew = false
            emit(.authenticated(key))
        }
        publish(.connected)
        lastInbound = Clock.nowMs()
        startPing()
        if wantVideo { sendStart() }
        uploads.pump()
        hostHasAudio = ((m["caps"] as? [Any]) ?? []).contains { $0 as? String == "audio" }
        if wantAudio && hostHasAudio { socket?.send(text: Msg.audio(on: true)) }
    }

    /// The host's answer to `audio on`: a token for `/audio`, or an error.
    private func onAudio(_ m: Incoming) {
        guard authed, wantAudio, let token = m.string("token"), let sink = audioSink else {
            if m.string("error") != nil { soundUnavailable() }
            return
        }
        audio?.close()
        let gen = generation
        weak var stream: AudioStream?                   // for the callback; `audio` holds it
        let created = AudioStream(url: address.audioURL, userAgent: Self.userAgent, proxy: proxy, token: token, sink: sink,
                                  onPlaying: { [weak self] in self?.queue.async { self?.audioRetry = 65 } }) {
            [weak self] retry, unavailable in
            self?.queue.async {
                guard let self else { return }
                if self.audio === stream { self.audio = nil }
                // Ended while the session goes on: ask again, unless it was refused; if the host
                // can't capture sound (1011), ask once more after its cooldown.
                if unavailable { self.soundUnavailable() }
                guard retry else { return }
                self.queue.asyncAfter(deadline: .now() + 1) {
                    guard self.generation == gen, self.authed, self.wantAudio, self.hostHasAudio else { return }
                    self.socket?.send(text: Msg.audio(on: true))
                }
            }
        }
        stream = created
        audio = created
    }

    /// The host can't capture sound right now: say so once, and ask again after its 60 s cooldown,
    /// then less and less often (up to every 10 min) while it stays broken.
    private func soundUnavailable() {
        if !audioToast {
            audioToast = true
            emit(.notice("No sound from the remote computer right now.", error: false))
        }
        let gen = generation, delay = audioRetry
        audioRetry = min(600, audioRetry * 2)
        queue.asyncAfter(deadline: .now() + delay) { [weak self] in
            guard let self, self.generation == gen, self.authed, self.wantAudio, self.hostHasAudio, self.audio == nil else { return }
            self.socket?.send(text: Msg.audio(on: true))
        }
    }

    private func onDenied(_ m: Incoming) {
        let retry = max(0, m.int("retry") ?? 0)
        switch m.string("reason") {
        case "password":
            key = nil
            if usedPassword {
                deniedWith = .wrongPassword(retry: retry)
            } else {
                emit(.forgetKey)
                deniedWith = .savedKeyExpired
            }
        case "locked": deniedWith = .locked(retry: retry)
        case "no_password": deniedWith = .noPassword
        case "busy": deniedWith = .busy
        default: deniedWith = .denied
        }
    }

    /// Ends the session with a failure that reconnecting can't fix.
    private func fail(_ f: Failure) {
        generation += 1
        teardown()
        publish(.failed(f))
    }

    private func startPing(sendNow: Bool = true) {
        pingTimer?.cancel()
        let interval: Double = wantVideo ? 2 : 10
        let leeway: DispatchTimeInterval = wantVideo ? .milliseconds(100) : .seconds(1)
        let t = DispatchSource.makeTimerSource(queue: queue)
        t.schedule(deadline: .now() + interval, repeating: interval, leeway: leeway)
        t.setEventHandler { [weak self] in self?.tick() }
        t.resume()
        pingTimer = t
        if sendNow { ping() }
    }

    private func tick() {
        guard authed else { return }
        let limit: Double = wantVideo ? 6000 : 30_000
        let idleMs = Clock.nowMs() - lastInbound
        if idleMs > limit {   // three pongs missing: the connection is dead
            diag?("watchdog: no inbound for \(Int(idleMs))ms (limit \(Int(limit))ms)")
            ended(code: nil, error: nil)
            return
        }
        ping()
    }

    private func ping() { socket?.send(text: Msg.ping(Clock.nowMs())) }

    // MARK: - video (queue)

    private func sendStart() {
        streaming = true
        socket?.send(text: Msg.start(fps: fps, bitrate: bitrate, fullGPU: fullGPU))
    }

    private func onStream(_ m: Incoming) {
        guard let id = m.int("id"), (0...0xFFFF).contains(id), let w = m.int("w"), let h = m.int("h"),
              w > 0, h > 0 else { return }
        var info = StreamInfo(id: UInt16(id), width: w, height: h, fps: m.int("fps") ?? fps, encoder: m.string("enc") ?? "")
        info.chroma = m.int("chroma") ?? 420
        info.api = m.string("api")
        stream = info
        decoder.requireKeyFrame()
        needKeySince = Clock.nowMs()
        lock.lock()
        counters.stream = info
        lock.unlock()
        diag?("stream: id=\(info.id) \(info.width)x\(info.height)@\(info.fps) enc=\(info.encoder) api=\(info.api ?? "-") chroma=\(info.chroma)")
        emit(.stream(info))
    }

    private func onVideo(_ d: Data) {
        guard let h = d.withUnsafeBytes({ VideoHeader($0) }), let st = stream, h.stream == st.id else { return }   // superseded stream
        lock.lock()
        counters.bytes += d.count
        lock.unlock()
        guard wantVideo else {
            ack(h.stream, h.seq)
            let now = Clock.nowMs()
            if !streaming && now - lastStop > 1000 {      // our stop crossed a (re)start: say it again
                lastStop = now
                socket?.send(text: Msg.stop)
            }
            return
        }
        let wasWaiting = decoder.needKey
        var message = d
        switch decoder.decode(h, message: &message, offset: VideoHeader.size) {
        case .submitted:
            if wasWaiting {
                lock.lock()
                counters.hardware = decoder.isHardwareAccelerated
                lock.unlock()
            }
        case .skipped:
            ack(h.stream, h.seq)
            if decoder.needKey { wantKeyFrame(urgent: false) }
        case .failed(let st):
            ack(h.stream, h.seq)
            decodeFailed(status: st, seq: h.seq, isKey: h.isKey)
        }
    }

    private func ack(_ stream: UInt16, _ seq: UInt32) {
        socket?.send(text: Msg.ack(stream: stream, seq: seq))
    }

    /// VideoToolbox output thread: exactly once per submitted frame.
    private func decoded(_ f: H264Decoder.Frame, _ image: CVImageBuffer?, _ status: OSStatus) {
        if status == noErr, let image { sink?.display(image) }
        let now = Clock.nowMs()
        lock.lock()
        let s = live
        if status == noErr && image != nil {
            counters.frames += 1
            counters.framesTotal += 1
            let ms = now - f.submittedMs
            counters.decodeMs = counters.framesTotal == 1 ? ms : counters.decodeMs * 0.9 + ms * 0.1
            if !f.isRefresh, let l = clock.latency(captureUs: f.captureUs, now: now) { counters.latency = l }
        }
        lock.unlock()
        s?.send(text: Msg.ack(stream: f.stream, seq: f.seq))
        if status != noErr {
            queue.async { [weak self] in self?.decodeFailed(status: status, seq: f.seq, isKey: f.isKey) }
        }
    }

    private func decodeFailed(status: OSStatus, seq: UInt32, isKey: Bool) {
        guard authed else { return }
        let now = Clock.nowMs()
        if now - lastDecodeError > 250 {             // one burst counts once
            decodeErrors = decodeErrors.filter { now - $0 < 10_000 } + [now]
            if decodeErrors.count > 6 && !warnedDecoder {
                warnedDecoder = true
                emit(.notice("The video keeps failing to decode. Still trying…", error: true))
            }
        }
        diag?("decode error: status=\(status) seq=\(seq) key=\(isKey) burst10s=\(decodeErrors.count)")
        lastDecodeError = now
        if !decoder.needKey { needKeySince = now }
        decoder.requireKeyFrame()
        wantKeyFrame(urgent: true)
    }

    /// `kf`, at most once a second (the host rate-limits too). Non-urgent requests wait a
    /// moment so a stream's own first key frame isn't doubled.
    private func wantKeyFrame(urgent: Bool) {
        let now = Clock.nowMs()
        if !urgent && now - needKeySince < 300 { return }
        guard now - lastKeyRequest >= 1000 else { return }
        lastKeyRequest = now
        diag?("kf: urgent=\(urgent) needKeyMs=\(Int(now - needKeySince))")
        socket?.send(text: Msg.kf)
    }

    private static func errorSummary(_ e: NWError) -> String {
        switch e {
        case .posix(let c): return "posix(\(c.rawValue))"
        case .dns(let c): return "dns(\(c))"
        case .tls(let c): return "tls(\(c))"
        default: return "nw(other)"
        }
    }

    private static func failureSummary(_ f: Failure) -> String {
        switch f {
        case .needPassword: return "needPassword"
        case .wrongPassword(let r): return "wrongPassword(retry=\(r))"
        case .locked(let r): return "locked(retry=\(r))"
        case .noPassword: return "noPassword"
        case .busy: return "busy"
        case .passwordChanged: return "passwordChanged"
        case .savedKeyExpired: return "savedKeyExpired"
        case .denied: return "denied"
        case .unreachable: return "unreachable"
        case .offline: return "offline"
        case .tls: return "tls"
        case .kicked: return "kicked"
        case .protocolError: return "protocolError"
        }
    }

    static let userAgent: String = {
        let v = ProcessInfo.processInfo.operatingSystemVersion
        return "DarpanMac/\(DarpanVersion.string) (macOS \(v.majorVersion).\(v.minorVersion))"
    }()

    private struct Counters {
        var since = 0.0
        var frames = 0
        var bytes = 0
        var framesTotal = 0
        var decodeMs = 0.0
        var latency: Double?
        var host: HostStats?
        var stream: StreamInfo?
        var hardware = false
    }
}

/// File uploads (PROTOCOL.md §7): one file at a time, 256 KiB chunks, at most 512 KiB
/// un-acknowledged. Runs on its own utility queue so reading never delays video.
final class Uploader {
    weak var client: Client?
    private let queue = DispatchQueue(label: "dev.darpan.Darpan.upload", qos: .utility)
    private var pending: [URL] = []
    private var current: Item?
    private var nextId: UInt32 = 1

    private final class Item {
        let id: UInt32
        let url: URL
        let name: String
        let size: Int64
        var handle: FileHandle?
        var sent: Int64 = 0
        var acked: Int64 = 0
        var started = false
        var lastPercent = -1
        init(id: UInt32, url: URL, name: String, size: Int64) {
            self.id = id; self.url = url; self.name = name; self.size = size
        }
    }

    func enqueue(_ urls: [URL]) {
        queue.async {
            self.pending += urls
            self.pumpLocked()
        }
    }

    func pump() { queue.async { self.pumpLocked() } }

    func cancelAll(reason: String) {
        queue.async {
            if let c = self.current {
                self.client?.send(Msg.fabort(id: c.id))
                try? c.handle?.close()
                self.report(.failed(name: c.name, reason: reason))
            }
            self.current = nil
            for u in self.pending { self.report(.failed(name: u.lastPathComponent, reason: reason)) }
            self.pending.removeAll()
        }
    }

    func handle(_ m: Incoming) {
        guard let id = m.int("id") else { return }
        queue.async {
            guard let c = self.current, Int(c.id) == id else { return }
            switch m.type {
            case "fok":
                c.started = true
                self.sendChunks(c)
            case "fack":
                c.acked = Int64(m.int("n") ?? 0)
                let pct = c.size > 0 ? Int(100 * c.acked / c.size) : 100
                if pct != c.lastPercent {
                    c.lastPercent = pct
                    self.report(.progress(name: c.name, fraction: Double(pct) / 100))
                }
                self.sendChunks(c)
            case "fdone":
                try? c.handle?.close()
                self.current = nil
                self.report(.done(name: c.name, path: m.string("path") ?? c.name))
                self.pumpLocked()
            case "ferr":
                try? c.handle?.close()
                self.current = nil
                self.report(.failed(name: c.name, reason: m.string("e") ?? "rejected"))
                self.pumpLocked()
            default:
                break
            }
        }
    }

    private func pumpLocked() {
        guard current == nil, let client, client.isAuthenticated else { return }
        while !pending.isEmpty {
            let url = pending.removeFirst()
            let name = url.lastPathComponent
            let v = try? url.resourceValues(forKeys: [.isRegularFileKey, .fileSizeKey, .isDirectoryKey])
            guard v?.isRegularFile == true, let size = v?.fileSize else {
                report(.failed(name: name, reason: v?.isDirectory == true ? "folders can’t be sent — zip it first"
                                                                          : "not a readable file"))
                continue
            }
            guard let h = try? FileHandle(forReadingFrom: url) else {
                report(.failed(name: name, reason: "can’t read the file"))
                continue
            }
            let item = Item(id: nextId, url: url, name: name, size: Int64(size))
            nextId = nextId &+ 1
            item.handle = h
            current = item
            report(.progress(name: name, fraction: 0))
            client.send(Msg.fput(id: item.id, name: name, size: item.size))
            return
        }
    }

    private func sendChunks(_ c: Item) {
        guard c.started, current === c, let h = c.handle else { return }
        while c.sent < c.size && c.sent - c.acked < Int64(FileChunk.window) {
            let n = Int(min(Int64(FileChunk.maxData), c.size - c.sent))
            guard let data = try? h.read(upToCount: n), data.count == n else {
                client?.send(Msg.fabort(id: c.id))
                try? h.close()
                current = nil
                report(.failed(name: c.name, reason: "the file changed while sending"))
                pumpLocked()
                return
            }
            guard client?.sendBinary(FileChunk.message(id: c.id, data: data)) == true else { return }
            c.sent += Int64(n)
        }
    }

    private func report(_ u: Client.Upload) {
        guard let client else { return }
        DispatchQueue.main.async { [weak client] in
            guard let client else { return }
            client.delegate?.client(client, received: .upload(u))
        }
    }
}
