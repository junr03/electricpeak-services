FROM rust:1-bookworm AS build
WORKDIR /app
# cache dependencies
COPY Cargo.toml Cargo.lock* ./
RUN mkdir src migrations && echo "fn main(){}" > src/main.rs && cargo build --release || true
COPY src ./src
COPY migrations ./migrations
RUN touch src/main.rs && cargo build --release

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates && rm -rf /var/lib/apt/lists/* \
 && useradd --system --uid 10001 fc
COPY --from=build /app/target/release/financial-compiler /usr/local/bin/fc
USER fc
EXPOSE 8080
ENTRYPOINT ["fc"]
CMD ["serve"]
