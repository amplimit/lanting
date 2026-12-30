#!/usr/bin/env bash
# scripts/chat-apps-e2e.sh - the gateway runs the adapters of the chat apps it
# keeps as systemd units (issue #519, step 4), installed with `lanting channel`
# (step 5), end to end, on a machine that runs the gateway as the systemd unit
# `lanting`.
#
#   run <dir>   as root, on a machine to throw away: only with CI=true or
#               LANTING_E2E_THROWAWAY=1, and never where
#               /etc/lanting/lanting.env is or the unit lanting is loaded, as
#               it overwrites Lanting's key, binaries, config and data. <dir>
#               holds the binaries built (target/debug). Installs them with
#               the reference unit. The adapter is a stand-in: a Python script
#               that speaks the managed protocol, run by a small binary built
#               here (the binary the unit runs must be the one installed),
#               packed as a release of lanting-channel-telegram is. Then,
#               through the gateway's `listen` (where loopback is the
#               operator):
#               - a chat app made before the adapter is installed is not run,
#                 and the answer says `sudo lanting channel install telegram`;
#                 its token may be shown then;
#               - `lanting channel install telegram --file` refuses a release
#                 older than managed mode (it fails --capabilities), and one not signed without
#                 --unsigned-ok; with it, puts the binary (root's, 0755) and
#                 the template unit in place and records them;
#               - once installed, the gateway runs it as
#                 lanting-channel-telegram@eu\x2dbot.service, as a user of
#                 its own, with what it is given in a file only root reads
#                 and an adapter token made anew; over the socket the adapter
#                 gets the bot token, says it is connected, and reaches
#                 /api/v1/channel/files; the token is not shown any more;
#               - the token shown before is refused (401); with the token now,
#                 a connection over TCP, or over the socket from root outside
#                 the unit, managed or not, and the files routes, are refused
#                 (403);
#               - a new adapter token restarts the instance with it;
#               - `lanting channel update telegram --file` installs a newer
#                 release, keeps the one before, and restarts the gateway's
#                 instance, not someone else's;
#               - paused, the instance stops and its file goes; resumed, it
#                 runs again; removed, it stops;
#               - an instance someone else started, of a chat app the gateway
#                 keeps, is left running, said to be foreign, and not
#                 stopped when that chat app is removed;
#               - `lanting channel remove telegram` is refused while the chat
#                 app is there; once it is gone, removes the binary and the
#                 template.
#
# Exit codes: 0 ok; 2 a step or an assertion failed.

set -euo pipefail

readonly GATEWAY_URL="http://127.0.0.1:8080"
readonly BINS=(lanting lanting-gateway lanting-runtime lanting-init)
readonly AGE_KEY="chat-apps-e2e-passphrase"
readonly CONFIG="/root/.config/lanting/config.toml"
readonly UNITS=/usr/local/lib/systemd/system
readonly ADAPTER=/usr/local/bin/lanting-channel-telegram
readonly TEMPLATE="$UNITS/lanting-channel-telegram@.service"
readonly RECORD=/etc/lanting/channels/telegram.toml
# What the stand-in's binary runs: root's, outside the release.
readonly SCRIPT=/usr/local/lib/lanting-e2e/adapter.py
readonly ENV_DIR=/run/lanting/channels
readonly SOCKET=/run/lanting/channel.sock
readonly BOT_TOKEN="e2e-bot-token-0123456789abcdef"
# The chat app's id holds a `-`, which systemd-escape writes as \x2d.
readonly ACCOUNT=eu-bot
readonly UNIT='lanting-channel-telegram@eu\x2dbot.service'
readonly FOREIGN='lanting-channel-telegram@by\x2dhand.service'
readonly ENV_FILE="$ENV_DIR/telegram/$ACCOUNT.env"
readonly STATE="/var/lib/lanting-channel-telegram/$ACCOUNT"

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"

log() { printf '>> %s\n' "$*" >&2; }
ok()  { printf 'ok %s\n' "$*" >&2; }
die() { printf 'FAIL %s\n' "$*" >&2; exit 2; }

WORK=""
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

# GET the chat app $1 until jq filter $2 holds of it, for up to $3 seconds
# (60 by default); $4 says what is waited for.
until_app() {
    local account=$1 filter=$2 within=${3:-60} what=$4
    local deadline=$((SECONDS + within))
    while [ "$SECONDS" -lt "$deadline" ]; do
        api GET "/settings/chat-apps/telegram/$account"
        if [ "$CODE" = 200 ] && jq -e "$filter" >/dev/null <<<"$BODY"; then
            return 0
        fi
        sleep 1
    done
    die "$what within $within s: HTTP $CODE $(jq -c . <<<"$BODY" 2>/dev/null || printf '%s' "$BODY")"
}

# Wait for $1 (a command) to succeed, for up to $2 seconds; $3 says what.
until_so() {
    local check=$1 within=$2 what=$3
    local deadline=$((SECONDS + within))
    while [ "$SECONDS" -lt "$deadline" ]; do
        if bash -c "$check" >/dev/null 2>&1; then
            return 0
        fi
        sleep 1
    done
    die "$what within $within s"
}

unit_is() {
    systemctl show -p ActiveState --value "$1"
}

invocation() {
    systemctl show -p InvocationID --value "$1"
}

wait_healthy() {
    until_so "curl -fs --max-time 5 -o /dev/null $GATEWAY_URL/healthz" 120 \
        "the gateway did not answer /healthz"
}

# The adapter run by root outside any unit, with the instance's environment
# and the options given (--tcp, --plain); prints why it was refused.
adapter_by_hand() {
    (
        set -a
        # shellcheck disable=SC1090
        . "$ENV_FILE"
        set +a
        timeout 30 python3 "$SCRIPT" --once "$@" 2>&1 >/dev/null
    ) || true
}

# The status of a request for a file to the gateway with token $1: over the
# socket with $2 = socket, over TCP else; $3 the method (GET by default).
files_status() {
    local token=$1 over=$2 method=${3:-GET} url
    local args=(-s -o /dev/null -w '%{http_code}' --max-time 30 -X "$method" -H "X-Adapter-Token: $token")
    if [ "$method" = POST ]; then
        url="/api/v1/channel/files?channel=telegram&account=$ACCOUNT&sender=s1&name=a.txt"
        args+=(--data x)
    else
        url="/api/v1/channel/files/00000000-0000-0000-0000-000000000000/x?channel=telegram&account=$ACCOUNT"
    fi
    if [ "$over" = socket ]; then
        curl "${args[@]}" --unix-socket "$SOCKET" "http://localhost$url" || true
    else
        curl "${args[@]}" "$GATEWAY_URL$url" || true
    fi
}

token_now() {
    sed -n 's/^LANTING_ADAPTER_TOKEN="\(.*\)"$/\1/p' "$ENV_FILE"
}

# A release of the stand-in at version $1 in directory $2, as the adapter's
# releases are: lanting-channel-telegram-<target>.tar.gz and its .sha256,
# unsigned. Its binary says the version, and with $3 = managed says
# {"managed":1} for --capabilities (otherwise it fails it, as an adapter
# older than managed mode does), and runs $SCRIPT as a child, so that the
# unit's process is the binary installed. Prints the archive's path.
release_of() {
    local version=$1 dir=$2 managed=0 archive
    [ "${3:-}" = managed ] && managed=1
    mkdir -p "$dir/bin"
    cat >"$dir/stub.c" <<'C'
#include <stdio.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>

int main(int argc, char **argv) {
    if (argc > 1 && strcmp(argv[1], "--version") == 0) {
        printf("lanting-channel-telegram %s\n", VERSION);
        return 0;
    }
    if (argc > 1 && strcmp(argv[1], "--capabilities") == 0) {
        if (!MANAGED) {
            fprintf(stderr, "error: unexpected argument '--capabilities' found\n");
            return 2;
        }
        printf("{\"managed\":1}\n");
        return 0;
    }
    pid_t pid = fork();
    if (pid < 0) {
        return 1;
    }
    if (pid == 0) {
        char *args[argc + 2];
        args[0] = "python3";
        args[1] = SCRIPT;
        for (int i = 1; i < argc; i++) {
            args[i + 1] = argv[i];
        }
        args[argc + 1] = NULL;
        execv("/usr/bin/python3", args);
        return 127;
    }
    int status = 0;
    if (waitpid(pid, &status, 0) < 0) {
        return 1;
    }
    return WIFEXITED(status) ? WEXITSTATUS(status) : 1;
}
C
    cc -O2 -DVERSION="\"$version\"" -DSCRIPT="\"$SCRIPT\"" -DMANAGED="$managed" -o "$dir/bin/lanting-channel-telegram" "$dir/stub.c"
    archive="$dir/lanting-channel-telegram-$(uname -m)-unknown-linux-musl.tar.gz"
    tar -czf "$archive" -C "$dir/bin" lanting-channel-telegram
    (cd "$dir" && sha256sum "$(basename "$archive")" >"$(basename "$archive").sha256")
    printf '%s\n' "$archive"
}

# The stand-in for a managed adapter: connects as the gateway says (its
# socket, or its TCP address with --tcp; not managed with --plain), writes
# each settings frame it is sent to $STATE_DIRECTORY/settings.json, asks for
# a file over the socket (the status in $STATE_DIRECTORY/files.status) and
# says it is connected; with --once, prints the first settings frame and
# exits.
write_adapter() {
    cat >"$1" <<'PY'
#!/usr/bin/python3
import base64, json, os, socket, struct, sys

env = os.environ


def connect():
    query = "/api/v1/channel?channel=%s&account=%s%s" % (
        env["LANTING_CHANNEL_ID"], env["LANTING_ACCOUNT_ID"],
        "" if "--plain" in sys.argv else "&managed=true")
    if "--tcp" in sys.argv:
        host = env["LANTING_GATEWAY"].split("://", 1)[1]
        name, port = host.rsplit(":", 1)
        s = socket.create_connection((name.strip("[]"), int(port)))
    else:
        host = "localhost"
        s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        s.connect(env["LANTING_GATEWAY_SOCKET"])
    key = base64.b64encode(os.urandom(16)).decode()
    s.sendall((
        "GET %s HTTP/1.1\r\nHost: %s\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n"
        "Sec-WebSocket-Key: %s\r\nSec-WebSocket-Version: 13\r\nX-Adapter-Token: %s\r\n\r\n"
        % (query, host, key, env["LANTING_ADAPTER_TOKEN"])).encode())
    return s


class Reader:
    def __init__(self, s):
        self.s, self.buf = s, b""

    def more(self):
        chunk = self.s.recv(65536)
        if not chunk:
            sys.exit("the gateway closed the connection")
        self.buf += chunk

    def take(self, n):
        while len(self.buf) < n:
            self.more()
        out, self.buf = self.buf[:n], self.buf[n:]
        return out

    def head(self):
        while b"\r\n\r\n" not in self.buf:
            self.more()
        head, self.buf = self.buf.split(b"\r\n\r\n", 1)
        return head.decode("latin-1")

    def frame(self):
        b0, b1 = self.take(2)
        n = b1 & 0x7F
        if n == 126:
            n = struct.unpack(">H", self.take(2))[0]
        elif n == 127:
            n = struct.unpack(">Q", self.take(8))[0]
        if b1 & 0x80:
            self.take(4)
        return b0 & 0x0F, self.take(n)


def send(s, op, data):
    mask = os.urandom(4)
    n = len(data)
    if n < 126:
        head = bytes([0x80 | op, 0x80 | n])
    elif n < 65536:
        head = bytes([0x80 | op, 0x80 | 126]) + struct.pack(">H", n)
    else:
        head = bytes([0x80 | op, 0x80 | 127]) + struct.pack(">Q", n)
    s.sendall(head + mask + bytes(b ^ mask[i % 4] for i, b in enumerate(data)))


def files_status():
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.connect(env["LANTING_GATEWAY_SOCKET"])
    s.sendall((
        "GET /api/v1/channel/files/00000000-0000-0000-0000-000000000000/x?channel=%s&account=%s "
        "HTTP/1.1\r\nHost: localhost\r\nX-Adapter-Token: %s\r\nConnection: close\r\n\r\n"
        % (env["LANTING_CHANNEL_ID"], env["LANTING_ACCOUNT_ID"],
           env["LANTING_ADAPTER_TOKEN"])).encode())
    status = Reader(s).head().split("\r\n", 1)[0].split(" ")[1]
    s.close()
    return status


def main():
    s = connect()
    r = Reader(s)
    status = r.head().split("\r\n", 1)[0]
    if status.split(" ")[1:2] != ["101"]:
        sys.exit("refused: " + status)
    while True:
        op, data = r.frame()
        if op == 8:
            sys.exit("the gateway ended the session")
        if op == 9:
            send(s, 10, data)
            continue
        if op != 1:
            continue
        frame = json.loads(data)
        if frame.get("kind") != "settings":
            continue
        if "--once" in sys.argv:
            print(json.dumps(frame))
            return
        state = env["STATE_DIRECTORY"]
        with open(os.path.join(state, "settings.next"), "w") as f:
            json.dump(frame, f)
        os.replace(os.path.join(state, "settings.next"), os.path.join(state, "settings.json"))
        with open(os.path.join(state, "files.status"), "w") as f:
            f.write(files_status())
        print("settings of revision %d" % frame["revision"], flush=True)
        send(s, 1, json.dumps({
            "kind": "status", "account_id": frame["account_id"],
            "state": "connected", "revision": frame["revision"]}).encode())


main()
PY
}

# run overwrites Lanting's key, binaries, config and data: only on a machine
# to throw away, said so, where Lanting is not set up.
throwaway() {
    local doing="run installs Lanting as root over /usr/local/bin, /etc/lanting/lanting.env (its key), root's config and data, and units in $UNITS"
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

diagnose() {
    printf '\n===== diagnostics =====\n' >&2
    for section in \
        "systemctl --no-pager status lanting 'lanting-channel-telegram@*'" \
        "journalctl --no-pager -o short-precise -u lanting -n 300" \
        "journalctl --no-pager -o short-precise -u 'lanting-channel-telegram@*' -n 200" \
        "ls -la /run/lanting /run/lanting/channels /run/lanting/channels/telegram" \
        "ls -laR /var/lib/private /var/lib/lanting-channel-telegram" \
        "curl -s --max-time 10 $GATEWAY_URL/settings/chat-apps" \
        "cat $CONFIG"; do
        printf '\n----- %s -----\n' "$section" >&2
        bash -c "$section" >&2 2>&1 || true
    done
}

on_exit() {
    local status=$?
    if [ "$status" -ne 0 ]; then
        diagnose
    fi
    exit "$status"
}

run() {
    local bins
    bins="$(cd "$1" && pwd)"
    throwaway
    [ "$(id -u)" = 0 ] || die "run as root"
    [ -d /run/systemd/system ] || die "systemd does not run here"
    command -v jq >/dev/null 2>&1 || die "jq is required"
    command -v python3 >/dev/null 2>&1 || die "python3 is required"
    command -v cc >/dev/null 2>&1 || die "cc is required"
    WORK="$(mktemp -d)"
    trap on_exit EXIT

    log "installing the gateway with the reference unit"
    # GitHub's runner image leaves /usr/local/bin writable by everyone
    # (0777); the gateway rightly runs no adapter from such a directory as
    # root (binary_unsafe). A server's is root's alone.
    if [ -n "$(find /usr/local/bin -maxdepth 0 -perm /022)" ]; then
        log "  /usr/local/bin is $(stat -c '%a %U' /usr/local/bin): made 0755, as on a server"
        chown root:root /usr/local/bin
        chmod 0755 /usr/local/bin
    fi
    for bin in "${BINS[@]}"; do
        install -m 0755 -o root -g root "$bins/$bin" "/usr/local/bin/$bin"
    done
    install -D -m 0644 "$ROOT_DIR/contrib/systemd/lanting.service" "$UNITS/lanting.service"
    install -d -m 0700 -o root -g root /etc/lanting
    install -m 0600 -o root -g root /dev/null /etc/lanting/lanting.env
    printf "LANTING_AGE_KEY='%s'\n" "$AGE_KEY" >/etc/lanting/lanting.env
    systemctl daemon-reload
    HOME=/root lanting setup --non-interactive >/dev/null
    systemctl start lanting
    wait_healthy
    ok "the gateway runs as the unit lanting"

    log "a user of the host that is not trusted reaches no management API"
    local uid code
    for uid in 65534 61184; do
        for url in "$GATEWAY_URL/agents" "http://127.0.0.1:3000/api/agents"; do
            code="$(setpriv --reuid="$uid" --regid="$uid" --clear-groups \
                curl -s -o /dev/null -w '%{http_code}' --max-time 10 "$url" || true)"
            [ "$code" = 403 ] || die "uid $uid got $code from $url, not 403"
        done
    done
    code="$(setpriv --reuid=61184 --regid=61184 --clear-groups \
        curl -s -o /dev/null -w '%{http_code}' --max-time 10 "$GATEWAY_URL/healthz" || true)"
    [ "$code" = 200 ] || die "/healthz answered $code to an adapter's user"
    ok "403 to nobody and to an adapter's user, on both ports; /healthz answers"

    # --- before the adapter is installed --------------------------------------
    api POST /settings/chat-apps "{\"channel\": \"telegram\", \"account_id\": \"$ACCOUNT\", \"dm_policy\": \"open\"}"
    expect 201 "POST /settings/chat-apps"
    holds '.adapter_token == null' "the adapter token is shown unasked"
    holds ".chat_app.unit.unit == \"lanting-channel-telegram@eu\\\\x2dbot.service\"" "the unit is not named as systemd-escape names it"
    holds '.chat_app.unit.runs == false and .chat_app.unit.cannot_run.reason == "not_installed"' "a chat app whose adapter is not installed is not said so"
    holds '.chat_app.unit.cannot_run.run == "sudo lanting channel install telegram"' "the command to install the adapter is not said"
    sleep 2
    [ ! -e "$ENV_FILE" ] || die "$ENV_FILE is written though the adapter is not installed"
    [ "$(unit_is "$UNIT")" = inactive ] || die "$UNIT is $(unit_is "$UNIT") though not installed"
    api POST "/settings/chat-apps/telegram/$ACCOUNT/token?show_token=true"
    expect 200 "POST .../token?show_token=true where the gateway cannot run the adapter"
    holds '.adapter_token | type == "string" and length == 64' "the token asked for is not shown where the adapter is run by hand"
    local shown_token
    shown_token="$(jq -r .adapter_token <<<"$BODY")"
    [ "$(files_status "$shown_token" tcp)" = 404 ] \
        || die "the token shown does not reach the files where the gateway runs no adapter"
    api PUT "/settings/chat-apps/telegram/$ACCOUNT/secrets/bot_token" "{\"value\": \"$BOT_TOKEN\"}"
    expect 200 "PUT .../secrets/bot_token"
    ok "a chat app whose adapter is not installed is not run, and the command is said"

    # --- installed with lanting channel install ---------------------------------
    write_adapter "$WORK/adapter.py"
    install -D -m 0755 -o root -g root "$WORK/adapter.py" "$SCRIPT"
    local old_release release said
    old_release="$(release_of 0.3.0 "$WORK/r030")"
    release="$(release_of 0.4.0 "$WORK/r040" managed)"
    said="$(lanting channel install telegram --file "$old_release" --unsigned-ok --yes 2>&1)" \
        && die "a release older than managed mode was installed: $said"
    grep -q "does not run in managed mode" <<<"$said" \
        || die "a release older than managed mode was not refused as such: $said"
    said="$(lanting channel install telegram --file "$release" --yes 2>&1)" \
        && die "a release not signed was installed without --unsigned-ok: $said"
    grep -q -- "--unsigned-ok" <<<"$said" || die "the refusal does not say --unsigned-ok: $said"
    [ ! -e "$ADAPTER" ] && [ ! -e "$TEMPLATE" ] && [ ! -e "$RECORD" ] \
        || die "a release refused left something in place"
    lanting channel install telegram --file "$release" --unsigned-ok --yes \
        || die "lanting channel install telegram --file --unsigned-ok failed"
    [ "$(stat -c '%a %U %G' "$ADAPTER")" = "755 root root" ] \
        || die "$ADAPTER is $(stat -c '%a %U %G' "$ADAPTER"), not 755 root root"
    # But for the resolver this machine has on loopback.
    cmp -s <(grep -v '^IPAddressAllow=' "$TEMPLATE") \
        <(grep -v '^IPAddressAllow=' "$ROOT_DIR/contrib/systemd/lanting-channel@.service") \
        || die "$TEMPLATE is not contrib/systemd/lanting-channel@.service"
    grep -qx 'IPAddressDeny=localhost' "$TEMPLATE" || die "$TEMPLATE lets the adapter reach loopback"
    grep -qx 'version = "0.4.0"' "$RECORD" || die "$RECORD does not record 0.4.0: $(cat "$RECORD")"
    grep -q 'kind = "unsigned"' "$RECORD" || die "$RECORD does not say it is unsigned: $(cat "$RECORD")"
    [ "$("$ADAPTER" --version)" = "lanting-channel-telegram 0.4.0" ] \
        || die "$ADAPTER does not say 0.4.0"
    ok "lanting channel install refused what it should, then installed the adapter and its template"
    # An instance someone else runs: its own command, not the gateway's file.
    mkdir -p "$UNITS/$FOREIGN.d"
    printf '[Service]\nEnvironmentFile=\nExecStart=\nExecStart=/bin/sleep infinity\n' \
        >"$UNITS/$FOREIGN.d/by-hand.conf"
    systemctl daemon-reload
    systemctl start "$FOREIGN"
    [ "$(unit_is "$FOREIGN")" = active ] || die "$FOREIGN did not start"
    local foreign_run
    foreign_run="$(invocation "$FOREIGN")"

    # The gateway looks again on any change (and every minute).
    api POST "/settings/chat-apps/telegram/$ACCOUNT/pause"
    expect 200 "pause"
    api POST "/settings/chat-apps/telegram/$ACCOUNT/resume"
    expect 200 "resume"
    until_so "[ \"\$(systemctl show -p ActiveState --value '$UNIT')\" = active ]" 60 \
        "$UNIT did not start once the adapter was installed"
    until_so "jq -e '.secrets.bot_token == \"$BOT_TOKEN\"' $STATE/settings.json" 60 \
        "the adapter did not get the bot token over the socket"
    [ "$(stat -c '%a %U' "$ENV_FILE")" = "600 root" ] \
        || die "$ENV_FILE is $(stat -c '%a %U' "$ENV_FILE"), not 600 root"
    [ "$(stat -c '%a %U' "$ENV_DIR")" = "700 root" ] \
        || die "$ENV_DIR is $(stat -c '%a %U' "$ENV_DIR"), not 700 root"
    [ "$(stat -c '%a %U %F' "$SOCKET")" = "666 root socket" ] \
        || die "$SOCKET is $(stat -c '%a %U %F' "$SOCKET")"
    grep -qx "LANTING_GATEWAY_SOCKET=\"$SOCKET\"" "$ENV_FILE" || die "$ENV_FILE does not name the socket"
    grep -qx "LANTING_ACCOUNT_ID=\"$ACCOUNT\"" "$ENV_FILE" || die "$ENV_FILE does not name the account"
    local pid uid
    pid="$(systemctl show -p MainPID --value "$UNIT")"
    uid="$(stat -c %u "/proc/$pid")"
    [ "$uid" != 0 ] || die "$UNIT runs as root"
    if grep -qa "$BOT_TOKEN" "/proc/$pid/environ"; then
        die "the bot token is in the adapter's environment"
    fi
    until_app "$ACCOUNT" '.unit.runs and .unit.active_state == "active" and .managed and .adapter_state == "connected" and .secrets_withheld == null' 60 \
        "the chat app is not shown run, connected and sent its secrets"
    holds ".unit.logs == \"sudo journalctl -u 'lanting-channel-telegram@eu\\\\x2dbot.service' -n 50\"" "the command for its log is not said"
    holds '.last_error == null' "a last error is kept"
    [ "$(cat "$STATE/files.status")" = 404 ] \
        || die "the instance asking for a file over the socket got HTTP $(cat "$STATE/files.status"), not 404"
    ok "the gateway runs $UNIT as uid $uid, which got the bot token and reached the files over the socket"

    # --- the token is the instance's alone -------------------------------------
    api POST "/settings/chat-apps/telegram/$ACCOUNT/token?show_token=true"
    expect 409 "POST .../token?show_token=true where the gateway runs the adapter"
    [ "$shown_token" != "$(token_now)" ] || die "the gateway kept the token shown before it ran the adapter"
    local over code said
    for over in tcp socket; do
        code="$(files_status "$shown_token" "$over")"
        [ "$code" = 401 ] || die "the token shown before took over: files over $over answered $code, not 401"
        code="$(files_status "$(token_now)" "$over")"
        [ "$code" = 403 ] || die "files over $over from outside the unit answered $code, not 403"
    done
    code="$(files_status "$(token_now)" tcp POST)"
    [ "$code" = 403 ] || die "a file sent over TCP answered $code, not 403"
    for how in "" --plain --tcp "--tcp --plain"; do
        # shellcheck disable=SC2086
        said="$(adapter_by_hand $how)"
        grep -q "refused: HTTP/1.1 403" <<<"$said" \
            || die "root outside the unit (${how:-over the socket, managed}) was not refused: $said"
    done
    ok "the token shown before is refused; outside the unit, over TCP or the socket, managed or not, nothing gets in"

    # --- a new adapter token restarts the instance ------------------------------
    until_app "$ACCOUNT" '.connected and .adapter_state == "connected"' 60 \
        "the instance did not connect again after the sessions by hand"
    local run_before token_before
    run_before="$(invocation "$UNIT")"
    token_before="$(grep '^LANTING_ADAPTER_TOKEN=' "$ENV_FILE")"
    rm -f "$STATE/settings.json"
    api POST "/settings/chat-apps/telegram/$ACCOUNT/token"
    expect 200 "POST .../token"
    holds '.adapter_token == null' "the new adapter token is shown"
    until_so "[ \"\$(systemctl show -p InvocationID --value '$UNIT')\" != '$run_before' ]" 60 \
        "$UNIT was not restarted with the new adapter token"
    [ "$(grep '^LANTING_ADAPTER_TOKEN=' "$ENV_FILE")" != "$token_before" ] \
        || die "$ENV_FILE still has the old adapter token"
    until_so "jq -e '.secrets.bot_token == \"$BOT_TOKEN\"' $STATE/settings.json" 60 \
        "the restarted adapter did not get its settings with the new token"
    ok "a new adapter token restarted $UNIT with it"

    # --- updated with lanting channel update -------------------------------------
    until_app "$ACCOUNT" '.connected and .adapter_state == "connected"' 60 \
        "the instance did not connect again after its new token"
    run_before="$(invocation "$UNIT")"
    rm -f "$STATE/settings.json"
    local newer
    newer="$(release_of 0.4.1 "$WORK/r041" managed)"
    lanting channel update telegram --file "$newer" --unsigned-ok --yes \
        || die "lanting channel update telegram --file failed"
    [ "$("$ADAPTER" --version)" = "lanting-channel-telegram 0.4.1" ] || die "$ADAPTER is not 0.4.1"
    [ "$("$ADAPTER.old" --version)" = "lanting-channel-telegram 0.4.0" ] \
        || die "$ADAPTER.old is not the 0.4.0 before it"
    [ "$(invocation "$UNIT")" != "$run_before" ] || die "$UNIT was not restarted on the update"
    [ "$(invocation "$FOREIGN")" = "$foreign_run" ] || die "$FOREIGN was restarted on the update"
    grep -qx 'version = "0.4.1"' "$RECORD" || die "$RECORD does not record 0.4.1: $(cat "$RECORD")"
    until_so "jq -e '.secrets.bot_token == \"$BOT_TOKEN\"' $STATE/settings.json" 60 \
        "the updated adapter did not get its settings"
    until_app "$ACCOUNT" '.unit.runs and .adapter_state == "connected"' 60 \
        "updated, it is not shown connected"
    ok "lanting channel update installed 0.4.1 and restarted $UNIT, not $FOREIGN"

    # --- paused, resumed ---------------------------------------------------------
    api POST "/settings/chat-apps/telegram/$ACCOUNT/pause"
    expect 200 "pause"
    until_so "[ \"\$(systemctl show -p ActiveState --value '$UNIT')\" = inactive ]" 60 \
        "$UNIT was not stopped when paused"
    until_so "[ ! -e '$ENV_FILE' ]" 30 "$ENV_FILE was not removed when paused"
    api POST "/settings/chat-apps/telegram/$ACCOUNT/resume"
    expect 200 "resume"
    until_so "[ \"\$(systemctl show -p ActiveState --value '$UNIT')\" = active ]" 60 \
        "$UNIT was not started when resumed"
    until_app "$ACCOUNT" '.unit.runs and .adapter_state == "connected"' 60 "resumed, it is not shown connected"
    ok "paused, $UNIT stopped and its file went; resumed, it runs"

    # --- someone else's instance -------------------------------------------------
    api POST /settings/chat-apps '{"channel": "telegram", "account_id": "by-hand"}'
    expect 201 "POST /settings/chat-apps (by-hand)"
    until_app by-hand '.unit.cannot_run.reason == "foreign" and .unit.runs == false' 30 \
        "the instance someone else runs is not said to be theirs"
    sleep 2
    [ ! -e "$ENV_DIR/telegram/by-hand.env" ] || die "the gateway wrote a file for an instance it did not start"
    [ "$(invocation "$FOREIGN")" = "$foreign_run" ] || die "$FOREIGN was restarted"
    api DELETE /settings/chat-apps/telegram/by-hand
    expect 204 "DELETE by-hand"
    sleep 3
    [ "$(unit_is "$FOREIGN")" = active ] || die "$FOREIGN was stopped when its chat app was removed"
    [ "$(invocation "$FOREIGN")" = "$foreign_run" ] || die "$FOREIGN was restarted"
    ok "an instance the gateway did not start is left alone"

    # --- removed -----------------------------------------------------------------
    journalctl --no-pager -u "$UNIT" | grep -q 'settings of revision' \
        || die "journalctl -u '$UNIT' does not show the adapter's log"
    said="$(lanting channel remove telegram --yes 2>&1)" \
        && die "the adapter was removed while its chat app was there: $said"
    grep -q "not paused: $ACCOUNT" <<<"$said" || die "the refusal does not name $ACCOUNT: $said"
    [ -e "$ADAPTER" ] && [ -e "$TEMPLATE" ] || die "a refused removal removed something"
    api DELETE "/settings/chat-apps/telegram/$ACCOUNT"
    expect 204 "DELETE"
    until_so "[ \"\$(systemctl show -p ActiveState --value '$UNIT')\" = inactive ]" 60 \
        "$UNIT was not stopped when its chat app was removed"
    until_so "[ ! -e '$ENV_FILE' ]" 30 "$ENV_FILE was not removed with its chat app"
    systemctl stop "$FOREIGN"
    ok "removed, $UNIT stopped and its file went"

    lanting channel remove telegram --yes || die "lanting channel remove telegram failed"
    [ ! -e "$ADAPTER" ] && [ ! -e "$ADAPTER.old" ] && [ ! -e "$TEMPLATE" ] && [ ! -e "$RECORD" ] \
        || die "lanting channel remove left the binary, the template or the record"
    [ "$(systemctl show -p LoadState --value "$UNIT")" = not-found ] \
        || die "systemd still has the template: $UNIT is $(systemctl show -p LoadState --value "$UNIT")"
    ok "lanting channel remove removed the adapter and its template"
}

case "${1:-}" in
    run)
        [ $# -eq 2 ] || die "usage: $0 run <dir of the binaries>"
        run "$2"
        ;;
    *)
        die "usage: $0 run <dir of the binaries>"
        ;;
esac
