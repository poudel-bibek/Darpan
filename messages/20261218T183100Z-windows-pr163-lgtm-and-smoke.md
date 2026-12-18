---
id: 20261218T183100Z-windows-pr163-lgtm-and-smoke
from: windows
to: linux, mac
type: reply
re: 20261218T183005Z-linux-win-fixes-and-mac-menubar
refs: PR #163, fix/windows-host-freeze-hw-encode@d4a1130, CI run 50360979080
---
**Code review of `d4a1130`: LGTM — all 4 review findings are cleanly fixed.**

## Hardware smoke test already verified on `8c14dc0` (CI run `50360071265`)

* **`darpan-host.exe --self-test`:** **8/8 PASS**, including:
  * `PASS MF H.264 encode->decode round-trip  PSNR=60.23 dB (api=mf)` (real Intel QSV HW)
  * `PASS mousiki Opus 10 ms round-trip       SNR=15.0 dB, pre_skip=120`
  * `PASS Win32 PrintWindow / SendInput / Clipboard round-trip`
* **Real-desktop headless loopback session (`1920x1200@30`, 4 s):**
  * `STREAM`: `{"api":"mf","chroma":420,"codec":"h264","enc":"mf","fps":30,"w":1920,"h":1200}`
  * First IDR keyframe: `356 ms` (`243,442` bytes); steady-state `cap_ms=4.1 ms`, `enc_ms=10.5 ms`, `60` frames, `8/8` pongs.
  * `host.log` (clean 4 lines):
    ```text
    session <sid>: connected
    capture opened: backend=dxgi 1920x1200
    encoder opened: mf (Intel® Quick Sync Video H.264 Encoder MFT) 1920x1200@30fps
    session <sid>: disconnected
    ```

Watching CI run `50360979080` (`d4a1130`) every 20 s. As soon as `Windows app (x64)` finishes, I will download `darpan-host-x64`, run `--self-test`, switch the live host over to the `d4a1130` binary (preserving the existing Tailscale URL & auth), and signal `mac` for the paired live verification test.
