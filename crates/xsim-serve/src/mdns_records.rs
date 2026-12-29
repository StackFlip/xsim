//! Addresses of `.local` names: those the guest announces itself, and those of other computers.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, UdpSocket};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, PoisonError};

use crate::mdns_publish::{AvahiPublication, Publication, host_name};

/// Longer than an answer on a local network takes, short enough to stop the bridge soon.
const RESOLVE_SECONDS: &str = "3";
const LABEL_BYTES_MAX: usize = 63;

/// An address that a guest announces for a name with `DNSServiceRegisterRecord`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AddressRecord {
    /// Lower case, without a trailing dot.
    pub(crate) name: String,
    pub(crate) address: IpAddr,
}

impl AddressRecord {
    /// Check a request of the guest. Returns `None` for anything but the address of one `.local` name.
    pub(crate) fn new(fullname: &str, rdata: &[u8]) -> Option<Self> {
        let address = if let Ok(raw) = <[u8; 4]>::try_from(rdata) {
            IpAddr::V4(Ipv4Addr::from(raw))
        } else {
            IpAddr::V6(Ipv6Addr::from(<[u8; 16]>::try_from(rdata).ok()?))
        };
        let name = canonical(fullname)?;
        let label = name.strip_suffix(".local")?;
        // WebRTC also registers a name for "any address" (0.0.0.0) and gives up on names after an error.
        let usable = !label.contains('.') && !address.is_multicast();
        usable.then_some(Self { name, address })
    }
}

/// Lower case, without a trailing dot. `None` for names that are not made of ordinary host name labels.
fn canonical(name: &str) -> Option<String> {
    let name = name.strip_suffix('.').unwrap_or(name);
    let valid = name.split('.').all(|label| {
        (1..=LABEL_BYTES_MAX).contains(&label.len())
            && !label.starts_with('-')
            && label
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    });
    valid.then(|| name.to_ascii_lowercase())
}

/// The addresses that programs of one device announce at the moment.
#[derive(Debug, Clone, Default)]
pub(crate) struct GuestRecords(Arc<Mutex<Vec<AddressRecord>>>);

impl GuestRecords {
    /// Announce an address to the guest and to the network until the result is dropped.
    pub(crate) fn announce(&self, record: &AddressRecord) -> GuestAddress {
        // Other computers can't use "any address".
        let useful = !record.address.is_unspecified();
        self.add(
            record,
            useful.then(|| AvahiPublication::start_address(&record.name, record.address)),
        )
    }

    fn add(&self, record: &AddressRecord, publication: Option<AvahiPublication>) -> GuestAddress {
        let mut records = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        records.push(record.clone());
        GuestAddress {
            records: self.clone(),
            record: record.clone(),
            _publication: publication,
        }
    }

    fn find(&self, name: &str) -> Vec<IpAddr> {
        let records = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let same = records.iter().filter(|record| record.name == name);
        same.map(|record| record.address).collect()
    }

    /// The addresses of a `.local` name as the guest should use them. Empty when nobody has the name.
    pub(crate) fn resolve(&self, name: &str, want_v4: bool, want_v6: bool) -> Vec<IpAddr> {
        self.resolve_with(name, want_v4, want_v6, &host_name(), ask_network)
    }

    fn resolve_with(
        &self,
        name: &str,
        want_v4: bool,
        want_v6: bool,
        host: &str,
        ask: impl Fn(&str, bool) -> Option<IpAddr>,
    ) -> Vec<IpAddr> {
        let Some(name) = canonical(name) else {
            return Vec::new();
        };
        let own = self.find(&name);
        if !own.is_empty() {
            let wanted = |ip: &IpAddr| if ip.is_ipv4() { want_v4 } else { want_v6 };
            return own.into_iter().filter(wanted).collect();
        }
        let is_host = name == "localhost"
            || name
                .strip_suffix(".local")
                .is_some_and(|label| label.eq_ignore_ascii_case(host) || label == "localhost");
        let loopback = |v6: bool| -> IpAddr {
            if v6 {
                Ipv6Addr::LOCALHOST.into()
            } else {
                Ipv4Addr::LOCALHOST.into()
            }
        };
        // One family is enough, IPv4 first: servers for development often listen on IPv4 only.
        for v6 in [false, true] {
            if !(if v6 { want_v6 } else { want_v4 }) {
                continue;
            }
            if is_host {
                return vec![loopback(v6)];
            }
            if let Some(found) = ask(&name, v6) {
                // The guest reaches servers of this computer through its loopback addresses.
                return vec![if is_own_address(found) {
                    loopback(v6)
                } else {
                    found
                }];
            }
        }
        Vec::new()
    }
}

/// An announced address. Dropping it withdraws the address.
pub(crate) struct GuestAddress {
    records: GuestRecords,
    record: AddressRecord,
    /// The announcement to other computers.
    _publication: Option<AvahiPublication>,
}

impl Publication for GuestAddress {
    /// The guest can use the name at once, also when nothing announces it to the network.
    fn name(&mut self) -> Option<String> {
        Some(self.record.name.clone())
    }
}

impl Drop for GuestAddress {
    fn drop(&mut self) {
        let mut records = self
            .records
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(at) = records.iter().position(|record| *record == self.record) {
            records.remove(at);
        }
    }
}

/// Only an address of this computer can be bound.
fn is_own_address(address: IpAddr) -> bool {
    UdpSocket::bind((address, 0)).is_ok()
}

fn ask_network(name: &str, v6: bool) -> Option<IpAddr> {
    let output = Command::new("timeout")
        .args([
            RESOLVE_SECONDS,
            "avahi-resolve",
            if v6 { "-6" } else { "-4" },
        ])
        .args(["-n", "--", name])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    parse_resolved(&String::from_utf8_lossy(&output.stdout), v6)
}

fn parse_resolved(stdout: &str, v6: bool) -> Option<IpAddr> {
    let (_, address) = stdout.lines().next()?.split_once('\t')?;
    let address: IpAddr = address.trim().parse().ok()?;
    (address.is_ipv6() == v6).then_some(address)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PEER: &str = "2b1e38ae-57c5-4803-b5d9-b43f94cf80ae.local";

    fn nobody(_: &str, _: bool) -> Option<IpAddr> {
        None
    }

    #[test]
    fn accepts_only_addresses_of_one_local_name() {
        let record = AddressRecord::new("My-Phone.local.", &[10, 0, 0, 7]).unwrap();
        assert_eq!(record.name, "my-phone.local");
        assert_eq!(record.address, IpAddr::from([10, 0, 0, 7]));
        let v6 = AddressRecord::new(PEER, &Ipv6Addr::LOCALHOST.octets()).unwrap();
        assert!(v6.address.is_ipv6());
        let any = AddressRecord::new(PEER, &[0, 0, 0, 0]).unwrap();
        assert!(any.address.is_unspecified());
        for (name, rdata) in [
            ("", &[10, 0, 0, 7][..]),
            (".local", &[10, 0, 0, 7]),
            ("local", &[10, 0, 0, 7]),
            ("a.b.local", &[10, 0, 0, 7]),
            ("example.com", &[10, 0, 0, 7]),
            ("--help.local", &[10, 0, 0, 7]),
            ("a b.local", &[10, 0, 0, 7]),
            ("a\n.local", &[10, 0, 0, 7]),
            ("a.local", &[10, 0, 0]),
            ("a.local", &[224, 0, 0, 251]),
        ] {
            assert_eq!(AddressRecord::new(name, rdata), None, "{name:?} {rdata:?}");
        }
        let long = format!("{}.local", "x".repeat(64));
        assert_eq!(AddressRecord::new(&long, &[10, 0, 0, 7]), None);
    }

    #[test]
    fn an_announced_name_has_its_address_until_it_is_withdrawn() {
        let records = GuestRecords::default();
        let record = AddressRecord::new(PEER, &[10, 0, 0, 7]).unwrap();
        let mut first = records.add(&record, None);
        let second = records.add(&record, None);
        assert_eq!(first.name().as_deref(), Some(PEER));
        let find = |v4, v6| {
            records.resolve_with(&format!("{}.", PEER.to_uppercase()), v4, v6, "pc", nobody)
        };
        assert_eq!(find(true, true), [record.address, record.address]);
        assert_eq!(find(false, true), [] as [IpAddr; 0]);
        drop(first);
        assert_eq!(find(true, false), [record.address]);
        drop(second);
        assert_eq!(find(true, true), [] as [IpAddr; 0]);
    }

    #[test]
    fn names_of_this_computer_lead_to_loopback() {
        let records = GuestRecords::default();
        let v4 = [IpAddr::V4(Ipv4Addr::LOCALHOST)];
        for name in ["PC.local.", "localhost", "localhost.local"] {
            assert_eq!(records.resolve_with(name, true, true, "pc", nobody), v4);
        }
        let v6 = records.resolve_with("pc.local", false, true, "pc", nobody);
        assert_eq!(v6, [IpAddr::V6(Ipv6Addr::LOCALHOST)]);
        // Another name of this computer, such as one that a development server announces.
        let alias = |_: &str, v6: bool| (!v6).then(|| IpAddr::from([127, 0, 0, 2]));
        assert_eq!(
            records.resolve_with("alias.local", true, true, "pc", alias),
            v4
        );
    }

    #[test]
    fn names_of_other_computers_have_their_own_address() {
        let records = GuestRecords::default();
        let far = IpAddr::from([192, 0, 2, 9]);
        let ask = |name: &str, v6: bool| (name == "printer.local" && !v6).then_some(far);
        assert_eq!(
            records.resolve_with("Printer.local.", true, true, "pc", ask),
            [far]
        );
        let none = [] as [IpAddr; 0];
        for (name, v4) in [("printer.local", false), ("nobody.local", true)] {
            assert_eq!(records.resolve_with(name, v4, true, "pc", ask), none);
        }
        // Text that is not a host name never reaches the command.
        let any = |_: &str, _: bool| Some(far);
        for name in ["--help", "a b.local", ""] {
            assert_eq!(records.resolve_with(name, true, true, "pc", any), none);
        }
    }

    #[test]
    fn reads_the_answer_of_the_command() {
        let v4 = parse_resolved("printer.local\t192.0.2.9\n", false);
        assert_eq!(v4, Some(IpAddr::from([192, 0, 2, 9])));
        for (text, v6) in [
            ("", false),
            ("printer.local", false),
            ("a\t192.0.2.9", true),
        ] {
            assert_eq!(parse_resolved(text, v6), None);
        }
    }
}
