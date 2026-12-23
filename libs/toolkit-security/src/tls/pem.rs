//! PEM parse errors without the content of the file.

use rustls::pki_types::pem;

/// What is wrong with a PEM file, for an error message or a log.
///
/// Use this instead of the error's `Display` or `Debug`: both print the
/// offending line, which holds the private key when a setting points at a key
/// file by mistake and its line breaks were lost.
#[must_use]
pub fn pem_error_text(err: &pem::Error) -> String {
    match err {
        pem::Error::MissingSectionEnd { .. } => "a PEM section has no matching END line".to_owned(),
        pem::Error::IllegalSectionStart { .. } => "a PEM BEGIN line is malformed".to_owned(),
        pem::Error::Base64Decode(_) => "a PEM section is not valid base64".to_owned(),
        // The kind only: it comes from the operating system, not the content.
        pem::Error::Io(io) => format!("I/O error: {}", io.kind()),
        pem::Error::NoItemsFound => "no PEM section of the expected type".to_owned(),
        pem::Error::SectionTooLarge => "a PEM section is too large".to_owned(),
        _ => "malformed PEM".to_owned(),
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    #[test]
    fn never_repeats_the_content() {
        let secret = b"SECRET".to_vec();
        let errors = [
            pem::Error::MissingSectionEnd {
                end_marker: secret.clone(),
            },
            pem::Error::IllegalSectionStart {
                line: secret.clone(),
            },
            pem::Error::Base64Decode("SECRET".to_owned()),
            pem::Error::Io(std::io::Error::other("SECRET")),
        ];
        // The upstream messages print the bytes as a decimal list.
        let as_bytes = format!("{secret:?}");
        for err in errors {
            let text = pem_error_text(&err);
            assert!(!text.contains("SECRET"), "{text}");
            assert!(!text.contains(&as_bytes), "{text}");
        }
    }
}
