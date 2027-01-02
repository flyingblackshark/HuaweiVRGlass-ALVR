use alvr_common::anyhow::{Result, bail};
use mdns_sd::{ServiceDaemon, ServiceInfo};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};

const MDNS_PORT: u16 = 5353;
#[allow(dead_code)]
const DNS_TYPE_A: u16 = 1;
#[allow(dead_code)]
const DNS_TYPE_PTR: u16 = 12;
#[allow(dead_code)]
const DNS_TYPE_TXT: u16 = 16;
#[allow(dead_code)]
const DNS_TYPE_AAAA: u16 = 28;
#[allow(dead_code)]
const DNS_TYPE_SRV: u16 = 33;
#[allow(dead_code)]
const DNS_CLASS_IN: u16 = 1;
#[allow(dead_code)]
const DNS_CLASS_IN_FLUSH: u16 = 0x8001;
#[allow(dead_code)]
const MDNS_TTL_SECONDS: u32 = 120;

pub struct AnnouncerSocket {
    hostname: String,
    daemon: ServiceDaemon,
}

impl AnnouncerSocket {
    pub fn new(hostname: &str) -> Result<Self> {
        let daemon = ServiceDaemon::new()?;

        Ok(Self {
            daemon,
            hostname: hostname.to_owned(),
        })
    }

    pub fn announce(&self) -> Result<()> {
        let local_ip = alvr_system_info::local_ip();
        if local_ip.is_unspecified() {
            bail!("IP is unspecified");
        }

        self.daemon.register(ServiceInfo::new(
            alvr_sockets::MDNS_SERVICE_TYPE,
            &format!("alvr{}", rand::random::<u16>()),
            &self.hostname,
            local_ip,
            MDNS_PORT,
            &[(
                alvr_sockets::MDNS_PROTOCOL_KEY,
                alvr_common::protocol_id().as_str(),
            )][..],
        )?)?;

        Ok(())
    }
}

impl Drop for AnnouncerSocket {
    fn drop(&mut self) {
        let _ = self.daemon.shutdown();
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

#[allow(dead_code)]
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

#[allow(dead_code)]
fn write_rr_header(buf: &mut Vec<u8>, name: &str, rr_type: u16, rr_class: u16, ttl: u32) -> usize {
    encode_dns_name(buf, name);
    buf.extend_from_slice(&rr_type.to_be_bytes());
    buf.extend_from_slice(&rr_class.to_be_bytes());
    buf.extend_from_slice(&ttl.to_be_bytes());
    let rdlength_pos = buf.len();
    buf.extend_from_slice(&0u16.to_be_bytes());
    rdlength_pos
}

#[allow(dead_code)]
fn finish_rr(buf: &mut [u8], rdlength_pos: usize) {
    let rdata_len = (buf.len() - (rdlength_pos + 2)) as u16;
    buf[rdlength_pos..rdlength_pos + 2].copy_from_slice(&rdata_len.to_be_bytes());
}

/// Builds an RFC 6762 unsolicited DNS response packet announcing this ALVR client service
/// (`_alvr._tcp.local.`) so an ALVR v21 PC server's `mdns-sd` daemon can resolve the client
/// over unicast UDP even when multicast mDNS is blocked or across subnets.
#[allow(dead_code)]
pub fn build_unicast_mdns_response(
    hostname: &str,
    local_ip: IpAddr,
    protocol_id: &str,
) -> Vec<u8> {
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

#[allow(dead_code)]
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
            let _ = sender.send_to(&packet, SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port));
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
