import DarpanCore
import Darwin
import Foundation
import Network

/// HTTP `/fs/*` file browsing & transfer service (PROTOCOL.md §7.1).
///
/// Runs POSIX filesystem scans and chunked 256 KiB streaming reads/writes on a background
/// concurrent queue so slow disks never delay video or input. Tracks active connections per
/// session (max 4 concurrent requests) and aborts in-flight transfers immediately when a
/// session closes.
public final class FsServer {
    public static let maxEntries = 20_000
    public static let maxDeepEntries = 50_000
    public static let maxActivePerSession = 4
    public static let maxTicketsPerSession = 64
    public static let ticketTTLSeconds: Double = 60
    public static let chunkBytes = 256 * 1024
    private static let maxRenameAttempts = 10_000

    private struct FSErr: Error {
        let status: Int
        let code: String
        let extraHeaders: [String]

        init(status: Int, code: String, extraHeaders: [String] = []) {
            self.status = status
            self.code = code
            self.extraHeaders = extraHeaders
        }
    }

    private struct Ticket {
        let sessionID: String
        let path: String
        let expiresAt: Double
    }

    private let lock = NSLock()
    private let ioQueue = DispatchQueue(label: "dev.darpan.host.fs", qos: .utility, attributes: .concurrent)
    private var tokens: [String: String] = [:]                // token -> sessionID
    private var sessionTokens: [String: String] = [:]         // sessionID -> token
    private var tickets: [String: Ticket] = [:]               // ticket -> Ticket
    private var activeConns: [String: [ObjectIdentifier: NWConnection]] = [:]

    private let httpDateFormatter: DateFormatter = {
        let f = DateFormatter()
        f.locale = Locale(identifier: "en_US_POSIX")
        f.timeZone = TimeZone(secondsFromGMT: 0)
        f.dateFormat = "EEE, dd MMM yyyy HH:mm:ss 'GMT'"
        return f
    }()

    public init() {}

    /// Issues (or returns existing) `/fs/` bearer token for `sessionID`.
    public func hello(sessionID: String, inbox: String) -> [String: Any] {
        lock.lock()
        let token: String
        if let existing = sessionTokens[sessionID] {
            token = existing
        } else {
            token = HostAuth.randomBase64URL(32)
            tokens[token] = sessionID
            sessionTokens[sessionID] = token
        }
        lock.unlock()
        try? FileManager.default.createDirectory(atPath: inbox, withIntermediateDirectories: true)
        return [
            "t": "fs",
            "token": token,
            "home": NSHomeDirectory(),
            "inbox": inbox,
        ]
    }

    /// Revokes tokens & tickets for `sessionID` and immediately cancels any in-flight `/fs/` connections.
    public func forget(sessionID: String) {
        lock.lock()
        if let tok = sessionTokens.removeValue(forKey: sessionID) {
            tokens.removeValue(forKey: tok)
        }
        tickets = tickets.filter { $0.value.sessionID != sessionID }
        let toCancel = activeConns.removeValue(forKey: sessionID)?.values.map { $0 } ?? []
        lock.unlock()
        for conn in toCancel { conn.cancel() }
    }

    /// Handles one `/fs/*` request asynchronously on `ioQueue`. Calls `done(keepAlive)` once finished.
    func handle(connection: HostHTTPConn, request: HostHTTPRequest, originAllowed: Bool,
                done: @escaping (Bool) -> Void) {
        ioQueue.async { [weak self] in
            guard let self else { done(false); return }
            let keep = self.handleSync(connection: connection, request: request, originAllowed: originAllowed)
            done(keep)
        }
    }

    private func handleSync(connection: HostHTTPConn, request: HostHTTPRequest, originAllowed: Bool) -> Bool {
        let keepRequested = request.headers["connection"]?.lowercased() != "close"
        let method = request.method
        let path = request.path
        let rawLength = request.headers["content-length"]
        let bodyLength: Int64
        if let rawLength {
            guard let n = Int64(rawLength), n >= 0, rawLength.allSatisfy(\.isNumber) else {
                sendJSONError(connection, status: 400, code: "invalid", keep: false)
                return false
            }
            bodyLength = n
        } else {
            bodyLength = 0
        }

        var remainingBody: Int64 = bodyLength
        var trackedSession: String?
        let connKey = ObjectIdentifier(connection.connection)
        defer {
            if let sid = trackedSession {
                lock.lock()
                activeConns[sid]?.removeValue(forKey: connKey)
                if activeConns[sid]?.isEmpty == true { activeConns.removeValue(forKey: sid) }
                lock.unlock()
            }
        }

        do {
            let validRoute: Bool = {
                switch (method, path) {
                case ("GET", "/fs/list"), ("GET", "/fs/file"), ("HEAD", "/fs/file"),
                     ("PUT", "/fs/file"), ("POST", "/fs/mkdir"), ("POST", "/fs/ticket"):
                    return true
                default:
                    return false
                }
            }()
            if !validRoute { throw FSErr(status: 404, code: "notfound") }
            if !originAllowed { throw FSErr(status: 403, code: "denied") }
            if request.headers["transfer-encoding"] != nil { throw FSErr(status: 400, code: "invalid") }
            if method == "PUT" && rawLength == nil { throw FSErr(status: 411, code: "length") }

            let query = try Self.parseQuery(request.query)
            let isTicketDownload = (method == "GET" && path == "/fs/file" && query["ticket"] != nil)

            let sessionID: String
            let fsPath: String
            let ticketKey: String?
            if isTicketDownload {
                let ticket = query["ticket"] ?? ""
                (sessionID, fsPath) = try peekTicket(ticket)
                ticketKey = ticket
            } else {
                sessionID = try authenticate(authorization: request.headers["authorization"] ?? "")
                fsPath = try Self.validatedPath(query["path"])
                ticketKey = nil
            }

            if method != "PUT" && bodyLength > 0 {
                if bodyLength > 65_536 { throw FSErr(status: 400, code: "invalid") }
                guard connection.readExact(count: Int(bodyLength), timeout: 30) != nil else { return false }
                remainingBody = 0
            }

            // Atomically verify session is still live, enforce MAX_ACTIVE=4, and consume ticket if any.
            try acquireSlot(sessionID: sessionID, connKey: connKey, connection: connection.connection, ticketKey: ticketKey)
            trackedSession = sessionID

            switch (method, path) {
            case ("GET", "/fs/list"):
                let deep = (query["deep"] == "1")
                let (entries, more) = try deep ? Self.scanDeep(fsPath) : Self.scanFlat(fsPath)
                let obj: [String: Any] = ["path": fsPath, "entries": entries, "more": more]
                guard sendJSON(connection, status: 200, object: obj, keep: keepRequested) else { return false }
                return keepRequested

            case ("POST", "/fs/mkdir"):
                guard Darwin.mkdir(fsPath, 0o755) == 0 else { throw Self.posixError(errno) }
                guard sendJSON(connection, status: 201, object: ["path": fsPath], keep: keepRequested) else { return false }
                return keepRequested

            case ("POST", "/fs/ticket"):
                try Self.checkRegularFile(fsPath)
                let ticket = issueTicket(sessionID: sessionID, path: fsPath)
                guard sendJSON(connection, status: 200, object: ["ticket": ticket], keep: keepRequested) else { return false }
                return keepRequested

            case ("GET", "/fs/file"), ("HEAD", "/fs/file"):
                return try handleGet(connection: connection, path: fsPath, headOnly: method == "HEAD",
                                     headers: request.headers, attach: isTicketDownload, keep: keepRequested)

            case ("PUT", "/fs/file"):
                let mode = query["exists"] ?? "fail"
                guard mode == "fail" || mode == "replace" || mode == "rename",
                      !fsPath.hasSuffix("/"),
                      !(fsPath as NSString).lastPathComponent.isEmpty,
                      fsPath != "/" else {
                    throw FSErr(status: 400, code: "invalid")
                }
                let finalPath = try handlePut(connection: connection, path: fsPath, mode: mode, remaining: &remainingBody)
                guard sendJSON(connection, status: 201, object: ["path": finalPath], keep: keepRequested) else { return false }
                return keepRequested

            default:
                throw FSErr(status: 404, code: "notfound")
            }
        } catch let e as FSErr {
            let consumed = (remainingBody == 0)
            let keep = keepRequested && consumed
            var extra = e.extraHeaders
            if e.status == 401 { extra.append("WWW-Authenticate: Bearer") }
            sendJSONError(connection, status: e.status, code: e.code, keep: keep, extraHeaders: extra)
            if remainingBody > 0 {
                connection.drainQuietly(bytes: min(remainingBody, 16 << 20), seconds: 2.0)
            }
            return keep
        } catch {
            sendJSONError(connection, status: 500, code: "failed", keep: false)
            return false
        }
    }

    // MARK: - Auth & Tickets

    private func authenticate(authorization: String) throws -> String {
        let parts = authorization.split(separator: " ", maxSplits: 1)
        guard parts.count == 2, parts[0].lowercased() == "bearer" else {
            throw FSErr(status: 401, code: "token")
        }
        let tok = String(parts[1]).trimmingCharacters(in: .whitespaces)
        lock.lock()
        let sid = tokens[tok]
        lock.unlock()
        guard let sid else { throw FSErr(status: 401, code: "token") }
        return sid
    }

    private func issueTicket(sessionID: String, path: String) -> String {
        let now = Clock.nowMs() / 1000.0
        lock.lock()
        defer { lock.unlock() }
        tickets = tickets.filter { $0.value.expiresAt > now }
        let liveForSession = tickets.filter { $0.value.sessionID == sessionID }
        if liveForSession.count >= Self.maxTicketsPerSession,
           let oldest = liveForSession.min(by: { $0.value.expiresAt < $1.value.expiresAt }) {
            tickets.removeValue(forKey: oldest.key)
        }
        let t = HostAuth.randomBase64URL(24)
        tickets[t] = Ticket(sessionID: sessionID, path: path, expiresAt: now + Self.ticketTTLSeconds)
        return t
    }

    private func peekTicket(_ ticket: String) throws -> (String, String) {
        let now = Clock.nowMs() / 1000.0
        lock.lock()
        defer { lock.unlock() }
        guard let t = tickets[ticket], t.expiresAt > now, sessionTokens[t.sessionID] != nil else {
            throw FSErr(status: 401, code: "token")
        }
        return (t.sessionID, t.path)
    }

    private func acquireSlot(sessionID: String, connKey: ObjectIdentifier, connection: NWConnection, ticketKey: String?) throws {
        let now = Clock.nowMs() / 1000.0
        lock.lock()
        defer { lock.unlock() }
        guard sessionTokens[sessionID] != nil else {
            throw FSErr(status: 401, code: "token")
        }
        let cur = activeConns[sessionID]?.count ?? 0
        if cur >= Self.maxActivePerSession {
            throw FSErr(status: 429, code: "busy")
        }
        if let ticketKey {
            guard let t = tickets.removeValue(forKey: ticketKey), t.expiresAt > now, t.sessionID == sessionID else {
                throw FSErr(status: 401, code: "token")
            }
        }
        activeConns[sessionID, default: [:]][connKey] = connection
    }

    // MARK: - GET / HEAD /fs/file

    private func handleGet(connection: HostHTTPConn, path: String, headOnly: Bool,
                           headers: [String: String], attach: Bool, keep: Bool) throws -> Bool {
        let fd = Darwin.open(path, O_RDONLY | O_NONBLOCK | O_CLOEXEC)
        guard fd >= 0 else { throw Self.posixError(errno) }
        defer { Darwin.close(fd) }

        var st = stat()
        guard Darwin.fstat(fd, &st) == 0 else { throw Self.posixError(errno) }
        let ftype = st.st_mode & S_IFMT
        if ftype == S_IFDIR { throw FSErr(status: 409, code: "isdir") }
        if ftype != S_IFREG { throw FSErr(status: 409, code: "notfile") }

        let size = Int64(st.st_size)
        let mtimeNs = Int64(st.st_mtimespec.tv_sec) &* 1_000_000_000 &+ Int64(st.st_mtimespec.tv_nsec)
        let etag = String(format: "\"%llx-%llx-%llx\"", UInt64(st.st_ino), UInt64(max(0, size)), UInt64(bitPattern: mtimeNs))
        let lastMod = httpDateFormatter.string(from: Date(timeIntervalSince1970: TimeInterval(st.st_mtimespec.tv_sec)))

        var start: Int64 = 0
        var end: Int64 = size - 1
        var status = 200
        if let rng = headers["range"], (headers["if-range"] ?? etag) == etag {
            if let parsed = try Self.parseRange(rng, size: size) {
                start = parsed.start
                end = parsed.end
                status = 206
            }
        }
        let contentLen = size == 0 ? 0 : (end - start + 1)
        var fields = [
            "Content-Type: application/octet-stream",
            "Content-Length: \(contentLen)",
            "ETag: \(etag)",
            "Last-Modified: \(lastMod)",
            "Accept-Ranges: bytes",
        ]
        if status == 206 {
            fields.append("Content-Range: bytes \(start)-\(end)/\(size)")
        }
        if attach {
            fields.append(Self.contentDisposition(for: path))
        }
        guard connection.sendSync(Self.httpHeader(status: status, fields: fields, keep: keep)) else { return false }
        if headOnly || contentLen == 0 { return keep }

        if start > 0 {
            guard Darwin.lseek(fd, off_t(start), SEEK_SET) == off_t(start) else { return false }
        }
        var remaining = contentLen
        var buf = [UInt8](repeating: 0, count: Self.chunkBytes)
        while remaining > 0 {
            let want = Int(min(Int64(buf.count), remaining))
            let n = buf.withUnsafeMutableBytes { raw in
                Darwin.read(fd, raw.baseAddress, want)
            }
            if n < 0 {
                if errno == EINTR { continue }
                return false
            }
            if n == 0 { return false }
            let chunk = Data(buf[0..<n])
            guard connection.sendSync(chunk) else { return false }
            remaining -= Int64(n)
        }
        return keep
    }

    // MARK: - PUT /fs/file

    private func handlePut(connection: HostHTTPConn, path: String, mode: String, remaining: inout Int64) throws -> String {
        let dir = (path as NSString).deletingLastPathComponent
        var dirSt = stat()
        guard Darwin.stat(dir, &dirSt) == 0 else { throw Self.posixError(errno) }
        guard (dirSt.st_mode & S_IFMT) == S_IFDIR else { throw FSErr(status: 409, code: "notdir") }

        var dstSt = stat()
        let exists = (Darwin.stat(path, &dstSt) == 0)
        if exists && mode != "rename" {
            if (dstSt.st_mode & S_IFMT) == S_IFDIR { throw FSErr(status: 409, code: "isdir") }
            if mode == "fail" { throw FSErr(status: 409, code: "exists") }
        }

        let tmpName = ".darpan-upload-\(HostAuth.randomBase64URL(9)).part"
        let tmpPath = (dir as NSString).appendingPathComponent(tmpName)
        let fd = Darwin.open(tmpPath, O_WRONLY | O_CREAT | O_EXCL | O_CLOEXEC, 0o644)
        guard fd >= 0 else { throw Self.posixError(errno) }

        var completed = false
        defer {
            Darwin.close(fd)
            if !completed { _ = Darwin.unlink(tmpPath) }
        }

        while remaining > 0 {
            let want = Int(min(Int64(Self.chunkBytes), remaining))
            guard let chunk = connection.readUpTo(maxBytes: want, timeout: 60), !chunk.isEmpty else {
                throw FSErr(status: 400, code: "invalid")
            }
            try Self.writeAll(fd: fd, data: chunk)
            remaining -= Int64(chunk.count)
        }

        let finalPath = try Self.placeFile(tmpPath: tmpPath, target: path, mode: mode)
        completed = true
        return finalPath
    }

    private static func writeAll(fd: Int32, data: Data) throws {
        var offset = 0
        try data.withUnsafeBytes { raw in
            guard let base = raw.baseAddress else { return }
            while offset < data.count {
                let n = Darwin.write(fd, base + offset, data.count - offset)
                if n < 0 {
                    if errno == EINTR { continue }
                    throw posixError(errno)
                }
                offset += n
            }
        }
    }

    private static func placeFile(tmpPath: String, target: String, mode: String) throws -> String {
        if mode == "replace" {
            guard Darwin.rename(tmpPath, target) == 0 else { throw posixError(errno) }
            return target
        }
        let dir = (target as NSString).deletingLastPathComponent
        let fileName = (target as NSString).lastPathComponent
        let ext = (fileName as NSString).pathExtension
        let stem = (ext.isEmpty || (fileName.hasPrefix(".") && !fileName.dropFirst().contains(".")))
            ? fileName
            : (fileName as NSString).deletingPathExtension
        let suffix = (stem == fileName) ? "" : ".\(ext)"

        var candidate = target
        var n = 0
        while n < maxRenameAttempts {
            if Darwin.link(tmpPath, candidate) == 0 {
                _ = Darwin.unlink(tmpPath)
                return candidate
            }
            let err = errno
            if err != EEXIST {
                if err == EPERM || err == EOPNOTSUPP || err == EMLINK {
                    var check = stat()
                    if Darwin.lstat(candidate, &check) != 0 {
                        guard Darwin.rename(tmpPath, candidate) == 0 else { throw posixError(errno) }
                        return candidate
                    }
                } else {
                    throw posixError(err)
                }
            }
            if mode == "fail" { throw FSErr(status: 409, code: "exists") }
            n += 1
            candidate = (dir as NSString).appendingPathComponent("\(stem) (\(n))\(suffix)")
        }
        throw FSErr(status: 409, code: "exists")
    }

    // MARK: - Directory Scans

    private static func scanFlat(_ path: String) throws -> ([[String: Any]], Bool) {
        guard let dir = Darwin.opendir(path) else { throw posixError(errno) }
        defer { Darwin.closedir(dir) }

        var items: [[String: Any]] = []
        var more = false
        while let ent = Darwin.readdir(dir) {
            guard let name = direntName(ent), name != ".", name != ".." else { continue }
            if items.count >= maxEntries { more = true; break }
            let full = path == "/" ? "/\(name)" : "\(path)/\(name)"
            items.append(statEntry(name: name, fullPath: full))
        }
        items.sort { a, b in
            let ad = (a["type"] as? String) == "d"
            let bd = (b["type"] as? String) == "d"
            if ad != bd { return ad }
            let an = (a["name"] as? String ?? "").lowercased()
            let bn = (b["name"] as? String ?? "").lowercased()
            return an < bn
        }
        return (items, more)
    }

    private static func scanDeep(_ root: String) throws -> ([[String: Any]], Bool) {
        var out: [[String: Any]] = []
        var stack: [(dir: String, rel: String)] = [(root, "")]
        while let (dirPath, relPrefix) = stack.popLast() {
            guard let dir = Darwin.opendir(dirPath) else {
                if dirPath == root { throw posixError(errno) }
                continue
            }
            var names: [String] = []
            while let ent = Darwin.readdir(dir) {
                guard let name = direntName(ent), name != ".", name != ".." else { continue }
                names.append(name)
            }
            Darwin.closedir(dir)
            names.sort { $0.lowercased() < $1.lowercased() }

            var subdirs: [(String, String)] = []
            for name in names {
                if out.count >= maxDeepEntries { return (out, true) }
                let full = dirPath == "/" ? "/\(name)" : "\(dirPath)/\(name)"
                let relName = relPrefix + name
                let entry = statEntry(name: relName, fullPath: full)
                out.append(entry)
                if (entry["type"] as? String) == "d" && (entry["link"] as? Bool) == false {
                    subdirs.append((full, relName + "/"))
                }
            }
            for sub in subdirs.reversed() { stack.append(sub) }
        }
        return (out, false)
    }

    private static func direntName(_ ent: UnsafeMutablePointer<dirent>) -> String? {
        let len = Int(ent.pointee.d_namlen)
        return withUnsafePointer(to: &ent.pointee.d_name) { ptr in
            ptr.withMemoryRebound(to: CChar.self, capacity: len + 1) { cstr in
                #if compiler(>=6.0)
                return String(validatingCString: cstr)
                #else
                return String(validatingUTF8: cstr)
                #endif
            }
        }
    }

    private static func statEntry(name: String, fullPath: String) -> [String: Any] {
        var lst = stat()
        let isLink = (Darwin.lstat(fullPath, &lst) == 0) && ((lst.st_mode & S_IFMT) == S_IFLNK)
        var st = stat()
        if Darwin.stat(fullPath, &st) == 0 {
            let ftype = st.st_mode & S_IFMT
            let kind = ftype == S_IFDIR ? "d" : (ftype == S_IFREG ? "f" : "o")
            let size = kind == "f" ? Int64(st.st_size) : 0
            let mtime = Int64(st.st_mtimespec.tv_sec)
            return ["name": name, "type": kind, "size": size, "mtime": mtime, "link": isLink]
        }
        return ["name": name, "type": "o", "size": 0, "mtime": 0, "link": isLink]
    }

    private static func checkRegularFile(_ path: String) throws {
        var st = stat()
        guard Darwin.stat(path, &st) == 0 else { throw posixError(errno) }
        let ftype = st.st_mode & S_IFMT
        if ftype == S_IFDIR { throw FSErr(status: 409, code: "isdir") }
        if ftype != S_IFREG { throw FSErr(status: 409, code: "notfile") }
    }

    // MARK: - Parsing & Formatting Helpers

    /// Parses `application/x-www-form-urlencoded` query strings (`+` -> space before `%XX` decode,
    /// so browser `URLSearchParams` paths with spaces and native `%2B` literal `+` both round-trip).
    public static func decodeQuery(_ raw: String) -> [String: String]? {
        try? parseQuery(raw)
    }

    private static func parseQuery(_ raw: String) throws -> [String: String] {
        guard !raw.isEmpty else { return [:] }
        let parts = raw.split(separator: "&", omittingEmptySubsequences: true)
        guard parts.count <= 8 else { throw FSErr(status: 400, code: "invalid") }
        var result: [String: String] = [:]
        for part in parts {
            let kv = part.split(separator: "=", maxSplits: 1, omittingEmptySubsequences: false)
            let rawK = String(kv[0]).replacingOccurrences(of: "+", with: " ")
            guard let k = rawK.removingPercentEncoding else { throw FSErr(status: 400, code: "invalid") }
            let v: String
            if kv.count == 2 {
                let rawV = String(kv[1]).replacingOccurrences(of: "+", with: " ")
                guard let decoded = rawV.removingPercentEncoding else { throw FSErr(status: 400, code: "invalid") }
                v = decoded
            } else {
                v = ""
            }
            result[k] = v
        }
        return result
    }

    private static func validatedPath(_ p: String?) throws -> String {
        guard let p, p.hasPrefix("/"), !p.contains("\0") else { throw FSErr(status: 400, code: "invalid") }
        return p
    }

    private static func parseRange(_ header: String, size: Int64) throws -> (start: Int64, end: Int64)? {
        guard header.hasPrefix("bytes="), !header.contains(",") else { return nil }
        let spec = header.dropFirst(6).trimmingCharacters(in: .whitespaces)
        guard let dash = spec.firstIndex(of: "-") else { return nil }
        let aStr = String(spec[..<dash])
        let bStr = String(spec[spec.index(after: dash)...])
        guard !aStr.isEmpty, aStr.allSatisfy(\.isNumber), bStr.allSatisfy(\.isNumber),
              let start = Int64(aStr) else { return nil }
        let end = bStr.isEmpty ? (size - 1) : (Int64(bStr) ?? -1)
        if start >= size || end < start {
            throw FSErr(status: 416, code: "range", extraHeaders: ["Content-Range: bytes */\(size)"])
        }
        return (start, min(end, size - 1))
    }

    private static func contentDisposition(for path: String) -> String {
        let name = (path as NSString).lastPathComponent
        let ascii = String(name.unicodeScalars.map { s -> Character in
            let v = s.value
            return (v >= 32 && v < 127 && s != "\"" && s != "\\") ? Character(s) : "_"
        })
        let safe = ascii.isEmpty ? "file" : ascii
        var allowed = CharacterSet.alphanumerics
        allowed.insert(charactersIn: "-._~")
        let encoded = name.addingPercentEncoding(withAllowedCharacters: allowed) ?? safe
        return "Content-Disposition: attachment; filename=\"\(safe)\"; filename*=UTF-8''\(encoded)"
    }

    private static func posixError(_ code: Int32) -> FSErr {
        switch code {
        case ENOENT: return FSErr(status: 404, code: "notfound")
        case ENOTDIR: return FSErr(status: 409, code: "notdir")
        case EISDIR: return FSErr(status: 409, code: "isdir")
        case EEXIST: return FSErr(status: 409, code: "exists")
        case EACCES, EPERM: return FSErr(status: 403, code: "denied")
        case ENOSPC, EDQUOT: return FSErr(status: 507, code: "nospace")
        case ENXIO: return FSErr(status: 409, code: "notfile")
        default: return FSErr(status: 500, code: "failed")
        }
    }

    private static func statusPhrase(_ code: Int) -> String {
        switch code {
        case 200: return "OK"
        case 201: return "Created"
        case 206: return "Partial Content"
        case 400: return "Bad Request"
        case 401: return "Unauthorized"
        case 403: return "Forbidden"
        case 404: return "Not Found"
        case 409: return "Conflict"
        case 411: return "Length Required"
        case 416: return "Range Not Satisfiable"
        case 429: return "Too Many Requests"
        case 507: return "Insufficient Storage"
        default: return "Internal Server Error"
        }
    }

    private static func httpHeader(status: Int, fields: [String], keep: Bool) -> Data {
        var lines = ["HTTP/1.1 \(status) \(statusPhrase(status))"]
        lines.append(contentsOf: fields)
        lines.append("Cache-Control: no-store")
        lines.append("X-Content-Type-Options: nosniff")
        lines.append("Connection: " + (keep ? "keep-alive" : "close"))
        return Data((lines.joined(separator: "\r\n") + "\r\n\r\n").utf8)
    }

    @discardableResult
    private func sendJSON(_ conn: HostHTTPConn, status: Int, object: [String: Any], keep: Bool,
                          extraHeaders: [String] = []) -> Bool {
        guard let body = try? JSONSerialization.data(withJSONObject: object, options: [.withoutEscapingSlashes]) else {
            return false
        }
        var fields = ["Content-Type: application/json", "Content-Length: \(body.count)"]
        fields.append(contentsOf: extraHeaders)
        var payload = Self.httpHeader(status: status, fields: fields, keep: keep)
        payload.append(body)
        return conn.sendSync(payload)
    }

    private func sendJSONError(_ conn: HostHTTPConn, status: Int, code: String, keep: Bool,
                               extraHeaders: [String] = []) {
        _ = sendJSON(conn, status: status, object: ["e": code], keep: keep, extraHeaders: extraHeaders)
    }
}
