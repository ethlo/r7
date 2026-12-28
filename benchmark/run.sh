#!/usr/bin/env bash
#
# r7 gateway benchmark driver.
#
#   ./run.sh                          # default suite, jvm-local
#   ./run.sh --quick                  # smoke test, ~3 min
#   ./run.sh --repeat 3               # median of 3, with a visible noise floor
#   ./run.sh --scenario sweep         # rate sweep: find the latency knee
#   ./run.sh --mode docker            # measure the shipped container
#   ./run.sh --scenario startup       # start to first answer, r7 and each peer
#
# See README.md for the methodology and for what the numbers do and do not mean.

set -Eeuo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO="$(cd "$HERE/.." && pwd)"

# ----------------------------------------------------------------- defaults

MODE="jvm-local"          # jvm-local | docker
SCENARIOS="baseline,passthrough,filtered,journal"
WORKLOADS="browser,api-get,api-post"   # headers: opt-in, for profiling
TOOLS="wrk,wrk2"
THREADS=""                # default: min(nproc/2, 16), set below
CONNECTIONS=200
DURATION="30s"
LATENCY_DURATION=""       # wrk2 runs; default: --duration
WARMUP="20s"
REWARM=""                 # warmup on a workload switch in an already-warm JVM; default: --warmup
RATE=20000                # wrk2 fixed request rate for the main suite
REPEAT=1
LATENCY_REPEAT=""         # wrk2 runs and the baseline; default: --repeat
RESTART_PER_REPEAT=0
SWEEP_RATES="auto"        # or a fixed list of req/s
# auto: the sweep's rates as percentages of the throughput wrk measured for the same journal
# level, so the ladder brackets the knee of the host it runs on rather than a guessed one.
SWEEP_PERCENT="50,75,90,100,110"
SWEEP_LEVELS="NONE,FULL"
SWEEP_WORKLOADS=""        # default: --workload
JOURNAL_LEVELS="METADATA,HEADERS,FULL"   # NONE is covered by `passthrough`
PEERS="nginx,cloud-gateway"               # other gateways for the `peers` scenario
STARTUP_RUNS=5            # starts per gateway in the `startup` scenario
JAR=""
OUT=""
GW_PORT=8888              # preferred ports; pick_ports moves each to the next free one
GW_STATUS_PORT=18888
BACKEND_PORT=11111
KEEP_RUNNING=0
SKIP_PREFLIGHT=0
BACKEND_CPUS=""           # CPU lists (taskset syntax, e.g. 2-3) to pin each process to;
GATEWAY_CPUS=""           # empty means unpinned. bench.sh derives them from the host's
LOAD_CPUS=""              # core layout.
PIN_SLICE="r7bench.slice"

# Pinned by digest (nginx 1.31.6) so the backend cannot change under a comparison.
BACKEND_IMAGE="${R7_BENCH_BACKEND_IMAGE:-nginx:alpine@sha256:df221db836e1754089190208cee7eeda94f233197056426eda74a43ab1abeac2}"
# The peers, pinned the same way. The nginx proxy is the backend's image with another config.
PEER_NGINX_IMAGE="${R7_BENCH_PEER_NGINX_IMAGE:-$BACKEND_IMAGE}"
# Built from rust/ in this checkout when not named (peers/r7-rust/Dockerfile)
PEER_R7_RUST_IMAGE="${R7_BENCH_PEER_R7_RUST_IMAGE:-}"
PEER_CLOUD_GATEWAY_IMAGE="${R7_BENCH_PEER_CLOUD_GATEWAY_IMAGE:-ethlocom/cloud-gateway:1.7.9@sha256:87a2e2d3f4895aba73d4fd80301dce6ea12aab9a3b369e69c10a776a8907b9e7}"

JVM_OPTS_DEFAULT="-XX:+UseZGC --enable-native-access=ALL-UNNAMED --sun-misc-unsafe-memory-access=allow"
# Set but empty means no extra options: in docker mode, the image's own entrypoint flags.
JVM_OPTS="${JVM_OPTS-$JVM_OPTS_DEFAULT}"

# ----------------------------------------------------------------- plumbing

c_red=$'\033[31m'; c_grn=$'\033[32m'; c_yel=$'\033[33m'; c_dim=$'\033[2m'; c_off=$'\033[0m'
log()  { printf '%s[bench]%s %s\n' "$c_dim" "$c_off" "$*" >&2; }
ok()   { printf '%s[bench]%s %s\n' "$c_grn" "$c_off" "$*" >&2; }
warn() { printf '%s[bench]%s %s\n' "$c_yel" "$c_off" "$*" >&2; }
die()  { printf '%s[bench]%s %s\n' "$c_red" "$c_off" "$*" >&2; exit 1; }

usage() {
  sed -n '3,12p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'
  cat <<'EOF'

Options:
  --mode jvm-local|docker    How to launch the gateway under test (default: jvm-local)
  --scenario LIST            baseline,passthrough,filtered,journal,sweep,peers,
                             startup (default: all but sweep, peers and startup)
  --workload LIST            browser,api-get,api-post,headers
                             (default: all but headers, a 38-header profiling
                             workload)
  --tool LIST                wrk,wrk2                               (default: both)
  --threads N                wrk threads       (default: min(nproc/2, 16))
  --connections N            open connections  (default: 200)
  --duration T               measured duration (default: 30s)
  --latency-duration T       measured duration of wrk2 runs (default: --duration).
                             wrk2 discards its first ~10s as calibration, so keep
                             it well above that
  --warmup T                 discarded warmup  (default: 20s; JIT needs it)
  --rewarm T                 discarded warmup when a warm JVM switches to another
                             workload (default: --warmup)
  --rate N                   wrk2 target req/s for the main suite (default: 20000)
  --repeat N                 repeats of each wrk run against the gateway; report
                             shows median and peak-to-peak spread (default: 1,
                             use >= 3)
  --latency-repeat N         repeats of each wrk2 run (sweep included) and of the
                             baseline (default: --repeat)
  --restart-per-repeat       fresh JVM for every repeat: also captures JIT and
                             JVM-to-JVM variance, at the cost of a warmup each
  --sweep-rates LIST|auto    rates for the sweep scenario (default: auto, which is
                             50,75,90,100,110% of the wrk throughput measured for
                             each level and workload: passthrough for NONE, the journal scenario
                             for the rest, or passthrough when that level was not
                             in --journal-levels or journal was not selected)
  --sweep-levels LIST        journal levels to sweep (default: NONE,FULL)
  --sweep-percent LIST       percentages for --sweep-rates auto
                             (default: 50,75,90,100,110)
  --sweep-workload LIST      workloads to sweep (default: --workload)
  --journal-levels LIST      levels for the journal scenario
                             (default: METADATA,HEADERS,FULL)
  --peers LIST               other gateways for the peers scenario, measured like
                             passthrough on the gateway's cores: nginx,
                             cloud-gateway, r7-rust (the Rust port, journal off),
                             r7-rust-METADATA|HEADERS|FULL (the Rust port with
                             that journal level, compared with r7's journal rows)
                             (default: nginx,cloud-gateway)
  --startup-runs N           starts per gateway in the startup scenario: r7 and
                             each peer, journal off (default: 5)
  --jar PATH                 gateway jar (default: newest r7-helidon/target/*.jar)
  --out DIR                  results dir (default: benchmark/results/<timestamp>)
  --quick                    5s warmup, 10s wrk and 15s wrk2 runs, api-get
                             workload only
  --backend-cpus LIST        pin nginx to these CPUs (e.g. 1)
  --gateway-cpus LIST        pin the gateway to these CPUs (e.g. 2-3)
  --load-cpus LIST           pin wrk/wrk2 to these CPUs (e.g. 4-5); --threads
                             then defaults to the number of CPUs listed
  --keep-running             leave backend/gateway up after the run
  --skip-preflight           skip the host tuning checks
  -h, --help                 this

Notes:
  `passthrough` (r7 in the path, no filters, journal=NONE) is the denominator for
  filter and journal cost, so the journal scenario no longer re-measures NONE and
  selecting it implies passthrough. The report's `vs r7` column uses it.
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --mode)          MODE="$2"; shift 2 ;;
    --scenario)      SCENARIOS="$2"; shift 2 ;;
    --workload)      WORKLOADS="$2"; shift 2 ;;
    --tool)          TOOLS="$2"; shift 2 ;;
    --threads)       THREADS="$2"; shift 2 ;;
    --connections)   CONNECTIONS="$2"; shift 2 ;;
    --duration)      DURATION="$2"; shift 2 ;;
    --latency-duration) LATENCY_DURATION="$2"; shift 2 ;;
    --warmup)        WARMUP="$2"; shift 2 ;;
    --rewarm)        REWARM="$2"; shift 2 ;;
    --rate)          RATE="$2"; shift 2 ;;
    --repeat)        REPEAT="$2"; shift 2 ;;
    --latency-repeat) LATENCY_REPEAT="$2"; shift 2 ;;
    --restart-per-repeat) RESTART_PER_REPEAT=1; shift ;;
    --sweep-rates)   SWEEP_RATES="$2"; shift 2 ;;
    --sweep-levels)  SWEEP_LEVELS="$2"; shift 2 ;;
    --sweep-percent) SWEEP_PERCENT="$2"; shift 2 ;;
    --sweep-workload) SWEEP_WORKLOADS="$2"; shift 2 ;;
    --journal-levels) JOURNAL_LEVELS="$2"; shift 2 ;;
    --peers)         PEERS="$2"; shift 2 ;;
    --startup-runs)  STARTUP_RUNS="$2"; shift 2 ;;
    --jar)           JAR="$2"; shift 2 ;;
    --out)           OUT="$2"; shift 2 ;;
    # wrk2 needs more than its ~10s calibration to record anything.
    --quick)         WARMUP="5s"; REWARM=""; DURATION="10s"; LATENCY_DURATION="15s"
                     WORKLOADS="api-get"; SWEEP_WORKLOADS=""; shift ;;
    --backend-cpus)  BACKEND_CPUS="$2"; shift 2 ;;
    --gateway-cpus)  GATEWAY_CPUS="$2"; shift 2 ;;
    --load-cpus)     LOAD_CPUS="$2"; shift 2 ;;
    --keep-running)  KEEP_RUNNING=1; shift ;;
    --skip-preflight) SKIP_PREFLIGHT=1; shift ;;
    -h|--help)       usage; exit 0 ;;
    *)               die "unknown option: $1 (try --help)" ;;
  esac
done

[[ "$MODE" == "jvm-local" || "$MODE" == "docker" ]] || die "--mode must be jvm-local or docker"
LATENCY_DURATION="${LATENCY_DURATION:-$DURATION}"
REWARM="${REWARM:-$WARMUP}"
LATENCY_REPEAT="${LATENCY_REPEAT:-$REPEAT}"
SWEEP_WORKLOADS="${SWEEP_WORKLOADS:-$WORKLOADS}"
[[ "$REPEAT" =~ ^[0-9]+$ ]] && (( REPEAT >= 1 )) || die "--repeat must be a positive integer"
[[ "$LATENCY_REPEAT" =~ ^[0-9]+$ ]] && (( LATENCY_REPEAT >= 1 )) \
  || die "--latency-repeat must be a positive integer"
[[ "$STARTUP_RUNS" =~ ^[0-9]+$ ]] && (( STARTUP_RUNS >= 1 )) \
  || die "--startup-runs must be a positive integer"

# "baseline, passthrough" would otherwise keep " passthrough" as an item that matches nothing,
# and that scenario would be skipped without a word.
for v in SCENARIOS WORKLOADS TOOLS SWEEP_RATES SWEEP_LEVELS SWEEP_PERCENT SWEEP_WORKLOADS JOURNAL_LEVELS PEERS; do
  printf -v "$v" '%s' "${!v//[[:space:]]/}"
done

has() { [[ ",$1," == *",$2,"* ]]; }

# Automatic sweep rates come from wrk's unthrottled throughput, at least passthrough's.
if has "$SCENARIOS" sweep && [[ "$SWEEP_RATES" == "auto" ]]; then
  has "$TOOLS" wrk || die "--sweep-rates auto needs wrk in --tool; or pass a list of rates"
  if ! has "$SCENARIOS" passthrough; then
    warn "automatic sweep rates need passthrough measured; adding it"
    SCENARIOS="passthrough,$SCENARIOS"
  fi
  # Each ladder comes from the wrk runs of its own workload.
  IFS=',' read -ra _swl <<< "$SWEEP_WORKLOADS"
  for w in "${_swl[@]}"; do
    has "$WORKLOADS" "$w" || die "--sweep-workload $w is not in --workload, so it has no wrk run to size its ladder"
  done
fi

# The journal scenario reports against passthrough, so it needs it measured.
if has "$SCENARIOS" journal && ! has "$SCENARIOS" passthrough; then
  warn "journal scenario needs passthrough as its NONE reference; adding it"
  SCENARIOS="passthrough,$SCENARIOS"
fi

# The journal level a peer runs with: r7-rust-METADATA writes the METADATA journal, every
# other peer has none ("-").
peer_level() {
  case "$1" in r7-rust-*) echo "${1#r7-rust-}" ;; *) echo "-" ;; esac
}

if has "$SCENARIOS" peers || has "$SCENARIOS" startup; then
  IFS=',' read -ra _pl <<< "$PEERS"
  for p in "${_pl[@]}"; do
    [[ "$p" =~ ^(nginx|cloud-gateway|r7-rust|r7-rust-(METADATA|HEADERS|FULL))$ ]] \
      || die "unknown peer: $p (nginx, cloud-gateway, r7-rust, r7-rust-METADATA|HEADERS|FULL)"
  done
fi
# So do the peers: their `vs r7` column is against passthrough.
if has "$SCENARIOS" peers; then
  if ! has "$SCENARIOS" passthrough; then
    warn "peers scenario needs passthrough to compare with; adding it"
    SCENARIOS="passthrough,$SCENARIOS"
  fi
fi


# Number of CPUs in a list like "2-3,6".
cpu_count() {
  local n=0 part lo hi
  IFS=',' read -ra parts <<< "$1"
  for part in "${parts[@]}"; do
    lo="${part%-*}"; hi="${part#*-}"
    n=$(( n + hi - lo + 1 ))
  done
  echo "$n"
}

if [[ -z "$THREADS" && -n "$LOAD_CPUS" ]]; then
  THREADS="$(cpu_count "$LOAD_CPUS")"
fi
if [[ -z "$THREADS" ]]; then
  n="$(getconf _NPROCESSORS_ONLN 2>/dev/null || echo 8)"
  THREADS=$(( n / 2 )); (( THREADS > 16 )) && THREADS=16; (( THREADS < 2 )) && THREADS=2
fi

TS="$(date +%Y%m%d-%H%M%S)"
OUT="${OUT:-$HERE/results/$TS}"
# Absolute, because docker -v reads a relative source as a volume name.
mkdir -p "$OUT"; OUT="$(cd "$OUT" && pwd)"
RUNDIR="$OUT/run"
RAW="$OUT/raw"
mkdir -p "$RUNDIR/config" "$RUNDIR/journals" "$RAW"

# ----------------------------------------------------------------- preflight

need() { command -v "$1" >/dev/null 2>&1 || die "missing required tool: $1"; }

port_in_use() {
  local listening
  # A failed probe is not a free port.
  listening="$(ss -ltnH "sport = :$1" 2>/dev/null)" || die "ss failed; cannot check port $1"
  [[ -n "$listening" ]]
}

# Each port this run listens on moves up to the next free one, so a host that already uses
# a default port can still run the benchmark. The ports are written into the gateway and
# backend configuration.
pick_ports() {
  local var p taken=" "
  for var in GW_PORT GW_STATUS_PORT BACKEND_PORT; do
    p="${!var}"
    while port_in_use "$p" || [[ "$taken" == *" $p "* ]]; do
      (( ++p <= 65535 )) || die "no free port at or above ${!var} for $var"
    done
    [[ "$p" == "${!var}" ]] || log "port ${!var} is taken; using $p instead"
    printf -v "$var" '%s' "$p"
    taken+="$p "
  done
}

preflight() {
  need docker
  need python3
  need curl
  need ss
  [[ ",$TOOLS," == *",wrk,"*  ]] && need wrk
  [[ ",$TOOLS," == *",wrk2,"* ]] && need wrk2
  has "$SCENARIOS" sweep && need wrk2
  command -v wrk >/dev/null 2>&1 || command -v wrk2 >/dev/null 2>&1 \
    || die "need at least one of wrk / wrk2"

  if [[ "$MODE" == "jvm-local" ]]; then
    need java
    if [[ -z "$JAR" ]]; then
      JAR="$(ls -t "$REPO"/r7-helidon/target/r7-helidon-*.jar 2>/dev/null | grep -v sources | grep -v javadoc | head -n1 || true)"
    fi
    [[ -n "$JAR" && -f "$JAR" ]] || die "no gateway jar found; run 'mvn -q -DskipTests install' or pass --jar"
    log "jar: $JAR"
  fi

  pick_ports

  (( SKIP_PREFLIGHT )) && return 0

  local nofile; nofile="$(ulimit -n)"
  if [[ "$nofile" != "unlimited" ]] && (( nofile < CONNECTIONS * 4 )); then
    warn "ulimit -n is $nofile; with $CONNECTIONS connections you want >= $((CONNECTIONS * 4)). Try: ulimit -n 65535"
  fi
  if [[ -r /proc/sys/net/ipv4/ip_local_port_range ]]; then
    read -r lo hi < /proc/sys/net/ipv4/ip_local_port_range
    (( hi - lo < 20000 )) && warn "narrow ephemeral port range ($lo-$hi); consider: sysctl -w net.ipv4.ip_local_port_range='1024 65535'"
  fi
  if [[ -r /proc/sys/net/ipv4/tcp_tw_reuse ]] && [[ "$(cat /proc/sys/net/ipv4/tcp_tw_reuse)" == "0" ]]; then
    warn "net.ipv4.tcp_tw_reuse=0; TIME_WAIT sockets may throttle long runs"
  fi
  if [[ -r /sys/devices/system/cpu/cpu0/cpufreq/scaling_governor ]]; then
    local gov; gov="$(cat /sys/devices/system/cpu/cpu0/cpufreq/scaling_governor)"
    [[ "$gov" == "performance" ]] || warn "cpufreq governor is '$gov', not 'performance'; expect run-to-run variance"
  fi
  (( REPEAT < 3 )) && warn "--repeat is $REPEAT; the report cannot show a noise floor below 3"

  if [[ -n "$GATEWAY_CPUS" && -n "$LOAD_CPUS" ]]; then
    log "gateway on CPUs $GATEWAY_CPUS, load generator on $LOAD_CPUS: separate cores, shared cache and memory."
  else
    warn "load generator and gateway share this host: they compete for CPU."
  fi
  warn "'vs base' is an upper bound on cost. 'vs r7' is the clean number."
}

# ----------------------------------------------------------------- pinning

# As root on a systemd host with cgroup v2, each pinned process gets a transient scope in
# its own slice. That matters when bench.sh has confined system.slice and user.slice to the
# housekeeping cores: a process started from this shell inherits user.slice's cpuset, so a
# plain taskset to a benchmark core would be refused. Anywhere else, taskset.
PIN_METHOD="taskset"
if [[ $EUID -eq 0 && -d /run/systemd/system && -f /sys/fs/cgroup/cgroup.controllers ]] \
   && command -v systemd-run >/dev/null 2>&1; then
  PIN_METHOD="systemd"
fi

# Sets PIN to the command prefix that runs a program on the given CPUs (empty: unpinned).
# It is a prefix rather than a function so `exec` keeps the gateway's PID: both
# systemd-run --scope and taskset exec the command in place.
pin_prefix() {
  PIN=()
  [[ -z "$1" ]] && return 0
  if [[ "$PIN_METHOD" == "systemd" ]]; then
    PIN=(systemd-run --scope --quiet --collect --slice="$PIN_SLICE" -p AllowedCPUs="$1")
  else
    PIN=(taskset -c "$1")
  fi
}

# ----------------------------------------------------------------- gateway image

GW_IMAGE="${R7_BENCH_IMAGE:-ghcr.io/ethlo/r7-gateway:main}"
# The container runs as the invoking user so it can write the bind-mounted journals. As
# root (bench.sh) that would measure the gateway with root privileges, so it runs as the
# image's own user instead and the journals directory is handed to that user.
GW_UID="$(id -u)"; GW_GID="$(id -g)"
if [[ "$MODE" == "docker" && $EUID -eq 0 ]]; then
  docker image inspect "$GW_IMAGE" >/dev/null 2>&1 || docker pull -q "$GW_IMAGE" >/dev/null \
    || die "cannot pull $GW_IMAGE"
  img_user="$(docker inspect -f '{{.Config.User}}' "$GW_IMAGE")"
  [[ "$img_user" =~ ^([0-9]+)(:([0-9]+))?$ ]] \
    || die "image user '$img_user' is not numeric uid[:gid]; cannot hand it the journals"
  GW_UID="${BASH_REMATCH[1]}"; GW_GID="${BASH_REMATCH[3]:-${BASH_REMATCH[1]}}"
fi

# ----------------------------------------------------------------- lifecycle

BACKEND_CID=""
PEER_CID=""
GW_PID=""
GW_COMPOSE=0
COMPOSE_FILES=()
GW_LEVEL=""

# The compose file requires these for every command, down included: without them `down`
# fails to interpolate, the gateway keeps running, and the next `up` reuses the same JVM.
compose() {
  R7_BENCH_CONFIG="$RUNDIR/config" \
  R7_BENCH_JOURNALS="$RUNDIR/journals" \
  R7_BENCH_JVM_OPTS="$JVM_OPTS" \
  R7_BENCH_UID="$GW_UID" \
  R7_BENCH_GID="$GW_GID" \
    docker compose "${COMPOSE_FILES[@]}" "$@"
}

cleanup() {
  local rc=$?
  if (( KEEP_RUNNING )); then
    warn "--keep-running: leaving backend and gateway up"
    return $rc
  fi
  stop_gateway || true
  if [[ -n "$BACKEND_CID" ]]; then
    log "stopping backend"
    docker rm -f "$BACKEND_CID" >/dev/null 2>&1 || true
  fi
  return $rc
}
# INT/TERM exit, which runs cleanup once; trapping them to cleanup directly would resume the
# scenario loops afterwards.
trap cleanup EXIT
trap 'exit 130' INT TERM

wait_for() {
  local url="$1" what="$2" tries="${3:-60}" i
  for ((i = 0; i < tries; i++)); do
    if curl -fsS --max-time 1 -o /dev/null "$url" 2>/dev/null; then return 0; fi
    sleep 0.5
  done
  die "$what did not become ready at $url"
}

# The CPUs a process may actually run on. cpusets are hierarchical, so a parent cgroup can
# narrow what was asked for; the archive records what each part of the benchmark really got.
effective_cpus() {
  awk '/^Cpus_allowed_list:/ {print $2}' "/proc/$1/status" 2>/dev/null || true
}
container_cpus() {
  local pid; pid="$(docker inspect -f '{{.State.Pid}}' "$1" 2>/dev/null)" || true
  [[ -n "$pid" && "$pid" != 0 ]] && effective_cpus "$pid"
  return 0
}
# The collector a running JVM chose, read from its thread names: with no collector flag the
# JVM picks one from the CPUs and memory it sees, so the flags cannot say which one produced
# a result, and the choice moves with the core layout, the memory limit and the JDK.
# jvm_gc <pid>: G1, ZGC, Shenandoah, Parallel, Serial, or unknown when no JVM is found.
jvm_gc() {
  local -a pids=("$1")
  local names="" i=0 p
  # A launcher (cloud-gateway's buildpack) may run the JVM as a child rather than exec it.
  while (( i < ${#pids[@]} )); do
    p="${pids[i++]}"
    names+="$(cat /proc/"$p"/task/*/comm 2>/dev/null || true)"$'\n'
    pids+=($(cat /proc/"$p"/task/*/children 2>/dev/null || true))
  done
  case "$names" in
    *$'\n'"G1 "*|"G1 "*)              echo G1 ;;
    *$'\n'ZDirector*|ZDirector*)       echo ZGC ;;
    *$'\n'Shenandoah*|Shenandoah*)     echo Shenandoah ;;
    *$'\n'"GC Thread#"*|"GC Thread#"*) echo Parallel ;;
    *$'\n'"VM Thread"*|"VM Thread"*)   echo Serial ;;
    *)                                  echo unknown ;;
  esac
}
container_pid() {
  docker inspect -f '{{.State.Pid}}' "$1" 2>/dev/null || true
}
GW_CPUS_RECORDED=0

# The process the gateway under test runs as (r7 or a peer), or nothing for the baseline.
gateway_pid() {
  if [[ -n "$GW_PID" ]]; then echo "$GW_PID"
  elif [[ -n "$PEER_CID" ]]; then container_pid "$PEER_CID"
  elif (( GW_COMPOSE )); then container_pid r7-bench-gateway
  fi
}
# CPU seconds the gateway has used so far, or nothing.
gateway_cpu() {
  local pid; pid="$(gateway_pid)"
  [[ -n "$pid" && "$pid" != 0 ]] && python3 "$HERE/lib/cpu.py" "$pid"
  return 0
}

start_backend() {
  log "starting nginx reference backend on :$BACKEND_PORT"
  local conf="$RUNDIR/nginx.conf"
  local -a pin_args=() sed_args=(-e "s|listen 11111 |listen $BACKEND_PORT |")
  if [[ -n "$BACKEND_CPUS" ]]; then
    # worker_processes auto counts the host's CPUs, not the container's cpuset.
    sed_args+=(-e "s|^worker_processes .*|worker_processes  $(cpu_count "$BACKEND_CPUS");|")
    pin_args=(--cpuset-cpus "$BACKEND_CPUS")
    # With the systemd cgroup driver containers live under system.slice, which bench.sh
    # confines to the housekeeping cores; the cpuset above would then be ignored.
    if [[ "$PIN_METHOD" == "systemd" && "$(docker info -f '{{.CgroupDriver}}' 2>/dev/null)" == "systemd" ]]; then
      pin_args+=(--cgroup-parent "$PIN_SLICE")
    fi
  fi
  sed "${sed_args[@]}" "$HERE/backend/nginx.conf" > "$conf"
  grep -q "listen $BACKEND_PORT " "$conf" || die "could not set the backend port in $conf"
  BACKEND_CID="$(docker run -d --rm \
    --name r7-bench-backend \
    --network host \
    --ulimit nofile=200000:200000 \
    "${pin_args[@]}" \
    -v "$conf:/etc/nginx/nginx.conf:ro" \
    -v "$HERE/backend/www:/srv/bench:ro" \
    "$BACKEND_IMAGE")"
  wait_for "http://127.0.0.1:$BACKEND_PORT/__bench_health" "backend"
  ok "backend ready"
}

render_config() {
  local level="$1"
  sed -e "s|__JOURNAL_LEVEL__|$level|g" \
      -e "s|__BACKEND_URL__|http://127.0.0.1:$BACKEND_PORT|g" \
      "$HERE/config/routes.yaml.tmpl" > "$RUNDIR/config/routes.yaml"

  local wd="$RUNDIR/journals"
  [[ "$MODE" == "docker" ]] && wd="/journals"
  sed -e "s|__WORK_DIR__|$wd|g" \
      -e "s|__GW_PORT__|$GW_PORT|g" \
      -e "s|__GW_STATUS_PORT__|$GW_STATUS_PORT|g" \
      "$HERE/config/server.yaml.tmpl" > "$RUNDIR/config/server.yaml"

  rm -rf "${RUNDIR:?}/journals"; mkdir -p "$RUNDIR/journals"
  # The configuration too: under a restrictive umask (077) a root run leaves it root-only,
  # and the gateway's own user could not read it.
  if [[ "$MODE" == "docker" ]]; then
    chown "$GW_UID:$GW_GID" "$RUNDIR/journals" "$RUNDIR/config" \
      "$RUNDIR/config/routes.yaml" "$RUNDIR/config/server.yaml"
  fi
}

start_gateway() {
  local level="$1"
  render_config "$level"
  if [[ "$MODE" == "jvm-local" ]]; then
    log "starting gateway (jvm-local, journal=$level)"
    pin_prefix "$GATEWAY_CPUS"
    # r7 reads routes.yaml and server.yaml from its working directory.
    ( cd "$RUNDIR/config" && exec "${PIN[@]}" java $JVM_OPTS ${R7_ARGS:-} -jar "$JAR" ) \
      >> "$OUT/gateway-$level.log" 2>&1 &
    GW_PID=$!
  else
    log "starting gateway (docker, journal=$level)"
    GW_COMPOSE=1
    GW_LEVEL="$level"
    COMPOSE_FILES=(-f "$HERE/docker-compose.bench.yaml")
    if [[ -n "$GATEWAY_CPUS" ]]; then
      # Pinning is an override rather than part of the compose file, which has no way to
      # say "unpinned" with an empty value. The cgroup parent matters for the same reason
      # as the backend's.
      {
        echo "services:"
        echo "  gateway:"
        echo "    cpuset: \"$GATEWAY_CPUS\""
        if [[ "$PIN_METHOD" == "systemd" && "$(docker info -f '{{.CgroupDriver}}' 2>/dev/null)" == "systemd" ]]; then
          echo "    cgroup_parent: $PIN_SLICE"
        fi
      } > "$RUNDIR/compose.pin.yaml"
      COMPOSE_FILES+=(-f "$RUNDIR/compose.pin.yaml")
    fi
    compose up -d gateway
  fi
  wait_for "http://127.0.0.1:$GW_PORT/bench/__bench_health" "gateway" 120
  ok "gateway ready (journal=$level)"
  if (( ! GW_CPUS_RECORDED )); then
    local cpus pid
    if [[ -n "$GW_PID" ]]; then pid="$GW_PID"; else pid="$(container_pid r7-bench-gateway)"; fi
    cpus="$(effective_cpus "$pid")"
    echo "effective_cpus_gateway=${cpus:-unknown}" >> "$OUT/environment.txt"
    echo "gc_gateway=$(jvm_gc "$pid")" >> "$OUT/environment.txt"
    GW_CPUS_RECORDED=1
  fi
}

# The r7-rust peer's image: the one named, else built from rust/ as it is in this checkout,
# uncommitted changes included, once per run (Docker reuses what did not change).
r7_rust_image() {
  if [[ -n "$PEER_R7_RUST_IMAGE" ]]; then
    echo "$PEER_R7_RUST_IMAGE"
    return
  fi
  local tag="r7-rust-bench:local"
  log "building $tag from rust/"
  docker build -q -t "$tag" -f "$HERE/peers/r7-rust/Dockerfile" "$HERE/../rust" >&2 \
    || die "could not build the r7-rust peer image"
  PEER_R7_RUST_IMAGE="$tag"
  echo "$tag"
}

# A peer gateway in place of r7: same port, same cores, same memory limit as the r7 container,
# in front of the same backend. Its configuration is in peers/.
# start_peer <peer>
start_peer() {
  local peer="$1" conf image
  local -a args=(--name r7-bench-peer --network host --ulimit nofile=200000:200000
                 --memory "${R7_BENCH_MEM:-990M}")
  mkdir -p "$RUNDIR/peers"
  if [[ -n "$GATEWAY_CPUS" ]]; then
    args+=(--cpuset-cpus "$GATEWAY_CPUS")
    if [[ "$PIN_METHOD" == "systemd" && "$(docker info -f '{{.CgroupDriver}}' 2>/dev/null)" == "systemd" ]]; then
      args+=(--cgroup-parent "$PIN_SLICE")
    fi
  fi
  case "$peer" in
    nginx)
      image="$PEER_NGINX_IMAGE"
      conf="$RUNDIR/peers/nginx-proxy.conf"
      # worker_processes auto would count the host's CPUs, not the container's cpuset.
      local workers="auto"
      [[ -n "$GATEWAY_CPUS" ]] && workers="$(cpu_count "$GATEWAY_CPUS")"
      sed -e "s|__WORKERS__|$workers|" -e "s|__GW_PORT__|$GW_PORT|" -e "s|__BACKEND_PORT__|$BACKEND_PORT|" \
        "$HERE/peers/nginx-proxy.conf" > "$conf"
      args+=(-v "$conf:/etc/nginx/nginx.conf:ro")
      ;;
    cloud-gateway)
      image="$PEER_CLOUD_GATEWAY_IMAGE"
      conf="$RUNDIR/peers/cloud-gateway"
      mkdir -p "$conf"
      sed -e "s|__GW_PORT__|$GW_PORT|" -e "s|__BACKEND_URL__|http://127.0.0.1:$BACKEND_PORT|" \
        "$HERE/peers/cloud-gateway.yaml" > "$conf/application.yaml"
      # The image's memory calculator leaves Netty 10 MB of direct memory, which runs out at
      # 200 connections (OutOfDirectMemoryError). 200 MB is what cloud-gateway's own
      # docker-compose.yml sets.
      # The collector r7 ran with (passthrough always runs first), so the comparison is
      # between the gateways, not their GC. Named outright: cloud-gateway is on JDK 25, whose
      # ergonomics pick Serial below 1792 MB where r7's JDK 27 picks G1.
      local gc
      case "$(sed -n 's/^gc_gateway=//p' "$OUT/environment.txt" | head -n1)" in
        G1) gc=" -XX:+UseG1GC" ;; ZGC) gc=" -XX:+UseZGC" ;; Shenandoah) gc=" -XX:+UseShenandoahGC" ;;
        Parallel) gc=" -XX:+UseParallelGC" ;; Serial) gc=" -XX:+UseSerialGC" ;;
        *) die "r7's collector is not recorded (gc_gateway in environment.txt); the peer cannot match it" ;;
      esac
      args+=(-v "$conf:/config:ro" -e SPRING_CONFIG_LOCATION=/config/application.yaml
             -e "JAVA_TOOL_OPTIONS=-XX:MaxDirectMemorySize=200M$gc")
      ;;
    r7-rust|r7-rust-*)
      # The Rust port: the same routes and server settings as r7's passthrough (r7-rust) or
      # journal row (r7-rust-<level>), in its working directory as r7's image reads them.
      # Its journals go to a directory of their own, emptied for every start as r7's are.
      local level; level="$(peer_level "$peer")"
      [[ "$level" == "-" ]] && level="NONE"
      image="$(r7_rust_image)"
      conf="$RUNDIR/peers/$peer"
      mkdir -p "$conf"
      sed -e "s|__JOURNAL_LEVEL__|$level|g" -e "s|__BACKEND_URL__|http://127.0.0.1:$BACKEND_PORT|g" \
        "$HERE/config/routes.yaml.tmpl" > "$conf/routes.yaml"
      sed -e "s|__WORK_DIR__|/journals|g" -e "s|__GW_PORT__|$GW_PORT|g" -e "s|__GW_STATUS_PORT__|$GW_STATUS_PORT|g" \
        "$HERE/config/server.yaml.tmpl" > "$conf/server.yaml"
      chmod a+rx "$conf" && chmod a+r "$conf"/*.yaml
      rm -rf "${RUNDIR:?}/peer-journals"; mkdir -p "$RUNDIR/peer-journals"
      # As root the image's own user (65532), never root; otherwise the invoking user, who
      # owns the directory, as r7's container runs.
      local user="$GW_UID:$GW_GID"
      if [[ $EUID -eq 0 ]]; then user="65532:65532"; chown "$user" "$RUNDIR/peer-journals"; fi
      args+=(-v "$conf:/app/config:ro" -v "$RUNDIR/peer-journals:/journals:rw" --user "$user")
      ;;
    *) die "unknown peer: $peer" ;;
  esac
  log "starting peer $peer"
  GW_LEVEL="$peer"
  PEER_CID="$(docker run -d --rm "${args[@]}" "$image")" || die "could not start peer $peer"
  wait_for "http://127.0.0.1:$GW_PORT/bench/__bench_health" "peer $peer" 120
  ok "peer ready ($peer)"
  if [[ "$peer" == cloud-gateway ]] && ! grep -q "^gc_peer_$peer=" "$OUT/environment.txt"; then
    echo "gc_peer_$peer=$(jvm_gc "$(container_pid "$PEER_CID")")" >> "$OUT/environment.txt"
  fi
}

stop_gateway() {
  if [[ -n "$PEER_CID" ]]; then
    docker logs "$PEER_CID" >> "$OUT/gateway-peer-$GW_LEVEL.log" 2>&1 || true
    if ! docker rm -f "$PEER_CID" >/dev/null 2>&1; then
      warn "could not stop the peer container"
      return 1
    fi
    PEER_CID=""
  fi
  if [[ -n "$GW_PID" ]]; then
    kill "$GW_PID" 2>/dev/null || true
    wait "$GW_PID" 2>/dev/null || true
    GW_PID=""
  fi
  if (( GW_COMPOSE )); then
    docker logs r7-bench-gateway >> "$OUT/gateway-$GW_LEVEL.log" 2>&1 || true
    # A gateway that survives here would be reused by the next `up`: the next run would
    # measure the old JVM and configuration. So a failed stop ends the run.
    if ! compose down --remove-orphans >/dev/null 2>&1; then
      warn "could not stop the gateway container"
      return 1
    fi
    GW_COMPOSE=0
  fi
  local listening
  for _ in {1..20}; do
    # A failed probe is not a free port.
    listening="$(ss -ltnH "sport = :$GW_PORT" 2>/dev/null)" \
      || { warn "ss failed; cannot confirm the gateway port is free"; return 1; }
    [[ -z "$listening" ]] && return 0
    sleep 0.25
  done
  warn "something still listens on :$GW_PORT after stopping the gateway"
  return 1
}

journal_size() {
  # Allocated bytes, not apparent size. Segments are pre-allocated sparse files and the
  # writer keeps several warmed ahead of itself, so -b (which implies --apparent-size)
  # reports segment_size x queue_depth regardless of how much was actually written.
  du -s --block-size=1 "$RUNDIR/journals" 2>/dev/null | awk '{print $1}' || echo 0
}

# ----------------------------------------------------------------- workloads

workload_script() {
  case "$1" in
    browser)  echo "$HERE/wrk/browser-get.lua" ;;
    api-get)  echo "$HERE/wrk/api-get.lua" ;;
    api-post) echo "$HERE/wrk/api-post.lua" ;;
    headers)  echo "$HERE/wrk/header-heavy.lua" ;;
    *)        die "unknown workload: $1" ;;
  esac
}

# The path each workload requests under a route prefix. The backend picks the response by
# it (backend/nginx.conf).
workload_path() {
  case "$1" in
    browser)  echo "/app/dashboard" ;;
    api-get)  echo "/api/v1/orders/1234" ;;
    api-post) echo "/api/v1/orders" ;;
    headers)  echo "/api/v1/users" ;;
    *)        die "unknown workload: $1" ;;
  esac
}

# Repeats of one run: --repeat for wrk against the gateway, where the spread is the noise
# floor of a cost comparison; --latency-repeat for wrk2 and for the baseline, which is only
# the floor and the backend headroom check.
reps_for() {   # reps_for <scenario> <tool>
  if [[ "$2" == "wrk2" || "$1" == "baseline" ]]; then echo "$LATENCY_REPEAT"; else echo "$REPEAT"; fi
}

# fire <tool> <scenario> <workload> <journal> <rate> <base-url> <repeat-index> <warmup>
# <base-url> is the route prefix, which the workload's path is appended to. <warmup> is a
# duration to warm for first, or empty for none.
fire() {
  local tool="$1" scenario="$2" workload="$3" journal="$4" rate="$5"
  local url; url="$6$(workload_path "$workload")"
  local rep="$7" warmup="$8"
  local reps; reps="$(reps_for "$scenario" "$tool")"
  local script; script="$(workload_script "$workload")"

  local -a PIN; pin_prefix "$LOAD_CPUS"
  local tag="${scenario}-${workload}-${tool}"
  [[ "$scenario" == "journal" ]] && tag="${scenario}-${journal}-${workload}-${tool}"
  [[ "$scenario" == "sweep"   ]] && tag="$(printf 'sweep-%s-%s-r%08d' "$journal" "$workload" "$rate")"
  local file_tag="${tag}.n${rep}"

  if [[ -n "$warmup" ]]; then
    # Warm at full tilt regardless of which tool measures: C2 needs volume, not
    # a fixed rate. Prefer wrk; fall back to wrk2 if only that is installed.
    log "warmup  ${tag} (${warmup}, discarded)"
    if command -v wrk >/dev/null 2>&1; then
      "${PIN[@]}" wrk -t"$THREADS" -c"$CONNECTIONS" -d"$warmup" -s "$script" --timeout 5s "$url" \
        > "$RAW/$file_tag.warmup.txt" 2>&1 || warn "warmup ${tag} failed; see $RAW/$file_tag.warmup.txt"
    else
      "${PIN[@]}" wrk2 -t"$THREADS" -c"$CONNECTIONS" -d"$warmup" -R"$((rate * 4))" -s "$script" \
        --timeout 5s "$url" > "$RAW/$file_tag.warmup.txt" 2>&1 \
        || warn "warmup ${tag} failed; see $RAW/$file_tag.warmup.txt"
    fi
    sleep 2
  fi

  local duration="$DURATION"
  [[ "$tool" == "wrk2" ]] && duration="$LATENCY_DURATION"
  log "measure ${tag} (${duration}, repeat ${rep}/${reps})"
  # A failed run still gets a result file, so it shows in the report; its exit status goes
  # into the metadata, where the verdict rejects it rather than trusting the parser to notice.
  local status=0 cpu_before cpu_after
  cpu_before="$(gateway_cpu)"
  if [[ "$tool" == "wrk" ]]; then
    "${PIN[@]}" wrk -t"$THREADS" -c"$CONNECTIONS" -d"$duration" --latency --timeout 5s \
        -s "$script" "$url" > "$RAW/$file_tag.txt" 2>&1 || status=$?
  else
    "${PIN[@]}" wrk2 -t"$THREADS" -c"$CONNECTIONS" -d"$duration" -R"$rate" --latency --timeout 5s \
         -s "$script" "$url" > "$RAW/$file_tag.txt" 2>&1 || status=$?
  fi
  cpu_after="$(gateway_cpu)"
  (( status == 0 )) || warn "${tool} exited with status ${status}; see $RAW/$file_tag.txt"

  local meta
  meta="$(python3 - "$scenario" "$workload" "$tool" "$journal" "$MODE" "$rate" "$rep" "$status" \
      "$cpu_before" "$cpu_after" <<'PY'
import json, sys
s, w, t, j, m, r, n, x, before, after = sys.argv[1:11]
# The gateway's CPU over the measured run (warmup excluded): None for the baseline, or when
# the gateway's process could not be read
cpu = round(float(after) - float(before), 3) if before and after else None
print(json.dumps({"scenario": s, "workload": w, "tool": t, "journal": j,
                  "mode": m, "repeat": int(n), "exit_status": int(x),
                  "rate": int(r) if t == "wrk2" else None, "gateway_cpu_s": cpu}))
PY
)"
  python3 "$HERE/lib/parse.py" parse "$RAW/$file_tag.txt" "$meta" > "$OUT/$file_tag.json"

  local rps; rps="$(python3 -c 'import json,sys;print(json.load(open(sys.argv[1]))["stats"]["rps"] or 0)' "$OUT/$file_tag.json")"
  ok "  ${tag} [${rep}/${reps}]: ${rps} req/s"
  sleep 3   # let sockets drain before the next run
}

# sweep_rates <level> <workload>: the automatic rates for one journal level and workload,
# comma-separated. The reference is wrk's throughput (median of repeats) for that workload at
# that level: passthrough for NONE, the journal scenario for the others, or passthrough when
# that level was not measured.
sweep_rates() {
  local ref=""
  if [[ "$1" != "NONE" ]]; then
    ref="$(python3 "$HERE/lib/parse.py" max-rps "$OUT" journal "$1" "$2")"
    [[ -n "$ref" ]] || warn "no wrk run of journal=$1 for $2 to size its sweep; using passthrough"
  fi
  [[ -n "$ref" ]] || ref="$(python3 "$HERE/lib/parse.py" max-rps "$OUT" passthrough NONE "$2")"
  [[ -n "$ref" ]] || die "no wrk passthrough result for $2 to size the sweep; pass --sweep-rates"
  python3 - "$ref" "$SWEEP_PERCENT" <<'PY'
import sys
ref, pcts = float(sys.argv[1]), sys.argv[2].split(",")
# Rounded to 100 req/s so the rates read as chosen numbers in the report. A tiny reference can
# still round two points together; a rate runs once, since a repeat would overwrite its result.
rates = [max(100, round(ref * int(p) / 100 / 100) * 100) for p in pcts]
print(",".join(str(r) for r in dict.fromkeys(rates)))
PY
}

# The rates a sweep runs for one journal level and workload, comma-separated: the ladder
# derived for it, or --sweep-rates when that is a fixed list.
declare -A SWEEP_LADDER=()
sweep_ladder() {   # sweep_ladder <level> <workload>
  if [[ "$SWEEP_RATES" == "auto" ]]; then echo "${SWEEP_LADDER[$1/$2]}"; else echo "$SWEEP_RATES"; fi
}

# The gateway's memory: idle once it is ready, and the peaks while it serves, sampled every
# second until mem_end. Recorded in environment.txt as mem_<scenario>_<level>, in kB.
MEM_IDLE=""; MEM_WATCH_PID=""; MEM_FILE=""
mem_begin() {
  local pid; pid="$(gateway_pid)"
  MEM_IDLE=""; MEM_WATCH_PID=""
  [[ -n "$pid" && "$pid" != 0 ]] || return 0
  # Long enough for what a start leaves behind (the JVM's startup threads, the first
  # upstream connection) to settle, short against the run.
  sleep 5
  MEM_IDLE="$(python3 "$HERE/lib/mem.py" read "$pid")"
  MEM_FILE="$RUNDIR/mem-peaks.txt"
  rm -f "$MEM_FILE"
  python3 "$HERE/lib/mem.py" watch "$pid" "$MEM_FILE" 1 &
  MEM_WATCH_PID=$!
}
mem_end() {   # mem_end <scenario> <level>
  [[ -n "$MEM_WATCH_PID" ]] || return 0
  kill "$MEM_WATCH_PID" 2>/dev/null || true
  wait "$MEM_WATCH_PID" 2>/dev/null || true
  MEM_WATCH_PID=""
  local rss held peaks
  read -r rss held <<< "$MEM_IDLE"
  peaks="$(cat "$MEM_FILE" 2>/dev/null || true)"
  echo "mem_${1}_${2}=idle_rss_kb=${rss:-0} idle_held_kb=${held:-0} ${peaks:-peak_rss_kb=0 peak_held_kb=0}" \
    >> "$OUT/environment.txt"
}

# Start to first answer, --startup-runs times: r7 (journal off) or a peer. The clock starts at
# the gateway's exec, seen in /proc by lib/startup.py (container setup is not counted), and
# stops at the first 2xx through a route. Each start gets a fresh journal directory: segments
# left by an earlier start slow the JVM's.
# measure_startup <r7|peer>
measure_startup() {
  local who="$1" run poller ms name armed="$RUNDIR/startup-armed"
  local -a runs=()
  # The name the gateway's process takes at its exec.
  case "$who" in
    r7) name="java" ;; r7-rust) name="r7" ;; nginx) name="nginx" ;; cloud-gateway) name="java" ;;
  esac
  for ((run = 1; run <= STARTUP_RUNS; run++)); do
    rm -f "$armed"
    python3 "$HERE/lib/startup.py" measure "$GW_PORT" /bench/__bench_health "$name" 120 "$armed" \
      > "$RUNDIR/startup-execs.txt" &
    poller=$!
    for _ in {1..500}; do [[ -e "$armed" ]] && break; sleep 0.01; done
    [[ -e "$armed" ]] || die "the startup probe did not start"
    if [[ "$who" == r7 ]]; then start_gateway NONE; else start_peer "$who"; fi
    wait "$poller" || die "no startup time for $who"
    ms="$(python3 "$HERE/lib/startup.py" pick "$RUNDIR/startup-execs.txt" "$(gateway_pid)")" \
      || die "no startup time for $who"
    ok "  startup $who [$run/$STARTUP_RUNS]: $ms ms"
    runs+=("$ms")
    stop_gateway || die "could not stop $who after a startup run"
  done
  echo "startup_ms_${who}=$(IFS=,; echo "${runs[*]}")" >> "$OUT/environment.txt"
}

# One gateway JVM through every workload of a scenario. The first workload is warmed with
# --warmup, and each later one with --rewarm, since the JVM is already hot and only the new
# request shape needs compiling. <only> is the one repeat index to run (--restart-per-repeat),
# or "all" for every repeat back-to-back, which bounds run-to-run noise but not JIT variance.
# run_jvm <scenario> <journal-level> <url> <only>
run_jvm() {
  local scenario="$1" level="$2" url="$3" only="$4" warm="$WARMUP" w t r n rep
  local -a wl tl rates
  if [[ "$scenario" == "sweep" ]]; then
    IFS=',' read -ra wl <<< "$SWEEP_WORKLOADS"; tl=(wrk2)
  else
    IFS=',' read -ra wl <<< "$WORKLOADS"; IFS=',' read -ra tl <<< "$TOOLS"
  fi
  if [[ "$scenario" == peer-* ]]; then start_peer "${scenario#peer-}"; else start_gateway "$level"; fi
  mem_begin
  for w in "${wl[@]}"; do
    rates=("$RATE")
    [[ "$scenario" == "sweep" ]] && IFS=',' read -ra rates <<< "$(sweep_ladder "$level" "$w")"
    for t in "${tl[@]}"; do
      n="$(reps_for "$scenario" "$t")"
      # A sweep climbs its ladder, so the points past the knee come last.
      for r in "${rates[@]}"; do
        for ((rep = 1; rep <= n; rep++)); do
          [[ "$only" == "all" || "$only" == "$rep" ]] || continue
          fire "$t" "$scenario" "$w" "$level" "$r" "$url" "$rep" "$warm"
          warm=""
        done
      done
    done
    # Only a warmup that ran makes the next workload a switch in a hot JVM.
    [[ -z "$warm" ]] && warm="$REWARM"
  done
  mem_end "$scenario" "$level"
  stop_gateway
}

# Run one gateway-backed scenario across workloads, tools and repeats.
# gw_scenario <scenario> <journal-level> <url>
gw_scenario() {
  local scenario="$1" level="$2" url="$3" rep n
  if (( RESTART_PER_REPEAT )); then
    # As many JVMs as the most-repeated tool this scenario runs, so none starts empty.
    local t m; local -a tl
    IFS=',' read -ra tl <<< "$TOOLS"
    [[ "$scenario" == "sweep" ]] && tl=(wrk2)
    n=0
    for t in "${tl[@]}"; do m="$(reps_for "$scenario" "$t")"; (( m > n )) && n="$m"; done
    for ((rep = 1; rep <= n; rep++)); do
      run_jvm "$scenario" "$level" "$url" "$rep"
      # Measured after the stop: the journal is written asynchronously, so before it the
      # size depends on how far the writer has caught up.
      [[ "$scenario" == peer-* ]] \
        || echo "journal_bytes_${scenario}_${level}_n${rep}=$(journal_size)" >> "$OUT/environment.txt"
    done
  else
    run_jvm "$scenario" "$level" "$url" all
    [[ "$scenario" == peer-* ]] || echo "journal_bytes_${scenario}_${level}=$(journal_size)" >> "$OUT/environment.txt"
  fi
}

# ----------------------------------------------------------------- main

preflight
log "mode=$MODE threads=$THREADS conns=$CONNECTIONS duration=$DURATION latency-duration=$LATENCY_DURATION"
log "warmup=$WARMUP rewarm=$REWARM rate=$RATE repeat=$REPEAT latency-repeat=$LATENCY_REPEAT restart-per-repeat=$RESTART_PER_REPEAT"
log "scenarios=$SCENARIOS"
log "results -> $OUT"

{
  echo "mode=$MODE"
  echo "threads=$THREADS connections=$CONNECTIONS duration=$DURATION latency_duration=$LATENCY_DURATION"
  echo "warmup=$WARMUP rewarm=$REWARM"
  echo "rate=$RATE repeat=$REPEAT latency_repeat=$LATENCY_REPEAT restart_per_repeat=$RESTART_PER_REPEAT"
  echo "scenarios=$SCENARIOS workloads=$WORKLOADS tools=$TOOLS"
  echo "sweep_rates=$SWEEP_RATES sweep_percent=$SWEEP_PERCENT sweep_levels=$SWEEP_LEVELS sweep_workloads=$SWEEP_WORKLOADS"
  echo "journal_levels=$JOURNAL_LEVELS"
  echo "host=$(uname -srm) cpus=$(getconf _NPROCESSORS_ONLN)"
  if [[ "$MODE" == "docker" ]]; then
    echo "image=$GW_IMAGE user=$GW_UID:$GW_GID"
  else
    echo "java=$(java -version 2>&1 | head -n1 || echo n/a)"
  fi
  echo "wrk=$(wrk --version 2>&1 | head -n1 || echo n/a)"
  echo "wrk2=$(wrk2 --version 2>&1 | head -n1 || echo n/a)"
  echo "jar=$JAR"
  echo "jvm_opts=$JVM_OPTS"
  echo "r7_poller_mode=${R7_POLLER_MODE:-default}"
  echo "backend_image=$BACKEND_IMAGE"
  if has "$SCENARIOS" peers || has "$SCENARIOS" startup; then
    echo "peers=$PEERS peer_nginx_image=$PEER_NGINX_IMAGE peer_cloud_gateway_image=$PEER_CLOUD_GATEWAY_IMAGE peer_r7_rust_image=${PEER_R7_RUST_IMAGE:-built from rust/}"
  fi
  echo "ports=gateway:$GW_PORT management:$GW_STATUS_PORT backend:$BACKEND_PORT"
  echo "pinning=$PIN_METHOD backend_cpus=${BACKEND_CPUS:-none} gateway_cpus=${GATEWAY_CPUS:-none} load_cpus=${LOAD_CPUS:-none}"
  echo "git=$(git -C "$REPO" rev-parse --short HEAD 2>/dev/null || echo n/a)"
  echo "date=$(date -Is)"
} > "$OUT/environment.txt"

# Every run the selected profile will make, written before any of them, so the verdict can
# tell a run that produced no result from one that was never asked for. Mirrors the loops below.
plan_rows() {   # plan_rows <scenario> <journal> <rate> <tool...>
  local s="$1" j="$2" r="$3" w t rep n; shift 3
  for w in "${PLAN_WL[@]}"; do for t in "$@"; do
    n="$(reps_for "$s" "$t")"
    for ((rep = 1; rep <= n; rep++)); do
      printf '%s\t%s\t%s\t%s\t%s\t%s\n' "$s" "$w" "$t" "$j" "$([[ "$t" == wrk2 ]] && echo "$r" || echo -)" "$rep"
    done
  done; done
}
IFS=',' read -ra PLAN_WL <<< "$WORKLOADS"
IFS=',' read -ra PLAN_TL <<< "$TOOLS"
{
  has "$SCENARIOS" baseline    && plan_rows baseline - "$RATE" "${PLAN_TL[@]}"
  has "$SCENARIOS" passthrough && plan_rows passthrough NONE "$RATE" "${PLAN_TL[@]}"
  has "$SCENARIOS" filtered    && plan_rows filtered NONE "$RATE" "${PLAN_TL[@]}"
  if has "$SCENARIOS" peers; then
    IFS=',' read -ra PLIST <<< "$PEERS"
    for p in "${PLIST[@]}"; do plan_rows "peer-$p" "$(peer_level "$p")" "$RATE" "${PLAN_TL[@]}"; done
  fi
  if has "$SCENARIOS" journal; then
    IFS=',' read -ra LEVELS <<< "$JOURNAL_LEVELS"
    for level in "${LEVELS[@]}"; do plan_rows journal "$level" "$RATE" "${PLAN_TL[@]}"; done
  fi
  if has "$SCENARIOS" sweep; then
    IFS=',' read -ra SLEVELS <<< "$SWEEP_LEVELS"
    IFS=',' read -ra PLAN_WL <<< "$SWEEP_WORKLOADS"
    if [[ "$SWEEP_RATES" == "auto" ]]; then
      # Replaced by the real rates when the sweep derives them; one left behind is a sweep
      # that never ran, and the verdict counts it as missing.
      for level in "${SLEVELS[@]}"; do plan_rows sweep "$level" auto wrk2; done
    else
      IFS=',' read -ra SRATES <<< "$SWEEP_RATES"
      for level in "${SLEVELS[@]}"; do for r in "${SRATES[@]}"; do
        plan_rows sweep "$level" "$r" wrk2
      done; done
    fi
  fi
  true
} > "$OUT/plan.tsv"

# The Rust image once, before any run: a cold build takes minutes, which must not land inside
# a timed start, and every start then uses the same image.
if [[ ",$PEERS," == *",r7-rust"* ]] && { has "$SCENARIOS" peers || has "$SCENARIOS" startup; }; then
  PEER_R7_RUST_IMAGE="$(r7_rust_image)"
  echo "peer_r7_rust_image_resolved=$PEER_R7_RUST_IMAGE" >> "$OUT/environment.txt"
fi

start_backend
{
  echo "effective_cpus_backend=$(container_cpus r7-bench-backend)"
  # The load generators are short-lived, so a probe started the same way stands in for them.
  pin_prefix "$LOAD_CPUS"
  echo "effective_cpus_load=$("${PIN[@]}" awk '/^Cpus_allowed_list:/ {print $2}' /proc/self/status)"
} >> "$OUT/environment.txt"

# 1. Baseline: straight at the backend. The floor.
if has "$SCENARIOS" baseline; then
  log "=== scenario: baseline (no gateway) ==="
  IFS=',' read -ra WL <<< "$WORKLOADS"
  IFS=',' read -ra TL <<< "$TOOLS"
  for w in "${WL[@]}"; do
    # nginx has no JIT; the warmup opens connections and fills caches, so --rewarm will do.
    warm="$REWARM"
    for t in "${TL[@]}"; do
      n="$(reps_for baseline "$t")"
      for ((rep = 1; rep <= n; rep++)); do
        fire "$t" baseline "$w" "-" "$RATE" \
          "http://127.0.0.1:$BACKEND_PORT/bench" "$rep" "$warm"
        warm=""
      done
    done
  done
fi

# 2. Passthrough: r7 in the path, no filters, journal off.
#    This is the denominator for everything below it.
if has "$SCENARIOS" passthrough; then
  log "=== scenario: passthrough (r7, no filters, journal=NONE) ==="
  gw_scenario passthrough NONE "http://127.0.0.1:$GW_PORT/bench"
fi

# 3. Filtered: the cost of the filter chain, journal still off.
if has "$SCENARIOS" filtered; then
  log "=== scenario: filtered (AddCorrelationId + header rewrites) ==="
  gw_scenario filtered NONE "http://127.0.0.1:$GW_PORT/filtered"
fi

# 4. Journal cost matrix. NONE is deliberately absent: it is `passthrough`.
if has "$SCENARIOS" journal; then
  log "=== scenario: journal ($JOURNAL_LEVELS) ==="
  IFS=',' read -ra LEVELS <<< "$JOURNAL_LEVELS"
  for level in "${LEVELS[@]}"; do
    gw_scenario journal "$level" "http://127.0.0.1:$GW_PORT/bench"
  done
fi

# 5. Peers: other gateways in r7's place, measured the way passthrough is.
if has "$SCENARIOS" peers; then
  log "=== scenario: peers ($PEERS) ==="
  IFS=',' read -ra PLIST <<< "$PEERS"
  for p in "${PLIST[@]}"; do
    gw_scenario "peer-$p" "$(peer_level "$p")" "http://127.0.0.1:$GW_PORT/bench"
  done
fi

# 6. Startup: r7 and every peer, journal off. A journal level changes nothing at rest, so the
#    peers that only differ by it are left out.
if has "$SCENARIOS" startup; then
  log "=== scenario: startup ($STARTUP_RUNS starts each) ==="
  measure_startup r7
  IFS=',' read -ra PLIST <<< "$PEERS"
  for p in "${PLIST[@]}"; do
    [[ "$(peer_level "$p")" == "-" ]] && measure_startup "$p"
  done
fi

# 7. Rate sweep: p99 against offered load. The curve that characterises a
#    gateway, and the only way to find the knee rather than guess at it.
if has "$SCENARIOS" sweep; then
  log "=== scenario: sweep (wrk2, rates=$SWEEP_RATES, levels=$SWEEP_LEVELS) ==="
  IFS=',' read -ra SLEVELS <<< "$SWEEP_LEVELS"
  IFS=',' read -ra SWL <<< "$SWEEP_WORKLOADS"
  if [[ "$SWEEP_RATES" == "auto" ]]; then
    # One ladder per level and workload: a slow workload sharing a fast one's ladder could
    # have every point past its knee. All derived up front, from wrk runs that are done.
    for level in "${SLEVELS[@]}"; do
      for w in "${SWL[@]}"; do
        rates="$(sweep_rates "$level" "$w")"
        log "sweep rates for $level/$w: $rates"
        echo "sweep_rates_${level}_${w}=$rates" >> "$OUT/environment.txt"
        SWEEP_LADDER["$level/$w"]="$rates"
        IFS=',' read -ra SRATES <<< "$rates"
        PLAN_WL=("$w")
        awk -F'\t' -v l="$level" -v w="$w" '!($1 == "sweep" && $2 == w && $4 == l && $5 == "auto")' \
          "$OUT/plan.tsv" > "$OUT/plan.tsv.new"
        for r in "${SRATES[@]}"; do plan_rows sweep "$level" "$r" wrk2; done >> "$OUT/plan.tsv.new"
        mv "$OUT/plan.tsv.new" "$OUT/plan.tsv"
      done
    done
  fi
  for level in "${SLEVELS[@]}"; do
    gw_scenario sweep "$level" "http://127.0.0.1:$GW_PORT/bench"
  done
fi

# ----------------------------------------------------------------- report

python3 "$HERE/lib/parse.py" report "$OUT" --format md  > "$OUT/REPORT.md"
python3 "$HERE/lib/parse.py" report "$OUT" --format tsv > "$OUT/summary.tsv"

echo
cat "$OUT/REPORT.md"
echo
ok "raw output:  $RAW"
ok "report:      $OUT/REPORT.md"
