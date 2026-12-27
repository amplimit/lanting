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
#   - refuses /var/lib/lanting/packs, or /var/lib/lanting, when it is
#     writable by others than root or a link;
#   - refuses an archive with a path out of it, a symbolic link or a hard
#     link, writing nothing;
#   - leaves nothing when the installer fails on a first install;
#   - refuses to go on while a cgroup left by a lanting pack that is gone
#     has a process in it, naming it and how to kill it, and removes such a
#     cgroup once it is empty;
#   - stopped by SIGTERM while the installer runs, puts the pack back
#     (nothing installed, no stage left), kills every process the installer
#     started (one in the background and one that left by setsid -f too)
#     and removes its cgroup; the next run finds nothing to see to;
#   - installs it with --unsigned-ok --yes: the files root's in
#     /var/lib/lanting/packs/demo, the installer run in a cgroup, the record
#     0644 root's, with installed_by, the signature unsigned and
#     /opt/lanting/demo owned;
#   - lists it;
#   - refuses another run while one holds the lock;
#   - updates it from a newer file, keeping the settings file the operator
#     changed, its installer run with umask 0022 and an environment of its
#     own, a process it left running by setsid -f killed with a warning, and
#     refuses the same version again;
#   - puts the version before back, in one exchange, when the installer of
#     an update fails;
#   - removes it: the uninstaller run, the record, its files and
#     /opt/lanting/demo gone.
#
# Exit codes: 0 ok; 2 a step or an assertion failed.

set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
FIXTURE="$ROOT_DIR/crates/lanting-cli/tests/fixtures/packs"
RECORD=/etc/lanting/packs/demo.toml
PACKS=/var/lib/lanting/packs
FILES="$PACKS/demo"
MOUNT=/opt/lanting/demo
LOG=/var/tmp/lanting-pack-demo.log
SEEN=/var/tmp/lanting-pack-demo.env
# Touched by an installer once it runs, and by what it starts if that
# outlives it.
STARTED=/var/tmp/lanting-pack-demo.started
LATE=/var/tmp/lanting-pack-demo.late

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

# `nothing_installed`: no record, no files of the demo, no mount.
nothing_installed() {
    [ ! -e "$RECORD" ] && [ ! -e "$FILES" ] && [ ! -e "$MOUNT" ] || die "something was installed"
}

# `demo_at <version> <setup edit>`: the demo pack at <version>, as an
# archive in $work/made (apart from the signed archive in $work, which an
# archive of the same version would otherwise replace); <setup edit> is a
# sed script run on its setup.sh.
demo_at() {
    local dir="$work/build/lanting-pack-demo-$1"
    rm -rf "$dir"
    mkdir -p "$dir" "$work/made"
    cp "$FIXTURE/demo/"* "$dir/"
    sed -i "s/^version = \"0.1.0\"$/version = \"$1\"/" "$dir/pack.toml"
    sed -i "$2" "$dir/setup.sh"
    tar -C "$work/build" -czf "$work/made/lanting-pack-demo-$1.tar.gz" "lanting-pack-demo-$1"
    printf '%s' "$work/made/lanting-pack-demo-$1.tar.gz"
}

# `no_cgroup_left`: no cgroup of a pack's script is left.
no_cgroup_left() {
    if ls -d /sys/fs/cgroup/lanting-pack-* >/dev/null 2>&1; then
        ls -d /sys/fs/cgroup/lanting-pack-* >&2
        die "a cgroup of a pack's script was left"
    fi
}

# `clean <file>`: <file>, the output of a run, says of nothing left by a run
# before it, and that the installer ran in a cgroup.
clean() {
    ! grep -q 'stopped before it finished\|has no record\|cgroup cannot be made' "$1" \
        || { cat "$1" >&2; die "not a clean run"; }
}

[ $# -eq 1 ] || die "usage: $0 <lanting>"
[ "$(id -u)" = 0 ] || die "run it as root"
if [ "${CI:-}" != true ] && [ "${LANTING_E2E_THROWAWAY:-}" != 1 ]; then
    die "only on a machine to throw away, with CI=true or LANTING_E2E_THROWAWAY=1"
fi
[ ! -e /etc/lanting/packs ] && [ ! -e "$PACKS" ] && [ ! -e "$MOUNT" ] \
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
rm -f "$LOG" "$SEEN"

log "not root: refused"
fails "$out" setpriv --reuid=65534 --regid=65534 --clear-groups "$lanting" pack install \
    "$signed" --unsigned-ok --yes
says "$out" "run it as root (sudo lanting pack install)"
ok "refused to a user who is not root"

log "signed with a key this Lanting does not trust: refused without --unsigned-ok"
fails "$out" "$lanting" pack install "$signed" --yes
says "$out" "which is not one Lanting trusts"
says "$out" "--unsigned-ok"
nothing_installed
ok "refused without --unsigned-ok"

log "nobody to ask and no --yes: refused"
fails "$out" "$lanting" pack install "$signed" --unsigned-ok
says "$out" "pass --yes to agree"
nothing_installed
[ ! -e "$LOG" ] || die "an installer ran"
ok "asks before installing"

log "where the packs' files are kept, writable by others or a link: refused"
[ "$(stat -c '%a %U' "$PACKS")" = "755 root" ] || die "$PACKS is $(stat -c '%a %U' "$PACKS")"
for dir in "$PACKS" /var/lib/lanting; do
    for mode in 775 757; do
        chmod "$mode" "$dir"
        fails "$out" "$lanting" pack install "$signed" --unsigned-ok --yes
        says "$out" "$dir is writable by others than root"
        chmod 755 "$dir"
    done
done
mkdir "$work/elsewhere"
mv "$PACKS" "$work/packs"
ln -s "$work/elsewhere" "$PACKS"
fails "$out" "$lanting" pack install "$signed" --unsigned-ok --yes
says "$out" "$PACKS is a link"
[ -z "$(ls -A "$work/elsewhere")" ] || die "something was written through the link"
rm "$PACKS"
mv "$work/packs" "$PACKS"
nothing_installed
[ ! -e "$LOG" ] || die "an installer ran"
ok "refused unless only root writes them"

log "an archive with a path out of it, a symbolic link or a hard link: refused"
python3 - "$work" "$FIXTURE/demo/pack.toml" <<'EOF'
import io, sys, tarfile
work, manifest = sys.argv[1], open(sys.argv[2], 'rb').read()
def make(name, extra):
    with tarfile.open(f"{work}/{name}.tar.gz", "w:gz") as tar:
        info = tarfile.TarInfo("pack.toml")
        info.size = len(manifest)
        tar.addfile(info, io.BytesIO(manifest))
        tar.addfile(extra, io.BytesIO(b"x") if extra.type == tarfile.REGTYPE else None)
out = tarfile.TarInfo("../../../../etc/lanting-e2e-evil")
out.size = 1
make("out", out)
link = tarfile.TarInfo("SKILL.md")
link.type, link.linkname = tarfile.SYMTYPE, "/etc/shadow"
make("symlink", link)
hard = tarfile.TarInfo("SKILL.md")
hard.type, hard.linkname = tarfile.LNKTYPE, "pack.toml"
make("hardlink", hard)
EOF
for bad in out symlink hardlink; do
    fails "$out" "$lanting" pack install "$work/$bad.tar.gz" --unsigned-ok --yes
    case "$bad" in
        out) says "$out" "leads out of it" ;;
        *) says "$out" "no links or devices" ;;
    esac
done
[ ! -e /etc/lanting-e2e-evil ] || die "a path out of the archive was written"
[ -z "$(find "$PACKS" -mindepth 1 -maxdepth 1 ! -name .lanting-pack.flock)" ] \
    || { ls -la "$PACKS" >&2; die "something was left in $PACKS"; }
nothing_installed
ok "an archive with a way out is refused"

log "installer fails on a first install: nothing left"
failing="$(demo_at 0.1.0 's/^set -eu$/set -eu\nDEMO_FAIL=1/')"
fails "$out" "$lanting" pack install "$failing" --unsigned-ok --yes
says "$out" "demo is not installed"
nothing_installed
no_cgroup_left
ok "a failed installer leaves nothing"

log "a cgroup left by a lanting pack that is gone: refused while a process is in it, removed once empty"
# By pid and start time, of a run that is not there.
left=/sys/fs/cgroup/lanting-pack-4194303-1-0
mkdir "$left"
sleep 300 &
sleeper=$!
echo "$sleeper" >"$left/cgroup.procs"
fails "$out" "$lanting" pack remove demo --yes
says "$out" "$left still has pid $sleeper in it"
says "$out" "echo 1 | sudo tee $left/cgroup.kill"
kill -0 "$sleeper" || die "the process in the cgroup was killed"
echo 1 >"$left/cgroup.kill"
wait "$sleeper" || true
for _ in $(seq 50); do
    [ -z "$(cat "$left/cgroup.procs")" ] && break
    sleep 0.1
done
fails "$out" "$lanting" pack remove demo --yes
says "$out" "removed the empty cgroup $left"
says "$out" "demo is not installed"
[ ! -e "$left" ] || die "the empty cgroup was left"
no_cgroup_left
ok "a cgroup left with a process in it refused, an empty one removed"

log "SIGTERM while the installer runs: put back, nothing of the installer left running"
rm -f "$STARTED" "$LATE".*
slow="$(demo_at 0.1.0 "s|^set -eu\$|set -eu\nmkdir -p $MOUNT\n\
(sleep 3; touch $LATE.background) \&\n\
setsid -f sh -c 'sleep 3; touch $LATE.setsid'\n\
touch $STARTED\nsleep 60|")"
"$lanting" pack install "$slow" --unsigned-ok --yes >"$out" 2>&1 </dev/null &
running=$!
for _ in $(seq 100); do
    [ -e "$STARTED" ] && break
    sleep 0.1
done
[ -e "$STARTED" ] || { cat "$out" >&2; die "the installer did not start"; }
ls -d /sys/fs/cgroup/lanting-pack-* >/dev/null 2>&1 || die "the installer runs in no cgroup"
kill -TERM "$running"
if wait "$running"; then
    cat "$out" >&2
    die "succeeded though stopped"
fi
says "$out" "lanting pack got SIGTERM: its installer setup.sh was stopped, with every process it started"
says "$out" "demo is not installed: its files are removed, no record is written"
nothing_installed
[ -z "$(find "$PACKS" -mindepth 1 -maxdepth 1 ! -name .lanting-pack.flock)" ] \
    || { ls -la "$PACKS" >&2; die "something was left in $PACKS"; }
no_cgroup_left
sleep 4
for late in background setsid; do
    [ ! -e "$LATE.$late" ] || die "a process the installer started ($late) outlived it"
done
ok "stopped by SIGTERM: put back, every process of the installer killed"

log "install"
SUDO_USER=pack-e2e "$lanting" pack install "$signed" --unsigned-ok --yes >"$out" 2>&1 \
    || { cat "$out" >&2; die "install failed"; }
clean "$out"
no_cgroup_left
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
flock "$PACKS/.lanting-pack.flock" sleep 6 &
holder=$!
sleep 1
fails "$out" "$lanting" pack remove demo --yes
says "$out" "try again"
wait "$holder"
[ -e "$RECORD" ] || die "removed while another held the lock"
ok "turned away while the lock is held"

log "update from a newer file, keeping the settings, the installer's environment its own"
printf 'level=4\n' >"$MOUNT/settings.conf"
rm -f "$LATE".*
newer="$(demo_at 0.2.0 "s|^set -eu\$|set -eu\n{ umask; env; } >$SEEN\n\
setsid -f sh -c 'sleep 3; touch $LATE.daemon'|")"
umask 0077
env LANTING_E2E_LEAK=1 "$lanting" pack install "$newer" --unsigned-ok --yes >"$out" 2>&1 \
    || { cat "$out" >&2; die "update failed"; }
umask 0022
clean "$out"
says "$out" "Kept as they are: /opt/lanting/demo/settings.conf"
says "$out" "its installer setup.sh left processes running"
no_cgroup_left
sleep 4
[ ! -e "$LATE.daemon" ] || die "a process the installer left running outlived it"
grep -qx 'version = "0.2.0"' "$RECORD" || { cat "$RECORD" >&2; die "not updated"; }
[ "$(cat "$MOUNT/VERSION")" = "0.2.0" ] || die "the installer of 0.2.0 did not run"
[ "$(cat "$MOUNT/settings.conf")" = "level=4" ] || die "the settings were not kept"
grep -q 'version = "0.2.0"' "$FILES/pack.toml" || die "the files are not 0.2.0's"
[ "$(head -n 1 "$SEEN")" = 0022 ] || { cat "$SEEN" >&2; die "the installer's umask"; }
grep -qx 'PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin' "$SEEN" \
    || { cat "$SEEN" >&2; die "the installer's PATH"; }
grep -qx 'HOME=/root' "$SEEN" || { cat "$SEEN" >&2; die "the installer's HOME"; }
! grep -q 'LANTING_E2E_LEAK\|SUDO_\|CI=' "$SEEN" \
    || { cat "$SEEN" >&2; die "the environment of lanting pack reached the installer"; }
fails "$out" "$lanting" pack install "$newer" --unsigned-ok --yes
says "$out" "installed already"
ok "updated, the settings kept, the installer's environment its own"

log "an update whose installer fails: the version before back"
failing="$(demo_at 0.3.0 's/^set -eu$/set -eu\nDEMO_FAIL=1/')"
fails "$out" "$lanting" pack install "$failing" --unsigned-ok --yes
says "$out" "demo is not updated: the files of the version before are back"
grep -qx 'version = "0.2.0"' "$RECORD" || { cat "$RECORD" >&2; die "the record is not 0.2.0's"; }
grep -q 'version = "0.2.0"' "$FILES/pack.toml" || die "the files of 0.2.0 are not back"
[ "$(cat "$MOUNT/settings.conf")" = "level=4" ] || die "the settings were not kept"
[ -z "$(find "$PACKS" -mindepth 1 -maxdepth 1 ! -name demo ! -name .lanting-pack.flock)" ] \
    || { ls -la "$PACKS" >&2; die "something was left in $PACKS"; }
ok "the version before is back"

log "remove"
"$lanting" pack remove demo --yes >"$out" 2>&1 || { cat "$out" >&2; die "remove failed"; }
says "$out" "system packages its installer added stay"
grep -qx 'removed' "$LOG" || die "the uninstaller did not run"
nothing_installed
no_cgroup_left
ok "removed"

rm -f "$LOG" "$SEEN" "$STARTED" "$LATE".*
log "all passed"
