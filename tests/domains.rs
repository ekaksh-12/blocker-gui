use blocker::{normalize_domain, validate_domain};

#[test]
fn strips_scheme_www_and_path() {
    assert_eq!(
        normalize_domain("https://www.YouTube.com/watch?v=1").as_deref(),
        Some("youtube.com")
    );
    assert_eq!(
        normalize_domain("http://instagram.com/explore").as_deref(),
        Some("instagram.com")
    );
}

#[test]
fn keeps_plain_domains_and_lowercases() {
    assert_eq!(
        normalize_domain("  Reddit.com ").as_deref(),
        Some("reddit.com")
    );
    assert_eq!(
        normalize_domain("news.google.com").as_deref(),
        Some("news.google.com")
    );
}

#[test]
fn strips_ports_and_userinfo() {
    assert_eq!(
        normalize_domain("example.com:8080").as_deref(),
        Some("example.com")
    );
    assert_eq!(
        normalize_domain("https://user:pass@example.com:443/path").as_deref(),
        Some("example.com")
    );
}

#[test]
fn converts_unicode_hostnames() {
    assert_eq!(
        normalize_domain("bücher.de").as_deref(),
        Some("xn--bcher-kva.de")
    );
    assert_eq!(
        normalize_domain("https://例え.jp/news").as_deref(),
        Some("xn--r8jz45g.jp")
    );
    assert_eq!(validate_domain("bücher.de").unwrap(), "xn--bcher-kva.de");
}

#[test]
fn rejects_noise() {
    assert_eq!(normalize_domain(""), None);
    assert_eq!(normalize_domain("   "), None);
    assert_eq!(normalize_domain("not a domain"), None);
    assert_eq!(normalize_domain("localhost"), None);
    assert_eq!(normalize_domain("https://"), None);
    assert_eq!(normalize_domain("127.0.0.1"), None);
}

#[test]
fn rejects_malformed_ports_and_labels() {
    assert_eq!(normalize_domain("example.com:notaport"), None);
    assert_eq!(normalize_domain("example.com:99999"), None);
    assert_eq!(normalize_domain("-bad.example.com"), None);
    assert_eq!(normalize_domain("bad-.example.com"), None);
    let overlong = format!("{}.com", "a".repeat(64));
    assert_eq!(normalize_domain(&overlong), None);
}

#[test]
fn query_fragment_and_credentials_are_ignored() {
    assert_eq!(
        normalize_domain("https://example.com/path?q=1#frag").as_deref(),
        Some("example.com")
    );
    assert_eq!(
        normalize_domain("example.com?q=1").as_deref(),
        Some("example.com")
    );
    assert_eq!(
        normalize_domain("example.com#frag").as_deref(),
        Some("example.com")
    );
}
