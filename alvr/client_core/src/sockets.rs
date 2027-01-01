use alvr_common::{
    anyhow::{Result, bail},
    warn,
};
use mdns_sd::{Error as MdnsError, ServiceDaemon, ServiceInfo};
use std::{net::IpAddr, thread, time::Duration};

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
            5353,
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

#[cfg(test)]
mod tests {
    use super::{AnnouncerSocketInner, MdnsDaemon};
    use alvr_common::anyhow::{Result, bail};
    use mdns_sd::ServiceInfo;
    use std::{
        cell::RefCell,
        net::{IpAddr, Ipv4Addr},
        rc::Rc,
    };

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
}
