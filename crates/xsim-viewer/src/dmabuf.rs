//! `OP_GET_PRESENTED_DMABUF` Unix-socket IPC client and `SCM_RIGHTS` FD receiver for `xsim-viewer`.

use std::io::{self, ErrorKind, Read, Write};
use std::mem::zeroed;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

const XSIM_MVH_MAGIC: u32 = 0x3156_4D58;
const OP_GET_PRESENTED_DMABUF: u32 = 22;
const FLAG_HAS_DMABUF_FD: u32 = 4;
const REQ_SIZE: usize = 48;
const RESP_SIZE: usize = 32;
/// Fixed wire size of `OP_GET_PRESENTED_DMABUF` response payload (`xsim-gpud/src/display.rs`).
pub const DMABUF_DESC_LEN: usize = 64;
const MAX_PAYLOAD_LEN: usize = 4096;
const CONNECT_RETRY_COOLDOWN: Duration = Duration::from_millis(250);
const IO_TIMEOUT: Duration = Duration::from_millis(400);
const CMSG_STACK_CAP: usize = 64;

#[repr(C, align(8))]
struct ControlBuffer([u8; CMSG_STACK_CAP]);

/// Decoded 64-byte descriptor returned by `xsim-gpud` `OP_GET_PRESENTED_DMABUF`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DmaBufFrameDesc {
    pub seq: u64,
    pub canvas_id: u64,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub pixel_format: u32,
    pub offset: u64,
    pub size: u64,
    pub drm_modifier: u64,
    pub memory_type: u32,
    pub has_fd: u32,
}

#[forbid(unsafe_code)]
impl DmaBufFrameDesc {
    /// Decode 64-byte little-endian `dma-buf` metadata returned by `xsim-gpud`.
    ///
    /// # Errors
    /// Returns an error string when the length is wrong or an exported canvas has no identity.
    pub fn decode(bytes: &[u8]) -> Result<Self, String> {
        let raw: &[u8; DMABUF_DESC_LEN] = bytes.try_into().map_err(|_| {
            format!(
                "dma-buf descriptor expected {DMABUF_DESC_LEN} bytes, got {}",
                bytes.len()
            )
        })?;
        let canvas_id = le_u64(raw, 56)?;
        let has_fd = le_u32(raw, 52)?;
        if has_fd != 0 && canvas_id == 0 {
            return Err("exported dma-buf has zero canvas ID".to_owned());
        }
        Ok(Self {
            seq: le_u64(raw, 0)?,
            canvas_id,
            width: le_u32(raw, 8)?,
            height: le_u32(raw, 12)?,
            stride: le_u32(raw, 16)?,
            pixel_format: le_u32(raw, 20)?,
            offset: le_u64(raw, 24)?,
            size: le_u64(raw, 32)?,
            drm_modifier: le_u64(raw, 40)?,
            memory_type: le_u32(raw, 48)?,
            has_fd,
        })
    }
}

/// Exported `dma-buf` file descriptor, kernel identity, and frame geometry.
#[derive(Debug)]
pub struct DmaBufHandle {
    /// Viewer-local generation, renewed on reconnect and display change.
    pub stream_id: u64,
    pub desc: DmaBufFrameDesc,
    pub fd: OwnedFd,
    pub dev: u64,
    pub ino: u64,
}

/// A newer frame can be observable even when the producer uses a private canvas.
#[derive(Debug)]
pub(crate) enum WaitNext {
    Timeout,
    NoExport { seq: u64, stream_id: u64 },
    Disconnected,
    Frame(DmaBufHandle),
}

/// Persistent lazy `gpud.sock` client polling presented `dma-buf` FDs via `SCM_RIGHTS`.
#[derive(Debug)]
pub struct DmaBufClient {
    socket_path: PathBuf,
    client_scope: u64,
    stream: Option<UnixStream>,
    route: Option<(u32, u64)>,
    last_connect_attempt: Option<Instant>,
}

#[forbid(unsafe_code)]
impl DmaBufClient {
    /// Create a lazily connecting client bound to `socket_path` (`gpud.sock`).
    #[must_use]
    pub fn new(socket_path: PathBuf) -> Self {
        Self::with_scope(socket_path, 0)
    }

    /// Create a lazily connecting client bound to `socket_path` with `client_scope` namespace.
    #[must_use]
    pub fn with_scope(socket_path: PathBuf, client_scope: u64) -> Self {
        Self {
            socket_path,
            client_scope,
            stream: None,
            route: None,
            last_connect_attempt: None,
        }
    }

    /// Configured Unix socket path.
    #[must_use]
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Whether a persistent `gpud.sock` connection is currently active.
    #[must_use]
    pub const fn is_connected(&self) -> bool {
        self.stream.is_some()
    }

    /// Fetch the latest presented `dma-buf` for display `0` immediately when `seq > min_after_seq`.
    ///
    /// Returns `Ok(None)` cleanly when `gpud.sock` is unavailable, no frame has been presented yet,
    /// `has_fd == 0`, or `desc.seq <= min_after_seq`.
    ///
    /// # Errors
    /// Returns an error string on protocol corruption or `fstat` failure on a live descriptor.
    pub fn poll_latest(&mut self, min_after_seq: u64) -> Result<Option<DmaBufHandle>, String> {
        self.wait_next_display(min_after_seq, 0, 0)
    }

    /// Wait up to `wait_ms` (clamped at 200 ms) for display `0` frame newer than `min_after_seq`.
    ///
    /// # Errors
    /// Returns an error string on protocol corruption or `fstat` failure on a live descriptor.
    pub fn wait_next(
        &mut self,
        min_after_seq: u64,
        wait_ms: u64,
    ) -> Result<Option<DmaBufHandle>, String> {
        self.wait_next_display(min_after_seq, wait_ms, 0)
    }

    /// Wait up to `wait_ms` (clamped at 200 ms) for `display_id` frame newer than `min_after_seq`.
    ///
    /// # Errors
    /// Returns an error string on protocol corruption or `fstat` failure on a live descriptor.
    pub fn wait_next_display(
        &mut self,
        min_after_seq: u64,
        wait_ms: u64,
        display_id: u32,
    ) -> Result<Option<DmaBufHandle>, String> {
        match self.wait_outcome(min_after_seq, wait_ms, display_id)? {
            WaitNext::Frame(handle) => Ok(Some(handle)),
            _ => Ok(None),
        }
    }

    pub(crate) fn wait_outcome(
        &mut self,
        min_after_seq: u64,
        wait_ms: u64,
        display_id: u32,
    ) -> Result<WaitNext, String> {
        let wait_ms = wait_ms.min(200);
        let client_scope = self.client_scope;
        let stream_id = self.stream_id(display_id)?;
        let Some(stream) = self.ensure_connected() else {
            return Ok(WaitNext::Disconnected);
        };
        let mut req = [0_u8; REQ_SIZE];
        req[0..4].copy_from_slice(&XSIM_MVH_MAGIC.to_le_bytes());
        req[4..8].copy_from_slice(&OP_GET_PRESENTED_DMABUF.to_le_bytes());
        req[8..16].copy_from_slice(&client_scope.to_le_bytes());
        req[16..24].copy_from_slice(&min_after_seq.to_le_bytes());
        req[24..32].copy_from_slice(&wait_ms.to_le_bytes());
        req[32..40].copy_from_slice(&u64::from(display_id).to_le_bytes());
        if stream.write_all(&req).is_err() {
            self.stream = None;
            self.route = None;
            return Ok(WaitNext::Disconnected);
        }
        let Ok((resp_hdr, opt_fd, payload_buf, payload_len)) = recv_mvh_resp(stream) else {
            self.stream = None;
            self.route = None;
            return Ok(WaitNext::Disconnected);
        };
        let payload = payload_buf.get(..payload_len).unwrap_or_default();
        let outcome = handle_dmabuf_resp(&resp_hdr, opt_fd, payload, min_after_seq, stream_id);
        if matches!(outcome, Err(_) | Ok(WaitNext::Disconnected)) {
            self.stream = None;
            self.route = None;
        }
        outcome
    }

    fn stream_id(&mut self, display_id: u32) -> Result<u64, String> {
        static NEXT_STREAM: AtomicU64 = AtomicU64::new(1);
        if let Some((current, id)) = self.route
            && current == display_id
        {
            return Ok(id);
        }
        let id = NEXT_STREAM
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
            .map_err(|_| "dma-buf stream IDs exhausted".to_owned())?;
        self.route = Some((display_id, id));
        Ok(id)
    }

    fn ensure_connected(&mut self) -> Option<&mut UnixStream> {
        if self.stream.is_some() {
            return self.stream.as_mut();
        }
        if let Some(last) = self.last_connect_attempt
            && last.elapsed() < CONNECT_RETRY_COOLDOWN
        {
            return None;
        }
        self.last_connect_attempt = Some(Instant::now());
        let stream = UnixStream::connect(&self.socket_path).ok()?;
        stream.set_read_timeout(Some(IO_TIMEOUT)).ok()?;
        stream.set_write_timeout(Some(IO_TIMEOUT)).ok()?;
        self.stream = Some(stream);
        self.stream.as_mut()
    }
}

fn handle_dmabuf_resp(
    resp_hdr: &[u8; RESP_SIZE],
    opt_fd: Option<OwnedFd>,
    payload: &[u8],
    min_after_seq: u64,
    stream_id: u64,
) -> Result<WaitNext, String> {
    let magic = le_u32(resp_hdr, 0)?;
    if magic != XSIM_MVH_MAGIC {
        return Err(format!("invalid gpud response magic 0x{magic:08x}"));
    }
    let status = le_u32(resp_hdr, 4)?;
    let flags = le_u32(resp_hdr, 24)?;
    if status != 0 {
        return Ok(WaitNext::Disconnected);
    }
    if payload.is_empty() {
        return Ok(WaitNext::Timeout);
    }
    let desc = DmaBufFrameDesc::decode(payload)?;
    if desc.seq < min_after_seq {
        // A replacement route on the same socket restarted its sequence.
        return Ok(WaitNext::Disconnected);
    }
    if desc.seq == min_after_seq {
        return Ok(WaitNext::Timeout);
    }
    if desc.has_fd == 0 || (flags & FLAG_HAS_DMABUF_FD) == 0 {
        return Ok(WaitNext::NoExport {
            seq: desc.seq,
            stream_id,
        });
    }
    let Some(fd) = opt_fd else {
        return Ok(WaitNext::NoExport {
            seq: desc.seq,
            stream_id,
        });
    };
    let (dev, ino) = stat_fd_dev_ino(&fd)?;
    Ok(WaitNext::Frame(DmaBufHandle {
        stream_id,
        desc,
        fd,
        dev,
        ino,
    }))
}

type RawMvhResp = (
    [u8; RESP_SIZE],
    Option<OwnedFd>,
    [u8; DMABUF_DESC_LEN],
    usize,
);

fn recv_mvh_resp(stream: &mut UnixStream) -> Result<RawMvhResp, String> {
    let mut hdr = [0_u8; RESP_SIZE];
    let (read_n, fd) = recv_first_chunk(stream.as_raw_fd(), &mut hdr)
        .map_err(|e| format!("recvmsg failed: {e}"))?;
    if read_n == 0 {
        return Err("gpud socket closed".to_owned());
    }
    if read_n < RESP_SIZE {
        let rest = hdr
            .get_mut(read_n..RESP_SIZE)
            .ok_or_else(|| "header slice bounds error".to_owned())?;
        stream
            .read_exact(rest)
            .map_err(|e| format!("read header tail failed: {e}"))?;
    }
    let payload_len = usize::try_from(le_u32(&hdr, 28)?).unwrap_or(usize::MAX);
    if payload_len > MAX_PAYLOAD_LEN {
        return Err(format!(
            "dma-buf payload length {payload_len} exceeds limit"
        ));
    }
    let mut payload = [0_u8; DMABUF_DESC_LEN];
    if payload_len == 0 {
        return Ok((hdr, fd, payload, 0));
    }
    if payload_len <= DMABUF_DESC_LEN {
        let dst = payload
            .get_mut(..payload_len)
            .ok_or_else(|| "payload slice bounds error".to_owned())?;
        stream
            .read_exact(dst)
            .map_err(|e| format!("read payload failed: {e}"))?;
        return Ok((hdr, fd, payload, payload_len));
    }
    if le_u32(&hdr, 4)? == 0 {
        return Err(format!(
            "dma-buf success payload length {payload_len} exceeds {DMABUF_DESC_LEN}"
        ));
    }
    drain_extra_payload(stream, payload_len)?;
    Ok((hdr, fd, payload, 0))
}

fn drain_extra_payload(stream: &mut UnixStream, mut remaining: usize) -> Result<(), String> {
    let mut discard = [0_u8; 256];
    while remaining > 0 {
        let take = remaining.min(discard.len());
        let dst = discard
            .get_mut(..take)
            .ok_or_else(|| "discard slice bounds error".to_owned())?;
        stream
            .read_exact(dst)
            .map_err(|e| format!("drain payload failed: {e}"))?;
        remaining -= take;
    }
    Ok(())
}

fn recv_first_chunk(sock: RawFd, buf: &mut [u8]) -> io::Result<(usize, Option<OwnedFd>)> {
    let mut control = ControlBuffer([0; CMSG_STACK_CAP]);
    let mut iov = libc::iovec {
        iov_base: buf.as_mut_ptr().cast(),
        iov_len: buf.len(),
    };
    let mut msg = make_msghdr(&mut iov, &mut control.0);
    // SAFETY: `sock` is a live Unix stream FD and `msg` points to valid stack/heap buffers.
    let n = unsafe { libc::recvmsg(sock, &raw mut msg, libc::MSG_CMSG_CLOEXEC) };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    let fd = extract_cmsg_fd(&msg);
    if (msg.msg_flags & libc::MSG_CTRUNC) != 0 {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "SCM_RIGHTS control message truncated",
        ));
    }
    let count = usize::try_from(n).unwrap_or(0);
    Ok((count, fd))
}

fn make_msghdr(iov: &mut libc::iovec, cmsg_buf: &mut [u8]) -> libc::msghdr {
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
    // SAFETY: CMSG_LEN computes the header size without accessing memory.
    let base = usize::try_from(unsafe { libc::CMSG_LEN(0) }).ok()?;
    // SAFETY: One RawFd fits in a control message.
    let minimum = usize::try_from(unsafe { libc::CMSG_LEN(u32::try_from(fd_len).ok()?) }).ok()?;
    // SAFETY: msg points into the live, aligned control buffer filled by recvmsg.
    let mut cmsg = unsafe { libc::CMSG_FIRSTHDR(ptr::from_ref(msg)) };
    while !cmsg.is_null() {
        // SAFETY: FIRSTHDR/NXTHDR return aligned headers within msg_control.
        let hdr = unsafe { &*cmsg };
        let offset = cmsg.addr().saturating_sub(msg.msg_control.addr());
        if hdr.cmsg_len < base || hdr.cmsg_len > msg.msg_controllen.saturating_sub(offset) {
            break;
        }
        if hdr.cmsg_level == libc::SOL_SOCKET
            && hdr.cmsg_type == libc::SCM_RIGHTS
            && hdr.cmsg_len >= minimum
        {
            let count = (hdr.cmsg_len - base) / fd_len;
            // SAFETY: The checked header contains at least one complete descriptor.
            let data = unsafe { libc::CMSG_DATA(cmsg) }.cast::<RawFd>();
            // SAFETY: CMSG_DATA is aligned for RawFd and count excludes padding.
            let descriptors = unsafe { std::slice::from_raw_parts(data, count) };
            for &raw_fd in descriptors {
                if raw_fd >= 0 {
                    // SAFETY: recvmsg installed a distinct owned descriptor for each entry.
                    let owned = unsafe { OwnedFd::from_raw_fd(raw_fd) };
                    out.get_or_insert(owned);
                }
            }
        }
        // SAFETY: `cmsg` is a valid header inside `msg.msg_control`.
        cmsg = unsafe { libc::CMSG_NXTHDR(ptr::from_ref(msg), cmsg) };
    }
    out
}

/// Read kernel `(st_dev, st_ino)` for an open file descriptor via `fstat`.
///
/// # Errors
/// Returns an error string when `fstat` fails.
pub fn stat_fd_dev_ino(fd: &OwnedFd) -> Result<(u64, u64), String> {
    // SAFETY: `libc::stat` is a C POD struct valid under zero-initialization.
    let mut st: libc::stat = unsafe { zeroed() };
    // SAFETY: `fd` is an open owned FD and `st` is writable stack storage.
    let rc = unsafe { libc::fstat(fd.as_raw_fd(), &raw mut st) };
    if rc != 0 {
        return Err(format!("fstat failed: {}", io::Error::last_os_error()));
    }
    Ok((st.st_dev, st.st_ino))
}

fn le_u32(bytes: &[u8], off: usize) -> Result<u32, String> {
    let slice: &[u8; 4] = bytes
        .get(off..off + 4)
        .and_then(|s| s.try_into().ok())
        .ok_or_else(|| format!("u32 read out of bounds at offset {off}"))?;
    Ok(u32::from_le_bytes(*slice))
}

fn le_u64(bytes: &[u8], off: usize) -> Result<u64, String> {
    let slice: &[u8; 8] = bytes
        .get(off..off + 8)
        .and_then(|s| s.try_into().ok())
        .ok_or_else(|| format!("u64 read out of bounds at offset {off}"))?;
    Ok(u64::from_le_bytes(*slice))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn send_resp_with_fd_test(
        stream: &UnixStream,
        hdr: &[u8; RESP_SIZE],
        fd: RawFd,
        payload: &[u8],
    ) {
        let mut control = ControlBuffer([0; CMSG_STACK_CAP]);
        let cmsg_buf = &mut control.0;
        let mut iov = libc::iovec {
            iov_base: hdr.as_ptr().cast_mut().cast(),
            iov_len: hdr.len(),
        };
        // SAFETY: `libc::msghdr` is zero-initialized before setting iov and control fields.
        let mut msg: libc::msghdr = unsafe { zeroed() };
        msg.msg_iov = ptr::from_mut(&mut iov);
        msg.msg_iovlen = 1;
        msg.msg_control = cmsg_buf.as_mut_ptr().cast();
        msg.msg_controllen = cmsg_buf.len();
        // SAFETY: `CMSG_FIRSTHDR` returns pointer into `cmsg_buf`.
        let cmsg = unsafe { libc::CMSG_FIRSTHDR(&raw const msg) };
        assert!(!cmsg.is_null());
        let len_u32 = u32::try_from(size_of::<RawFd>()).unwrap();
        // SAFETY: `CMSG_LEN` computes payload length for one `RawFd`.
        let cmsg_len = unsafe { libc::CMSG_LEN(len_u32) };
        // SAFETY: `cmsg` points into `cmsg_buf` with `CMSG_SPACE` capacity.
        let cmsg_hdr = unsafe { &mut *cmsg };
        cmsg_hdr.cmsg_level = libc::SOL_SOCKET;
        cmsg_hdr.cmsg_type = libc::SCM_RIGHTS;
        cmsg_hdr.cmsg_len = usize::try_from(cmsg_len).unwrap();
        // SAFETY: `CMSG_DATA` points inside `cmsg_buf` right after the header.
        let data = unsafe { libc::CMSG_DATA(cmsg) };
        // SAFETY: destination holds `size_of::<RawFd>()` bytes.
        unsafe { ptr::copy_nonoverlapping(ptr::from_ref(&fd).cast(), data, size_of::<RawFd>()) };
        msg.msg_controllen = usize::try_from(cmsg_len).unwrap();
        // SAFETY: `stream` and `msg` are valid.
        let sent = unsafe { libc::sendmsg(stream.as_raw_fd(), &raw const msg, 0) };
        assert_eq!(sent, isize::try_from(RESP_SIZE).unwrap());
        let mut s_ref = stream;
        s_ref.write_all(payload).unwrap();
    }

    #[test]
    fn empty_rights_ignored_and_all_extra_descriptors_closed() {
        use std::os::fd::IntoRawFd;
        let mut control = ControlBuffer([0; CMSG_STACK_CAP]);
        let mut iov = libc::iovec {
            iov_base: ptr::null_mut(),
            iov_len: 0,
        };
        let msg = make_msghdr(&mut iov, &mut control.0);
        // SAFETY: ControlBuffer is aligned and large enough for a header and three FDs.
        let cmsg = unsafe { libc::CMSG_FIRSTHDR(&raw const msg) };
        // SAFETY: CMSG_LEN is a pure size calculation.
        let base = usize::try_from(unsafe { libc::CMSG_LEN(0) }).unwrap();
        // SAFETY: cmsg points to the initialized, aligned control storage.
        let hdr = unsafe { &mut *cmsg };
        hdr.cmsg_level = libc::SOL_SOCKET;
        hdr.cmsg_type = libc::SCM_RIGHTS;
        hdr.cmsg_len = base;
        // SAFETY: The payload fits three descriptors in the control storage.
        let data = unsafe { libc::CMSG_DATA(cmsg) }.cast::<RawFd>();
        let (first, mut peer) = UnixStream::pair().unwrap();
        let (extra, mut closed) = UnixStream::pair().unwrap();
        let fds = [first.into_raw_fd(), -1, extra.into_raw_fd()];
        // SAFETY: data is aligned and points into ControlBuffer with room for fds.
        unsafe { ptr::copy_nonoverlapping(fds.as_ptr(), data, fds.len()) };
        assert!(extract_cmsg_fd(&msg).is_none());
        // SAFETY: No borrowed header remains live after the previous extraction.
        unsafe { (*cmsg).cmsg_len = base + size_of_val(&fds) };
        let kept = extract_cmsg_fd(&msg).unwrap();
        assert_eq!(kept.as_raw_fd(), fds[0]);
        let timeout = Some(Duration::from_millis(500));
        closed.set_read_timeout(timeout).unwrap();
        assert_eq!(closed.read(&mut [0]).unwrap(), 0);
        drop(kept);
        peer.set_read_timeout(timeout).unwrap();
        assert_eq!(peer.read(&mut [0]).unwrap(), 0);
    }

    #[test]
    fn oversized_success_payload_is_not_a_timeout() {
        let (mut server, mut client) = UnixStream::pair().unwrap();
        let mut hdr = [0; RESP_SIZE];
        hdr[..4].copy_from_slice(&XSIM_MVH_MAGIC.to_le_bytes());
        hdr[28..].copy_from_slice(&65_u32.to_le_bytes());
        server.write_all(&hdr).unwrap();
        server.write_all(&[0; 65]).unwrap();
        assert!(
            recv_mvh_resp(&mut client)
                .unwrap_err()
                .contains("65 exceeds 64")
        );
    }

    #[test]
    fn decodes_desc_and_receives_scm_rights_with_matching_dev_ino() {
        // SAFETY: valid static NUL-terminated name and `MFD_CLOEXEC` flag.
        let mem_raw =
            unsafe { libc::memfd_create(c"xsim-dmabuf-test".as_ptr(), libc::MFD_CLOEXEC) };
        assert!(mem_raw >= 0);
        // SAFETY: `mem_raw` is a fresh owned file descriptor from `memfd_create`.
        let backing_owned = unsafe { OwnedFd::from_raw_fd(mem_raw) };
        let (exp_dev, exp_ino) = stat_fd_dev_ino(&backing_owned).unwrap();

        let (server, mut client) = UnixStream::pair().unwrap();
        let mut hdr = [0_u8; RESP_SIZE];
        hdr[0..4].copy_from_slice(&XSIM_MVH_MAGIC.to_le_bytes());
        hdr[24..28].copy_from_slice(&FLAG_HAS_DMABUF_FD.to_le_bytes());
        hdr[28..32].copy_from_slice(&(u32::try_from(DMABUF_DESC_LEN).unwrap()).to_le_bytes());

        let mut payload = [0_u8; DMABUF_DESC_LEN];
        payload[0..8].copy_from_slice(&9_u64.to_le_bytes());
        payload[8..12].copy_from_slice(&1170_u32.to_le_bytes());
        payload[12..16].copy_from_slice(&2532_u32.to_le_bytes());
        payload[16..20].copy_from_slice(&4864_u32.to_le_bytes());
        payload[20..24].copy_from_slice(&0x4247_5241_u32.to_le_bytes());
        payload[24..32].copy_from_slice(&0_u64.to_le_bytes());
        payload[32..40].copy_from_slice(&(12_315_648_u64).to_le_bytes());
        payload[40..48].copy_from_slice(&0_u64.to_le_bytes());
        payload[48..52].copy_from_slice(&3_u32.to_le_bytes());
        payload[52..56].copy_from_slice(&1_u32.to_le_bytes());
        payload[56..64].copy_from_slice(&u64::MAX.to_le_bytes());

        send_resp_with_fd_test(&server, &hdr, backing_owned.as_raw_fd(), &payload);
        let (got_hdr, got_fd, got_payload, got_len) = recv_mvh_resp(&mut client).unwrap();
        let WaitNext::Frame(parsed) = handle_dmabuf_resp(
            &got_hdr,
            got_fd,
            got_payload.get(..got_len).unwrap_or_default(),
            5,
            42,
        )
        .unwrap() else {
            panic!("expected exported frame")
        };
        assert_eq!(parsed.stream_id, 42);
        assert_eq!(parsed.desc.canvas_id, u64::MAX);
        assert_eq!(parsed.desc.seq, 9);
        assert_eq!(parsed.desc.width, 1170);
        assert_eq!(parsed.desc.height, 2532);
        assert_eq!(parsed.desc.stride, 4864);
        assert_eq!(parsed.desc.drm_modifier, 0);
        assert_eq!((parsed.dev, parsed.ino), (exp_dev, exp_ino));
    }

    #[test]
    fn descriptor_requires_canvas_id_only_for_exported_frames() {
        let mut payload = [0; DMABUF_DESC_LEN];
        assert!(DmaBufFrameDesc::decode(&payload).is_ok());
        assert!(DmaBufFrameDesc::decode(&payload[..56]).is_err());
        payload[52] = 1;
        assert!(DmaBufFrameDesc::decode(&payload).is_err());
    }

    #[test]
    fn stream_generation_changes_on_display_switch_and_disconnect() {
        let mut client = DmaBufClient::new(PathBuf::from("/unused"));
        let first = client.stream_id(0).unwrap();
        assert_eq!(first, client.stream_id(0).unwrap());
        assert_ne!(first, client.stream_id(1).unwrap());
        let second = client.stream_id(0).unwrap();
        assert_ne!(first, second);
        let (server, socket) = UnixStream::pair().unwrap();
        client.stream = Some(socket);
        drop(server);
        assert!(client.poll_latest(0).unwrap().is_none());
        assert_ne!(second, client.stream_id(0).unwrap());
    }

    #[test]
    fn private_canvas_advances_wait_cursor_and_restart_disconnects() {
        let mut hdr = [0; RESP_SIZE];
        hdr[..4].copy_from_slice(&XSIM_MVH_MAGIC.to_le_bytes());
        let mut payload = [0; DMABUF_DESC_LEN];
        payload[..8].copy_from_slice(&9_u64.to_le_bytes());
        let next = |cursor| handle_dmabuf_resp(&hdr, None, &payload, cursor, 7).unwrap();
        assert!(matches!(
            next(8),
            WaitNext::NoExport {
                seq: 9,
                stream_id: 7
            }
        ));
        assert!(matches!(next(9), WaitNext::Timeout));
        assert!(matches!(next(10), WaitNext::Disconnected));
    }

    #[test]
    fn wait_next_encodes_min_seq_and_wait_ms() {
        let (mut server, client_stream) = UnixStream::pair().unwrap();
        let worker = std::thread::spawn(move || {
            let mut req = [0_u8; REQ_SIZE];
            server.read_exact(&mut req).unwrap();
            assert_eq!(req.get(8..16), Some(&77_u64.to_le_bytes()[..]));
            assert_eq!(req.get(16..24), Some(&42_u64.to_le_bytes()[..]));
            assert_eq!(req.get(24..32), Some(&200_u64.to_le_bytes()[..]));
            assert_eq!(req.get(32..40), Some(&3_u64.to_le_bytes()[..]));
            let mut resp = [0_u8; RESP_SIZE];
            resp[0..4].copy_from_slice(&XSIM_MVH_MAGIC.to_le_bytes());
            resp[8..16].copy_from_slice(&42_u64.to_le_bytes());
            server.write_all(&resp).unwrap();
        });
        let mut client = DmaBufClient {
            socket_path: PathBuf::from("/unused"),
            client_scope: 77,
            stream: Some(client_stream),
            route: None,
            last_connect_attempt: None,
        };
        assert!(client.wait_next_display(42, 350, 3).unwrap().is_none());
        worker.join().unwrap();
    }
}
