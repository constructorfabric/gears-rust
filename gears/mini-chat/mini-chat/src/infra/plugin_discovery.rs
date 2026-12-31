//! What mini-chat's two plugin selections (audit, model policy) share.
//!
//! Selection is process-wide and serves no caller, so it lists the plugin
//! spec's instances on the types registry's platform plane, and chooses only
//! among instances whose scoped client is bound in this process: a shared
//! registry also lists other hosts' instances.

use std::time::Duration;

use serde::Deserialize as _;
use serde_json::Value;
use toolkit::gts::PluginV1;
use toolkit_canonical_errors::CanonicalError;

/// How long one plugin discovery may take, single-flight lock wait included,
/// before it fails uncached and the next call tries again.
pub const DISCOVERY_BUDGET: Duration = Duration::from_secs(30);

/// A listed instance of `P` for `vendor`, bound in this process or not. An
/// instance that does not decode may be another host's, so it is left out.
pub fn listed_for_vendor<'a, P>(
    vendor: &str,
    mut listed: impl Iterator<Item = (&'a str, Option<&'a Value>)>,
) -> Option<String>
where
    P: for<'de> gts::GtsDeserialize<'de> + gts::GtsSchema,
{
    listed.find_map(|(id, content)| {
        let plugin = PluginV1::<P>::deserialize(content?).ok()?;
        (plugin.id == id && plugin.vendor == vendor).then(|| id.to_owned())
    })
}

/// What of a failed listing reaches the log: a refusal of the platform keeps
/// none of the registry's text; any other fault keeps its diagnostic, which
/// holds the real cause and never reaches a caller.
pub fn logged_cause(e: &CanonicalError) -> String {
    match e {
        CanonicalError::Unauthenticated { .. } => {
            "the types registry did not accept the platform".to_owned()
        }
        CanonicalError::PermissionDenied { .. } => {
            "the types registry refused the platform".to_owned()
        }
        _ => match e.diagnostic() {
            Some(diagnostic) => format!("{e}: {diagnostic}"),
            None => e.to_string(),
        },
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use mini_chat_sdk::MiniChatAuditPluginSpecV1 as Spec;
    use serde_json::json;

    use super::*;

    /// An instance of `Spec` for `acme`: its id and its document.
    fn instance(suffix: &str) -> (String, Value) {
        let (id, document) =
            PluginV1::<Spec>::build_registration(suffix, "acme", 10).expect("a plugin instance");
        (id.as_ref().to_owned(), document)
    }

    #[test]
    fn only_a_decodable_instance_under_its_own_id_matches() {
        let (id, document) = instance("acme.test._.audit.v1");
        let (other, _) = instance("acme.test._.other.v1");
        let undecodable = json!(42);
        // No content, content that is no plugin, another instance's document.
        let skipped = [
            (id.as_str(), None),
            (id.as_str(), Some(&undecodable)),
            (other.as_str(), Some(&document)),
        ];

        for entry in skipped {
            assert_eq!(
                listed_for_vendor::<Spec>("acme", [entry].into_iter()),
                None,
                "{entry:?} alone"
            );
            assert_eq!(
                listed_for_vendor::<Spec>(
                    "acme",
                    [entry, (id.as_str(), Some(&document))].into_iter()
                ),
                Some(id.clone()),
                "{entry:?} before a match"
            );
        }
    }
}
