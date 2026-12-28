# The plug-ins' tests, against the r7 that builds them, keeping no image of them:
#   docker build --target test --output type=cacheonly .
# With arguments for cargo test, such as a test's name or -- --nocapture:
#   docker build --target test --output type=cacheonly --build-arg 'TEST_ARGS=-- --nocapture' .
# An r7 image with the plug-ins of plugins.toml:
#   docker build -t my-r7 .
# Use one version for both images.
ARG BUILDER=ghcr.io/ethlo/r7-builder:{{tag}}
ARG R7=ghcr.io/ethlo/r7:{{tag}}

FROM ${BUILDER} AS test
ARG TEST_ARGS=
COPY . /plugins
# The cache keeps compiled tests and downloaded crates from one run to the next
RUN --mount=type=cache,target=/src/rust/target-test --mount=type=cache,target=/usr/local/cargo/registry \
    r7-build test $TEST_ARGS

FROM ${BUILDER} AS build
COPY . /plugins
RUN r7-build

FROM ${R7}
COPY --from=build /out/r7 /app/r7
