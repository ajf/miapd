#!/usr/bin/env bash
# Package miapd as an EOS SWIX extension (RPM inside a SWIX zip).
#
# The release binary must be built against the real EOS SDK inside the
# build container (see crates/miapd-eos-sys/README.md for the container
# setup: AlmaLinux 9.3 matching the switch's glibc 2.34, with the SDK
# headers and the switch's libeos mounted at $EOS_SDK_DIR). This script
# runs the build, the rpmbuild, and the SWIX wrapping all inside that
# container, then leaves the result in target/swix/.
#
# The SWIX format was learned from the on-switch /usr/bin/swix tool: a
# stored (uncompressed) zip whose first member is manifest.txt --
#   format: 1
#   primaryRpm: <rpm>
#   <rpm>-sha1: <sha1>
# -- followed by the RPM itself.
set -euo pipefail

container="${MIAPD_BUILD_CONTAINER:-miapd-build}"
repo_in_container="${MIAPD_REPO_IN_CONTAINER:-/workspace/miapd}"
sdk_dir_in_container="${MIAPD_SDK_DIR_IN_CONTAINER:-/workspace/eos_sdk_dir}"

version="$(sed -n 's/^version = "\(.*\)"/\1/p' "$(dirname "$0")/../Cargo.toml" | head -1)"
release=1
rpm_name="miapd-${version}-${release}.x86_64.rpm"
swix_name="miapd-${version}-${release}.x86_64.swix"

if ! podman exec "$container" true 2>/dev/null; then
    echo "package-swix.sh: build container '$container' is not running" >&2
    echo "  (see crates/miapd-eos-sys/README.md for the container setup)" >&2
    exit 1
fi

podman exec -e EOS_SDK_DIR="$sdk_dir_in_container" -w "$repo_in_container" "$container" \
    sh -c '. "$HOME/.cargo/env" && cargo build -p miapd --features sdk --release'

podman exec -w "$repo_in_container" "$container" bash -euo pipefail -c "
    command -v rpmbuild zip >/dev/null || dnf install -y -q rpm-build zip
    top=\$(mktemp -d)
    trap 'rm -rf \"\$top\"' EXIT
    mkdir -p \"\$top\"/{SPECS,SOURCES,BUILD,RPMS,SRPMS}
    cp target/release/miapd \"\$top/SOURCES/miapd\"
    cat > \"\$top/SPECS/miapd.spec\" <<'SPEC'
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
Configure with 'daemon miapd' (see the project README for the snippet).

%install
mkdir -p %{buildroot}/usr/bin
install -m 0755 %{_sourcedir}/miapd %{buildroot}/usr/bin/miapd

%files
/usr/bin/miapd
SPEC
    rpmbuild --define \"_topdir \$top\" -bb \"\$top/SPECS/miapd.spec\"
    mkdir -p target/swix
    cd target/swix
    cp \"\$top/RPMS/x86_64/${rpm_name}\" .
    sha1=\$(sha1sum ${rpm_name} | cut -d' ' -f1)
    printf 'format: 1\nprimaryRpm: %s\n%s-sha1: %s\n' ${rpm_name} ${rpm_name} \"\$sha1\" > manifest.txt
    rm -f ${swix_name}
    zip -0 -j -q ${swix_name} manifest.txt ${rpm_name}
    rm -f manifest.txt
"

echo "packaged: target/swix/${swix_name}"
