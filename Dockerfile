# The gate's image: a static binary on nothing (no shell, no package manager). Built natively for each architecture.
# pinned: a release builds from a known base (updated by pull request)
FROM rust:1.100.1-alpine@sha256:5c7584b1eeb97b488e5124358520a0d1b00925a0a54c53b00d1175b1947430ef AS build
RUN apk add --no-cache musl-dev ca-certificates
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN cargo build --release --locked && cp target/release/stilebase-gate /stilebase-gate

# the binary alone, for the release's downloads (`--target binary --output type=local`)
FROM scratch AS binary
COPY --from=build /stilebase-gate /stilebase-gate

FROM scratch
LABEL org.opencontainers.image.source="https://github.com/stilebase/gate" \
      org.opencontainers.image.description="Stilebase's gate as a reverse proxy in front of a site" \
      org.opencontainers.image.licenses="MIT"
COPY --from=build /stilebase-gate /stilebase-gate
# the root certificates AWS's SDK trusts (STILEBASE_KEY_SECRET_ARN); calls to Stilebase carry their own (webpki-roots)
COPY --from=build /etc/ssl/certs/ca-certificates.crt /etc/ssl/certs/ca-certificates.crt
USER 65534:65534
# the site's port, and the health checks' (never the site's)
EXPOSE 8080 8081
# exec form: the image has no shell or curl; liveness only, so load or Stilebase being down never marks it unhealthy
HEALTHCHECK --interval=10s --timeout=5s --start-period=10s --retries=3 CMD ["/stilebase-gate", "health", "--live"]
ENTRYPOINT ["/stilebase-gate"]
