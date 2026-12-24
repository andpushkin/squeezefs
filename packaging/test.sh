#!/bin/bash
# Installs the packages in dist/ in containers of distributions, and uses each once.
#
#   packaging/test.sh                all
#   packaging/test.sh debian:11      only this
set -euo pipefail
cd "$(dirname "$0")/.."

declare -A packages=(
    [debian:11]=deb [debian:stable]=deb [ubuntu:22.04]=deb [ubuntu:latest]=deb
    [almalinux:8]=rpm [almalinux:10]=rpm [fedora:latest]=rpm
    [archlinux:latest]=pkg.tar.zst
    [alpine:latest]=apk
    [busybox:latest]=tar.gz
)
# There is no official image for others
[ "$(uname -m)" = x86_64 ] || unset 'packages[archlinux:latest]'
images=("$@")
[ ${#images[@]} -gt 0 ] || images=("${!packages[@]}")

for image in "${images[@]}"; do
    compgen -G "dist/*.${packages[$image]}" >/dev/null ||
        { echo "there is no package for $image, see build.sh"; exit 1; }
done
logs=$(mktemp -d)
trap 'rm -rf "$logs"' EXIT
declare -A jobs
for image in "${images[@]}"; do
    timeout 600 docker run --rm --device /dev/fuse --cap-add SYS_ADMIN --security-opt apparmor=unconfined \
        -v "$PWD/dist:/dist:ro" -v "$PWD/packaging/use.sh:/use.sh:ro" \
        "$image" sh /use.sh "${packages[$image]}" >"$logs/${image/:/-}" 2>&1 &
    jobs[$image]=$!
done
result=0
for image in "${!jobs[@]}"; do
    if wait "${jobs[$image]}"; then
        echo "$image: passed, $(tail -1 "$logs/${image/:/-}")"
    else
        result=1
        echo "$image: FAILED"
        tail -40 "$logs/${image/:/-}" | sed 's/^/    /'
    fi
done
exit $result
