import CryptoKit
import Foundation

/// A release's update manifest, `darpan-mac.json` (scripts/mac-manifest.sh), accepted only when its
/// Ed25519 signature checks out and it is newer than this app.
public struct UpdateManifest: Equatable {
    public var version: String
    public var build: Int
    public var url: URL
    public var sha256: String            // of the DMG, lowercase hex
    public var minMacOS: String

    public init(version: String, build: Int, url: URL, sha256: String, minMacOS: String) {
        self.version = version; self.build = build; self.url = url; self.sha256 = sha256; self.minMacOS = minMacOS
    }

    /// Ed25519 raw 32-byte public half of the release signing key.
    public static let releasePublicKey = Data(base64Encoded: "25WwdShAmjlKpC4Y0JyLHxjEPnF5YsFf09FTXDg9G4w=")!
    /// Allowed release DMG names for the Full App (`darpan-mac.json`).
    public static let fullAppAssets = ["Darpan-macOS-Full.dmg", "Darpan.dmg"]
    /// Allowed release DMG names for the Host-Only App (`darpan-mac-host.json`).
    public static let hostAppAssets = ["Darpan-macOS-Host.dmg"]

    public enum Problem: Error, Equatable {
        case signature, format, notNewer, url, macOS
    }

    /// `json`: the exact bytes fetched; `signature`: the base64 text of `darpan-mac.json.sig`
    /// (or `darpan-mac-host.json.sig`). `repo`: "owner/name" of the GitHub repository the DMG must
    /// come from (GitHub names ignore case, and so does this). The signature is checked before
    /// anything is parsed.
    public static func verify(json: Data, signature: Data, publicKey: Data, repo: String,
                              currentVersion: String, currentBuild: Int, macOS: OperatingSystemVersion,
                              allowedAssets: [String] = UpdateManifest.fullAppAssets) throws -> UpdateManifest {
        guard let text = String(data: signature, encoding: .utf8),
              let sig = Data(base64Encoded: text.trimmingCharacters(in: .whitespacesAndNewlines)),
              let key = try? Curve25519.Signing.PublicKey(rawRepresentation: publicKey),
              key.isValidSignature(sig, for: json) else { throw Problem.signature }
        guard let o = try? JSONSerialization.jsonObject(with: json) as? [String: Any],
              let version = o["version"] as? String, let v = Self.parts(version), v.count == 3,
              let build = (o["build"] as? String).flatMap(Int.init) ?? (o["build"] as? Int),
              let url = (o["url"] as? String).flatMap(URL.init(string:)),
              let sha = o["sha256"] as? String, sha.count == 64, sha.allSatisfy(\.isHexDigit),
              let minOS = o["min_macos"] as? String, let m = Self.parts(minOS) else { throw Problem.format }
        guard url.scheme == "https", url.host == "github.com", url.query == nil,
              !url.pathComponents.contains(".."),
              url.path.lowercased().hasPrefix("/\(repo.lowercased())/releases/download/"),
              allowedAssets.contains(url.lastPathComponent) else { throw Problem.url }
        let current = Self.parts(currentVersion) ?? [0, 0, 0]
        guard v.lexicographicallyPrecedes(current) == false,
              v != current || build > currentBuild else { throw Problem.notNewer }
        let os = [macOS.majorVersion, macOS.minorVersion, macOS.patchVersion]
        guard !os.lexicographicallyPrecedes(m + Array(repeating: 0, count: max(0, 3 - m.count))) else { throw Problem.macOS }
        return UpdateManifest(version: version, build: build, url: url, sha256: sha.lowercased(), minMacOS: minOS)
    }

    private static func parts(_ s: String) -> [Int]? {
        let p = s.split(separator: ".", omittingEmptySubsequences: false).map { Int($0) }
        guard !p.isEmpty, p.count <= 3, p.allSatisfy({ $0 != nil && $0! >= 0 }) else { return nil }
        return p.map { $0! }
    }

    /// SHA-256 of a file, lowercase hex, read in 1 MiB pieces.
    public static func sha256(of file: URL) throws -> String {
        let h = try FileHandle(forReadingFrom: file)
        defer { try? h.close() }
        var hash = SHA256()
        while let d = try h.read(upToCount: 1 << 20), !d.isEmpty { hash.update(data: d) }
        return hash.finalize().map { String(format: "%02x", $0) }.joined()
    }
}

/// When the next background check for updates runs.
public enum UpdateSchedule {
    /// Between checks that got an answer from GitHub.
    public static let interval: TimeInterval = 24 * 3600
    /// After a check that couldn't reach it (offline, or GitHub down): one bad moment shouldn't cost a day.
    public static let retry: TimeInterval = 3600

    /// Seconds from `now` to the next check. `lastAnswer`: when a check last got an answer (0: never);
    /// `failedSince`: a check since then couldn't reach GitHub.
    public static func delay(lastAnswer: TimeInterval, failedSince: Bool, now: TimeInterval) -> TimeInterval {
        failedSince ? retry : max(0, lastAnswer + interval - now)
    }
}
