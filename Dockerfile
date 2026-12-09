# syntax=docker/dockerfile:1

# ---- build ------------------------------------------------------------------
FROM rust:1-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
COPY static ./static
# Cache the registry and target dir across builds; copy the binary out of the cache mount.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked \
 && cp target/release/plonk /plonk

# ---- git (for --clone) ------------------------------------------------------
# upload-pack and pack-objects are builtins of the single git binary, so that
# binary and its two libraries are all cloning needs; skip perl, curl & co.
FROM debian:bookworm-slim AS git
RUN apt-get update \
 && apt-get install -y --no-install-recommends git \
 && mkdir /out \
 && cp --parents -L /usr/bin/git /usr/lib/git-core/git \
      $(ldd /usr/bin/git | awk '/=>/ { print $3 }' | grep -E 'libpcre2-8|libz') /out

# ---- runtime ----------------------------------------------------------------
# glibc + libgcc only; no shell, no package manager. Runs as uid 65532.
FROM gcr.io/distroless/cc-debian12:nonroot
COPY --from=git /out/ /
COPY --from=build /plonk /usr/local/bin/plonk

# Mount a single repository (bare or with a work tree) or a directory of
# repositories here, read-only is fine: -v /srv/git:/data:ro
VOLUME /data
EXPOSE 8080

# Extra flags are appended, e.g. `docker run IMAGE --clone`.
ENTRYPOINT ["/usr/local/bin/plonk", "--listen", "0.0.0.0:8080", "/data"]
