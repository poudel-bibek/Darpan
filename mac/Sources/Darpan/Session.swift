import AppKit
import Combine
import DarpanCore
import SwiftUI

protocol SessionOwner: AnyObject {
    func sessionDidConnect(_ session: Session)
    /// Not signed in yet, and the host says it's (re)starting: it keeps retrying on its own.
    func sessionWaitingForHost(_ session: Session)
    /// The session is over (window closed). `failure` nil: the user disconnected.
    func sessionDidEnd(_ session: Session, failure: Client.Failure?)
}

/// One connection to a remote computer: the client, its viewer window and everything in it.
/// The window appears once signed in; until then the connect window shows progress.
final class Session: NSObject {
    let address: HostAddress
    let window: NSWindow
    private(set) var client: Client!
    private(set) var wasConnected = false

    private weak var owner: SessionOwner?
    /// nil: leave the Keychain as it is (test runs with DARPAN_PASSWORD).
    private let remember: Bool?
    private let settings = Settings.shared
    /// This computer's own settings (Quality, Scaling, Sound, the keys…): other windows don't share them.
    private let computer: ComputerSettings
    private let content = ViewerContentView(frame: NSRect(x: 0, y: 0, width: 1280, height: 800))
    private var video: VideoView { content.video }
    private var keyboard: KeyboardCapture!
    private var clipboard: ClipboardSync!
    private let model = ViewerModel()
    private let player = AudioPlayer()
    private var popover: NSPopover?
    /// The first-connection tip pointing at the toolbar.
    private var tip: NSPopover?
    private var bag = Set<AnyCancellable>()
    private var observers: [NSObjectProtocol] = []
    private var ticker: Timer?
    private var tickerInterval: TimeInterval = 0
    private var ticks = 0
    private var ended = false
    private var sized = false
    /// With several computers open, only the one in front plays its sound.
    var playsSound = true { didSet { if playsSound != oldValue { applySound(computer.prefs.sound) } } }
    /// The window follows the picture's size (the host may switch to this Mac's last resolution just
    /// after `ok`) until it's resized by hand or a resolution is chosen here; then it's yours.
    private var followPicture = true
    private var sizedFor: DisplayMode?
    /// Full-screen transitions and programmatic sizing resize the window too; only user resizes count.
    private var fullScreenMoving = false
    private var resizingByHand = false
    private var isSizingProgrammatically = false
    /// The last `res.fit` sent: never sent twice (a failed one isn't retried in a loop, and another viewer's
    /// choice isn't fought), only a new size, a new scale, "This window" again or a new host session asks
    /// again. And the request waiting for the window to settle (each size is a mode switch on the Linux side).
    private var fitAsked: Fit?
    private var fitWork: DispatchWorkItem?
    private var pausedForInactivity = false
    private var wasOccluded = false
    private var inactivePauseWork: DispatchWorkItem?
    private var uploadToasts: [String: ToastStack.Toast] = [:]
    private let proxy: SOCKSProxy?
    private var caps: [String] = []
    private var files: FilesWindowController?
    /// The computer's own name: from its address, then from the host itself.
    private var ownName: String
    private let logStats = ProcessInfo.processInfo.environment["DARPAN_LOG_STATS"] != nil

    init(address: HostAddress, proxy: SOCKSProxy?, remember: Bool?, owner: SessionOwner) {
        self.address = address
        self.remember = remember
        self.owner = owner
        self.proxy = proxy
        computer = Settings.shared.computer(address.origin)
        ownName = address.shortName
        window = NSWindow(contentRect: content.frame, styleMask: [.titled, .closable, .miniaturizable, .resizable],
                          backing: .buffered, defer: true)
        super.init()
        let diag: ((String) -> Void)? = logStats ? { line in
            FileHandle.standardError.write(Data((String(format: "[stats %.3f] ", Clock.nowMs() / 1000) + line + "\n").utf8))
        } : nil
        client = Client(address: address, sink: video, proxy: proxy, diag: diag)
        client.delegate = self
        keyboard = KeyboardCapture(video: video)
        clipboard = ClipboardSync { [weak self] text in self?.client.send(Msg.clip(text)) }
        setUpWindow()
        wire()
    }

    func start(password: String?, saved: SavedKey?) {
        client.setVideoActive(true)          // the window appears with the sign-in: ask for video right away
        client.connect(password: password, saved: saved)
    }

    /// User-initiated: disconnect and close the window now (the client says goodbye on its own queue).
    func end() {
        guard !ended else { return }
        releaseInput()
        client.disconnect()
        finish(nil)
    }

    var isConnected: Bool { client.state == .connected }

    #if DEBUG
    var debugContent: ViewerContentView { content }
    var debugModel: ViewerModel { model }
    var debugComputer: ComputerSettings { computer }
    var debugFiles: FilesModel? { files?.model }
    func debugToolbar(_ item: ToolbarView.Item) {
        content.toolbar.expand()
        if let b = content.toolbar.button(item) { toolbarAction(item, b) }
    }
    #endif

    // MARK: - setup

    private func setUpWindow() {
        window.title = settings.title(address.origin, original: ownName)
        window.contentView = content
        window.appearance = NSAppearance(named: .darkAqua)
        window.backgroundColor = .black
        window.collectionBehavior = [.fullScreenPrimary]
        window.isReleasedWhenClosed = false
        window.tabbingMode = .disallowed
        window.isRestorable = false
        window.minSize = NSSize(width: 480, height: 300)
        window.initialFirstResponder = video
        window.delegate = self
    }

    private func wire() {
        video.delegate = self
        video.dropHighlight = { [weak self] on in self?.content.drop.isHidden = !on }
        content.inactiveOverlay.onResume = { [weak self] in self?.activateAndResumeFromInactivity() }
        keyboard.send = { [weak self] m in self?.client.send(m) }
        keyboard.sendText = { [weak self] s in self?.type(s) }
        keyboard.beforePaste = { [weak self] in
            guard let self else { return true }
            guard self.clipboard.beforePaste() else {
                self.content.toasts.show("The clipboard is too large to paste on the remote computer (1 MB at most).", error: true)
                return false
            }
            return true
        }

        let bar = content.toolbar
        bar.onAction = { [weak self] item, button in self?.toolbarAction(item, button) }
        bar.onMove = { [weak self] p in
            self?.content.toolbarPosition = p
            self?.closeToolbarTip()                          // dragging it is the lesson
        }
        bar.onMoveEnded = { [weak self] in
            guard let self else { return }
            self.settings.toolbarX = Double(self.content.toolbarPosition.x)
            self.settings.toolbarY = Double(self.content.toolbarPosition.y)
        }
        content.toolbarPosition = CGPoint(x: settings.toolbarX, y: settings.toolbarY)

        model.setResolution = { [weak self] mode in
            guard let self else { return }
            self.client.send(mode.map { Msg.res(w: $0.w, h: $0.h) } ?? Msg.resNative)
            self.followPicture = false                  // a resolution chosen here scales into this window
            self.settings.setFits(self.address.origin, false)   // and this computer's desktop stops following the window
            self.fitAsked = nil
            self.content.toasts.show("Changing resolution…", ttl: 1.5)
        }
        model.fitThisWindow = { [weak self] in
            guard let self else { return }
            self.settings.setFits(self.address.origin, true)
            self.fitAsked = nil
            self.requestFit()
        }
        model.setMonitor = { [weak self] name in
            guard let self else { return }
            self.client.send(Msg.monitor(name))
            self.followPicture = false
            self.fitAsked = nil
        }
        model.setFitScale = { [weak self] scale in               // a new size for this computer: at once
            guard let self else { return }
            let backing = self.window.backingScaleFactor
            DispatchQueue.main.async { [weak self] in
                guard let self, !self.ended else { return }
                self.settings.setFitScale(self.address.origin, scale, backingScale: backing)
                self.requestFit()
            }
        }
        model.sendCombo = { [weak self] codes in self?.keyboard.combo(codes) }
        model.setRemoteClipboard = { [weak self] text in
            self?.clipboard.setRemote(text)
            self?.content.toasts.show("Remote clipboard set")
        }

        // Apply initial per-computer settings synchronously before `start()`, then handle
        // subsequent edits on the next main run-loop turn (outside SwiftUI view updates).
        let initial = computer.prefs
        applyScaleMode(initial.scale)
        client.setVideo(fps: initial.fps, bitrate: initial.quality, fullGPU: initial.fullGPU)
        keyboard.translator.command = initial.command
        video.wheel.speed = initial.scrollSpeed
        video.wheel.invert = initial.invertScroll
        content.toolbar.soundOn = initial.sound
        applySound(initial.sound)
        content.stats.isHidden = !initial.showStats
        content.toolbar.statsOn = initial.showStats
        if initial.showStats { _ = client.takeStats() }
        updateTicker()

        let prefs = computer.$prefs
        prefs.map(\.scale).removeDuplicates().dropFirst().receive(on: DispatchQueue.main)
            .sink { [weak self] in self?.applyScaleMode($0) }.store(in: &bag)
        settings.$names.combineLatest(settings.$emoji).dropFirst().receive(on: DispatchQueue.main).sink { [weak self] _ in
            if let self { self.window.title = self.settings.title(self.address.origin, original: self.ownName) }
        }.store(in: &bag)
        prefs.map { ($0.fps, $0.quality, $0.fullGPU) }.removeDuplicates(by: ==).dropFirst().receive(on: DispatchQueue.main)
            .sink { [weak self] fps, kbps, full in self?.client.setVideo(fps: fps, bitrate: kbps, fullGPU: full) }.store(in: &bag)
        prefs.map(\.command).removeDuplicates().dropFirst().receive(on: DispatchQueue.main)
            .sink { [weak self] in self?.keyboard.translator.command = $0 }.store(in: &bag)
        prefs.map { ($0.scrollSpeed, $0.invertScroll) }.removeDuplicates(by: ==).dropFirst().receive(on: DispatchQueue.main)
            .sink { [weak self] speed, invert in
                self?.video.wheel.speed = speed
                self?.video.wheel.invert = invert
            }.store(in: &bag)
        prefs.map(\.sound).removeDuplicates().dropFirst().receive(on: DispatchQueue.main).sink { [weak self] on in
            guard let self else { return }
            self.content.toolbar.soundOn = on
            self.applySound(on)
        }.store(in: &bag)
        prefs.map(\.showStats).removeDuplicates().dropFirst().receive(on: DispatchQueue.main).sink { [weak self] on in
            guard let self else { return }
            self.content.stats.isHidden = !on
            self.content.toolbar.statsOn = on
            if on { _ = self.client.takeStats() }        // start a fresh interval
            self.updateTicker()
        }.store(in: &bag)
        prefs.map(\.captureSystemKeys).removeDuplicates().dropFirst().receive(on: DispatchQueue.main).sink { [weak self] on in
            if on && !KeyboardCapture.accessibilityTrusted { KeyboardCapture.requestAccessibility() }
            self?.updateTap()
        }.store(in: &bag)
        settings.$pauseWhenInactive.removeDuplicates().dropFirst().receive(on: DispatchQueue.main).sink { [weak self] on in
            guard let self else { return }
            if on { self.scheduleInactivePauseIfNeeded() } else { self.resumeFromInactivity() }
        }.store(in: &bag)

        let nc = NotificationCenter.default
        observers.append(nc.addObserver(forName: NSApplication.didBecomeActiveNotification, object: nil, queue: .main) {
            [weak self] _ in
            guard let self, self.isConnected, self.window.isKeyWindow else { return }
            self.resumeFromInactivity()
            self.clipboard.poll()                        // something may have been copied in another app
            self.model.accessibilityTrusted = KeyboardCapture.accessibilityTrusted
            self.updateTap()
        })
        observers.append(nc.addObserver(forName: NSApplication.didResignActiveNotification, object: nil, queue: .main) {
            [weak self] _ in
            self?.releaseInput()
            self?.scheduleInactivePauseIfNeeded()
        })
        observers.append(nc.addObserver(forName: NSWindow.didBecomeKeyNotification, object: window, queue: .main) {
            [weak self] _ in
            guard let self, self.isConnected else { return }
            self.clipboard.poll()                        // what was copied meanwhile (in another app, or from another computer)
        })
    }

    // MARK: - window

    private func showWindow() {
        if !sized { sizeWindow(for: nil) }
        if NSApp.activationPolicy() != .regular { NSApp.setActivationPolicy(.regular) }
        window.makeKeyAndOrderFront(nil)
        window.makeFirstResponder(video)
        NSApp.activate(ignoringOtherApps: true)
        let shown = UserDefaults.standard.integer(forKey: "shortcutHintShown")
        if shown < 3 {
            UserDefaults.standard.set(shown + 1, forKey: "shortcutHintShown")
            content.toasts.show("⌘ shortcuts go to the remote computer. ⌃⌥⌘D disconnects, ⌃⌥⌘⎋ releases the keyboard.", ttl: 7)
        }
    }

    /// Sound from this computer: when it's on, and this session is the one in front.
    private func applySound(_ setting: Bool) {
        let on = setting && playsSound
        client.setAudio(on, sink: player)
        if !on { player.stop() }
    }

    /// One remote pixel per device pixel if that fits on screen, otherwise as large as fits.
    private func sizeWindow(for mode: DisplayMode?) {
        guard let screen = window.screen ?? NSScreen.main else { return }
        sized = true
        let scale = screen.backingScaleFactor
        let area = screen.visibleFrame
        let chrome = window.frameRect(forContentRect: .zero).size
        let m = mode ?? DisplayMode(Int(area.width * scale * 0.8), Int(area.height * scale * 0.8))
        var w = CGFloat(m.w) / scale, h = CGFloat(m.h) / scale
        let k = min(1, (area.width * 0.94 - chrome.width) / w, (area.height * 0.94 - chrome.height) / h)
        w = (w * k).rounded()
        h = (h * k).rounded()
        let size = NSSize(width: max(window.minSize.width, w), height: max(window.minSize.height, h))
        sizedFor = mode
        isSizingProgrammatically = true
        defer { isSizingProgrammatically = false }
        guard window.isVisible else {
            window.setContentSize(size)
            window.center()
            // Another computer's window right there: this one a step down and to the right.
            while NSApp.windows.contains(where: { $0 !== window && $0.isVisible && $0.frame.origin == window.frame.origin }) {
                window.setFrameOrigin(NSPoint(x: window.frame.minX + 28, y: window.frame.minY - 28))
            }
            return
        }
        // Already on screen: the new size around the same centre, kept on the screen.
        let old = window.frame
        var f = window.frameRect(forContentRect: NSRect(origin: .zero, size: size))
        f.origin.x = min(max(old.midX - f.width / 2, area.minX), area.maxX - f.width)
        f.origin.y = min(max(old.midY - f.height / 2, area.minY), area.maxY - f.height)
        window.setFrame(f, display: true, animate: true)
    }

    /// The window takes the picture's size, while it follows it (not in full screen: then on the way out).
    private func followPictureNow() {
        let s = video.streamSize
        // (Not to a fit, and not while window-fit is active on a host that supports it: the picture
        // follows the window then, never the other way around.)
        let canFit = !(model.modes?.fitScales.isEmpty ?? true)
        guard Fit.shouldFollowPicture(followPicture: followPicture, fitsWindow: settings.fits(address.origin),
                                      canFit: canFit, fitted: model.modes?.fitted != nil),
              s.width > 0, !window.styleMask.contains(.fullScreen) else { return }
        let picture = DisplayMode(Int(s.width), Int(s.height))
        if picture != sizedFor { sizeWindow(for: picture) }
    }

    /// A fitted desktop is drawn to fill the window: one pixel per pixel when it's the window's size, and
    /// scaled up when the host had to make it smaller (over 4096 a side), never small with borders.
    private func applyScaleMode(_ chosen: ScaleMode) {
        video.scaleMode = model.modes?.fitted != nil ? .fit : chosen
    }

    private func requestFitSoon(after delay: TimeInterval = 1) {
        fitWork?.cancel()
        fitWork = nil
        guard window.occlusionState.contains(.visible) else { return }
        let w = DispatchWorkItem { [weak self] in self?.requestFit() }
        fitWork = w
        DispatchQueue.main.asyncAfter(deadline: .now() + delay, execute: w)
    }

    /// Asks the host for a desktop exactly this window's size (device pixels) when it can make one and
    /// that's chosen here, unless it's what's in effect or already asked for.
    private func requestFit() {
        fitWork?.cancel()
        fitWork = nil
        guard settings.fits(address.origin), isConnected, window.occlusionState.contains(.visible),
              !pausedForInactivity,
              let m = model.modes, !m.fitScales.isEmpty,
              !window.inLiveResize, !fullScreenMoving, !isSizingProgrammatically
        else { return }
        // Don't switch Linux modes mid-titlebar-drag across monitors; wait until the drag ends.
        if NSEvent.pressedMouseButtons != 0 {
            requestFitSoon(after: 0.4)
            return
        }
        let backing = window.backingScaleFactor
        guard let scale = Fit.scale(chosen: settings.fitScale(address.origin, backingScale: backing),
                                    backingScale: backing, offered: m.fitScales)
        else { return }
        if model.fitScale != scale { model.fitScale = scale }
        guard let want = Fit.request(pixels: video.pixelSize, scale: scale) else { return }
        if want.isAnswered(by: m.fitted) {
            followPicture = false
            fitAsked = want
            return
        }
        guard want != fitAsked else { return }
        fitAsked = want
        followPicture = false                          // from now on the picture follows the window
        client.send(Msg.resFit(want))
    }

    private var isViewerFocused: Bool {
        window.isKeyWindow || popover?.isShown == true || tip?.isShown == true || window.attachedSheet != nil
    }

    private func cancelInactivePauseTimer() {
        inactivePauseWork?.cancel()
        inactivePauseWork = nil
    }

    private func updateVideoActive() {
        let visible = window.occlusionState.contains(.visible)
        let active = InactivePausePolicy.isVideoActive(visible: visible, pausedForInactivity: pausedForInactivity)
        client.setVideoActive(active)
        let showOverlay = InactivePausePolicy.shouldShowOverlay(connected: isConnected, visible: visible,
                                                                pausedForInactivity: pausedForInactivity)
        content.inactiveOverlay.isHidden = !showOverlay
    }

    private func scheduleInactivePauseIfNeeded() {
        guard !ended, !pausedForInactivity, inactivePauseWork == nil else { return }
        let visible = window.occlusionState.contains(.visible)
        guard InactivePausePolicy.shouldSchedulePause(enabled: settings.pauseWhenInactive,
                                                      connected: isConnected,
                                                      visible: visible,
                                                      isKey: isViewerFocused) else { return }
        let w = DispatchWorkItem { [weak self] in
            guard let self, !self.ended else { return }
            self.inactivePauseWork = nil
            let vis = self.window.occlusionState.contains(.visible)
            guard InactivePausePolicy.shouldPauseAfterDelay(enabled: self.settings.pauseWhenInactive,
                                                            connected: self.isConnected,
                                                            visible: vis,
                                                            isKey: self.isViewerFocused) else { return }
            self.pausedForInactivity = true
            self.fitWork?.cancel()
            self.fitWork = nil
            self.updateVideoActive()
            self.updateTicker()
        }
        inactivePauseWork = w
        DispatchQueue.main.asyncAfter(deadline: .now() + InactivePausePolicy.delaySeconds, execute: w)
    }

    private func resumeFromInactivity() {
        cancelInactivePauseTimer()
        guard pausedForInactivity else { return }
        pausedForInactivity = false
        if InactivePausePolicy.shouldRequestFitImmediatelyOnVisible(
            fitsWindow: settings.fits(address.origin),
            hasFitScales: !(model.modes?.fitScales.isEmpty ?? true),
            isConnected: isConnected),
           window.occlusionState.contains(.visible) {
            requestFit()
        }
        updateVideoActive()
        updateTicker()
    }

    private func activateAndResumeFromInactivity() {
        NSApp.activate(ignoringOtherApps: true)
        window.makeKeyAndOrderFront(nil)
        window.makeFirstResponder(video)
        resumeFromInactivity()
    }

    /// Everything the host believes is pressed is released there too.
    private func releaseInput() {
        let keys = keyboard.reset()
        let buttons = video.releaseButtons()
        if keys || buttons { client.send(Msg.rel) }
    }

    private func finish(_ failure: Client.Failure?, closeWindow: Bool = true) {
        guard !ended else { return }
        ended = true
        fitWork?.cancel()
        fitWork = nil
        cancelInactivePauseTimer()
        pausedForInactivity = false
        content.inactiveOverlay.isHidden = true
        ticker?.invalidate()
        ticker = nil
        tickerInterval = 0
        keyboard.invalidate()
        bag.removeAll()
        for o in observers { NotificationCenter.default.removeObserver(o) }
        observers.removeAll()
        popover?.close()
        tip?.close()
        tip = nil
        files?.model.stop()
        files?.close()
        client.setAudio(false, sink: nil)
        player.stop()
        video.clear()
        window.delegate = nil
        if closeWindow { window.close() }
        owner?.sessionDidEnd(self, failure: failure)
    }

    /// Stats, the quality dot and the clipboard poll: twice a second while stats are shown (or logged),
    /// once a second otherwise, and only while connected and the window is visible.
    private func updateTicker() {
        let want = !ended && isConnected && window.occlusionState.contains(.visible) && (!pausedForInactivity || logStats)
        guard want else {
            ticker?.invalidate()
            ticker = nil
            tickerInterval = 0
            return
        }
        let interval: TimeInterval = (computer.prefs.showStats || logStats) ? 0.5 : 1.0
        guard ticker == nil || tickerInterval != interval else { return }
        ticker?.invalidate()
        tickerInterval = interval
        let t = Timer(timeInterval: interval, repeats: true) { [weak self] _ in self?.tick() }
        t.tolerance = interval * 0.2
        RunLoop.main.add(t, forMode: .common)
        ticker = t
    }

    private func tick() {
        ticks += 1
        content.toolbar.quality = Quality(ms: client.quality)
        let target = client.targetKbps.map { ($0 / 100).rounded() * 100 }
        if model.targetKbps != target { model.targetKbps = target }
        if NSApp.isActive && window.isKeyWindow { clipboard.poll() }   // the Mac's clipboard goes to the computer in front
        guard computer.prefs.showStats || logStats else { return }
        let s = client.takeStats()
        let a = player.buffer.stats
        let audioLine: String? = player.buffer.idleMs < 2000
            ? String(format: "audio buffer %.0f ms (target %.0f)  underruns %d", a.depth * 1000, a.target * 1000, a.underruns)
            : nil
        if computer.prefs.showStats {
            var text = Self.statsText(s)
            if let audioLine { text += "\n" + audioLine }
            content.stats.text = text
        }
        if logStats && ticks % 20 == 0, client.proxy != nil {
            Tailnet.shared.path(to: address.host) { p in
                FileHandle.standardError.write(Data("tailnet path: \(p ?? "unknown")\n".utf8))
            }
        }
        if logStats && ticks % 4 == 0 {
            let line = String(format: "[stats %.3f] ", Clock.nowMs() / 1000) + s.logLine(audio: audioLine) + "\n"
            FileHandle.standardError.write(Data(line.utf8))
        }
    }

    private static func statsText(_ s: Client.Stats) -> String {
        func f(_ v: Double?, _ spec: String) -> String { v.map { String(format: spec, $0) } ?? "–" }
        var lines: [String] = []
        if let st = s.stream {
            lines.append("\(st.width)×\(st.height)  \(st.encoder)\(st.chroma == 444 ? " 4:4:4" : "")  \(Int(s.fps.rounded())) fps")
        }
        lines.append(String(format: "video %.2f Mbit/s", s.mbps) + (s.host.map { String(format: "  target %.1f Mbit/s", $0.targetKbps / 1000) } ?? ""))
        lines.append("rtt \(f(s.rtt, "%.1f")) ms  capture→display \(f(s.latency, "%.1f")) ms")
        lines.append(String(format: "decode %.2f ms", s.decodeMs) + (s.hardwareDecoder ? " (hardware)" : "")
                     + (s.host.map { String(format: "  host %.1f+%.1f ms", $0.captureMs, $0.encodeMs) } ?? ""))
        return lines.joined(separator: "\n")
    }

    private func updateTap() {
        let want = !ended && computer.prefs.captureSystemKeys && keyboard.captureAll && isConnected && window.isKeyWindow
        if want { keyboard.startTap() } else { keyboard.stopTap() }
    }

    // MARK: - toolbar

    private func toolbarAction(_ item: ToolbarView.Item, _ button: NSButton) {
        switch item {
        case .fullScreen:
            window.toggleFullScreen(nil)
        case .display:
            client.send(Msg.modes)
            model.windowPixels = video.pixelSize
            let backing = window.backingScaleFactor
            if let offered = model.modes?.fitScales,
               let scale = Fit.scale(chosen: settings.fitScale(address.origin, backingScale: backing),
                                     backingScale: backing, offered: offered),
               model.fitScale != scale {
                model.fitScale = scale
            }
            togglePanel(item, button, DisplayPanel(model: model, computer: computer))
        case .keys:
            model.accessibilityTrusted = KeyboardCapture.accessibilityTrusted
            togglePanel(item, button, KeysPanel(model: model, computer: computer))
        case .upload:
            openFiles()
        case .sound:
            computer.prefs.sound.toggle()
        case .stats:
            computer.prefs.showStats.toggle()
        case .disconnect:
            end()
        }
    }

    /// Once, on the first connection, when the desktop has appeared: what the toolbar is and that it
    /// moves. Held open (and the bar with it) until "Got it" or a drag; it never closes by itself.
    private func showToolbarTipOnce() {
        guard !settings.toolbarTipSeen, tip == nil else { return }
        DispatchQueue.main.asyncAfter(deadline: .now() + 1.5) { [weak self] in
            guard let self, !self.ended, self.tip == nil, !self.settings.toolbarTipSeen else { return }
            // Minimised, or the connection blinked: try again a little later.
            guard self.isConnected, self.window.isVisible, !self.window.isMiniaturized else { return self.showToolbarTipOnce() }
            let bar = self.content.toolbar
            bar.pinned = true
            self.content.gripHint.isHidden = false
            self.content.layoutSubtreeIfNeeded()
            let p = NSPopover()
            p.behavior = .applicationDefined
            p.appearance = NSAppearance(named: .darkAqua)
            let host = NSHostingController(rootView: ToolbarTip { [weak self] in self?.closeToolbarTip() })
            p.contentViewController = host
            p.contentSize = host.view.fittingSize          // sized before it's placed, so it sits right under the bar
            self.tip = p
            // Anchored to where the open bar is now (the content view is flipped: maxY is below).
            p.show(relativeTo: bar.frame, of: self.content, preferredEdge: .maxY)
        }
    }

    private func closeToolbarTip() {
        guard let t = tip else { return }
        tip = nil
        t.close()
        content.gripHint.isHidden = true
        content.toolbar.pinned = false
        settings.toolbarTipSeen = true
        if !window.isKeyWindow { scheduleInactivePauseIfNeeded() }
    }

    private func togglePanel<V: View>(_ item: ToolbarView.Item, _ button: NSButton, _ view: V) {
        if let p = popover {
            let same = content.toolbar.openPanel == item
            popover = nil
            content.toolbar.openPanel = nil
            p.close()
            if same { return }
        }
        let p = NSPopover()
        p.behavior = .transient
        p.appearance = NSAppearance(named: .darkAqua)
        p.contentViewController = NSHostingController(rootView: view)
        p.delegate = self
        popover = p
        cancelInactivePauseTimer()
        content.toolbar.openPanel = item
        p.show(relativeTo: button.bounds, of: button, preferredEdge: button.isFlipped ? .maxY : .minY)
    }

    private func type(_ text: String) {
        // The host types at most 4096 characters per message.
        var chunk = String.UnicodeScalarView()
        var n = 0                                        // UnicodeScalarView.count is O(n)
        for u in text.unicodeScalars {
            chunk.append(u)
            n += 1
            if n >= Msg.maxTypedText {
                client.send(Msg.txt(String(chunk)))
                chunk = String.UnicodeScalarView()
                n = 0
            }
        }
        if !chunk.isEmpty { client.send(Msg.txt(String(chunk))) }
    }

    private func send(files urls: [URL]) {
        guard isConnected, !urls.isEmpty else { return }
        client.upload(urls)
    }

    private func uploadEvent(_ u: Client.Upload) {
        let toasts = content.toasts
        switch u {
        case .progress(let name, let fraction):
            let text = "Sending \(name)… \(Int(fraction * 100))%"
            if let t = uploadToasts[name] { toasts.update(t, text: text) } else { uploadToasts[name] = toasts.show(text, ttl: nil) }
        case .done(let name, let path):
            if let t = uploadToasts.removeValue(forKey: name) { toasts.remove(t) }
            toasts.show("Saved to " + RemotePath.shortenHome(path))
        case .failed(let name, let reason):
            if let t = uploadToasts.removeValue(forKey: name) { toasts.remove(t) }
            toasts.show("Couldn’t send \(name): \(reason)", error: true, ttl: 6)
        }
    }

    // MARK: - menu actions (the viewer window's delegate is in the responder chain)

    @objc func disconnect(_ sender: Any?) { end() }
    @objc func setFitScale(_ sender: Any?) { computer.prefs.scale = .fit }
    @objc func setActualScale(_ sender: Any?) { computer.prefs.scale = .actual }
    @objc func toggleStats(_ sender: Any?) { computer.prefs.showStats.toggle() }
    @objc func toggleSound(_ sender: Any?) { computer.prefs.sound.toggle() }
    @objc func toggleSystemShortcuts(_ sender: Any?) { computer.prefs.captureSystemKeys.toggle() }
    @objc func chooseQuality(_ sender: NSMenuItem) { computer.prefs.quality = sender.tag }
    @objc func chooseFrameRate(_ sender: NSMenuItem) { computer.prefs.fps = sender.tag }
    @objc func chooseCommandKey(_ sender: NSMenuItem) { computer.prefs.command = sender.tag == 0 ? .ctrl : .super }

    @objc func toggleKeyboardCapture(_ sender: Any?) {
        releaseInput()
        keyboard.captureAll.toggle()
        updateTap()
        content.toasts.show(keyboard.captureAll ? "Keyboard captured: every key goes to the remote computer."
                                                : "Keyboard released: ⌘ shortcuts work on this Mac. ⌃⌥⌘⎋ captures it again.")
    }

    @objc func sendKeyCombo(_ sender: NSMenuItem) {
        if let codes = sender.representedObject as? [String] { keyboard.combo(codes) }
    }

    @objc func chooseResolution(_ sender: NSMenuItem) {
        if let r = sender.representedObject as? ViewerModel.Resolution { model.choose(r) }
    }

    @objc func sendClipboardToRemote(_ sender: Any?) {
        guard let s = clipboard.local, !s.isEmpty else { return }
        model.setRemoteClipboard(s)
    }

    @objc func typeClipboard(_ sender: Any?) {
        if let s = clipboard.local, !s.isEmpty { type(s) }
    }

    @objc func copyRemoteClipboard(_ sender: Any?) {
        guard !clipboard.remote.isEmpty else { return }
        let pb = NSPasteboard.general
        pb.clearContents()
        pb.setString(clipboard.remote, forType: .string)
        clipboard.poll()                                 // our own write: don't send it back
        content.toasts.show("Copied")
    }

    /// The Files window, when the host has the file API (§7.1); otherwise the plain upload.
    private func openFiles() {
        guard isConnected else { return }
        guard caps.contains("fs") else { return sendFiles() }
        if files == nil { files = FilesWindowController(title: "Files — \(window.title)") }
        files?.showWindow(nil)
        client.requestFiles()
    }

    private func filesReady(_ access: FilesAccess) {
        guard let files, let origin = URL(string: address.origin) else { return }
        files.model.attach(access, origin: origin, proxy: proxy)
    }

    @objc func showFiles(_ sender: Any?) { openFiles() }

    private func sendFiles() {
        guard isConnected, window.attachedSheet == nil else { return }
        let p = NSOpenPanel()
        p.allowsMultipleSelection = true
        p.canChooseDirectories = false
        p.prompt = "Send"
        p.message = "The files are on the remote computer’s desktop."
        p.beginSheetModal(for: window) { [weak self] r in
            if r == .OK { self?.send(files: p.urls) }
        }
    }

    /// Resolution submenu: filled when opened, from the latest `modes`.
    func fillResolutionMenu(_ menu: NSMenu) {
        menu.removeAllItems()
        model.windowPixels = video.pixelSize
        client.send(Msg.modes)
        let rows = model.resolutionRows
        if rows.isEmpty {
            menu.addItem(withTitle: "Not available", action: nil, keyEquivalent: "")
            return
        }
        for r in rows {
            let item = NSMenuItem(title: r.detail.isEmpty ? r.title : "\(r.title) (\(r.detail))",
                                  action: #selector(chooseResolution(_:)), keyEquivalent: "")
            item.representedObject = r.choice
            item.state = r.current ? .on : .off
            menu.addItem(item)
        }
    }
}

extension Session: NSMenuItemValidation {
    func validateMenuItem(_ item: NSMenuItem) -> Bool {
        let live = isConnected
        switch item.action {
        case #selector(setFitScale(_:)): item.state = computer.prefs.scale == .fit ? .on : .off
        case #selector(setActualScale(_:)): item.state = computer.prefs.scale == .actual ? .on : .off
        case #selector(toggleStats(_:)): item.state = computer.prefs.showStats ? .on : .off
        case #selector(toggleSound(_:)): item.state = computer.prefs.sound ? .on : .off
        case #selector(chooseQuality(_:)): item.state = computer.prefs.quality == item.tag ? .on : .off
        case #selector(chooseFrameRate(_:)): item.state = computer.prefs.fps == item.tag ? .on : .off
        case #selector(chooseCommandKey(_:)): item.state = (item.tag == 0) == (computer.prefs.command == .ctrl) ? .on : .off
        case #selector(toggleSystemShortcuts(_:)): item.state = computer.prefs.captureSystemKeys ? .on : .off
        case #selector(toggleKeyboardCapture(_:)):
            item.title = keyboard.captureAll ? "Release Keyboard" : "Capture Keyboard"
        case #selector(sendKeyCombo(_:)), #selector(chooseResolution(_:)), #selector(typeClipboard(_:)),
             #selector(sendClipboardToRemote(_:)), #selector(showFiles(_:)):
            return live
        case #selector(copyRemoteClipboard(_:)): return !clipboard.remote.isEmpty
        default: break
        }
        return true
    }
}

extension Session: ClientDelegate {
    func clientStateChanged(_ c: Client) {
        switch c.state {
        case .idle:
            finish(nil)
        case .connecting:
            break
        case .connected:
            if wasConnected {
                // Back after an outage: keys pressed meanwhile never reached this new host session.
                _ = keyboard.reset()
                _ = video.releaseButtons()
            }
            content.overlay.hide()
            if !wasConnected {
                wasConnected = true
                // Remember unticked: forget a sign-in saved earlier, even if it was just used.
                if remember == false { Keychain.delete(address.origin) }
                showWindow()
                owner?.sessionDidConnect(self)
                showToolbarTipOnce()
            } else {
                updateVideoActive()
                if !isViewerFocused { scheduleInactivePauseIfNeeded() }
            }
            updateTicker()
            updateTap()
        case .reconnecting(let restarting):
            guard wasConnected else {
                if restarting { owner?.sessionWaitingForHost(self) }
                return
            }
            cancelInactivePauseTimer()
            pausedForInactivity = false
            content.inactiveOverlay.isHidden = true
            _ = keyboard.reset()                         // that host session is gone, and with it what it held
            _ = video.releaseButtons()
            content.overlay.show(restarting ? "Remote computer restarting…" : "Reconnecting…")
            updateTicker()
            updateTap()
        case .failed(let f):
            finish(f)
        }
    }

    func client(_ c: Client, received e: Client.Event) {
        switch e {
        case .welcome(let w):
            ownName = w.hostName ?? address.shortName
            window.title = settings.title(address.origin, original: ownName)
            caps = w.caps
            model.hostEncoder = w.encoder
            if files != nil { client.requestFiles() }        // a new session: a new token
            if !wasConnected { sizeWindow(for: w.screen) }
            fitAsked = nil                                    // a new host session: ask again if need be
        case .stream(let s):
            video.streamSize = CGSize(width: s.width, height: s.height)
            model.stream = s
            if !s.encoder.isEmpty { model.hostEncoder = s.encoder }
            followPictureNow()
        case .screen:
            break                                         // a new stream follows
        case .cursor(let cur):
            video.setCursor(cur)
        case .clipboard(let text, let initial):
            clipboard.received(text, initial: initial)
        case .modes(let m):
            model.modes = m
            if m.fitted != nil { followPicture = false }
            applyScaleMode(computer.prefs.scale)
            requestFitSoon()
        case .notice(let text, let error):
            content.toasts.show(text, error: error, ttl: error ? 8 : 3.5)
            // Why More GPU or full colour went (or came back): the display panel shows it next to what's in effect.
            if text.localizedCaseInsensitiveContains("GPU") || text.localizedCaseInsensitiveContains("colour") { model.notice = text }
        case .upload(let u):
            uploadEvent(u)
        case .files(let access):
            filesReady(access)
        case .authenticated(let key):
            if remember == true { Keychain.save(key, for: address.origin) } else if remember == false { Keychain.delete(address.origin) }
        case .forgetKey:
            Keychain.delete(address.origin)
        }
    }
}

extension Session: VideoViewDelegate {
    func send(_ message: String?) { client.send(message) }
    func videoView(_ view: VideoView, rawKey event: NSEvent) { keyboard.keyDown(event) }
    func videoView(_ view: VideoView, typed text: String) { type(text) }
    func videoView(_ view: VideoView, dropped files: [URL]) { send(files: files) }
    func videoViewPointerDown(_ view: VideoView) {
        popover?.close()
        resumeFromInactivity()
    }
    var canAcceptFiles: Bool { isConnected }

    func videoViewMarkedTextChanged(_ view: VideoView) {
        content.composition.text = view.markedText
        content.composition.isHidden = view.markedText.isEmpty
        content.needsLayout = true
    }
}

extension Session: NSWindowDelegate {
    func windowDidChangeOcclusionState(_ n: Notification) {
        guard wasConnected else { return }
        let visible = window.occlusionState.contains(.visible)
        if !visible {
            wasOccluded = true
            cancelInactivePauseTimer()
            pausedForInactivity = false
            fitWork?.cancel()
            fitWork = nil
            releaseInput()
            updateVideoActive()
        } else {
            let returningFromOcclusion = wasOccluded
            wasOccluded = false
            if returningFromOcclusion {
                if InactivePausePolicy.shouldRequestFitImmediatelyOnVisible(
                    fitsWindow: settings.fits(address.origin),
                    hasFitScales: !(model.modes?.fitScales.isEmpty ?? true),
                    isConnected: isConnected) {
                    fitAsked = nil
                    requestFit()
                } else if settings.fits(address.origin) {
                    fitAsked = nil
                    requestFitSoon()
                }
            }
            updateVideoActive()
            if !isViewerFocused { scheduleInactivePauseIfNeeded() }
        }
        updateTicker()
    }

    func windowDidBecomeKey(_ n: Notification) {
        if window.firstResponder !== video { window.makeFirstResponder(video) }
        resumeFromInactivity()
        updateTap()
    }

    func windowDidResignKey(_ n: Notification) {
        releaseInput()
        updateTap()
        scheduleInactivePauseIfNeeded()
    }

    func windowWillClose(_ n: Notification) {
        guard !ended else { return }
        releaseInput()
        client.disconnect()
        finish(nil, closeWindow: false)
    }

    func windowWillStartLiveResize(_ n: Notification) {
        resizingByHand = !fullScreenMoving && !window.styleMask.contains(.fullScreen)
    }

    func windowDidEndLiveResize(_ n: Notification) {
        if resizingByHand {
            resizingByHand = false
            followPicture = false                        // sized by hand: it stays that way
        }
        requestFitSoon()
    }

    func windowDidResize(_ n: Notification) {
        guard !isSizingProgrammatically else { return }
        if InactivePausePolicy.shouldReleaseFollowPictureOnResize(
            sized: sized, isSizingProgrammatically: isSizingProgrammatically,
            fullScreenMoving: fullScreenMoving, isFullScreen: window.styleMask.contains(.fullScreen)) {
            followPicture = false
        }
        requestFitSoon()
    }

    func windowDidChangeBackingProperties(_ n: Notification) {
        guard !isSizingProgrammatically else { return }
        requestFitSoon()
    }

    func windowDidChangeScreen(_ n: Notification) {
        guard !isSizingProgrammatically else { return }
        requestFitSoon()
    }

    func windowWillEnterFullScreen(_ n: Notification) { fullScreenMoving = true }

    func windowDidEnterFullScreen(_ n: Notification) {
        fullScreenMoving = false
        content.toolbar.isFullScreen = true
        requestFitSoon()
    }

    func windowWillExitFullScreen(_ n: Notification) { fullScreenMoving = true }

    func windowDidExitFullScreen(_ n: Notification) {
        fullScreenMoving = false
        content.toolbar.isFullScreen = false
        if !settings.fits(address.origin) { followPictureNow() }
        requestFitSoon()
    }
}

extension Session: NSPopoverDelegate {
    func popoverDidClose(_ n: Notification) {
        guard let p = n.object as? NSPopover, p === popover else { return }
        popover = nil
        content.toolbar.openPanel = nil
        window.makeFirstResponder(video)
        if !window.isKeyWindow { scheduleInactivePauseIfNeeded() }
    }
}
