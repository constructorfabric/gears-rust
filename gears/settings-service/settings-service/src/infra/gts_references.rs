//! The GTS reference keywords, read as part of a value's own schema check.
//!
//! A field that holds a GTS identifier says which with `x-gts-type-ref`,
//! `x-gts-instance-ref` or `x-gts-pattern-ref`. The Types Registry admits a
//! type that states one, and a plain JSON Schema validator passes over all
//! three. Read after the schema check, in a pass of their own, they could
//! not take part in what the schema decides with them: which branch of an
//! `if` a value takes, how many alternatives of a `oneOf` it matches, whether
//! one of an `anyOf` holds. So they are keywords of the validator itself,
//! with the rules the registry reads them by: a text is judged, anything
//! else is left to `type`.
//!
//! Whether the entity an identifier names exists is not asked here.

use gts::{GtsId, GtsIdPattern};
use serde_json::Value;

/// What `/$id` stands for as an operand: the type being validated.
const SELF_ID: &str = "/$id";

/// What a field must hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Holds {
    /// `x-gts-type-ref`: the identifier of a type.
    Type,
    /// `x-gts-instance-ref`: the identifier of an instance.
    Instance,
    /// `x-gts-pattern-ref`: a pattern that selects no identifier outside
    /// the operand.
    Pattern,
}

/// The three keywords, each with what it asks of a field.
const KEYWORDS: [(&str, Holds); 3] = [
    ("x-gts-type-ref", Holds::Type),
    ("x-gts-instance-ref", Holds::Instance),
    ("x-gts-pattern-ref", Holds::Pattern),
];

/// One stated reference rule.
struct Reference {
    keyword: &'static str,
    holds: Holds,
    operand: GtsIdPattern,
    /// The operand as the refusal names it: `/$id` already resolved.
    spelling: String,
}

impl Reference {
    fn takes(&self, instance: &Value) -> bool {
        let Some(text) = instance.as_str() else {
            return true;
        };
        match self.holds {
            Holds::Pattern => {
                GtsIdPattern::try_new(text).is_ok_and(|pattern| self.operand.covers(&pattern))
            }
            Holds::Type | Holds::Instance => GtsId::try_new(text).is_ok_and(|id| {
                id.is_type() == (self.holds == Holds::Type) && id.matches_pattern(&self.operand)
            }),
        }
    }
}

impl<'i> jsonschema::Keyword<'i> for Reference {
    fn validate(&self, instance: &'i Value) -> Result<(), jsonschema::ValidationError<'i>> {
        if self.takes(instance) {
            return Ok(());
        }
        // The rule is named and the identifier that broke it is not
        // repeated, as every other fault of a value is reported.
        Err(jsonschema::ValidationError::custom(format!(
            "is not a GTS identifier `{}: {}` takes",
            self.keyword, self.spelling
        )))
    }

    fn is_valid(&self, instance: &'i Value) -> bool {
        self.takes(instance)
    }
}

/// The pattern an operand states, with its spelling, or why it states none.
fn operand(
    keyword: &str,
    holds: Holds,
    declared: &Value,
    selected: &str,
) -> Result<(GtsIdPattern, String), String> {
    let Some(spelling) = declared.as_str() else {
        return Err(format!("`{keyword}` takes a string"));
    };
    let spelling = if spelling == SELF_ID {
        if !selected.ends_with('~') {
            return Err(format!(
                "`{keyword}: {SELF_ID}` names the type being validated, and `{selected}` is \
                 no type identifier"
            ));
        }
        selected
    } else {
        spelling
    };
    let pattern = GtsIdPattern::try_new(spelling)
        .map_err(|_| format!("`{keyword}: {spelling}` is no GTS identifier and no pattern"))?;
    if holds == Holds::Type && GtsId::try_new(spelling).is_ok_and(|id| !id.is_type()) {
        return Err(format!(
            "`{keyword}: {spelling}` names an instance, which selects no type"
        ));
    }
    Ok((pattern, spelling.to_owned()))
}

/// Make the reference keywords part of what `options` builds. `selected` is
/// the id of the type the schema is of, which `/$id` stands for.
///
/// An operand that states no pattern fails the build: a type that asks for
/// an identifier nobody could give checks no value.
#[must_use]
pub fn with_gts_references<'o>(
    mut options: jsonschema::ValidationOptions<'o>,
    selected: &str,
) -> jsonschema::ValidationOptions<'o> {
    for (keyword, holds) in KEYWORDS {
        let selected = selected.to_owned();
        options = options.with_keyword(keyword, move |_parent, declared, _location| {
            let (operand, spelling) = operand(keyword, holds, declared, &selected)
                .map_err(jsonschema::ValidationError::schema)?;
            Ok(Box::new(Reference {
                keyword,
                holds,
                operand,
                spelling,
            }))
        });
    }
    options
}
