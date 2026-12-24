#!/bin/sh
# Installs the demo pack: /opt/lanting/demo, its settings file as shipped.
# PACK_TEST_ROOT stands in for / in lanting-cli's tests; DEMO_FAIL makes it
# fail once it has made its directory.
set -eu
root="${PACK_TEST_ROOT:-}"
version=$(sed -n 's/^version = "\(.*\)"$/\1/p' pack.toml)
mkdir -p "$root/opt/lanting/demo"
if [ -n "${DEMO_FAIL:-}" ]; then
    echo "setup.sh: failing, as DEMO_FAIL asks" >&2
    exit 1
fi
printf '%s\n' "$version" > "$root/opt/lanting/demo/VERSION"
printf 'level=1\n' > "$root/opt/lanting/demo/settings.conf"
printf 'installed %s\n' "$version" >> "${root:-/var/tmp}/lanting-pack-demo.log"
