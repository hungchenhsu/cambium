# syntax=docker/dockerfile:1
FROM rust:1.98.1-bookworm@sha256:93ce27a88655056a51dbdd8f5f2d7ddc071c7b0070fb288a37b5a285fc83971e AS enroute-build
RUN apt-get update && apt-get install -y --no-install-recommends python3 && rm -rf /var/lib/apt/lists/*
WORKDIR /build
COPY scripts/prepare_enroute.py scripts/third_party_notices.py scripts/
COPY vendor/enroute vendor/enroute
RUN python3 scripts/prepare_enroute.py
WORKDIR /build/target/enroute
RUN --mount=type=cache,id=enroute-registry,target=/usr/local/cargo/registry \
    --mount=type=cache,id=enroute-git,target=/usr/local/cargo/git \
    --mount=type=cache,id=enroute-target,target=/build/target/enroute/target \
    cargo build --locked --release --bin enroute && cp target/release/enroute /enroute \
    && python3 /build/scripts/third_party_notices.py --name enroute --package enroute --output /notices

FROM rust:1.99.1-bookworm@sha256:48b7f435b8fc6378ce43b44f15e3a47fd8919b2825f835c39bd4bd3da50af5b8 AS ellinden-build
# The notices below need python3, which this image has only as a dependency.
RUN command -v python3
WORKDIR /build
COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY scripts/third_party_notices.py scripts/
COPY crates crates
COPY vendor/enroute vendor/enroute
RUN --mount=type=cache,id=ellinden-registry,target=/usr/local/cargo/registry \
    --mount=type=cache,id=ellinden-git,target=/usr/local/cargo/git \
    --mount=type=cache,id=ellinden-target,target=/build/target \
    cargo build --locked --release -p ellinden-server --bin ellinden && cp target/release/ellinden /ellinden \
    && python3 scripts/third_party_notices.py --name ellinden --package ellinden-server --output /notices

FROM debian:bookworm-slim@sha256:7ff6ba31527b9e336162fa061746c366c4b2032f4d2cff2078bea43f78efe3f8 AS runtime
# The release build passes the version; other builds are not a release.
ARG VERSION=unreleased
# The base image is pinned, so fixes released since it was built come from here.
# Its layer still holds the packages that they replace, so both are listed.
RUN mkdir -p /usr/share/licenses \
    && dpkg-query -W -f '${binary:Package}\t${Version}\t${source:Package}\t${source:Version}\n' > /usr/share/licenses/debian-base-packages.tsv \
    && apt-get update \
    && apt-get upgrade -y \
    && apt-get install -y --no-install-recommends ca-certificates python3 \
    && rm -rf /var/lib/apt/lists/* \
    && for package in $(dpkg-query -W -f '${Package} '); do \
        test -s "/usr/share/doc/$package/copyright" || { echo "$package has no copyright file"; exit 1; }; \
    done \
    && dpkg-query -W -f '${binary:Package}\t${Version}\t${source:Package}\t${source:Version}\n' > /usr/share/licenses/debian-packages.tsv \
    && printf '%s\n' \
        "debian-packages.tsv lists this image's Debian packages, their versions and their source packages." \
        "debian-base-packages.tsv lists those of its base layer, before Debian's updates." \
        "Their licenses are in /usr/share/doc/<package>/copyright. Their source is the asset" \
        "ellinden-$VERSION-debian-sources.tar of the release" \
        "https://github.com/hungchenhsu/ellinden/releases/tag/v$VERSION" \
        > /usr/share/licenses/debian-sources.txt \
    && groupadd --gid 10001 ellinden && useradd --uid 10001 --gid 10001 --no-create-home ellinden \
    && mkdir -p /var/lib/ellinden /var/lib/enroute /run/ellinden-hook \
    && chown 10001:10001 /var/lib/ellinden /var/lib/enroute /run/ellinden-hook
USER 10001:10001

# Not part of an image: the release attaches these files (ADR-0031).
FROM runtime AS debian-sources-download
USER root
COPY scripts/debian_sources.sh /tmp/debian_sources.sh
RUN sh /tmp/debian_sources.sh /sources

FROM scratch AS debian-sources
COPY --from=debian-sources-download /sources /

FROM runtime AS enroute
COPY vendor/enroute/LICENSE vendor/enroute/NOTICE vendor/enroute/README.md vendor/enroute/manifest.toml vendor/enroute/durable-seal.patch /usr/share/licenses/enroute/
COPY --from=enroute-build /notices /usr/share/licenses/third-party/
COPY --from=enroute-build /enroute /usr/local/bin/enroute
COPY deploy/enroute.toml /etc/enroute.toml
COPY deploy/enroute-entrypoint.py /usr/local/bin/enroute-entrypoint.py
ENTRYPOINT ["python3", "/usr/local/bin/enroute-entrypoint.py"]

FROM runtime AS ellinden
COPY LICENSE-APACHE /usr/share/licenses/ellinden/
COPY vendor/enroute/LICENSE vendor/enroute/NOTICE vendor/enroute/README.md vendor/enroute/manifest.toml vendor/enroute/durable-seal.patch /usr/share/licenses/enroute/
COPY --from=ellinden-build /notices /usr/share/licenses/third-party/
COPY --from=ellinden-build /ellinden /usr/local/bin/ellinden
COPY deploy/ellinden.toml /etc/ellinden.toml
COPY deploy/initialize.py /usr/local/bin/initialize.py
ENTRYPOINT ["ellinden", "--data-dir", "/var/lib/ellinden/state"]
CMD ["serve"]
