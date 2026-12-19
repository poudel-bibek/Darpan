import AppKit
import Combine
import DarpanCore
import DarpanHost
import SwiftUI

/// Optional menu bar item (`NSStatusItem`) for the Full App ("Keep in menu bar").
///
/// The compact popover is created lazily on click and torn down on close, and Tailnet/Discovery
/// polling runs only while the popover is shown — zero background work while idle in the menu bar.
final class MenuBarController: NSObject, NSPopoverDelegate {
    private let model: ConnectModel
    private let discovery: Discovery
    private let host: HostController
    private let onQuit: () -> Void

    private var statusItem: NSStatusItem?
    private lazy var statusIcon = StatusBarIcon.make(accessibilityDescription: AppInfo.name)
    private var popover: NSPopover?
    private var active = false
    private var bag = Set<AnyCancellable>()

    init(model: ConnectModel, discovery: Discovery, host: HostController = .shared, onQuit: @escaping () -> Void) {
        self.model = model
        self.discovery = discovery
        self.host = host
        self.onQuit = onQuit
        super.init()
    }

    var isShown: Bool { popover?.isShown == true }

    func setVisible(_ visible: Bool) {
        if visible {
            if statusItem == nil {
                let item = NSStatusBar.system.statusItem(withLength: NSStatusItem.variableLength)
                if let button = item.button {
                    button.target = self
                    button.action = #selector(togglePopover(_:))
                }
                statusItem = item
                Publishers.CombineLatest(host.$isSharing, host.$sessions)
                    .receive(on: DispatchQueue.main)
                    .sink { [weak self] _, _ in self?.updateButtonAppearance() }
                    .store(in: &bag)
            }
            updateButtonAppearance()
        } else {
            closePopover()
            bag.removeAll()
            if let item = statusItem {
                NSStatusBar.system.removeStatusItem(item)
                statusItem = nil
            }
        }
    }

    @objc private func togglePopover(_ sender: Any?) {
        if isShown { closePopover() } else { openPopover() }
    }

    func openPopover() {
        guard let button = statusItem?.button else { return }
        if let popover, popover.isShown {
            NSApp.activate(ignoringOtherApps: true)
            popover.contentViewController?.view.window?.makeKey()
            return
        }
        let p = NSPopover()
        p.behavior = .transient
        p.animates = true
        p.delegate = self
        let view = ConnectView(model: model, discovery: discovery, compact: true, onQuit: { [weak self] in
            DispatchQueue.main.async {
                self?.closePopover()
                self?.onQuit()
            }
        }, onDraggingChanged: { [weak self] dragging in
            // Keep the menu bar popover open while dragging to reorder rows; restore transient
            // auto-dismiss as soon as the drag session ends or cancels.
            self?.popover?.behavior = dragging ? .applicationDefined : .transient
        })
        let hostVC = NSHostingController(rootView: view)
        hostVC.sizingOptions = [.preferredContentSize]
        p.contentViewController = hostVC
        popover = p
        beginActivity()
        p.show(relativeTo: button.bounds, of: button, preferredEdge: .minY)
        NSApp.activate(ignoringOtherApps: true)
        hostVC.view.window?.makeKey()
    }

    func closePopover() {
        guard let p = popover else { return }
        if p.isShown { p.close() }
        teardownPopover()
    }

    func popoverDidClose(_ notification: Notification) {
        teardownPopover()
    }

    private func teardownPopover() {
        popover?.delegate = nil
        popover?.contentViewController = nil
        popover = nil
        endActivity()
    }

    private func beginActivity() {
        guard !active else { return }
        active = true
        if Settings.shared.network == .builtIn { Tailnet.shared.start() }
        Tailnet.shared.watch()
        model.refreshSavedKeys()
        discovery.start()
    }

    private func endActivity() {
        guard active else { return }
        active = false
        discovery.stop()
        Tailnet.shared.unwatch()
    }

    private func updateButtonAppearance() {
        guard let button = statusItem?.button else { return }
        let viewers = host.sessions.count
        if button.image !== statusIcon {
            button.image = statusIcon
        }
        button.title = (host.isSharing && viewers > 0) ? " \(viewers)" : ""
        button.toolTip = host.isSharing
            ? (viewers > 0 ? "\(AppInfo.name) — \(viewers) connected" : "\(AppInfo.name) — sharing ready")
            : AppInfo.name
    }
}
