#!/usr/bin/env bash
set -euo pipefail

export OTAFLUX_ROOT
OTAFLUX_ROOT=$(cd "$(dirname "$0")/../.." && pwd -P)
# Test-only credentials; Harbor, MQTT and OtaFlux are not published to the host.
export HARBOR_E2E_PASSWORD=HarborE2E123 HARBOR_E2E_SECRET=harbor-e2e-secret
# Harbor publishes amd64 images only.
export DOCKER_DEFAULT_PLATFORM=linux/amd64
harbor_version=v2.15.5
test_dir="$OTAFLUX_ROOT/tests/harbor"
workdir=$(mktemp -d "$HOME/otaflux-harbor-e2e.XXXXXX")

# Compose project names must be lowercase.
workdir_suffix=$(printf '%s' "${workdir##*.}" | tr '[:upper:]' '[:lower:]')
compose() {
    docker compose --project-name "otaflux-harbor-$workdir_suffix" \
        -f "$workdir/docker-compose.yml" -f "$test_dir/compose.yaml" "$@"
}

http() {
    compose run --rm --no-deps -T http --fail-with-body --silent --show-error --max-time 15 "$@"
}

ready() {
    http --retry 45 --retry-all-errors --retry-delay 2 --max-time 4 "$1" >/dev/null
}

harbor_api() {
    http --user "admin:$HARBOR_E2E_PASSWORD" --header 'Content-Type: application/json' \
        --data "$2" "http://proxy:8080/api/v2.0/$1"
}

cleanup() {
    local status=$? cleanup_status=0
    trap - EXIT
    if [[ -f "$workdir/docker-compose.yml" ]]; then
        if (( status != 0 )); then
            compose ps -a || true
            compose logs --no-color --tail 50 otaflux mqtt || true
            if compgen -G "$workdir/logs/*.log" >/dev/null; then
                tail -n 30 "$workdir"/logs/*.log || true
            fi
        fi
        compose down --volumes --remove-orphans --rmi local || cleanup_status=$?
    fi
    if (( cleanup_status != 0 )); then
        # Keep the generated config and bind mounts for a teardown retry.
        printf 'Compose teardown failed; keeping %s\n' "$workdir" >&2
    elif ! rm -rf "$workdir"; then
        # Harbor's containers create files owned by their service users.
        if ! docker run --rm -v "$workdir:/cleanup" alpine:3.22 sh -c 'rm -rf /cleanup/*' ||
            ! rmdir "$workdir"; then
            cleanup_status=1
            printf 'Could not remove %s\n' "$workdir" >&2
        fi
    fi
    exit "$((status != 0 ? status : cleanup_status))"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

mkdir -p "$workdir"/{fixtures,common/config,data}
printf 'Harbor webhook E2E firmware\n' > "$workdir/fixtures/firmware.bin"

docker run --rm -v "$test_dir/harbor.yml:/input/harbor.yml:ro" -v "$workdir/data:/data" \
    -v "$workdir:/compose_location" -v "$workdir/common/config:/config" \
    "goharbor/prepare:$harbor_version" prepare

compose up -d --build proxy jobservice otaflux mqtt
ready http://proxy:8080/api/v2.0/ping
ready http://otaflux:8080/health

harbor_api projects '{"project_name":"firmware","public":false}'
harbor_api projects/firmware/webhook/policies "$(jq -nc --arg secret "$HARBOR_E2E_SECRET" '{
    name: "otaflux-e2e", enabled: true, event_types: ["PUSH_ARTIFACT"],
    targets: [{type: "http", address: "http://otaflux:8080/webhooks/harbor", auth_header: $secret}]
}')"

compose exec -T mqtt mosquitto_sub -i firmware-check -t otaflux/device -C 1 -W 90 \
    </dev/null > "$workdir/notification.json" &
subscriber=$!
for ((attempt = 0; attempt < 30; attempt++)); do
    if [[ "$(compose logs --no-color mqtt)" == *"firmware-check 0 otaflux/device"* ]]; then
        break
    fi
    sleep 1
done
if (( attempt == 30 )); then
    echo "MQTT subscription was not registered" >&2
    exit 1
fi

compose run --rm --no-deps -T oras push --plain-http --username admin \
    --password-stdin proxy:8080/firmware/device:1.0.0 \
    firmware.bin:application/vnd.espressif.esp32.firmware.v1+binary <<< "$HARBOR_E2E_PASSWORD"

# Require the webhook notification before fetching firmware on demand.
wait "$subscriber"
size=$(wc -c < "$workdir/fixtures/firmware.bin")
jq -e --argjson size "$size" '.version == "1.0.0" and .size == $size' "$workdir/notification.json"
http 'http://otaflux:8080/firmware?device=device' > "$workdir/download.bin"
cmp "$workdir/fixtures/firmware.bin" "$workdir/download.bin"
echo "Harbor push delivered the expected MQTT notification and firmware."
