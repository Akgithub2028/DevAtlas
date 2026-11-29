#!/bin/sh
set -eu

image=$1
expected_version=$2
worktree=$(mktemp -d)
container=
cleanup() {
    if [ -n "$container" ]; then
        docker rm -f -v "$container" >/dev/null 2>&1 || :
    fi
    rm -rf -- "$worktree"
}
trap cleanup EXIT
trap 'exit 1' HUP INT TERM

chmod 0755 "$worktree"
printf '%s\n' 'community container smoke fixture' > "$worktree/fixture.txt"
chmod 0644 "$worktree/fixture.txt"
container=$(docker run -d --network none --cap-drop ALL --security-opt no-new-privileges \
    --mount "type=bind,source=$worktree,target=/workspace,readonly" \
    --volume /data "$image")

attempt=0
until docker exec "$container" devatlas doctor; do
    attempt=$((attempt + 1))
    if [ "$attempt" -ge 15 ]; then
        docker logs "$container"
        exit 1
    fi
    sleep 1
done
test "$(docker exec "$container" id -u)" = "10001"
test "$(docker exec "$container" devatlas --version)" = "devatlas $expected_version"
docker exec "$container" devatlas roots add --workspace smoke /workspace
docker exec "$container" devatlas scan --workspace smoke --wait
docker exec "$container" devatlas search --workspace smoke --literal 'community container smoke fixture' |
    grep -F '/workspace/fixture.txt'
