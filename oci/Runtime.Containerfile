FROM ubuntu:24.04

ARG DEBIAN_FRONTEND=noninteractive
ARG TARGETARCH

COPY llvm21.sources /tmp/llvm21.sources

# Ubuntu 24.04 normally ships an ubuntu account at 1000:1000.
# After pruning, cache only the boot supervisor's standard library imports.
# The runtime user cannot populate /usr/lib on the first launch.
# Darling's loader looks for translations of the ARM64 cache in arm64-shared-cache.
RUN set -eu; \
    [ -z "${TARGETARCH:-}" ] || [ "${TARGETARCH}" = "$(dpkg --print-architecture)" ]; \
    apt-get update; \
    apt-get install -y --no-install-recommends ca-certificates; \
    mv /tmp/llvm21.sources /etc/apt/sources.list.d/llvm21.sources; \
    apt-get update; \
    apt-get install -y --no-install-recommends \
        clang-21 llvm-21 lld-21 \
        python3 python3-cryptography \
        fuse3 \
        libfuse3-3 \
        libbz2-1.0 \
        libstdc++6 \
        libxml2 \
        libssl3t64 \
        tzdata; \
    if getent group 1000 >/dev/null; then \
        old_group="$(getent group 1000 | cut -d: -f1)"; \
        if [ "${old_group}" != "xsim" ]; then groupmod -n xsim "${old_group}"; fi; \
    else \
        groupadd -g 1000 xsim; \
    fi; \
    if getent passwd 1000 >/dev/null; then \
        old_user="$(getent passwd 1000 | cut -d: -f1)"; \
        if [ "${old_user}" != "xsim" ]; then \
            usermod -l xsim -g 1000 -d /home/xsim -m "${old_user}"; \
        fi; \
    else \
        useradd -m -u 1000 -g 1000 -s /bin/sh xsim; \
    fi; \
    mkdir -p -m 0755 /run/xsim /ios-mount /var/lib/xsim/prefix /usr/local/libexec/xsim; \
    chown 1000:1000 /run/xsim /ios-mount /var/lib/xsim/prefix; \
    mkdir -p /usr/libexec/darling; \
    ln -s /var/lib/xsim/dyld-cache /usr/libexec/darling/arm64-shared-cache; \
    rm -rf /var/lib/apt/lists/* /var/cache/apt/archives/* \
        /usr/share/doc/* /usr/share/man/* /usr/share/info/* \
        /usr/lib/python*/test /usr/lib/python*/idlelib /usr/lib/python*/tkinter \
        /usr/lib/python*/ensurepip /usr/lib/python*/turtledemo; \
    find /usr/lib/python* -depth -type d -name __pycache__ -exec rm -rf {} +; \
    python3 -I -c 'import argparse, concurrent.futures.thread, hashlib, json, pathlib, plistlib, shlex, shutil, socket, subprocess, typing, uuid; assert pathlib.Path(plistlib.__cached__).is_file()'

COPY --chown=0:0 darling-rootfs/ /
COPY --chown=0:0 --chmod=4755 darling /usr/bin/darling
COPY --chown=0:0 apfs-fuse /usr/local/bin/apfs-fuse
COPY --chown=0:0 xsim-adapters/ /usr/local/libexec/xsim/

COPY --chown=0:0 preparation/ /opt/xsim/
ENV PATH="/usr/lib/llvm-21/bin:${PATH}"
LABEL io.stackflip.xsim.prepare="1" io.stackflip.xsim.catalog="2" io.stackflip.xsim.xcode="optional"

USER 1000:1000
WORKDIR /var/lib/xsim

CMD ["sleep", "infinity"]
