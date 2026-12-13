# syntax=docker/dockerfile:1.7
# Production image for sdbd: static-ish release binary on distroless, non-root.
FROM rust:1.100.1-slim-bookworm AS build
WORKDIR /src
COPY . .
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --locked --release -p sdb-server && cp target/release/sdbd /sdbd

FROM gcr.io/distroless/cc-debian12:nonroot
COPY --from=build /sdbd /usr/local/bin/sdbd
ENV SDB_LISTEN=0.0.0.0:8080 SDB_LOG_FORMAT=json
EXPOSE 8080
ENTRYPOINT ["/usr/local/bin/sdbd"]
