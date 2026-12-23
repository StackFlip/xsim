//! Unix-domain socket `XMV1` wire codec, `SCM_RIGHTS` FD passing, and shared `mmap` ownership.

use std::fmt;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;

pub const MVH_MAGIC: u32 = 0x3156_4d58;

pub const OP_PING: u32 = 0;
pub const OP_NEW_PROCESS: u32 = 1;
pub const OP_RELEASE_PROCESS: u32 = 2;
pub const OP_NEW_BUFFER: u32 = 3;
pub const OP_NEW_COMMAND_QUEUE: u32 = 4;
pub const OP_DELETE_OBJECT: u32 = 5;
pub const OP_COMPUTE_INFO: u32 = 6;
pub const OP_NEW_TEXTURE: u32 = 7;
pub const OP_NEW_SAMPLER: u32 = 8;
pub const OP_NEW_DEPTH_STENCIL: u32 = 9;
pub const OP_NEW_FUNCTION: u32 = 10;
pub const OP_REPLACE_REGION: u32 = 11;
pub const OP_GET_BYTES: u32 = 12;
pub const OP_NEW_RENDER_PIPELINE: u32 = 13;
pub const OP_NEW_TEXTURE_VIEW: u32 = 14;
pub const OP_SYNC_BUFFER: u32 = 15;
pub const OP_SUBMIT_COMMAND_BUFFER: u32 = 16;
pub const OP_TEXTURE_ALIGNMENT: u32 = 17;
pub const OP_NEW_COMPUTE_PIPELINE: u32 = 18;
pub const OP_NEW_TEXTURE_VIEW_EX: u32 = 19;
pub const OP_NEW_FENCE: u32 = 20;
pub const OP_PRESENT_IOSURFACE: u32 = 21;
pub const OP_GET_PRESENTED_DMABUF: u32 = 22;
pub const OP_READBACK_IOSURFACE: u32 = 23;
pub const OP_SYNC_BUFFERS_BATCH: u32 = 24;
pub const OP_SET_CLIENT_SCOPE: u32 = 25;
pub const OP_BIND_DEVICE_ENDPOINT: u32 = 26;
pub const OP_UNBIND_DEVICE_ENDPOINT: u32 = 27;
pub const OP_RELEASE_IOSURFACE: u32 = 28;

pub const WRITTEN_LAZY_GPU_BIT: u32 = 0x8000_0000;
pub const WRITTEN_SHMEM_BUF_BIT: u32 = 0x4000_0000;
pub const WRITTEN_HOST_IMPORTED_BIT: u32 = 0x2000_0000;

pub const FLAG_HAS_SHMEM_FD: u32 = 1;
pub const FLAG_INLINE_BYTES: u32 = 2;
pub const FLAG_HAS_DMABUF_FD: u32 = 4;
pub const FLAG_ASYNC_SHMEM_WRITEBACK: u32 = 8;
pub const FLAG_SYNC_TO_SHMEM: u32 = 16;

pub const MAX_INLINE_BYTES: u32 = 64 * 1024 * 1024;
pub const MAX_RESP_PAYLOAD: usize = MAX_INLINE_BYTES as usize;
pub const MAX_ERR_MSG_BYTES: usize = 4096;

pub const REQ_SIZE: usize = 48;
pub const RESP_SIZE: usize = 32;

/// Fixed 48-byte `XMV1` RPC request header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MvhReq {
    pub magic: u32,
    pub op: u32,
    pub process_ref: u64,
    pub arg0: u64,
    pub arg1: u64,
    pub arg2: u64,
    pub flags: u32,
    pub payload_len: u32,
}

impl MvhReq {
    /// Encode this request header into a 48-byte little-endian frame.
    #[cfg(test)]
    #[must_use]
    pub const fn encode(self) -> [u8; REQ_SIZE] {
        let [m0, m1, m2, m3] = self.magic.to_le_bytes();
        let [o0, o1, o2, o3] = self.op.to_le_bytes();
        let [p0, p1, p2, p3, p4, p5, p6, p7] = self.process_ref.to_le_bytes();
        let [a00, a01, a02, a03, a04, a05, a06, a07] = self.arg0.to_le_bytes();
        let [a10, a11, a12, a13, a14, a15, a16, a17] = self.arg1.to_le_bytes();
        let [a20, a21, a22, a23, a24, a25, a26, a27] = self.arg2.to_le_bytes();
        let [f0, f1, f2, f3] = self.flags.to_le_bytes();
        let [l0, l1, l2, l3] = self.payload_len.to_le_bytes();
        [
            m0, m1, m2, m3, o0, o1, o2, o3, p0, p1, p2, p3, p4, p5, p6, p7, a00, a01, a02, a03,
            a04, a05, a06, a07, a10, a11, a12, a13, a14, a15, a16, a17, a20, a21, a22, a23, a24,
            a25, a26, a27, f0, f1, f2, f3, l0, l1, l2, l3,
        ]
    }

    /// Decode a 48-byte little-endian request header.
    #[must_use]
    pub const fn decode(buf: &[u8; REQ_SIZE]) -> Self {
        let &[
            m0,
            m1,
            m2,
            m3,
            o0,
            o1,
            o2,
            o3,
            p0,
            p1,
            p2,
            p3,
            p4,
            p5,
            p6,
            p7,
            a00,
            a01,
            a02,
            a03,
            a04,
            a05,
            a06,
            a07,
            a10,
            a11,
            a12,
            a13,
            a14,
            a15,
            a16,
            a17,
            a20,
            a21,
            a22,
            a23,
            a24,
            a25,
            a26,
            a27,
            f0,
            f1,
            f2,
            f3,
            l0,
            l1,
            l2,
            l3,
        ] = buf;
        Self {
            magic: u32::from_le_bytes([m0, m1, m2, m3]),
            op: u32::from_le_bytes([o0, o1, o2, o3]),
            process_ref: u64::from_le_bytes([p0, p1, p2, p3, p4, p5, p6, p7]),
            arg0: u64::from_le_bytes([a00, a01, a02, a03, a04, a05, a06, a07]),
            arg1: u64::from_le_bytes([a10, a11, a12, a13, a14, a15, a16, a17]),
            arg2: u64::from_le_bytes([a20, a21, a22, a23, a24, a25, a26, a27]),
            flags: u32::from_le_bytes([f0, f1, f2, f3]),
            payload_len: u32::from_le_bytes([l0, l1, l2, l3]),
        }
    }
}

/// Fixed 32-byte `XMV1` RPC response header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MvhResp {
    pub magic: u32,
    pub status: u32,
    pub value0: u64,
    pub value1: u64,
    pub flags: u32,
    pub payload_len: u32,
}

impl MvhResp {
    /// Construct a success header with no payload.
    #[must_use]
    pub const fn ok(value0: u64, value1: u64) -> Self {
        Self {
            magic: MVH_MAGIC,
            status: 0,
            value0,
            value1,
            flags: 0,
            payload_len: 0,
        }
    }

    /// Construct a success header paired with a response payload byte length.
    #[must_use]
    pub const fn ok_payload(value0: u64, value1: u64, payload_len: u32) -> Self {
        Self {
            magic: MVH_MAGIC,
            status: 0,
            value0,
            value1,
            flags: 0,
            payload_len,
        }
    }

    /// Construct an error response carrying at most `MAX_ERR_MSG_BYTES` UTF-8 bytes.
    #[must_use]
    pub fn err(status: u32, msg: &str) -> (Self, Vec<u8>) {
        let payload = truncate_utf8(msg, MAX_ERR_MSG_BYTES).to_vec();
        let payload_len = u32::try_from(payload.len()).unwrap_or(u32::MAX);
        let resp = Self {
            magic: MVH_MAGIC,
            status: if status == 0 { 1 } else { status },
            value0: 0,
            value1: 0,
            flags: 0,
            payload_len,
        };
        (resp, payload)
    }

    /// Encode this response header into a 32-byte little-endian frame.
    #[must_use]
    pub const fn encode(self) -> [u8; RESP_SIZE] {
        let [m0, m1, m2, m3] = self.magic.to_le_bytes();
        let [s0, s1, s2, s3] = self.status.to_le_bytes();
        let [v00, v01, v02, v03, v04, v05, v06, v07] = self.value0.to_le_bytes();
        let [v10, v11, v12, v13, v14, v15, v16, v17] = self.value1.to_le_bytes();
        let [f0, f1, f2, f3] = self.flags.to_le_bytes();
        let [l0, l1, l2, l3] = self.payload_len.to_le_bytes();
        [
            m0, m1, m2, m3, s0, s1, s2, s3, v00, v01, v02, v03, v04, v05, v06, v07, v10, v11, v12,
            v13, v14, v15, v16, v17, f0, f1, f2, f3, l0, l1, l2, l3,
        ]
    }

    /// Decode a 32-byte little-endian response header.
    #[cfg(test)]
    #[must_use]
    pub const fn decode(buf: &[u8; RESP_SIZE]) -> Self {
        let &[
            m0,
            m1,
            m2,
            m3,
            s0,
            s1,
            s2,
            s3,
            v00,
            v01,
            v02,
            v03,
            v04,
            v05,
            v06,
            v07,
            v10,
            v11,
            v12,
            v13,
            v14,
            v15,
            v16,
            v17,
            f0,
            f1,
            f2,
            f3,
            l0,
            l1,
            l2,
            l3,
        ] = buf;
        Self {
            magic: u32::from_le_bytes([m0, m1, m2, m3]),
            status: u32::from_le_bytes([s0, s1, s2, s3]),
            value0: u64::from_le_bytes([v00, v01, v02, v03, v04, v05, v06, v07]),
            value1: u64::from_le_bytes([v10, v11, v12, v13, v14, v15, v16, v17]),
            flags: u32::from_le_bytes([f0, f1, f2, f3]),
            payload_len: u32::from_le_bytes([l0, l1, l2, l3]),
        }
    }
}

fn truncate_utf8(s: &str, max_bytes: usize) -> &[u8] {
    if s.len() <= max_bytes {
        return s.as_bytes();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s.as_bytes().get(..end).unwrap_or(&[])
}

#[repr(C)]
struct AlignedCmsgBuf<const N: usize> {
    _align: [libc::cmsghdr; 0],
    bytes: [u8; N],
}

impl<const N: usize> AlignedCmsgBuf<N> {
    const fn zeroed() -> Self {
        Self {
            _align: [],
            bytes: [0u8; N],
        }
    }
}

/// # Safety
/// `cmsg` must point to a valid `SCM_RIGHTS` control message within an initialized `msghdr`.
unsafe fn push_cmsg_rights_fds(cmsg: *const libc::cmsghdr, hdr_len: usize, fds: &mut Vec<OwnedFd>) {
    // SAFETY: Caller guarantees `cmsg` points to an initialized `cmsghdr`.
    let cmsg_len = unsafe { (*cmsg).cmsg_len };
    if cmsg_len < hdr_len {
        return;
    }
    let fd_count = (cmsg_len - hdr_len) / size_of::<RawFd>();
    // SAFETY: `cmsg` holds at least `fd_count * size_of::<RawFd>()` payload bytes.
    let data_ptr = unsafe { libc::CMSG_DATA(cmsg) };
    for idx in 0..fd_count {
        let mut raw_fd: RawFd = -1;
        // SAFETY: `idx * size_of::<RawFd>()` stays within the `cmsg` payload bounds.
        let src_ptr = unsafe { data_ptr.add(idx * size_of::<RawFd>()) };
        // SAFETY: `src_ptr` is valid for `size_of::<RawFd>()` bytes and disjoint from `raw_fd`.
        unsafe {
            std::ptr::copy_nonoverlapping(
                src_ptr,
                (&raw mut raw_fd).cast::<u8>(),
                size_of::<RawFd>(),
            );
        }
        if raw_fd >= 0 {
            // SAFETY: Kernel transferred ownership of `raw_fd` via `SCM_RIGHTS`.
            fds.push(unsafe { OwnedFd::from_raw_fd(raw_fd) });
        }
    }
}

/// # Safety
/// `msg` and its control buffer must have been populated by `libc::recvmsg`.
unsafe fn extract_scm_rights_fds(msg: &libc::msghdr) -> Vec<OwnedFd> {
    let mut fds = Vec::new();
    // SAFETY: `CMSG_LEN(0)` has no preconditions.
    let raw_hdr_len = unsafe { libc::CMSG_LEN(0) };
    let hdr_len = usize::try_from(raw_hdr_len).unwrap_or(0);
    // SAFETY: Caller guarantees `msg` and `msg.msg_control` were initialized by `recvmsg`.
    let mut cmsg = unsafe { libc::CMSG_FIRSTHDR(msg) };
    while !cmsg.is_null() {
        // SAFETY: `CMSG_FIRSTHDR`/`CMSG_NXTHDR` return aligned pointers within `msg_control`.
        let hdr = unsafe { *cmsg };
        if hdr.cmsg_level == libc::SOL_SOCKET && hdr.cmsg_type == libc::SCM_RIGHTS {
            // SAFETY: `cmsg` is an aligned `SCM_RIGHTS` control message within `msg_control`.
            unsafe { push_cmsg_rights_fds(cmsg, hdr_len, &mut fds) };
        }
        // SAFETY: Advancing within the valid control buffer.
        cmsg = unsafe { libc::CMSG_NXTHDR(msg, cmsg) };
    }
    fds
}

fn recv_hdr_and_fds(
    stream: &mut UnixStream,
    hdr_buf: &mut [u8; REQ_SIZE],
) -> io::Result<(usize, libc::c_int, Vec<OwnedFd>)> {
    let mut cmsg_buf = AlignedCmsgBuf::<256>::zeroed();
    let mut iov = libc::iovec {
        iov_base: hdr_buf.as_mut_ptr().cast::<libc::c_void>(),
        iov_len: hdr_buf.len(),
    };

    loop {
        cmsg_buf.bytes.fill(0);
        // SAFETY: `libc::msghdr` is POD; zero-initialization sets padding safely.
        let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
        msg.msg_iov = &raw mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = cmsg_buf.bytes.as_mut_ptr().cast::<libc::c_void>();
        msg.msg_controllen = cmsg_buf.bytes.len();

        // SAFETY: `stream` is open and `msg` points to stack buffers alive across `recvmsg`.
        let n = unsafe { libc::recvmsg(stream.as_raw_fd(), &raw mut msg, libc::MSG_CMSG_CLOEXEC) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        // SAFETY: `msg` was just filled by `recvmsg`.
        let fds = unsafe { extract_scm_rights_fds(&msg) };
        let first_n = usize::try_from(n).unwrap_or(0);
        return Ok((first_n, msg.msg_flags, fds));
    }
}

/// Decoded `XMV1` request tuple: header, optional `SCM_RIGHTS` fd, and inline payload.
#[cfg(test)]
pub type DecodedReq = (MvhReq, Option<OwnedFd>, Vec<u8>);

/// Receive one `XMV1` request header, optional `SCM_RIGHTS` fd, and inline payload into `payload`.
/// Returns `Ok(None)` on clean EOF before any header byte is read.
///
/// # Errors
/// Returns `io::Error` on socket failure, malformed header magic/length, or truncated ancillary data.
///
/// A read timeout before the first byte is returned as is. Once a request has begun, a read timeout
/// only checks `stopped`: a busy machine can pause the sender between two parts of a request for
/// seconds, and closing the connection would destroy every GPU object it owns.
pub fn recv_req_into(
    stream: &mut UnixStream,
    payload: &mut Vec<u8>,
    stopped: &dyn Fn() -> bool,
) -> io::Result<Option<(MvhReq, Option<OwnedFd>)>> {
    let mut hdr_buf = [0u8; REQ_SIZE];
    let (first_n, msg_flags, mut owned_fds) = recv_hdr_and_fds(stream, &mut hdr_buf)?;
    let mut first_fd = if owned_fds.is_empty() {
        None
    } else {
        Some(owned_fds.remove(0))
    };
    drop(owned_fds);

    if first_n == 0 {
        drop(first_fd);
        return Ok(None);
    }
    if (msg_flags & libc::MSG_CTRUNC) != 0 {
        drop(first_fd);
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "SCM_RIGHTS ancillary data truncated",
        ));
    }
    if let Some(rest) = hdr_buf.get_mut(first_n..)
        && !rest.is_empty()
    {
        read_exact_mid_frame(stream, rest, stopped)?;
    }

    let req = MvhReq::decode(&hdr_buf);
    if req.magic != MVH_MAGIC {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid MVH magic: 0x{:08x}", req.magic),
        ));
    }
    if req.payload_len > MAX_INLINE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "payload_len {} exceeds MAX_INLINE_BYTES ({MAX_INLINE_BYTES})",
                req.payload_len
            ),
        ));
    }
    let expects_fd = (req.flags & (FLAG_HAS_SHMEM_FD | FLAG_HAS_DMABUF_FD)) != 0;
    if expects_fd && first_fd.is_none() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "request FD flag set without received file descriptor",
        ));
    }
    if !expects_fd {
        drop(first_fd.take());
    }

    payload.resize(req.payload_len as usize, 0);
    if !payload.is_empty() {
        read_exact_mid_frame(stream, payload, stopped)?;
    }
    Ok(Some((req, first_fd)))
}

/// Receive one `XMV1` request header, optional `SCM_RIGHTS` fd, and optional inline payload.
/// Returns `Ok(None)` on clean EOF before any header byte is read.
///
/// # Errors
/// Returns `io::Error` on socket failure, malformed header magic/length, or truncated ancillary data.
#[cfg(test)]
pub fn recv_req(stream: &mut UnixStream) -> io::Result<Option<DecodedReq>> {
    let mut payload = Vec::new();
    match recv_req_into(stream, &mut payload, &|| false)? {
        Some((req, fd)) => Ok(Some((req, fd, payload))),
        None => Ok(None),
    }
}

fn read_exact_mid_frame(
    stream: &mut UnixStream,
    mut buf: &mut [u8],
    stopped: &dyn Fn() -> bool,
) -> io::Result<()> {
    while !buf.is_empty() {
        match stream.read(buf) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "client closed the connection inside a request",
                ));
            }
            Ok(n) => buf = buf.get_mut(n..).unwrap_or_default(),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                if stopped() {
                    return Err(io::Error::other("server stopped inside a request"));
                }
            }
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

/// Write an `MvhResp` header, optional `SCM_RIGHTS` fd, and optional payload bytes to `stream`.
///
/// # Errors
/// Returns `io::Error` if `payload` exceeds `MAX_RESP_PAYLOAD` or writing fails.
pub fn send_resp_with_fd(
    stream: &mut UnixStream,
    resp: &MvhResp,
    payload: &[u8],
    fd: Option<RawFd>,
) -> io::Result<()> {
    let Ok(payload_len) = u32::try_from(payload.len()) else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("response payload length {} exceeds u32::MAX", payload.len()),
        ));
    };
    if payload.len() > MAX_RESP_PAYLOAD {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "response payload length {} exceeds MAX_RESP_PAYLOAD ({MAX_RESP_PAYLOAD})",
                payload.len()
            ),
        ));
    }
    let mut header = *resp;
    header.payload_len = payload_len;
    if fd.is_some() {
        header.flags |= FLAG_HAS_DMABUF_FD;
    } else {
        header.flags &= !FLAG_HAS_DMABUF_FD;
    }
    let hdr_bytes = header.encode();
    if let Some(raw_fd) = fd {
        send_hdr_with_fd(stream, &hdr_bytes, raw_fd)?;
        if !payload.is_empty() {
            stream.write_all(payload)?;
        }
    } else if payload.is_empty() {
        stream.write_all(&hdr_bytes)?;
    } else {
        write_all_vectored_pair(stream, &hdr_bytes, payload)?;
    }
    Ok(())
}

fn write_all_vectored_pair(stream: &mut UnixStream, a: &[u8], b: &[u8]) -> io::Result<()> {
    let mut off_a = 0usize;
    let mut off_b = 0usize;
    while off_a < a.len() || off_b < b.len() {
        let mut iovs = [io::IoSlice::new(&[]), io::IoSlice::new(&[])];
        let mut count = 0usize;
        if let Some(sa) = a.get(off_a..)
            && !sa.is_empty()
        {
            if let Some(slot) = iovs.get_mut(count) {
                *slot = io::IoSlice::new(sa);
            }
            count += 1;
        }
        if let Some(sb) = b.get(off_b..)
            && !sb.is_empty()
        {
            if let Some(slot) = iovs.get_mut(count) {
                *slot = io::IoSlice::new(sb);
            }
            count += 1;
        }
        let Some(active) = iovs.get(..count) else {
            break;
        };
        let written = match stream.write_vectored(active) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "failed to write whole vectored response",
                ));
            }
            Ok(n) => n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        };
        let rem_a = a.len().saturating_sub(off_a);
        let take_a = written.min(rem_a);
        off_a += take_a;
        off_b += written.saturating_sub(take_a);
    }
    Ok(())
}

/// Write an `MvhResp` header and optional payload bytes to `stream`.
///
/// # Errors
/// Returns `io::Error` if `payload` exceeds `MAX_RESP_PAYLOAD` or writing fails.
pub fn send_resp(stream: &mut UnixStream, resp: &MvhResp, payload: &[u8]) -> io::Result<()> {
    send_resp_with_fd(stream, resp, payload, None)
}

fn send_hdr_with_fd(
    stream: &UnixStream,
    hdr_bytes: &[u8; RESP_SIZE],
    raw_fd: RawFd,
) -> io::Result<()> {
    let mut iov = libc::iovec {
        iov_base: hdr_bytes.as_ptr().cast::<libc::c_void>().cast_mut(),
        iov_len: hdr_bytes.len(),
    };
    let mut cmsg_buf = AlignedCmsgBuf::<64>::zeroed();
    // SAFETY: `libc::msghdr` is C POD; zeroing initializes padding cleanly.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &raw mut iov;
    msg.msg_iovlen = 1;
    let data_bytes = u32::try_from(size_of::<RawFd>()).unwrap_or(4);
    msg.msg_control = cmsg_buf.bytes.as_mut_ptr().cast::<libc::c_void>();
    // SAFETY: `CMSG_SPACE` accepts a constant `RawFd` byte size.
    let space = unsafe { libc::CMSG_SPACE(data_bytes) };
    msg.msg_controllen = usize::try_from(space).unwrap_or(0);
    // SAFETY: `msg` holds `AlignedCmsgBuf::<64>` with valid length.
    let cmsg = unsafe { libc::CMSG_FIRSTHDR(&raw const msg) };
    if cmsg.is_null() {
        return Err(io::Error::other("CMSG_FIRSTHDR returned null"));
    }
    // SAFETY: `CMSG_LEN` takes valid small `RawFd` byte size.
    let cmsg_len = unsafe { libc::CMSG_LEN(data_bytes) };
    // SAFETY: `cmsg` points within `AlignedCmsgBuf` storage.
    let mut chdr = unsafe { *cmsg };
    chdr.cmsg_level = libc::SOL_SOCKET;
    chdr.cmsg_type = libc::SCM_RIGHTS;
    chdr.cmsg_len = usize::try_from(cmsg_len).unwrap_or(0);
    // SAFETY: `cmsg` is valid aligned writable `cmsghdr` storage.
    unsafe { *cmsg = chdr };
    // SAFETY: `cmsg` has at least `size_of::<RawFd>()` payload bytes.
    let data_ptr = unsafe { libc::CMSG_DATA(cmsg) };
    // SAFETY: `data_ptr` is valid for `size_of::<RawFd>()` bytes disjoint from `raw_fd`.
    unsafe {
        std::ptr::copy_nonoverlapping(
            (&raw const raw_fd).cast::<u8>(),
            data_ptr,
            size_of::<RawFd>(),
        );
    }
    // SAFETY: `stream` is open and `msg` points to stack buffers valid for `sendmsg`.
    let n = unsafe { libc::sendmsg(stream.as_raw_fd(), &raw const msg, 0) };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    if usize::try_from(n).unwrap_or(0) != hdr_bytes.len() {
        return Err(io::Error::new(
            io::ErrorKind::WriteZero,
            "short sendmsg writing response header",
        ));
    }
    Ok(())
}

/// RAII wrapper around a shared `mmap` region backed by a guest shmem fd.
pub struct MmapShared {
    ptr: *mut libc::c_void,
    len: usize,
    map_len: usize,
}

impl fmt::Debug for MmapShared {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MmapShared")
            .field("len", &self.len)
            .field("map_len", &self.map_len)
            .finish_non_exhaustive()
    }
}

// SAFETY: `MmapShared` exclusively owns the `mmap` range and `munmap` is safe from any thread.
unsafe impl Send for MmapShared {}
// SAFETY: `&MmapShared` only permits immutable slice reads or passing the fixed page-aligned base
// pointer into synchronized Vulkan host-memory imports; mutable slices still require `&mut self`.
unsafe impl Sync for MmapShared {}

fn query_page_size_and_stat(fd: &OwnedFd, label: &str) -> Result<(u64, libc::stat), String> {
    // SAFETY: `sysconf(_SC_PAGESIZE)` has no preconditions.
    let raw_page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    let Ok(page_size) = u64::try_from(raw_page) else {
        return Err("failed to query system page size".to_owned());
    };
    if page_size == 0 {
        return Err("system page size reported as zero".to_owned());
    }
    // SAFETY: `st` is zero-initialized POD and `fd` is open.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `fd` is open and `&raw mut st` is a valid stat output buffer.
    if unsafe { libc::fstat(fd.as_raw_fd(), &raw mut st) } != 0 {
        return Err(format!(
            "fstat({label} fd) failed: {}",
            io::Error::last_os_error()
        ));
    }
    Ok((page_size, st))
}

fn align_mmap_len(usable_u64: u64, page_size: u64, label: &str) -> Result<(usize, usize), String> {
    let map_len_u64 = usable_u64
        .checked_next_multiple_of(page_size)
        .ok_or_else(|| format!("{label} size {usable_u64} overflows page alignment"))?;
    let usable_len = usize::try_from(usable_u64)
        .map_err(|_| format!("{label} usable size {usable_u64} exceeds usize"))?;
    let map_len = usize::try_from(map_len_u64)
        .map_err(|_| format!("{label} map size {map_len_u64} exceeds usize"))?;
    if isize::try_from(map_len).is_err() {
        return Err(format!("{label} map size {map_len} exceeds isize::MAX"));
    }
    Ok((usable_len, map_len))
}

fn mmap_fd_region(
    fd: &OwnedFd,
    map_len: usize,
    prot: libc::c_int,
    flags: libc::c_int,
    label: &str,
) -> Result<*mut libc::c_void, String> {
    // SAFETY: `fd` is valid, `map_len` is positive and page-aligned, and offset is 0.
    let ptr = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            map_len,
            prot,
            flags,
            fd.as_raw_fd(),
            0,
        )
    };
    if ptr == libc::MAP_FAILED || ptr.is_null() {
        return Err(format!(
            "mmap({label} len={map_len}) failed: {}",
            io::Error::last_os_error()
        ));
    }
    Ok(ptr)
}

fn munmap_region(ptr: *mut libc::c_void, map_len: usize) {
    if !ptr.is_null() && map_len > 0 {
        // SAFETY: `ptr` and `map_len` came directly from `mmap_fd_region`.
        unsafe {
            libc::munmap(ptr, map_len);
        }
    }
}

fn compute_shmem_usable_len(
    fd: &OwnedFd,
    mapped_len_hint: u64,
    length: u64,
) -> Result<(usize, usize), String> {
    let (page_size, st) = query_page_size_and_stat(fd, "shmem")?;
    let usable_u64 = if st.st_size > 0 {
        let backing = u64::try_from(st.st_size).unwrap_or(0);
        if mapped_len_hint > 0 {
            if mapped_len_hint > backing {
                return Err(format!(
                    "shmem mapped_len_hint ({mapped_len_hint}) exceeds backing st_size ({backing})"
                ));
            }
            mapped_len_hint
        } else {
            backing
        }
    } else {
        if (st.st_mode & libc::S_IFMT) == libc::S_IFREG {
            return Err("shmem regular file fd has zero st_size".to_owned());
        }
        mapped_len_hint.max(length)
    };
    if usable_u64 == 0 || usable_u64 < length {
        return Err(format!(
            "shmem usable size ({usable_u64}) invalid for requested length ({length})"
        ));
    }
    align_mmap_len(usable_u64, page_size, "shmem")
}

fn compute_readonly_shmem_len(
    fd: &OwnedFd,
    offset: u64,
    byte_len: u64,
) -> Result<(usize, usize), String> {
    if byte_len == 0 {
        return Err("readonly shmem byte_len must be non-zero".to_owned());
    }
    let end = offset
        .checked_add(byte_len)
        .ok_or_else(|| "readonly shmem offset + byte_len overflow".to_owned())?;
    let (page_size, st) = query_page_size_and_stat(fd, "readonly shmem")?;
    if st.st_size <= 0 {
        return Err("readonly shmem fd has zero or negative st_size".to_owned());
    }
    let backing = u64::try_from(st.st_size)
        .map_err(|_| "readonly shmem backing st_size invalid".to_owned())?;
    if end > backing {
        return Err(format!(
            "readonly shmem range {offset}..{end} exceeds backing st_size ({backing})"
        ));
    }
    align_mmap_len(end, page_size, "readonly shmem")
}

impl MmapShared {
    /// Map an `OwnedFd` read/write `MAP_SHARED`.
    ///
    /// # Errors
    /// Returns an explanatory error if `fstat`, bounds checks, page alignment, or `mmap` fails.
    pub fn open(fd: &OwnedFd, mapped_len_hint: u64, length: u64) -> Result<Self, String> {
        let (usable_len, map_len) = compute_shmem_usable_len(fd, mapped_len_hint, length)?;
        let ptr = mmap_fd_region(
            fd,
            map_len,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            "shmem",
        )?;
        Ok(Self {
            ptr,
            len: usable_len,
            map_len,
        })
    }

    #[must_use]
    pub const fn len(&self) -> usize {
        self.len
    }

    #[expect(
        dead_code,
        reason = "paired with MmapShared::len for clippy::len_without_is_empty"
    )]
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[must_use]
    pub const fn as_non_null(&self) -> Option<std::ptr::NonNull<u8>> {
        std::ptr::NonNull::new(self.ptr.cast::<u8>())
    }

    #[must_use]
    pub fn as_slice(&self) -> &[u8] {
        // SAFETY: `self.ptr` was returned by `mmap(..., self.map_len, ...)` and `self.len <= self.map_len`.
        unsafe { std::slice::from_raw_parts(self.ptr.cast::<u8>(), self.len) }
    }

    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: `self.ptr` is mapped `PROT_READ | PROT_WRITE` and `self` is uniquely borrowed.
        unsafe { std::slice::from_raw_parts_mut(self.ptr.cast::<u8>(), self.len) }
    }
}

impl Drop for MmapShared {
    fn drop(&mut self) {
        munmap_region(self.ptr, self.map_len);
    }
}

/// RAII wrapper around a read-only `MAP_SHARED` `mmap` region backed by a shmem fd.
pub struct MmapReadOnly {
    ptr: *mut libc::c_void,
    len: usize,
    map_len: usize,
}

impl fmt::Debug for MmapReadOnly {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MmapReadOnly")
            .field("len", &self.len)
            .field("map_len", &self.map_len)
            .finish_non_exhaustive()
    }
}

// SAFETY: `MmapReadOnly` exclusively owns its read-only `mmap` range and `munmap` is safe from any thread.
unsafe impl Send for MmapReadOnly {}
// SAFETY: `MmapReadOnly` only exposes shared read-only (`&[u8]`) access to its immutable `PROT_READ` mapping.
unsafe impl Sync for MmapReadOnly {}

impl MmapReadOnly {
    /// Query `(st_dev, st_ino)` identity for cache validation of a shmem file descriptor.
    ///
    /// # Errors
    /// Returns an error if `fstat` fails.
    pub fn stat_identity(fd: &OwnedFd) -> Result<(u64, u64), String> {
        let (_, st) = query_page_size_and_stat(fd, "readonly shmem")?;
        Ok((st.st_dev, st.st_ino))
    }

    /// Map `offset + byte_len` bytes from `fd` read-only `MAP_SHARED` after verifying `st_size`.
    ///
    /// # Errors
    /// Returns an explanatory error if bounds, `fstat`, page alignment, or `mmap` fails.
    pub fn open(fd: &OwnedFd, offset: u64, byte_len: u64) -> Result<Self, String> {
        let (usable_len, map_len) = compute_readonly_shmem_len(fd, offset, byte_len)?;
        let ptr = mmap_fd_region(
            fd,
            map_len,
            libc::PROT_READ,
            libc::MAP_SHARED,
            "readonly shmem",
        )?;
        Ok(Self {
            ptr,
            len: usable_len,
            map_len,
        })
    }

    #[must_use]
    pub const fn len(&self) -> usize {
        self.len
    }

    #[expect(
        dead_code,
        reason = "paired with MmapReadOnly::len for clippy::len_without_is_empty"
    )]
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[must_use]
    pub fn as_slice(&self) -> &[u8] {
        // SAFETY: `self.ptr` was mapped `PROT_READ` for `self.map_len` bytes and `self.len <= self.map_len`.
        unsafe { std::slice::from_raw_parts(self.ptr.cast::<u8>(), self.len) }
    }
}

impl Drop for MmapReadOnly {
    fn drop(&mut self) {
        munmap_region(self.ptr, self.map_len);
    }
}

#[cfg(test)]
pub(crate) fn create_memfd_with_bytes(name: &str, data: &[u8], backing_len: usize) -> OwnedFd {
    use std::ffi::CString;

    let cname = CString::new(name).expect("valid memfd name");
    // SAFETY: valid C string and flags.
    let raw = unsafe { libc::memfd_create(cname.as_ptr(), libc::MFD_CLOEXEC) };
    assert!(
        raw >= 0,
        "memfd_create failed: {}",
        io::Error::last_os_error()
    );
    // SAFETY: `raw` is a newly created valid fd.
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    assert!(backing_len >= data.len());
    let off_len = libc::off_t::try_from(backing_len).expect("backing_len fits off_t");
    // SAFETY: `fd` is valid and `off_len` is derived from `backing_len`.
    let rc = unsafe { libc::ftruncate(fd.as_raw_fd(), off_len) };
    assert_eq!(rc, 0, "ftruncate failed: {}", io::Error::last_os_error());

    let mut written = 0usize;
    while written < data.len() {
        let off = libc::off_t::try_from(written).expect("written fits off_t");
        // SAFETY: `data` slice bounds are valid.
        let n = unsafe {
            libc::pwrite(
                fd.as_raw_fd(),
                data[written..].as_ptr().cast::<libc::c_void>(),
                data.len() - written,
                off,
            )
        };
        assert!(n > 0, "pwrite failed: {}", io::Error::last_os_error());
        written += usize::try_from(n).expect("positive pwrite length");
    }
    fd
}

#[cfg(test)]
pub(crate) fn send_req_with_fds(
    stream: &UnixStream,
    req: &MvhReq,
    fds: &[RawFd],
    payload: &[u8],
) -> io::Result<()> {
    let hdr = req.encode();
    let mut iov = libc::iovec {
        iov_base: hdr.as_ptr().cast::<libc::c_void>().cast_mut(),
        iov_len: hdr.len(),
    };
    let mut cmsg_buf = AlignedCmsgBuf::<128>::zeroed();
    // SAFETY: zero-initialized `msghdr`.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &raw mut iov;
    msg.msg_iovlen = 1;
    if !fds.is_empty() {
        let data_bytes = size_of_val(fds);
        let data_bytes_u32 = u32::try_from(data_bytes).expect("fds byte count fits u32");
        msg.msg_control = cmsg_buf.bytes.as_mut_ptr().cast::<libc::c_void>();
        // SAFETY: `CMSG_SPACE` has no preconditions beyond fitting in `u32`.
        let space = unsafe { libc::CMSG_SPACE(data_bytes_u32) };
        msg.msg_controllen = usize::try_from(space).unwrap_or(0);
        // SAFETY: `msg` holds a properly aligned `AlignedCmsgBuf`.
        let cmsg = unsafe { libc::CMSG_FIRSTHDR(&raw const msg) };
        assert!(!cmsg.is_null(), "CMSG_FIRSTHDR returned null");
        // SAFETY: `CMSG_LEN` has no preconditions beyond fitting in `u32`.
        let cmsg_len = unsafe { libc::CMSG_LEN(data_bytes_u32) };
        // SAFETY: `cmsg` is valid for reading initialized control header storage.
        let mut hdr = unsafe { *cmsg };
        hdr.cmsg_level = libc::SOL_SOCKET;
        hdr.cmsg_type = libc::SCM_RIGHTS;
        hdr.cmsg_len = usize::try_from(cmsg_len).unwrap_or(0);
        // SAFETY: `cmsg` is valid for writing the initialized `cmsghdr`.
        unsafe { *cmsg = hdr };
        // SAFETY: `cmsg` payload holds at least `data_bytes`.
        let data_ptr = unsafe { libc::CMSG_DATA(cmsg) };
        // SAFETY: `data_ptr` is disjoint from `fds` and valid for `data_bytes`.
        unsafe {
            std::ptr::copy_nonoverlapping(fds.as_ptr().cast::<u8>(), data_ptr, data_bytes);
        }
    }
    // SAFETY: valid socket fd and properly formed `msghdr`.
    let n = unsafe { libc::sendmsg(stream.as_raw_fd(), &raw const msg, 0) };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    assert_eq!(
        usize::try_from(n).expect("positive sendmsg length"),
        REQ_SIZE
    );
    if !payload.is_empty() {
        let mut s = stream;
        s.write_all(payload)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{thread, time::Duration};

    #[test]
    fn mvh_req_resp_codec_roundtrip() {
        let req = MvhReq {
            magic: MVH_MAGIC,
            op: OP_NEW_BUFFER,
            process_ref: 0x0102_0304_0506_0708,
            arg0: 4096,
            arg1: 0x20,
            arg2: 8192,
            flags: FLAG_HAS_SHMEM_FD | FLAG_INLINE_BYTES,
            payload_len: 1032,
        };
        let encoded = req.encode();
        assert_eq!(encoded.len(), 48);
        assert_eq!(&encoded[0..4], &MVH_MAGIC.to_le_bytes());
        assert_eq!(&encoded[4..8], &OP_NEW_BUFFER.to_le_bytes());
        assert_eq!(MvhReq::decode(&encoded), req);

        let resp = MvhResp {
            magic: MVH_MAGIC,
            status: 0,
            value0: 0x1122_3344_5566_7788,
            value1: 0x99aa_bbcc_ddee_ff00,
            flags: 3,
            payload_len: 32,
        };
        let resp_bytes = resp.encode();
        assert_eq!(resp_bytes.len(), 32);
        assert_eq!(MvhResp::decode(&resp_bytes), resp);

        let (err_resp, err_payload) = MvhResp::err(7, &"é".repeat(3000));
        assert_eq!(err_resp.status, 7);
        assert_eq!(err_payload.len(), MAX_ERR_MSG_BYTES);
        assert!(std::str::from_utf8(&err_payload).is_ok());

        let mut msg = String::from("a");
        msg.push_str(&"é".repeat(2500));
        let (err_resp, err_payload) = MvhResp::err(0, &msg);
        assert_eq!(err_resp.status, 1);
        assert_eq!(err_payload.len(), MAX_ERR_MSG_BYTES - 1);
        assert!(std::str::from_utf8(&err_payload).is_ok());
    }

    #[test]
    fn unix_stream_large_resp_payload_up_to_64_mib() {
        let (mut tx, mut rx) = UnixStream::pair().expect("pair");
        let payload = vec![0xab_u8; MAX_RESP_PAYLOAD];
        let writer = thread::spawn(move || {
            let payload_len = u32::try_from(payload.len()).expect("payload fits u32");
            let resp = MvhResp::ok_payload(7, 9, payload_len);
            send_resp(&mut rx, &resp, &payload).expect("send 64 MiB response");
        });

        let mut hdr = [0u8; RESP_SIZE];
        tx.read_exact(&mut hdr).expect("read large resp header");
        let resp = MvhResp::decode(&hdr);
        assert_eq!(resp.magic, MVH_MAGIC);
        assert_eq!(resp.status, 0);
        assert_eq!(resp.value0, 7);
        assert_eq!(resp.value1, 9);
        assert_eq!(
            usize::try_from(resp.payload_len).expect("payload_len fits usize"),
            MAX_RESP_PAYLOAD
        );

        let mut got = vec![0u8; MAX_RESP_PAYLOAD];
        tx.read_exact(&mut got).expect("read 64 MiB resp payload");
        assert!(got.iter().all(|&b| b == 0xab));
        writer.join().expect("writer join");

        let (_tx2, mut rx2) = UnixStream::pair().expect("pair");
        let oversized = vec![0u8; MAX_RESP_PAYLOAD + 1];
        let resp = MvhResp::ok_payload(1, 0, 0);
        let err = send_resp(&mut rx2, &resp, &oversized).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn unix_stream_scm_rights_memfd_roundtrip() {
        let (tx, mut rx) = UnixStream::pair().expect("unix stream pair");
        let pattern: Vec<u8> = (0..1032u32)
            .map(|i| u8::try_from((i * 37 + 11) & 0xff).expect("byte value"))
            .collect();
        let memfd = create_memfd_with_bytes("xsim-test-shmem", &pattern, 4096);

        let req = MvhReq {
            magic: MVH_MAGIC,
            op: OP_NEW_BUFFER,
            process_ref: 1,
            arg0: pattern.len() as u64,
            arg1: 0,
            arg2: 4096,
            flags: FLAG_HAS_SHMEM_FD,
            payload_len: 0,
        };
        send_req_with_fds(&tx, &req, &[memfd.as_raw_fd()], &[]).expect("send req with fd");
        drop(memfd);

        let (got_req, got_fd, got_payload) = recv_req(&mut rx)
            .expect("recv_req")
            .expect("expected request");
        assert_eq!(got_req, req);
        assert_eq!(got_payload, [] as [u8; 0]);
        let fd = got_fd.expect("expected received shmem fd");

        let mut mmap = MmapShared::open(&fd, got_req.arg2, got_req.arg0).expect("mmap shared");
        assert_eq!(mmap.len(), 4096);
        assert_eq!(&mmap.as_slice()[..pattern.len()], pattern.as_slice());

        mmap.as_mut_slice()[0] ^= 0xff;
        assert_eq!(mmap.as_slice()[0], pattern[0] ^ 0xff);

        let resp = MvhResp::ok(42, 0x1_0000_0001);
        send_resp(&mut rx, &resp, &[]).expect("send_resp");
        let mut resp_buf = [0u8; RESP_SIZE];
        let mut tx_ref = &tx;
        tx_ref.read_exact(&mut resp_buf).expect("read resp");
        assert_eq!(MvhResp::decode(&resp_buf), resp);

        drop(tx);
        assert!(recv_req(&mut rx).expect("clean EOF").is_none());
    }

    #[test]
    fn request_survives_pauses_longer_than_the_read_timeout() {
        let (mut tx, mut rx) = UnixStream::pair().expect("pair");
        rx.set_read_timeout(Some(Duration::from_millis(5)))
            .expect("timeout");
        let req = MvhReq {
            magic: MVH_MAGIC,
            op: OP_REPLACE_REGION,
            process_ref: 1,
            arg0: 0,
            arg1: 0,
            arg2: 0,
            flags: 0,
            payload_len: 8,
        };
        let sender = thread::spawn(move || {
            let header = req.encode();
            let (first, second) = header.split_at(REQ_SIZE / 2);
            for part in [first, second, b"abcd", b"efgh"] {
                tx.write_all(part).expect("write");
                thread::sleep(Duration::from_millis(40));
            }
        });
        let (_, _, payload) = loop {
            match recv_req(&mut rx) {
                Err(idle) if idle.kind() == io::ErrorKind::WouldBlock => {} // sender not started yet
                received => break received.expect("recv").expect("request"),
            }
        };
        assert_eq!(payload, b"abcdefgh");
        sender.join().expect("sender");
        assert!(recv_req(&mut rx).expect("clean EOF").is_none());
    }

    #[test]
    fn unfinished_request_ends_on_stop_or_disconnect() {
        let (mut tx, mut rx) = UnixStream::pair().expect("pair");
        rx.set_read_timeout(Some(Duration::from_millis(5)))
            .expect("timeout");
        assert_eq!(
            recv_req(&mut rx).expect_err("idle").kind(),
            io::ErrorKind::WouldBlock
        );
        tx.write_all(&[0; REQ_SIZE / 2]).expect("write");
        let stopped = recv_req_into(&mut rx, &mut Vec::new(), &|| true).expect_err("stopped");
        assert_eq!(stopped.kind(), io::ErrorKind::Other);
        tx.write_all(&[0; REQ_SIZE / 2]).expect("write");
        drop(tx);
        assert_eq!(
            recv_req(&mut rx).expect_err("disconnect").kind(),
            io::ErrorKind::UnexpectedEof
        );
    }

    #[test]
    fn unix_stream_recv_req_validation_and_extra_fd_cleanup() {
        let (tx, mut rx) = UnixStream::pair().expect("pair");
        let bad_fd_req = MvhReq {
            magic: MVH_MAGIC,
            op: OP_NEW_BUFFER,
            process_ref: 1,
            arg0: 64,
            arg1: 0,
            arg2: 0,
            flags: FLAG_HAS_SHMEM_FD,
            payload_len: 0,
        };
        send_req_with_fds(&tx, &bad_fd_req, &[], &[]).expect("send");
        let err = recv_req(&mut rx).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        let (tx, mut rx) = UnixStream::pair().expect("pair");
        let fd1 = create_memfd_with_bytes("fd1", b"FIRST", 4096);
        let fd2 = create_memfd_with_bytes("fd2", b"SECOND", 4096);
        let fd2_raw = fd2.as_raw_fd();
        let req = MvhReq {
            magic: MVH_MAGIC,
            op: OP_NEW_BUFFER,
            process_ref: 1,
            arg0: 5,
            arg1: 0,
            arg2: 4096,
            flags: FLAG_HAS_SHMEM_FD,
            payload_len: 0,
        };
        send_req_with_fds(&tx, &req, &[fd1.as_raw_fd(), fd2_raw], &[]).expect("send");
        drop(fd1);
        drop(fd2);
        let (_, kept_fd, _) = recv_req(&mut rx).expect("recv").expect("req");
        let kept_fd = kept_fd.expect("first fd");
        let mmap = MmapShared::open(&kept_fd, 4096, 5).expect("mmap");
        assert_eq!(&mmap.as_slice()[..5], b"FIRST");

        let (tx, mut rx) = UnixStream::pair().expect("pair");
        let bad_magic = MvhReq {
            magic: 0xdead_beef,
            op: OP_PING,
            process_ref: 0,
            arg0: 0,
            arg1: 0,
            arg2: 0,
            flags: 0,
            payload_len: 0,
        };
        send_req_with_fds(&tx, &bad_magic, &[], &[]).expect("send");
        assert_eq!(
            recv_req(&mut rx).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );

        let (mut tx, mut rx) = UnixStream::pair().expect("pair");
        tx.write_all(&[1, 2, 3, 4]).expect("write partial");
        drop(tx);
        assert_eq!(
            recv_req(&mut rx).unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
    }

    #[test]
    fn mmap_shared_rejects_empty_regular_file() {
        let empty = create_memfd_with_bytes("empty", &[], 0);
        let err = MmapShared::open(&empty, 4096, 64).unwrap_err();
        assert!(err.contains("zero st_size"), "unexpected error: {err}");
    }

    #[test]
    fn mmap_shared_dev_zero_char_fallback() {
        let f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/zero")
            .expect("open /dev/zero");
        let fd: OwnedFd = f.into();
        let mmap = MmapShared::open(&fd, 4096, 1032).expect("mmap /dev/zero fallback");
        assert_eq!(mmap.len(), 4096);
        assert!(mmap.as_slice()[..1032].iter().all(|&b| b == 0));
    }

    #[test]
    fn send_resp_with_fd_roundtrips_scm_rights_payload() {
        let (mut tx, mut rx) = UnixStream::pair().expect("pair");
        let memfd = create_memfd_with_bytes("resp-dmabuf", b"DMABUF_OK", 4096);
        let resp = MvhResp::ok_payload(42, 1, 4);
        send_resp_with_fd(&mut rx, &resp, b"ABCD", Some(memfd.as_raw_fd())).expect("send");
        drop(memfd);

        let mut hdr_buf = [0u8; RESP_SIZE];
        let mut cmsg_buf = AlignedCmsgBuf::<128>::zeroed();
        let mut iov = libc::iovec {
            iov_base: hdr_buf.as_mut_ptr().cast::<libc::c_void>(),
            iov_len: hdr_buf.len(),
        };
        // SAFETY: `msghdr` is POD.
        let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
        msg.msg_iov = &raw mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = cmsg_buf.bytes.as_mut_ptr().cast::<libc::c_void>();
        msg.msg_controllen = cmsg_buf.bytes.len();
        // SAFETY: `tx` is valid and buffers live across `recvmsg`.
        let n = unsafe { libc::recvmsg(tx.as_raw_fd(), &raw mut msg, libc::MSG_CMSG_CLOEXEC) };
        assert_eq!(n, 32);
        // SAFETY: `msg` was populated by `recvmsg`.
        let fds = unsafe { extract_scm_rights_fds(&msg) };
        assert_eq!(fds.len(), 1);
        let mut got_payload = [0u8; 4];
        tx.read_exact(&mut got_payload).expect("payload");
        assert_eq!(&got_payload, b"ABCD");
        let decoded = MvhResp::decode(&hdr_buf);
        assert_eq!(decoded.value0, 42);
        assert_eq!(decoded.flags & FLAG_HAS_DMABUF_FD, FLAG_HAS_DMABUF_FD);
        let mapped = MmapShared::open(&fds[0], 4096, 9).expect("mmap received fd");
        assert_eq!(&mapped.as_slice()[..9], b"DMABUF_OK");
    }

    #[test]
    fn mmap_readonly_bounds_and_slice() {
        let mut backing = vec![0u8; 4096];
        backing.extend_from_slice(b"PIXELS_AT_4096");
        let fd = create_memfd_with_bytes("ro-tex", &backing, 8192);

        let ro = MmapReadOnly::open(&fd, 4096, 14).expect("readonly mmap at offset 4096");
        assert_eq!(&ro.as_slice()[4096..4110], b"PIXELS_AT_4096");

        let zero_err = MmapReadOnly::open(&fd, 0, 0).unwrap_err();
        assert!(zero_err.contains("non-zero"), "unexpected err: {zero_err}");

        let oob_err = MmapReadOnly::open(&fd, 4096, 4097).unwrap_err();
        assert!(oob_err.contains("exceeds"), "unexpected err: {oob_err}");
    }
}
