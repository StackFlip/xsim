FROM ubuntu:24.04

ARG DEBIAN_FRONTEND=noninteractive
ARG TARGETARCH

RUN { [ -z "${TARGETARCH:-}" ] || [ "${TARGETARCH}" = "$(dpkg --print-architecture)" ]; } \
    && arch="${TARGETARCH:-$(dpkg --print-architecture)}" \
    && apt-get update && apt-get install -y --no-install-recommends \
    cmake \
    make \
    ninja-build \
    automake \
    clang \
    clang-19 \
    lld-19 \
    llvm-dev \
    llvm-19 \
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
    ca-certificates \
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
    && ln -sf /usr/lib/llvm-19/bin/ld64.lld /usr/local/bin/ld64.lld \
    && git config --system --add safe.directory '*'

WORKDIR /work
