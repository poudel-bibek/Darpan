import AppKit
import ApplicationServices
import CoreGraphics
import DarpanCore
import Foundation
import IOKit
import IOKit.hid

/// Translates `PROTOCOL.md §5` input messages (`mm`, `mb`, `wh`, `key`, `rel`, `txt`) into
/// macOS `CGEvent` / `IOHID` / `NSEvent` system-defined events.
///
/// Pure geometry, key lookup, UTF-16 surrogate-safe chunking, and wheel math are exposed as
/// `public static` helpers so `SelfTest` verifies them without needing Accessibility permission.
public final class InputInjector {
    /// Inverted W3C `KeyboardEvent.code` → macOS virtual keycode map (from `DarpanCore.keyCodeMap`).
    public static let codeToVirtualKey: [String: UInt16] = {
        var map: [String: UInt16] = [:]
        for (vk, code) in DarpanCore.keyCodeMap {
            map[code] = vk
        }
        return map
    }()

    /// Media keys posted via `NSEvent.otherEvent(with: .systemDefined, subtype: 8, ...)`.
    /// Values from `<IOKit/hidsystem/ev_keymap.h>` (`NX_KEYTYPE_*`).
    public static let mediaKeyTypes: [String: Int] = [
        "AudioVolumeUp": 0,         // NX_KEYTYPE_SOUND_UP
        "AudioVolumeDown": 1,       // NX_KEYTYPE_SOUND_DOWN
        "AudioVolumeMute": 7,       // NX_KEYTYPE_MUTE
        "MediaPlayPause": 16,       // NX_KEYTYPE_PLAY
        "MediaTrackNext": 17,       // NX_KEYTYPE_NEXT
        "MediaTrackPrevious": 18,   // NX_KEYTYPE_PREVIOUS
    ]

    /// Modifier keycodes (`54...62`) that emit `.flagsChanged` rather than `.keyDown`/`.keyUp`.
    public static let modifierFlagForKeyCode: [UInt16: CGEventFlags] = [
        0x36: .maskCommand,     // 54 MetaRight
        0x37: .maskCommand,     // 55 MetaLeft
        0x38: .maskShift,       // 56 ShiftLeft
        0x3A: .maskAlternate,   // 58 AltLeft
        0x3B: .maskControl,     // 59 ControlLeft
        0x3C: .maskShift,       // 60 ShiftRight
        0x3D: .maskAlternate,   // 61 AltRight
        0x3E: .maskControl,     // 62 ControlRight
    ]

    public static let capsLockKeyCode: UInt16 = 0x39 // 57

    /// Converts stream pixel coordinates `(x, y)` in `[0, streamWidth) × [0, streamHeight)`
    /// into CoreGraphics global display points clamped to `displayBounds`.
    public static func mapPoint(x: Int, y: Int, streamWidth: Int, streamHeight: Int, displayBounds: CGRect) -> CGPoint {
        let sw = max(1, streamWidth)
        let sh = max(1, streamHeight)
        let cx = max(0, min(sw - 1, x))
        let cy = max(0, min(sh - 1, y))
        let px = displayBounds.origin.x + (CGFloat(cx) + 0.5) * displayBounds.width / CGFloat(sw)
        let py = displayBounds.origin.y + (CGFloat(cy) + 0.5) * displayBounds.height / CGFloat(sh)
        let clampedX = min(max(px, displayBounds.minX), max(displayBounds.minX, displayBounds.maxX - 0.5))
        let clampedY = min(max(py, displayBounds.minY), max(displayBounds.minY, displayBounds.maxY - 0.5))
        return CGPoint(x: clampedX, y: clampedY)
    }

    /// Converts PROTOCOL.md §5 wheel units (1/120 notch; `dy > 0` down, `dx > 0` right) to macOS
    /// pixel scroll deltas (both axes negated: positive wheel1 scrolls up, positive wheel2 scrolls left),
    /// accumulating fractional remainders across successive ticks.
    public static func wheelDeltas(dx: Int, dy: Int, remainder: inout CGPoint) -> (wheel1: Int32, wheel2: Int32) {
        let exactY = -Double(dy) / 2.4 + Double(remainder.y)
        let exactX = -Double(dx) / 2.4 + Double(remainder.x)
        let limit = Double(Int32.max)
        let w1 = min(max(exactY.rounded(), -limit), limit)
        let w2 = min(max(exactX.rounded(), -limit), limit)
        remainder = CGPoint(x: exactX - w2, y: exactY - w1)
        if abs(remainder.x) >= 1 || abs(remainder.y) >= 1 { remainder = .zero }
        return (Int32(w1), Int32(w2))
    }

    /// Splits a string into UTF-16 chunks of at most `maxUnits` (default 20, `CGEvent` limit)
    /// without ever bisecting a UTF-16 surrogate pair (`0xD800...0xDBFF` high surrogate).
    public static func utf16Chunks(_ text: String, maxUnits: Int = 20) -> [[UniChar]] {
        let units = Array(text.utf16)
        guard !units.isEmpty else { return [] }
        let limit = max(2, maxUnits)
        var chunks: [[UniChar]] = []
        var i = 0
        while i < units.count {
            var end = min(i + limit, units.count)
            // Never end a chunk on a lone high surrogate if a low surrogate follows.
            if end < units.count {
                let last = units[end - 1]
                if last >= 0xD800 && last <= 0xDBFF {
                    end -= 1
                }
            }
            if end <= i { end = min(i + 2, units.count) }
            chunks.append(Array(units[i..<end]))
            i = end
        }
        return chunks
    }

    private struct ButtonTracker {
        var isDown = false
        var clickCount: Int64 = 1
        var lastDownAt: Double = -1e9
        var lastDownPoint: CGPoint = .zero
    }

    private static let multiClickMs: Double = 350
    private static let multiClickSlop: CGFloat = 12

    /// When `true`, updates internal state and counts events without posting to macOS HID (for `SelfTest`).
    public var dryRun: Bool
    public private(set) var eventsHandled = 0
    public private(set) var heldKeys = Set<UInt16>()
    public private(set) var heldButtons = Set<Int>()

    private let source: CGEventSource?
    private var heldModifierKeys = Set<UInt16>()
    private var capsLockOn = false
    private var lastLocation = CGPoint.zero
    private var wheelRemainder = CGPoint.zero
    private var buttons: [Int: ButtonTracker] = [:]

    public init(dryRun: Bool = false) {
        self.dryRun = dryRun
        self.source = dryRun ? nil : CGEventSource(stateID: .privateState)
        self.capsLockOn = dryRun ? false : Self.getHardwareCapsLock()
    }

    public var currentFlags: CGEventFlags {
        var flags: CGEventFlags = []
        for vk in heldModifierKeys {
            if let f = Self.modifierFlagForKeyCode[vk] { flags.insert(f) }
        }
        if capsLockOn { flags.insert(.maskAlphaShift) }
        return flags
    }

    // MARK: - Pointer & Wheel

    public func move(x: Int, y: Int, streamWidth: Int, streamHeight: Int, displayBounds: CGRect) {
        let pt = Self.mapPoint(x: x, y: y, streamWidth: streamWidth, streamHeight: streamHeight, displayBounds: displayBounds)
        lastLocation = pt
        eventsHandled += 1
        guard !dryRun else { return }

        let type: CGEventType
        let btn: CGMouseButton
        var otherButtonNumber: Int64?
        var clicks: Int64 = 1

        if buttons[0]?.isDown == true {
            type = .leftMouseDragged; btn = .left; clicks = buttons[0]?.clickCount ?? 1
        } else if buttons[2]?.isDown == true {
            type = .rightMouseDragged; btn = .right; clicks = buttons[2]?.clickCount ?? 1
        } else if let heldOther = [1, 3, 4].first(where: { buttons[$0]?.isDown == true }) {
            type = .otherMouseDragged; btn = .center
            clicks = buttons[heldOther]?.clickCount ?? 1
            if heldOther != 1 { otherButtonNumber = Int64(heldOther) }
        } else {
            type = .mouseMoved; btn = .left
        }

        guard let ev = CGEvent(mouseEventSource: source, mouseType: type, mouseCursorPosition: pt, mouseButton: btn) else { return }
        ev.flags = currentFlags
        if type != .mouseMoved {
            ev.setIntegerValueField(.mouseEventClickState, value: clicks)
        }
        if let num = otherButtonNumber {
            ev.setIntegerValueField(.mouseEventButtonNumber, value: num)
        }
        ev.post(tap: .cghidEventTap)
    }

    public func button(_ b: Int, down: Bool, x: Int?, y: Int?, streamWidth: Int, streamHeight: Int, displayBounds: CGRect) {
        guard (0...4).contains(b) else { return }
        if let x, let y {
            lastLocation = Self.mapPoint(x: x, y: y, streamWidth: streamWidth, streamHeight: streamHeight, displayBounds: displayBounds)
        }
        let pt = lastLocation
        let now = Clock.nowMs()
        var tracker = buttons[b] ?? ButtonTracker()
        if down {
            if now - tracker.lastDownAt <= Self.multiClickMs &&
               hypot(pt.x - tracker.lastDownPoint.x, pt.y - tracker.lastDownPoint.y) <= Self.multiClickSlop {
                tracker.clickCount = min(3, tracker.clickCount + 1)
            } else {
                tracker.clickCount = 1
            }
            tracker.isDown = true
            tracker.lastDownAt = now
            tracker.lastDownPoint = pt
            heldButtons.insert(b)
        } else {
            tracker.isDown = false
            heldButtons.remove(b)
        }
        buttons[b] = tracker
        eventsHandled += 1
        guard !dryRun else { return }

        let type: CGEventType
        let cgBtn: CGMouseButton
        var otherButtonNumber: Int64?
        switch b {
        case 0:
            type = down ? .leftMouseDown : .leftMouseUp
            cgBtn = .left
        case 2:
            type = down ? .rightMouseDown : .rightMouseUp
            cgBtn = .right
        case 1:
            type = down ? .otherMouseDown : .otherMouseUp
            cgBtn = .center
        default: // 3 (back), 4 (forward)
            type = down ? .otherMouseDown : .otherMouseUp
            cgBtn = .center
            otherButtonNumber = Int64(b)
        }

        guard let ev = CGEvent(mouseEventSource: source, mouseType: type, mouseCursorPosition: pt, mouseButton: cgBtn) else { return }
        ev.flags = currentFlags
        ev.setIntegerValueField(.mouseEventClickState, value: tracker.clickCount)
        if let num = otherButtonNumber {
            ev.setIntegerValueField(.mouseEventButtonNumber, value: num)
        }
        ev.post(tap: .cghidEventTap)
    }

    public func wheel(dx: Int, dy: Int) {
        let (w1, w2) = Self.wheelDeltas(dx: dx, dy: dy, remainder: &wheelRemainder)
        eventsHandled += 1
        guard !dryRun, (w1 != 0 || w2 != 0) else { return }
        guard let ev = CGEvent(scrollWheelEvent2Source: source, units: .pixel, wheelCount: 2,
                               wheel1: w1, wheel2: w2, wheel3: 0) else { return }
        ev.location = lastLocation
        ev.flags = currentFlags
        ev.post(tap: .cghidEventTap)
    }

    // MARK: - Keyboard & Text

    public func key(code: String, down: Bool) {
        eventsHandled += 1
        if let mediaType = Self.mediaKeyTypes[code] {
            if !dryRun { postMediaKey(mediaType, down: down) }
            return
        }
        if code == "CapsLock" {
            if down {
                capsLockOn.toggle()
                if !dryRun {
                    Self.setHardwareCapsLock(capsLockOn)
                    postModifierChange(virtualKey: Self.capsLockKeyCode)
                }
            }
            return
        }
        guard let vk = Self.codeToVirtualKey[code] else { return }

        if Self.modifierFlagForKeyCode[vk] != nil {
            if down { heldModifierKeys.insert(vk) } else { heldModifierKeys.remove(vk) }
            if !dryRun { postModifierChange(virtualKey: vk) }
            return
        }

        if down { heldKeys.insert(vk) } else { heldKeys.remove(vk) }
        guard !dryRun else { return }
        guard let ev = CGEvent(keyboardEventSource: source, virtualKey: vk, keyDown: down) else { return }
        ev.flags = currentFlags
        ev.post(tap: .cghidEventTap)
    }

    public func typeText(_ text: String) {
        guard !text.isEmpty else { return }
        let bounded = text.count > Msg.maxTypedText ? String(text.prefix(Msg.maxTypedText)) : text
        eventsHandled += 1
        guard !dryRun else { return }

        // Split around control keys (\n, \t, \u{8}) so Return/Tab/Backspace act as native keys,
        // skip `\r` (Windows CRLF), and send printable runs in ≤20-UTF16-unit chunks with empty flags.
        var run = ""
        func flushRun() {
            guard !run.isEmpty else { return }
            for chunk in Self.utf16Chunks(run, maxUnits: 20) {
                guard let down = CGEvent(keyboardEventSource: source, virtualKey: 0, keyDown: true),
                      let up = CGEvent(keyboardEventSource: source, virtualKey: 0, keyDown: false) else { continue }
                down.keyboardSetUnicodeString(stringLength: chunk.count, unicodeString: chunk)
                up.keyboardSetUnicodeString(stringLength: chunk.count, unicodeString: chunk)
                down.flags = []
                up.flags = []
                down.post(tap: .cghidEventTap)
                up.post(tap: .cghidEventTap)
            }
            run.removeAll(keepingCapacity: true)
        }

        for scalar in bounded.unicodeScalars {
            switch scalar {
            case "\r":
                continue
            case "\n":
                flushRun(); tapVirtualKey(0x24) // Return
            case "\t":
                flushRun(); tapVirtualKey(0x30) // Tab
            case "\u{8}":
                flushRun(); tapVirtualKey(0x33) // Backspace
            default:
                run.unicodeScalars.append(scalar)
            }
        }
        flushRun()
    }

    /// Releases every key, modifier, and mouse button currently believed to be held down.
    public func releaseAll() {
        let keysToRelease = Array(heldKeys)
        heldKeys.removeAll()
        if !dryRun {
            for vk in keysToRelease {
                if let ev = CGEvent(keyboardEventSource: source, virtualKey: vk, keyDown: false) {
                    ev.flags = currentFlags
                    ev.post(tap: .cghidEventTap)
                }
            }
        }

        let modsToRelease = Array(heldModifierKeys)
        heldModifierKeys.removeAll()
        if !dryRun {
            for vk in modsToRelease {
                postModifierChange(virtualKey: vk)
            }
        }

        let btnsToRelease = Array(heldButtons)
        for b in btnsToRelease {
            button(b, down: false, x: nil, y: nil, streamWidth: 1, streamHeight: 1, displayBounds: .zero)
        }
        heldButtons.removeAll()
        wheelRemainder = .zero
    }

    // MARK: - Helpers

    private func tapVirtualKey(_ vk: CGKeyCode) {
        for down in [true, false] {
            guard let ev = CGEvent(keyboardEventSource: source, virtualKey: vk, keyDown: down) else { continue }
            ev.flags = []
            ev.post(tap: .cghidEventTap)
        }
    }

    private func postModifierChange(virtualKey vk: UInt16) {
        guard let ev = CGEvent(keyboardEventSource: source, virtualKey: vk, keyDown: false) else { return }
        ev.type = .flagsChanged
        ev.flags = currentFlags
        ev.post(tap: .cghidEventTap)
    }

    private func postMediaKey(_ keyType: Int, down: Bool) {
        let state = down ? 0xA : 0xB
        let data1 = (keyType << 16) | (state << 8)
        let mods = NSEvent.ModifierFlags(rawValue: UInt(state << 8))
        guard let nsEvent = NSEvent.otherEvent(
            with: .systemDefined,
            location: .zero,
            modifierFlags: mods,
            timestamp: 0,
            windowNumber: 0,
            context: nil,
            subtype: 8,
            data1: data1,
            data2: -1
        ), let cgEvent = nsEvent.cgEvent else { return }
        cgEvent.post(tap: .cghidEventTap)
    }

    private static func getHardwareCapsLock() -> Bool {
        guard let matching = IOServiceMatching(kIOHIDSystemClass) else { return false }
        let service = IOServiceGetMatchingService(kIOMainPortDefault, matching)
        guard service != 0 else { return false }
        defer { IOObjectRelease(service) }
        var connect: io_connect_t = 0
        guard IOServiceOpen(service, mach_task_self_, UInt32(kIOHIDParamConnectType), &connect) == KERN_SUCCESS else { return false }
        defer { IOServiceClose(connect) }
        var state = false
        guard IOHIDGetModifierLockState(connect, Int32(kIOHIDCapsLockState), &state) == KERN_SUCCESS else { return false }
        return state
    }

    private static func setHardwareCapsLock(_ enabled: Bool) {
        guard let matching = IOServiceMatching(kIOHIDSystemClass) else { return }
        let service = IOServiceGetMatchingService(kIOMainPortDefault, matching)
        guard service != 0 else { return }
        defer { IOObjectRelease(service) }
        var connect: io_connect_t = 0
        guard IOServiceOpen(service, mach_task_self_, UInt32(kIOHIDParamConnectType), &connect) == KERN_SUCCESS else { return }
        defer { IOServiceClose(connect) }
        _ = IOHIDSetModifierLockState(connect, Int32(kIOHIDCapsLockState), enabled)
    }
}
