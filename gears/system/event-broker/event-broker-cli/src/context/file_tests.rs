use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use super::{
    ClaimNames, ContextEntry, ContextFile, ContextFileError, ContextIdentity, ContextTls,
    FileLocation, IdentityClaims,
};
use crate::context::ResolveError;
use crate::exit::ExitCode;
use crate::signin::TokenSource;
use crate::transport::RawBrokerUrl;

fn raw(url: &str) -> RawBrokerUrl {
    // The parse error type is `Infallible`, so the binding always succeeds.
    match url.parse::<RawBrokerUrl>() {
        Ok(raw) => raw,
    }
}

#[test]
fn the_config_file_rejects_unknown_keys_and_duplicates() {
    let path = Path::new("/etc/eventctl/config.yaml");
    let invalid_at = |line, column| {
        Err(ContextFileError::Invalid {
            location: Some(FileLocation { line, column }),
        })
    };
    let not_one_token_source = || {
        Err(ContextFileError::NotOneTokenSource {
            context: "a".to_owned(),
        })
    };
    let cases = [
        (
            "unknown top-level key",
            "planted-secret-value: 1\ncontexts: {}\n",
            invalid_at(1, 1),
        ),
        (
            "registry in a context",
            "contexts:\n  a:\n    registry: http://127.0.0.1:8080\n",
            Ok(ContextFile {
                current_context: None,
                contexts: BTreeMap::from([(
                    "a".to_owned(),
                    ContextEntry {
                        broker: None,
                        registry: Some(raw("http://127.0.0.1:8080")),
                        token: None,
                        identity: None,
                        allow_insecure_http: false,
                        tls: None,
                    },
                )]),
            }),
        ),
        (
            "kind password",
            "contexts:\n  a:\n    auth:\n      kind: password\n      password-env: P\n",
            invalid_at(4, 7),
        ),
        (
            "both token-env and token-file",
            "contexts:\n  a:\n    auth:\n      kind: static-bearer\n      token-env: T\n      token-file: t\n",
            not_one_token_source(),
        ),
        (
            "neither token-env nor token-file",
            "contexts:\n  a:\n    auth:\n      kind: static-bearer\n",
            not_one_token_source(),
        ),
        (
            "an empty token-env alone",
            "contexts:\n  a:\n    auth:\n      kind: static-bearer\n      token-env: \"\"\n",
            not_one_token_source(),
        ),
        (
            "an empty token-file alone",
            "contexts:\n  a:\n    auth:\n      kind: static-bearer\n      token-file: \"\"\n",
            not_one_token_source(),
        ),
        (
            "an empty token-env next to a token-file uses the file",
            "contexts:\n  a:\n    auth:\n      kind: static-bearer\n      token-env: \"\"\n      token-file: t\n",
            Ok(ContextFile {
                current_context: None,
                contexts: BTreeMap::from([(
                    "a".to_owned(),
                    ContextEntry {
                        broker: None,
                        registry: None,
                        token: Some(TokenSource::File(PathBuf::from("t"))),
                        identity: None,
                        allow_insecure_http: false,
                        tls: None,
                    },
                )]),
            }),
        ),
        (
            "duplicate context name",
            "contexts:\n  a:\n    broker: http://a.example\n  a:\n    broker: http://b.example\n",
            invalid_at(4, 3),
        ),
        (
            "a claims identity without the tenant claim name",
            "contexts:\n  a:\n    identity:\n      claims:\n        subject: sub\n",
            invalid_at(4, 7),
        ),
        (
            "a claims identity with an empty subject claim name",
            "contexts:\n  a:\n    identity:\n      claims:\n        subject: \"\"\n        tenant: tenant_id\n",
            Err(ContextFileError::IdentityClaimsUnnamed {
                context: "a".to_owned(),
            }),
        ),
        (
            "a claims identity with an empty tenant claim name",
            "contexts:\n  a:\n    identity:\n      claims:\n        subject: sub\n        tenant: \"\"\n",
            Err(ContextFileError::IdentityClaimsUnnamed {
                context: "a".to_owned(),
            }),
        ),
        (
            "values and claims together",
            "contexts:\n  a:\n    identity:\n      subject: s\n      tenant: t\n      claims:\n        subject: sub\n        tenant: tenant_id\n",
            invalid_at(4, 7),
        ),
        (
            "a claims identity",
            "contexts:\n  a:\n    identity:\n      claims:\n        subject: sub\n        tenant: tenant_id\n",
            Ok(ContextFile {
                current_context: None,
                contexts: BTreeMap::from([(
                    "a".to_owned(),
                    ContextEntry {
                        broker: None,
                        registry: None,
                        token: None,
                        identity: Some(ContextIdentity::Claims(IdentityClaims {
                            claims: ClaimNames {
                                subject: "sub".to_owned(),
                                tenant: "tenant_id".to_owned(),
                            },
                        })),
                        allow_insecure_http: false,
                        tls: None,
                    },
                )]),
            }),
        ),
    ];

    // One assert over every case, so a red shows each case that changed.
    let actual: Vec<_> = cases
        .iter()
        .map(|(case, text, _)| {
            let parsed = ContextFile::parse(text).map_err(|error| {
                let exit = ResolveError::InvalidConfig {
                    path: PathBuf::from(path),
                    error: error.clone(),
                }
                .exit_code();
                (error, exit)
            });
            (*case, parsed)
        })
        .collect();
    let expected: Vec<_> = cases
        .into_iter()
        .map(|(case, _, parsed)| (case, parsed.map_err(|error| (error, ExitCode::USAGE))))
        .collect();

    assert_eq!(actual, expected);
}

#[test]
fn a_config_file_round_trips_unchanged() {
    let text = "current-context: e2e-a\ncontexts:\n  bare: {}\n  e2e-a:\n    broker: http://127.0.0.1:8080\n    auth:\n      kind: static-bearer\n      token-file: rel-token\n";

    let parsed = ContextFile::parse(text);

    let Ok(file) = parsed else {
        panic!("the canonical file does not parse");
    };
    let written = file.to_text();
    let Ok(written) = written else {
        panic!("the parsed file cannot be serialized");
    };
    assert_eq!(written, text);
}

#[test]
fn a_claims_identity_round_trips_unchanged() {
    let text = "current-context: e2e-a\ncontexts:\n  e2e-a:\n    identity:\n      claims:\n        subject: sub\n        tenant: tenant_id\n";

    let parsed = ContextFile::parse(text);

    let Ok(file) = parsed else {
        panic!("the canonical file does not parse");
    };
    let written = file.to_text();
    let Ok(written) = written else {
        panic!("the parsed file cannot be serialized");
    };
    assert_eq!(written, text);
}

#[test]
fn allow_insecure_http_parses() {
    let path = Path::new("/etc/eventctl/config.yaml");
    let invalid_at = |line, column| {
        Err(ContextFileError::Invalid {
            location: Some(FileLocation { line, column }),
        })
    };
    let entry = |allow_insecure_http| {
        Ok(ContextFile {
            current_context: None,
            contexts: BTreeMap::from([(
                "a".to_owned(),
                ContextEntry {
                    broker: None,
                    registry: None,
                    token: None,
                    identity: None,
                    allow_insecure_http,
                    tls: None,
                },
            )]),
        })
    };
    let cases = [
        (
            "allow-insecure-http true",
            "contexts:\n  a:\n    allow-insecure-http: true\n",
            entry(true),
        ),
        (
            "allow-insecure-http false",
            "contexts:\n  a:\n    allow-insecure-http: false\n",
            entry(false),
        ),
        (
            "allow-insecure-http a bare string",
            "contexts:\n  a:\n    allow-insecure-http: maybe\n",
            invalid_at(3, 26),
        ),
    ];

    // One assert over every case, so a red shows each case that changed.
    let actual: Vec<_> = cases
        .iter()
        .map(|(case, text, _)| {
            let parsed = ContextFile::parse(text).map_err(|error| {
                let exit = ResolveError::InvalidConfig {
                    path: PathBuf::from(path),
                    error: error.clone(),
                }
                .exit_code();
                (error, exit)
            });
            (*case, parsed)
        })
        .collect();
    let expected: Vec<_> = cases
        .into_iter()
        .map(|(case, _, parsed)| (case, parsed.map_err(|error| (error, ExitCode::USAGE))))
        .collect();

    assert_eq!(actual, expected);
}

fn tls(ca: Option<&str>, certificate: Option<&str>, private_key: Option<&str>) -> ContextTls {
    ContextTls {
        ca: ca.map(PathBuf::from),
        certificate: certificate.map(PathBuf::from),
        private_key: private_key.map(PathBuf::from),
    }
}

#[test]
fn a_tls_block_needs_a_ca_or_a_whole_identity() {
    let with_tls = |tls| {
        Ok(ContextFile {
            current_context: None,
            contexts: BTreeMap::from([(
                "a".to_owned(),
                ContextEntry {
                    broker: None,
                    registry: None,
                    token: None,
                    identity: None,
                    allow_insecure_http: false,
                    tls: Some(Box::new(tls)),
                },
            )]),
        })
    };
    let incomplete = || {
        Err(ContextFileError::TlsIncomplete {
            context: "a".to_owned(),
        })
    };
    let cases = [
        (
            "a ca alone",
            "contexts:\n  a:\n    tls:\n      ca: ca.crt\n",
            with_tls(tls(Some("ca.crt"), None, None)),
        ),
        (
            "an identity alone",
            "contexts:\n  a:\n    tls:\n      certificate: c.crt\n      private-key: c.key\n",
            with_tls(tls(None, Some("c.crt"), Some("c.key"))),
        ),
        (
            "a ca and an identity",
            "contexts:\n  a:\n    tls:\n      ca: ca.crt\n      certificate: c.crt\n      private-key: c.key\n",
            with_tls(tls(Some("ca.crt"), Some("c.crt"), Some("c.key"))),
        ),
        (
            "a certificate without its key",
            "contexts:\n  a:\n    tls:\n      ca: ca.crt\n      certificate: c.crt\n",
            incomplete(),
        ),
        (
            "a key without its certificate",
            "contexts:\n  a:\n    tls:\n      private-key: c.key\n",
            incomplete(),
        ),
        (
            "an empty block",
            "contexts:\n  a:\n    tls: {}\n",
            incomplete(),
        ),
        (
            "an empty ca alone",
            "contexts:\n  a:\n    tls:\n      ca: \"\"\n",
            incomplete(),
        ),
    ];

    // One assert over every case, so a red shows each case that changed.
    let actual: Vec<_> = cases
        .iter()
        .map(|(case, text, _)| (*case, ContextFile::parse(text)))
        .collect();
    let expected: Vec<_> = cases
        .into_iter()
        .map(|(case, _, parsed)| (case, parsed))
        .collect();
    assert_eq!(actual, expected);

    let unknown = ContextFile::parse("contexts:\n  a:\n    tls:\n      key: c.key\n");
    assert!(
        matches!(unknown, Err(ContextFileError::Invalid { .. })),
        "{unknown:?}"
    );
    let exit = ResolveError::InvalidConfig {
        path: PathBuf::from("/etc/eventctl/config.yaml"),
        error: ContextFileError::TlsIncomplete {
            context: "a".to_owned(),
        },
    }
    .exit_code();
    assert_eq!(exit, ExitCode::USAGE);
}

#[test]
fn a_tls_block_round_trips_unchanged() {
    let text = "current-context: prod\ncontexts:\n  prod:\n    broker: https://broker.example:8443\n    tls:\n      ca: ca.crt\n      certificate: client.crt\n      private-key: client.key\n";

    let parsed = ContextFile::parse(text);

    let Ok(file) = parsed else {
        panic!("the canonical file does not parse");
    };
    let written = file.to_text();
    let Ok(written) = written else {
        panic!("the parsed file cannot be serialized");
    };
    assert_eq!(written, text);
}

#[test]
fn tls_paths_are_joined_to_the_config_files_directory() {
    let Ok(file) = ContextFile::parse(
        "contexts:\n  a:\n    tls:\n      ca: ca.crt\n      certificate: c.crt\n      private-key: keys/c.key\n",
    ) else {
        panic!("the file does not parse");
    };
    let Some(entry) = file.context("a") else {
        panic!("the file has context a");
    };
    let dir = Path::new("/etc/eventctl");
    let joined = entry.clone().joined_to(dir);
    assert_eq!(
        joined.tls(),
        Some(&ContextTls {
            ca: Some(dir.join("ca.crt")),
            certificate: Some(dir.join("c.crt")),
            private_key: Some(dir.join("keys/c.key")),
        })
    );
    let spec = joined.tls().map(ContextTls::bundle_spec);
    assert_eq!(
        spec.map(|spec| (spec.ca, spec.reload_interval.is_zero())),
        Some((Some(dir.join("ca.crt")), true))
    );
}
