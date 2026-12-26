# The native builder plus what it needs to compile for ARM64 Linux.
ARG BUILDER_IMAGE=xsim-builder:24.04-llvm21
FROM ${BUILDER_IMAGE}

ARG DEBIAN_FRONTEND=noninteractive

# libc6-dev-i386 puts x86 bits/, asm/ and gnu/ straight into /usr/include, where ARM64 code can find them.
RUN set -eu; \
    sed -i 's/^Types: deb$/Types: deb\nArchitectures: amd64/' /etc/apt/sources.list.d/ubuntu.sources; \
    printf '%s\n' 'Types: deb' 'Architectures: arm64' 'URIs: http://ports.ubuntu.com/ubuntu-ports/' \
        'Suites: noble noble-updates noble-security' 'Components: main universe' \
        'Signed-By: /usr/share/keyrings/ubuntu-archive-keyring.gpg' > /etc/apt/sources.list.d/ubuntu-ports.sources; \
    dpkg --add-architecture arm64; \
    apt-get update; \
    apt-get purge -y libc6-dev-i386; \
    : "Libraries of both architectures must have the same version, and the mirror offers only the newest."; \
    apt-get upgrade -y; \
    apt-get install -y --no-install-recommends \
        binutils-aarch64-linux-gnu \
        qemu-user-static \
        libc6-dev:arm64 \
        libstdc++-14-dev:arm64 \
        libfuse-dev:arm64 \
        libfuse3-dev:arm64 \
        libudev-dev:arm64 \
        libcairo2-dev:arm64 \
        libgl1-mesa-dev:arm64 \
        libglu1-mesa-dev:arm64 \
        libegl1-mesa-dev:arm64 \
        libtiff-dev:arm64 \
        libfreetype-dev:arm64 \
        libfontconfig1-dev:arm64 \
        libelf-dev:arm64 \
        libxml2-dev:arm64 \
        libbsd-dev:arm64 \
        libxrandr-dev:arm64 \
        libxi-dev:arm64 \
        libxcursor-dev:arm64 \
        libxkbfile-dev:arm64 \
        libgif-dev:arm64 \
        libavutil-dev:arm64 \
        libavcodec-dev:arm64 \
        libavformat-dev:arm64 \
        libswresample-dev:arm64 \
        libswscale-dev:arm64 \
        libpulse-dev:arm64 \
        libdbus-1-dev:arm64 \
        libcap-dev:arm64 \
        libssl-dev:arm64 \
        libbz2-dev:arm64 \
        zlib1g-dev:arm64; \
    rm -rf /var/lib/apt/lists/*

COPY aarch64-linux-gnu.cmake /opt/xsim/aarch64-linux-gnu.cmake

WORKDIR /work
