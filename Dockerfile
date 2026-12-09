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

# ---- runtime ----------------------------------------------------------------
# glibc + libgcc only; no shell, no package manager. Runs as uid 65532.
FROM gcr.io/distroless/cc-debian12:nonroot
COPY --from=build /plonk /usr/local/bin/plonk

# Mount a single repository (bare or with a work tree) or a directory of
# repositories here, read-only is fine: -v /srv/git:/data:ro
VOLUME /data
EXPOSE 8080

# Extra flags are appended, e.g. `docker run IMAGE --clone-url 'https://example.com/{name}.git'`.
ENTRYPOINT ["/usr/local/bin/plonk", "--listen", "0.0.0.0:8080", "/data"]
