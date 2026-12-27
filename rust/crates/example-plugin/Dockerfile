# A gateway image with the plug-ins of plugins.toml:
#   docker build -t my-gateway .
ARG BUILDER=ghcr.io/ethlo/r7-builder:main-rust
ARG GATEWAY=ghcr.io/ethlo/r7-gateway:main-rust

FROM ${BUILDER} AS build
COPY . /plugins
RUN r7-build

FROM ${GATEWAY}
COPY --from=build /out/r7 /app/r7
