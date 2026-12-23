//! Finding a linked Mac, and the best way to it. Each listening Kova is a
//! Bonjour service named after its key, so a Mac keeps being found when it is
//! renamed or gets another address, on a cable as on Wi-Fi.

use super::store::{Peer, instance_name};
use std::collections::HashSet;
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

const SERVICE: &CStr = c"_kova-link._tcp";
const DOMAIN: &CStr = c"local.";

/// The port tried first; another one is taken when it is busy, and Bonjour
/// tells which. Only an `--addr` without a port relies on it.
pub const DEFAULT_PORT: u16 = 47821;

/// How long to look for a Mac before calling it absent.
const FIND_TIMEOUT: Duration = Duration::from_secs(4);
/// After a first answer, how long the other network interfaces get to add theirs.
const SETTLE: Duration = Duration::from_millis(300);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
/// How long a Mac that accepted the connection gets to answer the handshake.
const GREET_TIMEOUT: Duration = Duration::from_secs(5);

type ServiceRef = *mut c_void;
type ResolveReply = extern "C" fn(ServiceRef, u32, u32, i32, *const c_char, *const c_char, u16, u16, *const u8, *mut c_void);

// <dns_sd.h>, part of libSystem.
unsafe extern "C" {
    fn DNSServiceRegister(
        sd: *mut ServiceRef,
        flags: u32,
        interface: u32,
        name: *const c_char,
        regtype: *const c_char,
        domain: *const c_char,
        host: *const c_char,
        port_be: u16,
        txt_len: u16,
        txt: *const c_void,
        callback: *const c_void,
        context: *mut c_void,
    ) -> i32;
    fn DNSServiceResolve(
        sd: *mut ServiceRef,
        flags: u32,
        interface: u32,
        name: *const c_char,
        regtype: *const c_char,
        domain: *const c_char,
        callback: ResolveReply,
        context: *mut c_void,
    ) -> i32;
    fn DNSServiceRefSockFD(sd: ServiceRef) -> c_int;
    fn DNSServiceProcessResult(sd: ServiceRef) -> i32;
    fn DNSServiceRefDeallocate(sd: ServiceRef);
}

/// The service is announced for as long as this lives.
pub struct Announcement(ServiceRef);

// The reference is only ever used to end the announcement.
unsafe impl Send for Announcement {}

impl Drop for Announcement {
    fn drop(&mut self) {
        unsafe { DNSServiceRefDeallocate(self.0) }
    }
}

pub fn announce(public: &super::store::Key, port: u16) -> Result<Announcement, String> {
    let name = CString::new(instance_name(public)).map_err(|e| e.to_string())?;
    let mut sd: ServiceRef = std::ptr::null_mut();
    let rc = unsafe {
        DNSServiceRegister(
            &mut sd,
            0,
            0,
            name.as_ptr(),
            SERVICE.as_ptr(),
            DOMAIN.as_ptr(),
            std::ptr::null(),
            port.to_be(),
            0,
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null_mut(),
        )
    };
    if rc == 0 { Ok(Announcement(sd)) } else { Err(format!("Bonjour refused the announcement (error {})", rc)) }
}

extern "C" fn on_resolved(
    _sd: ServiceRef,
    _flags: u32,
    _interface: u32,
    error: i32,
    _full_name: *const c_char,
    host: *const c_char,
    port_be: u16,
    _txt_len: u16,
    _txt: *const u8,
    context: *mut c_void,
) {
    if error != 0 || host.is_null() {
        return;
    }
    // Called from DNSServiceProcessResult, on the thread that owns the list.
    let found = unsafe { &mut *(context as *mut Vec<(String, u16)>) };
    let host = unsafe { CStr::from_ptr(host) }.to_string_lossy().into_owned();
    found.push((host, u16::from_be(port_be)));
}

/// The host names and ports a Mac announces itself under.
fn resolve(public: &super::store::Key) -> Vec<(String, u16)> {
    let Ok(name) = CString::new(instance_name(public)) else { return Vec::new() };
    let mut found: Box<Vec<(String, u16)>> = Box::default();
    let mut sd: ServiceRef = std::ptr::null_mut();
    let context = &mut *found as *mut Vec<(String, u16)> as *mut c_void;
    let rc = unsafe { DNSServiceResolve(&mut sd, 0, 0, name.as_ptr(), SERVICE.as_ptr(), DOMAIN.as_ptr(), on_resolved, context) };
    if rc != 0 {
        return Vec::new();
    }
    let mut deadline = Instant::now() + FIND_TIMEOUT;
    let mut settled = false;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let mut fd = libc::pollfd { fd: unsafe { DNSServiceRefSockFD(sd) }, events: libc::POLLIN, revents: 0 };
        if left.is_zero() || unsafe { libc::poll(&mut fd, 1, left.as_millis() as c_int + 1) } <= 0 {
            break;
        }
        if unsafe { DNSServiceProcessResult(sd) } != 0 {
            break;
        }
        if !found.is_empty() && !settled {
            settled = true;
            deadline = Instant::now() + SETTLE;
        }
    }
    unsafe { DNSServiceRefDeallocate(sd) };
    let mut seen = HashSet::new();
    found.retain(|f| seen.insert(f.clone()));
    *found
}

/// `host:port` as the user typed it, the port being optional.
fn with_port(addr: &str) -> String {
    let v6_alone = addr.matches(':').count() > 1 && !addr.starts_with('[');
    if v6_alone {
        format!("[{}]:{}", addr, DEFAULT_PORT)
    } else if addr.starts_with('[') && !addr.contains("]:") || !addr.contains(':') {
        format!("{}:{}", addr, DEFAULT_PORT)
    } else {
        addr.to_string()
    }
}

fn addresses(peer: &Peer) -> Result<Vec<SocketAddr>, String> {
    if let Some(addr) = &peer.addr {
        return with_port(addr).to_socket_addrs().map(|a| a.collect()).map_err(|e| format!("{}: {}", addr, e));
    }
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for (host, port) in resolve(&peer.key) {
        for a in (host.trim_end_matches('.'), port).to_socket_addrs().into_iter().flatten() {
            if seen.insert(a) {
                out.push(a);
            }
        }
    }
    if out.is_empty() {
        return Err(format!(
            "'{}' is not visible on the network: is its Kova running, and are both Macs on the same cable or Wi-Fi?",
            peer.name
        ));
    }
    Ok(out)
}

#[derive(Clone, Debug, PartialEq)]
pub struct Route {
    /// The interface used here, e.g. `en5`.
    pub interface: String,
    pub wifi: bool,
    pub remote: SocketAddr,
}

impl std::fmt::Display for Route {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({})", self.interface, if self.wifi { "Wi-Fi" } else { "not Wi-Fi" })
    }
}

/// Open a connection to a Mac: every address is tried at once, and a cable
/// wins over Wi-Fi when both answer.
///
/// `greet` runs on each connection, and only one that went through it counts:
/// an address can accept a connection that then stays silent (the system
/// answers, a filter holds the data), next to others that work.
pub fn connect<T: Send + 'static>(
    peer: &Peer,
    greet: impl Fn(TcpStream) -> std::io::Result<T> + Send + Sync + 'static,
) -> Result<(T, Route), String> {
    race(&peer.name, addresses(peer)?, greet)
}

fn race<T: Send + 'static>(
    name: &str,
    addresses: Vec<SocketAddr>,
    greet: impl Fn(TcpStream) -> std::io::Result<T> + Send + Sync + 'static,
) -> Result<(T, Route), String> {
    let greet = Arc::new(greet);
    let (tx, rx) = mpsc::channel();
    for a in addresses {
        let (tx, greet) = (tx.clone(), greet.clone());
        std::thread::spawn(move || {
            let attempt = TcpStream::connect_timeout(&a, CONNECT_TIMEOUT).map_err(|e| (false, e)).and_then(|s| {
                let route = route_of(&s, a);
                s.set_read_timeout(Some(GREET_TIMEOUT)).and_then(|_| greet(s)).map(|t| (t, route)).map_err(|e| (true, e))
            });
            let _ = tx.send(attempt);
        });
    }
    drop(tx);
    let mut best: Option<(T, Route)> = None;
    // The failure that says most: past the connection rather than before, and
    // a Mac that hung up rather than one that stayed silent.
    let mut failure: Option<(u8, String)> = None;
    let mut deadline = Instant::now() + CONNECT_TIMEOUT + GREET_TIMEOUT;
    while let Ok(result) = rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        match result {
            Ok((t, route)) if !route.wifi => return Ok((t, route)),
            Ok(found) => {
                if best.is_none() {
                    best = Some(found);
                    deadline = deadline.min(Instant::now() + SETTLE);
                }
            }
            Err((connected, e)) => {
                use std::io::ErrorKind::{TimedOut, WouldBlock};
                let silent = matches!(e.kind(), WouldBlock | TimedOut);
                let (rank, why) = match (connected, silent) {
                    (true, false) => (2, format!("'{}' does not recognize this Mac, or refused the invite ({})", name, e)),
                    (true, true) => (1, format!("'{}' accepts the connection but says nothing: a firewall there, or its Kova is stopped", name)),
                    (false, _) => (0, format!("'{}' was found but does not accept the connection: {} (a firewall there?)", name, e)),
                };
                if failure.as_ref().is_none_or(|(r, _)| rank > *r) {
                    failure = Some((rank, why));
                }
            }
        }
    }
    best.ok_or_else(|| failure.map(|(_, why)| why).unwrap_or_else(|| format!("'{}' did not answer", name)))
}

fn route_of(stream: &TcpStream, remote: SocketAddr) -> Route {
    let interface = stream.local_addr().ok().and_then(|a| interface_with(a.ip())).unwrap_or_else(|| "?".into());
    Route { wifi: is_wifi(&interface), interface, remote }
}

/// The interface holding a local address.
fn interface_with(ip: IpAddr) -> Option<String> {
    let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
    if unsafe { libc::getifaddrs(&mut list) } != 0 {
        return None;
    }
    let mut found = None;
    let mut cur = list;
    while !cur.is_null() {
        let entry = unsafe { &*cur };
        cur = entry.ifa_next;
        if entry.ifa_addr.is_null() {
            continue;
        }
        let same = match (unsafe { (*entry.ifa_addr).sa_family } as c_int, ip) {
            (libc::AF_INET, IpAddr::V4(v4)) => {
                let a = unsafe { &*(entry.ifa_addr as *const libc::sockaddr_in) };
                a.sin_addr.s_addr.to_ne_bytes() == v4.octets()
            }
            (libc::AF_INET6, IpAddr::V6(v6)) => {
                let a = unsafe { &*(entry.ifa_addr as *const libc::sockaddr_in6) };
                let mut octets = a.sin6_addr.s6_addr;
                if octets[0] == 0xfe && octets[1] & 0xc0 == 0x80 {
                    // The kernel stores the interface number inside a link-local address.
                    octets[2] = 0;
                    octets[3] = 0;
                }
                octets == v6.octets()
            }
            _ => false,
        };
        if same {
            found = Some(unsafe { CStr::from_ptr(entry.ifa_name) }.to_string_lossy().into_owned());
            break;
        }
    }
    unsafe { libc::freeifaddrs(list) };
    found
}

/// Whether macOS calls an interface Wi-Fi (`SIOCGIFFUNCTIONALTYPE`).
fn is_wifi(interface: &str) -> bool {
    const SIOCGIFFUNCTIONALTYPE: libc::c_ulong = 0xc020_69ad; // _IOWR('i', 173, struct ifreq)
    const WIFI_INFRA: u32 = 3;
    const WIFI_AWDL: u32 = 4;
    #[repr(C)]
    struct IfReq {
        name: [u8; 16],
        value: u32,
        rest: [u32; 3],
    }
    let mut req = IfReq { name: [0; 16], value: 0, rest: [0; 3] };
    if interface.len() >= 16 {
        return false;
    }
    req.name[..interface.len()].copy_from_slice(interface.as_bytes());
    let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0) };
    if fd < 0 {
        return false;
    }
    let rc = unsafe { libc::ioctl(fd, SIOCGIFFUNCTIONALTYPE, &mut req) };
    unsafe { libc::close(fd) };
    rc == 0 && matches!(req.value, WIFI_INFRA | WIFI_AWDL)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_typed_address_gets_the_default_port() {
        assert_eq!(with_port("mac.example"), "mac.example:47821");
        assert_eq!(with_port("10.0.0.2:9"), "10.0.0.2:9");
        assert_eq!(with_port("fd00::2"), "[fd00::2]:47821");
        assert_eq!(with_port("[fd00::2]"), "[fd00::2]:47821");
        assert_eq!(with_port("[fd00::2]:9"), "[fd00::2]:9");
    }

    #[test]
    fn the_loopback_is_found_and_is_not_wifi() {
        assert_eq!(interface_with("127.0.0.1".parse().unwrap()).as_deref(), Some("lo0"));
        assert_eq!(interface_with("::1".parse().unwrap()).as_deref(), Some("lo0"));
        assert!(!is_wifi("lo0"));
        assert_eq!(interface_with("203.0.113.9".parse().unwrap()), None);
    }

    #[test]
    fn an_address_that_accepts_and_stays_silent_does_not_win() {
        use std::io::{Read, Write};
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let good = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addresses = vec![silent.local_addr().unwrap(), good.local_addr().unwrap()];
        std::thread::spawn(move || {
            let (mut s, _) = good.accept().unwrap();
            std::thread::sleep(Duration::from_millis(100));
            s.write_all(b"hi").unwrap();
        });
        let greet = |mut s: TcpStream| {
            let mut b = [0; 2];
            s.read_exact(&mut b).map(|_| b)
        };
        let start = Instant::now();
        let (got, route) = race("x", addresses.clone(), greet).unwrap();
        assert_eq!((&got, route.remote), (b"hi", addresses[1]));
        assert!(start.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn a_refusal_is_told_from_silence_and_from_a_closed_port() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let open = l.local_addr().unwrap();
        let refused = |_: TcpStream| -> std::io::Result<()> { Err(std::io::ErrorKind::UnexpectedEof.into()) };
        assert!(race("x", vec![open], refused).unwrap_err().contains("does not recognize"));
        let silent = |_: TcpStream| -> std::io::Result<()> { Err(std::io::ErrorKind::WouldBlock.into()) };
        assert!(race("x", vec![open], silent).unwrap_err().contains("says nothing"));
        drop(l);
        assert!(race("x", vec![open], refused).unwrap_err().contains("does not accept"));
    }
}
