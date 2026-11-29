#!/bin/sh
# Build the isolated SQLCipher shell with its encrypted full-text index enabled.
set -eu
src=${1:?pass the pinned SQLCipher 4.5.6 source archive}
out=${2:-target/release/sqlcipher}
pin=e4a527e38e67090c1d2dc41df28270d16c15f7ca5210a3e7ec4c4b8fda36e28f
test "$(sha256sum "$src" | cut -f1 -d' ')" = "$pin"
out=$(realpath -m "$out")
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT HUP INT TERM
tar -xzf "$src" -C "$work"
cd "$work/sqlcipher-4.5.6"
CFLAGS="${CFLAGS:--O2} -DSQLITE_HAS_CODEC -DSQLITE_ENABLE_FTS5" \
    LIBS="${LIBS:--lcrypto}" ./configure --disable-shared --disable-readline --with-tempstore=yes
make -j "${SQLCIPHER_BUILD_JOBS:-3}" sqlcipher
./sqlcipher :memory: 'PRAGMA cipher_version; CREATE VIRTUAL TABLE f USING fts5(body);'
install -D -m755 sqlcipher "$out"
install -D -m644 LICENSE.md "$out.LICENSE"
