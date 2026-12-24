#!/bin/sh
# Removes the demo pack. Its directory, /opt/lanting/demo, is deleted by
# `lanting pack remove` itself; this only says it ran.
set -eu
root="${PACK_TEST_ROOT:-}"
printf 'removed\n' >> "${root:-/var/tmp}/lanting-pack-demo.log"
