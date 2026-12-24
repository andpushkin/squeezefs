#!/bin/sh
# Runs in a container, see test.sh: installs the package of the given kind and uses it once.
set -eu
case $1 in
deb)
    export DEBIAN_FRONTEND=noninteractive
    apt-get update
    apt-get install -y /dist/*.deb zstd
    ;;
rpm) dnf install -y /dist/*.rpm zstd ;;
pkg.tar.zst)
    pacman -Syu --noconfirm zstd
    pacman -U --noconfirm /dist/*.pkg.tar.zst
    ;;
apk) apk add --allow-untrusted /dist/*.apk zstd ;;
tar.gz)
    tar xzf /dist/*.tar.gz -C /tmp
    mkdir -p /usr/bin
    mv /tmp/squeezefs-*/squeezefs /usr/bin/
    ;;
esac

# Tries a command for some seconds
soon() {
    for _ in 1 2 3 4 5 6 7 8 9 10; do
        if "$@"; then return; fi
        sleep 1
    done
    echo "failed: $*"
    exit 1
}
as_nobody() {
    # Some have no `su`, or one that refuses nobody. The `chroot` of BusyBox has no users.
    if chroot --userspec=nobody / true 2>/dev/null; then
        chroot --userspec=nobody / /bin/sh -c "$1"
    else
        su -s /bin/sh -c "$1" nobody
    fi
}
compressed() { squeezefs compress /data && squeezefs status /data | grep -q 'Compressed: 1 file'; }

squeezefs --version
mkdir /data
squeezefs /data
seq 300000 >/data/numbers
before=$(sha256sum </data/numbers)
soon compressed
[ "$(sha256sum </data/numbers)" = "$before" ]
squeezefs status /data
umount /data
[ "$(wc -c </data/numbers)" -lt 1000000 ]
if command -v zstd; then [ "$(zstd -dc </data/numbers | sha256sum)" = "$before" ]; fi

# The same as a permanent folder. The `mount` of plain BusyBox cannot call mount.squeezefs.
if [ "$1" != tar.gz ]; then
    echo '/data /data squeezefs allow_other,nofail,level=3 0 0' >>/etc/fstab
    soon mount /data
    [ "$(sha256sum </data/numbers)" = "$before" ]
    chmod 777 /data
    as_nobody 'echo mine >/data/other && cat /data/other && test -O /data/other'
    mount -a
    [ "$(grep -c ' /data fuse.squeezefs ' /proc/mounts)" = 1 ]
    umount /data
    [ "$(cat /data/other)" = mine ]
fi
soon squeezefs decompress /data
[ "$(sha256sum </data/numbers)" = "$before" ]
squeezefs --version
