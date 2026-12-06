// Darpan Host for Mac: lightweight menu-bar-only host edition (LSUIElement).
// Shares this Mac over Tailscale HTTPS using DarpanHost and updates via darpan-mac-host.json.
import AppKit
import DarpanCore
import DarpanHost

final class HostAppDelegate: NSObject, NSApplicationDelegate {
    private var statusMenu: HostStatusMenu?

    func applicationDidFinishLaunching(_ notification: Notification) {
        ProcessInfo.processInfo.disableAutomaticTermination("Darpan Host background sharing")
        ProcessInfo.processInfo.disableSuddenTermination()

        AppUpdater.shared.configure(.hostApp, autoCheckEnabled: { true })
        AppUpdater.shared.start()

        let menu = HostStatusMenu(
            host: .shared,
            net: .shared,
            updater: .shared,
            displayName: "Darpan Host",
            onOpenWindow: nil)
        menu.setVisible(true)
        statusMenu = menu

        HostController.shared.startSharing()
    }

    func applicationShouldHandleReopen(_ sender: NSApplication, hasVisibleWindows flag: Bool) -> Bool {
        statusMenu?.popUpMenu()
        return true
    }

    func applicationWillTerminate(_ notification: Notification) {
        HostController.shared.stopSharing()
        TailnetNode.shared.stop()
    }
}

let app = NSApplication.shared
let hostDelegate = HostAppDelegate()
app.delegate = hostDelegate
app.setActivationPolicy(.accessory)
app.run()
