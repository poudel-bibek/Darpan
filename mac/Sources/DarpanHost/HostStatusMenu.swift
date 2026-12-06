import AppKit
import Combine
import DarpanCore
import Foundation

/// Shared menu-bar status item for both `Darpan Host.app` (always visible) and `Darpan.app`
/// (visible while "Share this Mac" is enabled). Builds its menu lazily in `menuNeedsUpdate(_:)`.
public final class HostStatusMenu: NSObject, NSMenuDelegate {
    private let host: HostController
    private let net: TailnetNode
    private let updater: AppUpdater
    private let displayName: String
    private let onOpenWindow: (() -> Void)?

    private var statusItem: NSStatusItem?
    private var menu = NSMenu()
    private var bag = Set<AnyCancellable>()

    public init(host: HostController = .shared,
                net: TailnetNode = .shared,
                updater: AppUpdater = .shared,
                displayName: String = "Darpan Host",
                onOpenWindow: (() -> Void)? = nil) {
        self.host = host
        self.net = net
        self.updater = updater
        self.displayName = displayName
        self.onOpenWindow = onOpenWindow
        super.init()
        menu.autoenablesItems = false
        menu.delegate = self

        Publishers.CombineLatest3(host.$isSharing, host.$sessions, host.$serveStatus)
            .receive(on: DispatchQueue.main)
            .sink { [weak self] _, _, _ in self?.updateButtonAppearance() }
            .store(in: &bag)
    }

    public func setVisible(_ visible: Bool) {
        if visible {
            if statusItem == nil {
                let item = NSStatusBar.system.statusItem(withLength: NSStatusItem.variableLength)
                item.menu = menu
                statusItem = item
            }
            updateButtonAppearance()
        } else if let item = statusItem {
            NSStatusBar.system.removeStatusItem(item)
            statusItem = nil
        }
    }

    public func popUpMenu() {
        statusItem?.button?.performClick(nil)
    }

    private func updateButtonAppearance() {
        guard let button = statusItem?.button else { return }
        let viewers = host.sessions.count
        let symbolName = host.isSharing ? (viewers > 0 ? "display.and.arrow.down" : "display") : "display"
        if let img = NSImage(systemSymbolName: symbolName, accessibilityDescription: displayName) {
            img.isTemplate = true
            button.image = img
        }
        button.title = viewers > 0 ? " \(viewers)" : ""
        button.toolTip = host.isSharing
            ? (viewers > 0 ? "\(displayName) — \(viewers) connected" : "\(displayName) — sharing ready")
            : "\(displayName) — paused"
    }

    // MARK: - NSMenuDelegate

    public func menuNeedsUpdate(_ menu: NSMenu) {
        if host.isSharing { net.refresh() }
        menu.removeAllItems()

        // Status header
        let statusLine: String
        if !host.isSharing {
            statusLine = "Sharing is off"
        } else if let err = host.lastError {
            statusLine = "Error: \(err)"
        } else if case .needsLogin = net.phase {
            statusLine = "Sign in to Tailscale to share"
        } else if host.serveStatus.state == "needs_https" {
            statusLine = "Enable HTTPS in Tailscale Admin"
        } else if host.serveStatus.isRunning {
            statusLine = host.sessions.isEmpty
                ? "Ready for connections"
                : "\(host.sessions.count) viewer\(host.sessions.count == 1 ? "" : "s") connected"
        } else {
            statusLine = "Connecting to Tailscale…"
        }
        let header = NSMenuItem(title: statusLine, action: nil, keyEquivalent: "")
        header.isEnabled = false
        menu.addItem(header)

        if let url = host.shareURL, host.isSharing {
            let addrItem = NSMenuItem(title: url, action: #selector(copyAddress), keyEquivalent: "")
            addrItem.target = self
            menu.addItem(addrItem)
        }

        if case .needsLogin(let url?, _) = net.phase {
            let login = NSMenuItem(title: "Sign in with Tailscale…", action: #selector(openTailscaleLogin), keyEquivalent: "")
            login.target = self
            login.representedObject = url
            menu.addItem(login)
        } else if host.serveStatus.state == "needs_https",
                  let helpStr = host.serveStatus.helpURL, let helpURL = URL(string: helpStr) {
            let help = NSMenuItem(title: "Enable HTTPS in Tailscale Admin…", action: #selector(openHelpURL(_:)), keyEquivalent: "")
            help.target = self
            help.representedObject = helpURL
            menu.addItem(help)
        }

        menu.addItem(.separator())

        let toggle = NSMenuItem(title: host.isSharing ? "Stop Sharing" : "Start Sharing",
                                action: #selector(toggleSharing), keyEquivalent: "")
        toggle.target = self
        menu.addItem(toggle)

        if host.shareURL != nil {
            let copyAddr = NSMenuItem(title: "Copy Address", action: #selector(copyAddress), keyEquivalent: "")
            copyAddr.target = self
            menu.addItem(copyAddr)
        }
        let copyPw = NSMenuItem(title: "Copy Password", action: #selector(copyPassword), keyEquivalent: "")
        copyPw.target = self
        menu.addItem(copyPw)

        let rotatePw = NSMenuItem(title: "Generate New Password…", action: #selector(rotatePassword), keyEquivalent: "")
        rotatePw.target = self
        menu.addItem(rotatePw)

        let customPw = NSMenuItem(title: "Set Custom Password…", action: #selector(setCustomPassword), keyEquivalent: "")
        customPw.target = self
        menu.addItem(customPw)

        // Connected viewers
        if !host.sessions.isEmpty {
            menu.addItem(.separator())
            let label = NSMenuItem(title: "Connected Viewers", action: nil, keyEquivalent: "")
            label.isEnabled = false
            menu.addItem(label)
            for s in host.sessions {
                let item = NSMenuItem(title: "Disconnect \(s.clientName) (\(s.source))",
                                      action: #selector(disconnectOne(_:)), keyEquivalent: "")
                item.target = self
                item.representedObject = s.id
                menu.addItem(item)
            }
            if host.sessions.count > 1 {
                let all = NSMenuItem(title: "Disconnect All Viewers", action: #selector(disconnectAll), keyEquivalent: "")
                all.target = self
                menu.addItem(all)
            }
        }

        // Permissions
        let screenOK = HostPermissions.screenRecordingGranted
        let accessOK = HostPermissions.accessibilityGranted
        menu.addItem(.separator())
        let permTitle = (screenOK && accessOK) ? "Permissions (All Granted)" : "Permissions Needed"
        let permSub = NSMenu(title: permTitle)
        permSub.autoenablesItems = false
        let screenItem = NSMenuItem(
            title: screenOK ? "✓ Screen Recording Granted" : "Enable Screen Recording…",
            action: screenOK ? nil : #selector(openScreenRecording),
            keyEquivalent: "")
        screenItem.target = self
        screenItem.isEnabled = !screenOK
        permSub.addItem(screenItem)

        let accessItem = NSMenuItem(
            title: accessOK ? "✓ Accessibility Granted" : "Enable Accessibility…",
            action: accessOK ? nil : #selector(openAccessibility),
            keyEquivalent: "")
        accessItem.target = self
        accessItem.isEnabled = !accessOK
        permSub.addItem(accessItem)

        if !screenOK || !accessOK {
            permSub.addItem(.separator())
            let relaunch = NSMenuItem(title: "Relaunch \(displayName)", action: #selector(relaunchApp), keyEquivalent: "")
            relaunch.target = self
            permSub.addItem(relaunch)
        }
        let permRoot = NSMenuItem(title: permTitle, action: nil, keyEquivalent: "")
        permRoot.submenu = permSub
        menu.addItem(permRoot)

        // Login item + Updates
        let loginItem = NSMenuItem(title: "Launch at Login", action: #selector(toggleLaunchAtLogin), keyEquivalent: "")
        loginItem.target = self
        loginItem.state = HostPermissions.isLaunchAtLoginEnabled ? .on : .off
        menu.addItem(loginItem)

        let updateTitle: String
        var updateEnabled = true
        switch updater.state {
        case .available(let m): updateTitle = "Install \(displayName) \(m.version) and Relaunch"
        case .installing: updateTitle = "Updating…"; updateEnabled = false
        default: updateTitle = "Check for Updates…"
        }
        let updateItem = NSMenuItem(title: updateTitle, action: #selector(checkOrInstallUpdate), keyEquivalent: "")
        updateItem.target = self
        updateItem.isEnabled = updateEnabled
        menu.addItem(updateItem)

        menu.addItem(.separator())
        if onOpenWindow != nil {
            let openItem = NSMenuItem(title: "Open \(displayName)…", action: #selector(openMainWindow), keyEquivalent: "")
            openItem.target = self
            menu.addItem(openItem)
        }
        let versionItem = NSMenuItem(title: "\(displayName) \(DarpanVersion.string)", action: nil, keyEquivalent: "")
        versionItem.isEnabled = false
        menu.addItem(versionItem)

        let quit = NSMenuItem(title: "Quit \(displayName)", action: #selector(NSApplication.terminate(_:)), keyEquivalent: "q")
        menu.addItem(quit)
    }

    // MARK: - Actions

    @objc private func toggleSharing() {
        if host.isSharing {
            HostController.savedSharingEnabled = false
            host.stopSharing()
        } else {
            HostController.savedSharingEnabled = true
            host.startSharing()
        }
    }

    @objc private func copyAddress() {
        guard let url = host.shareURL else { return }
        NSPasteboard.general.clearContents()
        NSPasteboard.general.setString(url, forType: .string)
    }

    @objc private func copyPassword() {
        HostClipboard.copyPassword(host.password)
    }

    @objc private func rotatePassword() {
        NSApp.activate(ignoringOtherApps: true)
        let a = NSAlert()
        a.messageText = "Generate a new password?"
        a.informativeText = "Viewers that remembered the old password will need to enter the new one."
        a.addButton(withTitle: "Generate")
        a.addButton(withTitle: "Cancel")
        if a.runModal() == .alertFirstButtonReturn {
            if let pw = try? host.rotatePassword() {
                HostClipboard.copyPassword(pw)
            }
        }
    }

    @objc private func setCustomPassword() {
        NSApp.activate(ignoringOtherApps: true)
        let a = NSAlert()
        a.messageText = "Set Custom Password"
        a.informativeText = "Enter at least \(HostAuth.minPasswordLength) characters. Viewers using the previous password will need to sign in again."
        let field = NSSecureTextField(frame: NSRect(x: 0, y: 0, width: 240, height: 24))
        field.placeholderString = "New password"
        a.accessoryView = field
        a.addButton(withTitle: "Save")
        a.addButton(withTitle: "Cancel")
        a.window.initialFirstResponder = field
        if a.runModal() == .alertFirstButtonReturn {
            let value = field.stringValue.trimmingCharacters(in: .whitespacesAndNewlines)
            guard value.count >= HostAuth.minPasswordLength else {
                let err = NSAlert()
                err.messageText = "Password too short"
                err.informativeText = "Use at least \(HostAuth.minPasswordLength) characters."
                err.runModal()
                return
            }
            if let saved = try? host.setPassword(value) {
                HostClipboard.copyPassword(saved)
            }
        }
    }

    @objc private func openTailscaleLogin(_ sender: NSMenuItem) {
        if let url = sender.representedObject as? URL {
            NSWorkspace.shared.open(url)
        }
    }

    @objc private func openHelpURL(_ sender: NSMenuItem) {
        if let url = sender.representedObject as? URL {
            NSWorkspace.shared.open(url)
        }
    }

    @objc private func disconnectOne(_ sender: NSMenuItem) {
        if let sid = sender.representedObject as? String {
            host.disconnectViewer(id: sid)
        }
    }

    @objc private func disconnectAll() {
        host.disconnectAllViewers()
    }

    @objc private func openScreenRecording() {
        HostPermissions.requestScreenRecording()
        HostPermissions.openScreenRecordingSettings()
    }

    @objc private func openAccessibility() {
        HostPermissions.requestAccessibility(prompt: true)
        HostPermissions.openAccessibilitySettings()
    }

    @objc private func relaunchApp() {
        HostPermissions.relaunchCurrentApp()
    }

    @objc private func toggleLaunchAtLogin() {
        let next = !HostPermissions.isLaunchAtLoginEnabled
        do {
            try HostPermissions.setLaunchAtLogin(next)
        } catch {
            NSApp.activate(ignoringOtherApps: true)
            let a = NSAlert()
            a.messageText = "Couldn’t update Launch at Login"
            a.informativeText = error.localizedDescription
            a.runModal()
        }
    }

    @objc private func checkOrInstallUpdate() {
        if case .available = updater.state {
            updater.install()
        } else {
            updater.check(manual: true)
        }
    }

    @objc private func openMainWindow() {
        onOpenWindow?()
    }
}
