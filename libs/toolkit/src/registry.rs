// toolkit/src/registry/mod.rs
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use thiserror::Error;

use crate::config::{ConfigProvider, gear_enabled};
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

    /// Make `rest` the only REST capability of the set.
    fn replace_rest(&mut self, rest: Arc<dyn contracts::RestApiCapability>) {
        self.caps
            .retain(|cap| !matches!(cap, Capability::RestApi(_)));
        self.caps.push(Capability::RestApi(rest));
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
    /// Names of gears this gear depends on.
    pub(crate) deps: &'static [&'static str],
    /// Core gear implementation.
    pub(crate) core: Arc<dyn contracts::Gear>,
    /// Capabilities declared by this gear.
    pub(crate) caps: CapabilitySet,
    /// The REST capability in `caps`, when it serves exposed contracts.
    pub(crate) exposed: Option<Arc<crate::exposed_rest::ExposedRoutes>>,
}

impl GearEntry {
    /// Returns the gear name.
    #[must_use]
    pub fn name(&self) -> &'static str {
        self.name
    }

    /// Returns the gear dependency names.
    #[must_use]
    pub fn deps(&self) -> &'static [&'static str] {
        self.deps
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

    /// `TypeId` of the gear struct behind `core`. Tells the declared provider
    /// from another gear type registered under its name.
    #[must_use]
    pub(crate) fn gear_type_id(&self) -> std::any::TypeId {
        // Upcast first: `type_id` on the `Arc` would name the `Arc`.
        let gear: &dyn std::any::Any = self.core.as_ref();
        gear.type_id()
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

    /// Discover via inventory, have registrators fill the builder, then build & topo-sort.
    ///
    /// Every linked gear is included and validated, whatever `gears.<name>.enabled` says.
    /// A host uses [`Self::discover_and_build_enabled`].
    ///
    /// # Errors
    /// Returns `RegistryError` if gear discovery or dependency resolution fails.
    pub fn discover_and_build() -> Result<Self, RegistryError> {
        Self::discover().build_topo_sorted()
    }

    /// [`Self::discover_and_build`] over the linked gears `config` enables; see
    /// [`RegistryBuilder::build_enabled`].
    ///
    /// # Errors
    /// As [`RegistryBuilder::build_enabled`].
    pub fn discover_and_build_enabled(config: &dyn ConfigProvider) -> Result<Self, RegistryError> {
        Self::discover().build_enabled(config)
    }

    fn discover() -> RegistryBuilder {
        let mut b = RegistryBuilder::default();
        for r in ::inventory::iter::<Registrator> {
            r.0(&mut b);
        }
        b
    }

    /// Drop the gears `config` disables from an already built registry. No-op for one built
    /// with [`RegistryBuilder::build_enabled`] over the same configuration.
    ///
    /// The gears are dropped even when a remaining one needs them; the caller must then not
    /// run the registry.
    ///
    /// # Errors
    /// The message for [`RegistryError::InvalidRegistryConfiguration`] if a switch is not a
    /// boolean or a remaining gear lists a dropped one in its `deps`. A message, so that the
    /// host can keep it and refuse the same selection on every call.
    pub(crate) fn retain_enabled(&mut self, config: &dyn ConfigProvider) -> Result<(), String> {
        let disabled = disabled_gears(self.gears.iter().map(|e| e.name), config)?;
        if disabled.is_empty() {
            return Ok(());
        }
        self.gears.retain(|e| !disabled.contains(&e.name));
        self.grpc_hub
            .take_if(|hub| disabled.contains(&hub.as_str()));
        self.grpc_services
            .retain(|(gear, _)| !disabled.contains(&gear.as_str()));
        check_disabled_deps(self.gears.iter().map(|e| (e.name, e.deps)), &disabled)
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

/// The gears among `names` that `config` disables, sorted.
fn disabled_gears(
    names: impl Iterator<Item = &'static str>,
    config: &dyn ConfigProvider,
) -> Result<Vec<&'static str>, String> {
    let mut names: Vec<_> = names.collect();
    names.sort_unstable();
    let mut disabled = Vec::new();
    for name in names {
        if !gear_enabled(config, name).map_err(|error| error.to_string())? {
            disabled.push(name);
        }
    }
    if !disabled.is_empty() {
        tracing::info!(gears = ?disabled, "Gears disabled by configuration");
    }
    Ok(disabled)
}

/// Refuse an enabled gear (`deps` lists the enabled ones) that needs a disabled one.
fn check_disabled_deps(
    deps: impl Iterator<Item = (&'static str, &'static [&'static str])>,
    disabled: &[&'static str],
) -> Result<(), String> {
    let broken = deps
        .flat_map(|(gear, deps)| deps.iter().map(move |dep| (gear, *dep)))
        .filter(|(_, dep)| disabled.contains(dep))
        // The same edge on every start: the builder's maps have no stable order.
        .min();
    match broken {
        None => Ok(()),
        Some((gear, depends_on)) => Err(format!(
            "gear '{gear}' requires gear '{depends_on}', which is disabled \
             (gears.{depends_on}.enabled: false); enable '{depends_on}' or disable '{gear}'"
        )),
    }
}

/// Type alias for gRPC hub gear configuration.
type GrpcHubEntry = (&'static str, Arc<dyn contracts::GrpcHubCapability>);

/// Internal builder that macro registrators will feed.
/// Keys are gear **names**; uniqueness enforced at build time.
#[derive(Default)]
pub struct RegistryBuilder {
    core: HashMap<&'static str, Arc<dyn contracts::Gear>>,
    deps: HashMap<&'static str, &'static [&'static str]>,
    capabilities: HashMap<&'static str, Vec<Capability>>,
    // At most one of each once built. Every candidate is kept until then, so that
    // alternatives can be linked together and selected by configuration.
    rest_hosts: Vec<RestHostEntry>,
    grpc_hubs: Vec<GrpcHubEntry>,
    errors: Vec<String>,
}

/// Type alias for dependency graph: (names, adjacency list, index map)
type DependencyGraph = (
    Vec<&'static str>,
    Vec<Vec<usize>>,
    HashMap<&'static str, usize>,
);

impl RegistryBuilder {
    pub fn register_core_with_meta(
        &mut self,
        name: &'static str,
        deps: &'static [&'static str],
        m: Arc<dyn contracts::Gear>,
    ) {
        if self.core.contains_key(name) {
            self.errors
                .push(format!("Gear '{name}' is already registered"));
            return;
        }
        self.core.insert(name, m);
        self.deps.insert(name, deps);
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
        self.rest_hosts.push((name, m));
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
        self.grpc_hubs.push((name, m));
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
        if let Some((host_name, _)) = self.rest_hosts.first()
            && !self.core.contains_key(host_name)
        {
            return Err(RegistryError::UnknownGear((*host_name).to_owned()));
        }

        // Check for configuration errors
        let mut errors = self.errors.clone();
        if let [(existing, _), rest @ ..] = self.rest_hosts.as_slice() {
            errors.extend(rest.iter().map(|(name, _)| format!(
                "Multiple REST host gears detected: '{existing}' and '{name}'. Only one REST host is allowed."
            )));
        }
        if let [(existing, _), rest @ ..] = self.grpc_hubs.as_slice() {
            errors.extend(rest.iter().map(|(name, _)| format!(
                "Multiple gRPC hub gears detected: '{existing}' and '{name}'. Only one gRPC hub is allowed."
            )));
        }
        if !errors.is_empty() {
            return Err(RegistryError::InvalidRegistryConfiguration { errors });
        }

        // Validate all capability gear names reference known core gears
        for name in self.capabilities.keys() {
            if !self.core.contains_key(name) {
                return Err(RegistryError::UnknownGear((*name).to_owned()));
            }
        }

        // Validate grpc_hub
        if let Some((name, _)) = self.grpc_hubs.first()
            && !self.core.contains_key(name)
        {
            return Err(RegistryError::UnknownGear((*name).to_owned()));
        }

        Ok(())
    }

    /// A system gear runs before the application group is prepared, so it
    /// cannot depend on an application gear.
    fn validate_system_deps(&self) -> Result<(), RegistryError> {
        let is_system = |name: &str| {
            self.capabilities
                .get(name)
                .is_some_and(|caps| caps.iter().any(|cap| matches!(cap, Capability::System(_))))
        };
        let mut names: Vec<_> = self.deps.keys().copied().collect();
        names.sort_unstable();
        for gear in names {
            if !is_system(gear) {
                continue;
            }
            for dep in self.deps[gear] {
                if self.core.contains_key(dep) && !is_system(dep) {
                    return Err(RegistryError::SystemDependsOnApplication {
                        gear: gear.to_owned(),
                        depends_on: (*dep).to_owned(),
                    });
                }
            }
        }
        Ok(())
    }

    /// Build dependency graph and return gear names, adjacency list, and index mapping.
    fn build_dependency_graph(&self) -> Result<DependencyGraph, RegistryError> {
        let names: Vec<&'static str> = self.core.keys().copied().collect();
        let mut idx: HashMap<&'static str, usize> = HashMap::new();
        for (i, &n) in names.iter().enumerate() {
            idx.insert(n, i);
        }

        let mut adj = vec![Vec::<usize>::new(); names.len()];

        for (&n, &deps) in &self.deps {
            let u = *idx
                .get(n)
                .ok_or_else(|| RegistryError::UnknownGear(n.to_owned()))?;
            for &d in deps {
                let v = *idx.get(d).ok_or_else(|| RegistryError::UnknownDependency {
                    gear: n.to_owned(),
                    depends_on: d.to_owned(),
                })?;
                // edge d -> n (dep before gear)
                adj[v].push(u);
            }
        }

        Ok((names, adj, idx))
    }

    /// Assemble final gear entries in topological order.
    fn assemble_entries(
        &self,
        order: &[usize],
        names: &[&'static str],
    ) -> Result<Vec<GearEntry>, RegistryError> {
        let mut entries = Vec::with_capacity(order.len());
        for &i in order {
            let name = names[i];
            let deps = *self
                .deps
                .get(name)
                .ok_or_else(|| RegistryError::MissingDeps(name.to_owned()))?;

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
            if let Some((host_name, gear)) = self.rest_hosts.first()
                && *host_name == name
            {
                caps.push(Capability::ApiGateway(gear.clone()));
            }

            // Add grpc_hub if this gear is the hub
            if let Some((hub_name, gear)) = self.grpc_hubs.first()
                && *hub_name == name
            {
                caps.push(Capability::GrpcHub(gear.clone()));
            }

            let mut entry = GearEntry {
                name,
                deps,
                core,
                caps,
                exposed: None,
            };
            // Contracts with `expose = [rest]` join the gear's own REST
            // capability, or give it one.
            if let Some(routes) = crate::exposed_rest::ExposedRoutes::of_gear(
                entry.gear_type_id(),
                entry.caps.query::<RestApiCap>(),
            ) {
                let routes = Arc::new(routes);
                entry.caps.replace_rest(routes.clone());
                entry.exposed = Some(routes);
            }
            entries.push(entry);
        }
        Ok(entries)
    }

    /// [`Self::build_topo_sorted`] over the registered gears `config` enables
    /// (`gears.<name>.enabled`, `true` when absent).
    ///
    /// A disabled gear is removed with its capabilities and `deps` before any validation,
    /// so what it needs may be missing and it cannot conflict with its alternative.
    ///
    /// # Errors
    /// [`RegistryError::InvalidRegistryConfiguration`] if a switch is not a boolean or an
    /// enabled gear lists a disabled one in its `deps`, and as [`Self::build_topo_sorted`]
    /// for the remaining gears.
    pub fn build_enabled(
        mut self,
        config: &dyn ConfigProvider,
    ) -> Result<GearRegistry, RegistryError> {
        let refused = |error| RegistryError::InvalidRegistryConfiguration {
            errors: vec![error],
        };
        let disabled = disabled_gears(self.core.keys().copied(), config).map_err(refused)?;
        self.core.retain(|name, _| !disabled.contains(name));
        self.deps.retain(|name, _| !disabled.contains(name));
        self.capabilities.retain(|name, _| !disabled.contains(name));
        self.rest_hosts.retain(|(name, _)| !disabled.contains(name));
        self.grpc_hubs.retain(|(name, _)| !disabled.contains(name));
        check_disabled_deps(
            self.deps.iter().map(|(name, deps)| (*name, *deps)),
            &disabled,
        )
        .map_err(refused)?;
        self.build_topo_sorted()
    }

    /// Finalize & topo-sort; verify deps & capability binding to known cores.
    ///
    /// Every registered gear is included; [`Self::build_enabled`] honors the configuration.
    ///
    /// # Errors
    /// Returns `RegistryError` if validation fails or a dependency cycle is detected.
    pub fn build_topo_sorted(self) -> Result<GearRegistry, RegistryError> {
        // 1) Validate all capabilities
        self.validate_capabilities()?;

        // 2) Build dependency graph
        let (names, adj, _idx) = self.build_dependency_graph()?;
        self.validate_system_deps()?;

        // 3) Cycle detection using DFS with path tracking
        if let Some(cycle_path) = Self::detect_cycle_with_path(&names, &adj) {
            return Err(RegistryError::CycleDetected { path: cycle_path });
        }

        // 4) Kahn's algorithm for topological sorting
        let mut indeg = vec![0usize; names.len()];
        for adj_list in &adj {
            for &target in adj_list {
                indeg[target] += 1;
            }
        }

        let mut q = VecDeque::new();
        for (i, &degree) in indeg.iter().enumerate() {
            if degree == 0 {
                q.push_back(i);
            }
        }

        let mut order = Vec::with_capacity(names.len());
        while let Some(u) = q.pop_front() {
            order.push(u);
            for &w in &adj[u] {
                indeg[w] -= 1;
                if indeg[w] == 0 {
                    q.push_back(w);
                }
            }
        }

        // 5) Assemble final entries
        let entries = self.assemble_entries(&order, &names)?;

        // Collect grpc_hub and grpc_services for the final registry
        let grpc_hub = self.grpc_hubs.first().map(|(name, _)| (*name).to_owned());

        // Collect grpc_services from capabilities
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
            "Gear dependency order resolved (topo)"
        );

        Ok(GearRegistry {
            gears: entries,
            grpc_hub,
            grpc_services,
        })
    }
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
    /// A GTS publication of the application group failed (refused, expired or
    /// its publisher panicked):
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
    #[error("gear '{gear}' depends on unknown '{depends_on}'")]
    UnknownDependency { gear: String, depends_on: String },
    #[error(
        "system gear '{gear}' depends on application gear '{depends_on}'; \
         the system group starts before the application group is prepared"
    )]
    SystemDependsOnApplication { gear: String, depends_on: String },
    #[error("cyclic dependency detected: {}", path.join(" -> "))]
    CycleDetected { path: Vec<&'static str> },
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
    fn gear_type_id_names_the_gear_struct() {
        struct OtherCore;
        #[async_trait::async_trait]
        impl contracts::Gear for OtherCore {
            async fn init(&self, _ctx: &GearCtx) -> anyhow::Result<()> {
                Ok(())
            }
        }

        let mut b = RegistryBuilder::default();
        b.register_core_with_meta("dummy", &[], Arc::new(DummyCore));
        b.register_core_with_meta("other", &[], Arc::new(OtherCore));
        let registry = b.build_topo_sorted().unwrap();
        let types: HashMap<_, _> = registry
            .gears()
            .iter()
            .map(|entry| (entry.name(), entry.gear_type_id()))
            .collect();

        assert_eq!(types["dummy"], std::any::TypeId::of::<DummyCore>());
        assert_eq!(types["other"], std::any::TypeId::of::<OtherCore>());
    }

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
    fn unknown_dependency_error() {
        let mut b = RegistryBuilder::default();
        b.register_core_with_meta("core_a", &["missing_dep"], Arc::new(DummyCore));

        let err = b.build_topo_sorted().unwrap_err();
        match err {
            RegistryError::UnknownDependency { gear, depends_on } => {
                assert_eq!(gear, "core_a");
                assert_eq!(depends_on, "missing_dep");
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn cyclic_dependency_detected() {
        let mut b = RegistryBuilder::default();
        b.register_core_with_meta("a", &["b"], Arc::new(DummyCore));
        b.register_core_with_meta("b", &["a"], Arc::new(DummyCore));

        let err = b.build_topo_sorted().unwrap_err();
        match err {
            RegistryError::CycleDetected { path } => {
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
        match err {
            RegistryError::CycleDetected { path } => {
                // Should contain all gears in the cycle
                assert!(path.contains(&"a"));
                assert!(path.contains(&"b"));
                assert!(path.contains(&"c"));
                assert!(!path.contains(&"d")); // Should not include unrelated gear
                assert!(path.len() >= 4); // At least a -> b -> c -> a

                // Verify the error message is helpful
                let error_msg = format!("{}", RegistryError::CycleDetected { path: path.clone() });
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

    /* ------------------- Selection by configuration ------------------- */

    /// The `gears` section.
    struct Gears(serde_json::Value);
    impl ConfigProvider for Gears {
        fn get_gear_config(&self, gear: &str) -> Option<&serde_json::Value> {
            self.0.get(gear)
        }
    }

    fn disabling(gears: &[&str]) -> Gears {
        Gears(
            gears
                .iter()
                .map(|gear| ((*gear).to_owned(), serde_json::json!({ "enabled": false })))
                .collect(),
        )
    }

    fn names(registry: &GearRegistry) -> Vec<&'static str> {
        registry.gears().iter().map(GearEntry::name).collect()
    }

    fn core(b: &mut RegistryBuilder, name: &'static str, deps: &'static [&'static str]) {
        b.register_core_with_meta(name, deps, Arc::new(DummyCore));
    }

    #[test]
    fn without_configuration_every_gear_is_enabled() {
        let mut b = RegistryBuilder::default();
        core(&mut b, "a", &[]);
        core(&mut b, "b", &["a"]);
        let registry = b.build_enabled(&disabling(&[])).unwrap();
        assert_eq!(names(&registry), ["a", "b"]);
    }

    /// The disabled gear leaves with its capabilities and its own `deps`: one that is not
    /// linked at all does not matter.
    #[test]
    fn a_disabled_gear_is_removed_before_validation() {
        let mut b = RegistryBuilder::default();
        core(&mut b, "kept", &[]);
        core(&mut b, "off", &["not_linked", "also_off"]);
        core(&mut b, "also_off", &["off"]);
        b.register_rest_with_meta("off", Arc::new(DummyRest));
        b.register_rest_host_with_meta("off", Arc::new(DummyRestHost));
        b.register_grpc_hub_with_meta("off", Arc::new(DummyGrpc));
        b.register_grpc_service_with_meta("off", Arc::new(DummyGrpc));

        let registry = b.build_enabled(&disabling(&["off", "also_off"])).unwrap();

        assert_eq!(names(&registry), ["kept"]);
        assert!(registry.grpc_hub.is_none() && registry.grpc_services.is_empty());
    }

    #[test]
    fn an_enabled_gear_needing_a_disabled_one_is_refused_naming_both() {
        let mut b = RegistryBuilder::default();
        core(&mut b, "base", &[]);
        core(&mut b, "consumer", &["base"]);
        core(&mut b, "another", &["base"]);

        let err = b.build_enabled(&disabling(&["base"])).unwrap_err();

        assert!(
            matches!(&err, RegistryError::InvalidRegistryConfiguration { .. }),
            "{err:?}"
        );
        // The same edge on every start.
        let message = err.to_string();
        assert!(
            message.contains("gear 'another' requires gear 'base'")
                && message.contains("gears.base.enabled: false"),
            "{message}"
        );
    }

    /// Alternatives can be linked together; one host and one hub must remain.
    #[test]
    fn alternative_hosts_are_selected_by_configuration() {
        let builder = || {
            let mut b = RegistryBuilder::default();
            for name in ["one", "two"] {
                core(&mut b, name, &[]);
                b.register_rest_host_with_meta(name, Arc::new(DummyRestHost));
                b.register_grpc_hub_with_meta(name, Arc::new(DummyGrpc));
            }
            b
        };

        let registry = builder().build_enabled(&disabling(&["one"])).unwrap();
        assert_eq!(names(&registry), ["two"]);
        assert_eq!(registry.grpc_hub.as_deref(), Some("two"));

        let err = builder().build_topo_sorted().unwrap_err().to_string();
        for conflict in ["REST host gears", "gRPC hub gears"] {
            assert!(
                err.contains(&format!("Multiple {conflict} detected: 'one' and 'two'")),
                "{err}"
            );
        }
    }

    #[test]
    fn a_switch_that_is_not_a_boolean_fails_the_build() {
        let mut b = RegistryBuilder::default();
        core(&mut b, "a", &[]);
        let config = Gears(serde_json::json!({ "a": { "enabled": "no" } }));
        let err = b.build_enabled(&config).unwrap_err();
        assert!(
            matches!(&err, RegistryError::InvalidRegistryConfiguration { errors }
                if errors[0].contains("gears.a.enabled must be true or false")),
            "{err:?}"
        );
    }

    #[test]
    fn a_built_registry_drops_the_disabled_gears() {
        let build = || {
            let mut b = RegistryBuilder::default();
            core(&mut b, "hub", &[]);
            core(&mut b, "off", &["hub"]);
            core(&mut b, "kept", &[]);
            b.register_grpc_hub_with_meta("hub", Arc::new(DummyGrpc));
            b.register_grpc_service_with_meta("off", Arc::new(DummyGrpc));
            b.build_topo_sorted().unwrap()
        };

        let mut registry = build();
        registry.retain_enabled(&disabling(&["off"])).unwrap();
        let mut left = names(&registry);
        left.sort_unstable();
        assert_eq!(left, ["hub", "kept"]);
        assert_eq!(registry.grpc_hub.as_deref(), Some("hub"));
        assert!(registry.grpc_services.is_empty());

        let mut registry = build();
        let err = registry.retain_enabled(&disabling(&["hub"])).unwrap_err();
        assert!(
            err.starts_with("gear 'off' requires gear 'hub', which is disabled"),
            "{err}"
        );
        assert!(registry.grpc_hub.is_none());
    }

    /* Test helper implementations */
    struct DummyGrpc;
    impl contracts::GrpcHubCapability for DummyGrpc {
        fn bound_endpoint(&self) -> Option<String> {
            None
        }
    }
    #[async_trait::async_trait]
    impl contracts::GrpcServiceCapability for DummyGrpc {
        async fn get_grpc_services(
            &self,
            _ctx: &GearCtx,
        ) -> anyhow::Result<Vec<contracts::RegisterGrpcServiceFn>> {
            Ok(Vec::new())
        }
    }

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
