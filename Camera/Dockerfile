# syntax=docker/dockerfile:1
FROM rust:1-alpine AS build
RUN apk add --no-cache musl-dev g++ make
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src src
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked && cp target/release/camera-recorder /camera-recorder

# Static binary with bundled CA roots, plus the person-detection model.
FROM scratch
# YOLOX-nano (Apache-2.0), 416x416 input: checks alert pictures for a person.
ADD --chmod=644 --checksum=sha256:c789161ed43c8269fcd4e67c67eeeb4e80c622da2eb296a20bc6007bd18a0b7d \
    https://github.com/Megvii-BaseDetection/YOLOX/releases/download/0.1.1rc0/yolox_nano.onnx /yolox_nano.onnx
COPY --from=build /camera-recorder /camera-recorder
USER 65534:65534
ENTRYPOINT ["/camera-recorder"]
