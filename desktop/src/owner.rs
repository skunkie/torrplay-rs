// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! Whether what listens at the service's address is the service, rather than another
//! user's program. The service's port needs no privilege, so while the service is
//! stopped anyone on the computer could listen there, and a page served at that origin
//! could read the sign-in the client's page stores. On Linux a listener of the person
//! running the client counts too, since the kernel names a socket's user; Windows names
//! its process, so there only the running service's counts.

use std::net::{IpAddr, SocketAddr};

use anyhow::bail;
use network_interface::{NetworkInterface, NetworkInterfaceConfig};

#[cfg(all(windows, feature = "client"))]
mod probe;

/// The service's account on Linux, and its name with the Windows service manager. On
/// Linux the check looks the account up in `/etc/passwd`, so the service runs as a
/// `torrplay` account that `sysusers.d` creates, never as a systemd dynamic user, whose
/// ID is not there.
#[cfg(any(target_os = "linux", all(windows, feature = "client")))]
const SERVICE: &str = "torrplay";

#[derive(Debug)]
pub(crate) struct NonLocalAddress(pub IpAddr);

impl std::fmt::Display for NonLocalAddress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the service address {} does not belong to this computer",
            self.0
        )
    }
}

impl std::error::Error for NonLocalAddress {}

/// A wildcard listener covers addresses on this computer only. Check before
/// connecting and again when verifying ownership after a service restart.
pub fn require_local(
    ip: IpAddr,
    interfaces: impl FnOnce() -> network_interface::Result<Vec<NetworkInterface>>,
) -> anyhow::Result<()> {
    let ip = ip.to_canonical();
    if !ip.is_loopback() && !assigned(ip, &interfaces()?) {
        bail!(NonLocalAddress(ip));
    }
    Ok(())
}

fn assigned(ip: IpAddr, interfaces: &[NetworkInterface]) -> bool {
    interfaces
        .iter()
        .flat_map(|interface| &interface.addr)
        .any(|address| address.ip().to_canonical() == ip)
}

/// Whether everything that listens at `address` is the service's or this user's,
/// with an error when nothing listens there or the system cannot say.
pub fn trusted(address: SocketAddr) -> anyhow::Result<bool> {
    trusted_with_interfaces(address, NetworkInterface::show)
}

fn trusted_with_interfaces(
    address: SocketAddr,
    interfaces: impl FnOnce() -> network_interface::Result<Vec<NetworkInterface>>,
) -> anyhow::Result<bool> {
    require_local(address.ip(), interfaces)?;
    #[cfg(target_os = "linux")]
    return linux::trusted(address);
    #[cfg(all(windows, feature = "client"))]
    return windows::trusted(address);
    #[cfg(not(any(target_os = "linux", all(windows, feature = "client"))))]
    {
        let _ = address;
        bail!("this system cannot say who listens at the service's address");
    }
}

#[cfg(all(windows, feature = "service-player"))]
pub fn trusted_connection(peer: SocketAddr, local: SocketAddr) -> anyhow::Result<bool> {
    windows::check(windows::SocketOwner::Connection { peer, local })
}

#[cfg(all(target_os = "linux", feature = "service-player"))]
pub use linux::{client_connection, client_uid, trusted_connection};

/// Whether a listener on `local` takes connections to `address`: on its port, at its
/// address or every address.
fn covers(local: SocketAddr, address: SocketAddr) -> bool {
    let ip = local.ip().to_canonical();
    let destination = address.ip().to_canonical();
    // An IPv6 wildcard can accept both families, but an IPv4 wildcard
    // (including its mapped form) can never serve a native IPv6 destination.
    local.port() == address.port()
        && (ip == destination || (ip.is_unspecified() && (ip.is_ipv6() || destination.is_ipv4())))
}

/// What the owners of the listeners at an address make of it.
fn judge(owners: &[u32], trusted: &[u32]) -> anyhow::Result<bool> {
    if owners.is_empty() {
        bail!("nothing listens at the service's address");
    }
    Ok(owners.iter().all(|owner| trusted.contains(owner)))
}

#[cfg_attr(
    not(any(target_os = "linux", all(windows, feature = "client"))),
    allow(dead_code)
)]
mod tables {
    use std::net::SocketAddr;
    #[cfg(any(target_os = "linux", test))]
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

    /// The kernel's state number of a listening TCP socket.
    #[cfg(any(target_os = "linux", test))]
    const LISTEN: &str = "0A";

    /// The users that own the listening sockets at `address` in `table`, the contents
    /// of `/proc/net/tcp` or `/proc/net/tcp6`.
    #[cfg(any(target_os = "linux", test))]
    pub fn listening_owners(table: &str, address: SocketAddr) -> Vec<u32> {
        table
            .lines()
            .skip(1)
            .filter_map(|line| {
                let fields: Vec<&str> = line.split_whitespace().collect();
                let local = socket_address(fields.get(1)?)?;
                let state = *fields.get(3)?;
                let owner = fields.get(7)?.parse().ok()?;
                (state == LISTEN && super::covers(local, address)).then_some(owner)
            })
            .collect()
    }

    #[cfg(any(test, all(target_os = "linux", feature = "service-player")))]
    pub fn connection_owners(table: &str, peer: SocketAddr, local: SocketAddr) -> Vec<u32> {
        let peer = canonical(peer);
        let local = canonical(local);
        table
            .lines()
            .skip(1)
            .filter_map(|line| {
                let fields: Vec<&str> = line.split_whitespace().collect();
                // Skip entries that do not yet have an attributable socket.
                if *fields.get(3)? != "01" || fields.get(9)?.parse::<u64>().ok()? == 0 {
                    return None;
                }
                let server = canonical(socket_address(fields.get(1)?)?);
                let client = canonical(socket_address(fields.get(2)?)?);
                (server == peer && client == local).then(|| fields.get(7)?.parse().ok())?
            })
            .collect()
    }

    #[cfg(any(test, feature = "service-player"))]
    fn canonical(address: SocketAddr) -> SocketAddr {
        SocketAddr::new(address.ip().to_canonical(), address.port())
    }

    /// An address as the kernel's tables write it: the address's 32-bit words in
    /// hexadecimal, each as the host reads it, a colon, and the port.
    #[cfg(any(target_os = "linux", test))]
    fn socket_address(text: &str) -> Option<SocketAddr> {
        let (address, port) = text.split_once(':')?;
        let port = u16::from_str_radix(port, 16).ok()?;
        let mut bytes = Vec::with_capacity(16);
        for index in 0..address.len() / 8 {
            let word = u32::from_str_radix(address.get(index * 8..index * 8 + 8)?, 16).ok()?;
            bytes.extend(word.to_ne_bytes());
        }
        let ip = match bytes.len() {
            4 => IpAddr::V4(Ipv4Addr::from(<[u8; 4]>::try_from(bytes).ok()?)),
            16 => IpAddr::V6(Ipv6Addr::from(<[u8; 16]>::try_from(bytes).ok()?)),
            _ => return None,
        };
        Some(SocketAddr::new(ip, port))
    }

    /// The processes that listen at `address` in `output`, what `netstat -ano` prints on
    /// Windows. A listener's remote address has port 0, which is the same in every
    /// language, unlike the state's name.
    #[cfg_attr(not(all(windows, feature = "client")), allow(dead_code))]
    pub fn netstat_listeners(output: &str, address: SocketAddr) -> Vec<u32> {
        netstat_owners(output, |local, remote| {
            remote.port() == 0 && super::covers(local, address)
        })
    }

    #[cfg(any(test, all(windows, feature = "service-player")))]
    pub fn netstat_connection(output: &str, peer: SocketAddr, local: SocketAddr) -> Vec<u32> {
        // netstat shows both ends of a loopback connection. Match the server's row.
        netstat_owners(output, |server, client| {
            canonical(server) == canonical(peer) && canonical(client) == canonical(local)
        })
    }

    fn netstat_owners(output: &str, matches: impl Fn(SocketAddr, SocketAddr) -> bool) -> Vec<u32> {
        output
            .lines()
            .filter_map(|line| {
                let fields: Vec<&str> = line.split_whitespace().collect();
                if fields.first() != Some(&"TCP") {
                    return None;
                }
                let local: SocketAddr = fields.get(1)?.parse().ok()?;
                let remote: SocketAddr = fields.get(2)?.parse().ok()?;
                let process = fields.last()?.parse().ok()?;
                matches(local, remote).then_some(process)
            })
            .collect()
    }

    /// The user ID of `name` in `passwd`, the contents of `/etc/passwd`.
    #[cfg(any(target_os = "linux", test))]
    pub fn user_id(passwd: &str, name: &str) -> Option<u32> {
        passwd.lines().find_map(|line| {
            let mut fields = line.split(':');
            (fields.next()? == name).then(|| fields.nth(1)?.parse().ok())?
        })
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use std::net::SocketAddr;
    use std::os::unix::fs::MetadataExt;
    use std::path::Path;

    use anyhow::Context;

    use super::tables::{listening_owners, user_id};

    const PROC_NET: &str = "/proc/net";
    pub(super) const MAX_TABLE_BYTES: u64 = 16 * 1024 * 1024;

    pub fn client_uid() -> anyhow::Result<u32> {
        Ok(std::fs::metadata("/proc/self")
            .context("reading who runs the client")?
            .uid())
    }

    fn trusted_users() -> anyhow::Result<Vec<u32>> {
        let mut trusted = vec![client_uid()?];
        let passwd = std::fs::read_to_string("/etc/passwd").context("reading /etc/passwd")?;
        trusted.extend(user_id(&passwd, super::SERVICE));
        Ok(trusted)
    }

    pub fn trusted(address: SocketAddr) -> anyhow::Result<bool> {
        let owners = tcp_owners(PROC_NET, |table| listening_owners(table, address))?;
        super::judge(&owners, &trusted_users()?)
    }

    #[cfg(feature = "service-player")]
    pub fn trusted_connection(peer: SocketAddr, local: SocketAddr) -> anyhow::Result<bool> {
        use std::time::{Duration, Instant};

        let trusted = trusted_users()?;
        let deadline = Instant::now() + Duration::from_millis(250);
        loop {
            let owners = connection_owners(peer, local)?;
            if !owners.is_empty() {
                return super::judge(&owners, &trusted);
            }
            // connect() can finish before the service has accepted the socket.
            anyhow::ensure!(
                Instant::now() < deadline,
                "the playback service did not accept the connection"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[cfg(feature = "service-player")]
    pub fn client_connection(
        peer: SocketAddr,
        local: SocketAddr,
        uid: u32,
    ) -> anyhow::Result<bool> {
        // Here the peer is the connecting socket, which already exists when accept returns.
        let owners = connection_owners(peer, local)?;
        Ok(!owners.is_empty() && owners.iter().all(|owner| *owner == uid))
    }

    #[cfg(feature = "service-player")]
    fn connection_owners(peer: SocketAddr, local: SocketAddr) -> anyhow::Result<Vec<u32>> {
        tcp_owners(PROC_NET, |table| {
            super::tables::connection_owners(table, peer, local)
        })
    }

    pub(super) fn tcp_owners(
        directory: impl AsRef<Path>,
        owners_for: impl Fn(&str) -> Vec<u32>,
    ) -> anyhow::Result<Vec<u32>> {
        use std::io::{ErrorKind, Read as _};

        let mut owners = Vec::new();
        for table in ["tcp", "tcp6"] {
            let file = match std::fs::File::open(directory.as_ref().join(table)) {
                Ok(file) => file,
                Err(error) if table == "tcp6" && error.kind() == ErrorKind::NotFound => {
                    continue;
                }
                Err(error) => return Err(error).context("opening the TCP socket table"),
            };
            let mut contents = String::new();
            file.take(MAX_TABLE_BYTES + 1)
                .read_to_string(&mut contents)
                .context("reading the TCP socket table")?;
            anyhow::ensure!(
                contents.len() as u64 <= MAX_TABLE_BYTES,
                "the TCP socket table has too many entries"
            );
            owners.extend(owners_for(&contents));
        }
        Ok(owners)
    }
}

#[cfg(all(windows, feature = "client"))]
mod windows {
    use std::io::{Read, Seek, SeekFrom};
    use std::net::SocketAddr;
    use std::os::windows::process::CommandExt;
    use std::path::PathBuf;
    use std::process::{Command, Stdio};
    use std::sync::OnceLock;
    use std::time::Duration;

    use anyhow::{Context, bail};
    use windows_service::service::ServiceAccess;
    use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};

    use super::probe::{Probe, ProbeProcess};
    use super::tables::netstat_listeners;

    /// What keeps a console program started from a window from opening a console.
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const NETSTAT_TIMEOUT: Duration = Duration::from_secs(2);
    const OWNERSHIP_TIMEOUT: Duration = Duration::from_secs(4);
    static OWNER_PROBE: OnceLock<std::io::Result<Probe<SocketOwner, anyhow::Result<bool>>>> =
        OnceLock::new();

    pub(super) enum SocketOwner {
        Listener(SocketAddr),
        #[cfg(feature = "service-player")]
        Connection {
            peer: SocketAddr,
            local: SocketAddr,
        },
    }

    /// Whether the processes that listen at `address` are the running service's. Unlike
    /// on Linux, a listener of this user's own is not trusted, since Windows names a
    /// listener's process rather than its user.
    pub fn trusted(address: SocketAddr) -> anyhow::Result<bool> {
        check(SocketOwner::Listener(address))
    }

    pub(super) fn check(socket: SocketOwner) -> anyhow::Result<bool> {
        OWNER_PROBE
            .get_or_init(|| {
                let mut process = ProbeProcess::default();
                Probe::start(move |address| probe_owner(address, &mut process))
            })
            .as_ref()
            .context("starting the Windows listener ownership probe")?
            .query(socket, OWNERSHIP_TIMEOUT)
            .context("waiting for the Windows listener ownership probe")?
    }

    fn probe_owner(socket: SocketOwner, process: &mut ProbeProcess) -> anyhow::Result<bool> {
        // From the system's own directory, so nothing earlier on the path stands in.
        let system = std::env::var_os("SystemRoot").context("no SystemRoot")?;
        let netstat = PathBuf::from(system).join("System32").join("netstat.exe");
        let mut output = tempfile::tempfile().context("opening the listener probe output")?;
        // A file lets us wait without leaving a pipe reader blocked on stdout.
        let mut command = Command::new(netstat);
        command
            .arg("-ano")
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stdout(output.try_clone()?)
            .stderr(Stdio::null());
        let status = process
            .run(&mut command, NETSTAT_TIMEOUT)
            .context("listing the listening sockets")?;
        if !status.success() {
            bail!("netstat failed: {status}");
        }
        const MAX_TABLE_BYTES: u64 = 16 * 1024 * 1024;
        output.seek(SeekFrom::Start(0))?;
        let mut table = Vec::new();
        output.take(MAX_TABLE_BYTES + 1).read_to_end(&mut table)?;
        if table.len() as u64 > MAX_TABLE_BYTES {
            bail!("netstat returned too many socket entries");
        }
        let table = String::from_utf8_lossy(&table);
        let owners = match socket {
            SocketOwner::Listener(address) => netstat_listeners(&table, address),
            #[cfg(feature = "service-player")]
            SocketOwner::Connection { peer, local } => {
                super::tables::netstat_connection(&table, peer, local)
            }
        };
        let service = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
            .and_then(|manager| manager.open_service(super::SERVICE, ServiceAccess::QUERY_STATUS))
            .and_then(|service| service.query_status())
            .context("asking the service manager for the TorrPlay service")?;
        super::judge(&owners, service.process_id.as_slice())
    }
}

#[cfg(test)]
mod tests {
    use super::tables::{
        connection_owners, listening_owners, netstat_connection, netstat_listeners, user_id,
    };
    use super::*;

    fn address(text: &str) -> SocketAddr {
        text.parse()
            .unwrap_or_else(|error| panic!("{text}: {error}"))
    }

    #[test]
    fn only_assigned_interface_addresses_are_local() {
        let lan = address("192.0.2.7:8642").ip();
        let v6 = address("[2001:db8::7]:8642").ip();
        let interfaces = vec![
            NetworkInterface::new_afinet("lan", "192.0.2.7".parse().unwrap(), None, None, 1, false),
            NetworkInterface::new_afinet6(
                "lan",
                "2001:db8::7".parse().unwrap(),
                None,
                None,
                1,
                false,
            ),
        ];
        assert!(assigned(lan, &interfaces));
        assert!(assigned(v6, &interfaces));
        assert!(!assigned(address("192.0.2.8:8642").ip(), &interfaces));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_wildcard_listener_does_not_authorize_another_host() -> anyhow::Result<()> {
        let listener = std::net::TcpListener::bind("0.0.0.0:0")?;
        let port = listener.local_addr()?.port();
        assert!(trusted(SocketAddr::from(([127, 0, 0, 1], port)))?);
        let interfaces = || {
            Ok(vec![NetworkInterface::new_afinet(
                "lan",
                "192.0.2.7".parse().unwrap(),
                None,
                None,
                1,
                false,
            )])
        };
        assert!(trusted_with_interfaces(
            SocketAddr::from(([192, 0, 2, 7], port)),
            interfaces
        )?);
        let error = trusted_with_interfaces(SocketAddr::from(([192, 0, 2, 1], port)), interfaces)
            .unwrap_err();
        assert!(error.is::<NonLocalAddress>());
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn listener_ownership_requires_complete_bounded_tcp_tables() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let tcp = directory.path().join("tcp");
        let tcp6 = directory.path().join("tcp6");
        let owners = || {
            linux::tcp_owners(directory.path(), |table| {
                listening_owners(table, address("127.0.0.1:8642"))
            })
        };
        std::fs::write(&tcp6, TCP6)?;
        assert!(
            owners().is_err(),
            "an IPv6 wildcard cannot replace the IPv4 table"
        );
        std::fs::write(&tcp, TCP)?;
        assert_eq!(owners()?, [1001, 998]);
        std::fs::remove_file(&tcp6)?;
        assert_eq!(owners()?, [1001], "IPv6 may be disabled");
        std::fs::create_dir(&tcp6)?;
        assert!(owners().is_err(), "an unreadable IPv6 table is not absent");
        std::fs::remove_dir(&tcp6)?;
        std::fs::File::create(&tcp6)?.set_len(linux::MAX_TABLE_BYTES + 1)?;
        assert!(owners().is_err(), "never trust a partial table");
        Ok(())
    }

    // Port 8642 is 21C2; 127.0.0.1 is 0100007F in the host's byte order.
    const TCP: &str = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 0100007F:21C2 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1001        0 1 1 0000000000000000 100 0 0 10 0
   1: 00000000:1F90 00000000:0000 0A 00000000:00000000 00:00000000 00000000   998        0 2 1 0000000000000000 100 0 0 10 0
   2: 0100007F:21C2 0100007F:D431 01 00000000:00000000 00:00000000 00000000  1000        0 3 1 0000000000000000 20 4 30 10 -1
";
    const TCP6: &str = "  sl  local_address                         remote_address                        st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 00000000000000000000000000000000:21C2 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000   998        0 4 1 0000000000000000 100 0 0 10 0
   1: 00000000000000000000000001000000:21C3 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000  1001        0 5 1 0000000000000000 100 0 0 10 0
";

    #[test]
    fn the_owners_are_of_listeners_at_the_address_or_every_address() {
        let service = address("127.0.0.1:8642");
        assert_eq!(listening_owners(TCP, service), [1001], "not the connection");
        assert_eq!(listening_owners(TCP6, service), [998], "every address");
        assert_eq!(listening_owners(TCP, address("127.0.0.1:8080")), [998]);
        assert_eq!(
            listening_owners(TCP6, address("[::1]:8643")),
            [1001],
            "IPv6 loopback"
        );
        assert!(listening_owners(TCP, address("127.0.0.1:9000")).is_empty());
    }

    #[test]
    fn mapped_addresses_cannot_hide_a_listener_behind_a_trusted_wildcard() -> anyhow::Result<()> {
        let mapped = address("[::ffff:127.0.0.1]:8642");
        let mut linux = listening_owners(TCP6, mapped);
        linux.extend(listening_owners(TCP, mapped));
        assert!(!judge(&linux, &[998])?);

        let windows = "TCP [::]:8642 [::]:0 LISTENING 998\n\
                       TCP 127.0.0.1:8642 0.0.0.0:0 LISTENING 1001";
        assert!(!judge(&netstat_listeners(windows, mapped), &[998])?);
        Ok(())
    }

    #[test]
    fn ipv4_wildcards_do_not_cover_native_ipv6() {
        let linux = TCP6.replace(
            "00000000000000000000000000000000:21C2",
            "0000000000000000FFFF000000000000:21C3",
        );
        let windows =
            "TCP [::ffff:0.0.0.0]:8643 [::]:0 LISTENING 998\nTCP [::1]:8643 [::]:0 LISTENING 1001";
        for (destination, expected) in [
            ("[::1]:8643", 1001),
            ("127.0.0.1:8643", 998),
            ("[::ffff:127.0.0.1]:8643", 998),
        ] {
            assert_eq!(listening_owners(&linux, address(destination)), [expected]);
            assert_eq!(netstat_listeners(windows, address(destination)), [expected]);
        }
        assert!(listening_owners(TCP, address("[::1]:8080")).is_empty());
    }

    #[test]
    fn ipv4_destinations_include_mapped_listeners() {
        let ipv4 = address("127.0.0.1:8642");
        let linux = TCP6.replace(
            "00000000000000000000000001000000:21C3",
            "0000000000000000FFFF00000100007F:21C2",
        );
        assert_eq!(listening_owners(&linux, ipv4), [998, 1001]);
        let windows = "TCP [::ffff:127.0.0.1]:8642 [::]:0 LISTENING 1001";
        assert_eq!(netstat_listeners(windows, ipv4), [1001]);
    }

    #[test]
    fn netstat_names_the_processes_that_listen_whatever_its_language() {
        let output = "
Active Connections

  Proto  Local Address          Foreign Address        State           PID
  TCP    0.0.0.0:135            0.0.0.0:0              LISTENING       1004
  TCP    127.0.0.1:8642         0.0.0.0:0              ABH\u{d6}REN         4321
  TCP    127.0.0.1:8642         127.0.0.1:50000        ESTABLISHED     4321
  TCP    127.0.0.1:50000        127.0.0.1:8642         ESTABLISHED     9999
  TCP    [::]:8642              [::]:0                 LISTENING       4321
  TCP    [fe80::1%5]:8642       [::]:0                 LISTENING       7
  UDP    0.0.0.0:8642           *:*                                    99
";
        assert_eq!(
            netstat_listeners(output, address("127.0.0.1:8642")),
            [4321, 4321]
        );
        assert_eq!(netstat_listeners(output, address("127.0.0.1:135")), [1004]);
        assert!(netstat_listeners(output, address("127.0.0.1:9000")).is_empty());
        assert_eq!(
            netstat_connection(
                output,
                address("[::ffff:127.0.0.1]:8642"),
                address("127.0.0.1:50000")
            ),
            [4321]
        );
        assert!(
            netstat_connection(
                output,
                address("127.0.0.1:8642"),
                address("127.0.0.1:50001")
            )
            .is_empty()
        );
    }

    #[test]
    fn linux_only_attributes_accepted_server_sockets_to_the_service_user() {
        let server = address("127.0.0.1:8642");
        let client = address("127.0.0.1:54321");
        let table = format!(
            "{TCP}   3: 0100007F:D431 0100007F:21C2 01 0 0 0 1002 0 4\n\
             4: 0100007F:21C2 0100007F:D431 01 0 0 0 0 0 0\n"
        );
        assert_eq!(connection_owners(&table, server, client), [1000]);
        assert_eq!(connection_owners(&table, client, server), [1002]);
        assert_eq!(
            connection_owners(&table, address("[::ffff:127.0.0.1]:8642"), client),
            [1000]
        );
        assert!(connection_owners(&table, server, address("127.0.0.1:54322")).is_empty());
    }

    #[test]
    fn the_services_user_is_found_by_name() {
        let passwd = "root:x:0:0:root:/root:/bin/sh\ntorrplay:x:998:998::/var/lib/torrplay:/usr/sbin/nologin\n";
        assert_eq!(user_id(passwd, "torrplay"), Some(998));
        assert_eq!(user_id(passwd, "torr"), None);
    }

    #[test]
    fn only_the_service_or_this_user_is_trusted() -> anyhow::Result<()> {
        assert!(judge(&[998], &[1000, 998])?);
        assert!(judge(&[998, 1000], &[1000, 998])?);
        assert!(
            !judge(&[998, 1001], &[1000, 998])?,
            "another user's listener too"
        );
        assert!(judge(&[], &[1000]).is_err(), "nothing listens");
        Ok(())
    }
}
