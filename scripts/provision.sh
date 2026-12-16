#!/bin/sh
# Stores the settings from secrets.env in the device's NVS over the USB
# console, then reboots the device. Values are never printed.
#
# Usage: scripts/provision.sh [port] [file]
set -eu
port=${1:-/dev/ttyACM0}
file=${2:-secrets.env}

[ -r "$file" ] || { echo "cannot read $file" >&2; exit 1; }
stty -F "$port" raw -echo 115200

send() {
    printf '%s\r' "$1" > "$port"
    sleep 0.3
}

# Clear a partly typed line.
send ""
while IFS='=' read -r name value; do
    case "$name" in
        FAN_WIFI_SSID) key=wifi_ssid ;;
        FAN_WIFI_PASS) key=wifi_pass ;;
        FAN_MQTT_URL) key=mqtt_url ;;
        FAN_MQTT_USER) key=mqtt_user ;;
        FAN_MQTT_PASS) key=mqtt_pass ;;
        FAN_DEVICE_ID) key=device_id ;;
        FAN_TACH) key=tach ;;
        *) continue ;;
    esac
    value=$(printf '%s' "$value" | sed 's/^"//; s/"$//')
    send "config set $key $value"
    if [ -n "$value" ]; then echo "stored $key"; else echo "cleared $key"; fi
done < "$file"
send reboot
echo "rebooting the device"
