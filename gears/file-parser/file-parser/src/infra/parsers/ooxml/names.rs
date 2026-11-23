//! Namespaces behind the prefixes the OOXML walkers match on.
//!
//! The walkers match qualified names as ECMA-376 writes them (`w:p`, `a:t`,
//! `r:id`). A prefix is only an alias, so [`Events`](super::Events) rewrites a
//! name whose prefix is bound to one of the namespaces below under another
//! prefix (`d:t` with `d` bound to `DrawingML`) to the usual one (`a:t`).
//! Names in other namespaces, and prefixes that no declaration binds (as
//! hand-written parts often leave them), stay as written.

use std::borrow::Cow;

use quick_xml::NsReader;
use quick_xml::events::attributes::Attribute;
use quick_xml::events::{BytesEnd, BytesStart};
use quick_xml::name::{QName, ResolveResult};

/// Namespace URI (transitional and strict spellings) -> the prefix the walkers
/// match on; `""` for namespaces written unprefixed.
const USUAL_PREFIXES: &[(&str, &str)] = &[
    (
        "http://schemas.openxmlformats.org/wordprocessingml/2006/main",
        "w",
    ),
    ("http://purl.oclc.org/ooxml/wordprocessingml/main", "w"),
    ("http://schemas.openxmlformats.org/drawingml/2006/main", "a"),
    ("http://purl.oclc.org/ooxml/drawingml/main", "a"),
    (
        "http://schemas.openxmlformats.org/presentationml/2006/main",
        "p",
    ),
    ("http://purl.oclc.org/ooxml/presentationml/main", "p"),
    (
        "http://schemas.openxmlformats.org/officeDocument/2006/relationships",
        "r",
    ),
    (
        "http://purl.oclc.org/ooxml/officeDocument/relationships",
        "r",
    ),
    (
        "http://schemas.openxmlformats.org/markup-compatibility/2006",
        "mc",
    ),
    (
        "http://schemas.openxmlformats.org/drawingml/2006/diagram",
        "dgm",
    ),
    ("http://purl.oclc.org/ooxml/drawingml/diagram", "dgm"),
    (
        "http://schemas.openxmlformats.org/officeDocument/2006/math",
        "m",
    ),
    ("http://purl.oclc.org/ooxml/officeDocument/math", "m"),
    (
        "http://schemas.openxmlformats.org/drawingml/2006/wordprocessingDrawing",
        "wp",
    ),
    (
        "http://purl.oclc.org/ooxml/drawingml/wordprocessingDrawing",
        "wp",
    ),
    ("urn:schemas-microsoft-com:vml", "v"),
    ("urn:schemas-microsoft-com:office:office", "o"),
    (
        "http://schemas.microsoft.com/office/drawing/2017/decorative",
        "adec",
    ),
    (
        "http://schemas.openxmlformats.org/package/2006/relationships",
        "",
    ),
];

/// Namespaces an `mc:Choice` may require and still be read: the ones above,
/// and the Office 2010 extensions whose content the walkers read through
/// (shapes, groups and text boxes in `wps` / `wpg`, equations in `a14`).
const EXTRA_UNDERSTOOD: &[&str] = &[
    "http://schemas.microsoft.com/office/word/2010/wordprocessingShape",
    "http://schemas.microsoft.com/office/word/2010/wordprocessingGroup",
    "http://schemas.microsoft.com/office/word/2010/wordprocessingDrawing",
    "http://schemas.microsoft.com/office/word/2010/wordml",
    "http://schemas.microsoft.com/office/drawing/2010/main",
    "http://schemas.microsoft.com/office/powerpoint/2010/main",
];

/// The name an `mc:Choice` gets when it requires a namespace the walkers do
/// not understand; [`Alternates`](super::Alternates) skips it, so a later
/// `mc:Choice` or the `mc:Fallback` is read instead.
pub const UNSUPPORTED_CHOICE: &str = "mc:Choice (unsupported)";

fn usual_prefix(namespace: &str) -> Option<&'static str> {
    USUAL_PREFIXES
        .iter()
        .find(|(uri, _)| *uri == namespace)
        .map(|(_, prefix)| *prefix)
}

fn is_usual_prefix(prefix: &str) -> bool {
    !prefix.is_empty() && USUAL_PREFIXES.iter().any(|(_, usual)| *usual == prefix)
}

fn understood(namespace: &str) -> bool {
    usual_prefix(namespace).is_some() || EXTRA_UNDERSTOOD.contains(&namespace)
}

/// Tracks the elements that bind a known namespace to an unusual prefix, and
/// rewrites names while any of them is open. Documents that use the usual
/// prefixes throughout are passed through without a copy.
#[derive(Debug, Default)]
pub(super) struct Renamer {
    /// Open elements.
    level: usize,
    /// Levels of the open elements that declare an unusual binding.
    unusual: Vec<usize>,
}

impl Renamer {
    /// A start or empty element, after `reader` read it.
    pub(super) fn start<'a>(
        &mut self,
        reader: &NsReader<&'a [u8]>,
        e: BytesStart<'a>,
        is_start: bool,
    ) -> BytesStart<'a> {
        let declares = declares_unusual(&e);
        if is_start {
            self.level += 1;
            if declares {
                self.unusual.push(self.level);
            }
        }
        let e = if declares || !self.unusual.is_empty() {
            rename_start(reader, &e)
        } else {
            e
        };
        if xml_qname(&e) == "mc:Choice" && !requires_understood(reader, &e) {
            let mut renamed = BytesStart::new(UNSUPPORTED_CHOICE);
            renamed.extend_attributes(e.attributes().with_checks(false).flatten());
            return renamed;
        }
        e
    }

    /// An end element, after `reader` read it.
    pub(super) fn end<'a>(&mut self, reader: &NsReader<&'a [u8]>, e: BytesEnd<'a>) -> BytesEnd<'a> {
        let e = if self.unusual.is_empty() {
            e
        } else {
            BytesEnd::new(usual_name(reader, e.name(), true).into_owned())
        };
        if self.unusual.last() == Some(&self.level) {
            self.unusual.pop();
        }
        self.level = self.level.saturating_sub(1);
        e
    }
}

fn xml_qname<'e>(e: &'e BytesStart<'_>) -> &'e str {
    e.name().into_inner()
}

/// Whether `e` binds a known namespace to a prefix other than its usual one.
fn declares_unusual(e: &BytesStart<'_>) -> bool {
    if !e.attributes_raw().contains("xmlns") {
        return false;
    }
    e.attributes().with_checks(false).flatten().any(|a| {
        let key = a.key.into_inner();
        let prefix = match key.strip_prefix("xmlns") {
            Some("") => "",
            Some(rest) => match rest.strip_prefix(':') {
                Some(prefix) => prefix,
                None => return false,
            },
            None => return false,
        };
        usual_prefix(&a.value).is_some_and(|usual| usual != prefix)
    })
}

/// `name` with the usual prefix of its namespace, or as written.
fn usual_name<'n>(reader: &NsReader<&[u8]>, name: QName<'n>, element: bool) -> Cow<'n, str> {
    let written = name.into_inner();
    let (resolved, local) = reader.resolver().resolve(name, element);
    let ResolveResult::Bound(namespace) = resolved else {
        return Cow::Borrowed(written);
    };
    let written_prefix = name.prefix().map(quick_xml::name::Prefix::into_inner);
    match usual_prefix(namespace.0) {
        Some("") => Cow::Borrowed(local.into_inner()),
        Some(prefix) if written_prefix != Some(prefix) => {
            Cow::Owned(format!("{prefix}:{}", local.into_inner()))
        }
        Some(_) => Cow::Borrowed(written),
        // Another namespace under a usual prefix (`r` bound to an extension
        // while `rel` is the relationships namespace): renamed out of the
        // way, so it cannot pass for the name the walkers look for.
        None => match written_prefix {
            Some(prefix) if is_usual_prefix(prefix) => {
                Cow::Owned(format!("{prefix}.other:{}", local.into_inner()))
            }
            _ => Cow::Borrowed(written),
        },
    }
}

/// `e` with its name and attribute names under their usual prefixes.
fn rename_start<'a>(reader: &NsReader<&'a [u8]>, e: &BytesStart<'_>) -> BytesStart<'a> {
    let mut out = BytesStart::new(usual_name(reader, e.name(), true).into_owned());
    for a in e.attributes().with_checks(false).flatten() {
        let key = a.key.into_inner();
        let key = if key == "xmlns" || key.starts_with("xmlns:") {
            Cow::Borrowed(key)
        } else {
            usual_name(reader, a.key, false)
        };
        // Values are copied raw; one quoted with `'` may hold a bare `"`.
        let value = if a.value.contains('"') {
            Cow::Owned(a.value.replace('"', "&quot;"))
        } else {
            a.value
        };
        out.push_attribute(Attribute {
            key: QName(&key),
            value,
        });
    }
    out
}

/// Whether every prefix in the `Requires` of an `mc:Choice` names a namespace
/// the walkers understand. A choice without `Requires`, or with a prefix that
/// no declaration binds, is read as before: hand-written parts leave them out.
fn requires_understood(reader: &NsReader<&[u8]>, e: &BytesStart<'_>) -> bool {
    let Some(requires) = super::xml::attr(e, "Requires") else {
        return true;
    };
    requires.split_ascii_whitespace().all(|prefix| {
        let probe = format!("{prefix}:x");
        match reader.resolver().resolve(QName(&probe), false).0 {
            ResolveResult::Bound(namespace) => understood(namespace.0),
            _ => true,
        }
    })
}
