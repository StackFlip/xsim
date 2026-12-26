//! Download and extract only into the private, disposable install directory.
use crate::ipa::invalid;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read};
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};
use url::{Host, Url};

const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(120);
const DOWNLOAD_BYTES: u64 = 512 * 1024 * 1024;
const REDIRECTS: usize = 3;
const ENTRIES: usize = 65_536;
const ENTRY_BYTES: u64 = 2 << 30;
const TOTAL_BYTES: u64 = 4 << 30;

fn check_url(url: &mut Url, secure: bool) -> io::Result<()> {
    let denied = || invalid("download: HTTPS required, HTTP requires loopback without credentials");
    if !url.username().is_empty() || url.password().is_some() {
        return Err(denied());
    }
    url.set_fragment(None);
    match (url.scheme(), url.host()) {
        ("https", Some(_)) => Ok(()),
        ("http", Some(host)) if !secure => match host {
            Host::Domain("localhost") => url.set_host(Some("127.0.0.1")).map_err(|_| denied()),
            Host::Ipv4(ip) if ip.is_loopback() => Ok(()),
            Host::Ipv6(ip) if ip.is_loopback() => Ok(()),
            _ => Err(denied()),
        },
        _ => Err(denied()),
    }
}

fn time_limit() -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, "download: time limit exceeded")
}

pub(super) fn download_archive(raw: &str, root: &Path) -> io::Result<PathBuf> {
    download_with_timeout(raw, root, DOWNLOAD_TIMEOUT)
}

fn download_with_timeout(raw: &str, root: &Path, timeout: Duration) -> io::Result<PathBuf> {
    let failed = || invalid("download: invalid URL or network transfer failed");
    let mut url = Url::parse(raw).map_err(|_| failed())?;
    let deadline = Instant::now() + timeout;
    let mut secure = false;
    for _ in 0..=REDIRECTS {
        check_url(&mut url, secure)?;
        secure = url.scheme() == "https";
        let mut response = deadline::agent(deadline)
            .and_then(|agent| agent.get(url.as_str()).call())
            .map_err(|error| match error {
                ureq::Error::Timeout(_) => time_limit(),
                _ if Instant::now() >= deadline => time_limit(),
                _ => failed(),
            })?;
        if matches!(response.status().as_u16(), 301 | 302 | 303 | 307 | 308) {
            let location = response
                .headers()
                .get("location")
                .and_then(|v| v.to_str().ok())
                .ok_or_else(failed)?;
            url = url.join(location).map_err(|_| failed())?;
            continue;
        }
        if response.status() != 200 {
            return Err(failed());
        }
        let headers = response.headers();
        let size = headers
            .get("content-length")
            .map(|s| {
                s.to_str()
                    .ok()
                    .and_then(|s| s.parse::<u64>().ok())
                    .ok_or_else(failed)
            })
            .transpose()?;
        if size.is_some_and(|n| n > DOWNLOAD_BYTES || headers.contains_key("transfer-encoding"))
            || headers.get_all("content-length").iter().count() > 1
        {
            return Err(failed());
        }
        let path = root.join("download.ipa");
        let mut output = File::create_new(&path)?;
        let result = io::copy(
            &mut response.body_mut().as_reader().take(DOWNLOAD_BYTES + 1),
            &mut output,
        );
        let valid =
            matches!(result, Ok(n) if n > 0 && n <= DOWNLOAD_BYTES && size.is_none_or(|s| s == n));
        let expired = Instant::now() >= deadline;
        if expired || !valid {
            fs::remove_file(&path)?;
            return Err(if expired { time_limit() } else { failed() });
        }
        return Ok(path);
    }
    Err(invalid("download: redirect limit exceeded"))
}

mod deadline {
    //! ureq 3.4 treats a zero remaining socket timeout as one more second.
    //! Enforce the deadline below rustls, including reads within a single TLS record.
    use std::time::Instant;
    use ureq::unversioned::resolver::DefaultResolver;
    use ureq::unversioned::transport::{
        Buffers, ConnectionDetails, Connector, NextTimeout, RustlsConnector, TcpConnector,
        Transport,
    };
    use ureq::{Agent, Error, Timeout};

    #[derive(Clone, Copy, Debug)]
    struct Deadline(Instant);

    impl Deadline {
        fn remaining(self) -> Result<std::time::Duration, Error> {
            let after = self.0.saturating_duration_since(Instant::now());
            if after.is_zero() {
                return Err(Error::Timeout(Timeout::Global));
            }
            Ok(after)
        }

        fn socket_timeout(self) -> Result<NextTimeout, Error> {
            Ok(NextTimeout {
                after: self.remaining()?.into(),
                reason: Timeout::Global,
            })
        }
    }

    pub(super) fn agent(deadline: Instant) -> Result<Agent, Error> {
        let remaining = Deadline(deadline).remaining()?;
        let config = Agent::config_builder()
            .proxy(None)
            .max_redirects(0)
            .timeout_global(Some(remaining))
            .build();
        let connector = Deadline(deadline).chain(RustlsConnector::default());
        Ok(Agent::with_parts(
            config,
            connector,
            DefaultResolver::default(),
        ))
    }

    impl Connector for Deadline {
        type Out = Timed<<TcpConnector as Connector>::Out>;

        fn connect(
            &self,
            details: &ConnectionDetails<'_>,
            chained: Option<()>,
        ) -> Result<Option<Self::Out>, Error> {
            // DNS may have spent the last of the budget.
            self.remaining()?;
            let tcp = TcpConnector::default().connect(details, chained)?;
            self.remaining()?;
            Ok(tcp.map(|inner| Timed {
                inner,
                deadline: *self,
            }))
        }
    }

    #[derive(Debug)]
    struct Timed<T> {
        inner: T,
        deadline: Deadline,
    }

    impl<T: Transport> Transport for Timed<T> {
        fn buffers(&mut self) -> &mut dyn Buffers {
            self.inner.buffers()
        }

        fn transmit_output(&mut self, amount: usize, _: NextTimeout) -> Result<(), Error> {
            self.inner
                .transmit_output(amount, self.deadline.socket_timeout()?)
        }

        fn await_input(&mut self, _: NextTimeout) -> Result<bool, Error> {
            self.inner.await_input(self.deadline.socket_timeout()?)
        }

        fn is_open(&mut self) -> bool {
            self.inner.is_open()
        }
    }
}

#[derive(Default)]
struct Budget {
    count: usize,
    total: u64,
}

impl Budget {
    fn charge(&mut self, size: u64) -> io::Result<()> {
        self.count += 1;
        if self.count > ENTRIES {
            return Err(invalid("archive exceeds entry count limit"));
        }
        if size > ENTRY_BYTES || size > TOTAL_BYTES - self.total {
            return Err(invalid("archive exceeds byte limit"));
        }
        self.total += size;
        Ok(())
    }

    fn unpack(
        &mut self,
        root: &Path,
        name: &Path,
        directory: bool,
        mode: u32,
        size: u64,
        src: impl Read,
    ) -> io::Result<()> {
        self.charge(size)?;
        if name
            .as_os_str()
            .as_encoded_bytes()
            .iter()
            .any(|b| matches!(b, 0 | b'\\'))
            || name
                .components()
                .any(|c| !matches!(c, Component::Normal(_) | Component::CurDir))
        {
            return Err(invalid("unsafe archive entry"));
        }
        if name.iter().any(|s| s == "__MACOSX") {
            return Ok(());
        }
        let path = root.join(name);
        if directory {
            return fs::create_dir_all(path);
        }
        fs::create_dir_all(
            path.parent()
                .ok_or_else(|| invalid("unsafe archive entry"))?,
        )?;
        let mut dest = File::create_new(path)?;
        if io::copy(&mut src.take(size + 1), &mut dest)? != size {
            return Err(invalid("archive entry size mismatch"));
        }
        dest.set_permissions(fs::Permissions::from_mode(if mode & 0o111 == 0 {
            0o644
        } else {
            0o755
        }))
    }
}

fn unpack_zip(file: BufReader<File>, root: &Path) -> io::Result<()> {
    let mut archive = zip::ZipArchive::new(file)?;
    if archive.len() > ENTRIES {
        return Err(invalid("archive exceeds entry count limit"));
    }
    let mut budget = Budget::default();
    for i in 0..archive.len() {
        let entry = archive.by_index(i)?;
        let mode = entry.unix_mode().unwrap_or_default();
        if !matches!(mode & 0o170_000, 0 | 0o100_000 | 0o040_000) || entry.name_raw().contains(&0) {
            return Err(invalid("unsafe archive entry"));
        }
        let name = PathBuf::from(entry.name());
        budget.unpack(root, &name, entry.is_dir(), mode, entry.size(), entry)?;
    }
    Ok(())
}

fn unpack_tar(reader: impl Read, root: &Path) -> io::Result<()> {
    let mut budget = Budget::default();
    let mut archive = tar::Archive::new(reader);
    for item in archive.entries()? {
        let entry = item?;
        let kind = entry.header().entry_type();
        if !kind.is_dir() && !kind.is_file() {
            return Err(invalid("unsafe archive entry"));
        }
        let name = entry.path()?.into_owned();
        budget.unpack(
            root,
            &name,
            kind.is_dir(),
            entry.header().mode()?,
            entry.size(),
            entry,
        )?;
    }
    Ok(())
}

pub(super) fn extract_archive(path: &Path, root: &Path) -> io::Result<()> {
    let mut file = BufReader::new(File::open(path)?);
    let head = file.fill_buf()?;
    if head.starts_with(b"PK\x03\x04") {
        unpack_zip(file, root)
    } else if head.starts_with(b"\x1f\x8b") {
        // Tar stops at its end marker. Consume bounded padding to verify the gzip trailer too.
        const MAX_PADDING: u64 = 1024 * 1024;
        let mut decoder = flate2::read::GzDecoder::new(file);
        unpack_tar(&mut decoder, root)?;
        if io::copy(&mut decoder.take(MAX_PADDING + 1), &mut io::sink())? > MAX_PADDING {
            return Err(invalid("excessive tar padding"));
        }
        Ok(())
    } else if head.get(257..262) == Some(b"ustar") {
        unpack_tar(file, root)
    } else {
        Err(invalid(
            "expected an .app directory, .ipa, zip, tar or gzip archive",
        ))
    }
}

#[test]
fn byte_limits_include_skipped_members() {
    let mut budget = Budget::default();
    assert!(budget.charge(ENTRY_BYTES + 1).is_err());
    budget.charge(ENTRY_BYTES).unwrap();
    budget.charge(ENTRY_BYTES).unwrap();
    assert!(budget.charge(1).is_err());
}

#[test]
#[expect(clippy::disallowed_methods, reason = "isolated test directory")]
fn trickling_body_cannot_extend_deadline() {
    use std::io::Write;
    use std::net::TcpListener;
    use std::thread;

    let root = std::env::temp_dir().join(crate::store::generate_uuid_v4_upper().unwrap());
    fs::create_dir(&root).unwrap();
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/app.ipa", server.local_addr().unwrap());
    let peer = thread::spawn(move || {
        let (mut socket, _) = server.accept().unwrap();
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 600\r\n\r\n")
            .unwrap();
        for _ in 0..600 {
            if socket.write_all(b"x").is_err() {
                return true;
            }
            thread::sleep(Duration::from_millis(1));
        }
        false
    });
    let result = download_with_timeout(&url, &root, Duration::from_millis(200));
    let empty = fs::read_dir(&root).unwrap().next().is_none();
    fs::remove_dir_all(root).unwrap();
    assert!(peer.join().unwrap(), "client read the entire late response");
    let error = result.unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    assert!(error.to_string().contains("time limit"));
    assert!(empty);
}

#[test]
#[expect(clippy::disallowed_methods, reason = "isolated test directory")]
fn stalled_tls_handshake_hits_download_deadline() {
    // Leave the TCP connection in the listener queue without answering ClientHello.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("https://{}/app.ipa", listener.local_addr().unwrap());
    let root = std::env::temp_dir().join(crate::store::generate_uuid_v4_upper().unwrap());
    fs::create_dir(&root).unwrap();
    let result = download_with_timeout(&url, &root, Duration::from_millis(200));
    fs::remove_dir(root).unwrap();
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
}
