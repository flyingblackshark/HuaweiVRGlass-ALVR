use alvr_common::{error, info, parking_lot::RwLock};
use app_dirs2::{AppDataType, AppInfo};
use rand::RngExt;
use serde::{Deserialize, Serialize};
use std::{
    fs,
    net::{IpAddr, SocketAddr},
    path::PathBuf,
    sync::LazyLock,
};

// `None` = not explicitly overridden in memory (read from persisted Config);
// `Some(None)` = explicitly cleared;
// `Some(Some(addr))` = explicitly set to direct/manual server IP[:port].
static MANUAL_SERVER_ADDR_OVERRIDE: LazyLock<RwLock<Option<Option<SocketAddr>>>> =
    LazyLock::new(|| RwLock::new(None));

// `None` = not explicitly overridden in memory (read from persisted Config);
// `Some(None)` = explicitly cleared;
// `Some(Some(pin))` = explicitly set to 6-digit pairing PIN.
static PAIRING_PIN_OVERRIDE: LazyLock<RwLock<Option<Option<String>>>> =
    LazyLock::new(|| RwLock::new(None));

fn config_path() -> PathBuf {
    app_dirs2::app_root(
        AppDataType::UserConfig,
        &AppInfo {
            name: "ALVR Client",
            author: "ALVR",
        },
    )
    .unwrap()
    .join("session.json")
}

#[derive(Serialize, Deserialize)]
pub struct Config {
    pub hostname: String,
    pub protocol_id: String,
    #[serde(default)]
    pub manual_server_ip: Option<String>,
    #[serde(default)]
    pub pairing_pin: Option<String>,
}

impl Default for Config {
    fn default() -> Self {
        let mut rng = rand::rng();

        Self {
            hostname: format!(
                "{}{}{}{}.client.local.",
                rng.random_range(0..10),
                rng.random_range(0..10),
                rng.random_range(0..10),
                rng.random_range(0..10),
            ),
            protocol_id: alvr_common::protocol_id(),
            manual_server_ip: None,
            pairing_pin: None,
        }
    }
}

impl Config {
    pub fn load() -> Self {
        if let Ok(config_string) = fs::read_to_string(config_path()) {
            // Failure happens if the Config signature changed between versions.
            // todo: recover data from mismatched Config signature. low priority
            if let Ok(config) = serde_json::from_str(&config_string) {
                return config;
            } else {
                info!("Error parsing ALVR config. Using default");
            }
        } else {
            info!("Error reading ALVR config. Using default");
        }

        let config = Config::default();
        config.store();

        config
    }

    pub fn store(&self) {
        let config_string = serde_json::to_string(self).unwrap();
        if let Err(e) = fs::write(config_path(), config_string) {
            error!("Error writing ALVR config: {e}")
        }
    }
}

pub fn parse_manual_server_addr(raw: &str) -> Result<Option<SocketAddr>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }

    let addr = if let Ok(socket_addr) = trimmed.parse::<SocketAddr>() {
        socket_addr
    } else if let Ok(ip) = trimmed.parse::<IpAddr>() {
        SocketAddr::new(ip, alvr_sockets::SERVER_PORT)
    } else {
        return Err(format!("无效的服务器 IP 地址：{trimmed}"));
    };

    if addr.ip().is_unspecified() {
        return Err("服务器 IP 不能为 0.0.0.0 或 ::".to_owned());
    }
    if addr.port() == 0 {
        return Err("服务器端口不能为 0".to_owned());
    }

    Ok(Some(addr))
}

pub fn format_manual_server_addr(addr: SocketAddr) -> String {
    if addr.port() == alvr_sockets::SERVER_PORT {
        addr.ip().to_string()
    } else {
        addr.to_string()
    }
}

pub fn set_manual_server_address(raw: Option<&str>) -> Result<Option<SocketAddr>, String> {
    let parsed = match raw {
        Some(value) => parse_manual_server_addr(value)?,
        None => None,
    };

    *MANUAL_SERVER_ADDR_OVERRIDE.write() = Some(parsed);

    // On Android, JNI may configure the server IP before `ndk_context` is initialized; calling
    // `app_dirs2::app_root` there can panic inside `ndk_context::android_context()`. Android
    // persists the value in SharedPreferences and syncs it to `session.json` in `ClientCoreContext::new`.
    #[cfg(not(target_os = "android"))]
    if let Ok(root) = app_dirs2::app_root(
        AppDataType::UserConfig,
        &AppInfo {
            name: "ALVR Client",
            author: "ALVR",
        },
    ) {
        let path = root.join("session.json");
        let mut config = fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str::<Config>(&s).ok())
            .unwrap_or_default();
        config.manual_server_ip = parsed.map(format_manual_server_addr);
        if let Ok(serialized) = serde_json::to_string(&config) {
            let _ = fs::write(path, serialized);
        }
    }

    Ok(parsed)
}

pub fn parse_pairing_pin(raw: &str) -> Result<Option<String>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }

    alvr_session::normalize_pairing_pin(trimmed).map(Some)
}

pub fn set_pairing_pin(raw: Option<&str>) -> Result<Option<String>, String> {
    let parsed = match raw {
        Some(value) => parse_pairing_pin(value)?,
        None => None,
    };

    *PAIRING_PIN_OVERRIDE.write() = Some(parsed.clone());

    #[cfg(not(target_os = "android"))]
    if let Ok(root) = app_dirs2::app_root(
        AppDataType::UserConfig,
        &AppInfo {
            name: "ALVR Client",
            author: "ALVR",
        },
    ) {
        let path = root.join("session.json");
        let mut config = fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str::<Config>(&s).ok())
            .unwrap_or_default();
        config.pairing_pin = parsed.clone();
        if let Ok(serialized) = serde_json::to_string(&config) {
            let _ = fs::write(path, serialized);
        }
    }

    Ok(parsed)
}

pub fn get_pairing_pin() -> Option<String> {
    if let Some(override_pin) = PAIRING_PIN_OVERRIDE.read().clone() {
        return override_pin;
    }

    Config::load()
        .pairing_pin
        .as_deref()
        .and_then(|raw| parse_pairing_pin(raw).ok().flatten())
}

pub(crate) fn sync_connection_overrides_to_config(config: &mut Config) -> bool {
    let mut changed = false;

    if let Some(override_addr) = *MANUAL_SERVER_ADDR_OVERRIDE.read() {
        let desired = override_addr.map(format_manual_server_addr);
        if config.manual_server_ip != desired {
            config.manual_server_ip = desired;
            changed = true;
        }
    }

    if let Some(override_pin) = PAIRING_PIN_OVERRIDE.read().clone()
        && config.pairing_pin != override_pin
    {
        config.pairing_pin = override_pin;
        changed = true;
    }

    changed
}

pub fn get_manual_server_address() -> Option<SocketAddr> {
    if let Some(override_addr) = *MANUAL_SERVER_ADDR_OVERRIDE.read() {
        return override_addr;
    }

    Config::load()
        .manual_server_ip
        .as_deref()
        .and_then(|raw| parse_manual_server_addr(raw).ok().flatten())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, Ipv6Addr};

    #[test]
    fn parses_empty_ipv4_ipv6_and_custom_ports() {
        assert_eq!(parse_manual_server_addr(""), Ok(None));
        assert_eq!(parse_manual_server_addr("   \t\n "), Ok(None));

        assert_eq!(
            parse_manual_server_addr(" 192.168.1.100 "),
            Ok(Some(SocketAddr::new(
                IpAddr::V4(Ipv4Addr::new(192, 168, 1, 100)),
                alvr_sockets::SERVER_PORT,
            )))
        );
        assert_eq!(
            parse_manual_server_addr("192.168.1.100:12345"),
            Ok(Some(SocketAddr::new(
                IpAddr::V4(Ipv4Addr::new(192, 168, 1, 100)),
                12345,
            )))
        );
        assert_eq!(
            parse_manual_server_addr("fe80::1"),
            Ok(Some(SocketAddr::new(
                IpAddr::V6("fe80::1".parse::<Ipv6Addr>().unwrap()),
                alvr_sockets::SERVER_PORT,
            )))
        );
        assert_eq!(
            parse_manual_server_addr("[::1]:9943"),
            Ok(Some(SocketAddr::new(
                IpAddr::V6(Ipv6Addr::LOCALHOST),
                alvr_sockets::SERVER_PORT,
            )))
        );
    }

    #[test]
    fn rejects_invalid_unspecified_and_zero_port_addresses() {
        assert!(parse_manual_server_addr("not-an-ip").is_err());
        assert!(parse_manual_server_addr("999.1.2.3").is_err());
        assert!(parse_manual_server_addr("0.0.0.0").is_err());
        assert!(parse_manual_server_addr("::").is_err());
        assert!(parse_manual_server_addr("192.168.1.100:0").is_err());
    }

    #[test]
    fn formats_default_and_custom_ports() {
        let default_addr = SocketAddr::new(
            IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5)),
            alvr_sockets::SERVER_PORT,
        );
        assert_eq!(format_manual_server_addr(default_addr), "10.0.0.5");

        let custom_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5)), 9950);
        assert_eq!(format_manual_server_addr(custom_addr), "10.0.0.5:9950");
    }

    #[test]
    fn deserializes_legacy_config_without_manual_server_ip() {
        let legacy = r#"{"hostname":"1234.client.local.","protocol_id":"21.0.0-dev17"}"#;
        let parsed: Config = serde_json::from_str(legacy).unwrap();
        assert_eq!(parsed.hostname, "1234.client.local.");
        assert_eq!(parsed.manual_server_ip, None);
        assert_eq!(parsed.pairing_pin, None);
    }

    #[test]
    fn parses_and_validates_pairing_pin() {
        assert_eq!(parse_pairing_pin(""), Ok(None));
        assert_eq!(parse_pairing_pin("   "), Ok(None));
        assert_eq!(parse_pairing_pin(" 048291 "), Ok(Some("048291".to_owned())));
        assert!(parse_pairing_pin("12345").is_err());
        assert!(parse_pairing_pin("1234567").is_err());
        assert!(parse_pairing_pin("12ab56").is_err());
    }
}
