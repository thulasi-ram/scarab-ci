# syntax=docker/dockerfile:1
#
# scarab-credential-server: the sidecar a Step Pod runs when the Step reads a
# cloud identity's credential document through it (ADR-0090). It serves files
# on 127.0.0.1 to a caller presenting a token; the executor names the files,
# the port and the token file on its command line. The Pod's startup probe
# execs `scarab-credential-server probe`.
#
# The build context is the REPO ROOT: the server is the bin target of
# `crates/scarab-credential-server`, which depends on no other Scarab crate,
# so the build compiles tokio, hyper and their dependencies and nothing else.

# --- builder ---------------------------------------------------------------
FROM rust:1-bookworm AS chef

WORKDIR /src

# Pin the toolchain before the sources so it caches independently.
COPY rust-toolchain.toml ./
RUN rustc --version
RUN cargo install cargo-chef --locked --version 0.1.78

# Dependency caching (cargo-chef), as in docker/wsfetch/Dockerfile: `cook`
# builds the dependency graph into a layer the GHA cache keeps.
FROM chef AS planner
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
RUN cargo chef prepare --recipe-path recipe.json

FROM chef AS builder
COPY --from=planner /src/recipe.json recipe.json
RUN cargo chef cook --release --locked -p scarab-credential-server \
        --bin scarab-credential-server --recipe-path recipe.json

COPY Cargo.toml Cargo.lock ./
COPY crates ./crates

RUN cargo build --release --locked -p scarab-credential-server \
        --bin scarab-credential-server \
    && cp target/release/scarab-credential-server /usr/local/bin/scarab-credential-server

# --- runtime ---------------------------------------------------------------
# Debian slim, as docker/server and docker/wsfetch, so the binary sees the
# same glibc as the one `just stack up` builds on the host
# (docker/runtime/credential-server.Dockerfile). No CA roots: the server
# makes no outbound connection.
FROM debian:bookworm-slim AS runtime

RUN useradd --system --uid 65532 --user-group \
        --home-dir /home/scarab --create-home --shell /usr/sbin/nologin scarab

COPY --from=builder /usr/local/bin/scarab-credential-server /usr/local/bin/scarab-credential-server

# Non-root, as the PodSpec also pins (uid 65532, read-only root, no
# capabilities).
USER 65532
ENTRYPOINT ["/usr/local/bin/scarab-credential-server"]
