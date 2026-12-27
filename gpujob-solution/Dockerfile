FROM rust:1-trixie AS build
WORKDIR /app
COPY . .
RUN cargo build --release

FROM debian:trixie-slim
COPY --from=build /app/target/release/controller /usr/local/bin/
COPY --from=build /app/target/release/xid_agent /usr/local/bin/
COPY --from=build /app/target/release/metrics /usr/local/bin/
