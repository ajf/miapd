#!/usr/bin/env bash
# Build the miapd SWIX in the current environment: an AlmaLinux 9 container
# (glibc 2.34, matching EOS) with Rust, gcc-c++, rpm-build and zip, and
# EOS_SDK_DIR pointing at an SDK directory (see build-eossdk-stubs.sh).
# Run it from the repo root. `just package-swix` runs it inside the local
# miapd-build container; CI runs it in its own.
#
# The RPM release carries the EosSdk series the binary links against
# (miapd-0.1.0-1.sdk2.23), so packages for different SDK series can coexist.
#
# The SWIX format, learned from the on-switch /usr/bin/swix tool, is a stored
# (uncompressed) zip whose first member is manifest.txt --
#   format: 1
#   primaryRpm: <rpm>
#   <rpm>-sha1: <sha1>
# -- followed by the RPM itself.
set -euo pipefail

: "${EOS_SDK_DIR:?EOS_SDK_DIR must point at the EOS SDK directory}"
lib=$(readlink -f "$EOS_SDK_DIR/lib/libeos.so")
soname=$(readelf -d "$lib" | sed -n 's/.*Library soname: \[\(.*\)\]/\1/p')
series=${soname#libeos.so.}
case "$series" in
    *.*) ;;
    *) echo "build-swix: $lib has SONAME $soname; expected libeos.so.<major>.<minor>" >&2; exit 1 ;;
esac

version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
release="1.sdk$series"
rpm_name="miapd-${version}-${release}.x86_64.rpm"
swix_name="miapd-${version}-${release}.x86_64.swix"
target=${CARGO_TARGET_DIR:-target}

cargo build -p miapd --features sdk --release

top=$(mktemp -d)
trap 'rm -rf "$top"' EXIT
mkdir -p "$top"/{SPECS,SOURCES,BUILD,RPMS,SRPMS}
cp "$target/release/miapd" "$top/SOURCES/miapd"
cat > "$top/SPECS/miapd.spec" <<SPEC
Name: miapd
Version: ${version}
Release: ${release}
Summary: DHCPv6 Prefix Delegation (IA_PD) client daemon for Arista EOS
License: GPLv3+
Group: Applications/System
BuildArch: x86_64
AutoReqProv: no
%global debug_package %{nil}
%global _build_id_links none

%description
miapd requests a delegated IPv6 prefix on an upstream interface via
DHCPv6 IA_PD, carves per-interface /64s out of it, installs them as
interface addresses with matching RA prefixes, and keeps them renewed.
Built against EosSdk ${series}; install it on switches running that SDK
series ('show version detail | include EosSdk').

%install
mkdir -p %{buildroot}/usr/bin
install -m 0755 %{_sourcedir}/miapd %{buildroot}/usr/bin/miapd

%files
/usr/bin/miapd
SPEC
rpmbuild --quiet --define "_topdir $top" -bb "$top/SPECS/miapd.spec"

mkdir -p target/swix
cp "$top/RPMS/x86_64/$rpm_name" "$top/"
(
    cd "$top"
    sha1=$(sha1sum "$rpm_name" | cut -d' ' -f1)
    printf 'format: 1\nprimaryRpm: %s\n%s-sha1: %s\n' "$rpm_name" "$rpm_name" "$sha1" > manifest.txt
    rm -f "$swix_name"
    zip -0 -j -q "$swix_name" manifest.txt "$rpm_name"
)
mv "$top/$swix_name" target/swix/
echo "packaged: target/swix/$swix_name"
