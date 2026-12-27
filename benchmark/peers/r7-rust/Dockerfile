# The Rust r7 for the benchmark's r7-rust peer, built from rust/ in this checkout. Not the
# release image (milestone 7 of the port builds that): only what the peer needs, the binary on a
# slim base, run as a non-root user.
FROM rust:1.100.1-slim-trixie AS build
WORKDIR /src
# The image's toolchain is the one rust-toolchain.toml pins; naming it keeps rustup from
# fetching the file's lint components, which a build does not use
ENV RUSTUP_TOOLCHAIN=1.100.1
COPY . .
RUN cargo build --locked --release -p r7 && cp target/release/r7 /r7

FROM debian:trixie-slim
COPY --from=build /r7 /usr/local/bin/r7
USER 65532:65532
WORKDIR /app/config
ENTRYPOINT ["/usr/local/bin/r7"]
