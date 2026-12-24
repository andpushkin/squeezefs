#!/bin/bash
# Builds a signed apt repository from .deb files. The workflow "Page" publishes it with the website.
#
#   packaging/apt-repo.sh FOLDER FILE.deb...
#
# FOLDER is replaced. Needs apt-ftparchive (apt-utils), and gpg with one secret key without a
# passphrase, or its fingerprint in GPG_KEY_ID.
#
#   pool/main/squeezefs_VERSION_ARCH.deb
#   dists/stable/{InRelease,Release,Release.gpg}
#   dists/stable/main/binary-ARCH/Packages{,.gz}
#   squeezefs.gpg, squeezefs.asc     the public key
#   squeezefs.sources                for /etc/apt/sources.list.d
#   index.html                       how to use it
set -euo pipefail

out=${1:?usage: apt-repo.sh FOLDER FILE.deb...}
shift
[ $# -gt 0 ] || { echo "no .deb files"; exit 1; }
url=${APT_REPO_URL:-https://andpushkin.github.io/squeezefs/apt}
key=$(gpg --batch --with-colons --list-secret-keys ${GPG_KEY_ID:-} | awk -F: '$1 == "fpr" { print $10; exit }')
[ -n "$key" ] || { echo "gpg has no secret key to sign with"; exit 1; }

rm -rf "$out"
mkdir -p "$out/pool/main"
archs=()
for deb in "$@"; do
    # apt-ftparchive looks for the architecture in the name
    read -r name version arch < <(dpkg-deb --show --showformat '${Package} ${Version} ${Architecture}\n' "$deb")
    cp "$deb" "$out/pool/main/${name}_${version}_$arch.deb"
    archs+=("$arch")
done
mapfile -t archs < <(printf '%s\n' "${archs[@]}" | sort -u)

cd "$out"
for arch in "${archs[@]}"; do
    index=dists/stable/main/binary-$arch
    mkdir -p "$index"
    apt-ftparchive --arch "$arch" packages pool/main >"$index/Packages"
    grep -q '^Package: ' "$index/Packages"
    gzip -9kn "$index/Packages"
done
# Not in dists at first, or it would list its own unfinished self
apt-ftparchive \
    -o APT::FTPArchive::Release::Origin=squeezefs \
    -o APT::FTPArchive::Release::Label=squeezefs \
    -o APT::FTPArchive::Release::Suite=stable \
    -o APT::FTPArchive::Release::Codename=stable \
    -o APT::FTPArchive::Release::Architectures="${archs[*]}" \
    -o APT::FTPArchive::Release::Components=main \
    release dists/stable >Release
mv Release dists/stable/
gpg --batch --yes --local-user "$key" --clearsign -o dists/stable/InRelease dists/stable/Release
gpg --batch --yes --local-user "$key" --armor --detach-sign -o dists/stable/Release.gpg dists/stable/Release
gpg --batch --export "$key" >squeezefs.gpg
gpg --batch --armor --export "$key" >squeezefs.asc

cat >squeezefs.sources <<EOF
Types: deb
URIs: $url
Suites: stable
Components: main
Architectures: ${archs[*]}
Signed-By: /usr/share/keyrings/squeezefs.gpg
EOF
on=$(printf '%s and ' "${archs[@]}")
cat >index.html <<EOF
<!doctype html>
<html lang="en">
<meta charset="utf-8">
<meta name="viewport" content="width=device-width">
<title>squeezefs apt repository</title>
<style>:root{color-scheme:light dark}body{font:17px/1.55 system-ui,sans-serif;max-width:52rem;margin:2rem auto;padding:0 20px}pre{background:#8883;padding:1rem;overflow-x:auto}code{overflow-wrap:anywhere}</style>
<h1>squeezefs apt repository</h1>
<p>For Debian 11, Ubuntu 22.04 and later, on ${on% and }. It has version $version.</p>
<pre>curl -fsSL $url/squeezefs.gpg | sudo tee /usr/share/keyrings/squeezefs.gpg &gt;/dev/null
curl -fsSL $url/squeezefs.sources | sudo tee /etc/apt/sources.list.d/squeezefs.sources &gt;/dev/null
sudo apt update
sudo apt install squeezefs</pre>
<p>Fingerprint of the signing key: <code>$key</code></p>
<p><a href="${url%/apt}/">About squeezefs</a></p>
EOF
echo "squeezefs $version for ${archs[*]}, signed with $key"
