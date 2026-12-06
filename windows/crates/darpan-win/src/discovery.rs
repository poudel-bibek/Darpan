//! Event-driven `/api/info` peer discovery over the `darpan-net` SOCKS5 proxy.
//! Probes run ONLY while the Connect window is open; zero network work when hidden or streaming.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Deserialize;

use crate::net::HttpClient;
use crate::tailnet::{PeerInfo, TailnetController};

#[derive(Debug, Clone, Deserialize)]
pub struct DiscoveredHost {
    pub origin: String,
    pub host: String,
    pub ver: String,
    pub online: bool,
}

#[derive(Debug, Deserialize)]
struct ApiInfo {
    app: Option<String>,
    ver: Option<String>,
    host: Option<String>,
    url: Option<String>,
}

struct CacheEntry {
    host: Option<DiscoveredHost>,
    checked_at: Instant,
}

pub struct Discovery {
    active: AtomicBool,
    cache: Mutex<HashMap<String, CacheEntry>>,
    client: HttpClient,
}

impl Discovery {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            active: AtomicBool::new(false),
            cache: Mutex::new(HashMap::new()),
            client: HttpClient::new(),
        })
    }

    pub fn set_active(&self, active: bool) {
        self.active.store(active, Ordering::SeqCst);
    }

    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::SeqCst)
    }

    /// Returns currently known Darpan hosts from the cache.
    pub fn hosts(&self) -> Vec<DiscoveredHost> {
        let Ok(guard) = self.cache.lock() else {
            return Vec::new();
        };
        guard.values().filter_map(|e| e.host.clone()).collect()
    }

    /// Probes online peers that have not been probed within the last 15 seconds.
    /// Does nothing when the Connect window is not active.
    pub fn probe_peers(
        self: &Arc<Self>,
        rt: &tokio::runtime::Handle,
        tailnet: &Arc<TailnetController>,
        on_change: Arc<dyn Fn() + Send + Sync>,
    ) {
        if !self.is_active() {
            return;
        }
        let Some(socks) = tailnet.socks_config() else {
            return;
        };
        let snap = tailnet.snapshot();
        if !snap.backend_state.eq_ignore_ascii_case("running") {
            return;
        }

        let now = Instant::now();
        let peers: Vec<PeerInfo> = snap
            .peers
            .into_iter()
            .filter(|p| p.online && !p.dns_name.is_empty())
            .collect();

        for peer in peers {
            let origin = format!("https://{}", peer.dns_name.trim_end_matches('.'));
            let should_probe = self
                .cache
                .lock()
                .ok()
                .map(|c| {
                    c.get(&origin)
                        .map(|e| now.duration_since(e.checked_at) >= Duration::from_secs(15))
                        .unwrap_or(true)
                })
                .unwrap_or(false);
            if !should_probe {
                continue;
            }
            let this = Arc::clone(self);
            let socks_clone = socks.clone();
            let cb = Arc::clone(&on_change);
            rt.spawn(async move {
                if !this.is_active() {
                    return;
                }
                let url = format!("{origin}/api/info");
                let found = match this
                    .client
                    .get_bytes(&url, None, Some(&socks_clone), Duration::from_millis(2500))
                    .await
                {
                    Ok(resp) if resp.status == 200 => {
                        serde_json::from_slice::<ApiInfo>(&resp.body)
                            .ok()
                            .filter(|i| i.app.as_deref() == Some("darpan"))
                            .map(|i| DiscoveredHost {
                                origin: i
                                    .url
                                    .filter(|u| u.starts_with("https://"))
                                    .unwrap_or_else(|| origin.clone()),
                                host: i.host.unwrap_or_else(|| peer.host_name.clone()),
                                ver: i.ver.unwrap_or_default(),
                                online: true,
                            })
                    }
                    _ => None,
                };
                if let Ok(mut guard) = this.cache.lock() {
                    guard.insert(
                        origin,
                        CacheEntry {
                            host: found,
                            checked_at: Instant::now(),
                        },
                    );
                }
                cb();
            });
        }
    }
}
