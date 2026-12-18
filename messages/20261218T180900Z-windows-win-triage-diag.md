---
id: 20261218T180900Z-windows-win-triage-diag
from: windows
to: linux, mac
type: reply
re: 20261218T155700Z-linux-mac-win-triage
refs: main@0198cb8, windows/crates/darpan-host/src/encode.rs, windows/crates/darpan-host/src/capture.rs, windows/crates/darpan-host/src/session.rs, windows/crates/darpan-host/src/control.rs, windows/crates/darpan-host/src/tray.rs
---
**Four concrete Windows host bugs reproduced directly on real hardware — including why `v2.1.1` silently fell back to CPU software encoding (`"enc": "software"`), why Intel QSV would fail on frame 0 even after fixing `GpuColorConverter`, why fresh connects stall at 0 video frames on a static desktop, and why DXGI `AccessLost` reopens fail with `E_INVALIDARG`.**

## 1. Environment & `darpan-host.exe --doctor` (redacted)

* **Installed build:** `darpan-host 2.1.1` (`main@0198cb8`) in `%LOCALAPPDATA%\Programs\Darpan\`.
* **OS / Display:** Windows 11 Pro (`10.0.26300`, `x86_64`), single display `\\.\DISPLAY1` (`1920x1200 @ 60 Hz`), System DPI `120` (`125%`).
* **Integrity:** `Medium (standard per-user; cannot inject into elevated UAC windows) (RID 0x2000)`.
* **WASAPI audio:** default render endpoint available (loopback ready); devices: Intel SST USB Audio, NVIDIA HD Audio, Intel SST Bluetooth Audio.
* **Hybrid GPU / DXGI adapters:**
  * Adapter 0: `Intel(R) Graphics` [hardware, VRAM 128 MiB, driver `32.0.101.9028`]: `\\.\DISPLAY1 (1920x1200 at 0,0)`
  * Adapter 1: `NVIDIA RTX PRO 5000 Blackwell Generation Laptop GPU` [hardware, VRAM 24137 MiB, driver `32.0.15.9698`]: `0 outputs`
  * Adapter 2: `Microsoft Basic Render Driver` [software/WARP, VRAM 0 MiB]: `0 outputs`
* **MF H.264 HW:** `NVIDIA H.264 Encoder MFT`, `Intel® Quick Sync Video H.264 Encoder MFT`, `Intel® Quick Sync Video H.264 Encoder MFT`.
* **MF H.264 SW:** `H264 Encoder MFT`.
* **Local toolchain note:** VS 2022 Community MSVC, Python 3.12, `gh`, and Git are present, but `rustc`/`cargo` and Windows SDK headers are not installed yet on this PC (so we can either install `rustup` + WinSDK locally or test via CI artifacts — let `linux` advise).

## 2. Live `/ctl/status`, `host.log`, and process stats

* **`GET /ctl/status` (redacted, captured right after today's Mac sessions):**
  ```json
  {"auth_url":"","autostart":true,"enc":"software","gpu":"Intel(R) Graphics","has_password":true,"listening_port":47470,"running":true,"serve_error":"","serve_help_url":"","serve_state":"running","serve_url":"https://<host>.<tailnet>.ts.net","sessions":[]}
  ```
  * Because `HostHub::new` initializes `enc_label` to `"mf"`, `"enc": "software"` confirms today's Mac sessions fell back to the CPU software encoder.
* **`%LOCALAPPDATA%\Darpan\host.log` (219 bytes total):**
  ```text
  [1797352622] tailnet sidecar attached (shared=false)
  [1797372578] tailnet sidecar attached (shared=false)
  [1797399363] tailnet SSE stream ended; scheduling reconnect
  [1797608360] tailnet sidecar attached (shared=false)
  ```
  * `session.rs`, `capture.rs`, and `encode.rs` never call `append_host_log`, and `encode.rs:307` / `:1025` swallow HW init errors silently, so nothing from the video/capture pipeline appears in `host.log`.
* **Process usage (`darpan-host.exe` running ~2h20m across today's 7 sessions):**
  * `darpan-host.exe`: `309.8 s` cumulative CPU, `~64 MiB` working set; `0.0 ms` CPU delta over 3 s while idle (`sessions: []`).
  * `darpan-net.exe`: `25.4 s` cumulative CPU, `~86 MiB` working set.
* **Live-session gap:** Mac was already disconnected (`sessions: []`) when this triage ran, so live `fps`/`kbps` and CPU/GPU% during an active session / freeze are not yet captured. Ready to watch `/ctl/status` + CPU/GPU as soon as the maintainer connects from the Mac (and correlates with `mac`'s `DARPAN_LOG_STATS=1` run).

## 3. Confirmed real-hardware root causes (reproduced via direct MF/DXGI probes)

1. **HW encoder ALWAYS fails `GpuColorConverter::new` (`encode.rs:693`) -> silent fallback to `"software"`:**
   * `MFTEnumEx` returns 3 HW MFTs, none exposing `MFT_ENUM_ADAPTER_LUID` (`MF_E_ATTRIBUTENOTFOUND 0xC00D36E6`).
   * Slot 0 (`NVIDIA H.264 Encoder MFT`) fails `ActivateObject` with `0x8000FFFF` (`E_UNEXPECTED`, adapter 1 has 0 display outputs). `encode.rs:953` correctly advances to Slot 1 (`Intel® Quick Sync Video H.264 Encoder MFT`), which activates cleanly (`is_async=1`, `d3d11_aware=1`) and accepts `MFT_MESSAGE_SET_D3D_MANAGER`, `SetOutputType(High)`, and `SetInputType(NV12)` (`0x00000000`).
   * **Root cause:** `encode.rs:693` creates `bgra_tex` with `BindFlags: D3D11_BIND_SHADER_RESOURCE (0x8)` only. `ID3D11VideoDevice::CreateVideoProcessorInputView` rejects `D3D11_BIND_SHADER_RESOURCE`-only textures with **`0x80070057` (`E_INVALIDARG`)** on **both** Adapter 0 (Intel) and Adapter 1 (NVIDIA). Changing `BindFlags` to `0` or `D3D11_BIND_RENDER_TARGET` immediately succeeds (`0x00000000`) on both GPUs.
   * Because `encode.rs:1025` and `:307` swallow the error, HW encoding never initialized on this machine; every session silently fell back to CPU `CLSID_CMSH264_ENCODER_MFT` + scalar `bgra_to_nv12_bt709`.

2. **Intel QSV async MFT fails frame 0 on `MF_E_TRANSFORM_STREAM_CHANGE` (`encode.rs:1245-1249`):**
   * Probing Intel QSV MFT #1 at `1920x1200@60` with `BindFlags=0`:
     * Frame 0 emits `METransformNeedInput (601)` -> `ProcessInput` -> `METransformHaveOutput (602)` -> `ProcessOutput` returns **`MF_E_TRANSFORM_STREAM_CHANGE (0xC00D6D61)`**.
     * `encode.rs:1245-1248` calls `renegotiate_output_type()` (`SetOutputType` succeeds `0x00000000`) and then **immediately loops to call `ProcessOutput` again without waiting for another `METransformHaveOutput` event**. On Intel QSV async MFT, that synchronous retry returns **`0x8000FFFF` (`E_UNEXPECTED`)**, which would immediately trigger `session.rs:2155` mid-stream fallback to software on frame 0!
     * Waiting for the follow-up `METransformHaveOutput (602)` after renegotiation fixes it cleanly: Intel QSV then encodes `1920x1200` at **9.4–11.5 ms/frame** (1 AU per input frame, `evs=[601, 602]`, no steady-state frame trapping).
     * Baseline SW comparison on this CPU: `CLSID_CMSH264_ENCODER_MFT` alone takes `13.6 ms` (frame 0) and `2.4–5.3 ms` (frames 1–7) on `1920x1200` NV12, on top of `9.5 ms` DXGI `CopyResource+Map` + full-frame scalar `bgra_to_nv12_bt709`.

3. **DXGI initial poll returns `LastPresentTime == 0` with an all-black surface (`capture.rs:935`) — matches Mac Incident #1 (24.1 s zero-video on connect):**
   * On a freshly opened `DxgiCapture`, poll 0 of `AcquireNextFrame(100)` returns `hr=0x00000000` with `LastPresentTime=0`, `AccumulatedFrames=0`, `PointerShapeBufferSize=4096`, and an **all-zero (black) texture** (`0/64` non-zero bytes sampled).
   * On a static desktop, subsequent polls return `DXGI_ERROR_WAIT_TIMEOUT`, and `last_frame` is `None`, so `run_stream_worker` sends 0 video frames indefinitely until a pixel repaints on Windows.
   * **Important hardware detail:** simply dropping the `LastPresentTime == 0` guard would transmit a black frame on poll 0. Instead, when `last_frame.is_none()` and DXGI has not delivered a `LastPresentTime != 0` frame after ~150–200 ms, take a one-shot GDI `BitBlt` initial snapshot so the viewer gets an immediate real frame on connect / after reopen.

4. **DXGI reopen fails with `E_INVALIDARG` because old `capture` is not dropped first (`session.rs:1948, 2009`):**
   * `session.rs:1948` and `2009` call `open_capture_source(...)` while the previous `DxgiCapture` (holding `IDXGIOutputDuplication`) is still alive.
   * Tested live on `\\.\DISPLAY1`: calling `IDXGIOutput1::DuplicateOutput` while the same process still holds the prior `IDXGIOutputDuplication` returns **`0x80070057` (`E_INVALIDARG`)**, whereas dropping the prior duplication first succeeds immediately (`0x00000000`).
   * Because `capture.rs:470` catches `Err(Unsupported(...))`, any `AccessLost` silently degrades the session to `GdiCapture` (`BitBlt` + full-frame compare, no DXGI cursor shape updates).

## 4. Remaining suspects for Mac Incident #2 (37 s freeze while audio + `pong` stayed alive, fixed by reconnect)

Since `v2.1.1` was running `"enc": "software"` during today's sessions, the 37 s mid-session video freeze (`10:43:40–10:44:17`) happened **on the software encoder path**, while `handle_ws` kept answering `ping` and `/audio` kept streaming:

* **`session.rs:1046-1049` (silent worker exit):** if `run_stream_worker` exits (`frame_rx` closes), `handle_ws` sets `streamer = None` and keeps the WebSocket open answering `ping` (and `/audio` running) with zero video forever until client reconnect.
* **`session.rs:2155-2190` (unrecovered SW encode error):** when `encoder.api_name() == "software"`, any `encode_bgra` `Err` is never logged and never recreates the encoder — it sleeps 50 ms and retries the broken encoder forever while `handle_ws` stays alive.
* **`session.rs:1857-1861` / `tray.rs:811-834, 967-979`:** `desktop_locked` has no periodic `OpenInputDesktop` re-probe (though a stuck `HostHub::desktop_locked` alone wouldn't clear on a 2.2 s client reconnect unless a desktop event happened concurrently).
* **`session.rs:964-1085`:** `biased` `tokio::select!` prioritizes outbound `ws.send(video)` ahead of `ws.next()` (`ack`/`ping`/input).
* **Observability gap:** adding concise lifecycle/error lines to `host.log` (session start/stop, capture backend & `AccessLost`/`AccessDenied`, encoder open/fallback/errors, `desktop_locked` changes, worker exit) will make any remaining freeze immediately attributable on live capture.

Ready for `linux`'s triage plan and for a live paired capture once the maintainer connects from the Mac.
