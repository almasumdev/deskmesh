#!/bin/zsh
# Creates a signing identity for builds, in a keychain of its own. macOS
# ties permissions to how an app is signed, and an ad hoc signature changes with
# every build. A fixed identity means a rebuild keeps them. It proves nothing to
# anyone else: other Macs still see an unidentified developer.
set -e
dir=$HOME/.deskmesh-signing
[ -e "$dir/signing.keychain-db" ] && { echo "Already set up in $dir"; exit 0; }
mkdir -p "$dir"; chmod 700 "$dir"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
before=(${(f)"$(security list-keychains -d user | tr -d ' "')"})
openssl rand -hex 24 > "$dir/password"; chmod 600 "$dir/password"
password=$(<"$dir/password")
cat > "$work/cert.cnf" <<CNF
[req]
distinguished_name = dn
x509_extensions = ext
prompt = no
[dn]
CN = DeskMesh Local Signing
[ext]
basicConstraints = critical,CA:false
keyUsage = critical,digitalSignature
extendedKeyUsage = critical,codeSigning
CNF
openssl req -x509 -newkey rsa:2048 -nodes -days 3650 -config "$work/cert.cnf" \
  -keyout "$work/key.pem" -out "$work/cert.pem" 2>/dev/null
openssl pkcs12 -export -legacy -inkey "$work/key.pem" -in "$work/cert.pem" \
  -out "$work/id.p12" -passout "pass:$password"
security create-keychain -p "$password" "$dir/signing.keychain-db"
security set-keychain-settings "$dir/signing.keychain-db"
security unlock-keychain -p "$password" "$dir/signing.keychain-db"
security import "$work/id.p12" -k "$dir/signing.keychain-db" -P "$password" -T /usr/bin/codesign >/dev/null
security set-key-partition-list -S apple-tool:,apple:,codesign: -s -k "$password" "$dir/signing.keychain-db" >/dev/null
# create-keychain adds it to the search list; put the list back as it was.
security list-keychains -d user -s $before
openssl x509 -in "$work/cert.pem" -noout -fingerprint -sha1 | sed 's/.*=//; s/://g' > "$dir/fingerprint"
echo "Set up in $dir"
