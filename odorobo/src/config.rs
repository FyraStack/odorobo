use ahash::AHashMap;
use clap::Parser;
use ipnet::Ipv4Net;
use secrecy::SecretString;
use serde::{Deserialize, Serialize};
use stable_eyre::{Result, eyre::eyre};
use std::{net::Ipv4Addr, sync::LazyLock, time::Duration};
use sysinfo::System;
use tracing::{info, warn};

use crate::cluster_state::{ClientIdentity, EtcdCredentials, EtcdSettings, TlsConfig};

const CONFIG_PATH: &str = "config.json";

fn read_machine_id() -> Option<String> {
    std::fs::read_to_string("/etc/machine-id")
        .ok()
        .map(|id| id.trim().to_owned())
        .filter(|id| !id.is_empty())
}

#[allow(clippy::unnecessary_wraps)]
fn parse_secret(value: &str) -> Result<SecretString, std::convert::Infallible> {
    Ok(SecretString::from(value))
}

fn default_bridge_name() -> String {
    "vmbr0".into()
}

fn default_subnet() -> Ipv4Net {
    "10.0.0.0/24".parse().unwrap()
}

fn default_gateway() -> Ipv4Addr {
    "10.0.0.1".parse().unwrap()
}

fn default_etcd_endpoint() -> String {
    "http://127.0.0.1:2379".to_owned()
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

#[derive(Serialize, Deserialize, Default, Clone, Debug)]
pub struct NetworkConfig {
    pub dhcp_config: Option<DhcpConfig>,
    pub network_mode: NetworkMode,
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
    /// The hostname of the agent. Defaults to the system hostname, then
    /// `/etc/machine-id`, if not specified in the config file.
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

    /// Ignore lockfiles and do not create a lockfile
    #[clap(long, action = clap::ArgAction::SetTrue)]
    pub no_lockfile: Option<bool>,

    /// etcd endpoints used for durable cluster state.
    #[clap(long, value_delimiter = ',')]
    pub etcd_endpoints: Option<Vec<String>>,
    /// Optional etcd username.
    #[clap(long)]
    pub etcd_username: Option<String>,
    /// Optional etcd password. Prefer the `ODOROBO_ETCD_PASSWORD` environment variable.
    #[clap(long, env = "ODOROBO_ETCD_PASSWORD", hide_env_values = true, value_parser = parse_secret)]
    #[serde(default, skip_serializing)]
    pub etcd_password: Option<SecretString>,
    /// Enable TLS for etcd connections.
    #[clap(long)]
    #[serde(default)]
    pub etcd_tls: Option<bool>,
    /// CA certificate PEM file for etcd TLS.
    #[clap(long)]
    pub etcd_ca_file: Option<String>,
    /// Client certificate PEM file for etcd mTLS. Requires `etcd_key_file`.
    #[clap(long)]
    pub etcd_cert_file: Option<String>,
    /// Client private key PEM file for etcd mTLS. Requires `etcd_cert_file`.
    #[clap(long)]
    pub etcd_key_file: Option<String>,
    /// Per-request etcd timeout in milliseconds. Defaults to 5000.
    #[clap(long)]
    pub etcd_timeout_ms: Option<u64>,
    /// Number of attempts when first connecting to etcd. Defaults to 3.
    #[clap(long)]
    pub etcd_connect_attempts: Option<u32>,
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
    pub fn get_hostname(&self) -> Option<&str> {
        static FALLBACK: LazyLock<Option<String>> = LazyLock::new(|| {
            System::host_name()
                .filter(|hostname| !hostname.is_empty())
                .or_else(read_machine_id)
        });
        self.hostname
            .as_deref()
            .filter(|hostname| !hostname.is_empty())
            .or(FALLBACK.as_deref())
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
    #[must_use]
    pub fn get_etcd_endpoints(&self) -> Vec<String> {
        self.etcd_endpoints
            .clone()
            .unwrap_or_else(|| vec![default_etcd_endpoint()])
    }
    #[must_use]
    pub fn get_etcd_timeout(&self) -> Duration {
        Duration::from_millis(self.etcd_timeout_ms.unwrap_or(5_000))
    }
    #[must_use]
    pub fn get_etcd_connect_attempts(&self) -> u32 {
        self.etcd_connect_attempts.unwrap_or(3)
    }

    pub fn etcd_settings(&self) -> Result<EtcdSettings> {
        let endpoints = self.get_etcd_endpoints();
        if endpoints.is_empty() {
            return Err(eyre!("at least one etcd endpoint is required"));
        }
        let credentials = match (&self.etcd_username, &self.etcd_password) {
            (Some(username), Some(password)) => Some(EtcdCredentials {
                username: username.clone(),
                password: password.clone(),
            }),
            (None, None) => None,
            _ => {
                return Err(eyre!(
                    "etcd username and password must be configured together"
                ));
            }
        };
        let timeout = self.get_etcd_timeout();
        if timeout.is_zero() {
            return Err(eyre!("etcd timeout must be greater than zero"));
        }
        let connect_attempts = self.get_etcd_connect_attempts();
        if connect_attempts == 0 {
            return Err(eyre!("etcd connect attempts must be greater than zero"));
        }
        Ok(EtcdSettings {
            endpoints,
            credentials,
            tls: self.etcd_tls_config()?,
            timeout,
            connect_attempts,
        })
    }

    fn etcd_tls_config(&self) -> Result<Option<TlsConfig>> {
        if !self.etcd_tls.unwrap_or(false) {
            return Ok(None);
        }
        let ca_file = self
            .etcd_ca_file
            .clone()
            .filter(|path| !path.is_empty())
            .ok_or_else(|| eyre!("etcd_ca_file is required when etcd TLS is enabled"))?;
        let client_identity = match (&self.etcd_cert_file, &self.etcd_key_file) {
            (Some(cert_file), Some(key_file)) => Some(ClientIdentity {
                cert_file: cert_file.clone(),
                key_file: key_file.clone(),
            }),
            (None, None) => None,
            _ => {
                return Err(eyre!(
                    "etcd_cert_file and etcd_key_file must be configured together"
                ));
            }
        };
        Ok(Some(TlsConfig {
            ca_file,
            client_identity,
        }))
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
                network_mode: NetworkMode::HostonlyNat {
                    bridge: "vmbr0".to_owned(),
                    gateway: Ipv4Addr::new(10, 10, 100, 1),
                    subnet: Ipv4Net::new(Ipv4Addr::new(10, 10, 100, 0), 24).unwrap(),
                    upstream_iface: "test0".to_owned(),
                },
            },
            ..Default::default()
        };

        let json = serde_json::to_string_pretty(&config).unwrap();
        // assert_eq!(json, )
        println!("{json}");
    }

    #[test]
    fn etcd_password_is_redacted_and_not_serialized() {
        let config = Config {
            etcd_password: Some(SecretString::from("hunter2")),
            ..Config::default()
        };
        assert!(!format!("{config:?}").contains("hunter2"));
        assert!(!serde_json::to_string(&config).unwrap().contains("hunter2"));
        let parsed: Config = serde_json::from_str(r#"{"etcd_password":"hunter2"}"#).unwrap();
        assert_eq!(
            secrecy::ExposeSecret::expose_secret(&parsed.etcd_password.unwrap()),
            "hunter2"
        );
    }

    #[test]
    fn etcd_settings_reject_half_configured_pairs() {
        let username_only = Config {
            etcd_username: Some("odorobo".to_owned()),
            ..Config::default()
        };
        let error = username_only.etcd_settings().unwrap_err().to_string();
        assert!(error.contains("username and password"), "{error}");

        let cert_without_key = Config {
            etcd_tls: Some(true),
            etcd_ca_file: Some("/ca.pem".to_owned()),
            etcd_cert_file: Some("/client.pem".to_owned()),
            ..Config::default()
        };
        let error = cert_without_key.etcd_settings().unwrap_err().to_string();
        assert!(
            error.contains("etcd_cert_file and etcd_key_file"),
            "{error}"
        );

        let no_attempts = Config {
            etcd_connect_attempts: Some(0),
            ..Config::default()
        };
        let error = no_attempts.etcd_settings().unwrap_err().to_string();
        assert!(error.contains("connect attempts"), "{error}");
    }

    #[test]
    fn etcd_settings_carry_the_mtls_identity_and_defaults() {
        let config = Config {
            etcd_tls: Some(true),
            etcd_ca_file: Some("/ca.pem".to_owned()),
            etcd_cert_file: Some("/client.pem".to_owned()),
            etcd_key_file: Some("/client-key.pem".to_owned()),
            ..Config::default()
        };
        let settings = config.etcd_settings().unwrap();
        let identity = settings.tls.unwrap().client_identity.unwrap();
        assert_eq!(identity.cert_file, "/client.pem");
        assert_eq!(identity.key_file, "/client-key.pem");
        assert_eq!(settings.timeout, Duration::from_millis(5_000));
        assert_eq!(settings.connect_attempts, 3);
    }

    #[test]
    fn configured_hostname_wins_unless_empty() {
        let named = Config {
            hostname: Some("node-a".to_owned()),
            ..Config::default()
        };
        assert_eq!(named.get_hostname(), Some("node-a"));

        let empty = Config {
            hostname: Some(String::new()),
            ..Config::default()
        };
        assert_ne!(empty.get_hostname(), Some(""));
    }

    #[test]
    fn default_etcd_endpoint_is_available_without_a_config_file() {
        assert_eq!(
            Config::default().get_etcd_endpoints(),
            vec!["http://127.0.0.1:2379"]
        );
    }
}
