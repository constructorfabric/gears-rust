"""Who owns the databases of a stack, and who can open them."""

from __future__ import annotations

import pytest

OWNERS = """\
SELECT pg_get_userbyid(datdba) AS database_owner,
       (SELECT array_agg(DISTINCT tableowner) FROM pg_tables
        WHERE schemaname NOT IN ('pg_catalog', 'information_schema')) AS table_owners
FROM pg_database WHERE datname = current_database()"""


def test_every_component_of_the_stack_has_its_own_role_and_database(stack):
    names = ["reports", "types_registry", "event-broker", "event-broker_log"]
    prefix = stack.database("reports").name.removesuffix("reports")

    # A table's owner is the role that migrated the database.
    assert {
        stack.database(name).name: stack.database(name).rows(OWNERS) for name in names
    } == {
        f"{prefix}reports": [
            {"database_owner": f"{prefix}reports", "table_owners": [f"{prefix}reports"]}
        ],
        f"{prefix}types_registry": [
            {
                "database_owner": f"{prefix}types_registry",
                "table_owners": [f"{prefix}types_registry"],
            }
        ],
        f"{prefix}event-broker": [
            {"database_owner": f"{prefix}event_broker", "table_owners": [f"{prefix}event_broker"]}
        ],
        f"{prefix}event-broker_log": [
            {"database_owner": f"{prefix}event_broker", "table_owners": [f"{prefix}event_broker"]}
        ],
    }


def test_a_role_cannot_open_another_components_database(stack):
    reports, log = stack.database("reports"), stack.database("event-broker_log")
    login = {"user": reports.owner.name, "password": reports.owner.password}
    assert stack.postgres.psql("SELECT 1;", db=reports.name, **login) == "1"

    with pytest.raises(RuntimeError) as raised:
        stack.postgres.psql("SELECT 1;", db=log.name, **login)

    assert str(raised.value) == (
        'psql failed: psql: error: connection to server at "127.0.0.1", port 5432 failed: '
        f'FATAL:  permission denied for database "{log.name}"\n'
        "DETAIL:  User does not have CONNECT privilege.\n"
        "--- sql ---\nSELECT 1;"
    )
