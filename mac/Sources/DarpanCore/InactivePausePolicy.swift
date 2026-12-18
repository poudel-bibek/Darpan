import Foundation

/// Pure policy helpers for pausing viewer video when inactive and preventing
/// occlusion-resume / window-tiling resize glitches on macOS.
public enum InactivePausePolicy {
    /// Key used in `UserDefaults` for "Pause video when inactive" (default: `true`).
    public static let defaultsKey = "pauseWhenInactive"

    /// Grace period before pausing video when a visible viewer window loses focus.
    public static let delaySeconds: TimeInterval = 15

    /// Reads the stored preference from a UserDefaults-style dictionary (defaults to `true`).
    public static func load(from plist: [String: Any]) -> Bool {
        (plist[defaultsKey] as? Bool) ?? true
    }

    /// Whether losing focus should start the inactivity grace timer.
    public static func shouldSchedulePause(enabled: Bool, connected: Bool, visible: Bool, isKey: Bool) -> Bool {
        enabled && connected && visible && !isKey
    }

    /// Whether the viewer should enter inactive-paused state when the grace timer fires.
    public static func shouldPauseAfterDelay(enabled: Bool, connected: Bool, visible: Bool, isKey: Bool) -> Bool {
        enabled && connected && visible && !isKey
    }

    /// Whether the video stream should be active (`start` vs `stop`).
    /// Minimized / occluded windows pause immediately (`visible == false`).
    public static func isVideoActive(visible: Bool, pausedForInactivity: Bool) -> Bool {
        visible && !pausedForInactivity
    }

    /// Whether the frosted background-pause overlay should cover the frozen last video frame.
    public static func shouldShowOverlay(connected: Bool, visible: Bool, pausedForInactivity: Bool) -> Bool {
        connected && visible && pausedForInactivity
    }

    /// Whether a non-programmatic resize outside full-screen transitions (e.g. macOS window
    /// tiling/snapping/zoom where `windowWillStartLiveResize` never runs) should release
    /// `followPicture` so later stream/resume events never animate or jerk the window frame.
    public static func shouldReleaseFollowPictureOnResize(sized: Bool, isSizingProgrammatically: Bool,
                                                          fullScreenMoving: Bool, isFullScreen: Bool) -> Bool {
        sized && !isSizingProgrammatically && !fullScreenMoving && !isFullScreen
    }

    /// Whether becoming visible again after occlusion should send `res.fit` immediately
    /// (coalesced with stream resume) instead of waiting 1 s after video restarts.
    public static func shouldRequestFitImmediatelyOnVisible(fitsWindow: Bool, hasFitScales: Bool,
                                                            isConnected: Bool) -> Bool {
        fitsWindow && hasFitScales && isConnected
    }
}
