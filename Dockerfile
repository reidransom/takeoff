# syntax=docker/dockerfile:1

FROM rust:1.90.0-bookworm@sha256:3914072ca0c3b8aad871db9169a651ccfce30cf58303e5d6f2db16d1d8a7e58f AS build
ARG TARGETARCH
RUN apt-get update \
    && apt-get install -y --no-install-recommends build-essential binutils ca-certificates musl-tools \
    && rm -rf /var/lib/apt/lists/* \
    && rustup component add clippy \
    && host="$(rustc -vV | sed -n 's/^host: //p')" \
    && printf '%s\n' "${host%-gnu}-musl" > /build-target \
    && rustup target add "$(cat /build-target)"
ENV CC_x86_64_unknown_linux_musl=musl-gcc \
    CC_aarch64_unknown_linux_musl=musl-gcc
WORKDIR /build
COPY Cargo.toml Cargo.lock ./
COPY crates/ ./crates/

# This target is independent of the release build. Cache mounts stay outside
# the source context and are locked so concurrent target builds can share them.
FROM build AS test
COPY install.sh ./install.sh
RUN --mount=type=cache,id=takeoff-registry,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,id=takeoff-git,target=/usr/local/cargo/git,sharing=locked \
    --mount=type=cache,id=takeoff-musl-target-${TARGETARCH},target=/build/target,sharing=locked \
    target="$(cat /build-target)" \
    && cargo test --locked --workspace --target "$target" \
    && cargo clippy --locked --workspace --all-targets --target "$target" -- -D warnings \
    && cargo build --locked -p xtask --target "$target" \
    && mkdir -p /out \
    && cp "target/$target/debug/xtask" /out/xtask

FROM build AS daemon-binary
RUN --mount=type=cache,id=takeoff-registry,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,id=takeoff-git,target=/usr/local/cargo/git,sharing=locked \
    --mount=type=cache,id=takeoff-musl-target-${TARGETARCH},target=/build/target,sharing=locked \
    target="$(cat /build-target)" \
    && cargo build --locked --release --target "$target" --bin takeoffd \
    && mkdir -p /out \
    && cp "target/$target/release/takeoffd" /out/takeoffd \
    && strip --strip-unneeded /out/takeoffd \
    && readelf --program-headers --dynamic /out/takeoffd > /out/elf.txt \
    && ! grep -E 'INTERP|NEEDED' /out/elf.txt

FROM build AS client-binary
RUN --mount=type=cache,id=takeoff-registry,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,id=takeoff-git,target=/usr/local/cargo/git,sharing=locked \
    --mount=type=cache,id=takeoff-musl-target-${TARGETARCH},target=/build/target,sharing=locked \
    target="$(cat /build-target)" \
    && cargo build --locked --release --target "$target" --bin takeoff \
    && mkdir -p /out \
    && cp "target/$target/release/takeoff" /out/takeoff \
    && strip --strip-unneeded /out/takeoff \
    && readelf --program-headers --dynamic /out/takeoff > /out/elf.txt \
    && ! grep -E 'INTERP|NEEDED' /out/elf.txt

FROM scratch AS release-artifacts
COPY --from=client-binary /out/takeoff /takeoff
COPY --from=daemon-binary /out/takeoffd /takeoffd

FROM daemon-binary AS daemon-layout
RUN mkdir -p /runtime/daemon/sites /runtime/daemon/transfer /runtime/daemon/run/takeoff \
    && chown 1000:1000 /runtime/daemon/sites /runtime/daemon/transfer /runtime/daemon/run/takeoff \
    && chmod 0750 /runtime/daemon/sites \
    && chmod 0700 /runtime/daemon/transfer \
    && chmod 0700 /runtime/daemon/run/takeoff

FROM scratch AS takeoffd
COPY --from=daemon-binary /out/takeoffd /takeoffd
COPY --from=daemon-layout /runtime/daemon/ /
USER 1000:1000
STOPSIGNAL SIGINT
ENTRYPOINT ["/takeoffd"]
CMD ["--socket", "/run/takeoff/transfer.sock", "--root", "/transfer", "--sites-root", "/sites"]
