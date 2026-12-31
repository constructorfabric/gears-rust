//! Which access a request to a registry needs, from its method and path.

use oagw_sdk::plugin::PluginError;

/// The longest repository name the plugin accepts, as registries do.
const MAX_NAME_LEN: usize = 255;

/// The token scope for a request of the OCI distribution API:
/// `repository:<name>:<actions>`, or `None` for the API version check
/// (`/v2/`), which needs a token without access to a repository.
///
/// The name goes into the scope and nowhere else: it cannot change where the
/// token request goes.
///
/// # Errors
/// [`PluginError::InvalidRequest`] for any other path or method. The plugin
/// asks for no token it cannot name the access of.
pub fn token_scope(method: &str, path: &str) -> Result<Option<String>, PluginError> {
    let actions = match method {
        "GET" | "HEAD" => "pull",
        "POST" | "PUT" | "PATCH" => "pull,push",
        "DELETE" => "delete",
        _ => {
            return Err(PluginError::InvalidRequest {
                field: "method",
                detail: "the OCI registry auth plugin supports GET, HEAD, POST, PUT, PATCH and DELETE",
            });
        }
    };
    if matches!(path, "/v2" | "/v2/") {
        return Ok(None);
    }
    let name = path
        .strip_prefix("/v2/")
        .filter(|rest| !hides_a_separator(rest))
        .and_then(repository)
        .filter(|name| is_repository_name(name))
        .ok_or(PluginError::InvalidRequest {
            field: "path",
            detail: "not an OCI registry path: expected /v2/<name>/ and then manifests, blobs, \
                     blobs/uploads, tags/list or referrers",
        })?;
    Ok(Some(format!("repository:{name}:{actions}")))
}

/// The repository part of `rest`, the path after `/v2/`. A name may itself
/// contain `blobs` or `tags`, so the resource is matched from the end.
fn repository(rest: &str) -> Option<&str> {
    let (before, last) = rest.rsplit_once('/')?;
    if let Some(name) = before.strip_suffix("/blobs/uploads") {
        // An upload session, or its start with a trailing slash.
        return Some(name);
    }
    if last.is_empty() {
        return None;
    }
    if last == "uploads"
        && let Some(name) = before.strip_suffix("/blobs")
    {
        return Some(name);
    }
    if last == "list"
        && let Some(name) = before.strip_suffix("/tags")
    {
        return Some(name);
    }
    ["/manifests", "/blobs", "/referrers"]
        .iter()
        .find_map(|resource| before.strip_suffix(resource))
}

/// Whether `path` has an escaped `/`, `\` or `%`. A registry that decodes
/// before it routes would see another repository than the scope names.
fn hides_a_separator(path: &str) -> bool {
    let path = path.to_ascii_lowercase();
    ["%2f", "%5c", "%25"].iter().any(|esc| path.contains(esc))
}

/// The name grammar of the OCI distribution specification: components of
/// lowercase letters and digits, joined inside by `.`, `_`, `__` or dashes,
/// separated by `/`. It leaves out `%`, `:`, `,` and spaces, which would
/// change the meaning of a scope.
fn is_repository_name(name: &str) -> bool {
    name.len() <= MAX_NAME_LEN && name.split('/').all(is_component)
}

fn is_component(component: &str) -> bool {
    let alphanumeric = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit();
    component.starts_with(alphanumeric)
        && component.ends_with(alphanumeric)
        && component
            .split(alphanumeric)
            .all(|sep| matches!(sep, "" | "." | "_" | "__") || sep.bytes().all(|b| b == b'-'))
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "scope_tests.rs"]
mod tests;
