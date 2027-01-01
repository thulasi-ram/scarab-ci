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
FROM rust:1-bookworm@sha256:348bbd81d9ca743b08e1093f830fb4c0460cedbf34e99689bb8f68872a33efd8 AS chef

WORKDIR /src

# Pin the toolchain before the sources so it caches independently.
COPY rust-toolchain.toml ./
RUN rustc --version
RUN cargo install cargo-chef --locked --version 0.1.78

# cargo-auditable writes the list of crates into the binary. Without it an SBOM
# or a CVE scan of this image sees the Debian packages and no crate.
ADD --checksum=sha256:fb53604bb3adb21bf08e2ba8277a9b6aa33e3d67345adf53f9889a71b3978cf2 \
    https://static.crates.io/crates/cargo-auditable/cargo-auditable-0.7.8.crate /tmp/cargo-auditable.crate
RUN tar -xzf /tmp/cargo-auditable.crate -C /tmp \
    && cargo install --locked --path /tmp/cargo-auditable-0.7.8 \
    && rm -rf /tmp/cargo-auditable*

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

RUN cargo auditable build --release --locked -p scarab-credential-server \
        --bin scarab-credential-server \
    && readelf --sections --wide target/release/scarab-credential-server | grep -q '\.dep-v0' \
    && cp target/release/scarab-credential-server /usr/local/bin/scarab-credential-server

# --- runtime ---------------------------------------------------------------
# Debian slim, as docker/server and docker/wsfetch, so the binary sees the
# same glibc as the one `just stack up` builds on the host
# (docker/runtime/credential-server.Dockerfile). No CA roots: the server
# makes no outbound connection.
FROM debian:bookworm-slim@sha256:8fc23199a66929a35c183c2592c022cd5a99f07fd512fc0e1b9cee4b7329fe2c AS runtime

RUN useradd --system --uid 65532 --user-group \
        --home-dir /home/scarab --create-home --shell /usr/sbin/nologin scarab

COPY --from=builder /usr/local/bin/scarab-credential-server /usr/local/bin/scarab-credential-server

# Non-root, as the PodSpec also pins (uid 65532, read-only root, no
# capabilities).
USER 65532
ENTRYPOINT ["/usr/local/bin/scarab-credential-server"]
