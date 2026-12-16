# fan-control

Firmware for an ESP32-S3 Super Mini (HW-747) that drives 4-pin PWM fans. Home Assistant controls the fans over MQTT, and a USB console accepts the same commands for testing. It is written in Rust with `std` on ESP-IDF (`esp-idf-svc`) and updates itself from GitHub releases.

## Wiring

| ESP32-S3 | Fan (4-pin)          |
|----------|----------------------|
| GPIO9    | PWM (pin 4, blue)    |
| GPIO10   | Tach (pin 3, green)  |
| GND      | GND (pin 1, black)   |

The fans get 12 V on pin 2 (yellow) from their own supply. Connect that supply's ground to the ESP32's GND. Never connect 12 V to a GPIO.

Several fans can share the PWM line. Their tach lines must not be joined: they are open collector, and joined lines give an unusable signal. Connect one fan's tach as a sample, or none (see `tach` below).

Each fan pulls its PWM input up internally, to 3.3 V or 5 V. An unpowered or resetting ESP32 leaves the line floating, and the fans then run at full speed. A pull-down resistor from GPIO9 to GND keeps them off instead. Size it so the line stays below 0.8 V against the fans' pull-ups, for example 1 kΩ for one fan with a 10 kΩ pull-up to 5 V, or 330 Ω for five.

## Fan curve

Home Assistant and the console set a level from 0 to 100 %. The firmware maps it to the PWM duty in `src/fan.rs`:

| Level | PWM | Measured rpm |
|-------|-----|--------------|
| 0 %   | 0 % | 0 (fan stops) |
| 1 %   | 3 % | about 490    |
| 100 % | 30 % | about 1130  |

Levels in between are linear. A running fan holds 3 %, but only starts from standstill above 5 %. `MAX_DUTY_PERCENT` caps the fans at 30 %, which gives about 143 m³/h with five 77 m³/h fans, for a need of 120 m³/h. The firmware stores the level in NVS and restores it after a reboot.

### Start phase

When the fan stands still (after "off" or a reboot), the firmware runs a start phase before it applies the level:

1. 6 % for 5 s. This starts the fan reliably.
2. 3 % for 3 s. This pulls the speed down after the fan's own start peak of about 1100 rpm.
3. The level's duty.

Targets at 25 % duty or more skip step 2, because their speed is close to the start peak. A level change during the start phase only changes the target, the phase runs to its end. With a target of 10 % duty, the speed stays within 10 % of its final value from 8.9 s on. A direct start takes 11.5 s and peaks higher, up to 1350 rpm for 20 % duty.

The fan's start routine ignores the duty for the first 5 s, as long as it stays at 3 % or more, and always spins up to about 1100 rpm. Lowering the duty earlier does not reduce the peak and makes settling slower. Below 3 % during that time, the fan brakes to a stop.

### Measurements on the tested fan

- From 2 % to 100 % duty, rpm ≈ 330 + 27 × duty%. At 25 kHz the ESP32 sets the duty in 0.1 % steps. The fan resolves roughly 0.5 to 1 %, so one level step (0.27 % duty) does not always change the speed.
- A higher PWM frequency does not give finer control. The fan IC measures the duty with its own clock per period, so shorter periods give it fewer counts.
- The fan regulates its speed internally. Blocking the intake did not change the rpm, and steps undershoot and overshoot before settling.
- The final speed depends on the direction: 20 % duty gives about 900 to 1040 rpm when coming from a standstill and about 880 rpm when coming from above.
- Once running, the fan holds 3 % duty, also after a jump down from 30 %. A jump to 2 % stops it, while a slow descent in 1 % steps kept it turning at 2 %.

## Setup

System packages (Ubuntu):

```sh
sudo apt install git wget flex bison gperf python3 python3-pip python3-venv cmake ninja-build ccache libffi-dev libssl-dev dfu-util libusb-1.0-0 libudev-dev pkg-config
sudo usermod -aG dialout $USER   # log out and in again afterwards
```

Rust toolchain for the Xtensa cores. Run `cargo install` outside this directory, because `rust-toolchain.toml` selects the `esp` toolchain here:

```sh
cargo install espup ldproxy espflash --locked
espup install --targets esp32s3
. ~/export-esp.sh   # once per shell, or add it to ~/.zshrc
```

The first build downloads ESP-IDF v5.5.7 into `.embuild/` and takes several minutes. v5.1 to v5.3 do not work on Ubuntu 26.04, because their clang needs `libxml2.so.2`.

## Configuration

The settings live in the device's NVS, not in the firmware, so every board runs the same release image and the image contains no credentials. Set them over the USB console with `config set <key> <value>` and apply them with `reboot`. `config` lists them with passwords masked.

| Key | Meaning |
|-----|---------|
| `wifi_ssid`, `wifi_pass` | 2.4 GHz Wi-Fi. Empty SSID disables Wi-Fi, MQTT and updates. |
| `mqtt_url` | `mqtt://host:1883` or `mqtts://host:8883`. Use an IP, the ESP32 resolves `.local` names unreliably. |
| `mqtt_user`, `mqtt_pass` | Broker login. |
| `device_id` | MQTT topic name, HA device name and entity ids, like a Zigbee2MQTT friendly name. Empty means `fan_<MAC>`. Changing it later creates a new device in HA. |
| `tach` | `false` when no tach wire is connected. The rpm sensor then disappears from HA. |

`scripts/provision.sh` copies the values from a local `secrets.env` (see `secrets.env.example`, the file is in `.gitignore`) to the device and reboots it. It never prints the values:

```sh
cp secrets.env.example secrets.env   # then fill it in
scripts/provision.sh /dev/ttyACM0 secrets.env
```

Create the MQTT user on a Mosquitto container like this (leave out `-c` if the password file already exists, it would overwrite all other users):

```sh
docker exec -it <container> mosquitto_passwd /mosquitto/config/passwd fan_luca
docker restart <container>
```

## Build and flash

Connect the board by USB-C. It shows up as `/dev/ttyACM0` (the chip's built-in USB-Serial-JTAG).

```sh
cargo build --release
cargo run --release
```

`cargo run` calls `espflash flash --monitor` with `partitions.csv` and the bootloader from the ESP-IDF build, which has rollback enabled. The first `cargo build --release` creates that bootloader. If espflash cannot connect, hold BOOT, press and release RESET, then release BOOT.

A board that still has the old single-app layout needs its `otadata` partition erased once:

```sh
espflash flash --partition-table partitions.csv \
  --bootloader target/xtensa-esp32s3-espidf/release/bootloader.bin \
  --erase-parts otadata target/xtensa-esp32s3-espidf/release/fan-control
```

## Updates over the air

The flash holds two app slots (`partitions.csv`). The device downloads a new release into the inactive slot while the fans keep running, then reboots into it. A new image confirms itself once it reaches MQTT. If it crashes or does not reach MQTT within 10 minutes, the bootloader returns to the previous image.

Releases come from GitHub Actions (`.github/workflows/firmware.yml`). To publish one:

1. Raise `version` in `Cargo.toml` and commit.
2. Tag the commit with the same version and push the tag:
   ```sh
   git tag v0.3.0
   git push origin v0.3.0
   ```
3. The workflow builds the firmware and attaches `fan-control.bin` (the OTA image), `bootloader.bin` and `partitions.csv` to the release. It fails if the tag does not match `Cargo.toml`.

The device asks the GitHub API for the latest release at MQTT connect and every 6 hours. Home Assistant shows the result as `update.<device_id>_firmware` under Settings, Updates, and its Install button starts the download. An automation with the `update.install` action installs updates automatically. On the console, `ota` shows the state, `ota check` and `ota install` do the same as HA.

## Home Assistant

The firmware announces itself through MQTT discovery under the `homeassistant` prefix. With `device_id` set to `fan_luca` HA shows:

- `fan.fan_luca`: on/off and a speed slider (open the entity, or add the "Fan speed" feature to a tile card).
- `sensor.fan_luca_rpm`: measured speed, updated every 10 s. Missing with `tach` set to `false`.
- `update.fan_luca_firmware`: installed and latest firmware version, with an Install button.
- `button.fan_luca_update_check`: asks GitHub for a new release right away.

Topics, with `<id>` from `device_id`:

| Topic | Content |
|-------|---------|
| `fancontrol/<id>/availability` | `online` / `offline` (last will) |
| `fancontrol/<id>/state` | `ON` / `OFF` |
| `fancontrol/<id>/set` | command `ON` / `OFF` |
| `fancontrol/<id>/percentage` | level 1-100 |
| `fancontrol/<id>/percentage/set` | command 0-100 |
| `fancontrol/<id>/rpm` | rpm |
| `fancontrol/<id>/update` | JSON with installed and latest version and progress |
| `fancontrol/<id>/update/install` | command `install` |
| `fancontrol/<id>/update/check` | command `check` |

## Console

Open `/dev/ttyACM0` with `espflash monitor`, `picocom` or `screen`. Lines end with Enter, and every command answers with one line.

```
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
help           show this text
```

`duty`, `pwm`, `freq`, `step` and `seq` are for measurements. A level command (`speed`, `on`, `off`, `max`) or a command from HA returns to the curve.

## Board notes

The blinking LED next to the USB-C port is the battery charger's status light. It flashes when no battery is connected. The charger IC drives it, so the firmware cannot switch it off.
