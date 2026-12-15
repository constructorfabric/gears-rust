#!/usr/bin/env bash
# Starts the expense-reports example: makes the local TLS certificate, writes
# .env with fresh secrets on the first run, then builds the image and starts
# every service. Arguments go to `docker compose up`, so `./run.sh -d` detaches.
set -euo pipefail
cd "$(dirname "$0")"

./certs.sh

# 32 characters of [A-Za-z0-9]: no value needs escaping inside a database URL.
secret() {
  local value=""
  while [ "${#value}" -lt 32 ]; do
    value+="$(head -c 64 /dev/urandom | LC_ALL=C tr -dc 'A-Za-z0-9')"
  done
  printf '%s' "${value:0:32}"
}

names=(
  ALICE_PASSWORD BOB_PASSWORD CARA_PASSWORD
  WORKER_A_CLIENT_SECRET WORKER_B_CLIENT_SECRET
  KEYCLOAK_ADMIN_PASSWORD POSTGRES_PASSWORD
  REPORTS_DB_PASSWORD TYPES_REGISTRY_DB_PASSWORD
  EVENT_BROKER_DB_PASSWORD CLUSTER_DB_PASSWORD KEYCLOAK_DB_PASSWORD
  TOOLKIT_INTERNAL_SECRET
)

# Written once; an existing .env is kept as it is, so the users' passwords and
# the database roles made from it stay valid.
if [ ! -e .env ]; then
  lines=""
  for name in "${names[@]}"; do
    lines+="$name=$(secret)"$'\n'
  done
  (umask 077 && set -o noclobber && printf '%s' "$lines" > .env)
  unset lines
  echo "Wrote .env with new secrets (readable by you only)."
fi

cat <<'TEXT'
The page: http://127.0.0.1:8080/
Users: alice and bob in tenant A, cara in tenant B. Their passwords are in
.env under ALICE_PASSWORD, BOB_PASSWORD and CARA_PASSWORD.
Sign-in runs on https://localhost:8443 with a certificate from a local CA:
trust .certs/ca.pem in the browser, or accept the browser's warning once.
TEXT

exec docker compose up --build "$@"
