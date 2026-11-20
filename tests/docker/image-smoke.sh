#!/bin/sh
# Usage: tests/docker/image-smoke.sh IMAGE [PLATFORM]
#
# Release-image smoke test against a disposable PostgreSQL: migrate and
# bootstrap-admin, then serve with a local payload adapter, become ready, serve
# the web UI and answer an authenticated API call. Everything lives in Docker
# volumes and one network (no bind mounts, no published ports), so it works
# unchanged against the Forgejo jobs' sibling Docker-in-Docker daemon. A foreign
# PLATFORM (linux/arm64 on an x86 runner) runs under the host's QEMU binfmt.
set -eu

image=$1
platform=${2:-}
run_id="${GITHUB_RUN_ID:-local}-$(od -An -N4 -tx4 /dev/urandom | tr -d ' \n')"
net="sct-smoke-$run_id"
db="sct-smoke-db-$run_id"
srv="sct-smoke-srv-$run_id"
cfg="sct-smoke-cfg-$run_id"
data="sct-smoke-data-$run_id"
postgres_image=postgres:17.6-alpine
plat=${platform:+--platform=$platform}

cleanup() {
    status=$?
    if [ "$status" != 0 ]; then
        echo "=== smoke test failed; server log ===" >&2
        docker logs "$srv" 2>&1 | tail -50 >&2 || true
    fi
    docker rm -f "$srv" "$db" >/dev/null 2>&1 || true
    docker volume rm "$cfg" "$data" >/dev/null 2>&1 || true
    docker network rm "$net" >/dev/null 2>&1 || true
}
trap cleanup EXIT INT TERM

docker network create "$net" >/dev/null
docker volume create "$cfg" >/dev/null
docker volume create "$data" >/dev/null

password=$(od -An -N16 -tx1 /dev/urandom | tr -d ' \n')
docker run -d --name "$db" --network "$net" --log-driver json-file \
    -e POSTGRES_USER=sct -e POSTGRES_DB=sct -e "POSTGRES_PASSWORD=$password" \
    "$postgres_image" >/dev/null

# Config and payload directories, written with the image's own busybox.
docker run --rm -i $plat --user 0 --entrypoint sh \
    -v "$cfg:/etc/sct" -v "$data:/var/lib/sct" "$image" -c '
        cat > /etc/sct/config.toml
        install -d -o 10001 -g 10001 -m 0700 /var/lib/sct/objects /var/lib/sct/checkpoints
        chmod 0644 /etc/sct/config.toml' <<'TOML'
bind = "0.0.0.0:8080"
public_url = "http://127.0.0.1:8080"
web_dir = "/app/web"
checkpoint_dir = "/var/lib/sct/checkpoints"
database_url_env = "SCT_DATABASE_URL"
development = true
enable_test_adapter = false
workers = 2
session_expiry_seconds = 3600

[[pools]]
id = "smoke_pool"
capacity_bytes = 1000000000
overhead_bytes = 10000000
staging_bytes = 100000000

[[backends]]
pool_id = "smoke_pool"
[backends.settings]
directory = "/var/lib/sct/objects"
headroom_bytes = 0
[backends.inspection]
id = "smoke_backend"
display_name = "Smoke local storage"
adapter_kind = "local"
observed_health = "unknown"
[backends.inspection.hints]
TOML

i=0
until docker exec "$db" pg_isready -q -U sct -d sct; do
    i=$((i + 1)); [ "$i" -lt 60 ] || { echo "PostgreSQL never became ready" >&2; exit 1; }
    sleep 1
done

sct_run() {
    docker run $plat --network "$net" -v "$cfg:/etc/sct:ro" -v "$data:/var/lib/sct" \
        -e "SCT_DATABASE_URL=postgres://sct:$password@$db:5432/sct" "$@"
}

echo "=== bootstrap-admin ==="
out=$(sct_run --rm "$image" bootstrap-admin) || { echo "bootstrap-admin failed: $out" >&2; exit 1; }
token=$(printf "%s" "$out" | sed -n 's/.*"secret":"\([^"]*\)".*/\1/p')
[ -n "$token" ] || { echo "bootstrap-admin printed no secret" >&2; exit 1; }

echo "=== serve ==="
sct_run -d --name "$srv" --log-driver json-file "$image" >/dev/null
i=0
until [ "$(docker inspect -f '{{.State.Health.Status}}' "$srv")" = healthy ]; do
    [ "$(docker inspect -f '{{.State.Running}}' "$srv")" = true ] || { echo "server exited" >&2; exit 1; }
    i=$((i + 1)); [ "$i" -lt 120 ] || { echo "server never became healthy" >&2; exit 1; }
    sleep 2
done

fetch() { docker exec "$srv" wget -q -O - "$@"; }
fetch http://127.0.0.1:8080/ | grep -q '<div id="app"' || { echo "web UI not served" >&2; exit 1; }
fetch --header "Authorization: Bearer $token" http://127.0.0.1:8080/api/v1/capabilities \
    | grep -q '"' || { echo "authenticated capabilities call failed" >&2; exit 1; }
if fetch http://127.0.0.1:8080/api/v1/capabilities >/dev/null 2>&1; then
    echo "unauthenticated capabilities call succeeded" >&2; exit 1
fi

echo "=== graceful stop ==="
docker stop -t 30 "$srv" >/dev/null
[ "$(docker inspect -f '{{.State.ExitCode}}' "$srv")" = 0 ] || { echo "non-zero exit on SIGTERM" >&2; exit 1; }
echo "image smoke test passed: $image ${platform:-native}"
