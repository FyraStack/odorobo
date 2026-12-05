use super::{Ownership, StorageDriver, command, wait_for_device};
use async_trait::async_trait;
use serde::Deserialize;
use stable_eyre::{
    Result,
    eyre::{WrapErr, eyre},
};
use std::{path::PathBuf, time::Duration};
use tokio::process::Command;
use tracing::info;
use url::Url;

const CEPH_ID_ENV: &str = "CEPH_ID";
const CEPH_KEYFILE_ENV: &str = "CEPH_KEYFILE";
const CEPH_CLUSTER_ENV: &str = "CEPH_CLUSTER";
const CEPH_CONFIG_ENV: &str = "CEPH_CONFIG";

fn rbd_extra_args() -> Vec<String> {
    let mut args = Vec::new();
    if let Ok(ceph_config) = std::env::var(CEPH_CONFIG_ENV) {
        args.push(format!("--conf={ceph_config}"));
    }
    if let Ok(ceph_id) = std::env::var(CEPH_ID_ENV) {
        args.push(format!("--id={ceph_id}"));
    }
    if let Ok(ceph_key) = std::env::var(CEPH_KEYFILE_ENV) {
        args.push(format!("--keyfile={ceph_key}"));
    }
    if let Ok(ceph_cluster) = std::env::var(CEPH_CLUSTER_ENV) {
        args.push(format!("--cluster={ceph_cluster}"));
    }
    args
}

#[derive(Debug, Deserialize)]
struct MappedDevice {
    pool: String,
    namespace: String,
    name: String,
    snap: String,
    device: String,
}

impl MappedDevice {
    fn rbd_path(&self) -> String {
        let mut path = self.pool.clone();
        for component in [&self.namespace, &self.name] {
            if !component.is_empty() {
                path.push('/');
                path.push_str(component);
            }
        }
        if self.snap != "-" {
            path.push('@');
            path.push_str(&self.snap);
        }
        path
    }
}

async fn mapped_devices() -> Result<Vec<MappedDevice>> {
    let output = command::run(
        Command::new("rbd")
            .args(rbd_extra_args())
            .args(["device", "list", "--format", "json"]),
        "rbd device list",
    )
    .await?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(eyre!("rbd device list failed: {stderr}"));
    }
    parse_device_list(&output.stdout)
}

fn parse_device_list(json: &[u8]) -> Result<Vec<MappedDevice>> {
    serde_json::from_slice(json).wrap_err("Failed to parse rbd device list output")
}

#[derive(Debug, Clone)]
pub struct RbdImage {
    pub pool: String,
    pub image: String,
}

impl RbdImage {
    pub fn rbd_path(&self) -> String {
        format!("{}/{}", self.pool, self.image)
    }

    pub fn device_path(&self) -> PathBuf {
        PathBuf::from(format!("/dev/rbd/{}/{}", self.pool, self.image))
    }

    async fn mapped_device(&self) -> Result<Option<String>> {
        let rbd_path = self.rbd_path();
        Ok(mapped_devices()
            .await?
            .into_iter()
            .find(|device| device.rbd_path() == rbd_path)
            .map(|device| device.device))
    }

    async fn run_device_command(&self, action: &str, timeout: Duration) -> Result<()> {
        let output = command::run_with_timeout(
            Command::new("rbd")
                .args(rbd_extra_args())
                .args(["device", action, "--options", "noudev", "--"])
                .arg(self.rbd_path()),
            &format!("rbd device {action}"),
            timeout,
        )
        .await?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(eyre!("rbd {action} failed: {stderr}"));
        }
        Ok(())
    }

    #[tracing::instrument(skip(self))]
    pub async fn map(&self) -> Result<Ownership> {
        if self.mapped_device().await?.is_some() {
            info!(
                rbd_path = self.rbd_path(),
                "RBD image already mapped, reusing"
            );
            return Ok(Ownership::Borrowed);
        }
        info!(rbd_path = self.rbd_path(), "Mapping RBD image to device");
        self.run_device_command("map", command::RBD_MAP_TIMEOUT)
            .await?;
        Ok(Ownership::Owned)
    }

    #[tracing::instrument(skip(self))]
    pub async fn unmap(&self) -> Result<()> {
        if self.mapped_device().await?.is_none() {
            return Ok(());
        }
        info!(rbd_path = self.rbd_path(), "Unmapping RBD image");
        self.run_device_command("unmap", command::DEFAULT_TIMEOUT)
            .await
    }
}

impl TryFrom<&Url> for RbdImage {
    type Error = stable_eyre::Report;

    fn try_from(uri: &Url) -> Result<Self, Self::Error> {
        let pool = uri
            .host_str()
            .ok_or_else(|| eyre!("RBD URI must have a host (pool name)"))?
            .to_owned();
        let path = uri.path();
        if path.is_empty() || path == "/" {
            return Err(eyre!("RBD URI must have a path (image name)"));
        }
        let image = path.trim_start_matches('/').to_owned();
        Ok(Self { pool, image })
    }
}

pub struct RbdStorage;

#[async_trait]
impl StorageDriver for RbdStorage {
    fn scheme(&self) -> &'static str {
        "rbd"
    }

    fn resource_key(&self, uri: &Url) -> Result<String> {
        Ok(format!("rbd://{}", RbdImage::try_from(uri)?.rbd_path()))
    }

    async fn acquire(&self, uri: &Url) -> Result<Ownership> {
        RbdImage::try_from(uri)?.map().await
    }

    async fn is_attached(&self, uri: &Url) -> Result<bool> {
        Ok(RbdImage::try_from(uri)?.mapped_device().await?.is_some())
    }

    async fn resolve(&self, uri: &Url) -> Result<PathBuf> {
        let image = RbdImage::try_from(uri)?;
        // map() uses `--options noudev`: with udev enabled, the rbd CLI waits
        // for a udev event in its own network namespace, but rbd devices are
        // created in the host's namespace, so that wait never completes in a
        // container. The kernel uevent still reaches the host's udevd, so the
        // stable path appears shortly after the map. Fall back to the kernel
        // device name (e.g. /dev/rbd0) when the host has no ceph udev rule.
        let udev_path = image.device_path();
        if wait_for_device(&udev_path).await {
            return Ok(udev_path);
        }
        let device = image.mapped_device().await?.ok_or_else(|| {
            eyre!(
                "RBD image {} is mapped but no device name was found",
                image.rbd_path()
            )
        })?;
        info!(?device, "udev path not available, using kernel device name");
        Ok(PathBuf::from(device))
    }

    async fn release(&self, uri: &Url) -> Result<()> {
        RbdImage::try_from(uri)?.unmap().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_rbd_image_from_uri() {
        let uri = Url::parse("rbd://my-pool/my-image").unwrap();
        let image = RbdImage::try_from(&uri).unwrap();
        assert_eq!(image.pool, "my-pool");
        assert_eq!(image.image, "my-image");
        assert_eq!(image.rbd_path(), "my-pool/my-image");
        assert_eq!(
            image.device_path(),
            std::path::PathBuf::from("/dev/rbd/my-pool/my-image")
        );
    }

    #[test]
    fn device_list_identity_includes_namespace_and_snapshot() {
        let devices = parse_device_list(
            br#"[
                {"id":"0","pool":"pool","namespace":"","name":"image","snap":"-","device":"/dev/rbd0"},
                {"id":"1","pool":"pool","namespace":"ns","name":"image","snap":"-","device":"/dev/rbd1"},
                {"id":"2","pool":"pool","namespace":"ns","name":"image","snap":"snap","device":"/dev/rbd2"},
                {"id":"3","pool":"pool","namespace":"","name":"image","snap":"snap","device":"/dev/rbd3"}
            ]"#,
        )
        .unwrap();
        let mappings: Vec<_> = devices
            .iter()
            .map(|device| (device.rbd_path(), device.device.as_str()))
            .collect();
        assert_eq!(
            mappings,
            [
                ("pool/image".to_owned(), "/dev/rbd0"),
                ("pool/ns/image".to_owned(), "/dev/rbd1"),
                ("pool/ns/image@snap".to_owned(), "/dev/rbd2"),
                ("pool/image@snap".to_owned(), "/dev/rbd3"),
            ]
        );
    }
}
