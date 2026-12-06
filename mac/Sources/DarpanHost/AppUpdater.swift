import AppKit
import DarpanCore
import Foundation
import Security

/// Ed25519 + SHA-256 self-updater shared by both `Darpan.app` (Full App → `darpan-mac.json`) and
/// `Darpan Host.app` (Host Only → `darpan-mac-host.json`).
///
/// Signing verification:
/// - Always verifies the downloaded `.app` with strict `SecStaticCodeCheckValidity` and checks that
///   its signed bundle identifier matches `config.bundleID`.
/// - Ad-hoc builds self-update seamlessly to future ad-hoc builds (Ed25519 manifest + SHA-256 +
///   strict validity + exact bundle ID).
/// - If the running app was signed with a certificate and the Ed25519+SHA-256-verified download
///   uses a different signing identity (e.g. an ad-hoc CI release), the DMG is preserved (never
///   deleted), opened in Finder, and explained clearly so the user can drag the app to Applications.
public final class AppUpdater: ObservableObject {
    public static let shared = AppUpdater()

    public struct Config: Equatable {
        public let manifestName: String
        public let allowedAssets: [String]
        public let appName: String
        public let bundleID: String
        public let displayName: String
        public let lastCheckKey: String

        public static let fullApp = Config(
            manifestName: "darpan-mac.json",
            allowedAssets: UpdateManifest.fullAppAssets,
            appName: "Darpan.app",
            bundleID: "dev.darpan.Darpan",
            displayName: "Darpan",
            lastCheckKey: "updateLastCheck")

        public static let hostApp = Config(
            manifestName: "darpan-mac-host.json",
            allowedAssets: UpdateManifest.hostAppAssets,
            appName: "Darpan Host.app",
            bundleID: "dev.darpan.DarpanHost",
            displayName: "Darpan Host",
            lastCheckKey: "updateLastCheckHost")

        public init(manifestName: String, allowedAssets: [String], appName: String,
                    bundleID: String, displayName: String, lastCheckKey: String) {
            self.manifestName = manifestName
            self.allowedAssets = allowedAssets
            self.appName = appName
            self.bundleID = bundleID
            self.displayName = displayName
            self.lastCheckKey = lastCheckKey
        }
    }

    public enum State: Equatable {
        case idle
        case checking
        case available(UpdateManifest)
        case installing
        case failed(String)
    }

    public enum SignatureOutcome: Equatable {
        case matched
        case identityMismatch
        case invalid
    }

    @Published public private(set) var state = State.idle
    public private(set) var config: Config = .fullApp
    public var autoCheckEnabled: () -> Bool = { true }

    /// "owner/name", written into Info.plist by build.sh; nil in development builds (no updates).
    private let repo = Bundle.main.object(forInfoDictionaryKey: "DarpanRepository") as? String
    private var timer: Timer?
    private var failed = false
    private var offered = Set<String>()

    private let session: URLSession = {
        let c = URLSessionConfiguration.ephemeral
        c.timeoutIntervalForRequest = 30
        c.httpCookieStorage = nil
        c.urlCache = nil
        return URLSession(configuration: c)
    }()

    private init() {}

    public func configure(_ config: Config, autoCheckEnabled: @escaping () -> Bool = { true }) {
        self.config = config
        self.autoCheckEnabled = autoCheckEnabled
    }

    /// Schedules the daily check (due a day after the last answer, or an hour after a failed check).
    public func start() {
        timer?.invalidate()
        timer = nil
        #if DEBUG
        if let dmg = ProcessInfo.processInfo.environment["DARPAN_DEBUG_UPDATE_DMG"], state == .idle {
            state = .installing
            let cfg = config
            let delay = Double(ProcessInfo.processInfo.environment["DARPAN_DEBUG_UPDATE_DELAY"] ?? "") ?? 0
            DispatchQueue.global().asyncAfter(deadline: .now() + delay) {
                let r = Self.replaceBundle(from: URL(fileURLWithPath: dmg), config: cfg)
                FileHandle.standardError.write(Data("[update] \(r)\n".utf8))
                DispatchQueue.main.async {
                    if case .success(.replaced(let app)) = r { self.relaunch(app) }
                }
            }
            return
        }
        if let v = ProcessInfo.processInfo.environment["DARPAN_DEBUG_UPDATE_OFFER"], state == .idle {
            let asset = config.allowedAssets.first ?? "Darpan-macOS-Full.dmg"
            let m = UpdateManifest(version: v, build: 99,
                                   url: URL(string: "https://github.com/x/y/releases/download/v\(v)/\(asset)")!,
                                   sha256: String(repeating: "0", count: 64), minMacOS: "14.0")
            DispatchQueue.main.asyncAfter(deadline: .now() + 8) {
                self.state = .available(m)
                self.offer(m, manual: false)
            }
            return
        }
        #endif
        guard repo != nil, autoCheckEnabled() else { return }
        let due = UpdateSchedule.delay(lastAnswer: UserDefaults.standard.double(forKey: config.lastCheckKey),
                                       failedSince: failed, now: Date().timeIntervalSince1970)
        let t = Timer(timeInterval: max(due, 5), repeats: false) { [weak self] _ in self?.check(manual: false) }
        t.tolerance = 60
        RunLoop.main.add(t, forMode: .common)
        timer = t
    }

    /// `manual`: triggered from a menu item, so "up to date" and errors are shown too.
    public func check(manual: Bool) {
        guard let repo else {
            if manual { alert("Updates aren’t available in this build.") }
            return
        }
        if case .installing = state { return }
        state = .checking
        let base = URL(string: "https://github.com/\(repo)/releases/latest/download/")!
        let manifest = config.manifestName
        fetch(base.appendingPathComponent(manifest)) { json in
            guard json != nil else {
                return DispatchQueue.main.async { self.checked(json: nil, sig: nil, repo: repo, manual: manual) }
            }
            self.fetch(base.appendingPathComponent("\(manifest).sig")) { sig in
                DispatchQueue.main.async { self.checked(json: json, sig: sig, repo: repo, manual: manual) }
            }
        }
    }

    private func checked(json: Data?, sig: Data?, repo: String, manual: Bool) {
        defer {
            failed = json == nil || sig == nil
            if case .available = state {} else {
                if !failed { UserDefaults.standard.set(Date().timeIntervalSince1970, forKey: config.lastCheckKey) }
                start()
            }
        }
        guard let json, let sig else {
            state = .idle
            if manual { alert("Couldn’t check for updates. Check the internet connection and try again.") }
            return
        }
        let build = Int(Bundle.main.object(forInfoDictionaryKey: "CFBundleVersion") as? String ?? "") ?? 0
        do {
            let m = try UpdateManifest.verify(
                json: json,
                signature: sig,
                publicKey: UpdateManifest.releasePublicKey,
                repo: repo,
                currentVersion: DarpanVersion.string,
                currentBuild: build,
                macOS: ProcessInfo.processInfo.operatingSystemVersion,
                allowedAssets: config.allowedAssets)
            state = .available(m)
            offer(m, manual: manual)
        } catch UpdateManifest.Problem.notNewer {
            state = .idle
            if manual { alert("\(config.displayName) \(DarpanVersion.string) is the latest version.") }
        } catch UpdateManifest.Problem.macOS {
            state = .idle
            if manual { alert("A newer \(config.displayName) needs a newer version of macOS.") }
        } catch {
            state = .idle
            if manual { alert("The update information couldn’t be verified, so nothing was installed.") }
        }
    }

    private func offer(_ m: UpdateManifest, manual: Bool) {
        guard manual || !offered.contains(m.version) else { return }
        // Menu-bar-only apps do not pop up unprompted dialogs over other apps.
        if !manual && NSApp.activationPolicy() == .accessory { return }
        if !manual && !NSApp.isActive {
            var token: NSObjectProtocol?
            token = NotificationCenter.default.addObserver(
                forName: NSApplication.didBecomeActiveNotification, object: nil, queue: .main
            ) { [weak self] _ in
                if let token { NotificationCenter.default.removeObserver(token) }
                if case .available(let now) = self?.state, now == m { self?.offer(m, manual: false) }
            }
            return
        }
        offered.insert(m.version)
        let a = NSAlert()
        a.messageText = "\(config.displayName) \(m.version) is available"
        a.informativeText = "You have \(DarpanVersion.string). \(config.displayName) installs it and relaunches."
        let installBtn = a.addButton(withTitle: "Install & Relaunch")
        let laterBtn = a.addButton(withTitle: "Later")
        if !manual {
            installBtn.keyEquivalent = ""
            laterBtn.keyEquivalent = "\u{1b}"
        }
        let answer: (NSApplication.ModalResponse) -> Void = { [weak self] r in
            if r == .alertFirstButtonReturn { self?.install(m) }
        }
        if let w = NSApp.keyWindow ?? NSApp.mainWindow, w.attachedSheet == nil {
            a.beginSheetModal(for: w, completionHandler: answer)
        } else {
            if manual { NSApp.activate(ignoringOtherApps: true) }
            answer(a.runModal())
        }
    }

    // MARK: - Installing

    public func install() {
        guard case .available(let m) = state else { return }
        install(m)
    }

    private func install(_ m: UpdateManifest) {
        if case .installing = state { return }
        state = .installing
        let cfg = config
        session.downloadTask(with: m.url) { file, response, _ in
            let ok = (response as? HTTPURLResponse)?.statusCode == 200
            var dmg: URL?
            if ok, let file {
                let safeName = cfg.displayName.replacingOccurrences(of: " ", with: "-")
                let keep = FileManager.default.temporaryDirectory.appendingPathComponent("\(safeName)-\(m.version).dmg")
                try? FileManager.default.removeItem(at: keep)
                if (try? FileManager.default.moveItem(at: file, to: keep)) != nil { dmg = keep }
            }
            let result: Result<InstallSuccess, InstallError>
            if let dmg {
                if (try? UpdateManifest.sha256(of: dmg)) == m.sha256 {
                    result = Self.replaceBundle(from: dmg, config: cfg)
                } else {
                    result = .failure(.verify)
                }
                if case .failure = result {
                    try? FileManager.default.removeItem(at: dmg)
                }
            } else {
                result = .failure(.download)
            }
            DispatchQueue.main.async { self.finish(m, dmg: dmg, result) }
        }.resume()
    }

    private enum InstallSuccess {
        case replaced(URL)
        case openDMG(signingMismatch: Bool)
    }

    private enum InstallError: Error {
        case download, verify, mount
    }

    private func finish(_ m: UpdateManifest, dmg: URL?, _ result: Result<InstallSuccess, InstallError>) {
        switch result {
        case .success(.replaced(let app)):
            if let dmg { try? FileManager.default.removeItem(at: dmg) }
            relaunch(app)
        case .success(.openDMG(let signingMismatch)):
            // Keep the verified DMG and hand it to Finder so the user can drag-install cleanly.
            state = .available(m)
            if let dmg { NSWorkspace.shared.open(dmg) }
            if signingMismatch {
                alert("\(config.displayName) \(m.version) was verified, but this copy uses a different signing identity so it can’t replace itself automatically.",
                      informative: "The verified disk image has been opened in Finder. Drag \(config.displayName) to Applications to finish updating.")
            } else {
                alert("Drag \(config.displayName) to Applications to finish updating to \(m.version).")
            }
        case .failure(let e):
            state = .available(m)
            switch e {
            case .download:
                alert("The update couldn’t be downloaded. Try again later.")
            case .verify:
                alert("The downloaded update didn’t pass verification, so nothing was installed.")
            case .mount:
                alert("The update disk image couldn’t be opened, so nothing was installed.")
            }
        }
    }

    private static func replaceBundle(from dmg: URL, config: Config) -> Result<InstallSuccess, InstallError> {
        let fm = FileManager.default
        let current = Bundle.main.bundleURL
        let parent = current.deletingLastPathComponent()
        guard !current.path.contains("/AppTranslocation/"),
              fm.isWritableFile(atPath: parent.path),
              fm.isWritableFile(atPath: current.path) else {
            return .success(.openDMG(signingMismatch: false))
        }
        let mount = fm.temporaryDirectory.appendingPathComponent("darpan-update-\(UUID().uuidString)")
        guard run("/usr/bin/hdiutil", ["attach", "-nobrowse", "-readonly", "-noautoopen", "-mountpoint", mount.path, dmg.path]) else {
            return .failure(.mount)
        }
        defer {
            _ = run("/usr/bin/hdiutil", ["detach", "-force", mount.path])
            try? fm.removeItem(at: mount)
        }
        let source = mount.appendingPathComponent(config.appName)
        guard fm.fileExists(atPath: source.path) else { return .failure(.mount) }
        guard let staging = try? fm.url(for: .itemReplacementDirectory, in: .userDomainMask, appropriateFor: current, create: true) else {
            return .success(.openDMG(signingMismatch: false))
        }
        defer { try? fm.removeItem(at: staging) }
        let staged = staging.appendingPathComponent(config.appName)
        guard (try? fm.copyItem(at: source, to: staged)) != nil else { return .failure(.mount) }

        switch evaluateSignature(of: staged, expectedBundleID: config.bundleID) {
        case .matched:
            guard (try? fm.replaceItemAt(current, withItemAt: staged)) != nil else {
                return .success(.openDMG(signingMismatch: false))
            }
            return .success(.replaced(current))
        case .identityMismatch:
            return .success(.openDMG(signingMismatch: true))
        case .invalid:
            return .failure(.verify)
        }
    }

    /// Checks strict code signature validity + exact bundle ID on `app`, then compares against the
    /// running bundle's designated requirement when the running bundle is certificate-signed.
    public static func evaluateSignature(of app: URL, expectedBundleID: String) -> SignatureOutcome {
        var newCode: SecStaticCode?
        guard SecStaticCodeCreateWithPath(app as CFURL, [], &newCode) == errSecSuccess, let newCode else {
            return .invalid
        }
        let strict = SecCSFlags(rawValue: kSecCSCheckAllArchitectures | kSecCSStrictValidate | kSecCSCheckNestedCode)
        guard SecStaticCodeCheckValidity(newCode, strict, nil) == errSecSuccess else {
            return .invalid
        }
        var newInfo: CFDictionary?
        guard SecCodeCopySigningInformation(newCode, SecCSFlags(rawValue: kSecCSSigningInformation), &newInfo) == errSecSuccess,
              let newDict = newInfo as? [String: Any],
              (newDict[kSecCodeInfoIdentifier as String] as? String) == expectedBundleID else {
            return .invalid
        }

        var me: SecCode?
        var myStatic: SecStaticCode?
        var myInfo: CFDictionary?
        guard SecCodeCopySelf([], &me) == errSecSuccess, let me,
              SecCodeCopyStaticCode(me, [], &myStatic) == errSecSuccess, let myStatic,
              SecCodeCopySigningInformation(myStatic, SecCSFlags(rawValue: kSecCSSigningInformation), &myInfo) == errSecSuccess else {
            return .invalid
        }
        let myFlags = ((myInfo as? [String: Any])?[kSecCodeInfoFlags as String] as? UInt32) ?? 0
        let runningAdHoc = (myFlags & 0x2) != 0   // kSecCodeSignatureAdhoc
        if runningAdHoc {
            // Running build is ad-hoc: Ed25519 manifest + SHA-256 + strict signature + bundle ID suffice.
            return .matched
        }

        var req: SecRequirement?
        guard SecCodeCopyDesignatedRequirement(myStatic, [], &req) == errSecSuccess, let req else {
            return .identityMismatch
        }
        return SecStaticCodeCheckValidity(newCode, strict, req) == errSecSuccess ? .matched : .identityMismatch
    }

    private func relaunch(_ app: URL) {
        let p = Process()
        p.executableURL = URL(fileURLWithPath: "/bin/sh")
        p.arguments = ["-c", "while kill -0 \"$1\" 2>/dev/null; do sleep 0.2; done; /usr/bin/open \"$2\"",
                       "sh", String(ProcessInfo.processInfo.processIdentifier), app.path]
        try? p.run()
        DispatchQueue.global().asyncAfter(deadline: .now() + 10) { _exit(0) }
        RunLoop.main.perform(inModes: [.common]) { NSApp.terminate(nil) }
    }

    private func fetch(_ url: URL, _ done: @escaping (Data?) -> Void) {
        session.dataTask(with: url) { data, response, _ in
            done((response as? HTTPURLResponse)?.statusCode == 200 && (data?.count ?? 0) < 64 << 10 ? data : nil)
        }.resume()
    }

    private static func run(_ tool: String, _ args: [String]) -> Bool {
        let p = Process()
        p.executableURL = URL(fileURLWithPath: tool)
        p.arguments = args
        p.standardOutput = FileHandle.nullDevice
        p.standardError = FileHandle.nullDevice
        guard (try? p.run()) != nil else { return false }
        p.waitUntilExit()
        return p.terminationStatus == 0
    }

    private func alert(_ text: String, informative: String? = nil) {
        NSApp.activate(ignoringOtherApps: true)
        let a = NSAlert()
        a.messageText = text
        if let informative { a.informativeText = informative }
        a.runModal()
    }
}
