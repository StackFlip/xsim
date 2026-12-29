//! Advertises Bonjour services and addresses of the guest on the local network through the host's `avahi-publish`.

use std::ffi::OsString;
use std::fs;
use std::io::{BufRead, BufReader};
use std::net::IpAddr;
use std::os::unix::ffi::OsStringExt;
use std::process::{Child, ChildStderr, Command, Stdio};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;

const NAME_BYTES_MAX: usize = 63;
const ESTABLISHED_PREFIX: &str = "Established under name '";

/// A service that a guest asked to advertise with `DNSServiceRegister`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Registration {
    /// Instance name. Empty asks for the name of the computer.
    pub(crate) name: String,
    /// Service type without a trailing dot, such as `_http._tcp`.
    pub(crate) regtype: String,
    /// Subtypes, such as `_printer`.
    pub(crate) subtypes: Vec<String>,
    pub(crate) port: u16,
    /// TXT record entries, usually `key=value`.
    pub(crate) txt: Vec<Vec<u8>>,
}

impl Registration {
    /// Check a request of the guest. Returns `None` for names and types that DNS-SD does not allow.
    pub(crate) fn new(
        name: String,
        regtype: &str,
        port: u16,
        txt_rdata: &[u8],
    ) -> Option<Registration> {
        let mut types = regtype.split(',');
        let base = types.next()?.trim_end_matches('.');
        let (service, protocol) = base.split_once('.')?;
        let subtypes: Vec<String> = types.map(str::to_owned).collect();
        let valid = name.len() <= NAME_BYTES_MAX
            && !name.contains(char::is_control)
            && is_type_label(service)
            && matches!(protocol, "_tcp" | "_udp")
            && subtypes.iter().all(|subtype| is_type_label(subtype));
        valid.then(|| Self {
            name,
            regtype: base.to_owned(),
            subtypes,
            port,
            txt: split_txt_rdata(txt_rdata),
        })
    }
}

fn is_type_label(label: &str) -> bool {
    label.len() > 1
        && label.len() <= NAME_BYTES_MAX
        && label.starts_with('_')
        && label
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

/// Split TXT record data into entries. Entries that a command argument cannot carry are left out.
fn split_txt_rdata(mut rdata: &[u8]) -> Vec<Vec<u8>> {
    let mut entries = Vec::new();
    while let Some((&len, rest)) = rdata.split_first() {
        let Some((entry, tail)) = rest.split_at_checked(usize::from(len)) else {
            break;
        };
        if !entry.is_empty() && !entry.contains(&0) {
            entries.push(entry.to_vec());
        }
        rdata = tail;
    }
    entries
}

/// An advertised service. Dropping it withdraws the service.
pub(crate) trait Publication: Send {
    /// The name the service has on the network, once known. It differs from the requested name after a conflict.
    fn name(&mut self) -> Option<String>;
}

/// A running `avahi-publish`.
#[derive(Debug)]
pub(crate) struct AvahiPublication {
    child: Option<Child>,
    names: Receiver<String>,
    current: Option<String>,
    fallback: String,
}

impl AvahiPublication {
    pub(crate) fn start(registration: &Registration) -> Self {
        let name = if registration.name.is_empty() {
            host_name()
        } else {
            registration.name.clone()
        };
        Self::run(publish_command(registration, &name), name)
    }

    pub(crate) fn start_address(name: &str, address: IpAddr) -> Self {
        Self::run(address_command(name, address), name.to_owned())
    }

    fn run(mut command: Command, fallback: String) -> Self {
        let (sender, names) = mpsc::channel();
        let mut child = command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .ok();
        if let Some(stderr) = child.as_mut().and_then(|child| child.stderr.take()) {
            // Ends with the child, which owns the other end of the pipe.
            thread::spawn(move || forward_names(stderr, &sender));
        }
        Self {
            child,
            names,
            current: None,
            fallback,
        }
    }

    fn has_ended(&mut self) -> bool {
        self.child
            .as_mut()
            .is_none_or(|child| !matches!(child.try_wait(), Ok(None)))
    }
}

impl Publication for AvahiPublication {
    fn name(&mut self) -> Option<String> {
        let ended = self.has_ended();
        if let Some(name) = self.names.try_iter().last() {
            self.current = Some(name);
        }
        // Without Avahi nobody can see the service. A Mac without a network reports success as well.
        if self.current.is_none() && ended {
            self.current = Some(self.fallback.clone());
        }
        self.current.clone()
    }
}

impl Drop for AvahiPublication {
    fn drop(&mut self) {
        if let Some(child) = &mut self.child {
            drop(child.kill());
            drop(child.wait());
        }
    }
}

fn publish_command(registration: &Registration, name: &str) -> Command {
    // The service must not outlive this process, also when it is killed.
    let mut command = Command::new("setpriv");
    command.args(["--pdeathsig", "TERM", "avahi-publish", "-s"]);
    for subtype in &registration.subtypes {
        command.arg(format!("--subtype={subtype}._sub.{}", registration.regtype));
    }
    command.args(["--", name, &registration.regtype]);
    command.arg(registration.port.to_string());
    command.args(registration.txt.iter().cloned().map(OsString::from_vec));
    command.env("LC_ALL", "C.UTF-8");
    command
}

fn address_command(name: &str, address: IpAddr) -> Command {
    let mut command = Command::new("setpriv");
    command.args(["--pdeathsig", "TERM", "avahi-publish", "-a", "-R", "--"]);
    command.args([name, &address.to_string()]);
    command.env("LC_ALL", "C.UTF-8");
    command
}

fn forward_names(stderr: ChildStderr, sender: &Sender<String>) {
    let lines = BufReader::new(stderr).lines().map_while(Result::ok);
    for name in lines.filter_map(|line| established_name(&line)) {
        if sender.send(name).is_err() {
            return;
        }
    }
}

fn established_name(line: &str) -> Option<String> {
    let name = line
        .trim_end()
        .strip_prefix(ESTABLISHED_PREFIX)?
        .strip_suffix('\'')?;
    Some(name.to_owned())
}

pub(crate) fn host_name() -> String {
    let name = fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default();
    let label = name.trim().split('.').next().unwrap_or_default();
    if label.is_empty() {
        "localhost".to_owned()
    } else {
        label.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::time::{Duration, Instant};

    #[test]
    fn registration_keeps_only_what_dns_sd_allows() {
        let txt = b"\x03a=b\x00\x03c\0d\x02ok\x09short";
        let good = Registration::new("My App".into(), "_http._tcp.,_a,_b-1", 80, txt).unwrap();
        assert_eq!(good.regtype, "_http._tcp");
        assert_eq!(good.subtypes, ["_a", "_b-1"]);
        assert_eq!(good.txt, [b"a=b".to_vec(), b"ok".to_vec()]);
        let long = "x".repeat(64);
        for (name, regtype) in [
            (long.as_str(), "_http._tcp"),
            ("a\nb", "_http._tcp"),
            ("a", ""),
            ("a", "_http"),
            ("a", "http._tcp"),
            ("a", "_http._sctp"),
            ("a", "_http._tcp.example"),
            ("a", "_ht tp._tcp"),
            ("a", "_http._tcp,"),
            ("a", "_http._tcp,--help"),
        ] {
            let made = Registration::new(name.to_owned(), regtype, 80, &[]);
            assert_eq!(made, None, "{name:?} {regtype:?}");
        }
    }

    #[test]
    fn announces_an_address_without_its_reverse_name() {
        let command = address_command("peer.local", IpAddr::from([10, 0, 0, 7]));
        let words: Vec<_> = command.get_args().map(|a| a.to_string_lossy()).collect();
        assert_eq!(
            words.join(" "),
            "--pdeathsig TERM avahi-publish -a -R -- peer.local 10.0.0.7"
        );
    }

    #[test]
    fn guest_text_never_becomes_an_option_of_the_command() {
        let service =
            Registration::new("--help".into(), "_http._tcp,_a", 8080, b"\x02-H\x03x=y").unwrap();
        let command = publish_command(&service, &service.name);
        let args: Vec<_> = command
            .get_args()
            .map(|arg| arg.to_str().unwrap())
            .collect();
        assert_eq!(
            args.join(" "),
            "--pdeathsig TERM avahi-publish -s --subtype=_a._sub._http._tcp \
             -- --help _http._tcp 8080 -H x=y"
        );
    }

    fn shell(script: &str) -> AvahiPublication {
        let mut command = Command::new("sh");
        command.args(["-c", script]);
        AvahiPublication::run(command, "wanted".into())
    }

    fn wait_for_name(publication: &mut AvahiPublication) -> String {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(name) = publication.name() {
                return name;
            }
            assert!(Instant::now() < deadline, "no name");
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn reports_the_name_after_a_conflict_and_withdraws_on_drop() {
        let mut publication =
            shell("echo noise >&2; echo \"Established under name 'it's #2'\" >&2; exec sleep 60");
        assert_eq!(wait_for_name(&mut publication), "it's #2");
        let process = format!("/proc/{}", publication.child.as_ref().unwrap().id());
        assert!(Path::new(&process).exists());
        drop(publication);
        assert!(!Path::new(&process).exists());
    }

    #[test]
    fn registering_succeeds_without_avahi() {
        assert_eq!(wait_for_name(&mut shell("exit 1")), "wanted");
        let mut missing =
            AvahiPublication::run(Command::new("/nonexistent/setpriv"), "wanted".into());
        assert_eq!(missing.name().as_deref(), Some("wanted"));
    }

    #[test]
    fn the_host_name_is_one_label() {
        let name = host_name();
        assert!(!name.is_empty() && !name.contains(['.', '\n']), "{name:?}");
    }
}
