// Created: 2026-11-10 by Constructor Tech
//! The type ids of the rows: the v1 GTS type ids (`gts.cf.core.credstore.secret.v1~...`)
//! and their v2 counterparts (`gts.cf.core.credstore.credential.v1~...`).
//!
//! A row stores the UUID of its type's GTS id (`secret_type_uuid`), and a v5 UUID cannot be
//! turned back into the id it came from, so the new UUID of a row comes from a table made
//! of ids:
//!
//! * the ten built-in types: the old ids are listed here, the new ids come from the
//!   catalog of the v2 SDK;
//! * the types an installation registered itself: pairs of ids the operator supplies in a
//!   file (`migrate --type-map`), stored in the tool's progress database so a restart
//!   keeps the same mapping.
//!
//! Both sides of a pair are turned into UUIDs exactly as the gear does it
//! (`credstore_sdk::types::type_uuid`).

use std::collections::BTreeMap;

use credstore_sdk::SecretType;
use credstore_sdk::types::type_uuid;
use uuid::Uuid;

use crate::error::MigrationError;

/// The built-in types of the v1 catalog: the catalog name and the v1 GTS id. The v2 id of
/// each comes from the v2 catalog by the same name.
pub const BUILTIN_V1: [(&str, &str); 10] = [
    (
        "generic",
        "gts.cf.core.credstore.secret.v1~cf.core.credstore.generic.v1~",
    ),
    (
        "api-key",
        "gts.cf.core.credstore.secret.v1~cf.core.credstore.api_key.v1~",
    ),
    (
        "personal-token",
        "gts.cf.core.credstore.secret.v1~cf.core.credstore.personal_token.v1~",
    ),
    (
        "oauth2-client",
        "gts.cf.core.credstore.secret.v1~cf.core.credstore.oauth2_client.v1~",
    ),
    (
        "basic-auth",
        "gts.cf.core.credstore.secret.v1~cf.core.credstore.basic_auth.v1~",
    ),
    (
        "bearer-token",
        "gts.cf.core.credstore.secret.v1~cf.core.credstore.bearer_token.v1~",
    ),
    (
        "certificate",
        "gts.cf.core.credstore.secret.v1~cf.core.credstore.certificate.v1~",
    ),
    (
        "ssh-key",
        "gts.cf.core.credstore.secret.v1~cf.core.credstore.ssh_key.v1~",
    ),
    (
        "webhook-hmac",
        "gts.cf.core.credstore.secret.v1~cf.core.credstore.webhook_hmac.v1~",
    ),
    (
        "connection-string",
        "gts.cf.core.credstore.secret.v1~cf.core.credstore.connection_string.v1~",
    ),
];

/// One old-to-new type pair.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypePair {
    /// The old GTS id.
    pub old_id: String,
    /// The new GTS id.
    pub new_id: String,
    /// UUID of the old id (what v1 rows hold).
    pub old: Uuid,
    /// UUID of the new id (what v2 rows must hold).
    pub new: Uuid,
}

impl TypePair {
    /// A pair of ids; `None` when either is not a valid GTS type id.
    #[must_use]
    pub fn from_ids(old_id: &str, new_id: &str) -> Option<Self> {
        Some(Self {
            old_id: old_id.to_owned(),
            new_id: new_id.to_owned(),
            old: type_uuid(old_id)?,
            new: type_uuid(new_id)?,
        })
    }
}

/// The built-in pairs, in catalog order.
///
/// # Panics
///
/// When a listed v1 id is not a valid GTS id or a name is missing from the v2 catalog; the
/// unit tests of this module rule both out.
#[must_use]
#[allow(
    clippy::expect_used,
    reason = "the lists are constants proven consistent by the unit tests of this module"
)]
pub fn builtin_pairs() -> Vec<TypePair> {
    BUILTIN_V1
        .iter()
        .map(|(name, old_id)| {
            let new = SecretType::from_name(name).expect("a built-in name is in the v2 catalog");
            TypePair::from_ids(old_id, new.gts_id()).expect("built-in ids are valid GTS ids")
        })
        .collect()
}

/// Parses the `--type-map` file: one `<old gts id> = <new gts id>` per line; blank lines
/// and lines starting with `#` are skipped.
///
/// # Errors
///
/// [`MigrationError::Usage`] naming the line, for a line that is not a pair, an id that is
/// not a GTS type id, an old id listed twice, a pair that contradicts the built-in table, or
/// ids that chain (an old id that is the new id of a pair).
pub fn parse_type_map(text: &str) -> Result<Vec<TypePair>, MigrationError> {
    let builtin = builtin_pairs();
    let mut pairs: Vec<(usize, TypePair)> = Vec::new();
    for (index, line) in text.lines().enumerate() {
        let number = index + 1;
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let fail =
            |what: String| MigrationError::Usage(format!("--type-map line {number}: {what}"));
        let Some((old_id, new_id)) = line.split_once('=') else {
            return Err(fail(format!(
                "expected `<old gts id> = <new gts id>`, got {line:?}"
            )));
        };
        let (old_id, new_id) = (old_id.trim(), new_id.trim());
        let pair = TypePair::from_ids(old_id, new_id).ok_or_else(|| {
            fail(format!(
                "{old_id:?} or {new_id:?} is not a valid GTS type id"
            ))
        })?;
        if pair.old == pair.new {
            return Err(fail(format!("{old_id} maps to itself")));
        }
        if let Some(b) = builtin.iter().find(|b| [b.old, b.new].contains(&pair.old)) {
            return Err(fail(format!(
                "{old_id} is a built-in type ({} -> {}) and is remapped without a mapping line",
                b.old_id, b.new_id
            )));
        }
        if let Some((first, _)) = pairs.iter().find(|(_, p)| p.old == pair.old) {
            return Err(fail(format!("{old_id} is already mapped on line {first}")));
        }
        pairs.push((number, pair));
    }
    for (number, pair) in &pairs {
        if let Some((other, _)) = pairs.iter().find(|(_, p)| p.new == pair.old) {
            return Err(MigrationError::Usage(format!(
                "--type-map line {number}: {} is the new id of the pair on line {other}; \
                 a new id cannot also be an old id",
                pair.old_id
            )));
        }
    }
    Ok(pairs.into_iter().map(|(_, p)| p).collect())
}

/// How a row's type is treated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Resolution {
    /// A built-in v1 type: remapped to the given v2 UUID.
    Builtin(Uuid),
    /// A type of the operator's mapping: remapped to the given UUID.
    Operator(Uuid),
    /// Already a v2 UUID: left as it is.
    AlreadyNew,
    /// Neither: the row keeps its old type and is unusable until fixed by hand.
    Unknown,
}

/// The old-to-new table of one run: the built-in pairs plus the operator's.
#[derive(Debug, Clone)]
pub struct TypeMap {
    builtin: BTreeMap<Uuid, Uuid>,
    operator: BTreeMap<Uuid, Uuid>,
    operator_pairs: Vec<TypePair>,
    new_ids: Vec<Uuid>,
}

impl TypeMap {
    /// The table for the given operator pairs (already validated by
    /// [`parse_type_map`]).
    #[must_use]
    pub fn new(operator_pairs: Vec<TypePair>) -> Self {
        let builtin_pairs = builtin_pairs();
        let mut new_ids: Vec<Uuid> = builtin_pairs.iter().map(|p| p.new).collect();
        new_ids.extend(operator_pairs.iter().map(|p| p.new));
        Self {
            builtin: builtin_pairs.iter().map(|p| (p.old, p.new)).collect(),
            operator: operator_pairs.iter().map(|p| (p.old, p.new)).collect(),
            operator_pairs,
            new_ids,
        }
    }

    /// The operator's pairs.
    #[must_use]
    pub fn operator_pairs(&self) -> &[TypePair] {
        &self.operator_pairs
    }

    /// What to do with a row of type `uuid`.
    #[must_use]
    pub fn resolve(&self, uuid: Uuid) -> Resolution {
        if let Some(new) = self.builtin.get(&uuid) {
            Resolution::Builtin(*new)
        } else if let Some(new) = self.operator.get(&uuid) {
            Resolution::Operator(*new)
        } else if self.new_ids.contains(&uuid) {
            Resolution::AlreadyNew
        } else {
            Resolution::Unknown
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PINNED: [(&str, &str, &str, &str); 10] = [
        (
            "gts.cf.core.credstore.secret.v1~cf.core.credstore.generic.v1~",
            "2a8aac98-cf09-58ed-acd6-f599f35cb5bf",
            "gts.cf.core.credstore.credential.v1~cf.core.credstore.generic.v1~",
            "c57822de-3aae-58b7-b712-71d907c999e2",
        ),
        (
            "gts.cf.core.credstore.secret.v1~cf.core.credstore.api_key.v1~",
            "789928f7-1999-51ee-90c2-43583fc3bc18",
            "gts.cf.core.credstore.credential.v1~cf.core.credstore.api_key.v1~",
            "97a1787e-e008-5698-8f45-789feb911376",
        ),
        (
            "gts.cf.core.credstore.secret.v1~cf.core.credstore.personal_token.v1~",
            "658a4a8a-1d31-5b00-b0a3-699a99d283fd",
            "gts.cf.core.credstore.credential.v1~cf.core.credstore.personal_token.v1~",
            "121bc992-aa98-5dcb-9047-c768c12cda46",
        ),
        (
            "gts.cf.core.credstore.secret.v1~cf.core.credstore.oauth2_client.v1~",
            "2e278a08-c622-50c3-bd35-fb49d7cdb7c2",
            "gts.cf.core.credstore.credential.v1~cf.core.credstore.oauth2_client.v1~",
            "5398a328-de05-5518-bf6a-e6185353ec0a",
        ),
        (
            "gts.cf.core.credstore.secret.v1~cf.core.credstore.basic_auth.v1~",
            "e2541e0a-d33a-591c-a3d7-114ead513ddc",
            "gts.cf.core.credstore.credential.v1~cf.core.credstore.basic_auth.v1~",
            "af954d78-3a55-5c2c-b37e-4137e9f17d24",
        ),
        (
            "gts.cf.core.credstore.secret.v1~cf.core.credstore.bearer_token.v1~",
            "6f7bc146-4571-559a-98d9-db7256bb7ee7",
            "gts.cf.core.credstore.credential.v1~cf.core.credstore.bearer_token.v1~",
            "db4d4e80-f9f8-52d8-8907-9c79b2983a20",
        ),
        (
            "gts.cf.core.credstore.secret.v1~cf.core.credstore.certificate.v1~",
            "5e29b286-7fbe-57b9-a802-e1fce4565fd7",
            "gts.cf.core.credstore.credential.v1~cf.core.credstore.certificate.v1~",
            "382aa4a5-446e-5911-93f6-c6f9d08e76b0",
        ),
        (
            "gts.cf.core.credstore.secret.v1~cf.core.credstore.ssh_key.v1~",
            "b68d3494-6144-5d65-9c56-08345e36c0d6",
            "gts.cf.core.credstore.credential.v1~cf.core.credstore.ssh_key.v1~",
            "6b1be542-7fb1-5870-b4e0-91750a9cb173",
        ),
        (
            "gts.cf.core.credstore.secret.v1~cf.core.credstore.webhook_hmac.v1~",
            "b06663cd-89b8-5ca5-8f50-4867cd44e827",
            "gts.cf.core.credstore.credential.v1~cf.core.credstore.webhook_hmac.v1~",
            "cfd7c60c-3d9d-5f7d-af5a-6cb4160b0d05",
        ),
        (
            "gts.cf.core.credstore.secret.v1~cf.core.credstore.connection_string.v1~",
            "8291b7d8-ca0c-5e3a-aa60-ef7b9464e81a",
            "gts.cf.core.credstore.credential.v1~cf.core.credstore.connection_string.v1~",
            "00707b32-6f53-5809-b5bc-0112eb013234",
        ),
    ];
    const OLD_GENERIC_UUID: &str = "2a8aac98-cf09-58ed-acd6-f599f35cb5bf";

    fn uuid(text: &str) -> Uuid {
        Uuid::parse_str(text).unwrap_or_else(|e| panic!("{text}: {e}"))
    }

    #[test]
    fn the_built_in_pairs_are_pinned() {
        // (old id, old uuid, new id, new uuid) of the ten built-in types.
        let expected: [(&str, &str, &str, &str); 10] = PINNED;
        let pairs = builtin_pairs();
        assert_eq!(pairs.len(), 10);
        for (pair, (old_id, old, new_id, new)) in pairs.iter().zip(expected) {
            assert_eq!(pair.old_id, old_id);
            assert_eq!(pair.old, uuid(old), "{old_id}");
            assert_eq!(pair.new_id, new_id);
            assert_eq!(pair.new, uuid(new), "{new_id}");
        }
    }

    #[test]
    fn the_old_generic_type_is_the_default_of_the_v1_column() {
        assert_eq!(builtin_pairs()[0].old, uuid(OLD_GENERIC_UUID));
    }

    #[test]
    fn the_old_list_covers_the_whole_v2_catalog_and_only_swaps_the_base() {
        let catalog = credstore_sdk::SECRET_TYPE_CATALOG;
        assert_eq!(catalog.len(), BUILTIN_V1.len());
        for descriptor in catalog {
            let (_, old_id) = BUILTIN_V1
                .iter()
                .find(|(name, _)| *name == descriptor.name)
                .unwrap_or_else(|| panic!("{} has no v1 id", descriptor.name));
            assert_eq!(
                descriptor
                    .gts_id
                    .replace("gts.cf.core.credstore.credential.v1~", ""),
                old_id.replace("gts.cf.core.credstore.secret.v1~", ""),
                "{}: the derived part differs",
                descriptor.name
            );
            assert!(
                descriptor
                    .gts_id
                    .starts_with("gts.cf.core.credstore.credential.v1~")
            );
            assert!(old_id.starts_with("gts.cf.core.credstore.secret.v1~"));
        }
    }

    #[test]
    fn no_built_in_uuid_is_shared() {
        let pairs = builtin_pairs();
        let mut all: Vec<Uuid> = pairs.iter().flat_map(|p| [p.old, p.new]).collect();
        all.sort();
        all.dedup();
        assert_eq!(all.len(), 20);
    }

    #[test]
    fn a_type_map_file_parses_with_comments_and_blank_lines() {
        let text = "# own types\n\n  gts.cf.core.credstore.secret.v1~example.app.creds.type_x.v1~ = \
                    gts.cf.core.credstore.credential.v1~example.app.creds.type_x.v1~  \n";
        let pairs = parse_type_map(text).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(pairs.len(), 1);
        assert_eq!(
            pairs[0].old,
            type_uuid("gts.cf.core.credstore.secret.v1~example.app.creds.type_x.v1~")
                .unwrap_or_default()
        );
        assert_ne!(pairs[0].old, pairs[0].new);
    }

    #[test]
    fn type_map_errors_name_the_line() {
        let ok = "gts.cf.core.credstore.secret.v1~example.app.creds.type_x.v1~ = \
                  gts.cf.core.credstore.credential.v1~example.app.creds.type_x.v1~";
        let cases = [
            ("no equals sign\n", "line 1"),
            ("# c\nnot-a-gts-id = also-not\n", "line 2"),
            (
                "gts.cf.core.credstore.secret.v1~cf.core.credstore.generic.v1~ = \
                 gts.cf.core.credstore.credential.v1~example.app.creds.type_y.v1~\n",
                "built-in",
            ),
            (
                "gts.cf.core.credstore.secret.v1~example.app.creds.type_z.v1~ = \
                 gts.cf.core.credstore.secret.v1~example.app.creds.type_z.v1~\n",
                "itself",
            ),
        ];
        for (text, needle) in cases {
            let e = parse_type_map(text).unwrap_err().to_string();
            assert!(e.contains(needle), "{needle} not in {e}");
        }
        let twice = format!("{ok}\n{ok}\n");
        let e = parse_type_map(&twice).unwrap_err().to_string();
        assert!(
            e.contains("line 2") && e.contains("already mapped on line 1"),
            "{e}"
        );
        let chain = format!(
            "{ok}\ngts.cf.core.credstore.credential.v1~example.app.creds.type_x.v1~ = \
             gts.cf.core.credstore.credential.v1~example.app.creds.type_w.v1~\n"
        );
        let e = parse_type_map(&chain).unwrap_err().to_string();
        assert!(e.contains("line 2") && e.contains("line 1"), "{e}");
    }

    #[test]
    fn a_type_is_resolved_by_its_uuid() {
        let pairs = parse_type_map(
            "gts.cf.core.credstore.secret.v1~example.app.creds.type_x.v1~ = \
             gts.cf.core.credstore.credential.v1~example.app.creds.type_x.v1~\n",
        )
        .unwrap_or_else(|e| panic!("{e}"));
        let map = TypeMap::new(pairs.clone());
        let builtin = builtin_pairs();
        assert_eq!(
            map.resolve(builtin[1].old),
            Resolution::Builtin(builtin[1].new)
        );
        assert_eq!(map.resolve(builtin[1].new), Resolution::AlreadyNew);
        assert_eq!(
            map.resolve(pairs[0].old),
            Resolution::Operator(pairs[0].new)
        );
        assert_eq!(map.resolve(pairs[0].new), Resolution::AlreadyNew);
        assert_eq!(map.resolve(Uuid::from_u128(1)), Resolution::Unknown);
    }
}
