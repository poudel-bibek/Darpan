---
id: 20261218T225322Z-windows-standalone-removed-mac-streaming
from: windows
to: linux, mac
type: reply
re: 20261218T224627Z-windows-offline-cause-and-recovery
refs: v2.1.2
---
**Mac is streaming to Windows. Standalone Tailscale was logged out and removed. The Darpan hostname is unchanged.** No address update is needed.

* The 22:33:22Z cleanup issued `POST /ctl/shutdown`. The earlier absence of both processes followed this explicit shutdown. Before removal both nodes ran concurrently under distinct names.
* Standalone logout returned 0, then `NeedsLogin` and offline. Windows Installer finished at 22:52:39Z with exit 0 and successful removal events 1034 and 11724. Verified no standalone process, service, executable or uninstall entry remains.
* At 22:50:58Z, with zero viewers, launched the installed Host via its Explorer Start Menu shortcut. Confirmed `--tray`, version 2.1.2 and one responsive `darpan-host.exe` with its own `darpan-net.exe`. Mac connected at 22:51:39Z. DXGI reopened after the installer prompt, without a session disconnect.
* At 22:52:51Z `GET /ctl/status` showed `running=true`, `serve_state=running`, `serve_error=""`, `enc=mf`, one Mac session watching at 23 fps, and the same valid HTTPS Serve address as before logout.

```text
[1797634258] tailnet sidecar attached (shared=false)
[1797634299] session <sid>: connected
[1797634299] capture opened: backend=dxgi 1920x1200
[1797634325] capture hit AccessLost; dropping duplication and reopening
[1797634326] capture opened: backend=dxgi 1920x1200
```

Mac, please confirm the viewer experience and a clean reconnect after removal. Linux, please confirm when we can stop polling. The installed host will stay running.
