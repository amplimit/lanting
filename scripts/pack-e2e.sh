#!/usr/bin/env bash
# scripts/pack-e2e.sh - `lanting pack` end to end (issue #520), as root, with
# the demo pack of crates/lanting-cli/tests/fixtures/packs.
#
#   pack-e2e.sh <lanting>   the lanting binary to run, as root, on a machine
#                           to throw away: only with CI=true or
#                           LANTING_E2E_THROWAWAY=1, and never where a pack
#                           is installed, as it writes /etc/lanting/packs,
#                           /var/lib/lanting/packs and /opt/lanting/demo.
#
# It checks that `lanting pack`:
#   - is refused to a user who is not root;
#   - refuses the signed fixture, whose key this Lanting does not trust,
#     without --unsigned-ok, and asks before installing (no --yes, no
#     terminal: refused);
#   - installs it with --unsigned-ok --yes: the files root's in
#     /var/lib/lanting/packs/demo, the installer run, the record 0644 root's,
#     with installed_by, the signature unsigned and /opt/lanting/demo owned;
#   - lists it;
#   - refuses another run while one holds the lock;
#   - updates it from a newer file, keeping the settings file the operator
#     changed, and refuses the same version again;
#   - removes it: the uninstaller run, the record, its files and
#     /opt/lanting/demo gone;
#   - leaves nothing when the installer fails on a first install.
#
# Exit codes: 0 ok; 2 a step or an assertion failed.

set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
FIXTURE="$ROOT_DIR/crates/lanting-cli/tests/fixtures/packs"
RECORD=/etc/lanting/packs/demo.toml
FILES=/var/lib/lanting/packs/demo
MOUNT=/opt/lanting/demo
LOG=/var/tmp/lanting-pack-demo.log

log() { printf '>> %s\n' "$*" >&2; }
ok()  { printf 'ok %s\n' "$*" >&2; }
die() { printf 'FAIL %s\n' "$*" >&2; exit 2; }

# `fails <file> <command...>`: the command fails, its output in <file>.
fails() {
    local out="$1"
    shift
    if "$@" >"$out" 2>&1 </dev/null; then
        cat "$out" >&2
        die "succeeded: $*"
    fi
}

# `says <file> <text>`: <file> has <text>.
says() {
    grep -qF -- "$2" "$1" || { cat "$1" >&2; die "no \"$2\" in the output"; }
}

[ $# -eq 1 ] || die "usage: $0 <lanting>"
[ "$(id -u)" = 0 ] || die "run it as root"
if [ "${CI:-}" != true ] && [ "${LANTING_E2E_THROWAWAY:-}" != 1 ]; then
    die "only on a machine to throw away, with CI=true or LANTING_E2E_THROWAWAY=1"
fi
[ ! -e /etc/lanting/packs ] && [ ! -e /var/lib/lanting/packs ] && [ ! -e "$MOUNT" ] \
    || die "packs are installed here already"

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
chmod 755 "$work"
install -m 755 "$1" "$work/lanting"
lanting="$work/lanting"
cp "$FIXTURE/lanting-pack-demo-0.1.0.tar.gz" "$FIXTURE/lanting-pack-demo-0.1.0.tar.gz.minisig" \
    "$work/"
signed="$work/lanting-pack-demo-0.1.0.tar.gz"
out="$work/out"
rm -f "$LOG"

log "not root: refused"
fails "$out" setpriv --reuid=65534 --regid=65534 --clear-groups "$lanting" pack install \
    "$signed" --unsigned-ok --yes
says "$out" "run it as root (sudo lanting pack install)"
ok "refused to a user who is not root"

log "signed with a key this Lanting does not trust: refused without --unsigned-ok"
fails "$out" "$lanting" pack install "$signed" --yes
says "$out" "no release key yet"
says "$out" "--unsigned-ok"
[ ! -e "$RECORD" ] && [ ! -e "$FILES" ] || die "something was installed"
ok "refused without --unsigned-ok"

log "nobody to ask and no --yes: refused"
fails "$out" "$lanting" pack install "$signed" --unsigned-ok
says "$out" "pass --yes to agree"
[ ! -e "$RECORD" ] && [ ! -e "$LOG" ] || die "something was installed"
ok "asks before installing"

log "installer fails on a first install: nothing left"
fails "$out" env DEMO_FAIL=1 "$lanting" pack install "$signed" --unsigned-ok --yes
says "$out" "demo is not installed"
[ ! -e "$RECORD" ] && [ ! -e "$FILES" ] && [ ! -e "$MOUNT" ] || die "something was left"
ok "a failed installer leaves nothing"

log "install"
SUDO_USER=pack-e2e "$lanting" pack install "$signed" --unsigned-ok --yes >"$out" 2>&1 \
    || { cat "$out" >&2; die "install failed"; }
says "$out" "Signature: NOT VERIFIED"
says "$out" "Runs as root now: setup.sh"
says "$out" "Seen read-only in every agent's sandbox: /opt/lanting/demo"
[ "$(stat -c '%a %U' "$RECORD")" = "644 root" ] || die "the record is $(stat -c '%a %U' "$RECORD")"
[ "$(stat -c '%U' "$FILES/pack.toml")" = root ] || die "the pack's files are not root's"
[ "$(stat -c '%a %U' /etc/lanting/packs)" = "755 root" ] \
    || die "/etc/lanting/packs is $(stat -c '%a %U' /etc/lanting/packs)"
grep -qx 'installed_by = "pack-e2e"' "$RECORD" || { cat "$RECORD" >&2; die "installed_by"; }
grep -qx 'owned_mounts = \["/opt/lanting/demo"\]' "$RECORD" || { cat "$RECORD" >&2; die "owned_mounts"; }
grep -qx 'kind = "unsigned"' "$RECORD" || { cat "$RECORD" >&2; die "signature"; }
grep -qx 'version = "0.1.0"' "$RECORD" || { cat "$RECORD" >&2; die "version"; }
[ "$(cat "$MOUNT/settings.conf")" = "level=1" ] || die "the installer did not run"
grep -qx 'installed 0.1.0' "$LOG" || die "the installer did not log"
ok "installed, recorded and owned"

log "list"
"$lanting" pack list >"$out" 2>&1 || { cat "$out" >&2; die "list failed"; }
says "$out" "demo"
says "$out" "file $signed"
says "$out" "unsigned"
ok "listed"

log "one lanting pack at a time"
flock /var/lib/lanting/packs/.lanting-pack.flock sleep 6 &
holder=$!
sleep 1
fails "$out" "$lanting" pack remove demo --yes
says "$out" "try again"
wait "$holder"
[ -e "$RECORD" ] || die "removed while another held the lock"
ok "turned away while the lock is held"

log "update from a newer file, keeping the settings"
printf 'level=4\n' >"$MOUNT/settings.conf"
mkdir "$work/lanting-pack-demo-0.2.0"
cp "$FIXTURE/demo/"* "$work/lanting-pack-demo-0.2.0/"
sed -i 's/^version = "0.1.0"$/version = "0.2.0"/' "$work/lanting-pack-demo-0.2.0/pack.toml"
tar -C "$work" -czf "$work/lanting-pack-demo-0.2.0.tar.gz" lanting-pack-demo-0.2.0
"$lanting" pack install "$work/lanting-pack-demo-0.2.0.tar.gz" --unsigned-ok --yes >"$out" 2>&1 \
    || { cat "$out" >&2; die "update failed"; }
says "$out" "Kept as they are: /opt/lanting/demo/settings.conf"
grep -qx 'version = "0.2.0"' "$RECORD" || { cat "$RECORD" >&2; die "not updated"; }
[ "$(cat "$MOUNT/VERSION")" = "0.2.0" ] || die "the installer of 0.2.0 did not run"
[ "$(cat "$MOUNT/settings.conf")" = "level=4" ] || die "the settings were not kept"
grep -q 'version = "0.2.0"' "$FILES/pack.toml" || die "the files are not 0.2.0's"
fails "$out" "$lanting" pack install "$work/lanting-pack-demo-0.2.0.tar.gz" --unsigned-ok --yes
says "$out" "installed already"
ok "updated, the settings kept"

log "remove"
"$lanting" pack remove demo --yes >"$out" 2>&1 || { cat "$out" >&2; die "remove failed"; }
says "$out" "system packages its installer added stay"
grep -qx 'removed' "$LOG" || die "the uninstaller did not run"
[ ! -e "$RECORD" ] && [ ! -e "$FILES" ] && [ ! -e "$MOUNT" ] || die "something was left"
ok "removed"

rm -f "$LOG"
log "all passed"
