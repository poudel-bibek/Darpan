import CryptoKit
import DarpanCore
import Darwin
import Foundation
import Network

/// Parsed HTTP/1.1 request head.
struct HostHTTPRequest {
    let method: String
    let path: String
    let query: String
    let headers: [String: String]
}

/// Thin raw TCP connection wrapper used by `HostServer` and `FsServer` so pre-read bytes
/// buffered after HTTP headers stay in order for `/fs/` uploads and WebSocket upgrades.
final class HostHTTPConn {
    let connection: NWConnection
    let queue: DispatchQueue
    private let lock = NSLock()
    private var buffer = Data()

    init(_ connection: NWConnection, queue: DispatchQueue) {
        self.connection = connection
        self.queue = queue
    }

    func pushBack(_ data: Data) {
        guard !data.isEmpty else { return }
        lock.lock()
        buffer.insert(contentsOf: data, at: 0)
        lock.unlock()
    }

    func takeBuffered() -> Data {
        lock.lock()
        let d = buffer
        buffer = Data()
        lock.unlock()
        return d
    }

    /// Blocking read for worker threads (`FsServer`): returns up to `maxBytes` bytes, or nil on EOF/error/timeout.
    func readUpTo(maxBytes: Int, timeout: TimeInterval, cancelOnTimeout: Bool = true) -> Data? {
        lock.lock()
        if !buffer.isEmpty {
            let take = min(maxBytes, buffer.count)
            let out = Data(buffer.prefix(take))
            buffer.removeFirst(take)
            lock.unlock()
            return out
        }
        lock.unlock()

        let sem = DispatchSemaphore(value: 0)
        let resultLock = NSLock()
        var result: Data?
        connection.receive(minimumIncompleteLength: 1, maximumLength: maxBytes) { data, _, isComplete, error in
            resultLock.lock()
            if error == nil, let data, !data.isEmpty {
                result = data
            } else if isComplete {
                result = nil
            }
            resultLock.unlock()
            sem.signal()
        }
        if sem.wait(timeout: .now() + timeout) == .timedOut {
            if cancelOnTimeout { connection.cancel() }
            return nil
        }
        resultLock.lock()
        let out = result
        resultLock.unlock()
        return out
    }

    func readExact(count: Int, timeout: TimeInterval) -> Data? {
        var out = Data()
        out.reserveCapacity(count)
        let deadline = Date().addingTimeInterval(timeout)
        while out.count < count {
            let rem = deadline.timeIntervalSinceNow
            if rem <= 0 { return nil }
            guard let chunk = readUpTo(maxBytes: count - out.count, timeout: rem), !chunk.isEmpty else { return nil }
            out.append(chunk)
        }
        return out
    }

    func drainQuietly(bytes: Int64, seconds: TimeInterval) {
        var left = bytes
        let deadline = Date().addingTimeInterval(seconds)
        while left > 0 {
            let rem = deadline.timeIntervalSinceNow
            if rem <= 0 { break }
            guard let chunk = readUpTo(maxBytes: Int(min(left, 65_536)), timeout: rem, cancelOnTimeout: false),
                  !chunk.isEmpty else { break }
            left -= Int64(chunk.count)
        }
    }

    func sendSync(_ data: Data) -> Bool {
        let sem = DispatchSemaphore(value: 0)
        let resultLock = NSLock()
        var ok = false
        connection.send(content: data, completion: .contentProcessed { err in
            resultLock.lock()
            ok = (err == nil)
            resultLock.unlock()
            sem.signal()
        })
        if sem.wait(timeout: .now() + 60) == .timedOut {
            connection.cancel()
            return false
        }
        resultLock.lock()
        let res = ok
        resultLock.unlock()
        return res
    }
}

/// Framed RFC 6455 WebSocket over a raw `NWConnection` after `HTTP/1.1 101 Switching Protocols`.
/// Tracks `pendingBytes` so audio broadcasting drops slow subscribers above 32 KiB (PROTOCOL.md §12).
///
/// Handlers (`onText`, `onBinary`, `onClose`) are synchronized under `sendLock`. Callers MUST wire
/// handlers before invoking `start()` so early or pipelined frames are never dropped.
public final class HostWebSocket {
    public static let maxTextBytes = 2 << 20    // 2 MiB (PROTOCOL.md §1)
    public static let maxBinaryBytes = 8 << 20  // 8 MiB (PROTOCOL.md §1)

    public let source: String
    public let path: String
    public let headers: [String: String]

    public var onText: ((Data) -> Void)? {
        get { sendLock.lock(); defer { sendLock.unlock() }; return _onText }
        set { sendLock.lock(); _onText = newValue; sendLock.unlock() }
    }

    public var onBinary: ((Data) -> Void)? {
        get { sendLock.lock(); defer { sendLock.unlock() }; return _onBinary }
        set { sendLock.lock(); _onBinary = newValue; sendLock.unlock() }
    }

    public var onClose: ((UInt16?) -> Void)? {
        get { sendLock.lock(); defer { sendLock.unlock() }; return _onClose }
        set {
            sendLock.lock()
            let alreadyClosed = closed
            let code = closeCode
            if alreadyClosed {
                _onClose = nil
                sendLock.unlock()
                if let newValue {
                    queue.async { newValue(code) }
                }
            } else {
                _onClose = newValue
                sendLock.unlock()
            }
        }
    }

    public var pendingBytes: Int {
        sendLock.lock(); defer { sendLock.unlock() }
        return _pendingBytes
    }

    private let conn: NWConnection
    private let queue: DispatchQueue
    private let sendLock = NSLock()
    private var _pendingBytes = 0
    private var closed = false
    private var closeCode: UInt16?
    private var started = false
    private var _onText: ((Data) -> Void)?
    private var _onBinary: ((Data) -> Void)?
    private var _onClose: ((UInt16?) -> Void)?

    // Accessed on `queue` only.
    private var rxBuffer = Data()
    private var fragOpcode: UInt8?
    private var fragPayload = Data()

    init(connection: NWConnection, queue: DispatchQueue, initialBytes: Data,
         source: String, path: String, headers: [String: String]) {
        self.conn = connection
        self.queue = queue
        self.rxBuffer = initialBytes
        self.source = source
        self.path = path
        self.headers = headers
    }

    public func start() {
        queue.async { [weak self] in
            guard let self, !self.started else { return }
            self.started = true
            self.drainFrames()
            self.sendLock.lock()
            let isClosed = self.closed
            self.sendLock.unlock()
            if !isClosed { self.receiveMore() }
        }
    }

    public func sendText(_ text: String) {
        sendFrame(opcode: 0x1, payload: Data(text.utf8))
    }

    public func sendJSON(_ obj: [String: Any]) {
        guard let data = try? JSONSerialization.data(withJSONObject: obj, options: [.withoutEscapingSlashes]) else { return }
        sendFrame(opcode: 0x1, payload: data)
    }

    public func sendBinary(_ data: Data) {
        sendFrame(opcode: 0x2, payload: data)
    }

    public func close(code: UInt16 = 1000, reason: String = "") {
        sendLock.lock()
        let already = closed
        closed = true
        closeCode = code
        let cb = _onClose
        _onClose = nil
        _onText = nil
        _onBinary = nil
        sendLock.unlock()
        guard !already else { return }

        var body = Data([UInt8((code >> 8) & 0xFF), UInt8(code & 0xFF)])
        body.append(Data(reason.utf8.prefix(120)))
        let frame = Self.encodeFrame(opcode: 0x8, payload: body)
        let connection = conn
        conn.send(content: frame, completion: .contentProcessed { _ in
            connection.cancel()
        })
        // Fallback cancel in case a dead peer stalls the TCP send buffer indefinitely.
        queue.asyncAfter(deadline: .now() + 2) {
            connection.cancel()
        }
        if let cb {
            queue.async { cb(code) }
        }
    }

    public func abort() {
        sendLock.lock()
        let already = closed
        closed = true
        closeCode = nil
        let cb = _onClose
        _onClose = nil
        _onText = nil
        _onBinary = nil
        sendLock.unlock()
        guard !already else { return }
        conn.cancel()
        if let cb {
            queue.async { cb(nil) }
        }
    }

    private func sendFrame(opcode: UInt8, payload: Data) {
        let frame = Self.encodeFrame(opcode: opcode, payload: payload)
        let count = frame.count
        sendLock.lock()
        if closed {
            sendLock.unlock()
            return
        }
        _pendingBytes += count
        sendLock.unlock()

        conn.send(content: frame, completion: .contentProcessed { [weak self] err in
            guard let self else { return }
            self.sendLock.lock()
            self._pendingBytes = max(0, self._pendingBytes - count)
            self.sendLock.unlock()
            if err != nil { self.abort() }
        })
    }

    private static func encodeFrame(opcode: UInt8, payload: Data) -> Data {
        let n = payload.count
        var hdr = Data()
        hdr.reserveCapacity(10 + n)
        hdr.append(0x80 | (opcode & 0x0F))
        if n < 126 {
            hdr.append(UInt8(n))
        } else if n < 65_536 {
            hdr.append(126)
            hdr.append(UInt8((n >> 8) & 0xFF))
            hdr.append(UInt8(n & 0xFF))
        } else {
            hdr.append(127)
            let u = UInt64(n)
            for shift in stride(from: 56, through: 0, by: -8) {
                hdr.append(UInt8((u >> shift) & 0xFF))
            }
        }
        hdr.append(payload)
        return hdr
    }

    private func receiveMore() {
        conn.receive(minimumIncompleteLength: 1, maximumLength: 65_536) { [weak self] data, _, isComplete, error in
            guard let self else { return }
            if let data, !data.isEmpty {
                self.rxBuffer.append(data)
                self.drainFrames()
            }
            if error != nil || isComplete {
                self.abort()
                return
            }
            self.sendLock.lock()
            let isClosed = self.closed
            self.sendLock.unlock()
            if !isClosed { self.receiveMore() }
        }
    }

    private func drainFrames() {
        while true {
            sendLock.lock()
            let isClosed = closed
            sendLock.unlock()
            if isClosed { return }

            guard rxBuffer.count >= 2 else { return }
            let b0 = rxBuffer[rxBuffer.startIndex]
            let b1 = rxBuffer[rxBuffer.startIndex + 1]
            let fin = (b0 & 0x80) != 0
            let rsv = (b0 & 0x70) != 0
            let opcode = b0 & 0x0F
            let masked = (b1 & 0x80) != 0
            var length = UInt64(b1 & 0x7F)
            var offset = 2

            if rsv || !masked {
                close(code: 1002)
                return
            }
            if length == 126 {
                guard rxBuffer.count >= 4 else { return }
                length = UInt64(rxBuffer[rxBuffer.startIndex + 2]) << 8 | UInt64(rxBuffer[rxBuffer.startIndex + 3])
                offset = 4
            } else if length == 127 {
                guard rxBuffer.count >= 10 else { return }
                length = 0
                for i in 0..<8 {
                    length = (length << 8) | UInt64(rxBuffer[rxBuffer.startIndex + 2 + i])
                }
                // RFC 6455 §5.2: the most significant bit of a 64-bit payload length MUST be 0.
                if (length & (1 << 63)) != 0 {
                    close(code: 1002)
                    return
                }
                offset = 10
            }

            let isControl = opcode >= 8
            if isControl {
                // Only Close (0x8), Ping (0x9), Pong (0xA) are defined control opcodes.
                if (opcode != 0x8 && opcode != 0x9 && opcode != 0xA) || length > 125 || !fin {
                    close(code: 1002)
                    return
                }
            } else {
                let effOp = (opcode == 0) ? (fragOpcode ?? 0xFF) : opcode
                if (effOp != 1 && effOp != 2) || ((opcode == 0) != (fragOpcode != nil)) {
                    close(code: 1002)
                    return
                }
                let limit = UInt64(effOp == 1 ? Self.maxTextBytes : Self.maxBinaryBytes)
                // Overflow-safe check against max message size.
                if length > limit || UInt64(fragPayload.count) > limit - length {
                    close(code: 1009)
                    return
                }
            }

            let headerBytes = UInt64(offset + 4)
            guard UInt64(rxBuffer.count) >= headerBytes && UInt64(rxBuffer.count) - headerBytes >= length else { return }

            let maskStart = rxBuffer.startIndex + offset
            let mask: [UInt8] = [
                rxBuffer[maskStart],
                rxBuffer[maskStart + 1],
                rxBuffer[maskStart + 2],
                rxBuffer[maskStart + 3],
            ]
            let payloadCount = Int(length)
            var payload = Data(count: payloadCount)
            if payloadCount > 0 {
                payload.withUnsafeMutableBytes { outRaw in
                    rxBuffer.withUnsafeBytes { inRaw in
                        let src = inRaw.baseAddress!.advanced(by: offset + 4).assumingMemoryBound(to: UInt8.self)
                        let dst = outRaw.baseAddress!.assumingMemoryBound(to: UInt8.self)
                        for i in 0..<payloadCount {
                            dst[i] = src[i] ^ mask[i & 3]
                        }
                    }
                }
            }
            rxBuffer.removeFirst(Int(headerBytes) + payloadCount)

            switch opcode {
            case 0x8: // Close
                let peerCode: UInt16? = payload.count >= 2
                    ? (UInt16(payload[0]) << 8 | UInt16(payload[1]))
                    : nil
                close(code: peerCode ?? 1000)
                return
            case 0x9: // Ping
                sendFrame(opcode: 0xA, payload: payload)
            case 0xA: // Pong
                break
            default:
                if fragOpcode == nil { fragOpcode = opcode }
                fragPayload.append(payload)
                if fin {
                    let kind = fragOpcode!
                    let msg = fragPayload
                    fragOpcode = nil
                    fragPayload = Data()
                    sendLock.lock()
                    let textCb = _onText
                    let binCb = _onBinary
                    sendLock.unlock()
                    if kind == 1 {
                        textCb?(msg)
                    } else {
                        binCb?(msg)
                    }
                }
            }
        }
    }
}

/// Loopback-only HTTP/1.1 + RFC 6455 WebSocket server (`127.0.0.1:<port>`).
///
/// Serves static browser assets (`WebAssets`), `GET /api/info`, `/fs/*` (`FsServer`),
/// and upgrades `/ws` & `/audio` to `HostWebSocket`.
public final class HostServer {
    public static let maxHeaderBytes = 16 * 1024
    private static let wsGUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"

    public let proxySecret: String
    public private(set) var port: UInt16 = 0

    public var infoProvider: (() -> [String: Any])?
    public var onWebSocket: ((HostWebSocket) -> Void)?
    public var onAudioSocket: ((HostWebSocket) -> Void)?

    private let assets: WebAssets
    private let fs: FsServer
    private let queue = DispatchQueue(label: "dev.darpan.host.http", qos: .userInteractive)
    private var listener: NWListener?
    private let localHostname: String

    public init(assets: WebAssets, fs: FsServer, proxySecret: String = HostAuth.randomBase64URL(24)) {
        self.assets = assets
        self.fs = fs
        self.proxySecret = proxySecret
        let h = ProcessInfo.processInfo.hostName.lowercased()
        self.localHostname = h.hasSuffix(".local") ? String(h.dropLast(6)) : h
    }

    deinit {
        // Never call `queue.sync` in deinit (could deadlock if last reference drops on `queue`).
        listener?.stateUpdateHandler = nil
        listener?.newConnectionHandler = nil
        listener?.cancel()
    }

    /// Starts listening on `127.0.0.1:<requestedPort>` (`0` picks an ephemeral port).
    public func start(port requestedPort: UInt16 = 0, completion: @escaping (Result<UInt16, Error>) -> Void) {
        queue.async { [weak self] in
            guard let self else { return }
            self.stopOnQueue()

            let tcp = NWProtocolTCP.Options()
            tcp.noDelay = true
            tcp.enableKeepalive = true
            tcp.keepaliveIdle = 30
            tcp.keepaliveInterval = 10
            tcp.keepaliveCount = 3

            let params = NWParameters(tls: nil, tcp: tcp)
            params.allowLocalEndpointReuse = true
            params.requiredInterfaceType = .loopback
            let epPort: NWEndpoint.Port = requestedPort == 0 ? .any : (NWEndpoint.Port(rawValue: requestedPort) ?? .any)
            params.requiredLocalEndpoint = .hostPort(host: .ipv4(.loopback), port: epPort)

            let created: NWListener
            do {
                // CRITICAL: `NWListener(using:)` without `on:` when `requiredLocalEndpoint` is set.
                created = try NWListener(using: params)
            } catch {
                completion(.failure(error))
                return
            }

            var settled = false
            created.stateUpdateHandler = { [weak self] state in
                guard let self else { return }
                switch state {
                case .ready:
                    let bound = created.port?.rawValue ?? requestedPort
                    self.port = bound
                    if !settled {
                        settled = true
                        completion(.success(bound))
                    }
                case .failed(let err):
                    if !settled {
                        settled = true
                        completion(.failure(err))
                    }
                    self.stopOnQueue()
                case .cancelled:
                    if !settled {
                        settled = true
                        completion(.failure(NSError(domain: "HostServer", code: -1,
                                                    userInfo: [NSLocalizedDescriptionKey: "Listener cancelled"])))
                    }
                default:
                    break
                }
            }
            created.newConnectionHandler = { [weak self] conn in
                self?.accept(conn)
            }
            self.listener = created
            created.start(queue: self.queue)
        }
    }

    public func stop() {
        queue.sync {
            stopOnQueue()
        }
    }

    private func stopOnQueue() {
        listener?.stateUpdateHandler = nil
        listener?.newConnectionHandler = nil
        listener?.cancel()
        listener = nil
        port = 0
    }

    private func accept(_ conn: NWConnection) {
        let httpConn = HostHTTPConn(conn, queue: queue)
        conn.start(queue: queue)
        readNextRequest(on: httpConn, accumulated: Data(), firstRequest: true, timeoutTimer: nil)
    }

    private func readNextRequest(on httpConn: HostHTTPConn, accumulated: Data,
                                 firstRequest: Bool, timeoutTimer: DispatchSourceTimer?) {
        var buf = accumulated
        let pre = httpConn.takeBuffered()
        if !pre.isEmpty { buf.append(pre) }

        if let range = buf.range(of: Data("\r\n\r\n".utf8)) {
            timeoutTimer?.cancel()
            let headData = buf[..<range.lowerBound]
            let rest = Data(buf[range.upperBound...])
            httpConn.pushBack(rest)
            dispatchRequest(headData: Data(headData), on: httpConn)
            return
        }
        if buf.count > Self.maxHeaderBytes {
            timeoutTimer?.cancel()
            sendSimple(httpConn.connection, code: 431, text: "Request Header Fields Too Large")
            return
        }

        let timer: DispatchSourceTimer
        if let existing = timeoutTimer {
            timer = existing
        } else {
            let t = DispatchSource.makeTimerSource(queue: queue)
            t.schedule(deadline: .now() + (firstRequest ? 15 : 75))
            t.setEventHandler { [conn = httpConn.connection] in
                conn.cancel()
            }
            t.resume()
            timer = t
        }

        httpConn.connection.receive(minimumIncompleteLength: 1, maximumLength: 16_384) { [weak self] data, _, isComplete, error in
            guard let self else { timer.cancel(); return }
            if error != nil {
                timer.cancel()
                httpConn.connection.cancel()
                return
            }
            if let data, !data.isEmpty {
                buf.append(data)
                self.readNextRequest(on: httpConn, accumulated: buf, firstRequest: firstRequest, timeoutTimer: timer)
                return
            }
            if isComplete {
                timer.cancel()
                httpConn.connection.cancel()
            }
        }
    }

    private func dispatchRequest(headData: Data, on httpConn: HostHTTPConn) {
        guard let req = Self.parseHead(headData) else {
            sendSimple(httpConn.connection, code: 400, text: "Bad Request")
            return
        }
        guard isHostAllowed(req.headers["host"]) else {
            sendSimple(httpConn.connection, code: 421, text: "Misdirected Request")
            return
        }

        let trustedProxy = isTrustedProxy(req.headers)
        let originOK = Self.isOriginAllowed(req.headers, trustedProxy: trustedProxy)

        if req.path == "/ws" || req.path == "/audio" {
            handleWebSocketUpgrade(req, on: httpConn, trustedProxy: trustedProxy, originOK: originOK)
            return
        }
        if req.path.hasPrefix("/fs/") {
            fs.handle(connection: httpConn, request: req, originAllowed: originOK) { [weak self] keep in
                guard let self else { httpConn.connection.cancel(); return }
                self.queue.async {
                    if keep {
                        self.readNextRequest(on: httpConn, accumulated: Data(), firstRequest: false, timeoutTimer: nil)
                    } else {
                        httpConn.connection.cancel()
                    }
                }
            }
            return
        }

        guard req.method == "GET" || req.method == "HEAD" else {
            sendSimple(httpConn.connection, code: 405, text: "Method Not Allowed", extra: "Allow: GET, HEAD\r\n")
            return
        }

        let keep = req.headers["connection"]?.lowercased() != "close"
        let body: Data
        let ctype: String
        var etag: String?
        var encoding: String?

        if req.path == "/api/info" {
            let info = infoProvider?() ?? ["app": "darpan", "ver": DarpanVersion.string, "proto": DarpanVersion.proto, "os": "macos"]
            body = (try? JSONSerialization.data(withJSONObject: info, options: [.withoutEscapingSlashes])) ?? Data("{}".utf8)
            ctype = "application/json"
        } else {
            guard let asset = assets.asset(for: req.path) else {
                sendSimple(httpConn.connection, code: 404, text: "Not Found")
                return
            }
            if req.headers["if-none-match"] == asset.etag {
                let resp = Data("HTTP/1.1 304 Not Modified\r\nETag: \(asset.etag)\r\nConnection: \(keep ? "keep-alive" : "close")\r\n\r\n".utf8)
                sendAndContinue(resp, on: httpConn, keep: keep)
                return
            }
            let acceptsGzip = (req.headers["accept-encoding"] ?? "").lowercased().contains("gzip")
            if acceptsGzip, let gz = asset.gzip {
                body = gz
                encoding = "gzip"
            } else {
                body = asset.data
            }
            ctype = asset.contentType
            etag = asset.etag
        }

        var lines = [
            "HTTP/1.1 200 OK",
            "Content-Type: \(ctype)",
            "Content-Length: \(body.count)",
            "Cache-Control: no-cache",
        ]
        if let etag { lines.append("ETag: \(etag)") }
        if let encoding {
            lines.append("Content-Encoding: \(encoding)")
            lines.append("Vary: Accept-Encoding")
        }
        lines.append("Connection: " + (keep ? "keep-alive" : "close"))
        var out = Data((lines.joined(separator: "\r\n") + "\r\n" + WebAssets.securityHeaders + "\r\n").utf8)
        if req.method == "GET" { out.append(body) }
        sendAndContinue(out, on: httpConn, keep: keep)
    }

    private func handleWebSocketUpgrade(_ req: HostHTTPRequest, on httpConn: HostHTTPConn,
                                        trustedProxy: Bool, originOK: Bool) {
        let key = req.headers["sec-websocket-key"] ?? ""
        let upgrade = (req.headers["upgrade"] ?? "").lowercased()
        let connHdr = (req.headers["connection"] ?? "").lowercased()
        let ver = req.headers["sec-websocket-version"] ?? ""

        guard req.method == "GET", upgrade == "websocket", connHdr.contains("upgrade"),
              ver == "13", key.count == 24 else {
            sendSimple(httpConn.connection, code: 400, text: "Bad Request")
            return
        }
        guard originOK else {
            sendSimple(httpConn.connection, code: 403, text: "Forbidden")
            return
        }

        let accept = Data(Insecure.SHA1.hash(data: Data((key + Self.wsGUID).utf8))).base64EncodedString()
        let resp = Data(
            ("HTTP/1.1 101 Switching Protocols\r\n" +
             "Upgrade: websocket\r\n" +
             "Connection: Upgrade\r\n" +
             "Sec-WebSocket-Accept: \(accept)\r\n\r\n").utf8)

        let source: String
        if trustedProxy, let xff = req.headers["x-forwarded-for"],
           let first = xff.split(separator: ",").first {
            let trimmed = first.trimmingCharacters(in: .whitespaces)
            source = trimmed.isEmpty ? "127.0.0.1" : String(trimmed.prefix(64))
        } else {
            source = "127.0.0.1"
        }

        let sanitized = Self.sanitizeWebSocketHeaders(req.headers, trustedProxy: trustedProxy)
        let leftover = httpConn.takeBuffered()
        let ws = HostWebSocket(connection: httpConn.connection, queue: queue, initialBytes: leftover,
                               source: source, path: req.path, headers: sanitized)

        httpConn.connection.send(content: resp, completion: .contentProcessed { [weak self] err in
            guard let self else { httpConn.connection.cancel(); return }
            if err != nil {
                httpConn.connection.cancel()
                return
            }
            // Caller (`HostSession.start` / `HostController.acceptAudioSocket`) wires handlers and then calls `ws.start()`.
            if req.path == "/audio" {
                if let cb = self.onAudioSocket { cb(ws) } else { ws.abort() }
            } else {
                if let cb = self.onWebSocket { cb(ws) } else { ws.abort() }
            }
        })
    }

    /// Strips `x-darpan-proxy-secret` unconditionally and strips proxy/identity headers when untrusted.
    public static func sanitizeWebSocketHeaders(_ headers: [String: String], trustedProxy: Bool) -> [String: String] {
        var out: [String: String] = [:]
        out.reserveCapacity(headers.count)
        for (k, v) in headers {
            let lk = k.lowercased()
            if lk == "x-darpan-proxy-secret" { continue }
            if !trustedProxy && (lk.hasPrefix("tailscale-user-") || lk.hasPrefix("x-forwarded-") || lk == "forwarded") {
                continue
            }
            out[lk] = v
        }
        return out
    }

    private func sendAndContinue(_ data: Data, on httpConn: HostHTTPConn, keep: Bool) {
        httpConn.connection.send(content: data, completion: .contentProcessed { [weak self] err in
            guard let self, err == nil, keep else {
                httpConn.connection.cancel()
                return
            }
            self.readNextRequest(on: httpConn, accumulated: Data(), firstRequest: false, timeoutTimer: nil)
        })
    }

    private func sendSimple(_ conn: NWConnection, code: Int, text: String, extra: String = "") {
        let body = Data(text.utf8)
        let head = "HTTP/1.1 \(code) \(text)\r\nContent-Type: text/plain\r\nContent-Length: \(body.count)\r\n\(extra)Connection: close\r\n\r\n"
        var payload = Data(head.utf8)
        payload.append(body)
        conn.send(content: payload, completion: .contentProcessed { _ in
            conn.cancel()
        })
    }

    // MARK: - Header & Security Validation

    private static func parseHead(_ data: Data) -> HostHTTPRequest? {
        guard let text = String(data: data, encoding: .isoLatin1) else { return nil }
        let lines = text.components(separatedBy: "\r\n")
        guard let first = lines.first else { return nil }
        let parts = first.split(separator: " ", omittingEmptySubsequences: false)
        guard parts.count == 3, parts[2].hasPrefix("HTTP/1.") else { return nil }

        var headers: [String: String] = [:]
        for line in lines.dropFirst() where !line.isEmpty {
            guard let colon = line.firstIndex(of: ":") else { return nil }
            let key = line[..<colon].trimmingCharacters(in: .whitespaces).lowercased()
            let val = line[line.index(after: colon)...].trimmingCharacters(in: .whitespaces)
            guard !key.isEmpty else { return nil }
            headers[key] = val
            if headers.count > 64 { return nil }
        }

        let target = String(parts[1])
        let path: String
        let query: String
        if let q = target.firstIndex(of: "?") {
            path = String(target[..<q])
            query = String(target[target.index(after: q)...])
        } else {
            path = target
            query = ""
        }
        return HostHTTPRequest(method: String(parts[0]), path: path, query: query, headers: headers)
    }

    private func isTrustedProxy(_ headers: [String: String]) -> Bool {
        guard let provided = headers["x-darpan-proxy-secret"], !proxySecret.isEmpty else { return false }
        return HostAuth.constantTimeEqual(Data(provided.utf8), Data(proxySecret.utf8))
    }

    private func isHostAllowed(_ hostHeader: String?) -> Bool {
        guard let raw = hostHeader?.trimmingCharacters(in: .whitespaces), !raw.isEmpty else { return false }
        let lower = raw.lowercased()
        let h: String
        if lower.hasPrefix("[") {
            guard let close = lower.firstIndex(of: "]") else { return false }
            let rest = lower[lower.index(after: close)...]
            if !rest.isEmpty {
                guard rest.hasPrefix(":"), rest.dropFirst().allSatisfy(\.isNumber), !rest.dropFirst().isEmpty else {
                    return false
                }
            }
            h = String(lower[lower.index(after: lower.startIndex)..<close])
        } else if lower.contains("]") {
            return false
        } else if lower.filter({ $0 == ":" }).count == 1, let colon = lower.firstIndex(of: ":") {
            let portPart = lower[lower.index(after: colon)...]
            guard !portPart.isEmpty, portPart.allSatisfy(\.isNumber) else { return false }
            h = String(lower[..<colon])
        } else if lower.contains(":") {
            return false
        } else {
            h = lower
        }
        guard !h.isEmpty else { return false }
        if h == "localhost" || h.hasSuffix(".localhost") || h.hasSuffix(".ts.net") { return true }
        if !localHostname.isEmpty && (h == localHostname || h == "\(localHostname).local") { return true }
        if HostAddress.isLoopback(h) { return true }
        return Self.isTailscaleIP(h)
    }

    private static func isTailscaleIP(_ host: String) -> Bool {
        var v4 = in_addr()
        if inet_pton(AF_INET, host, &v4) == 1 {
            let addr = UInt32(bigEndian: v4.s_addr)
            // 100.64.0.0/10 (CGNAT / Tailscale IPv4)
            return (addr & 0xFFC0_0000) == 0x6440_0000
        }
        var v6 = in6_addr()
        if inet_pton(AF_INET6, host, &v6) == 1 {
            return withUnsafeBytes(of: &v6) { raw in
                // fd7a:115c:a1e0::/48
                raw[0] == 0xFD && raw[1] == 0x7A && raw[2] == 0x11 && raw[3] == 0x5C && raw[4] == 0xA1 && raw[5] == 0xE0
            }
        }
        return false
    }

    private static func isOriginAllowed(_ headers: [String: String], trustedProxy: Bool) -> Bool {
        guard let origin = headers["origin"] else { return true }
        guard let comps = URLComponents(string: origin), let rawHost = comps.host?.lowercased(), !rawHost.isEmpty else {
            return false
        }
        let host = rawHost.hasPrefix("[") && rawHost.hasSuffix("]")
            ? String(rawHost.dropFirst().dropLast())
            : rawHost
        let hostPart = host.contains(":") ? "[\(host)]" : host
        let originNetloc = comps.port.map { "\(hostPart):\($0)" } ?? hostPart

        var allowed = Set<String>()
        if let h = headers["host"]?.lowercased(), !h.isEmpty { allowed.insert(h) }
        if trustedProxy, let fh = headers["x-forwarded-host"]?.lowercased(), !fh.isEmpty { allowed.insert(fh) }
        return allowed.contains(originNetloc)
    }
}
