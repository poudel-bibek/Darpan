import DarpanCore
import DarpanHost
import Foundation

/// Full App self-updater (configured in `AppDelegate` with `AppUpdater.Config.fullApp`).
typealias Updater = AppUpdater

extension AppUpdater {
    /// Pinned Ed25519 release public key (verified by `scripts/sign-release.sh` before signing).
    static let publicKey = Data(base64Encoded: "25WwdShAmjlKpC4Y0JyLHxjEPnF5YsFf09FTXDg9G4w=")!
}
