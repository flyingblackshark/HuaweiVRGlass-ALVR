use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_local_ip_for_loopback_ipv4() {
        let local_ip = resolve_local_ip_for(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 9943));
        assert_eq!(local_ip, IpAddr::V4(Ipv4Addr::LOCALHOST));
    }
}
