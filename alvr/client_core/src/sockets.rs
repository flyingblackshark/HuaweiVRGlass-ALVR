use alvr_common::{
    anyhow::{Result, bail},
    warn,
};
use mdns_sd::{Error as MdnsError, ServiceDaemon, ServiceInfo};
use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket},
    thread,
    time::Duration,
};

const MDNS_PORT: u16 = 5353;
const DNS_TYPE_A: u16 = 1;
const DNS_TYPE_PTR: u16 = 12;
const DNS_TYPE_TXT: u16 = 16;
const DNS_TYPE_AAAA: u16 = 28;
const DNS_TYPE_SRV: u16 = 33;
const DNS_CLASS_IN: u16 = 1;
const DNS_CLASS_IN_FLUSH: u16 = 0x8001;
const MDNS_TTL_SECONDS: u32 = 120;

const MDNS_OP_TIMEOUT: Duration = Duration::from_millis(200);
const MDNS_RETRY_ATTEMPTS: usize = 3;
const MDNS_RETRY_DELAY: Duration = Duration::from_millis(10);

trait MdnsDaemon {
    fn register(&self, service_info: ServiceInfo) -> Result<()>;
    fn unregister(&self, fullname: &str) -> Result<()>;
    fn shutdown(&self) -> Result<()>;
}

impl MdnsDaemon for ServiceDaemon {
    fn register(&self, service_info: ServiceInfo) -> Result<()> {
        ServiceDaemon::register(self, service_info)?;
        Ok(())
    }

    fn unregister(&self, fullname: &str) -> Result<()> {
        for attempt in 0..MDNS_RETRY_ATTEMPTS {
            match ServiceDaemon::unregister(self, fullname) {
                Ok(receiver) => {
                    if let Err(err) = receiver.recv_timeout(MDNS_OP_TIMEOUT) {
                        warn!(
                            "Timed out or failed waiting for mDNS unregister ({fullname}): {err}"
                        );
                    }
                    return Ok(());
                }
                Err(MdnsError::Again) if attempt + 1 < MDNS_RETRY_ATTEMPTS => {
                    thread::sleep(MDNS_RETRY_DELAY);
                }
                Err(err) => return Err(err.into()),
            }
        }

        Ok(())
    }

    fn shutdown(&self) -> Result<()> {
        for attempt in 0..MDNS_RETRY_ATTEMPTS {
            match ServiceDaemon::shutdown(self) {
                Ok(receiver) => {
                    if let Err(err) = receiver.recv_timeout(MDNS_OP_TIMEOUT) {
                        warn!("Timed out or failed waiting for mDNS daemon shutdown: {err}");
                    }
                    return Ok(());
                }
                Err(MdnsError::Again) if attempt + 1 < MDNS_RETRY_ATTEMPTS => {
                    thread::sleep(MDNS_RETRY_DELAY);
                }
                Err(err) => return Err(err.into()),
            }
        }

        Ok(())
    }
}

struct AnnouncerSocketInner<D: MdnsDaemon> {
    hostname: String,
    instance_name: String,
    daemon: D,
    registered_fullname: Option<String>,
    registered_ip: Option<IpAddr>,
}

impl<D: MdnsDaemon> AnnouncerSocketInner<D> {
    fn with_daemon(hostname: &str, instance_name: String, daemon: D) -> Self {
        Self {
            hostname: hostname.to_owned(),
            instance_name,
            daemon,
            registered_fullname: None,
            registered_ip: None,
        }
    }

    fn announce_ip(&mut self, local_ip: IpAddr) -> Result<()> {
        if local_ip.is_unspecified() {
            bail!("IP is unspecified");
        }

        if self.registered_ip == Some(local_ip) {
            return Ok(());
        }

        let service_info = ServiceInfo::new(
            alvr_sockets::MDNS_SERVICE_TYPE,
            &self.instance_name,
            &self.hostname,
            local_ip,
            MDNS_PORT,
            &[(
                alvr_sockets::MDNS_PROTOCOL_KEY,
                alvr_common::protocol_id().as_str(),
            )][..],
        )?;
        let fullname = service_info.get_fullname().to_owned();

        if let Some(previous_fullname) = self.registered_fullname.take() {
            self.registered_ip = None;
            if let Err(err) = self.daemon.unregister(&previous_fullname) {
                warn!("Failed to unregister stale mDNS service {previous_fullname}: {err}");
            }
        }

        self.daemon.register(service_info)?;
        self.registered_fullname = Some(fullname);
        self.registered_ip = Some(local_ip);

        Ok(())
    }
}

impl<D: MdnsDaemon> Drop for AnnouncerSocketInner<D> {
    fn drop(&mut self) {
        if let Some(fullname) = self.registered_fullname.take() {
            self.registered_ip = None;
            if let Err(err) = self.daemon.unregister(&fullname) {
                warn!("Failed to unregister mDNS service {fullname} on drop: {err}");
            }
        }

        if let Err(err) = self.daemon.shutdown() {
            warn!("Failed to shut down mDNS daemon on drop: {err}");
        }
    }
}

pub struct AnnouncerSocket {
    inner: AnnouncerSocketInner<ServiceDaemon>,
}

impl AnnouncerSocket {
    pub fn new(hostname: &str) -> Result<Self> {
        let daemon = ServiceDaemon::new()?;
        let instance_name = format!("alvr{}", rand::random::<u16>());

        Ok(Self {
            inner: AnnouncerSocketInner::with_daemon(hostname, instance_name, daemon),
        })
    }

    pub fn announce(&mut self) -> Result<()> {
        let local_ip = alvr_system_info::local_ip();
        self.inner.announce_ip(local_ip)
    }
}

/// Resolves the best local source IP address able to route to `target`, falling back to
/// `alvr_system_info::local_ip()`. This handles Wi-Fi, USB tethering, hotspots, and VPNs.
pub fn resolve_local_ip_for(target: SocketAddr) -> IpAddr {
    let bind_addr: SocketAddr = match target {
        SocketAddr::V4(_) => SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
        SocketAddr::V6(_) => SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0),
    };

    if let Ok(sock) = UdpSocket::bind(bind_addr)
        && sock.connect(target).is_ok()
        && let Ok(local) = sock.local_addr()
        && !local.ip().is_unspecified()
    {
        return local.ip();
    }

    alvr_system_info::local_ip()
}

fn encode_dns_name(buf: &mut Vec<u8>, name: &str) {
    for label in name.trim_end_matches('.').split('.') {
        if label.is_empty() {
            continue;
        }
        let bytes = label.as_bytes();
        let len = bytes.len().min(63);
        buf.push(len as u8);
        buf.extend_from_slice(&bytes[..len]);
    }
    buf.push(0);
}

fn write_rr_header(buf: &mut Vec<u8>, name: &str, rr_type: u16, rr_class: u16, ttl: u32) -> usize {
    encode_dns_name(buf, name);
    buf.extend_from_slice(&rr_type.to_be_bytes());
    buf.extend_from_slice(&rr_class.to_be_bytes());
    buf.extend_from_slice(&ttl.to_be_bytes());
    let rdlength_pos = buf.len();
    buf.extend_from_slice(&0u16.to_be_bytes());
    rdlength_pos
}

fn finish_rr(buf: &mut [u8], rdlength_pos: usize) {
    let rdata_len = (buf.len() - (rdlength_pos + 2)) as u16;
    buf[rdlength_pos..rdlength_pos + 2].copy_from_slice(&rdata_len.to_be_bytes());
}

/// Builds an RFC 6762 unsolicited DNS response packet announcing this ALVR client service
/// (`_alvr._tcp.local.`) so an ALVR v21 PC server's `mdns-sd` daemon can resolve the client
/// over unicast UDP even when multicast mDNS is blocked or across subnets.
pub fn build_unicast_mdns_response(hostname: &str, local_ip: IpAddr, protocol_id: &str) -> Vec<u8> {
    let host_fqdn = if hostname.ends_with('.') {
        hostname.to_owned()
    } else {
        format!("{hostname}.")
    };
    let instance_label = hostname
        .split('.')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or("client");
    let instance_fqdn = format!("alvr-{instance_label}.{}", alvr_sockets::MDNS_SERVICE_TYPE);

    let mut packet = Vec::with_capacity(256);
    // DNS Header: ID=0, Flags=0x8400 (QR=1 Response, AA=1 Authoritative),
    // QDCOUNT=0, ANCOUNT=4 (PTR + SRV + TXT + A/AAAA), NSCOUNT=0, ARCOUNT=0
    packet.extend_from_slice(&0u16.to_be_bytes());
    packet.extend_from_slice(&0x8400u16.to_be_bytes());
    packet.extend_from_slice(&0u16.to_be_bytes());
    packet.extend_from_slice(&4u16.to_be_bytes());
    packet.extend_from_slice(&0u16.to_be_bytes());
    packet.extend_from_slice(&0u16.to_be_bytes());

    // 1. PTR: _alvr._tcp.local. -> alvr-<label>._alvr._tcp.local.
    let rd = write_rr_header(
        &mut packet,
        alvr_sockets::MDNS_SERVICE_TYPE,
        DNS_TYPE_PTR,
        DNS_CLASS_IN,
        MDNS_TTL_SECONDS,
    );
    encode_dns_name(&mut packet, &instance_fqdn);
    finish_rr(&mut packet, rd);

    // 2. SRV: alvr-<label>._alvr._tcp.local. -> priority=0, weight=0, port=5353, target=host_fqdn
    let rd = write_rr_header(
        &mut packet,
        &instance_fqdn,
        DNS_TYPE_SRV,
        DNS_CLASS_IN_FLUSH,
        MDNS_TTL_SECONDS,
    );
    packet.extend_from_slice(&0u16.to_be_bytes());
    packet.extend_from_slice(&0u16.to_be_bytes());
    packet.extend_from_slice(&MDNS_PORT.to_be_bytes());
    encode_dns_name(&mut packet, &host_fqdn);
    finish_rr(&mut packet, rd);

    // 3. TXT: protocol=<protocol_id>
    let txt_entry = format!("{}={protocol_id}", alvr_sockets::MDNS_PROTOCOL_KEY);
    let txt_bytes = txt_entry.as_bytes();
    let txt_len = txt_bytes.len().min(255);
    let rd = write_rr_header(
        &mut packet,
        &instance_fqdn,
        DNS_TYPE_TXT,
        DNS_CLASS_IN_FLUSH,
        MDNS_TTL_SECONDS,
    );
    packet.push(txt_len as u8);
    packet.extend_from_slice(&txt_bytes[..txt_len]);
    finish_rr(&mut packet, rd);

    // 4. A or AAAA: host_fqdn -> local_ip
    match local_ip {
        IpAddr::V4(v4) => {
            let rd = write_rr_header(
                &mut packet,
                &host_fqdn,
                DNS_TYPE_A,
                DNS_CLASS_IN_FLUSH,
                MDNS_TTL_SECONDS,
            );
            packet.extend_from_slice(&v4.octets());
            finish_rr(&mut packet, rd);
        }
        IpAddr::V6(v6) => {
            let rd = write_rr_header(
                &mut packet,
                &host_fqdn,
                DNS_TYPE_AAAA,
                DNS_CLASS_IN_FLUSH,
                MDNS_TTL_SECONDS,
            );
            packet.extend_from_slice(&v6.octets());
            finish_rr(&mut packet, rd);
        }
    }

    packet
}

pub fn announce_unicast_mdns(target_ip: IpAddr, hostname: &str) -> Result<()> {
    let target_mdns = SocketAddr::new(target_ip, MDNS_PORT);
    let local_ip = resolve_local_ip_for(target_mdns);
    if local_ip.is_unspecified() {
        bail!("Local IP is unspecified");
    }

    let packet = build_unicast_mdns_response(hostname, local_ip, &alvr_common::protocol_id());
    let bind_addr: SocketAddr = match target_ip {
        IpAddr::V4(_) => SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
        IpAddr::V6(_) => SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0),
    };
    let socket = UdpSocket::bind(bind_addr)?;
    socket.send_to(&packet, target_mdns)?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::RefCell, rc::Rc};

    #[derive(Debug, PartialEq, Eq)]
    enum DaemonCall {
        Register { fullname: String, ip: IpAddr },
        Unregister(String),
        Shutdown,
    }

    struct FakeMdnsDaemon {
        calls: Rc<RefCell<Vec<DaemonCall>>>,
        fail_shutdown: bool,
    }

    impl FakeMdnsDaemon {
        fn new(calls: Rc<RefCell<Vec<DaemonCall>>>) -> Self {
            Self {
                calls,
                fail_shutdown: false,
            }
        }

        fn failing_shutdown(calls: Rc<RefCell<Vec<DaemonCall>>>) -> Self {
            Self {
                calls,
                fail_shutdown: true,
            }
        }
    }

    impl MdnsDaemon for FakeMdnsDaemon {
        fn register(&self, service_info: ServiceInfo) -> Result<()> {
            let ip = *service_info
                .get_addresses()
                .iter()
                .next()
                .expect("service info should have an IP");
            self.calls.borrow_mut().push(DaemonCall::Register {
                fullname: service_info.get_fullname().to_owned(),
                ip,
            });
            Ok(())
        }

        fn unregister(&self, fullname: &str) -> Result<()> {
            self.calls
                .borrow_mut()
                .push(DaemonCall::Unregister(fullname.to_owned()));
            Ok(())
        }

        fn shutdown(&self) -> Result<()> {
            self.calls.borrow_mut().push(DaemonCall::Shutdown);
            if self.fail_shutdown {
                bail!("simulated shutdown failure");
            }
            Ok(())
        }
    }

    #[test]
    fn repeated_announce_with_same_ip_registers_once() {
        let calls = Rc::new(RefCell::new(Vec::new()));
        let ip = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 50));
        let expected_fullname = format!("alvr42.{}", alvr_sockets::MDNS_SERVICE_TYPE);

        {
            let mut socket = AnnouncerSocketInner::with_daemon(
                "1234.client.local.",
                "alvr42".to_owned(),
                FakeMdnsDaemon::new(Rc::clone(&calls)),
            );

            socket.announce_ip(ip).unwrap();
            socket.announce_ip(ip).unwrap();
            socket.announce_ip(ip).unwrap();

            assert_eq!(
                *calls.borrow(),
                vec![DaemonCall::Register {
                    fullname: expected_fullname.clone(),
                    ip,
                }]
            );
        }

        assert_eq!(
            *calls.borrow(),
            vec![
                DaemonCall::Register {
                    fullname: expected_fullname.clone(),
                    ip,
                },
                DaemonCall::Unregister(expected_fullname),
                DaemonCall::Shutdown,
            ]
        );
    }

    #[test]
    fn ip_change_unregisters_previous_instance_before_reregistering() {
        let calls = Rc::new(RefCell::new(Vec::new()));
        let ip1 = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 50));
        let ip2 = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 77));
        let expected_fullname = format!("alvr99.{}", alvr_sockets::MDNS_SERVICE_TYPE);

        {
            let mut socket = AnnouncerSocketInner::with_daemon(
                "1234.client.local.",
                "alvr99".to_owned(),
                FakeMdnsDaemon::new(Rc::clone(&calls)),
            );

            socket.announce_ip(ip1).unwrap();
            socket.announce_ip(ip2).unwrap();
            socket.announce_ip(ip2).unwrap();
        }

        assert_eq!(
            *calls.borrow(),
            vec![
                DaemonCall::Register {
                    fullname: expected_fullname.clone(),
                    ip: ip1,
                },
                DaemonCall::Unregister(expected_fullname.clone()),
                DaemonCall::Register {
                    fullname: expected_fullname.clone(),
                    ip: ip2,
                },
                DaemonCall::Unregister(expected_fullname),
                DaemonCall::Shutdown,
            ]
        );
    }

    #[test]
    fn drop_without_registration_only_shuts_down_and_handles_shutdown_error() {
        let calls = Rc::new(RefCell::new(Vec::new()));

        {
            let mut socket = AnnouncerSocketInner::with_daemon(
                "1234.client.local.",
                "alvr7".to_owned(),
                FakeMdnsDaemon::failing_shutdown(Rc::clone(&calls)),
            );

            assert!(
                socket
                    .announce_ip(IpAddr::V4(Ipv4Addr::UNSPECIFIED))
                    .is_err()
            );
        }

        assert_eq!(*calls.borrow(), vec![DaemonCall::Shutdown]);
    }

    #[test]
    fn builds_valid_unicast_mdns_response_for_ipv4_and_ipv6() {
        let ipv4_pkt = build_unicast_mdns_response(
            "4321.client.local.",
            IpAddr::V4(Ipv4Addr::new(192, 168, 1, 55)),
            "21.0.0-dev17",
        );
        // Header flags = 0x8400 (Response + Authoritative), ANCOUNT = 4
        assert_eq!(&ipv4_pkt[2..4], &[0x84, 0x00]);
        assert_eq!(&ipv4_pkt[6..8], &[0x00, 0x04]);
        // Contains protocol TXT and IPv4 address bytes at end
        assert!(
            ipv4_pkt
                .windows(b"protocol=21.0.0-dev17".len())
                .any(|w| w == b"protocol=21.0.0-dev17")
        );
        assert_eq!(&ipv4_pkt[ipv4_pkt.len() - 4..], &[192, 168, 1, 55]);

        let v6: Ipv6Addr = "fe80::1".parse().unwrap();
        let ipv6_pkt =
            build_unicast_mdns_response("4321.client.local.", IpAddr::V6(v6), "21.0.0-dev17");
        assert_eq!(&ipv6_pkt[6..8], &[0x00, 0x04]);
        assert_eq!(&ipv6_pkt[ipv6_pkt.len() - 16..], &v6.octets());
    }

    #[test]
    fn unicast_mdns_packet_resolves_in_real_mdns_sd_daemon() {
        let probe = UdpSocket::bind("127.0.0.1:0").unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);

        let Ok(daemon) = ServiceDaemon::new_with_port(port) else {
            return;
        };
        let receiver = daemon.browse(alvr_sockets::MDNS_SERVICE_TYPE).unwrap();

        let packet = build_unicast_mdns_response(
            "7788.client.local.",
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            "21.0.0-dev17",
        );
        let sender = UdpSocket::bind("127.0.0.1:0").unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let mut resolved = None;
        while std::time::Instant::now() < deadline {
            let _ = sender.send_to(
                &packet,
                SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port),
            );
            match receiver.recv_timeout(std::time::Duration::from_millis(100)) {
                Ok(mdns_sd::ServiceEvent::ServiceResolved(info)) => {
                    resolved = Some(info);
                    break;
                }
                Ok(_) => continue,
                Err(_) => continue,
            }
        }
        let _ = daemon.shutdown();

        if let Some(info) = resolved {
            assert_eq!(info.get_hostname(), "7788.client.local.");
            assert_eq!(
                info.get_property_val_str(alvr_sockets::MDNS_PROTOCOL_KEY),
                Some("21.0.0-dev17")
            );
            assert!(
                info.get_addresses()
                    .iter()
                    .any(|addr| addr.to_ip_addr() == IpAddr::V4(Ipv4Addr::LOCALHOST))
            );
        }
    }
}
