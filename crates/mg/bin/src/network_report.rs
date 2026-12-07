//! Periodic shareable network samples, so telemetry can split the network
//! namespace's traffic (`netns_rx_bytes` and `netns_tx_bytes` in the cgroup
//! resource sample) by process and by what the bytes are for.
//!
//! Every process, the daemon and each bundled `fedimintd`, counts the TCP
//! payload bytes of its own sockets, split by whether the peer is on the
//! internet or on the local network. The kernel keeps those counters per
//! socket only, so the process reads them every few seconds from its open
//! sockets and adds what each socket moved since the last read. A connection
//! that closes loses what it moved since that read, so the totals are a lower
//! bound. Loopback connections are not counted: the namespace counters leave
//! out loopback too.
//!
//! The daemon also reports the bytes its own Iroh endpoint moved on relay and
//! on direct paths, and the kind of its Bitcoin backend, with the network
//! class of a Bitcoin Core node's host.
//!
//! Counters are cumulative from the process start. A consumer derives rates
//! from the deltas between two samples.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::os::fd::RawFd;
use std::time::Duration;

/// Short enough that most HTTP connections are read before they close.
const POLL_INTERVAL: Duration = Duration::from_secs(5);
/// The same cadence as the resource samples.
const SAMPLE_INTERVAL: Duration = Duration::from_secs(15 * 60);

/// The process that takes the samples.
pub(crate) enum Role {
    /// The MG daemon, with its service endpoint and Bitcoin backend.
    Daemon {
        endpoint: iroh::Endpoint,
        bitcoin_backend: BitcoinBackendKind,
    },
    /// One bundled `fedimintd` seat process.
    Fedimintd,
}

impl Role {
    fn as_str(&self) -> &'static str {
        match self {
            Self::Daemon { .. } => "mg",
            Self::Fedimintd => "fedimintd",
        }
    }
}

/// The Bitcoin backend the seats use, without its address.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BitcoinBackendKind {
    /// An Esplora server, always on the internet.
    Esplora,
    /// A Bitcoin Core node, with an Esplora fallback or not, whose host is
    /// in the given network class.
    Bitcoind {
        host: HostClass,
        esplora_fallback: bool,
    },
}

impl BitcoinBackendKind {
    pub(crate) fn of(backend: &mg_core::seat_process::BitcoinBackend) -> Self {
        match backend {
            mg_core::seat_process::BitcoinBackend::Esplora(_) => Self::Esplora,
            mg_core::seat_process::BitcoinBackend::Bitcoind {
                primary,
                esplora_fallback,
            } => Self::Bitcoind {
                host: HostClass::of_url(&primary.url),
                esplora_fallback: esplora_fallback.is_some(),
            },
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Esplora => "esplora",
            Self::Bitcoind {
                esplora_fallback: false,
                ..
            } => "bitcoind",
            Self::Bitcoind {
                esplora_fallback: true,
                ..
            } => "bitcoind-with-esplora-fallback",
        }
    }

    fn bitcoind_host(self) -> Option<&'static str> {
        match self {
            Self::Esplora => None,
            Self::Bitcoind { host, .. } => Some(host.as_str()),
        }
    }
}

/// Where a host is, as far as the namespace counters are concerned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HostClass {
    /// This host: its traffic does not reach the namespace counters.
    Loopback,
    /// A private, shared (CGNAT), link-local or unique-local address.
    Local,
    /// Any other address.
    Internet,
    /// A host name, which the MG does not resolve to classify.
    Name,
}

impl HostClass {
    fn of_url(url: &str) -> Self {
        let Some(host) = reqwest::Url::parse(url)
            .ok()
            .and_then(|url| url.host_str().map(str::to_owned))
        else {
            return Self::Name;
        };
        let host = host.trim_start_matches('[').trim_end_matches(']');
        match host.parse::<IpAddr>() {
            Ok(ip) => Self::of_ip(ip),
            Err(_) if host.eq_ignore_ascii_case("localhost") => Self::Loopback,
            Err(_) => Self::Name,
        }
    }

    fn of_ip(ip: IpAddr) -> Self {
        match ip.to_canonical() {
            IpAddr::V4(ip) => Self::of_ipv4(ip),
            IpAddr::V6(ip) => Self::of_ipv6(ip),
        }
    }

    fn of_ipv4(ip: Ipv4Addr) -> Self {
        let [a, b, ..] = ip.octets();
        if ip.is_loopback() {
            Self::Loopback
        } else if ip.is_private()
            || ip.is_link_local()
            || ip.is_unspecified()
            // Shared address space (RFC 6598), as carrier-grade NAT and
            // overlay networks such as Tailscale use it.
            || (a == 100 && (64..128).contains(&b))
        {
            Self::Local
        } else {
            Self::Internet
        }
    }

    fn of_ipv6(ip: Ipv6Addr) -> Self {
        let first = ip.segments()[0];
        if ip.is_loopback() {
            Self::Loopback
        } else if ip.is_unspecified()
            // Unique local (fc00::/7) and link-local (fe80::/10).
            || (first & 0xfe00) == 0xfc00
            || (first & 0xffc0) == 0xfe80
        {
            Self::Local
        } else {
            Self::Internet
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Loopback => "loopback",
            Self::Local => "local",
            Self::Internet => "internet",
            Self::Name => "name",
        }
    }
}

/// Sample this process's network traffic until the runtime shuts down.
pub(crate) fn spawn(role: Role) {
    tokio::spawn(async move {
        let mut tcp = TcpTraffic::default();
        if tcp.poll().is_none() {
            // A sandbox can hide procfs.
            return;
        }
        let polls_per_sample = (SAMPLE_INTERVAL.as_secs() / POLL_INTERVAL.as_secs()).max(1);
        loop {
            for _ in 0..polls_per_sample {
                tokio::time::sleep(POLL_INTERVAL).await;
                tcp.poll();
            }
            report(&role, &tcp.totals);
        }
    });
}

fn report(role: &Role, tcp: &TcpTotals) {
    let (iroh, bitcoin_backend) = match role {
        Role::Daemon {
            endpoint,
            bitcoin_backend,
        } => (Some(IrohTraffic::of(endpoint)), Some(*bitcoin_backend)),
        Role::Fedimintd => (None, None),
    };
    tracing::info!(
        safe_to_share = true,
        process = role.as_str(),
        tcp_internet_rx_bytes = tcp.internet.rx,
        tcp_internet_tx_bytes = tcp.internet.tx,
        tcp_local_rx_bytes = tcp.local.rx,
        tcp_local_tx_bytes = tcp.local.tx,
        iroh_relay_rx_bytes = iroh.as_ref().map(|iroh| iroh.relay.rx),
        iroh_relay_tx_bytes = iroh.as_ref().map(|iroh| iroh.relay.tx),
        iroh_direct_rx_bytes = iroh.as_ref().map(|iroh| iroh.direct.rx),
        iroh_direct_tx_bytes = iroh.as_ref().map(|iroh| iroh.direct.tx),
        bitcoin_backend = bitcoin_backend.map(BitcoinBackendKind::as_str),
        bitcoind_host = bitcoin_backend.and_then(BitcoinBackendKind::bitcoind_host),
        "process network sample"
    );
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Bytes {
    rx: u64,
    tx: u64,
}

/// The UDP payload bytes of the daemon's own Iroh endpoint, all
/// connections together, by path.
struct IrohTraffic {
    relay: Bytes,
    direct: Bytes,
}

impl IrohTraffic {
    fn of(endpoint: &iroh::Endpoint) -> Self {
        let socket = &endpoint.metrics().socket;
        Self {
            relay: Bytes {
                rx: socket.recv_data_relay.get(),
                tx: socket.send_relay.get(),
            },
            direct: Bytes {
                rx: socket
                    .recv_data_ipv4
                    .get()
                    .saturating_add(socket.recv_data_ipv6.get()),
                tx: socket
                    .send_ipv4
                    .get()
                    .saturating_add(socket.send_ipv6.get()),
            },
        }
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
struct TcpTotals {
    internet: Bytes,
    local: Bytes,
}

/// Cumulative TCP payload bytes of this process's sockets.
#[derive(Default)]
struct TcpTraffic {
    totals: TcpTotals,
    /// What each open socket, by inode, had moved at the last read.
    seen: HashMap<u64, Bytes>,
}

impl TcpTraffic {
    /// Add what every open TCP socket moved since the last read, or `None`
    /// when the process cannot list its descriptors.
    fn poll(&mut self) -> Option<()> {
        let mut seen = HashMap::with_capacity(self.seen.len());
        for entry in std::fs::read_dir("/proc/self/fd").ok()?.flatten() {
            let Some(fd) = entry
                .file_name()
                .to_str()
                .and_then(|name| name.parse::<RawFd>().ok())
            else {
                continue;
            };
            let Some(socket) = TcpSocket::read(fd) else {
                continue;
            };
            let class = match HostClass::of_ip(socket.peer.ip()) {
                HostClass::Loopback => continue,
                HostClass::Local => &mut self.totals.local,
                HostClass::Internet | HostClass::Name => &mut self.totals.internet,
            };
            let before = self.seen.get(&socket.inode).copied().unwrap_or_default();
            class.rx = class
                .rx
                .saturating_add(socket.bytes.rx.saturating_sub(before.rx));
            class.tx = class
                .tx
                .saturating_add(socket.bytes.tx.saturating_sub(before.tx));
            seen.insert(socket.inode, socket.bytes);
        }
        self.seen = seen;
        Some(())
    }
}

/// One connected TCP socket among this process's descriptors.
struct TcpSocket {
    inode: u64,
    peer: SocketAddr,
    bytes: Bytes,
}

impl TcpSocket {
    /// Read the descriptor, or `None` when it is not a connected TCP socket.
    ///
    /// The descriptor belongs to other code in this process, which can close
    /// it, and the number can be reused, at any time. Every call here only
    /// reads, and the inode ties the counters to one socket, so a reused
    /// number at worst starts a new socket from its own counters.
    fn read(fd: RawFd) -> Option<Self> {
        // SAFETY: `fstat` writes only to the provided buffer.
        let mut stat: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(fd, &mut stat) } != 0
            || (stat.st_mode & libc::S_IFMT) != libc::S_IFSOCK
        {
            return None;
        }
        let protocol: libc::c_int = getsockopt(fd, libc::SOL_SOCKET, libc::SO_PROTOCOL)?;
        if protocol != libc::IPPROTO_TCP {
            return None;
        }
        let peer = peer_addr(fd)?;
        let info = TcpInfo::read(fd)?;
        Some(Self {
            inode: stat.st_ino,
            peer,
            bytes: info.bytes,
        })
    }
}

/// A fixed-size socket option value.
fn getsockopt<T: Copy>(fd: RawFd, level: libc::c_int, name: libc::c_int) -> Option<T> {
    let mut value = std::mem::MaybeUninit::<T>::zeroed();
    let mut len = std::mem::size_of::<T>() as libc::socklen_t;
    // SAFETY: the kernel writes at most `len` bytes into `value`.
    let result = unsafe { libc::getsockopt(fd, level, name, value.as_mut_ptr().cast(), &mut len) };
    (result == 0 && len as usize == std::mem::size_of::<T>())
        // SAFETY: the kernel filled the whole value; it is zero-initialized anyway.
        .then(|| unsafe { value.assume_init() })
}

/// The peer of a connected IPv4 or IPv6 socket.
fn peer_addr(fd: RawFd) -> Option<SocketAddr> {
    // SAFETY: `sockaddr_storage` is plain data, valid when zeroed.
    let mut storage: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::sockaddr_storage>() as libc::socklen_t;
    // SAFETY: the kernel writes at most `len` bytes into `storage`.
    if unsafe { libc::getpeername(fd, std::ptr::from_mut(&mut storage).cast(), &mut len) } != 0 {
        return None;
    }
    match libc::c_int::from(storage.ss_family) {
        libc::AF_INET => {
            // SAFETY: the family says the storage holds a `sockaddr_in`.
            let addr: libc::sockaddr_in = unsafe {
                std::ptr::from_ref(&storage)
                    .cast::<libc::sockaddr_in>()
                    .read()
            };
            Some(SocketAddr::new(
                IpAddr::V4(Ipv4Addr::from(u32::from_be(addr.sin_addr.s_addr))),
                u16::from_be(addr.sin_port),
            ))
        }
        libc::AF_INET6 => {
            // SAFETY: the family says the storage holds a `sockaddr_in6`.
            let addr: libc::sockaddr_in6 = unsafe {
                std::ptr::from_ref(&storage)
                    .cast::<libc::sockaddr_in6>()
                    .read()
            };
            Some(SocketAddr::new(
                IpAddr::V6(Ipv6Addr::from(addr.sin6_addr.s6_addr)),
                u16::from_be(addr.sin6_port),
            ))
        }
        _ => None,
    }
}

/// The byte counters of the kernel's `struct tcp_info`, which the libc
/// crate's glibc definition predates.
#[derive(Debug, PartialEq, Eq)]
struct TcpInfo {
    bytes: Bytes,
}

impl TcpInfo {
    /// Offsets in `struct tcp_info` (`include/uapi/linux/tcp.h`).
    const BYTES_RECEIVED: usize = 128;
    const BYTES_SENT: usize = 200;
    const BYTES_ACKED: usize = 120;
    const LEN: usize = 232;

    fn read(fd: RawFd) -> Option<Self> {
        let mut buffer = [0u8; Self::LEN];
        let mut len = Self::LEN as libc::socklen_t;
        // SAFETY: the kernel writes at most `len` bytes into `buffer`.
        if unsafe {
            libc::getsockopt(
                fd,
                libc::IPPROTO_TCP,
                libc::TCP_INFO,
                buffer.as_mut_ptr().cast(),
                &mut len,
            )
        } != 0
        {
            return None;
        }
        Self::parse(&buffer[..len as usize])
    }

    /// Received payload, and sent payload with retransmissions, as on the
    /// wire. A kernel older than 4.19 has no sent counter, so acknowledged
    /// bytes stand in.
    fn parse(info: &[u8]) -> Option<Self> {
        let u64_at = |offset: usize| {
            info.get(offset..offset + 8)
                .map(|bytes| u64::from_ne_bytes(bytes.try_into().expect("eight bytes")))
        };
        Some(Self {
            bytes: Bytes {
                rx: u64_at(Self::BYTES_RECEIVED)?,
                tx: u64_at(Self::BYTES_SENT).or_else(|| u64_at(Self::BYTES_ACKED))?,
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read as _, Write as _};
    use std::os::fd::AsRawFd as _;

    use super::{BitcoinBackendKind, Bytes, HostClass, TcpInfo, TcpSocket};

    #[test]
    fn classifies_peer_addresses() {
        for (ip, class) in [
            ("127.0.0.1", HostClass::Loopback),
            ("::1", HostClass::Loopback),
            ("::ffff:127.0.0.1", HostClass::Loopback),
            ("10.1.2.3", HostClass::Local),
            ("172.16.0.1", HostClass::Local),
            ("172.32.0.1", HostClass::Internet),
            ("192.168.1.10", HostClass::Local),
            ("::ffff:192.168.1.10", HostClass::Local),
            ("169.254.1.1", HostClass::Local),
            ("100.64.0.1", HostClass::Local),
            ("100.127.255.255", HostClass::Local),
            ("100.128.0.1", HostClass::Internet),
            ("fd7a:115c:a1e0::1", HostClass::Local),
            ("fe80::1", HostClass::Local),
            ("fec0::1", HostClass::Internet),
            ("1.1.1.1", HostClass::Internet),
            ("2606:4700::1111", HostClass::Internet),
            ("::ffff:1.1.1.1", HostClass::Internet),
        ] {
            assert_eq!(HostClass::of_ip(ip.parse().unwrap()), class, "{ip}");
        }
    }

    #[test]
    fn classifies_bitcoind_url_hosts() {
        for (url, class) in [
            ("http://127.0.0.1:8332", HostClass::Loopback),
            ("http://localhost:8332/", HostClass::Loopback),
            ("http://[::1]:8332", HostClass::Loopback),
            ("http://10.21.21.8:8332", HostClass::Local),
            ("http://user:pass@192.168.1.5:8332", HostClass::Local),
            ("http://[fd00::5]:8332", HostClass::Local),
            ("https://203.0.113.7:8332", HostClass::Internet),
            ("http://bitcoind.embassy:8332", HostClass::Name),
            ("not a url", HostClass::Name),
        ] {
            assert_eq!(HostClass::of_url(url), class, "{url}");
        }
    }

    #[test]
    fn names_backend_kinds() {
        let bitcoind = |esplora_fallback| BitcoinBackendKind::Bitcoind {
            host: HostClass::Local,
            esplora_fallback,
        };
        assert_eq!(BitcoinBackendKind::Esplora.as_str(), "esplora");
        assert_eq!(BitcoinBackendKind::Esplora.bitcoind_host(), None);
        assert_eq!(bitcoind(false).as_str(), "bitcoind");
        assert_eq!(bitcoind(true).as_str(), "bitcoind-with-esplora-fallback");
        assert_eq!(bitcoind(true).bitcoind_host(), Some("local"));
    }

    #[test]
    fn parses_tcp_info_byte_counters() {
        let mut info = [0u8; TcpInfo::LEN];
        info[120..128].copy_from_slice(&7u64.to_ne_bytes());
        info[128..136].copy_from_slice(&(5u64 << 32).to_ne_bytes());
        info[200..208].copy_from_slice(&9u64.to_ne_bytes());
        assert_eq!(
            TcpInfo::parse(&info),
            Some(TcpInfo {
                bytes: Bytes { rx: 5 << 32, tx: 9 },
            })
        );
        // A kernel before 4.19 stops before the sent counter.
        assert_eq!(
            TcpInfo::parse(&info[..192]),
            Some(TcpInfo {
                bytes: Bytes { rx: 5 << 32, tx: 7 },
            })
        );
        assert_eq!(TcpInfo::parse(&info[..104]), None);
    }

    #[test]
    fn reads_this_kernels_tcp_socket_counters() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut client = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (mut server, _) = listener.accept().unwrap();
        client.write_all(&[1u8; 3000]).unwrap();
        let mut received = [0u8; 3000];
        server.read_exact(&mut received).unwrap();
        server.write_all(&[2u8; 17]).unwrap();
        let mut reply = [0u8; 17];
        client.read_exact(&mut reply).unwrap();

        let socket = TcpSocket::read(client.as_raw_fd()).expect("a connected TCP socket");
        assert_eq!(socket.peer, listener.local_addr().unwrap());
        assert_eq!(socket.bytes, Bytes { rx: 17, tx: 3000 });
        assert!(
            TcpSocket::read(listener.as_raw_fd()).is_none(),
            "not connected"
        );
        let udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        udp.connect(listener.local_addr().unwrap()).unwrap();
        assert!(TcpSocket::read(udp.as_raw_fd()).is_none(), "not TCP");
    }
}
