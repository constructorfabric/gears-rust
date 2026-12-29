//! `SQLite` DSN parsing and cleaning utilities.
//!
//! Everything here follows the grammar `sqlx` itself uses in
//! `SqliteConnectOptions::from_str`: strip the `sqlite://` / `sqlite:` scheme, split at the
//! first `?`, and form-decode only the query. A `SQLite` DSN is **not** a WHATWG URL, so it is
//! never round-tripped through [`url::Url`] — doing so turns a Windows drive letter into a host
//! and rewrites backslashes.

use std::collections::HashMap;
use std::path::Path;

/// Build a `SQLite` file DSN (without a query string) from a filesystem path.
///
/// Callers append their own `?mode=...` parameters. The result must survive two parsers:
/// `sea-orm`'s `Database::connect`, which runs [`url::Url::parse`] first, and `sqlx`'s
/// `SqliteConnectOptions::from_str`, which strips the `sqlite://` / `sqlite:` scheme.
///
/// On Unix this is `sqlite://<path>`; a relative path gets a `./` prefix (`sqlite://./a b/db`),
/// since `sqlite://a b/db` or `sqlite:123` would be read as a host or port. On Windows `sqlite://W:\x\db` fails `Url::parse` (the
/// drive letter is read as `host:port`), so backslashes become `/` and a drive path is emitted
/// as `sqlite:W:/x/db`. Only this plain drive-letter form `sqlite:C:/...` matches what
/// `libs/toolkit/src/bootstrap/config/mod.rs` emits; that code does not escape `%`/`?`/`#` nor
/// handle `\\?\` / UNC paths. The triple-slash `sqlite:///W:/x` form is avoided because `sqlx` keeps
/// the leading slash and would open `/W:/x`. UNC paths (`\\srv\share\x`, also verbatim
/// `\\?\UNC\...`) become `sqlite:////srv/share/x`, which `sqlx` trims to `//srv/share/x`. A Windows relative path (neither
/// rooted nor a drive path) also gets `./`: `sqlite:./rel/x`.
///
/// `sqlx` splits the DSN at the first `?` and percent-decodes the path, so on every platform
/// `%`, `?` and `#` in the path are written as `%25`, `%3F` and `%23`: `a%20b.db` still opens
/// `a%20b.db`, and a `?` in a directory name does not start the query. DSNs that go through
/// gear config (`DbConnConfig.dsn`, `options.rs` `parse_sqlite_path_from_dsn`) are not
/// percent-decoded there, so a path containing `%`, `?` or `#` is only safe for direct
/// `sqlx` / `sea-orm` connections.
///
/// # Errors
///
/// Returns [`std::io::ErrorKind::InvalidData`] if the path is not valid UTF-8, or if it is a
/// Windows verbatim path that names neither a drive nor a UNC share (such as
/// `\\?\Volume{GUID}\x.db`), which has no `sqlx` DSN form.
pub fn sqlite_file_dsn(path: &Path) -> std::io::Result<String> {
    let s = path.to_str().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("SQLite path is not valid UTF-8: {}", path.display()),
        )
    })?;
    file_dsn(s, cfg!(windows))
}

fn file_dsn(s: &str, windows: bool) -> std::io::Result<String> {
    if !windows {
        let p = escape_path(s);
        // A relative path after `sqlite://` would read its first segment as a URL host, and
        // `sqlite:123` as a port, so it gets a `./` prefix.
        return Ok(if p.starts_with('/') {
            format!("sqlite://{p}")
        } else {
            format!("sqlite://./{p}")
        });
    }

    let native = if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        // Only `\\?\C:\...` maps to a drive path; `\\?\Volume{GUID}\...` and other device
        // forms would fall through to the relative branch and open a file under the working
        // directory instead.
        if !has_drive_prefix(rest) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("SQLite path is a verbatim path without a drive letter: {s}"),
            ));
        }
        rest.to_owned()
    } else {
        s.to_owned()
    };
    let p = escape_path(&native).replace('\\', "/");

    Ok(if p.starts_with("//") {
        format!("sqlite://{p}")
    } else if p.starts_with('/') || has_drive_prefix(&p) {
        format!("sqlite:{p}")
    } else {
        format!("sqlite:./{p}")
    })
}

/// Whether `p` starts with a drive letter and a colon, as in `C:/x`.
fn has_drive_prefix(p: &str) -> bool {
    let b = p.as_bytes();
    b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':'
}

/// Escape the characters `sqlx` would otherwise read as DSN syntax in a path.
fn escape_path(s: &str) -> String {
    s.replace('%', "%25")
        .replace('?', "%3F")
        .replace('#', "%23")
}

/// Split a `SQLite` DSN into its database part and its query part.
///
/// The database part is returned verbatim (still percent-encoded); the query part is [`None`]
/// when the DSN carries no `?`. Mirrors `sqlx`'s scheme trimming exactly, including the fact
/// that a DSN without a scheme is treated as a bare path.
// `pub(crate)` is intentional API hygiene even though the parent `sqlite` module is private
// (clippy::redundant_pub_crate would prefer `pub`), matching `sqlite::path`.
#[allow(clippy::redundant_pub_crate)]
pub(crate) fn split_sqlite_dsn(dsn: &str) -> (&str, Option<&str>) {
    let rest = dsn
        .trim_start_matches("sqlite://")
        .trim_start_matches("sqlite:");

    match rest.split_once('?') {
        Some((database, params)) => (database, Some(params)),
        None => (rest, None),
    }
}

/// Extract Toolkit PRAGMA parameters without rewriting the `SQLite` path.
///
/// This follows `sqlx`'s DSN grammar: split at the first `?`, treat the left
/// side as a path, and form-decode the query. Non-PRAGMA pairs stay unchanged.
///
/// Returns:
/// - the DSN with Toolkit PRAGMA parameters removed;
/// - decoded PRAGMA pairs with lowercase keys.
pub fn extract_sqlite_pragmas(dsn: &str) -> (String, HashMap<String, String>) {
    const SQLITE_PRAGMA_PARAMS: &[&str] = &[
        "wal",
        "synchronous",
        "busy_timeout",
        "journal_mode",
        "transaction_mode",
    ];

    let Some((path, query)) = dsn.split_once('?') else {
        return (dsn.to_owned(), HashMap::new());
    };

    let mut extracted_pairs = HashMap::new();
    let mut remaining_pairs = Vec::new();

    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let Some((key, value)) = url::form_urlencoded::parse(pair.as_bytes()).next() else {
            continue;
        };
        let key_lower = key.to_lowercase();
        if SQLITE_PRAGMA_PARAMS.contains(&key_lower.as_str()) {
            extracted_pairs.insert(key_lower, value.into_owned());
        } else {
            remaining_pairs.push(pair);
        }
    }

    if remaining_pairs.is_empty() {
        (path.to_owned(), extracted_pairs)
    } else {
        (
            format!("{path}?{}", remaining_pairs.join("&")),
            extracted_pairs,
        )
    }
}

/// Check whether a `SQLite` DSN selects an in-memory database.
///
/// Memory is exactly what `sqlx` treats as memory: a database part of `:memory:`
/// (`sqlite::memory:`, `sqlite://:memory:`) or a `mode=memory` query. Note that
/// `sqlite://memory:` is *not* memory — `sqlx` opens a file literally named `memory:`.
///
/// The `mode` comparison is case-insensitive where `sqlx` is case-sensitive; `sqlx` rejects
/// `mode=MEMORY` outright, so the extra leniency only affects DSNs that cannot connect anyway.
pub fn is_memory_dsn(dsn: &str) -> bool {
    let (database, params) = split_sqlite_dsn(dsn);

    if database == ":memory:" {
        return true;
    }

    params.is_some_and(|params| {
        url::form_urlencoded::parse(params.as_bytes()).any(|(key, value)| {
            key.eq_ignore_ascii_case("mode") && value.eq_ignore_ascii_case("memory")
        })
    })
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    #[test]
    fn test_extract_sqlite_pragmas_basic() {
        let dsn = "sqlite:///path/to/db.sqlite?wal=true&synchronous=NORMAL&other_param=value";
        let (clean_dsn, pairs) = extract_sqlite_pragmas(dsn);

        assert_eq!(clean_dsn, "sqlite:///path/to/db.sqlite?other_param=value");
        assert_eq!(pairs.len(), 2);
        assert_eq!(pairs.get("wal"), Some(&"true".to_owned()));
        assert_eq!(pairs.get("synchronous"), Some(&"NORMAL".to_owned()));
        assert!(!pairs.contains_key("other_param"));
    }

    #[test]
    fn test_extract_sqlite_pragmas_all_params() {
        let dsn = "sqlite:///test.db?wal=false&synchronous=OFF&busy_timeout=5000&journal_mode=DELETE&transaction_mode=immediate";
        let (clean_dsn, pairs) = extract_sqlite_pragmas(dsn);

        assert_eq!(clean_dsn, "sqlite:///test.db");
        assert_eq!(pairs.len(), 5);
        assert_eq!(pairs.get("transaction_mode"), Some(&"immediate".to_owned()));
        assert_eq!(pairs.get("wal"), Some(&"false".to_owned()));
        assert_eq!(pairs.get("synchronous"), Some(&"OFF".to_owned()));
        assert_eq!(pairs.get("busy_timeout"), Some(&"5000".to_owned()));
        assert_eq!(pairs.get("journal_mode"), Some(&"DELETE".to_owned()));
    }

    #[test]
    fn test_extract_sqlite_pragmas_case_insensitive() {
        let dsn = "sqlite:///test.db?WAL=true&SYNCHRONOUS=normal&Journal_Mode=wal";
        let (clean_dsn, pairs) = extract_sqlite_pragmas(dsn);

        assert_eq!(clean_dsn, "sqlite:///test.db");
        assert_eq!(pairs.len(), 3);
        assert_eq!(pairs.get("wal"), Some(&"true".to_owned()));
        assert_eq!(pairs.get("synchronous"), Some(&"normal".to_owned()));
        assert_eq!(pairs.get("journal_mode"), Some(&"wal".to_owned()));
    }

    #[test]
    fn test_extract_sqlite_pragmas_no_sqlite_params() {
        let dsn = "sqlite:///test.db?other=value&another=param";
        let (clean_dsn, pairs) = extract_sqlite_pragmas(dsn);

        assert_eq!(clean_dsn, dsn);
        assert!(pairs.is_empty());
    }

    #[test]
    fn test_extract_sqlite_pragmas_only_sqlite_params() {
        let dsn = "sqlite:///test.db?wal=true&synchronous=NORMAL";
        let (clean_dsn, pairs) = extract_sqlite_pragmas(dsn);

        assert_eq!(clean_dsn, "sqlite:///test.db");
        assert_eq!(pairs.len(), 2);
    }

    #[test]
    fn test_extract_sqlite_pragmas_invalid_url() {
        let dsn = "/plain/file/path.db";
        let (clean_dsn, pairs) = extract_sqlite_pragmas(dsn);

        assert_eq!(clean_dsn, dsn);
        assert!(pairs.is_empty());
    }

    #[test]
    fn test_extract_sqlite_pragmas_convenience() {
        let dsn = "sqlite:///test.db?wal=true&other=value";
        let (clean_dsn, _) = extract_sqlite_pragmas(dsn);

        assert_eq!(clean_dsn, "sqlite:///test.db?other=value");
    }

    #[test]
    fn percent_encoded_pragmas_are_decoded_without_rewriting_other_pairs() {
        let dsn = "sqlite:///test.db?w%61l=f%61lse&busy_timeout=5%3000&vfs=custom%2Fvfs";
        let (clean_dsn, pairs) = extract_sqlite_pragmas(dsn);

        assert_eq!(clean_dsn, "sqlite:///test.db?vfs=custom%2Fvfs");
        assert_eq!(pairs.get("wal"), Some(&"false".to_owned()));
        assert_eq!(pairs.get("busy_timeout"), Some(&"5000".to_owned()));
    }

    #[test]
    fn test_is_memory_dsn() {
        assert!(is_memory_dsn("sqlite::memory:"));
        assert!(is_memory_dsn("sqlite://:memory:"));
        assert!(is_memory_dsn(":memory:"));
        assert!(is_memory_dsn("sqlite:///test.db?mode=memory"));
        assert!(is_memory_dsn("sqlite:///test.db?other=value&mode=memory"));

        assert!(!is_memory_dsn("sqlite:///test.db"));
        assert!(!is_memory_dsn("sqlite:///test.db?mode=file"));
        assert!(!is_memory_dsn("/plain/path.db"));
    }

    #[test]
    fn memory_without_leading_colon_is_a_file_named_memory() {
        // `sqlx` trims `sqlite://` and opens a file literally called `memory:`.
        assert!(!is_memory_dsn("sqlite://memory:"));
    }

    #[test]
    fn split_sqlite_dsn_matches_sqlx_scheme_trimming() {
        assert_eq!(
            split_sqlite_dsn("sqlite:///abs/app.db"),
            ("/abs/app.db", None)
        );
        assert_eq!(
            split_sqlite_dsn("sqlite://./rel/app.db"),
            ("./rel/app.db", None)
        );
        assert_eq!(split_sqlite_dsn("sqlite:app.db"), ("app.db", None));
        assert_eq!(split_sqlite_dsn("/plain/app.db"), ("/plain/app.db", None));
        assert_eq!(
            split_sqlite_dsn("sqlite://C:\\dir\\app.db?mode=rwc"),
            ("C:\\dir\\app.db", Some("mode=rwc"))
        );
    }

    #[test]
    fn test_is_memory_dsn_case_insensitive() {
        assert!(is_memory_dsn("sqlite:///test.db?MODE=MEMORY"));
        assert!(is_memory_dsn("sqlite:///test.db?mode=Memory"));
        assert!(is_memory_dsn("sqlite:///test.db?mode=mem%6Fry"));
    }

    #[test]
    fn windows_backslash_path_survives_pragma_extraction() {
        // Generic URL parsing rewrites this native path; `sqlx` does not.
        let dsn = "sqlite://C:\\Users\\runner\\AppData\\app.db?mode=rwc&wal=true";
        let (clean_dsn, pairs) = extract_sqlite_pragmas(dsn);

        assert_eq!(
            clean_dsn,
            "sqlite://C:\\Users\\runner\\AppData\\app.db?mode=rwc"
        );
        assert_eq!(pairs.len(), 1);
        assert_eq!(pairs.get("wal"), Some(&"true".to_owned()));
    }

    #[test]
    fn windows_backslash_path_is_not_memory() {
        assert!(!is_memory_dsn(
            "sqlite://C:\\Users\\runner\\AppData\\app.db?mode=rwc"
        ));
        assert!(is_memory_dsn(
            "sqlite://C:\\Users\\runner\\AppData\\app.db?mode=memory"
        ));
    }

    #[test]
    fn plain_path_with_pragmas_is_cleaned_too() {
        // `sqlx` accepts plain paths as DSNs too.
        let (clean_dsn, pairs) = extract_sqlite_pragmas("/plain/file/path.db?wal=true");
        assert_eq!(clean_dsn, "/plain/file/path.db");
        assert_eq!(pairs.get("wal"), Some(&"true".to_owned()));
    }

    #[test]
    fn trailing_question_mark_and_empty_pairs_are_dropped() {
        let (clean_dsn, pairs) = extract_sqlite_pragmas("sqlite:///test.db?");
        assert_eq!(clean_dsn, "sqlite:///test.db");
        assert!(pairs.is_empty());

        let (clean_dsn, pairs) = extract_sqlite_pragmas("sqlite:///test.db?&&wal=true&");
        assert_eq!(clean_dsn, "sqlite:///test.db");
        assert_eq!(pairs.get("wal"), Some(&"true".to_owned()));
    }

    #[test]
    fn file_dsn_variants_parse_and_split() {
        use std::str::FromStr;

        let cases: [(&str, bool, &str, &str); 12] = [
            ("/tmp/a.db", false, "sqlite:///tmp/a.db", "/tmp/a.db"),
            (
                r"W:\tmp\a.db",
                false,
                r"sqlite://./W:\tmp\a.db",
                r"./W:\tmp\a.db",
            ),
            (r"W:\tmp\a.db", true, "sqlite:W:/tmp/a.db", "W:/tmp/a.db"),
            (
                r"\\?\W:\tmp\a.db",
                true,
                "sqlite:W:/tmp/a.db",
                "W:/tmp/a.db",
            ),
            (
                r"\\srv\share\a.db",
                true,
                "sqlite:////srv/share/a.db",
                "//srv/share/a.db",
            ),
            (
                r"\\?\UNC\srv\share\a.db",
                true,
                "sqlite:////srv/share/a.db",
                "//srv/share/a.db",
            ),
            (r"rel\a.db", true, "sqlite:./rel/a.db", "./rel/a.db"),
            (r"sqlite:123", true, "sqlite:./sqlite:123", "./sqlite:123"),
            (r"\rooted\a.db", true, "sqlite:/rooted/a.db", "/rooted/a.db"),
            (
                "my data/db.sqlite",
                false,
                "sqlite://./my data/db.sqlite",
                "./my data/db.sqlite",
            ),
            ("sqlite:123", false, "sqlite://./sqlite:123", "./sqlite:123"),
            ("rel/a.db", false, "sqlite://./rel/a.db", "./rel/a.db"),
        ];
        for (input, windows, dsn, file) in cases {
            let got = file_dsn(input, windows).expect("a DSN for the path");
            assert_eq!(got, dsn, "input {input:?} windows={windows}");
            assert_eq!(split_sqlite_dsn(&got).0, file);
            if windows || !input.contains('\\') {
                assert!(url::Url::parse(&format!("{got}?mode=rwc")).is_ok());
            }
            assert_eq!(split_sqlite_dsn(&format!("{got}?mode=rwc")).0, file);
            let opts =
                sqlx::sqlite::SqliteConnectOptions::from_str(&format!("{got}?mode=rwc")).unwrap();
            assert_eq!(opts.get_filename(), Path::new(file), "input {input:?}");
        }
    }

    #[test]
    fn verbatim_path_without_a_drive_is_an_error() {
        for input in [
            r"\\?\Volume{0a1b2c3d-0000-0000-0000-000000000000}\x.db",
            r"\\?\GLOBALROOT\x.db",
        ] {
            let err = file_dsn(input, true).unwrap_err();
            assert_eq!(
                err.kind(),
                std::io::ErrorKind::InvalidData,
                "input {input:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_path_is_an_error() {
        use std::os::unix::ffi::OsStrExt;

        let path = Path::new(std::ffi::OsStr::from_bytes(b"/tmp/\xff.db"));
        let err = sqlite_file_dsn(path).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    }

    #[test]
    fn dsn_syntax_characters_in_a_file_name_survive_sqlx_parsing() {
        use std::str::FromStr;

        let cases = [
            (
                r"W:\tmp\a%20b.db",
                true,
                "sqlite:W:/tmp/a%2520b.db",
                "W:/tmp/a%20b.db",
            ),
            (r"W:\t#1\a.db", true, "sqlite:W:/t%231/a.db", "W:/t#1/a.db"),
            (
                "/tmp/a%20b.db",
                false,
                "sqlite:///tmp/a%2520b.db",
                "/tmp/a%20b.db",
            ),
            (
                "/tmp/q?x/a.db",
                false,
                "sqlite:///tmp/q%3Fx/a.db",
                "/tmp/q?x/a.db",
            ),
            (
                "/tmp/t#1/a.db",
                false,
                "sqlite:///tmp/t%231/a.db",
                "/tmp/t#1/a.db",
            ),
        ];
        for (input, windows, dsn, file) in cases {
            let got = file_dsn(input, windows).expect("a DSN for the path");
            assert_eq!(got, dsn, "input {input:?} windows={windows}");
            let full = format!("{got}?mode=rwc");
            assert!(url::Url::parse(&full).is_ok(), "{full}");
            let opts =
                sqlx::sqlite::SqliteConnectOptions::from_str(&full).expect("sqlx accepts the DSN");
            assert_eq!(opts.get_filename(), Path::new(file), "{full}");
        }
    }
}
