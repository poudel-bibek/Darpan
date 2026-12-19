import CoreGraphics
import Foundation
import DarpanCore

func inputTests() {
    section("key map sanity") {
        let valid: Set<String> = {
            var s: Set<String> = ["Escape", "Backquote", "Minus", "Equal", "Backspace", "Tab", "BracketLeft", "BracketRight",
                                  "Backslash", "CapsLock", "Semicolon", "Quote", "Enter", "ShiftLeft", "ShiftRight", "Comma",
                                  "Period", "Slash", "ControlLeft", "ControlRight", "MetaLeft", "MetaRight", "AltLeft",
                                  "AltRight", "Space", "ContextMenu", "IntlBackslash", "IntlRo", "IntlYen", "Insert",
                                  "Delete", "Home", "End", "PageUp", "PageDown", "ArrowUp", "ArrowDown", "ArrowLeft",
                                  "ArrowRight", "PrintScreen", "ScrollLock", "Pause", "NumLock", "NumpadDivide",
                                  "NumpadMultiply", "NumpadSubtract", "NumpadAdd", "NumpadEnter", "NumpadDecimal",
                                  "NumpadEqual", "NumpadComma", "AudioVolumeMute", "AudioVolumeDown", "AudioVolumeUp",
                                  "MediaPlayPause", "MediaStop", "MediaTrackNext", "MediaTrackPrevious", "Lang1", "Lang2",
                                  "KanaMode", "Convert", "NonConvert"]
            for c in "ABCDEFGHIJKLMNOPQRSTUVWXYZ" { s.insert("Key\(c)") }
            for d in 0...9 { s.insert("Digit\(d)"); s.insert("Numpad\(d)") }
            for f in 1...24 { s.insert("F\(f)") }
            return s
        }()
        eq(keyCodeMap.count, 119, "entries in the key code table")
        for (kc, code) in keyCodeMap { check(valid.contains(code), "0x\(String(kc, radix: 16)) → \(code) is a PROTOCOL §10 code") }
        eq(Set(keyCodeMap.values).count, keyCodeMap.count, "no two key codes share a code")
        for c in "ABCDEFGHIJKLMNOPQRSTUVWXYZ" { check(keyCodeMap.values.contains("Key\(c)"), "Key\(c) present") }
        for d in 0...9 { check(keyCodeMap.values.contains("Digit\(d)"), "Digit\(d) present") }
        for f in 1...20 { check(keyCodeMap.values.contains("F\(f)"), "F\(f) present") }
        eq(keyCodeMap[0x00], "KeyA", "0x00")
        eq(keyCodeMap[0x24], "Enter", "0x24")
        eq(keyCodeMap[0x33], "Backspace", "0x33")
        eq(keyCodeMap[0x75], "Delete", "0x75 forward delete")
        eq(keyCodeMap[0x7E], "ArrowUp", "0x7E")
        eq(keyCodeMap[0x3F], nil, "Fn is not sent")
    }

    section("keyboard translation") {
        let F = ModifierBits.self
        let cmdL = F.command | F.leftCommand, ctrlL = F.control | F.leftControl
        let kb = KeyboardTranslator()
        // ⌘C with ⌘ → Ctrl
        eq(kb.flagsChanged(keyCode: 0x37, flags: cmdL), [KeyEvent("ControlLeft", true)], "⌘ down → ControlLeft")
        eq(kb.keyDown(keyCode: 0x08, isRepeat: false, flags: cmdL), [KeyEvent("KeyC", true, cmd: true), KeyEvent("KeyC", false)],
           "C pressed while ⌘ held → down+up at once, the down flagged ⌘ (terminals: Ctrl+Shift+C)")
        eq(kb.keyUp(keyCode: 0x08, flags: cmdL), [], "its key-up adds nothing")
        eq(kb.keyDown(keyCode: 0x7B, isRepeat: true, flags: cmdL), [KeyEvent("ArrowLeft", true), KeyEvent("ArrowLeft", false)],
           "auto-repeat under ⌘ → one pair per repeat; not a letter, so no ⌘ flag")
        eq(kb.flagsChanged(keyCode: 0x37, flags: 0), [KeyEvent("ControlLeft", false)], "⌘ up")
        check(kb.isIdle, "idle after ⌘C")

        // ⌃ and ⌘ both map to ControlLeft: one down, one up, released when both are up.
        eq(kb.flagsChanged(keyCode: 0x3B, flags: ctrlL), [KeyEvent("ControlLeft", true)], "⌃ down")
        eq(kb.flagsChanged(keyCode: 0x37, flags: ctrlL | cmdL), [], "⌘ down while ⌃ held: nothing new")
        eq(kb.flagsChanged(keyCode: 0x3B, flags: cmdL), [], "⌃ up while ⌘ held: still held")
        eq(kb.flagsChanged(keyCode: 0x37, flags: 0), [KeyEvent("ControlLeft", false)], "both up → released")

        // Right-hand modifiers by device bit; missing device bits fall back to the key that changed.
        eq(kb.flagsChanged(keyCode: 0x3C, flags: F.shift | F.rightShift), [KeyEvent("ShiftRight", true)], "right shift")
        eq(kb.flagsChanged(keyCode: 0x3C, flags: 0), [KeyEvent("ShiftRight", false)], "right shift up")
        eq(kb.flagsChanged(keyCode: 0x3D, flags: F.option), [KeyEvent("AltRight", true)], "no device bits: right option by key code")
        eq(kb.flagsChanged(keyCode: 0x3D, flags: 0), [KeyEvent("AltRight", false)], "released")
        eq(kb.keyDown(keyCode: 0x00, isRepeat: false, flags: F.shift),
           [KeyEvent("ShiftLeft", true), KeyEvent("KeyA", true)], "shift seen only in a key event's flags is synced first")
        eq(kb.keyUp(keyCode: 0x00, flags: 0), [KeyEvent("KeyA", false), KeyEvent("ShiftLeft", false)], "and released after")

        // Auto-repeat → extra downs; a second press without a release → down again.
        eq(kb.keyDown(keyCode: 0x02, isRepeat: false, flags: 0), [KeyEvent("KeyD", true)], "D")
        eq(kb.keyDown(keyCode: 0x02, isRepeat: true, flags: 0), [KeyEvent("KeyD", true)], "repeat")
        eq(kb.keyDown(keyCode: 0x02, isRepeat: false, flags: 0), [KeyEvent("KeyD", true)], "missed release")
        eq(kb.keyUp(keyCode: 0x02, flags: 0), [KeyEvent("KeyD", false)], "one up")
        eq(kb.keyUp(keyCode: 0x02, flags: 0), [], "unknown up ignored")

        // CapsLock: a pair per state change.
        eq(kb.flagsChanged(keyCode: 0x39, flags: F.capsLock), [KeyEvent("CapsLock", true), KeyEvent("CapsLock", false)], "caps on")
        eq(kb.flagsChanged(keyCode: 0x39, flags: 0), [KeyEvent("CapsLock", true), KeyEvent("CapsLock", false)], "caps off")
        eq(kb.flagsChanged(keyCode: 0x39, flags: 0), [], "no change, no pair")

        // A key pressed before ⌘ keeps repeating as a held key, and is released when ⌘ goes up
        // (its key-up may never arrive).
        _ = kb.keyDown(keyCode: 0x01, isRepeat: false, flags: 0)
        eq(kb.flagsChanged(keyCode: 0x37, flags: cmdL), [KeyEvent("ControlLeft", true)], "⌘ down while S held")
        eq(kb.keyDown(keyCode: 0x01, isRepeat: true, flags: cmdL), [KeyEvent("KeyS", true)], "S repeats as held")
        eq(kb.flagsChanged(keyCode: 0x37, flags: 0), [KeyEvent("ControlLeft", false), KeyEvent("KeyS", false)], "⌘ up releases S")
        eq(kb.keyUp(keyCode: 0x01, flags: 0), [], "late S up ignored")

        // Dictation apps (Wispr Flow, observed): a posted ⌘V is two V events whose flags carry
        // only the ⌘ bit (no device bits), and no ⌘ key events at all. It must come out as a
        // complete Ctrl+V with nothing left held, or the next click would be a Ctrl+click.
        let synthCmd: UInt = 0x0010_0000
        eq(kb.keyDown(keyCode: 0x09, isRepeat: false, flags: synthCmd).map(\.description),
           ["ControlLeft↓", "KeyV↓⌘", "KeyV↑", "ControlLeft↑"], "synthetic ⌘V → one full Ctrl+V")
        eq(kb.keyUp(keyCode: 0x09, flags: synthCmd), [], "its key-up presses nothing again")
        check(kb.isIdle, "nothing held after a synthetic ⌘V")
        // A real ⌘ held (device bits) during a synthetic V stays held.
        _ = kb.flagsChanged(keyCode: 0x37, flags: cmdL)
        eq(kb.keyDown(keyCode: 0x09, isRepeat: false, flags: synthCmd), [KeyEvent("KeyV", true, cmd: true), KeyEvent("KeyV", false)],
           "real ⌘ already held: only the V tap")
        check(kb.commandDown, "and the real ⌘ stays down")
        _ = kb.flagsChanged(keyCode: 0x37, flags: 0)
        // A key held by a flag-only Shift that ⌘ releases forgets that Shift: a late key-up
        // mustn't release a Shift pressed physically in between.
        let shiftL = F.shift | F.leftShift
        _ = kb.keyDown(keyCode: 0x00, isRepeat: false, flags: F.shift)
        _ = kb.flagsChanged(keyCode: 0x37, flags: cmdL)
        _ = kb.flagsChanged(keyCode: 0x37, flags: 0)
        eq(kb.flagsChanged(keyCode: 0x38, flags: shiftL), [KeyEvent("ShiftLeft", true)], "physical Shift down")
        eq(kb.keyUp(keyCode: 0x00, flags: shiftL), [], "late A up releases nothing")
        _ = kb.flagsChanged(keyCode: 0x38, flags: 0)
        check(kb.isIdle, "idle after the Shift sequence")

        // ⌘ → Super: letters aren't flagged (the flag means "⌘ was sent as Ctrl").
        kb.command = .super
        _ = kb.flagsChanged(keyCode: 0x37, flags: cmdL)
        eq(kb.keyDown(keyCode: 0x08, isRepeat: false, flags: cmdL), [KeyEvent("KeyC", true), KeyEvent("KeyC", false)], "⌘ → Super: no flag")
        _ = kb.flagsChanged(keyCode: 0x37, flags: 0)
        eq(kb.keyDown(keyCode: 0x08, isRepeat: false, flags: F.control | F.leftControl).contains { $0.cmd }, false, "⌃C: never flagged")
        _ = kb.keyUp(keyCode: 0x08, flags: F.control | F.leftControl)
        _ = kb.flagsChanged(keyCode: 0x3B, flags: 0)

        // ⌘ → Super; the code used at press time is used for the release.
        eq(kb.flagsChanged(keyCode: 0x36, flags: F.command | F.rightCommand), [KeyEvent("MetaRight", true)], "⌘ → Super")
        kb.command = .ctrl
        eq(kb.flagsChanged(keyCode: 0x36, flags: 0), [KeyEvent("MetaRight", false)], "released as MetaRight")

        _ = kb.keyDown(keyCode: 0x0C, isRepeat: false, flags: 0)
        check(kb.reset(), "reset reports held keys")
        check(kb.isIdle && !kb.reset(), "idle after reset")
        eq(kb.keyDown(keyCode: 0x3F, isRepeat: false, flags: 0), [], "Fn ignored")
        eq(KeyboardTranslator.combo(["ControlLeft", "AltLeft", "KeyT"]).map(\.description),
           ["ControlLeft↓", "AltLeft↓", "KeyT↓", "KeyT↑", "AltLeft↑", "ControlLeft↑"], "combo order")

        // Synthetic Unicode injection (e.g. CGEventKeyboardSetUnicodeString with keyCode 0 = kVK_ANSI_A)
        // and non-ASCII text must go via `txt`, never as physical `KeyA` ("a").
        eq(KeyboardTranslator.directText(keyCode: 0x00, flags: 0, characters: "\u{0969}", layoutCharacters: "a", isSynthetic: true),
           "\u{0969}", "synthetic Nepali digit three (U+0969) on keyCode 0 → txt, not KeyA")
        eq(kb.keyUp(keyCode: 0x00, flags: 0), [], "matching keyUp for synthetic keyCode 0 ignored")
        eq(KeyboardTranslator.directText(keyCode: 0x00, flags: 0, characters: "3", layoutCharacters: "a", isSynthetic: true),
           "3", "synthetic ASCII '3' on dummy keyCode 0 → txt, not KeyA")
        eq(KeyboardTranslator.directText(keyCode: 0x00, flags: 0, characters: "A", layoutCharacters: "a", isSynthetic: true),
           "A", "synthetic uppercase 'A' without Shift on keyCode 0 → txt")
        eq(KeyboardTranslator.directText(keyCode: 0x00, flags: 0, characters: "a", layoutCharacters: "a", isSynthetic: true),
           nil, "synthetic 'a' matching keyCode 0 layout stays physical KeyA")
        eq(KeyboardTranslator.directText(keyCode: 0x00, flags: 0, characters: "कक्षा ३", layoutCharacters: "a", isSynthetic: true),
           "कक्षा ३", "multi-scalar Devanagari string → txt")
        eq(KeyboardTranslator.directText(keyCode: 0x14, flags: 0, characters: "\u{0969}", layoutCharacters: "\u{0969}", isSynthetic: false),
           "\u{0969}", "hardware non-ASCII layout key (Nepali 3) → txt")
        eq(KeyboardTranslator.directText(keyCode: 0x00, flags: 0, characters: "😀", layoutCharacters: "a", isSynthetic: false),
           "😀", "supplementary plane emoji → txt")
        // Physical ASCII keys, shortcuts (⌘/⌃/⌥), and control/navigation/function keys stay on physical key path.
        eq(KeyboardTranslator.directText(keyCode: 0x00, flags: 0, characters: "a", layoutCharacters: "a", isSynthetic: false),
           nil, "hardware ASCII 'a' → physical key")
        eq(KeyboardTranslator.directText(keyCode: 0x00, flags: F.shift, characters: "A", layoutCharacters: "A", isSynthetic: false),
           nil, "hardware Shift+A → physical key")
        eq(KeyboardTranslator.directText(keyCode: 0x03, flags: F.option | F.leftOption, characters: "ƒ", layoutCharacters: "ƒ", isSynthetic: false),
           nil, "hardware Option+F → physical Alt+F shortcut, not ƒ")
        eq(KeyboardTranslator.directText(keyCode: 0x08, flags: cmdL, characters: "c", layoutCharacters: "c", isSynthetic: false),
           nil, "⌘C → physical shortcut")
        eq(KeyboardTranslator.directText(keyCode: 0x08, flags: ctrlL, characters: "\u{03}", layoutCharacters: "c", isSynthetic: false),
           nil, "⌃C → physical shortcut")
        eq(KeyboardTranslator.directText(keyCode: 0x24, flags: 0, characters: "\r", layoutCharacters: "\r", isSynthetic: true),
           nil, "Return stays physical key")
        eq(KeyboardTranslator.directText(keyCode: 0x33, flags: 0, characters: "\u{7F}", layoutCharacters: "\u{7F}", isSynthetic: true),
           nil, "Backspace stays physical key")
        eq(KeyboardTranslator.directText(keyCode: 0x7B, flags: 0, characters: "\u{F702}", layoutCharacters: nil, isSynthetic: true),
           nil, "ArrowLeft (AppKit PUA) stays physical key")
        eq(KeyboardTranslator.directText(keyCode: 0x60, flags: 0, characters: "\u{F708}", layoutCharacters: nil, isSynthetic: false),
           nil, "F5 (AppKit PUA) stays physical key")
        // Holding Shift through a non-ASCII `txt` key (e.g. Shift+3 → §, then A while Shift stays held)
        // releases Shift before `txt` and cleanly re-presses Shift on the following physical key.
        eq(kb.flagsChanged(keyCode: 0x38, flags: shiftL), [KeyEvent("ShiftLeft", true)], "Shift down")
        eq(kb.releaseModifiers(matching: 0), [KeyEvent("ShiftLeft", false)], "Shift released before txt")
        eq(kb.keyDown(keyCode: 0x00, isRepeat: false, flags: shiftL),
           [KeyEvent("ShiftLeft", true), KeyEvent("KeyA", true)], "Shift re-synced on next keyDown")
        eq(kb.keyUp(keyCode: 0x00, flags: shiftL), [KeyEvent("KeyA", false)], "KeyA up")
        eq(kb.flagsChanged(keyCode: 0x38, flags: 0), [KeyEvent("ShiftLeft", false)], "Shift up")
        eq(kb.releaseModifiers(matching: F.shift), [], "releaseModifiers never presses new modifiers")
        check(kb.isIdle, "idle after directText modifier sync")
    }

    section("wheel sign and units") {
        var w = WheelAccumulator()
        // Trackpad: fingers move up → content moves up → scrollingDeltaY < 0 → scroll down → dy > 0.
        let t = w.add(deltaX: 0, deltaY: -10, precise: true)
        eq(t?.dy, 24, "trackpad 10 px down-scroll → +24")
        eq(t?.dx, 0, "no horizontal")
        // Mouse wheel one notch towards the user (content down) → deltaY = +1 → scroll up.
        eq(w.add(deltaX: 0, deltaY: 1, precise: false)?.dy, -120, "wheel notch up → −120")
        eq(w.add(deltaX: -1, deltaY: 0, precise: false)?.dx, 120, "wheel right → +120")
        // Fractions carry over.
        w.reset()
        check(w.add(deltaX: 0, deltaY: -0.3, precise: true) == nil, "0.72 units → nothing yet")
        eq(w.add(deltaX: 0, deltaY: -0.3, precise: true)?.dy, 1, "1.44 → 1 sent, 0.44 kept")
        eq(w.add(deltaX: 0, deltaY: -0.25, precise: true)?.dy, 1, "0.44 + 0.6 = 1.04 → 1")
        var inv = WheelAccumulator(speed: 2, invert: true)
        eq(inv.add(deltaX: 0, deltaY: -10, precise: true)?.dy, -48, "speed ×2, reversed")
        eq(protocolButton(0), 0, "left")
        eq(protocolButton(1), 2, "right")
        eq(protocolButton(2), 1, "middle")
        eq(protocolButton(3), 3, "back")
        eq(protocolButton(4), 4, "forward")
        eq(protocolButton(5), nil, "others ignored")
    }

    section("pointer geometry") {
        // 2560×1440 stream in a 1000×700 pt view on a Retina display: letterboxed top/bottom.
        let r = VideoGeometry.videoRect(mode: .fit, stream: CGSize(width: 2560, height: 1440),
                                        bounds: CGSize(width: 1000, height: 700), backingScale: 2, pointer: nil)
        eq(r.width, 1000, "fit width")
        eq(r.height, 562.5, "fit height (device-pixel aligned)")
        eq(r.minY, 69, "centred vertically")
        let p = VideoGeometry.streamPoint(CGPoint(x: 500, y: 69 + 281.25), videoRect: r, streamWidth: 2560, streamHeight: 1440)
        eq(p.x, 1280, "centre x")
        eq(p.y, 720, "centre y")
        let tl = VideoGeometry.streamPoint(CGPoint(x: -5, y: 10), videoRect: r, streamWidth: 2560, streamHeight: 1440)
        eq(tl.x, 0, "clamped left")
        eq(tl.y, 0, "clamped top (letterbox)")
        let br = VideoGeometry.streamPoint(CGPoint(x: 1000, y: 700), videoRect: r, streamWidth: 2560, streamHeight: 1440)
        eq(br.x, 2559, "clamped right")
        eq(br.y, 1439, "clamped bottom")

        // Actual pixels: 2560×1440 at 2× = 1280×720 pt in a 1000×800 view: pans horizontally, centred vertically.
        let bounds = CGSize(width: 1000, height: 800)
        for x in [0.0, 250, 500, 999] {
            let a = VideoGeometry.videoRect(mode: .actual, stream: CGSize(width: 2560, height: 1440), bounds: bounds,
                                            backingScale: 2, pointer: CGPoint(x: x, y: 400))
            eq(a.width, 1280, "actual width")
            eq(a.minY, 40, "centred vertically")
            let q = VideoGeometry.streamPoint(CGPoint(x: x, y: 400), videoRect: a, streamWidth: 2560, streamHeight: 1440)
            check(abs(q.x - Int(x * 2.56)) <= 1, "panned mapping at x=\(x): \(q.x)")
        }
        let modes = [DisplayMode(3840, 2160), DisplayMode(2560, 1440), DisplayMode(1920, 1200), DisplayMode(1920, 1080), DisplayMode(1280, 720)]
        eq(DisplayMode.bestFor(window: CGSize(width: 1920, height: 1200), among: modes), DisplayMode(1920, 1200), "16:10 window → 16:10")
        eq(DisplayMode.bestFor(window: CGSize(width: 2560, height: 1600), among: modes), DisplayMode(2560, 1440), "area outweighs a small aspect difference")
        eq(DisplayMode.bestFor(window: CGSize(width: 2000, height: 1125), among: modes), DisplayMode(1920, 1080), "16:9 window")
        eq(DisplayMode.bestFor(window: CGSize(width: 100, height: 100), among: modes), nil, "nothing fits")
    }
}
