import Foundation

/// Pure policy helpers for the Mac app's optional menu bar mode ("Keep in menu bar").
public enum MenuBarMode {
    public enum DockVisibility: Equatable {
        case regular
        case accessory
    }

    /// Key used in `UserDefaults` for the "Keep in menu bar" preference.
    public static let defaultsKey = "keepInMenuBar"

    /// Whether the app should appear in the Dock (`.regular`) or live quietly in the menu bar
    /// (`.accessory`, Dock icon hidden). When menu bar mode is off, always `.regular`.
    public static func dockVisibility(keepInMenuBar: Bool, openWindowCount: Int) -> DockVisibility {
        (keepInMenuBar && openWindowCount <= 0) ? .accessory : .regular
    }

    /// When "Keep in menu bar" is on, the compact popover status item owns the menu bar slot
    /// (including the Share tab). `HostStatusMenu` only appears when menu bar mode is off and
    /// sharing is active, so Darpan never shows duplicate menu bar icons.
    public static func showPopoverStatusItem(keepInMenuBar: Bool) -> Bool {
        keepInMenuBar
    }

    public static func showHostOnlyStatusItem(keepInMenuBar: Bool, isSharing: Bool) -> Bool {
        !keepInMenuBar && isSharing
    }

    /// Whether launching the app should open the standalone Connect window immediately.
    /// In menu bar mode after onboarding, Darpan starts quietly in the menu bar unless an
    /// explicit auto-connect or debug launch environment is present.
    public static func shouldOpenConnectWindowOnLaunch(keepInMenuBar: Bool, welcomed: Bool,
                                                       hasAutoConnectEnv: Bool = false) -> Bool {
        if !keepInMenuBar { return true }
        return !welcomed || hasAutoConnectEnv
    }

    /// Whether ending a viewer session should open or keep showing the standalone Connect window.
    /// In menu bar mode, a clean disconnect returns quietly to the menu bar unless the Connect
    /// window is already visible.
    public static func shouldShowConnectWindowOnSessionEnd(keepInMenuBar: Bool, hasFailure: Bool,
                                                           remainingSessions: Int,
                                                           connectWindowVisible: Bool) -> Bool {
        if !keepInMenuBar { return hasFailure || remainingSessions == 0 }
        return connectWindowVisible && (hasFailure || remainingSessions == 0)
    }

    /// Whether a session failure should pop open the menu bar popover to show the error / prompt.
    public static func shouldOpenPopoverOnSessionFailure(keepInMenuBar: Bool, hasFailure: Bool,
                                                         connectWindowVisible: Bool) -> Bool {
        keepInMenuBar && hasFailure && !connectWindowVisible
    }

    /// Reopen the standalone Connect window only on an explicit `true -> false` toggle of
    /// "Keep in menu bar" when no windows are open — never on unrelated sharing-state changes.
    public static func shouldReopenConnectWindowOnToggle(wasKeepInMenuBar: Bool,
                                                         keepInMenuBar: Bool,
                                                         openWindowCount: Int) -> Bool {
        wasKeepInMenuBar && !keepInMenuBar && openWindowCount <= 0
    }

    /// Reads the stored preference from a UserDefaults-style dictionary (defaults to `false`).
    public static func load(from plist: [String: Any]) -> Bool {
        (plist[defaultsKey] as? Bool) ?? false
    }
}
