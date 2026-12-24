# syntax=docker/dockerfile:1
FROM rust:1-alpine AS build
RUN apk add --no-cache musl-dev g++ make
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src src
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked && cp target/release/camera-recorder /camera-recorder

# Static binary with bundled CA roots: nothing else is needed at runtime.
FROM scratch
COPY --from=build /camera-recorder /camera-recorder
USER 65534:65534
ENTRYPOINT ["/camera-recorder"]
