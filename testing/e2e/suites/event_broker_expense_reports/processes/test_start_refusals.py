"""A process with a wrong setting or a wrong platform secret exits 1 and says why.

Each test starts one more process beside the shared stack. It must exit before it is ready and
before it registers in the Directory.
"""

from __future__ import annotations

import uuid

from ...event_broker.topology import replace_once
from .directory import gears_once_healthy
from .stack import WORKER_REPLICA_ID, WRONG_PLATFORM_SECRET

BOOTSTRAP_STARTS = "OoP gear bootstrap starting"
REGISTERED = "registered with DirectoryService"

WRONG_SECRET = {"APP__OOP_HTTP__INTERNAL_AUTH__SECRET": WRONG_PLATFORM_SECRET}


def _worker_variables(stack) -> dict[str, str]:
    """What a worker with the committed tenants needs."""
    return {"REPLICA_ID": "reports-worker-0", **stack.committed_worker_secrets}


def _report(log: str) -> list[str]:
    """The lines of the error the program ends with: the log's own lines are JSON."""
    return [line for line in log.splitlines() if not line.startswith("{")]


async def _bootstrap_fields(stack, name: str) -> dict:
    [line] = await stack.log_lines(name, BOOTSTRAP_STARTS, count=1)
    return line["fields"]


async def _listed_instances(stack) -> list[str]:
    """The id of every instance in the Directory."""
    user = stack.identity_provider.employee_token(str(uuid.uuid4()), str(uuid.uuid4()))
    gears = await gears_once_healthy(stack.flight_control_url, user, "reports", instances=2)
    return [instance["instance_id"] for gear in gears for instance in gear["instances"]]


async def test_a_policy_with_a_wrong_platform_secret_never_goes_ready(stack):
    name = "policy-wrong-secret"
    status, log = stack.run_policy_to_exit(name, WRONG_SECRET)

    assert status == 1, log
    [refusal] = _report(log)
    # It names whichever gear was refused first.
    assert refusal.startswith("Error: the application group did not start: "), log
    assert "GTS publication refused" in refusal and "[INTERNAL_AUTH_FAILED]" in refusal, log
    bootstrap = await _bootstrap_fields(stack, name)
    assert bootstrap == {
        "message": BOOTSTRAP_STARTS,
        "gear": "authz-resolver",
        "instance_id": bootstrap["instance_id"],
        "directory_endpoint": stack.directory_url,
    }
    assert REGISTERED not in log
    assert bootstrap["instance_id"] not in await _listed_instances(stack)


async def test_an_event_broker_with_a_wrong_platform_secret_never_goes_ready(stack):
    name = "event-broker-wrong-secret"
    status, log = stack.run_broker_to_exit(name, WRONG_SECRET)

    assert status == 1, log
    report = _report(log)
    refusal = report[-1].removeprefix("    ")
    assert report == [
        f"Error: OoP bootstrap failed: {refusal}",
        "",
        "Caused by:",
        f"    {refusal}",
    ], log
    # It names whichever gear was refused first.
    assert refusal.startswith("the application group did not start: "), log
    assert "GTS publication refused" in refusal and "[INTERNAL_AUTH_FAILED]" in refusal, log
    bootstrap = await _bootstrap_fields(stack, name)
    assert bootstrap == {
        "message": BOOTSTRAP_STARTS,
        "gear": "event-broker",
        "instance_id": bootstrap["instance_id"],
        "directory_endpoint": stack.directory_url,
    }
    assert REGISTERED not in log
    assert bootstrap["instance_id"] not in await _listed_instances(stack)


async def test_a_service_with_a_wrong_platform_secret_never_goes_ready(stack):
    name = "reports-api-wrong-secret"
    status, log = stack.run_service_to_exit(
        name, stack.service_config("service.yaml"), WRONG_SECRET
    )

    assert status == 1, log
    [refusal] = _report(log)
    # It names whichever gear was refused first.
    assert refusal.startswith("Error: the application group did not start: "), log
    assert "GTS publication refused" in refusal and "[INTERNAL_AUTH_FAILED]" in refusal, log
    bootstrap = await _bootstrap_fields(stack, name)
    assert bootstrap == {
        "message": BOOTSTRAP_STARTS,
        "gear": "reports",
        "instance_id": bootstrap["instance_id"],
        "directory_endpoint": stack.directory_url,
    }
    assert REGISTERED not in log
    assert bootstrap["instance_id"] not in await _listed_instances(stack)


async def test_a_replica_id_longer_than_64_bytes_or_empty_fails_start_up_naming_it(stack):
    for name, replica_id, refusal in [
        ("reports-worker-long-replica-id", f"{WORKER_REPLICA_ID}h", "REPLICA_ID is 65 bytes"),
        ("reports-worker-empty-replica-id", "", "REPLICA_ID is empty"),
    ]:
        status, log = stack.run_service_to_exit(
            name,
            stack.service_config("service-worker.yaml"),
            {**_worker_variables(stack), "REPLICA_ID": replica_id},
        )

        assert status == 1, log
        assert _report(log) == [
            "Error: initialization failed for gear 'reports'",
            "",
            "Caused by:",
            f"    {refusal}; a replica id is 1 to 64 bytes, the length of reports.handled_by",
        ], log
        bootstrap = await _bootstrap_fields(stack, name)
        assert bootstrap == {
            "message": BOOTSTRAP_STARTS,
            "gear": "reports",
            "instance_id": bootstrap["instance_id"],
            "directory_endpoint": stack.directory_url,
        }
        assert REGISTERED not in log
        assert bootstrap["instance_id"] not in await _listed_instances(stack)


async def test_an_unknown_role_fails_start_up_naming_the_key(stack):
    name = "reports-api-unknown-role"
    status, log = stack.run_service_to_exit(
        name,
        stack.service_config("service.yaml"),
        {"APP__GEARS__REPORTS__CONFIG__ROLE": "x"},
    )

    assert status == 1, log
    assert _report(log) == [
        "Error: initialization failed for gear 'reports'",
        "",
        "Caused by:",
        "    invalid config for gear 'reports': role must be `api` or `worker`",
    ], log
    bootstrap = await _bootstrap_fields(stack, name)
    assert bootstrap == {
        "message": BOOTSTRAP_STARTS,
        "gear": "reports",
        "instance_id": bootstrap["instance_id"],
        "directory_endpoint": stack.directory_url,
    }
    assert REGISTERED not in log
    assert bootstrap["instance_id"] not in await _listed_instances(stack)


async def test_a_nil_worker_tenant_fails_start_up_naming_the_key(stack):
    name = "reports-worker-nil-tenant"
    config = replace_once(
        stack.service_config("service-worker.yaml"),
        "tenant_id: a0000000-0000-4000-8000-000000000001,",
        "tenant_id: 00000000-0000-0000-0000-000000000000,",
    )
    status, log = stack.run_service_to_exit(name, config, _worker_variables(stack))

    assert status == 1, log
    assert _report(log) == [
        "Error: initialization failed for gear 'reports'",
        "",
        "Caused by:",
        "    worker_tenants[0].tenant_id is the nil UUID, which names no tenant",
    ], log
    bootstrap = await _bootstrap_fields(stack, name)
    assert bootstrap == {
        "message": BOOTSTRAP_STARTS,
        "gear": "reports",
        "instance_id": bootstrap["instance_id"],
        "directory_endpoint": stack.directory_url,
    }
    assert REGISTERED not in log
    assert bootstrap["instance_id"] not in await _listed_instances(stack)


async def test_an_unset_worker_client_secret_fails_start_up_naming_the_variable(stack):
    name = "reports-worker-unset-secret"
    status, log = stack.run_service_to_exit(
        name,
        stack.service_config("service-worker.yaml"),
        {
            "REPLICA_ID": "reports-worker-0",
            "WORKER_B_CLIENT_SECRET": stack.committed_worker_secrets["WORKER_B_CLIENT_SECRET"],
        },
    )

    assert status == 1, log
    assert _report(log) == [
        "Error: initialization failed for gear 'reports'",
        "",
        "Caused by:",
        (
            "    variable expansion failed for gear 'reports': environment variable "
            "'WORKER_A_CLIENT_SECRET': environment variable not found"
        ),
    ], log
    bootstrap = await _bootstrap_fields(stack, name)
    assert bootstrap == {
        "message": BOOTSTRAP_STARTS,
        "gear": "reports",
        "instance_id": bootstrap["instance_id"],
        "directory_endpoint": stack.directory_url,
    }
    assert REGISTERED not in log
    assert bootstrap["instance_id"] not in await _listed_instances(stack)


async def test_a_feed_lifetime_of_zero_fails_start_up_naming_the_key(stack):
    name = "reports-api-zero-lifetime"
    status, log = stack.run_service_to_exit(
        name,
        stack.service_config("service.yaml"),
        {"APP__GEARS__REPORTS__CONFIG__FEED_MAX_LIFETIME_SECS": "0"},
    )

    assert status == 1, log
    assert _report(log) == [
        "Error: initialization failed for gear 'reports'",
        "",
        "Caused by:",
        "    feed_max_lifetime_secs must be at least 1",
    ], log
    bootstrap = await _bootstrap_fields(stack, name)
    assert bootstrap == {
        "message": BOOTSTRAP_STARTS,
        "gear": "reports",
        "instance_id": bootstrap["instance_id"],
        "directory_endpoint": stack.directory_url,
    }
    assert REGISTERED not in log
    assert bootstrap["instance_id"] not in await _listed_instances(stack)
