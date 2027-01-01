#!/bin/sh
# usage: arm64_namespace.sh <static qemu-aarch64> <command...>
#
# Runs a command that may execute ARM64 programs, through QEMU user emulation. The caller must
# already be root in a new user and mount namespace: binfmt_misc is per user namespace since
# Linux 6.7, so the registration below is invisible to the host and disappears with the command.
set -eu
qemu="$1"
shift
mount -t binfmt_misc none /proc/sys/fs/binfmt_misc
# Podman and crun run as root here: give them empty lock, state and cache directories of their own.
# /etc/resolv.conf usually points into /run, so that one file is kept.
resolv="$(readlink -f /etc/resolv.conf || true)"
dns="$(cat /etc/resolv.conf || true)"
mount -t tmpfs -o mode=1777 tmpfs /dev/shm
mount -t tmpfs -o mode=755 tmpfs /run
mount -t tmpfs -o mode=755 tmpfs /var/cache
# Root's own image signatures are looked up in here, and are not readable.
[ ! -d /var/lib/containers ] || mount -t tmpfs -o mode=755 tmpfs /var/lib/containers
# Podman's builder looks for settings in root's home folder, which isn't readable either.
[ ! -d /root ] || mount -t tmpfs -o mode=700 tmpfs /root
case "$resolv" in
/run/*)
    mkdir -p "${resolv%/*}"
    printf '%s\n' "$dns" > "$resolv"
    ;;
esac
magic='\x7fELF\x02\x01\x01\x00\x00\x00\x00\x00\x00\x00\x00\x00\x02\x00\xb7\x00'
mask='\xff\xff\xff\xff\xff\xff\xff\x00\xff\xff\xff\xff\xff\xff\xff\xff\xfe\xff\xff\xff'
# F opens the interpreter now, so it also works inside containers. P keeps the program's argv[0].
printf '%s' ":qemu-aarch64:M::${magic}:${mask}:${qemu}:PF" > /proc/sys/fs/binfmt_misc/register
exec "$@"
