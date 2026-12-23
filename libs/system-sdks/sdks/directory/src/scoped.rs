//! Discovery of one logical instance of a contract that several gears provide.
//!
//! A *scope* names one logical instance of a contract, for example a GTS plugin
//! ID. Its publisher advertises two reserved labels: the versioned contract key
//! and an encoding of the complete scope. The directory accepts them only from
//! gears its operator configured for that contract and scope. A consumer looks
//! the pair up across gears and requires exactly one serving target.

use std::collections::{BTreeMap, HashMap};
use std::time::Instant;

use anyhow::Result;
use uuid::Uuid;

use crate::api::{
    DirectoryClient, DirectoryInvalidArgument, DirectoryNotFound, LabelSelector, ServiceEndpoint,
    ServiceInstanceInfo,
};
use crate::labels::{validate_label_pair, validate_selector};

/// Reserved label carrying the versioned contract key.
pub const SCOPED_CONTRACT_LABEL: &str = "toolkit.contract";
/// Reserved label carrying the [encoded](encode_scope) scope.
pub const SCOPED_SCOPE_LABEL: &str = "toolkit.scope";

/// Encode a complete scope string as a label value.
///
/// The value is the `UUIDv5` of the scope's UTF-8 bytes in `NAMESPACE_OID`, in
/// lowercase hyphenated form. Scopes such as GTS IDs can exceed the label
/// length limit and use characters labels do not allow. Pass the whole scope,
/// including its kind prefix (`gts:` for `ClientScope::gts_id`). Changing this
/// encoding requires new label keys.
#[must_use]
pub fn encode_scope(scope: &str) -> String {
    Uuid::new_v5(&Uuid::NAMESPACE_OID, scope.as_bytes())
        .hyphenated()
        .to_string()
}

/// Validate a selector for [`DirectoryClient::resolve_instances`].
///
/// # Errors
/// Returns [`DirectoryInvalidArgument`] for a selector that is empty or
/// violates the label rules.
pub fn validate_cross_gear_selector(
    selector: &LabelSelector,
) -> Result<(), DirectoryInvalidArgument> {
    if selector.is_empty() {
        return Err(DirectoryInvalidArgument::new(
            "a lookup across gears requires at least one label",
        ));
    }
    validate_selector(selector).map_err(|error| DirectoryInvalidArgument::new(error.to_string()))
}

/// Reject a gRPC service list that gives one service two different endpoints.
///
/// # Errors
/// Returns [`DirectoryInvalidArgument`] naming the position of the conflicting
/// entry, never its caller-controlled content.
pub fn validate_grpc_services(
    services: &[(String, ServiceEndpoint)],
) -> Result<(), DirectoryInvalidArgument> {
    let mut seen = HashMap::with_capacity(services.len());
    for (index, (name, endpoint)) in services.iter().enumerate() {
        if seen
            .insert(name.as_str(), endpoint.uri.as_str())
            .is_some_and(|uri| uri != endpoint.uri)
        {
            return Err(DirectoryInvalidArgument::new(format!(
                "grpc service #{index}: conflicting endpoint for an earlier entry"
            )));
        }
    }
    Ok(())
}

/// The transport a consumer needs from a scoped target.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScopedTransport<'a> {
    /// The instance's REST endpoint.
    Rest,
    /// The endpoint of this exact, versioned gRPC service.
    Grpc {
        /// Fully-qualified gRPC service name.
        service_name: &'a str,
    },
}

/// The single serving instance of a scoped contract.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ScopedTarget {
    /// Gear that publishes the instance.
    pub gear: String,
    /// Instance identifier.
    pub instance_id: String,
    /// Endpoint for the requested transport, with its route cutoff.
    pub endpoint: ServiceEndpoint,
}

/// Sentinel error: a scoped lookup did not identify a single serving target.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct DirectoryAmbiguousTarget {
    /// The versioned contract key.
    pub contract: String,
    /// The [encoded](encode_scope) scope.
    pub scope: String,
    /// The eligible targets. An instance with several endpoints for the
    /// requested service appears once per endpoint.
    pub targets: Vec<ScopedTarget>,
}

impl std::fmt::Display for DirectoryAmbiguousTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "directory: {} serving targets match contract '{}' and encoded scope '{}':",
            self.targets.len(),
            self.contract,
            self.scope
        )?;
        for (index, target) in self.targets.iter().enumerate() {
            let separator = if index == 0 { "" } else { "," };
            write!(f, "{separator} {}/{}", target.gear, target.instance_id)?;
        }
        Ok(())
    }
}

impl std::error::Error for DirectoryAmbiguousTarget {}

/// A versioned contract key together with one encoded scope.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ScopedContract {
    contract: String,
    scope: String,
}

impl ScopedContract {
    /// Identify `scope` (the complete scope string) of `contract` (the
    /// versioned contract key, for example `bss.ledger.RateProvider.v1`).
    ///
    /// # Errors
    /// Returns [`DirectoryInvalidArgument`] for an empty scope or a contract
    /// key that is not a valid, nonempty label value.
    pub fn new(contract: impl Into<String>, scope: &str) -> Result<Self, DirectoryInvalidArgument> {
        let contract = contract.into();
        if contract.is_empty() {
            return Err(DirectoryInvalidArgument::new(
                "a scoped contract key must not be empty",
            ));
        }
        validate_label_pair(SCOPED_CONTRACT_LABEL, &contract).map_err(|error| {
            DirectoryInvalidArgument::new(format!(
                "a scoped contract key must be a valid label value: {error}"
            ))
        })?;
        if scope.is_empty() {
            return Err(DirectoryInvalidArgument::new("a scope must not be empty"));
        }
        Ok(Self {
            contract,
            scope: encode_scope(scope),
        })
    }

    /// The labels a publisher of this scope advertises.
    #[must_use]
    pub fn labels(&self) -> BTreeMap<String, String> {
        BTreeMap::from([
            (SCOPED_CONTRACT_LABEL.to_owned(), self.contract.clone()),
            (SCOPED_SCOPE_LABEL.to_owned(), self.scope.clone()),
        ])
    }

    /// The selector matching this contract and scope exactly.
    #[must_use]
    pub fn selector(&self) -> LabelSelector {
        LabelSelector::from_match_labels(self.labels())
    }

    /// Resolve the single serving target with one directory request.
    ///
    /// # Errors
    /// Returns the directory error, or a [selection](Self::select) error.
    pub async fn resolve(
        &self,
        directory: &dyn DirectoryClient,
        transport: ScopedTransport<'_>,
    ) -> Result<ScopedTarget> {
        // cancel-safe: the only await is the lookup and nothing is mutated.
        let instances = directory.resolve_instances(&self.selector()).await?;
        self.select(instances, transport)
    }

    /// Pick the only eligible instance out of a directory answer.
    ///
    /// An instance is eligible when it carries this contract and scope, is
    /// [serving](crate::InstanceState::is_serving) and publishes an unexpired
    /// endpoint for `transport`. The primary endpoint is never a substitute.
    ///
    /// # Errors
    /// Returns [`DirectoryNotFound`] when nothing is eligible and
    /// [`DirectoryAmbiguousTarget`] when several targets are.
    pub fn select(
        &self,
        instances: impl IntoIterator<Item = ServiceInstanceInfo>,
        transport: ScopedTransport<'_>,
    ) -> Result<ScopedTarget> {
        let selector = self.selector();
        let now = Instant::now();
        let mut matching = 0_usize;
        let mut eligible: Vec<ScopedTarget> = Vec::new();
        for instance in instances {
            if !selector.matches(&instance.labels) {
                continue;
            }
            matching += 1;
            if !instance.state.is_serving() {
                continue;
            }
            let endpoints: Vec<ServiceEndpoint> = match transport {
                ScopedTransport::Rest => instance.rest_endpoint.into_iter().collect(),
                // Keep repeated entries: two endpoints for one service are
                // ambiguous rather than a choice this client may make.
                ScopedTransport::Grpc { service_name } => instance
                    .grpc_services
                    .into_iter()
                    .filter(|(name, _)| name == service_name)
                    .map(|(_, endpoint)| endpoint)
                    .collect(),
            };
            eligible.extend(
                endpoints
                    .into_iter()
                    .filter(|endpoint| {
                        !endpoint.uri.is_empty()
                            && endpoint.route_valid_until.is_none_or(|cutoff| now < cutoff)
                    })
                    .map(|endpoint| ScopedTarget {
                        gear: instance.gear.clone(),
                        instance_id: instance.instance_id.clone(),
                        endpoint,
                    }),
            );
        }
        match eligible.len() {
            0 => Err(self.no_target(transport, matching).into()),
            1 => Ok(eligible.swap_remove(0)),
            _ => Err(DirectoryAmbiguousTarget {
                contract: self.contract.clone(),
                scope: self.scope.clone(),
                targets: eligible,
            }
            .into()),
        }
    }

    /// Describe a lookup in which none of the `matching` instances was eligible.
    fn no_target(&self, transport: ScopedTransport<'_>, matching: usize) -> DirectoryNotFound {
        let transport = match transport {
            ScopedTransport::Rest => "REST".to_owned(),
            ScopedTransport::Grpc { service_name } => format!("gRPC service '{service_name}'"),
        };
        let reason = if matching == 0 {
            "the directory returned no matching instance".to_owned()
        } else {
            format!(
                "{matching} matching instance(s), none serving with an unexpired endpoint for \
                 this transport"
            )
        };
        DirectoryNotFound::new(format!(
            "serving target of contract '{}' in encoded scope '{}' over {transport}: {reason}",
            self.contract, self.scope
        ))
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use crate::api::InstanceState;
    use crate::labels::LabelValidationError;
    use std::time::Duration;

    const CONTRACT: &str = "bss.ledger.RateProvider.v1";
    const SERVICE: &str = "bss.ledger.v1.RateProvider";
    const ECB: &str = "gts:gts.cf.toolkit.plugins.plugin.v1~cf.bss.rate_provider_source.plugin.v1~cf.bss.rate_provider_ecb.plugin.v1";
    const BANK: &str = "gts:gts.cf.toolkit.plugins.plugin.v1~cf.bss.rate_provider_source.plugin.v1~cf.bss.rate_provider_http_json.plugin.v1";
    const GRPC: ScopedTransport<'static> = ScopedTransport::Grpc {
        service_name: SERVICE,
    };

    fn contract(scope: &str) -> ScopedContract {
        ScopedContract::new(CONTRACT, scope).unwrap()
    }

    fn provider(gear: &str, scope: &str) -> ServiceInstanceInfo {
        ServiceInstanceInfo::new(gear, format!("{gear}-1"))
            .with_endpoint(Some(ServiceEndpoint::new("http://primary:1")))
            .with_rest_endpoint(Some(ServiceEndpoint::new(format!("http://{gear}:8080"))))
            .with_grpc_services(vec![
                (
                    "grpc.health.v1.Health".to_owned(),
                    ServiceEndpoint::new("http://health:1"),
                ),
                (
                    SERVICE.to_owned(),
                    ServiceEndpoint::new(format!("http://{gear}:9000")),
                ),
            ])
            .with_labels(contract(scope).labels())
            .with_state(InstanceState::Healthy)
    }

    /// Pinned values: changing the encoding strands every deployed publisher.
    #[test]
    fn scope_encoding_is_stable_and_fits_a_label() {
        assert_eq!(encode_scope(ECB), "7e6d4c7f-b2bb-5776-9423-02c19aeba1b3");
        assert_eq!(encode_scope(BANK), "2cfd0eac-59b7-588c-8e0f-15c3bb5d2645");
        // The kind prefix is part of the scope.
        assert_ne!(encode_scope(ECB), encode_scope(&ECB["gts:".len()..]));
        assert!(ECB.len() > crate::MAX_LABEL_VALUE_LEN);
        crate::validate_labels(&contract(ECB).labels()).unwrap();
    }

    #[test]
    fn invalid_contracts_and_scopes_are_rejected() {
        for (key, scope) in [("", ECB), ("bad key", ECB), (CONTRACT, "")] {
            assert!(ScopedContract::new(key, scope).is_err());
        }
        // The violated rule reaches the operator, the rejected key does not.
        for (key, rule) in [
            ("bad key".to_owned(), LabelValidationError::ValueCharset),
            ("k".repeat(64), LabelValidationError::ValueLength),
        ] {
            let error = ScopedContract::new(key.clone(), ECB).unwrap_err();
            assert!(error.message.contains(&rule.to_string()), "{error}");
            assert!(!error.message.contains(&key), "{error}");
        }
    }

    #[test]
    fn each_transport_uses_its_own_endpoint_and_scope() {
        let both = || vec![provider("ecb", ECB), provider("bank", BANK)];
        let rest = contract(ECB).select(both(), ScopedTransport::Rest).unwrap();
        assert_eq!(rest.endpoint.uri, "http://ecb:8080");
        let grpc = contract(BANK).select(both(), GRPC).unwrap();
        assert_eq!(
            (grpc.gear.as_str(), grpc.instance_id.as_str()),
            ("bank", "bank-1")
        );
        assert_eq!(grpc.endpoint.uri, "http://bank:9000");
    }

    #[test]
    fn missing_transport_or_service_never_uses_the_primary_endpoint() {
        let mut grpc_only = provider("ecb", ECB);
        grpc_only.rest_endpoint = None;
        let mut rest_only = provider("ecb", ECB);
        rest_only.grpc_services.clear();
        let wrong_version = ScopedTransport::Grpc {
            service_name: "bss.ledger.v2.RateProvider",
        };
        for (instance, transport) in [
            (grpc_only, ScopedTransport::Rest),
            (rest_only, GRPC),
            (provider("ecb", ECB), wrong_version),
        ] {
            let error = contract(ECB).select([instance], transport).unwrap_err();
            assert!(error.is::<DirectoryNotFound>(), "{error:?}");
        }
    }

    #[test]
    fn a_missing_target_says_what_was_requested_and_whether_anything_matched() {
        let not_found = |instances: Vec<ServiceInstanceInfo>, transport| {
            let error = contract(ECB).select(instances, transport).unwrap_err();
            error.downcast::<DirectoryNotFound>().unwrap().resource
        };
        let absent = not_found(vec![provider("bank", BANK)], ScopedTransport::Rest);
        assert!(absent.contains(CONTRACT), "{absent}");
        assert!(absent.contains(&encode_scope(ECB)), "{absent}");
        assert!(absent.contains("over REST"), "{absent}");
        assert!(
            absent.contains("the directory returned no matching instance"),
            "{absent}"
        );

        let draining = provider("ecb", ECB).with_state(InstanceState::Draining);
        let mut rest_only = provider("ecb", ECB);
        rest_only.grpc_services.clear();
        let ineligible = not_found(vec![draining, rest_only], GRPC);
        assert!(ineligible.contains(SERVICE), "{ineligible}");
        assert!(
            ineligible.contains("2 matching instance(s), none serving"),
            "{ineligible}"
        );
    }

    #[test]
    fn only_serving_unexpired_records_are_eligible() {
        for state in [
            InstanceState::Registered,
            InstanceState::Quarantined,
            InstanceState::Draining,
            InstanceState::Unknown,
        ] {
            let error = contract(ECB)
                .select([provider("ecb", ECB).with_state(state)], GRPC)
                .unwrap_err();
            assert!(error.is::<DirectoryNotFound>(), "{state:?}: {error:?}");
        }

        let with_cutoff = |cutoff| {
            provider("ecb", ECB).with_rest_endpoint(Some(
                ServiceEndpoint::new("http://ecb:8080").with_route_cutoff(Some(cutoff)),
            ))
        };
        let expired = contract(ECB).select([with_cutoff(Instant::now())], ScopedTransport::Rest);
        assert!(expired.unwrap_err().is::<DirectoryNotFound>());
        let cutoff = Instant::now() + Duration::from_secs(60);
        let live = contract(ECB)
            .select([with_cutoff(cutoff)], ScopedTransport::Rest)
            .unwrap();
        assert_eq!(live.endpoint.route_valid_until, Some(cutoff));
    }

    #[test]
    fn several_eligible_targets_are_ambiguous() {
        let error = contract(ECB)
            .select([provider("ecb", ECB), provider("other", ECB)], GRPC)
            .unwrap_err();
        let ambiguous = error.downcast_ref::<DirectoryAmbiguousTarget>().unwrap();
        assert_eq!(ambiguous.contract, CONTRACT);
        assert_eq!(ambiguous.scope, encode_scope(ECB));
        assert_eq!(
            ambiguous.to_string(),
            format!(
                "directory: 2 serving targets match contract '{CONTRACT}' and encoded scope \
                 '{}': ecb/ecb-1, other/other-1",
                encode_scope(ECB)
            )
        );
        // An unhealthy duplicate does not hide the one serving target.
        let standby = provider("other", ECB).with_state(InstanceState::Draining);
        assert_eq!(
            contract(ECB)
                .select([provider("ecb", ECB), standby], GRPC)
                .unwrap()
                .gear,
            "ecb"
        );
        // One record with two endpoints for the service is ambiguous too.
        let mut split = provider("ecb", ECB);
        split.grpc_services.push((
            SERVICE.to_owned(),
            ServiceEndpoint::new("http://elsewhere:9000"),
        ));
        let error = contract(ECB).select([split], GRPC).unwrap_err();
        let ambiguous = error.downcast_ref::<DirectoryAmbiguousTarget>().unwrap();
        let uris = ambiguous.targets.iter().map(|target| &target.endpoint.uri);
        assert!(uris.eq(["http://ecb:9000", "http://elsewhere:9000"]));
    }

    #[test]
    fn records_outside_the_claim_are_ignored() {
        let mut unlabelled = provider("ecb", ECB);
        unlabelled.labels.clear();
        let mut other_contract = provider("ecb", ECB);
        other_contract.labels.insert(
            SCOPED_CONTRACT_LABEL.to_owned(),
            "bss.ledger.RateProvider.v2".to_owned(),
        );
        let error = contract(ECB)
            .select([unlabelled, other_contract, provider("bank", BANK)], GRPC)
            .unwrap_err();
        assert!(error.is::<DirectoryNotFound>());
    }

    #[test]
    fn conflicting_grpc_service_entries_are_rejected() {
        let entry = |uri: &str| (SERVICE.to_owned(), ServiceEndpoint::new(uri));
        validate_grpc_services(&[entry("http://a:1"), entry("http://a:1")]).unwrap();
        let error =
            validate_grpc_services(&[entry("http://a:1"), entry("http://b:1")]).unwrap_err();
        assert!(!error.message.contains(SERVICE) && !error.message.contains("http://"));
    }

    #[test]
    fn cross_gear_selector_must_be_nonempty_and_well_formed() {
        validate_cross_gear_selector(&contract(ECB).selector()).unwrap();
        for selector in [
            LabelSelector::new(),
            LabelSelector::new().with("bad key", "x"),
        ] {
            assert!(validate_cross_gear_selector(&selector).is_err());
        }
    }
}
