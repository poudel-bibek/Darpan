import AppKit
import ApplicationServices
import CoreGraphics
import Foundation
import ServiceManagement

/// macOS permissions (Screen Recording + Accessibility) and Login Item control (`SMAppService.mainApp`).
public enum HostPermissions {
    public static var screenRecordingGranted: Bool {
        CGPreflightScreenCaptureAccess()
    }

    @discardableResult
    public static func requestScreenRecording() -> Bool {
        CGRequestScreenCaptureAccess()
    }

    public static var accessibilityGranted: Bool {
        AXIsProcessTrusted()
    }

    @discardableResult
    public static func requestAccessibility(prompt: Bool = true) -> Bool {
        let opts = [kAXTrustedCheckOptionPrompt.takeUnretainedValue(): prompt] as CFDictionary
        return AXIsProcessTrustedWithOptions(opts)
    }

    public static func openScreenRecordingSettings() {
        if let url = URL(string: "x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture") {
            NSWorkspace.shared.open(url)
        }
    }

    public static func openAccessibilitySettings() {
        if let url = URL(string: "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility") {
            NSWorkspace.shared.open(url)
        }
    }

    public static func openLoginItemsSettings() {
        SMAppService.openSystemSettingsLoginItems()
    }

    public static var launchAtLoginStatus: SMAppService.Status {
        SMAppService.mainApp.status
    }

    public static var isLaunchAtLoginEnabled: Bool {
        let st = SMAppService.mainApp.status
        return st == .enabled || st == .requiresApproval
    }

    public static func setLaunchAtLogin(_ enabled: Bool) throws {
        if enabled {
            try SMAppService.mainApp.register()
        } else {
            try SMAppService.mainApp.unregister()
        }
    }

    /// Relaunches the running `.app` bundle after the user toggles Screen Recording permission.
    public static func relaunchCurrentApp() {
        let appURL = Bundle.main.bundleURL
        let p = Process()
        p.executableURL = URL(fileURLWithPath: "/bin/sh")
        p.arguments = ["-c", "while kill -0 \"$1\" 2>/dev/null; do sleep 0.2; done; /usr/bin/open \"$2\"",
                       "sh", String(ProcessInfo.processInfo.processIdentifier), appURL.path]
        try? p.run()
        DispatchQueue.global().asyncAfter(deadline: .now() + 5) { _exit(0) }
        RunLoop.main.perform(inModes: [.common]) { NSApp?.terminate(nil) }
    }
}
