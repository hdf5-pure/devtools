ARG BASE_IMAGE
FROM ${BASE_IMAGE}

ARG RUST_VERSION
ARG SOURCE_REVISION
LABEL org.opencontainers.image.source="https://github.com/hdf5-pure/devtools" \
      org.opencontainers.image.revision="${SOURCE_REVISION}"

ENV RUSTUP_HOME="/opt/rustup" \
    CARGO_HOME="/opt/cargo" \
    PATH="/opt/mold/bin:/opt/cargo/bin:/opt/ci-tools/bin:${PATH}"
COPY docker/matio.env docker/matio/packages.txt /tmp/matio-build/
COPY docker/matio/linux-64.lock /opt/matio-linux-64.lock
COPY docker/install-mold.sh docker/matio/install.sh /tmp/matio-build/
RUN bash /tmp/matio-build/install.sh && rm -rf /tmp/matio-build

ENV RUSTUP_TOOLCHAIN="${RUST_VERSION}" \
    LIBRARY_PATH="/opt/matio/lib" \
    CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER="cc" \
    CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS="-C force-frame-pointers=yes -C link-arg=-fuse-ld=mold -C link-arg=-Wl,-rpath,/opt/matio/lib"
