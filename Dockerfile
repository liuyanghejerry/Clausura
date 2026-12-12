# Stage 1: Chef (base image with cargo-chef installed; supports linux/amd64 and linux/arm64)
FROM lukemathwalker/cargo-chef:latest-rust-alpine AS chef

RUN apk add --no-cache musl-dev git build-base

WORKDIR /app

# Stage 2: Planner — compute the dependency recipe from the workspace
FROM chef AS planner

COPY Cargo.toml Cargo.lock ./
COPY crates/ ./crates/

RUN cargo chef prepare --recipe-path recipe.json

# Stage 3: Build — cook dependencies first (cached layer), then build source
FROM chef AS build

COPY --from=planner /app/recipe.json recipe.json

# Build dependencies only; cached unless Cargo.toml/Cargo.lock change
RUN cargo chef cook --release --package clausura-cli --recipe-path recipe.json

# Copy the actual source and build the binary as a static musl binary for the native arch
COPY Cargo.toml Cargo.lock ./
COPY crates/ ./crates/

RUN cargo build --release --package clausura-cli

# Stage 4: Build the upstream fd release for the image's native architecture
FROM chef AS fd
RUN cargo install --locked --version 10.5.2 --root /opt/fd fd-find

# Stage 5: Runtime
FROM alpine:latest

RUN apk add --no-cache ca-certificates git ripgrep jq

LABEL org.opencontainers.image.source="https://github.com/liuyanghejerry/Clausura"

COPY --from=build /app/target/release/clausura /usr/local/bin/clausura
COPY --from=fd /opt/fd/bin/fd /usr/local/bin/fd

WORKDIR /workspace

ENTRYPOINT ["/usr/local/bin/clausura"]
CMD ["--help"]
