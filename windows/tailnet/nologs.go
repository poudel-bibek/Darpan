package main

import (
	"os"
	"runtime"
	"runtime/debug"

	"tailscale.com/envknob"
	"tailscale.com/logtail"
)

// Compile-time privacy & efficiency guardrails (matches mac/tailscale/build-libtailscale.sh
// plus bounded Go heap and fewer GC wakeups for Windows):
// - Never upload logs to Tailscale.
// - Cap Go scheduler to 2 Ps (remote-desktop stream needs minimal parallelism; fewer wakeups).
// - Cap soft memory limit at 64 MiB and default GOGC=200 when unset.
func init() {
	envknob.SetNoLogsNoSupport()
	logtail.Disable()
	runtime.GOMAXPROCS(2)
	debug.SetMemoryLimit(64 << 20)
	if os.Getenv("GOGC") == "" {
		debug.SetGCPercent(200)
	}
}
