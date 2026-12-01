# Multi-stage production Dockerfile for texspace (interactive web demo + Pelias/Verify/GeoIP/Timezone HTTP API)
#
# Quick deploy (auto-pulls regional or planet shards from Cloudflare R2 on first boot):
#   docker run -p 4000:4000 -v texspace_data:/data -e TEXSPACE_PULL_PRESET=us_ca ghcr.io/nside/texspace:latest
#   docker run -p 4000:4000 -v texspace_data:/data -e TEXSPACE_PULL_PRESET=planet -e TEXSPACE_WITH_ALL=1 ghcr.io/nside/texspace:latest

FROM rust:1-slim AS builder
WORKDIR /src
COPY Cargo.toml README.md ./
COPY crates ./crates
RUN cargo build --release --bin texspace

FROM debian:bookworm-slim
LABEL org.opencontainers.image.source="https://github.com/nside/texspace"
LABEL org.opencontainers.image.description="Sub-25ms offline spatial geocoding, address verification, GeoIP, and IANA timezone server"
LABEL org.opencontainers.image.licenses="MIT"

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl zstd \
    && rm -rf /var/lib/apt/lists/*

COPY --from=builder /src/target/release/texspace /usr/local/bin/texspace

ENV TEXSPACE_DB=/data/texspace
ENV TEXSPACE_HOST=0.0.0.0
ENV TEXSPACE_PORT=4000
ENV TEXSPACE_PULL_PRESET=us_ca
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

ENTRYPOINT ["/bin/sh", "-c", "LISTEN_PORT=\"${PORT:-$TEXSPACE_PORT}\"; if [ ! -f \"$TEXSPACE_DB/router.db\" ]; then EXTRA=''; [ \"$TEXSPACE_WITH_ALL\" = '1' ] && EXTRA='--with-all'; if [ \"$TEXSPACE_WITH_ALL\" != '1' ]; then [ \"$TEXSPACE_WITH_BUILDINGS\" = '1' ] && EXTRA=\"$EXTRA --with-buildings\"; [ \"$TEXSPACE_WITH_PARCELS\" = '1' ] && EXTRA=\"$EXTRA --with-parcels\"; [ \"$TEXSPACE_WITH_GEOIP\" = '1' ] && EXTRA=\"$EXTRA --with-geoip\"; [ \"$TEXSPACE_WITH_TZ\" = '1' ] && EXTRA=\"$EXTRA --with-tz\"; fi; texspace pull \"$TEXSPACE_PULL_PRESET\" $EXTRA --jobs 6 --out \"$TEXSPACE_DB\"; fi && exec texspace serve --db \"$TEXSPACE_DB\" --host \"$TEXSPACE_HOST\" --port \"$LISTEN_PORT\""]
