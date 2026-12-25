//! Search for `am.events` lines in the output of a test.
//!
//! The integration tests include this file too, see `tests/common/mod.rs`, so
//! it must not use anything of the crate.

/// The lines among `lines` that were written to the target `am.events`.
pub fn event_lines<'a>(lines: &[&'a str]) -> Vec<&'a str> {
    lines
        .iter()
        .copied()
        .filter(|line| line.contains("am.events"))
        .collect()
}

/// The only `am.events` line among `lines`.
///
/// # Errors
///
/// A message for `logs_assert` when there is none or more than one.
pub fn only_event_line<'a>(lines: &[&'a str]) -> Result<&'a str, String> {
    match event_lines(lines).as_slice() {
        [line] => Ok(line),
        other => Err(format!("expected one am.events line, got {other:?}")),
    }
}

/// Check that `line` contains every one of `parts`.
///
/// # Errors
///
/// A message for `logs_assert` that names the first missing part.
pub fn contains_all<S: AsRef<str>>(
    line: &str,
    parts: impl IntoIterator<Item = S>,
) -> Result<(), String> {
    match parts.into_iter().find(|part| !line.contains(part.as_ref())) {
        Some(missing) => Err(format!("no `{}` in: {line}", missing.as_ref())),
        None => Ok(()),
    }
}
