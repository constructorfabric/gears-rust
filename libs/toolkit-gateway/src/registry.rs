//! In-memory reverse-proxy route table.
//!
//! Maps `OpenAPI` path templates to the gear [`Endpoint`] that serves them,
//! using a [`matchit`](matchit) router for path matching. The router is rebuilt
//! on every registration change; lookups take a read lock and never block each
//! other.

use std::collections::HashMap;

use parking_lot::RwLock;

use crate::types::{Endpoint, GearInstance, GearName};
use toolkit_security::CredentialHeader;

/// Per-route request deadline declared by the upstream gear, parsed from the
/// `x-toolkit-request-timeout` `OpenAPI` vendor extension. Mirrors
/// `toolkit::api::RouteTimeout`; toolkit-gateway does not depend on toolkit.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RouteTimeout {
    /// Inherit the edge's default request timeout.
    #[default]
    Inherit,
    /// No deadline: long-lived streaming routes (SSE, multipart streams).
    Disabled,
    /// A route-specific deadline replacing the edge default.
    Custom(std::time::Duration),
}

/// A single registered route: an HTTP method plus an `OpenAPI` path template
/// (e.g. `GET /calculator/v1/items/{id}`), and whether it requires
/// authentication at the edge.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RouteTemplate {
    /// HTTP method.
    pub method: http::Method,
    /// `OpenAPI` path template, using `{param}` placeholders.
    pub path: String,
    /// Whether the edge must enforce authentication for this route (derived
    /// from the operation's `OpenAPI` `security` requirement). An exposed route
    /// may still be anonymous (`authenticated == false`).
    pub authenticated: bool,
    /// Request deadline the upstream declared for this route. `Inherit` when
    /// the spec carries no `x-toolkit-request-timeout` extension.
    pub request_timeout: RouteTimeout,
    /// Header the edge also accepts the tenant credential from on this route. `None`
    /// is bearer-only.
    pub credential_header: Option<CredentialHeader>,
}

impl RouteTemplate {
    /// Creates a route template.
    #[must_use]
    pub fn new(method: http::Method, path: impl Into<String>, authenticated: bool) -> Self {
        Self {
            method,
            path: path.into(),
            authenticated,
            request_timeout: RouteTimeout::Inherit,
            credential_header: None,
        }
    }

    /// Accepts the tenant credential from `header` as well as from the bearer.
    #[must_use]
    pub fn with_credential_header(mut self, header: Option<CredentialHeader>) -> Self {
        self.credential_header = header;
        self
    }

    /// Overrides the inherited edge request timeout for this route.
    #[must_use]
    pub fn with_request_timeout(mut self, timeout: RouteTimeout) -> Self {
        self.request_timeout = timeout;
        self
    }
}

/// The upstream target a matched request should be forwarded to.
#[derive(Clone, Debug)]
pub struct RouteMatch {
    /// The gear that owns the matched route (for logging / metrics).
    pub gear: GearName,
    /// The upstream endpoint to forward the request to.
    pub endpoint: Endpoint,
}

/// One gear instance's registration: its endpoint and the templates it exposes.
struct GearEntry {
    endpoint: Endpoint,
    templates: Vec<RouteTemplate>,
}

/// A single instance's desired routes, used by [`ProxyRegistry::apply`] to
/// batch many registrations into one router rebuild.
pub struct InstanceRoutes {
    /// Stable gear name.
    pub gear: GearName,
    /// Opaque, unique instance identifier.
    pub instance_id: String,
    /// Upstream endpoint serving this instance's routes.
    pub endpoint: Endpoint,
    /// Public route templates this instance exposes at the edge.
    pub templates: Vec<RouteTemplate>,
}

/// The edge policy for one `(path, method)`: whether the edge enforces auth
/// and from which headers, and the request deadline the upstream declared. Kept as one
/// unit so they cannot drift apart — they are always derived from the same [`RouteTemplate`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct MethodPolicy {
    /// Whether the edge must enforce authentication for this method.
    authenticated: bool,
    /// Request deadline the upstream declared; `Inherit` when unspecified.
    request_timeout: RouteTimeout,
    /// Extra header the credential is accepted from.
    credential_header: Option<CredentialHeader>,
}

#[derive(Clone, Debug)]
struct Candidate {
    instance: GearInstance,
    endpoint: Endpoint,
    methods: HashMap<http::Method, MethodPolicy>,
}

impl Candidate {
    fn is_live(
        &self,
        directory: &HashMap<GearInstance, crate::DirectoryRoute>,
        now: std::time::Instant,
    ) -> bool {
        directory.get(&self.instance).is_some_and(|route| {
            route.endpoint == self.endpoint && route.valid_until.is_none_or(|cutoff| now < cutoff)
        })
    }
}

#[derive(Default)]
struct PathAggregate {
    methods: HashMap<http::Method, MethodPolicy>,
    candidates: Vec<Candidate>,
}

#[derive(Clone, Debug)]
struct RegisteredPath {
    gear: GearName,
    methods: HashMap<http::Method, MethodPolicy>,
    candidates: Vec<Candidate>,
}

/// One forwarding decision, pinned before auth and timeout middleware run.
#[derive(Clone)]
pub struct ProxySelection {
    path: String,
    method: http::Method,
    route: Option<(GearInstance, RouteMatch, MethodPolicy)>,
}

impl ProxySelection {
    /// The chosen instance's authentication requirement.
    #[must_use]
    pub fn requires_auth(&self) -> Option<bool> {
        self.route
            .as_ref()
            .map(|(_, _, policy)| policy.authenticated)
    }

    /// The chosen instance's request timeout.
    #[must_use]
    pub fn request_timeout(&self) -> Option<RouteTimeout> {
        self.route
            .as_ref()
            .map(|(_, _, policy)| policy.request_timeout)
    }

    /// The header the chosen instance also accepts the tenant credential from.
    #[must_use]
    pub fn credential_header(&self) -> Option<CredentialHeader> {
        self.route
            .as_ref()
            .and_then(|(_, _, policy)| policy.credential_header)
    }
}

/// Mutable state guarded by the registry's lock.
struct State {
    instances: HashMap<GearInstance, GearEntry>,
    router: matchit::Router<RegisteredPath>,
    directory_routes: Option<HashMap<GearInstance, crate::DirectoryRoute>>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            instances: HashMap::new(),
            router: matchit::Router::new(),
            directory_routes: None,
        }
    }
}

impl State {
    /// Rebuild the `matchit` router from the current instance registrations.
    ///
    /// Instances are visited in a stable, deterministic order (sorted by gear
    /// name then instance identifier). Each `(gear, path)` resolves to the first
    /// instance's endpoint in that order (Profile 3 single-endpoint selection).
    /// The first gear (lexicographically) to claim a path wins a duplicate path
    /// across gears, and a conflicting insertion is logged.
    fn rebuild(&mut self) {
        let mut router = matchit::Router::new();

        // Selected endpoint and auth map per (gear, path).
        let mut path_map: HashMap<(GearName, String), PathAggregate> = HashMap::new();

        // Deterministic instance ordering.
        let mut instances: Vec<_> = self.instances.iter().collect();
        instances.sort_by(|(a, _), (b, _)| {
            a.gear()
                .as_str()
                .cmp(b.gear().as_str())
                .then(a.instance_id().cmp(b.instance_id()))
        });

        for (instance, entry) in instances {
            // Collapse this instance's templates by path.
            let mut by_path: HashMap<&str, HashMap<http::Method, MethodPolicy>> = HashMap::new();
            for template in &entry.templates {
                by_path.entry(template.path.as_str()).or_default().insert(
                    template.method.clone(),
                    MethodPolicy {
                        authenticated: template.authenticated,
                        request_timeout: template.request_timeout,
                        credential_header: template.credential_header,
                    },
                );
            }

            for (path, per_method) in by_path {
                let key = (instance.gear().clone(), path.to_owned());
                let aggregate = path_map.entry(key).or_default();
                for (method, policy) in &per_method {
                    aggregate.methods.entry(method.clone()).or_insert(*policy);
                }
                aggregate.candidates.push(Candidate {
                    instance: instance.clone(),
                    endpoint: entry.endpoint.clone(),
                    methods: per_method,
                });
            }
        }

        // Deterministic insertion order: sort by gear name then path.
        let mut path_entries: Vec<_> = path_map.into_iter().collect();
        path_entries.sort_by(|((a_gear, a_path), _), ((b_gear, b_path), _)| {
            a_gear
                .as_str()
                .cmp(b_gear.as_str())
                .then(a_path.cmp(b_path))
        });

        // First-gear-winner for duplicate paths across gears.
        //
        // Cross-gear path ownership is a known limitation: a gear can currently
        // expose a path in another gear's namespace, the lexicographically-first
        // gear wins, and the loser only gets a `warn!`. Binding ownership to gear
        // identity requires an authoritative gear->prefix mapping, which the
        // platform does not yet have (gear name and path prefix are unrelated,
        // e.g. gear `calculator` serves `/calc/...` and `file-storage` serves
        // `/api/file-storage/...`). Tracked in constructorfabric/gears-rust#4487.
        let mut seen: HashMap<String, GearName> = HashMap::new();
        for ((gear, path), aggregate) in path_entries {
            if let Some(winner) = seen.get(&path) {
                if winner.as_str() != gear.as_str() {
                    tracing::warn!(
                        gear = %gear,
                        winning_gear = %winner,
                        path = %path,
                        "ignoring duplicate proxy route path already claimed by another gear",
                    );
                }
                continue;
            }
            seen.insert(path.clone(), gear.clone());
            let value = RegisteredPath {
                gear,
                candidates: aggregate.candidates,
                methods: aggregate.methods,
            };
            if let Err(err) = router.insert(path.clone(), value) {
                tracing::warn!(
                    path = %path,
                    error = %err,
                    "skipping conflicting proxy route template",
                );
            }
        }

        self.router = router;
    }
}

fn candidate_policy(
    methods: &HashMap<http::Method, MethodPolicy>,
    method: &http::Method,
) -> Option<MethodPolicy> {
    methods
        .get(method)
        .or_else(|| {
            (*method == http::Method::HEAD)
                .then(|| methods.get(&http::Method::GET))
                .flatten()
        })
        .copied()
}

/// Thread-safe reverse-proxy route table shared between the
/// [`ToolKitGatewayProvider`](crate::ToolKitGatewayProvider) (which mutates it)
/// and the [`Forwarder`](crate::Forwarder) (which reads it).
#[derive(Default)]
pub struct ProxyRegistry {
    inner: RwLock<State>,
}

impl ProxyRegistry {
    /// Creates an empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers (or replaces) the routes for `(gear, instance_id)`, backed by
    /// `endpoint`.
    ///
    /// Registering an instance that is already present atomically replaces its
    /// previous route set, leaving other instances of the same gear untouched.
    pub fn register(
        &self,
        gear: GearName,
        instance_id: &str,
        endpoint: Endpoint,
        templates: Vec<RouteTemplate>,
    ) {
        let mut state = self.inner.write();
        state.instances.insert(
            GearInstance::new(gear, instance_id),
            GearEntry {
                endpoint,
                templates,
            },
        );
        state.rebuild();
    }

    /// Removes the routes registered for `(gear, instance_id)`. Returns `true` if
    /// that instance was registered. Other instances of the same gear are left
    /// intact.
    pub fn deregister(&self, gear: &GearName, instance_id: &str) -> bool {
        let mut state = self.inner.write();
        let removed = state
            .instances
            .remove(&GearInstance::new(gear.clone(), instance_id))
            .is_some();
        if removed {
            state.rebuild();
        }
        removed
    }

    /// Applies a batch of `additions` and `removals` under a single write lock,
    /// rebuilding the router **exactly once**.
    ///
    /// This is the reconciliation entry point for directory-sync callers: one
    /// poll produces at most one rebuild regardless of how many instances
    /// changed, instead of one rebuild per instance.
    ///
    /// - `additions` insert or replace the named instances.
    /// - `removals` drop the named instances.
    /// - Instances mentioned in neither list are left untouched, so a transient
    ///   failure to re-register a still-present instance retains its existing
    ///   routes.
    pub fn apply(&self, additions: Vec<InstanceRoutes>, removals: &[GearInstance]) {
        if additions.is_empty() && removals.is_empty() {
            return;
        }
        let mut state = self.inner.write();
        for add in additions {
            state.instances.insert(
                GearInstance::new(add.gear, &add.instance_id),
                GearEntry {
                    endpoint: add.endpoint,
                    templates: add.templates,
                },
            );
        }
        for instance in removals {
            state.instances.remove(instance);
        }
        state.rebuild();
    }

    /// Switch directory-managed routing to the latest set of confirmed
    /// endpoints and cutoffs without rebuilding path templates.
    pub fn update_directory_routes(&self, routes: Vec<crate::DirectoryRoute>) {
        self.inner.write().directory_routes = Some(
            routes
                .into_iter()
                .map(|route| (route.instance.clone(), route))
                .collect(),
        );
    }

    /// Looks up the upstream target for `path`, if any registered template
    /// matches it.
    ///
    /// **Profile 3 selection:** a matched path resolves to a single, stable
    /// endpoint (the first instance in deterministic order); cross-replica load
    /// balancing is delegated to the gear's stable k8s Service DNS. The
    /// instance-keyed registry retains every instance, so Profile 2 (Host +
    /// Workers) multi-worker selection is a future change to `rebuild` +
    /// `match_path`, not a storage change.
    #[must_use]
    pub fn match_path(&self, path: &str) -> Option<RouteMatch> {
        self.choose_route(path, None, std::time::Instant::now)
            .map(|(_, route, _)| route)
    }

    #[cfg(test)]
    fn match_path_at(&self, path: &str, now: std::time::Instant) -> Option<RouteMatch> {
        self.choose_route(path, None, || now)
            .map(|(_, route, _)| route)
    }

    fn choose_route(
        &self,
        path: &str,
        method: Option<&http::Method>,
        clock: impl FnOnce() -> std::time::Instant,
    ) -> Option<(GearInstance, RouteMatch, MethodPolicy)> {
        let state = self.inner.read();
        let now = clock();
        let registered = state.router.at(path).ok()?.value;
        let candidate = registered.candidates.iter().find(|candidate| {
            state.directory_routes.as_ref().is_none_or(|directory| {
                method.is_none_or(|method| candidate_policy(&candidate.methods, method).is_some())
                    && candidate.is_live(directory, now)
            })
        })?;
        // The instance selected for the request decides. Without a directory, a method it
        // does not declare takes the path's merged policy, but another instance never
        // widens where the credential comes from.
        let policy = method
            .and_then(|method| {
                candidate_policy(&candidate.methods, method).or_else(|| {
                    let merged = state
                        .directory_routes
                        .is_none()
                        .then(|| candidate_policy(&registered.methods, method))
                        .flatten()?;
                    Some(MethodPolicy {
                        credential_header: None,
                        ..merged
                    })
                })
            })
            .unwrap_or(MethodPolicy {
                authenticated: true,
                request_timeout: RouteTimeout::Inherit,
                credential_header: None,
            });
        Some((
            candidate.instance.clone(),
            RouteMatch {
                gear: registered.gear.clone(),
                endpoint: candidate.endpoint.clone(),
            },
            policy,
        ))
    }

    /// Select once for auth, timeout, and forwarding. For managed paths, use
    /// the first valid replica that declares the method.
    #[must_use]
    pub fn select_request(&self, method: &http::Method, path: &str) -> ProxySelection {
        ProxySelection {
            path: path.to_owned(),
            method: method.clone(),
            route: self.choose_route(path, Some(method), std::time::Instant::now),
        }
    }

    /// Revalidate the pinned endpoint and policy before forwarding the same
    /// request. An expired or changed target cannot be used for dispatch.
    pub(crate) fn confirmed_target(
        &self,
        selection: &ProxySelection,
        method: &http::Method,
        path: &str,
    ) -> Option<RouteMatch> {
        if selection.method != *method || selection.path != path {
            return None;
        }
        let (instance, route, policy) = selection.route.as_ref()?;
        let (current_instance, current_route, current_policy) = self.choose_route(
            &selection.path,
            Some(&selection.method),
            std::time::Instant::now,
        )?;
        (instance == &current_instance
            && route.endpoint == current_route.endpoint
            && policy == &current_policy)
            .then_some(current_route)
    }

    /// Return the allowed methods for a live managed path that does not
    /// support the requested method. A stale selection never produces a 405.
    pub(crate) fn allowed_methods(
        &self,
        selection: &ProxySelection,
        method: &http::Method,
        path: &str,
    ) -> Option<String> {
        if selection.method != *method || selection.path != path || selection.route.is_some() {
            return None;
        }
        let state = self.inner.read();
        let now = std::time::Instant::now();
        let directory = state.directory_routes.as_ref()?;
        let path = state.router.at(path).ok()?.value;
        let mut methods = path
            .candidates
            .iter()
            .filter(|candidate| candidate.is_live(directory, now))
            .flat_map(|candidate| candidate.methods.keys().map(http::Method::as_str))
            .collect::<std::collections::BTreeSet<_>>();
        if methods.contains("GET") {
            methods.insert("HEAD");
        }
        if methods.is_empty() || methods.contains(method.as_str()) {
            return None;
        }
        Some(methods.into_iter().collect::<Vec<_>>().join(", "))
    }

    /// Returns whether a proxied `(method, path)` requires authentication at the
    /// edge, or `None` if `path` is not a proxied route.
    ///
    /// A matched path whose specific `method` was not registered defaults to
    /// `true` (authenticated) — the safe choice.
    #[must_use]
    pub fn requires_auth(&self, method: &http::Method, path: &str) -> Option<bool> {
        self.select_request(method, path).requires_auth()
    }

    /// Returns the request deadline the upstream declared for a proxied
    /// `(method, path)`, or `None` if `path` is not a proxied route.
    ///
    /// A matched path whose specific `method` declared no timeout returns
    /// [`RouteTimeout::Inherit`].
    #[must_use]
    pub fn request_timeout(&self, method: &http::Method, path: &str) -> Option<RouteTimeout> {
        self.select_request(method, path).request_timeout()
    }

    /// Returns `true` if any instance of `gear` is currently registered.
    #[must_use]
    pub fn contains_gear(&self, gear: &GearName) -> bool {
        self.inner.read().instances.keys().any(|k| k.gear() == gear)
    }

    /// Returns `true` if the specific `(gear, instance_id)` is registered.
    #[must_use]
    pub fn contains_instance(&self, gear: &GearName, instance_id: &str) -> bool {
        self.inner
            .read()
            .instances
            .contains_key(&GearInstance::new(gear.clone(), instance_id))
    }

    /// Returns the number of registered gear instances.
    #[must_use]
    pub fn instance_count(&self) -> usize {
        self.inner.read().instances.len()
    }

    /// Returns a snapshot of the gear instances currently registered.
    ///
    /// Used by directory-sync callers to compute which instances have
    /// disappeared and should be deregistered.
    #[must_use]
    pub fn registered_instances(&self) -> Vec<GearInstance> {
        self.inner.read().instances.keys().cloned().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::{ProxyRegistry, RouteTemplate};
    use crate::types::{Endpoint, GearName};

    fn endpoint(uri: &str) -> Endpoint {
        Endpoint::parse(uri).expect("valid endpoint")
    }

    fn templates() -> Vec<RouteTemplate> {
        vec![
            RouteTemplate::new(http::Method::GET, "/calc/v1/items/{id}", true),
            RouteTemplate::new(http::Method::POST, "/calc/v1/items/{id}", true),
            // Anonymous public route (e.g. a health probe).
            RouteTemplate::new(http::Method::GET, "/calc/v1/health", false),
        ]
    }

    #[test]
    fn fallback_uses_one_replica_for_endpoint_auth_and_timeout() {
        use crate::{DirectoryRoute, GearInstance, RouteTimeout};
        use std::time::{Duration, Instant};

        let registry = ProxyRegistry::new();
        let gear = GearName::from("calculator");
        let primary = endpoint("http://primary");
        let secondary = endpoint("http://secondary");
        for (id, addr, authenticated, timeout) in [
            ("a", &primary, false, RouteTimeout::Disabled),
            (
                "b",
                &secondary,
                true,
                RouteTimeout::Custom(Duration::from_secs(2)),
            ),
        ] {
            registry.register(
                gear.clone(),
                id,
                addr.clone(),
                vec![
                    RouteTemplate::new(http::Method::GET, "/calc", authenticated)
                        .with_request_timeout(timeout),
                ],
            );
        }
        let now = Instant::now();
        let publish = |primary_cutoff| {
            registry.update_directory_routes(vec![
                DirectoryRoute {
                    instance: GearInstance::new(gear.clone(), "a"),
                    endpoint: primary.clone(),
                    valid_until: Some(primary_cutoff),
                },
                DirectoryRoute {
                    instance: GearInstance::new(gear.clone(), "b"),
                    endpoint: secondary.clone(),
                    valid_until: Some(now + Duration::from_secs(30)),
                },
            ]);
        };
        publish(now + Duration::from_secs(30));
        let initially_anonymous = registry.select_request(&http::Method::GET, "/calc");
        assert_eq!(initially_anonymous.requires_auth(), Some(false));

        publish(now);
        assert!(
            registry
                .confirmed_target(&initially_anonymous, &http::Method::GET, "/calc")
                .is_none()
        );
        let next = registry.select_request(&http::Method::GET, "/calc");
        assert_eq!(next.requires_auth(), Some(true));
        assert_eq!(
            next.request_timeout(),
            Some(RouteTimeout::Custom(Duration::from_secs(2)))
        );
        assert_eq!(
            registry
                .confirmed_target(&next, &http::Method::GET, "/calc")
                .unwrap()
                .endpoint,
            secondary
        );
        assert!(
            registry
                .confirmed_target(
                    &registry.select_request(&http::Method::POST, "/calc"),
                    &http::Method::POST,
                    "/calc"
                )
                .is_none()
        );
    }

    #[test]
    fn final_confirmation_samples_cutoff_after_waiting_for_the_registry_lock() {
        use crate::{DirectoryRoute, GearInstance};
        use std::{
            sync::mpsc,
            time::{Duration, Instant},
        };

        let registry = ProxyRegistry::new();
        let gear = GearName::from("calculator");
        let target = endpoint("http://worker");
        let method = http::Method::GET;
        registry.register(
            gear.clone(),
            "worker",
            target.clone(),
            vec![RouteTemplate::new(method.clone(), "/calc", true)],
        );
        let cutoff = Instant::now() + Duration::from_secs(30);
        registry.update_directory_routes(vec![DirectoryRoute {
            instance: GearInstance::new(gear, "worker"),
            endpoint: target,
            valid_until: Some(cutoff),
        }]);
        let selection = registry.select_request(&method, "/calc");
        assert!(
            registry
                .confirmed_target(&selection, &method, "/other")
                .is_none()
        );
        assert!(
            registry
                .confirmed_target(&selection, &http::Method::POST, "/calc")
                .is_none()
        );

        std::thread::scope(|scope| {
            let mut rebuild = registry.inner.write();
            let (entered, waiting) = mpsc::channel();
            let ready = &registry;
            let attempted = scope.spawn(move || {
                entered.send(()).unwrap();
                ready.confirmed_target(&selection, &method, "/calc")
            });
            waiting.recv().unwrap();
            rebuild
                .directory_routes
                .as_mut()
                .unwrap()
                .values_mut()
                .next()
                .unwrap()
                .valid_until = Some(Instant::now());
            drop(rebuild);
            assert!(attempted.join().unwrap().is_none());
        });
    }

    #[test]
    fn unchanged_route_cannot_be_forwarded_at_its_directory_cutoff() {
        use crate::{DirectoryRoute, Endpoint, GearInstance, GearName};
        use std::time::{Duration, Instant};

        let registry = ProxyRegistry::new();
        let gear = GearName::from("calculator");
        let endpoint = Endpoint::parse("http://calc").unwrap();
        registry.register(
            gear.clone(),
            "worker",
            endpoint.clone(),
            vec![RouteTemplate::new(http::Method::GET, "/calc", true)],
        );
        let cutoff = Instant::now() + Duration::from_secs(30);
        registry.update_directory_routes(vec![DirectoryRoute {
            instance: GearInstance::new(gear, "worker"),
            endpoint,
            valid_until: Some(cutoff),
        }]);

        assert!(
            registry
                .match_path_at(
                    "/calc",
                    cutoff.checked_sub(Duration::from_nanos(1)).unwrap()
                )
                .is_some()
        );
        // No subsequent Directory response is needed to hide this route.
        assert!(registry.match_path_at("/calc", cutoff).is_none());
        assert_eq!(registry.instance_count(), 1);
    }

    #[test]
    fn register_then_match_static_and_param_paths() {
        let registry = ProxyRegistry::new();
        registry.register(
            GearName::from("calculator"),
            "calc-1",
            endpoint("http://calculator:8080"),
            templates(),
        );

        let matched = registry
            .match_path("/calc/v1/items/42")
            .expect("param match");
        assert_eq!(matched.gear.as_str(), "calculator");
        assert_eq!(matched.endpoint.authority().as_str(), "calculator:8080");

        assert!(registry.match_path("/calc/v1/health").is_some());
        assert!(registry.match_path("/calc/v1/unknown").is_none());
    }

    #[test]
    fn deregister_removes_routes() {
        let registry = ProxyRegistry::new();
        let gear = GearName::from("calculator");
        registry.register(
            gear.clone(),
            "calc-1",
            endpoint("http://calculator:8080"),
            templates(),
        );
        assert!(registry.contains_gear(&gear));
        assert_eq!(registry.instance_count(), 1);

        assert!(registry.deregister(&gear, "calc-1"));
        assert!(!registry.contains_gear(&gear));
        assert!(registry.match_path("/calc/v1/health").is_none());

        // Deregistering an unknown instance is a no-op returning false.
        assert!(!registry.deregister(&gear, "calc-1"));
    }

    #[test]
    fn register_replaces_previous_routes() {
        let registry = ProxyRegistry::new();
        let gear = GearName::from("calculator");
        registry.register(
            gear.clone(),
            "calc-1",
            endpoint("http://old:8080"),
            vec![RouteTemplate::new(http::Method::GET, "/calc/v1/old", true)],
        );
        registry.register(
            gear,
            "calc-1",
            endpoint("http://new:9090"),
            vec![RouteTemplate::new(http::Method::GET, "/calc/v1/new", true)],
        );

        assert!(registry.match_path("/calc/v1/old").is_none());
        let matched = registry.match_path("/calc/v1/new").expect("new route");
        assert_eq!(matched.endpoint.authority().as_str(), "new:9090");
    }

    #[test]
    fn duplicate_path_resolves_to_deterministic_winner() {
        // Two gears expose the same path template. The winner is the
        // lexicographically-first gear name and is stable regardless of the
        // order in which the gears were registered.
        for (first, second) in [("alpha", "bravo"), ("bravo", "alpha")] {
            let registry = ProxyRegistry::new();
            registry.register(
                GearName::from(first),
                &format!("{first}-i"),
                endpoint(&format!("http://{first}:8080")),
                vec![RouteTemplate::new(
                    http::Method::GET,
                    "/shared/v1/thing",
                    true,
                )],
            );
            registry.register(
                GearName::from(second),
                &format!("{second}-i"),
                endpoint(&format!("http://{second}:8080")),
                vec![RouteTemplate::new(
                    http::Method::GET,
                    "/shared/v1/thing",
                    true,
                )],
            );

            let matched = registry.match_path("/shared/v1/thing").expect("match");
            assert_eq!(
                matched.gear.as_str(),
                "alpha",
                "registration order ({first}, {second}) must not change the winner"
            );
            assert_eq!(matched.endpoint.authority().as_str(), "alpha:8080");
        }
    }

    #[test]
    fn requires_auth_reflects_per_route_flag() {
        let registry = ProxyRegistry::new();
        registry.register(
            GearName::from("calculator"),
            "calc-1",
            endpoint("http://calculator:8080"),
            templates(),
        );

        // Authenticated route (matches the param template).
        assert_eq!(
            registry.requires_auth(&http::Method::GET, "/calc/v1/items/42"),
            Some(true)
        );
        // Anonymous public route.
        assert_eq!(
            registry.requires_auth(&http::Method::GET, "/calc/v1/health"),
            Some(false)
        );
        // A method not registered on a known path defaults to authenticated.
        assert_eq!(
            registry.requires_auth(&http::Method::DELETE, "/calc/v1/health"),
            Some(true)
        );
        // Unknown path is not a proxied route.
        assert_eq!(registry.requires_auth(&http::Method::GET, "/nope"), None);
    }

    #[test]
    fn multiple_instances_same_gear_deregister_one() {
        let registry = ProxyRegistry::new();
        let gear = GearName::from("calculator");
        registry.register(
            gear.clone(),
            "calc-a",
            endpoint("http://calc-a:8080"),
            templates(),
        );
        registry.register(
            gear.clone(),
            "calc-b",
            endpoint("http://calc-b:8080"),
            templates(),
        );

        assert_eq!(registry.instance_count(), 2);
        assert!(registry.contains_instance(&gear, "calc-a"));
        assert!(registry.contains_instance(&gear, "calc-b"));

        // Profile 3 selection: a gear resolves to a single, stable endpoint
        // (the first in deterministic instance order, i.e. the lowest instance
        // id). All instance endpoints are retained so Profile 2 can later
        // balance across them without a storage change.
        let matched = registry
            .match_path("/calc/v1/items/42")
            .expect("gear match");
        assert_eq!(matched.gear.as_str(), "calculator");
        assert_eq!(matched.endpoint.authority().as_str(), "calc-a:8080");

        // Deregister the selected instance: the gear stays routable and falls
        // back to the surviving instance's endpoint.
        assert!(registry.deregister(&gear, "calc-a"));
        assert!(!registry.contains_instance(&gear, "calc-a"));
        assert!(registry.contains_instance(&gear, "calc-b"));
        assert!(registry.contains_gear(&gear));
        assert_eq!(registry.instance_count(), 1);

        let remaining = registry
            .match_path("/calc/v1/items/42")
            .expect("remaining match");
        assert_eq!(remaining.endpoint.authority().as_str(), "calc-b:8080");
    }

    #[test]
    fn apply_batches_additions_and_removals() {
        use super::InstanceRoutes;
        use crate::types::GearInstance;

        let registry = ProxyRegistry::new();
        let calc = GearName::from("calculator");
        let bill = GearName::from("billing");

        // Seed two gears in one apply (additions only, one rebuild).
        registry.apply(
            vec![
                InstanceRoutes {
                    gear: calc.clone(),
                    instance_id: "calc-a".to_owned(),
                    endpoint: endpoint("http://calc-a:8080"),
                    templates: templates(),
                },
                InstanceRoutes {
                    gear: bill.clone(),
                    instance_id: "bill-a".to_owned(),
                    endpoint: endpoint("http://bill-a:9090"),
                    templates: vec![RouteTemplate::new(http::Method::GET, "/bill/v1/pay", true)],
                },
            ],
            &[],
        );
        assert_eq!(registry.instance_count(), 2);
        assert!(registry.match_path("/calc/v1/items/1").is_some());
        assert!(registry.match_path("/bill/v1/pay").is_some());

        // A single apply that simultaneously adds a new calc instance and removes
        // the billing instance.
        registry.apply(
            vec![InstanceRoutes {
                gear: calc.clone(),
                instance_id: "calc-b".to_owned(),
                endpoint: endpoint("http://calc-b:8080"),
                templates: templates(),
            }],
            &[GearInstance::new(bill.clone(), "bill-a")],
        );
        assert!(registry.contains_instance(&calc, "calc-a"));
        assert!(registry.contains_instance(&calc, "calc-b"));
        assert!(!registry.contains_gear(&bill));
        assert!(registry.match_path("/bill/v1/pay").is_none());
        assert_eq!(registry.instance_count(), 2);

        // An empty apply is a no-op: instances mentioned in neither list are
        // retained (a transient poll that resolves nothing must not drop routes).
        registry.apply(vec![], &[]);
        assert_eq!(registry.instance_count(), 2);
        assert!(registry.contains_instance(&calc, "calc-a"));
        assert!(registry.match_path("/calc/v1/items/1").is_some());
    }

    #[test]
    fn reregister_updates_auth_flag() {
        let registry = ProxyRegistry::new();
        let gear = GearName::from("calculator");
        registry.register(
            gear.clone(),
            "calc-1",
            endpoint("http://calc:8080"),
            vec![RouteTemplate::new(http::Method::GET, "/calc/v1/ping", true)],
        );
        assert_eq!(
            registry.requires_auth(&http::Method::GET, "/calc/v1/ping"),
            Some(true)
        );

        // The same instance re-registers the route as anonymous; the flag must
        // follow the latest registration, not stick at the previous value.
        registry.register(
            gear,
            "calc-1",
            endpoint("http://calc:8080"),
            vec![RouteTemplate::new(
                http::Method::GET,
                "/calc/v1/ping",
                false,
            )],
        );
        assert_eq!(
            registry.requires_auth(&http::Method::GET, "/calc/v1/ping"),
            Some(false)
        );
    }

    #[test]
    fn registered_instances_snapshots_current_keys() {
        let registry = ProxyRegistry::new();
        assert!(registry.registered_instances().is_empty());

        registry.register(
            GearName::from("calculator"),
            "calc-1",
            endpoint("http://calc:8080"),
            templates(),
        );
        let instances = registry.registered_instances();
        assert_eq!(instances.len(), 1);
        assert_eq!(instances[0].gear().as_str(), "calculator");
        assert_eq!(instances[0].instance_id(), "calc-1");
    }

    #[test]
    fn conflicting_matchit_templates_are_skipped() {
        // Two templates that differ only by their parameter name at the same
        // position conflict in `matchit`; the second insertion is logged and
        // skipped rather than panicking, and the first remains routable.
        let registry = ProxyRegistry::new();
        registry.register(
            GearName::from("calc"),
            "calc-1",
            endpoint("http://calc:8080"),
            vec![
                RouteTemplate::new(http::Method::GET, "/calc/v1/{x}", true),
                RouteTemplate::new(http::Method::GET, "/calc/v1/{y}", true),
            ],
        );
        // Exactly one of the conflicting templates wins; the path is routable.
        assert!(registry.match_path("/calc/v1/anything").is_some());
    }

    #[test]
    fn credential_header_follows_the_method_policy() {
        use toolkit_security::CredentialHeader;

        let registry = ProxyRegistry::new();
        let key = Some(CredentialHeader::XApiKey);
        let register = |header| {
            registry.register(
                GearName::from("calc"),
                "calc-1",
                endpoint("http://calc:8080"),
                vec![
                    RouteTemplate::new(http::Method::GET, "/calc/v1/items/{id}", true)
                        .with_credential_header(header),
                    RouteTemplate::new(http::Method::PUT, "/calc/v1/items/{id}", true),
                    RouteTemplate::new(http::Method::GET, "/calc/v1/items/special", true),
                    RouteTemplate::new(http::Method::GET, "/calc/v1/head", true)
                        .with_credential_header(header),
                    RouteTemplate::new(http::Method::HEAD, "/calc/v1/head", true),
                ],
            );
        };
        register(key);
        for (method, path, want) in [
            (http::Method::GET, "/calc/v1/items/1", key),
            (http::Method::HEAD, "/calc/v1/items/1", key),
            (http::Method::PUT, "/calc/v1/items/1", None),
            (http::Method::POST, "/calc/v1/items/1", None),
            (http::Method::GET, "/calc/v1/items/special", None),
            (http::Method::HEAD, "/calc/v1/head", None),
            (http::Method::GET, "/calc/v1/unknown/path", None),
        ] {
            let selection = registry.select_request(&method, path);
            assert_eq!(selection.credential_header(), want, "{method} {path}");
        }

        // A declaration withdrawn after selection invalidates the pinned route.
        let pinned = registry.select_request(&http::Method::GET, "/calc/v1/items/1");
        register(None);
        assert!(
            registry
                .confirmed_target(&pinned, &http::Method::GET, "/calc/v1/items/1")
                .is_none()
        );
    }

    #[test]
    fn credential_header_comes_only_from_the_instance_that_serves_the_request() {
        use toolkit_security::CredentialHeader;

        let registry = ProxyRegistry::new();
        let get = RouteTemplate::new(http::Method::GET, "/calc", true);
        let keyed = |method| {
            RouteTemplate::new(method, "/calc", true)
                .with_credential_header(Some(CredentialHeader::XApiKey))
        };
        for (id, templates) in [
            ("a", vec![get]),
            (
                "b",
                vec![keyed(http::Method::HEAD), keyed(http::Method::POST)],
            ),
        ] {
            registry.register(
                GearName::from("calc"),
                id,
                endpoint(&format!("http://{id}")),
                templates,
            );
        }
        // `a` serves every method of the path, and declared no header.
        for method in [http::Method::GET, http::Method::HEAD, http::Method::POST] {
            let selection = registry.select_request(&method, "/calc");
            assert_eq!(selection.requires_auth(), Some(true), "{method}");
            assert_eq!(selection.credential_header(), None, "{method}");
        }

        // Nor does another instance's anonymous HEAD open the HEAD of `a`'s GET.
        registry.register(
            GearName::from("calc"),
            "b",
            endpoint("http://b"),
            vec![RouteTemplate::new(http::Method::HEAD, "/calc", false)],
        );
        assert_eq!(
            registry.requires_auth(&http::Method::HEAD, "/calc"),
            Some(true)
        );
    }

    #[test]
    fn first_instance_request_timeout_wins_across_divergent_instances() {
        use super::RouteTimeout;
        use std::time::Duration;

        // When instances of one gear diverge (a rolling upgrade), the first in
        // deterministic order (`calc-1`) wins — including when its timeout is
        // `Inherit`, which must not be overridden by a later instance's
        // explicit deadline (the `registry.rs` fix). Winner selection
        // independent of registration order is covered by
        // `multiple_instances_same_gear_deregister_one`.
        let gear = GearName::from("calc");
        let path = "/calc/v1/publish";

        for first_timeout in [
            RouteTimeout::Custom(Duration::from_secs(60)),
            RouteTimeout::Inherit,
        ] {
            let registry = ProxyRegistry::new();
            registry.register(
                gear.clone(),
                "calc-1",
                endpoint("http://calc-1:8080"),
                vec![
                    RouteTemplate::new(http::Method::POST, path, true)
                        .with_request_timeout(first_timeout),
                ],
            );
            registry.register(
                gear.clone(),
                "calc-2",
                endpoint("http://calc-2:8080"),
                vec![
                    RouteTemplate::new(http::Method::POST, path, true)
                        .with_request_timeout(RouteTimeout::Custom(Duration::from_secs(10))),
                ],
            );

            assert_eq!(
                registry.request_timeout(&http::Method::POST, path),
                Some(first_timeout),
                "first instance (calc-1) timeout must win, even when it is Inherit",
            );
        }
    }
}
