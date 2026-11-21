use ahash::AHashMap;
use bytesize::ByteSize;
use clap::Parser;
use ipnet::Ipv4Net;
use serde::{Deserialize, Serialize};
use std::{net::Ipv4Addr, sync::LazyLock};
use sysinfo::System;
use tracing::{info, warn};

const CONFIG_PATH: &str = "config.json";

fn default_bridge_name() -> String {
    "vmbr0".into()
}

fn default_subnet() -> Ipv4Net {
    "10.0.0.0/24".parse().unwrap()
}

fn default_gateway() -> Ipv4Addr {
    "10.0.0.1".parse().unwrap()
}
/// Infers the default upstream interface from the system's default route
fn default_upstream_iface() -> String {
    let Ok(output) = std::process::Command::new("ip").arg("route").output() else {
        warn!("cannot inspect routes; defaulting upstream interface to eth0");
        return "eth0".to_owned();
    };

    let Ok(output) = String::from_utf8(output.stdout) else {
        warn!("route output is not valid UTF-8; defaulting upstream interface to eth0");
        return "eth0".to_owned();
    };

    let Some(iface) = output
        .lines()
        .find(|line| line.starts_with("default"))
        .and_then(|line| line.split_whitespace().nth(4))
    else {
        warn!("no default route found; defaulting upstream interface to eth0");
        return "eth0".to_owned();
    };

    info!("inferring default upstream interface: {}", iface);
    iface.to_owned()
}

/// DHCP server config
///
/// config options for dnsmasq
///
/// this configures what options
// --no-daemon
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct DhcpConfig {
    pub range: (Ipv4Addr, Ipv4Addr),
    pub subnet: Ipv4Net,
    /// lease time for DHCP clients
    ///
    /// example: 12h, 6h, 30m
    pub lease_time: String,
}

const fn default_evpn_asn() -> u32 {
    65_000
}

/// EVPN fabric membership for routed networks.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct EvpnConfig {
    /// Underlay network; this node's VTEP is its one local address inside it.
    pub underlay: Ipv4Net,
    /// BGP autonomous system shared by the fabric.
    #[serde(default = "default_evpn_asn")]
    pub asn: u32,
}

#[derive(Serialize, Deserialize, Default, Clone, Debug)]
pub struct NetworkConfig {
    pub dhcp_config: Option<DhcpConfig>,
    /// The node-local `default` network; without it the node only has API-created networks.
    pub network_mode: Option<NetworkMode>,
    /// Without it, routed networks stay node-local VRFs.
    pub evpn: Option<EvpnConfig>,
    /// Public uplink; without it no guest can join one.
    pub uplink: Option<UplinkConfig>,
}

/// Public addressing for guests without routing them through a network object.
///
/// The node moves `interface` into a VRF of its own, answers ARP out of `pool`
/// for the guests it hosts, and forwards their traffic to `gateway`. Nothing is
/// announced: the upstream router keeps the pool as a connected route.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct UplinkConfig {
    /// Interface facing the upstream router, already on the public segment.
    pub interface: String,
    /// Addresses guests may take; the node answers for them with proxy ARP.
    pub pool: Ipv4Net,
    /// Next hop for guest traffic, normally the routers' segment address.
    pub gateway: Ipv4Addr,
    #[serde(default)]
    pub mtu: Option<u16>,
}

/// L3 routing configuration for guests
#[derive(Serialize, Deserialize, Clone, Debug)]
pub enum NetworkMode {
    /// Private guest bridge with host-side gateway and outbound NAT.
    HostonlyNat {
        #[serde(default = "default_bridge_name")]
        bridge: String,
        #[serde(default = "default_subnet")]
        subnet: Ipv4Net,
        #[serde(default = "default_gateway")]
        gateway: Ipv4Addr,
        #[serde(default = "default_upstream_iface")]
        upstream_iface: String,
    },
    /// Flat bridge mode for operator-managed uplinks.
    ///
    /// The agent should only ensure that the bridge exists, is up, and has the
    /// configured host address on it. It should not automatically enslave a
    /// physical uplink into the bridge. Operators are expected to attach the
    /// upstream interface themselves and handle any host networking migration
    /// required for their environment.
    ///
    /// Per-VM TAP devices can still be attached to this bridge in the same way
    /// as NAT mode.
    Bridged {
        bridge: String,
        subnet: Ipv4Net,
        gateway: Ipv4Addr,
    },
    /// Node-local routed network.
    ///
    /// One VRF on this node with the gateway on every guest TAP and each guest
    /// keeping its own address. Nothing is announced to the EVPN fabric, and
    /// guests need a static address (there is no DHCP).
    NodeVrf {
        subnet: Ipv4Net,
        /// Defaults to the first host address of `subnet`.
        #[serde(default)]
        gateway: Option<Ipv4Addr>,
        #[serde(default)]
        mtu: Option<u16>,
        /// Masquerade guest traffic onto this interface; without it the
        /// network only routes between its own guests and the host.
        #[serde(default)]
        upstream_iface: Option<String>,
    },
}

impl Default for NetworkMode {
    fn default() -> Self {
        Self::HostonlyNat {
            bridge: default_bridge_name(),
            subnet: default_subnet(),
            gateway: default_gateway(),
            upstream_iface: default_upstream_iface(),
        }
    }
}

/// Odorobo configurations.
/// These fields are available as command-line arguments, environment variables, and json fields,
/// with fallbacks set in the above order.
#[fyra_proc_macros::cli(env_prefix = "ODOROBO_", serde_merge_fn)]
#[derive(Parser, Serialize, Deserialize, Default, Debug, Clone)]
pub struct Config {
    /// Whether the manager should be enabled on this instance
    #[clap(long)]
    pub manager_enabled: Option<bool>,
    /// The hostname of the agent. Defaults to the system hostname
    /// if not specified in the config file.
    #[clap(long)]
    pub hostname: Option<String>,
    /// The datacenter the agent is running in.
    #[clap(long)]
    pub datacenter: Option<String>,
    /// The region the agent is running in.
    #[clap(long)]
    pub region: Option<String>,
    /// Sentry DSN used for error reporting.
    #[clap(skip)]
    #[serde(default)]
    pub sentry_dsn: Option<String>,
    /// The number of VCPUs reserved for the agent. Defaults to 2.
    #[clap(long)]
    pub reserved_vcpus: Option<u32>,
    /// this is just arbitrary data that will be shown but does no config
    /// Arbitrary labels that can be used
    #[clap(skip)]
    #[serde(default)]
    pub labels: AHashMap<String, String>,
    /// Arbitrary annotations that can be used
    #[clap(skip)]
    #[serde(default)]
    pub annotations: AHashMap<String, String>,

    #[clap(skip)]
    #[serde(default)]
    pub network: NetworkConfig,

    /// Maximum compressed bytes pulled for one OCI image (`16GiB`).
    #[clap(long)]
    pub rootfs_max_compressed_bytes: Option<ByteSize>,
    /// Size of the RBD image backing a persistent rootfs.
    #[clap(long)]
    pub rootfs_rbd_size: Option<ByteSize>,
    /// Size of the read-only-mode `/tmp` scratch tmpfs.
    #[clap(long)]
    pub rootfs_tmp_size: Option<ByteSize>,
    /// Size of the read-only-mode `/run` scratch tmpfs.
    #[clap(long)]
    pub rootfs_run_size: Option<ByteSize>,
    /// Size of the read-only-mode `/var/tmp` scratch tmpfs.
    #[clap(long)]
    pub rootfs_vartmp_size: Option<ByteSize>,
    /// Size of the guest tmpfs holding an ephemeral rootfs writable layer.
    #[clap(long)]
    pub rootfs_ephemeral_size: Option<ByteSize>,
    /// Allow manifests to name host-local skopeo transports (`oci:`, `dir:`).
    #[clap(long)]
    pub rootfs_allow_local_transports: Option<bool>,

    /// Ignore lockfiles and do not create a lockfile
    #[clap(long, action = clap::ArgAction::SetTrue)]
    pub no_lockfile: Option<bool>,
}

impl Config {
    #[must_use]
    pub fn init() -> Self {
        let mut result = Self::parse();
        if let Ok(fd) =
            std::fs::File::open(CONFIG_PATH).inspect_err(|e| warn!(?e, "cannot open {CONFIG_PATH}"))
        {
            let Ok(json) =
                serde_json::from_reader(fd).inspect_err(|e| warn!("cannot parse json: {e}"))
            else {
                return result;
            };
            result.serde_merge_fn(json);
        }
        result
    }
    #[must_use]
    pub fn get_manager_enabled(&self) -> bool {
        self.manager_enabled.unwrap_or(false)
    }
    #[must_use]
    pub fn get_hostname(&self) -> &str {
        static HOSTNAME: LazyLock<Option<String>> = LazyLock::new(System::host_name);
        (self.hostname.as_deref()).unwrap_or_else(|| HOSTNAME.as_deref().unwrap_or("odorobo"))
    }
    #[must_use]
    pub fn get_datacenter(&self) -> &str {
        static DEFAULT_DATACENTER: LazyLock<&'static str> = LazyLock::new(|| {
            warn!("No datacenter specified, defaulting to Dev");
            "Dev"
        });
        (self.datacenter.as_deref()).unwrap_or_else(|| *DEFAULT_DATACENTER)
    }
    #[must_use]
    pub fn get_region(&self) -> &str {
        static DEFAULT_REGION: LazyLock<&'static str> = LazyLock::new(|| {
            warn!("No region specified, defaulting to Local");
            "Local"
        });
        (self.region.as_deref()).unwrap_or_else(|| *DEFAULT_REGION)
    }
    #[must_use]
    pub fn get_reserved_vcpus(&self) -> u32 {
        self.reserved_vcpus.unwrap_or(2)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn test_config_serialize() {
        let config = Config {
            network: NetworkConfig {
                dhcp_config: Some(DhcpConfig {
                    range: (Ipv4Addr::new(10, 10, 1, 100), Ipv4Addr::new(10, 10, 1, 200)),
                    subnet: Ipv4Net::new(Ipv4Addr::new(10, 10, 1, 0), 24).unwrap(),
                    lease_time: "12h".to_owned(),
                }),
                network_mode: Some(NetworkMode::HostonlyNat {
                    bridge: "vmbr0".to_owned(),
                    gateway: Ipv4Addr::new(10, 10, 100, 1),
                    subnet: Ipv4Net::new(Ipv4Addr::new(10, 10, 100, 0), 24).unwrap(),
                    upstream_iface: "test0".to_owned(),
                }),
                evpn: None,
                uplink: None,
            },
            ..Default::default()
        };

        let json = serde_json::to_string_pretty(&config).unwrap();
        // assert_eq!(json, )
        println!("{json}");
    }

    #[test]
    fn network_config_parses_without_a_legacy_network() {
        let network: NetworkConfig =
            serde_json::from_str(r#"{"evpn":{"underlay":"10.77.0.0/24"}}"#).unwrap();
        assert!(network.network_mode.is_none());
        assert!(network.dhcp_config.is_none());
        assert_eq!(network.evpn.unwrap().asn, 65_000);
    }
}
