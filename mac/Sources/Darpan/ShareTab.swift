import AppKit
import DarpanCore
import DarpanHost
import SwiftUI

/// Native "Share this Mac" tab inside the Full App's main window, backed directly by `HostController`.
struct ShareThisMacView: View {
    @ObservedObject var host = HostController.shared
    @ObservedObject var net = Tailnet.shared

    @State private var revealPassword = false
    @State private var copiedAddress = false
    @State private var copiedPassword = false
    @State private var editingPassword = false
    @State private var customPassword = ""
    @State private var passwordError: String?
    @State private var launchAtLogin = HostPermissions.isLaunchAtLoginEnabled
    @State private var loginError: String?
    @State private var screenGranted = HostPermissions.screenRecordingGranted
    @State private var accessGranted = HostPermissions.accessibilityGranted

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            // Master toggle card
            HStack {
                VStack(alignment: .leading, spacing: 2) {
                    Text("Share this Mac")
                        .font(.system(size: 13, weight: .semibold))
                    Text(statusSubtitle)
                        .font(.system(size: 11))
                        .foregroundStyle(statusColor)
                }
                Spacer()
                Toggle("", isOn: Binding(
                    get: { host.isSharing },
                    set: { on in
                        HostController.savedSharingEnabled = on
                        if on {
                            host.startSharing()
                        } else {
                            host.stopSharing()
                        }
                    }
                ))
                .labelsHidden()
                .toggleStyle(.switch)
            }
            .padding(12)
            .background(RoundedRectangle(cornerRadius: 10).fill(Color.primary.opacity(0.05)))

            if let err = host.lastError {
                Text(err)
                    .font(.system(size: 11))
                    .foregroundStyle(Color(nsColor: .systemRed))
                    .fixedSize(horizontal: false, vertical: true)
            }

            // Tailscale sign-in / HTTPS guidance when needed
            if host.isSharing {
                if case .needsLogin(let url, let again) = net.phase {
                    VStack(alignment: .leading, spacing: 6) {
                        Text(again ? "Your Tailscale sign-in expired. Sign in again so viewers can reach this Mac."
                                   : "Sign in to Tailscale so your other devices can reach this Mac over HTTPS.")
                            .font(.system(size: 11))
                            .foregroundStyle(.secondary)
                            .fixedSize(horizontal: false, vertical: true)
                        Button(again ? "Sign in again" : "Sign in with Tailscale") {
                            if let url { NSWorkspace.shared.open(url) }
                        }
                        .controlSize(.small)
                        .disabled(url == nil)
                    }
                    .padding(10)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .background(RoundedRectangle(cornerRadius: 8).fill(Color.orange.opacity(0.10)))
                } else if host.serveStatus.state == "needs_https" {
                    VStack(alignment: .leading, spacing: 6) {
                        Text(host.serveStatus.error ?? "Enable MagicDNS and HTTPS certificates in your Tailscale admin console.")
                            .font(.system(size: 11))
                            .foregroundStyle(.secondary)
                            .fixedSize(horizontal: false, vertical: true)
                        if let h = host.serveStatus.helpURL, let url = URL(string: h) {
                            Button("Open Tailscale Admin…") { NSWorkspace.shared.open(url) }
                                .controlSize(.small)
                        }
                    }
                    .padding(10)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .background(RoundedRectangle(cornerRadius: 8).fill(Color.orange.opacity(0.10)))
                }
            }

            // Address & Password card
            VStack(alignment: .leading, spacing: 10) {
                VStack(alignment: .leading, spacing: 4) {
                    Text("ADDRESS").font(.system(size: 10, weight: .semibold)).tracking(0.5).foregroundStyle(.secondary)
                    HStack(spacing: 6) {
                        Text(host.shareURL ?? (host.isSharing ? "Waiting for Tailscale…" : "Turn on sharing to get an address"))
                            .font(.system(size: 12, design: .monospaced))
                            .foregroundStyle(host.shareURL == nil ? .secondary : .primary)
                            .lineLimit(1)
                            .truncationMode(.middle)
                            .textSelection(.enabled)
                        Spacer()
                        if let url = host.shareURL {
                            Button(copiedAddress ? "Copied" : "Copy") {
                                NSPasteboard.general.clearContents()
                                NSPasteboard.general.setString(url, forType: .string)
                                copiedAddress = true
                                DispatchQueue.main.asyncAfter(deadline: .now() + 1.5) { copiedAddress = false }
                            }
                            .controlSize(.small)
                        }
                    }
                }

                Divider()

                VStack(alignment: .leading, spacing: 4) {
                    Text("PASSWORD").font(.system(size: 10, weight: .semibold)).tracking(0.5).foregroundStyle(.secondary)
                    HStack(spacing: 6) {
                        Text(revealPassword ? host.password : "••••-••••-••••-••••")
                            .font(.system(size: 12, design: .monospaced))
                            .lineLimit(1)
                            .textSelection(.enabled)
                        Spacer()
                        Button(revealPassword ? "Hide" : "Reveal") { revealPassword.toggle() }
                            .controlSize(.small)
                        Button(copiedPassword ? "Copied" : "Copy") {
                            HostClipboard.copyPassword(host.password)
                            copiedPassword = true
                            DispatchQueue.main.asyncAfter(deadline: .now() + 1.5) { copiedPassword = false }
                        }
                        .controlSize(.small)
                    }
                    HStack(spacing: 8) {
                        Button("Generate New") {
                            if let pw = try? host.rotatePassword() {
                                HostClipboard.copyPassword(pw)
                                copiedPassword = true
                                DispatchQueue.main.asyncAfter(deadline: .now() + 1.5) { copiedPassword = false }
                            }
                        }
                        .buttonStyle(.link)
                        .font(.system(size: 11))
                        Button(editingPassword ? "Cancel" : "Set Custom…") {
                            editingPassword.toggle()
                            customPassword = ""
                            passwordError = nil
                        }
                        .buttonStyle(.link)
                        .font(.system(size: 11))
                    }
                    if editingPassword {
                        HStack(spacing: 6) {
                            SecureField("New password", text: $customPassword)
                                .textFieldStyle(.roundedBorder)
                                .onSubmit(saveCustomPassword)
                            Button("Save", action: saveCustomPassword)
                                .controlSize(.small)
                                .disabled(customPassword.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                        }
                        if let passwordError {
                            Text(passwordError)
                                .font(.system(size: 11))
                                .foregroundStyle(Color(nsColor: .systemRed))
                        }
                    }
                }
            }
            .padding(12)
            .background(RoundedRectangle(cornerRadius: 10).fill(Color.primary.opacity(0.05)))

            // Connected viewers
            if host.isSharing {
                VStack(alignment: .leading, spacing: 6) {
                    Text("VIEWERS").font(.system(size: 10, weight: .semibold)).tracking(0.5).foregroundStyle(.secondary)
                    if host.sessions.isEmpty {
                        Text("No viewers connected — idle.")
                            .font(.system(size: 11))
                            .foregroundStyle(.secondary)
                    } else {
                        ForEach(host.sessions) { s in
                            HStack(spacing: 8) {
                                Circle().fill(Color.green).frame(width: 7, height: 7)
                                VStack(alignment: .leading, spacing: 1) {
                                    Text(s.clientName).font(.system(size: 12, weight: .medium)).lineLimit(1)
                                    Text(s.source).font(.system(size: 10)).foregroundStyle(.secondary)
                                }
                                Spacer()
                                Button("Disconnect") { host.disconnectViewer(id: s.id) }
                                    .controlSize(.small)
                            }
                        }
                    }
                }
                .padding(12)
                .frame(maxWidth: .infinity, alignment: .leading)
                .background(RoundedRectangle(cornerRadius: 10).fill(Color.primary.opacity(0.05)))
            }

            // Permissions
            if !screenGranted || !accessGranted {
                VStack(alignment: .leading, spacing: 6) {
                    Text("PERMISSIONS").font(.system(size: 10, weight: .semibold)).tracking(0.5).foregroundStyle(.secondary)
                    permissionRow(
                        title: "Screen Recording",
                        granted: screenGranted,
                        action: {
                            HostPermissions.requestScreenRecording()
                            HostPermissions.openScreenRecordingSettings()
                        })
                    permissionRow(
                        title: "Accessibility (mouse & keyboard)",
                        granted: accessGranted,
                        action: {
                            HostPermissions.requestAccessibility(prompt: true)
                            HostPermissions.openAccessibilitySettings()
                        })
                    Button("Relaunch Darpan to Apply Permissions") {
                        HostPermissions.relaunchCurrentApp()
                    }
                    .controlSize(.small)
                    .padding(.top, 2)
                }
                .padding(12)
                .frame(maxWidth: .infinity, alignment: .leading)
                .background(RoundedRectangle(cornerRadius: 10).fill(Color.primary.opacity(0.05)))
            }

            // Launch at Login
            VStack(alignment: .leading, spacing: 4) {
                Toggle("Launch Darpan at login", isOn: Binding(
                    get: { launchAtLogin },
                    set: { next in
                        do {
                            try HostPermissions.setLaunchAtLogin(next)
                            launchAtLogin = HostPermissions.isLaunchAtLoginEnabled
                            loginError = nil
                        } catch {
                            loginError = error.localizedDescription
                            launchAtLogin = HostPermissions.isLaunchAtLoginEnabled
                        }
                    }
                ))
                .toggleStyle(.checkbox)
                .font(.system(size: 12))
                if let loginError {
                    Text(loginError)
                        .font(.system(size: 11))
                        .foregroundStyle(Color(nsColor: .systemRed))
                }
            }
        }
        .onAppear(perform: refreshPermissions)
        .onReceive(NotificationCenter.default.publisher(for: NSApplication.didBecomeActiveNotification)) { _ in
            refreshPermissions()
        }
    }

    private var statusSubtitle: String {
        if !host.isSharing { return "Off — zero background work" }
        if host.serveStatus.isRunning {
            return host.sessions.isEmpty
                ? "Ready on Tailscale HTTPS"
                : "\(host.sessions.count) viewer\(host.sessions.count == 1 ? "" : "s") connected"
        }
        if case .needsLogin = net.phase { return "Waiting for Tailscale sign-in" }
        if host.serveStatus.state == "needs_https" { return "HTTPS needs to be enabled in Tailscale" }
        return "Starting Tailscale HTTPS…"
    }

    private var statusColor: Color {
        if !host.isSharing { return .secondary }
        if host.serveStatus.isRunning { return .green }
        if host.serveStatus.state == "error" { return Color(nsColor: .systemRed) }
        return .orange
    }

    private func permissionRow(title: String, granted: Bool, action: @escaping () -> Void) -> some View {
        HStack {
            Image(systemName: granted ? "checkmark.circle.fill" : "exclamationmark.circle.fill")
                .foregroundStyle(granted ? Color.green : Color.orange)
            Text(title).font(.system(size: 12))
            Spacer()
            if !granted {
                Button("Open Settings…", action: action).controlSize(.small)
            }
        }
    }

    private func saveCustomPassword() {
        let trimmed = customPassword.trimmingCharacters(in: .whitespacesAndNewlines)
        guard trimmed.count >= HostAuth.minPasswordLength else {
            passwordError = "Password must be at least \(HostAuth.minPasswordLength) characters."
            return
        }
        do {
            _ = try host.setPassword(trimmed)
            editingPassword = false
            customPassword = ""
            passwordError = nil
        } catch {
            passwordError = "Couldn’t save password."
        }
    }

    private func refreshPermissions() {
        screenGranted = HostPermissions.screenRecordingGranted
        accessGranted = HostPermissions.accessibilityGranted
        launchAtLogin = HostPermissions.isLaunchAtLoginEnabled
    }
}
