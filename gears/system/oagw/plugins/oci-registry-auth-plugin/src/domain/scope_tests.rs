use super::*;

fn scope(method: &str, path: &str) -> Option<String> {
    token_scope(method, path).unwrap_or_else(|e| panic!("{method} {path}: {e}"))
}

#[test]
fn each_resource_names_its_repository() {
    for (path, name) in [
        ("/v2/alpine/manifests/latest", "alpine"),
        ("/v2/library/alpine/manifests/sha256:abc", "library/alpine"),
        ("/v2/a/b/c/blobs/sha256:abc", "a/b/c"),
        ("/v2/a/b/tags/list", "a/b"),
        ("/v2/a/b/referrers/sha256:abc", "a/b"),
        ("/v2/a/b/blobs/uploads/", "a/b"),
        ("/v2/a/b/blobs/uploads", "a/b"),
        ("/v2/a/b/blobs/uploads/1f-2e_3=", "a/b"),
        // Resource words are valid name components.
        ("/v2/blobs/uploads/manifests/latest", "blobs/uploads"),
        ("/v2/a/tags/list/manifests/latest", "a/tags/list"),
        ("/v2/a/manifests/blobs/uploads/id", "a/manifests"),
        ("/v2/a/manifests/list", "a"),
        ("/v2/a/manifests/uploads", "a"),
        ("/v2/a/manifests/sha256%3Aabc", "a"),
        ("/v2/a/blobs/list", "a"),
        (
            "/v2/my-org/my--app_x__y.z/tags/list",
            "my-org/my--app_x__y.z",
        ),
    ] {
        assert_eq!(
            scope("GET", path),
            Some(format!("repository:{name}:pull")),
            "{path}"
        );
    }
}

#[test]
fn the_method_names_the_actions() {
    for (method, actions) in [
        ("GET", "pull"),
        ("HEAD", "pull"),
        ("POST", "pull,push"),
        ("PUT", "pull,push"),
        ("PATCH", "pull,push"),
        ("DELETE", "delete"),
    ] {
        assert_eq!(
            scope(method, "/v2/a/manifests/v1"),
            Some(format!("repository:a:{actions}"))
        );
    }
    for method in ["OPTIONS", "TRACE", "CONNECT", "get", ""] {
        let err = token_scope(method, "/v2/a/manifests/v1").unwrap_err();
        assert!(matches!(
            err,
            PluginError::InvalidRequest {
                field: "method",
                ..
            }
        ));
    }
}

#[test]
fn the_version_check_needs_no_scope() {
    assert_eq!(scope("GET", "/v2/"), None);
    assert_eq!(scope("GET", "/v2"), None);
}

/// Nothing that is not a plain repository path gets a scope: no other
/// endpoint, no escape and no character that would add to a scope.
#[test]
fn any_other_path_is_refused() {
    let long = format!("/v2/{}/tags/list", "a".repeat(256));
    for path in [
        "",
        "/",
        "/v1/a/manifests/latest",
        "/v2/_catalog",
        "/v2/a",
        "/v2/a/",
        "/v2//manifests/latest",
        "/v2/manifests/latest",
        "/v2/a/manifests/",
        "/v2/a/blobs/",
        "/v2/a/tags/",
        "/v2/a/tags/latest",
        "/v2/a//b/manifests/latest",
        "/v2/A/manifests/latest",
        "/v2/a%2Fb/manifests/latest",
        "/v2/a/manifests/b%2Fmanifests%2Flatest",
        "/v2/a/manifests/b%2fmanifests%2flatest",
        "/v2/a/manifests/b%252Fmanifests%252Flatest",
        "/v2/a/blobs/uploads/b%5Cc",
        "/v2/a:pull,push/manifests/latest",
        "/v2/a b/manifests/latest",
        "/v2/a,b/manifests/latest",
        "/v2/../a/manifests/latest",
        "/v2/-a/manifests/latest",
        "/v2/a-/manifests/latest",
        "/v2/a..b/manifests/latest",
        "/v2/a___b/manifests/latest",
        "/v2/a._b/manifests/latest",
        "/v2/\u{e9}/manifests/latest",
        "https://evil.com/v2/a/manifests/latest",
        long.as_str(),
    ] {
        let err = token_scope("GET", path).expect_err(path);
        assert!(
            matches!(err, PluginError::InvalidRequest { field: "path", .. }),
            "{path}"
        );
    }
}
