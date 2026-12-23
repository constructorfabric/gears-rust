//! Which gears may publish which scopes of a contract.
//!
//! A gRPC service name normally has one owning gear. A scoped contract is the
//! configured exception: several gears publish the same contract, and
//! optionally the same gRPC service, each for its own scopes. Labels only state
//! which scope an instance claims; this policy decides whether it may.

use std::collections::{BTreeMap, HashMap, HashSet};

use cf_system_sdks::directory::labels::is_valid_label_segment;
use cf_system_sdks::directory::{
    DirectoryInvalidArgument, DirectoryPermissionDenied, SCOPED_CONTRACT_LABEL, SCOPED_SCOPE_LABEL,
    ScopedContract,
};

/// The configured scoped contracts and their publishers.
///
/// The default policy is empty: no gRPC service is shared and every scoped
/// claim is refused.
#[derive(Clone, Debug, Default)]
pub struct ScopedContractPolicy {
    /// Contract key -> publishing gear -> encoded scopes it may claim.
    contracts: HashMap<String, HashMap<String, HashSet<String>>>,
    /// Scoped gRPC service -> its contract key.
    services: HashMap<String, String>,
}

/// A scoped contract could not be added to a [`ScopedContractPolicy`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InvalidScopedContract(String);

impl std::fmt::Display for InvalidScopedContract {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "invalid scoped contract: {}", self.0)
    }
}

impl std::error::Error for InvalidScopedContract {}

/// Why an instance may not publish the scoped claim in its labels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScopedClaimError {
    /// Only one of the two reserved labels is present, or one is empty.
    Incomplete,
    /// The gear is not a configured publisher of the claimed scope.
    Unauthorized,
}

impl std::fmt::Display for ScopedClaimError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Incomplete => write!(
                f,
                "a scoped claim requires both the '{SCOPED_CONTRACT_LABEL}' and \
                 '{SCOPED_SCOPE_LABEL}' labels"
            ),
            Self::Unauthorized => {
                f.write_str("the gear is not a configured publisher of the claimed scope")
            }
        }
    }
}

// Deliberately not a `std::error::Error`: `?` would wrap it as an opaque
// `anyhow::Error`, and registrars retry those. Use `into_directory_error`.
impl ScopedClaimError {
    /// The typed, permanent directory error a registrar receives for the
    /// claim in `labels`.
    ///
    /// A refusal names the claimed contract and encoded scope. The policy is
    /// configured with complete scope strings, so an operator needs the
    /// encoded value to find the entry that is missing or misspelled.
    #[must_use]
    pub fn into_directory_error(self, labels: &BTreeMap<String, String>) -> anyhow::Error {
        match self {
            Self::Incomplete => DirectoryInvalidArgument::new(self.to_string()).into(),
            Self::Unauthorized => {
                let label = |key: &str| labels.get(key).map_or("", String::as_str);
                DirectoryPermissionDenied::new(format!(
                    "{self}: contract '{}', encoded scope '{}'",
                    label(SCOPED_CONTRACT_LABEL),
                    label(SCOPED_SCOPE_LABEL)
                ))
                .into()
            }
        }
    }
}

/// A gear advertises a scoped gRPC service but is not one of its configured
/// publishers. Only a configuration change can lift the refusal.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ScopedServiceDenied {
    /// The scoped gRPC service.
    pub service_name: String,
    /// The gear that may not publish it.
    pub gear: String,
    /// The gears that may, sorted.
    pub publishers: Vec<String>,
}

impl std::fmt::Display for ScopedServiceDenied {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "gear '{}' is not a configured publisher of the scoped gRPC service '{}' \
             (configured publishers: {})",
            self.gear,
            self.service_name,
            self.publishers.join(", ")
        )
    }
}

impl std::error::Error for ScopedServiceDenied {}

impl ScopedServiceDenied {
    /// The permanent directory error a registrar receives.
    ///
    /// [`DirectoryPermissionDenied`] crosses the wire as a status message, so
    /// it carries this refusal as text.
    #[must_use]
    pub fn into_directory_error(self) -> DirectoryPermissionDenied {
        DirectoryPermissionDenied::new(self.to_string())
    }
}

impl ScopedContractPolicy {
    /// Allow `publishers` (gear name -> complete scope strings) to publish
    /// `contract`, and to share `grpc_service` when the contract has one.
    ///
    /// # Errors
    /// Returns [`InvalidScopedContract`] for a malformed contract key, gRPC
    /// service or gear name, a missing publisher or scope, a contract added
    /// twice, or a gRPC service that already belongs to another contract.
    pub fn with_contract(
        mut self,
        contract: &str,
        grpc_service: Option<&str>,
        publishers: &HashMap<String, Vec<String>>,
    ) -> Result<Self, InvalidScopedContract> {
        let invalid = |reason: String| InvalidScopedContract(reason);
        if publishers.is_empty() {
            return Err(invalid(format!("'{contract}' has no publishers")));
        }
        let mut allowed = HashMap::with_capacity(publishers.len());
        for (gear, scopes) in publishers {
            if !is_valid_label_segment(gear) {
                return Err(invalid(format!(
                    "'{contract}' has a malformed gear name {gear:?}"
                )));
            }
            if scopes.is_empty() {
                return Err(invalid(format!(
                    "'{contract}' lists no scopes for gear '{gear}'"
                )));
            }
            let mut encoded = HashSet::with_capacity(scopes.len());
            for scope in scopes {
                let claim = ScopedContract::new(contract, scope)
                    .map_err(|error| invalid(format!("'{contract}': {}", error.message)))?;
                encoded.extend(claim.labels().remove(SCOPED_SCOPE_LABEL));
            }
            allowed.insert(gear.clone(), encoded);
        }
        if let Some(service) = grpc_service {
            if !is_valid_label_segment(service) {
                return Err(invalid(format!(
                    "'{contract}' has a malformed gRPC service name {service:?}"
                )));
            }
            if let Some(other) = self
                .services
                .insert(service.to_owned(), contract.to_owned())
            {
                return Err(invalid(format!(
                    "gRPC service '{service}' belongs to both '{other}' and '{contract}'"
                )));
            }
        }
        if self
            .contracts
            .insert(contract.to_owned(), allowed)
            .is_some()
        {
            return Err(invalid(format!("'{contract}' is configured twice")));
        }
        Ok(self)
    }

    /// Whether several gears may publish the gRPC service `name`.
    #[must_use]
    pub fn is_scoped_service(&self, name: &str) -> bool {
        self.services.contains_key(name)
    }

    /// Whether `gear` may publish the scoped gRPC service `name`. Always
    /// `false` for a service that is not scoped.
    #[must_use]
    pub fn allows_service(&self, name: &str, gear: &str) -> bool {
        self.services
            .get(name)
            .and_then(|contract| self.contracts.get(contract))
            .is_some_and(|publishers| publishers.contains_key(gear))
    }

    /// Check that `gear` may advertise the gRPC service `name`. A service that
    /// is not scoped is open to every gear as far as this policy is concerned.
    ///
    /// # Errors
    /// Returns [`ScopedServiceDenied`] when the service is scoped and `gear` is
    /// not one of its publishers.
    pub fn check_service(&self, name: &str, gear: &str) -> Result<(), ScopedServiceDenied> {
        if !self.is_scoped_service(name) || self.allows_service(name, gear) {
            return Ok(());
        }
        Err(ScopedServiceDenied {
            service_name: name.to_owned(),
            gear: gear.to_owned(),
            publishers: self
                .service_publishers(name)
                .into_iter()
                .map(str::to_owned)
                .collect(),
        })
    }

    /// The gears that may publish the scoped gRPC service `name`, sorted.
    #[must_use]
    pub fn service_publishers(&self, name: &str) -> Vec<&str> {
        let mut gears: Vec<&str> = self
            .services
            .get(name)
            .and_then(|contract| self.contracts.get(contract))
            .into_iter()
            .flat_map(|publishers| publishers.keys().map(String::as_str))
            .collect();
        gears.sort_unstable();
        gears
    }

    /// The scoped gRPC service names.
    pub fn scoped_services(&self) -> impl Iterator<Item = &str> {
        self.services.keys().map(String::as_str)
    }

    /// Whether `labels` contain either reserved scoped-claim key.
    #[must_use]
    pub fn has_claim(labels: &BTreeMap<String, String>) -> bool {
        labels.contains_key(SCOPED_CONTRACT_LABEL) || labels.contains_key(SCOPED_SCOPE_LABEL)
    }

    /// Check the scoped claim `gear` makes in `labels`, if it makes one.
    ///
    /// # Errors
    /// Returns [`ScopedClaimError`] when the claim is incomplete or `gear` is
    /// not configured for it.
    pub fn check_claim(
        &self,
        gear: &str,
        labels: &BTreeMap<String, String>,
    ) -> Result<(), ScopedClaimError> {
        if !Self::has_claim(labels) {
            return Ok(());
        }
        let label = |key: &str| labels.get(key).filter(|value| !value.is_empty());
        let (Some(contract), Some(scope)) =
            (label(SCOPED_CONTRACT_LABEL), label(SCOPED_SCOPE_LABEL))
        else {
            return Err(ScopedClaimError::Incomplete);
        };
        self.contracts
            .get(contract)
            .and_then(|publishers| publishers.get(gear))
            .is_some_and(|scopes| scopes.contains(scope))
            .then_some(())
            .ok_or(ScopedClaimError::Unauthorized)
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    const CONTRACT: &str = "billing.Rates.v1";
    const SERVICE: &str = "billing.v1.Rates";

    fn publishers(entries: &[(&str, &[&str])]) -> HashMap<String, Vec<String>> {
        entries
            .iter()
            .map(|(gear, scopes)| {
                (
                    (*gear).to_owned(),
                    scopes.iter().map(|scope| (*scope).to_owned()).collect(),
                )
            })
            .collect()
    }

    fn policy() -> ScopedContractPolicy {
        ScopedContractPolicy::default()
            .with_contract(
                CONTRACT,
                Some(SERVICE),
                &publishers(&[("ecb", &["gts:ecb"]), ("bank", &["gts:bank", "gts:bank2"])]),
            )
            .unwrap()
    }

    fn claim(contract: &str, scope: &str) -> BTreeMap<String, String> {
        ScopedContract::new(contract, scope).unwrap().labels()
    }

    #[test]
    fn a_gear_claims_only_its_configured_scopes() {
        let policy = policy();
        policy
            .check_claim("ecb", &claim(CONTRACT, "gts:ecb"))
            .unwrap();
        policy
            .check_claim("bank", &claim(CONTRACT, "gts:bank2"))
            .unwrap();
        policy.check_claim("anyone", &BTreeMap::new()).unwrap();
        for (gear, contract, scope) in [
            ("ecb", CONTRACT, "gts:bank"),
            ("other", CONTRACT, "gts:ecb"),
            ("ecb", "billing.Rates.v2", "gts:ecb"),
            ("ecb", CONTRACT, "ecb"),
        ] {
            assert_eq!(
                policy.check_claim(gear, &claim(contract, scope)),
                Err(ScopedClaimError::Unauthorized),
                "{gear} {contract} {scope}"
            );
        }
    }

    #[test]
    fn a_claim_needs_both_labels_and_fails_closed_without_policy() {
        for missing in [SCOPED_CONTRACT_LABEL, SCOPED_SCOPE_LABEL] {
            let mut absent = claim(CONTRACT, "gts:ecb");
            absent.remove(missing);
            let mut empty = claim(CONTRACT, "gts:ecb");
            empty.insert(missing.to_owned(), String::new());
            for labels in [absent, empty] {
                assert_eq!(
                    policy().check_claim("ecb", &labels),
                    Err(ScopedClaimError::Incomplete)
                );
            }
        }
        assert_eq!(
            ScopedContractPolicy::default().check_claim("ecb", &claim(CONTRACT, "gts:ecb")),
            Err(ScopedClaimError::Unauthorized)
        );
    }

    #[test]
    fn claim_errors_are_permanent_for_a_registrar() {
        let labels = claim(CONTRACT, "gts:ecb");
        let incomplete = ScopedClaimError::Incomplete.into_directory_error(&labels);
        assert!(incomplete.is::<DirectoryInvalidArgument>());
        let unauthorized = ScopedClaimError::Unauthorized.into_directory_error(&labels);
        let denied = unauthorized
            .downcast_ref::<DirectoryPermissionDenied>()
            .unwrap();
        // The operator can match the refusal to a configured scope.
        assert!(denied.message.contains(CONTRACT));
        assert!(denied.message.contains(&labels[SCOPED_SCOPE_LABEL]));
    }

    #[test]
    fn only_configured_services_are_shared() {
        let policy = policy();
        assert!(policy.is_scoped_service(SERVICE));
        assert!(policy.allows_service(SERVICE, "ecb"));
        assert!(!policy.allows_service(SERVICE, "other"));
        assert_eq!(policy.service_publishers(SERVICE), ["bank", "ecb"]);
        assert!(!policy.is_scoped_service("billing.v1.Ledger"));
        assert!(!policy.allows_service("billing.v1.Ledger", "ecb"));
    }

    #[test]
    fn a_denied_service_names_the_gear_and_the_configured_publishers() {
        let policy = policy();
        policy.check_service(SERVICE, "ecb").unwrap();
        policy.check_service("billing.v1.Ledger", "other").unwrap();

        let denied = policy.check_service(SERVICE, "other").unwrap_err();
        assert_eq!(
            denied,
            ScopedServiceDenied {
                service_name: SERVICE.to_owned(),
                gear: "other".to_owned(),
                publishers: vec!["bank".to_owned(), "ecb".to_owned()],
            }
        );
        let denied = denied.into_directory_error();
        for part in [SERVICE, "'other'", "bank, ecb"] {
            assert!(denied.message.contains(part), "{denied}");
        }
    }

    #[test]
    fn a_malformed_name_is_quoted_in_the_startup_error() {
        let gear = ScopedContractPolicy::default()
            .with_contract(CONTRACT, None, &publishers(&[("bad gear", &["gts:ecb"])]))
            .unwrap_err();
        assert!(gear.to_string().contains(r#""bad gear""#), "{gear}");
        let service = ScopedContractPolicy::default()
            .with_contract(
                CONTRACT,
                Some("bad service"),
                &publishers(&[("ecb", &["gts:ecb"])]),
            )
            .unwrap_err();
        assert!(
            service.to_string().contains(r#""bad service""#),
            "{service}"
        );
    }

    #[test]
    fn invalid_contracts_are_rejected() {
        let one = publishers(&[("ecb", &["gts:ecb"])]);
        let empty = ScopedContractPolicy::default;
        for result in [
            empty().with_contract("bad key", None, &one),
            empty().with_contract("", None, &one),
            empty().with_contract(CONTRACT, Some("bad service"), &one),
            empty().with_contract(CONTRACT, None, &HashMap::new()),
            empty().with_contract(CONTRACT, None, &publishers(&[("ecb", &[])])),
            empty().with_contract(CONTRACT, None, &publishers(&[("ecb", &[""])])),
            empty().with_contract(CONTRACT, None, &publishers(&[("bad gear", &["gts:ecb"])])),
            policy().with_contract(CONTRACT, None, &one),
            policy().with_contract("billing.Other.v1", Some(SERVICE), &one),
        ] {
            assert!(result.is_err());
        }
    }
}
