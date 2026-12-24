# syntax=docker/dockerfile:1
# Both programs are linked statically against musl, so the images hold nothing
# but them and their data files (ADR-0033). The packages that apk installs are
# used only to build.
FROM rust:1.100.0-alpine3.23@sha256:9577a4edf61be25721f5fa4006ad463b83ea52c0a17c6e6b673c72c794aee738 AS enroute-build
RUN apk add --no-cache bash binutils cmake g++ git linux-headers make musl-dev perl python3
WORKDIR /build
COPY scripts/prepare_enroute.py scripts/root_certificates.py scripts/third_party_notices.py scripts/
COPY vendor/enroute vendor/enroute
RUN python3 scripts/prepare_enroute.py
WORKDIR /build/target/enroute
RUN --mount=type=cache,id=enroute-musl-registry,target=/usr/local/cargo/registry \
    --mount=type=cache,id=enroute-musl-git,target=/usr/local/cargo/git \
    --mount=type=cache,id=enroute-musl-target,target=/build/target/enroute/target \
    cargo build --locked --release --bin enroute && cp target/release/enroute /enroute \
    && readelf --program-headers --dynamic /enroute > /headers && ! grep -E "INTERP|NEEDED" /headers \
    && cargo fetch --locked && python3 /build/scripts/root_certificates.py /roots \
    && python3 /build/scripts/third_party_notices.py --name enroute --package enroute --output /notices

FROM rust:1.99.1-alpine3.23@sha256:51e1b72c7f236093c084f6e3051239f033fba9e4c0c1430cc2ed479d0a3bd14c AS ellinden-build
RUN apk add --no-cache binutils musl-dev python3
WORKDIR /build
COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY scripts/third_party_notices.py scripts/
COPY crates crates
COPY vendor/enroute vendor/enroute
RUN --mount=type=cache,id=ellinden-musl-registry,target=/usr/local/cargo/registry \
    --mount=type=cache,id=ellinden-musl-git,target=/usr/local/cargo/git \
    --mount=type=cache,id=ellinden-musl-target,target=/build/target \
    cargo build --locked --release -p ellinden-server -p ellinden-container --bins \
    && cp target/release/ellinden target/release/ellinden-container / \
    && readelf --program-headers --dynamic /ellinden /ellinden-container > /headers \
    && ! grep -E "INTERP|NEEDED" /headers \
    && python3 scripts/third_party_notices.py --name ellinden \
        --package ellinden-server --package ellinden-container --output /notices/ellinden \
    && python3 scripts/third_party_notices.py --name ellinden-container \
        --package ellinden-container --output /notices/ellinden-container
# The directories that the images need; volumes take their owner from them.
RUN mkdir -p /ellinden-root/tmp /enroute-root/tmp \
    && chmod 1777 /ellinden-root/tmp /enroute-root/tmp \
    && install -d -o 10001 -g 10001 \
        /ellinden-root/var/lib/ellinden /ellinden-root/run/ellinden-hook \
        /enroute-root/var/lib/enroute /enroute-root/run/ellinden-hook

FROM scratch AS runtime
COPY LICENSE-APACHE /usr/share/licenses/ellinden/
COPY deploy/licenses/musl-COPYRIGHT /usr/share/licenses/musl/COPYRIGHT
COPY vendor/enroute/LICENSE vendor/enroute/NOTICE vendor/enroute/README.md vendor/enroute/manifest.toml vendor/enroute/durable-seal.patch /usr/share/licenses/enroute/
COPY --from=ellinden-build /ellinden-container /usr/local/bin/ellinden-container
ENV PATH=/usr/local/bin
USER 10001:10001

FROM runtime AS enroute
COPY --from=ellinden-build /enroute-root /
COPY --from=ellinden-build /notices/ellinden-container /usr/share/licenses/third-party/
COPY --from=enroute-build /notices /usr/share/licenses/third-party/
COPY --from=enroute-build /roots/LICENSE /usr/share/licenses/root-certificates/
COPY --from=enroute-build /roots/ca-certificates.crt /etc/ssl/certs/ca-certificates.crt
COPY --from=enroute-build /enroute /usr/local/bin/enroute
COPY deploy/enroute.toml /etc/enroute.toml
ENTRYPOINT ["ellinden-container", "enroute"]

FROM runtime AS ellinden
COPY --from=ellinden-build /ellinden-root /
COPY --from=ellinden-build /notices/ellinden /usr/share/licenses/third-party/
COPY --from=ellinden-build /ellinden /usr/local/bin/ellinden
COPY deploy/ellinden.toml /etc/ellinden.toml
ENV ELLINDEN_DATA_DIR=/var/lib/ellinden/state
ENTRYPOINT ["ellinden"]
CMD ["serve"]
