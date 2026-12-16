//! Settings stored in NVS and set through the USB console, so one firmware
//! image serves every board and contains no credentials.
//!
//! `config set <key> <value>` stores a value, `reboot` applies it.

use std::sync::OnceLock;

use esp_idf_svc::nvs::{EspNvs, NvsDefault};

/// Every setting, and whether `config` masks its value.
pub const KEYS: &[(&str, bool)] = &[
    ("wifi_ssid", false),
    ("wifi_pass", true),
    ("mqtt_url", false),
    ("mqtt_user", false),
    ("mqtt_pass", true),
    ("device_id", false),
    ("tach", false),
];

#[derive(Debug, Default, Clone)]
pub struct Config {
    pub wifi_ssid: String,
    pub wifi_pass: String,
    /// `mqtt://host:1883` or `mqtts://host:8883`.
    pub mqtt_url: String,
    pub mqtt_user: String,
    pub mqtt_pass: String,
    /// Empty means `fan_<MAC>`.
    pub device_id: String,
    /// `false` when no tach wire is connected.
    pub tach: bool,
}

static CONFIG: OnceLock<Config> = OnceLock::new();

/// The settings read at boot. Changes need a reboot.
pub fn get() -> &'static Config {
    CONFIG.get_or_init(Config::default)
}

/// Reads the settings from NVS. Call once at boot, before `get`.
pub fn load(nvs: Option<&EspNvs<NvsDefault>>) {
    let read = |key: &str| nvs.map(|nvs| read_str(nvs, key)).unwrap_or_default();
    let config = Config {
        wifi_ssid: read("wifi_ssid"),
        wifi_pass: read("wifi_pass"),
        mqtt_url: read("mqtt_url"),
        mqtt_user: read("mqtt_user"),
        mqtt_pass: read("mqtt_pass"),
        device_id: read("device_id"),
        tach: !matches!(
            read("tach").to_ascii_lowercase().as_str(),
            "false" | "0" | "no" | "off"
        ),
    };
    let _ = CONFIG.set(config);
}

/// Stores a value. An empty value removes the key.
pub fn set(nvs: &EspNvs<NvsDefault>, key: &str, value: &str) -> Result<(), String> {
    if !KEYS.iter().any(|(name, _)| *name == key) {
        return Err(format!("error: unknown key `{key}`, type `config` for the list"));
    }
    let result = if value.is_empty() {
        nvs.remove(key).map(|_| ())
    } else {
        nvs.set_str(key, value)
    };
    result.map_err(|err| format!("error: storing {key} failed: {err}"))
}

/// All keys with their stored values, passwords masked.
pub fn show(nvs: &EspNvs<NvsDefault>) -> String {
    let mut out = String::new();
    for (key, secret) in KEYS {
        let value = read_str(nvs, key);
        let shown = match (value.is_empty(), secret) {
            (true, _) => "(empty)".to_string(),
            (false, true) => format!("(set, {} chars)", value.chars().count()),
            (false, false) => value,
        };
        out.push_str(&format!("  {key:<10} {shown}\n"));
    }
    out.push_str("`config set <key> <value>` stores a value, `reboot` applies it");
    out
}

fn read_str(nvs: &EspNvs<NvsDefault>, key: &str) -> String {
    let mut buf = [0u8; 128];
    nvs.get_str(key, &mut buf)
        .ok()
        .flatten()
        .unwrap_or_default()
        .to_string()
}
