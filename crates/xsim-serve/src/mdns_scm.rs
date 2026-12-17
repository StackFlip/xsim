//! Ancillary `SCM_RIGHTS` file-descriptor helpers for the `mdns.sock` IPC bridge.

#![expect(
    unsafe_code,
    reason = "SCM_RIGHTS ancillary descriptor transfer over Unix sockets requires libc::recvmsg"
)]

use std::io;
use std::mem::zeroed;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::ptr;
use std::slice;
use std::sync::atomic::{AtomicBool, Ordering};

const CMSG_STACK_CAP: usize = 128;

#[repr(C, align(16))]
struct ControlBuffer([u8; CMSG_STACK_CAP]);

/// Outcome of reading an exact frame (plus optional `SCM_RIGHTS` FD) from a Unix stream.
pub(crate) enum RecvExact {
    /// Full buffer read; yields the first valid received descriptor, if attached.
    Ok(Option<OwnedFd>),
    /// Peer closed before transmitting byte 0, or server shutdown interrupted idle wait.
    CleanEof,
}

fn make_msghdr(iov: &mut libc::iovec, cmsg_buf: &mut [u8; CMSG_STACK_CAP]) -> libc::msghdr {
    // SAFETY: `libc::msghdr` is a plain C struct where zero-init is valid before setting fields.
    let mut msg: libc::msghdr = unsafe { zeroed() };
    msg.msg_iov = ptr::from_mut(iov);
    msg.msg_iovlen = 1;
    msg.msg_control = cmsg_buf.as_mut_ptr().cast();
    msg.msg_controllen = cmsg_buf.len();
    msg
}

fn extract_cmsg_fd(msg: &libc::msghdr) -> Option<OwnedFd> {
    let mut out = None;
    let fd_len = size_of::<RawFd>();
    // SAFETY: `CMSG_LEN` is a pure size calculation with no pointer dereference.
    let base = usize::try_from(unsafe { libc::CMSG_LEN(0) }).ok()?;
    let fd_u32 = u32::try_from(fd_len).ok()?;
    // SAFETY: `CMSG_LEN` computes the control buffer length for one `RawFd`.
    let minimum = usize::try_from(unsafe { libc::CMSG_LEN(fd_u32) }).ok()?;
    // SAFETY: `msg` points into an initialized, aligned `ControlBuffer` filled by `recvmsg`.
    let mut cmsg = unsafe { libc::CMSG_FIRSTHDR(ptr::from_ref(msg)) };
    while !cmsg.is_null() {
        // SAFETY: `CMSG_FIRSTHDR`/`CMSG_NXTHDR` return aligned headers within `msg_control`.
        let hdr = unsafe { &*cmsg };
        let offset = cmsg.addr().saturating_sub(msg.msg_control.addr());
        if hdr.cmsg_len < base || hdr.cmsg_len > msg.msg_controllen.saturating_sub(offset) {
            break;
        }
        if hdr.cmsg_level == libc::SOL_SOCKET
            && hdr.cmsg_type == libc::SCM_RIGHTS
            && hdr.cmsg_len >= minimum
        {
            collect_rights_fds(cmsg, hdr.cmsg_len, base, &mut out);
        }
        // SAFETY: `cmsg` is a valid control header within `msg.msg_control`.
        cmsg = unsafe { libc::CMSG_NXTHDR(ptr::from_ref(msg), cmsg) };
    }
    out
}

fn collect_rights_fds(
    cmsg: *const libc::cmsghdr,
    cmsg_len: usize,
    base: usize,
    out: &mut Option<OwnedFd>,
) {
    let fd_len = size_of::<RawFd>();
    let count = (cmsg_len - base) / fd_len;
    // SAFETY: Caller verified `cmsg` is a valid `SCM_RIGHTS` header with `cmsg_len >= minimum`.
    let data = unsafe { libc::CMSG_DATA(cmsg) }.cast::<u8>();
    // SAFETY: `data` points inside `msg_control` across `count` native `RawFd` values.
    let raw_bytes = unsafe { slice::from_raw_parts(data, count * fd_len) };
    for chunk in raw_bytes.chunks_exact(fd_len) {
        // SAFETY: `chunk` has `size_of::<RawFd>()` bytes representing one kernel `RawFd`.
        let raw_fd = unsafe { ptr::read_unaligned(chunk.as_ptr().cast::<RawFd>()) };
        if raw_fd < 0 {
            continue;
        }
        // SAFETY: `recvmsg` transferred an owned open descriptor for each valid entry.
        let owned = unsafe { OwnedFd::from_raw_fd(raw_fd) };
        out.get_or_insert(owned);
    }
}

/// Read exactly `buf.len()` bytes while capturing at most one attached `SCM_RIGHTS` FD.
///
/// Extra received file descriptors are closed immediately so kernel FDs never leak.
pub(crate) fn recv_exact_with_fd(
    stream: &UnixStream,
    buf: &mut [u8],
    shutdown: &AtomicBool,
) -> io::Result<RecvExact> {
    if buf.is_empty() {
        return Ok(RecvExact::Ok(None));
    }
    let mut pos = 0_usize;
    let mut captured_fd: Option<OwnedFd> = None;
    let raw_sd = stream.as_raw_fd();
    while pos < buf.len() {
        let Some(rem) = buf.get_mut(pos..) else {
            break;
        };
        let mut iov = libc::iovec {
            iov_base: rem.as_mut_ptr().cast(),
            iov_len: rem.len(),
        };
        let mut control = ControlBuffer([0; CMSG_STACK_CAP]);
        let mut msg = make_msghdr(&mut iov, &mut control.0);
        // SAFETY: `raw_sd` is borrowed from `stream` while `iov` and `msg` remain valid across the syscall.
        let n = unsafe { libc::recvmsg(raw_sd, &raw mut msg, libc::MSG_CMSG_CLOEXEC) };
        if n > 0 {
            if let Some(fd) = extract_cmsg_fd(&msg)
                && captured_fd.is_none()
            {
                captured_fd = Some(fd);
            }
            let got = usize::try_from(n).unwrap_or(0);
            pos = pos.saturating_add(got);
            continue;
        }
        if n == 0 {
            if pos == 0 {
                return Ok(RecvExact::CleanEof);
            }
            return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        if (err.kind() == io::ErrorKind::WouldBlock || err.kind() == io::ErrorKind::TimedOut)
            && !shutdown.load(Ordering::Acquire)
        {
            continue;
        }
        if err.kind() == io::ErrorKind::WouldBlock || err.kind() == io::ErrorKind::TimedOut {
            return Ok(RecvExact::CleanEof);
        }
        return Err(err);
    }
    Ok(RecvExact::Ok(captured_fd))
}

#[cfg(test)]
pub(crate) fn send_with_fd(stream: &UnixStream, buf: &[u8], fd: Option<RawFd>) -> io::Result<()> {
    let mut iov = libc::iovec {
        iov_base: buf.as_ptr().cast_mut().cast(),
        iov_len: buf.len(),
    };
    let mut control = ControlBuffer([0; CMSG_STACK_CAP]);
    let mut msg = make_msghdr(&mut iov, &mut control.0);
    if let Some(raw_fd) = fd {
        let fd_len = size_of::<RawFd>();
        let fd_u32 = u32::try_from(fd_len).unwrap_or(4);
        // SAFETY: `CMSG_SPACE`/`CMSG_LEN` compute fixed sizes without dereferencing pointers.
        let space = usize::try_from(unsafe { libc::CMSG_SPACE(fd_u32) }).unwrap_or(0);
        // SAFETY: `CMSG_LEN` computes payload length cleanly.
        let len = usize::try_from(unsafe { libc::CMSG_LEN(fd_u32) }).unwrap_or(0);
        msg.msg_controllen = space;
        // SAFETY: `ControlBuffer` holds `space` bytes for one control header + `RawFd`.
        let cmsg = unsafe { libc::CMSG_FIRSTHDR(&raw const msg) };
        if !cmsg.is_null() {
            // SAFETY: `cmsg` points into `control.0` with aligned storage.
            let hdr = unsafe { &mut *cmsg };
            hdr.cmsg_level = libc::SOL_SOCKET;
            hdr.cmsg_type = libc::SCM_RIGHTS;
            hdr.cmsg_len = len;
            // SAFETY: Payload starts at `CMSG_DATA(cmsg)` inside `control.0`.
            let data = unsafe { libc::CMSG_DATA(cmsg) }.cast::<u8>();
            // SAFETY: `raw_fd` is valid for `fd_len` bytes and fits inside `control.0`.
            unsafe { ptr::copy_nonoverlapping(ptr::from_ref(&raw_fd).cast::<u8>(), data, fd_len) };
        }
    } else {
        msg.msg_control = ptr::null_mut();
        msg.msg_controllen = 0;
    }
    let raw_sd = stream.as_raw_fd();
    // SAFETY: `raw_sd` is open for `stream` and `msg` points into stack storage for this call.
    let sent = unsafe { libc::sendmsg(raw_sd, &raw const msg, 0) };
    if sent < 0 {
        return Err(io::Error::last_os_error());
    }
    if usize::try_from(sent).unwrap_or(0) != buf.len() {
        return Err(io::Error::from(io::ErrorKind::WriteZero));
    }
    Ok(())
}
