# Multi-stage production Dockerfile for texspace (interactive web demo + HTTP/Batch API)
#
# Quick deploy (auto-pulls regional or planet shards from Cloudflare R2 on first boot):
#   docker build -t texspace .
#   docker run -p 4000:4000 -v texspace_data:/data -e TEXSPACE_PULL_PRESET=us_ca texspace
#   docker run -p 4000:4000 -v texspace_data:/data -e TEXSPACE_PULL_PRESET=planet -e TEXSPACE_WITH_BUILDINGS=1 texspace

FROM rust:1.85-slim AS builder
WORKDIR /src
COPY Cargo.toml ./
COPY crates ./crates
RUN cargo build --release --bin texspace

FROM debian:bookworm-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl zstd \
    && rm -rf /var/lib/apt/lists/*

COPY --from=builder /src/target/release/texspace /usr/local/bin/texspace

ENV TEXSPACE_DB=/data/texspace
ENV TEXSPACE_HOST=0.0.0.0
ENV TEXSPACE_PORT=4000
ENV TEXSPACE_PULL_PRESET=us_ca
ENV TEXSPACE_WITH_BUILDINGS=0
ENV TEXSPACE_MAX_BATCH_SIZE=10000
ENV TEXSPACE_MAX_CONCURRENT_BATCHES=4
ENV TEXSPACE_CACHE_SECONDS=300

EXPOSE 4000
VOLUME ["/data"]

ENTRYPOINT ["/bin/sh", "-c", "LISTEN_PORT=\"${PORT:-$TEXSPACE_PORT}\"; if [ ! -f \"$TEXSPACE_DB/router.db\" ]; then EXTRA=''; [ \"$TEXSPACE_WITH_BUILDINGS\" = '1' ] && EXTRA='--with-buildings'; texspace pull \"$TEXSPACE_PULL_PRESET\" $EXTRA --jobs 6 --out \"$TEXSPACE_DB\"; fi && exec texspace serve --db \"$TEXSPACE_DB\" --host \"$TEXSPACE_HOST\" --port \"$LISTEN_PORT\""]
