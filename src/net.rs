//! Wi-Fi and MQTT with Home Assistant discovery.
//!
//! A background thread connects to Wi-Fi, keeps reconnecting it, and creates
//! the MQTT client. Another thread reads MQTT events and forwards them to the
//! main loop as `NetEvent`s. The main loop owns the fan and does all
//! publishing through `Mqtt`.

use std::net::Ipv4Addr;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use esp_idf_svc::eventloop::EspSystemEventLoop;
use esp_idf_svc::hal::modem::Modem;
use esp_idf_svc::mqtt::client::{
    EspMqttClient, EspMqttConnection, EventPayload, LwtConfiguration, MqttClientConfiguration,
    QoS,
};
use esp_idf_svc::nvs::EspDefaultNvsPartition;
use esp_idf_svc::sys::EspError;
use esp_idf_svc::wifi::{AuthMethod, BlockingWifi, ClientConfiguration, Configuration, EspWifi};

pub const WIFI_SSID: &str = env!("FAN_WIFI_SSID");
const WIFI_PASS: &str = env!("FAN_WIFI_PASS");
pub const MQTT_URL: &str = env!("FAN_MQTT_URL");
const MQTT_USER: &str = env!("FAN_MQTT_USER");
const MQTT_PASS: &str = env!("FAN_MQTT_PASS");
const DEVICE_ID: &str = env!("FAN_DEVICE_ID");
const TACH: &str = env!("FAN_TACH");

/// `false` when `FAN_TACH` is `false`, `0`, `no` or `off`, i.e. the tach wire
/// is not connected. The rpm sensor is then removed from Home Assistant.
pub fn tach_enabled() -> bool {
    !matches!(TACH.to_ascii_lowercase().as_str(), "false" | "0" | "no" | "off")
}

const HA_STATUS_TOPIC: &str = "homeassistant/status";

pub enum NetEvent {
    MqttConnected,
    MqttDisconnected,
    Message { topic: String, payload: String },
}

#[derive(Default, Clone)]
pub struct NetStatus {
    pub wifi: bool,
    pub ip: Option<Ipv4Addr>,
    pub mqtt: bool,
}

pub struct Topics {
    pub id: String,
    pub availability: String,
    pub state: String,
    pub command: String,
    pub percentage: String,
    pub percentage_command: String,
    pub rpm: String,
}

impl Topics {
    fn new() -> Self {
        let id = if DEVICE_ID.is_empty() { default_device_id() } else { DEVICE_ID.to_string() };
        let base = format!("fancontrol/{id}");
        Self {
            availability: format!("{base}/availability"),
            state: format!("{base}/state"),
            command: format!("{base}/set"),
            percentage: format!("{base}/percentage"),
            percentage_command: format!("{base}/percentage/set"),
            rpm: format!("{base}/rpm"),
            id,
        }
    }
}

/// `fan_` plus the chip's factory MAC address, like Zigbee2MQTT uses the IEEE
/// address. Unique per chip and stable across reflashing.
fn default_device_id() -> String {
    let mut mac = [0u8; 6];
    // Reads the MAC from eFuse. Cannot fail with a valid buffer.
    unsafe { esp_idf_svc::sys::esp_efuse_mac_get_default(mac.as_mut_ptr()) };
    let hex: String = mac.iter().map(|byte| format!("{byte:02x}")).collect();
    format!("fan_{hex}")
}

/// Publishing side of MQTT, used by the main loop.
pub struct Mqtt {
    client: Arc<Mutex<Option<EspMqttClient<'static>>>>,
    pub topics: Topics,
    pub status: Arc<Mutex<NetStatus>>,
}

impl Mqtt {
    pub fn is_connected(&self) -> bool {
        self.status.lock().unwrap().mqtt
    }

    pub fn publish(&self, topic: &str, payload: &str, retain: bool) {
        if !self.is_connected() {
            return;
        }
        if let Some(client) = self.client.lock().unwrap().as_mut() {
            if let Err(err) = client.enqueue(topic, QoS::AtLeastOnce, retain, payload.as_bytes()) {
                log::warn!("publishing to {topic} failed: {err}");
            }
        }
    }

    /// Publishes the rpm unless the tach is disabled.
    pub fn publish_rpm(&self, rpm: u32) {
        if tach_enabled() {
            self.publish(&self.topics.rpm, &rpm.to_string(), false);
        }
    }

    fn subscribe(&self, topic: &str) {
        if let Some(client) = self.client.lock().unwrap().as_mut() {
            if let Err(err) = client.subscribe(topic, QoS::AtLeastOnce) {
                log::warn!("subscribing to {topic} failed: {err}");
            }
        }
    }

    /// Subscribes to the command topics and announces the entities to Home
    /// Assistant. Call after every (re)connect.
    pub fn on_connected(&self) {
        self.subscribe(&self.topics.command);
        self.subscribe(&self.topics.percentage_command);
        self.subscribe(HA_STATUS_TOPIC);
        self.announce();
    }

    /// Publishes the discovery config and the availability. Home Assistant
    /// sends `online` on its status topic after a restart, then call this again.
    pub fn announce(&self) {
        let t = &self.topics;
        let id = &t.id;
        // Like Zigbee2MQTT: a configured id is the device name and sets the
        // entity ids (fan.<id>, sensor.<id>_rpm). The MAC fallback gets a
        // readable name instead.
        let name = if DEVICE_ID.is_empty() {
            format!("Fan Control {}", &id[id.len().saturating_sub(4)..])
        } else {
            id.clone()
        };
        let device = format!(
            r#"{{"identifiers":["{id}"],"name":"{name}","model":"ESP32-S3","manufacturer":"DIY","sw_version":"{}"}}"#,
            env!("CARGO_PKG_VERSION")
        );
        let fan = format!(
            r#"{{"name":null,"unique_id":"{id}_fan","default_entity_id":"fan.{id}","availability_topic":"{}","state_topic":"{}","command_topic":"{}","percentage_state_topic":"{}","percentage_command_topic":"{}","speed_range_min":1,"speed_range_max":100,"device":{device}}}"#,
            t.availability, t.state, t.command, t.percentage, t.percentage_command
        );
        let rpm = format!(
            r#"{{"name":"Drehzahl","unique_id":"{id}_rpm","default_entity_id":"sensor.{id}_rpm","availability_topic":"{}","state_topic":"{}","unit_of_measurement":"rpm","state_class":"measurement","icon":"mdi:fan","device":{device}}}"#,
            t.availability, t.rpm
        );
        self.publish(&format!("homeassistant/fan/{id}/config"), &fan, true);
        // An empty retained config removes the sensor from Home Assistant.
        let rpm = if tach_enabled() { rpm.as_str() } else { "" };
        self.publish(&format!("homeassistant/sensor/{id}_rpm/config"), rpm, true);
        self.publish(&t.availability, "online", true);
    }
}

/// Starts Wi-Fi and MQTT in the background. Returns `None` when `secrets.env`
/// has no Wi-Fi SSID.
pub fn start(
    modem: Modem<'static>,
    sysloop: EspSystemEventLoop,
    nvs: EspDefaultNvsPartition,
    events: Sender<NetEvent>,
) -> Option<Mqtt> {
    if WIFI_SSID.is_empty() {
        log::warn!("no FAN_WIFI_SSID in secrets.env, running without network");
        return None;
    }

    let mqtt = Mqtt {
        client: Arc::new(Mutex::new(None)),
        topics: Topics::new(),
        status: Arc::new(Mutex::new(NetStatus::default())),
    };
    let client = mqtt.client.clone();
    let status = mqtt.status.clone();
    let availability = mqtt.topics.availability.clone();
    let client_id = mqtt.topics.id.clone();

    thread::Builder::new()
        .name("net".into())
        .stack_size(8 * 1024)
        .spawn(move || {
            if let Err(err) = run(modem, sysloop, nvs, events, client, status, &availability, &client_id) {
                log::error!("network thread stopped: {err}");
            }
        })
        .expect("spawning the network thread failed");

    Some(mqtt)
}

#[allow(clippy::too_many_arguments)]
fn run(
    modem: Modem<'static>,
    sysloop: EspSystemEventLoop,
    nvs: EspDefaultNvsPartition,
    events: Sender<NetEvent>,
    client: Arc<Mutex<Option<EspMqttClient<'static>>>>,
    status: Arc<Mutex<NetStatus>>,
    availability: &str,
    client_id: &str,
) -> Result<(), EspError> {
    let mut wifi = BlockingWifi::wrap(EspWifi::new(modem, sysloop.clone(), Some(nvs))?, sysloop)?;
    wifi.set_configuration(&Configuration::Client(ClientConfiguration {
        ssid: WIFI_SSID.try_into().expect("FAN_WIFI_SSID is longer than 32 bytes"),
        password: WIFI_PASS.try_into().expect("FAN_WIFI_PASS is longer than 64 bytes"),
        auth_method: if WIFI_PASS.is_empty() { AuthMethod::None } else { AuthMethod::WPA2Personal },
        ..Default::default()
    }))?;
    wifi.start()?;

    let mut mqtt_started = false;
    loop {
        let connected = wifi.is_connected().unwrap_or(false);
        if !connected {
            status.lock().unwrap().wifi = false;
            log::info!("connecting to Wi-Fi {WIFI_SSID}");
            match wifi.connect().and_then(|_| wifi.wait_netif_up()) {
                Ok(()) => {
                    let ip = wifi.wifi().sta_netif().get_ip_info().ok().map(|info| info.ip);
                    log::info!("Wi-Fi connected, IP {ip:?}");
                    let mut s = status.lock().unwrap();
                    s.wifi = true;
                    s.ip = ip;
                }
                Err(err) => {
                    log::warn!("Wi-Fi connect failed: {err}, retrying");
                    let _ = wifi.disconnect();
                    thread::sleep(Duration::from_secs(10));
                    continue;
                }
            }
        }

        // The MQTT client reconnects on its own, so create it only once.
        if !mqtt_started && !MQTT_URL.is_empty() {
            let conf = MqttClientConfiguration {
                client_id: Some(client_id),
                username: (!MQTT_USER.is_empty()).then_some(MQTT_USER),
                password: (!MQTT_PASS.is_empty()).then_some(MQTT_PASS),
                lwt: Some(LwtConfiguration {
                    topic: availability,
                    payload: b"offline",
                    qos: QoS::AtLeastOnce,
                    retain: true,
                }),
                keep_alive_interval: Some(Duration::from_secs(30)),
                reconnect_timeout: Some(Duration::from_secs(10)),
                ..Default::default()
            };
            match EspMqttClient::new(MQTT_URL, &conf) {
                Ok((mqtt_client, connection)) => {
                    *client.lock().unwrap() = Some(mqtt_client);
                    let events = events.clone();
                    let status = status.clone();
                    thread::Builder::new()
                        .name("mqtt".into())
                        .stack_size(6 * 1024)
                        .spawn(move || forward_events(connection, events, status))
                        .expect("spawning the MQTT thread failed");
                    mqtt_started = true;
                }
                Err(err) => log::warn!("creating the MQTT client failed: {err}"),
            }
        }

        thread::sleep(Duration::from_secs(5));
    }
}

fn forward_events(
    mut connection: EspMqttConnection,
    events: Sender<NetEvent>,
    status: Arc<Mutex<NetStatus>>,
) {
    while let Ok(event) = connection.next() {
        let forward = match event.payload() {
            EventPayload::Connected(_) => {
                log::info!("MQTT connected");
                status.lock().unwrap().mqtt = true;
                Some(NetEvent::MqttConnected)
            }
            EventPayload::Disconnected => {
                log::warn!("MQTT disconnected");
                status.lock().unwrap().mqtt = false;
                Some(NetEvent::MqttDisconnected)
            }
            EventPayload::Received { topic: Some(topic), data, .. } => Some(NetEvent::Message {
                topic: topic.to_string(),
                payload: String::from_utf8_lossy(data).trim().to_string(),
            }),
            _ => None,
        };
        if let Some(event) = forward {
            if events.send(event).is_err() {
                break;
            }
        }
    }
    log::warn!("MQTT event loop ended");
}
