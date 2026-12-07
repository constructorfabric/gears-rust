#!/usr/bin/env bash
# Creates the example's database roles, each owning its own database, so each
# can create its tables when it migrates: `reports` for the reports service,
# `types_registry` for flight-control's types registry, `event_broker` for the
# event broker's own database (the role also owns `event_broker_log`, the
# event log's database - one component, one process, one writer), `cluster`
# for the cluster plugin's cache and `keycloak` for the identity provider.
#
# The Postgres image runs this once, when it initializes an empty data volume.
# A later .env with new passwords keeps the roles' old ones until
# `docker compose down -v` removes the volume.
set -euo pipefail

psql -v ON_ERROR_STOP=1 --username "$POSTGRES_USER" --dbname "$POSTGRES_DB" \
  -v reports_password="$REPORTS_DB_PASSWORD" \
  -v registry_password="$TYPES_REGISTRY_DB_PASSWORD" \
  -v broker_password="$EVENT_BROKER_DB_PASSWORD" \
  -v cluster_password="$CLUSTER_DB_PASSWORD" \
  -v keycloak_password="$KEYCLOAK_DB_PASSWORD" <<'SQL'
CREATE ROLE reports LOGIN PASSWORD :'reports_password';
CREATE DATABASE reports OWNER reports;
CREATE ROLE types_registry LOGIN PASSWORD :'registry_password';
CREATE DATABASE types_registry OWNER types_registry;
CREATE ROLE event_broker LOGIN PASSWORD :'broker_password';
CREATE DATABASE event_broker OWNER event_broker;
CREATE DATABASE event_broker_log OWNER event_broker;
CREATE ROLE cluster LOGIN PASSWORD :'cluster_password';
CREATE DATABASE cluster OWNER cluster;
CREATE ROLE keycloak LOGIN PASSWORD :'keycloak_password';
CREATE DATABASE keycloak OWNER keycloak;
-- Only each component's role connects to its own database.
REVOKE CONNECT, TEMPORARY ON DATABASE reports FROM PUBLIC;
REVOKE CONNECT, TEMPORARY ON DATABASE types_registry FROM PUBLIC;
REVOKE CONNECT, TEMPORARY ON DATABASE event_broker FROM PUBLIC;
REVOKE CONNECT, TEMPORARY ON DATABASE event_broker_log FROM PUBLIC;
REVOKE CONNECT, TEMPORARY ON DATABASE cluster FROM PUBLIC;
REVOKE CONNECT, TEMPORARY ON DATABASE keycloak FROM PUBLIC;
SQL
