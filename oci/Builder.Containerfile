FROM ubuntu:24.04

ARG DEBIAN_FRONTEND=noninteractive
ARG TARGETARCH

COPY llvm21.sources /tmp/llvm21.sources

RUN { [ -z "${TARGETARCH:-}" ] || [ "${TARGETARCH}" = "$(dpkg --print-architecture)" ]; } \
    && arch="${TARGETARCH:-$(dpkg --print-architecture)}" \
    && apt-get update && apt-get install -y --no-install-recommends ca-certificates \
    && mv /tmp/llvm21.sources /etc/apt/sources.list.d/llvm21.sources \
    && apt-get update && apt-get install -y --no-install-recommends \
    cmake \
    make \
    ninja-build \
    automake \
    clang-21 \
    lld-21 \
    llvm-21-dev \
    llvm-21 \
    bison \
    flex \
    pkg-config \
    libfuse-dev \
    libfuse3-dev \
    libudev-dev \
    linux-headers-generic \
    libcairo2-dev \
    libgl1-mesa-dev \
    libglu1-mesa-dev \
    libegl1-mesa-dev \
    libtiff5-dev \
    libfreetype6-dev \
    libfontconfig1-dev \
    libelf-dev \
    libxml2-dev \
    libbsd-dev \
    libxrandr-dev \
    libxi-dev \
    libxcursor-dev \
    libxkbfile-dev \
    libgif-dev \
    libavutil-dev \
    libavcodec-dev \
    libavformat-dev \
    libswresample-dev \
    libswscale-dev \
    libpulse-dev \
    libdbus-1-dev \
    libcap-dev \
    libcap2-bin \
    libvulkan-dev \
    libssl-dev \
    libstdc++-12-dev \
    libstdc++-14-dev \
    libbz2-dev \
    libboost-dev \
    zlib1g-dev \
    python3 \
    git \
    curl \
    file \
    build-essential \
    dpkg-dev \
    xz-utils \
    bzip2 \
    patch \
    perl \
    && if [ "${arch}" = "amd64" ]; then \
        apt-get install -y --no-install-recommends libc6-dev-i386 gcc-multilib; \
    fi \
    && rm -rf /var/lib/apt/lists/* \
    && git config --system --add safe.directory '*'

ENV PATH="/usr/lib/llvm-21/bin:${PATH}"
WORKDIR /work
