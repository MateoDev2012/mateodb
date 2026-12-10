# Build stage
FROM rust:1-slim AS builder
WORKDIR /app
COPY . .
RUN cargo build --release --bin mateodb-server

# Runtime stage
FROM debian:bookworm-slim
COPY --from=builder /app/target/release/mateodb-server /usr/local/bin/mateodb-server
EXPOSE 7700
VOLUME ["/data"]
CMD ["mateodb-server", "--data", "/data", "--addr", "0.0.0.0:7700"]
