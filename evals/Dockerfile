# Runs public projects and Mutie together, away from the host.
# Build from the repository root: docker build -f evals/Dockerfile -t mutie-evals .
FROM oven/bun:1.4.4 AS bun
FROM golang:1.27.2-bookworm AS go
FROM node:24.22.0-bookworm-slim AS node
FROM python:3.14.7-slim-bookworm AS python

FROM rust:1.100.1-bookworm AS mutie
WORKDIR /mutie
COPY . .
RUN cargo install --path . --locked --root /out

FROM rust:1.100.1-bookworm
RUN apt-get update && apt-get install -y --no-install-recommends \
    cmake clang libclang-dev procps protobuf-compiler \
  && rm -rf /var/lib/apt/lists/*
COPY --from=python /usr/local/ /usr/local/
COPY --from=go /usr/local/go /usr/local/go
COPY --from=node /usr/local/ /usr/local/
COPY --from=bun /usr/local/bin/bun /usr/local/bin/bun
COPY --from=ghcr.io/astral-sh/uv:0.13.17 /uv /usr/local/bin/uv
ENV PATH=/usr/local/go/bin:$PATH GOTOOLCHAIN=auto COREPACK_ENABLE_DOWNLOAD_PROMPT=0
RUN rm -f /usr/local/bin/yarn /usr/local/bin/yarnpkg && corepack enable && useradd --create-home eval && mkdir /work && chown eval /work \
  && chmod -R a+w /usr/local/cargo /usr/local/rustup
COPY --from=mutie /out/bin/mutie /usr/local/bin/mutie
USER eval
RUN git config --global advice.detachedHead false
VOLUME /work
ENTRYPOINT ["python3", "/evals/run.py"]
