FROM golang:1.27-bookworm AS build
WORKDIR /src
COPY go.mod go.sum ./
RUN go mod download
COPY . .
# cgo, so that the block cache lives outside the Go heap.
RUN CGO_ENABLED=1 go build -trimpath -o /pebble-resp .

FROM debian:bookworm-slim
COPY --from=build /pebble-resp /usr/local/bin/
ENTRYPOINT ["pebble-resp"]
