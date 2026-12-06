import CryptoKit
import DarpanCore
import Darwin
import Foundation
import Security

/// Host-side credential store (`host-auth.json`, mode `0600`), constant-time HMAC proof check,
/// brute-force lockout (PROTOCOL.md §2), and ephemeral one-time audio tokens (PROTOCOL.md §12).
public final class HostAuth {
    public struct StoredCredentials: Codable, Equatable {
        public let password: String
        public let salt: String
        public let iter: Int
        public let key: String
    }

    public enum VerifyOutcome: Equatable {
        case ok
        case denied(reason: String, retry: Int)
    }

    public static let defaultIterations = 200_000
    public static let minPasswordLength = 8
    private static let globalDecayMs: Double = 300_000  // 5 min quiet resets global failure counter

    public static var defaultURL: URL {
        TailnetNode.appSupportDirectory.appendingPathComponent("host-auth.json")
    }

    private static let alphabet = Array("ABCDEFGHJKLMNPQRSTUVWXYZ23456789")

    private let lock = NSLock()
    private let fileURL: URL?
    private var creds: StoredCredentials
    private var keyData: Data
    private var saltData: Data

    private struct FailureTracker {
        var count = 0
        var lockedUntil = 0.0
        var lastFailureAt = 0.0
    }
    private var bySource: [String: FailureTracker] = [:]
    private var globalTracker = FailureTracker()
    private var audioTokens: [String: (sessionID: String, expiresAt: Double)] = [:]

    /// Loads `url` if valid, otherwise generates a strong password and persists it atomically (`0600`).
    public static func loadOrCreate(at url: URL = HostAuth.defaultURL) -> HostAuth {
        if let data = try? Data(contentsOf: url),
           let stored = try? JSONDecoder().decode(StoredCredentials.self, from: data),
           let salt = Data(base64Encoded: stored.salt), salt.count >= 16,
           let key = Data(base64Encoded: stored.key), key.count == Auth.keyLength,
           Auth.iterationRange.contains(stored.iter), !stored.password.isEmpty {
            return HostAuth(fileURL: url, creds: stored, salt: salt, key: key)
        }
        let pw = generatePassword()
        let auth = (try? HostAuth(fileURL: url, password: pw)) ?? HostAuth(ephemeralPassword: pw)
        return auth
    }

    /// Ephemeral in-memory credentials (for `SelfTest`; never writes to disk).
    public convenience init(ephemeralPassword password: String) {
        let salt = Self.randomBytes(16)
        let key = (try? Auth.deriveKey(password: password, salt: salt, iterations: Self.defaultIterations)) ?? Data(repeating: 0, count: Auth.keyLength)
        let stored = StoredCredentials(password: password, salt: salt.base64EncodedString(),
                                       iter: Self.defaultIterations, key: key.base64EncodedString())
        self.init(fileURL: nil, creds: stored, salt: salt, key: key)
    }

    private init(fileURL: URL, password: String) throws {
        let salt = Self.randomBytes(16)
        let key = try Auth.deriveKey(password: password, salt: salt, iterations: Self.defaultIterations)
        let stored = StoredCredentials(password: password, salt: salt.base64EncodedString(),
                                       iter: Self.defaultIterations, key: key.base64EncodedString())
        self.fileURL = fileURL
        self.creds = stored
        self.saltData = salt
        self.keyData = key
        try Self.persist(stored, to: fileURL)
    }

    private init(fileURL: URL?, creds: StoredCredentials, salt: Data, key: Data) {
        self.fileURL = fileURL
        self.creds = creds
        self.saltData = salt
        self.keyData = key
    }

    public var password: String {
        lock.lock(); defer { lock.unlock() }
        return creds.password
    }

    public var kdf: (saltBase64: String, iterations: Int) {
        lock.lock(); defer { lock.unlock() }
        return (creds.salt, creds.iter)
    }

    /// Replaces the host password (requiring at least 8 non-whitespace chars), derives a new PBKDF2
    /// key with a fresh salt, and saves atomically (`0600`) serialized under `lock`.
    @discardableResult
    public func setPassword(_ newPassword: String) throws -> String {
        let trimmed = newPassword.trimmingCharacters(in: .whitespacesAndNewlines)
        guard trimmed.count >= Self.minPasswordLength else { throw Auth.Failure.badParameters }
        let salt = Self.randomBytes(16)
        let key = try Auth.deriveKey(password: trimmed, salt: salt, iterations: Self.defaultIterations)
        let stored = StoredCredentials(password: trimmed, salt: salt.base64EncodedString(),
                                       iter: Self.defaultIterations, key: key.base64EncodedString())
        lock.lock()
        defer { lock.unlock() }
        if let fileURL {
            try Self.persist(stored, to: fileURL)
        }
        creds = stored
        saltData = salt
        keyData = key
        bySource.removeAll()
        globalTracker = FailureTracker()
        return trimmed
    }

    @discardableResult
    public func rotatePassword() throws -> String {
        try setPassword(Self.generatePassword())
    }

    /// Generates an 80-bit random password (`XXXX-XXXX-XXXX-XXXX`, unambiguous uppercase + digits).
    public static func generatePassword() -> String {
        let bytes = randomBytes(16)
        var chars: [Character] = []
        chars.reserveCapacity(19)
        for (i, b) in bytes.enumerated() {
            if i > 0 && i % 4 == 0 { chars.append("-") }
            chars.append(alphabet[Int(b) % alphabet.count])
        }
        return String(chars)
    }

    public static func randomBytes(_ count: Int) -> Data {
        var bytes = [UInt8](repeating: 0, count: count)
        let status = SecRandomCopyBytes(kSecRandomDefault, count, &bytes)
        if status != errSecSuccess {
            var rng = SystemRandomNumberGenerator()
            for i in 0..<count { bytes[i] = UInt8.random(in: 0...255, using: &rng) }
        }
        return Data(bytes)
    }

    public static func randomBase64URL(_ byteCount: Int = 32) -> String {
        randomBytes(byteCount).base64EncodedString()
            .replacingOccurrences(of: "+", with: "-")
            .replacingOccurrences(of: "/", with: "_")
            .replacingOccurrences(of: "=", with: "")
    }

    /// Constant-time comparison of two equal-length byte buffers.
    public static func constantTimeEqual(_ a: Data, _ b: Data) -> Bool {
        guard a.count == b.count else { return false }
        var diff: UInt8 = 0
        for (x, y) in zip(a, b) { diff |= x ^ y }
        return diff == 0
    }

    /// Counts a failed pre-auth attempt (e.g. 4002 auth timeout) toward per-source & global lockouts.
    public func recordFailure(source: String, nowMs: Double = Clock.nowMs()) {
        lock.lock()
        _ = noteFailureLocked(source: source, nowMs: nowMs)
        lock.unlock()
    }

    public func verify(proofBase64: String?, nonce: Data, source: String, nowMs: Double = Clock.nowMs()) -> VerifyOutcome {
        lock.lock()
        defer { lock.unlock() }

        let srcLock = bySource[source]?.lockedUntil ?? 0
        let lockedUntil = max(srcLock, globalTracker.lockedUntil)
        if lockedUntil > nowMs {
            let retry = max(1, Int(((lockedUntil - nowMs) / 1000).rounded(.up)))
            return .denied(reason: "locked", retry: retry)
        }

        let expected = Auth.proof(key: keyData, nonce: nonce)
        if let proofBase64, let provided = Data(base64Encoded: proofBase64),
           Self.constantTimeEqual(provided, expected) {
            bySource.removeValue(forKey: source)
            globalTracker = FailureTracker()
            return .ok
        }

        let retry = noteFailureLocked(source: source, nowMs: nowMs)
        return .denied(reason: "password", retry: retry)
    }

    private func noteFailureLocked(source: String, nowMs: Double) -> Int {
        var st = bySource[source] ?? FailureTracker()
        if st.lastFailureAt > 0 && nowMs - st.lastFailureAt > Self.globalDecayMs && st.lockedUntil <= nowMs {
            st.count = 0
        }
        st.count += 1
        st.lastFailureAt = nowMs
        if st.count >= 5 {
            let backoff = min(3600.0, 30.0 * pow(2.0, Double(st.count - 5)))
            st.lockedUntil = nowMs + backoff * 1000.0
        }
        bySource[source] = st

        if globalTracker.lastFailureAt > 0 && nowMs - globalTracker.lastFailureAt > Self.globalDecayMs && globalTracker.lockedUntil <= nowMs {
            globalTracker.count = 0
        }
        globalTracker.count += 1
        globalTracker.lastFailureAt = nowMs
        if globalTracker.count >= 25 {
            let backoff = min(3600.0, 30.0 * pow(2.0, Double(globalTracker.count - 25)))
            globalTracker.lockedUntil = nowMs + backoff * 1000.0
        }

        if bySource.count > 1024 {
            bySource = bySource.filter { $0.value.lockedUntil > nowMs }
        }

        let nextLock = max(st.lockedUntil, globalTracker.lockedUntil)
        return nextLock > nowMs ? max(1, Int(((nextLock - nowMs) / 1000).rounded(.up))) : 0
    }

    /// Issues a single-use `/audio` token valid for 10 seconds (PROTOCOL.md §12).
    public func issueAudioToken(sessionID: String, nowMs: Double = Clock.nowMs()) -> String {
        let token = Self.randomBytes(32).base64EncodedString()
        lock.lock()
        audioTokens = audioTokens.filter { $0.value.expiresAt > nowMs }
        audioTokens[token] = (sessionID, nowMs + 10_000)
        lock.unlock()
        return token
    }

    /// Validates and consumes an `/audio` token once; returns its owning `sessionID`.
    public func consumeAudioToken(_ token: String, nowMs: Double = Clock.nowMs()) -> String? {
        lock.lock()
        defer { lock.unlock() }
        audioTokens = audioTokens.filter { $0.value.expiresAt > nowMs }
        guard let entry = audioTokens.removeValue(forKey: token), entry.expiresAt > nowMs else {
            return nil
        }
        return entry.sessionID
    }

    /// Revokes any pending audio tokens belonging to a closed session.
    public func revokeAudioTokens(for sessionID: String) {
        lock.lock()
        audioTokens = audioTokens.filter { $0.value.sessionID != sessionID }
        lock.unlock()
    }

    private static func persist(_ creds: StoredCredentials, to url: URL) throws {
        let fm = FileManager.default
        let dir = url.deletingLastPathComponent()
        try fm.createDirectory(at: dir, withIntermediateDirectories: true, attributes: [.posixPermissions: 0o700])
        try fm.setAttributes([.posixPermissions: 0o700], ofItemAtPath: dir.path)
        let data = try JSONEncoder().encode(creds)
        let tmp = dir.appendingPathComponent(".host-auth-\(UUID().uuidString).tmp")
        let fd = open(tmp.path, O_WRONLY | O_CREAT | O_EXCL | O_CLOEXEC, 0o600)
        guard fd >= 0 else { throw NSError(domain: NSPOSIXErrorDomain, code: Int(errno)) }
        var written = 0
        var writeErrno: Int32 = 0
        let ok: Bool = data.withUnsafeBytes { raw in
            guard let base = raw.baseAddress else { return true }
            while written < data.count {
                let n = Darwin.write(fd, base + written, data.count - written)
                if n < 0 {
                    if errno == EINTR { continue }
                    writeErrno = errno
                    return false
                }
                if n == 0 {
                    writeErrno = EIO
                    return false
                }
                written += n
            }
            return true
        }
        let syncOK = ok && (fsync(fd) == 0)
        if ok && !syncOK { writeErrno = errno }
        close(fd)
        guard syncOK else {
            _ = unlink(tmp.path)
            throw NSError(domain: NSPOSIXErrorDomain, code: Int(writeErrno == 0 ? EIO : writeErrno))
        }
        guard rename(tmp.path, url.path) == 0 else {
            let err = errno
            _ = unlink(tmp.path)
            throw NSError(domain: NSPOSIXErrorDomain, code: Int(err))
        }
    }
}
