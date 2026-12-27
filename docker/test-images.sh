#!/usr/bin/env bash
# Runs the Rust images together, on named volumes that start empty:
#   docker/test-images.sh <gateway image> <tailer image>
# A request goes through the gateway, the tailer prints it, and once that is done with the segment
# the request was journaled in, the gateway deletes it.
set -euo pipefail

[[ $# == 2 ]] || { echo "Usage: $0 <gateway image> <tailer image>" >&2; exit 2; }
name="r7-test-$$"
settings="$(mktemp -d)"
containers=("$name-gateway" "$name-tailer")
volumes=("$name-journals" "$name-checkpoints" "$name-warc")

finish() {
  local status=$?
  if (( status != 0 )); then
    for container in "${containers[@]}"; do
      echo "--- $container" >&2
      docker logs "$container" >&2 || true
    done
  fi
  docker rm -fv "${containers[@]}" >/dev/null 2>&1 || true
  docker volume rm "${volumes[@]}" >/dev/null 2>&1 || true
  rm -rf "$settings"
}
trap finish EXIT

# wait_for <what> <command...>: up to a minute
wait_for() {
  local what="$1" i
  shift
  for (( i = 0; i < 120; i++ )); do
    if "$@" >/dev/null 2>&1; then
      echo "ok: $what"
      return
    fi
    sleep 0.5
  done
  echo "FAILED: $what" >&2
  return 1
}

logged() {
  docker logs "$1" 2>&1 | grep -E "$2"
}

finished() {
  docker cp "$name-tailer:/checkpoints/.r7_checkpoints" - | grep -aE '^journal-[0-9]+-[0-9]+=-1'
}

# stop <container>: it must end by itself, as asked
stop() {
  docker stop --time 20 "$1" >/dev/null
  local status
  status="$(docker inspect --format '{{.State.ExitCode}}' "$1")"
  [[ "$status" == 143 ]] || { echo "FAILED: $1 ended with $status, not 143" >&2; return 1; }
  echo "ok: $1 stopped"
}

cat > "$settings/routes.yaml" <<'YAML'
routes:
  - id: greeting
    match:
      - PathPrefix:
          prefix: /
    filters:
      - ReturnResponse:
          status: 200
          body: hello
    journal:
      request:
        level: FULL
      response:
        level: FULL
YAML
cat > "$settings/server.yaml" <<'YAML'
storage:
  retention:
    tailers: [/checkpoints]
    min_age: 0s
YAML
chmod -R a+rX "$settings"

docker run -d --name "$name-gateway" -p 127.0.0.1::8888 -p 127.0.0.1::18888 \
  -e R7_FINGERPRINT_KEY="only-for-this-test-and-long-enough" \
  -v "$settings/routes.yaml:/app/config/routes.yaml:ro" -v "$settings/server.yaml:/app/config/server.yaml:ro" \
  -v "$name-journals:/journals" -v "$name-checkpoints:/checkpoints:ro" "$1" >/dev/null
docker run -d --name "$name-tailer" \
  -v "$name-journals:/journals:ro" -v "$name-checkpoints:/checkpoints" -v "$name-warc:/warc" "$2" >/dev/null

gateway="http://$(docker port "$name-gateway" 8888/tcp)"
wait_for "the gateway answers" curl -fsS "$gateway/first"
[[ "$(curl -fsS "$gateway/second")" == hello ]]
wait_for "the management port is reachable" curl -fsS "http://$(docker port "$name-gateway" 18888/tcp)/health"
wait_for "the tailer prints the exchange" logged "$name-tailer" '"path":"/second"'
stop "$name-gateway"
# It sealed its segments, which the tailer reads to their end
wait_for "the tailer is done with a segment" finished
docker start "$name-gateway" >/dev/null
wait_for "the gateway deletes the segment" logged "$name-gateway" 'Deleted shard-.*\.r7f: every tailer is done with it'
stop "$name-tailer"
stop "$name-gateway"
