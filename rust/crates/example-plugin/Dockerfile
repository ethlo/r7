# An r7 image with the plug-ins of plugins.toml:
#   docker build -t my-r7 .
# Their tests, against the same r7:
#   docker build --target test --output type=cacheonly .
ARG BUILDER=ghcr.io/ethlo/r7-builder:main
ARG R7=ghcr.io/ethlo/r7:main

FROM ${BUILDER} AS test
ARG TEST_ARGS=
COPY . /plugins
RUN --mount=type=cache,target=/src/rust/target-test --mount=type=cache,target=/usr/local/cargo/registry \
    r7-build test $TEST_ARGS

FROM ${BUILDER} AS build
COPY . /plugins
RUN r7-build

FROM ${R7}
COPY --from=build /out/r7 /app/r7
