//! Wi-Fi and MQTT with Home Assistant discovery, plus firmware updates.
//!
//! A background thread connects to Wi-Fi, keeps reconnecting it, creates the
//! MQTT client and runs update checks and installs. Another thread reads MQTT
//! events and forwards them to the main loop as `NetEvent`s. The main loop
//! owns the fan and publishes its state through `Mqtt`.

use std::net::Ipv4Addr;
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use esp_idf_svc::eventloop::EspSystemEventLoop;
use esp_idf_svc::hal::modem::Modem;
use esp_idf_svc::mqtt::client::{
    EspMqttClient, EspMqttConnection, EventPayload, LwtConfiguration, MqttClientConfiguration,
    QoS,
};
use esp_idf_svc::nvs::EspDefaultNvsPartition;
use esp_idf_svc::sys::EspError;
use esp_idf_svc::wifi::{AuthMethod, BlockingWifi, ClientConfiguration, Configuration, EspWifi};

use crate::config;
use crate::ota::{self, Release};

const HA_STATUS_TOPIC: &str = "homeassistant/status";
/// How often the device asks GitHub for a new release.
const UPDATE_CHECK_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);

pub enum NetEvent {
    MqttConnected,
    MqttDisconnected,
    Message { topic: String, payload: String },
}

/// Requests from the main loop to the network thread.
pub enum NetCommand {
    CheckUpdate,
    InstallUpdate,
}

#[derive(Default, Clone)]
pub struct NetStatus {
    pub wifi: bool,
    pub ip: Option<Ipv4Addr>,
    pub mqtt: bool,
}

#[derive(Default, Clone)]
pub struct UpdateState {
    pub latest: Option<Release>,
    pub in_progress: bool,
    pub percentage: Option<u8>,
    pub error: Option<String>,
}

pub struct Topics {
    pub id: String,
    pub availability: String,
    pub state: String,
    pub command: String,
    pub percentage: String,
    pub percentage_command: String,
    pub rpm: String,
    pub update: String,
    pub update_command: String,
    pub update_check: String,
}

impl Topics {
    fn new() -> Self {
        let id = match config::get().device_id.as_str() {
            "" => default_device_id(),
            id => id.to_string(),
        };
        let base = format!("fancontrol/{id}");
        Self {
            availability: format!("{base}/availability"),
            state: format!("{base}/state"),
            command: format!("{base}/set"),
            percentage: format!("{base}/percentage"),
            percentage_command: format!("{base}/percentage/set"),
            rpm: format!("{base}/rpm"),
            update: format!("{base}/update"),
            update_command: format!("{base}/update/install"),
            update_check: format!("{base}/update/check"),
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

/// Publishing side of MQTT. The main loop and the network thread each hold
/// a clone.
#[derive(Clone)]
pub struct Mqtt {
    client: Arc<Mutex<Option<EspMqttClient<'static>>>>,
    pub topics: Arc<Topics>,
    pub status: Arc<Mutex<NetStatus>>,
    pub update: Arc<Mutex<UpdateState>>,
    commands: Sender<NetCommand>,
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
        if config::get().tach {
            self.publish(&self.topics.rpm, &rpm.to_string(), false);
        }
    }

    /// Publishes installed and latest version for the HA update entity.
    pub fn publish_update(&self) {
        let state = self.update.lock().unwrap().clone();
        let latest = state.latest.as_ref().map_or(ota::VERSION, |r| r.version.as_str());
        let release_url = state.latest.as_ref().map_or_else(
            || format!("https://github.com/{}/releases", ota::REPO),
            |r| r.page.clone(),
        );
        let percentage = state.percentage.map_or("null".to_string(), |p| p.to_string());
        let payload = format!(
            r#"{{"installed_version":"{}","latest_version":"{latest}","title":"fan-control","release_url":"{release_url}","in_progress":{},"update_percentage":{percentage}}}"#,
            ota::VERSION,
            state.in_progress,
        );
        self.publish(&self.topics.update, &payload, true);
    }

    /// Asks the network thread to check for or install an update.
    pub fn send(&self, command: NetCommand) {
        let _ = self.commands.send(command);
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
        self.subscribe(&self.topics.update_command);
        self.subscribe(&self.topics.update_check);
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
        let name = if config::get().device_id.is_empty() {
            format!("Fan Control {}", &id[id.len().saturating_sub(4)..])
        } else {
            id.clone()
        };
        let device = format!(
            r#"{{"identifiers":["{id}"],"name":"{name}","model":"ESP32-S3","manufacturer":"DIY","sw_version":"{}"}}"#,
            ota::VERSION
        );
        let fan = format!(
            r#"{{"name":null,"unique_id":"{id}_fan","default_entity_id":"fan.{id}","availability_topic":"{}","state_topic":"{}","command_topic":"{}","percentage_state_topic":"{}","percentage_command_topic":"{}","speed_range_min":1,"speed_range_max":100,"device":{device}}}"#,
            t.availability, t.state, t.command, t.percentage, t.percentage_command
        );
        let rpm = format!(
            r#"{{"name":"Drehzahl","unique_id":"{id}_rpm","default_entity_id":"sensor.{id}_rpm","availability_topic":"{}","state_topic":"{}","unit_of_measurement":"rpm","state_class":"measurement","icon":"mdi:fan","device":{device}}}"#,
            t.availability, t.rpm
        );
        let update = format!(
            r#"{{"name":"Firmware","unique_id":"{id}_firmware","default_entity_id":"update.{id}_firmware","device_class":"firmware","entity_category":"config","availability_topic":"{}","state_topic":"{}","command_topic":"{}","payload_install":"install","device":{device}}}"#,
            t.availability, t.update, t.update_command
        );
        self.publish(&format!("homeassistant/fan/{id}/config"), &fan, true);
        // An empty retained config removes the sensor from Home Assistant.
        let rpm = if config::get().tach { rpm.as_str() } else { "" };
        self.publish(&format!("homeassistant/sensor/{id}_rpm/config"), rpm, true);
        let check = format!(
            r#"{{"name":"Nach Updates suchen","unique_id":"{id}_update_check","default_entity_id":"button.{id}_update_check","entity_category":"config","icon":"mdi:update","availability_topic":"{}","command_topic":"{}","payload_press":"check","device":{device}}}"#,
            t.availability, t.update_check
        );
        self.publish(&format!("homeassistant/update/{id}/config"), &update, true);
        self.publish(&format!("homeassistant/button/{id}_update_check/config"), &check, true);
        self.publish(&t.availability, "online", true);
        self.publish_update();
    }
}

/// Starts Wi-Fi and MQTT in the background. Returns `None` when no Wi-Fi
/// SSID is configured.
pub fn start(
    modem: Modem<'static>,
    sysloop: EspSystemEventLoop,
    nvs: EspDefaultNvsPartition,
    events: Sender<NetEvent>,
) -> Option<Mqtt> {
    if config::get().wifi_ssid.is_empty() {
        log::warn!("no wifi_ssid configured, running without network. Use `config set`.");
        return None;
    }

    let (commands, command_rx) = mpsc::channel();
    let mqtt = Mqtt {
        client: Arc::new(Mutex::new(None)),
        topics: Arc::new(Topics::new()),
        status: Arc::new(Mutex::new(NetStatus::default())),
        update: Arc::new(Mutex::new(UpdateState::default())),
        commands,
    };
    let thread_mqtt = mqtt.clone();

    thread::Builder::new()
        .name("net".into())
        // TLS for the GitHub download needs a larger stack.
        .stack_size(16 * 1024)
        .spawn(move || {
            if let Err(err) = run(modem, sysloop, nvs, events, thread_mqtt, command_rx) {
                log::error!("network thread stopped: {err}");
            }
        })
        .expect("spawning the network thread failed");

    Some(mqtt)
}

fn run(
    modem: Modem<'static>,
    sysloop: EspSystemEventLoop,
    nvs: EspDefaultNvsPartition,
    events: Sender<NetEvent>,
    mqtt: Mqtt,
    commands: Receiver<NetCommand>,
) -> Result<(), EspError> {
    let cfg = config::get();
    let mut wifi = BlockingWifi::wrap(EspWifi::new(modem, sysloop.clone(), Some(nvs))?, sysloop)?;
    wifi.set_configuration(&Configuration::Client(ClientConfiguration {
        ssid: cfg.wifi_ssid.as_str().try_into().unwrap_or_default(),
        password: cfg.wifi_pass.as_str().try_into().unwrap_or_default(),
        auth_method: if cfg.wifi_pass.is_empty() { AuthMethod::None } else { AuthMethod::WPA2Personal },
        ..Default::default()
    }))?;
    wifi.start()?;

    let mut mqtt_started = false;
    let mut last_wifi_check: Option<Instant> = None;
    let mut last_update_check: Option<Instant> = None;
    loop {
        if last_wifi_check.is_none_or(|at| at.elapsed() >= Duration::from_secs(5)) {
            last_wifi_check = Some(Instant::now());
            if !wifi.is_connected().unwrap_or(false) {
                mqtt.status.lock().unwrap().wifi = false;
                log::info!("connecting to Wi-Fi {}", cfg.wifi_ssid);
                match wifi.connect().and_then(|_| wifi.wait_netif_up()) {
                    Ok(()) => {
                        let ip = wifi.wifi().sta_netif().get_ip_info().ok().map(|info| info.ip);
                        log::info!("Wi-Fi connected, IP {ip:?}");
                        let mut s = mqtt.status.lock().unwrap();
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
            if !mqtt_started && !cfg.mqtt_url.is_empty() {
                mqtt_started = start_mqtt(&mqtt, &events);
            }
        }

        let wifi_up = mqtt.status.lock().unwrap().wifi;
        let due = last_update_check.is_none_or(|at| at.elapsed() >= UPDATE_CHECK_INTERVAL);
        let mut command = commands.try_recv().ok();
        if command.is_none() && due && mqtt.is_connected() {
            command = Some(NetCommand::CheckUpdate);
        }
        match command {
            Some(NetCommand::CheckUpdate) if wifi_up => {
                last_update_check = Some(Instant::now());
                check_update(&mqtt);
            }
            Some(NetCommand::InstallUpdate) if wifi_up => install_update(&mqtt),
            Some(_) => log::warn!("update request ignored, Wi-Fi is down"),
            None => {}
        }

        thread::sleep(Duration::from_millis(500));
    }
}

fn start_mqtt(mqtt: &Mqtt, events: &Sender<NetEvent>) -> bool {
    let cfg = config::get();
    let conf = MqttClientConfiguration {
        client_id: Some(&mqtt.topics.id),
        username: (!cfg.mqtt_user.is_empty()).then_some(cfg.mqtt_user.as_str()),
        password: (!cfg.mqtt_pass.is_empty()).then_some(cfg.mqtt_pass.as_str()),
        lwt: Some(LwtConfiguration {
            topic: &mqtt.topics.availability,
            payload: b"offline",
            qos: QoS::AtLeastOnce,
            retain: true,
        }),
        keep_alive_interval: Some(Duration::from_secs(30)),
        reconnect_timeout: Some(Duration::from_secs(10)),
        ..Default::default()
    };
    match EspMqttClient::new(&cfg.mqtt_url, &conf) {
        Ok((client, connection)) => {
            *mqtt.client.lock().unwrap() = Some(client);
            let events = events.clone();
            let status = mqtt.status.clone();
            thread::Builder::new()
                .name("mqtt".into())
                .stack_size(6 * 1024)
                .spawn(move || forward_events(connection, events, status))
                .expect("spawning the MQTT thread failed");
            true
        }
        Err(err) => {
            log::warn!("creating the MQTT client failed: {err}");
            false
        }
    }
}

fn check_update(mqtt: &Mqtt) {
    match ota::latest_release() {
        Ok(release) => {
            log::info!("OTA: latest release {}, running {}", release.version, ota::VERSION);
            let mut state = mqtt.update.lock().unwrap();
            state.latest = Some(release);
            state.error = None;
        }
        Err(err) => {
            log::warn!("OTA: update check failed: {err}");
            mqtt.update.lock().unwrap().error = Some(err);
        }
    }
    mqtt.publish_update();
}

fn install_update(mqtt: &Mqtt) {
    let release = mqtt.update.lock().unwrap().latest.clone();
    let Some(release) = release.filter(|r| ota::is_newer(&r.version)) else {
        log::warn!("OTA: no newer release known, run a check first");
        return;
    };
    log::info!("OTA: installing {} from {}", release.version, release.url);
    {
        let mut state = mqtt.update.lock().unwrap();
        state.in_progress = true;
        state.percentage = Some(0);
        state.error = None;
    }
    mqtt.publish_update();

    let result = ota::install(&release, |percentage| {
        mqtt.update.lock().unwrap().percentage = Some(percentage);
        mqtt.publish_update();
    });

    match result {
        Ok(()) => {
            log::info!("OTA: rebooting into {}", release.version);
            // Give MQTT a moment to send the last progress message.
            thread::sleep(Duration::from_secs(2));
            unsafe { esp_idf_svc::sys::esp_restart() };
        }
        Err(err) => {
            log::error!("OTA: install failed: {err}");
            let mut state = mqtt.update.lock().unwrap();
            state.in_progress = false;
            state.percentage = None;
            state.error = Some(err);
            drop(state);
            mqtt.publish_update();
        }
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
