# The plug-ins' tests, against the r7 that builds them:
#   docker build --target test .
# An r7 image with the plug-ins of plugins.toml:
#   docker build -t my-r7 .
# Use one version for both images.
ARG BUILDER=ghcr.io/ethlo/r7-builder:{{tag}}
ARG R7=ghcr.io/ethlo/r7:{{tag}}

FROM ${BUILDER} AS test
COPY . /plugins
RUN r7-build test

FROM ${BUILDER} AS build
COPY . /plugins
RUN r7-build

FROM ${R7}
COPY --from=build /out/r7 /app/r7
