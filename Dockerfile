# xreal-bridge: lightweight media bridge + Web Admin UI for XREAL glasses
# Proxies official Torsher and Plex containers without modifying them.
FROM rust:1-slim-trixie AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN cargo build --release && strip target/release/xreal-bridge

FROM debian:trixie-slim
RUN apt-get update -qq && apt-get install -y -qq --no-install-recommends ca-certificates tzdata \
 && rm -rf /var/lib/apt/lists/*
COPY --from=build /src/target/release/xreal-bridge /usr/local/bin/xreal-bridge
ENV PORT=27300 DATA_DIR=/data
VOLUME /data
EXPOSE 27300 8765/tcp 8766/udp
CMD ["xreal-bridge"]
