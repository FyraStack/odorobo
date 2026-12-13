use kameo::prelude::*;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::network::Network;
use ipnet::Ipv4Net;
use std::net::Ipv4Addr;

#[derive(Serialize, Deserialize, Debug, Clone, Copy, Default)]
pub struct GetVtep;

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct VtepInfo {
    pub vtep: Ipv4Addr,
    pub underlay: Ipv4Net,
    pub asn: u32,
}

#[derive(Serialize, Deserialize, Reply, Debug, Clone)]
pub struct GetVtepReply {
    #[serde(default)]
    pub node_id: Option<String>,
    pub fabric: Option<VtepInfo>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub enum NetworkUpdate {
    Ensure(Network),
    Remove(Network),
}

impl NetworkUpdate {
    #[must_use]
    pub const fn network(&self) -> &Network {
        match self {
            Self::Ensure(network) | Self::Remove(network) => network,
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct SyncNetwork {
    pub manager_id: ActorId,
    pub revision: u64,
    pub update: NetworkUpdate,
    pub owners_revision: u64,
    pub active_owner: Option<Network>,
}

impl SyncNetwork {
    #[must_use]
    pub fn same_update(&self, other: &Self) -> bool {
        self.manager_id == other.manager_id
            && self.revision == other.revision
            && self.update == other.update
    }
}

#[derive(Serialize, Deserialize, Reply, Debug, Clone)]
pub struct SyncNetworkReply {
    pub revision: u64,
    pub error: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct EnsureNetwork {
    pub network: Network,
}

#[derive(Serialize, Deserialize, Reply, Debug, Clone, Default)]
pub struct EnsureNetworkReply {
    pub error: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct RemoveNetwork {
    pub id: String,
}

#[derive(Serialize, Deserialize, Reply, Debug, Clone, Default)]
pub struct RemoveNetworkReply {
    pub error: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct CreateNetwork {
    pub network: Network,
}

#[derive(Serialize, Deserialize, Reply, Debug, Clone, Default)]
pub struct CreateNetworkReply {
    pub network: Option<Network>,
    pub error: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct DeleteNetwork {
    pub id: String,
}

#[derive(Serialize, Deserialize, Reply, Debug, Clone, Default)]
pub struct DeleteNetworkReply {
    pub error: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct GetNetwork {
    pub id: String,
}

#[derive(Serialize, Deserialize, Reply, Debug, Clone)]
pub struct GetNetworkReply {
    pub network: Option<Network>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, Default)]
pub struct ListNetworks;

#[derive(Serialize, Deserialize, Reply, Debug, Clone, Default, JsonSchema)]
pub struct ListNetworksReply {
    pub networks: Vec<Network>,
}
