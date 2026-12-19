import AppKit
import Combine
import DarpanCore
import SwiftUI
import UniformTypeIdentifiers

protocol ConnectHandler: AnyObject {
    func connect(to address: HostAddress, proxy: SOCKSProxy?, password: String?, saved: SavedKey?, remember: Bool?)
    func cancelConnect()
    /// Brings a connected computer's window to the front.
    func show(_ origin: String)
}

/// State of the connect window.
final class ConnectModel: ObservableObject {
    @Published var address = "" {
        didSet {
            if address != oldValue {
                let addr = address
                DispatchQueue.main.async { [weak self] in
                    guard let self, self.address == addr else { return }
                    self.refreshSavedKey()
                }
            }
        }
    }
    @Published var password = ""
    @Published private(set) var connecting = false
    /// Computers with a window of their own right now (several can be open at once).
    @Published var connectedOrigins: Set<String> = []
    @Published private(set) var message = ""
    @Published private(set) var isError = false
    @Published private(set) var hasSavedKey = false
    /// Cached Keychain presence per origin so SwiftUI body never calls `SecItemCopyMatching`.
    @Published private(set) var savedOrigins: Set<String> = []
    @Published private(set) var showTailscaleHint = false
    /// Seconds until the remote computer accepts another attempt.
    @Published private(set) var countdown = 0
    /// Bumped to move the focus to the password field.
    @Published private(set) var focusPassword = 0
    /// The computer picked in the list that still needs its password.
    @Published private(set) var selected: String?
    /// Decided once, before the window starts the tailnet (which creates its state file even before
    /// anyone signs in): nothing signed in and nothing used yet.
    let firstRun: Bool

    weak var handler: ConnectHandler?
    private let settings = Settings.shared
    private var failure: Client.Failure?
    private var timer: Timer?
    /// Identifies the current connect attempt, so a late tailnet callback from a cancelled one is ignored.
    private var attempt = 0
    /// The current attempt got as far as creating a session (only then does Cancel end one).
    private var launched = false
    private var knownOrigins: Set<String> = []

    init() {
        firstRun = Settings.shared.hosts.isEmpty && !Tailnet.hasState
        address = settings.hosts.first ?? ""
        refreshSavedKeys()
    }

    func isSaved(_ origin: String) -> Bool { savedOrigins.contains(origin) }

    func syncSavedOrigins(_ origins: [String]) {
        let added = origins.filter { !knownOrigins.contains($0) }
        guard !added.isEmpty else { return }
        knownOrigins.formUnion(added)
        var next = savedOrigins
        for origin in added where Keychain.contains(origin) { next.insert(origin) }
        if next != savedOrigins { savedOrigins = next }
    }

    func refreshSavedKeys() {
        var all = knownOrigins.union(settings.hosts)
        if let parsed = try? HostAddress(parsing: address) { all.insert(parsed.origin) }
        let next = Set(all.filter { Keychain.contains($0) })
        if next != savedOrigins { savedOrigins = next }
        let currentSaved = (try? HostAddress(parsing: address)).map { next.contains($0.origin) } ?? false
        if currentSaved != hasSavedKey { hasSavedKey = currentSaved }
    }

    /// At launch: DARPAN_URL (+ DARPAN_PASSWORD, never stored) for testing, otherwise the last
    /// computer if its sign-in is saved.
    func autoConnect(environment env: [String: String]) {
        if let url = env["DARPAN_URL"], !url.isEmpty {
            address = url
            if let pw = env["DARPAN_PASSWORD"], !pw.isEmpty {
                password = pw
                connect(remember: nil, keychain: false)     // a test run: leave saved sign-ins alone
                return
            }
            refreshSavedKey()
        }
        #if DEBUG
        // Test builds never read a saved sign-in on their own: each rebuilt binary would make
        // macOS ask for Keychain access.
        return
        #else
        if hasSavedKey { connect() }
        #endif
    }

    /// After a restart the remote computer answers before its screen is ready; the client retries.
    func hostStarting(_ name: String) {
        guard connecting else { return }
        show("\(name) is starting up. Darpan connects as soon as it’s ready.", error: false)
    }

    /// `keychain` false: neither save nor delete a sign-in (environment-driven test runs).
    func connect(remember: Bool? = nil, keychain: Bool = true) {
        guard !connecting, countdown == 0 else { return }
        let a: HostAddress
        do {
            a = try HostAddress(parsing: address)
        } catch {
            show((error as? HostAddress.Problem)?.description ?? "That doesn’t look like an address.", error: true)
            return
        }
        let pw = password.isEmpty ? nil : password
        let saved = pw == nil ? Keychain.load(a.origin) : nil
        guard pw != nil || saved != nil else {
            refreshSavedKey()
            show("Enter the password.", error: true)
            focusPassword += 1
            return
        }
        let keep: Bool? = keychain ? (remember ?? settings.remember) : nil
        #if DEBUG
        // DARPAN_DEBUG_SOCKS=host:port:user:password tests the proxy path without a tailnet.
        if let spec = ProcessInfo.processInfo.environment["DARPAN_DEBUG_SOCKS"]?.split(separator: ":").map(String.init),
           spec.count == 4, let port = UInt16(spec[1]) {
            begin(a, proxy: SOCKSProxy(host: spec[0], port: port, username: spec[2], password: spec[3]),
                  password: pw, saved: saved, remember: keep)
            return
        }
        #endif
        guard settings.network == .builtIn, !HostAddress.isLoopback(a.host) else {
            begin(a, proxy: nil, password: pw, saved: saved, remember: keep)
            return
        }
        // Built-in network: the node has to be up and signed in first.
        let net = Tailnet.shared
        attempt += 1
        let mine = attempt
        connecting = true
        show("Joining your private network…", error: false)
        net.start { [weak self] proxy in
            guard let self, self.connecting, self.attempt == mine else { return }
            guard let proxy else {
                self.connecting = false
                if case .failed(let m) = net.phase { self.show(m, error: true) }
                return
            }
            net.settle { phase in
                guard self.connecting, self.attempt == mine else { return }
                switch phase {
                case .running:
                    self.begin(a, proxy: proxy, password: pw, saved: saved, remember: keep)
                case .needsLogin:
                    self.connecting = false
                    self.show("Sign in to your private network first (above).", error: true)
                case .failed(let m):
                    self.connecting = false
                    self.show(m, error: true)
                case .starting, .off:
                    self.connecting = false
                    self.show("Your private network isn’t ready yet. Check this Mac’s internet connection, then try again.", error: true)
                }
            }
        }
    }

    private func begin(_ a: HostAddress, proxy: SOCKSProxy?, password pw: String?, saved: SavedKey?, remember: Bool?) {
        password = ""
        address = a.origin
        connecting = true
        showTailscaleHint = false
        failure = nil
        show("Connecting to \(settings.title(a.origin, original: a.shortName))…", error: false)
        launched = true
        handler?.connect(to: a, proxy: proxy, password: pw, saved: saved, remember: remember)
    }

    /// A click in the computer list: connect at once if its sign-in is saved, else ask for the password.
    func open(_ origin: String) {
        if connectedOrigins.contains(origin) { return handler?.show(origin) ?? () }
        address = origin
        password = ""
        knownOrigins.insert(origin)
        let saved = Keychain.contains(origin)
        if saved {
            if !savedOrigins.contains(origin) { savedOrigins.insert(origin) }
        } else if savedOrigins.contains(origin) {
            savedOrigins.remove(origin)
        }
        if saved != hasSavedKey { hasSavedKey = saved }
        if saved {
            selected = nil
            connect()
        } else {
            selected = origin
            show("", error: false)
            focusPassword += 1
        }
    }

    func cancel() {
        attempt += 1
        connecting = false
        show("", error: false)
        // Still in the private-network preflight: nothing to cancel yet, and a session that
        // is already open (New Connection… while connected) must keep running.
        if launched { handler?.cancelConnect() }
        launched = false
    }

    /// The session ended (or never started). `failure` nil: the user disconnected or cancelled.
    /// `name`: which computer, when others are still open.
    func ended(_ failure: Client.Failure?, wasConnected: Bool, name: String? = nil) {
        connecting = false
        launched = false
        refreshSavedKeys()
        guard let failure else {
            show(!wasConnected ? "" : name.map { "Disconnected from \($0)." } ?? "Disconnected.", error: false)
            return
        }
        self.failure = failure
        showTailscaleHint = { if case .unreachable = failure { return true } else { return false } }()
        countdown = failure.retryAfter ?? 0
        timer?.invalidate()
        if countdown > 0 {
            timer = Timer.scheduledTimer(withTimeInterval: 1, repeats: true) { [weak self] t in
                guard let self else { return t.invalidate() }
                self.countdown = max(0, self.countdown - 1)
                if self.countdown == 0 { t.invalidate() }
                self.showFailure()
            }
        }
        showFailure()
        if failure.wantsPassword {
            selected = address                              // the list shows the password field for it
            focusPassword += 1
        }
    }

    func connected() {
        connecting = false
        launched = false
        refreshSavedKeys()
        show("", error: false)
    }

    func forgetSavedKey() {
        guard let a = try? HostAddress(parsing: address) else { return }
        Keychain.delete(a.origin)
        refreshSavedKeys()
    }

    func removeFromList(_ origin: String) {
        Keychain.delete(origin)
        settings.forgetHost(origin)
        knownOrigins.remove(origin)
        refreshSavedKeys()
    }

    private func showFailure() {
        guard let f = failure else { return }
        switch f {
        case .locked:
            show(countdown > 0 ? "Too many attempts. Try again in \(countdown) s." : "You can try again now.", error: countdown > 0)
        case .wrongPassword(let r) where r > 0:
            show(countdown > 0 ? "Wrong password. Locked for \(countdown) s." : "Wrong password.", error: true)
        case .unreachable(let detail) where settings.network == .builtIn:
            show("Could not reach the remote computer over your private network. Is it on, with Darpan running?"
                 + (detail.map { "\n(\($0))" } ?? ""), error: true)
        case .kicked(let reason?) where !reason.isEmpty && reason != "disconnected by host":
            show("\(f.description): \(reason)", error: true)
        default:
            show(f.description, error: true)
        }
    }

    private func show(_ text: String, error: Bool) {
        message = text
        isError = error
    }

    private func refreshSavedKey() {
        let origin = (try? HostAddress(parsing: address))?.origin
        let saved = origin.map { Keychain.contains($0) } ?? false
        if saved != hasSavedKey { hasSavedKey = saved }
        if let origin {
            if saved {
                if !savedOrigins.contains(origin) { savedOrigins.insert(origin) }
            } else if savedOrigins.contains(origin) {
                savedOrigins.remove(origin)
            }
        }
    }
}

struct ConnectView: View {
    @ObservedObject var model: ConnectModel
    @ObservedObject var discovery: Discovery
    var compact = false
    var onQuit: (() -> Void)? = nil
    var onDraggingChanged: ((Bool) -> Void)? = nil
    @ObservedObject var settings = Settings.shared
    @ObservedObject var net = Tailnet.shared
    @ObservedObject var updater = Updater.shared
    @FocusState private var focus: Field?
    @State private var manual = false
    @State private var tab: MainTab = .connect
    /// "Get started" was clicked: open the Tailscale sign-in as soon as its link exists.
    @State private var signInPending = false
    /// The computer whose name and emoji are being changed.
    @State private var renaming: String?
    /// Computer currently being dragged to reorder.
    @State private var draggingOrigin: String?
    /// Monotonic token so a cancelled drag's `deinit` never clears a newer drag session.
    @State private var dragSession = 0
    /// Row currently hovered (shows subtle reorder cue when >1 computer).
    @State private var hoveredOrigin: String?

    /// Process-private dynamic drag type so external drags from other apps never trigger reorder.
    private static let computerDragType = UTType(filenameExtension: "darpan-computer-row") ?? .data

    private enum Field { case address, password }
    private enum MainTab: String, CaseIterable { case connect, share }

    /// First launch: nothing signed in, nothing used yet.
    private var showWelcome: Bool {
        if compact { return false }
        #if DEBUG
        if ProcessInfo.processInfo.environment["DARPAN_DEBUG_WELCOME"] != nil { return true }   // for screenshots
        #endif
        return model.firstRun && !settings.welcomed && settings.network == .builtIn
    }

    var body: some View {
        Group {
            if showWelcome { welcome } else { main }
        }
        .onChange(of: net.phase) {
            if signInPending, case .needsLogin(let url?, _) = net.phase {
                signInPending = false
                NSWorkspace.shared.open(url)
            }
        }
    }

    // MARK: - first launch

    private var welcome: some View {
        VStack(spacing: 0) {
            Image(nsImage: NSApp.applicationIconImage).resizable().frame(width: 96, height: 96)
            Text("Welcome to Darpan").font(.system(size: 22, weight: .semibold)).padding(.top, 6)
            Text("Your computers, from this Mac.")
                .font(.system(size: 13)).foregroundStyle(.secondary).padding(.top, 2)
            VStack(alignment: .leading, spacing: 14) {
                step(1, "On the other computer, open Darpan and turn on sharing (or click **Get started**).")
                step(2, "Here, sign in with the same account: Google, Apple, GitHub or Microsoft.")
                step(3, "Click your computer. The first time, type the password shown in the Darpan window there.")
            }
            .padding(16)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(RoundedRectangle(cornerRadius: 12, style: .continuous).fill(Color.primary.opacity(0.06)))
            .overlay(RoundedRectangle(cornerRadius: 12, style: .continuous).strokeBorder(Color.primary.opacity(0.08)))
            .padding(.top, 20)
            Button {
                settings.welcomed = true
                signInPending = true
                net.start()
                if case .needsLogin(let url?, _) = net.phase { signInPending = false; NSWorkspace.shared.open(url) }
            } label: {
                Text("Get started").frame(maxWidth: .infinity)
            }
            .controlSize(.large).buttonStyle(.borderedProminent).keyboardShortcut(.defaultAction)
            .padding(.top, 22)
            Text("The only setup is a free Tailscale account. There’s no account with us.")
                .font(.system(size: 11)).foregroundStyle(.secondary)
                .multilineTextAlignment(.center).fixedSize(horizontal: false, vertical: true)
                .padding(.top, 10)
        }
        .padding(28)
        .frame(width: 420)
    }

    /// A numbered step: the number is text too, so it sits on the same baseline as the first line.
    private func step(_ n: Int, _ text: LocalizedStringKey) -> some View {
        HStack(alignment: .firstTextBaseline, spacing: 10) {
            Text("\(n)")
                .font(.system(size: 11, weight: .bold, design: .rounded)).monospacedDigit()
                .foregroundStyle(.white)
                .frame(width: 20, height: 20)
                .background(Circle().fill(Color.accentColor))
            Text(text).font(.system(size: 13)).lineSpacing(2).fixedSize(horizontal: false, vertical: true)
        }
    }

    // MARK: - after that

    private var main: some View {
        VStack(spacing: 0) {
            if !compact {
                Image(nsImage: NSApp.applicationIconImage).resizable().frame(width: 64, height: 64)
                Text("Darpan").font(.system(size: 20, weight: .semibold)).padding(.top, 4)
            }
            Picker("", selection: $tab) {
                Text("Connect").tag(MainTab.connect)
                Text("Share this Mac").tag(MainTab.share)
            }
            .pickerStyle(.segmented)
            .labelsHidden()
            .padding(.top, compact ? 0 : 12)

            if tab == .share {
                ShareThisMacView()
                    .padding(.top, 14)
            } else {
                Group {
                    if settings.network == .builtIn && net.phase != .running && !manual {
                        signIn
                    } else if settings.network == .builtIn && !manual {
                        computers
                    } else {
                        manualEntry
                    }
                }
                .padding(.top, 16)

                if !model.message.isEmpty {
                    Text(model.message)
                        .font(.system(size: 12))
                        .foregroundStyle(model.isError ? Color(nsColor: .systemRed) : .secondary)
                        .multilineTextAlignment(.center)
                        .fixedSize(horizontal: false, vertical: true)
                        .padding(.top, 12)
                }
                if model.connecting {
                    Button("Cancel") { model.cancel() }.keyboardShortcut(.cancelAction).padding(.top, 8)
                }
                if model.showTailscaleHint && settings.network == .system { tailscaleHint.padding(.top, 8) }
            }
            update
            footer.padding(.top, compact ? 14 : 18)
        }
        .padding(compact ? 16 : 24)
        .frame(width: compact ? 336 : 360)
        .onChange(of: model.focusPassword) { focus = .password }
        .onChange(of: settings.network) {
            if settings.network == .builtIn {
                DispatchQueue.main.async { net.start() }
            }
        }
    }

    // MARK: - not signed in to the private network

    @ViewBuilder private var signIn: some View {
        VStack(spacing: 12) {
            switch net.phase {
            case .needsLogin(let url, let again):
                Text(again ? "Your Tailscale sign-in on this Mac has ended. Sign in again to reach your computers."
                           : "Darpan reaches your Linux computers over Tailscale, your private network. Sign in with the same account you use on them.")
                    .font(.system(size: 13)).foregroundStyle(.secondary)
                    .multilineTextAlignment(.center).fixedSize(horizontal: false, vertical: true)
                Button { if let url { NSWorkspace.shared.open(url) } } label: {
                    Text(again ? "Sign in again" : "Sign in with Tailscale").frame(maxWidth: .infinity)
                }
                .controlSize(.large).keyboardShortcut(.defaultAction).disabled(url == nil)
                Text("Tip: in the Tailscale admin console, turn off key expiry for this Mac so it stays signed in.")
                    .font(.system(size: 11)).foregroundStyle(.tertiary)
                    .multilineTextAlignment(.center).fixedSize(horizontal: false, vertical: true)
            case .failed(let m):
                Text(m).font(.system(size: 12)).foregroundStyle(Color(nsColor: .systemRed))
                    .multilineTextAlignment(.center).fixedSize(horizontal: false, vertical: true)
                Button("Try Again") { net.start() }.controlSize(.large)
            case .starting, .off, .running:
                HStack(spacing: 8) {
                    ProgressView().controlSize(.small)
                    Text("Joining your private network…").font(.system(size: 13)).foregroundStyle(.secondary)
                }
                .frame(height: 60)
            }
        }
    }

    // MARK: - the computer list

    private var computers: some View {
        VStack(alignment: .leading, spacing: 8) {
            Text("YOUR COMPUTERS").font(.system(size: 11, weight: .semibold)).tracking(0.6).foregroundStyle(.secondary)
            if discovery.computers.isEmpty {
                VStack(spacing: 8) {
                    if discovery.scanned {
                        Text("No computers with Darpan found yet.").font(.system(size: 13))
                        Text("Open Darpan on your Linux computer and click Get started, with the same account. It shows up here by itself.")
                            .font(.system(size: 11)).foregroundStyle(.secondary)
                            .multilineTextAlignment(.center).fixedSize(horizontal: false, vertical: true)
                    } else {
                        ProgressView().controlSize(.small)
                        Text("Looking for your computers…").font(.system(size: 12)).foregroundStyle(.secondary)
                    }
                }
                .frame(maxWidth: .infinity).padding(.vertical, 16)
                .background(RoundedRectangle(cornerRadius: 10).fill(Color.primary.opacity(0.04)))
            } else {
                let items = discovery.computers
                VStack(spacing: 0) {
                    ForEach(Array(items.enumerated()), id: \.element.id) { i, c in
                        VStack(spacing: 0) {
                            if i > 0 { Divider().padding(.leading, 30) }
                            row(c, index: i, count: items.count)
                            if model.selected == c.origin && !model.hasSavedKey { passwordEntry.padding([.horizontal, .bottom], 12) }
                        }
                        .onDrop(of: [Self.computerDragType], delegate: ComputerDropDelegate(
                            target: c.origin,
                            dragType: Self.computerDragType,
                            draggingOrigin: $draggingOrigin,
                            discovery: discovery,
                            onDropFinished: endDragSession
                        ))
                    }
                }
                .background(NonMovableWindowRegion())
                .background(RoundedRectangle(cornerRadius: 10).fill(Color.primary.opacity(0.05)))
                .onDisappear { endDragSession() }
            }
        }
    }

    private func beginDragSession(origin: String) -> NSItemProvider {
        dragSession &+= 1
        let token = dragSession
        draggingOrigin = origin
        hoveredOrigin = nil
        onDraggingChanged?(true)
        let provider = ReorderItemProvider(onEnd: { [self] in
            if dragSession == token { endDragSession() }
        })
        let data = Data(origin.utf8)
        provider.registerDataRepresentation(forTypeIdentifier: Self.computerDragType.identifier, visibility: .ownProcess) { completion in
            completion(data, nil)
            return nil
        }
        return provider
    }

    private func endDragSession() {
        let wasDragging = draggingOrigin != nil
        draggingOrigin = nil
        hoveredOrigin = nil
        if wasDragging { onDraggingChanged?(false) }
    }

    private func row(_ c: Discovery.Computer, index: Int, count: Int) -> some View {
        let saved = model.isSaved(c.origin)
        let busy = model.connecting && model.address == c.origin
        let canReorder = count > 1 && renaming == nil && !model.connecting && model.countdown == 0
        let isHovered = hoveredOrigin == c.origin
        return Button {
            endDragSession()
            model.open(c.origin)
        } label: {
            HStack(spacing: 10) {
                Circle().fill(c.online ? Color.green : Color.secondary.opacity(0.4)).frame(width: 8, height: 8)
                if let e = settings.emoji[c.origin] { Text(e).font(.system(size: 17)) }
                VStack(alignment: .leading, spacing: 1) {
                    Text(settings.names[c.origin] ?? c.name).font(.system(size: 13, weight: .medium))
                    Text(model.connectedOrigins.contains(c.origin) ? "Connected" : !c.online ? "Offline"
                         : saved ? "Ready to connect" : "Needs the password once")
                        .font(.system(size: 11)).foregroundStyle(.secondary)
                }
                Spacer()
                if canReorder && isHovered && !busy {
                    Image(systemName: "line.3.horizontal")
                        .font(.system(size: 10, weight: .medium))
                        .foregroundStyle(.tertiary)
                }
                if busy { ProgressView().controlSize(.small) } else { Image(systemName: "chevron.right").foregroundStyle(.tertiary) }
            }
            .padding(.horizontal, 12).padding(.vertical, 9)
            .background(Color.primary.opacity(isHovered ? 0.04 : 0))
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .disabled(model.connecting || model.countdown > 0)
        .onHover { on in hoveredOrigin = on ? c.origin : (hoveredOrigin == c.origin ? nil : hoveredOrigin) }
        .modifier(ConditionalDragModifier(enabled: canReorder) {
            beginDragSession(origin: c.origin)
        })
        .help(canReorder ? "\(c.origin) — drag to reorder" : c.origin)
        .contextMenu {
            Button("Rename…") { renaming = c.origin }
            if count > 1 {
                Divider()
                Button("Move Up") {
                    withAnimation(.snappy(duration: 0.18)) { discovery.step(c.origin, by: -1) }
                }
                .disabled(index == 0)
                Button("Move Down") {
                    withAnimation(.snappy(duration: 0.18)) { discovery.step(c.origin, by: 1) }
                }
                .disabled(index >= count - 1)
            }
            Divider()
            Button("Remove from List") { model.removeFromList(c.origin) }
                .disabled(model.connectedOrigins.contains(c.origin))   // (its window keeps its settings: disconnect first)
        }
        .popover(isPresented: Binding(get: { renaming == c.origin }, set: { if !$0 { renaming = nil } }),
                 arrowEdge: .trailing) {
            RenameComputer(origin: c.origin, original: c.name) { renaming = nil }
        }
    }

    private var passwordEntry: some View {
        VStack(alignment: .leading, spacing: 6) {
            SecureField("Password", text: $model.password)
                .textFieldStyle(.roundedBorder)
                .focused($focus, equals: .password)
                .onSubmit { model.connect() }
            Text("The password shown in the Darpan window on the Linux computer.")
                .font(.system(size: 11)).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
            HStack {
                Toggle("Remember on this Mac", isOn: $settings.remember).toggleStyle(.checkbox).font(.system(size: 12))
                Spacer()
                Button("Connect") { model.connect() }
                    .keyboardShortcut(.defaultAction)
                    .disabled(model.password.isEmpty || model.connecting || model.countdown > 0)
            }
        }
        .onAppear { focus = .password }
    }

    // MARK: - typing an address

    private var manualEntry: some View {
        VStack(alignment: .leading, spacing: 10) {
            VStack(alignment: .leading, spacing: 4) {
                Text("Address").font(.system(size: 12)).foregroundStyle(.secondary)
                TextField("machine.tailnet.ts.net", text: $model.address)
                    .textFieldStyle(.roundedBorder).focused($focus, equals: .address).disabled(model.connecting)
                Text("Shown in Darpan on your Linux computer, or run `darpan status` there.")
                    .font(.system(size: 11)).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
            }
            VStack(alignment: .leading, spacing: 4) {
                Text("Password").font(.system(size: 12)).foregroundStyle(.secondary)
                SecureField(model.hasSavedKey ? "Saved on this Mac" : "", text: $model.password)
                    .textFieldStyle(.roundedBorder).focused($focus, equals: .password).disabled(model.connecting)
                Text("Shown in the Darpan window on the Linux computer.")
                    .font(.system(size: 11)).foregroundStyle(.secondary)
            }
            Toggle("Remember on this Mac", isOn: $settings.remember).toggleStyle(.checkbox).font(.system(size: 12))
            Button { model.connect() } label: { Text("Connect").frame(maxWidth: .infinity) }
                .controlSize(.large).keyboardShortcut(.defaultAction)
                .disabled(model.connecting || model.countdown > 0)
        }
        .onAppear { focus = model.address.isEmpty ? .address : .password }
    }

    // MARK: - a new version

    @ViewBuilder private var update: some View {
        switch updater.state {
        case .available(let m):
            HStack {
                Text("Darpan \(m.version) is available").font(.system(size: 12))
                Spacer()
                Button("Install & Relaunch") { updater.install() }.controlSize(.small)
            }
            .padding(.top, 18)
        case .installing:
            HStack(spacing: 6) {
                ProgressView().controlSize(.small)
                Text("Updating…").font(.system(size: 12)).foregroundStyle(.secondary)
            }
            .padding(.top, 18)
        default:
            EmptyView()
        }
    }

    // MARK: - footer

    private var footer: some View {
        HStack {
            if tab == .connect && settings.network == .builtIn {
                Button(manual ? "Your computers" : "Other address…") { manual.toggle() }
                    .buttonStyle(.link).font(.system(size: 12))
            }
            Spacer()
            Menu {
                Picker("Network", selection: $settings.network) {
                    Text("Built-in Tailscale").tag(NetworkMode.builtIn)
                    Text("This Mac’s network (Tailscale app, VPN…)").tag(NetworkMode.system)
                }
                .pickerStyle(.inline)
                if settings.network == .builtIn, let account = net.account {
                    Divider()
                    Text("Signed in as \(account)")
                }
                if model.hasSavedKey {
                    Divider()
                    Button("Forget Saved Password for This Computer") { model.forgetSavedKey() }
                }
                Divider()
                Toggle("Keep in Menu Bar", isOn: $settings.keepInMenuBar)
                Toggle("Pause Video When Inactive", isOn: $settings.pauseWhenInactive)
                Toggle("Check for Updates Automatically", isOn: $settings.checkUpdates)
            } label: {
                Image(systemName: "gearshape")
            }
            .menuStyle(.borderlessButton).menuIndicator(.hidden).fixedSize()
            .help("Settings")
            if compact, let onQuit {
                Button("Quit", action: onQuit)
                    .controlSize(.small)
                    .padding(.leading, 6)
            }
        }
    }

    private var tailscaleHint: some View {
        let app = ["io.tailscale.ipn.macsys", "io.tailscale.ipn.macos"].lazy
            .compactMap { NSWorkspace.shared.urlForApplication(withBundleIdentifier: $0) }.first
        return VStack(spacing: 8) {
            Text("Both computers must be signed in to the same Tailscale network, with Tailscale running.")
                .font(.system(size: 11)).foregroundStyle(.secondary)
                .multilineTextAlignment(.center).fixedSize(horizontal: false, vertical: true)
            Button(app == nil ? "Get Tailscale" : "Open Tailscale") {
                if let app {
                    NSWorkspace.shared.openApplication(at: app, configuration: NSWorkspace.OpenConfiguration())
                } else {
                    NSWorkspace.shared.open(URL(string: "https://tailscale.com/download/mac")!)
                }
            }
        }
    }
}

/// Applies `.onDrag` only when reordering is enabled so 1-item/disabled/renaming rows never start a ghost drag.
private struct ConditionalDragModifier: ViewModifier {
    let enabled: Bool
    let provider: () -> NSItemProvider

    @ViewBuilder
    func body(content: Content) -> some View {
        if enabled {
            content.onDrag(provider)
        } else {
            content
        }
    }
}

/// Prevents `NSWindow.isMovableByWindowBackground` from hijacking row drag-to-reorder in the Connect window.
private struct NonMovableWindowRegion: NSViewRepresentable {
    final class View: NSView {
        override var mouseDownCanMoveWindow: Bool { false }
    }
    func makeNSView(context: Context) -> View { View() }
    func updateNSView(_ nsView: View, context: Context) {}
}

/// `NSItemProvider` that notifies the main queue on deallocation so cancelled/outside drops
/// always clear drag state and restore `NSPopover.behavior = .transient`.
private final class ReorderItemProvider: NSItemProvider {
    private let onEnd: () -> Void
    init(onEnd: @escaping () -> Void) {
        self.onEnd = onEnd
        super.init()
    }
    deinit {
        let cleanup = onEnd
        DispatchQueue.main.async(execute: cleanup)
    }
}

/// Live drag-to-reorder delegate for rows in "Your computers".
private struct ComputerDropDelegate: DropDelegate {
    let target: String
    let dragType: UTType
    @Binding var draggingOrigin: String?
    let discovery: Discovery
    let onDropFinished: () -> Void

    func validateDrop(info: DropInfo) -> Bool {
        draggingOrigin != nil && info.hasItemsConforming(to: [dragType])
    }

    func dropEntered(info: DropInfo) {
        guard info.hasItemsConforming(to: [dragType]),
              let dragged = draggingOrigin,
              dragged != target else { return }
        withAnimation(.snappy(duration: 0.18)) {
            discovery.move(dragged, to: target)
        }
    }

    func dropUpdated(info: DropInfo) -> DropProposal? {
        DropProposal(operation: validateDrop(info: info) ? .move : .cancel)
    }

    func performDrop(info: DropInfo) -> Bool {
        let ok = validateDrop(info: info)
        onDropFinished()
        return ok
    }
}

/// A name and an emoji for a computer in the list, kept on this Mac only.
private struct RenameComputer: View {
    let origin: String
    let original: String
    let close: () -> Void
    @ObservedObject private var settings = Settings.shared
    @State private var name = ""
    @State private var emoji = ""
    @FocusState private var focus: Field?

    private enum Field { case name, emoji }
    private static let picks = ["💻", "🖥️", "🐧", "🏠", "🏢", "🧪", "🎮", "🚀", "🌙", "🔥"]

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            HStack(spacing: 8) {
                TextField("", text: $emoji, prompt: Text(Image(systemName: "face.smiling")))
                    .font(.system(size: 18)).multilineTextAlignment(.center).frame(width: 40)
                    .focused($focus, equals: .emoji).help("Any emoji: type or paste one, or press fn E")
                TextField("", text: $name, prompt: Text(original))
                    .textFieldStyle(.roundedBorder).focused($focus, equals: .name).onSubmit(save)
            }
            HStack(spacing: 2) {
                ForEach(Self.picks, id: \.self) { e in
                    Button { emoji = e } label: {
                        Text(e).font(.system(size: 16)).frame(width: 24, height: 24)
                            .background(RoundedRectangle(cornerRadius: 5).fill(Color.accentColor.opacity(emoji == e ? 0.25 : 0)))
                    }
                    .buttonStyle(.plain)
                }
                Button {
                    focus = .emoji
                    NSApp.orderFrontCharacterPalette(nil)
                } label: { Image(systemName: "ellipsis").frame(width: 24, height: 24) }
                .buttonStyle(.plain).help("All emoji")
            }
            Text("Only on this Mac. The Linux computer keeps its own name.")
                .font(.system(size: 11)).foregroundStyle(.secondary)
            HStack {
                Button("Reset") {
                    settings.label(origin, name: nil, emoji: nil)
                    close()
                }
                .disabled(settings.names[origin] == nil && settings.emoji[origin] == nil)
                .help("Back to “\(original)”, without an emoji")
                Spacer()
                Button("Cancel", role: .cancel, action: close).keyboardShortcut(.cancelAction)
                Button("Save", action: save).keyboardShortcut(.defaultAction)
            }
        }
        .padding(14)
        .frame(width: 330)
        .onAppear {
            name = settings.names[origin] ?? original
            emoji = settings.emoji[origin] ?? ""
            focus = .name
        }
        .onChange(of: emoji) { _, typed in
            let e = ComputerLabel.emoji(typed) ?? ""
            if e != typed { emoji = e }                  // one emoji; a new one replaces it
        }
    }

    private func save() {
        let n = ComputerLabel.name(name)
        settings.label(origin, name: n == original ? nil : n, emoji: ComputerLabel.emoji(emoji))
        close()
    }
}

final class ConnectWindowController: NSWindowController, NSWindowDelegate {
    let model = ConnectModel()
    let discovery = Discovery()
    var onWindowClose: (() -> Void)?
    private var bag = Set<AnyCancellable>()
    private var watching = false
    private var discovering = false
    private var closing = false

    init() {
        let host = NSHostingController(rootView: ConnectView(model: model, discovery: discovery))
        host.sizingOptions = [.preferredContentSize]
        let w = NSWindow(contentViewController: host)
        w.styleMask = [.titled, .closable, .miniaturizable]
        w.title = AppInfo.name
        w.titleVisibility = .hidden
        w.titlebarAppearsTransparent = true
        w.isMovableByWindowBackground = true
        w.isRestorable = false
        w.tabbingMode = .disallowed
        super.init(window: w)
        w.delegate = self
        w.center()
        discovery.$computers.receive(on: DispatchQueue.main).sink { [weak self] list in
            self?.model.syncSavedOrigins(list.map(\.origin))
        }.store(in: &bag)
    }

    override func showWindow(_ sender: Any?) {
        closing = false
        super.showWindow(sender)
    }

    func windowDidChangeOcclusionState(_ n: Notification) { updateActivity() }
    func windowDidBecomeKey(_ n: Notification) { updateActivity() }
    func windowDidResignKey(_ n: Notification) { updateActivity() }
    func windowDidBecomeMain(_ n: Notification) { updateActivity() }
    func windowDidResignMain(_ n: Notification) { updateActivity() }

    func windowWillClose(_ n: Notification) {
        closing = true
        if watching {
            watching = false
            Tailnet.shared.unwatch()
        }
        if discovering {
            discovering = false
            discovery.stop()
        }
        onWindowClose?()
    }

    private func updateActivity() {
        let visible = !closing && (window?.isVisible ?? false) && (window?.occlusionState.contains(.visible) ?? false)
        let focused = visible && ((window?.isKeyWindow ?? false) || (window?.isMainWindow ?? false))
        if visible != watching {
            watching = visible
            if visible {
                if Settings.shared.network == .builtIn { Tailnet.shared.start() }
                Tailnet.shared.watch()
                model.refreshSavedKeys()
            } else {
                Tailnet.shared.unwatch()
            }
        }
        if focused != discovering {
            discovering = focused
            if focused { discovery.start() } else { discovery.stop() }
        }
    }

    required init?(coder: NSCoder) { fatalError("not used") }
}

