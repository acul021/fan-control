use std::fs;

/// Settings read from `secrets.env` and baked into the firmware.
/// A missing file or key leaves the value empty, and the firmware then runs
/// without Wi-Fi or MQTT.
const KEYS: &[&str] = &[
    "FAN_WIFI_SSID",
    "FAN_WIFI_PASS",
    "FAN_MQTT_URL",
    "FAN_MQTT_USER",
    "FAN_MQTT_PASS",
    "FAN_DEVICE_ID",
    "FAN_TACH",
];

fn main() {
    embuild::espidf::sysenv::output();

    println!("cargo:rerun-if-changed=secrets.env");
    let content = fs::read_to_string("secrets.env").unwrap_or_default();
    for key in KEYS {
        let value = content
            .lines()
            .map(str::trim)
            .filter(|line| !line.starts_with('#'))
            .filter_map(|line| line.split_once('='))
            .find(|(name, _)| name.trim() == *key)
            .map(|(_, value)| value.trim().trim_matches('"'))
            .unwrap_or("");
        println!("cargo:rustc-env={key}={value}");
    }
}
