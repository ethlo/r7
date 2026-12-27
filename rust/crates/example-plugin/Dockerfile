# An r7 image with the plug-ins of plugins.toml:
#   docker build -t my-r7 .
ARG BUILDER=ghcr.io/ethlo/r7-builder:main
ARG R7=ghcr.io/ethlo/r7:main

FROM ${BUILDER} AS build
COPY . /plugins
RUN r7-build

FROM ${R7}
COPY --from=build /out/r7 /app/r7
