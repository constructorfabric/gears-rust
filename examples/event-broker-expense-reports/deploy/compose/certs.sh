#!/usr/bin/env bash
# Makes a local CA and Keycloak's TLS certificate, once. The CA key is deleted after signing,
# so a CA imported into a browser vouches for this one certificate only. Needs OpenSSL 1.1.1+ (-addext).
set -euo pipefail
dir="$(cd "$(dirname "$0")" && pwd)/.certs"
[ -f "$dir/keycloak.pem" ] && exit 0
mkdir -p "$dir"
tmp="$(mktemp -d)"; trap 'rm -rf "$tmp"' EXIT
openssl req -x509 -newkey rsa:3072 -nodes -days 3650 -subj "/CN=expense-reports local CA" \
  -addext "basicConstraints=critical,CA:TRUE" -addext "keyUsage=critical,keyCertSign" \
  -keyout "$tmp/ca-key.pem" -out "$dir/ca.pem"
openssl req -newkey rsa:3072 -nodes -subj "/CN=keycloak" -keyout "$dir/keycloak-key.pem" -out "$tmp/keycloak.csr"
printf 'subjectAltName=DNS:localhost,DNS:keycloak,IP:127.0.0.1\nextendedKeyUsage=serverAuth\n' > "$tmp/ext"
openssl x509 -req -in "$tmp/keycloak.csr" -CA "$dir/ca.pem" -CAkey "$tmp/ca-key.pem" -set_serial "0x$(openssl rand -hex 16)" \
  -days 397 -extfile "$tmp/ext" -out "$dir/keycloak.pem"
chmod 0644 "$dir"/*.pem   # Keycloak's container user reads the key; a local demo key only
