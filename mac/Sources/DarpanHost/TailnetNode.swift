import Combine
import CTailscale
import DarpanCore
import Foundation

/// The built-in Tailscale node (libtailscale / tsnet), shared by both outgoing viewer connections
/// (loopback SOCKS5 proxy) and incoming host serving (tsnet :443 HTTPS reverse proxy).
///
/// State keys live in `~/Library/Application Support/Darpan/tailscale` (`0700`), protected by an
/// advisory `flock` on `darpan.lock` so two Darpan processes never fight over the same node key.
/// Zero steady-state polling occurs when no UI is watching and serve is settled.
public final class TailnetNode: ObservableObject {
    public static let shared = TailnetNode()

    public enum Phase: Equatable {
        case off
        case starting
        /// Needs a browser sign-in. `url` appears a moment after starting. `again`: the device
        /// was signed in before (its key expired or was removed).
        case needsLogin(url: URL?, again: Bool)
        case running
        case failed(String)
    }

    public struct ServeStatus: Equatable, Codable {
        public let state: String
        public let url: String?
        public let upstream: String?
        public let error: String?
        public let helpURL: String?

        public static let off = ServeStatus(state: "off", url: nil, upstream: nil, error: nil, helpURL: nil)

        public var isRunning: Bool { state == "running" }
        public var isActive: Bool { state != "off" }

        public init(state: String, url: String? = nil, upstream: String? = nil, error: String? = nil, helpURL: String? = nil) {
            self.state = state
            self.url = url
            self.upstream = upstream
            self.error = error
            self.helpURL = helpURL
        }

        private enum CodingKeys: String, CodingKey {
            case state, url, upstream, error
            case helpURL = "help_url"
        }
    }

    public struct Status {
        public struct Peer {
            public let dnsName: String
            public let hostName: String
            public let os: String
            public let online: Bool
            public let curAddr: String
            public let relay: String

            public init(dnsName: String, hostName: String, os: String, online: Bool, curAddr: String, relay: String) {
                self.dnsName = dnsName
                self.hostName = hostName
                self.os = os
                self.online = online
                self.curAddr = curAddr
                self.relay = relay
            }
        }

        public let backendState: String
        public let authURL: URL?
        public let account: String?
        public let dnsName: String?
        public let peers: [Peer]
    }

    @Published public private(set) var phase: Phase = .off
    @Published public private(set) var account: String?
    @Published public private(set) var deviceName: String?
    @Published public private(set) var serveStatus: ServeStatus = .off
    /// The loopback SOCKS5 proxy, once the node is up.
    public private(set) var proxy: SOCKSProxy?

    private let queue = DispatchQueue(label: "dev.darpan.Darpan.tailnet", qos: .userInitiated)
    private var handle: tailscale = -1                  // queue only
    private var lockFD: Int32 = -1                      // queue only
    private var pollers = 0                             // main only
    private var serveArmed = false                      // main only
    private var timer: Timer?                           // main only
    private var pollInterval: TimeInterval = 0          // main only

    public static var appSupportDirectory: URL {
        FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask)[0]
            .appendingPathComponent("Darpan", isDirectory: true)
    }

    public static var directory: URL {
        appSupportDirectory.appendingPathComponent("tailscale", isDirectory: true)
    }

    /// Signed in on an earlier launch: start at launch so the first connect or host share is quick.
    public static var hasState: Bool {
        FileManager.default.fileExists(atPath: directory.appendingPathComponent("tailscaled.state").path)
    }

    /// `darpan-studio-mac` for "Studio Mac".
    public static var hostname: String {
        let name = (Host.current().localizedName ?? "mac").lowercased()
            .replacingOccurrences(of: "’", with: "").replacingOccurrences(of: "'", with: "")
        let slug = name.map { $0.isLetter || $0.isNumber ? String($0) : "-" }.joined()
            .split(separator: "-").joined(separator: "-")
        return "darpan-" + String((slug.isEmpty ? "mac" : slug).prefix(50))
    }

    #if DEBUG
    /// DARPAN_DEBUG_DEMO: pretend to be signed in, with no node at all (screenshots with sample data).
    public static let demo = ProcessInfo.processInfo.environment["DARPAN_DEBUG_DEMO"] != nil
    #endif

    private init() {}

    /// Starts the node (idempotent). Completion runs on main once the proxy exists or starting failed.
    public func start(_ done: ((SOCKSProxy?) -> Void)? = nil) {
        #if DEBUG
        if Self.demo { phase = .running; done?(nil); return }
        #endif
        if let proxy { done?(proxy); return }
        switch phase {
        case .off, .failed: phase = .starting
        default: break
        }
        queue.async {
            let result = self.startOnQueue()
            DispatchQueue.main.async {
                switch result {
                case .success(let p):
                    self.proxy = p
                    self.refresh()
                    done?(p)
                case .failure(let e):
                    self.phase = .failed(e.message)
                    done?(nil)
                }
            }
        }
    }

    /// Arms HTTPS :443 reverse-proxying on the shared tsnet handle to `upstream` (`http://127.0.0.1:<port>`).
    /// Non-blocking and thread-safe: main-actor `@Published` / timer state is always mutated on main.
    public func startServe(upstream: String, proxySecret: String, completion: ((ServeStatus) -> Void)? = nil) {
        let beginOnMain = {
            #if DEBUG
            if Self.demo {
                let demoStatus = ServeStatus(state: "running", url: "https://mac.example.ts.net", upstream: upstream)
                self.serveArmed = true
                self.serveStatus = demoStatus
                completion?(demoStatus)
                return
            }
            #endif
            self.serveArmed = true
            switch self.phase {
            case .off, .failed: self.phase = .starting
            default: break
            }
            self.queue.async {
                let startResult = self.startOnQueue()
                switch startResult {
                case .failure(let e):
                    let status = ServeStatus(state: "error", upstream: upstream, error: e.message)
                    DispatchQueue.main.async {
                        self.phase = .failed(e.message)
                        if self.serveArmed { self.serveStatus = status }
                        self.updatePollTimer()
                        completion?(status)
                    }
                case .success(let proxy):
                    let rc = upstream.withCString { up in
                        proxySecret.withCString { sec in
                            tailscale_serve_start(self.handle, up, sec)
                        }
                    }
                    let status: ServeStatus
                    if rc == 0 {
                        status = self.serveStatusOnQueue()
                    } else {
                        status = ServeStatus(state: "error", upstream: upstream, error: self.error(self.handle).message)
                    }
                    let nodeStatus = self.statusOnQueue()
                    DispatchQueue.main.async {
                        self.proxy = proxy
                        if let nodeStatus { self.apply(nodeStatus) }
                        if self.serveArmed {
                            self.serveStatus = status
                        } else {
                            // `stopServe()` arrived while `startServe` was in flight: disarm immediately.
                            self.queue.async {
                                if self.handle >= 0 { _ = tailscale_serve_stop(self.handle) }
                            }
                            self.serveStatus = .off
                        }
                        self.updatePollTimer()
                        completion?(self.serveStatus)
                    }
                }
            }
        }
        if Thread.isMainThread { beginOnMain() } else { DispatchQueue.main.async(execute: beginOnMain) }
    }

    /// Stops HTTPS :443 reverse-proxying while keeping the shared node open for viewer traffic.
    public func stopServe(completion: (() -> Void)? = nil) {
        let disarmOnMain = {
            self.serveArmed = false
            self.serveStatus = .off
            self.updatePollTimer()
        }
        if Thread.isMainThread { disarmOnMain() } else { DispatchQueue.main.async(execute: disarmOnMain) }
        queue.async {
            if self.handle >= 0 {
                _ = tailscale_serve_stop(self.handle)
            }
            if let completion {
                DispatchQueue.main.async(execute: completion)
            }
        }
    }

    /// Calls back once the backend has settled (NeedsLogin, Running or an error), polling every
    /// 100 ms for up to `timeout`: right after starting, a node with saved keys is still Starting.
    public func settle(timeout: TimeInterval = 15, _ done: @escaping (Phase) -> Void) {
        let deadline = Date().addingTimeInterval(timeout)
        func check() {
            refresh { [weak self] _ in
                guard let self else { return }
                switch self.phase {
                case .starting, .off:
                    if Date() < deadline {
                        DispatchQueue.main.asyncAfter(deadline: .now() + 0.1, execute: check)
                    } else {
                        done(self.phase)
                    }
                default:
                    done(self.phase)
                }
            }
        }
        check()
    }

    /// On quit: stops serving and leaves the tailnet cleanly (the device stays signed in).
    public func stop() {
        queue.sync {
            if handle >= 0 {
                _ = tailscale_serve_stop(handle)
                _ = tailscale_close(handle)
            }
            handle = -1
        }
    }

    /// Poll the status while a view shows it (connect window, share tab, sign-in). Balanced with `unwatch`.
    /// Polls every 1 s while starting/signing in/arming serve, then backs off to 10 s once settled.
    public func watch() {
        #if DEBUG
        if Self.demo { return }
        #endif
        pollers += 1
        refresh()
        updatePollTimer()
    }

    public func unwatch() {
        pollers = max(0, pollers - 1)
        updatePollTimer()
    }

    private func updatePollTimer() {
        let serveSettling = serveArmed && serveStatus.state != "running" && serveStatus.state != "error"
        guard pollers > 0 || serveSettling else {
            timer?.invalidate()
            timer = nil
            pollInterval = 0
            return
        }
        let want: TimeInterval = (phase != .running || serveSettling) ? 1 : 10
        guard timer == nil || pollInterval != want else { return }
        timer?.invalidate()
        pollInterval = want
        let t = Timer(timeInterval: want, repeats: true) { [weak self] _ in self?.refresh() }
        t.tolerance = want * 0.25
        RunLoop.main.add(t, forMode: .common)
        timer = t
    }

    /// Reads the node's status (and serve status when armed) once (in memory, no network).
    public func refresh(_ done: ((Status?) -> Void)? = nil) {
        let checkServe = serveArmed
        queue.async {
            let s = self.statusOnQueue()
            let serve = checkServe ? self.serveStatusOnQueue() : nil
            DispatchQueue.main.async {
                if let s { self.apply(s) }
                if let serve, self.serveArmed, serve != self.serveStatus {
                    self.serveStatus = serve
                }
                self.updatePollTimer()
                done?(s)
            }
        }
    }

    /// How the connection to `host` travels: "direct 203.0.113.5:41641" or "relay ord". Nil if unknown.
    public func path(to host: String, _ done: @escaping (String?) -> Void) {
        refresh { s in
            let h = host.lowercased()
            let peer = s?.peers.first { $0.dnsName.lowercased().trimmingCharacters(in: CharacterSet(charactersIn: ".")) == h }
            if let p = peer {
                if !p.curAddr.isEmpty { done("direct \(p.curAddr)") } else if !p.relay.isEmpty { done("relay \(p.relay)") } else { done(nil) }
            } else {
                done(nil)
            }
        }
    }

    // MARK: - queue

    private struct CError: Error { let message: String }

    private func startOnQueue() -> Result<SOCKSProxy, CError> {
        if handle < 0 {
            let dir = Self.directory
            do {
                try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true,
                                                        attributes: [.posixPermissions: 0o700])
                try FileManager.default.setAttributes([.posixPermissions: 0o700], ofItemAtPath: dir.path)
            } catch {
                return .failure(CError(message: "Can’t create \(dir.path): \(error.localizedDescription)"))
            }
            // One node per state directory: a second Darpan process running the same node key
            // would take over its WireGuard path and stall the first one's session.
            if lockFD < 0 {
                let fd = open(dir.appendingPathComponent("darpan.lock").path, O_RDWR | O_CREAT | O_CLOEXEC, 0o600)
                guard fd >= 0, flock(fd, LOCK_EX | LOCK_NB) == 0 else {
                    if fd >= 0 { close(fd) }
                    return .failure(CError(message: "Another copy of Darpan is using the private network. "
                                           + "Quit it first (only one Darpan app can own the built-in tailnet at once)."))
                }
                lockFD = fd                                  // held until the process exits
            }
            let h = tailscale_new()
            guard h >= 0 else { return .failure(CError(message: "Couldn’t create the network node.")) }
            _ = tailscale_set_dir(h, dir.path)
            _ = tailscale_set_hostname(h, Self.hostname)
            _ = tailscale_set_logfd(h, -1)
            guard tailscale_start(h) == 0 else {
                let e = error(h)
                _ = tailscale_close(h)
                return .failure(e)
            }
            handle = h
        }
        var addr = [CChar](repeating: 0, count: 64)
        var proxyCred = [CChar](repeating: 0, count: 33)
        var apiCred = [CChar](repeating: 0, count: 33)
        guard tailscale_loopback(handle, &addr, addr.count, &proxyCred, &apiCred) == 0 else { return .failure(error(handle)) }
        let a = String(cString: addr)
        guard let colon = a.lastIndex(of: ":"), let port = UInt16(a[a.index(after: colon)...]) else {
            return .failure(CError(message: "Unexpected proxy address \(a)"))
        }
        let host = String(a[..<colon]).trimmingCharacters(in: CharacterSet(charactersIn: "[]"))
        return .success(SOCKSProxy(host: host, port: port, username: "tsnet", password: String(cString: proxyCred)))
    }

    private func error(_ h: tailscale) -> CError {
        var buf = [CChar](repeating: 0, count: 512)
        _ = tailscale_errmsg(h, &buf, buf.count)
        let m = String(cString: buf)
        return CError(message: m.isEmpty ? "The network node didn’t start." : m)
    }

    private func statusOnQueue() -> Status? {
        guard handle >= 0 else { return nil }
        var out: UnsafeMutablePointer<CChar>?
        guard tailscale_status_json(handle, &out) == 0, let out else { return nil }
        defer { free(out) }
        guard let obj = try? JSONSerialization.jsonObject(with: Data(bytes: out, count: strlen(out))) as? [String: Any] else { return nil }
        let me = obj["Self"] as? [String: Any]
        var account: String?
        if let uid = me?["UserID"] as? NSNumber, let users = obj["User"] as? [String: Any],
           let u = users[uid.stringValue] as? [String: Any] {
            account = u["LoginName"] as? String
        }
        let peers = ((obj["Peer"] as? [String: Any]) ?? [:]).values.compactMap { $0 as? [String: Any] }.map {
            Status.Peer(dnsName: $0["DNSName"] as? String ?? "", hostName: $0["HostName"] as? String ?? "",
                        os: $0["OS"] as? String ?? "", online: $0["Online"] as? Bool ?? false, curAddr: $0["CurAddr"] as? String ?? "",
                        relay: $0["Relay"] as? String ?? "")
        }
        let url = (obj["AuthURL"] as? String).flatMap { $0.isEmpty ? nil : URL(string: $0) }
        return Status(backendState: obj["BackendState"] as? String ?? "", authURL: url, account: account,
                      dnsName: (me?["DNSName"] as? String).map { $0.trimmingCharacters(in: CharacterSet(charactersIn: ".")) },
                      peers: peers)
    }

    private func serveStatusOnQueue() -> ServeStatus {
        guard handle >= 0 else { return .off }
        var out: UnsafeMutablePointer<CChar>?
        guard tailscale_serve_status_json(handle, &out) == 0, let out else { return .off }
        defer { free(out) }
        let data = Data(bytes: out, count: strlen(out))
        return (try? JSONDecoder().decode(ServeStatus.self, from: data)) ?? .off
    }

    private func apply(_ s: Status) {
        let nextPhase: Phase?
        switch s.backendState {
        case "Running":
            nextPhase = .running
            if !UserDefaults.standard.bool(forKey: "tailnetSignedIn") {
                UserDefaults.standard.set(true, forKey: "tailnetSignedIn")
            }
        case "NeedsLogin", "NeedsMachineAuth":
            nextPhase = .needsLogin(url: s.authURL, again: UserDefaults.standard.bool(forKey: "tailnetSignedIn"))
        case "Starting", "NoState", "":
            nextPhase = phase != .running ? .starting : nil
        default:
            nextPhase = nil
        }
        if let nextPhase, nextPhase != phase { phase = nextPhase }
        if s.account != account { account = s.account }
        if s.dnsName != deviceName { deviceName = s.dnsName }
    }
}
