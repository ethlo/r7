#!/usr/bin/env bash
# Builds rust/crates/example-plugin into an r7 image as its Dockerfile does, and runs that; then
# starts a plug-in with `r7-build new` and checks that it tests, builds and validates as written:
#   docker/test-builder.sh <builder image> <r7 image>
set -euo pipefail

[[ $# == 2 ]] || { echo "Usage: $0 <builder image> <r7 image>" >&2; exit 2; }
example="$(dirname "$0")/../rust/crates/example-plugin"
name="r7-test-builder-$$"
settings="$(mktemp -d)"
fresh="$(mktemp -d)"

finish() {
  local status=$?
  if (( status != 0 )); then
    docker logs "$name" >&2 || true
  fi
  docker rm -fv "$name" >/dev/null 2>&1 || true
  docker image rm "$name" "$name-new" >/dev/null 2>&1 || true
  rm -rf "$settings" "$fresh"
}
trap finish EXIT

# The template first: what a user starts from must test, build and validate as written. The
# builder of the Docker daemon itself, which has the images that were just built
docker run --rm --user "$(id -u):$(id -g)" -v "$fresh:/plugins" "$1" r7-build new tenant-gate
docker buildx build --builder default --build-arg "BUILDER=$1" --target test "$fresh"
docker buildx build --builder default --build-arg "BUILDER=$1" --build-arg "R7=$2" --load -t "$name-new" "$fresh"
chmod -R a+rX "$fresh"
docker run --rm -v "$fresh/config:/app/config:ro" -e R7_FINGERPRINT_KEY="only-for-this-test-and-long-enough" \
  "$name-new" --validate-only
echo "ok: a new plug-in tests, builds and validates"

docker buildx build --builder default --build-arg "BUILDER=$1" --target test "$example"
echo "ok: the example's tests pass in the builder"
docker buildx build --builder default --build-arg "BUILDER=$1" --build-arg "R7=$2" --load -t "$name" "$example"

cat > "$settings/routes.yaml" <<'YAML'
routes:
  - id: with-key
    match:
      - HasHeader:
          header_name: X-Key
    filters:
      - BlockToken:
          token_header: X-Key
          blocked_token: stolen
      - ReturnResponse:
          status: 200
          body: hello
YAML
chmod -R a+rX "$settings"
docker run -d --name "$name" -p 127.0.0.1::8888 -e R7_FINGERPRINT_KEY="only-for-this-test-and-long-enough" \
  -v "$settings/routes.yaml:/app/config/routes.yaml:ro" "$name" >/dev/null
gateway="http://$(docker port "$name" 8888/tcp)"

# expect <status> <curl arguments...>
expect() {
  local status i
  for (( i = 0; i < 60; i++ )); do
    status="$(curl -s -o /dev/null -w '%{http_code}' "${@:2}" "$gateway/")" && break
    sleep 0.5
  done
  [[ "$status" == "$1" ]] || { echo "FAILED: ${*:2} got $status, not $1" >&2; return 1; }
  echo "ok: $1 ${*:2}"
}
expect 404
expect 200 -H 'X-Key: mine'
expect 403 -H 'X-Key: stolen'
# It is the tailer too, and does all else that the published image does
"$(dirname "$0")/test-image.sh" "$name"
