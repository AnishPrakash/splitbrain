# One-command alternative to installing Rust:
#   docker build -t splitbrain . && docker run --rm -p 7878:7878 splitbrain
FROM rust:1-slim AS build
WORKDIR /src
COPY . .
RUN cargo build --release -p splitbrain

FROM debian:stable-slim
COPY --from=build /src/target/release/splitbrain /usr/local/bin/splitbrain
EXPOSE 7878
CMD ["splitbrain", "serve", "--host", "0.0.0.0", "--port", "7878"]
