// toolkit/src/registry/mod.rs
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use thiserror::Error;

// Re-exported contracts are referenced but not defined here.
use crate::contracts;

/// Type alias for REST host gear configuration.
type RestHostEntry = (&'static str, Arc<dyn contracts::ApiGatewayCapability>);

// ============================================================================
// Capability System
// ============================================================================

/// A single capability variant that a gear can provide.
#[derive(Clone)]
pub enum Capability {
    #[cfg(feature = "db")]
    Database(Arc<dyn contracts::DatabaseCapability>),
    RestApi(Arc<dyn contracts::RestApiCapability>),
    ApiGateway(Arc<dyn contracts::ApiGatewayCapability>),
    Runnable(Arc<dyn contracts::RunnableCapability>),
    System(Arc<dyn contracts::SystemCapability>),
    GrpcHub(Arc<dyn contracts::GrpcHubCapability>),
    GrpcService(Arc<dyn contracts::GrpcServiceCapability>),
    GtsPublication(Arc<dyn crate::gts_publication::GtsPublicationCapability>),
}

impl std::fmt::Debug for Capability {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            #[cfg(feature = "db")]
            Capability::Database(_) => write!(f, "Database(<impl DatabaseCapability>)"),
            Capability::RestApi(_) => write!(f, "RestApi(<impl RestApiCapability>)"),
            Capability::ApiGateway(_) => write!(f, "ApiGateway(<impl ApiGatewayCapability>)"),
            Capability::Runnable(_) => write!(f, "Runnable(<impl RunnableCapability>)"),
            Capability::System(_) => write!(f, "System(<impl SystemCapability>)"),
            Capability::GrpcHub(_) => write!(f, "GrpcHub(<impl GrpcHubCapability>)"),
            Capability::GrpcService(_) => write!(f, "GrpcService(<impl GrpcServiceCapability>)"),
            Capability::GtsPublication(_) => {
                write!(f, "GtsPublication(<impl GtsPublicationCapability>)")
            }
        }
    }
}

/// Trait for capability tags that allow type-safe querying.
pub trait CapTag {
    type Out: ?Sized + 'static;
    fn try_get(cap: &Capability) -> Option<&Arc<Self::Out>>;
}

/// Tag for querying `DatabaseCapability`.
#[cfg(feature = "db")]
pub struct DatabaseCap;
#[cfg(feature = "db")]
impl CapTag for DatabaseCap {
    type Out = dyn contracts::DatabaseCapability;
    fn try_get(cap: &Capability) -> Option<&Arc<Self::Out>> {
        match cap {
            Capability::Database(v) => Some(v),
            _ => None,
        }
    }
}

/// Tag for querying `RestApiCapability`.
pub struct RestApiCap;
impl CapTag for RestApiCap {
    type Out = dyn contracts::RestApiCapability;
    fn try_get(cap: &Capability) -> Option<&Arc<Self::Out>> {
        match cap {
            Capability::RestApi(v) => Some(v),
            _ => None,
        }
    }
}

/// Tag for querying `ApiGatewayCapability`.
pub struct ApiGatewayCap;
impl CapTag for ApiGatewayCap {
    type Out = dyn contracts::ApiGatewayCapability;
    fn try_get(cap: &Capability) -> Option<&Arc<Self::Out>> {
        match cap {
            Capability::ApiGateway(v) => Some(v),
            _ => None,
        }
    }
}

/// Tag for querying `RunnableCapability`.
pub struct RunnableCap;
impl CapTag for RunnableCap {
    type Out = dyn contracts::RunnableCapability;
    fn try_get(cap: &Capability) -> Option<&Arc<Self::Out>> {
        match cap {
            Capability::Runnable(v) => Some(v),
            _ => None,
        }
    }
}

/// Tag for querying `SystemCapability`.
pub struct SystemCap;
impl CapTag for SystemCap {
    type Out = dyn contracts::SystemCapability;
    fn try_get(cap: &Capability) -> Option<&Arc<Self::Out>> {
        match cap {
            Capability::System(v) => Some(v),
            _ => None,
        }
    }
}

/// Tag for querying `GrpcHubCapability`.
pub struct GrpcHubCap;
impl CapTag for GrpcHubCap {
    type Out = dyn contracts::GrpcHubCapability;
    fn try_get(cap: &Capability) -> Option<&Arc<Self::Out>> {
        match cap {
            Capability::GrpcHub(v) => Some(v),
            _ => None,
        }
    }
}

/// Tag for querying `GrpcServiceCapability`.
pub struct GrpcServiceCap;
impl CapTag for GrpcServiceCap {
    type Out = dyn contracts::GrpcServiceCapability;
    fn try_get(cap: &Capability) -> Option<&Arc<Self::Out>> {
        match cap {
            Capability::GrpcService(v) => Some(v),
            _ => None,
        }
    }
}

/// Tag for querying `GtsPublicationCapability`.
pub struct GtsPublicationCap;
impl CapTag for GtsPublicationCap {
    type Out = dyn crate::gts_publication::GtsPublicationCapability;
    fn try_get(cap: &Capability) -> Option<&Arc<Self::Out>> {
        match cap {
            Capability::GtsPublication(v) => Some(v),
            _ => None,
        }
    }
}

/// A set of capabilities that a gear provides.
#[derive(Clone)]
pub struct CapabilitySet {
    caps: Vec<Capability>,
}

impl std::fmt::Debug for CapabilitySet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CapabilitySet")
            .field("caps", &self.caps)
            .finish()
    }
}

impl CapabilitySet {
    /// Create an empty capability set.
    #[must_use]
    pub fn new() -> Self {
        Self { caps: Vec::new() }
    }

    /// Add a capability to the set.
    pub fn push(&mut self, cap: Capability) {
        self.caps.push(cap);
    }

    /// Check if the set contains a specific capability type.
    #[must_use]
    pub fn has<T: CapTag>(&self) -> bool {
        self.caps.iter().any(|cap| T::try_get(cap).is_some())
    }

    /// Query for a specific capability type.
    #[must_use]
    pub fn query<T: CapTag>(&self) -> Option<Arc<T::Out>> {
        self.caps.iter().find_map(|cap| T::try_get(cap).cloned())
    }

    /// Returns human-readable capability labels (e.g. `"rest"`, `"db"`, `"system"`).
    #[must_use]
    pub fn labels(&self) -> Vec<&'static str> {
        self.caps
            .iter()
            .map(|cap| match cap {
                #[cfg(feature = "db")]
                Capability::Database(_) => "db",
                Capability::RestApi(_) => "rest",
                Capability::ApiGateway(_) => "rest_host",
                Capability::Runnable(_) => "stateful",
                Capability::System(_) => "system",
                Capability::GrpcHub(_) => "grpc_hub",
                Capability::GrpcService(_) => "grpc",
                Capability::GtsPublication(_) => "gts_publication",
            })
            .collect()
    }

    /// Convenience helper for DB presence.
    #[must_use]
    pub fn has_db(&self) -> bool {
        #[cfg(feature = "db")]
        {
            self.has::<DatabaseCap>()
        }
        #[cfg(not(feature = "db"))]
        {
            false
        }
    }
}

impl Default for CapabilitySet {
    fn default() -> Self {
        Self::new()
    }
}

pub struct GearEntry {
    /// Gear name.
    pub(crate) name: &'static str,
    /// Gears of this process that start before this one, in name order:
    /// computed from every ordering edge when the registry is built.
    pub(crate) deps: Vec<&'static str>,
    /// Core gear implementation.
    pub(crate) core: Arc<dyn contracts::Gear>,
    /// Capabilities declared by this gear.
    pub(crate) caps: CapabilitySet,
}

impl GearEntry {
    /// Returns the gear name.
    #[must_use]
    pub fn name(&self) -> &'static str {
        self.name
    }

    /// Returns the gears of this process that this gear starts after, in name
    /// order: the ordering edges computed when the registry was built.
    ///
    /// They are the providers of its `#[toolkit::consumes]` declarations, the
    /// targets of its `after = [...]` (and of the legacy `deps = [...]`, which
    /// means the same while it exists), and `service-discovery` for every other
    /// system gear when it is in the process. A provider or target that is not in this
    /// process is not listed, because it orders nothing here. The list does not
    /// shrink as gears move from `deps` to `#[toolkit::consumes]`.
    #[must_use]
    pub fn deps(&self) -> &[&'static str] {
        &self.deps
    }

    /// Returns the capability set.
    #[must_use]
    pub fn caps(&self) -> &CapabilitySet {
        &self.caps
    }

    /// Whether this gear has the `system` capability, and so belongs to the
    /// system group that starts before the application group is prepared.
    #[must_use]
    pub fn is_system(&self) -> bool {
        self.caps.has::<SystemCap>()
    }

    /// Validate publication capabilities/configuration for startup and deployment jobs.
    pub(crate) fn validate_gts_publication_config(
        &self,
        config: &dyn crate::config::ConfigProvider,
    ) -> anyhow::Result<()> {
        if self.caps.has::<GtsPublicationCap>() {
            anyhow::ensure!(
                !self.is_system(),
                "a system gear initializes before the GTS barrier, so it cannot \
                 publish GTS documents with `gts_publication(...)`"
            );
        } else {
            anyhow::ensure!(
                config
                    .get_gear_config(self.name)
                    .and_then(|gear| gear.get("config"))
                    .and_then(|config| config.get(crate::config::GTS_PUBLICATION_CONFIG_KEY))
                    .is_none(),
                "gears.{}.config.{} is set, but this gear publishes no GTS \
                 documents: it declares no `gts_publication(...)`",
                self.name,
                crate::config::GTS_PUBLICATION_CONFIG_KEY
            );
        }
        Ok(())
    }
}

impl std::fmt::Debug for GearEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GearEntry")
            .field("name", &self.name)
            .field("deps", &self.deps)
            .field("has_rest", &self.caps.has::<RestApiCap>())
            .field("is_rest_host", &self.caps.has::<ApiGatewayCap>())
            .field("has_db", &self.caps.has_db())
            .field("has_stateful", &self.caps.has::<RunnableCap>())
            .field("is_system", &self.caps.has::<SystemCap>())
            .field("is_grpc_hub", &self.caps.has::<GrpcHubCap>())
            .field("has_grpc_service", &self.caps.has::<GrpcServiceCap>())
            .finish_non_exhaustive()
    }
}

/// The function type submitted by the macro via `inventory::submit!`.
/// NOTE: It now takes a *builder*, not the final registry.
pub struct Registrator(pub fn(&mut RegistryBuilder));

inventory::collect!(Registrator);

/// The final, topo-sorted runtime registry.
pub struct GearRegistry {
    gears: Vec<GearEntry>, // topo-sorted
    pub grpc_hub: Option<String>,
    pub grpc_services: Vec<(String, Arc<dyn contracts::GrpcServiceCapability>)>,
}

impl std::fmt::Debug for GearRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let names: Vec<&'static str> = self.gears.iter().map(|m| m.name).collect();
        f.debug_struct("GearRegistry")
            .field("gears", &names)
            .field("has_grpc_hub", &self.grpc_hub.is_some())
            .field("grpc_services_count", &self.grpc_services.len())
            .finish()
    }
}

impl GearRegistry {
    #[must_use]
    pub fn gears(&self) -> &[GearEntry] {
        &self.gears
    }

    /// Discover via inventory, have registrators fill the builder, add the
    /// ordering edges of every linked `#[toolkit::consumes]` registration, then
    /// build & topo-sort.
    ///
    /// # Errors
    /// Returns `RegistryError` if gear discovery or dependency resolution fails.
    pub fn discover_and_build() -> Result<Self, RegistryError> {
        let mut b = RegistryBuilder::default();
        for r in ::inventory::iter::<Registrator> {
            r.0(&mut b);
        }
        b.register_linked_consumers();
        b.build_topo_sorted()
    }

    /// (Optional) quick lookup if you need it.
    #[must_use]
    pub fn get_gear(&self, name: &str) -> Option<Arc<dyn contracts::Gear>> {
        self.gears
            .iter()
            .find(|e| e.name == name)
            .map(|e| e.core.clone())
    }
}

/// The gear that registers the process's `DirectoryClient`. When it is a
/// system gear of the process, it is implicitly first in the system group:
/// every other system gear starts after it, because consumer wiring needs the
/// directory client (contract-binding ADR-0004, amendment of 2026-12-13).
pub(crate) const SERVICE_DISCOVERY_GEAR: &str = "service-discovery";

/// Where an ordering edge comes from; reported per arc in
/// [`RegistryError::CycleDetected`] and in debug logs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum EdgeKind {
    /// `#[toolkit::consumes]`: the provider starts before the consumer.
    Consumes,
    /// `after = [...]` or the legacy `deps = [...]` (merged by the macro).
    After,
    /// [`SERVICE_DISCOVERY_GEAR`] before every other system gear.
    Discovery,
}

impl EdgeKind {
    fn label(self) -> &'static str {
        match self {
            Self::Consumes => "consumes",
            Self::After => "after/deps",
            Self::Discovery => "service-discovery first",
        }
    }
}

/// Ordering edges between gears of this process: `(gear, starts_after)` to
/// the sources that declare it, in name order.
type OrderingEdges = BTreeMap<(&'static str, &'static str), BTreeSet<EdgeKind>>;

/// Type alias for gRPC hub gear configuration.
type GrpcHubEntry = (&'static str, Arc<dyn contracts::GrpcHubCapability>);

/// Internal builder that macro registrators will feed.
/// Keys are gear **names**; uniqueness enforced at build time.
///
/// Every map is ordered by gear name, so validation, error reporting and the
/// start-up order do not depend on registration or hash order.
#[derive(Default)]
pub struct RegistryBuilder {
    core: BTreeMap<&'static str, Arc<dyn contracts::Gear>>,
    /// Soft ordering targets per gear: `after = [...]` and the legacy
    /// `deps = [...]`, merged by `#[toolkit::gear]`.
    after: BTreeMap<&'static str, &'static [&'static str]>,
    /// `(owner, provider)` pairs from `#[toolkit::consumes]`.
    consumes: BTreeSet<(&'static str, &'static str)>,
    capabilities: BTreeMap<&'static str, Vec<Capability>>,
    rest_host: Option<RestHostEntry>,
    grpc_hub: Option<GrpcHubEntry>,
    errors: Vec<String>,
}

/// The start-up graph over the gears of this process.
struct OrderGraph {
    /// Gear names, sorted; a node's index is its position here, so index order
    /// is name order.
    names: Vec<&'static str>,
    /// `adj[u]` holds the gears that start after `u`, sorted and deduplicated.
    adj: Vec<Vec<usize>>,
    /// `application[u]`: `u` is in the application group (not `system`).
    application: Vec<bool>,
}

impl RegistryBuilder {
    /// Register a gear's core and its soft ordering targets.
    ///
    /// `after` names gears that must start before this one **when they are in
    /// this process**. A name that is not registered adds no edge and is not an
    /// error. `#[toolkit::gear]` passes its `after = [...]` list here, merged with
    /// the legacy `deps = [...]` list (crate identifiers mapped to gear names,
    /// `authn_resolver` → `"authn-resolver"`), which means the same thing during
    /// the migration away from `deps` (contract-binding ADR-0004, amendment of
    /// 2026-12-13).
    pub fn register_core_with_meta(
        &mut self,
        name: &'static str,
        after: &'static [&'static str],
        m: Arc<dyn contracts::Gear>,
    ) {
        if self.core.contains_key(name) {
            self.errors
                .push(format!("Gear '{name}' is already registered"));
            return;
        }
        self.core.insert(name, m);
        self.after.insert(name, after);
    }

    /// Record that gear `owner` consumes a contract of gear `provider`, as a
    /// `#[toolkit::consumes]` [`ConsumerRegistration`] declares.
    ///
    /// When both are gears of this process, `provider` starts before `owner`.
    /// Otherwise the pair adds no edge and is not an error: the provider may run
    /// in another process (the consumer then gets a resolving client), and the
    /// owner may be an SDK-level registration rather than a gear (cluster-sdk's).
    /// A gear consuming its own contract adds no edge either.
    /// [`GearRegistry::discover_and_build`] feeds every linked registration here.
    ///
    /// [`ConsumerRegistration`]: crate::discovery::ConsumerRegistration
    pub(crate) fn register_consumes(&mut self, owner: &'static str, provider: &'static str) {
        self.consumes.insert((owner, provider));
    }

    /// Feed every `ConsumerRegistration` linked into this binary to
    /// [`Self::register_consumes`].
    ///
    /// GTS publication registrations add no edge. A publisher's registry client
    /// is wired before the publication barrier, which precedes every
    /// application `init`; a system gear cannot publish, and the host refuses a
    /// publication whose registry provider is an application gear of this
    /// process (`check_wiring_groups` in `runtime/host_runtime.rs`). So the
    /// provider is a system gear, which group order already starts first, or is
    /// not in the process. ADR-0004 (amendment of 2026-12-13) orders only by
    /// `#[toolkit::consumes]` and `after`.
    fn register_linked_consumers(&mut self) {
        for reg in ::inventory::iter::<crate::discovery::ConsumerRegistration> {
            self.register_consumes(reg.owner_gear, reg.dep_gear);
        }
    }

    pub fn register_rest_with_meta(
        &mut self,
        name: &'static str,
        m: Arc<dyn contracts::RestApiCapability>,
    ) {
        self.capabilities
            .entry(name)
            .or_default()
            .push(Capability::RestApi(m));
    }

    pub fn register_rest_host_with_meta(
        &mut self,
        name: &'static str,
        m: Arc<dyn contracts::ApiGatewayCapability>,
    ) {
        if let Some((existing, _)) = &self.rest_host {
            self.errors.push(format!(
                "Multiple REST host gears detected: '{existing}' and '{name}'. Only one REST host is allowed."
            ));
            return;
        }
        self.rest_host = Some((name, m));
    }

    #[cfg(feature = "db")]
    pub fn register_db_with_meta(
        &mut self,
        name: &'static str,
        m: Arc<dyn contracts::DatabaseCapability>,
    ) {
        self.capabilities
            .entry(name)
            .or_default()
            .push(Capability::Database(m));
    }

    pub fn register_stateful_with_meta(
        &mut self,
        name: &'static str,
        m: Arc<dyn contracts::RunnableCapability>,
    ) {
        self.capabilities
            .entry(name)
            .or_default()
            .push(Capability::Runnable(m));
    }

    pub fn register_system_with_meta(
        &mut self,
        name: &'static str,
        m: Arc<dyn contracts::SystemCapability>,
    ) {
        self.capabilities
            .entry(name)
            .or_default()
            .push(Capability::System(m));
    }

    pub fn register_gts_publication_with_meta(
        &mut self,
        name: &'static str,
        m: Arc<dyn crate::gts_publication::GtsPublicationCapability>,
    ) {
        self.capabilities
            .entry(name)
            .or_default()
            .push(Capability::GtsPublication(m));
    }

    pub fn register_grpc_hub_with_meta(
        &mut self,
        name: &'static str,
        m: Arc<dyn contracts::GrpcHubCapability>,
    ) {
        if let Some((existing, _)) = &self.grpc_hub {
            self.errors.push(format!(
                "Multiple gRPC hub gears detected: '{existing}' and '{name}'. Only one gRPC hub is allowed."
            ));
            return;
        }
        self.grpc_hub = Some((name, m));
    }

    pub fn register_grpc_service_with_meta(
        &mut self,
        name: &'static str,
        m: Arc<dyn contracts::GrpcServiceCapability>,
    ) {
        self.capabilities
            .entry(name)
            .or_default()
            .push(Capability::GrpcService(m));
    }

    /// Detect cycles in the dependency graph using DFS with path tracking.
    /// Returns the cycle path if found, None otherwise.
    ///
    /// Roots are tried in index (name) order and `adj` is sorted, so the same
    /// graph always reports the same cycle.
    fn detect_cycle_with_path(
        names: &[&'static str],
        adj: &[Vec<usize>],
    ) -> Option<Vec<&'static str>> {
        #[derive(Clone, Copy, PartialEq)]
        enum Color {
            White, // unvisited
            Gray,  // visiting (on current path)
            Black, // visited (finished)
        }

        fn dfs(
            node: usize,
            names: &[&'static str],
            adj: &[Vec<usize>],
            colors: &mut [Color],
            path: &mut Vec<usize>,
        ) -> Option<Vec<&'static str>> {
            colors[node] = Color::Gray;
            path.push(node);

            for &neighbor in &adj[node] {
                match colors[neighbor] {
                    Color::Gray => {
                        // Found a back edge - cycle detected
                        // Find the cycle start in the current path
                        if let Some(cycle_start) = path.iter().position(|&n| n == neighbor) {
                            let cycle_indices = &path[cycle_start..];
                            let mut cycle_path: Vec<&'static str> =
                                cycle_indices.iter().map(|&i| names[i]).collect();
                            // Close the cycle by adding the first node again
                            cycle_path.push(names[neighbor]);
                            return Some(cycle_path);
                        }
                    }
                    Color::White => {
                        if let Some(cycle) = dfs(neighbor, names, adj, colors, path) {
                            return Some(cycle);
                        }
                    }
                    Color::Black => {
                        // Already processed, no cycle through this path
                    }
                }
            }

            path.pop();
            colors[node] = Color::Black;
            None
        }

        let mut colors = vec![Color::White; names.len()];
        let mut path = Vec::new();

        for i in 0..names.len() {
            if colors[i] == Color::White
                && let Some(cycle) = dfs(i, names, adj, &mut colors, &mut path)
            {
                return Some(cycle);
            }
        }

        None
    }

    /// Validate that all capabilities reference known core gears.
    fn validate_capabilities(&self) -> Result<(), RegistryError> {
        // Check rest_host early
        if let Some((host_name, _)) = &self.rest_host
            && !self.core.contains_key(host_name)
        {
            return Err(RegistryError::UnknownGear((*host_name).to_owned()));
        }

        // Check for configuration errors
        if !self.errors.is_empty() {
            return Err(RegistryError::InvalidRegistryConfiguration {
                errors: self.errors.clone(),
            });
        }

        // Validate all capability gear names reference known core gears
        for name in self.capabilities.keys() {
            if !self.core.contains_key(name) {
                return Err(RegistryError::UnknownGear((*name).to_owned()));
            }
        }

        // Validate grpc_hub
        if let Some((name, _)) = &self.grpc_hub
            && !self.core.contains_key(name)
        {
            return Err(RegistryError::UnknownGear((*name).to_owned()));
        }

        Ok(())
    }

    /// Every ordering edge between two gears of this process, as
    /// `(gear, starts_after)` pairs in name order, with their sources.
    ///
    /// Sources: `#[toolkit::consumes]` (the provider starts first), the soft
    /// `after` / `deps` targets, and the implicit edge that puts
    /// [`SERVICE_DISCOVERY_GEAR`], when it is a system gear here, before every
    /// other system gear. A target that is not a gear here adds nothing; it is
    /// logged at debug.
    fn ordering_edges(&self) -> OrderingEdges {
        let mut edges = OrderingEdges::new();
        let mut add = |gear: &'static str, dep: &'static str, kind: EdgeKind| {
            edges.entry((gear, dep)).or_default().insert(kind);
        };
        for (&gear, &targets) in &self.after {
            for &target in targets {
                if self.core.contains_key(target) {
                    add(gear, target, EdgeKind::After);
                } else {
                    tracing::debug!(
                        gear,
                        target,
                        "after/deps target is not a gear of this process; no ordering edge"
                    );
                }
            }
        }
        for &(owner, provider) in &self.consumes {
            if owner == provider {
                continue;
            }
            match (
                self.core.contains_key(owner),
                self.core.contains_key(provider),
            ) {
                (true, true) => add(owner, provider, EdgeKind::Consumes),
                (true, false) => tracing::debug!(
                    gear = owner,
                    target = provider,
                    "consumed provider is not a gear of this process; no ordering edge"
                ),
                (false, _) => tracing::debug!(
                    owner,
                    target = provider,
                    "consumer registration owner is not a gear of this process; no ordering edge"
                ),
            }
        }
        if let Some((&discovery, _)) = self.core.get_key_value(SERVICE_DISCOVERY_GEAR)
            && self.is_system(discovery)
        {
            for &gear in self.core.keys() {
                if gear != discovery && self.is_system(gear) {
                    add(gear, discovery, EdgeKind::Discovery);
                }
            }
        }
        for ((gear, starts_after), kinds) in &edges {
            tracing::debug!(
                gear,
                starts_after,
                kind = %Self::kinds_label(kinds),
                "gear ordering edge"
            );
        }
        edges
    }

    fn kinds_label(kinds: &BTreeSet<EdgeKind>) -> String {
        kinds
            .iter()
            .map(|kind| kind.label())
            .collect::<Vec<_>>()
            .join("+")
    }

    /// Whether `name` is a registered gear with the `system` capability.
    fn is_system(&self, name: &str) -> bool {
        self.core.contains_key(name)
            && self
                .capabilities
                .get(name)
                .is_some_and(|caps| caps.iter().any(|cap| matches!(cap, Capability::System(_))))
    }

    /// A system gear runs before the application group is prepared, so it
    /// cannot start after an application gear, whatever the edge's source.
    /// An application gear after a system gear is satisfied by group order.
    fn validate_system_deps(&self, edges: &OrderingEdges) -> Result<(), RegistryError> {
        for &(gear, dep) in edges.keys() {
            if self.is_system(gear) && !self.is_system(dep) {
                return Err(RegistryError::SystemDependsOnApplication {
                    gear: gear.to_owned(),
                    depends_on: dep.to_owned(),
                });
            }
        }
        Ok(())
    }

    /// Build the start-up graph: nodes in name order, an arc `dep -> gear` per
    /// ordering edge.
    fn build_dependency_graph(&self, edges: &OrderingEdges) -> OrderGraph {
        let names: Vec<&'static str> = self.core.keys().copied().collect();
        let idx: BTreeMap<&'static str, usize> =
            names.iter().enumerate().map(|(i, &n)| (n, i)).collect();

        let mut adj = vec![BTreeSet::<usize>::new(); names.len()];
        for &(gear, dep) in edges.keys() {
            // `ordering_edges` keeps only registered gears.
            if let (Some(&u), Some(&v)) = (idx.get(gear), idx.get(dep)) {
                adj[v].insert(u);
            }
        }

        let application = names.iter().map(|&n| !self.is_system(n)).collect();
        OrderGraph {
            names,
            adj: adj.into_iter().map(|s| s.into_iter().collect()).collect(),
            application,
        }
    }

    /// Kahn's algorithm with the ready set ordered by start-up group, then gear
    /// name: among the gears whose predecessors have all started, a system gear
    /// goes first, then the lexicographically smallest name. Call only on an
    /// acyclic graph.
    ///
    /// The host runs each group in this order, filtered by group. No system
    /// gear waits for an application gear (`validate_system_deps`), so the
    /// whole system group comes first, and each group's order is the
    /// name-ordered Kahn order of that group alone, with edges to the system
    /// group already satisfied.
    fn deterministic_topo_order(graph: &OrderGraph) -> Vec<usize> {
        let mut indeg = vec![0usize; graph.names.len()];
        for targets in &graph.adj {
            for &target in targets {
                indeg[target] += 1;
            }
        }

        let key = |i: usize| (graph.application[i], i);
        let mut ready: BTreeSet<(bool, usize)> = indeg
            .iter()
            .enumerate()
            .filter(|&(_, &degree)| degree == 0)
            .map(|(i, _)| key(i))
            .collect();

        let mut order = Vec::with_capacity(graph.names.len());
        while let Some((_, u)) = ready.pop_first() {
            order.push(u);
            for &w in &graph.adj[u] {
                indeg[w] -= 1;
                if indeg[w] == 0 {
                    ready.insert(key(w));
                }
            }
        }
        order
    }

    /// Assemble final gear entries in topological order.
    fn assemble_entries(
        &self,
        order: &[usize],
        names: &[&'static str],
        edges: &OrderingEdges,
    ) -> Result<Vec<GearEntry>, RegistryError> {
        let mut entries = Vec::with_capacity(order.len());
        for &i in order {
            let name = names[i];
            if !self.after.contains_key(name) {
                return Err(RegistryError::MissingDeps(name.to_owned()));
            }
            // `edges` is sorted by (gear, dep), so this is in name order.
            let deps: Vec<&'static str> = edges
                .range((name, "")..)
                .take_while(|&(&(gear, _), _)| gear == name)
                .map(|(&(_, dep), _)| dep)
                .collect();

            let core = self
                .core
                .get(name)
                .cloned()
                .ok_or_else(|| RegistryError::CoreNotFound(name.to_owned()))?;

            // Build the capability set for this gear
            let mut caps = CapabilitySet::new();

            // Add capabilities from the main capabilities map
            if let Some(gear_caps) = self.capabilities.get(name) {
                for cap in gear_caps {
                    caps.push(cap.clone());
                }
            }

            // Add rest_host if this gear is the host
            if let Some((host_name, gear)) = &self.rest_host
                && *host_name == name
            {
                caps.push(Capability::ApiGateway(gear.clone()));
            }

            // Add grpc_hub if this gear is the hub
            if let Some((hub_name, gear)) = &self.grpc_hub
                && *hub_name == name
            {
                caps.push(Capability::GrpcHub(gear.clone()));
            }

            let entry = GearEntry {
                name,
                deps,
                core,
                caps,
            };
            entries.push(entry);
        }
        Ok(entries)
    }

    /// Finalize & topo-sort; verify capability binding to known cores.
    ///
    /// The order comes from the `#[toolkit::consumes]` pairs that
    /// [`GearRegistry::discover_and_build`] collects, from the soft `after`
    /// targets given to [`Self::register_core_with_meta`], and from the implicit
    /// edge that starts `service-discovery` first in the system group. Only
    /// edges whose both ends are registered gears count. Within each start-up
    /// group, ties are broken by gear name, so the order is the same on every
    /// run. A builder filled by hand has no `#[toolkit::consumes]` pairs.
    ///
    /// # Errors
    /// Returns `RegistryError` if validation fails, a system gear would start
    /// after an application gear, or the edges form a cycle
    /// ([`RegistryError::CycleDetected`] names the gears in it and the source
    /// of each arc).
    pub fn build_topo_sorted(self) -> Result<GearRegistry, RegistryError> {
        // 1) Validate all capabilities
        self.validate_capabilities()?;

        // 2) Collect ordering edges and check the group rule on all of them
        let edges = self.ordering_edges();
        self.validate_system_deps(&edges)?;

        // 3) Build the graph; cycle detection using DFS with path tracking
        let graph = self.build_dependency_graph(&edges);
        if let Some(path) = Self::detect_cycle_with_path(&graph.names, &graph.adj) {
            // Arc `u -> v` of the path means `v` starts after `u`.
            let arcs = path
                .windows(2)
                .map(|pair| {
                    edges
                        .get(&(pair[1], pair[0]))
                        .map_or_else(String::new, Self::kinds_label)
                })
                .collect();
            return Err(RegistryError::CycleDetected { path, arcs });
        }

        // 4) Deterministic topological order
        let order = Self::deterministic_topo_order(&graph);

        // 5) Assemble final entries
        let entries = self.assemble_entries(&order, &graph.names, &edges)?;

        // Collect grpc_hub and grpc_services for the final registry
        let grpc_hub = self.grpc_hub.as_ref().map(|(name, _)| (*name).to_owned());

        // Collect grpc_services from capabilities (in gear-name order)
        let mut grpc_services: Vec<(String, Arc<dyn contracts::GrpcServiceCapability>)> =
            Vec::new();
        for (name, caps) in &self.capabilities {
            for cap in caps {
                if let Capability::GrpcService(service) = cap {
                    grpc_services.push(((*name).to_owned(), service.clone()));
                }
            }
        }

        tracing::info!(
            gears = ?entries.iter().map(|e| e.name).collect::<Vec<_>>(),
            edges = edges.len(),
            "Gear dependency order resolved (topo)"
        );

        Ok(GearRegistry {
            gears: entries,
            grpc_hub,
            grpc_services,
        })
    }
}

/// `a -[consumes]-> b -[after/deps]-> a`.
fn render_cycle(path: &[&'static str], arcs: &[String]) -> String {
    let mut out = String::new();
    for (i, gear) in path.iter().enumerate() {
        if i > 0 {
            let kind = arcs.get(i - 1).map_or("?", String::as_str);
            out.push_str(" -[");
            out.push_str(kind);
            out.push_str("]-> ");
        }
        out.push_str(gear);
    }
    out
}

/// Structured errors for the gear registry.
#[derive(Debug, Error)]
pub enum RegistryError {
    // Phase errors with gear context
    #[error("pre-init failed for gear '{gear}'")]
    PreInit {
        gear: &'static str,
        #[source]
        source: anyhow::Error,
    },
    #[error("initialization failed for gear '{gear}'")]
    Init {
        gear: &'static str,
        #[source]
        source: anyhow::Error,
    },
    #[error("post-init failed for gear '{gear}'")]
    PostInit {
        gear: &'static str,
        #[source]
        source: anyhow::Error,
    },
    #[error("GTS publication setup failed for gear '{gear}'")]
    Publication {
        gear: &'static str,
        #[source]
        source: anyhow::Error,
    },
    /// Two publishing gears declare one GTS id; the source names both.
    #[error("GTS publication setup failed: a GTS id has two publishers")]
    GtsOwnership {
        #[source]
        source: anyhow::Error,
    },
    /// A GTS publication of the application group failed (refused or expired):
    /// no application gear initialized. Returned after the system group, which
    /// keeps serving, is shut down.
    #[error(
        "the application group did not start: {}",
        .failures.iter().map(|e| format!("{e:#}")).collect::<Vec<_>>().join("; ")
    )]
    ApplicationGroupNotStarted {
        failures: Vec<crate::gts_publication::GtsPublicationError>,
    },
    #[error("start failed for '{gear}'")]
    Start {
        gear: &'static str,
        #[source]
        source: anyhow::Error,
    },

    #[error("DB migration failed for gear '{gear}'")]
    DbMigrate {
        gear: &'static str,
        #[source]
        source: anyhow::Error,
    },
    #[error("REST prepare failed for host gear '{gear}'")]
    RestPrepare {
        gear: &'static str,
        #[source]
        source: anyhow::Error,
    },
    #[error("REST registration failed for gear '{gear}'")]
    RestRegister {
        gear: &'static str,
        #[source]
        source: anyhow::Error,
    },
    #[error("REST finalize failed for host gear '{gear}'")]
    RestFinalize {
        gear: &'static str,
        #[source]
        source: anyhow::Error,
    },
    #[error("consumer proxy-wiring failed for gear '{gear}': {source}")]
    ProxyWiring {
        gear: &'static str,
        #[source]
        source: anyhow::Error,
    },
    #[error(
        "REST phase requires an gateway host: gears with capability 'rest' found, but no gear with capability 'rest_host'"
    )]
    RestRequiresHost,
    #[error("multiple 'rest_host' gears detected; exactly one is allowed")]
    MultipleRestHosts,
    #[error("REST host gear not found after validation")]
    RestHostNotFoundAfterValidation,
    #[error("REST host missing from entry")]
    RestHostMissingFromEntry,

    // gRPC-related errors
    #[error("gRPC registration failed for gear '{gear}'")]
    GrpcRegister {
        gear: String,
        #[source]
        source: anyhow::Error,
    },
    #[error(
        "gRPC phase requires a hub: gears with capability 'grpc' found, but no gear with capability 'grpc_hub'"
    )]
    GrpcRequiresHub,
    #[error("multiple 'grpc_hub' gears detected; exactly one is allowed")]
    MultipleGrpcHubs,

    // OoP spawn errors
    #[error("OoP spawn failed for gear '{gear}'")]
    OopSpawn {
        gear: String,
        #[source]
        source: anyhow::Error,
    },

    // Cancellation error
    #[error("operation cancelled by termination signal")]
    Cancelled,

    /// A gear's context construction + `init()` did not finish within the
    /// configured init deadline (the async path; a synchronous block that wedges
    /// a runtime worker is caught by the force-exit watchdog instead).
    #[error("initialization timed out for gear '{gear}' after {timeout:?}")]
    InitTimeout {
        gear: &'static str,
        timeout: std::time::Duration,
    },

    // Build/topo-sort errors
    #[error("unknown gear '{0}'")]
    UnknownGear(String),
    /// No longer returned: since the ADR-0004 amendment of 2026-12-13 an
    /// ordering target that is not in the process adds no edge. Kept so
    /// exhaustive matches outside this crate keep compiling.
    #[error("gear '{gear}' depends on unknown '{depends_on}'")]
    UnknownDependency { gear: String, depends_on: String },
    #[error(
        "system gear '{gear}' depends on application gear '{depends_on}'; \
         the system group starts before the application group is prepared"
    )]
    SystemDependsOnApplication { gear: String, depends_on: String },
    /// The ordering edges (`#[toolkit::consumes]`, `after`, `deps`, and the
    /// implicit `service-discovery` edge) between the gears of this process
    /// form a cycle. `path` lists it with its first gear repeated at the end;
    /// each gear must start before the next one. `arcs[i]` names the sources of
    /// the arc from `path[i]` to `path[i + 1]` (`consumes`, `after/deps`,
    /// `service-discovery first`, joined with `+`).
    #[error(
        "cyclic dependency detected: {} (each gear must start before the next)",
        render_cycle(path, arcs)
    )]
    CycleDetected {
        path: Vec<&'static str>,
        arcs: Vec<String>,
    },
    #[error("missing deps for '{0}'")]
    MissingDeps(String),
    #[error("core not found for '{0}'")]
    CoreNotFound(String),
    #[error("invalid registry configuration:\n{errors:#?}")]
    InvalidRegistryConfiguration { errors: Vec<String> },
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use std::sync::Arc;

    // Use the real contracts/context APIs from the crate to avoid type mismatches.
    use crate::context::GearCtx;
    use crate::contracts;

    /* --------------------------- Test helpers ------------------------- */
    #[derive(Default)]
    struct DummyCore;
    #[async_trait::async_trait]
    impl contracts::Gear for DummyCore {
        async fn init(&self, _ctx: &GearCtx) -> anyhow::Result<()> {
            Ok(())
        }
    }

    /* ------------------------------- Tests ---------------------------- */

    #[test]
    fn topo_sort_happy_path() {
        let mut b = RegistryBuilder::default();
        // cores
        b.register_core_with_meta("core_a", &[], Arc::new(DummyCore));
        b.register_core_with_meta("core_b", &["core_a"], Arc::new(DummyCore));

        let reg = b.build_topo_sorted().unwrap();
        let order: Vec<_> = reg.gears().iter().map(|m| m.name).collect();
        assert_eq!(order, vec!["core_a", "core_b"]);
    }

    #[test]
    fn deps_on_an_absent_gear_is_soft() {
        // `deps` means `after` during the migration: a target that is not in
        // the process adds no edge and is not an error.
        let mut b = RegistryBuilder::default();
        b.register_core_with_meta("core_a", &["missing_dep"], Arc::new(DummyCore));

        let reg = b.build_topo_sorted().unwrap();

        assert_eq!(names(&reg), vec!["core_a"]);
        assert!(
            reg.gears()[0].deps().is_empty(),
            "an absent gear is not an ordering edge"
        );
    }

    fn names(reg: &GearRegistry) -> Vec<&'static str> {
        reg.gears().iter().map(|e| e.name).collect()
    }

    fn system_core(b: &mut RegistryBuilder, name: &'static str, after: &'static [&'static str]) {
        b.register_core_with_meta(name, after, Arc::new(DummyCore));
        b.register_system_with_meta(name, Arc::new(DummySystem));
    }

    #[test]
    fn consumes_orders_the_provider_first() {
        let mut b = RegistryBuilder::default();
        // Names sort the consumer first, so only the edge can put it second.
        b.register_core_with_meta("a-consumer", &[], Arc::new(DummyCore));
        b.register_core_with_meta("z-provider", &[], Arc::new(DummyCore));
        b.register_consumes("a-consumer", "z-provider");

        let reg = b.build_topo_sorted().unwrap();

        assert_eq!(names(&reg), vec!["z-provider", "a-consumer"]);
        assert_eq!(reg.gears()[1].deps(), &["z-provider"]);
    }

    #[test]
    fn consumes_of_an_absent_provider_adds_no_edge() {
        let mut b = RegistryBuilder::default();
        b.register_core_with_meta("b-consumer", &[], Arc::new(DummyCore));
        b.register_core_with_meta("a-other", &[], Arc::new(DummyCore));
        b.register_consumes("b-consumer", "remote-provider");
        // An owner that is not a gear (an SDK-level registration) adds nothing.
        b.register_consumes("some-sdk", "a-other");

        let reg = b.build_topo_sorted().unwrap();

        assert_eq!(names(&reg), vec!["a-other", "b-consumer"]);
    }

    #[test]
    fn consumes_of_its_own_contract_adds_no_edge() {
        let mut b = RegistryBuilder::default();
        b.register_core_with_meta("loop", &[], Arc::new(DummyCore));
        b.register_consumes("loop", "loop");

        assert_eq!(names(&b.build_topo_sorted().unwrap()), vec!["loop"]);
    }

    #[test]
    fn repeated_consumes_pairs_count_once() {
        // A gear consuming two contracts of one provider registers the pair twice.
        let mut b = RegistryBuilder::default();
        b.register_core_with_meta("a-consumer", &["z-provider"], Arc::new(DummyCore));
        b.register_core_with_meta("z-provider", &[], Arc::new(DummyCore));
        b.register_consumes("a-consumer", "z-provider");
        b.register_consumes("a-consumer", "z-provider");

        let reg = b.build_topo_sorted().unwrap();

        assert_eq!(names(&reg), vec!["z-provider", "a-consumer"]);
        assert_eq!(reg.gears()[1].deps(), &["z-provider"]);
    }

    #[test]
    fn after_orders_and_tolerates_an_absent_gear() {
        let mut b = RegistryBuilder::default();
        b.register_core_with_meta("a-late", &["z-early", "not-linked"], Arc::new(DummyCore));
        b.register_core_with_meta("z-early", &[], Arc::new(DummyCore));

        let reg = b.build_topo_sorted().unwrap();

        assert_eq!(names(&reg), vec!["z-early", "a-late"]);
    }

    #[test]
    fn a_consumes_cycle_names_its_gears() {
        let mut b = RegistryBuilder::default();
        b.register_core_with_meta("a", &[], Arc::new(DummyCore));
        b.register_core_with_meta("b", &[], Arc::new(DummyCore));
        b.register_core_with_meta("c", &[], Arc::new(DummyCore));
        b.register_consumes("a", "b");
        b.register_consumes("b", "a");

        let err = b.build_topo_sorted().unwrap_err();

        let RegistryError::CycleDetected { path, arcs } = &err else {
            panic!("expected CycleDetected, got: {err:?}");
        };
        assert_eq!(path, &vec!["a", "b", "a"]);
        assert_eq!(arcs, &vec!["consumes", "consumes"]);
        assert!(
            err.to_string()
                .contains("a -[consumes]-> b -[consumes]-> a"),
            "{err}"
        );
    }

    #[test]
    fn a_mixed_consumes_and_after_cycle_names_its_gears() {
        // a consumes b, b starts after c, c starts after a.
        let mut b = RegistryBuilder::default();
        b.register_core_with_meta("a", &[], Arc::new(DummyCore));
        b.register_core_with_meta("b", &["c"], Arc::new(DummyCore));
        b.register_core_with_meta("c", &["a"], Arc::new(DummyCore));
        b.register_core_with_meta("d", &[], Arc::new(DummyCore));
        b.register_consumes("a", "b");

        let err = b.build_topo_sorted().unwrap_err();

        let RegistryError::CycleDetected { path, arcs } = &err else {
            panic!("expected CycleDetected, got: {err:?}");
        };
        // Arcs run from the gear that starts first: a -> c (c after a),
        // c -> b (b after c), b -> a (a consumes b).
        assert_eq!(path, &vec!["a", "c", "b", "a"]);
        assert_eq!(arcs, &vec!["after/deps", "after/deps", "consumes"]);
    }

    #[test]
    fn a_system_gear_cannot_consume_an_application_gear() {
        let mut b = RegistryBuilder::default();
        system_core(&mut b, "sys", &[]);
        b.register_core_with_meta("app", &[], Arc::new(DummyCore));
        b.register_consumes("sys", "app");

        let err = b.build_topo_sorted().unwrap_err();

        assert!(
            matches!(
                &err,
                RegistryError::SystemDependsOnApplication { gear, depends_on }
                    if gear == "sys" && depends_on == "app"
            ),
            "{err}"
        );
    }

    #[test]
    fn a_system_gear_cannot_start_after_an_application_gear() {
        let mut b = RegistryBuilder::default();
        system_core(&mut b, "sys", &["app"]);
        b.register_core_with_meta("app", &[], Arc::new(DummyCore));

        let err = b.build_topo_sorted().unwrap_err();

        assert!(
            matches!(&err, RegistryError::SystemDependsOnApplication { .. }),
            "{err}"
        );
    }

    #[test]
    fn edges_into_the_system_group_and_to_absent_gears_are_fine() {
        let mut b = RegistryBuilder::default();
        system_core(&mut b, "hub", &[]);
        system_core(&mut b, "sys", &["hub", "absent-app"]);
        b.register_core_with_meta("app", &["sys"], Arc::new(DummyCore));
        b.register_consumes("app", "hub");
        b.register_consumes("sys", "absent-app");

        let reg = b.build_topo_sorted().unwrap();

        assert_eq!(names(&reg), vec!["hub", "sys", "app"]);
    }

    #[test]
    fn service_discovery_starts_first_in_the_system_group() {
        let mut b = RegistryBuilder::default();
        system_core(&mut b, SERVICE_DISCOVERY_GEAR, &[]);
        system_core(&mut b, "a-sys-consumer", &[]);
        system_core(&mut b, "b-sys-plain", &[]);
        b.register_core_with_meta("a-app-consumer", &[], Arc::new(DummyCore));
        b.register_consumes("a-sys-consumer", "remote-provider");
        b.register_consumes("a-app-consumer", "remote-provider");
        // service-discovery consuming a remote contract adds no self-edge.
        b.register_consumes(SERVICE_DISCOVERY_GEAR, "remote-provider");

        let reg = b.build_topo_sorted().unwrap();

        assert_eq!(
            names(&reg),
            vec![
                SERVICE_DISCOVERY_GEAR,
                "a-sys-consumer",
                "b-sys-plain",
                "a-app-consumer"
            ]
        );
        let entry = |n: &str| reg.gears().iter().find(|e| e.name == n).unwrap();
        assert_eq!(entry("a-sys-consumer").deps(), &[SERVICE_DISCOVERY_GEAR]);
        assert_eq!(entry("b-sys-plain").deps(), &[SERVICE_DISCOVERY_GEAR]);
        assert!(entry(SERVICE_DISCOVERY_GEAR).deps().is_empty());
        assert!(
            entry("a-app-consumer").deps().is_empty(),
            "an application gear is after the system group already"
        );
    }

    #[test]
    fn an_application_gear_named_service_discovery_adds_no_implicit_edge() {
        let mut b = RegistryBuilder::default();
        b.register_core_with_meta(SERVICE_DISCOVERY_GEAR, &[], Arc::new(DummyCore));
        system_core(&mut b, "a-sys", &[]);

        let reg = b.build_topo_sorted().unwrap();

        assert_eq!(names(&reg), vec!["a-sys", SERVICE_DISCOVERY_GEAR]);
        assert!(reg.gears().iter().all(|e| e.deps().is_empty()));
    }

    #[test]
    fn service_discovery_after_a_system_gear_is_a_cycle() {
        let mut b = RegistryBuilder::default();
        system_core(&mut b, SERVICE_DISCOVERY_GEAR, &["x"]);
        system_core(&mut b, "x", &[]);

        let err = b.build_topo_sorted().unwrap_err();

        let RegistryError::CycleDetected { path, arcs } = &err else {
            panic!("expected CycleDetected, got: {err:?}");
        };
        assert_eq!(
            path,
            &vec![SERVICE_DISCOVERY_GEAR, "x", SERVICE_DISCOVERY_GEAR]
        );
        assert_eq!(arcs, &vec!["service-discovery first", "after/deps"]);
    }

    #[test]
    fn ties_are_broken_by_name_within_each_group() {
        // `a-app` waits for a system gear; the system group starts first, so
        // the edge is satisfied and `a-app` still precedes `b-app` by name.
        let mut b = RegistryBuilder::default();
        system_core(&mut b, "z-sys", &[]);
        b.register_core_with_meta("a-app", &["z-sys"], Arc::new(DummyCore));
        b.register_core_with_meta("b-app", &[], Arc::new(DummyCore));

        let reg = b.build_topo_sorted().unwrap();

        let app: Vec<&str> = reg
            .gears()
            .iter()
            .filter(|e| !e.is_system())
            .map(|e| e.name)
            .collect();
        assert_eq!(app, vec!["a-app", "b-app"]);
        assert_eq!(names(&reg), vec!["z-sys", "a-app", "b-app"]);
    }

    #[test]
    fn deps_reports_every_ordering_edge_in_name_order() {
        let mut b = RegistryBuilder::default();
        b.register_core_with_meta("gear", &["z-after", "absent"], Arc::new(DummyCore));
        b.register_core_with_meta("z-after", &[], Arc::new(DummyCore));
        b.register_core_with_meta("m-provider", &[], Arc::new(DummyCore));
        b.register_consumes("gear", "m-provider");
        b.register_consumes("gear", "remote");

        let reg = b.build_topo_sorted().unwrap();
        let gear = reg.gears().iter().find(|e| e.name == "gear").unwrap();

        assert_eq!(gear.deps(), &["m-provider", "z-after"]);
    }

    #[test]
    fn the_order_is_the_same_on_every_build() {
        // Independent gears registered in different orders, plus a few edges:
        // every build yields one order, ties broken by name.
        const GEARS: [&str; 24] = [
            "g00", "g01", "g02", "g03", "g04", "g05", "g06", "g07", "g08", "g09", "g10", "g11",
            "g12", "g13", "g14", "g15", "g16", "g17", "g18", "g19", "g20", "g21", "g22", "g23",
        ];
        let build = |rotate: usize| {
            let mut b = RegistryBuilder::default();
            let mut gears = GEARS.to_vec();
            gears.rotate_left(rotate);
            for name in gears {
                let after: &'static [&'static str] = if name == "g03" { &["g20"] } else { &[] };
                b.register_core_with_meta(name, after, Arc::new(DummyCore));
            }
            b.register_consumes("g01", "g15");
            names(&b.build_topo_sorted().unwrap())
        };

        let first = build(0);
        for rotate in 1..GEARS.len() {
            assert_eq!(build(rotate), first, "rotation {rotate}");
        }

        let mut expected: Vec<&str> = GEARS
            .iter()
            .copied()
            .filter(|n| !["g01", "g03"].contains(n))
            .collect();
        // g01 becomes ready once g15 starts, g03 once g20 starts; each then
        // sorts before every remaining name.
        let at = |v: &Vec<&str>, n: &str| v.iter().position(|x| *x == n).unwrap();
        expected.insert(at(&expected, "g15") + 1, "g01");
        expected.insert(at(&expected, "g20") + 1, "g03");
        assert_eq!(first, expected);
    }

    #[test]
    fn cyclic_dependency_detected() {
        let mut b = RegistryBuilder::default();
        b.register_core_with_meta("a", &["b"], Arc::new(DummyCore));
        b.register_core_with_meta("b", &["a"], Arc::new(DummyCore));

        let err = b.build_topo_sorted().unwrap_err();
        match err {
            RegistryError::CycleDetected { path, .. } => {
                // Should contain both gears in the cycle
                assert!(path.contains(&"a"));
                assert!(path.contains(&"b"));
                assert!(path.len() >= 3); // At least a -> b -> a
            }
            other => panic!("expected CycleDetected, got: {other:?}"),
        }
    }

    #[test]
    fn complex_cycle_detection_with_path() {
        let mut b = RegistryBuilder::default();
        // Create a more complex cycle: a -> b -> c -> a
        b.register_core_with_meta("a", &["b"], Arc::new(DummyCore));
        b.register_core_with_meta("b", &["c"], Arc::new(DummyCore));
        b.register_core_with_meta("c", &["a"], Arc::new(DummyCore));
        // Add an unrelated gear to ensure we only detect the actual cycle
        b.register_core_with_meta("d", &[], Arc::new(DummyCore));

        let err = b.build_topo_sorted().unwrap_err();
        let error_msg = err.to_string();
        match err {
            RegistryError::CycleDetected { path, .. } => {
                // Should contain all gears in the cycle
                assert!(path.contains(&"a"));
                assert!(path.contains(&"b"));
                assert!(path.contains(&"c"));
                assert!(!path.contains(&"d")); // Should not include unrelated gear
                assert!(path.len() >= 4); // At least a -> b -> c -> a

                // Verify the error message is helpful
                assert!(error_msg.contains("cyclic dependency detected"));
                assert!(error_msg.contains("->"));
            }
            other => panic!("expected CycleDetected, got: {other:?}"),
        }
    }

    #[test]
    fn duplicate_core_reported_in_configuration_errors() {
        let mut b = RegistryBuilder::default();
        b.register_core_with_meta("a", &[], Arc::new(DummyCore));
        // duplicate
        b.register_core_with_meta("a", &[], Arc::new(DummyCore));

        let err = b.build_topo_sorted().unwrap_err();
        match err {
            RegistryError::InvalidRegistryConfiguration { errors } => {
                assert!(
                    errors.iter().any(|e| e.contains("already registered")),
                    "expected duplicate registration error, got {errors:?}"
                );
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn rest_capability_without_core_fails() {
        let mut b = RegistryBuilder::default();
        b.register_core_with_meta("core_a", &[], Arc::new(DummyCore));
        // Register a rest capability for a gear that doesn't exist
        b.register_rest_with_meta("unknown_gear", Arc::new(DummyRest));

        let err = b.build_topo_sorted().unwrap_err();
        match err {
            RegistryError::UnknownGear(name) => {
                assert_eq!(name, "unknown_gear");
            }
            other => panic!("expected UnknownGear, got: {other:?}"),
        }
    }

    #[test]
    #[cfg(feature = "db")]
    fn db_capability_without_core_fails() {
        let mut b = RegistryBuilder::default();
        b.register_core_with_meta("core_a", &[], Arc::new(DummyCore));
        // Register a db capability for a gear that doesn't exist
        b.register_db_with_meta("unknown_gear", Arc::new(DummyDb));

        let err = b.build_topo_sorted().unwrap_err();
        match err {
            RegistryError::UnknownGear(name) => {
                assert_eq!(name, "unknown_gear");
            }
            other => panic!("expected UnknownGear, got: {other:?}"),
        }
    }

    #[test]
    fn stateful_capability_without_core_fails() {
        let mut b = RegistryBuilder::default();
        b.register_core_with_meta("core_a", &[], Arc::new(DummyCore));
        // Register a stateful capability for a gear that doesn't exist
        b.register_stateful_with_meta("unknown_gear", Arc::new(DummyStateful));

        let err = b.build_topo_sorted().unwrap_err();
        match err {
            RegistryError::UnknownGear(name) => {
                assert_eq!(name, "unknown_gear");
            }
            other => panic!("expected UnknownGear, got: {other:?}"),
        }
    }

    #[test]
    #[cfg(feature = "db")]
    fn capability_query_works() {
        let mut b = RegistryBuilder::default();
        let gear = Arc::new(DummyCore);
        b.register_core_with_meta("test", &[], gear);
        b.register_db_with_meta("test", Arc::new(DummyDb));
        b.register_rest_with_meta("test", Arc::new(DummyRest));

        let reg = b.build_topo_sorted().unwrap();
        let entry = &reg.gears()[0];

        assert!(entry.caps.has::<DatabaseCap>());
        assert!(entry.caps.has::<RestApiCap>());
        assert!(!entry.caps.has::<SystemCap>());

        assert!(entry.caps.query::<DatabaseCap>().is_some());
        assert!(entry.caps.query::<RestApiCap>().is_some());
        assert!(entry.caps.query::<SystemCap>().is_none());
    }

    #[test]
    fn rest_host_capability_without_core_fails() {
        let mut b = RegistryBuilder::default();
        b.register_core_with_meta("core_a", &[], Arc::new(DummyCore));
        // Set rest_host to a gear that doesn't exist
        b.register_rest_host_with_meta("unknown_host", Arc::new(DummyRestHost));

        let err = b.build_topo_sorted().unwrap_err();
        match err {
            RegistryError::UnknownGear(name) => {
                assert_eq!(name, "unknown_host");
            }
            other => panic!("expected UnknownGear, got: {other:?}"),
        }
    }

    #[test]
    fn gear_entry_getters_work() {
        let mut b = RegistryBuilder::default();
        b.register_core_with_meta("alpha", &[], Arc::new(DummyCore));
        b.register_core_with_meta("beta", &["alpha"], Arc::new(DummyCore));
        b.register_rest_with_meta("beta", Arc::new(DummyRest));

        let reg = b.build_topo_sorted().unwrap();
        let beta = reg.gears().iter().find(|e| e.name() == "beta").unwrap();

        assert_eq!(beta.name(), "beta");
        assert_eq!(beta.deps(), &["alpha"]);
        assert!(beta.caps().has::<RestApiCap>());
    }

    #[test]
    fn test_gear_registry_builds() {
        let registry = GearRegistry::discover_and_build();
        assert!(registry.is_ok(), "Registry should build successfully");
    }

    /* Test helper implementations */
    #[derive(Default, Clone)]
    struct DummyRest;
    impl contracts::RestApiCapability for DummyRest {
        fn register_rest(
            &self,
            _ctx: &crate::context::GearCtx,
            _router: axum::Router,
            _openapi: &dyn crate::api::OpenApiRegistry,
        ) -> anyhow::Result<axum::Router> {
            Ok(axum::Router::new())
        }
    }

    #[cfg(feature = "db")]
    #[derive(Default)]
    struct DummyDb;
    #[cfg(feature = "db")]
    impl contracts::DatabaseCapability for DummyDb {
        fn migrations(&self) -> Vec<Box<dyn sea_orm_migration::MigrationTrait>> {
            vec![]
        }
    }

    #[derive(Default)]
    struct DummyStateful;
    #[async_trait::async_trait]
    impl contracts::RunnableCapability for DummyStateful {
        async fn start(&self, _cancel: tokio_util::sync::CancellationToken) -> anyhow::Result<()> {
            Ok(())
        }
        async fn stop(&self, _cancel: tokio_util::sync::CancellationToken) -> anyhow::Result<()> {
            Ok(())
        }
    }

    struct DummySystem;
    #[async_trait::async_trait]
    impl contracts::SystemCapability for DummySystem {}

    #[derive(Default)]
    struct DummyRestHost;
    impl contracts::ApiGatewayCapability for DummyRestHost {
        fn rest_prepare(
            &self,
            _ctx: &crate::context::GearCtx,
            router: axum::Router,
            _hc_registry: std::sync::Arc<crate::healthcheck::RestHealthcheckRegistry>,
        ) -> anyhow::Result<axum::Router> {
            Ok(router)
        }
        fn rest_finalize(
            &self,
            _ctx: &crate::context::GearCtx,
            router: axum::Router,
            _hc_registry: std::sync::Arc<crate::healthcheck::RestHealthcheckRegistry>,
        ) -> anyhow::Result<axum::Router> {
            Ok(router)
        }
        fn as_registry(&self) -> &dyn crate::contracts::OpenApiRegistry {
            panic!("DummyRestHost::as_registry should not be called in tests")
        }
    }
}
