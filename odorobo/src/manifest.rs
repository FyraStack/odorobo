//! Stable Odorobo VM intent manifest.
//!
//! This module deliberately does not mirror Cloud Hypervisor's `VmConfig`.
//! The manifest is the provider-neutral desired state exchanged with Odorobo;
//! provider-specific configuration is produced by the driver.

use std::{collections::BTreeMap, collections::BTreeSet, hash::Hasher, path::Path};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize, de::Error as DeError};
use siphasher::sip::SipHasher13;
use thiserror::Error;
use tracing::trace;
use ulid::Ulid;

use crate::ports::PortMapping;

/// Version of the provider-neutral manifest contract.
///
/// This is intentionally independent from the Cloud Hypervisor API version. A
/// driver may translate one manifest version into a different provider API
/// shape, while callers continue to exchange the same Odorobo-level intent.
pub const MANIFEST_VERSION: u32 = 1;

/// Locally administered unicast prefix (`FYR`) of the guest MACs odorobo derives.
pub const FYRA_OUI: [u8; 3] = [0x46, 0x59, 0x52];

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ManifestError {
    #[error("manifest version {0} is unsupported")]
    UnsupportedVersion(u32),
    #[error("metadata must define a non-empty name")]
    EmptyMetadataName,
    #[error("manifest must define at least one vCPU")]
    NoVcpus,
    #[error("max_vcpus ({max}) must be greater than or equal to vcpus ({vcpus})")]
    MaxVcpusLessThanBoot { vcpus: u32, max: u32 },
    #[error("memory must be greater than zero")]
    NoMemory,
    #[error("storage attachment must define a non-empty id")]
    EmptyStorageId,
    #[error(
        "storage attachment {0} must define exactly one usable source (URI or volume reference)"
    )]
    InvalidStorageSource(String),
    #[error("storage attachment {0} has a duplicate id")]
    DuplicateStorageId(String),
    #[error("rootfs must define a non-empty OCI image reference")]
    EmptyRootfsOci,

    #[error("network {0} must define an id")]
    NetworkWithoutId(usize),
    #[error("network {0} joins the uplink and needs a static address")]
    UplinkNicWithoutAddress(usize),
    #[error("network {0} joins the uplink, which requires an OCI rootfs")]
    UplinkNicRequiresRootfs(usize),
    #[error("network {0} joins the uplink and cannot publish ports")]
    UplinkNicWithPorts(usize),
    #[error("network {0} publishes ports, which requires an OCI rootfs")]
    PortForwardingRequiresRootfs(usize),
    #[error("host port {0} is published more than once")]
    DuplicatePublishedPort(u16),
    #[error("cloud-init user-data and meta-data must be supplied together")]
    IncompleteCloudInit,
    #[error("cloud-init user-data and meta-data must both be non-empty")]
    EmptyCloudInitData,
    #[error("vsock requires a non-zero guest CID")]
    InvalidVsockCid,
    #[error("vsock requires a non-empty absolute socket path")]
    InvalidVsockSocket,
    #[error("affinity comparison for key {0} requires exactly one finite numeric value")]
    InvalidAffinityComparison(String),
}

#[derive(Clone, Debug, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct VmManifest {
    /// Version of this manifest's serialized contract, not the hypervisor API.
    pub api_version: u32,
    /// Stable identity used to correlate desired state with runtime reports.
    #[schemars(with = "String")]
    pub id: Ulid,
    /// Control-plane intent that Odorobo should reconcile onto a node.
    pub desired: DesiredState,
    /// Runtime information reported by Odorobo; it must not be treated as input
    /// when calculating the next desired provider configuration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed: Option<ObservedState>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DeserializableVmManifest {
    api_version: u32,
    id: Ulid,
    desired: DesiredState,
    #[serde(default)]
    observed: Option<ObservedState>,
}

impl<'de> Deserialize<'de> for VmManifest {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let manifest = DeserializableVmManifest::deserialize(deserializer)?;
        let manifest = Self {
            api_version: manifest.api_version,
            id: manifest.id,
            desired: manifest.desired,
            observed: manifest.observed,
        };
        manifest.validate().map_err(D::Error::custom)?;
        Ok(manifest)
    }
}

impl VmManifest {
    /// Checks contract-level invariants before a provider-specific conversion.
    ///
    /// Keeping this check before Cloud Hypervisor translation prevents invalid
    /// intent from being hidden by defaults or rejected later as an opaque
    /// provider error.
    pub fn validate(&self) -> Result<(), ManifestError> {
        trace!(
            api_version = self.api_version,
            "validating manifest version"
        );
        if self.api_version != MANIFEST_VERSION {
            return Err(ManifestError::UnsupportedVersion(self.api_version));
        }
        self.desired.validate()
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct DesiredState {
    pub metadata: Metadata,
    pub compute: Compute,
    /// The order of this array determines boot device order.
    #[serde(default)]
    pub storage: Vec<Storage>,
    /// Container root filesystem: an OCI image materialized on the node and
    /// served to the guest over virtiofs. The agent supervises virtiofsd and
    /// boots the microVM kernel with an initramfs whose PID 1 mounts the share
    /// (issues #112/#113). Storage-backed VMs leave this unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rootfs: Option<Rootfs>,
    #[serde(default)]
    pub networks: Vec<Nic>,
    #[serde(default)]
    pub placement: Placement,
    pub boot: Boot,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cloud_init: Option<CloudInit>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vsock: Option<Vsock>,
}

impl DesiredState {
    /// Validates relationships between fields that JSON deserialization alone
    /// cannot express, such as a boot storage attachment needing a writable source.
    fn validate(&self) -> Result<(), ManifestError> {
        trace!(name = %self.metadata.name, "validating metadata");
        if self.metadata.name.trim().is_empty() {
            return Err(ManifestError::EmptyMetadataName);
        }
        self.validate_compute()?;
        self.validate_storage()?;
        self.validate_networks()?;
        trace!(present = self.rootfs.is_some(), "validating rootfs");
        // A virtiofs rootfs needs an image to serve; an empty reference would
        // only fail later at pull time with a worse error.
        if self
            .rootfs
            .as_ref()
            .is_some_and(|rootfs| rootfs.oci.trim().is_empty())
        {
            return Err(ManifestError::EmptyRootfsOci);
        }
        self.validate_affinity()?;
        self.validate_cloud_init()?;
        self.validate_vsock()
    }

    fn validate_compute(&self) -> Result<(), ManifestError> {
        trace!(
            vcpus = self.compute.vcpus,
            memory_bytes = self.compute.memory_bytes,
            "validating compute"
        );
        if self.compute.vcpus == 0 {
            return Err(ManifestError::NoVcpus);
        }
        if let Some(max) = self.compute.max_vcpus
            && max < self.compute.vcpus
        {
            return Err(ManifestError::MaxVcpusLessThanBoot {
                vcpus: self.compute.vcpus,
                max,
            });
        }
        if self.compute.memory_bytes == 0 {
            return Err(ManifestError::NoMemory);
        }
        Ok(())
    }

    fn validate_storage(&self) -> Result<(), ManifestError> {
        trace!(disks = self.storage.len(), "validating storage");
        // A disk source remains abstract here. URI resolution and volume
        // attachment belong to storage backends, so the manifest only checks
        // that the converter has one usable source from which to begin.
        let mut storage_ids = std::collections::HashSet::with_capacity(self.storage.len());
        for storage in &self.storage {
            trace!(
                id = %storage.id,
                uri = storage.uri.is_some(),
                volume = storage.volume_id.is_some(),
                "validating storage attachment"
            );
            if storage.id.trim().is_empty() {
                return Err(ManifestError::EmptyStorageId);
            }
            if !storage_ids.insert(&storage.id) {
                return Err(ManifestError::DuplicateStorageId(storage.id.clone()));
            }
            if storage
                .uri
                .as_deref()
                .is_some_and(|uri| uri.trim().is_empty())
                || storage.uri.is_some() == storage.volume_id.is_some()
            {
                return Err(ManifestError::InvalidStorageSource(storage.id.clone()));
            }
        }
        Ok(())
    }

    fn validate_affinity(&self) -> Result<(), ManifestError> {
        trace!(rules = self.placement.affinity.len(), "validating affinity");
        for (index, rule) in self.placement.affinity.iter().enumerate() {
            trace!(
                index,
                strictness = ?rule.strictness,
                requirements = rule.requirements.len(),
                "validating affinity rule"
            );
            for requirement in &rule.requirements {
                trace!(
                    key = %requirement.key,
                    operator = ?requirement.operator,
                    values = ?requirement.values,
                    "validating affinity requirement"
                );
                let valid_comparison = match requirement.values.as_slice() {
                    [value] => value.parse::<f64>().is_ok_and(f64::is_finite),
                    _ => false,
                };
                if matches!(requirement.operator, Operator::Lt | Operator::Gt) && !valid_comparison
                {
                    return Err(ManifestError::InvalidAffinityComparison(
                        requirement.key.clone(),
                    ));
                }
            }
        }
        Ok(())
    }

    fn validate_cloud_init(&self) -> Result<(), ManifestError> {
        trace!(present = self.cloud_init.is_some(), "validating cloud-init");
        // NoCloud treats user-data and meta-data as one instance-data set.
        // Accepting only half of it would produce a provider configuration that
        // looks valid but can fail during guest initialization.
        if let Some(cloud) = &self.cloud_init {
            if cloud.user_data.is_some() != cloud.meta_data.is_some()
                || (cloud.user_data.is_none() && cloud.meta_data.is_none())
            {
                return Err(ManifestError::IncompleteCloudInit);
            }
            if cloud
                .user_data
                .as_deref()
                .is_some_and(|data| data.trim().is_empty())
                || cloud
                    .meta_data
                    .as_deref()
                    .is_some_and(|data| data.trim().is_empty())
            {
                return Err(ManifestError::EmptyCloudInitData);
            }
        }
        Ok(())
    }

    #[tracing::instrument(level = "debug", skip(self), fields(vsock = self.vsock.is_some()))]
    fn validate_vsock(&self) -> Result<(), ManifestError> {
        trace!(present = self.vsock.is_some(), "validating vsock");
        if let Some(vsock) = &self.vsock {
            if vsock.guest_cid == 0 {
                return Err(ManifestError::InvalidVsockCid);
            }
            if vsock.socket.trim().is_empty() || !Path::new(&vsock.socket).is_absolute() {
                return Err(ManifestError::InvalidVsockSocket);
            }
        }
        Ok(())
    }

    #[tracing::instrument(level = "debug", skip(self), fields(networks = self.networks.len()))]
    fn validate_networks(&self) -> Result<(), ManifestError> {
        trace!(networks = self.networks.len(), "validating networks");
        let mut published_ports = BTreeSet::new();
        for (index, nic) in self.networks.iter().enumerate() {
            trace!(
                index,
                id = %nic.id,
                ports = nic.ports.len(),
                mac = nic.mac_address.is_some(),
                "validating network"
            );
            if nic.id.trim().is_empty() {
                return Err(ManifestError::NetworkWithoutId(index));
            }
            if nic.uplink {
                if nic.address.is_none() {
                    return Err(ManifestError::UplinkNicWithoutAddress(index));
                }
                if self.rootfs.is_none() {
                    return Err(ManifestError::UplinkNicRequiresRootfs(index));
                }
                if !nic.ports.is_empty() {
                    return Err(ManifestError::UplinkNicWithPorts(index));
                }
                continue;
            }
            if nic.ports.is_empty() {
                continue;
            }
            if self.rootfs.is_none() {
                return Err(ManifestError::PortForwardingRequiresRootfs(index));
            }
            for port in &nic.ports {
                if !published_ports.insert((port.protocol, port.host)) {
                    return Err(ManifestError::DuplicatePublishedPort(port.host));
                }
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Metadata {
    pub name: String,
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    #[serde(default)]
    pub annotations: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Compute {
    pub vcpus: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_vcpus: Option<u32>,
    pub memory_bytes: u64,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Storage {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uri: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Option<String>")]
    pub volume_id: Option<Ulid>,
    #[serde(default)]
    pub read_only: bool,
}

/// OCI image used as the guest root filesystem over virtiofs.
/// The immutable composefs base is shared; all writable state is private per VM.
#[derive(Clone, Debug, Default, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Rootfs {
    /// OCI image reference understood by `skopeo copy`.
    pub oci: String,
    /// Write and lifecycle policy for this VM's root filesystem.
    #[serde(default)]
    pub mode: RootfsMode,
    /// Attach the workload's stdin to the VM's workload console. Off by
    /// default: a container that probes stdin for interactivity sees it
    /// closed, which is what non-interactive workloads expect.
    #[serde(default)]
    pub stdin: bool,
    /// Replace the image's entrypoint for this VM. An empty list clears it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entrypoint: Option<Vec<String>>,
    /// Replace the image's command for this VM. An empty list clears it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cmd: Option<Vec<String>>,
}

impl<'de> Deserialize<'de> for Rootfs {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        fn deserialize_mode<'de, D>(deserializer: D) -> Result<Option<RootfsMode>, D::Error>
        where
            D: serde::Deserializer<'de>,
        {
            RootfsMode::deserialize(deserializer).map(Some)
        }
        fn deserialize_read_only<'de, D>(deserializer: D) -> Result<Option<bool>, D::Error>
        where
            D: serde::Deserializer<'de>,
        {
            bool::deserialize(deserializer).map(Some)
        }

        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct WireRootfs {
            oci: String,
            #[serde(default, deserialize_with = "deserialize_mode")]
            mode: Option<RootfsMode>,
            #[serde(default, deserialize_with = "deserialize_read_only")]
            read_only: Option<bool>,
            #[serde(default)]
            stdin: bool,
            #[serde(default)]
            entrypoint: Option<Vec<String>>,
            #[serde(default)]
            cmd: Option<Vec<String>>,
        }

        let wire = WireRootfs::deserialize(deserializer)?;
        let mode = match (wire.mode, wire.read_only) {
            (Some(_), Some(_)) => {
                return Err(D::Error::custom(
                    "rootfs cannot specify both mode and legacy read_only",
                ));
            }
            (Some(mode), None) => mode,
            (None, Some(true)) => RootfsMode::ReadOnly,
            (None, Some(false)) => RootfsMode::Ephemeral,
            (None, None) => RootfsMode::default(),
        };
        Ok(Self {
            oci: wire.oci,
            mode,
            stdin: wire.stdin,
            entrypoint: wire.entrypoint,
            cmd: wire.cmd,
        })
    }
}

/// Root filesystem write policy. Omitted mode defaults to an ephemeral writable overlay.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RootfsMode {
    /// Read-only image root with bounded writable scratch mounts.
    ReadOnly,
    /// Private writable upper removed when the VM is stopped (default).
    #[default]
    Ephemeral,
    /// Private writable upper retained across stop/restart until explicit deletion.
    Persistent,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Nic {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mac_address: Option<String>,
    /// Static guest address for routed networks; allocated by the control plane.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Option<String>")]
    pub address: Option<std::net::Ipv4Addr>,
    /// Published ports for OCI-mode VMs, in `<host>:<guest>[/udp]` form.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(with = "Vec<String>")]
    pub ports: Vec<PortMapping>,
    /// Attaches this NIC to the node's public uplink instead of a network.
    #[serde(default)]
    pub uplink: bool,
}

impl Nic {
    /// Returns the requested guest MAC, else a stable one derived from the VM and network ids.
    #[must_use]
    pub fn mac(&self, vmid: Ulid) -> String {
        self.mac_address
            .clone()
            .unwrap_or_else(|| derived_mac(vmid, &self.id))
    }
}

fn derived_mac(vmid: Ulid, network_id: &str) -> String {
    // Explicit bytes, not `Hash`: the fixed-width VM id keeps the input prefix-free.
    let mut hasher = SipHasher13::new();
    hasher.write(&vmid.to_bytes());
    hasher.write(network_id.as_bytes());
    let digest = hasher.finish().to_le_bytes();
    let mut mac = [0_u8; 6];
    mac[..3].copy_from_slice(&FYRA_OUI);
    mac[3..].copy_from_slice(&digest[..3]);
    mac.map(|byte| format!("{byte:02x}")).join(":")
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Placement {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
    #[serde(default)]
    pub required_labels: BTreeMap<String, String>,
    #[serde(default)]
    pub affinity: Vec<AffinityRule>,
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct AffinityRule {
    pub strictness: AffinityStrictness,
    pub affinity_type: AffinityType,
    /// If true, the outcome of the requirements is inverted.
    #[serde(default)]
    pub inverse: bool,
    pub requirements: Vec<AffinityRequirement>,
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AffinityStrictness {
    Required,
    Preferred { weight: i64 },
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AffinityType {
    VirtualMachine,
    Agent,
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct AffinityRequirement {
    pub key: String,
    pub table: MetadataTable,
    pub operator: Operator,
    pub values: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MetadataTable {
    Label,
    Annotation,
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Operator {
    In,
    NotIn,
    Lt,
    Gt,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Boot {
    #[serde(default)]
    pub start: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub firmware: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kernel: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initramfs: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cmdline: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CloudInit {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_data: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meta_data: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Vsock {
    pub guest_cid: u32,
    pub socket: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ObservedState {
    /// Odorobo's normalized view of the VM lifecycle.
    pub status: ObservedStatus,
    /// Node currently hosting the VM, which can differ from desired placement
    /// while scheduling or migration is in progress.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
    /// Optional provider state retained for diagnostics, not reconciliation
    /// input. Consumers should not depend on this string's provider format.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cloud_hypervisor_state: Option<String>,
    /// Actionable failure detail when the observed status is `error`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ObservedStatus {
    #[default]
    Unknown,
    Pending,
    Running,
    Stopped,
    Error,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn minimal_manifest() -> VmManifest {
        serde_json::from_str(include_str!("../../docs/fixtures/manifest/minimal.json"))
            .expect("minimal fixture is valid")
    }

    #[test]
    fn fixture_round_trips() {
        let fixtures = [
            include_str!("../../docs/fixtures/manifest/minimal.json"),
            include_str!("../../docs/fixtures/manifest/storage-backed.json"),
            include_str!("../../docs/fixtures/manifest/networked.json"),
            include_str!("../../docs/fixtures/manifest/cloud-init.json"),
            include_str!("../../docs/fixtures/manifest/vsock.json"),
            include_str!("../../docs/fixtures/manifest/oci-rootfs.json"),
        ];

        for json in fixtures {
            let manifest: VmManifest = serde_json::from_str(json).expect("valid fixture");
            manifest.validate().expect("valid manifest");
            let encoded = serde_json::to_string(&manifest).expect("serializable manifest");
            let decoded: VmManifest = serde_json::from_str(&encoded).expect("round trip");
            assert_eq!(manifest, decoded);
        }
    }

    #[test]
    fn rejects_unknown_fields() {
        let json = r#"{
            "api_version": 1,
            "id": "01J00000000000000000000000",
            "desired": {
                "metadata": { "name": "vm" },
                "compute": { "vcpus": 1, "memory_bytes": 1 },
                "boot": { "start": false },
                "unexpected": true
            }
        }"#;
        serde_json::from_str::<VmManifest>(json).unwrap_err();
    }

    #[test]
    fn rejects_unsupported_version_during_validation_and_deserialization() {
        let mut manifest = minimal_manifest();
        manifest.api_version = MANIFEST_VERSION + 1;
        assert_eq!(
            manifest.validate(),
            Err(ManifestError::UnsupportedVersion(MANIFEST_VERSION + 1))
        );

        let json = include_str!("../../docs/fixtures/manifest/minimal.json")
            .replace("\"api_version\": 1", "\"api_version\": 2");
        serde_json::from_str::<VmManifest>(&json).expect_err("unsupported version must reject");
    }

    #[test]
    fn generated_schema_describes_manifest_shape() {
        let schema = schemars::schema_for!(VmManifest);
        let schema = serde_json::to_value(schema).expect("schema is serializable");
        let properties = schema
            .get("properties")
            .and_then(serde_json::Value::as_object)
            .expect("manifest schema has properties");

        for field in ["api_version", "id", "desired", "observed"] {
            assert!(
                properties.contains_key(field),
                "missing schema field {field}"
            );
        }
        assert_eq!(properties["id"]["type"], "string");
    }

    #[test]
    fn validates_compute_boundaries() {
        let mut manifest = minimal_manifest();
        manifest.desired.compute.max_vcpus = Some(manifest.desired.compute.vcpus);
        assert_eq!(manifest.validate(), Ok(()));

        manifest.desired.compute.vcpus = 0;
        assert_eq!(manifest.validate(), Err(ManifestError::NoVcpus));

        manifest.desired.compute.vcpus = 1;
        manifest.desired.compute.max_vcpus = Some(0);
        assert!(matches!(
            manifest.validate(),
            Err(ManifestError::MaxVcpusLessThanBoot { .. })
        ));

        manifest.desired.compute.max_vcpus = None;
        manifest.desired.compute.memory_bytes = 0;
        assert_eq!(manifest.validate(), Err(ManifestError::NoMemory));

        let invalid_json = include_str!("../../docs/fixtures/manifest/minimal.json")
            .replace("\"vcpus\": 1", "\"vcpus\": 0");
        serde_json::from_str::<VmManifest>(&invalid_json)
            .expect_err("zero vCPUs must reject during deserialization");
    }

    #[test]
    fn accepts_valid_storage_variants() {
        let mut manifest = minimal_manifest();
        manifest.desired.storage.push(Storage {
            id: "volume".to_owned(),
            volume_id: Some(Ulid::generate()),
            read_only: true,
            ..Default::default()
        });
        assert_eq!(manifest.validate(), Ok(()));
    }

    #[test]
    fn rejects_invalid_storage() {
        let mut manifest = minimal_manifest();
        manifest.desired.storage.push(Storage {
            id: "missing-source".to_owned(),
            ..Default::default()
        });
        assert!(matches!(
            manifest.validate(),
            Err(ManifestError::InvalidStorageSource(_))
        ));

        manifest.desired.storage.clear();
        manifest.desired.storage.push(Storage {
            id: "invalid".to_owned(),
            uri: Some("file:///disk.img".to_owned()),
            volume_id: Some(Ulid::generate()),
            ..Default::default()
        });
        assert!(matches!(
            manifest.validate(),
            Err(ManifestError::InvalidStorageSource(_))
        ));

        manifest.desired.storage.clear();
        manifest.desired.storage.push(Storage {
            id: "root".to_owned(),
            uri: Some("  ".to_owned()),
            ..Default::default()
        });
        assert!(matches!(
            manifest.validate(),
            Err(ManifestError::InvalidStorageSource(_))
        ));

        manifest.desired.storage[0].uri = Some("file:///disk.img".to_owned());
        manifest.desired.storage.push(Storage {
            id: "root".to_owned(),
            uri: Some("file:///other.img".to_owned()),
            ..Default::default()
        });
        assert!(matches!(
            manifest.validate(),
            Err(ManifestError::DuplicateStorageId(_))
        ));

        manifest.desired.storage.clear();
        manifest.desired.storage.push(Storage {
            id: "  ".to_owned(),
            uri: Some("file:///disk.img".to_owned()),
            ..Default::default()
        });
        assert!(matches!(
            manifest.validate(),
            Err(ManifestError::EmptyStorageId)
        ));
    }

    #[test]
    fn accepts_and_rejects_oci_rootfs() {
        let mut manifest = minimal_manifest();
        manifest.desired.rootfs = Some(crate::manifest::Rootfs {
            oci: "docker://registry.fedoraproject.org/fedora:latest".to_owned(),
            mode: RootfsMode::ReadOnly,
            stdin: false,
            entrypoint: None,
            cmd: None,
        });
        assert_eq!(manifest.validate(), Ok(()));

        manifest.desired.rootfs = Some(crate::manifest::Rootfs {
            oci: "   ".to_owned(),
            mode: RootfsMode::Ephemeral,
            stdin: false,
            entrypoint: None,
            cmd: None,
        });
        assert_eq!(manifest.validate(), Err(ManifestError::EmptyRootfsOci));

        let fixture = include_str!("../../docs/fixtures/manifest/oci-rootfs.json");
        let manifest: VmManifest =
            serde_json::from_str(fixture).expect("oci-rootfs fixture is valid");
        assert_eq!(manifest.validate(), Ok(()));
        assert_eq!(manifest.desired.rootfs.unwrap().mode, RootfsMode::ReadOnly);
        let omitted = fixture.replace(",\n      \"mode\": \"read_only\"", "");
        let omitted: VmManifest = serde_json::from_str(&omitted).expect("mode defaults");
        assert_eq!(omitted.desired.rootfs.unwrap().mode, RootfsMode::Ephemeral);
        let legacy = fixture.replace("\"mode\": \"read_only\"", "\"read_only\": true");
        let legacy: VmManifest = serde_json::from_str(&legacy).expect("legacy read_only accepted");
        assert_eq!(legacy.desired.rootfs.unwrap().mode, RootfsMode::ReadOnly);
        let legacy = fixture.replace("\"mode\": \"read_only\"", "\"read_only\": false");
        let legacy: VmManifest = serde_json::from_str(&legacy).expect("legacy false accepted");
        let encoded = serde_json::to_value(&legacy).expect("canonical serialize");
        assert_eq!(encoded["desired"]["rootfs"]["mode"], "ephemeral");
        assert!(encoded["desired"]["rootfs"].get("read_only").is_none());
        let conflict = fixture.replace(
            "\"mode\": \"read_only\"",
            "\"mode\": \"read_only\", \"read_only\": true",
        );
        serde_json::from_str::<VmManifest>(&conflict)
            .expect_err("conflicting rootfs fields reject");
        let null_mode = fixture.replace("\"mode\": \"read_only\"", "\"mode\": null");
        serde_json::from_str::<VmManifest>(&null_mode).expect_err("null is not an omitted mode");
        let null_legacy = fixture.replace("\"mode\": \"read_only\"", "\"read_only\": null");
        serde_json::from_str::<VmManifest>(&null_legacy).expect_err("legacy field must be boolean");
        let bad = fixture.replace(
            "\"mode\": \"read_only\"",
            "\"mode\": \"read_only\",\n      \"backend\": \"dir\"",
        );
        serde_json::from_str::<VmManifest>(&bad).expect_err("unknown rootfs fields must reject");
    }

    #[test]
    fn rejects_invalid_vsock_and_metadata() {
        let mut manifest = minimal_manifest();
        manifest.desired.vsock = Some(Vsock {
            guest_cid: 42,
            socket: "/run/odorobo/vsock.sock".to_owned(),
        });
        assert_eq!(manifest.validate(), Ok(()));

        manifest
            .desired
            .vsock
            .as_mut()
            .expect("vsock exists")
            .guest_cid = 0;
        assert_eq!(manifest.validate(), Err(ManifestError::InvalidVsockCid));

        let vsock = manifest.desired.vsock.as_mut().expect("vsock exists");
        vsock.guest_cid = 42;
        vsock.socket = "  ".to_owned();
        assert_eq!(manifest.validate(), Err(ManifestError::InvalidVsockSocket));

        manifest
            .desired
            .vsock
            .as_mut()
            .expect("vsock exists")
            .socket = "relative.sock".to_owned();
        assert_eq!(manifest.validate(), Err(ManifestError::InvalidVsockSocket));

        manifest.desired.vsock = None;
        manifest.desired.metadata.name = "  ".to_owned();
        assert!(matches!(
            manifest.validate(),
            Err(ManifestError::EmptyMetadataName)
        ));
    }

    #[test]
    fn validates_published_ports() {
        let mut manifest = minimal_manifest();
        manifest.desired.networks.push(Nic {
            id: "private".to_owned(),
            mac_address: Some("02:00:00:00:00:01".to_owned()),
            address: None,
            ports: vec!["8080:80".parse().expect("valid mapping")],
            uplink: false,
        });
        assert_eq!(
            manifest.validate(),
            Err(ManifestError::PortForwardingRequiresRootfs(0))
        );

        manifest.desired.rootfs = Some(crate::manifest::Rootfs {
            oci: "docker://registry.fedoraproject.org/fedora:latest".to_owned(),
            mode: RootfsMode::ReadOnly,
            stdin: false,
            entrypoint: None,
            cmd: None,
        });
        assert_eq!(manifest.validate(), Ok(()));

        manifest.desired.networks[0]
            .ports
            .push("8080:80/udp".parse().expect("valid mapping"));
        assert_eq!(manifest.validate(), Ok(()));

        manifest.desired.networks[0]
            .ports
            .push("8080:81/tcp".parse().expect("valid mapping"));
        assert_eq!(
            manifest.validate(),
            Err(ManifestError::DuplicatePublishedPort(8080))
        );

        manifest.desired.networks[0].ports.clear();
        manifest.desired.networks[0].mac_address = None;
        manifest.desired.networks[0]
            .ports
            .push("8080:80".parse().expect("valid mapping"));
        assert_eq!(manifest.validate(), Ok(()));
    }

    #[test]
    fn validates_uplink_nics() {
        let mut manifest = minimal_manifest();
        manifest.desired.networks.push(Nic {
            id: "public".to_owned(),
            address: Some("144.225.80.11".parse().expect("valid address")),
            uplink: true,
            ..Default::default()
        });
        assert_eq!(
            manifest.validate(),
            Err(ManifestError::UplinkNicRequiresRootfs(0))
        );

        manifest.desired.rootfs = Some(crate::manifest::Rootfs {
            oci: "docker://registry.fedoraproject.org/fedora:latest".to_owned(),
            mode: RootfsMode::ReadOnly,
            stdin: false,
            entrypoint: None,
            cmd: None,
        });
        assert_eq!(manifest.validate(), Ok(()));

        manifest.desired.networks[0]
            .ports
            .push("8080:80".parse().expect("valid mapping"));
        assert_eq!(
            manifest.validate(),
            Err(ManifestError::UplinkNicWithPorts(0))
        );

        manifest.desired.networks[0].ports.clear();
        manifest.desired.networks[0].address = None;
        assert_eq!(
            manifest.validate(),
            Err(ManifestError::UplinkNicWithoutAddress(0))
        );
    }

    #[test]
    fn nic_without_a_mac_gets_a_stable_locally_administered_one() {
        let vmid = Ulid::from_string("01ARZ3NDEKTSV4RRFFQ69G5FAV").expect("valid ulid");
        let other_vmid = Ulid::from_string("01KPB9AMVWXC2D1PF4W6E7MHWT").expect("valid ulid");
        let nic = |id: &str| Nic {
            id: id.to_owned(),
            ..Default::default()
        };

        let mac = nic("vmnet1").mac(vmid);
        assert_eq!(mac, nic("vmnet1").mac(vmid));
        assert!(mac.starts_with("46:59:52:"));
        assert_eq!(mac.len(), 17);
        assert_ne!(mac, nic("vmnet2").mac(vmid));
        assert_ne!(mac, nic("vmnet1").mac(other_vmid));

        let requested = Nic {
            mac_address: Some("02:00:00:00:00:01".to_owned()),
            ..nic("vmnet1")
        };
        assert_eq!(requested.mac(vmid), "02:00:00:00:00:01");
    }

    #[test]
    fn rejects_invalid_network_and_cloud_init() {
        let mut manifest = minimal_manifest();
        manifest.desired.networks.push(Nic {
            id: "  ".to_owned(),
            ..Default::default()
        });
        assert!(matches!(
            manifest.validate(),
            Err(ManifestError::NetworkWithoutId(0))
        ));

        manifest.desired.networks.clear();
        for cloud_init in [
            CloudInit::default(),
            CloudInit {
                user_data: Some("#cloud-config".to_owned()),
                meta_data: None,
            },
            CloudInit {
                user_data: None,
                meta_data: Some("instance-id: vm".to_owned()),
            },
        ] {
            manifest.desired.cloud_init = Some(cloud_init);
            assert_eq!(manifest.validate(), Err(ManifestError::IncompleteCloudInit));
        }

        for cloud_init in [
            CloudInit {
                user_data: Some("  ".to_owned()),
                meta_data: Some("instance-id: vm".to_owned()),
            },
            CloudInit {
                user_data: Some("#cloud-config".to_owned()),
                meta_data: Some("  ".to_owned()),
            },
        ] {
            manifest.desired.cloud_init = Some(cloud_init);
            assert_eq!(manifest.validate(), Err(ManifestError::EmptyCloudInitData));
        }
    }

    #[test]
    fn rejects_unknown_fields_at_multiple_levels() {
        let fixture = include_str!("../../docs/fixtures/manifest/minimal.json");
        for json in [
            fixture.replace(
                "\"api_version\": 1,",
                "\"api_version\": 1, \"extra\": true,",
            ),
            fixture.replace(
                "\"name\": \"minimal\"",
                "\"name\": \"minimal\", \"extra\": true",
            ),
            fixture.replace("\"start\": false", "\"start\": false, \"extra\": true"),
        ] {
            serde_json::from_str::<VmManifest>(&json)
                .expect_err("unknown fields must reject at every contract level");
        }
    }

    #[test]
    fn rejects_invalid_affinity_comparisons() {
        let mut manifest = minimal_manifest();
        for values in [
            Vec::new(),
            vec!["1".to_owned(), "2".to_owned()],
            vec!["not-a-number".to_owned()],
            vec!["NaN".to_owned()],
        ] {
            manifest.desired.placement.affinity = vec![AffinityRule {
                strictness: AffinityStrictness::Required,
                affinity_type: AffinityType::Agent,
                inverse: false,
                requirements: vec![AffinityRequirement {
                    key: "capacity".to_owned(),
                    table: MetadataTable::Annotation,
                    operator: Operator::Gt,
                    values,
                }],
            }];
            assert_eq!(
                manifest.validate(),
                Err(ManifestError::InvalidAffinityComparison(
                    "capacity".to_owned()
                ))
            );
        }
    }

    #[test]
    fn serializes_affinity() {
        let mut manifest = minimal_manifest();
        manifest.desired.placement.affinity.push(AffinityRule {
            strictness: AffinityStrictness::Preferred { weight: 10 },
            affinity_type: AffinityType::VirtualMachine,
            inverse: true,
            requirements: vec![AffinityRequirement {
                key: "tier".to_owned(),
                table: MetadataTable::Label,
                operator: Operator::In,
                values: vec!["batch".to_owned()],
            }],
        });
        let encoded = serde_json::to_string(&manifest).expect("affinity is serializable");
        assert!(encoded.contains("preferred"));
        assert!(encoded.contains("virtual_machine"));
        assert!(encoded.contains("\"inverse\":true"));
    }
}
