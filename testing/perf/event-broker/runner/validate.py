"""Profile rules the JSON Schema cannot state (#4356)."""

from runner.profile import ProfileError, parse_duration

# The loadgen variables that name its identity file and its CA file.
_LOADGEN_PATH_ENV = ("EB_PERF_AUTH", "EB_PERF_IDP_CA")


def all_shapes(profile: dict) -> list[dict]:
    """Every shape entry: the top-level `events` first, then each phase override in order."""
    blocks = [profile["events"], *(p["events"] for p in profile["workload"] if "events" in p)]
    return [shape for block in blocks for shape in block["shapes"]]


def validate_profile(profile: dict) -> None:
    topology = profile["topology"]
    if topology["mode"] == "standalone":
        groups = sorted(topology["event_broker"])
        if groups != ["standalone"]:
            found = ", ".join(groups) or "none"
            raise ProfileError(
                "topology.mode standalone takes exactly event_broker.standalone; "
                f"found {found}"
            )
        # Each of these groups renders as one container, whatever its `replicas` says.
        single_instance = {
            "event_broker.standalone": topology["event_broker"]["standalone"],
            "topology.flight_control": topology.get("flight_control"),
            "topology.infrastructure.postgres": topology.get("infrastructure", {}).get("postgres"),
            "auth.topology.idp": profile["auth"]["topology"]["idp"],
        }
        for path, group in single_instance.items():
            if group is not None and group["replicas"] != 1:
                raise ProfileError(f"{path}.replicas must be 1; found {group['replicas']}")
        provider = topology["cluster_cache"]["provider"]
        if provider != "standalone":
            raise ProfileError(
                "topology.mode standalone takes cluster_cache.provider standalone; "
                f"found {provider}"
            )
    uses_postgres = "postgres" in (topology["backend"]["type"], topology["gear_database"]["engine"])
    if uses_postgres and "postgres" not in topology.get("infrastructure", {}):
        raise ProfileError(
            "topology.infrastructure.postgres is required: "
            "the backend or gear database uses postgres"
        )
    for shape in all_shapes(profile):
        if shape["shape"] != "flat":
            continue
        fields = shape["params"]["fields"]
        if isinstance(fields, bool) or not isinstance(fields, int) or not 1 <= fields <= 100:
            raise ProfileError(
                f"shape flat: params.fields must be an integer from 1 to 100; found {fields}"
            )
    _validate_auth(profile)


def _validate_auth(profile: dict) -> None:
    """The auth rules a profile must satisfy before any phase runs."""
    auth = profile["auth"]
    run = profile["run"]
    phases = profile["workload"]
    identities = [phase.get("producers", {}).get("identity") for phase in phases]

    issuer = auth["idp"]["issuer"]
    # Keycloak's own issuer has no trailing slash, and the token check compares it exactly.
    if issuer.endswith("/"):
        raise ProfileError(f"auth.idp.issuer must not end with /; found {issuer}")

    for index, tenant in enumerate(auth["tenants"]):
        name = tenant["client_secret_env"]
        if name in _LOADGEN_PATH_ENV:
            raise ProfileError(
                f"auth.tenants[{index}].client_secret_env must not be {name}: "
                "the suite sets it on the loadgen"
            )

    lifetime = parse_duration(auth["idp"]["access_token_lifetime"])
    measured_window = (
        parse_duration(run["measure"])
        + parse_duration(run["drain_timeout"])
        + parse_duration(run["consumer_lead"])
    )
    if lifetime <= measured_window:
        raise ProfileError(
            "auth.idp.access_token_lifetime must exceed run.measure + run.drain_timeout + "
            f"run.consumer_lead; found {lifetime // 10**9}s <= {measured_window // 10**9}s"
        )

    tenant_ids = {tenant["id"] for tenant in auth["tenants"]}
    if len(tenant_ids) < 2:
        raise ProfileError(
            "auth.tenants needs two different ids for the cross-tenant deny probe; "
            f"found {len(tenant_ids)}"
        )
    for index, identity in enumerate(identities):
        if identity is not None and identity.startswith("tenant_wide:"):
            tenant = identity.removeprefix("tenant_wide:")
            if tenant not in tenant_ids:
                raise ProfileError(
                    f"workload[{index}].producers.identity tenant {tenant} is not in auth.tenants"
                )

    tenant_wide_phase = any(
        identity == "tenant_wide" or (identity is not None and identity.startswith("tenant_wide:"))
        for identity in identities
    )
    if tenant_wide_phase and profile["topics"]["tenants"] != len(auth["tenants"]):
        raise ProfileError(
            "topics.tenants must equal len(auth.tenants) for a tenant_wide phase; "
            f"found {profile['topics']['tenants']} != {len(auth['tenants'])}"
        )

    pool = auth["users"]["per_tenant"] * len(auth["tenants"])
    for index, phase in enumerate(phases):
        if identities[index] != "user_scoped":
            continue
        producers = phase.get("producers", {})
        consumers = phase.get("consumers", {})
        draws = producers.get("count", 0)
        if consumers:
            draws = max(draws, consumers.get("groups", 0) * consumers.get("members_per_group", 1))
        if draws > pool:
            raise ProfileError(
                f"workload[{index}] draws {draws} users but "
                f"auth.users.per_tenant x len(auth.tenants) = {pool}"
            )

    for index, phase in enumerate(phases):
        identity = identities[index]
        ownership = phase.get("consumers", {}).get("ownership")
        if ownership is None:
            continue
        if identity == "user_scoped":
            if ownership != "only_mine":
                raise ProfileError(
                    f"workload[{index}].consumers.ownership must be only_mine "
                    f"for identity user_scoped; found {ownership}"
                )
        elif ownership == "entire_tenant":
            # A group joins for every tenant of the phase with the first tenant's token. With two or
            # more tenants the policy denies the others, and the broker refuses the whole JOIN.
            raise ProfileError(
                f"phase {index}: consumers.ownership entire_tenant is not supported yet (#7061)"
            )
        elif identity is None:
            # An `only_mine` group reads as the user of the producer it mirrors.
            raise ProfileError(
                f"phase {index}: consumers.ownership only_mine needs producers in the same phase"
            )
        else:
            raise ProfileError(
                f"phase {index}: consumers in a tenant_wide phase are not supported yet (#7061)"
            )

    total_publish_ev_s = sum(
        phase["producers"]["rate"]["events_per_second"]
        for phase in phases
        if phase.get("producers", {}).get("rate", {}).get("kind") == "open"
    )
    if total_publish_ev_s:
        replicas = auth["topology"]["policy"]["replicas"]
        capacity = auth["topology"]["policy"]["capacity_evals_per_s"]
        if 2 * total_publish_ev_s > replicas * capacity:
            raise ProfileError(
                f"PDP budget exceeded: 2 x {total_publish_ev_s} ev/s = "
                f"{2 * total_publish_ev_s} > policy.replicas {replicas} x "
                f"capacity_evals_per_s {capacity} = {replicas * capacity}"
            )
