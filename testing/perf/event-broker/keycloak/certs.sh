#!/usr/bin/env bash
set -euo pipefail

if ! command -v openssl >/dev/null 2>&1; then
  echo "certs.sh: openssl is required" >&2
  exit 1
fi

if [ "$#" -ne 1 ] || [ -z "$1" ]; then
  echo "usage: certs.sh <output-dir>" >&2
  exit 2
fi

out="$1"
mkdir -p "$out"

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

umask 077
openssl genrsa -out "$out/ca.key" 2048
openssl req -x509 -new -key "$out/ca.key" -sha256 -days 825 \
  -subj "/CN=eb-perf-ca" \
  -addext "basicConstraints=critical,CA:true" \
  -addext "keyUsage=critical,keyCertSign,cRLSign" \
  -out "$out/ca.pem"

openssl genrsa -out "$out/server.key" 2048
openssl req -new -key "$out/server.key" -subj "/CN=keycloak" -out "$work/server.csr"
cat > "$work/server.ext" <<'EXT'
subjectAltName = DNS:keycloak, DNS:localhost, IP:127.0.0.1
extendedKeyUsage = serverAuth
EXT
openssl x509 -req -in "$work/server.csr" \
  -CA "$out/ca.pem" -CAkey "$out/ca.key" -CAcreateserial -CAserial "$work/ca.srl" \
  -days 825 -sha256 -extfile "$work/server.ext" -out "$out/server.crt"

chmod 600 "$out/ca.key"
# Keycloak runs as uid 1000 in its image and must read this key through the bind mount, whatever
# uid the host user has. The key serves one run, and the suite creates the run dir 0700.
chmod 755 "$out"
chmod 644 "$out/server.key"
chmod 644 "$out/ca.pem" "$out/server.crt"
