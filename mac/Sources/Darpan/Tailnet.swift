import DarpanHost

/// The Full App shares a single `libtailscale` node handle with `DarpanHost` so outgoing viewer
/// SOCKS5 traffic and incoming `:443` HTTPS Serve coexist with zero `darpan.lock` conflicts.
typealias Tailnet = TailnetNode
