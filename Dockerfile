FROM rust:1.100-alpine3.23 AS build
RUN apk add --no-cache build-base
WORKDIR /build
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN cargo build --locked --release

FROM netbirdio/netbird:0.83.2 AS netbird
COPY --from=build /build/target/release/jarvis-cloud /usr/local/bin/jarvis-cloud
ENTRYPOINT ["/usr/local/bin/jarvis-cloud", "--netbird-bridge"]

FROM alpine:3.23 AS jarvis
RUN addgroup -S -g 10001 jarvis && adduser -S -D -H -u 10001 -G jarvis jarvis \
    && mkdir -p /data && chown jarvis:jarvis /data
COPY --from=build /build/target/release/jarvis-cloud /usr/local/bin/jarvis-cloud
USER 10001:10001
ENV JARVIS_LISTEN=0.0.0.0:8080 JARVIS_DB=/data/jarvis.sqlite3
EXPOSE 8080
HEALTHCHECK --interval=30s --timeout=3s --start-period=10s CMD wget -q -O /dev/null http://127.0.0.1:8080/healthz || exit 1
ENTRYPOINT ["/usr/local/bin/jarvis-cloud"]
