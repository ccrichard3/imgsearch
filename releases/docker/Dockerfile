# syntax=docker/dockerfile:1
# Rust edition: ~11 MB binary, no Python, no torch. Model weights are downloaded
# on first use into the /data volume.
FROM rust:1-bookworm AS build
WORKDIR /src
COPY native/Cargo.toml native/Cargo.lock* ./native/
COPY native/src ./native/src
COPY web ./web
RUN cargo build --release --manifest-path native/Cargo.toml

FROM debian:bookworm-slim
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates \
 && rm -rf /var/lib/apt/lists/*
COPY --from=build /src/native/target/release/imgsearch /usr/local/bin/imgsearch

ENV IMGSEARCH_HOME=/data \
    IMGSEARCH_NO_BROWSER=1 \
    IMGSEARCH_BIND=0.0.0.0
VOLUME ["/data"]
EXPOSE 57860
ENTRYPOINT ["imgsearch"]
