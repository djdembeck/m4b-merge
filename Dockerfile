# =============================================================================
# Build stage - Compile the Rust binary (Alpine/musl, static binary)
# =============================================================================
FROM rust:1.96-alpine AS builder

WORKDIR /app

# Release identity is compiled into both CLI and API user-agent.
ARG VERSION
ARG GIT_COMMIT

# Install build dependencies (binutils provides strip for the single
# builder-side stripping of the shipped binary)
RUN apk add --no-cache \
    musl-dev \
    pkgconfig \
    cmake \
    perl \
    binutils

# Copy the frozen source and lockfile; cache mounts below retain dependencies.
COPY Cargo.toml Cargo.lock ./
COPY src ./src
COPY build.rs ./build.rs

# Build with persistent BuildKit cache mounts so the cargo registry, git
# checkouts, and compiled artifacts survive across builds; unchanged
# dependencies are never refetched or recompiled. The git cache mount matters
# for the pinned mp4ameta patch in Cargo.toml: without it every image build
# re-clones that repository. sharing=locked is safe here (single buildx
# invocation).
RUN --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,target=/usr/local/cargo/git,sharing=locked \
    --mount=type=cache,target=/app/target,sharing=locked \
    RUSTFLAGS="-C link-arg=-static" LDFLAGS="-static" M4B_MERGE_VERSION="$VERSION" M4B_MERGE_SOURCE="$GIT_COMMIT" cargo build --release --locked && \
    cp target/release/m4b-merge /usr/local/bin/m4b-merge && \
    strip --strip-all /usr/local/bin/m4b-merge

# =============================================================================
# Build pinned static FFmpeg/FFprobe with Fraunhofer xHE-AAC.
# =============================================================================
FROM alpine:3.24 AS ffmpeg-builder
ARG FDK_AAC_VERSION=3.0.0
ARG FFMPEG_VERSION=9.1
RUN apk add --no-cache build-base cmake pkgconf curl tar xz ca-certificates bash coreutils && \
    mkdir -p /opt/fdk /tmp/media-src && \
    curl -fsSL "https://github.com/mstorsjo/fdk-aac/archive/refs/tags/v${FDK_AAC_VERSION}.tar.gz" -o /tmp/media-src/fdk-aac.tar.gz && \
    echo '8538ea8f0f9915e460c106a13e1866a9e13c7ee48c1b67d0b2cf7b4e8159bd1a  /tmp/media-src/fdk-aac.tar.gz' | sha256sum -c - && \
    tar -xzf /tmp/media-src/fdk-aac.tar.gz -C /tmp/media-src && \
    cmake -S /tmp/media-src/fdk-aac-${FDK_AAC_VERSION} -B /tmp/media-src/fdk-build -DCMAKE_BUILD_TYPE=Release -DBUILD_SHARED_LIBS=OFF -DCMAKE_INSTALL_PREFIX=/opt/fdk && \
    cmake --build /tmp/media-src/fdk-build -j"$(nproc)" && \
    cmake --install /tmp/media-src/fdk-build && \
    curl -fsSL "https://ffmpeg.org/releases/ffmpeg-${FFMPEG_VERSION}.tar.xz" -o /tmp/media-src/ffmpeg.tar.xz && \
    echo '1a4d394ae63d190a526cd052eb4415c156b5c5e2df37efab41a7de0b8fde2433  /tmp/media-src/ffmpeg.tar.xz' | sha256sum -c - && \
    tar -xJf /tmp/media-src/ffmpeg.tar.xz -C /tmp/media-src && \
    cd /tmp/media-src/ffmpeg-${FFMPEG_VERSION} && \
    PKG_CONFIG_PATH=/opt/fdk/lib/pkgconfig ./configure --prefix=/usr/local --disable-doc --disable-debug --disable-x86asm --disable-autodetect --disable-shared --enable-static --enable-gpl --enable-version3 --enable-nonfree --enable-libfdk-xhe-aac --extra-ldflags="-static" && \
    make -j"$(nproc)" && \
    make install

# =============================================================================
# Runtime stage - Minimal Alpine image with pinned media tools and notices.
# =============================================================================
FROM alpine:3.24 AS runtime

# Accept the version and media build args for image metadata
ARG VERSION=dev
ARG GIT_COMMIT=unknown
ARG FDK_AAC_VERSION=3.0.0
ARG FFMPEG_VERSION=9.1
LABEL org.opencontainers.image.version=$VERSION \
      org.opencontainers.image.revision=$GIT_COMMIT \
      com.bragibooks.fdk-aac.version=$FDK_AAC_VERSION \
      com.bragibooks.ffmpeg.version=$FFMPEG_VERSION \
      com.bragibooks.ffmpeg.configure="--prefix=/usr/local --disable-doc --disable-debug --disable-x86asm --disable-autodetect --disable-shared --enable-static --enable-gpl --enable-version3 --enable-nonfree --enable-libfdk-xhe-aac --extra-ldflags=\"-static\""

# Install runtime dependencies, create the non-root user, and prepare directories.
RUN apk add --no-cache ca-certificates && \
    addgroup -g 1000 appgroup && adduser -D -u 1000 -G appgroup appuser && \
    mkdir -p /input /output /config /usr/local/share/bragibooks/licenses && \
    chown -R 1000:1000 /input /output /config

# Copy the engine and pinned media binaries from their builder stages.
COPY --from=builder /usr/local/bin/m4b-merge /usr/local/bin/m4b-merge
COPY --from=ffmpeg-builder /usr/local/bin/ffmpeg /usr/local/bin/ffmpeg
COPY --from=ffmpeg-builder /usr/local/bin/ffprobe /usr/local/bin/ffprobe
COPY LICENSE /usr/local/share/bragibooks/LICENSE
COPY docker/FDK_AAC_NOTICE docker/FDK_XHE_AAC_NOTICE docker/FFMPEG_LICENSE.md docker/FFMPEG_COPYING.LGPLv2.1 docker/FFMPEG_COPYING.GPLv2 docker/FFMPEG_COPYING.GPLv3 docker/THIRD_PARTY_NOTICES.md /usr/local/share/bragibooks/licenses/

# Fail the image build if the pinned USAC encoder is unavailable.
RUN /usr/local/bin/ffmpeg -hide_banner -encoders 2>/dev/null | grep -q libfdk_xhe_aac && \
    /usr/local/bin/ffprobe -version >/dev/null

# Set environment variables
ENV HOME=/home/appuser
ENV APP_VERSION=$VERSION
ENV PATH="/usr/local/bin:${PATH}"

# Switch to non-root user
USER appuser

# Set working directory
WORKDIR /home/appuser

# Default command
ENTRYPOINT ["m4b-merge"]
