//! REST `Link`-header pagination.
//!
//! GitHub paginates list endpoints with an RFC 5988 `Link` header:
//!
//! ```text
//! Link: <https://api.github.com/...&page=2>; rel="next",
//!       <https://api.github.com/...&page=34>; rel="last"
//! ```
//!
//! Following `rel="next"` until it disappears is the only way to see past the
//! first page; without it the mirror silently stores whatever fits in one.
//!
//! The same signal answers the other question the sync needs: a listing whose
//! last response advertises no `rel="next"` was walked to its end, and only
//! such a complete listing may be used to reconcile upstream deletions.

/// The URL marked `rel="next"`, if the header advertises one.
///
/// Returns `None` on the last page, on an empty header, and on cursor-based
/// endpoints that omit the relation.
#[must_use]
pub fn parse_link_next(header: &str) -> Option<String> {
    parse_link_rel(header, "next")
}

/// The URL marked with `rel`, if the header advertises one.
#[must_use]
pub fn parse_link_rel(header: &str, rel: &str) -> Option<String> {
    let quoted = format!("rel=\"{rel}\"");
    let bare = format!("rel={rel}");
    for part in header.split(',') {
        let Some((url_part, params)) = part.trim().split_once(';') else {
            continue;
        };
        let url = url_part
            .trim()
            .trim_start_matches('<')
            .trim_end_matches('>');
        if url.is_empty() {
            continue;
        }
        // One segment may carry several `; key="value"` parameters.
        let matches_rel = params.split(';').any(|p| {
            let p = p.trim();
            p == quoted || p == bare
        });
        if matches_rel {
            return Some(url.to_owned());
        }
    }
    None
}

#[must_use]
pub fn parse_link_after_next(header: &str) -> Option<String> {
    let next = parse_link_rel(header, "next")?;
    let last = parse_link_rel(header, "last")?;
    let range = page_range(&next)?;
    let next_page: u32 = next.get(range.clone())?.parse().ok()?;
    let last_page: u32 = last.get(page_range(&last)?)?.parse().ok()?;
    if next_page >= last_page {
        return None;
    }
    let (head, tail) = (&next[..range.start], &next[range.end..]);
    Some(format!("{head}{}{tail}", next_page + 1))
}

fn page_range(url: &str) -> Option<std::ops::Range<usize>> {
    let (_, query) = url.split_once('?')?;
    let mut start = url.len() - query.len();
    for pair in query.split('&') {
        if let Some(value) = pair.strip_prefix("page=") {
            let from = start + "page=".len();
            return Some(from..from + value.len());
        }
        start += pair.len() + 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_next_link_is_extracted() {
        let header = "<https://api.github.com/repos/o/r/issues?page=2>; rel=\"next\", \
                      <https://api.github.com/repos/o/r/issues?page=34>; rel=\"last\"";
        assert_eq!(
            parse_link_next(header).as_deref(),
            Some("https://api.github.com/repos/o/r/issues?page=2")
        );
    }

    #[test]
    fn the_last_page_advertises_no_next() {
        let header = "<https://api.github.com/repos/o/r/issues?page=1>; rel=\"prev\", \
                      <https://api.github.com/repos/o/r/issues?page=1>; rel=\"first\"";
        assert_eq!(parse_link_next(header), None);
        assert_eq!(parse_link_next(""), None);
    }

    #[test]
    fn whitespace_and_an_unquoted_rel_are_tolerated() {
        let header = "  <https://api.github.com/x?page=5> ; rel=next ";
        assert_eq!(
            parse_link_next(header).as_deref(),
            Some("https://api.github.com/x?page=5")
        );
    }

    #[test]
    fn the_page_after_next_is_built_from_the_next_link() {
        let next = "https://api.github.com/repositories/724712/issues?page=2&per_page=100";
        let last = "https://api.github.com/repositories/724712/issues?page=1019&per_page=100";
        let header = format!("<{next}>; rel=\"next\", <{last}>; rel=\"last\"");
        assert_eq!(
            parse_link_after_next(&header).as_deref(),
            Some("https://api.github.com/repositories/724712/issues?page=3&per_page=100")
        );
    }

    #[test]
    fn no_page_after_next_when_next_is_the_last_page() {
        let last = "https://api.github.com/repositories/724712/issues?page=1019";
        let header = format!("<{last}>; rel=\"next\", <{last}>; rel=\"last\"");
        assert_eq!(parse_link_after_next(&header), None);
    }

    #[test]
    fn no_page_after_next_without_a_last_link() {
        let header = "<https://api.github.com/repositories/724712/issues?page=2>; rel=\"next\"";
        assert_eq!(parse_link_after_next(header), None);
        assert_eq!(parse_link_after_next(""), None);
    }

    #[test]
    fn a_segment_with_several_parameters_still_matches() {
        let header = "<https://api.github.com/x?page=2>; type=\"text/html\"; rel=\"next\"";
        assert_eq!(
            parse_link_next(header).as_deref(),
            Some("https://api.github.com/x?page=2")
        );
    }
}
