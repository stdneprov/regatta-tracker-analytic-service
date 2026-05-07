FROM rust:bookworm AS builder

WORKDIR /app
COPY Cargo.toml Cargo.lock ./
RUN mkdir -p src && echo "fn main() {}" > src/main.rs && cargo build --release
RUN rm -rf src
COPY src ./src
RUN ls ./src
RUN cargo build --release

FROM debian:bookworm-slim

RUN apt-get update && apt-get install -y --no-install-recommends \
    wkhtmltopdf \
    fonts-liberation fonts-dejavu-core ca-certificates \
    libpng16-16 libjpeg62-turbo libx11-xcb1 libxcb1 \
    libxrender1 libfontconfig1 libfreetype6 libssl3 \
    libxcb-xinerama0 xfonts-75dpi \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /app

COPY --from=builder /app/target/release/geo-example /app/geo-example
RUN chmod +x /app/geo-example


ENTRYPOINT ["./geo-example"]
