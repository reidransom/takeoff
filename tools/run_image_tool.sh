#!/bin/sh
# Execute the source-built tooling on the runner, preserving Docker context/TLS.
set -eu
image=$1
shift
work=$(mktemp -d "${TMPDIR:-/tmp}/takeoff-tool.XXXXXXXXXX")
owner=${work##*/}
name="takeoff-tool-$owner"
label=dev.takeoff.tool-extraction
cleanup() {
    status=$?
    trap - EXIT HUP INT TERM
    if docker container inspect "$name" >/dev/null 2>&1; then
        actual=$(docker container inspect --format '{{index .Config.Labels "dev.takeoff.tool-extraction"}}' "$name") || status=1
        if [ "${actual:-}" = "$owner" ]; then
            docker container rm "$name" >/dev/null || status=1
        else
            printf 'Refusing to remove unowned extraction container %s\n' "$name" >&2
            status=1
        fi
    fi
    rm -rf -- "$work"
    exit "$status"
}
trap cleanup EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM
# Never start this container, bind host paths, or mount a Docker socket.
docker create --name "$name" --label "$label=$owner" --network=none \
    --read-only --cap-drop=ALL --security-opt=no-new-privileges:true \
    --entrypoint=/out/xtask "$image" --help >/dev/null
docker cp "$name:/out/xtask" "$work/xtask"
chmod 0700 "$work/xtask"
"$work/xtask" "$@"
