use crate::hass_mqtt::base::EntityConfig;
use crate::service::hass::HassClient;
use crate::service::state::StateHandle;
use anyhow::Context;
use async_trait::async_trait;
use serde::Serialize;
use std::sync::Arc;

#[async_trait]
pub trait EntityInstance: Send + Sync {
    async fn publish_config(&self, state: &StateHandle, client: &HassClient) -> anyhow::Result<()>;
    async fn notify_state(&self, client: &HassClient) -> anyhow::Result<()>;
}

pub async fn publish_entity_config<T: Serialize>(
    integration: &str,
    state: &StateHandle,
    client: &HassClient,
    base: &EntityConfig,
    config: &T,
) -> anyhow::Result<()> {
    // TODO: remember all published topics for future GC

    let topic = discovery_topic(state, integration, &base.unique_id).await;

    client.publish_obj(topic, config).await
}

/// The Home Assistant discovery topic for an entity's config
pub async fn discovery_topic(state: &StateHandle, integration: &str, unique_id: &str) -> String {
    let disco = state.get_hass_disco_prefix().await;
    format!("{disco}/{integration}/{unique_id}/config")
}

/// An entity that is no longer offered: publishing an empty config to
/// its discovery topic makes Home Assistant remove it
pub struct RemovedEntityConfig {
    integration: &'static str,
    unique_id: String,
}

impl RemovedEntityConfig {
    pub fn new(integration: &'static str, unique_id: String) -> Self {
        Self {
            integration,
            unique_id,
        }
    }
}

#[async_trait]
impl EntityInstance for RemovedEntityConfig {
    async fn publish_config(&self, state: &StateHandle, client: &HassClient) -> anyhow::Result<()> {
        let topic = discovery_topic(state, self.integration, &self.unique_id).await;
        client.publish(topic, "").await
    }

    async fn notify_state(&self, _client: &HassClient) -> anyhow::Result<()> {
        Ok(())
    }
}

#[derive(Default, Clone)]
pub struct EntityList {
    entities: Vec<Arc<dyn EntityInstance + Send + Sync + 'static>>,
}

impl EntityList {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add<E: EntityInstance + Send + Sync + 'static>(&mut self, e: E) {
        self.entities.push(Arc::new(e));
    }

    pub fn len(&self) -> usize {
        self.entities.len()
    }

    pub async fn publish_config(
        &self,
        state: &StateHandle,
        client: &HassClient,
    ) -> anyhow::Result<()> {
        // Allow HASS time to process each entity before registering the next
        let delay = tokio::time::Duration::from_millis(100);
        for e in &self.entities {
            e.publish_config(state, client)
                .await
                .context("EntityList::publish_config")?;
            tokio::time::sleep(delay).await;
        }
        Ok(())
    }

    pub async fn notify_state(&self, client: &HassClient) -> anyhow::Result<()> {
        for e in &self.entities {
            e.notify_state(client)
                .await
                .context("EntityList::notify_state")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::hass_mqtt::number::WorkModeNumber;
    use crate::service::device::Device as ServiceDevice;

    #[test]
    fn removed_number_targets_the_numbers_unique_id() {
        // A made-up device id; not a real device
        let device = ServiceDevice::new("H7152", "AA:BB:CC:DD:EE:FF:00:11");
        let removed =
            RemovedEntityConfig::new("number", WorkModeNumber::unique_id(&device, "Auto"));
        // The same unique id as the Auto number that earlier versions
        // offered, so the empty config lands on its discovery topic
        assert_eq!(removed.integration, "number");
        assert_eq!(removed.unique_id, "gv2mqtt-AABBCCDDEEFF0011-auto-number");
    }
}
