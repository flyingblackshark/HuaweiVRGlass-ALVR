#[cfg(target_os = "android")]
pub mod android;

#[cfg(target_os = "android")]
pub use android::*;

use alvr_common::settings_schema::SettingsSchema;
use serde::{Deserialize, Serialize};
use std::fmt::{Display, Formatter};

pub const PACKAGE_NAME_STORE: &str = "alvr.client";
pub const PACKAGE_NAME_GITHUB_DEV: &str = "alvr.client.dev";
pub const PACKAGE_NAME_GITHUB_STABLE: &str = "alvr.client.stable";

// Platform of the device. It is used to match the VR runtime and enable features conditionally.
#[derive(PartialEq, Eq, Clone, Copy)]
pub enum Platform {
    Quest1,
    Quest2,
    Quest3,
    Quest3S,
    QuestPro,
    QuestUnknown,
    PicoNeo3,
    Pico4,
    Pico4Pro,
    Pico4Enterprise,
    Pico4Ultra,
    PicoG3,
    PicoUnknown,
    Focus3,
    FocusVision,
    XRElite,
    ViveUnknown,
    Yvr,
    PlayForDreamMR,
    SamsungGalaxyXR,
    HuaweiVrGlass,
    AndroidUnknown,
    VisionOSHeadset,
    WindowsPc,
    LinuxPc,
    Macos,
    Unknown,
}

impl Platform {
    pub const fn is_quest(&self) -> bool {
        matches!(
            self,
            Self::Quest1
                | Self::Quest2
                | Self::Quest3
                | Self::Quest3S
                | Self::QuestPro
                | Self::QuestUnknown
        )
    }

    pub const fn is_pico(&self) -> bool {
        matches!(
            self,
            Self::PicoG3
                | Self::PicoNeo3
                | Self::Pico4
                | Self::Pico4Pro
                | Self::Pico4Enterprise
                | Self::Pico4Ultra
                | Self::PicoUnknown
        )
    }

    pub const fn is_vive(&self) -> bool {
        matches!(
            self,
            Self::Focus3 | Self::FocusVision | Self::XRElite | Self::ViveUnknown
        )
    }

    pub const fn is_yvr(&self) -> bool {
        matches!(self, Self::Yvr | Self::PlayForDreamMR)
    }

    pub const fn is_huawei(&self) -> bool {
        matches!(self, Self::HuaweiVrGlass)
    }
}

impl Display for Platform {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let name = match self {
            Self::Quest1 => "Quest 1",
            Self::Quest2 => "Quest 2",
            Self::Quest3 => "Quest 3",
            Self::Quest3S => "Quest 3S",
            Self::QuestPro => "Quest Pro",
            Self::QuestUnknown => "Quest (unknown)",
            Self::PicoNeo3 => "Pico Neo 3",
            Self::Pico4 => "Pico 4",
            Self::Pico4Pro => "Pico 4 Pro",
            Self::Pico4Enterprise => "Pico 4 Enterprise",
            Self::Pico4Ultra => "Pico 4 Ultra",
            Self::PicoG3 => "Pico G3",
            Self::PicoUnknown => "Pico (unknown)",
            Self::Focus3 => "VIVE Focus 3",
            Self::FocusVision => "VIVE Focus Vision",
            Self::XRElite => "VIVE XR Elite",
            Self::ViveUnknown => "HTC VIVE (unknown)",
            Self::Yvr => "YVR",
            Self::PlayForDreamMR => "Play For Dream MR",
            Self::SamsungGalaxyXR => "Samsung Galaxy XR",
            Self::HuaweiVrGlass => "HUAWEI VR Glass",
            Self::AndroidUnknown => "Android (unknown)",
            Self::VisionOSHeadset => "visionOS Headset",
            Self::WindowsPc => "Windows PC",
            Self::LinuxPc => "Linux PC",
            Self::Macos => "macOS",
            Self::Unknown => "Unknown",
        };
        write!(f, "{name}")
    }
}

#[cfg_attr(not(target_os = "android"), expect(unused_variables))]
pub fn platform(runtime_name: Option<String>, runtime_version: Option<u64>) -> Platform {
    #[cfg(target_os = "android")]
    {
        let manufacturer = android::manufacturer_name();
        let model = android::model_name();
        let device = android::device_name();
        let product = android::product_name();

        // TODO: Better Android XR heuristic
        // (Maybe check runtime json for /system/lib64/libopenxr.google.so?)

        alvr_common::info!(
            "manufacturer: {manufacturer}, model: {model}, device: {device}, product: {product}, \
            runtime_name: {runtime_name:?}, runtime_version: {runtime_version:?}",
        );

        match (
            manufacturer.as_str(),
            model.as_str(),
            device.as_str(),
            product.as_str(),
        ) {
            ("Oculus", _, "monterey", _) => Platform::Quest1,
            ("Oculus", _, "hollywood", _) => Platform::Quest2,
            ("Oculus", _, "eureka", _) => Platform::Quest3,
            ("Oculus", _, "panther", _) => Platform::Quest3S,
            ("Oculus", _, "seacliff", _) => Platform::QuestPro,
            ("Oculus", _, _, _) => Platform::QuestUnknown,
            ("Pico", "Pico Neo 3" | "Pico Neo3 Link", _, _) => Platform::PicoNeo3,
            ("Pico", _, _, "PICO 4 Pro") => Platform::Pico4Pro,
            ("Pico", _, _, "PICO 4 Enterprise") => Platform::Pico4Enterprise,
            ("Pico", _, _, "PICO 4") => Platform::Pico4,
            ("Pico", _, _, "PICO 4 Ultra") => Platform::Pico4Ultra,
            ("Pico", _, _, "PICO G3") => Platform::PicoG3,
            ("Pico", _, _, _) => Platform::PicoUnknown,
            ("HTC", "VIVE Focus 3", _, _) => Platform::Focus3,
            ("HTC", "VIVE Focus Vision", _, _) => Platform::FocusVision,
            ("HTC", "VIVE XR Series", _, _) => Platform::XRElite,
            ("HTC", _, _, _) => Platform::ViveUnknown,
            ("YVR", _, _, _) => Platform::Yvr,
            ("Play For Dream", _, _, _) => Platform::PlayForDreamMR,
            ("samsung", _, "xrvst2", _) => Platform::SamsungGalaxyXR,
            (manufacturer, _, _, _)
                if manufacturer.eq_ignore_ascii_case("HUAWEI")
                    || manufacturer.eq_ignore_ascii_case("HONOR") =>
            {
                Platform::HuaweiVrGlass
            }
            _ => Platform::AndroidUnknown,
        }
    }
    #[cfg(not(target_os = "android"))]
    {
        match std::env::consts::OS {
            "visionos" => Platform::VisionOSHeadset,
            "windows" => Platform::WindowsPc,
            "linux" => Platform::LinuxPc,
            "macos" => Platform::Macos,
            _ => Platform::Unknown,
        }
    }
}

#[cfg(not(target_os = "android"))]
pub fn local_ip() -> std::net::IpAddr {
    use std::net::{IpAddr, Ipv4Addr};

    local_ip_address::local_ip().unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED))
}

#[cfg(not(any(target_os = "android", target_arch = "wasm32")))]
pub fn local_lan_ipv4s() -> Vec<std::net::Ipv4Addr> {
    use std::net::IpAddr;

    let primary = match local_ip_address::local_ip() {
        Ok(IpAddr::V4(ip)) => Some(ip),
        _ => None,
    };

    let interfaces = local_ip_address::list_afinet_netifas()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(name, ip)| match ip {
            IpAddr::V4(v4) => Some((name, v4)),
            IpAddr::V6(_) => None,
        })
        .collect::<Vec<_>>();

    rank_lan_ipv4s(primary, &interfaces)
}

#[cfg(not(any(target_os = "android", target_arch = "wasm32")))]
fn is_likely_virtual_interface(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    [
        "vethernet",
        "wsl",
        "hyper-v",
        "virtualbox",
        "vbox",
        "vmware",
        "vmnet",
        "docker",
        "br-",
        "veth",
        "tailscale",
        "zerotier",
        "utun",
        "tun",
        "tap",
        "wg",
        "loopback",
    ]
    .iter()
    .any(|pattern| lower.contains(pattern))
}

#[cfg(not(any(target_os = "android", target_arch = "wasm32")))]
fn is_usable_lan_ipv4(ip: std::net::Ipv4Addr) -> bool {
    !ip.is_unspecified() && !ip.is_loopback() && !ip.is_link_local() && !ip.is_multicast()
}

#[cfg(not(any(target_os = "android", target_arch = "wasm32")))]
fn rank_lan_ipv4s(
    primary: Option<std::net::Ipv4Addr>,
    interfaces: &[(String, std::net::Ipv4Addr)],
) -> Vec<std::net::Ipv4Addr> {
    let mut ranked: Vec<(u8, std::net::Ipv4Addr)> = Vec::new();

    if let Some(ip) = primary.filter(|ip| is_usable_lan_ipv4(*ip)) {
        ranked.push((0, ip));
    }

    for (name, ip) in interfaces {
        if !is_usable_lan_ipv4(*ip) {
            continue;
        }
        let virtual_if = is_likely_virtual_interface(name);
        let priority = match (ip.is_private(), virtual_if) {
            (true, false) => 1,
            (true, true) => 2,
            (false, false) => 3,
            (false, true) => 4,
        };
        ranked.push((priority, *ip));
    }

    ranked.sort_by_key(|(priority, ip)| (*priority, ip.octets()));

    let mut result = Vec::new();
    for (_, ip) in ranked {
        if !result.contains(&ip) {
            result.push(ip);
        }
    }
    result
}

#[cfg(all(test, not(any(target_os = "android", target_arch = "wasm32"))))]
mod lan_ip_tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[test]
    fn ranks_primary_and_private_physical_lan_ips_first() {
        let primary = Some(Ipv4Addr::new(192, 168, 10, 88));
        let interfaces = vec![
            ("Loopback".to_owned(), Ipv4Addr::LOCALHOST),
            ("APIPA".to_owned(), Ipv4Addr::new(169, 254, 12, 34)),
            (
                "vEthernet (WSL)".to_owned(),
                Ipv4Addr::new(172, 24, 16, 1),
            ),
            ("Wi-Fi".to_owned(), Ipv4Addr::new(192, 168, 10, 88)),
            ("Ethernet".to_owned(), Ipv4Addr::new(10, 0, 0, 12)),
            ("Tailscale".to_owned(), Ipv4Addr::new(100, 64, 0, 5)),
        ];

        assert_eq!(
            rank_lan_ipv4s(primary, &interfaces),
            vec![
                Ipv4Addr::new(192, 168, 10, 88),
                Ipv4Addr::new(10, 0, 0, 12),
                Ipv4Addr::new(172, 24, 16, 1),
                Ipv4Addr::new(100, 64, 0, 5),
            ]
        );
    }
}

#[derive(SettingsSchema, Serialize, Deserialize, Clone)]
pub enum ClientFlavor {
    Store,
    Github,
    Custom(String),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum ThermalStatus {
    #[default]
    None = 0,
    Light = 1,
    Moderate = 2,
    Severe = 3,
    Critical = 4,
    Emergency = 5,
    Shutdown = 6,
}

impl ThermalStatus {
    pub const fn from_android_status(status: i32) -> Option<Self> {
        match status {
            0 => Some(Self::None),
            1 => Some(Self::Light),
            2 => Some(Self::Moderate),
            3 => Some(Self::Severe),
            4 => Some(Self::Critical),
            5 => Some(Self::Emergency),
            6 => Some(Self::Shutdown),
            _ => None,
        }
    }

    pub const fn is_elevated(self) -> bool {
        (self as u8) >= (Self::Light as u8)
    }
}

impl Display for ThermalStatus {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let name = match self {
            Self::None => "NONE",
            Self::Light => "LIGHT",
            Self::Moderate => "MODERATE",
            Self::Severe => "SEVERE",
            Self::Critical => "CRITICAL",
            Self::Emergency => "EMERGENCY",
            Self::Shutdown => "SHUTDOWN",
        };
        write!(f, "{name}")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AndroidThreadPriority {
    Display,
    UrgentDisplay,
}

impl AndroidThreadPriority {
    // Standard nice values defined in android.os.Process.
    pub const fn as_nice(self) -> i32 {
        match self {
            Self::Display => -4,       // THREAD_PRIORITY_DISPLAY
            Self::UrgentDisplay => -8, // THREAD_PRIORITY_URGENT_DISPLAY
        }
    }
}

#[cfg(any(target_os = "android", test))]
pub(crate) mod wifi_lock {
    pub trait WifiLockOps {
        type Lock;
        type Error;

        fn create_lock(&mut self) -> Result<Self::Lock, Self::Error>;
        fn is_held(&mut self, lock: &Self::Lock) -> Result<bool, Self::Error>;
        fn acquire(&mut self, lock: &Self::Lock) -> Result<(), Self::Error>;
        fn release(&mut self, lock: &Self::Lock) -> Result<(), Self::Error>;
    }

    #[derive(Debug, PartialEq, Eq)]
    pub enum WifiLockOutcome {
        Acquired,
        Released,
        NoOp,
        Mismatch { expected: bool, actual: bool },
    }

    pub struct WifiLockSlot<L> {
        lock: Option<L>,
    }

    impl<L> Default for WifiLockSlot<L> {
        fn default() -> Self {
            Self { lock: None }
        }
    }

    impl<L> WifiLockSlot<L> {
        pub fn set<O>(&mut self, enabled: bool, ops: &mut O) -> Result<WifiLockOutcome, O::Error>
        where
            O: WifiLockOps<Lock = L>,
        {
            if enabled {
                if self.lock.is_none() {
                    self.lock = Some(ops.create_lock()?);
                }
                let lock = self.lock.as_ref().expect("wifi lock just initialized");
                if ops.is_held(lock)? {
                    return Ok(WifiLockOutcome::NoOp);
                }
                ops.acquire(lock)?;
                let held = ops.is_held(lock)?;
                if held {
                    Ok(WifiLockOutcome::Acquired)
                } else {
                    Ok(WifiLockOutcome::Mismatch {
                        expected: true,
                        actual: false,
                    })
                }
            } else {
                let Some(lock) = self.lock.as_ref() else {
                    return Ok(WifiLockOutcome::NoOp);
                };
                if !ops.is_held(lock)? {
                    return Ok(WifiLockOutcome::NoOp);
                }
                ops.release(lock)?;
                let held = ops.is_held(lock)?;
                if !held {
                    Ok(WifiLockOutcome::Released)
                } else {
                    Ok(WifiLockOutcome::Mismatch {
                        expected: false,
                        actual: true,
                    })
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        AndroidThreadPriority, ThermalStatus,
        wifi_lock::{WifiLockOps, WifiLockOutcome, WifiLockSlot},
    };

    struct FakeWifiLockOps {
        created_count: usize,
        locks_held: Vec<bool>,
        acquire_calls: Vec<usize>,
        release_calls: Vec<usize>,
    }

    impl FakeWifiLockOps {
        fn new() -> Self {
            Self {
                created_count: 0,
                locks_held: Vec::new(),
                acquire_calls: Vec::new(),
                release_calls: Vec::new(),
            }
        }
    }

    impl WifiLockOps for FakeWifiLockOps {
        type Lock = usize;
        type Error = &'static str;

        fn create_lock(&mut self) -> Result<Self::Lock, Self::Error> {
            let id = self.created_count;
            self.created_count += 1;
            self.locks_held.push(false);
            Ok(id)
        }

        fn is_held(&mut self, lock: &Self::Lock) -> Result<bool, Self::Error> {
            Ok(self.locks_held[*lock])
        }

        fn acquire(&mut self, lock: &Self::Lock) -> Result<(), Self::Error> {
            self.acquire_calls.push(*lock);
            self.locks_held[*lock] = true;
            Ok(())
        }

        fn release(&mut self, lock: &Self::Lock) -> Result<(), Self::Error> {
            self.release_calls.push(*lock);
            self.locks_held[*lock] = false;
            Ok(())
        }
    }

    #[test]
    fn wifi_lock_acquires_and_releases_same_instance() {
        let mut slot = WifiLockSlot::default();
        let mut ops = FakeWifiLockOps::new();

        assert_eq!(slot.set(true, &mut ops), Ok(WifiLockOutcome::Acquired));
        assert_eq!(ops.created_count, 1);
        assert_eq!(ops.locks_held, vec![true]);

        assert_eq!(slot.set(false, &mut ops), Ok(WifiLockOutcome::Released));
        assert_eq!(ops.created_count, 1);
        assert_eq!(ops.acquire_calls, vec![0]);
        assert_eq!(ops.release_calls, vec![0]);
        assert_eq!(ops.locks_held, vec![false]);
    }

    #[test]
    fn wifi_lock_repeated_calls_are_idempotent() {
        let mut slot = WifiLockSlot::default();
        let mut ops = FakeWifiLockOps::new();

        assert_eq!(slot.set(false, &mut ops), Ok(WifiLockOutcome::NoOp));
        assert_eq!(ops.created_count, 0);

        assert_eq!(slot.set(true, &mut ops), Ok(WifiLockOutcome::Acquired));
        assert_eq!(slot.set(true, &mut ops), Ok(WifiLockOutcome::NoOp));
        assert_eq!(ops.created_count, 1);
        assert_eq!(ops.acquire_calls, vec![0]);

        assert_eq!(slot.set(false, &mut ops), Ok(WifiLockOutcome::Released));
        assert_eq!(slot.set(false, &mut ops), Ok(WifiLockOutcome::NoOp));
        assert_eq!(ops.created_count, 1);
        assert_eq!(ops.release_calls, vec![0]);

        // Re-acquiring after release reuses the retained lock instance.
        assert_eq!(slot.set(true, &mut ops), Ok(WifiLockOutcome::Acquired));
        assert_eq!(ops.created_count, 1);
        assert_eq!(ops.acquire_calls, vec![0, 0]);
        assert_eq!(ops.locks_held, vec![true]);
    }

    #[test]
    fn thermal_status_mapping_and_ordering() {
        assert_eq!(
            ThermalStatus::from_android_status(0),
            Some(ThermalStatus::None)
        );
        assert_eq!(
            ThermalStatus::from_android_status(1),
            Some(ThermalStatus::Light)
        );
        assert_eq!(
            ThermalStatus::from_android_status(2),
            Some(ThermalStatus::Moderate)
        );
        assert_eq!(
            ThermalStatus::from_android_status(6),
            Some(ThermalStatus::Shutdown)
        );
        assert_eq!(ThermalStatus::from_android_status(-1), None);
        assert_eq!(ThermalStatus::from_android_status(7), None);

        assert!(!ThermalStatus::None.is_elevated());
        assert!(ThermalStatus::Light.is_elevated());
        assert!(ThermalStatus::Moderate.is_elevated());
        assert!(ThermalStatus::Severe.is_elevated());
        assert!(ThermalStatus::Shutdown > ThermalStatus::Moderate);
    }

    #[test]
    fn android_thread_priority_nice_values() {
        assert_eq!(AndroidThreadPriority::Display.as_nice(), -4);
        assert_eq!(AndroidThreadPriority::UrgentDisplay.as_nice(), -8);
    }
}
