//! Content-type validation against the actual bytes (magic-byte sniffing).

use crate::domain::error::DomainError;
use crate::domain::policy::{EffectivePolicy, PolicyResolver};

/// Detect the content type from the leading bytes; `None` if there is no recognizable
/// signature (plain text, CSV, custom binary). `infer` >= 0.20 scans the first 1024 bytes for
/// `%PDF`, which misclassifies text/other formats that merely contain it and shadows every
/// matcher that runs after PDF. So when the header is not at offset 0, the `%PDF` occurrences
/// are neutralised in a copy of the prefix and sniffing is re-run, giving the result of the
/// remaining matchers.
#[must_use]
pub fn detect(bytes: &[u8]) -> Option<&'static str> {
    let mime = infer::get(bytes)?.mime_type();
    if mime != "application/pdf" || bytes.starts_with(b"%PDF") {
        return Some(mime);
    }
    let mut prefix = bytes[..bytes.len().min(MIME_SNIFF_PREFIX_BYTES)].to_vec();
    for pos in 0..prefix.len().saturating_sub(3) {
        if &prefix[pos..pos + 4] == b"%PDF" {
            prefix[pos] = 0;
        }
    }
    infer::get(&prefix).map(|t| t.mime_type())
}

/// Validate the declared mime against the detected signature. Rejected only when the bytes
/// have a recognizable and different signature; unrecognized content is accepted as declared.
pub fn validate(declared: &str, bytes: &[u8]) -> Result<(), DomainError> {
    check_signature(declared, detect(bytes))
}

fn check_signature(declared: &str, detected: Option<&'static str>) -> Result<(), DomainError> {
    match detected {
        Some(detected) if !same_signature(declared, detected) => {
            Err(DomainError::mime_mismatch(declared, detected))
        }
        _ => Ok(()),
    }
}

/// Whether the declared type names the detected format, ignoring case, parameters
/// (`; charset=...`) and the choice between aliases.
fn same_signature(declared: &str, detected: &str) -> bool {
    signature_type(&essence(declared)) == signature_type(&essence(detected))
}

/// Longest accepted type declaration, parameters included.
const MAX_DECLARED_MIME_LEN: usize = 255;

/// Check the form of a type declared by a client: `type/subtype` names as in RFC 6838 (so no
/// wildcards), optionally followed by `;` and printable ASCII parameters.
pub(crate) fn validate_declared(declared: &str) -> Result<(), DomainError> {
    let (name, parameters) = declared.split_once(';').unwrap_or((declared, ""));
    let well_formed = declared.len() <= MAX_DECLARED_MIME_LEN
        && name
            .trim_end_matches(' ')
            .split_once('/')
            .is_some_and(|(kind, subtype)| is_type_name(kind) && is_type_name(subtype))
        && parameters
            .bytes()
            .all(|b| b == b' ' || b.is_ascii_graphic());
    if well_formed {
        Ok(())
    } else {
        Err(DomainError::validation(
            "mime_type",
            "must be `type/subtype`, optionally with parameters, in at most 255 ASCII characters",
        ))
    }
}

/// RFC 6838 `restricted-name`, without its length limit.
fn is_type_name(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$&-^_.+".contains(&b))
}

/// The mime without parameters, in lower case.
pub(crate) fn essence(mime: &str) -> String {
    mime.split(';')
        .next()
        .unwrap_or(mime)
        .trim()
        .to_ascii_lowercase()
}

/// The name under which a type is compared with a detected signature. Only names of one and the
/// same format belong here. Policies never see this mapping: they apply to the declared and the
/// detected names as they are.
fn signature_type(essence: &str) -> &str {
    match essence {
        // `infer` reports RIFF/WAVE as `audio/x-wav`.
        "audio/x-wav" => "audio/wav",
        other => other,
    }
}

/// How many leading bytes of the stored blob are read for MIME sniffing. The widest fixed
/// `infer` window is the PDF header search over the first 1024 bytes (the Matroska/WebM doctype
/// search uses 256), so 8 KiB never changes a sniff result.
/// Shared by the single-part and multipart finalize paths.
pub(crate) const MIME_SNIFF_PREFIX_BYTES: usize = 8 * 1024;

/// The declared MIME type after its content was checked.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ValidatedMime {
    /// The type to persist. It is always the client's declaration: without parameters and in
    /// lower case when a signature confirmed it, verbatim otherwise.
    pub(crate) stored: String,
    /// The type the signature identifies, when it is recognizable. Differs from `stored` for an
    /// alias (`audio/wav` content is detected as `audio/x-wav`).
    pub(crate) detected: Option<&'static str>,
}

/// Validate the leading bytes of a stored blob against the declared MIME type. An empty
/// `declared_mime` is passed through untouched (nothing to validate against).
pub(crate) fn validate_content(
    declared_mime: &str,
    blob: &[u8],
) -> Result<ValidatedMime, DomainError> {
    let detected = if declared_mime.is_empty() {
        None
    } else {
        detect(blob)
    };
    check_signature(declared_mime, detected)?;
    Ok(ValidatedMime {
        stored: if detected.is_some() {
            essence(declared_mime)
        } else {
            declared_mime.to_owned()
        },
        detected,
    })
}

/// Re-enforce the policy once the content is known.
///
/// - Allowed types: the type to persist must still be allowed, spelled as declared or as stored.
///   The detected alias does not count in either direction: a policy that allows only
///   `audio/wav` accepts such an upload, one that allows only `audio/x-wav` never issued it.
/// - Size: the ceilings of the stored **and** the detected type apply, so neither a generous
///   declaration nor an alias avoids a stricter limit. The declared type's own ceiling is checked
///   by the caller before the content is read.
pub(crate) fn enforce_policy_for_validated_mime(
    policy: &EffectivePolicy,
    declared_mime: &str,
    validated: &ValidatedMime,
    backend_max_bytes: Option<u64>,
    actual_size: i64,
) -> Result<(), DomainError> {
    if PolicyResolver::check_allowed_mime(policy, declared_mime).is_err() {
        PolicyResolver::check_allowed_mime(policy, &validated.stored)?;
    }
    let size = u64::try_from(actual_size).unwrap_or(0);
    for mime in [Some(validated.stored.as_str()), validated.detected]
        .into_iter()
        .flatten()
    {
        if let Some(limit) =
            PolicyResolver::compute_effective_max_bytes(policy, mime, backend_max_bytes)
            && size > limit
        {
            return Err(DomainError::policy_size_exceeded(
                limit,
                "policy size limit (true content type)",
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "mime_tests.rs"]
mod mime_tests;
