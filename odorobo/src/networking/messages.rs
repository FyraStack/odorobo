use std::net::Ipv4Addr;

use kameo::Reply;
use ulid::Ulid;

use crate::network::{Network, NetworkProvider};
use crate::ports::PortMapping;

///
#[derive(Debug, Clone)]
pub struct AttachNic {
    pub vmid: Ulid,
    pub network_id: String,
    /// Host TAP device name created for this VM by Cloud Hypervisor.
    pub tap_name: String,
    /// Guest MAC; matches published ports to this NIC and DHCP leases on bridged networks.
    pub mac_address: String,
    /// Static guest address; required on routed networks.
    pub address: Option<Ipv4Addr>,
    /// The NIC joins the node's public uplink rather than a network.
    pub uplink: bool,
}

#[derive(Debug, Clone)]
pub struct DetachNic {
    pub vmid: Ulid,
    /// Host TAP device name previously attached for this VM.
    pub tap_name: String,
}

/// Guest IP from the NIC (routed) or DHCP lease (bridged).
#[derive(Debug, Clone)]
pub struct PublishPorts {
    pub vmid: Ulid,
    pub mac_address: String,
    pub ports: Vec<PortMapping>,
}

#[derive(Debug, Clone)]
pub struct UnpublishPorts {
    pub vmid: Ulid,
}

#[derive(Debug, Clone)]
pub struct LookupNetwork {
    pub id: String,
}

#[derive(Debug, Clone, Reply)]
pub struct LookupNetworkReply {
    pub network: Option<Network>,
}

#[derive(Debug, Clone)]
pub struct GetUplink;

#[derive(Debug, Clone, Reply)]
pub struct GetUplinkReply {
    pub uplink: Option<UplinkView>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UplinkView {
    pub interface: String,
    pub gateway: Ipv4Addr,
    pub pool: ipnet::Ipv4Net,
    pub mtu: u16,
}

/// Requests a snapshot of the local networking actor state.
#[derive(Debug, Clone, Default)]
pub struct Status;

/// Local networking status snapshot returned by the networking actor.
#[derive(Debug, Clone, Default, Reply)]
pub struct NetworkStatus {
    pub networks: Vec<NetworkSummary>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetworkSummary {
    pub id: String,
    pub provider: NetworkProvider,
    pub members: Vec<AttachedNic>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachedNic {
    pub vmid: Ulid,
    /// Host TAP device name.
    pub tap_name: String,
    pub address: Option<Ipv4Addr>,
}
