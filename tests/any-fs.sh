#!/bin/bash
# Runs all tests with the source directory on different filesystems.
#
#   tests/any-fs.sh                 all that this machine can make
#   tests/any-fs.sh ext4 vfat       only these
#
# Run as a normal user. sudo is used to mount images, which are files in a temporary directory.
# If it needs a password without a terminal, set SUDO="sudo -A" and SUDO_ASKPASS.
#
# Other ways to run them:
#   AS_ROOT=1            the tests themselves run as root, so the kernel uses plain files itself
#   WITH_CAPABILITY=1    the same as a normal user, with a program that has CAP_SYS_ADMIN
#   SQUEEZEFS_TEST_WRITE_CACHE=1    with --write-cache
set -euo pipefail
cd "$(dirname "$0")/.."

read -ra sudo <<<"${SUDO:-sudo}"
all=(ext4 btrfs xfs f2fs vfat exfat tmpfs overlay)
wanted=("$@")
[ ${#wanted[@]} -gt 0 ] || wanted=("${all[@]}")

work=$(mktemp -d)
mounted=()
cleanup() {
    for ((i = ${#mounted[@]} - 1; i >= 0; i--)); do
        "${sudo[@]}" umount "${mounted[i]}" || "${sudo[@]}" umount -l "${mounted[i]}"
    done
    "${sudo[@]}" rm -rf --one-file-system "$work"
    rm -f "${privileged:-}"
}
trap cleanup EXIT
"${sudo[@]}" true

mapfile -t tests < <(cargo --color never test --no-run 2>&1 | sed -n 's/^ *Executable .*(\(.*\))$/\1/p')
[ ${#tests[@]} -gt 0 ] || { echo "the tests do not build, see: cargo test --no-run"; exit 1; }

settings=()
[ -z "${SQUEEZEFS_TEST_WRITE_CACHE:-}" ] || settings+=(SQUEEZEFS_TEST_WRITE_CACHE=1)
if [ -n "${WITH_CAPABILITY:-}" ]; then
    # Not in $work, because capabilities of files do not count on many a /tmp
    privileged=$PWD/target/squeezefs-with-capability
    cp target/debug/squeezefs "$privileged"
    "${sudo[@]}" setcap cap_sys_admin+p "$privileged"
    settings+=("SQUEEZEFS_TEST_PROGRAM=$privileged")
fi

# Mounts filesystem $1 at $2
prepare() {
    local fs=$1 dir=$2 image="$work/$1.img" owner="uid=$(id -u),gid=$(id -g)"
    mkdir -p "$dir"
    case $fs in
    tmpfs) "${sudo[@]}" mount -t tmpfs -o "size=600m,mode=0777" tmpfs "$dir" ;;
    overlay)
        # The layers of an overlay cannot be on every filesystem, so they get their own
        prepare tmpfs "$work/overlay-layers" || return
        mkdir "$work/overlay-layers/"{lower,upper,work}
        "${sudo[@]}" mount -t overlay -o "lowerdir=$work/overlay-layers/lower,upperdir=$work/overlay-layers/upper,workdir=$work/overlay-layers/work" overlay "$dir"
        ;;
    *)
        command -v "mkfs.$fs" >/dev/null || { echo "there is no mkfs.$fs"; return 1; }
        truncate -s 1G "$image"
        "mkfs.$fs" "$image" || return
        case $fs in
        vfat | exfat) "${sudo[@]}" mount -o "loop,$owner" "$image" "$dir" ;;
        *) "${sudo[@]}" mount -o loop "$image" "$dir" ;;
        esac
        ;;
    esac || return
    mounted+=("$dir")
    case $fs in vfat | exfat) ;; *) "${sudo[@]}" chown "$(id -u):$(id -g)" "$dir" ;; esac
}

run() {
    local fs=$1 failed=0 as=()
    [ -z "${AS_ROOT:-}" ] || as=("${sudo[@]}" env "SQUEEZEFS_STRESS_SECONDS=${SQUEEZEFS_STRESS_SECONDS:-5}")
    as+=(env "${settings[@]}" "SQUEEZEFS_TEST_DIR=$work/$fs" timeout 300)
    {
        for test in "${tests[@]}"; do
            "${as[@]}" "$test" --nocapture || failed=1
        done
        # These fill the disk, so they run after all others and one at a time. Afterwards a small btrfs
        # may have no room left for its own data, and then turns itself to read-only.
        for test in "${tests[@]}"; do
            "${as[@]}" "$test" --ignored --nocapture --test-threads=1 || failed=1
        done
    } >"$work/$fs.log" 2>&1
    return $failed
}

declare -A jobs
for fs in "${wanted[@]}"; do
    if prepare "$fs" "$work/$fs" >"$work/$fs.log" 2>&1; then
        run "$fs" &
        jobs[$fs]=$!
    else
        echo "$fs: not available on this machine: $(grep -v '^ *dmesg' "$work/$fs.log" | tail -1)"
    fi
done

result=0
for fs in "${!jobs[@]}"; do
    if wait "${jobs[$fs]}"; then verdict=passed; else verdict=FAILED result=1; fi
    count=$(awk '/^test result:/ { n += $4 } END { print n + 0 }' "$work/$fs.log")
    echo "$fs: $verdict, $count tests"
    grep -h '^skipped' "$work/$fs.log" | sort | uniq -c | sed 's/^ */    /' || true
    grep -ho 'room for .*' "$work/$fs.log" | sed 's/^/    /' || true
    [ $verdict = passed ] && continue
    grep -hE 'panicked|FAILED|left:|right:|error' -A2 "$work/$fs.log" | head -60
    # A filesystem with a problem of its own turns itself to read-only, for example
    "${sudo[@]}" dmesg 2>/dev/null | grep -iE "$fs|loop[0-9]|I/O error" | tail -20 | sed 's/^/    kernel: /' || true
done
exit $result
