use async_trait::async_trait;
use cloud_hypervisor_client::models::{ConsoleConfig, VmConfig};
use stable_eyre::Result;
use tracing::trace;

use crate::ch_driver::VMInstance;

use super::ConfigTransform;

#[derive(Debug, Clone)]
pub struct ConsoleTransform;

#[async_trait]
impl ConfigTransform for ConsoleTransform {
    #[tracing::instrument(skip(config))]
    async fn transform(&self, vmid: &str, config: &mut VmConfig) -> Result<()> {
        let runtime_path = VMInstance::runtime_dir_for(vmid);
        trace!("Applying ConsoleTransform");
        config.console = Some(ConsoleConfig {
            mode: cloud_hypervisor_client::models::ConsoleMode::Off,
            ..Default::default()
        });
        config.serial = Some(ConsoleConfig {
            mode: cloud_hypervisor_client::models::ConsoleMode::Socket,
            socket: Some(format!("{}/console.sock", runtime_path.display())),
            ..Default::default()
        });

        Ok(())
    }
}
