//! Network probe settings: `%APPDATA%\p0und\network.toml`.
//!
//! ```toml
//! targets = ["syd.example-game-server.net", "203.0.113.7"]  # extras only
//! bufferbloat_endpoint = "https://speed.cloudflare.com/__up"
//! bufferbloat_target = "1.1.1.1"
//! ping_count = 50
//! ```
//!
//! `targets` lists only the extra hosts to ping (for example your region's game
//! endpoints); the hosts actually pinged come from
//! [`NetworkConfig::effective_targets`]: the default gateway, `1.1.1.1`,
//! `8.8.8.8`, then the extras. `bufferbloat_target` is the host pinged while
//! the upload runs; it must be beyond the router, because bufferbloat is the
//! router's queue filling up and shows only on a path that crosses it.

use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};

/// File name inside the settings folder.
pub const FILE_NAME: &str = "network.toml";
/// Public resolvers always probed in addition to the gateway.
pub const DEFAULT_PUBLIC_TARGETS: [&str; 2] = ["1.1.1.1", "8.8.8.8"];
pub const DEFAULT_ENDPOINT: &str = "https://speed.cloudflare.com/__up";
pub const DEFAULT_BLOAT_TARGET: &str = "1.1.1.1";
pub const DEFAULT_PING_COUNT: u32 = 50;
/// Accepted `ping_count` values.
pub const PING_COUNT_RANGE: std::ops::RangeInclusive<u32> = 1..=1000;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NetworkConfig {
    /// Extra hostnames or IPv4 literals to ping. Empty by default.
    pub targets: Vec<String>,
    /// Where the opt-in bufferbloat test uploads to (`http://` or `https://`).
    pub bufferbloat_endpoint: String,
    /// The host pinged while the upload runs.
    pub bufferbloat_target: String,
    /// Pings per target for `bench net`.
    pub ping_count: u32,
}

impl Default for NetworkConfig {
    fn default() -> Self {
        NetworkConfig {
            targets: Vec::new(),
            bufferbloat_endpoint: DEFAULT_ENDPOINT.to_string(),
            bufferbloat_target: DEFAULT_BLOAT_TARGET.to_string(),
            ping_count: DEFAULT_PING_COUNT,
        }
    }
}

/// A hostname or IPv4 literal: 1 to 253 characters of `A-Z a-z 0-9 . -`.
/// No spaces, no scheme, no port, no path.
pub fn validate_host(host: &str) -> Result<(), String> {
    if host.is_empty() {
        return Err("a host name is empty".to_string());
    }
    if host.len() > 253 {
        return Err(format!(
            "host name is longer than 253 characters ({})",
            host.len()
        ));
    }
    if let Some(bad) = host
        .chars()
        .find(|c| !(c.is_ascii_alphanumeric() || *c == '.' || *c == '-'))
    {
        return Err(format!(
            "host {host:?} contains {bad:?}: use only letters, digits, '.' and '-' \
             (no spaces, scheme, port or path)"
        ));
    }
    Ok(())
}

/// An `http://` or `https://` endpoint split into what an HTTP client needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedUrl {
    pub secure: bool,
    pub host: String,
    pub port: u16,
    /// Path plus query, starting with `/` (the fragment is dropped).
    pub path: String,
}

/// Replace any `user:password@` part of a URL with `***@`, so credentials a
/// user pasted by mistake are never printed or stored in a report. Text that
/// is not a URL with a scheme is returned unchanged.
pub fn redact_url(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_string();
    };
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    match rest[..end].rfind('@') {
        Some(at) => format!("{scheme}://***@{}", &rest[at + 1..]),
        None => url.to_string(),
    }
}

/// Parse and validate an upload endpoint. The ONE parser: the config check
/// and the uploader both use it.
///
/// Accepted: `http://` or `https://`, a host that passes [`validate_host`],
/// an optional numeric port 1..=65535, an optional path and query. Rejected:
/// any other scheme, user info (`user:pass@`), IPv6 literals, a `:` inside
/// the host (`http://h:1:2/`), an empty, non-numeric or out-of-range port,
/// an empty host, and any whitespace or control character. Error texts show
/// the URL with user info redacted.
pub fn validate_endpoint_url(url: &str) -> Result<ParsedUrl, String> {
    let shown = redact_url(url);
    let bad = |why: &str| format!("endpoint URL {shown:?}: {why}");
    if url.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(bad("contains spaces or control characters"));
    }
    let (secure, rest) = if let Some(r) = url.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = url.strip_prefix("http://") {
        (false, r)
    } else {
        return Err(bad("must start with http:// or https://"));
    };
    let rest = rest.split('#').next().unwrap_or_default();
    let split = rest.find(['/', '?']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(split);
    if authority.contains('@') {
        return Err(bad("user info (user:password@) is not allowed"));
    }
    if authority.contains('[') || authority.contains(']') {
        return Err(bad("IPv6 literals are not supported"));
    }
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => {
            let numeric = !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit());
            let port = p
                .parse::<u16>()
                .ok()
                .filter(|n| numeric && *n != 0)
                .ok_or_else(|| bad(&format!("bad port {p:?} (use 1 to 65535)")))?;
            (h, port)
        }
        None => (authority, if secure { 443 } else { 80 }),
    };
    if host.contains(':') {
        return Err(bad("':' is not allowed inside the host name"));
    }
    validate_host(host).map_err(|e| bad(&e))?;
    let path = if tail.starts_with('/') {
        tail.to_string()
    } else {
        format!("/{tail}")
    };
    Ok(ParsedUrl {
        secure,
        host: host.to_string(),
        port,
        path,
    })
}

impl NetworkConfig {
    /// Check every field; the message names the offending field.
    pub fn validate(&self) -> Result<(), String> {
        for t in &self.targets {
            validate_host(t).map_err(|e| format!("targets: {e}"))?;
        }
        validate_host(&self.bufferbloat_target).map_err(|e| format!("bufferbloat_target: {e}"))?;
        validate_endpoint_url(&self.bufferbloat_endpoint)
            .map_err(|e| format!("bufferbloat_endpoint: {e}"))?;
        if !PING_COUNT_RANGE.contains(&self.ping_count) {
            return Err(format!(
                "ping_count {} is out of range ({} to {})",
                self.ping_count,
                PING_COUNT_RANGE.start(),
                PING_COUNT_RANGE.end()
            ));
        }
        Ok(())
    }

    /// Read `<dir>/network.toml`. A missing file gives the defaults;
    /// malformed or invalid content is an `InvalidData` error naming the
    /// file.
    pub fn load(dir: &Path) -> io::Result<NetworkConfig> {
        let path = dir.join(FILE_NAME);
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(NetworkConfig::default()),
            Err(e) => return Err(e),
        };
        let invalid = |m: String| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{}: {m}", path.display()),
            )
        };
        let cfg: NetworkConfig = toml::from_str(&text).map_err(|e| invalid(e.to_string()))?;
        cfg.validate().map_err(invalid)?;
        Ok(cfg)
    }

    /// The hosts `bench net` pings: the gateway (when known), `1.1.1.1`,
    /// `8.8.8.8`, then the configured extras. Duplicates (compared without
    /// regard to case) are dropped; the first occurrence keeps its place.
    pub fn effective_targets(&self, gateway: Option<String>) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        let all = gateway
            .into_iter()
            .chain(DEFAULT_PUBLIC_TARGETS.iter().map(|s| s.to_string()))
            .chain(self.targets.iter().cloned());
        for t in all {
            if !out.iter().any(|o| o.eq_ignore_ascii_case(&t)) {
                out.push(t);
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    struct Dir(std::path::PathBuf);
    impl Dir {
        fn new() -> Dir {
            static N: AtomicU32 = AtomicU32::new(0);
            let p = std::env::temp_dir().join(format!(
                "p0und-netcfg-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::SeqCst)
            ));
            std::fs::create_dir_all(&p).unwrap();
            Dir(p)
        }
        fn write(&self, text: &str) {
            std::fs::write(self.0.join(FILE_NAME), text).unwrap();
        }
    }
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn missing_file_gives_defaults() {
        let d = Dir::new();
        let c = NetworkConfig::load(&d.0).unwrap();
        assert_eq!(c, NetworkConfig::default());
        assert!(c.targets.is_empty());
        assert_eq!(c.bufferbloat_endpoint, "https://speed.cloudflare.com/__up");
        assert_eq!(c.bufferbloat_target, "1.1.1.1");
        assert_eq!(c.ping_count, 50);
    }

    #[test]
    fn partial_file_fills_in_defaults() {
        let d = Dir::new();
        d.write("targets = [\"game.example.net\", \"203.0.113.7\"]\nping_count = 20\n");
        let c = NetworkConfig::load(&d.0).unwrap();
        assert_eq!(c.targets, ["game.example.net", "203.0.113.7"]);
        assert_eq!(c.ping_count, 20);
        assert_eq!(c.bufferbloat_target, "1.1.1.1");
    }

    #[test]
    fn malformed_file_is_invalid_data_naming_the_file() {
        let d = Dir::new();
        d.write("targets = [unterminated\n");
        let e = NetworkConfig::load(&d.0).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);
        assert!(e.to_string().contains("network.toml"), "{e}");
    }

    #[test]
    fn unknown_keys_are_rejected() {
        let d = Dir::new();
        d.write("target = [\"x.net\"]\n");
        let e = NetworkConfig::load(&d.0).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);
        assert!(e.to_string().contains("network.toml"), "{e}");
    }

    #[test]
    fn invalid_targets_are_rejected_with_a_clear_error() {
        let long = format!("\"{}\"", "a".repeat(254));
        for bad in [
            "\"\"",
            "\"has space.net\"",
            "\"https://example.com\"",
            "\"example.com/path\"",
            "\"host:80\"",
            "\"bad_underscore.net\"",
            long.as_str(),
        ] {
            let d = Dir::new();
            d.write(&format!("targets = [{bad}]\n"));
            let e = NetworkConfig::load(&d.0).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::InvalidData, "{bad}");
            let text = e.to_string();
            assert!(
                text.contains("network.toml") && text.contains("targets"),
                "{bad}: {text}"
            );
        }
        let d = Dir::new();
        d.write(&format!("targets = [\"{}\"]\n", "a".repeat(253)));
        assert!(
            NetworkConfig::load(&d.0).is_ok(),
            "253 characters is allowed"
        );
    }

    #[test]
    fn bad_endpoint_target_and_count_are_rejected() {
        for bad in [
            "bufferbloat_endpoint = \"ftp://x.net/up\"",
            "bufferbloat_endpoint = \"https://\"",
            "bufferbloat_endpoint = \"https://a b/up\"",
            "bufferbloat_target = \"1.1.1.1 \"",
            "ping_count = 0",
            "ping_count = 1001",
        ] {
            let d = Dir::new();
            d.write(&format!("{bad}\n"));
            let e = NetworkConfig::load(&d.0).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::InvalidData, "{bad}");
        }
    }

    #[test]
    fn effective_targets_order_and_dedup() {
        let c = NetworkConfig {
            targets: vec![
                "Game.Example.NET".into(),
                "8.8.8.8".into(),
                "game.example.net".into(),
                "192.0.2.1".into(),
            ],
            ..NetworkConfig::default()
        };
        assert_eq!(
            c.effective_targets(Some("192.0.2.1".into())),
            ["192.0.2.1", "1.1.1.1", "8.8.8.8", "Game.Example.NET"]
        );
        assert_eq!(
            NetworkConfig::default().effective_targets(None),
            ["1.1.1.1", "8.8.8.8"]
        );
    }

    #[test]
    fn config_round_trips_through_toml() {
        let c = NetworkConfig {
            targets: vec!["a.net".into()],
            ping_count: 7,
            ..NetworkConfig::default()
        };
        let text = toml::to_string_pretty(&c).unwrap();
        assert_eq!(toml::from_str::<NetworkConfig>(&text).unwrap(), c);
    }

    // ------------------------------------------------- endpoint URL

    #[test]
    fn endpoint_url_parses_http_and_https() {
        assert_eq!(
            validate_endpoint_url("http://127.0.0.1:8080/__up").unwrap(),
            ParsedUrl {
                secure: false,
                host: "127.0.0.1".into(),
                port: 8080,
                path: "/__up".into()
            }
        );
        assert_eq!(
            validate_endpoint_url("https://speed.cloudflare.com/__up").unwrap(),
            ParsedUrl {
                secure: true,
                host: "speed.cloudflare.com".into(),
                port: 443,
                path: "/__up".into()
            }
        );
        let p = validate_endpoint_url("http://host.net?x=1#frag").unwrap();
        assert_eq!((p.port, p.path.as_str()), (80, "/?x=1"));
        assert_eq!(validate_endpoint_url("http://host.net").unwrap().path, "/");
        assert!(validate_endpoint_url("https://a.b:65535/x").is_ok());
        assert!(validate_endpoint_url(DEFAULT_ENDPOINT).is_ok());
    }

    #[test]
    fn endpoint_url_rejects_each_bad_shape() {
        for (bad, why) in [
            ("ftp://x.net/up", "scheme"),
            ("file:///c:/x", "scheme"),
            ("x.net/up", "no scheme"),
            ("HTTP://x.net/up", "scheme is case sensitive here"),
            ("http://user@x.net/up", "userinfo"),
            ("http://user:pass@x.net/up", "userinfo with password"),
            ("http://x.net@evil.net/up", "userinfo look-alike"),
            ("http://[::1]/up", "ipv6 literal"),
            ("http://[::1]:80/up", "ipv6 literal with port"),
            ("http://h:1:2/", "second colon in the host"),
            ("http://::1/up", "bare ipv6"),
            ("http://x.net:0/up", "port 0"),
            ("http://x.net:65536/up", "port out of range"),
            ("http://x.net:99999/up", "port out of range"),
            ("http://x.net:abc/up", "non-numeric port"),
            ("http://x.net:/up", "empty port"),
            ("http://x.net:-1/up", "negative port"),
            ("http://x .net/up", "space"),
            ("http://x.net/u p", "space in path"),
            ("http://x.net/up\r\nHost: evil", "control characters"),
            ("http://x.net/up\t", "tab"),
            ("http://", "empty host"),
            ("https:///up", "empty host with path"),
            ("http://:80/up", "empty host with port"),
            ("http://x_y.net/up", "host character"),
            ("http://x.net\\@evil.net/up", "backslash"),
        ] {
            assert!(validate_endpoint_url(bad).is_err(), "{why}: {bad:?}");
        }
    }

    #[test]
    fn bad_endpoint_in_the_file_is_rejected_at_load_naming_the_file() {
        for bad in [
            "http://user:secret@x.net/up",
            "http://[::1]/up",
            "http://h:1:2/",
            "http://x.net:99999/up",
            "gopher://x.net/up",
        ] {
            let d = Dir::new();
            d.write(&format!("bufferbloat_endpoint = \"{bad}\"\n"));
            let e = NetworkConfig::load(&d.0).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::InvalidData, "{bad}");
            let text = e.to_string();
            assert!(
                text.contains("network.toml") && text.contains("bufferbloat_endpoint"),
                "{bad}: {text}"
            );
            assert!(
                !text.contains("secret"),
                "password must not be echoed: {text}"
            );
        }
    }

    #[test]
    fn redact_url_hides_userinfo_only() {
        assert_eq!(
            redact_url("https://user:pw@host.net:8443/up?a=b@c"),
            "https://***@host.net:8443/up?a=b@c"
        );
        assert_eq!(redact_url("http://tok@h/x"), "http://***@h/x");
        assert_eq!(
            redact_url("https://speed.cloudflare.com/__up"),
            "https://speed.cloudflare.com/__up"
        );
        assert_eq!(
            redact_url("http://h/p@q"),
            "http://h/p@q",
            "an @ in the path is not userinfo"
        );
        assert_eq!(redact_url("not a url"), "not a url");
        assert_eq!(redact_url(""), "");
    }
}
