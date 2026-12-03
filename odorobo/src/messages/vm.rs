//! VM-related messages

use std::time::Duration;

use kameo::prelude::*;

use serde::{Deserialize, Serialize};
use ulid::Ulid;

// has to cover the ~31s CH socket wait plus VM create and boot
pub const VM_CREATE_REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
pub const VM_STOP_TIMEOUT: Duration = Duration::from_secs(45);
pub const VM_STOP_REQUEST_TIMEOUT: Duration =
    VM_STOP_TIMEOUT.saturating_add(Duration::from_secs(15));

use crate::cluster_state::PlacementRecord;
use crate::manifest::VmManifest;

/// Message to create a new VM
///
/// The message carries provider-neutral VM intent. The destination agent
/// translates it into Cloud Hypervisor configuration locally.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct CreateVM {
    /// the ULID of the VM to create
    pub vmid: Ulid,
    /// Provider-neutral VM intent. Cloud Hypervisor conversion happens in the
    /// Cloud Hypervisor driver on the destination agent.
    pub config: VmManifest,
    #[serde(default)]
    pub placement: Option<PlacementRecord>,
}

#[derive(Serialize, Deserialize, Reply, Debug)]
pub struct CreateVMReply {
    pub config: Option<VmManifest>,
    pub actor_id: Option<ActorId>,
    pub error: Option<CreateVMError>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct CreateVMError {
    pub message: String,
    pub runtime_absent: bool,
}

impl CreateVMReply {
    #[must_use]
    pub fn rejected<M: Into<String>>(message: M, runtime_absent: bool) -> Self {
        Self {
            config: None,
            actor_id: None,
            error: Some(CreateVMError {
                message: message.into(),
                runtime_absent,
            }),
        }
    }
}

/// Message to delete a VM's config from the agent, shutting it down
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct CloudHypervisorDeleteVMConfig {
    pub vmid: Ulid,
}

/// Message to migrate a VM to a destination
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct MigrateVMSend {
    pub vmid: Ulid,
    pub target: String,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct MigrateVMReceive {
    pub vmid: Ulid,
    pub config: VmManifest,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct PrepMigration {
    pub vmid: Ulid,
    pub config: VmManifest,
}

/// Reply to a migration receive request. A non-empty `error` means no valid
/// receive operation was started and `listening_address` is empty.
#[derive(Serialize, Deserialize, Debug, Clone, Reply)]
pub struct MigrateVMReceiveReply {
    /// Address the source should connect to when migration receive started.
    pub listening_address: String,
    /// Structured operation failure returned without panicking the VM actor.
    pub error: Option<String>,
}

/// Message to delete a VM
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct DeleteVM {
    pub vmid: Ulid,
    #[serde(default)]
    pub placement: Option<PlacementRecord>,
    // finalize even if the owner agent is gone. the operator is vouching that
    // the node is dead, bc a partitioned node could keep running the VM.
    #[serde(default)]
    pub force: bool,
}

#[derive(Serialize, Deserialize, Reply, Debug, Clone)]
pub struct DeleteVMReply {
    pub error: Option<String>,
}

// there's no stopped state yet, so this drops the durable records just like
// DeleteVM and bringing the VM back means creating it again
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct ShutdownVM {
    pub vmid: Ulid,
    #[serde(default)]
    pub placement: Option<PlacementRecord>,
}

#[derive(Serialize, Deserialize, Reply, Debug, Clone)]
pub struct ShutdownVMReply {
    pub error: Option<String>,
}

/// List VMs on an agent
#[derive(Serialize, Deserialize, Debug)]
pub struct AgentListVMs;

#[derive(Serialize, Deserialize, Reply, Debug)]
pub struct AgentListVMsReply {
    // list VMs
    pub vms: Vec<Ulid>,
}

/// Get VM info
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct GetVMInfo {
    pub vmid: Option<Ulid>,
}

#[derive(Serialize, Deserialize, Reply, Debug, Clone)]
pub struct GetVMInfoReply {
    pub vmid: Ulid,
    pub config: Option<VmManifest>,
}

/// Lightweight VM liveness check used by the scheduler heartbeat.
#[derive(Serialize, Deserialize, Debug)]
pub struct GetVMHeartbeat;

#[derive(Serialize, Deserialize, Reply, Debug, Clone)]
pub struct GetVMHeartbeatReply {
    pub vmid: Ulid,
    pub error: Option<String>,
}

/// Retrieve the retained serial-console output for a VM.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct GetConsoleHistory {
    pub vmid: Ulid,
}

#[derive(Serialize, Deserialize, Reply, Debug, Clone)]
pub struct GetConsoleHistoryReply {
    pub history: Vec<u8>,
}

/// Send raw input bytes to a VM's serial console.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct SendConsoleInput {
    pub vmid: Ulid,
    pub input: Vec<u8>,
}

#[derive(Serialize, Deserialize, Reply, Debug, Clone)]
pub struct SendConsoleInputReply {
    pub written: usize,
    pub error: Option<String>,
}
