use crate::ble::{
    NotifyHumidifierNightlightParams, WaterBucket, WaterTank, H7145_FEED_SKUS, PURIFIER_ECHO_SKUS,
    WATER_BUCKET_SKUS,
};
use crate::commands::serve::POLL_INTERVAL;
use crate::lan_api::{DeviceColor, DeviceStatus as LanDeviceStatus, LanDevice};
use crate::platform_api::{
    DeviceCapability, DeviceCapabilityState, DeviceType, HttpDeviceInfo, HttpDeviceState,
};
use crate::service::quirks::{resolve_quirk, Quirk, BULB};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::HashMap;
use std::net::IpAddr;
use std::ops::RangeInclusive;

/// How long after a purifier's confirmation of its mode a Platform API state
/// must have been fetched to outrank that mode and gear level. The Platform
/// API lags behind a command by 30 seconds to minutes, so a state fetched
/// sooner than this after one can still show the old mode. A change at the
/// unit's buttons sends no confirmation, so a state fetched this long after
/// the last confirmation is believed over it.
pub const PURIFIER_ECHO_WINDOW: chrono::Duration = chrono::Duration::minutes(10);

/// The purifier's work mode that has a gear level (Platform `gearMode`)
const PURIFIER_GEAR_MODE: u8 = 1;
/// The gear levels (Low, Medium, High) that a purifier confirms in that mode
const PURIFIER_GEAR_LEVELS: RangeInclusive<u8> = 1..=3;

#[derive(Default, Clone, Debug)]
pub struct Device {
    pub sku: String,
    pub id: String,

    /// Probed LAN device information, found either via discovery
    /// or explicit probing by IP address
    pub lan_device: Option<LanDevice>,
    pub last_lan_device_update: Option<DateTime<Utc>>,

    pub lan_device_status: Option<LanDeviceStatus>,
    pub last_lan_device_status_update: Option<DateTime<Utc>>,

    pub http_device_info: Option<HttpDeviceInfo>,
    pub last_http_device_update: Option<DateTime<Utc>>,

    pub http_device_state: Option<HttpDeviceState>,
    pub last_http_device_state_update: Option<DateTime<Utc>>,

    pub undoc_device_info: Option<UndocDeviceInfo>,
    pub last_undoc_device_info_update: Option<DateTime<Utc>>,

    pub iot_device_status: Option<LanDeviceStatus>,
    pub last_iot_device_status_update: Option<DateTime<Utc>>,

    pub nightlight_state: Option<NotifyHumidifierNightlightParams>,
    pub target_humidity_percent: Option<u8>,
    pub humidifier_work_mode: Option<u8>,
    pub humidifier_param_by_mode: HashMap<u8, u8>,
    /// When a purifier last confirmed its work mode over the IoT feed
    purifier_echo_at: Option<DateTime<Utc>>,

    /// The night light scene number last reported by the device over
    /// the IoT feed (or just set by us), and when; `None` for the
    /// number means that we cleared the scene (a colour was set)
    reported_nightlight_scene: Option<(Option<u32>, DateTime<Utc>)>,
    /// The Platform API's night light scene when we cleared the scene.
    /// The Platform API keeps reporting the last scene command after a
    /// colour is set, so that value must not bring the scene back.
    cleared_platform_scene: Option<u32>,
    /// When we last asked for a full status over the IoT feed, and
    /// whether the request was sent
    last_iot_status_request: Option<(DateTime<Utc>, bool)>,
    /// The water tank flag last reported by the device over the IoT feed
    water_tank_flag: Option<u8>,
    /// The water bucket flag last reported by the device over the IoT feed
    water_bucket_flag: Option<u8>,

    pub last_polled: Option<DateTime<Utc>>,

    active_scene: Option<ActiveSceneInfo>,
}

impl std::fmt::Display for Device {
    fn fmt(&self, fmt: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(fmt, "{} ({} {})", self.name(), self.id, self.sku)
    }
}

/// Govee doesn't report the active scene or music mode,
/// so we maintain our own idea of it, clearing it when
/// the color of the light is changed
#[derive(Clone, Debug)]
struct ActiveSceneInfo {
    pub name: String,
    pub color: crate::lan_api::DeviceColor,
    pub kelvin: u32,
}

/// Represents the device state; synthesized from the various
/// sources of facts that we have in the Device
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct DeviceState {
    /// Whether the device is powered on
    pub on: bool,
    /// Whether the light function of the device is powered on
    pub light_on: Option<bool>,

    /// Whether the device is connected to the Govee cloud
    pub online: Option<bool>,

    /// The color temperature in kelvin
    pub kelvin: u32,

    /// The color
    pub color: crate::lan_api::DeviceColor,

    /// The brightness in percent (0-100)
    pub brightness: u8,

    /// The active effect mode, if known
    pub scene: Option<String>,

    /// Where the information came from
    pub source: &'static str,
    pub updated: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub struct UndocDeviceInfo {
    pub room_name: Option<String>,
    pub entry: crate::undoc_api::DeviceEntry,
}

impl Device {
    /// Create a new device given just its sku and id.
    /// No other facts are known or reflected by it at this time;
    /// they will need to be added by the caller.
    pub fn new<S: Into<String>, I: Into<String>>(sku: S, id: I) -> Self {
        Self {
            sku: sku.into(),
            id: id.into(),
            ..Self::default()
        }
    }

    /// Returns the device name; either the name defined in the Govee App,
    /// or, if we don't have the information for some reason, then we compute
    /// a name from the SKU and the last couple of bytes from the device id,
    /// similar to the device name that would show up in a BLE scan, or
    /// the default name for the device if not otherwise configured in the
    /// Govee App.
    pub fn name(&self) -> String {
        if let Some(name) = self.govee_name() {
            return name.to_string();
        }
        self.computed_name()
    }

    /// Returns the name defined for the device in the Govee App
    pub fn govee_name(&self) -> Option<&str> {
        if let Some(info) = &self.http_device_info {
            return Some(&info.device_name);
        }
        None
    }

    pub fn room_name(&self) -> Option<&str> {
        if let Some(info) = &self.undoc_device_info {
            return info.room_name.as_deref();
        }
        None
    }

    /// compute a name from the SKU and the last couple of bytes from the
    /// device id, similar to the device name that would show up in a BLE
    /// scan, or the default name for the device if not otherwise configured
    /// in the Govee App.
    pub fn computed_name(&self) -> String {
        // The id is usually "XX:XX:XX:XX:XX:XX:XX:XX" but some devices
        // report it without colons, and in lowercase.  Normalize it.
        let mut id = String::new();
        for c in self.id.chars() {
            if c == ':' {
                continue;
            }
            id.push(c.to_ascii_uppercase());
        }

        format!("{}_{}", self.sku, &id[id.len().saturating_sub(4)..])
    }

    pub fn preferred_poll_interval(&self) -> chrono::Duration {
        match self.device_type() {
            // If the kettle is on, read its temperature more frequently
            DeviceType::Kettle => {
                if self.device_state().map(|s| s.on).unwrap_or(false) {
                    chrono::Duration::seconds(60)
                } else {
                    *POLL_INTERVAL
                }
            }
            _ => *POLL_INTERVAL,
        }
    }

    pub fn ip_addr(&self) -> Option<IpAddr> {
        self.lan_device.as_ref().map(|device| device.ip)
    }

    pub fn set_last_polled(&mut self) {
        self.last_polled.replace(Utc::now());
    }

    pub fn set_nightlight_state(&mut self, params: NotifyHumidifierNightlightParams) {
        self.nightlight_state.replace(params);
    }

    pub fn set_target_humidity(&mut self, percent: u8) {
        self.target_humidity_percent.replace(percent);
    }

    pub fn set_humidifier_work_mode_and_param(&mut self, mode: u8, param: u8) {
        self.humidifier_work_mode.replace(mode);
        self.humidifier_param_by_mode.insert(mode, param);
    }

    pub fn set_humidifier_work_mode(&mut self, mode: u8) {
        self.humidifier_work_mode.replace(mode);
    }

    pub fn set_humidifier_param(&mut self, mode: u8, param: u8) {
        self.humidifier_param_by_mode.insert(mode, param);
    }

    /// Whether this device confirms its work mode and gear level over the
    /// IoT feed after a command
    pub fn has_purifier_echo(&self) -> bool {
        PURIFIER_ECHO_SKUS.contains(&self.sku.as_str())
    }

    /// Record a purifier's confirmation of its work mode, and its gear
    /// level when in gear mode. The other modes have no level, so none is
    /// recorded for them, and a level outside the gear range is ignored.
    pub fn set_purifier_echo(&mut self, mode: u8, param: u8, now: DateTime<Utc>) {
        self.set_humidifier_work_mode(mode);
        if mode == PURIFIER_GEAR_MODE && PURIFIER_GEAR_LEVELS.contains(&param) {
            self.set_humidifier_param(PURIFIER_GEAR_MODE, param);
        }
        self.purifier_echo_at.replace(now);
    }

    /// Whether a purifier's last confirmation wins over the Platform API's
    /// state: until a state has been fetched at least `PURIFIER_ECHO_WINDOW`
    /// after it. A state fetched sooner, such as the poll that follows a
    /// command, can still be the old one, and it stays the only one we have
    /// until the next poll, so the clock passing the window is not enough.
    /// Always false for the other models.
    pub fn purifier_echo_wins(&self) -> bool {
        self.has_purifier_echo()
            && self.purifier_echo_at.is_some_and(|at| {
                self.last_http_device_state_update
                    .is_none_or(|fetched| fetched - at < PURIFIER_ECHO_WINDOW)
            })
    }

    /// The work mode that the IoT feed reported, if it is to be preferred
    /// over the Platform API's: always for the models that have no
    /// confirmation, and for a purifier only while its last confirmation
    /// wins.
    pub fn preferred_iot_work_mode(&self) -> Option<u8> {
        if self.has_purifier_echo() && !self.purifier_echo_wins() {
            return None;
        }
        self.humidifier_work_mode
    }

    /// Whether this device reports its state over the IoT feed in the
    /// H7145 layout: night light scene and water tank, but no colour
    pub fn has_h7145_feed(&self) -> bool {
        H7145_FEED_SKUS.contains(&self.sku.as_str())
    }

    /// Whether this device reports its water bucket over the IoT feed
    pub fn has_water_bucket_feed(&self) -> bool {
        WATER_BUCKET_SKUS.contains(&self.sku.as_str())
    }

    pub fn set_reported_nightlight_scene(&mut self, scene: u32) {
        self.reported_nightlight_scene
            .replace((Some(scene), Utc::now()));
        self.cleared_platform_scene.take();
    }

    /// Forget the night light scene, as a colour has been set
    fn clear_reported_nightlight_scene(&mut self) {
        self.cleared_platform_scene = self.platform_nightlight_scene().map(|(v, _)| v);
        self.reported_nightlight_scene.replace((None, Utc::now()));
    }

    /// Whether this device should be asked for a full status over the
    /// IoT feed now. Only the H7145 layout and the water bucket
    /// dehumidifiers: their Platform API state carries no water tank or
    /// bucket (and for the H7145 layout no target humidity), so without
    /// this those are unknown until the device next reports on its own.
    /// Asked once per poll interval, or a minute after a request that
    /// could not be sent.
    pub fn iot_status_request_due(&self, now: DateTime<Utc>) -> bool {
        if !self.has_h7145_feed() && !self.has_water_bucket_feed() {
            return false;
        }
        match self.last_iot_status_request {
            None => true,
            Some((last, true)) => now - last > self.preferred_poll_interval(),
            Some((last, false)) => now - last > chrono::Duration::seconds(60),
        }
    }

    pub fn set_iot_status_requested(&mut self, sent: bool) {
        self.last_iot_status_request.replace((Utc::now(), sent));
    }

    /// Record a target humidity guess, unless the device has already
    /// told us its target
    pub fn guess_target_humidity(&mut self, percent: u8) -> u8 {
        *self.target_humidity_percent.get_or_insert(percent)
    }

    pub fn set_water_tank_flag(&mut self, flag: u8) {
        self.water_tank_flag.replace(flag);
    }

    pub fn water_tank(&self) -> Option<WaterTank> {
        self.water_tank_flag.map(WaterTank::from_flag)
    }

    pub fn set_water_bucket_flag(&mut self, flag: u8) {
        self.water_bucket_flag.replace(flag);
    }

    pub fn water_bucket(&self) -> Option<WaterBucket> {
        self.water_bucket_flag.map(WaterBucket::from_flag)
    }

    /// The starting point for applying an IoT packet to this device:
    /// the last IoT status, or else the most recent state from
    /// any other source.
    pub fn iot_status_basis(&self) -> LanDeviceStatus {
        let mut status = match self.iot_device_status.clone() {
            Some(status) => status,
            None => match self.device_state() {
                Some(state) => LanDeviceStatus {
                    on: state.on,
                    brightness: state.brightness,
                    color: state.color,
                    color_temperature_kelvin: state.kelvin,
                },
                None => LanDeviceStatus::default(),
            },
        };

        if self.has_h7145_feed() {
            // The H7145 feed never carries the night light colour,
            // so keep the colour that the Platform API reported
            // rather than a stale (often black) copy.
            if let Some(http) = self.compute_http_device_state() {
                status.color = http.color;
                status.color_temperature_kelvin = http.kelvin;
            }
        }

        status
    }

    /// The night light scene number, from whichever of the IoT feed
    /// and the Platform API reported it most recently
    fn nightlight_scene_value(&self) -> Option<u32> {
        let http = self.platform_nightlight_scene();

        match (self.reported_nightlight_scene, http) {
            (Some(iot), Some(http)) if iot.1 >= http.1 => iot.0,
            (Some((None, _)), Some(http)) if self.cleared_platform_scene == Some(http.0) => {
                // Still the scene we cleared
                None
            }
            (_, Some(http)) => Some(http.0),
            (Some(iot), None) => iot.0,
            (None, None) => None,
        }
    }

    /// The Platform API's night light scene number, and when it was reported
    fn platform_nightlight_scene(&self) -> Option<(u32, DateTime<Utc>)> {
        self.get_state_capability_by_instance("nightlightScene")
            .and_then(|cap| cap.state.pointer("/value"))
            .and_then(|v| v.as_u64())
            .zip(self.last_http_device_state_update)
            .map(|(v, updated)| (v as u32, updated))
    }

    fn nightlight_scene_options(&self) -> &[crate::platform_api::EnumOption] {
        match self
            .get_capability_by_instance("nightlightScene")
            .and_then(|cap| cap.parameters.as_ref())
        {
            Some(crate::platform_api::DeviceParameters::Enum { options }) => options,
            _ => &[],
        }
    }

    fn nightlight_scene_value_by_name(&self, name: &str) -> Option<u32> {
        self.nightlight_scene_options()
            .iter()
            .find(|opt| opt.name.eq_ignore_ascii_case(name))
            .and_then(|opt| opt.value.as_u64())
            .map(|v| v as u32)
    }

    fn nightlight_scene_name_by_value(&self, value: u32) -> Option<String> {
        self.nightlight_scene_options()
            .iter()
            .find(|opt| opt.value.as_u64() == Some(value as u64))
            .map(|opt| opt.name.to_string())
    }

    /// The scene to report for this device
    fn current_scene(&self) -> Option<String> {
        if self.has_h7145_feed() {
            // This device tells us its scene, so report that
            if let Some(value) = self.nightlight_scene_value() {
                return self.nightlight_scene_name_by_value(value);
            }
        }
        self.active_scene.as_ref().map(|info| info.name.to_string())
    }

    /// Update the LAN device information
    pub fn set_lan_device(&mut self, device: LanDevice) {
        self.lan_device.replace(device);
        self.last_lan_device_update.replace(Utc::now());
    }

    /// Update the LAN device status information
    pub fn set_lan_device_status(&mut self, status: LanDeviceStatus) -> bool {
        let changed = self
            .lan_device_status
            .as_ref()
            .map(|prior| *prior != status)
            .unwrap_or(true);
        self.lan_device_status.replace(status);
        self.last_lan_device_status_update.replace(Utc::now());
        self.clear_scene_if_color_changed();
        changed
    }

    pub fn set_iot_device_status(&mut self, status: LanDeviceStatus) {
        self.iot_device_status.replace(status);
        self.last_iot_device_status_update.replace(Utc::now());
        self.clear_scene_if_color_changed();
    }

    pub fn set_http_device_info(&mut self, info: HttpDeviceInfo) {
        self.http_device_info.replace(info);
        self.last_http_device_update.replace(Utc::now());
    }

    pub fn set_http_device_state(&mut self, state: HttpDeviceState) {
        self.http_device_state.replace(state);
        self.last_http_device_state_update.replace(Utc::now());
        self.clear_scene_if_color_changed();
        if let Some(percent) = self.platform_target_humidity() {
            // The newest report wins: this replaces a guess or an older
            // IoT value, and a later IoT frame replaces this
            self.set_target_humidity(percent);
        }
    }

    /// The target humidity in the Platform API state of a humidifier or
    /// dehumidifier. Some models (H7145, H7148, H7151) report it as "", which
    /// is no value.
    fn platform_target_humidity(&self) -> Option<u8> {
        if !matches!(
            self.device_type(),
            DeviceType::Humidifier | DeviceType::Dehumidifier
        ) {
            return None;
        }
        let cap = self.get_state_capability_by_instance("humidity")?;
        if cap.kind != crate::platform_api::DeviceCapabilityKind::Range {
            return None;
        }
        cap.state
            .pointer("/value")
            .and_then(|v| v.as_u64())
            .filter(|&v| v <= 100)
            .map(|v| v as u8)
    }

    pub fn set_undoc_device_info(
        &mut self,
        entry: crate::undoc_api::DeviceEntry,
        room_name: Option<&str>,
    ) {
        self.undoc_device_info.replace(UndocDeviceInfo {
            entry,
            room_name: room_name.map(|s| s.to_string()),
        });
        self.last_undoc_device_info_update.replace(Utc::now());
        self.clear_scene_if_color_changed();
    }

    pub fn compute_iot_device_state(&self) -> Option<DeviceState> {
        let updated = self.last_iot_device_status_update?;
        let status = self.iot_device_status.as_ref()?;

        Some(DeviceState {
            on: status.on,
            light_on: if self.device_type() == DeviceType::Light {
                Some(status.on)
            } else {
                self.nightlight_state.as_ref().map(|s| s.on)
            },
            online: None,
            brightness: status.brightness,
            color: status.color,
            kelvin: status.color_temperature_kelvin,
            scene: self.current_scene(),
            source: "AWS IoT API",
            updated,
        })
    }

    pub fn compute_lan_device_state(&self) -> Option<DeviceState> {
        let updated = self.last_lan_device_status_update?;
        let status = self.lan_device_status.as_ref()?;

        Some(DeviceState {
            on: status.on,
            light_on: Some(status.on), // assumption: LAN API == light
            online: None,
            brightness: status.brightness,
            color: status.color,
            kelvin: status.color_temperature_kelvin,
            scene: self.current_scene(),
            source: "LAN API",
            updated,
        })
    }

    pub fn compute_http_device_state(&self) -> Option<DeviceState> {
        let updated = self.last_http_device_state_update?;
        let state = self.http_device_state.as_ref()?;

        let mut online = None;
        let mut on = false;
        let mut light_on = None;
        let mut brightness = 0;
        let mut color = DeviceColor::default();
        let mut kelvin = 0;

        #[derive(serde::Deserialize)]
        struct IntegerValueState {
            value: u32,
        }
        #[derive(serde::Deserialize)]
        struct BoolValueState {
            value: bool,
        }

        let light_instance = self.get_light_power_toggle_instance_name();

        for cap in &state.capabilities {
            if let Ok(value) = serde_json::from_value::<IntegerValueState>(cap.state.clone()) {
                if light_instance
                    .map(|inst| inst == cap.instance.as_str())
                    .unwrap_or(false)
                {
                    light_on.replace(value.value != 0);
                }

                match cap.instance.as_str() {
                    "powerSwitch" => {
                        on = value.value != 0;
                    }
                    "colorRgb" => {
                        color = DeviceColor {
                            r: ((value.value >> 16) & 0xff) as u8,
                            g: ((value.value >> 8) & 0xff) as u8,
                            b: (value.value & 0xff) as u8,
                        };
                    }
                    "brightness" => {
                        brightness = value.value as u8;
                    }
                    "colorTemperatureK" => {
                        kelvin = value.value;
                    }
                    _ => {}
                }
            } else if cap.instance == "online" {
                if let Ok(value) = serde_json::from_value::<BoolValueState>(cap.state.clone()) {
                    online.replace(value.value);
                }
            }
        }

        Some(DeviceState {
            on,
            light_on,
            online,
            brightness,
            color,
            kelvin,
            scene: self.current_scene(),
            source: "PLATFORM API",
            updated,
        })
    }

    /// Returns the most recently received state information
    pub fn device_state(&self) -> Option<DeviceState> {
        let mut candidates = vec![];

        if let Some(state) = self.compute_lan_device_state() {
            candidates.push(state);
        }
        if let Some(state) = self.compute_http_device_state() {
            candidates.push(state);
        }
        if let Some(state) = self.compute_iot_device_state() {
            candidates.push(state);
        }

        candidates.sort_by(|a, b| a.updated.cmp(&b.updated));

        candidates.pop()
    }

    /// Records the active scene name
    pub fn set_active_scene(&mut self, scene: Option<&str>) {
        match scene {
            None => {
                self.active_scene.take();
                if self.has_h7145_feed() {
                    // The device reports its scene, so the scene it last
                    // reported would otherwise keep showing
                    self.clear_reported_nightlight_scene();
                }
            }
            Some(scene) => {
                if self.has_h7145_feed() {
                    if let Some(value) = self.nightlight_scene_value_by_name(scene) {
                        // Report it right away; the device's own report
                        // replaces it when it arrives
                        self.set_reported_nightlight_scene(value);
                    }
                }
                let (color, kelvin) = self
                    .device_state()
                    .map(|s| (s.color, s.kelvin))
                    .unwrap_or_default();
                self.active_scene.replace(ActiveSceneInfo {
                    name: scene.to_string(),
                    color,
                    kelvin,
                });
            }
        }
    }

    pub fn clear_scene_if_color_changed(&mut self) {
        if self.has_h7145_feed() {
            // The device reports its scene; the colour says nothing about it
            return;
        }
        if let Some(info) = &self.active_scene {
            let current = self
                .device_state()
                .map(|s| (s.color, s.kelvin))
                .unwrap_or_default();
            let scene_state = (info.color, info.kelvin);
            if current != scene_state {
                log::info!(
                    "Clearing reported scene because current {current:?} != {scene_state:?}"
                );
                self.active_scene.take();
            }
        }
    }

    pub fn device_type(&self) -> DeviceType {
        if let Some(info) = &self.http_device_info {
            info.device_type.clone()
        } else if let Some(q) = resolve_quirk(&self.sku) {
            q.device_type.clone()
        } else {
            DeviceType::Light
        }
    }

    /// Indicate whether we require the platform API data in order
    /// to correctly report the device
    pub fn needs_platform_poll(&self) -> bool {
        if !self.iot_api_supported() {
            return true;
        }

        let device_type = self.device_type();
        match (device_type, self.sku.as_str()) {
            (_, "H7160") => false,
            (DeviceType::Humidifier, _) => true,
            (DeviceType::Light, _) => false,
            (DeviceType::Kettle, _) => true,
            _ => true,
        }
    }

    pub fn pollable_via_lan(&self) -> bool {
        self.lan_device.is_some()
    }

    pub fn pollable_via_iot(&self) -> bool {
        if !self.iot_api_supported() {
            return false;
        }
        let device_type = self.device_type();
        matches!(
            (device_type, self.sku.as_str()),
            (_, "H7160") | (DeviceType::Light, _)
        )
    }

    pub fn avoid_platform_api(&self) -> bool {
        if let Some(quirk) = self.resolve_quirk() {
            if quirk.avoid_platform_api {
                return true;
            }
            if self.lan_device.is_some()
                && !self
                    .http_device_info
                    .as_ref()
                    .map(|info| info.supports_rgb())
                    .unwrap_or(false)
            {
                // Conflicting information:
                // Platform API says that this device isn't
                // a light, but the LAN API support suggests
                // that it is a light!
                // Therefore we will not trust the Platform API
                return true;
            }
        }
        false
    }

    pub fn resolve_quirk(&self) -> Option<Quirk> {
        match resolve_quirk(&self.sku) {
            Some(q) => Some(q.clone()),
            None => {
                // It's an unknown device, but since it showed up via LAN disco,
                // we can assume that it is a light
                if self.lan_device.is_some() {
                    Some(Quirk::light(Cow::Owned(self.sku.to_string()), BULB).with_lan_api())
                } else {
                    None
                }
            }
        }
    }

    pub fn get_capability_by_instance(&self, instance: &str) -> Option<&DeviceCapability> {
        self.http_device_info
            .as_ref()
            .and_then(|info| info.capability_by_instance(instance))
    }

    pub fn get_state_capability_by_instance(
        &self,
        instance: &str,
    ) -> Option<&DeviceCapabilityState> {
        self.http_device_state
            .as_ref()
            .and_then(|info| info.capability_by_instance(instance))
    }

    pub fn get_light_power_toggle_instance_name(&self) -> Option<&'static str> {
        match self.device_type() {
            DeviceType::Light => Some("powerSwitch"),
            _ => {
                // If the device's primary function is not a light,
                // then we need to avoid powering on its other function
                // here.  If it has a nightlight capability, that is
                // probably what we are controlling.
                // We may need to expand this to other power toggles
                // in the future.
                if self
                    .get_capability_by_instance("nightlightToggle")
                    .is_some()
                {
                    Some("nightlightToggle")
                } else {
                    None
                }
            }
        }
    }

    pub fn get_color_temperature_range(&self) -> Option<(u32, u32)> {
        if let Some(quirk) = self.resolve_quirk() {
            return quirk.color_temp_range;
        }

        if self.lan_device.is_some() {
            // LAN API support suggests that it is a light
            return Some((2000, 9000));
        }

        self.http_device_info
            .as_ref()
            .and_then(|info| info.get_color_temperature_range())
    }

    pub fn supports_brightness(&self) -> bool {
        if let Some(quirk) = self.resolve_quirk() {
            return quirk.supports_brightness;
        }

        if self.lan_device.is_some() {
            // LAN API support suggests that it is a light
            return true;
        }

        self.http_device_info
            .as_ref()
            .map(|info| info.supports_brightness())
            .unwrap_or(false)
    }

    pub fn iot_api_supported(&self) -> bool {
        if let Some(quirk) = self.resolve_quirk() {
            return quirk.iot_api_supported;
        }

        false
    }

    pub fn supports_rgb(&self) -> bool {
        if let Some(quirk) = self.resolve_quirk() {
            return quirk.supports_rgb;
        }

        if self.lan_device.is_some() {
            // LAN API support suggests that it is a light
            return true;
        }

        self.http_device_info
            .as_ref()
            .map(|info| info.supports_rgb())
            .unwrap_or(false)
    }

    pub fn is_ble_only_device(&self) -> Option<bool> {
        if let Some(quirk) = self.resolve_quirk() {
            return Some(quirk.ble_only);
        }

        if self.http_device_info.is_some() {
            // truly BLE-only devices are not returned via the Platform API,
            // unless we have a quirk to say otherwise
            return Some(false);
        }

        self.undoc_device_info
            .as_ref()
            .map(|info| info.entry.device_ext.device_settings.wifi_name.is_none())
    }

    pub fn is_controllable(&self) -> bool {
        !matches!(self.is_ble_only_device(), Some(true))
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn name_compute() {
        let device = Device::new("H6000", "AA:BB:CC:DD:EE:FF:42:2A");
        assert_eq!(device.name(), "H6000_422A");

        let device = Device::new("H6127", "cef142b0b354995f");
        assert_eq!(device.name(), "H6127_995F");

        let device = Device::new("H6127", "ce");
        assert_eq!(device.name(), "H6127_CE");
    }

    // A made-up device id; not a real device
    const DEVICE_ID: &str = "AA:BB:CC:DD:EE:FF:00:11";

    fn dehumidifier_info() -> HttpDeviceInfo {
        serde_json::from_value(serde_json::json!({
            "sku": "H7152",
            "device": DEVICE_ID,
            "deviceName": "Test Dehumidifier",
            "type": "devices.types.dehumidifier",
            "capabilities": [
                {
                    "type": "devices.capabilities.range",
                    "instance": "humidity",
                    "parameters": {
                        "dataType": "INTEGER",
                        "unit": "unit.percent",
                        "range": {"min": 30, "max": 80, "precision": 1}
                    }
                }
            ]
        }))
        .unwrap()
    }

    fn humidity_state(sku: &str, value: serde_json::Value) -> HttpDeviceState {
        serde_json::from_value(serde_json::json!({
            "sku": sku,
            "device": DEVICE_ID,
            "capabilities": [
                {
                    "type": "devices.capabilities.work_mode",
                    "instance": "workMode",
                    "state": {"value": {"modeValue": 0, "workMode": 3}}
                },
                {
                    "type": "devices.capabilities.range",
                    "instance": "humidity",
                    "state": {"value": value}
                }
            ]
        }))
        .unwrap()
    }

    #[test]
    fn platform_target_humidity_replaces_guess() {
        let mut device = Device::new("H7152", DEVICE_ID);
        device.set_http_device_info(dehumidifier_info());
        // Before the first poll, Home Assistant gets the minimum as a guess
        assert_eq!(device.guess_target_humidity(30), 30);

        device.set_http_device_state(humidity_state("H7152", serde_json::json!(60)));
        assert_eq!(device.target_humidity_percent, Some(60));
        assert_eq!(device.guess_target_humidity(30), 60);

        device.set_http_device_state(humidity_state("H7152", serde_json::json!(45)));
        assert_eq!(device.target_humidity_percent, Some(45));
    }

    #[test]
    fn platform_empty_target_humidity_is_no_value() {
        // The H7151 reports the target as ""
        let mut device = Device::new("H7151", DEVICE_ID);
        let mut info = dehumidifier_info();
        info.sku = "H7151".to_string();
        device.set_http_device_info(info);
        device.set_http_device_state(humidity_state("H7151", serde_json::json!("")));
        assert_eq!(device.target_humidity_percent, None);
        assert_eq!(device.guess_target_humidity(30), 30);

        // ... and does not wipe a value we already have
        device.set_target_humidity(50);
        device.set_http_device_state(humidity_state("H7151", serde_json::json!("")));
        assert_eq!(device.target_humidity_percent, Some(50));
    }

    #[test]
    fn newest_target_humidity_wins() {
        let mut device = Device::new("H7152", DEVICE_ID);
        device.set_http_device_info(dehumidifier_info());
        device.set_http_device_state(humidity_state("H7152", serde_json::json!(60)));
        // A device report after the poll (as the H7145's IoT frames do)
        device.set_target_humidity(55);
        assert_eq!(device.target_humidity_percent, Some(55));
        // The next poll is newer again
        device.set_http_device_state(humidity_state("H7152", serde_json::json!(60)));
        assert_eq!(device.target_humidity_percent, Some(60));
    }

    #[test]
    fn non_humidifier_humidity_state_ignored() {
        // A device whose type is not a (de)humidifier
        let mut device = Device::new("H5100", DEVICE_ID);
        let mut info = dehumidifier_info();
        info.sku = "H5100".to_string();
        info.device_type = DeviceType::Thermometer;
        device.set_http_device_info(info);
        device.set_http_device_state(humidity_state("H5100", serde_json::json!(60)));
        assert_eq!(device.target_humidity_percent, None);
    }
}
