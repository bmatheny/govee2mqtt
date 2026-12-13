use crate::ble::{
    Base64HexBytes, GoveeBlePacket, HumidifierAutoMode, NotifyHumidifierManualLevel,
    NotifyHumidifierMode, NotifyHumidifierNightlightParams, NotifyHumidifierWorkMode,
    NotifyNightlightOnOff, NotifyNightlightScene, NotifyPurifierMode, NotifyWaterBucket,
    NotifyWaterTank,
};
use crate::hass_mqtt::work_mode::ParsedWorkMode;
use crate::lan_api::{DeviceColor, DeviceStatus};
use crate::platform_api::from_json;
use crate::service::device::Device;
use crate::service::state::StateHandle;
use crate::undoc_api::{ms_timestamp, DeviceEntry, LoginAccountResponse, ParsedOneClick};
use crate::UndocApiArguments;
use anyhow::Context;
use async_channel::Receiver;
use chrono::Utc;
use mosquitto_rs::{Event, QoS};
use serde::Deserialize;
use std::time::Duration;
use tokio::time::timeout;

#[derive(Clone)]
pub struct IotClient {
    client: mosquitto_rs::Client,
}

impl IotClient {
    pub fn is_device_compatible(&self, device: &DeviceEntry) -> bool {
        device.device_ext.device_settings.topic.is_some()
    }

    pub async fn request_status_update(&self, device: &DeviceEntry) -> anyhow::Result<()> {
        let device_topic = device.device_topic()?;

        self.client
            .publish(
                device_topic,
                serde_json::to_string(&serde_json::json!({
                    "msg": {
                        "cmd": "status",
                        "cmdVersion": 2,
                        "transaction": format!("v_{}000", ms_timestamp()),
                        "type": 0,
                    }
                }))?,
                QoS::AtMostOnce,
                false,
            )
            .await?;

        Ok(())
    }

    pub async fn set_power_state(&self, device: &DeviceEntry, on: bool) -> anyhow::Result<()> {
        log::trace!("set_power_state for {} to {on}", device.device);
        let device_topic = device.device_topic()?;

        fn pwr(is_on: bool, on: u8, off: u8) -> u8 {
            if is_on {
                on
            } else {
                off
            }
        }

        let power_state = match device.sku.as_str() {
            "H5080" | "H5083" => pwr(on, 17, 16),
            _ => pwr(on, 1, 0),
        };

        self.client
            .publish(
                device_topic,
                serde_json::to_string(&serde_json::json!({
                    "msg": {
                        "cmd": "turn",
                        "data": {
                            "val": power_state,
                        },
                        "cmdVersion": 0,
                        "transaction": format!("v_{}000", ms_timestamp()),
                        "type": 1,
                    }
                }))?,
                QoS::AtMostOnce,
                false,
            )
            .await
            .context("IotClient::set_power_state")?;
        Ok(())
    }

    pub async fn set_brightness(&self, device: &DeviceEntry, percent: u8) -> anyhow::Result<()> {
        log::trace!("set_brightness for {} to {percent}", device.device);
        let device_topic = device.device_topic()?;
        self.client
            .publish(
                device_topic,
                serde_json::to_string(&serde_json::json!({
                    "msg": {
                        "cmd": "brightness",
                        "data": {
                            "val": percent,
                        },
                        "cmdVersion": 0,
                        "transaction": format!("v_{}000", ms_timestamp()),
                        "type": 1,
                    }
                }))?,
                QoS::AtMostOnce,
                false,
            )
            .await
            .context("IotClient::set_brightness")?;
        Ok(())
    }

    pub async fn set_color_temperature(
        &self,
        device: &DeviceEntry,
        kelvin: u32,
    ) -> anyhow::Result<()> {
        log::trace!("set_color_temperature for {} to {kelvin}", device.device);
        let device_topic = device.device_topic()?;

        self.client
            .publish(
                device_topic,
                serde_json::to_string(&serde_json::json!({
                    "msg": {
                        "cmd": "colorwc",
                        "data": {
                            "color": {
                                "r": 0,
                                "g": 0,
                                "b": 0,
                            },
                            "colorTemInKelvin": kelvin,
                        },
                        "cmdVersion": 0,
                        "transaction": format!("v_{}000", ms_timestamp()),
                        "type": 1,
                    }
                }))?,
                QoS::AtMostOnce,
                false,
            )
            .await
            .context("IotClient::set_color_temperature")?;
        Ok(())
    }

    pub async fn set_color_rgb(
        &self,
        device: &DeviceEntry,
        r: u8,
        g: u8,
        b: u8,
    ) -> anyhow::Result<()> {
        log::trace!("set_color_rgb for {} to {r},{g},{b}", device.device);
        let device_topic = device.device_topic()?;

        self.client
            .publish(
                device_topic,
                serde_json::to_string(&serde_json::json!({
                    "msg": {
                        "cmd": "colorwc",
                        "data": {
                            "color":{
                                "r": r,
                                "g": g,
                                "b": b,
                            },
                            "colorTemInKelvin": 0,
                        },
                        "cmdVersion": 0,
                        "transaction": format!("v_{}000", ms_timestamp()),
                        "type": 1,
                    }
                }))?,
                QoS::AtMostOnce,
                false,
            )
            .await
            .context("IotClient::set_color_rgb")?;
        Ok(())
    }

    pub async fn send_real(
        &self,
        device: &DeviceEntry,
        commands: Vec<String>,
    ) -> anyhow::Result<()> {
        log::trace!("send_real for {} to {commands:?}", device.device);
        let device_topic = device.device_topic()?;

        self.client
            .publish(
                device_topic,
                serde_json::to_string(&serde_json::json!({
                    "msg": {
                        "cmd": "ptReal",
                        "data": {
                            "command": commands,
                        },
                        "cmdVersion": 0,
                        "transaction": format!("v_{}000", ms_timestamp()),
                        "type": 1,
                    }
                }))?,
                QoS::AtMostOnce,
                false,
            )
            .await
            .context("IotClient::send_real")?;
        Ok(())
    }

    pub async fn activate_one_click(&self, item: &ParsedOneClick) -> anyhow::Result<()> {
        for entry in &item.entries {
            for command in &entry.msgs {
                self.client
                    .publish(
                        entry.topic.as_str(),
                        serde_json::to_string(command)?,
                        QoS::AtMostOnce,
                        false,
                    )
                    .await
                    .context("sending OneClick")?;
            }
        }
        Ok(())
    }
}

pub async fn start_iot_client(
    args: &UndocApiArguments,
    state: StateHandle,
    acct: Option<LoginAccountResponse>,
) -> anyhow::Result<()> {
    let client = args.api_client()?;
    let acct = match acct {
        Some(a) => a,
        None => client.login_account_cached().await?,
    };
    log::trace!("{acct:#?}");
    let res = client.get_iot_key(&acct.token).await?;
    log::trace!("{res:#?}");

    let key_bytes = data_encoding::BASE64.decode(res.p12.as_bytes())?;

    log::trace!("parsing IoT PFX key");
    let container = p12::PFX::parse(&key_bytes).context("PFX::parse")?;
    for key in container.key_bags(&res.p12_pass).context("key_bags")? {
        let priv_key = openssl::pkey::PKey::private_key_from_der(&key).context("from_der")?;
        let pem = priv_key
            .private_key_to_pem_pkcs8()
            .context("to_pem_pkcs8")?;
        std::fs::write(&args.govee_iot_key, &pem)?;
    }
    for cert in container.cert_bags(&res.p12_pass).context("cert_bags")? {
        let cert = openssl::x509::X509::from_der(&cert).context("x509 from der")?;
        let pem = cert.to_pem().context("cert.to_pem")?;
        std::fs::write(&args.govee_iot_cert, &pem)?;
    }

    let client = mosquitto_rs::Client::with_id(
        &format!(
            "AP/{account_id}/{id}",
            account_id = *acct.account_id,
            id = uuid::Uuid::new_v4().simple()
        ),
        true,
    )
    .context("new client")?;
    client
        .configure_tls(
            Some(&args.amazon_root_ca),
            None::<&std::path::Path>,
            Some(&args.govee_iot_cert),
            Some(&args.govee_iot_key),
            None,
        )
        .context("configure_tls")?;
    log::trace!("Connecting to IoT {} port 8883", res.endpoint);
    let status = timeout(
        Duration::from_secs(60),
        client.connect(&res.endpoint, 8883, Duration::from_secs(120), None),
    )
    .await
    .with_context(|| format!("timeout connecting to IoT {}:8883 in AWS", res.endpoint))?
    .with_context(|| format!("failed to connect to IoT {}:8883 in AWS", res.endpoint))?;
    log::info!("Connected to IoT: {}:8883 {status}", res.endpoint);

    let subscriptions = client.subscriber().expect("first and only");

    state
        .set_iot_client(IotClient {
            client: client.clone(),
        })
        .await;

    tokio::spawn(async move {
        if let Err(err) = run_iot_subscriber(subscriptions, state, client, acct).await {
            log::error!("IoT loop failed: {err:#}");
        }
        log::info!("IoT loop terminated");
        Ok::<(), anyhow::Error>(())
    });

    Ok(())
}

#[derive(Deserialize, Debug)]
#[allow(dead_code)]
struct Packet {
    sku: Option<String>,
    device: Option<String>,
    /// may actually be found in msg.cmd
    cmd: Option<String>,
    /// This is an embedded json string
    msg: Option<String>,
    state: StateUpdate,
    op: Option<OpData>,
}

#[derive(Deserialize, Debug)]
struct StateUpdate {
    #[serde(rename = "onOff")]
    pub on_off: Option<u8>,
    pub brightness: Option<u8>,
    pub color: Option<DeviceColor>,
    #[serde(rename = "colorTemInKelvin")]
    pub color_temperature_kelvin: Option<u32>,
    pub sku: Option<String>,
    pub device: Option<String>,
}

#[derive(Deserialize, Debug)]
#[allow(unused)]
struct OpData {
    #[serde(default)]
    command: Vec<Base64HexBytes>,

    // The next 4 fields are sourced from H6199
    // <https://github.com/wez/govee2mqtt/issues/36>
    #[serde(rename = "modeValue", default)]
    mode_value: Vec<Base64HexBytes>,
    #[serde(rename = "sleepValue", default)]
    sleep_value: Vec<Base64HexBytes>,
    #[serde(rename = "wakeupValue", default)]
    wakeup_value: Vec<Base64HexBytes>,
    #[serde(rename = "timerValue", default)]
    timer_value: Vec<Base64HexBytes>,
}

impl Packet {
    /// The sku can be in a couple of different places(!)
    fn sku(&self) -> Option<&str> {
        if let Some(sku) = self.sku.as_deref() {
            return Some(sku);
        }
        self.state.sku.as_deref()
    }
    fn device(&self) -> Option<&str> {
        if let Some(device) = self.device.as_deref() {
            return Some(device);
        }
        self.state.device.as_deref()
    }

    fn sku_and_device(&self) -> Option<(&str, &str)> {
        let sku = self.sku()?;
        let device = self.device()?;
        Some((sku, device))
    }
}

/// Apply a packet decoded from an IoT `op.command` frame to the device
/// and to the IoT status being built for it
fn apply_decoded_packet(
    device: &mut Device,
    state: &mut DeviceStatus,
    sku: &str,
    decoded: GoveeBlePacket,
) {
    match decoded {
        GoveeBlePacket::NotifyHumidifierNightlight(nl) => {
            state.brightness = nl.brightness;
            state.color = DeviceColor {
                r: nl.r,
                g: nl.g,
                b: nl.b,
            };
            device.set_nightlight_state(nl);
        }
        GoveeBlePacket::NotifyHumidifierAutoMode(HumidifierAutoMode { target_humidity }) => {
            device.set_target_humidity(target_humidity.as_percent());
        }
        GoveeBlePacket::NotifyHumidifierMode(NotifyHumidifierMode { mode, param }) => {
            device.set_humidifier_work_mode_and_param(mode, param);
        }
        GoveeBlePacket::NotifyHumidifierWorkMode(NotifyHumidifierWorkMode { mode }) => {
            device.set_humidifier_work_mode(mode);
        }
        GoveeBlePacket::NotifyHumidifierManualLevel(NotifyHumidifierManualLevel { level }) => {
            // The frame is `aa 05 01 PP`: the parameter for work mode 1 (Manual)
            device.set_humidifier_param(1, level);
        }
        GoveeBlePacket::NotifyNightlightOnOff(NotifyNightlightOnOff { on, brightness }) => {
            state.brightness = brightness;
            // This layout carries no colour; keep the one we have
            device.set_nightlight_state(NotifyHumidifierNightlightParams {
                on,
                brightness,
                r: state.color.r,
                g: state.color.g,
                b: state.color.b,
            });
        }
        GoveeBlePacket::NotifyNightlightScene(NotifyNightlightScene { scene }) => {
            device.set_reported_nightlight_scene(scene.into());
        }
        GoveeBlePacket::NotifyWaterTank(NotifyWaterTank { flag, .. }) => {
            device.set_water_tank_flag(flag);
        }
        GoveeBlePacket::NotifyWaterBucket(NotifyWaterBucket { flag }) => {
            device.set_water_bucket_flag(flag);
        }
        GoveeBlePacket::NotifyPurifierMode(NotifyPurifierMode { mode, param }) => {
            // Only a mode that the device offers can be shown; anything else
            // would hide the Platform API's state and show nothing instead
            let offered = ParsedWorkMode::with_device(device)
                .is_ok_and(|modes| modes.mode_for_value(&serde_json::json!(mode)).is_some());
            if offered {
                device.set_purifier_echo(mode, param, Utc::now());
            } else {
                log::debug!("Ignoring unknown work mode {mode} for {sku}");
            }
        }
        GoveeBlePacket::Generic(_) => {
            // Ignore packets that we can't decode
        }
        GoveeBlePacket::SetHumidifierMode(_) | GoveeBlePacket::SetHumidifierNightlight(_) => {
            // Ignore packets that are essentially echoing
            // commands sent to the device
        }
        _ => {
            // But warn about the ones we could decode and
            // aren't handling here
            log::warn!("Taking no action for {decoded:?} for {sku}");
        }
    }
}

async fn run_iot_subscriber(
    subscriptions: Receiver<Event>,
    state: StateHandle,
    client: mosquitto_rs::Client,
    acct: LoginAccountResponse,
) -> anyhow::Result<()> {
    while let Ok(event) = subscriptions.recv().await {
        match event {
            Event::Message(msg) => {
                let payload = String::from_utf8_lossy(&msg.payload);
                log::trace!("{} -> {payload}", msg.topic);

                match from_json::<Packet, _>(&msg.payload) {
                    Ok(packet) => {
                        log::debug!("{packet:?}");
                        if let Some((sku, device_id)) = packet.sku_and_device() {
                            {
                                let mut device = state.device_mut(sku, device_id).await;
                                let mut state = device.iot_status_basis();

                                if let Some(v) = packet.state.brightness {
                                    state.brightness = v;
                                    state.on = v != 0;
                                }
                                if let Some(v) = packet.state.color {
                                    state.color = v;
                                    state.on = true;
                                }
                                if let Some(v) = packet.state.color_temperature_kelvin {
                                    state.color_temperature_kelvin = v;
                                    state.on = true;
                                }

                                if let Some(op) = &packet.op {
                                    for cmd in &op.command {
                                        let decoded = cmd.decode_for_sku(sku);
                                        log::debug!("Decoded: {decoded:?} for {sku}");
                                        apply_decoded_packet(&mut device, &mut state, sku, decoded);
                                    }
                                }

                                // Check on/off last, as we can synthesize "on"
                                // if the other fields are present
                                if let Some(on_off) = packet.state.on_off {
                                    state.on = on_off != 0;
                                }
                                device.set_iot_device_status(state);
                            }
                            state.notify_of_state_change(device_id).await?;
                        }
                    }
                    Err(err) => {
                        log::error!("Decoding IoT Packet: {err:#} {payload}");
                    }
                }
            }
            Event::Disconnected(reason) => {
                log::warn!("IoT disconnected with reason {reason}");
            }
            Event::Connected(status) => {
                log::info!("IoT (re)connected with status {status}");

                client
                    .subscribe(&acct.topic, mosquitto_rs::QoS::AtMostOnce)
                    .await
                    .context("subscribe to account topic")?;
                // This logic tries to subscribe to the same data that is
                // being sent to the individual devices, but the server
                // will close the connection on us when we try this.
                if false {
                    let devices = state.devices().await;
                    for d in devices {
                        if let Some(undoc) = &d.undoc_device_info {
                            if let Ok(topic) = undoc.entry.device_topic() {
                                client
                                    .subscribe(topic, mosquitto_rs::QoS::AtMostOnce)
                                    .await
                                    .with_context(|| {
                                        format!("subscribe to device topic {topic}")
                                    })?;
                            }
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::ble::H7145_FEED_SKUS;
    use crate::hass_mqtt::number::WorkModeNumber;
    use crate::hass_mqtt::select::reported_mode_name;
    use crate::platform_api::{HttpDeviceInfo, HttpDeviceState};
    use crate::service::device::PURIFIER_ECHO_WINDOW;
    use crate::service::state::State;
    use chrono::DateTime;
    use std::sync::Arc;

    // A made-up device id; not a real device
    const DEVICE_ID: &str = "AA:BB:CC:DD:EE:FF:00:11";

    fn feed_info(sku: &str) -> HttpDeviceInfo {
        serde_json::from_value(serde_json::json!({
            "sku": sku,
            "device": DEVICE_ID,
            "deviceName": "Test Humidifier",
            "type": "devices.types.humidifier",
            "capabilities": [
                {
                    "type": "devices.capabilities.color_setting",
                    "instance": "colorRgb",
                    "parameters": {
                        "dataType": "INTEGER",
                        "range": {"min": 0, "max": 16777215, "precision": 1}
                    }
                },
                {
                    "type": "devices.capabilities.mode",
                    "instance": "nightlightScene",
                    "parameters": {
                        "dataType": "ENUM",
                        "options": [
                            {"name": "Forest", "value": 1},
                            {"name": "Ocean", "value": 2},
                            {"name": "Wetland", "value": 3},
                            {"name": "Leisurely", "value": 4},
                            {"name": "Sleep", "value": 5}
                        ]
                    }
                }
            ]
        }))
        .unwrap()
    }

    fn http_state(sku: &str, color: u32, scene: u32) -> HttpDeviceState {
        serde_json::from_value(serde_json::json!({
            "sku": sku,
            "device": DEVICE_ID,
            "capabilities": [
                {
                    "type": "devices.capabilities.on_off",
                    "instance": "powerSwitch",
                    "state": {"value": 1}
                },
                {
                    "type": "devices.capabilities.color_setting",
                    "instance": "colorRgb",
                    "state": {"value": color}
                },
                {
                    "type": "devices.capabilities.mode",
                    "instance": "nightlightScene",
                    "state": {"value": scene}
                },
                {
                    "type": "devices.capabilities.range",
                    "instance": "humidity",
                    "state": {"value": ""}
                }
            ]
        }))
        .unwrap()
    }

    fn frame(hex: &str) -> Base64HexBytes {
        let bytes: Vec<u8> = hex
            .split_whitespace()
            .map(|b| u8::from_str_radix(b, 16).unwrap())
            .collect();
        serde_json::from_value(serde_json::json!(data_encoding::BASE64.encode(&bytes))).unwrap()
    }

    /// Mimic run_iot_subscriber applying one IoT packet to the device
    fn apply_iot(device: &mut Device, frames: &[&str]) {
        let mut status = device.iot_status_basis();
        for hex in frames {
            let decoded = frame(hex).decode_for_sku(&device.sku);
            apply_decoded_packet(device, &mut status, &device.sku.clone(), decoded);
        }
        device.set_iot_device_status(status);
    }

    fn tick() {
        // Make sure the next update has a later timestamp
        std::thread::sleep(std::time::Duration::from_millis(5));
    }

    /// A humidifier of one of the models in the H7145 layout
    fn feed_device(sku: &str) -> Device {
        let mut device = Device::new(sku, DEVICE_ID);
        device.set_http_device_info(feed_info(sku));
        device
    }

    #[test]
    fn feed_scene_survives_iot_then_platform_updates() {
        for sku in H7145_FEED_SKUS {
            let mut device = feed_device(sku);
            // The IoT feed is heard before the first Platform poll, so the
            // IoT status starts out with no colour
            apply_iot(
                &mut device,
                &["aa 17 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 bd"],
            );
            tick();
            device.set_http_device_state(http_state(sku, 0xff0000, 5));
            assert_eq!(
                device.device_state().unwrap().scene.as_deref(),
                Some("Sleep")
            );

            tick();
            // Set Ocean via the Platform API path
            device.set_active_scene(Some("Ocean"));
            assert_eq!(
                device.device_state().unwrap().scene.as_deref(),
                Some("Ocean")
            );

            tick();
            // IoT echo plus a multiSync with nothing we use for colour
            apply_iot(
                &mut device,
                &[
                    "3a 1b 05 13 00 02 00 00 00 00 00 00 00 00 00 00 00 00 00 35",
                    "aa 17 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 bd",
                ],
            );
            let state = device.device_state().unwrap();
            assert_eq!(state.source, "AWS IoT API");
            assert_eq!(state.scene.as_deref(), Some("Ocean"));
            // The IoT feed must not blank the colour
            assert_eq!(
                state.color,
                DeviceColor {
                    r: 0xff,
                    g: 0,
                    b: 0
                }
            );

            tick();
            // The Platform poll after control reports the real colour and scene
            device.set_http_device_state(http_state(sku, 0xff0000, 2));
            let state = device.device_state().unwrap();
            assert_eq!(state.source, "PLATFORM API");
            assert_eq!(state.scene.as_deref(), Some("Ocean"));
        }
    }

    #[test]
    fn feed_scene_from_iot_frame() {
        for sku in H7145_FEED_SKUS {
            let mut device = feed_device(sku);
            device.set_http_device_state(http_state(sku, 0x00ff00, 2));
            tick();
            // Changed in the Govee app: the device reports Sleep
            apply_iot(
                &mut device,
                &["aa 1b 05 13 00 05 00 00 00 00 00 00 00 00 00 00 00 00 00 a2"],
            );
            let state = device.device_state().unwrap();
            assert_eq!(state.scene.as_deref(), Some("Sleep"));
            assert_eq!(
                state.color,
                DeviceColor {
                    r: 0,
                    g: 0xff,
                    b: 0
                }
            );
        }
    }

    #[test]
    fn feed_humidifier_frames() {
        for sku in H7145_FEED_SKUS {
            let mut device = feed_device(sku);
            apply_iot(
                &mut device,
                &[
                    "aa 05 00 03 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 ac",
                    "aa 05 01 09 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 a7",
                    "aa 05 03 50 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 fc",
                    "aa 1b 01 01 32 00 00 00 00 00 00 00 00 00 00 00 00 00 00 83",
                ],
            );
            assert_eq!(device.target_humidity_percent, Some(80));
            assert_eq!(device.humidifier_work_mode, Some(3));
            assert_eq!(device.humidifier_param_by_mode.get(&1), Some(&9));
            // Auto's parameter is not invented from the mode frame
            assert_eq!(device.humidifier_param_by_mode.get(&3), None);
            let state = device.device_state().unwrap();
            assert_eq!(state.light_on, Some(true));
            assert_eq!(state.brightness, 50);

            apply_iot(
                &mut device,
                &["aa 05 03 3c 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 90"],
            );
            assert_eq!(device.target_humidity_percent, Some(60));
        }
    }

    #[test]
    fn feed_water_tank() {
        for sku in H7145_FEED_SKUS {
            use crate::ble::WaterTank;

            let mut device = feed_device(sku);
            assert_eq!(device.water_tank(), None);

            for (hex, expect) in [
                (
                    "aa 17 00 00 02 00 00 00 00 00 00 00 00 00 00 00 00 00 00 bf",
                    WaterTank::Ok,
                ),
                (
                    "aa 17 00 20 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 9d",
                    WaterTank::NotPlaced,
                ),
                (
                    "aa 17 00 01 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 bc",
                    WaterTank::OutOfWater,
                ),
            ] {
                apply_iot(&mut device, &[hex]);
                assert_eq!(device.water_tank(), Some(expect), "{hex}");
            }
        }
    }

    #[test]
    fn feed_water_bucket() {
        use crate::ble::WaterBucket;

        for sku in crate::ble::WATER_BUCKET_SKUS {
            let mut device = Device::new(*sku, DEVICE_ID);
            assert_eq!(device.water_bucket(), None);

            // Frames that are not `aa 17` leave it unknown
            apply_iot(
                &mut device,
                &["aa 05 00 03 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 ac"],
            );
            assert_eq!(device.water_bucket(), None);

            for (hex, expect) in [
                (
                    "aa 17 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 bd",
                    WaterBucket::Ok,
                ),
                (
                    "aa 17 00 00 00 01 00 00 00 00 00 00 00 00 00 00 00 00 00 bc",
                    WaterBucket::NotPlaced,
                ),
                (
                    "aa 17 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 bd",
                    WaterBucket::Ok,
                ),
                // The H7152 idle flag and the H7151 toggling byte are not alarms
                (
                    "aa 17 00 01 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 bc",
                    WaterBucket::Ok,
                ),
                (
                    "aa 17 01 00 01 00 01 00 00 00 00 00 00 00 00 00 00 00 00 bc",
                    WaterBucket::Ok,
                ),
                (
                    "aa 17 00 00 00 07 00 00 00 00 00 00 00 00 00 00 00 00 00 ba",
                    WaterBucket::Unknown(0x07),
                ),
            ] {
                apply_iot(&mut device, &[hex]);
                assert_eq!(device.water_bucket(), Some(expect), "{sku} {hex}");
            }
            // Dehumidifiers have no water tank
            assert_eq!(device.water_tank(), None);
        }

        // Other models never get a bucket
        for sku in H7145_FEED_SKUS {
            let mut device = feed_device(sku);
            apply_iot(
                &mut device,
                &["aa 17 00 00 00 01 00 00 00 00 00 00 00 00 00 00 00 00 00 bc"],
            );
            assert_eq!(device.water_bucket(), None);
        }
    }

    #[test]
    fn other_skus_still_clear_scene_on_color_change() {
        use crate::lan_api::DeviceStatus;

        let mut device = Device::new("H6000", DEVICE_ID);
        let red = DeviceColor { r: 255, g: 0, b: 0 };
        let blue = DeviceColor { r: 0, g: 0, b: 255 };
        device.set_lan_device_status(DeviceStatus {
            on: true,
            brightness: 100,
            color: red,
            color_temperature_kelvin: 0,
        });
        device.set_active_scene(Some("Forest"));
        assert_eq!(
            device.device_state().unwrap().scene.as_deref(),
            Some("Forest")
        );
        tick();
        device.set_lan_device_status(DeviceStatus {
            on: true,
            brightness: 100,
            color: blue,
            color_temperature_kelvin: 0,
        });
        assert_eq!(device.device_state().unwrap().scene, None);
    }

    #[test]
    fn feed_color_set_clears_the_scene() {
        for sku in H7145_FEED_SKUS {
            let mut device = feed_device(sku);
            device.set_http_device_state(http_state(sku, 0xff0000, 5));
            assert_eq!(
                device.device_state().unwrap().scene.as_deref(),
                Some("Sleep")
            );

            tick();
            // A colour set from Home Assistant (Platform API path)
            device.set_active_scene(None);
            assert_eq!(device.device_state().unwrap().scene, None);

            tick();
            // The Platform poll after control still reports the old scene
            device.set_http_device_state(http_state(sku, 0x0000ff, 5));
            assert_eq!(device.device_state().unwrap().scene, None);

            tick();
            // A different scene from the Platform API is a real change
            device.set_http_device_state(http_state(sku, 0x0000ff, 2));
            assert_eq!(
                device.device_state().unwrap().scene.as_deref(),
                Some("Ocean")
            );
        }
    }

    #[test]
    fn feed_scene_reported_after_clear() {
        for sku in H7145_FEED_SKUS {
            let mut device = feed_device(sku);
            device.set_http_device_state(http_state(sku, 0xff0000, 5));
            tick();
            device.set_active_scene(None);
            tick();
            // The same scene picked again in the Govee app comes back over IoT
            apply_iot(
                &mut device,
                &["aa 1b 05 13 00 05 00 00 00 00 00 00 00 00 00 00 00 00 00 a2"],
            );
            assert_eq!(
                device.device_state().unwrap().scene.as_deref(),
                Some("Sleep")
            );
            tick();
            device.set_http_device_state(http_state(sku, 0xff0000, 5));
            assert_eq!(
                device.device_state().unwrap().scene.as_deref(),
                Some("Sleep")
            );
        }
    }

    #[test]
    fn iot_status_request_cadence() {
        let interval = *crate::commands::serve::POLL_INTERVAL;
        for sku in H7145_FEED_SKUS {
            let mut device = feed_device(sku);
            let now = chrono::Utc::now();
            assert!(device.iot_status_request_due(now));

            device.set_iot_status_requested(true);
            let now = chrono::Utc::now();
            assert!(!device.iot_status_request_due(now));
            assert!(!device.iot_status_request_due(now + chrono::Duration::seconds(61)));
            assert!(device.iot_status_request_due(now + interval + chrono::Duration::seconds(1)));

            // A request that could not be sent is retried after a minute
            device.set_iot_status_requested(false);
            let now = chrono::Utc::now();
            assert!(!device.iot_status_request_due(now + chrono::Duration::seconds(30)));
            assert!(device.iot_status_request_due(now + chrono::Duration::seconds(61)));
        }

        // The water bucket dehumidifiers are asked on the same cadence
        for sku in crate::ble::WATER_BUCKET_SKUS {
            let mut device = Device::new(*sku, DEVICE_ID);
            let now = chrono::Utc::now();
            assert!(device.iot_status_request_due(now), "{sku}");
            device.set_iot_status_requested(true);
            let now = chrono::Utc::now();
            assert!(!device.iot_status_request_due(now), "{sku}");
            assert!(device.iot_status_request_due(now + interval + chrono::Duration::seconds(1)));
        }

        // Other models are not asked
        let now = chrono::Utc::now();
        let other = Device::new("H7160", DEVICE_ID);
        assert!(!other.iot_status_request_due(now));
        let light = Device::new("H6000", DEVICE_ID);
        assert!(!light.iot_status_request_due(now));
    }

    #[test]
    fn feed_target_guess_replaced_by_device_value() {
        for sku in H7145_FEED_SKUS {
            let mut device = feed_device(sku);
            // No value yet: Home Assistant gets the guess
            assert_eq!(device.guess_target_humidity(40), 40);
            apply_iot(
                &mut device,
                &["aa 05 03 50 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 fc"],
            );
            assert_eq!(device.target_humidity_percent, Some(80));
            // A later guess never overwrites the device's value
            assert_eq!(device.guess_target_humidity(40), 80);
            assert_eq!(device.target_humidity_percent, Some(80));
        }
    }

    // The frames an H7123 sent as each mode was chosen
    const PURIFIER_MEDIUM: &str = "3a 05 01 02 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 3c";
    const PURIFIER_HIGH: &str = "3a 05 01 03 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 3d";
    const PURIFIER_LOW: &str = "3a 05 01 01 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 3f";
    const PURIFIER_AUTO: &str = "3a 05 03 00 00 14 00 00 00 00 00 00 00 00 00 00 00 00 00 28";
    const PURIFIER_SLEEP: &str = "3a 05 05 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 3a";

    /// A device with a given work mode capability, as the Platform API
    /// reports it for the model
    fn work_mode_device(sku: &str, capability: &str) -> Device {
        let cap: serde_json::Value = serde_json::from_str(capability).unwrap();
        let info: HttpDeviceInfo = serde_json::from_value(serde_json::json!({
            "sku": sku,
            "device": DEVICE_ID,
            "deviceName": "Test Device",
            "type": "devices.types.air_purifier",
            "capabilities": [cap]
        }))
        .unwrap();
        let mut device = Device::new(sku, DEVICE_ID);
        device.set_http_device_info(info);
        device
    }

    fn purifier_device() -> Device {
        work_mode_device(
            "H7123",
            include_str!("../../test-data/work-mode-purifier.json"),
        )
    }

    /// The Platform API's report of the work mode and its value
    fn work_mode_state(sku: &str, mode: u32, value: u32) -> HttpDeviceState {
        serde_json::from_value(serde_json::json!({
            "sku": sku,
            "device": DEVICE_ID,
            "capabilities": [
                {
                    "type": "devices.capabilities.work_mode",
                    "instance": "workMode",
                    "state": {"value": {"workMode": mode, "modeValue": value}}
                }
            ]
        }))
        .unwrap()
    }

    fn mode_number(device: &Device, mode_name: &str) -> WorkModeNumber {
        let work_modes = ParsedWorkMode::with_device(device).unwrap();
        let mode = work_modes.mode_by_name(mode_name).unwrap();
        WorkModeNumber::new(
            device,
            &Arc::new(State::new()),
            mode_name.to_string(),
            &mode.name,
            mode.value.clone(),
            mode.number_range(),
        )
    }

    fn selected(device: &Device) -> Option<String> {
        reported_mode_name(device).unwrap()
    }

    /// The Platform API's state, as fetched at a given time
    fn fetched(device: &mut Device, state: HttpDeviceState, at: DateTime<Utc>) {
        device.set_http_device_state(state);
        device.last_http_device_state_update.replace(at);
    }

    #[test]
    fn purifier_frames_set_mode_and_gear_level() {
        let mut device = purifier_device();
        let gear = mode_number(&device, "gearMode");
        assert_eq!(selected(&device), None);
        assert_eq!(gear.value_to_report(&device), None);

        for (hex, mode_name, mode, gear_level) in [
            (PURIFIER_MEDIUM, "gearMode", 1, Some(2)),
            (PURIFIER_HIGH, "gearMode", 1, Some(3)),
            (PURIFIER_LOW, "gearMode", 1, Some(1)),
            // The gear level is kept for when gear mode comes back
            (PURIFIER_AUTO, "Auto", 3, Some(1)),
            (PURIFIER_SLEEP, "Sleep", 5, Some(1)),
            (PURIFIER_MEDIUM, "gearMode", 1, Some(2)),
        ] {
            apply_iot(&mut device, &[hex]);
            assert_eq!(device.humidifier_work_mode, Some(mode), "{hex}");
            assert_eq!(selected(&device).as_deref(), Some(mode_name), "{hex}");
            assert_eq!(gear.value_to_report(&device), gear_level, "{hex}");
            // The mode tells us the parameter only for gear mode
            assert_eq!(device.humidifier_param_by_mode.get(&3), None, "{hex}");
            assert_eq!(device.humidifier_param_by_mode.get(&5), None, "{hex}");
        }
    }

    #[test]
    fn purifier_confirmation_message_is_applied() {
        // The shape of the cloud message that carries a confirmation:
        // a state with only a result, and the frame in op.command
        let message = serde_json::json!({
            "sku": "H7123",
            "device": DEVICE_ID,
            "cmd": "ptReal",
            "type": 1,
            "state": {"result": 1},
            "op": {"command": [data_encoding::BASE64.encode(&[
                0x3a, 0x05, 0x01, 0x02, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x3c,
            ])]},
        })
        .to_string();
        let packet: Packet = from_json(&message).unwrap();
        let (sku, device_id) = packet.sku_and_device().unwrap();
        assert_eq!((sku, device_id), ("H7123", DEVICE_ID));

        let mut device = purifier_device();
        let mut status = device.iot_status_basis();
        for cmd in &packet.op.as_ref().unwrap().command {
            let decoded = cmd.decode_for_sku(sku);
            assert_eq!(
                decoded,
                GoveeBlePacket::NotifyPurifierMode(NotifyPurifierMode { mode: 1, param: 2 })
            );
            apply_decoded_packet(&mut device, &mut status, sku, decoded);
        }
        assert_eq!(device.humidifier_work_mode, Some(1));
        assert_eq!(device.humidifier_param_by_mode.get(&1), Some(&2));
    }

    #[test]
    fn purifier_gear_level_must_be_a_gear_level() {
        let mut device = purifier_device();
        apply_iot(&mut device, &[PURIFIER_HIGH]);
        for body in [
            // No level, a level past High, and a level in another mode
            vec![0x3a, 0x05, 0x01, 0x00],
            vec![0x3a, 0x05, 0x01, 0x04],
            vec![0x3a, 0x05, 0x03, 0x02],
        ] {
            let mut status = device.iot_status_basis();
            let decoded = Base64HexBytes::with_bytes(body.clone()).decode_for_sku("H7123");
            assert!(matches!(decoded, GoveeBlePacket::NotifyPurifierMode(_)));
            apply_decoded_packet(&mut device, &mut status, "H7123", decoded);
            assert_eq!(device.humidifier_work_mode, Some(body[2]));
            assert_eq!(device.humidifier_param_by_mode.get(&1), Some(&3));
            assert_eq!(device.humidifier_param_by_mode.get(&3), None);
        }
    }

    #[test]
    fn purifier_confirmation_outranks_platform_states_fetched_too_soon_after_it() {
        let window = PURIFIER_ECHO_WINDOW;
        let second = chrono::Duration::seconds(1);
        assert_eq!(window, chrono::Duration::minutes(10));

        // Govee's Platform API answers with the state from before the
        // command: gear mode, Low
        let stale = || work_mode_state("H7123", 1, 1);
        let t0 = Utc::now();
        let mut device = purifier_device();
        fetched(&mut device, stale(), t0 - window);
        let gear = mode_number(&device, "gearMode");
        assert_eq!(selected(&device).as_deref(), Some("gearMode"));

        // Auto is chosen, and confirmed
        device.set_purifier_echo(3, 0, t0);
        assert_eq!(selected(&device).as_deref(), Some("Auto"));

        // The poll after the command, and any state fetched sooner than the
        // window, still have the old state. Publishing at any of those times
        // shows the confirmation.
        for age in [second * 5, second * 30, window - second] {
            fetched(&mut device, stale(), t0 + age);
            assert_eq!(selected(&device).as_deref(), Some("Auto"), "{age}");
            // No gear level was confirmed, so not the old state's either
            assert_eq!(gear.value_to_report(&device), None, "{age}");
        }

        // A state fetched a full window after it is believed again, which is
        // how a change at the unit's buttons gets through
        fetched(&mut device, work_mode_state("H7123", 1, 3), t0 + window);
        assert_eq!(selected(&device).as_deref(), Some("gearMode"));
        assert_eq!(gear.value_to_report(&device), Some(3));

        // A later confirmation wins again, and the state fetched before it
        // does not count against it
        let t1 = t0 + window + chrono::Duration::minutes(5);
        device.set_purifier_echo(1, 2, t1);
        assert_eq!(selected(&device).as_deref(), Some("gearMode"));
        assert_eq!(gear.value_to_report(&device), Some(2));
        fetched(&mut device, work_mode_state("H7123", 1, 3), t1 + second * 5);
        assert_eq!(gear.value_to_report(&device), Some(2));
        fetched(&mut device, work_mode_state("H7123", 1, 1), t1 + window);
        assert_eq!(gear.value_to_report(&device), Some(1));
    }

    #[test]
    fn purifier_confirmation_survives_the_stale_poll_until_the_next_one() {
        // Sleep is commanded while the Platform API says gear mode, Low. The
        // poll five seconds later still says that, and the next one is 15
        // minutes after it, which is after the window.
        let t0 = Utc::now();
        let minute = chrono::Duration::minutes(1);
        let mut device = purifier_device();
        let gear = mode_number(&device, "gearMode");
        fetched(&mut device, work_mode_state("H7123", 1, 1), t0 - minute);
        device.set_purifier_echo(5, 0, t0);
        fetched(
            &mut device,
            work_mode_state("H7123", 1, 1),
            t0 + chrono::Duration::seconds(5),
        );

        // Whatever publishes during those minutes, such as a power
        // confirmation or Home Assistant coming back, shows Sleep. No gear
        // level was confirmed, and the Platform API's is the old one.
        assert_eq!(selected(&device).as_deref(), Some("Sleep"));
        assert_eq!(gear.value_to_report(&device), None);

        // The poll that follows says Sleep
        fetched(
            &mut device,
            work_mode_state("H7123", 5, 0),
            t0 + minute * 15,
        );
        assert_eq!(selected(&device).as_deref(), Some("Sleep"));
    }

    #[test]
    fn purifier_confirmation_beats_the_poll_after_it() {
        let mut device = purifier_device();
        let gear = mode_number(&device, "gearMode");
        device.set_http_device_state(work_mode_state("H7123", 1, 1));

        // The command's confirmation, then the poll five seconds later,
        // which still has the old mode
        apply_iot(&mut device, &[PURIFIER_HIGH]);
        device.set_http_device_state(work_mode_state("H7123", 1, 1));
        assert_eq!(selected(&device).as_deref(), Some("gearMode"));
        assert_eq!(gear.value_to_report(&device), Some(3));

        apply_iot(&mut device, &[PURIFIER_SLEEP]);
        device.set_http_device_state(work_mode_state("H7123", 1, 1));
        let confirmed = Utc::now();
        assert_eq!(selected(&device).as_deref(), Some("Sleep"));
        // Not the Platform API's stale Low, but the last confirmed level
        assert_eq!(gear.value_to_report(&device), Some(3));

        // A state fetched long after is believed again
        fetched(
            &mut device,
            work_mode_state("H7123", 1, 2),
            confirmed + PURIFIER_ECHO_WINDOW,
        );
        assert_eq!(selected(&device).as_deref(), Some("gearMode"));
        assert_eq!(gear.value_to_report(&device), Some(2));
    }

    #[test]
    fn purifier_confirmation_stands_without_a_platform_state() {
        let mut device = purifier_device();
        let gear = mode_number(&device, "gearMode");
        device.set_purifier_echo(1, 2, Utc::now());
        assert_eq!(selected(&device).as_deref(), Some("gearMode"));
        assert_eq!(gear.value_to_report(&device), Some(2));
    }

    #[test]
    fn purifier_ignores_a_mode_it_does_not_offer() {
        let mut device = purifier_device();
        let gear = mode_number(&device, "gearMode");
        device.set_http_device_state(work_mode_state("H7123", 1, 2));

        // A mode number that is not one of gear, Auto or Sleep
        for mode in [0x00, 0x02, 0x07] {
            let mut status = device.iot_status_basis();
            let decoded =
                Base64HexBytes::with_bytes(vec![0x3a, 0x05, mode, 0x01]).decode_for_sku("H7123");
            assert!(matches!(decoded, GoveeBlePacket::NotifyPurifierMode(_)));
            apply_decoded_packet(&mut device, &mut status, "H7123", decoded);
            assert_eq!(device.humidifier_work_mode, None, "{mode}");
            assert!(!device.purifier_echo_wins(), "{mode}");
            assert_eq!(selected(&device).as_deref(), Some("gearMode"), "{mode}");
            assert_eq!(gear.value_to_report(&device), Some(2), "{mode}");
        }

        // Nor is one applied to a device that has not told us its modes
        let mut bare = Device::new("H7123", DEVICE_ID);
        apply_iot(&mut bare, &[PURIFIER_MEDIUM]);
        assert_eq!(bare.humidifier_work_mode, None);
        assert!(!bare.purifier_echo_wins());
    }

    #[test]
    fn other_models_do_not_use_the_purifier_confirmation() {
        let manual_and_auto = include_str!("../../test-data/work-mode-issue-81.json");

        for sku in ["H7160", "H7145", "H7148", "H7151", "H7152"] {
            let mut device = work_mode_device(sku, manual_and_auto);
            let manual = mode_number(&device, "Manual");
            let auto = mode_number(&device, "Auto");

            // The Platform API says Manual, level 5
            device.set_http_device_state(work_mode_state(sku, 1, 5));
            assert_eq!(selected(&device).as_deref(), Some("Manual"), "{sku}");
            assert_eq!(manual.value_to_report(&device), Some(5), "{sku}");
            assert_eq!(auto.value_to_report(&device), None, "{sku}");

            // The IoT feed says Auto, 60 %, and Manual level 9. It is the
            // select's choice, however old the Platform API's state is; the
            // Platform API still wins for the number of the mode that it
            // reports
            device.set_humidifier_work_mode(3);
            device.set_humidifier_param(3, 60);
            device.set_humidifier_param(1, 9);
            assert!(!device.purifier_echo_wins(), "{sku}");
            assert_eq!(device.preferred_iot_work_mode(), Some(3), "{sku}");
            for fetched_at in [Utc::now(), Utc::now() + chrono::Duration::days(365)] {
                device.last_http_device_state_update.replace(fetched_at);
                assert_eq!(selected(&device).as_deref(), Some("Auto"), "{sku}");
                assert_eq!(manual.value_to_report(&device), Some(5), "{sku}");
                assert_eq!(auto.value_to_report(&device), Some(60), "{sku}");
            }

            // A confirmation frame changes nothing for them
            apply_iot(&mut device, &[PURIFIER_MEDIUM]);
            assert_eq!(device.humidifier_work_mode, Some(3), "{sku}");
            assert_eq!(device.humidifier_param_by_mode.get(&1), Some(&9), "{sku}");
            assert!(!device.purifier_echo_wins(), "{sku}");
        }
    }
}
