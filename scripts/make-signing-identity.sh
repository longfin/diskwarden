#!/usr/bin/env bash
# Create a local, self-signed code-signing identity ("diskwarden local") in the
# login keychain, once. Signing every build with the same identity keeps the
# app's code requirement stable, so macOS privacy grants (Full Disk Access,
# "data from other apps") survive rebuilds; with ad-hoc signing every build
# looks like a new app and macOS asks again.
#
# This identity is only meaningful on this Mac. To distribute, sign with a
# Developer ID instead (SIGN_IDENTITY=…) and notarize.
set -euo pipefail

name="${1:-diskwarden local}"
if security find-identity -p codesigning | grep -q "\"$name\""; then
  echo "identity \"$name\" already exists"
  exit 0
fi

work=$(mktemp -d)
trap 'rm -r "$work"' EXIT
cat >"$work/cert.cnf" <<EOF
[req]
distinguished_name = dn
x509_extensions = ext
prompt = no
[dn]
CN = $name
[ext]
basicConstraints = critical,CA:false
keyUsage = critical,digitalSignature
extendedKeyUsage = critical,codeSigning
EOF
# LibreSSL (/usr/bin/openssl) writes a PKCS#12 that `security import` reads.
/usr/bin/openssl req -x509 -newkey rsa:2048 -nodes -days 3650 -sha256 \
  -config "$work/cert.cnf" -keyout "$work/key.pem" -out "$work/cert.pem" 2>/dev/null
pass=$(/usr/bin/openssl rand -hex 16)
/usr/bin/openssl pkcs12 -export -inkey "$work/key.pem" -in "$work/cert.pem" \
  -name "$name" -passout "pass:$pass" -out "$work/id.p12"
# -T: codesign may use the key without a keychain prompt each build.
security import "$work/id.p12" -k "$HOME/Library/Keychains/login.keychain-db" \
  -f pkcs12 -P "$pass" -T /usr/bin/codesign >/dev/null
echo "created identity \"$name\""
