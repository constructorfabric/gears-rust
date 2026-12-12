use super::*;

#[test]
fn config_defaults_are_applied() {
    let cfg: ClickHousePluginConfig = serde_json::from_str("{}").unwrap();
    assert_eq!(cfg.vendor, "constructorfabric");
    assert_eq!(cfg.priority, 11);
    assert_eq!(cfg.request_timeout_secs, 30);
    assert_eq!(cfg.retention_period_secs, 365 * 86_400);
    assert!(cfg.database_url.expose_secret().is_empty());
    assert!(!cfg.allow_insecure_http);
    assert!(
        cfg.async_insert,
        "async inserts are on by default: the write path is one INSERT per \
         request, so without server-side coalescing a request-shaped ingest \
         stream writes one small part per record"
    );
    assert!(cfg.dedup_lookup);
}

#[test]
fn dedup_lookup_can_be_disabled_from_config() {
    let json = r#"{ "database_url": "https://u:p@h/db", "dedup_lookup": false }"#;
    let cfg: ClickHousePluginConfig = serde_json::from_str(json).unwrap();
    assert!(!cfg.dedup_lookup);
}

/// The escape hatch must actually be reachable from config. `serde(default,
/// deny_unknown_fields)` means a typo'd key hard-fails rather than silently
/// leaving the default on, so this pins the field name as much as the wiring.
#[test]
fn async_insert_can_be_disabled_from_config() {
    let json = r#"{ "database_url": "https://u:p@h/db", "async_insert": false }"#;
    let cfg: ClickHousePluginConfig = serde_json::from_str(json).unwrap();
    assert!(!cfg.async_insert);
    cfg.validate()
        .expect("disabling async inserts is a valid configuration");
}

/// `wait_for_async_insert = 1` charges the server-side buffer flush against the
/// request budget, so too small a budget turns every insert into an
/// intermittent timeout that reads as backend flakiness. Failing at startup
/// with both values named is strictly better.
#[test]
fn validate_rejects_a_request_timeout_too_small_for_async_insert() {
    let json = r#"{ "database_url": "https://u:p@h/db", "request_timeout_secs": 1 }"#;
    let cfg: ClickHousePluginConfig = serde_json::from_str(json).unwrap();
    assert!(
        cfg.async_insert,
        "the default must be what is under test here"
    );
    let err = cfg
        .validate()
        .expect_err("a 1s budget cannot absorb the async-insert buffer flush");
    assert!(
        err.contains("request_timeout_secs = 1"),
        "the error must name the offending value: {err}"
    );
    assert!(
        err.contains("async_insert"),
        "the error must name the other half of the invariant so an operator \
         can act on either: {err}"
    );
}

/// The floor is scoped to the interaction — it must not tighten
/// `request_timeout_secs` for deployments that have opted out of async inserts.
#[test]
fn validate_accepts_a_small_request_timeout_when_async_insert_is_disabled() {
    let json = r#"{
        "database_url": "https://u:p@h/db",
        "request_timeout_secs": 1,
        "async_insert": false
    }"#;
    let cfg: ClickHousePluginConfig = serde_json::from_str(json).unwrap();
    cfg.validate()
        .expect("the async-insert floor must not apply when async inserts are off");
}

/// The boundary is inclusive: exactly the floor is accepted.
#[test]
fn validate_accepts_the_async_insert_timeout_floor() {
    let json = format!(
        r#"{{ "database_url": "https://u:p@h/db", "request_timeout_secs": {MIN_ASYNC_INSERT_TIMEOUT_SECS} }}"#
    );
    let cfg: ClickHousePluginConfig = serde_json::from_str(&json).unwrap();
    assert!(cfg.async_insert);
    cfg.validate()
        .expect("request_timeout_secs exactly at the floor must be accepted");
}

/// A zero timeout must keep its own clearer error rather than being absorbed by
/// the async-insert floor check, which is why the two are ordered as they are.
#[test]
fn a_zero_request_timeout_reports_the_zero_error_not_the_async_insert_floor() {
    let json = r#"{ "database_url": "https://u:p@h/db", "request_timeout_secs": 0 }"#;
    let cfg: ClickHousePluginConfig = serde_json::from_str(json).unwrap();
    let err = cfg.validate().expect_err("zero is invalid");
    assert_eq!(
        err, "request_timeout_secs must be > 0",
        "unexpected error: {err}"
    );
}

#[test]
fn validate_rejects_empty_database_url() {
    let cfg: ClickHousePluginConfig = serde_json::from_str("{}").unwrap();
    assert!(cfg.validate().is_err());
}

/// A non-URL `database_url` is rejected at validate time rather than reaching
/// `build_client`, which would otherwise fall back to using the string verbatim
/// as the endpoint and silently drop any embedded credentials.
#[test]
fn validate_rejects_unparseable_database_url() {
    let json = r#"{ "database_url": "not-a-url", "allow_insecure_http": true }"#;
    let cfg: ClickHousePluginConfig = serde_json::from_str(json).unwrap();
    let err = cfg
        .validate()
        .expect_err("a non-URL database_url must be rejected");
    assert!(
        err.contains("valid absolute URL"),
        "unexpected error: {err}"
    );
}

/// A percent-encoded password that decodes to invalid UTF-8 (a truncated or
/// corrupted secret) must fail validation at startup. The previous lossy
/// decode silently substituted U+FFFD, so the gear registered and then looped
/// on authentication failures with the root cause misattributed.
#[test]
fn validate_rejects_invalid_utf8_in_password() {
    let json = r#"{ "database_url": "http://u:p%FF@h/db", "allow_insecure_http": true }"#;
    let cfg: ClickHousePluginConfig = serde_json::from_str(json).unwrap();
    let err = cfg
        .validate()
        .expect_err("invalid UTF-8 in the password must be rejected");
    assert!(
        err.contains("password") && err.contains("UTF-8"),
        "unexpected error: {err}"
    );
    assert!(
        !err.contains("p%FF"),
        "error must not leak the credential: {err}"
    );
}

#[test]
fn validate_rejects_invalid_utf8_in_username() {
    let json = r#"{ "database_url": "http://u%FF:p@h/db", "allow_insecure_http": true }"#;
    let cfg: ClickHousePluginConfig = serde_json::from_str(json).unwrap();
    let err = cfg
        .validate()
        .expect_err("invalid UTF-8 in the username must be rejected");
    assert!(
        err.contains("username") && err.contains("UTF-8"),
        "unexpected error: {err}"
    );
}

/// Strict decoding only rejects *invalid* UTF-8; a well-formed multibyte
/// sequence (`%C3%A9` = `é`) is an ordinary credential and must pass.
#[test]
fn validate_accepts_percent_encoded_non_ascii_utf8_userinfo() {
    let json = r#"{ "database_url": "http://u:p%C3%A9@h/db", "allow_insecure_http": true }"#;
    let cfg: ClickHousePluginConfig = serde_json::from_str(json).unwrap();
    cfg.validate()
        .expect("valid multibyte UTF-8 credentials must pass validation");
}

#[test]
fn validate_rejects_zero_request_timeout() {
    let json = r#"{ "database_url": "http://u:p@h/db", "request_timeout_secs": 0 }"#;
    let cfg: ClickHousePluginConfig = serde_json::from_str(json).unwrap();
    assert!(cfg.validate().is_err());
}

/// The client-side deadline must sit strictly *past* the server-side budget,
/// so that when the server is answering it is the server's own descriptive
/// timeout that surfaces, not a bare client-side one.
#[test]
fn client_deadline_is_the_request_timeout_plus_the_grace_margin() {
    let json = r#"{ "database_url": "https://u:p@h/db", "request_timeout_secs": 12 }"#;
    let cfg: ClickHousePluginConfig = serde_json::from_str(json).unwrap();
    assert_eq!(
        cfg.client_deadline(),
        std::time::Duration::from_secs(12 + CLIENT_DEADLINE_GRACE_SECS)
    );

    let default_cfg = ClickHousePluginConfig::default();
    assert_eq!(
        default_cfg.client_deadline(),
        std::time::Duration::from_secs(30 + CLIENT_DEADLINE_GRACE_SECS),
        "the default config must also get a deadline past its server-side budget"
    );
}

/// `validate` bounds `request_timeout_secs` only from below, so the grace add
/// has to saturate rather than overflow.
#[test]
fn client_deadline_saturates_instead_of_overflowing() {
    let json = format!(
        r#"{{ "database_url": "https://u:p@h/db", "request_timeout_secs": {} }}"#,
        u64::MAX
    );
    let cfg: ClickHousePluginConfig = serde_json::from_str(&json).unwrap();
    assert_eq!(
        cfg.client_deadline(),
        std::time::Duration::from_secs(u64::MAX)
    );
}

#[test]
fn validate_rejects_zero_retention() {
    let json = r#"{ "database_url": "http://u:p@h/db", "retention_period_secs": 0 }"#;
    let cfg: ClickHousePluginConfig = serde_json::from_str(json).unwrap();
    let err = cfg.validate().unwrap_err();
    assert!(
        err.contains("retention_period_secs"),
        "a zero retention window would drop every row immediately, got: {err}"
    );
}

#[test]
fn validate_rejects_excessive_retention() {
    let json = format!(
        r#"{{ "database_url": "http://u:p@h/db", "retention_period_secs": {} }}"#,
        u64::MAX
    );
    let cfg: ClickHousePluginConfig = serde_json::from_str(&json).unwrap();
    let err = cfg.validate().unwrap_err();
    assert!(
        err.contains("retention_period_secs"),
        "an absurd retention window must be rejected before it reaches ClickHouse, got: {err}"
    );
}

#[test]
fn validate_accepts_large_but_sane_retention() {
    let ten_years = 10u64 * 365 * 86_400;
    let json = format!(
        r#"{{ "database_url": "https://u:p@h/db", "retention_period_secs": {ten_years} }}"#
    );
    let cfg: ClickHousePluginConfig = serde_json::from_str(&json).unwrap();
    assert!(cfg.validate().is_ok());
}

/// A blank `vendor` would otherwise surface as an opaque failure at GTS
/// instance registration, long after config load.
#[test]
fn validate_rejects_blank_vendor() {
    for vendor in ["", "   "] {
        let json = format!(r#"{{ "database_url": "https://u:p@h/db", "vendor": "{vendor}" }}"#);
        let cfg: ClickHousePluginConfig = serde_json::from_str(&json).unwrap();
        let err = cfg
            .validate()
            .expect_err("a blank vendor must be rejected at config-validation time");
        assert!(err.contains("vendor"), "unexpected error: {err}");
    }
}

#[test]
fn validate_accepts_well_formed_config() {
    let json = r#"{ "database_url": "https://user:pass@ch:8123/usage" }"#;
    let cfg: ClickHousePluginConfig = serde_json::from_str(json).unwrap();
    assert!(cfg.validate().is_ok());
}

#[test]
fn validate_rejects_plaintext_http_database_url_by_default() {
    let json = r#"{ "database_url": "http://u:p@h/db" }"#;
    let cfg: ClickHousePluginConfig = serde_json::from_str(json).unwrap();
    assert!(
        !cfg.allow_insecure_http,
        "allow_insecure_http must default to false"
    );
    let err = cfg.validate().unwrap_err();
    assert!(
        err.contains("allow_insecure_http"),
        "a plaintext http:// database_url must be rejected unless allow_insecure_http is set, \
         got: {err}"
    );
}

#[test]
fn validate_accepts_plaintext_http_database_url_with_explicit_override() {
    let json = r#"{ "database_url": "http://u:p@h/db", "allow_insecure_http": true }"#;
    let cfg: ClickHousePluginConfig = serde_json::from_str(json).unwrap();
    assert!(
        cfg.validate().is_ok(),
        "an explicit allow_insecure_http override must permit a plaintext database_url"
    );
}

#[test]
fn validate_accepts_https_database_url_without_override() {
    let json = r#"{ "database_url": "https://u:p@h/db" }"#;
    let cfg: ClickHousePluginConfig = serde_json::from_str(json).unwrap();
    assert!(
        cfg.validate().is_ok(),
        "a https:// database_url never needs allow_insecure_http"
    );
}

/// URL schemes are case-insensitive: a mixed-case `HTTP://` DSN connects in
/// cleartext exactly like `http://`, since the `url` crate lowercases the
/// scheme before the endpoint reaches the client. The TLS gate must therefore
/// catch it too — a prefix test on the raw string does not.
#[test]
fn validate_rejects_mixed_case_plaintext_scheme_by_default() {
    for url in ["HTTP://u:p@h/db", "Http://u:p@h/db"] {
        let json = format!(r#"{{ "database_url": "{url}" }}"#);
        let cfg: ClickHousePluginConfig = serde_json::from_str(&json).unwrap();
        let Err(err) = cfg.validate() else {
            panic!("{url} must be rejected like http://: the scheme is case-insensitive");
        };
        assert!(
            err.contains("allow_insecure_http"),
            "{url} must be refused by the TLS gate, got: {err}"
        );
    }
}

/// The mixed-case gate is symmetric: the override still opts out, so
/// normalizing the scheme tightened the check without breaking the escape hatch.
#[test]
fn validate_accepts_mixed_case_plaintext_scheme_with_explicit_override() {
    let json = r#"{ "database_url": "HTTP://u:p@h/db", "allow_insecure_http": true }"#;
    let cfg: ClickHousePluginConfig = serde_json::from_str(json).unwrap();
    assert!(
        cfg.validate().is_ok(),
        "an explicit allow_insecure_http override must permit a mixed-case plaintext database_url"
    );
}

#[test]
fn validate_accepts_mixed_case_tls_scheme_without_override() {
    let json = r#"{ "database_url": "HTTPS://u:p@h/db" }"#;
    let cfg: ClickHousePluginConfig = serde_json::from_str(json).unwrap();
    assert!(
        cfg.validate().is_ok(),
        "a mixed-case HTTPS:// database_url is encrypted and never needs the override"
    );
}

/// The `clickhouse` client speaks only `ClickHouse`'s HTTP interface, so any
/// other scheme — including the native-protocol `clickhouse://` URL an operator
/// might reach for by habit — is a misconfiguration. Rejecting it here turns an
/// opaque first-query failure into a startup error naming the scheme.
#[test]
fn validate_rejects_non_http_schemes() {
    for url in [
        "ftp://h/db",
        "file:///tmp/db",
        "clickhouse://ch:9000/db",
        "tcp://ch:9000",
        // A bare `host:port` is not a relative URL: `Url::parse` reads `ch` as
        // the scheme and `8123` as the path, so it clears the well-formedness
        // check and only the scheme allowlist catches it.
        "ch:8123",
    ] {
        let json = format!(r#"{{ "database_url": "{url}" }}"#);
        let cfg: ClickHousePluginConfig = serde_json::from_str(&json).unwrap();
        let Err(err) = cfg.validate() else {
            panic!("{url} must be rejected: the ClickHouse client is HTTP-only");
        };
        assert!(
            err.contains("scheme"),
            "{url} must be refused with a scheme error, got: {err}"
        );
    }
}

/// `allow_insecure_http` is consent to skip TLS, not consent to a scheme the
/// client cannot speak. The two checks stay independent.
#[test]
fn validate_rejects_non_http_schemes_even_with_the_insecure_override() {
    let json = r#"{ "database_url": "clickhouse://ch:9000/db", "allow_insecure_http": true }"#;
    let cfg: ClickHousePluginConfig = serde_json::from_str(json).unwrap();
    let err = cfg
        .validate()
        .expect_err("allow_insecure_http must not admit a non-HTTP scheme");
    assert!(err.contains("scheme"), "unexpected error: {err}");
}

/// The scheme is the only part of the DSN that may appear in the error: the URL
/// carries credentials and is otherwise never surfaced.
#[test]
fn scheme_rejection_does_not_leak_the_database_url() {
    let json = r#"{ "database_url": "ftp://chuser:sup3r-s3cret@ch:2121/usage" }"#;
    let cfg: ClickHousePluginConfig = serde_json::from_str(json).unwrap();
    let err = cfg.validate().unwrap_err();
    assert!(
        !err.contains("sup3r-s3cret") && !err.contains("chuser"),
        "the scheme rejection must not echo the DSN, got: {err}"
    );
}

#[test]
fn config_rejects_unknown_fields() {
    let json = r#"{ "database_url": "http://u:p@h/db", "nope": true }"#;
    assert!(serde_json::from_str::<ClickHousePluginConfig>(json).is_err());
}

#[test]
fn expand_vars_expands_database_url_placeholders() {
    use toolkit::var_expand::ExpandVars;
    let json = r#"{ "database_url": "http://u:${UC_CH_DSN_PORT_CANARY_9f3a:-8123}/db" }"#;
    let mut cfg: ClickHousePluginConfig = serde_json::from_str(json).unwrap();
    cfg.expand_vars()
        .expect("expand_vars should resolve placeholders");
    assert_eq!(cfg.database_url.expose_secret(), "http://u:8123/db");
}

#[test]
fn debug_does_not_leak_database_url_password() {
    let json = r#"{ "database_url": "http://chuser:sup3r-s3cret@ch:8123/usage" }"#;
    let cfg: ClickHousePluginConfig = serde_json::from_str(json).unwrap();
    let dump = format!("{cfg:?}");
    assert!(
        !dump.contains("sup3r-s3cret"),
        "Debug of the config must not leak the URL password; got: {dump}"
    );
}

// ---------------------------------------------------------------------------
// Cluster topology block
// ---------------------------------------------------------------------------

fn cluster_cfg(cluster_json: &str) -> ClickHousePluginConfig {
    let json = format!(
        r#"{{ "database_url": "https://u:p@h/db", "async_insert": false, "cluster": {cluster_json} }}"#
    );
    serde_json::from_str(&json).unwrap()
}

#[test]
fn cluster_is_off_by_default() {
    let cfg: ClickHousePluginConfig = serde_json::from_str("{}").unwrap();
    assert!(cfg.cluster.is_none());
}

#[test]
fn cluster_block_defaults_the_local_table_names() {
    let cfg = cluster_cfg(r#"{ "name": "uc" }"#);
    cfg.validate()
        .expect("a named cluster with defaults is valid");
    let c = cfg.cluster.unwrap();
    assert_eq!(c.records_local_table, "usage_records_local");
    assert_eq!(c.catalog_local_table, "usage_type_catalog_local");
    assert!(
        c.zoo_path.is_none(),
        "the server's default replica path applies unless configured"
    );
    assert!(c.insert_quorum.is_none());
    assert!(
        !c.manage_schema,
        "the operator owns the cluster DDL by default"
    );
    assert_eq!(c.migration_statement_timeout_secs, 3600);
    assert_eq!(c.migration_deadline(), std::time::Duration::from_secs(3605));
}

#[test]
fn cluster_zoo_path_accepts_a_template_that_separates_shards_and_tables() {
    for ok in [
        "/clickhouse/tables/{shard}/{database}/{table}",
        "/clickhouse/tables/{uuid}/{shard}",
        "/ch-prod/usage.v1/{shard}/{table}",
    ] {
        let cfg = cluster_cfg(&format!(r#"{{ "name": "uc", "zoo_path": "{ok}" }}"#));
        cfg.validate().unwrap_or_else(|e| panic!("{ok}: {e}"));
        assert_eq!(cfg.cluster.unwrap().zoo_path.as_deref(), Some(ok));
    }
}

/// One path serves both local tables on every shard and is rendered into a
/// quoted SQL string, so a path that cannot tell them apart, or that carries
/// anything beyond path characters and macros, is refused.
#[test]
fn cluster_zoo_path_rejects_a_colliding_or_unsafe_path() {
    for (bad, why) in [
        ("", "absolute"),
        ("clickhouse/{shard}/{table}", "absolute"),
        ("/clickhouse/{database}/{table}", "{shard}"),
        ("/clickhouse/{shard}/{database}", "{table}"),
        ("/clickhouse/{shard}/{replica}/{table}", "{replica}"),
        ("/clickhouse/{shard}/{server_uuid}/{table}", "{server_uuid}"),
        ("/clickhouse/{shard}/{table}'", "may only contain"),
        ("/clickhouse/{shard}/{table} x", "may only contain"),
        (r"/clickhouse/{shard}/{table}\\", "may only contain"),
    ] {
        let err = cluster_cfg(&format!(r#"{{ "name": "uc", "zoo_path": "{bad}" }}"#))
            .validate()
            .unwrap_err();
        assert!(
            err.contains("cluster.zoo_path") && err.contains(why),
            "{bad}: {err}"
        );
    }
}

#[test]
fn cluster_migration_timeout_must_be_positive() {
    let err = cluster_cfg(r#"{ "name": "uc", "migration_statement_timeout_secs": 0 }"#)
        .validate()
        .unwrap_err();
    assert!(err.contains("migration_statement_timeout_secs"), "{err}");
}

/// Identifiers are interpolated into `ON CLUSTER` / `ALTER TABLE`, so anything
/// beyond a plain identifier — including the empty default name — is refused.
#[test]
fn cluster_identifiers_must_be_plain() {
    for bad in [
        "{ }",
        r#"{ "name": "uc; DROP TABLE x" }"#,
        r#"{ "name": "1uc" }"#,
        r#"{ "name": "uc", "records_local_table": "db.t" }"#,
        r#"{ "name": "uc", "catalog_local_table": "t`" }"#,
    ] {
        let err = cluster_cfg(bad).validate().unwrap_err();
        assert!(err.contains("plain ClickHouse identifier"), "{bad}: {err}");
    }
}

#[test]
fn cluster_local_tables_must_differ() {
    let err =
        cluster_cfg(r#"{ "name": "uc", "records_local_table": "t", "catalog_local_table": "t" }"#)
            .validate()
            .unwrap_err();
    assert!(err.contains("must differ"), "{err}");
}

/// A local table named after a `Distributed` table or the migration tracker
/// would collide with the plugin's own DDL.
#[test]
fn cluster_local_tables_must_not_take_a_reserved_name() {
    for reserved in [
        "usage_records",
        "usage_type_catalog",
        "usage_collector_migrations",
    ] {
        for field in ["records_local_table", "catalog_local_table"] {
            let err = cluster_cfg(&format!(r#"{{ "name": "uc", "{field}": "{reserved}" }}"#))
                .validate()
                .unwrap_err();
            assert!(
                err.contains("reserved") && err.contains(field),
                "{field} = {reserved}: {err}"
            );
        }
    }
}

#[test]
fn cluster_insert_quorum_accepts_auto_or_a_positive_count() {
    for ok in ["auto", "2"] {
        cluster_cfg(&format!(r#"{{ "name": "uc", "insert_quorum": "{ok}" }}"#))
            .validate()
            .unwrap_or_else(|e| panic!("{ok}: {e}"));
    }
    for bad in ["0", "majority", "-1"] {
        let err = cluster_cfg(&format!(r#"{{ "name": "uc", "insert_quorum": "{bad}" }}"#))
            .validate()
            .unwrap_err();
        assert!(err.contains("insert_quorum"), "{bad}: {err}");
    }
}

/// Async inserts are supported on a cluster: the flushed block goes through
/// the `Distributed` table in the foreground (`distributed_foreground_insert =
/// 1`) and `wait_for_async_insert = 1` waits for that delivery, so the default
/// `async_insert = true` stays on and validation accepts it.
#[test]
fn cluster_accepts_async_insert() {
    let json = r#"{ "database_url": "https://u:p@h/db", "cluster": { "name": "uc" } }"#;
    let cfg: ClickHousePluginConfig = serde_json::from_str(json).unwrap();
    assert!(
        cfg.async_insert,
        "the default must be what is under test here"
    );
    cfg.validate()
        .expect("a cluster topology with async inserts is a valid configuration");
}

/// The explicit form, as the README's cluster example spells it, together
/// with a quorum — the full supported cluster ingest configuration.
#[test]
fn cluster_accepts_explicit_async_insert_with_a_quorum() {
    let json = r#"{ "database_url": "https://u:p@h/db", "async_insert": true,
                    "cluster": { "name": "uc", "insert_quorum": "auto" } }"#;
    let cfg: ClickHousePluginConfig = serde_json::from_str(json).unwrap();
    cfg.validate()
        .expect("async_insert + insert_quorum must validate");
    assert!(cfg.async_insert);
}

/// The async-insert timeout floor applies on a cluster exactly as on a single
/// node: the flush wait and the foreground shard delivery share one budget.
#[test]
fn cluster_keeps_the_async_insert_timeout_floor() {
    let json = r#"{ "database_url": "https://u:p@h/db", "request_timeout_secs": 1,
                    "cluster": { "name": "uc" } }"#;
    let cfg: ClickHousePluginConfig = serde_json::from_str(json).unwrap();
    let err = cfg.validate().unwrap_err();
    assert!(err.contains("async_insert"), "{err}");
}

#[test]
fn cluster_block_rejects_unknown_keys() {
    let json = r#"{ "database_url": "https://u:p@h/db", "async_insert": false,
                    "cluster": { "name": "uc", "shards": 2 } }"#;
    assert!(serde_json::from_str::<ClickHousePluginConfig>(json).is_err());
}
