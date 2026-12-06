//! Embedded browser client assets from `linux/web/` (`#81 §2`), served with identical
//! MIME types, pre-gzipped bodies, strong `ETag`s, and `linux/darpan/web.py` security headers.

use std::collections::HashMap;
use std::io::Write;
use std::sync::OnceLock;

use flate2::write::GzEncoder;
use flate2::Compression;
use sha2::{Digest, Sha256};

/// Exact security headers matching `linux/darpan/web.py:29-33`.
pub const SECURITY_HEADERS: &str = concat!(
    "Content-Security-Policy: default-src 'self'; script-src 'self'; style-src 'self'; ",
    "img-src 'self' data: blob:; connect-src 'self' ws: wss:; frame-ancestors 'none'; ",
    "base-uri 'none'; form-action 'none'\r\n",
    "X-Content-Type-Options: nosniff\r\n",
    "Referrer-Policy: no-referrer\r\n",
    "X-Frame-Options: DENY\r\n",
    "Cross-Origin-Opener-Policy: same-origin\r\n",
    "Permissions-Policy: camera=(), microphone=(), geolocation=()\r\n",
);

#[derive(Debug, Clone)]
pub struct EmbeddedAsset {
    pub raw: &'static [u8],
    pub gzip: Option<Vec<u8>>,
    pub content_type: &'static str,
    pub etag: String,
}

static ASSETS: OnceLock<HashMap<&'static str, EmbeddedAsset>> = OnceLock::new();

fn build_asset(raw: &'static [u8], content_type: &'static str) -> EmbeddedAsset {
    let hash = Sha256::digest(raw);
    let etag = format!("\"{}\"", crate::hex_encode(&hash[..10]));
    let gzip = if raw.len() > 1024 {
        let mut enc = GzEncoder::new(Vec::new(), Compression::best());
        if enc.write_all(raw).is_ok() {
            enc.finish().ok()
        } else {
            None
        }
    } else {
        None
    };
    EmbeddedAsset {
        raw,
        gzip,
        content_type,
        etag,
    }
}

fn asset_map() -> &'static HashMap<&'static str, EmbeddedAsset> {
    ASSETS.get_or_init(|| {
        let mut m = HashMap::new();
        m.insert(
            "index.html",
            build_asset(
                include_bytes!("../../../../linux/web/index.html"),
                "text/html; charset=utf-8",
            ),
        );
        m.insert(
            "style.css",
            build_asset(
                include_bytes!("../../../../linux/web/style.css"),
                "text/css; charset=utf-8",
            ),
        );
        m.insert(
            "app.js",
            build_asset(
                include_bytes!("../../../../linux/web/app.js"),
                "text/javascript; charset=utf-8",
            ),
        );
        m.insert(
            "audio-worklet.js",
            build_asset(
                include_bytes!("../../../../linux/web/audio-worklet.js"),
                "text/javascript; charset=utf-8",
            ),
        );
        m.insert(
            "favicon.svg",
            build_asset(
                include_bytes!("../../../../linux/web/favicon.svg"),
                "image/svg+xml",
            ),
        );
        m.insert(
            "manifest.webmanifest",
            build_asset(
                include_bytes!("../../../../linux/web/manifest.webmanifest"),
                "application/manifest+json",
            ),
        );
        m
    })
}

/// Looks up an embedded static asset by HTTP request path (`/` maps to `index.html`).
pub fn lookup(path: &str) -> Option<&'static EmbeddedAsset> {
    let name = match path {
        "/" | "/index.html" => "index.html",
        other => {
            let trimmed = other.strip_prefix('/')?;
            if trimmed.contains('/') || trimmed.is_empty() {
                return None;
            }
            trimmed
        }
    };
    asset_map().get(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_six_web_assets_embedded_with_etags_and_gzip() {
        for (path, mime, expect_gz) in [
            ("/", "text/html; charset=utf-8", true),
            ("/index.html", "text/html; charset=utf-8", true),
            ("/style.css", "text/css; charset=utf-8", true),
            ("/app.js", "text/javascript; charset=utf-8", true),
            ("/audio-worklet.js", "text/javascript; charset=utf-8", true),
            ("/favicon.svg", "image/svg+xml", true),
            ("/manifest.webmanifest", "application/manifest+json", false),
        ] {
            let asset = lookup(path).unwrap_or_else(|| panic!("missing asset for {path}"));
            assert_eq!(asset.content_type, mime);
            assert!(!asset.raw.is_empty());
            assert!(asset.etag.starts_with('"') && asset.etag.ends_with('"'));
            assert_eq!(asset.etag.len(), 22);
            assert_eq!(asset.gzip.is_some(), expect_gz);
        }
        assert!(lookup("/../secret").is_none());
        assert!(lookup("/sub/index.html").is_none());
        assert!(lookup("/nonexistent.js").is_none());
    }
}
