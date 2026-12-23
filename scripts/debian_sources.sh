#!/bin/sh
# Download the source packages of every Debian package in the images, at the
# installed versions and at those of the base layer (ADR-0031). The Dockerfile's debian-sources stage runs it
# as root on top of the images' shared stage: debian_sources.sh OUTPUT_DIR
set -eu
output=$1
lists=/usr/share/licenses
installed=/etc/apt/sources.list.d/debian.sources

# The main archive drops a version when an update replaces it. The base image
# names the snapshot it was built from, which still has its versions.
for archive in debian debian-security; do
    snapshot=$(sed -n "s|^# *\(http://snapshot.debian.org/archive/$archive/[0-9TZ]*\).*|\1|p" "$installed")
    [ -n "$snapshot" ] || { echo "No snapshot of $archive in $installed" >&2; exit 1; }
    case $archive in
        debian) suites="bookworm bookworm-updates" ;;
        *) suites="bookworm-security" ;;
    esac
    for uri in "http://deb.debian.org/$archive" "$snapshot"; do
        # apt checks the archive's signature on both; only the expiry date of
        # the old snapshot is ignored.
        printf '%s\n' "Types: deb-src" "URIs: $uri" "Suites: $suites" "Components: main" \
            "Signed-By: /usr/share/keyrings/debian-archive-keyring.gpg"
        [ "$uri" != "$snapshot" ] || echo "Check-Valid-Until: no"
        echo
    done
done > /etc/apt/sources.list.d/sources-of-images.sources

apt-get -o Acquire::Retries=5 update
mkdir -p "$output"
cd "$output"
sources=$(cat "$lists/debian-packages.tsv" "$lists/debian-base-packages.tsv" | cut -f 3,4 | sort -u | tr '\t' '=')
[ -n "$sources" ]
# shellcheck disable=SC2086 # one argument for each package
apt-get -o Acquire::Retries=5 -o APT::Sandbox::User=root source --download-only --only-source $sources
for source in $sources; do
    version=${source#*=}
    # File names leave out the epoch.
    [ -s "${source%%=*}_${version#*:}.dsc" ] || { echo "No source for $source" >&2; exit 1; }
done
for list in debian-packages debian-base-packages; do
    cp "$lists/$list.tsv" "$list-$(dpkg --print-architecture).tsv"
done
