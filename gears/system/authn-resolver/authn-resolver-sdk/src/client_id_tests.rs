use super::{LOGGED_CLIENT_ID_MAX_BYTES, LoggedClientId, is_well_formed_client_id};

#[test]
fn printable_ascii_is_well_formed() {
    assert!(is_well_formed_client_id("svc-orders"));
    assert!(is_well_formed_client_id(
        "a b~!\"#$%&'()*+,-./:;<=>?@[\\]^_`{|}"
    ));
    assert!(is_well_formed_client_id(&"x".repeat(4096)), "no length cap");
}

#[test]
fn blank_or_non_vschar_is_refused() {
    for id in [
        "",
        "   ",
        "svc\n",
        "svc\r\nx",
        "svc\t",
        "svc\u{7f}",
        "svc\u{0}",
        "svc\u{441}",
        "svc\u{a0}",
    ] {
        assert!(!is_well_formed_client_id(id), "{id:?}");
    }
}

#[test]
fn a_short_id_is_logged_as_is() {
    assert_eq!(LoggedClientId("svc-orders").to_string(), "svc-orders");
    let at_cap = "a".repeat(LOGGED_CLIENT_ID_MAX_BYTES);
    assert_eq!(LoggedClientId(&at_cap).to_string(), at_cap);
}

#[test]
fn a_long_id_is_logged_as_a_bounded_prefix() {
    let long = format!(
        "{}{}",
        "a".repeat(LOGGED_CLIENT_ID_MAX_BYTES),
        "z".repeat(10)
    );

    let logged = LoggedClientId(&long).to_string();

    assert_eq!(
        logged,
        format!("{}...(+10 bytes)", "a".repeat(LOGGED_CLIENT_ID_MAX_BYTES))
    );
    assert!(!logged.contains('z'), "nothing past the prefix");
}

#[test]
fn a_malformed_id_is_logged_by_length_only() {
    let logged = LoggedClientId("svc\ninjected=1").to_string();

    assert_eq!(logged, "<malformed client_id, 14 bytes>");
    assert!(!logged.contains("injected"), "{logged}");
}
