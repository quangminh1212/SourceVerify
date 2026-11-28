//! Helpers for `/api/extract-url`: platform allow-list, HTML meta parsing, SSRF guards.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;

use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::Url;

/// Domains allowed for media extraction (same list as the Next.js route).
pub const ALLOWED_DOMAINS: &[&str] = &[
    "youtube.com", "youtu.be", "www.youtube.com", "m.youtube.com",
    "facebook.com", "www.facebook.com", "m.facebook.com", "fb.watch",
    "tiktok.com", "www.tiktok.com", "vm.tiktok.com",
    "instagram.com", "www.instagram.com",
    "twitter.com", "x.com", "www.x.com",
    "threads.net", "www.threads.net",
    "reddit.com", "www.reddit.com",
    "pinterest.com", "www.pinterest.com",
    "linkedin.com", "www.linkedin.com",
    "flickr.com", "www.flickr.com",
    "imgur.com", "i.imgur.com",
    "twitch.tv", "www.twitch.tv",
    "vimeo.com", "www.vimeo.com",
    "bilibili.com", "www.bilibili.com",
    "weibo.com", "www.weibo.com",
];

pub fn is_allowed_domain(url: &Url, extra: &[String]) -> bool {
    let Some(host) = url.host_str() else { return false };
    let host = host.to_ascii_lowercase();
    let matches = |d: &str| host == d || host.ends_with(&format!(".{d}"));
    ALLOWED_DOMAINS.iter().any(|d| matches(d)) || extra.iter().any(|d| matches(&d.to_ascii_lowercase()))
}

// ---------------------------------------------------------------------------------------
// SSRF
// ---------------------------------------------------------------------------------------

pub fn is_forbidden_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => forbidden_v4(v4),
        IpAddr::V6(v6) => forbidden_v6(v6),
    }
}

fn forbidden_v4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_broadcast()
        || ip.is_multicast()
        || o[0] == 0
        || (o[0] == 100 && (o[1] & 0xC0) == 64) // 100.64.0.0/10 CGNAT
        || (o[0] == 192 && o[1] == 0 && o[2] == 0) // 192.0.0.0/24
        || (o[0] == 192 && o[1] == 0 && o[2] == 2) // TEST-NET-1
        || (o[0] == 198 && (o[1] & 0xFE) == 18) // 198.18.0.0/15 benchmarking
        || (o[0] == 198 && o[1] == 51 && o[2] == 100) // TEST-NET-2
        || (o[0] == 203 && o[1] == 0 && o[2] == 113) // TEST-NET-3
        || o[0] >= 240 // reserved
}

fn forbidden_v6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return forbidden_v4(v4);
    }
    let s = ip.segments();
    ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        || (s[0] & 0xFE00) == 0xFC00 // fc00::/7 unique local
        || (s[0] & 0xFFC0) == 0xFE80 // fe80::/10 link local
        || (s[0] == 0x64 && s[1] == 0xFF9B) // NAT64: could embed a private v4
        || (s[0] == 0x2001 && s[1] == 0x0DB8) // documentation
        || (s[0] == 0 && s[1] == 0 && s[2] == 0 && s[3] == 0 && s[4] == 0 && s[5] == 0) // ::/96 compat
}

/// Static checks on a URL before any request is sent (scheme, credentials, literal IPs, port).
pub fn check_url(url: &Url, allow_private: bool) -> Result<(), &'static str> {
    if !matches!(url.scheme(), "http" | "https") {
        return Err("only http/https URLs are supported");
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("URLs with credentials are not allowed");
    }
    if allow_private {
        return Ok(());
    }
    match url.port() {
        None | Some(80) | Some(443) => {}
        Some(_) => return Err("non-standard ports are not allowed"),
    }
    match url.host() {
        None => Err("missing host"),
        Some(url::Host::Ipv4(ip)) if is_forbidden_ip(IpAddr::V4(ip)) => Err("address not allowed"),
        Some(url::Host::Ipv6(ip)) if is_forbidden_ip(IpAddr::V6(ip)) => Err("address not allowed"),
        Some(url::Host::Domain(d)) if d.eq_ignore_ascii_case("localhost") || d.to_ascii_lowercase().ends_with(".localhost") => {
            Err("address not allowed")
        }
        _ => Ok(()),
    }
}

/// DNS resolver that refuses to hand out private / loopback / link-local addresses, which
/// blocks DNS-rebinding style SSRF at connect time.
pub struct PublicOnlyResolver;

impl Resolve for PublicOnlyResolver {
    fn resolve(&self, name: Name) -> Resolving {
        Box::pin(async move {
            let host = name.as_str().to_owned();
            let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), 0)).await?.collect();
            let allowed: Vec<SocketAddr> = addrs.into_iter().filter(|a| !is_forbidden_ip(a.ip())).collect();
            if allowed.is_empty() {
                return Err(Box::<dyn std::error::Error + Send + Sync>::from("host resolves to a non-public address"));
            }
            Ok(Box::new(allowed.into_iter()) as Addrs)
        })
    }
}

pub fn public_resolver() -> Arc<PublicOnlyResolver> {
    Arc::new(PublicOnlyResolver)
}

// ---------------------------------------------------------------------------------------
// HTML parsing
// ---------------------------------------------------------------------------------------

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Media {
    pub images: Vec<String>,
    pub videos: Vec<String>,
    pub title: String,
    pub description: String,
    pub site_name: String,
}

/// Parse attributes of one tag body (text between `<meta` and `>`).
fn parse_attrs(tag: &str) -> Vec<(String, String)> {
    let b = tag.as_bytes();
    let mut i = 0;
    let mut out = Vec::new();
    while i < b.len() {
        while i < b.len() && (b[i].is_ascii_whitespace() || b[i] == b'/') {
            i += 1;
        }
        let ks = i;
        while i < b.len() && !b[i].is_ascii_whitespace() && b[i] != b'=' && b[i] != b'/' {
            i += 1;
        }
        if ks == i {
            i += 1;
            continue;
        }
        let key = tag[ks..i].to_ascii_lowercase();
        while i < b.len() && b[i].is_ascii_whitespace() {
            i += 1;
        }
        if i < b.len() && b[i] == b'=' {
            i += 1;
            while i < b.len() && b[i].is_ascii_whitespace() {
                i += 1;
            }
            let val;
            if i < b.len() && (b[i] == b'"' || b[i] == b'\'') {
                let q = b[i];
                i += 1;
                let vs = i;
                while i < b.len() && b[i] != q {
                    i += 1;
                }
                val = &tag[vs..i];
                i += 1;
            } else {
                let vs = i;
                while i < b.len() && !b[i].is_ascii_whitespace() {
                    i += 1;
                }
                val = &tag[vs..i];
            }
            out.push((key, decode_entities(val)));
        } else {
            out.push((key, String::new()));
        }
    }
    out
}

/// Minimal HTML entity decoding (enough for URLs and titles in meta tags).
pub fn decode_entities(s: &str) -> String {
    if !s.contains('&') {
        return s.to_owned();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(p) = rest.find('&') {
        out.push_str(&rest[..p]);
        rest = &rest[p..];
        let end = rest.find(';').filter(|e| *e <= 10);
        let decoded = end.and_then(|e| {
            let ent = &rest[1..e];
            let ch = match ent {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                _ => {
                    if let Some(hex) = ent.strip_prefix("#x").or_else(|| ent.strip_prefix("#X")) {
                        u32::from_str_radix(hex, 16).ok().and_then(char::from_u32)
                    } else if let Some(dec) = ent.strip_prefix('#') {
                        dec.parse::<u32>().ok().and_then(char::from_u32)
                    } else {
                        None
                    }
                }
            };
            ch.map(|c| (c, e))
        });
        match decoded {
            Some((c, e)) => {
                out.push(c);
                rest = &rest[e + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

fn find_ci(hay: &str, needle: &str, from: usize) -> Option<usize> {
    let hb = hay.as_bytes();
    let nb = needle.as_bytes();
    if nb.is_empty() || hb.len() < nb.len() {
        return None;
    }
    (from..=hb.len() - nb.len()).find(|&i| hb[i..i + nb.len()].eq_ignore_ascii_case(nb))
}

fn resolve_url(src: &str, page: &Url) -> Option<String> {
    if src.is_empty() {
        return None;
    }
    let u = page.join(src).ok()?;
    matches!(u.scheme(), "http" | "https").then(|| u.to_string())
}

fn dedup(v: &mut Vec<String>) {
    let mut seen = std::collections::HashSet::new();
    v.retain(|s| !s.is_empty() && seen.insert(s.clone()));
}

/// Parse OpenGraph / Twitter meta tags. Non-http(s) media URLs are dropped.
pub fn extract_media_from_html(html: &str, page: &Url) -> Media {
    let mut m = Media::default();
    let (mut og_img, mut tw_img) = (Vec::new(), Vec::new());
    let (mut og_title, mut og_desc, mut og_site) = (None, None, None);
    let mut pos = 0;
    while let Some(i) = find_ci(html, "<meta", pos) {
        let after = i + 5;
        // must be `<meta` followed by whitespace or `/`
        match html.as_bytes().get(after) {
            Some(c) if c.is_ascii_whitespace() || *c == b'/' => {}
            _ => {
                pos = after;
                continue;
            }
        }
        let end = html[after..].find('>').map(|e| after + e).unwrap_or(html.len());
        let attrs = parse_attrs(&html[after..end]);
        pos = end.max(after);
        let key = attrs
            .iter()
            .find(|(k, _)| k == "property" || k == "name")
            .map(|(k, v)| (k.as_str(), v.to_ascii_lowercase()));
        let content = attrs.iter().find(|(k, _)| k == "content").map(|(_, v)| v.trim().to_owned());
        let (Some((kind, key)), Some(content)) = (key, content) else { continue };
        if content.is_empty() {
            continue;
        }
        match (kind, key.as_str()) {
            ("property", "og:image" | "og:image:url") => og_img.push(content),
            ("property", "og:video" | "og:video:url") => m.videos.push(content),
            (_, "twitter:image" | "twitter:image:src") => tw_img.push(content),
            ("property", "og:title") => {
                og_title.get_or_insert(content);
            }
            ("property", "og:description") => {
                og_desc.get_or_insert(content);
            }
            ("property", "og:site_name") => {
                og_site.get_or_insert(content);
            }
            _ => {}
        }
    }

    m.title = og_title.unwrap_or_else(|| title_tag(html));
    m.description = og_desc.unwrap_or_default();
    m.site_name = og_site.unwrap_or_default();

    m.images = og_img.iter().chain(tw_img.iter()).filter_map(|s| resolve_url(s, page)).collect();
    m.videos = m.videos.iter().filter_map(|s| resolve_url(s, page)).collect();

    // YouTube: add high-res thumbnails derived from the video id.
    let host = page.host_str().unwrap_or("").to_ascii_lowercase();
    if host.contains("youtube") || host.contains("youtu.be") {
        if let Some(id) = youtube_id(page.as_str()) {
            m.images.insert(0, format!("https://img.youtube.com/vi/{id}/maxresdefault.jpg"));
            m.images.push(format!("https://img.youtube.com/vi/{id}/hqdefault.jpg"));
        }
    }
    dedup(&mut m.images);
    dedup(&mut m.videos);
    m
}

fn title_tag(html: &str) -> String {
    let Some(i) = find_ci(html, "<title", 0) else { return String::new() };
    let Some(gt) = html[i..].find('>') else { return String::new() };
    let start = i + gt + 1;
    let Some(lt) = html[start..].find('<') else { return String::new() };
    decode_entities(html[start..start + lt].trim())
}

/// First `v=XXXXXXXXXXX` or `youtu.be/XXXXXXXXXXX` (11 id chars) in the URL.
pub fn youtube_id(url: &str) -> Option<String> {
    let is_id = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
    let mut best: Option<(usize, String)> = None;
    for marker in ["v=", "youtu.be/"] {
        let mut from = 0;
        while let Some(p) = url[from..].find(marker) {
            let s = from + p + marker.len();
            let id: String = url[s..].chars().take(11).collect();
            if id.chars().count() == 11 && id.chars().all(is_id) {
                if best.as_ref().is_none_or(|(bp, _)| p + from < *bp) {
                    best = Some((from + p, id));
                }
                break;
            }
            from += p + 1;
        }
    }
    best.map(|(_, id)| id)
}

/// Keep only characters that are safe in a file name.
pub fn sanitize_name(s: &str) -> String {
    let t: String = s
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .take(40)
        .collect();
    if t.is_empty() { "social".to_owned() } else { t }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    #[test]
    fn domain_allowlist_blocks_lookalikes() {
        assert!(is_allowed_domain(&u("https://www.youtube.com/watch?v=x"), &[]));
        assert!(is_allowed_domain(&u("https://sub.imgur.com/a"), &[]));
        assert!(!is_allowed_domain(&u("https://evilyoutube.com/"), &[]));
        assert!(!is_allowed_domain(&u("https://youtube.com.evil.io/"), &[]));
        assert!(!is_allowed_domain(&u("https://example.com/"), &[]));
        assert!(is_allowed_domain(&u("https://cdn.example.com/"), &["example.com".to_owned()]));
    }

    #[test]
    fn ssrf_ip_classification() {
        for bad in [
            "127.0.0.1", "10.1.2.3", "172.16.0.1", "192.168.1.1", "169.254.169.254", "0.0.0.0", "100.64.0.1",
            "::1", "fe80::1", "fc00::1", "::ffff:127.0.0.1", "::ffff:10.0.0.1", "224.0.0.1", "255.255.255.255",
        ] {
            assert!(is_forbidden_ip(bad.parse().unwrap()), "{bad} should be forbidden");
        }
        for ok in ["8.8.8.8", "93.184.216.34", "2606:4700:4700::1111"] {
            assert!(!is_forbidden_ip(ok.parse().unwrap()), "{ok} should be allowed");
        }
    }

    #[test]
    fn check_url_rules() {
        assert!(check_url(&u("https://example.com/a"), false).is_ok());
        assert!(check_url(&u("ftp://example.com/a"), false).is_err());
        assert!(check_url(&u("http://127.0.0.1/"), false).is_err());
        assert!(check_url(&u("http://[::1]/"), false).is_err());
        assert!(check_url(&u("http://localhost/"), false).is_err());
        assert!(check_url(&u("http://foo.localhost/"), false).is_err());
        assert!(check_url(&u("http://169.254.169.254/latest/meta-data"), false).is_err());
        assert!(check_url(&u("http://2130706433/"), false).is_err(), "decimal IP is normalized by url crate");
        assert!(check_url(&u("https://example.com:8080/"), false).is_err());
        assert!(check_url(&u("https://user:pw@example.com/"), false).is_err());
        assert!(check_url(&u("http://127.0.0.1:9/"), true).is_ok());
    }

    #[test]
    fn parses_og_and_twitter_tags_in_either_attribute_order() {
        let html = r#"<html><head><title>Fallback</title>
            <meta property="og:image" content="/a.jpg">
            <meta content="https://cdn.test/b.png?x=1&amp;y=2" property='og:image'>
            <META NAME="twitter:image" CONTENT="https://cdn.test/c.webp">
            <meta property="og:video" content="https://cdn.test/v.mp4">
            <meta property="og:title" content="Hello &amp; welcome">
            <meta property="og:description" content="desc">
            <meta property="og:site_name" content="Site">
            <meta property="og:image" content="javascript:alert(1)">
            <meta property="og:image" content="data:image/png;base64,AAAA">
            <meta property="og:image" content="/a.jpg">
        </head></html>"#;
        let m = extract_media_from_html(html, &u("https://site.test/page"));
        assert_eq!(
            m.images,
            vec!["https://site.test/a.jpg", "https://cdn.test/b.png?x=1&y=2", "https://cdn.test/c.webp"]
        );
        assert_eq!(m.videos, vec!["https://cdn.test/v.mp4"]);
        assert_eq!(m.title, "Hello & welcome");
        assert_eq!(m.description, "desc");
        assert_eq!(m.site_name, "Site");
    }

    #[test]
    fn falls_back_to_title_tag_and_survives_garbage() {
        let m = extract_media_from_html("<title> Plain </title>", &u("https://x.test/"));
        assert_eq!(m.title, "Plain");
        assert!(m.images.is_empty());
        for junk in ["", "<", "<meta", "<meta ", "<meta content=\"", "<meta property=og:image content=", "<title", "<title>", "\u{0}\u{1}<meta/>", "<meta property=\"og:image\" content=\"\">"] {
            let _ = extract_media_from_html(junk, &u("https://x.test/"));
        }
    }

    #[test]
    fn handles_multibyte_input_without_panicking() {
        let html = "<meta property=\"og:title\" content=\"日本語タイトル\"><meta property=\"og:image\" content=\"/é.jpg\">é<title>ß</title>";
        let m = extract_media_from_html(html, &u("https://x.test/"));
        assert_eq!(m.title, "日本語タイトル");
        assert_eq!(m.images.len(), 1);
    }

    #[test]
    fn youtube_thumbnails_are_added() {
        let m = extract_media_from_html("", &u("https://www.youtube.com/watch?v=dQw4w9WgXcQ"));
        assert_eq!(m.images.first().unwrap(), "https://img.youtube.com/vi/dQw4w9WgXcQ/maxresdefault.jpg");
        assert_eq!(m.images.last().unwrap(), "https://img.youtube.com/vi/dQw4w9WgXcQ/hqdefault.jpg");
        assert_eq!(youtube_id("https://youtu.be/dQw4w9WgXcQ?t=3").as_deref(), Some("dQw4w9WgXcQ"));
        assert_eq!(youtube_id("https://youtube.com/watch?v=short"), None);
    }

    #[test]
    fn entities_decode_safely() {
        assert_eq!(decode_entities("a&amp;b &#39;x&#x27; &bogus; &"), "a&b 'x' &bogus; &");
        assert_eq!(decode_entities("&#99999999999;"), "&#99999999999;");
    }

    #[test]
    fn sanitizes_names() {
        assert_eq!(sanitize_name("Face book/../x"), "Face_book____x");
        assert_eq!(sanitize_name(""), "social");
    }
}
