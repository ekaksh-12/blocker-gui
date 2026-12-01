use blocker::normalize_domain;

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
    assert_eq!(normalize_domain("  Reddit.com ").as_deref(), Some("reddit.com"));
    assert_eq!(normalize_domain("news.google.com").as_deref(), Some("news.google.com"));
}

#[test]
fn strips_ports() {
    assert_eq!(normalize_domain("example.com:8080").as_deref(), Some("example.com"));
}

#[test]
fn rejects_noise() {
    assert_eq!(normalize_domain(""), None);
    assert_eq!(normalize_domain("   "), None);
    assert_eq!(normalize_domain("not a domain"), None);
    assert_eq!(normalize_domain("localhost"), None);
    assert_eq!(normalize_domain("https://"), None);
}
