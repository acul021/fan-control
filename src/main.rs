//! Controls 4-pin PWM fans from Home Assistant (MQTT) and a USB console.
//!
//! Wiring (ESP32-S3-DevKitC-1, adjust the pins in `main` for other boards):
//! - GPIO9  -> fan PWM input (25 kHz)
//! - GPIO10 <- fan tachometer output (open collector, internal pull-up enabled)
//! - GND    -- fan GND (shared with the 12 V supply of the fan)
//!
//! The console runs on the chip's built-in USB-Serial-JTAG port (GPIO19/20,
//! the USB port labeled "USB" on the DevKit, `/dev/ttyACM0` on Linux).
//! Type `help` in a serial terminal.

mod config;
mod fan;
mod net;
mod ota;

use std::sync::mpsc;
use std::time::{Duration, Instant};

use esp_idf_svc::eventloop::EspSystemEventLoop;
use esp_idf_svc::hal::delay::TickType;
use esp_idf_svc::hal::gpio::AnyIOPin;
use esp_idf_svc::hal::ledc::config::{Resolution, TimerConfig};
use esp_idf_svc::hal::ledc::{LedcDriver, LedcTimerDriver};
use esp_idf_svc::hal::pcnt::config::{
    ChannelConfig, ChannelEdgeAction, GlitchFilterConfig, UnitConfig,
};
use esp_idf_svc::hal::pcnt::PcntUnitDriver;
use esp_idf_svc::hal::peripherals::Peripherals;
use esp_idf_svc::hal::units::Hertz;
use esp_idf_svc::hal::usb_serial::{config::Config as UsbSerialConfig, UsbSerialDriver};
use esp_idf_svc::nvs::{EspDefaultNvsPartition, EspNvs, NvsDefault};
use esp_idf_svc::sys::{
    esp, gpio_pull_mode_t_GPIO_PULLUP_ONLY, gpio_set_pull_mode, ledc_mode_t_LEDC_LOW_SPEED_MODE,
    ledc_set_freq, ledc_timer_t_LEDC_TIMER_0, EspError,
};

use fan::Fan;
use net::{Mqtt, NetCommand, NetEvent};

/// GPIO number of `pins.gpio10`, needed for the raw pull-up call.
const TACH_GPIO: i32 = 10;
/// Intel's 4-wire fan specification asks for 25 kHz.
const PWM_FREQUENCY: Hertz = Hertz(25_000);
/// Most PC fans emit two tachometer pulses per revolution.
const TACH_PULSES_PER_REVOLUTION: u32 = 2;
/// The pulse counter is read this often.
const TACH_SAMPLE_INTERVAL: Duration = Duration::from_millis(100);
/// Number of samples in the slow (1 s) and fast (500 ms) rpm windows.
const SLOW_WINDOW: usize = 10;
const FAST_WINDOW: usize = 5;
/// Length of the trace that `step` prints.
const STEP_TRACE: Duration = Duration::from_secs(20);
/// How often the rpm goes to Home Assistant.
const RPM_PUBLISH_INTERVAL: Duration = Duration::from_secs(10);

fn main() -> Result<(), EspError> {
    // Applies necessary patches to the runtime. See https://github.com/esp-rs/esp-idf-template/issues/71
    esp_idf_svc::sys::link_patches();
    esp_idf_svc::log::EspLogger::initialize_default();

    let peripherals = Peripherals::take()?;
    let pins = peripherals.pins;
    let sysloop = EspSystemEventLoop::take()?;
    let nvs_partition = EspDefaultNvsPartition::take()?;
    let boot = Instant::now();
    ota::init();
    let cfg_nvs = EspNvs::new(nvs_partition.clone(), "cfg", true)
        .inspect_err(|err| log::warn!("opening the config in NVS failed: {err}"))
        .ok();
    config::load(cfg_nvs.as_ref());

    // PWM output: 25 kHz with 10 bit resolution (80 MHz / 25 kHz allows up to 11 bits).
    let timer = LedcTimerDriver::new(
        peripherals.ledc.timer0,
        &TimerConfig::default()
            .frequency(PWM_FREQUENCY)
            .resolution(Resolution::Bits10),
    )?;
    let pwm = LedcDriver::new(peripherals.ledc.channel0, &timer, pins.gpio9)?;
    let nvs = EspNvs::new(nvs_partition.clone(), "fan", true)
        .inspect_err(|err| log::warn!("opening NVS failed, the level will not persist: {err}"))
        .ok();
    let mut fan = Fan::new(pwm, nvs)?;

    // Tachometer input: count falling edges with the pulse counter.
    let mut tach = PcntUnitDriver::new(&UnitConfig {
        high_limit: i16::MAX as i32,
        ..Default::default()
    })?;
    tach.set_glitch_filter(Some(&GlitchFilterConfig {
        max_glitch: Duration::from_nanos(1000),
        ..Default::default()
    }))?;
    tach.add_channel(Some(pins.gpio10), None::<AnyIOPin>, &ChannelConfig::default())?
        .set_edge_action(ChannelEdgeAction::Hold, ChannelEdgeAction::Increase)?;
    // The tach line is open collector. The pulse counter only routes the signal,
    // so enable the internal pull-up on the pin directly.
    esp!(unsafe { gpio_set_pull_mode(TACH_GPIO, gpio_pull_mode_t_GPIO_PULLUP_ONLY) })?;
    tach.enable()?;
    tach.clear_count()?;
    tach.start()?;

    let usb_serial = UsbSerialDriver::new(
        peripherals.usb_serial,
        pins.gpio19,
        pins.gpio20,
        &UsbSerialConfig::default(),
    )?;
    let mut console = Console::new(usb_serial);
    console.println(&format!("fan-control {} ready, type `help` for commands", ota::VERSION));

    let (events_tx, events) = mpsc::channel();
    let mqtt = net::start(peripherals.modem, sysloop, nvs_partition, events_tx);
    if mqtt.is_none() {
        // Without network there is nothing to test a new image against.
        ota::confirm_if_pending();
    }

    let mut tacho = Tacho::default();
    let mut step: Option<Step> = None;
    let mut last_rpm_publish = Instant::now();
    let mut line = String::new();
    let mut buf = [0u8; 64];

    loop {
        let read = console.read(&mut buf)?;
        for &byte in &buf[..read] {
            match byte {
                b'\r' | b'\n' => {
                    console.println("");
                    if !line.trim().is_empty() {
                        let reply = match parse_step(line.trim()) {
                            Some(Ok(new_step)) => {
                                let start = new_step.boost.map_or(new_step.target, |(duty, _)| duty);
                                match fan.set_raw_duty(start as f32) {
                                    Ok(()) => {
                                        step = Some(new_step);
                                        "t_ms duty rpm".to_string()
                                    }
                                    Err(err) => format!("error: {err}"),
                                }
                            }
                            Some(Err(err)) => err,
                            None => handle_command(
                                line.trim(),
                                &mut fan,
                                tacho.rpm(),
                                mqtt.as_ref(),
                                cfg_nvs.as_ref(),
                            ),
                        };
                        console.println(&reply);
                    }
                    line.clear();
                }
                // Backspace and DEL, as sent by most terminals.
                0x08 | 0x7f => {
                    if line.pop().is_some() {
                        console.print("\x08 \x08");
                    }
                }
                b if b.is_ascii_graphic() || b == b' ' => {
                    // Long enough for `config set` with a URL or password.
                    if line.len() < 200 {
                        line.push(b as char);
                        console.print(&(b as char).to_string());
                    }
                }
                _ => {}
            }
        }

        fan.tick()?;
        ota::roll_back_if_unconfirmed(boot.elapsed());

        while let Ok(event) = events.try_recv() {
            if let Some(mqtt) = &mqtt {
                handle_net_event(event, &mut fan, tacho.rpm(), mqtt);
            }
        }

        if tacho.last_sample.elapsed() >= TACH_SAMPLE_INTERVAL {
            let pulses = tach.get_count()?.max(0) as u32;
            tach.clear_count()?;
            tacho.add(pulses);

            if let Some(active) = &mut step {
                let t = active.started.elapsed();
                let rpm = tacho.fast_rpm();
                while active.schedule.first().is_some_and(|(at, _)| t.as_millis() as u32 >= *at) {
                    let (_, duty) = active.schedule.remove(0);
                    fan.set_raw_duty(duty as f32)?;
                }
                if let Some((_, switch_rpm)) = active.boost {
                    if rpm >= switch_rpm {
                        active.boost = None;
                        fan.set_raw_duty(active.target as f32)?;
                    }
                }
                console.println(&format!("{} {:.0} {rpm}", t.as_millis(), fan.duty_percent()));
                if t >= STEP_TRACE {
                    step = None;
                    console.println("step done");
                }
            }
        }

        if let Some(mqtt) = &mqtt {
            if last_rpm_publish.elapsed() >= RPM_PUBLISH_INTERVAL {
                last_rpm_publish = Instant::now();
                mqtt.publish_rpm(tacho.rpm());
            }
        }
    }
}

/// Pulse counts of the last samples, newest last.
struct Tacho {
    samples: [u32; SLOW_WINDOW],
    next: usize,
    last_sample: Instant,
}

impl Default for Tacho {
    fn default() -> Self {
        Self { samples: [0; SLOW_WINDOW], next: 0, last_sample: Instant::now() }
    }
}

impl Tacho {
    fn add(&mut self, pulses: u32) {
        self.samples[self.next] = pulses;
        self.next = (self.next + 1) % SLOW_WINDOW;
        self.last_sample = Instant::now();
    }

    /// Rpm over the last `count` samples.
    fn rpm_over(&self, count: usize) -> u32 {
        let pulses: u32 = (1..=count)
            .map(|back| self.samples[(self.next + SLOW_WINDOW - back) % SLOW_WINDOW])
            .sum();
        let window_ms = count as u64 * TACH_SAMPLE_INTERVAL.as_millis() as u64;
        (pulses as u64 * 60_000 / TACH_PULSES_PER_REVOLUTION as u64 / window_ms) as u32
    }

    /// Rpm over the last second.
    fn rpm(&self) -> u32 {
        self.rpm_over(SLOW_WINDOW)
    }

    /// Rpm over the last 500 ms. Reacts faster, but one pulse is 60 rpm.
    fn fast_rpm(&self) -> u32 {
        self.rpm_over(FAST_WINDOW)
    }
}

/// A step response measurement started with the `step` command.
struct Step {
    target: u8,
    /// Boost duty and the rpm at which to switch to the target.
    boost: Option<(u8, u32)>,
    /// Timed switches: (ms after start, duty), sorted by time.
    schedule: Vec<(u32, u8)>,
    started: Instant,
}

/// Returns `None` if the line is not a `step` command.
fn parse_step(line: &str) -> Option<Result<Step, String>> {
    let mut parts = line.split_whitespace();
    let command = parts.next()?;
    if command != "step" && command != "seq" {
        return None;
    }
    let args: Vec<&str> = parts.collect();
    let percent = |value: &str| match value.parse::<u8>() {
        Ok(v) if v <= 100 => Ok(v),
        _ => Err(format!("error: `{value}` is not a number from 0 to 100")),
    };
    if command == "seq" {
        // seq <duty> [<at ms> <duty>]...
        let parsed = (|| {
            if args.len() % 2 == 0 {
                return Err("usage: seq <duty> [<at ms> <duty>]...".to_string());
            }
            let first = percent(args[0])?;
            let mut schedule = Vec::new();
            for pair in args[1..].chunks(2) {
                let at = pair[0]
                    .parse::<u32>()
                    .map_err(|_| format!("error: `{}` is not a time in ms", pair[0]))?;
                schedule.push((at, percent(pair[1])?));
            }
            schedule.sort_by_key(|(at, _)| *at);
            Ok(Step { target: first, boost: None, schedule, started: Instant::now() })
        })();
        return Some(parsed);
    }
    let parsed = match args.as_slice() {
        [target] => percent(target).map(|target| (target, None)),
        [target, boost, switch_rpm] => (|| {
            let switch_rpm = switch_rpm
                .parse::<u32>()
                .map_err(|_| format!("error: `{switch_rpm}` is not an rpm value"))?;
            Ok((percent(target)?, Some((percent(boost)?, switch_rpm))))
        })(),
        _ => Err("usage: step <target duty> [<boost duty> <switch rpm>]".to_string()),
    };
    Some(parsed.map(|(target, boost)| Step {
        target,
        boost,
        schedule: Vec::new(),
        started: Instant::now(),
    }))
}

fn handle_net_event(event: NetEvent, fan: &mut Fan, rpm: u32, mqtt: &Mqtt) {
    match event {
        NetEvent::MqttConnected => {
            // Wi-Fi, TLS-free MQTT and the main loop work: keep this image.
            ota::confirm_if_pending();
            mqtt.on_connected();
            publish_state(fan, rpm, mqtt);
        }
        NetEvent::MqttDisconnected => {}
        NetEvent::Message { topic, payload } => {
            let topics = &mqtt.topics;
            let result = if topic == topics.command {
                match payload.as_str() {
                    "ON" => fan.turn_on(),
                    "OFF" => fan.turn_off(),
                    _ => {
                        log::warn!("unknown command `{payload}` on {topic}");
                        Ok(())
                    }
                }
            } else if topic == topics.percentage_command {
                match payload.parse::<f32>() {
                    Ok(value) if (0.0..=100.0).contains(&value) => {
                        fan.set_level(value.round() as u8)
                    }
                    _ => {
                        log::warn!("invalid percentage `{payload}` on {topic}");
                        Ok(())
                    }
                }
            } else if topic == topics.update_command {
                if payload == "install" {
                    mqtt.send(NetCommand::InstallUpdate);
                }
                return;
            } else if topic == topics.update_check {
                mqtt.send(NetCommand::CheckUpdate);
                return;
            } else if topic == "homeassistant/status" && payload == "online" {
                // Home Assistant restarted and forgot the discovery config.
                mqtt.announce();
                Ok(())
            } else {
                return;
            };

            if let Err(err) = result {
                log::error!("setting the fan failed: {err}");
            }
            publish_state(fan, rpm, mqtt);
        }
    }
}

fn publish_state(fan: &Fan, rpm: u32, mqtt: &Mqtt) {
    let topics = &mqtt.topics;
    mqtt.publish(&topics.state, if fan.is_on() { "ON" } else { "OFF" }, true);
    // HA keeps the last speed when the fan is off, so only send nonzero levels.
    if fan.is_on() {
        mqtt.publish(&topics.percentage, &fan.level().to_string(), true);
    }
    mqtt.publish_rpm(rpm);
}

fn handle_command(
    line: &str,
    fan: &mut Fan,
    rpm: u32,
    mqtt: Option<&Mqtt>,
    cfg_nvs: Option<&EspNvs<NvsDefault>>,
) -> String {
    let mut parts = line.split_whitespace();
    let command = parts.next().unwrap_or("").to_ascii_lowercase();
    let argument = parts.next();

    if command == "config" {
        return config_command(line, cfg_nvs);
    }
    if command == "ota" {
        return ota_command(argument, mqtt);
    }

    let parse_percent = |value: &str| match value.trim_end_matches('%').parse::<u8>() {
        Ok(percent) if percent <= 100 => Ok(percent),
        _ => Err(format!("error: `{value}` is not a number from 0 to 100")),
    };

    let result = match (command.as_str(), argument) {
        ("help" | "?", _) => return HELP.to_string(),
        ("speed" | "s", Some(value)) => match parse_percent(value) {
            Ok(percent) => fan.set_level(percent),
            Err(err) => return err,
        },
        ("duty", Some(value)) => match parse_percent(value) {
            Ok(percent) => fan.set_raw_duty(percent as f32),
            Err(err) => return err,
        },
        ("speed" | "s", None) | ("status", None) => return status(fan, rpm),
        ("off", None) => fan.turn_off(),
        ("on", None) => fan.turn_on(),
        ("max", None) => fan.set_level(100),
        ("rpm", None) => return format!("rpm {}", rpm_text(rpm)),
        ("pwm", Some(value)) => match value.parse::<u32>() {
            Ok(counts) if counts <= fan.max_counts() => fan.set_raw_counts(counts),
            _ => return format!("error: `{value}` is not a number from 0 to {}", fan.max_counts()),
        },
        ("freq", Some(value)) => match value.parse::<u32>() {
            // 10 bit resolution at 80 MHz allows up to 78 kHz.
            Ok(hz) if (100..=78_000).contains(&hz) => {
                // Diagnostic only: lasts until the next reboot.
                match esp!(unsafe { ledc_set_freq(ledc_mode_t_LEDC_LOW_SPEED_MODE, ledc_timer_t_LEDC_TIMER_0, hz) }) {
                    Ok(()) => return format!("ok freq {hz} Hz"),
                    Err(err) => return format!("error: {err}"),
                }
            }
            _ => return format!("error: `{value}` is not a frequency from 100 to 78000 Hz"),
        },
        ("net", None) => return net_status(mqtt),
        ("reboot", None) => unsafe { esp_idf_svc::sys::esp_restart() },
        _ => return format!("error: unknown command `{line}`, type `help`"),
    };

    if let Err(err) = result {
        return format!("error: {err}");
    }
    if let Some(mqtt) = mqtt {
        publish_state(fan, rpm, mqtt);
    }
    format!("ok {}", status(fan, rpm))
}

/// The rpm, or `- (tach disabled)` when FAN_TACH=false.
fn rpm_text(rpm: u32) -> String {
    if config::get().tach {
        rpm.to_string()
    } else {
        "- (tach disabled)".to_string()
    }
}

fn status(fan: &Fan, rpm: u32) -> String {
    let duty = fan.duty_percent();
    let rpm = rpm_text(rpm);
    match fan.raw_duty() {
        Some(_) => format!("level raw duty {duty:.2}% pwm {} rpm {rpm}", fan.counts()),
        None => format!(
            "level {}% duty {duty:.1}%{} rpm {rpm}",
            fan.level(),
            if fan.is_starting() { " (start phase)" } else { "" }
        ),
    }
}

/// `config`, `config set <key> <value>`. The value is the rest of the line
/// and may contain spaces. An empty value clears the key.
fn config_command(line: &str, cfg_nvs: Option<&EspNvs<NvsDefault>>) -> String {
    let Some(nvs) = cfg_nvs else {
        return "error: NVS is not available".to_string();
    };
    let rest = line["config".len()..].trim_start();
    if rest.is_empty() {
        return config::show(nvs);
    }
    let Some(args) = rest.strip_prefix("set ") else {
        return "usage: config | config set <key> [<value>]".to_string();
    };
    let args = args.trim_start();
    let (key, value) = args.split_once(' ').unwrap_or((args, ""));
    match config::set(nvs, key, value) {
        Ok(()) if value.is_empty() => format!("ok {key} cleared, `reboot` applies it"),
        Ok(()) => format!("ok {key} stored, `reboot` applies it"),
        Err(err) => err,
    }
}

/// `ota`, `ota check`, `ota install`.
fn ota_command(argument: Option<&str>, mqtt: Option<&Mqtt>) -> String {
    let Some(mqtt) = mqtt else {
        return "error: updates need the network, configure wifi_ssid first".to_string();
    };
    match argument {
        None => {
            let state = mqtt.update.lock().unwrap().clone();
            let latest = state.latest.as_ref().map_or("unknown".to_string(), |r| r.version.clone());
            let mut out = format!(
                "running {} in {}, latest {latest}, repo {}",
                ota::VERSION,
                ota::running_slot(),
                ota::REPO
            );
            if state.in_progress {
                out.push_str(&format!(", installing {}%", state.percentage.unwrap_or(0)));
            }
            if let Some(err) = state.error {
                out.push_str(&format!(", last error: {err}"));
            }
            out
        }
        Some("check") => {
            mqtt.send(NetCommand::CheckUpdate);
            "ok checking, see `ota` in a few seconds".to_string()
        }
        Some("install") => {
            mqtt.send(NetCommand::InstallUpdate);
            "ok installing the latest release if it is newer, the device reboots afterwards"
                .to_string()
        }
        Some(other) => format!("error: unknown `ota {other}`, use `ota`, `ota check` or `ota install`"),
    }
}

fn net_status(mqtt: Option<&Mqtt>) -> String {
    let Some(mqtt) = mqtt else {
        return "network disabled, no wifi_ssid configured (see `config`)".to_string();
    };
    let status = mqtt.status.lock().unwrap().clone();
    let ip = status.ip.map(|ip| ip.to_string()).unwrap_or_else(|| "-".to_string());
    format!(
        "wifi {} ({}) ip {ip} mqtt {} ({}) id {}",
        if status.wifi { "up" } else { "down" },
        config::get().wifi_ssid,
        if status.mqtt { "up" } else { "down" },
        config::get().mqtt_url,
        mqtt.topics.id,
    )
}

const HELP: &str = "\
commands:
  speed <0-100>  set the level like Home Assistant does (short: s)
                 0 = off, 1-100 = PWM 3-30 %, with a start phase
                 at 6 % when the fan stands still
  on / off       restore the last level / turn off
  max            same as `speed 100`
  duty <0-100>   set the raw PWM duty, bypassing the curve (not stored)
  step <duty> [<boost duty> <switch rpm>]
                 set a raw duty (optionally boost first until the rpm is
                 reached) and print `t_ms duty rpm` every 100 ms for 20 s
  seq <duty> [<at ms> <duty>]...
                 like step, but switch the duty at fixed times after start
  pwm <counts>   set the raw PWM register value (10 bit), not stored
  freq <hz>      change the PWM frequency until reboot (default 25000)
  status         show level, duty and rpm (also: speed)
  rpm            show the measured fan speed
  net            show Wi-Fi and MQTT state
  config         show the settings (passwords masked)
  config set <key> [<value>]
                 store a setting, an empty value clears it
                 keys: wifi_ssid wifi_pass mqtt_url mqtt_user mqtt_pass
                 device_id tach (false without tach wire)
  reboot         restart, applies the settings
  ota            show firmware version and update state
  ota check      ask GitHub for the latest release
  ota install    install the latest release if it is newer
  help           show this text";

struct Console<'d> {
    usb: UsbSerialDriver<'d>,
}

impl<'d> Console<'d> {
    fn new(usb: UsbSerialDriver<'d>) -> Self {
        Self { usb }
    }

    /// Waits up to 20 ms for input and returns the number of bytes read.
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, EspError> {
        self.usb.read(buf, TickType::new_millis(20).ticks())
    }

    fn print(&mut self, text: &str) {
        // Without a connected host the write times out. That only loses
        // console output, so ignore the error.
        // The driver rejects a write larger than its 256 byte TX buffer
        // as a whole, so send small chunks.
        let mut bytes = text.as_bytes();
        while !bytes.is_empty() {
            let chunk = &bytes[..bytes.len().min(64)];
            match self.usb.write(chunk, TickType::new_millis(50).ticks()) {
                Ok(0) | Err(_) => break,
                Ok(written) => bytes = &bytes[written..],
            }
        }
    }

    fn println(&mut self, text: &str) {
        self.print(text);
        self.print("\r\n");
    }
}
