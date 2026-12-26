//! Files that a client sends before `install`. They can be large, so they go straight to disk.

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, ErrorKind, Read, Write as _};
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};

use xsim_serve::http::HttpRequest;

const MAX_UPLOAD_BYTES: u64 = 2 << 30;
const MAX_CHUNK_LINE_BYTES: u64 = 1024;
const MAX_TRAILER_LINES: usize = 32;
const COPY_BYTES: usize = 64 * 1024;

/// A received file. It has no name on disk, so nothing is left behind when the gateway ends.
#[derive(Debug)]
pub(super) struct Upload {
    pub id: String,
    file: File,
}

impl Upload {
    /// Read the body of `request` into a new file in `folder`. `alive` is asked once per part,
    /// and ends the transfer when it returns `false`.
    pub(super) fn receive<R: BufRead>(
        request: &HttpRequest,
        reader: &mut R,
        folder: &Path,
        mut alive: impl FnMut(&mut R) -> bool,
    ) -> io::Result<Self> {
        let id = xsim_simctl::store::generate_uuid_v4_upper()
            .map_err(io::Error::other)?
            .to_lowercase();
        fs::create_dir_all(folder)?;
        let path = folder.join(format!("upload-{id}"));
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        fs::remove_file(&path)?;
        let mut body = Body::of(request)?;
        let (mut buffer, mut total) = (vec![0; COPY_BYTES], 0);
        loop {
            if !alive(reader) {
                return Err(io::Error::new(ErrorKind::TimedOut, "the lease has ended"));
            }
            let count = body.read(reader, &mut buffer)?;
            let Some(part) = buffer.get(..count).filter(|part| !part.is_empty()) else {
                return Ok(Self { id, file });
            };
            total += part.len() as u64;
            if total > MAX_UPLOAD_BYTES {
                return Err(ErrorKind::FileTooLarge.into());
            }
            file.write_all(part)?;
        }
    }

    /// A path that works in this process for as long as the upload exists.
    pub(super) fn path(&self) -> PathBuf {
        PathBuf::from(format!("/proc/self/fd/{}", self.file.as_raw_fd()))
    }
}

/// What is left of a body. Clients that pack a folder while they send it do not know its length.
enum Body {
    Length(u64),
    Chunk(u64),
    BeforeChunk,
}

impl Body {
    fn of(request: &HttpRequest) -> io::Result<Self> {
        let length = request.headers.get("content-length");
        match request.headers.get("transfer-encoding") {
            Some(coding) if coding.eq_ignore_ascii_case("chunked") && length.is_none() => {
                Ok(Self::BeforeChunk)
            }
            Some(_) => Err(invalid("unreadable body length")),
            None => length
                .and_then(|length| length.parse().ok())
                .map(Self::Length)
                .ok_or_else(|| invalid("unreadable body length")),
        }
    }

    /// Like [`Read::read`], but a body that stops early is an error.
    fn read(&mut self, reader: &mut impl BufRead, buffer: &mut [u8]) -> io::Result<usize> {
        if matches!(self, Self::BeforeChunk) {
            let line = line(reader)?;
            let digits = line.split(';').next().unwrap_or_default().trim();
            let size = u64::from_str_radix(digits, 16)
                .ok()
                .filter(|_| digits.bytes().all(|b| b.is_ascii_hexdigit()))
                .ok_or_else(|| invalid("unreadable chunk length"))?;
            if size == 0 {
                *self = Self::Length(0);
                return trailers(reader).map(|()| 0);
            }
            *self = Self::Chunk(size);
        }
        let (Self::Length(left) | Self::Chunk(left)) = self else {
            return Ok(0);
        };
        if *left == 0 {
            return Ok(0);
        }
        let count = reader.by_ref().take(*left).read(buffer)?;
        if count == 0 {
            return Err(ErrorKind::UnexpectedEof.into());
        }
        *left -= count as u64;
        if matches!(self, Self::Chunk(0)) {
            if !line(reader)?.is_empty() {
                return Err(invalid("unreadable chunk"));
            }
            *self = Self::BeforeChunk;
        }
        Ok(count)
    }
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, message)
}

fn line(reader: &mut impl BufRead) -> io::Result<String> {
    let mut line = String::new();
    reader
        .by_ref()
        .take(MAX_CHUNK_LINE_BYTES)
        .read_line(&mut line)?;
    line.strip_suffix("\r\n")
        .map(str::to_owned)
        .ok_or_else(|| invalid("long or incomplete chunk line"))
}

fn trailers(reader: &mut impl BufRead) -> io::Result<()> {
    for _ in 0..MAX_TRAILER_LINES {
        if line(reader)?.is_empty() {
            return Ok(());
        }
    }
    Err(invalid("too many trailers"))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    fn receive(header: (&str, &str), body: &[u8]) -> io::Result<(Vec<u8>, usize)> {
        let request = HttpRequest {
            method: "POST".to_owned(),
            path: String::new(),
            query: String::new(),
            headers: BTreeMap::from([(header.0.to_owned(), header.1.to_owned())]),
            body: Vec::new(),
        };
        let mut rest = body;
        let folder = Path::new("/tmp");
        let upload = Upload::receive(&request, &mut rest, folder, |_| true)?;
        assert!(!folder.join(format!("upload-{}", upload.id)).exists());
        Ok((fs::read(upload.path())?, rest.len()))
    }

    #[test]
    fn a_body_with_a_length_or_in_chunks_arrives_whole_and_leaves_the_next_request() {
        let sized = receive(("content-length", "5"), b"helloNEXT").unwrap();
        assert_eq!(sized, (b"hello".to_vec(), 4));
        let chunks = b"3;x=1\r\nhel\r\n2\r\nlo\r\n0\r\nTrailer: 1\r\n\r\nNEXT";
        let chunked = receive(("transfer-encoding", "chunked"), chunks).unwrap();
        assert_eq!(chunked, (b"hello".to_vec(), 4));
        let large = vec![7; COPY_BYTES * 2 + 3];
        let length = large.len().to_string();
        assert_eq!(
            receive(("content-length", &length), &large).unwrap(),
            (large, 0)
        );
    }

    #[test]
    fn broken_bodies_are_refused() {
        for (name, value, body) in [
            ("content-length", "5", &b"hell"[..]),
            ("content-length", "x", b"hello"),
            ("content-length", "3000000000", b""),
            ("transfer-encoding", "gzip", b"hello"),
            ("other", "", b"hello"),
            ("transfer-encoding", "chunked", b"5\r\nhel"),
            ("transfer-encoding", "chunked", b"3\r\nhello\r\n0\r\n\r\n"),
            ("transfer-encoding", "chunked", b"+3\r\nhel\r\n0\r\n\r\n"),
            ("transfer-encoding", "chunked", b"3\r\nhel\r\n"),
            ("transfer-encoding", "chunked", b"\r\n"),
        ] {
            assert!(receive((name, value), body).is_err(), "{name} {value}");
        }
        let request = HttpRequest {
            method: String::new(),
            path: String::new(),
            query: String::new(),
            headers: BTreeMap::from([("content-length".to_owned(), "1".to_owned())]),
            body: Vec::new(),
        };
        let ended = Upload::receive(&request, &mut &b"x"[..], Path::new("/tmp"), |_| false);
        assert_eq!(ended.unwrap_err().kind(), ErrorKind::TimedOut);
    }
}
