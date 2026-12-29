//! Host-side mDNSResponder (`/var/run/mDNSResponder` / `mdns.sock`) IPC bridge (`#[forbid(unsafe_code)]`).

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::fs::{self, File};
use std::io::Write;
use std::net::{IpAddr, SocketAddr, ToSocketAddrs, UdpSocket};
use std::os::fd::OwnedFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::mdns_publish::{AvahiPublication, Publication, Registration};
use crate::mdns_records::{AddressRecord, GuestRecords};
use crate::mdns_scm::{RecvExact, recv_exact_with_fd};

const HEADER_LEN: usize = 28;
const DNSSD_VERSION: u32 = 1;
const DNSSD_DAEMON_VERSION: u32 = 288_112_000;
const DNSSD_MAX_DATALEN: usize = 64 * 1024;
const MAX_ADDR_ITEMS: usize = 64;
const MAX_CANCEL_RING: usize = 256;
/// Services and addresses that all programs of a device can advertise at the same time.
const MAX_PUBLICATIONS: usize = 64;
/// Limit retries under descriptor exhaustion without delaying ordinary accepts.
const ACCEPT_RETRY_DELAY: Duration = Duration::from_millis(20);
const CLIENT_IDLE_SLICE: Duration = Duration::from_millis(200);
const BROWSE_POLL_INTERVAL: Duration = Duration::from_millis(300);
const PUBLISH_POLL_INTERVAL: Duration = Duration::from_millis(100);
const BROWSE_ACTIVE_INTERVAL: Duration = Duration::from_secs(3);

const OP_CONNECTION_REQUEST: u32 = 1;
const OP_REGISTER_RECORD_REQUEST: u32 = 2;
const OP_REMOVE_RECORD_REQUEST: u32 = 3;
const OP_REGISTER_REQUEST: u32 = 5;
const OP_BROWSE_REQUEST: u32 = 6;
const OP_RESOLVE_REQUEST: u32 = 7;
const OP_QUERY_REQUEST: u32 = 8;
const OP_GETPROPERTY_REQUEST: u32 = 13;
const OP_ADDRINFO_REQUEST: u32 = 15;
const OP_CANCEL_REQUEST: u32 = 63;

const OP_REGISTER_REPLY: u32 = 65;
const OP_BROWSE_REPLY: u32 = 66;
const OP_RESOLVE_REPLY: u32 = 67;
const OP_QUERY_REPLY: u32 = 68;
const OP_REGISTER_RECORD_REPLY: u32 = 69;
const OP_ADDRINFO_REPLY: u32 = 72;

const FLAG_MORE_COMING: u32 = 0x1;
const FLAG_ADD: u32 = 0x2;

const ERR_NOERROR: i32 = 0;
const ERR_NO_SUCH_NAME: i32 = -65_538;
const ERR_BAD_PARAM: i32 = -65_540;
const ERR_BAD_REFERENCE: i32 = -65_541;
const ERR_UNSUPPORTED: i32 = -65_544;
const ERR_REFUSED: i32 = -65_553;
const ERR_NO_SUCH_RECORD: i32 = -65_554;

const RRTYPE_A: u16 = 1;
const RRTYPE_PTR: u16 = 12;
const RRTYPE_TXT: u16 = 16;
const RRTYPE_AAAA: u16 = 28;
const RRTYPE_SRV: u16 = 33;
const RRCLASS_IN: u16 = 1;
const LOCAL_TTL_SECS: u32 = 60;
const META_SERVICES_REGTYPE: &str = "_services._dns-sd._udp";

/// Resolved DNS-SD service entry advertised by host mDNS discovery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DiscoveredService {
    pub(crate) name: String,
    pub(crate) regtype: String,
    pub(crate) domain: String,
    pub(crate) hosttarget: String,
    pub(crate) port: u16,
    pub(crate) txt_rdata: Vec<u8>,
}

/// Host lookup outcome for `DNSServiceGetAddrInfo`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AddrLookupOutcome {
    Addresses { v4: Vec<[u8; 4]>, v6: Vec<[u8; 16]> },
    NoSuchName,
    NoSuchRecord,
}

/// Record result item returned for `QUERY_REQUEST` (`op = 8`) or `ADDRINFO_REQUEST` (`op = 15`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RecordItem {
    pub(crate) err: i32,
    pub(crate) rrtype: u16,
    pub(crate) rrclass: u16,
    pub(crate) rdata: Vec<u8>,
    pub(crate) ttl: u32,
    pub(crate) is_add: bool,
}

/// Abstraction over host Avahi/DNS discovery to keep tests offline and deterministic.
pub(crate) trait MdnsBackend: Send + Sync + 'static {
    fn browse(&self, regtype: &str, domain: &str, active: bool) -> Vec<DiscoveredService>;
    fn resolve(&self, name: &str, regtype: &str, domain: &str) -> Option<DiscoveredService>;
    fn lookup_addr(&self, host: &str, want_v4: bool, want_v6: bool) -> AddrLookupOutcome;
    fn query_record(&self, qname: &str, rrtype: u16, rrclass: u16) -> Vec<RecordItem>;
    fn publish(&self, registration: &Registration) -> Box<dyn Publication>;
    fn publish_address(&self, record: &AddressRecord) -> Box<dyn Publication>;
}

/// Host-side mDNS backend using `avahi-browse`, `avahi-publish`, host `getaddrinfo`, and `/etc/resolv.conf` UDP DNS.
#[derive(Debug, Default)]
pub(crate) struct AvahiHostBackend {
    records: GuestRecords,
}

impl MdnsBackend for AvahiHostBackend {
    fn browse(&self, regtype: &str, domain: &str, active: bool) -> Vec<DiscoveredService> {
        run_avahi_browse(regtype, domain, active)
    }

    fn resolve(&self, name: &str, regtype: &str, domain: &str) -> Option<DiscoveredService> {
        for active in [false, true] {
            let items = run_avahi_browse(regtype, domain, active);
            if let Some(found) = find_resolved_service(&items, name, regtype, domain) {
                return Some(found);
            }
        }
        None
    }

    fn lookup_addr(&self, host: &str, want_v4: bool, want_v6: bool) -> AddrLookupOutcome {
        let trimmed = trim_trailing_dot(host);
        if trimmed.is_empty() {
            return AddrLookupOutcome::NoSuchName;
        }
        if is_mdns_local_host(trimmed) {
            return address_outcome(&self.records.resolve(trimmed, want_v4, want_v6));
        }
        lookup_system_addr(trimmed, want_v4, want_v6)
    }

    fn query_record(&self, qname: &str, rrtype: u16, rrclass: u16) -> Vec<RecordItem> {
        query_dns_record(self, qname, rrtype, rrclass)
    }

    fn publish(&self, registration: &Registration) -> Box<dyn Publication> {
        Box::new(AvahiPublication::start(registration))
    }

    fn publish_address(&self, record: &AddressRecord) -> Box<dyn Publication> {
        Box::new(self.records.announce(record))
    }
}

struct MdnsConn {
    writer: Mutex<UnixStream>,
    cancelled: Mutex<VecDeque<u64>>,
    /// The request that registered each record, by the number that the client gave the record.
    records: Mutex<HashMap<u32, [u8; 8]>>,
    state_mu: Mutex<bool>,
    state_cv: Condvar,
    shutdown: Arc<AtomicBool>,
}

impl MdnsConn {
    fn new(stream: UnixStream, shutdown: Arc<AtomicBool>) -> Arc<Self> {
        Arc::new(Self {
            writer: Mutex::new(stream),
            cancelled: Mutex::new(VecDeque::with_capacity(MAX_CANCEL_RING)),
            records: Mutex::new(HashMap::new()),
            state_mu: Mutex::new(false),
            state_cv: Condvar::new(),
            shutdown,
        })
    }

    fn mark_closed(&self) {
        if let Ok(mut closed) = self.state_mu.lock() {
            *closed = true;
            self.state_cv.notify_all();
        }
    }

    fn cancel(&self, ctx: [u8; 8]) {
        let key = u64::from_be_bytes(ctx);
        if let Ok(mut ring) = self.cancelled.lock() {
            if !ring.contains(&key) {
                if ring.len() >= MAX_CANCEL_RING {
                    ring.pop_front();
                }
                ring.push_back(key);
            }
            self.state_cv.notify_all();
        }
    }

    fn add_record(&self, index: u32, ctx: [u8; 8]) {
        if let Ok(mut records) = self.records.lock() {
            records.insert(index, ctx);
        }
    }

    /// Withdraw a record. Returns `false` when the client never registered it.
    fn remove_record(&self, index: u32) -> bool {
        let ctx = self.records.lock().ok().and_then(|mut r| r.remove(&index));
        ctx.map(|ctx| self.cancel(ctx)).is_some()
    }

    fn is_cancelled_or_closed(&self, ctx: [u8; 8]) -> bool {
        if self.shutdown.load(Ordering::Acquire) {
            return true;
        }
        if let Ok(closed) = self.state_mu.lock()
            && *closed
        {
            return true;
        }
        let key = u64::from_be_bytes(ctx);
        self.cancelled
            .lock()
            .map_or(true, |ring| ring.contains(&key))
    }

    fn wait_slice(&self, dur: Duration, ctx: [u8; 8]) -> bool {
        let Ok(guard) = self.state_mu.lock() else {
            return false;
        };
        if *guard || self.shutdown.load(Ordering::Acquire) {
            return false;
        }
        drop(self.state_cv.wait_timeout(guard, dur));
        !self.is_cancelled_or_closed(ctx)
    }

    fn write_bytes(&self, bytes: &[u8]) -> bool {
        let Ok(mut writer) = self.writer.lock() else {
            return false;
        };
        writer.write_all(bytes).is_ok()
    }
}

struct RequestHeader {
    version: u32,
    datalen: u32,
    op: u32,
    ctx: [u8; 8],
    reg_index: u32,
}

/// Spawn the `mdns.sock` mDNSResponder IPC listener loop using the host Avahi/DNS backend.
#[must_use]
pub(crate) fn spawn_mdns_bridge(
    listener: UnixListener,
    shutdown: Arc<AtomicBool>,
) -> JoinHandle<()> {
    spawn_mdns_bridge_with_backend(listener, shutdown, Arc::new(AvahiHostBackend::default()))
}

/// Spawn the `mdns.sock` listener loop with a caller-supplied discovery backend (for tests).
#[must_use]
pub(crate) fn spawn_mdns_bridge_with_backend(
    listener: UnixListener,
    shutdown: Arc<AtomicBool>,
    backend: Arc<dyn MdnsBackend>,
) -> JoinHandle<()> {
    thread::spawn(move || {
        let mut workers = Vec::new();
        let mut reported_error = false;
        while !shutdown.load(Ordering::Acquire) {
            let Some(stream) = accept_client(&listener, &mut reported_error) else {
                continue;
            };
            if shutdown.load(Ordering::Acquire) {
                break;
            }
            join_finished(&mut workers);
            let shut_c = Arc::clone(&shutdown);
            let back_c = Arc::clone(&backend);
            workers.push(thread::spawn(move || {
                handle_client_stream(&stream, &shut_c, &back_c);
            }));
        }
        for handle in workers {
            drop(handle.join());
        }
    })
}

fn accept_client(listener: &UnixListener, reported_error: &mut bool) -> Option<UnixStream> {
    match listener.accept() {
        Ok((stream, _)) => {
            *reported_error = false;
            Some(stream)
        }
        Err(err) => {
            if !*reported_error {
                drop(writeln!(std::io::stderr(), "mDNS accept failed: {err}"));
                *reported_error = true;
            }
            thread::sleep(ACCEPT_RETRY_DELAY);
            None
        }
    }
}

/// Reap on new work so idle listeners and clients need no polling thread.
fn join_finished(workers: &mut Vec<JoinHandle<()>>) {
    for handle in workers.extract_if(.., |worker| worker.is_finished()) {
        drop(handle.join());
    }
}

fn handle_client_stream(
    stream: &UnixStream,
    shutdown: &Arc<AtomicBool>,
    backend: &Arc<dyn MdnsBackend>,
) {
    drop(stream.set_read_timeout(Some(CLIENT_IDLE_SLICE)));
    let Ok(writer_stream) = stream.try_clone() else {
        return;
    };
    let conn = MdnsConn::new(writer_stream, Arc::clone(shutdown));
    let mut sub_workers = Vec::new();
    while !shutdown.load(Ordering::Acquire) {
        let Some((hdr, payload, errsd)) = read_next_request(stream, shutdown) else {
            break;
        };
        if hdr.version != DNSSD_VERSION || hdr.datalen as usize > DNSSD_MAX_DATALEN {
            drop(errsd);
            break;
        }
        join_finished(&mut sub_workers);
        if !dispatch_request(&conn, backend, &hdr, &payload, errsd, &mut sub_workers) {
            break;
        }
    }
    conn.mark_closed();
    for handle in sub_workers {
        drop(handle.join());
    }
}

fn read_next_request(
    stream: &UnixStream,
    shutdown: &AtomicBool,
) -> Option<(RequestHeader, Vec<u8>, Option<OwnedFd>)> {
    let mut raw_hdr = [0_u8; HEADER_LEN];
    let mut errsd = match recv_exact_with_fd(stream, &mut raw_hdr, shutdown) {
        Ok(RecvExact::Ok(fd)) => fd,
        Ok(RecvExact::CleanEof) | Err(_) => return None,
    };
    let hdr = parse_header(&raw_hdr)?;
    if hdr.version != DNSSD_VERSION || hdr.datalen as usize > DNSSD_MAX_DATALEN {
        return Some((hdr, Vec::new(), errsd));
    }
    let mut payload = vec![0_u8; hdr.datalen as usize];
    if !payload.is_empty() {
        match recv_exact_with_fd(stream, &mut payload, shutdown) {
            Ok(RecvExact::Ok(fd2)) => {
                if errsd.is_none() {
                    errsd = fd2;
                }
            }
            Ok(RecvExact::CleanEof) | Err(_) => return None,
        }
    }
    Some((hdr, payload, errsd))
}

fn parse_header(raw: &[u8; HEADER_LEN]) -> Option<RequestHeader> {
    let version = u32::from_be_bytes(raw.get(0..4)?.try_into().ok()?);
    let datalen = u32::from_be_bytes(raw.get(4..8)?.try_into().ok()?);
    let op = u32::from_be_bytes(raw.get(12..16)?.try_into().ok()?);
    let ctx: [u8; 8] = raw.get(16..24)?.try_into().ok()?;
    let reg_index = u32::from_be_bytes(raw.get(24..28)?.try_into().ok()?);
    Some(RequestHeader {
        version,
        datalen,
        op,
        ctx,
        reg_index,
    })
}

fn dispatch_request(
    conn: &Arc<MdnsConn>,
    backend: &Arc<dyn MdnsBackend>,
    hdr: &RequestHeader,
    payload: &[u8],
    errsd: Option<OwnedFd>,
    sub_workers: &mut Vec<JoinHandle<()>>,
) -> bool {
    match hdr.op {
        OP_CONNECTION_REQUEST => {
            drop(errsd);
            send_ack(conn, None, ERR_NOERROR)
        }
        OP_CANCEL_REQUEST => {
            drop(errsd);
            conn.cancel(hdr.ctx);
            true
        }
        OP_GETPROPERTY_REQUEST => {
            drop(errsd);
            handle_getproperty(conn, payload)
        }
        OP_REGISTER_RECORD_REQUEST => {
            handle_register_record_req(conn, backend, hdr, payload, errsd, sub_workers)
        }
        OP_REMOVE_RECORD_REQUEST => {
            let known = conn.remove_record(hdr.reg_index);
            send_ack(
                conn,
                errsd,
                if known {
                    ERR_NOERROR
                } else {
                    ERR_BAD_REFERENCE
                },
            )
        }
        OP_REGISTER_REQUEST => {
            handle_register_req(conn, backend, hdr.ctx, payload, errsd, sub_workers)
        }
        OP_BROWSE_REQUEST => handle_browse_req(conn, backend, hdr.ctx, payload, errsd, sub_workers),
        OP_RESOLVE_REQUEST => {
            handle_resolve_req(conn, backend, hdr.ctx, payload, errsd, sub_workers)
        }
        OP_ADDRINFO_REQUEST => {
            handle_addrinfo_req(conn, backend, hdr.ctx, payload, errsd, sub_workers)
        }
        OP_QUERY_REQUEST => handle_query_req(conn, backend, hdr.ctx, payload, errsd, sub_workers),
        _ => send_ack(conn, errsd, ERR_UNSUPPORTED),
    }
}

fn handle_getproperty(conn: &MdnsConn, payload: &[u8]) -> bool {
    let mut off = 0_usize;
    if let Ok(prop) = parse_cstr(payload, &mut off)
        && prop == "DaemonVersion"
    {
        let mut resp = Vec::with_capacity(12);
        resp.extend_from_slice(&ERR_NOERROR.to_be_bytes());
        resp.extend_from_slice(&4_u32.to_be_bytes());
        resp.extend_from_slice(&DNSSD_DAEMON_VERSION.to_be_bytes());
        return conn.write_bytes(&resp);
    }
    send_ack(conn, None, ERR_BAD_PARAM)
}

fn handle_register_req(
    conn: &Arc<MdnsConn>,
    backend: &Arc<dyn MdnsBackend>,
    ctx: [u8; 8],
    payload: &[u8],
    errsd: Option<OwnedFd>,
    sub_workers: &mut Vec<JoinHandle<()>>,
) -> bool {
    let Ok(Some(registration)) = parse_register_payload(payload, errsd.is_some()) else {
        return send_ack(conn, errsd, ERR_BAD_PARAM);
    };
    let Some(slot) = PublicationSlot::take() else {
        return send_ack(conn, errsd, ERR_REFUSED);
    };
    if !send_ack(conn, errsd, ERR_NOERROR) {
        return false;
    }
    let conn_c = Arc::clone(conn);
    let back_c = Arc::clone(backend);
    sub_workers.push(thread::spawn(move || {
        run_publication(&conn_c, &*back_c, ctx, &registration);
        drop(slot);
    }));
    true
}

/// One of the `MAX_PUBLICATIONS` places. Dropping it frees the place.
struct PublicationSlot;

static LIVE_PUBLICATIONS: AtomicUsize = AtomicUsize::new(0);

impl PublicationSlot {
    fn take() -> Option<Self> {
        let slot = Self;
        let taken = LIVE_PUBLICATIONS.fetch_add(1, Ordering::AcqRel);
        (taken < MAX_PUBLICATIONS).then_some(slot)
    }
}

impl Drop for PublicationSlot {
    fn drop(&mut self) {
        LIVE_PUBLICATIONS.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Announce the address of a name, as `WebKit` does for the peers of a WebRTC connection.
fn handle_register_record_req(
    conn: &Arc<MdnsConn>,
    backend: &Arc<dyn MdnsBackend>,
    hdr: &RequestHeader,
    payload: &[u8],
    errsd: Option<OwnedFd>,
    sub_workers: &mut Vec<JoinHandle<()>>,
) -> bool {
    let Ok(record) = parse_register_record_payload(payload, errsd.is_some()) else {
        return send_ack(conn, errsd, ERR_BAD_PARAM);
    };
    let Some(record) = record else {
        return send_ack(conn, errsd, ERR_UNSUPPORTED);
    };
    let Some(slot) = PublicationSlot::take() else {
        return send_ack(conn, errsd, ERR_REFUSED);
    };
    conn.add_record(hdr.reg_index, hdr.ctx);
    // The name must have its address before the client learns that the request succeeded.
    let publication = backend.publish_address(&record);
    if !send_ack(conn, errsd, ERR_NOERROR) {
        return false;
    }
    let conn_c = Arc::clone(conn);
    let ctx = hdr.ctx;
    sub_workers.push(thread::spawn(move || {
        run_address_publication(&conn_c, publication, ctx);
        drop(slot);
    }));
    true
}

/// Announce an address until the guest removes the record or closes the connection.
fn run_address_publication(conn: &MdnsConn, mut publication: Box<dyn Publication>, ctx: [u8; 8]) {
    let mut reported = false;
    loop {
        if !reported && publication.name().is_some() {
            let mut body = Vec::new();
            body.extend_from_slice(&FLAG_ADD.to_be_bytes());
            body.extend_from_slice(&0_u32.to_be_bytes());
            body.extend_from_slice(&ERR_NOERROR.to_be_bytes());
            if !send_packet(conn, OP_REGISTER_RECORD_REPLY, ctx, &body) {
                break;
            }
            reported = true;
        }
        if !conn.wait_slice(PUBLISH_POLL_INTERVAL, ctx) {
            break;
        }
    }
}

/// Advertise a service until the guest cancels the request or closes the connection.
fn run_publication(
    conn: &MdnsConn,
    backend: &dyn MdnsBackend,
    ctx: [u8; 8],
    registration: &Registration,
) {
    let mut publication = backend.publish(registration);
    let mut reported = None;
    loop {
        let name = publication.name();
        if name != reported
            && let Some(name) = &name
        {
            let mut body = Vec::new();
            body.extend_from_slice(&FLAG_ADD.to_be_bytes());
            body.extend_from_slice(&0_u32.to_be_bytes());
            body.extend_from_slice(&ERR_NOERROR.to_be_bytes());
            push_cstr(&mut body, name);
            push_cstr(&mut body, &ensure_trailing_dot(&registration.regtype));
            push_cstr(&mut body, "local.");
            if !send_packet(conn, OP_REGISTER_REPLY, ctx, &body) {
                break;
            }
        }
        reported = name;
        if !conn.wait_slice(PUBLISH_POLL_INTERVAL, ctx) {
            break;
        }
    }
}

fn handle_browse_req(
    conn: &Arc<MdnsConn>,
    backend: &Arc<dyn MdnsBackend>,
    ctx: [u8; 8],
    payload: &[u8],
    errsd: Option<OwnedFd>,
    sub_workers: &mut Vec<JoinHandle<()>>,
) -> bool {
    let Ok((regtype, domain)) = parse_browse_payload(payload, errsd.is_some()) else {
        return send_ack(conn, errsd, ERR_BAD_PARAM);
    };
    if !send_ack(conn, errsd, ERR_NOERROR) {
        return false;
    }
    let conn_c = Arc::clone(conn);
    let back_c = Arc::clone(backend);
    sub_workers.push(thread::spawn(move || {
        run_browse_loop(&conn_c, &*back_c, ctx, &regtype, &domain);
    }));
    true
}

fn handle_resolve_req(
    conn: &Arc<MdnsConn>,
    backend: &Arc<dyn MdnsBackend>,
    ctx: [u8; 8],
    payload: &[u8],
    errsd: Option<OwnedFd>,
    sub_workers: &mut Vec<JoinHandle<()>>,
) -> bool {
    let Ok((name, regtype, domain)) = parse_resolve_payload(payload, errsd.is_some()) else {
        return send_ack(conn, errsd, ERR_BAD_PARAM);
    };
    if !send_ack(conn, errsd, ERR_NOERROR) {
        return false;
    }
    let conn_c = Arc::clone(conn);
    let back_c = Arc::clone(backend);
    sub_workers.push(thread::spawn(move || {
        if conn_c.is_cancelled_or_closed(ctx) {
            return;
        }
        if let Some(svc) = back_c.resolve(&name, &regtype, &domain) {
            let fullname = format_fullname(&svc.name, &svc.regtype, &svc.domain);
            let hosttarget = ensure_trailing_dot(&svc.hosttarget);
            send_resolve_reply(
                &conn_c,
                ctx,
                ERR_NOERROR,
                &fullname,
                &hosttarget,
                svc.port,
                &svc.txt_rdata,
            );
        } else {
            let fullname = format_fullname(&name, &regtype, &domain);
            send_resolve_reply(&conn_c, ctx, ERR_NO_SUCH_NAME, &fullname, "", 0, &[]);
        }
    }));
    true
}

fn handle_addrinfo_req(
    conn: &Arc<MdnsConn>,
    backend: &Arc<dyn MdnsBackend>,
    ctx: [u8; 8],
    payload: &[u8],
    errsd: Option<OwnedFd>,
    sub_workers: &mut Vec<JoinHandle<()>>,
) -> bool {
    let Ok((protocol, hostname)) = parse_addrinfo_payload(payload, errsd.is_some()) else {
        return send_ack(conn, errsd, ERR_BAD_PARAM);
    };
    if !send_ack(conn, errsd, ERR_NOERROR) {
        return false;
    }
    let conn_c = Arc::clone(conn);
    let back_c = Arc::clone(backend);
    sub_workers.push(thread::spawn(move || {
        if conn_c.is_cancelled_or_closed(ctx) {
            return;
        }
        let want_v4 = protocol == 0 || (protocol & 1) != 0;
        let want_v6 = protocol == 0 || (protocol & 2) != 0;
        let outcome = back_c.lookup_addr(&hostname, want_v4, want_v6);
        let items = build_addrinfo_items(outcome, want_v4, want_v6);
        send_record_batch(&conn_c, OP_ADDRINFO_REPLY, ctx, &hostname, &items);
    }));
    true
}

fn handle_query_req(
    conn: &Arc<MdnsConn>,
    backend: &Arc<dyn MdnsBackend>,
    ctx: [u8; 8],
    payload: &[u8],
    errsd: Option<OwnedFd>,
    sub_workers: &mut Vec<JoinHandle<()>>,
) -> bool {
    let Ok((fullname, rrtype, rrclass)) = parse_query_payload(payload, errsd.is_some()) else {
        return send_ack(conn, errsd, ERR_BAD_PARAM);
    };
    if !send_ack(conn, errsd, ERR_NOERROR) {
        return false;
    }
    let conn_c = Arc::clone(conn);
    let back_c = Arc::clone(backend);
    sub_workers.push(thread::spawn(move || {
        if conn_c.is_cancelled_or_closed(ctx) {
            return;
        }
        let items = back_c.query_record(&fullname, rrtype, rrclass);
        if matches!(rrtype, RRTYPE_PTR | RRTYPE_SRV | RRTYPE_TXT)
            && is_mdns_local_host(trim_trailing_dot(&fullname))
        {
            run_record_loop(&conn_c, &*back_c, ctx, &fullname, rrtype, items, |pause| {
                conn_c.wait_slice(pause, ctx)
            });
            return;
        }
        send_record_batch(&conn_c, OP_QUERY_REPLY, ctx, &fullname, &items);
    }));
    true
}

fn run_browse_loop(
    conn: &MdnsConn,
    backend: &dyn MdnsBackend,
    ctx: [u8; 8],
    regtype: &str,
    domain: &str,
) {
    type Key = (String, String, String);
    let mut known: BTreeMap<Key, DiscoveredService> = BTreeMap::new();
    let mut last_active = Instant::now();
    let mut active_next = false;

    loop {
        if conn.is_cancelled_or_closed(ctx) {
            break;
        }
        let mut found = backend.browse(regtype, domain, active_next);
        if !active_next && found.is_empty() && known.is_empty() {
            found = backend.browse(regtype, domain, true);
            last_active = Instant::now();
        }
        active_next = false;
        let current = collect_unique_services(&found);
        let events = diff_browse_events(&mut known, &current);
        if !events.is_empty() && !send_browse_batch(conn, ctx, &events) {
            break;
        }
        if !conn.wait_slice(BROWSE_POLL_INTERVAL, ctx) {
            break;
        }
        if last_active.elapsed() >= BROWSE_ACTIVE_INTERVAL {
            active_next = true;
            last_active = Instant::now();
        }
    }
}

/// Follow the records of a service until the client cancels. Like `mDNSResponder`, stay silent while
/// nobody on the network answers: a service can appear later, so its absence is not an error.
fn run_record_loop(
    conn: &MdnsConn,
    backend: &dyn MdnsBackend,
    ctx: [u8; 8],
    fullname: &str,
    rrtype: u16,
    mut found: Vec<RecordItem>,
    mut wait: impl FnMut(Duration) -> bool,
) {
    let mut known: Vec<RecordItem> = Vec::new();
    let mut missing_before = false;
    loop {
        found.retain(|item| item.err == ERR_NOERROR);
        // One lookup can miss a service that is still there. Two in a row mean that it left.
        let missing = found.is_empty() && !known.is_empty();
        if !missing || missing_before {
            let events = diff_record_events(&known, &found);
            if !events.is_empty() {
                if !send_record_batch(conn, OP_QUERY_REPLY, ctx, fullname, &events) {
                    break;
                }
                known = found;
            }
        }
        missing_before = missing;
        let settled = !known.is_empty() && !missing;
        let pause = if settled {
            BROWSE_ACTIVE_INTERVAL
        } else {
            BROWSE_POLL_INTERVAL
        };
        if !wait(pause) {
            break;
        }
        found = backend.query_record(fullname, rrtype, RRCLASS_IN);
    }
}

/// Removals come first, so a changed record never looks like two records of one service.
fn diff_record_events(known: &[RecordItem], found: &[RecordItem]) -> Vec<RecordItem> {
    let gone = known.iter().filter(|item| !found.contains(item));
    let new = found.iter().filter(|item| !known.contains(item));
    gone.map(|item| RecordItem {
        is_add: false,
        ..item.clone()
    })
    .chain(new.cloned())
    .collect()
}

fn collect_unique_services(
    services: &[DiscoveredService],
) -> BTreeMap<(String, String, String), DiscoveredService> {
    let mut map = BTreeMap::new();
    for svc in services {
        let key = (svc.name.clone(), svc.regtype.clone(), svc.domain.clone());
        map.entry(key).or_insert_with(|| svc.clone());
    }
    map
}

fn diff_browse_events(
    known: &mut BTreeMap<(String, String, String), DiscoveredService>,
    current: &BTreeMap<(String, String, String), DiscoveredService>,
) -> Vec<(DiscoveredService, bool)> {
    let mut events = Vec::new();
    for (key, svc) in current {
        if !known.contains_key(key) {
            events.push((svc.clone(), true));
        }
    }
    for (key, old) in known.iter() {
        if !current.contains_key(key) {
            events.push((old.clone(), false));
        }
    }
    *known = current.clone();
    events
}

fn build_addrinfo_items(
    outcome: AddrLookupOutcome,
    want_v4: bool,
    want_v6: bool,
) -> Vec<RecordItem> {
    match outcome {
        AddrLookupOutcome::NoSuchName => vec![RecordItem {
            err: ERR_NO_SUCH_NAME,
            rrtype: if want_v4 { RRTYPE_A } else { RRTYPE_AAAA },
            rrclass: RRCLASS_IN,
            rdata: Vec::new(),
            ttl: 0,
            is_add: false,
        }],
        AddrLookupOutcome::NoSuchRecord => {
            let mut out = Vec::new();
            if want_v4 {
                out.push(no_such_record_item(RRTYPE_A));
            }
            if want_v6 {
                out.push(no_such_record_item(RRTYPE_AAAA));
            }
            out
        }
        AddrLookupOutcome::Addresses { v4, v6 } => {
            let mut out = Vec::new();
            if want_v4 {
                push_family_records(&mut out, &v4, RRTYPE_A);
            }
            if want_v6 {
                push_family_records(&mut out, &v6, RRTYPE_AAAA);
            }
            out
        }
    }
}

fn push_family_records<const N: usize>(out: &mut Vec<RecordItem>, addrs: &[[u8; N]], rrtype: u16) {
    if addrs.is_empty() {
        out.push(no_such_record_item(rrtype));
        return;
    }
    for raw in addrs {
        out.push(RecordItem {
            err: ERR_NOERROR,
            rrtype,
            rrclass: RRCLASS_IN,
            rdata: raw.to_vec(),
            ttl: LOCAL_TTL_SECS,
            is_add: true,
        });
    }
}

fn no_such_record_item(rrtype: u16) -> RecordItem {
    RecordItem {
        err: ERR_NO_SUCH_RECORD,
        rrtype,
        rrclass: RRCLASS_IN,
        rdata: Vec::new(),
        ttl: 0,
        is_add: false,
    }
}

fn parse_browse_payload(payload: &[u8], has_errsd: bool) -> Result<(String, String), ()> {
    let mut off = 0_usize;
    if has_errsd {
        let _ = parse_cstr(payload, &mut off)?;
    }
    skip_u32_pair(payload, &mut off)?;
    let regtype = parse_cstr(payload, &mut off)?;
    let domain = parse_cstr(payload, &mut off)?;
    if regtype.trim().is_empty() {
        return Err(());
    }
    Ok((regtype, domain))
}

/// Returns `Ok(None)` for a complete request that cannot be advertised.
fn parse_register_payload(payload: &[u8], has_errsd: bool) -> Result<Option<Registration>, ()> {
    let mut off = 0_usize;
    if has_errsd {
        let _ = parse_cstr(payload, &mut off)?;
    }
    skip_u32_pair(payload, &mut off)?;
    let name = parse_cstr(payload, &mut off)?;
    let regtype = parse_cstr(payload, &mut off)?;
    let domain = parse_cstr(payload, &mut off)?;
    let _host = parse_cstr(payload, &mut off)?;
    let port = read_be_u16(payload, &mut off)?;
    let txt_len = usize::from(read_be_u16(payload, &mut off)?);
    let end = off.checked_add(txt_len).ok_or(())?;
    let txt = payload.get(off..end).ok_or(())?;
    if normalize_domain(&domain) != "local." {
        return Ok(None);
    }
    Ok(Registration::new(name, &regtype, port, txt))
}

/// Returns `Ok(None)` for a complete request for a record that cannot be announced.
fn parse_register_record_payload(
    payload: &[u8],
    has_errsd: bool,
) -> Result<Option<AddressRecord>, ()> {
    let mut off = 0_usize;
    if has_errsd {
        let _ = parse_cstr(payload, &mut off)?;
    }
    skip_u32_pair(payload, &mut off)?;
    let fullname = parse_cstr(payload, &mut off)?;
    let rrtype = read_be_u16(payload, &mut off)?;
    let rrclass = read_be_u16(payload, &mut off)?;
    let rdlen = usize::from(read_be_u16(payload, &mut off)?);
    let end = off.checked_add(rdlen).ok_or(())?;
    let rdata = payload.get(off..end).ok_or(())?;
    let is_address = matches!((rrtype, rdlen), (RRTYPE_A, 4) | (RRTYPE_AAAA, 16));
    if !is_address || rrclass != RRCLASS_IN {
        return Ok(None);
    }
    Ok(AddressRecord::new(&fullname, rdata))
}

fn parse_resolve_payload(payload: &[u8], has_errsd: bool) -> Result<(String, String, String), ()> {
    let mut off = 0_usize;
    if has_errsd {
        let _ = parse_cstr(payload, &mut off)?;
    }
    skip_u32_pair(payload, &mut off)?;
    let name = parse_cstr(payload, &mut off)?;
    let regtype = parse_cstr(payload, &mut off)?;
    let domain = parse_cstr(payload, &mut off)?;
    if name.is_empty() || regtype.trim().is_empty() {
        return Err(());
    }
    Ok((name, regtype, domain))
}

fn parse_addrinfo_payload(payload: &[u8], has_errsd: bool) -> Result<(u32, String), ()> {
    let mut off = 0_usize;
    if has_errsd {
        let _ = parse_cstr(payload, &mut off)?;
    }
    skip_u32_pair(payload, &mut off)?;
    let protocol = read_be_u32(payload, &mut off)?;
    let host = parse_cstr(payload, &mut off)?;
    Ok((protocol, host))
}

fn parse_query_payload(payload: &[u8], has_errsd: bool) -> Result<(String, u16, u16), ()> {
    let mut off = 0_usize;
    if has_errsd {
        let _ = parse_cstr(payload, &mut off)?;
    }
    skip_u32_pair(payload, &mut off)?;
    let fullname = parse_cstr(payload, &mut off)?;
    let rrtype = read_be_u16(payload, &mut off)?;
    let rrclass = read_be_u16(payload, &mut off)?;
    Ok((fullname, rrtype, rrclass))
}

fn skip_u32_pair(buf: &[u8], off: &mut usize) -> Result<(), ()> {
    let _ = read_be_u32(buf, off)?;
    let _ = read_be_u32(buf, off)?;
    Ok(())
}

fn read_be_u32(buf: &[u8], off: &mut usize) -> Result<u32, ()> {
    let next = off.checked_add(4).ok_or(())?;
    let slice = buf.get(*off..next).ok_or(())?;
    let arr: [u8; 4] = slice.try_into().map_err(|_| ())?;
    *off = next;
    Ok(u32::from_be_bytes(arr))
}

fn read_be_u16(buf: &[u8], off: &mut usize) -> Result<u16, ()> {
    let next = off.checked_add(2).ok_or(())?;
    let slice = buf.get(*off..next).ok_or(())?;
    let arr: [u8; 2] = slice.try_into().map_err(|_| ())?;
    *off = next;
    Ok(u16::from_be_bytes(arr))
}

fn parse_cstr(buf: &[u8], off: &mut usize) -> Result<String, ()> {
    let tail = buf.get(*off..).ok_or(())?;
    let nul_pos = tail.iter().position(|&b| b == 0).ok_or(())?;
    let raw = tail.get(..nul_pos).ok_or(())?;
    *off = off.saturating_add(nul_pos).saturating_add(1);
    Ok(String::from_utf8_lossy(raw).into_owned())
}

fn send_ack(conn: &MdnsConn, errsd: Option<OwnedFd>, code: i32) -> bool {
    let bytes = code.to_be_bytes();
    if let Some(fd) = errsd {
        let mut file = File::from(fd);
        return file.write_all(&bytes).is_ok();
    }
    conn.write_bytes(&bytes)
}

fn send_packet(conn: &MdnsConn, op: u32, ctx: [u8; 8], body: &[u8]) -> bool {
    let Ok(datalen) = u32::try_from(body.len()) else {
        return false;
    };
    let mut pkt = Vec::with_capacity(HEADER_LEN + body.len());
    pkt.extend_from_slice(&DNSSD_VERSION.to_be_bytes());
    pkt.extend_from_slice(&datalen.to_be_bytes());
    pkt.extend_from_slice(&0_u32.to_be_bytes());
    pkt.extend_from_slice(&op.to_be_bytes());
    pkt.extend_from_slice(&ctx);
    pkt.extend_from_slice(&0_u32.to_be_bytes());
    pkt.extend_from_slice(body);
    conn.write_bytes(&pkt)
}

fn send_browse_batch(conn: &MdnsConn, ctx: [u8; 8], events: &[(DiscoveredService, bool)]) -> bool {
    let Ok(mut writer) = conn.writer.lock() else {
        return false;
    };
    for (idx, (svc, is_add)) in events.iter().enumerate() {
        if conn.is_cancelled_or_closed(ctx) {
            break;
        }
        let cb_flags = if *is_add { FLAG_ADD } else { 0 }
            | if idx + 1 < events.len() {
                FLAG_MORE_COMING
            } else {
                0
            };
        let mut body = Vec::new();
        body.extend_from_slice(&cb_flags.to_be_bytes());
        body.extend_from_slice(&0_u32.to_be_bytes());
        body.extend_from_slice(&ERR_NOERROR.to_be_bytes());
        push_cstr(&mut body, &svc.name);
        push_cstr(&mut body, &svc.regtype);
        push_cstr(&mut body, &svc.domain);
        if !write_framed(&mut writer, OP_BROWSE_REPLY, ctx, &body) {
            return false;
        }
    }
    true
}

fn send_resolve_reply(
    conn: &MdnsConn,
    ctx: [u8; 8],
    err: i32,
    fullname: &str,
    hosttarget: &str,
    port: u16,
    txt_rdata: &[u8],
) -> bool {
    let txt_len = u16::try_from(txt_rdata.len()).unwrap_or(u16::MAX);
    let txt_slice = txt_rdata.get(..usize::from(txt_len)).unwrap_or(&[]);
    let mut body = Vec::with_capacity(24 + fullname.len() + hosttarget.len() + txt_slice.len());
    body.extend_from_slice(&0_u32.to_be_bytes());
    body.extend_from_slice(&0_u32.to_be_bytes());
    body.extend_from_slice(&err.to_be_bytes());
    push_cstr(&mut body, fullname);
    push_cstr(&mut body, hosttarget);
    body.extend_from_slice(&port.to_be_bytes());
    body.extend_from_slice(&txt_len.to_be_bytes());
    body.extend_from_slice(txt_slice);
    send_packet(conn, OP_RESOLVE_REPLY, ctx, &body)
}

fn send_record_batch(
    conn: &MdnsConn,
    reply_op: u32,
    ctx: [u8; 8],
    name: &str,
    items: &[RecordItem],
) -> bool {
    let Ok(mut writer) = conn.writer.lock() else {
        return false;
    };
    for (idx, it) in items.iter().enumerate() {
        if conn.is_cancelled_or_closed(ctx) {
            break;
        }
        let cb_flags = if it.is_add { FLAG_ADD } else { 0 }
            | if idx + 1 < items.len() {
                FLAG_MORE_COMING
            } else {
                0
            };
        let rdlen = u16::try_from(it.rdata.len()).unwrap_or(u16::MAX);
        let rdata = it.rdata.get(..usize::from(rdlen)).unwrap_or(&[]);
        let mut body = Vec::with_capacity(24 + name.len() + rdata.len());
        body.extend_from_slice(&cb_flags.to_be_bytes());
        body.extend_from_slice(&0_u32.to_be_bytes());
        body.extend_from_slice(&it.err.to_be_bytes());
        push_cstr(&mut body, name);
        body.extend_from_slice(&it.rrtype.to_be_bytes());
        body.extend_from_slice(&it.rrclass.to_be_bytes());
        body.extend_from_slice(&rdlen.to_be_bytes());
        body.extend_from_slice(rdata);
        body.extend_from_slice(&it.ttl.to_be_bytes());
        if !write_framed(&mut writer, reply_op, ctx, &body) {
            return false;
        }
    }
    true
}

fn write_framed(writer: &mut UnixStream, op: u32, ctx: [u8; 8], body: &[u8]) -> bool {
    let Ok(datalen) = u32::try_from(body.len()) else {
        return false;
    };
    let mut pkt = Vec::with_capacity(HEADER_LEN + body.len());
    pkt.extend_from_slice(&DNSSD_VERSION.to_be_bytes());
    pkt.extend_from_slice(&datalen.to_be_bytes());
    pkt.extend_from_slice(&0_u32.to_be_bytes());
    pkt.extend_from_slice(&op.to_be_bytes());
    pkt.extend_from_slice(&ctx);
    pkt.extend_from_slice(&0_u32.to_be_bytes());
    pkt.extend_from_slice(body);
    writer.write_all(&pkt).is_ok()
}

fn push_cstr(out: &mut Vec<u8>, s: &str) {
    out.extend_from_slice(s.as_bytes());
    out.push(0);
}

fn trim_trailing_dot(s: &str) -> &str {
    s.trim().trim_end_matches('.')
}

fn ensure_trailing_dot(s: &str) -> String {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        String::new()
    } else if trimmed.ends_with('.') {
        trimmed.to_owned()
    } else {
        format!("{trimmed}.")
    }
}

fn normalize_domain(domain: &str) -> String {
    let trimmed = domain.trim();
    if trimmed.is_empty() {
        "local.".to_owned()
    } else {
        ensure_trailing_dot(trimmed)
    }
}

fn is_mdns_local_host(trimmed_no_dot: &str) -> bool {
    trimmed_no_dot.eq_ignore_ascii_case("localhost")
        || trimmed_no_dot.eq_ignore_ascii_case("local")
        || trimmed_no_dot
            .as_bytes()
            .get(trimmed_no_dot.len().saturating_sub(6)..)
            .is_some_and(|tail| tail.eq_ignore_ascii_case(b".local"))
}

fn format_fullname(name: &str, regtype: &str, domain: &str) -> String {
    let r = ensure_trailing_dot(regtype);
    let d = normalize_domain(domain);
    format!("{}.{r}{d}", escape_label(name))
}

/// Escape a service name the way `DNSServiceConstructFullName` documents it.
fn escape_label(name: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(name.len());
    for ch in name.chars() {
        match ch {
            '.' | '\\' => out.extend(['\\', ch]),
            '\0'..=' ' => {
                write!(out, "\\{:03}", u32::from(ch)).ok();
            }
            _ => out.push(ch),
        }
    }
    out
}

/// Split an escaped full name at its first separating dot into the plain service name and the rest.
fn split_instance(fullname: &str) -> Option<(String, &str)> {
    let mut escaped = false;
    let dot = fullname.find(|ch| {
        let separates = ch == '.' && !escaped;
        escaped = ch == '\\' && !escaped;
        separates
    })?;
    let (name, rest) = fullname.split_at_checked(dot)?;
    Some((unescape_label(name), rest.strip_prefix('.')?))
}

fn address_outcome(addresses: &[IpAddr]) -> AddrLookupOutcome {
    let mut v4 = Vec::new();
    let mut v6 = Vec::new();
    for address in addresses {
        match address {
            IpAddr::V4(ip) => v4.push(ip.octets()),
            IpAddr::V6(ip) => v6.push(ip.octets()),
        }
    }
    if v4.is_empty() && v6.is_empty() {
        AddrLookupOutcome::NoSuchRecord
    } else {
        AddrLookupOutcome::Addresses { v4, v6 }
    }
}

fn lookup_system_addr(host: &str, want_v4: bool, want_v6: bool) -> AddrLookupOutcome {
    let Ok(addrs) = (host, 0).to_socket_addrs() else {
        return AddrLookupOutcome::NoSuchName;
    };
    let mut v4: Vec<[u8; 4]> = Vec::new();
    let mut v6: Vec<[u8; 16]> = Vec::new();
    for sock in addrs {
        match sock.ip() {
            IpAddr::V4(ip) if want_v4 && v4.len() < MAX_ADDR_ITEMS => {
                let raw = ip.octets();
                if !v4.contains(&raw) {
                    v4.push(raw);
                }
            }
            IpAddr::V6(ip) if want_v6 && v6.len() < MAX_ADDR_ITEMS => {
                let raw = ip.octets();
                if !v6.contains(&raw) {
                    v6.push(raw);
                }
            }
            IpAddr::V4(_) | IpAddr::V6(_) => {}
        }
    }
    if v4.is_empty() && v6.is_empty() {
        AddrLookupOutcome::NoSuchRecord
    } else {
        AddrLookupOutcome::Addresses { v4, v6 }
    }
}

fn run_avahi_browse(regtype: &str, domain: &str, active: bool) -> Vec<DiscoveredService> {
    let stripped_type = trim_trailing_dot(regtype);
    if stripped_type.is_empty() {
        return Vec::new();
    }
    let mut cmd = Command::new("avahi-browse");
    cmd.args(["-r", "-p", if active { "-t" } else { "-c" }, "-k", "-f"]);
    let stripped_domain = trim_trailing_dot(domain);
    if !stripped_domain.is_empty() && !stripped_domain.eq_ignore_ascii_case("local") {
        cmd.args(["-d", stripped_domain]);
    }
    if stripped_type.eq_ignore_ascii_case(META_SERVICES_REGTYPE) {
        cmd.arg("-a");
    } else {
        cmd.arg(stripped_type);
    }
    let Ok(output) = cmd.output() else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    parse_avahi_output(&stdout)
}

fn parse_avahi_output(stdout: &str) -> Vec<DiscoveredService> {
    let mut by_key: BTreeMap<(String, String, String), (u8, DiscoveredService)> = BTreeMap::new();
    for line in stdout.lines() {
        // The text records come last and may contain the separator.
        let fields: Vec<&str> = line.splitn(10, ';').collect();
        let kind = fields.first().copied().unwrap_or("");
        if kind != "+" && kind != "=" {
            continue;
        }
        let Some(entry) = parse_avahi_fields(&fields) else {
            continue;
        };
        let rank = avahi_entry_rank(kind, &fields);
        let key = (
            entry.name.clone(),
            entry.regtype.clone(),
            entry.domain.clone(),
        );
        let replace = by_key
            .get(&key)
            .is_none_or(|(prev_rank, _)| rank > *prev_rank);
        if replace {
            by_key.insert(key, (rank, entry));
        }
    }
    by_key.into_values().map(|(_, svc)| svc).collect()
}

fn avahi_entry_rank(kind: &str, fields: &[&str]) -> u8 {
    let iface = fields.get(1).copied().unwrap_or("");
    let proto = fields.get(2).copied().unwrap_or("");
    let mut score = if kind == "=" { 4_u8 } else { 0_u8 };
    if proto == "IPv4" {
        score = score.saturating_add(2);
    }
    if iface == "lo" {
        score = score.saturating_add(1);
    }
    score
}

fn parse_avahi_fields(fields: &[&str]) -> Option<DiscoveredService> {
    let name = unescape_label(fields.get(3)?);
    let regtype = ensure_trailing_dot(&unescape_label(fields.get(4)?));
    let domain = normalize_domain(&unescape_label(fields.get(5)?));
    if name.is_empty() || regtype.is_empty() {
        return None;
    }
    let hosttarget = fields
        .get(6)
        .map_or_default(|s| ensure_trailing_dot(&unescape_label(s)));
    let port = fields
        .get(8)
        .and_then(|s| s.trim().parse::<u16>().ok())
        .unwrap_or(0);
    let txt_rdata = fields
        .get(9)
        .map_or_else(|| vec![0], |raw| parse_avahi_txt_rdata(raw));
    Some(DiscoveredService {
        name,
        regtype,
        domain,
        hosttarget,
        port,
        txt_rdata,
    })
}

fn find_resolved_service(
    items: &[DiscoveredService],
    name: &str,
    regtype: &str,
    domain: &str,
) -> Option<DiscoveredService> {
    let want_reg = ensure_trailing_dot(regtype);
    let want_dom = normalize_domain(domain);
    items
        .iter()
        .find(|svc| {
            // iOS asks for the records in lower case.
            svc.name.eq_ignore_ascii_case(name)
                && svc.regtype.eq_ignore_ascii_case(&want_reg)
                && svc.domain.eq_ignore_ascii_case(&want_dom)
                && !svc.hosttarget.is_empty()
                && svc.port > 0
        })
        .cloned()
}

fn unescape_label(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0_usize;
    while let Some(&b) = bytes.get(i) {
        if b == b'\\'
            && let Some(d1) = bytes.get(i + 1)
            && let Some(d2) = bytes.get(i + 2)
            && let Some(d3) = bytes.get(i + 3)
            && d1.is_ascii_digit()
            && d2.is_ascii_digit()
            && d3.is_ascii_digit()
        {
            let val = u16::from(d1 - b'0') * 100 + u16::from(d2 - b'0') * 10 + u16::from(d3 - b'0');
            if let Ok(byte) = u8::try_from(val) {
                out.push(byte);
                i += 4;
                continue;
            }
        }
        if b == b'\\'
            && let Some(&literal) = bytes.get(i + 1)
        {
            out.push(literal);
            i += 2;
            continue;
        }
        out.push(b);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_avahi_txt_rdata(raw: &str) -> Vec<u8> {
    let mut out = Vec::new();
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '"' {
            continue;
        }
        let mut token = String::new();
        let mut escaped = false;
        for c in chars.by_ref() {
            if c == '"' && !escaped {
                break;
            }
            escaped = c == '\\' && !escaped;
            token.push(c);
        }
        let decoded = unescape_label(&token);
        let bytes = decoded.as_bytes();
        let len = usize::from(u8::try_from(bytes.len()).unwrap_or(u8::MAX));
        if let Some(chunk) = bytes.get(..len)
            && let Ok(len_byte) = u8::try_from(chunk.len())
        {
            out.push(len_byte);
            out.extend_from_slice(chunk);
        }
    }
    if out.is_empty() {
        out.push(0);
    }
    out
}

fn query_dns_record(
    backend: &dyn MdnsBackend,
    qname: &str,
    rrtype: u16,
    rrclass: u16,
) -> Vec<RecordItem> {
    if rrclass != RRCLASS_IN {
        return vec![no_such_record_item(rrtype)];
    }
    let trimmed = trim_trailing_dot(qname);
    if trimmed.is_empty() {
        return vec![RecordItem {
            err: ERR_NO_SUCH_NAME,
            rrtype,
            rrclass,
            rdata: Vec::new(),
            ttl: 0,
            is_add: false,
        }];
    }
    if is_mdns_local_host(trimmed) {
        return query_local_record(backend, trimmed, rrtype);
    }
    if rrtype == RRTYPE_A || rrtype == RRTYPE_AAAA {
        return query_addr(backend, trimmed, rrtype);
    }
    query_udp_dns_record(trimmed, rrtype, rrclass)
}

fn query_addr(backend: &dyn MdnsBackend, trimmed: &str, rrtype: u16) -> Vec<RecordItem> {
    match backend.lookup_addr(trimmed, rrtype == RRTYPE_A, rrtype == RRTYPE_AAAA) {
        AddrLookupOutcome::Addresses { v4, v6 } => {
            let mut out = Vec::new();
            if rrtype == RRTYPE_A {
                push_family_records(&mut out, &v4, RRTYPE_A);
            } else {
                push_family_records(&mut out, &v6, RRTYPE_AAAA);
            }
            out
        }
        AddrLookupOutcome::NoSuchName => vec![RecordItem {
            err: ERR_NO_SUCH_NAME,
            rrtype,
            rrclass: RRCLASS_IN,
            rdata: Vec::new(),
            ttl: 0,
            is_add: false,
        }],
        AddrLookupOutcome::NoSuchRecord => vec![no_such_record_item(rrtype)],
    }
}

fn query_local_record(backend: &dyn MdnsBackend, trimmed: &str, rrtype: u16) -> Vec<RecordItem> {
    match rrtype {
        RRTYPE_A | RRTYPE_AAAA => query_addr(backend, trimmed, rrtype),
        RRTYPE_PTR => query_local_ptr(backend, trimmed),
        RRTYPE_SRV | RRTYPE_TXT => query_local_srv_or_txt(backend, trimmed, rrtype),
        _ => vec![no_such_record_item(rrtype)],
    }
}

fn query_local_ptr(backend: &dyn MdnsBackend, trimmed: &str) -> Vec<RecordItem> {
    let Some((regtype, domain)) = split_regtype_and_domain(trimmed) else {
        return Vec::new();
    };
    let services = backend.browse(regtype, domain, false);
    let mut out = Vec::new();
    if trim_trailing_dot(regtype).eq_ignore_ascii_case(META_SERVICES_REGTYPE) {
        let mut seen = BTreeSet::new();
        for svc in services {
            if seen.insert((svc.regtype.clone(), svc.domain.clone())) {
                let target = format!("{}{}", svc.regtype, svc.domain);
                out.push(RecordItem {
                    err: ERR_NOERROR,
                    rrtype: RRTYPE_PTR,
                    rrclass: RRCLASS_IN,
                    rdata: encode_dns_labels_raw(&target),
                    ttl: LOCAL_TTL_SECS,
                    is_add: true,
                });
            }
        }
        return out;
    }
    for svc in services {
        out.push(RecordItem {
            err: ERR_NOERROR,
            rrtype: RRTYPE_PTR,
            rrclass: RRCLASS_IN,
            rdata: encode_service_fullname_wire(&svc.name, &svc.regtype, &svc.domain),
            ttl: LOCAL_TTL_SECS,
            is_add: true,
        });
    }
    out
}

fn query_local_srv_or_txt(
    backend: &dyn MdnsBackend,
    trimmed: &str,
    rrtype: u16,
) -> Vec<RecordItem> {
    let Some((instance, rest)) = split_instance(trimmed) else {
        return vec![no_such_record_item(rrtype)];
    };
    let Some((regtype, domain)) = split_regtype_and_domain(rest) else {
        return vec![no_such_record_item(rrtype)];
    };
    let Some(svc) = backend.resolve(&instance, regtype, domain) else {
        return vec![no_such_record_item(rrtype)];
    };
    let rdata = if rrtype == RRTYPE_TXT {
        svc.txt_rdata
    } else {
        let mut srv = Vec::with_capacity(6 + svc.hosttarget.len() + 2);
        srv.extend_from_slice(&0_u16.to_be_bytes());
        srv.extend_from_slice(&0_u16.to_be_bytes());
        srv.extend_from_slice(&svc.port.to_be_bytes());
        srv.extend_from_slice(&encode_dns_labels_raw(&svc.hosttarget));
        srv
    };
    vec![RecordItem {
        err: ERR_NOERROR,
        rrtype,
        rrclass: RRCLASS_IN,
        rdata,
        ttl: LOCAL_TTL_SECS,
        is_add: true,
    }]
}

fn split_regtype_and_domain(rest: &str) -> Option<(&str, &str)> {
    let prefix = format!("{META_SERVICES_REGTYPE}.");
    if let Some(dom) = rest.strip_prefix(&prefix) {
        return Some((META_SERVICES_REGTYPE, dom));
    }
    let (l1, after1) = rest.split_once('.')?;
    let (l2, dom) = after1.split_once('.')?;
    if !after1.is_empty() && l1.starts_with('_') && l2.starts_with('_') {
        let reg_len = l1.len() + 1 + l2.len();
        return Some((rest.get(..reg_len)?, dom));
    }
    None
}

fn encode_dns_labels_raw(fqdn: &str) -> Vec<u8> {
    let mut out = Vec::new();
    for label in trim_trailing_dot(fqdn).split('.').filter(|s| !s.is_empty()) {
        if let Ok(len) = u8::try_from(label.len())
            && len <= 63
        {
            out.push(len);
            out.extend_from_slice(label.as_bytes());
        }
    }
    out.push(0);
    out
}

fn encode_service_fullname_wire(name: &str, regtype: &str, domain: &str) -> Vec<u8> {
    let mut out = Vec::new();
    if let Ok(len) = u8::try_from(name.len())
        && len <= 63
    {
        out.push(len);
        out.extend_from_slice(name.as_bytes());
    }
    let rest = format!(
        "{}{}",
        ensure_trailing_dot(regtype),
        normalize_domain(domain)
    );
    out.extend_from_slice(&encode_dns_labels_raw(&rest));
    out
}

fn query_udp_dns_record(qname: &str, rrtype: u16, rrclass: u16) -> Vec<RecordItem> {
    let servers = resolv_conf_nameservers();
    let Some(pkt) = build_dns_query_packet(qname, rrtype, rrclass) else {
        return vec![no_such_record_item(rrtype)];
    };
    let mut recv_buf = vec![0_u8; 4096];
    for server in servers {
        let bind_addr = if server.is_ipv4() {
            "0.0.0.0:0"
        } else {
            "[::]:0"
        };
        let Ok(sock) = UdpSocket::bind(bind_addr) else {
            continue;
        };
        drop(sock.set_read_timeout(Some(Duration::from_secs(2))));
        if sock.send_to(&pkt, SocketAddr::new(server, 53)).is_err() {
            continue;
        }
        let Ok((n, _)) = sock.recv_from(&mut recv_buf) else {
            continue;
        };
        if let Some(resp) = recv_buf.get(..n)
            && let Some(items) = parse_dns_response(resp, rrtype)
        {
            return items;
        }
    }
    vec![no_such_record_item(rrtype)]
}

fn resolv_conf_nameservers() -> Vec<IpAddr> {
    let Ok(raw) = fs::read_to_string("/etc/resolv.conf") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for line in raw.lines() {
        let stripped = line.split('#').next().unwrap_or("").trim();
        if let Some(rest) = stripped.strip_prefix("nameserver")
            && let Ok(ip) = rest.trim().parse::<IpAddr>()
        {
            out.push(ip);
        }
    }
    out
}

fn build_dns_query_packet(qname: &str, rrtype: u16, rrclass: u16) -> Option<Vec<u8>> {
    let encoded_name = encode_dns_labels_raw(qname);
    if encoded_name.len() <= 1 {
        return None;
    }
    let mut pkt = Vec::with_capacity(16 + encoded_name.len());
    pkt.extend_from_slice(&0x5A1F_u16.to_be_bytes());
    pkt.extend_from_slice(&0x0100_u16.to_be_bytes());
    pkt.extend_from_slice(&1_u16.to_be_bytes());
    pkt.extend_from_slice(&[0_u8; 6]);
    pkt.extend_from_slice(&encoded_name);
    pkt.extend_from_slice(&rrtype.to_be_bytes());
    pkt.extend_from_slice(&rrclass.to_be_bytes());
    Some(pkt)
}

fn parse_dns_response(pkt: &[u8], want_type: u16) -> Option<Vec<RecordItem>> {
    let flags = read_u16_at(pkt, 2)?;
    let rcode = flags & 0x000F;
    if rcode == 3 {
        return Some(vec![RecordItem {
            err: ERR_NO_SUCH_NAME,
            rrtype: want_type,
            rrclass: RRCLASS_IN,
            rdata: Vec::new(),
            ttl: 0,
            is_add: false,
        }]);
    }
    let qdcount = read_u16_at(pkt, 4)?;
    let ancount = read_u16_at(pkt, 6)?;
    let mut off = 12_usize;
    for _ in 0..qdcount {
        skip_dns_name(pkt, &mut off).ok()?;
        off = off.checked_add(4)?;
    }
    let mut items = Vec::new();
    for _ in 0..ancount {
        if items.len() >= MAX_ADDR_ITEMS {
            break;
        }
        skip_dns_name(pkt, &mut off).ok()?;
        let rtype = read_be_u16(pkt, &mut off).ok()?;
        let rclass = read_be_u16(pkt, &mut off).ok()?;
        let ttl = read_be_u32(pkt, &mut off).ok()?;
        let rdlen = usize::from(read_be_u16(pkt, &mut off).ok()?);
        let next = off.checked_add(rdlen)?;
        let raw_rdata = pkt.get(off..next)?;
        if rtype == want_type {
            let expanded = expand_rr_rdata(pkt, rtype, off, raw_rdata);
            items.push(RecordItem {
                err: ERR_NOERROR,
                rrtype: rtype,
                rrclass: rclass,
                rdata: expanded,
                ttl,
                is_add: true,
            });
        }
        off = next;
    }
    if items.is_empty() {
        Some(vec![no_such_record_item(want_type)])
    } else {
        Some(items)
    }
}

fn expand_rr_rdata(pkt: &[u8], rtype: u16, rdata_off: usize, raw: &[u8]) -> Vec<u8> {
    if rtype == RRTYPE_PTR {
        let mut cursor = rdata_off;
        if let Ok(expanded) = expand_dns_name(pkt, &mut cursor) {
            return expanded;
        }
    } else if rtype == RRTYPE_SRV && raw.len() > 6 {
        let mut cursor = rdata_off + 6;
        if let Some(prefix) = raw.get(..6)
            && let Ok(target) = expand_dns_name(pkt, &mut cursor)
        {
            let mut out = Vec::with_capacity(6 + target.len());
            out.extend_from_slice(prefix);
            out.extend_from_slice(&target);
            return out;
        }
    }
    raw.to_vec()
}

fn read_u16_at(buf: &[u8], off: usize) -> Option<u16> {
    let slice = buf.get(off..off + 2)?;
    let arr: [u8; 2] = slice.try_into().ok()?;
    Some(u16::from_be_bytes(arr))
}

fn skip_dns_name(pkt: &[u8], off: &mut usize) -> Result<(), ()> {
    let mut jumps = 0_u8;
    let mut cur = *off;
    loop {
        let len = *pkt.get(cur).ok_or(())?;
        if len & 0xC0 == 0xC0 {
            let _ = pkt.get(cur + 1).ok_or(())?;
            if jumps == 0 {
                *off = cur + 2;
            }
            return Ok(());
        }
        cur += 1;
        if len == 0 {
            if jumps == 0 {
                *off = cur;
            }
            return Ok(());
        }
        cur = cur.checked_add(usize::from(len)).ok_or(())?;
        if cur > pkt.len() || jumps > 32 {
            return Err(());
        }
        jumps = jumps.saturating_add(1);
    }
}

fn expand_dns_name(pkt: &[u8], off: &mut usize) -> Result<Vec<u8>, ()> {
    let mut out = Vec::new();
    let mut cur = *off;
    let mut jumped = false;
    let mut steps = 0_u8;
    loop {
        let len = *pkt.get(cur).ok_or(())?;
        if len & 0xC0 == 0xC0 {
            let b2 = *pkt.get(cur + 1).ok_or(())?;
            let ptr = ((usize::from(len & 0x3F)) << 8) | usize::from(b2);
            if !jumped {
                *off = cur + 2;
                jumped = true;
            }
            cur = ptr;
            steps = steps.saturating_add(1);
            if steps > 16 {
                return Err(());
            }
            continue;
        }
        if len == 0 {
            out.push(0);
            if !jumped {
                *off = cur + 1;
            }
            return Ok(out);
        }
        let end = cur.checked_add(1 + usize::from(len)).ok_or(())?;
        let label = pkt.get(cur + 1..end).ok_or(())?;
        out.push(len);
        out.extend_from_slice(label);
        cur = end;
        steps = steps.saturating_add(1);
        if steps > 64 {
            return Err(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mdns_scm::send_with_fd;
    use std::io::Read;
    use std::net::{Ipv4Addr, Ipv6Addr};
    use std::os::fd::AsRawFd;

    #[derive(Default)]
    struct MockBackend {
        services: Mutex<Vec<DiscoveredService>>,
        published: Arc<Mutex<Vec<Registration>>>,
        addresses: Arc<Mutex<Vec<AddressRecord>>>,
    }

    /// Leaves the list when it is dropped.
    struct MockAddress {
        addresses: Arc<Mutex<Vec<AddressRecord>>>,
        record: AddressRecord,
    }

    impl Publication for MockAddress {
        fn name(&mut self) -> Option<String> {
            Some(self.record.name.clone())
        }
    }

    impl Drop for MockAddress {
        fn drop(&mut self) {
            let mut addresses = self.addresses.lock().unwrap();
            addresses.retain(|item| *item != self.record);
        }
    }

    /// Reports a conflict name and leaves the list when it is dropped.
    struct MockPublication {
        published: Arc<Mutex<Vec<Registration>>>,
        registration: Registration,
    }

    impl Publication for MockPublication {
        fn name(&mut self) -> Option<String> {
            Some(format!("{} #2", self.registration.name))
        }
    }

    impl Drop for MockPublication {
        fn drop(&mut self) {
            let mut published = self.published.lock().unwrap();
            published.retain(|item| *item != self.registration);
        }
    }

    impl MockBackend {
        fn set_services(&self, items: Vec<DiscoveredService>) {
            *self.services.lock().unwrap() = items;
        }
    }

    impl MdnsBackend for MockBackend {
        fn browse(&self, regtype: &str, domain: &str, _active: bool) -> Vec<DiscoveredService> {
            let is_meta = trim_trailing_dot(regtype).eq_ignore_ascii_case(META_SERVICES_REGTYPE);
            let want_reg = ensure_trailing_dot(regtype);
            let want_dom = normalize_domain(domain);
            self.services
                .lock()
                .unwrap()
                .iter()
                .filter(|s| (is_meta || s.regtype == want_reg) && s.domain == want_dom)
                .cloned()
                .collect()
        }

        fn resolve(&self, name: &str, regtype: &str, domain: &str) -> Option<DiscoveredService> {
            let items = self.browse(regtype, domain, false);
            find_resolved_service(&items, name, regtype, domain)
        }

        fn lookup_addr(&self, host: &str, want_v4: bool, want_v6: bool) -> AddrLookupOutcome {
            let trimmed = trim_trailing_dot(host);
            if is_mdns_local_host(trimmed) {
                let addresses = self.addresses.lock().unwrap();
                let own = addresses.iter().find(|record| record.name == trimmed);
                return address_outcome(&[match own {
                    Some(record) => record.address,
                    None if want_v4 => Ipv4Addr::LOCALHOST.into(),
                    None => {
                        assert!(want_v6);
                        Ipv6Addr::LOCALHOST.into()
                    }
                }]);
            }
            AddrLookupOutcome::NoSuchName
        }

        fn query_record(&self, qname: &str, rrtype: u16, rrclass: u16) -> Vec<RecordItem> {
            query_dns_record(self, qname, rrtype, rrclass)
        }

        fn publish(&self, registration: &Registration) -> Box<dyn Publication> {
            self.published.lock().unwrap().push(registration.clone());
            Box::new(MockPublication {
                published: Arc::clone(&self.published),
                registration: registration.clone(),
            })
        }

        fn publish_address(&self, record: &AddressRecord) -> Box<dyn Publication> {
            self.addresses.lock().unwrap().push(record.clone());
            Box::new(MockAddress {
                addresses: Arc::clone(&self.addresses),
                record: record.clone(),
            })
        }
    }

    fn record_body(name: &str, rrtype: u16, rdata: &[u8]) -> Vec<u8> {
        let mut body = vec![0_u8; 8];
        push_cstr(&mut body, name);
        body.extend_from_slice(&rrtype.to_be_bytes());
        body.extend_from_slice(&RRCLASS_IN.to_be_bytes());
        body.extend_from_slice(&u16::try_from(rdata.len()).unwrap().to_be_bytes());
        body.extend_from_slice(rdata);
        body.extend_from_slice(&0_u32.to_be_bytes());
        body
    }

    /// A request about the record with the given number, and the answer to it.
    fn record_request(client: &mut UnixStream, op: u32, index: u32, body: &[u8]) -> i32 {
        let mut request = build_req(op, u64::from(index) + 0x50, body);
        request[24..28].copy_from_slice(&index.to_be_bytes());
        client.write_all(&request).unwrap();
        read_ack(client)
    }

    fn wait_for_addresses(backend: &MockBackend, count: usize) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while backend.addresses.lock().unwrap().len() != count {
            assert!(Instant::now() < deadline, "expected {count} addresses");
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn announces_addresses_until_they_are_removed_or_the_client_leaves() {
        let (_dir, sock, shutdown, backend, handle) = spawn_test_bridge("record", vec![]);
        let mut client = UnixStream::connect(&sock).unwrap();
        for index in [0, 1] {
            let body = record_body(&format!("peer-{index}.local."), RRTYPE_A, &[10, 0, 0, 7]);
            let ack = record_request(&mut client, OP_REGISTER_RECORD_REQUEST, index, &body);
            assert_eq!(ack, ERR_NOERROR);
            let (op, ctx, reply) = read_reply(&mut client);
            assert_eq!(
                (op, ctx),
                (OP_REGISTER_RECORD_REPLY, u64::from(index) + 0x50)
            );
            assert_eq!(reply, [0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0]);
        }
        let query = |name| {
            backend.query_record(name, RRTYPE_A, RRCLASS_IN)[0]
                .rdata
                .clone()
        };
        assert_eq!(query("peer-0.local"), [10, 0, 0, 7]);

        let mut other = UnixStream::connect(&sock).unwrap();
        let remove = |client: &mut UnixStream, index| {
            record_request(client, OP_REMOVE_RECORD_REQUEST, index, &[0; 4])
        };
        assert_eq!(remove(&mut other, 0), ERR_BAD_REFERENCE);
        assert_eq!(remove(&mut client, 0), ERR_NOERROR);
        assert_eq!(remove(&mut client, 0), ERR_BAD_REFERENCE);
        wait_for_addresses(&backend, 1);
        assert_eq!(query("peer-1.local"), [10, 0, 0, 7]);
        assert_eq!(query("peer-0.local"), [127, 0, 0, 1]);

        drop(client);
        wait_for_addresses(&backend, 0);
        drop(other);
        stop_test_bridge(&sock, &shutdown, handle);
    }

    #[test]
    fn refuses_records_that_are_not_addresses() {
        let (_dir, sock, shutdown, backend, handle) = spawn_test_bridge("no-record", vec![]);
        let mut client = UnixStream::connect(&sock).unwrap();
        let good = record_body("peer.local", RRTYPE_A, &[10, 0, 0, 7]);
        for (body, expected) in [
            (
                record_body("peer.local", RRTYPE_TXT, b"\x03a=b"),
                ERR_UNSUPPORTED,
            ),
            (
                record_body("peer.local", RRTYPE_A, &[10, 0, 7]),
                ERR_UNSUPPORTED,
            ),
            (
                record_body("example.com", RRTYPE_A, &[10, 0, 0, 7]),
                ERR_UNSUPPORTED,
            ),
            (good[..good.len() - 6].to_vec(), ERR_BAD_PARAM),
            (Vec::new(), ERR_BAD_PARAM),
        ] {
            let ack = record_request(&mut client, OP_REGISTER_RECORD_REQUEST, 0, &body);
            assert_eq!(ack, expected);
        }
        assert!(backend.addresses.lock().unwrap().is_empty());
        drop(client);
        stop_test_bridge(&sock, &shutdown, handle);
    }

    fn expo_service() -> DiscoveredService {
        DiscoveredService {
            name: "Harbour".to_owned(),
            regtype: "_expo._tcp.".to_owned(),
            domain: "local.".to_owned(),
            hosttarget: "xdev-192-168-10-210.local.".to_owned(),
            port: 8081,
            txt_rdata: parse_avahi_txt_rdata("\"slug=harbour-mobile\" \"name=Harbour\\032App\""),
        }
    }

    fn build_req(op: u32, ctx: u64, body: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(HEADER_LEN + body.len());
        out.extend_from_slice(&DNSSD_VERSION.to_be_bytes());
        out.extend_from_slice(&u32::try_from(body.len()).unwrap().to_be_bytes());
        out.extend_from_slice(&0_u32.to_be_bytes());
        out.extend_from_slice(&op.to_be_bytes());
        out.extend_from_slice(&ctx.to_be_bytes());
        out.extend_from_slice(&0_u32.to_be_bytes());
        out.extend_from_slice(body);
        out
    }

    fn read_reply(sock: &mut UnixStream) -> (u32, u64, Vec<u8>) {
        let mut hdr = [0_u8; HEADER_LEN];
        sock.read_exact(&mut hdr).unwrap();
        let h = parse_header(&hdr).unwrap();
        assert_eq!(h.version, DNSSD_VERSION);
        let mut body = vec![0_u8; h.datalen as usize];
        sock.read_exact(&mut body).unwrap();
        (h.op, u64::from_be_bytes(h.ctx), body)
    }

    struct TempSockDir(std::path::PathBuf);

    impl TempSockDir {
        fn new(tag: &str) -> Self {
            static SEQ: AtomicUsize = AtomicUsize::new(0);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::path::PathBuf::from(format!(
                "/tmp/xsim-mdns-test-{tag}-{}-{n}",
                std::process::id()
            ));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempSockDir {
        fn drop(&mut self) {
            drop(fs::remove_dir_all(&self.0));
        }
    }

    fn spawn_test_bridge(
        tag: &str,
        services: Vec<DiscoveredService>,
    ) -> (
        TempSockDir,
        std::path::PathBuf,
        Arc<AtomicBool>,
        Arc<MockBackend>,
        JoinHandle<()>,
    ) {
        let dir = TempSockDir::new(tag);
        let sock_path = dir.0.join("mdns.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();
        let shutdown = Arc::new(AtomicBool::new(false));
        let backend = Arc::new(MockBackend::default());
        backend.set_services(services);
        let handle = spawn_mdns_bridge_with_backend(
            listener,
            Arc::clone(&shutdown),
            Arc::clone(&backend) as Arc<dyn MdnsBackend>,
        );
        (dir, sock_path, shutdown, backend, handle)
    }

    fn stop_test_bridge(sock: &std::path::Path, shutdown: &AtomicBool, handle: JoinHandle<()>) {
        shutdown.store(true, Ordering::SeqCst);
        drop(UnixStream::connect(sock));
        handle.join().unwrap();
    }

    #[test]
    fn persistent_accept_errors_back_off_and_recover() {
        let dir = TempSockDir::new("retry");
        let path = dir.0.join("mdns.sock");
        let listener = UnixListener::bind(&path).unwrap();
        listener.set_nonblocking(true).unwrap();
        let mut reported = false;
        let start = Instant::now();
        for _ in 0..3 {
            assert!(accept_client(&listener, &mut reported).is_none());
            assert!(reported);
        }
        assert!(start.elapsed() >= ACCEPT_RETRY_DELAY * 3);
        let _client = UnixStream::connect(path).unwrap();
        assert!(accept_client(&listener, &mut reported).is_some());
        assert!(!reported);
    }

    #[test]
    fn reaps_finished_workers_while_a_client_stays_connected() {
        let (client, mut peer) = UnixStream::pair().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let live = thread::spawn(move || {
            assert_eq!(peer.read(&mut [0]).unwrap(), 0);
        });
        let finished = thread::spawn(|| {});
        let deadline = Instant::now() + Duration::from_secs(5);
        while !finished.is_finished() {
            assert!(Instant::now() < deadline);
            thread::yield_now();
        }
        let live_id = live.thread().id();
        let mut workers = vec![live, finished];
        join_finished(&mut workers);
        assert_eq!(workers.len(), 1);
        let remaining = workers.pop().unwrap();
        assert_eq!(remaining.thread().id(), live_id);
        drop(client);
        remaining.join().unwrap();
    }

    #[test]
    fn shutdown_drains_idle_partial_and_advertising_clients() {
        let (_dir, sock, shutdown, backend, handle) = spawn_test_bridge("drain", vec![]);
        let mut idle = UnixStream::connect(&sock).unwrap();
        idle.write_all(&build_req(OP_CONNECTION_REQUEST, 1, &[]))
            .unwrap();
        assert_eq!(read_ack(&mut idle), ERR_NOERROR);
        let mut partial = UnixStream::connect(&sock).unwrap();
        partial.write_all(&[0]).unwrap();
        let mut active = UnixStream::connect(&sock).unwrap();
        let body = register_body("App", "_http._tcp", "", &[]);
        active
            .write_all(&build_req(OP_REGISTER_REQUEST, 2, &body))
            .unwrap();
        assert_eq!(read_ack(&mut active), ERR_NOERROR);
        assert_eq!(read_reply(&mut active).0, OP_REGISTER_REPLY);
        assert_eq!(backend.published.lock().unwrap().len(), 1);

        shutdown.store(true, Ordering::Release);
        drop(UnixStream::connect(&sock));
        let deadline = Instant::now() + Duration::from_secs(5);
        while !handle.is_finished() {
            assert!(Instant::now() < deadline, "bridge did not shut down");
            thread::sleep(Duration::from_millis(5));
        }
        handle.join().unwrap();
        assert!(backend.published.lock().unwrap().is_empty());
        assert_eq!(idle.read(&mut [0]).unwrap(), 0);
        assert_eq!(active.read(&mut [0]).unwrap(), 0);
    }

    fn register_body(name: &str, regtype: &str, domain: &str, txt: &[u8]) -> Vec<u8> {
        let mut body = vec![0_u8; 8];
        for text in [name, regtype, domain, ""] {
            push_cstr(&mut body, text);
        }
        body.extend_from_slice(&8080_u16.to_be_bytes());
        body.extend_from_slice(&u16::try_from(txt.len()).unwrap().to_be_bytes());
        body.extend_from_slice(txt);
        body
    }

    fn read_ack(sock: &mut UnixStream) -> i32 {
        let mut ack = [0_u8; 4];
        sock.read_exact(&mut ack).unwrap();
        i32::from_be_bytes(ack)
    }

    #[test]
    fn registers_a_service_until_the_request_is_cancelled() {
        let (_dir, sock_path, shutdown, backend, handle) = spawn_test_bridge("register", vec![]);
        let mut client = UnixStream::connect(&sock_path).unwrap();
        let body = register_body("App", "_http._tcp", "", b"\x03a=b");
        client
            .write_all(&build_req(OP_REGISTER_REQUEST, 7, &body))
            .unwrap();
        assert_eq!(read_ack(&mut client), ERR_NOERROR);
        let (op, ctx, reply) = read_reply(&mut client);
        assert_eq!((op, ctx), (OP_REGISTER_REPLY, 7));
        let mut want = [FLAG_ADD.to_be_bytes(), [0; 4], [0; 4]].concat();
        want.extend_from_slice(b"App #2\0_http._tcp.\0local.\0");
        assert_eq!(reply, want);
        let published = || backend.published.lock().unwrap().clone();
        assert_eq!(published().len(), 1);
        assert_eq!(published()[0].port, 8080);
        assert_eq!(published()[0].txt, [b"a=b".to_vec()]);

        client
            .write_all(&build_req(OP_CANCEL_REQUEST, 7, &[]))
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        while !published().is_empty() {
            assert!(Instant::now() < deadline, "still advertised");
            thread::sleep(Duration::from_millis(5));
        }
        stop_test_bridge(&sock_path, &shutdown, handle);
    }

    #[test]
    fn refuses_registrations_that_cannot_be_advertised() {
        let (_dir, sock_path, shutdown, backend, handle) = spawn_test_bridge("refuse", vec![]);
        let mut short_txt = register_body("App", "_http._tcp", "local", b"\x03a=b");
        short_txt.pop();
        for body in [
            register_body("App", "http", "", &[]),
            register_body("App", "_http._tcp", "example.com.", &[]),
            short_txt,
            vec![0; 7],
        ] {
            let mut client = UnixStream::connect(&sock_path).unwrap();
            client
                .write_all(&build_req(OP_REGISTER_REQUEST, 7, &body))
                .unwrap();
            assert_eq!(read_ack(&mut client), ERR_BAD_PARAM);
        }
        assert!(backend.published.lock().unwrap().is_empty());
        stop_test_bridge(&sock_path, &shutdown, handle);
    }

    #[test]
    fn parses_avahi_lines_with_escapes_and_prefers_resolved_ipv4() {
        let sample = "\
+;veth1;IPv6;Harbour;_expo._tcp;local\n\
=;veth1;IPv6;Harbour;_expo._tcp;local;xdev.local;192.168.10.210;8081;\"name=Harbour\\032App\"\n\
=;lo;IPv4;Harbour;_expo._tcp;local;xdev.local;127.0.0.1;8081;\"slug=harbour\" \"name=Harbour\\032App\"\n";
        let items = parse_avahi_output(sample);
        assert_eq!(items.len(), 1);
        let svc = &items[0];
        assert_eq!(svc.name, "Harbour");
        assert_eq!(svc.regtype, "_expo._tcp.");
        assert_eq!(svc.domain, "local.");
        assert_eq!(svc.hosttarget, "xdev.local.");
        assert_eq!(svc.port, 8081);
        assert!(svc.txt_rdata.windows(16).any(|w| w == b"name=Harbour App"));
    }

    #[test]
    fn connection_getproperty_and_addrinfo_local_work_over_scm_rights() {
        let (_dir, sock_path, shutdown, _backend, handle) = spawn_test_bridge("addr", vec![]);
        let mut client = UnixStream::connect(&sock_path).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();

        client
            .write_all(&build_req(OP_CONNECTION_REQUEST, 1, &[]))
            .unwrap();
        let mut ack = [0_u8; 4];
        client.read_exact(&mut ack).unwrap();
        assert_eq!(i32::from_be_bytes(ack), ERR_NOERROR);

        client
            .write_all(&build_req(OP_GETPROPERTY_REQUEST, 2, b"DaemonVersion\0"))
            .unwrap();
        let mut prop = [0_u8; 12];
        client.read_exact(&mut prop).unwrap();
        assert_eq!(
            u32::from_be_bytes(prop[8..12].try_into().unwrap()),
            DNSSD_DAEMON_VERSION
        );

        let (mut err_rx, err_tx) = UnixStream::pair().unwrap();
        let mut body = Vec::new();
        push_cstr(&mut body, "");
        body.extend_from_slice(&[0_u8; 12]);
        push_cstr(&mut body, "xdev-192-168-10-210.local.");
        send_with_fd(
            &client,
            &build_req(OP_ADDRINFO_REQUEST, 0xCAFE, &body),
            Some(err_tx.as_raw_fd()),
        )
        .unwrap();
        drop(err_tx);
        err_rx.read_exact(&mut ack).unwrap();
        assert_eq!(i32::from_be_bytes(ack), ERR_NOERROR);

        let (op1, ctx1, body1) = read_reply(&mut client);
        assert_eq!((op1, ctx1), (OP_ADDRINFO_REPLY, 0xCAFE));
        let mut off = 12_usize;
        assert_eq!(
            parse_cstr(&body1, &mut off).unwrap(),
            "xdev-192-168-10-210.local."
        );
        assert_eq!(read_be_u16(&body1, &mut off).unwrap(), RRTYPE_A);
        assert_eq!(read_be_u16(&body1, &mut off).unwrap(), RRCLASS_IN);
        assert_eq!(read_be_u16(&body1, &mut off).unwrap(), 4);
        assert_eq!(&body1[off..off + 4], &[127, 0, 0, 1]);

        let (op2, ctx2, body2) = read_reply(&mut client);
        assert_eq!((op2, ctx2), (OP_ADDRINFO_REPLY, 0xCAFE));
        let mut off2 = 8_usize;
        assert_eq!(
            i32::from_be_bytes(read_be_u32(&body2, &mut off2).unwrap().to_be_bytes()),
            ERR_NO_SUCH_RECORD
        );
        drop(client);
        stop_test_bridge(&sock_path, &shutdown, handle);
    }

    #[test]
    fn browse_emits_add_and_remove_for_expo_service() {
        let (_dir, sock_path, shutdown, backend, handle) =
            spawn_test_bridge("browse", vec![expo_service()]);
        let mut client = UnixStream::connect(&sock_path).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();

        let (mut err_rx, err_tx) = UnixStream::pair().unwrap();
        let mut browse_body = Vec::new();
        push_cstr(&mut browse_body, "");
        browse_body.extend_from_slice(&[0_u8; 8]);
        push_cstr(&mut browse_body, "_expo._tcp");
        push_cstr(&mut browse_body, "");
        send_with_fd(
            &client,
            &build_req(OP_BROWSE_REQUEST, 10, &browse_body),
            Some(err_tx.as_raw_fd()),
        )
        .unwrap();
        drop(err_tx);
        let mut ack = [0_u8; 4];
        err_rx.read_exact(&mut ack).unwrap();
        assert_eq!(i32::from_be_bytes(ack), ERR_NOERROR);

        let (op, ctx, body) = read_reply(&mut client);
        assert_eq!((op, ctx), (OP_BROWSE_REPLY, 10));
        let mut off = 0_usize;
        assert_eq!(read_be_u32(&body, &mut off).unwrap(), FLAG_ADD);
        let _ifidx = read_be_u32(&body, &mut off).unwrap();
        assert_eq!(read_be_u32(&body, &mut off).unwrap(), 0);
        assert_eq!(parse_cstr(&body, &mut off).unwrap(), "Harbour");
        assert_eq!(parse_cstr(&body, &mut off).unwrap(), "_expo._tcp.");
        assert_eq!(parse_cstr(&body, &mut off).unwrap(), "local.");

        backend.set_services(vec![]);
        let (op_rm, ctx_rm, body_rm) = read_reply(&mut client);
        assert_eq!((op_rm, ctx_rm), (OP_BROWSE_REPLY, 10));
        let mut rm_off = 0_usize;
        assert_eq!(read_be_u32(&body_rm, &mut rm_off).unwrap(), 0);
        client
            .write_all(&build_req(OP_CANCEL_REQUEST, 10, &[]))
            .unwrap();
        drop(client);
        stop_test_bridge(&sock_path, &shutdown, handle);
    }

    #[test]
    fn resolve_and_query_ptr_srv_txt_return_expo_records() {
        let (_dir, sock_path, shutdown, _backend, handle) =
            spawn_test_bridge("res", vec![expo_service()]);
        let mut client = UnixStream::connect(&sock_path).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut ack = [0_u8; 4];

        let mut res_body = vec![0_u8; 8];
        push_cstr(&mut res_body, "Harbour");
        push_cstr(&mut res_body, "_expo._tcp");
        push_cstr(&mut res_body, "local.");
        client
            .write_all(&build_req(OP_RESOLVE_REQUEST, 11, &res_body))
            .unwrap();
        client.read_exact(&mut ack).unwrap();
        assert_eq!(i32::from_be_bytes(ack), ERR_NOERROR);

        let (rop, rctx, rbody) = read_reply(&mut client);
        assert_eq!((rop, rctx), (OP_RESOLVE_REPLY, 11));
        let mut roff = 12_usize;
        assert_eq!(
            parse_cstr(&rbody, &mut roff).unwrap(),
            "Harbour._expo._tcp.local."
        );
        assert_eq!(
            parse_cstr(&rbody, &mut roff).unwrap(),
            "xdev-192-168-10-210.local."
        );
        assert_eq!(read_be_u16(&rbody, &mut roff).unwrap(), 8081);
        let txt_len = usize::from(read_be_u16(&rbody, &mut roff).unwrap());
        assert!(
            rbody[roff..roff + txt_len]
                .windows(19)
                .any(|w| w == b"slug=harbour-mobile")
        );

        for (rrtype, expect_min_len) in [(RRTYPE_SRV, 7), (RRTYPE_TXT, 5), (RRTYPE_PTR, 10)] {
            let qname = if rrtype == RRTYPE_PTR {
                "_services._dns-sd._udp.local."
            } else {
                "Harbour._expo._tcp.local."
            };
            let mut qbody = vec![0_u8; 8];
            push_cstr(&mut qbody, qname);
            qbody.extend_from_slice(&rrtype.to_be_bytes());
            qbody.extend_from_slice(&RRCLASS_IN.to_be_bytes());
            client
                .write_all(&build_req(OP_QUERY_REQUEST, 12 + u64::from(rrtype), &qbody))
                .unwrap();
            client.read_exact(&mut ack).unwrap();
            let (qop, _, qrep) = read_reply(&mut client);
            assert_eq!(qop, OP_QUERY_REPLY);
            let mut qoff = 12_usize;
            assert_eq!(parse_cstr(&qrep, &mut qoff).unwrap(), qname);
            assert_eq!(read_be_u16(&qrep, &mut qoff).unwrap(), rrtype);
            assert_eq!(read_be_u16(&qrep, &mut qoff).unwrap(), RRCLASS_IN);
            assert!(usize::from(read_be_u16(&qrep, &mut qoff).unwrap()) >= expect_min_len);
        }
        drop(client);
        stop_test_bridge(&sock_path, &shutdown, handle);
    }

    #[test]
    fn handles_missing_resolve_unsupported_op_and_instance_ptr_a_aaaa() {
        let (_dir, sock_path, shutdown, _backend, handle) =
            spawn_test_bridge("neg", vec![expo_service()]);
        let mut client = UnixStream::connect(&sock_path).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut ack = [0_u8; 4];

        client.write_all(&build_req(999, 1, &[])).unwrap();
        client.read_exact(&mut ack).unwrap();
        assert_eq!(i32::from_be_bytes(ack), ERR_UNSUPPORTED);

        let mut res_miss = vec![0_u8; 8];
        push_cstr(&mut res_miss, "Absent");
        push_cstr(&mut res_miss, "_expo._tcp");
        push_cstr(&mut res_miss, "local.");
        client
            .write_all(&build_req(OP_RESOLVE_REQUEST, 2, &res_miss))
            .unwrap();
        client.read_exact(&mut ack).unwrap();
        assert_eq!(i32::from_be_bytes(ack), ERR_NOERROR);
        let (rop, rctx, rbody) = read_reply(&mut client);
        assert_eq!((rop, rctx), (OP_RESOLVE_REPLY, 2));
        let mut roff = 8_usize;
        assert_eq!(
            i32::from_be_bytes(read_be_u32(&rbody, &mut roff).unwrap().to_be_bytes()),
            ERR_NO_SUCH_NAME
        );

        for (rrtype, qname, expect_len) in [
            (RRTYPE_PTR, "_expo._tcp.local.", 20_usize),
            (RRTYPE_A, "xdev.local.", 4_usize),
            (RRTYPE_AAAA, "xdev.local.", 16_usize),
        ] {
            let mut qbody = vec![0_u8; 8];
            push_cstr(&mut qbody, qname);
            qbody.extend_from_slice(&rrtype.to_be_bytes());
            qbody.extend_from_slice(&RRCLASS_IN.to_be_bytes());
            client
                .write_all(&build_req(OP_QUERY_REQUEST, u64::from(rrtype), &qbody))
                .unwrap();
            client.read_exact(&mut ack).unwrap();
            let (qop, _, qrep) = read_reply(&mut client);
            assert_eq!(qop, OP_QUERY_REPLY);
            let mut qoff = 12_usize;
            assert_eq!(parse_cstr(&qrep, &mut qoff).unwrap(), qname);
            assert_eq!(read_be_u16(&qrep, &mut qoff).unwrap(), rrtype);
            let _ = read_be_u16(&qrep, &mut qoff).unwrap();
            assert!(usize::from(read_be_u16(&qrep, &mut qoff).unwrap()) >= expect_len);
        }
        drop(client);
        stop_test_bridge(&sock_path, &shutdown, handle);
    }

    /// Flags, error and data of a query reply.
    fn read_record(sock: &mut UnixStream) -> (u32, i32, Vec<u8>) {
        let (op, _, body) = read_reply(sock);
        assert_eq!(op, OP_QUERY_REPLY);
        let mut off = 0_usize;
        let flags = read_be_u32(&body, &mut off).unwrap();
        off = 8;
        let err = i32::from_be_bytes(read_be_u32(&body, &mut off).unwrap().to_be_bytes());
        let _name = parse_cstr(&body, &mut off).unwrap();
        off += 4;
        let len = usize::from(read_be_u16(&body, &mut off).unwrap());
        (flags, err, body[off..off + len].to_vec())
    }

    #[test]
    fn a_text_query_waits_for_its_service_and_follows_changes() {
        let (mut client, server) = UnixStream::pair().unwrap();
        client.set_nonblocking(true).unwrap();
        let conn = MdnsConn::new(server, Arc::new(AtomicBool::new(false)));
        let backend = MockBackend::default();
        let name = "Harbour._expo._tcp.local.";
        let initial = backend.query_record(name, RRTYPE_TXT, RRCLASS_IN);
        let mut service = expo_service();
        let old = service.txt_rdata.clone();
        let new = b"\x03v=2".to_vec();
        let mut polls = 0;
        // Drive each lookup after checking exactly what reached the socket on the prior one.
        run_record_loop(
            &conn,
            &backend,
            [5; 8],
            name,
            RRTYPE_TXT,
            initial,
            |pause| {
                polls += 1;
                let expected = if matches!(polls, 2 | 3) {
                    BROWSE_ACTIVE_INTERVAL
                } else {
                    BROWSE_POLL_INTERVAL
                };
                assert_eq!(pause, expected);
                match polls {
                    1 | 4 => {
                        // No early refusal and no removal after just one missed lookup.
                        let silent = client.read(&mut [0]).unwrap_err().kind();
                        assert_eq!(silent, std::io::ErrorKind::WouldBlock);
                        if polls == 1 {
                            backend.set_services(vec![service.clone()]);
                        }
                    }
                    2 => {
                        assert_eq!(
                            read_record(&mut client),
                            (FLAG_ADD, ERR_NOERROR, old.clone())
                        );
                        service.txt_rdata.clone_from(&new);
                        backend.set_services(vec![service.clone()]);
                    }
                    3 => {
                        assert_eq!(
                            read_record(&mut client),
                            (FLAG_MORE_COMING, ERR_NOERROR, old.clone())
                        );
                        assert_eq!(
                            read_record(&mut client),
                            (FLAG_ADD, ERR_NOERROR, new.clone())
                        );
                        backend.set_services(Vec::new());
                    }
                    _ => {
                        assert_eq!(read_record(&mut client), (0, ERR_NOERROR, new.clone()));
                        return false;
                    }
                }
                true
            },
        );
        assert_eq!(polls, 5);
    }

    #[test]
    fn service_names_with_spaces_dots_and_backslashes_are_found() {
        for (name, escaped) in [
            ("My App", r"My\032App"),
            ("v1.2", r"v1\.2"),
            (r"a\b.c", r"a\\b\.c"),
            ("Caf\u{e9}", "Caf\u{e9}"),
        ] {
            let fullname = format_fullname(name, "_expo._tcp", "local");
            assert_eq!(fullname, format!("{escaped}._expo._tcp.local."));
            let mut service = expo_service();
            name.clone_into(&mut service.name);
            let backend = MockBackend::default();
            backend.set_services(vec![service.clone()]);
            let found = query_dns_record(&backend, &fullname, RRTYPE_TXT, RRCLASS_IN);
            assert_eq!(found.len(), 1);
            assert_eq!((found[0].err, &found[0].rdata), (0, &service.txt_rdata));
            let lower = fullname.to_ascii_lowercase();
            assert_eq!(
                query_dns_record(&backend, &lower, RRTYPE_TXT, RRCLASS_IN),
                found
            );
        }
        assert_eq!(split_instance("nodot"), None);
        assert_eq!(split_instance(r"only\.escaped"), None);
    }

    #[test]
    fn avahi_text_records_keep_separators_and_quotes() {
        let line = r#"=;lo;IPv4;v1\.2;_expo._tcp;local;h.local;127.0.0.1;80;"a=1;b" "q=\"x\"""#;
        let services = parse_avahi_output(line);
        assert_eq!(services.len(), 1);
        assert_eq!(services[0].name, "v1.2");
        assert_eq!(services[0].txt_rdata, b"\x05a=1;b\x05q=\"x\"");
    }
}
