#!/usr/bin/env bash
# scripts/update-e2e.sh - update Lanting from the dashboard's API, end to end
# (issue #501), on a machine that runs the gateway as the systemd unit
# `lanting`, against a stand-in for GitHub's releases.
#
#   build <dir>   as the user who builds: this checkout as version A, and
#                 again with the patch version one higher as version B,
#                 both with the `e2e` feature of lanting-cli and
#                 lanting-gateway (which reads LANTING_TEST_RELEASES). Then
#                 releases B and C as GitHub serves them, under
#                 <dir>/releases. C has a lanting-gateway that exits at once,
#                 and B's other binaries with a byte added at the end (they
#                 still run), so that each differs from B's.
#   run <dir>     as root, on a machine to throw away: only with CI=true or
#                 LANTING_E2E_THROWAWAY=1, and never where
#                 /etc/lanting/lanting.env is or the unit lanting is loaded,
#                 as it overwrites Lanting's key, binaries, config, data and
#                 backups. Installs A with the reference unit, serves
#                 <dir>/releases on 127.0.0.1, and through the gateway's
#                 `listen` (where loopback is the operator):
#                 - checks: release B is found, newer, and so says
#                   `lanting update --check --json`;
#                 - refuses a release it did not find (409) and one of two
#                   starts sent together (409);
#                 - updates to B: succeeded, B answers, each binary in
#                   /usr/local/bin is B's, the backup and its note are in
#                   /root, the audit log has update.started, backup.made and
#                   update.finished, the unit lanting-update is gone;
#                 - updates to C, whose gateway does not start: rolled back,
#                   B answers, each binary is B's again, the audit log has
#                   backup.made and update.finished (rolled_back);
#                 - with backups_kept = 2 (hot-reloaded), three backups leave
#                   the newest two, the others removed with their notes;
#                 - with update_from_dashboard = false, start and backup are
#                   403 and the components are not checked.
#
# The release archive is named as the musl release's (archive_for), but holds
# the binaries built here: nothing checks how they were linked.
#
# Exit codes: 0 ok; 2 a step or an assertion failed.

set -euo pipefail

readonly GATEWAY_URL="http://127.0.0.1:8080"
readonly RELEASES_PORT="${LANTING_E2E_RELEASES_PORT:-18765}"
readonly RELEASES_URL="http://127.0.0.1:$RELEASES_PORT"
readonly ARCHIVE="lanting-$(uname -m)-unknown-linux-musl.tar.gz"
readonly BINS=(lanting lanting-gateway lanting-runtime lanting-init)
readonly FEATURES="lanting-cli/e2e,lanting-gateway/e2e"
readonly AGE_KEY="update-e2e-passphrase"
readonly CONFIG="/root/.config/lanting/config.toml"
readonly STATE="/root/.local/share/lanting/update/state.json"

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"

log() { printf '>> %s\n' "$*" >&2; }
ok()  { printf 'ok %s\n' "$*" >&2; }
die() { printf 'FAIL %s\n' "$*" >&2; exit 2; }

workspace_version() {
    sed -n '/^\[workspace\.package\]/,/^\[/s/^version = "\(.*\)"$/\1/p' "$ROOT_DIR/Cargo.toml"
}

next_patch() {
    awk -F. '{ printf "%d.%d.%d", $1, $2, $3 + 1 }' <<<"$1"
}

# Set the version of the workspace's own packages from $1 to $2: the
# workspace's, its internal crates' in [workspace.dependencies], and theirs in
# Cargo.lock (a `version` line right after a `name = "lanting-..."` line).
set_version() {
    local from=$1 to=$2
    sed -i \
        -e "/^\[workspace\.package\]/,/^\[/s/^version = \"$from\"$/version = \"$to\"/" \
        -e "/^lanting-[a-z]* = {/s/version = \"$from\"/version = \"$to\"/" \
        "$ROOT_DIR/Cargo.toml"
    awk -v from="$from" -v to="$to" '
        lanting && $0 == "version = \"" from "\"" { print "version = \"" to "\""; lanting = 0; next }
        { lanting = ($0 ~ /^name = "lanting-/); print }' \
        "$ROOT_DIR/Cargo.lock" >"$ROOT_DIR/Cargo.lock.next"
    mv "$ROOT_DIR/Cargo.lock.next" "$ROOT_DIR/Cargo.lock"
}

# Build the binaries with the e2e feature into $1 (stripped, to keep the
# release archive and the disk preflight small) and check they say $2.
build_into() {
    local dir=$1 version=$2
    (cd "$ROOT_DIR" && cargo build --locked --bins --features "$FEATURES")
    mkdir -p "$dir"
    for bin in "${BINS[@]}"; do
        install -m 0755 "$ROOT_DIR/target/debug/$bin" "$dir/$bin"
        strip "$dir/$bin"
    done
    [ "$("$dir/lanting" --version)" = "lanting $version" ] \
        || die "$dir/lanting says $("$dir/lanting" --version), not lanting $version"
    for bin in lanting lanting-gateway; do
        grep -qa LANTING_TEST_RELEASES "$dir/$bin" || die "$dir/$bin was built without the e2e feature"
    done
    ok "built $version into $dir"
}

# A release's files as GitHub serves them: $1's binaries in $2.
package() {
    local from=$1 to=$2
    mkdir -p "$to"
    tar -czf "$to/$ARCHIVE" -C "$from" "${BINS[@]}"
    (cd "$to" && sha256sum "$ARCHIVE" >"$ARCHIVE.sha256")
}

# What GitHub's API says of release $1 as the latest.
release_json() {
    jq -n --arg tag "v$1" '{
        tag_name: $tag, name: $tag, draft: false, prerelease: false,
        body: ("Release " + $tag + " of the update end-to-end test."),
        html_url: ("https://github.com/amplimit/lanting/releases/tag/" + $tag),
        published_at: "2026-12-19T00:00:00Z"}'
}

build() {
    local out=$1
    command -v jq >/dev/null 2>&1 || die "jq is required"
    git -C "$ROOT_DIR" diff --quiet -- Cargo.toml Cargo.lock \
        || die "Cargo.toml or Cargo.lock has changes; the build changes the version in them"
    mkdir -p "$out"
    out="$(cd "$out" && pwd)"
    rm -rf "${out:?}/a" "${out:?}/b" "${out:?}/c" "${out:?}/releases"

    local a b c members changed
    a="$(workspace_version)"
    b="$(next_patch "$a")"
    c="$(next_patch "$b")"
    members="$(cd "$ROOT_DIR" && cargo metadata --locked --no-deps --format-version 1 | jq '.packages | length')"
    log "A = $a, B = $b, C = $c ($members packages in the workspace)"

    build_into "$out/a" "$a"

    trap 'git -C "$ROOT_DIR" checkout -- Cargo.toml Cargo.lock' EXIT
    set_version "$a" "$b"
    [ "$(workspace_version)" = "$b" ] || die "the workspace version was not set to $b"
    changed="$(git -C "$ROOT_DIR" diff --numstat -- Cargo.lock | awk '{ print $1 }')"
    [ "$changed" = "$members" ] \
        || die "Cargo.lock: ${changed:-0} lines changed, not one for each of the $members packages"
    build_into "$out/b" "$b"
    git -C "$ROOT_DIR" checkout -- Cargo.toml Cargo.lock
    trap - EXIT

    # C: a gateway that exits at once, and B's other binaries each with a
    # byte added after the end of the ELF file (which the loader does not
    # read), so that a rollback that left any of C's in place shows.
    mkdir -p "$out/c"
    printf '#!/bin/sh\nexit 1\n' >"$out/c/lanting-gateway"
    chmod 0755 "$out/c/lanting-gateway"
    for bin in lanting lanting-runtime lanting-init; do
        install -m 0755 "$out/b/$bin" "$out/c/$bin"
        printf '\n' >>"$out/c/$bin"
        ! cmp -s "$out/b/$bin" "$out/c/$bin" || die "$out/c/$bin is the same as B's"
    done
    [ "$("$out/c/lanting" --version)" = "lanting $b" ] \
        || die "C's lanting does not run as B's: $("$out/c/lanting" --version 2>&1 || true)"
    [ "$("$out/c/lanting-runtime" --version)" = "$("$out/b/lanting-runtime" --version)" ] \
        || die "C's lanting-runtime does not run as B's: $("$out/c/lanting-runtime" --version 2>&1 || true)"
    local init_b init_c
    init_b="$("$out/b/lanting-init" 2>&1 || printf ' (exit %s)' "$?")"
    init_c="$("$out/c/lanting-init" 2>&1 || printf ' (exit %s)' "$?")"
    [ "$init_c" = "$init_b" ] || die "C's lanting-init does not run as B's: $init_c, not $init_b"
    log "C's lanting, lanting-runtime and lanting-init differ from B's and run as they do"

    local downloads="$out/releases/amplimit/lanting/releases/download"
    package "$out/b" "$downloads/v$b"
    package "$out/c" "$downloads/v$c"
    mkdir -p "$out/releases/repos/amplimit/lanting/releases"
    release_json "$b" >"$out/latest-$b.json"
    release_json "$c" >"$out/latest-$c.json"
    printf 'A=%s\nB=%s\nC=%s\n' "$a" "$b" "$c" >"$out/versions"
    ls -lR "$out/releases" >&2
    ok "releases v$b and v$c are ready"
}

# --- run -------------------------------------------------------------------

WORK=""
SERVER_PID=""
CODE=""
BODY=""

# Ask the gateway: $1 method, $2 path, $3 JSON body. Sets CODE ("000" when it
# did not answer) and BODY.
api() {
    local method=$1 path=$2 data=${3-}
    local args=(-s -o "$WORK/body" -w '%{http_code}' --max-time 60 -X "$method")
    if [ -n "$data" ]; then
        args+=(-H 'Content-Type: application/json' --data "$data")
    fi
    : >"$WORK/body"
    CODE="$(curl "${args[@]}" "$GATEWAY_URL$path" || true)"
    [ -n "$CODE" ] || CODE=000
    BODY="$(cat "$WORK/body")"
}

# $1 must be the status of the last answer; $2 says what was asked.
expect() {
    [ "$CODE" = "$1" ] || die "$2: HTTP $CODE, not $1: $BODY"
}

# The last answer's body must hold jq filter $1; $2 says what it means.
holds() {
    jq -e "$1" >/dev/null <<<"$BODY" || die "$2: $(jq -c . <<<"$BODY" 2>/dev/null || printf '%s' "$BODY")"
}

serve_latest() {
    install -m 0644 "$OUT/latest-$1.json" "$OUT/releases/repos/amplimit/lanting/releases/latest"
}

wait_healthy() {
    local deadline=$((SECONDS + 120))
    while [ "$SECONDS" -lt "$deadline" ]; do
        curl -fs --max-time 5 -o /dev/null "$GATEWAY_URL/healthz" && return 0
        sleep 1
    done
    die "the gateway did not answer /healthz within 120 s"
}

# Each binary in /usr/local/bin must be release B's (as in $OUT/b), and
# lanting say it is B; $1 says when.
installed_b() {
    local when=$1 bin
    for bin in "${BINS[@]}"; do
        cmp -s "$OUT/b/$bin" "/usr/local/bin/$bin" || die "/usr/local/bin/$bin is not B's $when"
    done
    [ "$(/usr/local/bin/lanting --version)" = "lanting $B" ] \
        || die "/usr/local/bin/lanting says $(/usr/local/bin/lanting --version) $when, not lanting $B"
}

# run overwrites Lanting's key, binaries, config, data and backups: only on a
# machine to throw away, said so, where Lanting is not set up.
throwaway() {
    local doing="run installs Lanting as root over /usr/local/bin, /etc/lanting/lanting.env (its key), root's config and data, and removes backups in /root"
    if [ "${CI:-}" != true ] && [ "${LANTING_E2E_THROWAWAY:-}" != 1 ]; then
        die "$doing: only on a machine to throw away, with CI=true or LANTING_E2E_THROWAWAY=1"
    fi
    [ ! -e /etc/lanting/lanting.env ] \
        || die "/etc/lanting/lanting.env is there, so Lanting is set up here; $doing"
    local state
    state="$(systemctl show -p LoadState --value lanting.service 2>/dev/null || true)"
    [ "$state" = not-found ] \
        || die "the unit lanting is ${state:-unknown to systemctl}, so Lanting is set up here; $doing"
}

# The version /auth/info answers with, once the gateway answers.
answering() {
    wait_healthy
    curl -fs --max-time 10 "$GATEWAY_URL/auth/info" | jq -r .version
}

# Follow GET /settings/update/run until run $1 ends; its last state in BODY.
# The gateway restarts meanwhile: requests that fail are waited out.
follow() {
    local run_id=$1 seen="" now deadline=$((SECONDS + 600))
    while [ "$SECONDS" -lt "$deadline" ]; do
        api GET /settings/update/run
        if [ "$CODE" = 200 ] && [ "$(jq -r '.run.run_id // empty' <<<"$BODY")" = "$run_id" ]; then
            now="$(jq -r '"\(.run.effective) at \(.run.step)"' <<<"$BODY")"
            if [ "$now" != "$seen" ]; then
                log "  run ${run_id: -12}: $now"
                seen=$now
            fi
            case "$(jq -r .run.effective <<<"$BODY")" in
                succeeded | failed | rolled_back | interrupted)
                    jq -r '.run.log[]? | "     | " + .' <<<"$BODY" >&2
                    return 0
                    ;;
            esac
        elif [ "$CODE" != 200 ] && [ "$seen" != "HTTP $CODE" ]; then
            log "  run ${run_id: -12}: HTTP $CODE (the gateway restarts)"
            seen="HTTP $CODE"
        fi
        sleep 2
    done
    die "run $run_id did not end within 600 s"
}

# The unit of a run is collected once it ends.
unit_gone() {
    local state=""
    for _ in $(seq 1 60); do
        state="$(systemctl show -p LoadState --value lanting-update.service 2>/dev/null || true)"
        [ "$state" = "not-found" ] && return 0
        sleep 1
    done
    die "lanting-update.service is still $state a minute after its run ended"
}

# The audit entry $1 (an action) of run $2 in BODY, once the gateway has
# recorded it; the gateway that recorded it may have only just started.
audited() {
    local action=$1 run_id=$2 entry
    for _ in $(seq 1 60); do
        api GET "/me/audit-log?action_prefix=${action%%.*}.&limit=500"
        if [ "$CODE" = 200 ]; then
            entry="$(jq -c --arg a "$action" --arg r "$run_id" \
                '[.entries[] | select(.action == $a and .details.run_id == $r)] | first // empty' <<<"$BODY")"
            if [ -n "$entry" ]; then
                BODY=$entry
                return 0
            fi
        fi
        sleep 1
    done
    die "no $action of run $run_id in the audit log: $BODY"
}

# Set the top-level setting $1 to $2 in the gateway's config.
set_setting() {
    local key=$1 value=$2
    if grep -q "^$key[[:space:]]*=" "$CONFIG"; then
        sed -i "s/^$key[[:space:]]*=.*/$key = $value/" "$CONFIG"
    else
        sed -i "1i $key = $value" "$CONFIG"
    fi
}

diagnose() {
    printf '\n===== diagnostics =====\n' >&2
    for section in \
        "systemctl --no-pager status lanting lanting-update" \
        "journalctl --no-pager -o short-precise -u lanting -u lanting-update -n 400" \
        "cat $STATE" \
        "curl -s --max-time 10 $GATEWAY_URL/settings/update/run" \
        "curl -s --max-time 10 $GATEWAY_URL/settings/update" \
        "ls -la /root /root/.local/share/lanting/update /usr/local/bin" \
        "cat $CONFIG" \
        "cat $WORK/releases.log"; do
        printf '\n----- %s -----\n' "$section" >&2
        bash -c "$section" >&2 2>&1 || true
    done
}

on_exit() {
    local status=$?
    if [ "$status" -ne 0 ]; then
        diagnose
    fi
    if [ -n "$SERVER_PID" ]; then
        kill "$SERVER_PID" 2>/dev/null || true
    fi
    exit "$status"
}

run() {
    OUT="$(cd "$1" && pwd)"
    throwaway
    [ "$(id -u)" = 0 ] || die "run as root"
    [ -d /run/systemd/system ] || die "systemd does not run here"
    command -v jq >/dev/null 2>&1 || die "jq is required"
    command -v python3 >/dev/null 2>&1 || die "python3 is required"
    # shellcheck disable=SC1091
    . "$OUT/versions"
    WORK="$(mktemp -d)"
    trap on_exit EXIT
    local started=$SECONDS

    log "installing $A with the reference unit"
    # GitHub's runner image leaves /usr/local/bin writable by everyone
    # (0777); the gateway rightly runs no lanting from such a directory as
    # root (cli_unsafe). A server's is root's alone.
    if [ -n "$(find /usr/local/bin -maxdepth 0 -perm /022)" ]; then
        log "  /usr/local/bin is $(stat -c '%a %U' /usr/local/bin): made 0755, as on a server"
        chown root:root /usr/local/bin
        chmod 0755 /usr/local/bin
    fi
    for bin in "${BINS[@]}"; do
        install -m 0755 -o root -g root "$OUT/a/$bin" "/usr/local/bin/$bin"
    done
    install -D -m 0644 "$ROOT_DIR/contrib/systemd/lanting.service" \
        /usr/local/lib/systemd/system/lanting.service
    install -d -m 0700 -o root -g root /etc/lanting
    install -m 0600 -o root -g root /dev/null /etc/lanting/lanting.env
    printf "LANTING_AGE_KEY='%s'\nLANTING_TEST_RELEASES=%s\n" "$AGE_KEY" "$RELEASES_URL" \
        >/etc/lanting/lanting.env
    systemctl daemon-reload
    HOME=/root lanting setup --non-interactive >/dev/null

    log "serving releases at $RELEASES_URL"
    serve_latest "$B"
    python3 -m http.server "$RELEASES_PORT" --bind 127.0.0.1 --directory "$OUT/releases" \
        >"$WORK/releases.log" 2>&1 &
    SERVER_PID=$!
    for _ in $(seq 1 30); do
        curl -fs -o /dev/null "$RELEASES_URL/repos/amplimit/lanting/releases/latest" && break
        sleep 1
    done
    curl -fs -o /dev/null "$RELEASES_URL/repos/amplimit/lanting/releases/latest" \
        || die "the releases are not served"

    systemctl start lanting
    [ "$(answering)" = "$A" ] || die "the gateway does not answer as $A"
    ok "the gateway runs $A as the unit lanting"

    api GET /settings/update
    expect 200 "GET /settings/update"
    holds ".current == \"$A\"" "the gateway does not say it runs $A"
    holds '.dashboard.available == true' "the dashboard cannot start a run here"

    # --- check ---------------------------------------------------------------
    api POST /settings/update/check
    expect 200 "POST /settings/update/check"
    holds ".check.latest == \"v$B\" and .check.newer == true" "v$B is not found as newer"
    holds '.check.error == null' "the look for a release failed"
    for _ in $(seq 1 90); do
        holds '.check.components_pending | type == "boolean"' "no components_pending"
        jq -e '.check.components_pending' >/dev/null <<<"$BODY" || break
        sleep 1
        api GET /settings/update
    done
    holds '.check.components_pending == false' "the components are still being checked after 90 s"
    holds '.check.components_error == null' "lanting update --check --json failed"
    holds ".check.components[0] | .component == \"gateway\" and .installed == \"$A\" and .latest == \"v$B\" and .status == \"newer\"" \
        "lanting update --check --json does not say the gateway's v$B is newer"
    ok "v$B is found, newer, by the gateway and by lanting update --check --json"

    # --- refused starts --------------------------------------------------------
    api POST /settings/update/start '{"release": "v99.0.0", "confirm": true}'
    expect 409 "a start with a release the gateway did not find"
    ok "a release the gateway did not find is refused: $(jq -r .error <<<"$BODY" 2>/dev/null || printf '%s' "$BODY")"

    # Two starts sent together: one runs, the other is refused.
    log "updating to v$B: two starts sent together"
    local n pids=()
    for n in 1 2; do
        curl -s -o "$WORK/start$n" -w '%{http_code}' --max-time 60 -X POST \
            -H 'Content-Type: application/json' --data "{\"release\": \"v$B\", \"confirm\": true}" \
            "$GATEWAY_URL/settings/update/start" >"$WORK/code$n" &
        pids+=($!)
    done
    wait "${pids[@]}"
    local codes
    codes="$(sort "$WORK/code1" "$WORK/code2" | paste -sd' ')"
    [ "$codes" = "202 409" ] \
        || die "two starts sent together answered $codes, not 202 and 409: $(cat "$WORK/start1") $(cat "$WORK/start2")"
    local taken=1
    [ "$(cat "$WORK/code1")" = 202 ] || taken=2
    BODY="$(cat "$WORK/start$taken")"
    local run_b
    run_b="$(jq -r '.run.run_id // empty' <<<"$BODY")"
    [ -n "$run_b" ] || die "the start that was taken names no run: $BODY"
    n=$((3 - taken))
    ok "one start taken (run $run_b), the other refused: $(jq -r .error "$WORK/start$n" 2>/dev/null || cat "$WORK/start$n")"

    # The next look finds C: the gateway that starts after the update looks
    # a minute after it starts, and a look asked for is not made again within
    # two minutes, so C is served before then.
    serve_latest "$C"

    # --- update to B -------------------------------------------------------------
    local update_started=$SECONDS
    follow "$run_b"
    holds '.run.effective == "succeeded"' "the update to v$B did not succeed"
    holds ".run.op == \"update\" and .run.from == \"$A\" and .run.to == \"v$B\" and .run.gateway_updated == true" \
        "the run does not say it updated the gateway from $A to v$B"
    holds '.run.error == null' "the update says it failed"
    local backup_b
    backup_b="$(jq -r '.run.backup.path // empty' <<<"$BODY")"
    [ "$(answering)" = "$B" ] || die "the gateway does not answer as $B after the update"
    installed_b "after the update to v$B"
    ok "updated to $B in $((SECONDS - update_started)) s; the gateway answers as $B, and ${BINS[*]} are B's"

    case "$backup_b" in
        /root/lanting-backup-before-v"$B"-*.tar.gz) ;;
        *) die "the backup before the update is $backup_b, not /root/lanting-backup-before-v$B-*.tar.gz" ;;
    esac
    [ -f "$backup_b" ] || die "$backup_b is not there"
    [ -f "$backup_b.json" ] || die "$backup_b has no note"
    jq -e --arg a "$A" --arg b "v$B" \
        '.format == 1 and .kind == "before_update" and .for_release == $b and .lanting_version == $a and .incomplete == []' \
        "$backup_b.json" >/dev/null || die "the note of $backup_b says: $(cat "$backup_b.json")"
    ok "backed up first to $backup_b, with its note"

    audited update.started "$run_b"
    holds ".details.to == \"v$B\"" "update.started does not name v$B"
    audited backup.made "$run_b"
    holds ".details.trigger == \"update\" and .details.path == \"$backup_b\"" "backup.made does not name the update's backup"
    audited update.finished "$run_b"
    holds '.details.outcome == "succeeded"' "update.finished does not say succeeded"
    ok "audited: update.started, backup.made, update.finished (succeeded)"
    unit_gone
    ok "lanting-update.service is collected"

    # --- update to C, which does not start ---------------------------------------
    api POST /settings/update/check
    expect 200 "POST /settings/update/check on $B"
    holds ".current == \"$B\" and .check.latest == \"v$C\" and .check.newer == true" "v$C is not found as newer"
    log "updating to v$C, whose gateway exits at once"
    api POST /settings/update/start "{\"release\": \"v$C\", \"confirm\": true}"
    expect 202 "the start of the update to v$C"
    local run_c
    run_c="$(jq -r '.run.run_id // empty' <<<"$BODY")"
    [ -n "$run_c" ] || die "the start names no run: $BODY"
    update_started=$SECONDS
    follow "$run_c"
    holds '.run.effective == "rolled_back"' "the update to v$C was not rolled back"
    holds '.run.gateway_updated == false' "the run says the gateway runs v$C"
    local backup_c
    backup_c="$(jq -r '.run.backup.path // empty' <<<"$BODY")"
    [ "$(answering)" = "$B" ] || die "the gateway does not answer as $B after the rollback"
    installed_b "after the rollback from v$C"
    ok "the update to $C rolled back in $((SECONDS - update_started)) s; $B answers again, and ${BINS[*]} are B's again"
    case "$backup_c" in
        /root/lanting-backup-before-v"$C"-*.tar.gz) ;;
        *) die "the backup before the update to v$C is $backup_c, not /root/lanting-backup-before-v$C-*.tar.gz" ;;
    esac
    [ -f "$backup_c" ] || die "$backup_c is not there"
    audited backup.made "$run_c"
    holds ".details.trigger == \"update\" and .details.path == \"$backup_c\"" "backup.made does not name the update's backup"
    audited update.finished "$run_c"
    holds '.details.outcome == "rolled_back"' "update.finished does not say rolled_back"
    ok "audited: backup.made ($backup_c), update.finished (rolled_back)"
    unit_gone

    # --- backups kept --------------------------------------------------------------
    log "backups_kept = 2, then three backups"
    set_setting backups_kept 2
    for _ in $(seq 1 30); do
        api GET /settings/backups
        [ "$CODE" = 200 ] && jq -e '.keep == 2' >/dev/null <<<"$BODY" && break
        sleep 1
    done
    holds '.keep == 2' "backups_kept = 2 was not hot-reloaded"
    holds '.dir == "/root"' "the backups are not looked for in /root"
    holds "(.items | length) == 2 and ([.items[].path] | sort) == ([\"$backup_b\", \"$backup_c\"] | sort)" \
        "the backups there are not the two made before the updates"
    local before
    before="$(jq -r '[.items[].path] | join(" ")' <<<"$BODY")"
    log "  backups there: $before"

    local manual=() run_id i
    for i in 1 2 3; do
        sleep 1 # each backup's name holds the second it was made in
        api POST /settings/backups '{"confirm": true}'
        expect 202 "backup $i"
        run_id="$(jq -r '.run.run_id // empty' <<<"$BODY")"
        [ -n "$run_id" ] || die "backup $i names no run: $BODY"
        follow "$run_id"
        holds '.run.effective == "succeeded" and .run.op == "backup"' "backup $i did not succeed"
        manual+=("$(jq -r .run.backup.path <<<"$BODY")")
        if [ "$i" = 3 ]; then
            holds ".run.backup.pruned | index(\"${manual[0]}\") != null" \
                "the third backup did not remove the first"
        fi
        audited backup.made "$run_id"
        holds ".details.trigger == \"dashboard\" and .details.path == \"${manual[$((i - 1))]}\"" \
            "backup.made does not name backup $i"
        unit_gone
        ok "backup $i: ${manual[$((i - 1))]}"
    done
    api GET /settings/backups
    expect 200 "GET /settings/backups"
    holds ".items | length == 2" "not two backups kept"
    holds "[.items[].path] == [\"${manual[2]}\", \"${manual[1]}\"]" "the two kept are not the newest two"
    holds '[.items[].kind] == ["manual", "manual"]' "the kept backups are not the manual ones"
    local gone
    for gone in "${manual[0]}" $before; do
        [ ! -e "$gone" ] || die "$gone was not removed"
        [ ! -e "$gone.json" ] || die "$gone.json was not removed with its backup"
    done
    for i in 1 2; do
        [ -f "${manual[$i]}.json" ] || die "${manual[$i]} has no note"
        jq -e '.kind == "manual"' "${manual[$i]}.json" >/dev/null || die "${manual[$i]}.json is not a manual backup's note"
    done
    ok "the newest two backups are kept; the others are removed with their notes"

    # --- switched off ----------------------------------------------------------------
    log "update_from_dashboard = false"
    set_setting update_from_dashboard false
    for _ in $(seq 1 30); do
        api GET /settings/update
        [ "$CODE" = 200 ] && jq -e '.dashboard.enabled == false' >/dev/null <<<"$BODY" && break
        sleep 1
    done
    holds '.dashboard.enabled == false and .dashboard.available == false and .dashboard.reason == "disabled"' \
        "update_from_dashboard = false was not hot-reloaded"
    api POST /settings/update/start "{\"release\": \"v$C\", \"confirm\": true}"
    expect 403 "a start while switched off"
    api POST /settings/backups '{"confirm": true}'
    expect 403 "a backup while switched off"
    api POST /settings/update/check
    expect 200 "POST /settings/update/check while switched off"
    holds '.check.components == [] and .check.components_pending == false and .check.components_error != null' \
        "the components are checked while switched off"
    sleep 3
    api GET /settings/update
    holds '.check.components == [] and .check.components_pending == false' \
        "the components were checked while switched off"
    unit_gone
    ok "switched off: start and backup are 403, and nothing checks the components"

    ok "all done in $((SECONDS - started)) s"
}

case "${1:-}" in
    build) [ $# -eq 2 ] || die "usage: $0 build <dir>"; build "$2" ;;
    run) [ $# -eq 2 ] || die "usage: $0 run <dir>"; run "$2" ;;
    *) die "usage: $0 build <dir> | run <dir>" ;;
esac
