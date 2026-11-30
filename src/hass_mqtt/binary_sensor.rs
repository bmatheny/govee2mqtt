use crate::hass_mqtt::base::{Device, EntityConfig, Origin};
use crate::hass_mqtt::instance::{publish_entity_config, EntityInstance};
use crate::service::device::Device as ServiceDevice;
use crate::service::hass::{availability_topic, topic_safe_id, HassClient};
use crate::service::state::StateHandle;
use async_trait::async_trait;
use serde::Serialize;

pub const DEVICE_CLASS_PROBLEM: &str = "problem";

/// <https://www.home-assistant.io/integrations/binary_sensor.mqtt>
#[derive(Serialize, Clone, Debug)]
pub struct BinarySensorConfig {
    #[serde(flatten)]
    pub base: EntityConfig,

    pub state_topic: String,
    pub payload_on: &'static str,
    pub payload_off: &'static str,
}

impl BinarySensorConfig {
    pub async fn publish(&self, state: &StateHandle, client: &HassClient) -> anyhow::Result<()> {
        publish_entity_config("binary_sensor", state, client, &self.base, self).await
    }

    pub async fn notify_state(&self, client: &HassClient, on: bool) -> anyhow::Result<()> {
        client
            .publish(
                &self.state_topic,
                if on {
                    self.payload_on
                } else {
                    self.payload_off
                },
            )
            .await
    }
}

/// On when the water tank state is anything but OK
pub struct WaterTankProblem {
    sensor: BinarySensorConfig,
    device_id: String,
    state: StateHandle,
}

impl WaterTankProblem {
    pub fn new(device: &ServiceDevice, state: &StateHandle) -> Self {
        let unique_id = format!(
            "binary-sensor-{id}-gv2mqtt-water-tank-problem",
            id = topic_safe_id(device)
        );

        Self {
            sensor: BinarySensorConfig {
                base: EntityConfig {
                    availability_topic: availability_topic(),
                    name: Some("Water Tank Problem".to_string()),
                    entity_category: None,
                    origin: Origin::default(),
                    device: Device::for_device(device),
                    unique_id: unique_id.clone(),
                    device_class: Some(DEVICE_CLASS_PROBLEM),
                    icon: None,
                },
                state_topic: format!("gv2mqtt/binary_sensor/{unique_id}/state"),
                payload_on: "ON",
                payload_off: "OFF",
            },
            device_id: device.id.to_string(),
            state: state.clone(),
        }
    }
}

#[async_trait]
impl EntityInstance for WaterTankProblem {
    async fn publish_config(&self, state: &StateHandle, client: &HassClient) -> anyhow::Result<()> {
        self.sensor.publish(state, client).await
    }

    async fn notify_state(&self, client: &HassClient) -> anyhow::Result<()> {
        let device = self
            .state
            .device_by_id(&self.device_id)
            .await
            .expect("device to exist");

        if let Some(tank) = device.water_tank() {
            self.sensor.notify_state(client, !tank.is_ok()).await?;
        }
        Ok(())
    }
}

/// On when the water bucket state is anything but OK
pub struct WaterBucketProblem {
    sensor: BinarySensorConfig,
    device_id: String,
    state: StateHandle,
}

impl WaterBucketProblem {
    pub fn new(device: &ServiceDevice, state: &StateHandle) -> Self {
        let unique_id = format!(
            "binary-sensor-{id}-gv2mqtt-water-bucket-problem",
            id = topic_safe_id(device)
        );

        Self {
            sensor: BinarySensorConfig {
                base: EntityConfig {
                    availability_topic: availability_topic(),
                    name: Some("Water Bucket Problem".to_string()),
                    entity_category: None,
                    origin: Origin::default(),
                    device: Device::for_device(device),
                    unique_id: unique_id.clone(),
                    device_class: Some(DEVICE_CLASS_PROBLEM),
                    icon: None,
                },
                state_topic: format!("gv2mqtt/binary_sensor/{unique_id}/state"),
                payload_on: "ON",
                payload_off: "OFF",
            },
            device_id: device.id.to_string(),
            state: state.clone(),
        }
    }
}

#[async_trait]
impl EntityInstance for WaterBucketProblem {
    async fn publish_config(&self, state: &StateHandle, client: &HassClient) -> anyhow::Result<()> {
        self.sensor.publish(state, client).await
    }

    async fn notify_state(&self, client: &HassClient) -> anyhow::Result<()> {
        let device = self
            .state
            .device_by_id(&self.device_id)
            .await
            .expect("device to exist");

        if let Some(bucket) = device.water_bucket() {
            self.sensor.notify_state(client, !bucket.is_ok()).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::hass_mqtt::sensor::{WaterBucketSensor, WaterTankSensor};
    use crate::service::state::State;
    use std::sync::Arc;

    #[test]
    fn water_tank_entity_configs() {
        let state = Arc::new(State::new());
        // A made-up device id; not a real device
        let device = ServiceDevice::new("H7145", "AA:BB:CC:DD:EE:FF:00:11");

        let problem = WaterTankProblem::new(&device, &state);
        let config = serde_json::to_value(&problem.sensor).unwrap();
        assert_eq!(config["device_class"], "problem");
        assert_eq!(config["name"], "Water Tank Problem");
        assert_eq!(
            config["unique_id"],
            "binary-sensor-AABBCCDDEEFF0011-gv2mqtt-water-tank-problem"
        );
        assert_eq!(config["payload_on"], "ON");
        assert_eq!(config["payload_off"], "OFF");

        let tank = WaterTankSensor::new(&device, &state);
        let config = serde_json::to_value(tank.config()).unwrap();
        assert_eq!(config["name"], "Water Tank Status");
        assert_eq!(
            config["unique_id"],
            "sensor-AABBCCDDEEFF0011-gv2mqtt-water-tank"
        );
        assert!(config.get("device_class").is_none());
    }

    #[test]
    fn water_bucket_entity_configs() {
        let state = Arc::new(State::new());
        // A made-up device id; not a real device
        let device = ServiceDevice::new("H7152", "AA:BB:CC:DD:EE:FF:00:11");

        let problem = WaterBucketProblem::new(&device, &state);
        let config = serde_json::to_value(&problem.sensor).unwrap();
        assert_eq!(config["device_class"], "problem");
        assert_eq!(config["name"], "Water Bucket Problem");
        assert_eq!(
            config["unique_id"],
            "binary-sensor-AABBCCDDEEFF0011-gv2mqtt-water-bucket-problem"
        );
        assert_eq!(config["payload_on"], "ON");
        assert_eq!(config["payload_off"], "OFF");

        let bucket = WaterBucketSensor::new(&device, &state);
        let config = serde_json::to_value(bucket.config()).unwrap();
        assert_eq!(config["name"], "Water Bucket Status");
        assert_eq!(
            config["unique_id"],
            "sensor-AABBCCDDEEFF0011-gv2mqtt-water-bucket"
        );
        assert!(config.get("device_class").is_none());
    }
}
