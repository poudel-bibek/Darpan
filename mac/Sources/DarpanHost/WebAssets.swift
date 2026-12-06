import CryptoKit
import CZlib
import Foundation

/// Serves the embedded browser client (`linux/web/*`) from memory with pre-computed SHA-256 ETags,
/// RFC 1952 gzip compression, and the exact CSP/security headers from `linux/darpan/web.py`.
public final class WebAssets {
    public struct Asset {
        public let data: Data
        public let gzip: Data?
        public let contentType: String
        public let etag: String
    }

    public static let csp =
        "default-src 'self'; script-src 'self'; style-src 'self'; img-src 'self' data: blob:; " +
        "connect-src 'self' ws: wss:; frame-ancestors 'none'; base-uri 'none'; form-action 'none'"

    public static let securityHeaders =
        "Content-Security-Policy: \(csp)\r\n" +
        "X-Content-Type-Options: nosniff\r\n" +
        "Referrer-Policy: no-referrer\r\n" +
        "X-Frame-Options: DENY\r\n" +
        "Cross-Origin-Opener-Policy: same-origin\r\n" +
        "Permissions-Policy: camera=(), microphone=(), geolocation=()\r\n"

    private static let mimeTypes: [String: String] = [
        "html": "text/html; charset=utf-8",
        "js": "text/javascript; charset=utf-8",
        "css": "text/css; charset=utf-8",
        "svg": "image/svg+xml",
        "png": "image/png",
        "webmanifest": "application/manifest+json",
        "json": "application/json",
    ]

    private let files: [String: Asset]

    public var count: Int { files.count }

    public init(directory: URL? = WebAssets.defaultDirectory()) {
        var loaded: [String: Asset] = [:]
        if let dir = directory,
           let items = try? FileManager.default.contentsOfDirectory(at: dir, includingPropertiesForKeys: [.isRegularFileKey],
                                                                    options: [.skipsSubdirectoryDescendants]) {
            for url in items {
                let isFile = (try? url.resourceValues(forKeys: [.isRegularFileKey]).isRegularFile) ?? false
                let ext = url.pathExtension.lowercased()
                guard isFile, let ctype = Self.mimeTypes[ext], let data = try? Data(contentsOf: url) else { continue }
                let digest = SHA256.hash(data: data).map { String(format: "%02x", $0) }.joined()
                let etag = "\"\(digest.prefix(20))\""
                let gz = data.count > 1024 ? Self.gzipCompress(data) : nil
                loaded[url.lastPathComponent] = Asset(data: data, gzip: gz, contentType: ctype, etag: etag)
            }
        }
        files = loaded
    }

    public static func defaultDirectory() -> URL? {
        if let bundled = Bundle.main.resourceURL?.appendingPathComponent("web", isDirectory: true),
           FileManager.default.fileExists(atPath: bundled.appendingPathComponent("index.html").path) {
            return bundled
        }
        #if DEBUG
        // Development / `swift run` fallback: locate `<repo>/linux/web` relative to this source tree.
        // Guarded by `#if DEBUG` so `#filePath` never embeds build-machine paths into release binaries.
        let dev = URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent() // DarpanHost
            .deletingLastPathComponent() // Sources
            .deletingLastPathComponent() // mac
            .deletingLastPathComponent() // repo root
            .appendingPathComponent("linux/web", isDirectory: true)
            .standardized
        if FileManager.default.fileExists(atPath: dev.appendingPathComponent("index.html").path) {
            return dev
        }
        #endif
        return nil
    }

    public func asset(for path: String) -> Asset? {
        let name: String
        if path == "/" || path == "/index.html" {
            name = "index.html"
        } else {
            let trimmed = path.hasPrefix("/") ? String(path.dropFirst()) : path
            guard !trimmed.isEmpty, !trimmed.contains("/"), !trimmed.contains("\0"), trimmed != ".", trimmed != ".." else {
                return nil
            }
            name = trimmed
        }
        return files[name]
    }

    /// RFC 1952 gzip compression via system libz (`windowBits = 15 + 16`).
    public static func gzipCompress(_ input: Data) -> Data? {
        guard !input.isEmpty else { return nil }
        var stream = z_stream()
        let rc = deflateInit2_(&stream, Z_BEST_COMPRESSION, Z_DEFLATED, MAX_WBITS + 16, 8, Z_DEFAULT_STRATEGY,
                               ZLIB_VERSION, Int32(MemoryLayout<z_stream>.size))
        guard rc == Z_OK else { return nil }
        defer { deflateEnd(&stream) }

        let bound = Int(deflateBound(&stream, uLong(input.count))) + 32
        var output = Data(count: max(bound, 64))
        var finalLength = 0
        let status: Int32 = input.withUnsafeBytes { inBuf in
            output.withUnsafeMutableBytes { outBuf in
                stream.next_in = inBuf.bindMemory(to: Bytef.self).baseAddress.map { UnsafeMutablePointer(mutating: $0) }
                stream.avail_in = uInt(input.count)
                stream.next_out = outBuf.bindMemory(to: Bytef.self).baseAddress
                stream.avail_out = uInt(outBuf.count)
                let res = deflate(&stream, Z_FINISH)
                finalLength = Int(stream.total_out)
                return res
            }
        }
        guard status == Z_STREAM_END else { return nil }
        output.count = finalLength
        return output
    }
}
