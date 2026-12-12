# The gate's image: a static binary on nothing (no shell, no package manager). Built natively for each architecture.
FROM rust:1-alpine AS build
RUN apk add --no-cache musl-dev
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN cargo build --release --locked && cp target/release/stilebase-gate /stilebase-gate

FROM scratch
COPY --from=build /stilebase-gate /stilebase-gate
USER 65534:65534
ENTRYPOINT ["/stilebase-gate"]
