#!/usr/bin/env bash
# Build Arista's public EosSdk stubs into an EOS_SDK_DIR layout:
#
#   <out>/include/eos/*.h
#   <out>/lib/libeos.so*
#
# The stubs exist only to link against. On the switch the binary loads the
# real libeos, so the stub library must carry the same SONAME as the switch's
# (libeos.so.<major>.<minor>). Upstream's libtool flags produce libeos.so.2,
# which would let a binary load against any 2.x series; pinning the minor
# makes a mismatched switch refuse it at load time instead.
#
# Usage: build-eossdk-stubs.sh <version> <out>    e.g. 2.23.9 /opt/eossdk
# Needs: git, gcc-c++, make, autoconf, automake, libtool, patch.
set -euo pipefail

version=${1:?usage: build-eossdk-stubs.sh <version> <out>}
out=$(realpath -m "${2:?usage: build-eossdk-stubs.sh <version> <out>}")
series=${version%.*}
soname="libeos.so.$series"

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

git -c advice.detachedHead=false clone -q --depth 1 --branch "v$version" https://github.com/aristanetworks/EosSdk "$work/src"
cd "$work/src"
./bootstrap >/dev/null 2>&1
./configure --quiet --disable-python --prefix="$out"
make --quiet -j"$(nproc)" LDFLAGS="-Wl,-soname,$soname" >/dev/null
make --quiet install >/dev/null
if [ ! -d "$out/include/eos" ]; then
    mkdir -p "$out/include"
    cp -r eos "$out/include/"
fi
ln -sf "libeos.so.$version" "$out/lib/$soname"

actual=$(readelf -d "$out/lib/libeos.so.$version" | sed -n 's/.*Library soname: \[\(.*\)\]/\1/p')
if [ "$actual" != "$soname" ]; then
    echo "build-eossdk-stubs: expected SONAME $soname, got $actual" >&2
    exit 1
fi
echo "EosSdk $version stubs in $out (SONAME $soname)"
