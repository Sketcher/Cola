FROM rust:1-slim AS build
WORKDIR /app
COPY . .
RUN cargo build --release

FROM debian:stable-slim
RUN apt-get update && apt-get install -y ca-certificates tzdata && rm -rf /var/lib/apt/lists/*
ENV TZ=Europe/Bratislava PORT=8080
COPY --from=build /app/target/release/kola /usr/local/bin/kola
COPY sources.json /sources.json
ENV SOURCES_FILE=/sources.json
EXPOSE 8080
CMD ["kola"]
