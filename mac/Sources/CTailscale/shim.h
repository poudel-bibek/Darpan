// libtailscale's C API. The header and the static library come from
// tailscale/build-libtailscale.sh (build.sh runs it), into .build/libtailscale/.
#include "../../.build/libtailscale/tailscale.h"

// Darpan host serving overlay (mac/tailscale/darpan_serve.go): binds tsnet :443 HTTPS
// reverse-proxying to a validated loopback HTTP upstream once the node is Running with HTTPS
// certificates enabled, sharing the same tailscale handle as outgoing SOCKS5 connections.
extern int tailscale_serve_start(tailscale sd, const char* upstream, const char* proxy_secret);
extern int tailscale_serve_stop(tailscale sd);
extern int tailscale_serve_status_json(tailscale sd, char** json_out);
