FROM ubuntu:24.04

ARG DEBIAN_FRONTEND=noninteractive

# Lean container runtime: no Qt, no Xvfb, no host GPU drivers.
RUN apt-get update && apt-get install -y --no-install-recommends \
    python3 \
    procps \
    fuse3 \
    libfuse2t64 \
    libfuse3-3 \
    libbz2-1.0 \
    libicu74 \
    libc6-i386 \
    libstdc++6 \
    libglib2.0-0t64 \
    libfontconfig1 \
    libfreetype6 \
    libpulse0 \
    libavcodec60 \
    libavformat60 \
    libavutil58 \
    libswresample4 \
    libudev1 \
    libxml2 \
    ca-certificates \
    && rm -rf /var/lib/apt/lists/*

# Ensure UID/GID 1000 is named xsim (Ubuntu 24.04 ships ubuntu at 1000:1000).
RUN if getent passwd 1000 >/dev/null 2>&1; then \
      old_user="$(getent passwd 1000 | cut -d: -f1)"; \
      if [ "${old_user}" != "xsim" ]; then \
        usermod -l xsim -d /home/xsim -m "${old_user}"; \
      fi; \
    else \
      useradd -m -u 1000 -s /bin/sh xsim; \
    fi \
    && if getent group 1000 >/dev/null 2>&1; then \
      old_group="$(getent group 1000 | cut -d: -f1)"; \
      if [ "${old_group}" != "xsim" ]; then \
        groupmod -n xsim "${old_group}"; \
      fi; \
    fi \
    && mkdir -p /run/xsim /ios-mount /var/lib/xsim/prefix /usr/local/libexec/xsim \
    && chown 1000:1000 /run/xsim /ios-mount /var/lib/xsim/prefix

COPY darling-rootfs/ /
COPY apfs-fuse /usr/local/bin/apfs-fuse
COPY xsim_configd_host /usr/local/libexec/xsim/xsim_configd_host

RUN chmod 0755 /usr/local/bin/apfs-fuse /usr/local/libexec/xsim/xsim_configd_host \
    && mkdir -p /usr/libexec/darling/private/var/tmp \
    && chmod 1777 /usr/libexec/darling/private/var/tmp \
    && ldconfig

USER 1000:1000
WORKDIR /var/lib/xsim

CMD ["sleep", "infinity"]
