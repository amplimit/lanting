#!/usr/bin/env bash
# bench/host.sh - capacity test of this host, as root, on a machine to throw
# away (it writes /opt/lanting and root's Lanting config). `lanting` must be
# installed and the browser pack's repository be at $PACK_DIR.
#
#   bench/host.sh <memory of the host to stand in for, in MB, or "host"> <cores>
#
# The memory is stood in for by `[agents] memory_total_mb`: the host's less
# the 1024 MB Lanting leaves the system by default. The cores by the CPU
# affinity of the gateway, which its agents inherit; one thread of each
# physical core first, as small boxes (Intel N100) have no hyper-threads.
set -euo pipefail
[ "$(id -u)" = 0 ] || { echo "run it as root" >&2; exit 2; }
[ "${CI:-}" = true ] || [ "${LANTING_BENCH_THROWAWAY:-}" = 1 ] || { echo "only on a machine to throw away" >&2; exit 2; }
mem=$1 cores=$2
[ "$mem" != host ] || mem=$(awk '/^MemTotal:/ {print int($2 / 1024)}' /proc/meminfo)
cd "$(dirname "$0")/.."
out="${BENCH_DIR:-/tmp/bench}"; mkdir -p "$out"
export BENCH_OUT="$out/results.jsonl" HOME=/root LANTING_AGE_KEY=bench MOCK_DELAY_MS="${MOCK_DELAY_MS:-1500}" LANTING_MAX_AGENTS_PER_USER=1000

# GitHub's runners have 3 GB of swap, which hides where memory runs out.
swapoff -a

BENCH_CPUS=$(lscpu -p=CPU,CORE | grep -v '^#' | awk -F, '!seen[$2]++ {a[++n]=$1; next} {b[++m]=$1} END {for(i=1;i<=n;i++)print a[i]; for(i=1;i<=m;i++)print b[i]}' | head -n "$cores" | paste -sd,)
export BENCH_CPUS
{ lscpu; lscpu -e; free -m; uname -r; lanting --version; echo "nofile $(ulimit -Sn) hard $(ulimit -Hn)"; echo "calibration $(for _ in 1 2 3; do node -e 'const t=performance.now();let x=0;for(let i=0;i<3e8;i++)x=(x*31+i)|0;console.log(Math.round(performance.now()-t))'; done | sort -n | head -1) ms"; echo "tier ${mem} MB ${cores} cores, CPUs $BENCH_CPUS"; } | tee "$out/host.txt"

"$PACK_DIR/setup.sh"
cat > /opt/lanting/playwright-cli/cli.config.json <<'JSON'
{ "browser": { "browserName": "chromium" }, "allowUnrestrictedFileAccess": true }
JSON
mkdir -p /opt/lanting/playwright-cli/bench
cp bench/pages/*.html /opt/lanting/playwright-cli/bench/
chmod -R a+rX /opt/lanting/playwright-cli/bench /opt/lanting/playwright-cli/cli.config.json

lanting setup --non-interactive >/dev/null
# setup writes an [agents] table of its own.
sed -i -E "s/^#? *memory_total_mb *=.*/memory_total_mb = $((mem - 1024))/" /root/.config/lanting/config.toml
grep -qx "memory_total_mb = $((mem - 1024))" /root/.config/lanting/config.toml || { echo "memory_total_mb not set" >&2; exit 2; }
cat >> /root/.config/lanting/config.toml <<TOML

[llm.base_url]
anthropic = "http://127.0.0.1:18090"

[[extra_mounts]]
path = "/opt/lanting/node"
mode = "ro"

[[extra_mounts]]
path = "/opt/lanting/playwright-cli"
mode = "ro"

[[tmpfs_mounts]]
path = "/dev/shm"
size_mb = 1024
TOML
# The host's node may be links out of /opt/lanting/node: agents need the
# real one there.
if [ -L /opt/lanting/node/bin/node ]; then
    real=$(readlink -f /opt/lanting/node/bin/node); rm /opt/lanting/node/bin/node; cp "$real" /opt/lanting/node/bin/node
fi

node bench/mock-llm.mjs 2>"$out/mock.log" & mock=$!
# The gateway holds about five descriptors an agent and one a model call: the
# usual 1024 runs out between 150 and 200 agents.
(ulimit -n 65536; exec taskset -c "$BENCH_CPUS" lanting start) >"$out/gateway.log" 2>&1 & gateway=$!
trap 'kill $gateway $mock 2>/dev/null || true' EXIT
for _ in $(seq 60); do curl -fs http://127.0.0.1:8080/healthz >/dev/null && break; sleep 1; done
lanting credential add anthropic sk-ant-mock
lanting model add anthropic:claude-sonnet-4-6
grep -q "agent spawner: NamespaceSpawner" "$out/gateway.log" || { tail -30 "$out/gateway.log"; echo "agents are not isolated" >&2; exit 2; }

node bench/run.mjs chat "${BENCH_CHATS:-1,50,100,150,200}"
BENCH_PAGE=light node bench/run.mjs browser "${BENCH_LIGHT:-1,2,4,8,12,14,16,18,20,24,32,40}"
BENCH_PAGE=heavy node bench/run.mjs browser "${BENCH_HEAVY:-1,2,3,4,5,6,7,8,9,10,12,14,16,18,20}"
cat /sys/fs/cgroup/lanting/memory.max /sys/fs/cgroup/lanting/memory.events | tee -a "$out/host.txt"
