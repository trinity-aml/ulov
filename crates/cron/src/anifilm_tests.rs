use super::*;

fn fixture(name: &str) -> String {
    std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/anifilm")
            .join(name),
    )
    .unwrap()
}

/// `TestGuestPageIsDetected` и `TestAuthorizedPageIsNotFlagged`: гостю
/// каталог открыт, гостя отличает только шапка.
#[test]
fn guest_page_is_detected() {
    let guest = fixture("releases_anime_guest.html");
    assert!(logged_out(&guest));
    assert!(!guest.contains(r#"action="/account/login""#));
    let authed = guest.replacen("/account/login", "/account/logout", 1);
    assert!(!logged_out(&authed));
}

/// `TestLoggedOutNeedsBothSides`.
#[test]
fn logged_out_needs_both_sides() {
    for (body, want) in [
        (r#"<a href="/account/login">Вход</a>"#, true),
        (r#"<a href="/account/logout">Выход</a>"#, false),
        ("<div>no header at all</div>", false),
        (
            r#"<a href="/account/login">x</a><a href="/account/logout">y</a>"#,
            false,
        ),
    ] {
        assert_eq!(logged_out(body), want, "{body}");
    }
}

/// Поле CSRF со снимка: `value` до `name`.
#[test]
fn csrf_from_the_snapshot() {
    let (name, token) = find_csrf(&fixture("releases_anime_guest.html")).unwrap();
    assert_eq!(name, "YII_CSRF_TOKEN");
    assert!(token.ends_with("=="), "{token}");
    assert_eq!(
        find_csrf(r#"<input type="hidden" name="_csrf" value="a&amp;b">"#),
        Some(("_csrf".into(), "a&b".into()))
    );
    assert_eq!(find_csrf(r#"<input name="_csrf" value="">"#), None);
}

#[test]
fn login_form_is_sorted_and_escaped() {
    assert_eq!(
        login_form("YII_CSRF_TOKEN", "t+/=", "u ser", "p&="),
        "LoginForm%5Bpass%5D=&LoginForm%5Bpassword%5D=p%26%3D&LoginForm%5Busername%5D=u+ser&YII_CSRF_TOKEN=t%2B%2F%3D"
    );
}
