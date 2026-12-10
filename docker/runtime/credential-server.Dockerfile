# syntax=docker/dockerfile:1
#
# scarab-credential-server for the kind dev stack: the runtime base plus a
# host-built scarab-credential-server binary. Step Pods are created by the
# server, so this sidecar cannot come from a hostPath mount like the server
# does; it stays an image, built in seconds from the binary deploy/kind/up.sh
# builds next to the server.
#
# Same user and entrypoint as docker/credential-server/Dockerfile: uid 65532.
#
# Build context: the directory holding the binary. Usage:
#   docker build --build-arg BASE=scarab-runtime:dev \
#     -f docker/runtime/credential-server.Dockerfile <dir with scarab-credential-server>

ARG BASE=scarab-runtime:dev
FROM ${BASE}

USER root
COPY --chmod=0755 scarab-credential-server /usr/local/bin/scarab-credential-server

USER 65532
ENTRYPOINT ["/usr/local/bin/scarab-credential-server"]
