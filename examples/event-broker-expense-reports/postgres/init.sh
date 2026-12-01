#!/usr/bin/env bash
# Creates the example's two database roles, each owning its own database, so
# each can create its tables when it migrates: `reports` for the reports
# service and `types_registry` for flight-control's types registry.
#
# The Postgres image runs this once, when it initializes an empty data volume.
# A later .env with new passwords keeps the roles' old ones until
# `docker compose down -v` removes the volume.
set -euo pipefail

psql -v ON_ERROR_STOP=1 --username "$POSTGRES_USER" --dbname "$POSTGRES_DB" \
  -v reports_password="$REPORTS_DB_PASSWORD" \
  -v registry_password="$TYPES_REGISTRY_DB_PASSWORD" <<'SQL'
CREATE ROLE reports LOGIN PASSWORD :'reports_password';
CREATE DATABASE reports OWNER reports;
CREATE ROLE types_registry LOGIN PASSWORD :'registry_password';
CREATE DATABASE types_registry OWNER types_registry;
SQL
