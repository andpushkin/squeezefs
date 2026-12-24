#!/bin/bash
# Builds all packages for the processor of this machine and puts them into dist/.
#
# Needs docker, nfpm and Rust.
set -euo pipefail
cd "$(dirname "$0")/.."

VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
machine=$(uname -m)
case $machine in
x86_64) ARCH=amd64 ;;
aarch64) ARCH=arm64 ;;
*) echo "no packages for $machine"; exit 1 ;;
esac
export VERSION ARCH
out=target/packages
rm -rf dist
mkdir -p "$out" dist

# Runs cargo in the container of an image, which writes into the given folder
build() {
    local folder=$1 image=$2
    shift 2
    docker run --rm --user "$(id -u):$(id -g)" -v "$PWD:$PWD" -w "$PWD" "$@" "$image" \
        sh -c 'PATH=/cargo/bin:$PATH exec cargo "$@"' cargo \
        build --release --locked --target-dir "$folder"
}
# With glibc 2.28 of 2018, so that the program also runs on older distributions
build "$out/glibc" "quay.io/pypa/manylinux_2_28_$machine" -v "${RUSTUP_HOME:-$HOME/.rustup}:/rustup:ro" -v "${CARGO_HOME:-$HOME/.cargo}/bin:/cargo/bin:ro" \
    -e RUSTUP_HOME=/rustup -e "RUSTUP_TOOLCHAIN=${RUSTUP_TOOLCHAIN:-stable}" -e "CARGO_HOME=$PWD/$out/cargo"
# Without any library, for Alpine and everything else
build "$out/static" rust:1-alpine -e "CARGO_HOME=$PWD/$out/cargo"

export PROGRAM=$out/glibc/release/squeezefs
for format in deb rpm archlinux; do
    nfpm package --config packaging/nfpm.yaml --packager "$format" --target dist/
done
export PROGRAM=$out/static/release/squeezefs
nfpm package --config packaging/nfpm.yaml --packager apk --target dist/
name=squeezefs-$VERSION-linux-$machine
rm -rf "${out:?}/$name"
mkdir "$out/$name"
cp "$PROGRAM" README.md LICENSE "$out/$name/"
tar -C "$out" --owner=0 --group=0 -czf "dist/$name.tar.gz" "$name"
ls -l dist
