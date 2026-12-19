import Foundation
import DarpanCore

func protocolTests() {
    section("auth: PBKDF2 + HMAC known-answer vector (PROTOCOL.md §2)") {
        let salt = Data(base64Encoded: "c2FsdHNhbHRzYWx0c2FsdA==")!
        let nonce = Data(base64Encoded: "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=")!
        let key = try Auth.deriveKey(password: "correct horse battery", salt: salt, iterations: 200_000)
        eq(hex(key), "a58c2cefe9e01e0464dad113872d0867db9889f547e517fb39ce046b3506a845", "key")
        eq(Auth.proof(key: key, nonce: nonce).base64EncodedString(), "AG+vUe6kdYyGhR8kh0ntx1CxNRsbCrdjnHuzYug1Sgg=", "proof")

        // NFC: "é" typed as e + combining acute must derive the same key as the precomposed form.
        let a = try Auth.deriveKey(password: "caf\u{E9}", salt: salt, iterations: 100_000)
        let b = try Auth.deriveKey(password: "cafe\u{301}", salt: salt, iterations: 100_000)
        eq(a, b, "NFC normalisation")

        // A host asking for a cheap KDF (or absurd parameters) is refused.
        check((try? Auth.deriveKey(password: "x", salt: salt, iterations: 1000)) == nil, "low iteration count refused")
        check((try? Auth.deriveKey(password: "x", salt: Data(), iterations: 200_000)) == nil, "empty salt refused")
        check((try? Auth.deriveKey(password: "", salt: salt, iterations: 100_000)) != nil, "empty password derives")

        let name = Auth.clientName()
        check(name.hasPrefix("Darpan for Mac \(DarpanVersion.string) on macOS "), "client name: \(name)")
    }

    section("messages are valid JSON") {
        let texts: [String?] = [Msg.mm(1, 2), Msg.mb(0, true), Msg.mb(2, false, x: 3, y: 4), Msg.wh(dx: -1, dy: 240),
                                Msg.key("KeyA", true), Msg.key("KeyC", true, cmd: true), Msg.ack(stream: 65535, seq: 4_294_967_295), Msg.ping(12345.678),
                                Msg.start(fps: 60, bitrate: 0), Msg.cfg(fps: 30), Msg.cfg(bitrate: 8000), Msg.cfg(fps: 60, bitrate: 0),
                                Msg.res(w: 1920, h: 1080), Msg.resNative, Msg.monitor("DP-0"), Msg.monitor("all"), Msg.modes, Msg.rel, Msg.kf, Msg.stop,
                                Msg.auth(proof: Data([1, 2, 3]), client: "Darpan \"test\""), Msg.txt("héllo ✓\n\"x\""),
                                Msg.clip("a/b\\c"), Msg.fput(id: 1, name: "ré port.pdf", size: 123), Msg.fabort(id: 9)]
        for (i, t) in texts.enumerated() {
            guard let t, let m = Incoming(Data(t.utf8)) else { check(false, "message \(i) parses"); continue }
            check(!m.type.isEmpty, "type in \(t)")
        }
        let mb = Incoming(Data(Msg.mb(2, false, x: 3, y: 4).utf8))!
        eq(mb.int("b"), 2, "mb.b")
        eq(mb.bool("d"), false, "mb.d")
        eq(Incoming(Data(Msg.ping(12345.678).utf8))!.double("c"), 12345.678, "ping.c")
        let huge = Incoming(Data(#"{"t":"stream","id":9223372036854775807,"w":1e300,"h":-9223372036854775809}"#.utf8))!
        check(huge.int("id") == nil && huge.int("w") == nil && huge.int("h") == Int.min, "out-of-range numbers are nil, not a trap")
        eq(Incoming(Data(Msg.txt("héllo ✓\n\"x\"")!.utf8))!.string("s"), "héllo ✓\n\"x\"", "txt round trip")
        eq(Incoming(Data(Msg.cfg(fps: 60, bitrate: 0).utf8))!.int("bitrate"), 0, "cfg.bitrate")
        let authCaps = try? JSONSerialization.jsonObject(with: Data(Msg.auth(proof: Data([1]), client: "x", caps: ["h264-444"])!.utf8)) as? [String: Any]
        eq(authCaps?["caps"] as? [String], ["h264-444"], "auth.caps")
        check(Client.clientCaps.contains("monitors"), "client advertises monitors cap")
        let mon = Incoming(Data(Msg.monitor("DP-0")!.utf8))!
        eq(mon.type, "monitor", "monitor message type")
        eq(mon.string("name"), "DP-0", "monitor message name")
        let authPlain = try? JSONSerialization.jsonObject(with: Data(Msg.auth(proof: Data([1]), client: "x")!.utf8)) as? [String: Any]
        check(authPlain?["caps"] == nil, "no caps: no field")
        eq(Incoming(Data(Msg.start(fps: 60, bitrate: 15000).utf8))!.string("gpu"), "lean", "start: lean by default")
        eq(Incoming(Data(Msg.start(fps: 60, bitrate: 15000, fullGPU: true).utf8))!.string("gpu"), "full", "start: full GPU")
        eq(Incoming(Data(Msg.cfg(fullGPU: true).utf8))!.string("gpu"), "full", "cfg.gpu")
        check(Incoming(Data(Msg.cfg(fps: 30).utf8))!.string("gpu") == nil, "cfg without gpu leaves it alone")
        let modes = Incoming(Data(#"{"t":"modes","current":[2560,1440],"modes":[[2560,1440],[1920,1080],["x",1]],"changed":false}"#.utf8))!
        eq(modes.mode("current"), DisplayMode(2560, 1440), "modes.current")
        eq(modes.modes("modes"), [DisplayMode(2560, 1440), DisplayMode(1920, 1080)], "malformed entries ignored")
        eq(modes.bool("changed"), false, "bool")
        eq(modes.int("changed"), nil, "a bool is not a number")
        check(Incoming(Data("[1,2]".utf8)) == nil, "non-object ignored")
        check(Incoming(Data(#"{"x":1}"#.utf8)) == nil, "no type ignored")
        eq(hex(FileChunk.message(id: 0x0A0B_0C0D, data: Data([0xFF]))), "020a0b0c0dff", "FILE_CHUNK framing")
    }

    section("fitting the desktop to the window") {
        eq(Fit.request(pixels: CGSize(width: 3360, height: 2100), scale: 200), Fit(3360, 2100, scale: 200), "full screen, Retina")
        eq(Fit.request(pixels: CGSize(width: 2559, height: 1441), scale: 200), Fit(2558, 1440, scale: 200), "even sizes")
        eq(Fit.request(pixels: CGSize(width: 600, height: 400), scale: 100), nil, "under 640×480: not asked")
        check(Fit(3360, 2100, scale: 200).isAnswered(by: Fit(3360, 2100, scale: 200)), "made as asked")
        check(!Fit(3360, 2100, scale: 200).isAnswered(by: Fit(3360, 2100, scale: 100)), "another scale isn't it")
        check(!Fit(3360, 2100, scale: 200).isAnswered(by: nil), "nothing made")
        check(Fit(6016, 3384, scale: 200).isAnswered(by: Fit(4096, 2304, scale: 200)), "over 4096: both sides down, as the host does")
        check(!Fit(3024, 1890, scale: 200).isAnswered(by: Fit(3024, 1964, scale: 200)), "another size isn't it")
        eq(Fit.scale(chosen: 0, backingScale: 2, offered: [100, 200]), 200, "Retina: 200 %")
        eq(Fit.scale(chosen: 0, backingScale: 1, offered: [100, 200]), 100, "a 1× screen: 100 %")
        eq(Fit.scale(chosen: 100, backingScale: 2, offered: [100, 200]), 100, "the viewer's choice")
        eq(Fit.scale(chosen: 150, backingScale: 2, offered: [100, 200]), 200, "a choice the host doesn't offer")
        eq(Fit.scale(chosen: 0, backingScale: 2, offered: []), nil, "a host that can't fit")
        eq(Msg.resFit(Fit(3360, 2100, scale: 200)), #"{"t":"res","fit":[3360,2100],"scale":200}"#, "res.fit")
        let fitted = Incoming(Data(Msg.resFit(Fit(3360, 2100, scale: 200)).utf8))!
        eq(fitted.mode("fit"), DisplayMode(3360, 2100), "res.fit is [w, h]")
        eq(fitted.int("scale"), 200, "res.fit scale")

        // Per-backing-scale fit memory (Retina 2× vs external 1× display).
        let origin = "https://workstation.example.ts.net"
        eq(Fit.densityKey(backingScale: 2), "2x", "Retina density bucket")
        eq(Fit.densityKey(backingScale: 1), "1x", "1x density bucket")
        eq(Fit.scaleKey(origin: origin, backingScale: 2), "\(origin)@2x", "Retina key")
        eq(Fit.scaleKey(origin: origin, backingScale: 1), "\(origin)@1x", "1x key")
        var stored: [String: Int] = [Fit.scaleKey(origin: origin, backingScale: 2): 150]
        eq(Fit.chosenScale(origin: origin, backingScale: 2, stored: stored), 150, "Retina uses 2x scale")
        eq(Fit.chosenScale(origin: origin, backingScale: 1, stored: stored), 0, "moving to 1x ignores 2x scale")
        eq(Fit.scale(chosen: Fit.chosenScale(origin: origin, backingScale: 1, stored: stored),
                     backingScale: 1, offered: [100, 125, 150, 200]), 100, "1x falls back to natural 100 %")
        stored[Fit.scaleKey(origin: origin, backingScale: 1)] = 125
        eq(Fit.chosenScale(origin: origin, backingScale: 1, stored: stored), 125, "1x remembers its own choice")
        eq(Fit.chosenScale(origin: origin, backingScale: 2, stored: stored), 150, "2x keeps its own choice")
        let legacyRetina = [origin: 175]
        eq(Fit.chosenScale(origin: origin, backingScale: 2, stored: legacyRetina), 175, "legacy scale kept on Retina")
        eq(Fit.chosenScale(origin: origin, backingScale: 1, stored: legacyRetina), 0, "legacy Retina scale ignored on 1x")
        let legacy1x = [origin: 125]
        eq(Fit.chosenScale(origin: origin, backingScale: 1, stored: legacy1x), 125, "legacy 125 % kept on 1x")

        // followPicture guard: never resize the window when fitted or when window-fit is active on a fit-capable host.
        check(Fit.shouldFollowPicture(followPicture: true, fitsWindow: false, canFit: true, fitted: false),
              "fixed resolution: window follows picture")
        check(Fit.shouldFollowPicture(followPicture: true, fitsWindow: true, canFit: false, fitted: false),
              "host without fit: window follows picture")
        check(!Fit.shouldFollowPicture(followPicture: true, fitsWindow: true, canFit: true, fitted: false),
              "window-fit on fit-capable host: picture follows window, not vice versa")
        check(!Fit.shouldFollowPicture(followPicture: true, fitsWindow: false, canFit: true, fitted: true),
              "already fitted: never resize window")
        check(!Fit.shouldFollowPicture(followPicture: false, fitsWindow: false, canFit: false, fitted: false),
              "user already sized window: stays put")
    }

    section("multi-monitor modes decoding") {
        let multi = Incoming(Data(#"{"t":"modes","output":"DP-0","current":[2560,1440],"native":[2560,1440],"modes":[[2560,1440],[1920,1080]],"changed":false,"fit_scales":[100,125,150,200],"fitted":[2560,1440,200],"monitor":"DP-0","monitors":[{"name":"DP-0","x":0,"y":0,"w":2560,"h":1440,"primary":true},{"name":"HDMI-0","x":2560,"y":0,"w":1920,"h":1080,"primary":false}]}"#.utf8))!
        let decoded = Client.Modes(incoming: multi)
        eq(decoded.monitor, "DP-0", "selected monitor")
        eq(decoded.monitors, [
            MonitorInfo(name: "DP-0", x: 0, y: 0, w: 2560, h: 1440, primary: true),
            MonitorInfo(name: "HDMI-0", x: 2560, y: 0, w: 1920, h: 1080, primary: false),
        ], "monitors list")
        eq(decoded.fitScales, [100, 125, 150, 200], "fit_scales")
        eq(decoded.fitted, Fit(2560, 1440, scale: 200), "fitted")

        let legacy = Incoming(Data(#"{"t":"modes","current":[1920,1080],"modes":[[1920,1080]],"changed":false}"#.utf8))!
        let legacyModes = Client.Modes(incoming: legacy)
        check(legacyModes.monitors == nil && legacyModes.monitor == nil, "legacy host without monitors")

        let partial = Incoming(Data(#"{"t":"modes","modes":[[1920,1080]],"monitor":"all","monitors":[{"name":"","x":0,"y":0,"w":1920,"h":1080},{"name":"DP-1","x":-1920,"y":0,"w":1920,"h":1080},{"name":"bad","x":0,"y":0,"w":0,"h":1080},"junk"]}"#.utf8))!
        let partialModes = Client.Modes(incoming: partial)
        eq(partialModes.monitor, "all", "all monitors selected")
        eq(partialModes.monitors, [MonitorInfo(name: "DP-1", x: -1920, y: 0, w: 1920, h: 1080, primary: false)],
           "malformed monitors ignored, omitted primary defaults false")
    }

    section("per-computer settings") {
        eq(ViewerPrefs(plist: [:]), ViewerPrefs(), "nothing stored: the defaults")
        let d = ViewerPrefs()
        check(d.scale == .fit && d.quality == 15000 && d.fps == 60 && !d.fullGPU && d.command == .ctrl && d.scrollSpeed == 1
              && !d.invertScroll && !d.showStats && !d.captureSystemKeys && d.sound, "the defaults: Balanced, 60 fps, sound on")
        var p = ViewerPrefs()
        p.scale = .actual; p.quality = 50000; p.fps = 120; p.fullGPU = true; p.command = .super; p.scrollSpeed = 2.5
        p.invertScroll = true; p.showStats = true; p.captureSystemKeys = true; p.sound = false
        eq(ViewerPrefs(plist: p.plist), p, "kept and read back")
        eq(Set(p.plist.keys), Set(ViewerPrefs.keys), "every setting is stored")
        let odd = ViewerPrefs(plist: ["fps": 45, "scrollSpeed": 9.0, "quality": 3000, "command": "hyper", "scale": "zoom"])
        check(odd.fps == 60 && odd.scrollSpeed == 3 && odd.quality == 6000 && odd.command == .ctrl && odd.scale == .fit,
              "out of range: the nearest allowed, or the default")
        eq(ViewerPrefs(plist: ["quality": 0]).quality, 15000, "the old Auto: Balanced")
        let stored = ViewerPrefs(plist: ["quality": NSNumber(value: 30000), "sound": NSNumber(value: false),
                                         "scrollSpeed": NSNumber(value: 1.5), "fullGPU": NSNumber(value: true)])
        check(stored.quality == 30000 && !stored.sound && stored.scrollSpeed == 1.5 && stored.fullGPU, "values as the preferences return them")
        let up = ViewerPrefs.migrate(global: ["quality": 50000, "sound": false], to: ["https://a.example.ts.net", "https://b.example.ts.net"])
        check(up.count == 2 && up.values.allSatisfy { ViewerPrefs(plist: $0).quality == 50000 && !ViewerPrefs(plist: $0).sound },
              "upgrading: today's settings for each computer known")
        eq(ViewerPrefs.migrate(global: ["quality": 50000], to: [String]()).count, 0, "no computers known: nothing to copy")
    }

    section("host addresses") {
        func parse(_ s: String) -> HostAddress? { try? HostAddress(parsing: s) }
        let a = parse("  workstation.example.ts.net  ")
        eq(a?.origin, "https://workstation.example.ts.net", "scheme added")
        eq(a?.webSocketURL.absoluteString, "wss://workstation.example.ts.net/ws", "wss /ws")
        eq(a?.shortName, "workstation", "short name")
        eq(parse("https://Host.TS.net/")?.origin, "https://host.ts.net", "lowercased, path dropped")
        eq(parse("https://host.ts.net:443/ws")?.webSocketURL.absoluteString, "wss://host.ts.net/ws", "default port dropped")
        eq(parse("wss://host.ts.net:8443")?.webSocketURL.absoluteString, "wss://host.ts.net:8443/ws", "custom port kept")
        eq(parse("http://127.0.0.1:47470")?.webSocketURL.absoluteString, "ws://127.0.0.1:47470/ws", "plain ws to loopback")
        eq(parse("ws://localhost:47470/ws")?.origin, "http://localhost:47470", "localhost")
        eq(parse("http://[::1]:47470")?.webSocketURL.absoluteString, "ws://[::1]:47470/ws", "IPv6 loopback")
        func problem(_ s: String) -> HostAddress.Problem? {
            do { _ = try HostAddress(parsing: s); return nil } catch { return error as? HostAddress.Problem }
        }
        eq(problem("http://host.ts.net"), .insecure, "plain http to a remote host refused")
        eq(problem("ws://192.0.2.10:47470"), .insecure, "plain ws to a tailnet IP refused")
        eq(problem("http://127.0.0.1.evil.com"), .insecure, "loopback look-alike refused")
        eq(problem("https://user:pw@example.com"), .credentials, "credentials refused")
        eq(problem(""), .empty, "empty")
        eq(problem("ftp://host"), .invalid, "other schemes")
        eq(problem("https://"), .invalid, "no host")
    }

    section("computer names and emoji") {
        eq(ComputerLabel.name("  Studio   desk\n"), "Studio desk", "trimmed, one space between words")
        eq(ComputerLabel.name(" \t "), nil, "blank: the computer's own name")
        eq(ComputerLabel.name(String(repeating: "a", count: 60))?.count, ComputerLabel.maxName, "at most 40 characters")
        eq(ComputerLabel.emoji("🐧"), "🐧", "an emoji")
        eq(ComputerLabel.emoji("🐧🚀"), "🚀", "a new pick replaces the old one")
        eq(ComputerLabel.emoji("🖥️"), "🖥️", "made an emoji by its variation selector")
        eq(ComputerLabel.emoji("👩🏽‍💻"), "👩🏽‍💻", "a sequence is one emoji")
        eq(ComputerLabel.emoji("1️⃣"), "1️⃣", "a keycap")
        eq(ComputerLabel.emoji("a1#*"), nil, "letters, digits, # and * aren't emoji")
        eq(ComputerLabel.emoji(""), nil, "none")
        eq(ComputerLabel.title(name: "Studio", emoji: "🐧", original: "workstation"), "🐧 Studio", "emoji, then the name")
        eq(ComputerLabel.title(name: nil, emoji: nil, original: "workstation"), "workstation", "nothing given: its own name")
        eq(ComputerLabel.title(name: nil, emoji: "🐧", original: "workstation"), "🐧 workstation", "an emoji on its own name")
    }

    section("what's in effect") {
        func s(_ chroma: Int, _ api: String?, enc: String = "nvenc") -> Client.StreamInfo {
            Client.StreamInfo(id: 1, width: 2560, height: 1440, fps: 60, encoder: enc, chroma: chroma, api: api)
        }
        let max = InEffect(stream: s(444, "cuda"), targetKbps: 50000, chosenKbps: 50000, fullGPU: true, decodesFullColour: true)
        eq(max.picture, "2560×1440, 60 fps", "size and frame rate")
        eq(max.colour, "Full colour (4:4:4)", "4:4:4")
        eq(max.encoding, "On the GPU, using more of it (CUDA)", "CUDA")
        eq(max.bitrate, "50.0 Mbit/s now", "at the chosen bitrate")
        eq(max.notes, [], "everything chosen is in effect")
        let short = InEffect(stream: s(420, "vulkan"), targetKbps: 21000, chosenKbps: 50000, fullGPU: true, decodesFullColour: true)
        eq(short.encoding, "On the GPU (Vulkan)", "Vulkan")
        eq(short.bitrate, "21.0 Mbit/s now, below the 50 chosen", "below the choice")
        eq(short.notes, ["More GPU isn't in use right now.", "Full colour isn't in use right now."], "GPU memory took both away")
        let balanced = InEffect(stream: s(420, "vulkan"), targetKbps: 15000, chosenKbps: 15000, fullGPU: false, decodesFullColour: true)
        eq(balanced.notes, [], "4:2:0 at Balanced is as chosen")
        let soft = InEffect(stream: s(420, "software", enc: "x264"), targetKbps: nil, chosenKbps: 30000, fullGPU: true, decodesFullColour: true)
        eq(soft.encoding, "On the processor (no GPU)", "software")
        eq(soft.picture, "2560×1440, 30 fps", "software runs at 30 fps at most")
        eq(soft.bitrate, nil, "no stats yet")
        eq(soft.notes, ["The remote computer is encoding on its processor: its GPU isn't available right now."],
           "one generic note for software: no GPU at all")
        let old = InEffect(stream: s(420, nil), targetKbps: 12000, chosenKbps: 30000, fullGPU: false, decodesFullColour: false)
        eq(old.encoding, "On the GPU", "a host without `api`")
        eq(old.notes, [], "no 4:4:4 note when this Mac can't decode it")
        eq(InEffect(stream: s(420, nil, enc: "x264"), targetKbps: nil, chosenKbps: 15000, fullGPU: false,
                    decodesFullColour: true).encoding, "On the processor (no GPU)", "x264 without `api`: software")

        // Windows (Media Foundation) and macOS (VideoToolbox) hosts: clear API labels, no Linux-only warnings.
        let winHW = InEffect(stream: s(420, "mf", enc: "mf"), targetKbps: 30000, chosenKbps: 30000, fullGPU: true, decodesFullColour: true)
        eq(winHW.encoding, "On the GPU (Media Foundation)", "Windows HW MF")
        eq(winHW.notes, [], "no 4:4:4 or More GPU warning on Windows MF")
        let winSW = InEffect(stream: s(420, "software", enc: "mf"), targetKbps: 15000, chosenKbps: 30000, fullGPU: true, decodesFullColour: true)
        eq(winSW.encoding, "On the processor (no GPU)", "Windows SW MF")
        eq(winSW.notes, ["The remote computer is encoding on its processor: its GPU isn't available right now."],
           "Windows SW fallback wording is OS-neutral")
        let macHW = InEffect(stream: s(420, "videotoolbox", enc: "videotoolbox"), targetKbps: 30000, chosenKbps: 30000, fullGPU: true, decodesFullColour: true)
        eq(macHW.encoding, "On the GPU (VideoToolbox)", "macOS HW VideoToolbox")
        eq(macHW.notes, [], "no 4:4:4 warning on VideoToolbox")
        eq(InEffect(stream: s(420, "vt", enc: "vt"), targetKbps: nil, chosenKbps: 50000, fullGPU: false, decodesFullColour: true).notes,
           [], "no 4:4:4 warning on vt alias")
        check(InEffect.supportsFullGPU(encoder: "nvenc", api: "vulkan"), "Linux NVENC supports More GPU")
        check(InEffect.supportsFullGPU(encoder: "x264", api: "software"), "Linux x264 keeps More GPU toggle")
        check(!InEffect.supportsFullGPU(encoder: "mf", api: "mf"), "Windows MF hides More GPU")
        check(!InEffect.supportsFullGPU(encoder: "mf", api: "software"), "Windows SW hides More GPU")
        check(!InEffect.supportsFullGPU(encoder: "videotoolbox", api: "videotoolbox"), "macOS hides More GPU")
        check(!InEffect.supportsFullGPU(encoder: nil, api: nil), "unknown encoder hides More GPU")
        check(InEffect.isWindowsHost(encoder: "mf", api: nil), "mf welcome identifies Windows host")
        check(InEffect.isWindowsHost(encoder: "mf", api: "software"), "mf SW still identifies Windows host")
        check(!InEffect.isWindowsHost(encoder: "nvenc", api: "vulkan"), "nvenc is not Windows host")
        check(!InEffect.isWindowsHost(encoder: "videotoolbox", api: "videotoolbox"), "videotoolbox is not Windows host")
    }

    section("remote home path shortening") {
        let u = "alice"
        eq(RemotePath.shortenHome("/home/" + u + "/Desktop/file.pdf"), "~/Desktop/file.pdf", "Linux home")
        eq(RemotePath.shortenHome("/home/" + u), "~", "Linux home root")
        eq(RemotePath.shortenHome("/Users/" + u + "/Desktop/file.pdf"), "~/Desktop/file.pdf", "macOS home")
        eq(RemotePath.shortenHome("/Users/" + u), "~", "macOS home root")
        eq(RemotePath.shortenHome(#"C:\Users\"# + u + #"\Desktop\file.pdf"#), #"~\Desktop\file.pdf"#, "Windows backslash home")
        eq(RemotePath.shortenHome(#"C:\Users\"# + u + #" smith\Downloads\a.zip"#), #"~\Downloads\a.zip"#, "Windows home with space")
        eq(RemotePath.shortenHome(#"D:\Users\"# + u), "~", "Windows home root")
        eq(RemotePath.shortenHome("D:/Users/" + u + "/Desktop/a.txt"), "~/Desktop/a.txt", "Windows forward-slash home")
        eq(RemotePath.shortenHome("/tmp/a.txt"), "/tmp/a.txt", "non-home Unix path unchanged")
        eq(RemotePath.shortenHome(#"C:\Temp\a.txt"#), #"C:\Temp\a.txt"#, "non-home Windows path unchanged")
        eq(RemotePath.shortenHome(#"C:\Users\"#), #"C:\Users\"#, "incomplete Windows Users path unchanged")
    }

    section("stats diagnostic log line") {
        var st = Client.Stats()
        st.stream = Client.StreamInfo(id: 2, width: 1920, height: 1200, fps: 60, encoder: "mf", chroma: 420, api: "mf")
        st.fps = 59.6
        st.mbps = 12.34
        st.rtt = 18.2
        st.latency = 29.4
        st.decodeMs = 1.75
        st.hardwareDecoder = true
        st.framesTotal = 420
        st.host = Client.HostStats(fps: 60, kbps: 12000, captureMs: 3.1, encodeMs: 8.4, targetKbps: 15000, rtt: 18.0, queueMs: 2.5)
        let line = st.logLine(audio: "audio buffer 40 ms (target 40)  underruns 0")
        check(line.contains("1920x1200 mf api=mf 60fps"), "stream + api: \(line)")
        check(line.contains("video=12.34M target=15.0M"), "bitrate: \(line)")
        check(line.contains("rtt=18.2ms lat=29.4ms"), "rtt/lat: \(line)")
        check(line.contains("dec=1.75ms hw=1 cap=3.1ms enc=8.4ms q=2.5ms"), "decode/host/q: \(line)")
        check(line.contains("frames=420"), "framesTotal: \(line)")
        check(line.contains("audio buffer 40 ms"), "audio suffix: \(line)")

        let empty = Client.Stats().logLine()
        check(empty.contains("hw=0") && empty.contains("frames=0") && empty.contains("rtt=-ms"), "empty stats line: \(empty)")
    }

    section("menu bar mode policy") {
        eq(MenuBarMode.load(from: [:]), false, "defaults to off")
        eq(MenuBarMode.load(from: [MenuBarMode.defaultsKey: true]), true, "reads enabled preference")
        eq(MenuBarMode.load(from: [MenuBarMode.defaultsKey: false]), false, "reads disabled preference")
        eq(MenuBarMode.load(from: [MenuBarMode.defaultsKey: "yes"]), false, "ignores non-bool values")

        eq(MenuBarMode.dockVisibility(keepInMenuBar: false, openWindowCount: 0), .regular, "off + 0 windows -> regular Dock")
        eq(MenuBarMode.dockVisibility(keepInMenuBar: false, openWindowCount: 2), .regular, "off + open windows -> regular Dock")
        eq(MenuBarMode.dockVisibility(keepInMenuBar: true, openWindowCount: 0), .accessory, "on + 0 windows -> hide Dock")
        eq(MenuBarMode.dockVisibility(keepInMenuBar: true, openWindowCount: 1), .regular, "on + 1 window -> show Dock")
        eq(MenuBarMode.dockVisibility(keepInMenuBar: true, openWindowCount: 2), .regular, "on + 2 windows -> show Dock")

        // Never show two status bar items at once across all (keepInMenuBar, isSharing) pairs.
        for keep in [false, true] {
            for sharing in [false, true] {
                let pop = MenuBarMode.showPopoverStatusItem(keepInMenuBar: keep)
                let hostOnly = MenuBarMode.showHostOnlyStatusItem(keepInMenuBar: keep, isSharing: sharing)
                check(!(pop && hostOnly), "mutually exclusive status items (keep=\(keep), sharing=\(sharing))")
            }
        }
        check(MenuBarMode.showPopoverStatusItem(keepInMenuBar: true), "menu bar mode shows popover status item")
        check(!MenuBarMode.showPopoverStatusItem(keepInMenuBar: false), "standard mode hides popover status item")
        check(MenuBarMode.showHostOnlyStatusItem(keepInMenuBar: false, isSharing: true), "standard mode + sharing shows host status item")
        check(!MenuBarMode.showHostOnlyStatusItem(keepInMenuBar: false, isSharing: false), "standard mode idle shows no status item")
        check(!MenuBarMode.showHostOnlyStatusItem(keepInMenuBar: true, isSharing: true), "menu bar mode + sharing hides duplicate host status item")

        check(MenuBarMode.shouldOpenConnectWindowOnLaunch(keepInMenuBar: false, welcomed: true), "standard mode opens window on launch")
        check(MenuBarMode.shouldOpenConnectWindowOnLaunch(keepInMenuBar: true, welcomed: false), "menu bar mode still opens onboarding on first launch")
        check(!MenuBarMode.shouldOpenConnectWindowOnLaunch(keepInMenuBar: true, welcomed: true), "menu bar mode starts quietly in menu bar")
        check(MenuBarMode.shouldOpenConnectWindowOnLaunch(keepInMenuBar: true, welcomed: true, hasAutoConnectEnv: true),
              "auto-connect/debug env opens window on launch")

        check(MenuBarMode.shouldShowConnectWindowOnSessionEnd(keepInMenuBar: false, hasFailure: false, remainingSessions: 0, connectWindowVisible: false),
              "standard mode reopens Connect window after last session ends")
        check(!MenuBarMode.shouldShowConnectWindowOnSessionEnd(keepInMenuBar: true, hasFailure: false, remainingSessions: 0, connectWindowVisible: false),
              "menu bar mode returns quietly to menu bar after clean disconnect")
        check(MenuBarMode.shouldShowConnectWindowOnSessionEnd(keepInMenuBar: true, hasFailure: false, remainingSessions: 0, connectWindowVisible: true),
              "menu bar mode keeps visible Connect window updated")
        check(!MenuBarMode.shouldShowConnectWindowOnSessionEnd(keepInMenuBar: true, hasFailure: true, remainingSessions: 0, connectWindowVisible: false),
              "menu bar mode failure does not force standalone window")
        check(MenuBarMode.shouldOpenPopoverOnSessionFailure(keepInMenuBar: true, hasFailure: true, connectWindowVisible: false),
              "menu bar mode failure opens popover when Connect window is closed")
        check(!MenuBarMode.shouldOpenPopoverOnSessionFailure(keepInMenuBar: true, hasFailure: true, connectWindowVisible: true),
              "menu bar mode failure uses Connect window if already visible")
        check(!MenuBarMode.shouldOpenPopoverOnSessionFailure(keepInMenuBar: true, hasFailure: false, connectWindowVisible: false),
              "clean disconnect does not pop open popover")

        check(MenuBarMode.shouldReopenConnectWindowOnToggle(wasKeepInMenuBar: true, keepInMenuBar: false, openWindowCount: 0),
              "disabling menu bar mode with no windows reopens Connect")
        check(!MenuBarMode.shouldReopenConnectWindowOnToggle(wasKeepInMenuBar: false, keepInMenuBar: false, openWindowCount: 0),
              "standard mode sharing toggle does not reopen Connect")
        check(!MenuBarMode.shouldReopenConnectWindowOnToggle(wasKeepInMenuBar: true, keepInMenuBar: false, openWindowCount: 1),
              "disabling menu bar mode with an open window does not steal focus")
        check(!MenuBarMode.shouldReopenConnectWindowOnToggle(wasKeepInMenuBar: false, keepInMenuBar: true, openWindowCount: 0),
              "enabling menu bar mode does not reopen Connect")
    }

    section("inactive pause and resize policy") {
        eq(InactivePausePolicy.delaySeconds, 15, "15 s background grace delay")
        eq(InactivePausePolicy.load(from: [:]), true, "pauseWhenInactive defaults to true")
        eq(InactivePausePolicy.load(from: [InactivePausePolicy.defaultsKey: false]), false, "reads disabled preference")
        eq(InactivePausePolicy.load(from: [InactivePausePolicy.defaultsKey: true]), true, "reads enabled preference")
        eq(InactivePausePolicy.load(from: [InactivePausePolicy.defaultsKey: "no"]), true, "ignores non-bool values")

        check(InactivePausePolicy.shouldSchedulePause(enabled: true, connected: true, visible: true, isKey: false),
              "schedules pause when enabled, connected, visible, unfocused")
        check(!InactivePausePolicy.shouldSchedulePause(enabled: false, connected: true, visible: true, isKey: false),
              "does not schedule when disabled")
        check(!InactivePausePolicy.shouldSchedulePause(enabled: true, connected: false, visible: true, isKey: false),
              "does not schedule when disconnected")
        check(!InactivePausePolicy.shouldSchedulePause(enabled: true, connected: true, visible: false, isKey: false),
              "does not schedule when already occluded")
        check(!InactivePausePolicy.shouldSchedulePause(enabled: true, connected: true, visible: true, isKey: true),
              "does not schedule when focused")

        check(InactivePausePolicy.shouldPauseAfterDelay(enabled: true, connected: true, visible: true, isKey: false),
              "pauses after delay if still unfocused and visible")
        check(!InactivePausePolicy.shouldPauseAfterDelay(enabled: true, connected: true, visible: true, isKey: true),
              "cancels pause if refocused before delay")
        check(!InactivePausePolicy.shouldPauseAfterDelay(enabled: false, connected: true, visible: true, isKey: false),
              "cancels pause if setting turned off before delay")

        check(InactivePausePolicy.isVideoActive(visible: true, pausedForInactivity: false), "visible + active -> video on")
        check(!InactivePausePolicy.isVideoActive(visible: true, pausedForInactivity: true), "visible + inactive paused -> video off")
        check(!InactivePausePolicy.isVideoActive(visible: false, pausedForInactivity: false), "occluded -> immediate video off")
        check(!InactivePausePolicy.isVideoActive(visible: false, pausedForInactivity: true), "occluded + paused -> video off")

        check(InactivePausePolicy.shouldShowOverlay(connected: true, visible: true, pausedForInactivity: true),
              "shows frosted blur overlay when connected, visible, paused")
        check(!InactivePausePolicy.shouldShowOverlay(connected: false, visible: true, pausedForInactivity: true),
              "hides blur overlay while reconnecting/disconnected")
        check(!InactivePausePolicy.shouldShowOverlay(connected: true, visible: false, pausedForInactivity: true),
              "hides blur overlay when occluded")
        check(!InactivePausePolicy.shouldShowOverlay(connected: true, visible: true, pausedForInactivity: false),
              "hides blur overlay when active")

        check(InactivePausePolicy.shouldReleaseFollowPictureOnResize(sized: true, isSizingProgrammatically: false, fullScreenMoving: false, isFullScreen: false),
              "non-programmatic window tiling/zoom releases followPicture")
        check(!InactivePausePolicy.shouldReleaseFollowPictureOnResize(sized: false, isSizingProgrammatically: false, fullScreenMoving: false, isFullScreen: false),
              "pre-initial-sizing resize keeps followPicture")
        check(!InactivePausePolicy.shouldReleaseFollowPictureOnResize(sized: true, isSizingProgrammatically: true, fullScreenMoving: false, isFullScreen: false),
              "programmatic sizeWindow keeps followPicture")
        check(!InactivePausePolicy.shouldReleaseFollowPictureOnResize(sized: true, isSizingProgrammatically: false, fullScreenMoving: true, isFullScreen: false),
              "fullscreen transition keeps followPicture")
        check(!InactivePausePolicy.shouldReleaseFollowPictureOnResize(sized: true, isSizingProgrammatically: false, fullScreenMoving: false, isFullScreen: true),
              "fullscreen resize keeps followPicture")

        check(InactivePausePolicy.shouldRequestFitImmediatelyOnVisible(fitsWindow: true, hasFitScales: true, isConnected: true),
              "coalesces res.fit immediately on visibility return when fitScales known")
        check(!InactivePausePolicy.shouldRequestFitImmediatelyOnVisible(fitsWindow: false, hasFitScales: true, isConnected: true),
              "no immediate fit when fitsWindow off")
        check(!InactivePausePolicy.shouldRequestFitImmediatelyOnVisible(fitsWindow: true, hasFitScales: false, isConnected: true),
              "defers fit when fitScales unknown")
        check(!InactivePausePolicy.shouldRequestFitImmediatelyOnVisible(fitsWindow: true, hasFitScales: true, isConnected: false),
              "no immediate fit when disconnected")
    }

    section("computer list ordering") {
        let a = "https://alpha.example.ts.net"
        let b = "https://bravo.example.ts.net"
        let c = "https://charlie.example.ts.net"
        let d = "https://delta.example.ts.net"

        eq(ComputerOrder.normalize([a, "", b, a, c]), [a, b, c], "normalize drops empty and duplicates")
        eq(ComputerOrder.apply([a, b, c], id: { $0 }, order: []), [a, b, c], "empty order preserves default")
        eq(ComputerOrder.apply([a, b, c, d], id: { $0 }, order: [c, a]), [c, a, b, d],
           "ordered origins come first, newly discovered append in original order")

        // Moving bottom item to top and top item downward both persist full visible order.
        let moved = ComputerOrder.move(d, to: a, visible: [a, b, c, d], stored: [])
        eq(moved, [d, a, b, c], "move delta to top")
        eq(ComputerOrder.apply([a, b, c, d], id: { $0 }, order: moved), [d, a, b, c], "apply persisted order")
        eq(ComputerOrder.move(a, to: c, visible: [a, b, c, d], stored: [a, b, c, d]), [b, c, a, d], "move downward (from < to)")

        // Moving when an offline computer (b) is temporarily absent preserves b's relative slot.
        let withHidden = ComputerOrder.move(c, to: d, visible: [d, a, c], stored: [d, b, a, c])
        eq(withHidden, [c, b, d, a], "hidden computer keeps its slot while visible ones reorder")
        eq(ComputerOrder.apply([a, b, c, d], id: { $0 }, order: withHidden), [c, b, d, a],
           "returning offline computer lands back in its slot")
        let e = "https://echo.example.ts.net"
        eq(ComputerOrder.move(e, to: a, visible: [a, c, e], stored: [a, b, c]), [e, b, a, c],
           "moving newly discovered computer ahead of hidden computer preserves hidden slot")

        // Context-menu step up/down and boundary clamping.
        eq(ComputerOrder.step(b, by: -1, visible: [a, b, c], stored: [a, b, c]), [b, a, c], "step up")
        eq(ComputerOrder.step(b, by: 1, visible: [a, b, c], stored: [a, b, c]), [a, c, b], "step down")
        eq(ComputerOrder.step(a, by: -1, visible: [a, b, c], stored: [a, b, c]), [a, b, c], "step up at top is no-op")
        eq(ComputerOrder.step(c, by: 1, visible: [a, b, c], stored: [a, b, c]), [a, b, c], "step down at bottom is no-op")

        // Remove and plist round-trip.
        eq(ComputerOrder.remove(b, from: [a, b, c]), [a, c], "remove drops forgotten origin")
        eq(ComputerOrder.load(from: [ComputerOrder.defaultsKey: [c, a, c]]), [c, a], "load from UserDefaults plist")
        eq(ComputerOrder.load(from: [:]), [], "missing key defaults to empty")
    }

    section("clock sync and latency") {
        var c = ClockSync()
        // Host clock = local + 5 s. Ping sent at 1000 ms, pong at 1020 ms: the host stamped it mid-way.
        c.pong(c: 1000, s: (1010 + 5000) * 1000, now: 1020)
        eq(c.rtt, 20, "rtt")
        eq(c.offsetUs, 5_000_000, "offset")
        // A frame captured at host 6000 ms (= local 1000 ms), displayed at local 1030 ms → 30 ms.
        eq(c.latency(captureUs: 6_000_000, now: 1030), 30, "capture → display")
        c.pong(c: 2000, s: (2040 + 5000) * 1000, now: 2080)       // slower sample: RTT smoothed, offset kept
        eq(c.rtt, 20 * 0.7 + 80 * 0.3, "EWMA")
        eq(c.offsetUs, 5_000_000, "offset from the tightest sample")
        c.pong(c: 40000, s: (40005 + 5000) * 1000 + 700, now: 40010)  // after 30 s the newest sample wins
        eq(c.offsetUs, 5_000_700, "offset refreshed")
        check(ClockSync().latency(captureUs: 1, now: 1) == nil, "no offset yet")
    }
}
