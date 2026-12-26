# Multi-stage production Dockerfile for texspace (zero-SQLite TXG v4 mmap HTTP/MCP geocoding server)
#
# Quick deploy (auto-pulls regional or planet TXG v4 shards from Cloudflare R2 on first boot):
#   docker run -p 4000:4000 -v texspace_data:/data -e TEXSPACE_PULL_PRESET=us_ca ghcr.io/nside/texspace:latest
#   docker run -p 4000:4000 -v texspace_data:/data -e TEXSPACE_PULL_PRESET=planet ghcr.io/nside/texspace:latest

FROM rust:1-slim AS builder
WORKDIR /src
COPY Cargo.toml README.md ./
COPY crates ./crates
RUN cargo build --release --bin texspace

FROM debian:bookworm-slim
LABEL org.opencontainers.image.source="https://github.com/nside/texspace"
LABEL org.opencontainers.image.description="Sub-25ms offline spatial geocoding, address verification, GeoIP, and IANA timezone server (TXG v4)"
LABEL org.opencontainers.image.licenses="MIT"

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl zstd \
    && rm -rf /var/lib/apt/lists/*

COPY --from=builder /src/target/release/texspace /usr/local/bin/texspace

ENV TEXSPACE_DB=/data/texspace
ENV TEXSPACE_HOST=0.0.0.0
ENV TEXSPACE_PORT=4000
ENV TEXSPACE_PULL_PRESET=us_ca
ENV TEXSPACE_PULL_FORMAT=txg
ENV TEXSPACE_WITH_BUILDINGS=0
ENV TEXSPACE_WITH_PARCELS=0
ENV TEXSPACE_WITH_GEOIP=1
ENV TEXSPACE_WITH_TZ=1
ENV TEXSPACE_WITH_ALL=0
ENV TEXSPACE_IP_FOCUS=true
ENV TEXSPACE_MAX_BATCH_SIZE=10000
ENV TEXSPACE_MAX_CONCURRENT_BATCHES=4
ENV TEXSPACE_CACHE_SECONDS=300

EXPOSE 4000
VOLUME ["/data"]

ENTRYPOINT ["/bin/sh", "-c", "LISTEN_PORT=\"${PORT:-$TEXSPACE_PORT}\"; HAS_DB=0; [ -f \"$TEXSPACE_DB/router.txg\" ] && HAS_DB=1; [ -f \"$TEXSPACE_DB/router.db\" ] && HAS_DB=1; ls \"$TEXSPACE_DB/shards/\"*.txg >/dev/null 2>&1 && HAS_DB=1; if [ \"$HAS_DB\" = '0' ]; then EXTRA=''; if [ \"$TEXSPACE_PULL_FORMAT\" = 'sqlite' ]; then EXTRA='--sqlite'; [ \"$TEXSPACE_WITH_ALL\" = '1' ] && EXTRA=\"$EXTRA --with-all\"; if [ \"$TEXSPACE_WITH_ALL\" != '1' ]; then [ \"$TEXSPACE_WITH_BUILDINGS\" = '1' ] && EXTRA=\"$EXTRA --with-buildings\"; [ \"$TEXSPACE_WITH_PARCELS\" = '1' ] && EXTRA=\"$EXTRA --with-parcels\"; [ \"$TEXSPACE_WITH_GEOIP\" = '1' ] && EXTRA=\"$EXTRA --with-geoip\"; [ \"$TEXSPACE_WITH_TZ\" = '1' ] && EXTRA=\"$EXTRA --with-tz\"; fi; else [ \"$TEXSPACE_WITH_ALL\" = '1' ] && EXTRA='--with-geoip'; [ \"$TEXSPACE_WITH_GEOIP\" = '1' ] && EXTRA='--with-geoip'; fi; texspace pull \"$TEXSPACE_PULL_PRESET\" $EXTRA --jobs 6 --out \"$TEXSPACE_DB\"; fi && exec texspace serve --db \"$TEXSPACE_DB\" --host \"$TEXSPACE_HOST\" --port \"$LISTEN_PORT\""]
