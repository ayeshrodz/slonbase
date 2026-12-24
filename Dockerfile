# syntax=docker/dockerfile:1

# Static (musl) build, so the final image needs nothing but the binary.
FROM rust:1.100-alpine AS build
RUN apk add --no-cache musl-dev linux-headers python3
WORKDIR /src
COPY . .
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked \
    && python3 scripts/third-party.py \
    && cp target/release/slonbase /slonbase \
    && mkdir /data

FROM scratch
COPY --from=build /slonbase /slonbase
COPY --from=build /src/LICENSE /src/NOTICE /src/THIRD-PARTY-LICENSES.md /licenses/
COPY --from=build --chown=65532:65532 /data /data
USER 65532:65532
ENV SLONBASE_BIND=0.0.0.0:8090 \
    SLONBASE_CONFIG=/data/slonbase.toml \
    SLONBASE_STORAGE_PATH=/data/storage \
    SLONBASE_BACKUPS_PATH=/data/backups \
    SLONBASE_HOOKS_DIR=/data/hooks \
    SLONBASE_MIGRATIONS_DIR=/data/migrations \
    SLONBASE_PROJECTS_PATH=/data/projects
VOLUME /data
EXPOSE 8090
HEALTHCHECK --interval=10s --timeout=6s --start-period=5s CMD ["/slonbase", "health"]
ENTRYPOINT ["/slonbase"]
CMD ["serve"]
