FROM rust:1.100-slim-bookworm AS build
WORKDIR /src
COPY . .
RUN cargo build --release --locked -p estrato-server

FROM debian:bookworm-slim
RUN useradd --system estrato && install -d -o estrato /data
COPY --from=build /src/target/release/estrato-server /usr/local/bin/
COPY compose/estrato.toml /etc/estrato.toml
USER estrato
EXPOSE 6379 9100
ENTRYPOINT ["estrato-server", "--config", "/etc/estrato.toml"]
