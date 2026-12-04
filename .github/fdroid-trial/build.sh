#!/usr/bin/env bash
# SPDX-License-Identifier: MIT OR Apache-2.0
set -euo pipefail

fetch_commit() {
  local url=$1 sha=$2 dest=$3
  git init -q "$dest"
  git -C "$dest" remote add origin "$url"
  git -C "$dest" fetch --depth=1 origin "$sha"
  git -C "$dest" checkout --quiet --detach FETCH_HEAD
  test "$(git -C "$dest" rev-parse HEAD)" = "$sha"
}

fetch_commit https://gitlab.com/fdroid/fdroidserver.git fc2c86473e66a44fc641f403c338a8b2cccfad88 /opt/fdroidserver
cd /build
mkdir -p metadata build
cp /trial/xyz.yzx9.gpm.yml metadata/
app=xyz.yzx9.gpm
url=https://github.com/yzx9/gpm.git
fetch_commit "$url" fe2970aeb04d19f8cd1695560ac3ab201163a6eb "build/$app"
printf 'git %s\n' "$url" > "build/.fdroidvcs-$app"

export PYTHONPATH=/opt/fdroidserver ANDROID_HOME=/opt/android-sdk
/opt/fdroidserver/fdroid build --on-server --no-refresh --verbose --test --stop --scan-binary "$app:20001"
test -s "tmp/${app}_20001.apk"
