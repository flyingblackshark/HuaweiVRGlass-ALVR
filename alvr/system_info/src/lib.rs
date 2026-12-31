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
    Lynx,
    HuaweiVrGlass,
    AndroidUnknown,
    AppleHeadset,
    WindowsPc,
    LinuxPc,
    Macos,
    Unknown,
}

impl Platform {
    pub const fn is_quest(&self) -> bool {
        matches!(
            self,
            Platform::Quest1
                | Platform::Quest2
                | Platform::Quest3
                | Platform::Quest3S
                | Platform::QuestPro
                | Platform::QuestUnknown
        )
    }

    pub const fn is_pico(&self) -> bool {
        matches!(
            self,
            Platform::PicoG3
                | Platform::PicoNeo3
                | Platform::Pico4
                | Platform::Pico4Pro
                | Platform::Pico4Enterprise
                | Platform::Pico4Ultra
                | Platform::PicoUnknown
        )
    }

    pub const fn is_vive(&self) -> bool {
        matches!(
            self,
            Platform::Focus3 | Platform::FocusVision | Platform::XRElite | Platform::ViveUnknown
        )
    }

    pub const fn is_yvr(&self) -> bool {
        matches!(self, Platform::Yvr | Platform::PlayForDreamMR)
    }

    pub const fn is_huawei(&self) -> bool {
        matches!(self, Platform::HuaweiVrGlass)
    }
}

impl Display for Platform {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let name = match self {
            Platform::Quest1 => "Quest 1",
            Platform::Quest2 => "Quest 2",
            Platform::Quest3 => "Quest 3",
            Platform::Quest3S => "Quest 3S",
            Platform::QuestPro => "Quest Pro",
            Platform::QuestUnknown => "Quest (unknown)",
            Platform::PicoNeo3 => "Pico Neo 3",
            Platform::Pico4 => "Pico 4",
            Platform::Pico4Pro => "Pico 4 Pro",
            Platform::Pico4Enterprise => "Pico 4 Enterprise",
            Platform::Pico4Ultra => "Pico 4 Ultra",
            Platform::PicoG3 => "Pico G3",
            Platform::PicoUnknown => "Pico (unknown)",
            Platform::Focus3 => "VIVE Focus 3",
            Platform::FocusVision => "VIVE Focus Vision",
            Platform::XRElite => "VIVE XR Elite",
            Platform::ViveUnknown => "HTC VIVE (unknown)",
            Platform::Yvr => "YVR",
            Platform::PlayForDreamMR => "Play For Dream MR",
            Platform::Lynx => "Lynx Headset",
            Platform::HuaweiVrGlass => "HUAWEI VR Glass",
            Platform::AndroidUnknown => "Android (unknown)",
            Platform::AppleHeadset => "Apple Headset",
            Platform::WindowsPc => "Windows PC",
            Platform::LinuxPc => "Linux PC",
            Platform::Macos => "macOS",
            Platform::Unknown => "Unknown",
        };
        write!(f, "{name}")
    }
}

pub fn platform() -> Platform {
    #[cfg(target_os = "android")]
    {
        let manufacturer = android::manufacturer_name();
        let model = android::model_name();
        let device = android::device_name();
        let product = android::product_name();

        alvr_common::info!(
            "manufacturer: {manufacturer}, model: {model}, device: {device}, product: {product}"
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
            ("Lynx Mixed Reality", _, _, _) => Platform::Lynx,
            (manufacturer, _, _, _)
                if manufacturer.eq_ignore_ascii_case("HUAWEI")
                    || manufacturer.eq_ignore_ascii_case("HONOR") =>
            {
                Platform::HuaweiVrGlass
            }
            _ => Platform::AndroidUnknown,
        }
    }
    #[cfg(target_os = "ios")]
    {
        Platform::AppleHeadset
    }
    #[cfg(windows)]
    {
        Platform::WindowsPc
    }
    #[cfg(target_os = "linux")]
    {
        Platform::LinuxPc
    }
    #[cfg(target_os = "macos")]
    {
        Platform::Macos
    }
    #[cfg(not(any(
        target_os = "android",
        target_os = "ios",
        windows,
        target_os = "linux",
        target_os = "macos"
    )))]
    {
        Platform::Unknown
    }
}

#[cfg(not(target_os = "android"))]
pub fn local_ip() -> std::net::IpAddr {
    use std::net::{IpAddr, Ipv4Addr};

    local_ip_address::local_ip().unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED))
}

#[derive(SettingsSchema, Serialize, Deserialize, Clone)]
pub enum ClientFlavor {
    Store,
    Github,
    Custom(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ThermalStatus {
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
        (self as u8) >= (Self::Moderate as u8)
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
        wifi_lock::{WifiLockOps, WifiLockOutcome, WifiLockSlot},
        AndroidThreadPriority, ThermalStatus,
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
        assert!(!ThermalStatus::Light.is_elevated());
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
