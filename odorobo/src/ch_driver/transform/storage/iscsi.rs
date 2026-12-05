//! iSCSI initiator transformer for storage backend
//! resolves iscsi:// URIs by logging into the iSCSI target and returning the local
//! block device path for the specified target and LUN, e.g. /dev/disk/by-path/ip-*
use super::{Acquisition, Ownership, StorageDriver, UDEV_WAIT, command, wait_for_udev_link};
use async_trait::async_trait;
use stable_eyre::{
    Result,
    eyre::{ensure, eyre},
};
use std::{
    net::IpAddr,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::process::Command;
use tracing::info;
use url::Url;

/// Struct representation of an iSCSI target,
/// parsed from the URI, e.g.
/// `iscsi://target.example.com:3260/iqn.2024-01.com.example:target1/0` would be parsed into
#[derive(Debug, Clone)]
pub struct ISCSITarget {
    pub host: String,
    pub iqn: String,
    pub lun: u32,
}

// systemd's `format_lun_number` in src/udev/udev-builtin-path_id.c. LUNs under
// 256 are plain decimal, everything else gets the swapped 64-bit hex form
fn format_lun(lun: u32) -> String {
    if lun < 256 {
        format!("lun-{lun}")
    } else {
        format!(
            "lun-0x{:04x}{:04x}00000000",
            lun & 0xffff,
            (lun >> 16) & 0xffff
        )
    }
}

impl ISCSITarget {
    // the udev by-path link, built like systemd's `path_id` does it:
    // `ip-%s:%s-iscsi-%s-%s` from the raw `persistent_address`/`persistent_port`,
    // so IPv6 portals show up without brackets there (they only belong in
    // `iscsiadm -p`)
    pub fn to_device_path(&self) -> PathBuf {
        let (address, port) = self.host.rsplit_once(':').unwrap_or((&self.host, ""));
        PathBuf::from(format!(
            "/dev/disk/by-path/ip-{}:{}-iscsi-{}-{}",
            address.trim_matches(['[', ']']),
            port,
            self.iqn,
            format_lun(self.lun)
        ))
    }

    async fn session_exists(&self) -> Result<bool> {
        self.session_exists_at(Path::new("/sys/class")).await
    }

    async fn session_exists_at(&self, root: &Path) -> Result<bool> {
        Ok(self.session_by_persistent_portal_at(root).await?.is_some())
    }

    async fn session_by_persistent_portal(&self) -> Result<Option<Self>> {
        self.session_by_persistent_portal_at(Path::new("/sys/class"))
            .await
    }

    async fn session_by_persistent_portal_at(&self, root: &Path) -> Result<Option<Self>> {
        let mut sessions = match tokio::fs::read_dir(root.join("iscsi_session")).await {
            Ok(sessions) => sessions,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let (host, port) = split_portal(&self.host)?;
        let mut matched: Option<(String, Self)> = None;
        while let Some(session) = sessions.next_entry().await? {
            let Some(target) = read_sysfs_if_present(&session.path().join("targetname")).await?
            else {
                continue;
            };
            if target.trim() != self.iqn {
                continue;
            }
            let name = session.file_name();
            let name = name.to_string_lossy();
            let Some(id) = name.strip_prefix("session") else {
                continue;
            };
            let prefix = format!("connection{id}:");
            let mut session_portal = None;
            let mut inconsistent_portals = false;
            let mut connections = match tokio::fs::read_dir(root.join("iscsi_connection")).await {
                Ok(connections) => connections,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error.into()),
            };
            while let Some(connection) = connections.next_entry().await? {
                if !connection
                    .file_name()
                    .to_string_lossy()
                    .starts_with(&prefix)
                {
                    continue;
                }
                let (Some(address), Some(connection_port)) = (
                    read_sysfs_if_present(&connection.path().join("persistent_address")).await?,
                    read_sysfs_if_present(&connection.path().join("persistent_port")).await?,
                ) else {
                    continue;
                };
                let connection_port = connection_port.trim().parse::<u16>()?;
                let persistent_portal =
                    normalized_portal(&format_portal(address.trim(), connection_port))?;
                if let Some(previous) = &session_portal {
                    inconsistent_portals |= previous != &persistent_portal;
                } else {
                    session_portal = Some(persistent_portal);
                }
                if connection_port != port {
                    continue;
                }
                if portal_matches(
                    host,
                    port,
                    address.trim(),
                    &connection.path().join("address"),
                )
                .await?
                {
                    let actual = Self {
                        host: format_portal(address.trim(), connection_port),
                        iqn: self.iqn.clone(),
                        lun: self.lun,
                    };
                    if let Some((previous_id, previous)) = &matched {
                        if previous_id != id || previous.host != actual.host {
                            return Err(eyre!(
                                "Multiple iSCSI sessions match canonical portal {} and IQN {}",
                                self.host,
                                self.iqn
                            ));
                        }
                    } else {
                        matched = Some((id.to_owned(), actual));
                    }
                }
            }
            if inconsistent_portals
                && matched
                    .as_ref()
                    .is_some_and(|(matched_id, _)| matched_id == id)
            {
                return Err(eyre!(
                    "iSCSI session {id} has inconsistent persistent portal identities; \
                     automatic acquisition and logout are blocked"
                ));
            }
        }
        Ok(matched.map(|(_, target)| target))
    }

    async fn has_matching_session_at(&self, root: &Path) -> Result<bool> {
        let Some(session) = self.session_by_persistent_portal_at(root).await? else {
            return Ok(false);
        };
        self.ensure_session_matches_reserved_key(&session)?;
        Ok(true)
    }

    #[tracing::instrument(skip(self))]
    pub async fn attach(&self) -> Result<Ownership> {
        if self
            .has_matching_session_at(Path::new("/sys/class"))
            .await?
        {
            return Ok(Ownership::Borrowed);
        }
        info!(?self, "Attaching iSCSI target");
        let output = command::run_with_timeout(
            Command::new("iscsiadm")
                .env("LC_ALL", "C")
                .args(["-m", "node", "-T", &self.iqn, "-p", &self.host, "--login"]),
            "iscsiadm login",
            command::ISCSI_LOGIN_TIMEOUT,
        )
        .await?;
        if !output.status.success() {
            return Err(eyre!(
                "iscsiadm login failed (exit {:?}): {}",
                output.status.code(),
                String::from_utf8_lossy(&output.stderr)
            ));
        }
        if confirms_exactly_one_new_login(&output.stdout, &self.iqn) {
            Ok(Ownership::Owned)
        } else {
            Ok(Ownership::Borrowed)
        }
    }

    fn ensure_session_matches_reserved_key(&self, session: &Self) -> Result<()> {
        if normalized_portal(&self.host)? != normalized_portal(&session.host)? {
            return Err(eyre!(
                "iSCSI session identity changed from {} to {}; refusing acquisition or \
                 logout under a different resource key",
                self.host,
                session.host
            ));
        }
        Ok(())
    }

    #[tracing::instrument(skip(self))]
    pub async fn detach(&self) -> Result<()> {
        let Some(session) = self.session_by_persistent_portal().await? else {
            return Ok(());
        };
        self.ensure_session_matches_reserved_key(&session)?;
        info!(?session, "Detaching iSCSI target");
        let output = command::run(
            Command::new("iscsiadm").env("LC_ALL", "C").args([
                "-m",
                "node",
                "-T",
                &session.iqn,
                "-p",
                &session.host,
                "--logout",
            ]),
            "iscsiadm logout",
        )
        .await?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(eyre!("iscsiadm logout failed: {stderr}"));
        }
        Ok(())
    }
}

async fn read_sysfs_if_present(path: &Path) -> Result<Option<String>> {
    match tokio::fs::read_to_string(path).await {
        Ok(contents) => Ok(Some(contents)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

async fn read_connected_address(path: &Path) -> Result<Option<String>> {
    match tokio::fs::read_to_string(path).await {
        Ok(contents) => Ok(Some(contents)),
        Err(error) if connected_address_unavailable(&error) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

// iscsi_sw_tcp returns ENOTCONN for the address param while the session is recovering
// and the connection can disappear mid-scan, so treat both like a missing address
fn connected_address_unavailable(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotConnected
    ) || matches!(error.raw_os_error(), Some(libc::ENOTCONN | libc::ENODEV))
}

fn confirms_exactly_one_new_login(stdout: &[u8], iqn: &str) -> bool {
    let target = format!(", target: {iqn}, portal: ");
    String::from_utf8_lossy(stdout)
        .lines()
        .filter(|line| {
            line.starts_with("Login to [iface: ")
                && line.contains(&target)
                && line.ends_with("] successful.")
        })
        .count()
        == 1
}

const DNS_TIMEOUT: Duration = Duration::from_secs(5);

fn split_portal(portal: &str) -> Result<(&str, u16)> {
    let (host, port) = portal
        .rsplit_once(':')
        .ok_or_else(|| eyre!("Invalid iSCSI portal"))?;
    Ok((host.trim_matches(['[', ']']), port.parse()?))
}

fn format_portal(host: &str, port: u16) -> String {
    let host = host.trim_matches(['[', ']']);
    if host
        .parse::<IpAddr>()
        .is_ok_and(|address| address.is_ipv6())
    {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

fn normalized_portal(portal: &str) -> Result<String> {
    let (host, port) = split_portal(portal)?;
    let host = host
        .parse::<IpAddr>()
        .map_or_else(|_| host.to_ascii_lowercase(), |address| address.to_string());
    Ok(format_portal(&host, port))
}

async fn portal_addresses(host: &str, port: u16) -> Result<Vec<IpAddr>> {
    let host = host.trim_matches(['[', ']']);
    if let Ok(address) = host.parse::<IpAddr>() {
        return Ok(vec![address]);
    }
    let addresses = tokio::time::timeout(DNS_TIMEOUT, tokio::net::lookup_host((host, port)))
        .await
        .map_err(|_| eyre!("iSCSI DNS lookup timed out for {host}"))??;
    let addresses: Vec<_> = addresses.map(|address| address.ip()).collect();
    if addresses.is_empty() {
        return Err(eyre!("No addresses found for iSCSI portal {host}"));
    }
    Ok(addresses)
}

async fn portal_matches(
    host: &str,
    port: u16,
    persistent: &str,
    connected_address_path: &Path,
) -> Result<bool> {
    let persistent = persistent.trim_matches(['[', ']']);
    if host.eq_ignore_ascii_case(persistent) {
        return Ok(true);
    }
    let addresses = portal_addresses(host, port).await?;
    let persistent_ip = persistent.parse::<IpAddr>().ok();
    if persistent_ip.is_some_and(|address| addresses.contains(&address)) {
        return Ok(true);
    }
    let runtime = read_connected_address(connected_address_path).await?;
    if let Some(runtime) = runtime
        .as_deref()
        .and_then(|value| value.trim().trim_matches(['[', ']']).parse::<IpAddr>().ok())
    {
        return Ok(addresses.contains(&runtime));
    }
    if persistent_ip.is_none() {
        return Err(eyre!(
            "Cannot prove iSCSI alias identity for persistent hostname {persistent} \
             without a numeric connected address; use the exact persistent portal"
        ));
    }
    Ok(false)
}

impl ISCSITarget {
    // check the raw URI before URL parsing can normalize dot segments or strip
    // whitespace and control characters, same idea as the RBD raw check
    pub(super) fn parse_uri(value: &str) -> Result<Self> {
        let resource = value
            .strip_prefix("iscsi://")
            .ok_or_else(|| eyre!("iSCSI storage URI must use the iscsi:// scheme"))?;
        let parsed =
            Url::parse(value).map_err(|error| eyre!("Invalid iSCSI storage URI: {error}"))?;
        let target = Self::try_from(&parsed)?;
        // the raw path has to be exactly what the parser kept. otherwise something
        // like `/iqn/../other/0` would quietly log into a different target
        let raw_path = resource.find('/').map_or("", |start| &resource[start..]);
        ensure!(
            raw_path == parsed.path(),
            "iSCSI URI path must not change during URL normalization"
        );
        Ok(target)
    }
}

impl TryFrom<&Url> for ISCSITarget {
    type Error = stable_eyre::Report;

    // a bad LUN is an error instead of LUN 0, since guessing boots the VM off
    // the wrong disk
    fn try_from(uri: &Url) -> Result<Self, Self::Error> {
        Self::from_url(uri, LunPolicy::Required)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LunPolicy {
    Required,
    // older agents treated a missing LUN as 0, so their leases can still hold
    // `iscsi://<portal>/<iqn>` and teardown has to be able to read them back
    DefaultsToZero,
}

impl ISCSITarget {
    // only for releasing and probing what a lease recorded. the session is
    // what gets logged out, so the LUN doesn't matter there
    fn from_lease(uri: &Url) -> Result<Self> {
        Self::from_url(uri, LunPolicy::DefaultsToZero)
    }

    fn from_url(uri: &Url, lun_policy: LunPolicy) -> Result<Self> {
        ensure!(
            uri.scheme() == "iscsi",
            "iSCSI storage URI must use the iscsi:// scheme"
        );
        // CHAP secrets belong in the node record, not a URI that ends up in the
        // registry key and logs
        ensure!(
            uri.username().is_empty() && uri.password().is_none(),
            "iSCSI storage URI must not include credentials"
        );
        ensure!(
            uri.query().is_none() && uri.fragment().is_none(),
            "iSCSI storage URI must not include a query or fragment"
        );
        let host_ip = uri
            .host_str()
            .filter(|host| !host.is_empty())
            .ok_or_else(|| eyre!("iSCSI URI must have a portal host"))?;
        validate_portal_host(host_ip)?;
        let port = uri.port().unwrap_or(3260);
        ensure!(port != 0, "iSCSI portal port must not be 0");
        let host = format_portal(host_ip, port);
        let segments: Vec<_> = uri.path_segments().into_iter().flatten().collect();
        let (iqn, lun) = match (segments.as_slice(), lun_policy) {
            ([iqn, lun], _) if lun_policy == LunPolicy::Required || !lun.is_empty() => {
                (*iqn, parse_lun(lun)?)
            }
            ([iqn] | [iqn, ""], LunPolicy::DefaultsToZero) => (*iqn, 0),
            _ => {
                return Err(eyre!(
                    "iSCSI URI must be iscsi://<portal>/<iqn>/<lun>, got {} path segment(s)",
                    segments.len()
                ));
            }
        };
        ensure!(!iqn.is_empty(), "iSCSI URI must have a target IQN");
        // path segments aren't decoded, so an encoded IQN would log into the
        // wrong target name
        ensure!(
            !iqn.contains('%'),
            "iSCSI target IQN must not be percent-encoded"
        );
        Ok(Self {
            host,
            iqn: iqn.to_owned(),
            lun,
        })
    }
}

/* the url crate lets `,` `;` `=` and friends through in non-special hosts.
 * iscsiadm reads `san,1` as portal `san` with TPGT 1 while the sysfs lookup
 * searches for `san,1`, so release and probe would miss the session and leak
 * it. only an IP or an RFC 1123 hostname gets through
 */
fn validate_portal_host(host: &str) -> Result<()> {
    if host.trim_matches(['[', ']']).parse::<IpAddr>().is_ok() {
        return Ok(());
    }
    let valid_label = |label: &str| {
        (1..=63).contains(&label.len())
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    };
    ensure!(
        host.len() <= 253 && host.split('.').all(valid_label),
        "iSCSI portal host must be an IP address or a hostname, got {host:?}"
    );
    Ok(())
}

// `lun<n>` is still accepted so existing manifests keep working
fn parse_lun(segment: &str) -> Result<u32> {
    let digits = segment.strip_prefix("lun").unwrap_or(segment);
    ensure!(
        !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit()),
        "iSCSI LUN must be plain decimal digits, got {segment:?}"
    );
    digits
        .parse()
        .map_err(|error| eyre!("iSCSI LUN {segment:?} is out of range: {error}"))
}

pub struct ISCSIStorage;

impl ISCSIStorage {
    async fn canonical_uri_at(uri: &Url, root: &Path) -> Result<Url> {
        let target = ISCSITarget::try_from(uri)?;
        let session = target.session_by_persistent_portal_at(root).await?;
        let portal = normalized_portal(&session.as_ref().unwrap_or(&target).host)?;
        let (host, port) = split_portal(&portal)?;
        let mut canonical = uri.clone();
        if let Ok(address) = host.parse::<IpAddr>() {
            canonical
                .set_ip_host(address)
                .map_err(|()| eyre!("Invalid iSCSI portal"))?;
        } else {
            canonical.set_host(Some(host))?;
        }
        canonical
            .set_port(Some(port))
            .map_err(|()| eyre!("Invalid iSCSI port"))?;
        Ok(canonical)
    }
}

#[async_trait]
impl StorageDriver for ISCSIStorage {
    fn scheme(&self) -> &'static str {
        "iscsi"
    }
    async fn canonical_uri(&self, uri: &Url) -> Result<Url> {
        Self::canonical_uri_at(uri, Path::new("/sys/class")).await
    }

    fn resource_key(&self, uri: &Url) -> Result<String> {
        let target = ISCSITarget::try_from(uri)?;
        Ok(format!("iscsi://{}/{}", target.host, target.iqn))
    }

    async fn acquire(&self, uri: &Url) -> Result<Acquisition> {
        ISCSITarget::try_from(uri)?.attach().await.map(Into::into)
    }

    async fn is_attached(&self, uri: &Url) -> Result<bool> {
        ISCSITarget::from_lease(uri)?.session_exists().await
    }

    async fn resolve(&self, uri: &Url, _handle: Option<&Path>) -> Result<PathBuf> {
        let target = ISCSITarget::try_from(uri)?;
        let session = target
            .session_by_persistent_portal()
            .await?
            .ok_or_else(|| {
                eyre!(
                    "No iSCSI session found for portal {} and IQN {}",
                    target.host,
                    target.iqn
                )
            })?;
        target.ensure_session_matches_reserved_key(&session)?;
        let device = session.to_device_path();
        // login returns before udev has scanned the LUNs and made the by-path
        // link, same as the RBD udev path showing up a bit after the map
        ensure!(
            wait_for_udev_link(&device, None, UDEV_WAIT).await,
            "iSCSI device {} did not appear within {UDEV_WAIT:?} after login",
            device.display()
        );
        Ok(device)
    }

    async fn release(&self, uri: &Url, _handle: Option<&Path>) -> Result<()> {
        ISCSITarget::from_lease(uri)?.detach().await
    }
}

#[cfg(test)]
mod tests {
    use super::super::StorageDriverTransformer;
    use super::*;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    #[test]
    fn resource_identity_is_session_not_lun() {
        let backend = ISCSIStorage;
        let first = Url::parse("iscsi://127.0.0.1/iqn.test/0").unwrap();
        let second = Url::parse("iscsi://127.0.0.1:3260/iqn.test/lun1").unwrap();
        assert_eq!(
            backend.resource_key(&first).unwrap(),
            backend.resource_key(&second).unwrap()
        );
        let other = Url::parse("iscsi://127.0.0.1/iqn.other/0").unwrap();
        assert_ne!(
            backend.resource_key(&first).unwrap(),
            backend.resource_key(&other).unwrap()
        );
    }

    #[tokio::test]
    async fn detects_preexisting_session_even_without_requested_lun_device() {
        let root =
            std::env::temp_dir().join(format!("odorobo-iscsi-test-{}", ulid::Ulid::generate()));
        let session = root.join("iscsi_session/session17");
        let connection = root.join("iscsi_connection/connection17:0");
        tokio::fs::create_dir_all(&session).await.unwrap();
        tokio::fs::create_dir_all(&connection).await.unwrap();
        tokio::fs::write(session.join("targetname"), "iqn.test\n")
            .await
            .unwrap();
        tokio::fs::write(connection.join("persistent_address"), "127.0.0.1\n")
            .await
            .unwrap();
        tokio::fs::write(connection.join("persistent_port"), "3260\n")
            .await
            .unwrap();
        let mut target =
            ISCSITarget::try_from(&Url::parse("iscsi://127.0.0.1/iqn.test/99").unwrap()).unwrap();
        assert!(target.session_exists_at(&root).await.unwrap());
        target.host = "127.0.0.2:3260".to_owned();
        assert!(!target.session_exists_at(&root).await.unwrap());
        target.host = "127.0.0.1:3261".to_owned();
        assert!(!target.session_exists_at(&root).await.unwrap());
        target.host = "127.0.0.1:3260".to_owned();
        target.iqn = "iqn.other".to_owned();
        assert!(!target.session_exists_at(&root).await.unwrap());
        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    async fn synthetic_session(root: &Path, id: u32, persistent: &str, runtime: Option<&str>) {
        let session = root.join(format!("iscsi_session/session{id}"));
        let connection = root.join(format!("iscsi_connection/connection{id}:0"));
        tokio::fs::create_dir_all(&session).await.unwrap();
        tokio::fs::create_dir_all(&connection).await.unwrap();
        tokio::fs::write(session.join("targetname"), "iqn.test\n")
            .await
            .unwrap();
        tokio::fs::write(connection.join("persistent_address"), persistent)
            .await
            .unwrap();
        tokio::fs::write(connection.join("persistent_port"), "3260\n")
            .await
            .unwrap();
        if let Some(runtime) = runtime {
            tokio::fs::write(connection.join("address"), runtime)
                .await
                .unwrap();
        }
    }

    struct SyntheticStorage {
        root: PathBuf,
        persistent: &'static str,
        runtime: &'static str,
        logins: AtomicUsize,
        logouts: AtomicUsize,
    }

    impl SyntheticStorage {
        fn new(persistent: &'static str, runtime: &'static str) -> Arc<Self> {
            Arc::new(Self {
                root: std::env::temp_dir()
                    .join(format!("odorobo-iscsi-alias-{}", ulid::Ulid::generate())),
                persistent,
                runtime,
                logins: AtomicUsize::new(0),
                logouts: AtomicUsize::new(0),
            })
        }
    }

    #[async_trait]
    impl StorageDriver for Arc<SyntheticStorage> {
        fn scheme(&self) -> &'static str {
            "iscsi"
        }

        async fn canonical_uri(&self, uri: &Url) -> Result<Url> {
            ISCSIStorage::canonical_uri_at(uri, &self.root).await
        }

        fn resource_key(&self, uri: &Url) -> Result<String> {
            ISCSIStorage.resource_key(uri)
        }

        async fn acquire(&self, uri: &Url) -> Result<Acquisition> {
            let target = ISCSITarget::try_from(uri)?;
            if target.has_matching_session_at(&self.root).await? {
                return Ok(Acquisition::borrowed());
            }
            self.logins.fetch_add(1, Ordering::SeqCst);
            synthetic_session(&self.root, 17, self.persistent, Some(self.runtime)).await;
            Ok(Ownership::Owned.into())
        }

        async fn is_attached(&self, uri: &Url) -> Result<bool> {
            ISCSITarget::try_from(uri)?
                .session_exists_at(&self.root)
                .await
        }

        async fn resolve(&self, uri: &Url, _handle: Option<&Path>) -> Result<PathBuf> {
            let target = ISCSITarget::try_from(uri)?;
            let session = target
                .session_by_persistent_portal_at(&self.root)
                .await?
                .unwrap();
            target.ensure_session_matches_reserved_key(&session)?;
            Ok(session.to_device_path())
        }

        async fn release(&self, uri: &Url, _handle: Option<&Path>) -> Result<()> {
            let target = ISCSITarget::try_from(uri)?;
            let session = target
                .session_by_persistent_portal_at(&self.root)
                .await?
                .unwrap();
            target.ensure_session_matches_reserved_key(&session)?;
            self.logouts.fetch_add(1, Ordering::SeqCst);
            tokio::fs::remove_dir_all(self.root.join("iscsi_session/session17")).await?;
            tokio::fs::remove_dir_all(self.root.join("iscsi_connection/connection17:0")).await?;
            Ok(())
        }
    }

    fn synthetic_transformer(state: &Arc<SyntheticStorage>) -> StorageDriverTransformer {
        StorageDriverTransformer {
            registry: Arc::default(),
            lease_root: None,
            ..StorageDriverTransformer::new().with_backend(Arc::clone(state))
        }
    }

    async fn resolve_synthetic(
        transform: &StorageDriverTransformer,
        vmid: &str,
        uri: &str,
    ) -> Result<PathBuf> {
        let uri = Url::parse(uri).unwrap();
        transform
            .resolve_disk(vmid, &uri, transform.find_backend(&uri).unwrap())
            .await
    }

    #[tokio::test]
    async fn redirected_owner_and_alias_share_the_key_reserved_before_login() {
        let state = SyntheticStorage::new("192.0.2.17", "192.0.2.18");
        let transform = synthetic_transformer(&state);
        let owner_uri = Url::parse("iscsi://192.0.2.17/iqn.test/0").unwrap();
        let before_login = ISCSIStorage::canonical_uri_at(&owner_uri, &state.root)
            .await
            .unwrap();
        let reserved_key = ISCSIStorage.resource_key(&before_login).unwrap();
        resolve_synthetic(&transform, "owner", owner_uri.as_str())
            .await
            .unwrap();
        let alias = "iscsi://192.0.2.18:3260/iqn.test/lun1";
        let path = resolve_synthetic(&transform, "borrower", alias)
            .await
            .unwrap();
        assert_eq!(
            path,
            PathBuf::from("/dev/disk/by-path/ip-192.0.2.17:3260-iscsi-iqn.test-lun-1")
        );
        assert_eq!(transform.lock().slots.len(), 1);
        assert_eq!(
            transform.holders(&reserved_key).await,
            Some((
                Ownership::Owned,
                vec!["borrower".to_owned(), "owner".to_owned()]
            ))
        );
        transform.release_vm("owner").await.unwrap();
        assert_eq!(state.logouts.load(Ordering::SeqCst), 0);
        assert_eq!(
            resolve_synthetic(&transform, "third", alias).await.unwrap(),
            path
        );
        transform.release_vm("third").await.unwrap();
        assert_eq!(state.logouts.load(Ordering::SeqCst), 0);
        transform.release_vm("borrower").await.unwrap();
        assert_eq!(state.logouts.load(Ordering::SeqCst), 1);
        assert_eq!(state.logins.load(Ordering::SeqCst), 1);
        assert_eq!(transform.lock().slots.len(), 0);
        tokio::fs::remove_dir_all(&state.root).await.unwrap();
    }

    #[tokio::test]
    async fn external_redirected_session_is_borrowed_under_one_persistent_key() {
        let state = SyntheticStorage::new("192.0.2.17", "192.0.2.18");
        synthetic_session(&state.root, 17, state.persistent, Some(state.runtime)).await;
        let transform = synthetic_transformer(&state);
        resolve_synthetic(&transform, "first", "iscsi://192.0.2.17/iqn.test/0")
            .await
            .unwrap();
        resolve_synthetic(&transform, "second", "iscsi://192.0.2.18/iqn.test/1")
            .await
            .unwrap();
        let key = transform.lock().slots.keys().next().cloned().unwrap();
        assert_eq!(transform.lock().slots.len(), 1);
        assert_eq!(
            transform.holders(&key).await,
            Some((
                Ownership::Borrowed,
                vec!["first".to_owned(), "second".to_owned()]
            ))
        );
        transform.release_vm("first").await.unwrap();
        transform.release_vm("second").await.unwrap();
        assert_eq!(state.logins.load(Ordering::SeqCst), 0);
        assert_eq!(state.logouts.load(Ordering::SeqCst), 0);
        assert!(
            ISCSITarget::try_from(&Url::parse("iscsi://192.0.2.17/iqn.test/0").unwrap())
                .unwrap()
                .session_exists_at(&state.root)
                .await
                .unwrap()
        );
        tokio::fs::remove_dir_all(&state.root).await.unwrap();
    }

    #[tokio::test]
    async fn hostname_owner_and_connected_alias_keep_the_prelogin_hostname_key() {
        let state = SyntheticStorage::new("missing-odorobo-node.invalid", "192.0.2.18");
        let transform = synthetic_transformer(&state);
        let owner = "iscsi://missing-odorobo-node.invalid/iqn.test/0";
        let before = ISCSIStorage::canonical_uri_at(&Url::parse(owner).unwrap(), &state.root)
            .await
            .unwrap();
        resolve_synthetic(&transform, "owner", owner).await.unwrap();
        let alias = "iscsi://192.0.2.18/iqn.test/1";
        resolve_synthetic(&transform, "borrower", alias)
            .await
            .unwrap();
        let after = ISCSIStorage::canonical_uri_at(&Url::parse(alias).unwrap(), &state.root)
            .await
            .unwrap();
        assert_eq!(
            ISCSIStorage.resource_key(&before).unwrap(),
            ISCSIStorage.resource_key(&after).unwrap()
        );
        transform.release_vm("owner").await.unwrap();
        assert_eq!(state.logouts.load(Ordering::SeqCst), 0);
        transform.release_vm("borrower").await.unwrap();
        assert_eq!(state.logouts.load(Ordering::SeqCst), 1);
        tokio::fs::remove_dir_all(&state.root).await.unwrap();
    }

    #[tokio::test]
    async fn dns_normalizes_hostname_session_but_preserves_actual_locator() {
        let root =
            std::env::temp_dir().join(format!("odorobo-iscsi-dns-{}", ulid::Ulid::generate()));
        synthetic_session(&root, 17, "localhost\n", Some("127.0.0.1\n")).await;
        let target =
            ISCSITarget::try_from(&Url::parse("iscsi://127.0.0.1/iqn.test/99").unwrap()).unwrap();
        let session = target
            .session_by_persistent_portal_at(&root)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(session.host, "localhost:3260");
        assert_eq!(
            session.to_device_path(),
            PathBuf::from("/dev/disk/by-path/ip-localhost:3260-iscsi-iqn.test-lun-99")
        );
        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    #[tokio::test]
    async fn identity_change_between_canonicalization_and_acquisition_is_refused() {
        let root =
            std::env::temp_dir().join(format!("odorobo-iscsi-key-race-{}", ulid::Ulid::generate()));
        let requested = Url::parse("iscsi://192.0.2.17/iqn.test/0").unwrap();
        let before = ISCSIStorage::canonical_uri_at(&requested, &root)
            .await
            .unwrap();
        synthetic_session(
            &root,
            17,
            "missing-odorobo-node.invalid",
            Some("192.0.2.17"),
        )
        .await;
        let target = ISCSITarget::try_from(&before).unwrap();
        assert!(
            target
                .has_matching_session_at(&root)
                .await
                .unwrap_err()
                .to_string()
                .contains("session identity changed")
        );
        let after = ISCSIStorage::canonical_uri_at(&requested, &root)
            .await
            .unwrap();
        assert_ne!(
            ISCSIStorage.resource_key(&before).unwrap(),
            ISCSIStorage.resource_key(&after).unwrap()
        );
        let canonical_target = ISCSITarget::try_from(&after).unwrap();
        assert!(
            canonical_target
                .has_matching_session_at(&root)
                .await
                .unwrap()
        );
        assert!(
            target
                .ensure_session_matches_reserved_key(&canonical_target)
                .is_err()
        );
        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    #[tokio::test]
    async fn hostname_alias_without_connected_identity_is_rejected_not_resolved_by_fresh_dns() {
        let root = std::env::temp_dir().join(format!(
            "odorobo-iscsi-no-runtime-{}",
            ulid::Ulid::generate()
        ));
        synthetic_session(&root, 17, "localhost", None).await;
        let numeric = Url::parse("iscsi://127.0.0.1/iqn.test/0").unwrap();
        assert!(
            ISCSIStorage::canonical_uri_at(&numeric, &root)
                .await
                .unwrap_err()
                .to_string()
                .contains("Cannot prove iSCSI alias identity")
        );
        let hostname = Url::parse("iscsi://localhost/iqn.test/0").unwrap();
        let canonical = ISCSIStorage::canonical_uri_at(&hostname, &root)
            .await
            .unwrap();
        assert_eq!(canonical.host_str(), Some("localhost"));
        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    #[tokio::test]
    async fn runtime_address_survives_dns_churn_and_lookup_failure() {
        let root =
            std::env::temp_dir().join(format!("odorobo-iscsi-runtime-{}", ulid::Ulid::generate()));
        synthetic_session(&root, 17, "localhost\n", Some("192.0.2.17\n")).await;
        let old =
            ISCSITarget::try_from(&Url::parse("iscsi://192.0.2.17/iqn.test/0").unwrap()).unwrap();
        assert_eq!(
            old.session_by_persistent_portal_at(&root)
                .await
                .unwrap()
                .unwrap()
                .host,
            "localhost:3260"
        );
        let new =
            ISCSITarget::try_from(&Url::parse("iscsi://127.0.0.1/iqn.test/0").unwrap()).unwrap();
        assert!(!new.session_exists_at(&root).await.unwrap());
        tokio::fs::write(
            root.join("iscsi_connection/connection17:0/persistent_address"),
            "missing-odorobo-node.invalid\n",
        )
        .await
        .unwrap();
        let session = old
            .session_by_persistent_portal_at(&root)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(session.host, "missing-odorobo-node.invalid:3260");
        assert_eq!(
            session.to_device_path(),
            PathBuf::from(
                "/dev/disk/by-path/ip-missing-odorobo-node.invalid:3260-iscsi-iqn.test-lun-0"
            )
        );
        assert!(session.session_exists_at(&root).await.unwrap());
        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    #[tokio::test]
    async fn unresolved_session_without_runtime_address_is_not_confirmed_absence() {
        let root =
            std::env::temp_dir().join(format!("odorobo-iscsi-unknown-{}", ulid::Ulid::generate()));
        synthetic_session(&root, 17, "missing-odorobo-node.invalid\n", None).await;
        let target =
            ISCSITarget::try_from(&Url::parse("iscsi://127.0.0.1/iqn.test/0").unwrap()).unwrap();
        drop(target.session_exists_at(&root).await.unwrap_err());
        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    #[tokio::test]
    async fn persistent_portal_match_never_reads_connected_address() {
        let root = std::env::temp_dir().join(format!(
            "odorobo-iscsi-recovering-{}",
            ulid::Ulid::generate()
        ));
        synthetic_session(&root, 17, "127.0.0.1\n", None).await;
        let unreadable_address = root.join("iscsi_connection/connection17:0/address");
        tokio::fs::create_dir_all(&unreadable_address)
            .await
            .unwrap();
        let target =
            ISCSITarget::try_from(&Url::parse("iscsi://127.0.0.1/iqn.test/0").unwrap()).unwrap();
        let session = target
            .session_by_persistent_portal_at(&root)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(session.host, "127.0.0.1:3260");
        let other =
            ISCSITarget::try_from(&Url::parse("iscsi://127.0.0.2/iqn.test/0").unwrap()).unwrap();
        drop(other.session_exists_at(&root).await.unwrap_err());
        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    #[test]
    fn recovering_connection_address_is_treated_as_missing() {
        for errno in [libc::ENOTCONN, libc::ENODEV, libc::ENOENT] {
            assert!(connected_address_unavailable(
                &std::io::Error::from_raw_os_error(errno)
            ));
        }
        for errno in [libc::EACCES, libc::EISDIR, libc::EIO] {
            assert!(!connected_address_unavailable(
                &std::io::Error::from_raw_os_error(errno)
            ));
        }
    }

    #[tokio::test]
    async fn different_persistent_portals_in_one_session_cannot_create_separate_keys() {
        let root = std::env::temp_dir().join(format!(
            "odorobo-iscsi-multi-connection-{}",
            ulid::Ulid::generate()
        ));
        synthetic_session(&root, 17, "192.0.2.17", Some("192.0.2.18")).await;
        let second = root.join("iscsi_connection/connection17:1");
        tokio::fs::create_dir_all(&second).await.unwrap();
        tokio::fs::write(second.join("persistent_address"), "192.0.2.19")
            .await
            .unwrap();
        tokio::fs::write(second.join("persistent_port"), "3260")
            .await
            .unwrap();
        tokio::fs::write(second.join("address"), "192.0.2.20")
            .await
            .unwrap();
        for host in ["192.0.2.17", "192.0.2.18", "192.0.2.19", "192.0.2.20"] {
            let uri = Url::parse(&format!("iscsi://{host}/iqn.test/0")).unwrap();
            assert!(
                ISCSIStorage::canonical_uri_at(&uri, &root)
                    .await
                    .unwrap_err()
                    .to_string()
                    .contains("inconsistent persistent portal identities")
            );
        }
        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    #[tokio::test]
    async fn multiple_matching_sessions_are_ambiguous_not_owned() {
        let root =
            std::env::temp_dir().join(format!("odorobo-iscsi-multiple-{}", ulid::Ulid::generate()));
        synthetic_session(&root, 17, "127.0.0.1\n", Some("127.0.0.1\n")).await;
        synthetic_session(&root, 18, "localhost\n", Some("127.0.0.1\n")).await;
        let target =
            ISCSITarget::try_from(&Url::parse("iscsi://127.0.0.1/iqn.test/0").unwrap()).unwrap();
        assert!(
            target
                .session_by_persistent_portal_at(&root)
                .await
                .unwrap_err()
                .to_string()
                .contains("Multiple iSCSI sessions")
        );
        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    #[test]
    fn zero_exit_or_session_presence_alone_does_not_prove_new_login() {
        let success = b"Logging in to target...\nLogin to [iface: default, target: iqn.test, portal: 127.0.0.1,3260] successful.\n";
        assert!(confirms_exactly_one_new_login(success, "iqn.test"));
        assert!(!confirms_exactly_one_new_login(success, "iqn.other"));
        assert!(!confirms_exactly_one_new_login(
            b"iscsiadm: 1 session requested, but 1 already present.\n",
            "iqn.test"
        ));
        assert!(!confirms_exactly_one_new_login(b"", "iqn.test"));
        let multiple = [success.as_slice(), success.as_slice()].concat();
        assert!(!confirms_exactly_one_new_login(&multiple, "iqn.test"));
    }

    #[test]
    fn ipv6_portals_keep_brackets_for_cli_but_not_by_path() {
        let target =
            ISCSITarget::try_from(&Url::parse("iscsi://[::1]/iqn.test/0").unwrap()).unwrap();
        // `iscsiadm -p` takes the bracketed portal
        assert_eq!(target.host, "[::1]:3260");
        assert_eq!(split_portal(&target.host).unwrap(), ("::1", 3260));
        assert_eq!(format_portal("::1", 3260), "[::1]:3260");
        // path_id prints persistent_address as-is, which has no brackets
        assert_eq!(
            target.to_device_path(),
            PathBuf::from("/dev/disk/by-path/ip-::1:3260-iscsi-iqn.test-lun-0")
        );
        let target = ISCSITarget {
            host: format_portal("fd00:1::17", 3261),
            iqn: "iqn.test".to_owned(),
            lun: 3,
        };
        assert_eq!(
            target.to_device_path(),
            PathBuf::from("/dev/disk/by-path/ip-fd00:1::17:3261-iscsi-iqn.test-lun-3")
        );
    }

    #[tokio::test]
    async fn ipv6_session_by_path_uses_raw_persistent_address() {
        let root =
            std::env::temp_dir().join(format!("odorobo-iscsi-ipv6-{}", ulid::Ulid::generate()));
        synthetic_session(&root, 17, "fd00::17\n", Some("fd00::17\n")).await;
        let target =
            ISCSITarget::try_from(&Url::parse("iscsi://[fd00::17]/iqn.test/1").unwrap()).unwrap();
        let session = target
            .session_by_persistent_portal_at(&root)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(session.host, "[fd00::17]:3260");
        assert_eq!(
            session.to_device_path(),
            PathBuf::from("/dev/disk/by-path/ip-fd00::17:3260-iscsi-iqn.test-lun-1")
        );
        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    #[test]
    fn large_luns_use_systemd_path_id_hex_format() {
        // values worked out by hand from format_lun_number in systemd's
        // src/udev/udev-builtin-path_id.c
        for (lun, name) in [
            (0, "lun-0"),
            (255, "lun-255"),
            (256, "lun-0x0100000000000000"),
            (0x4100, "lun-0x4100000000000000"),
            (0x0001_0002, "lun-0x0002000100000000"),
            (u32::MAX, "lun-0xffffffff00000000"),
        ] {
            assert_eq!(format_lun(lun), name, "{lun}");
            let target = ISCSITarget {
                host: "10.0.0.1:3260".to_owned(),
                iqn: "iqn.test".to_owned(),
                lun,
            };
            assert_eq!(
                target.to_device_path(),
                PathBuf::from(format!(
                    "/dev/disk/by-path/ip-10.0.0.1:3260-iscsi-iqn.test-{name}"
                ))
            );
        }
    }

    #[test]
    fn credentials_in_iscsi_uris_are_rejected() {
        for input in [
            "iscsi://user:secret@san/iqn.x:tgt/1",
            "iscsi://user@san/iqn.x:tgt/1",
            "iscsi://:secret@san/iqn.x:tgt/1",
        ] {
            let error = ISCSITarget::parse_uri(input).unwrap_err();
            assert!(
                error.to_string().contains("credentials"),
                "{input}: {error:#}"
            );
            let uri = Url::parse(input).unwrap();
            assert!(ISCSITarget::try_from(&uri).is_err(), "accepted {input}");
            assert!(ISCSIStorage.resource_key(&uri).is_err(), "accepted {input}");
        }
    }

    #[test]
    fn test_iscsi_target_parsing() {
        let uri =
            Url::parse("iscsi://target.example.com:3260/iqn.2024-01.com.example:target1/lun0")
                .unwrap();
        let target = ISCSITarget::try_from(&uri).unwrap();
        println!("{target:?}");
        assert_eq!(target.host, "target.example.com:3260");
        assert_eq!(target.iqn, "iqn.2024-01.com.example:target1");
        assert_eq!(target.lun, 0);
        let uri2 =
            Url::parse("iscsi://target.example.com/iqn.2024-01.com.example:target1/0").unwrap();
        let target2 = ISCSITarget::try_from(&uri2).unwrap();
        println!("{target2:?}");
        assert_eq!(target2.host, "target.example.com:3260");
        assert_eq!(target2.iqn, "iqn.2024-01.com.example:target1");
        assert_eq!(target2.lun, 0);
    }

    #[test]
    fn test_iscsi_lossless_conversion() {
        let uri = Url::parse("iscsi://target.example.com:3260/iqn.2024-01.com.example:target1/0")
            .unwrap();
        let target = ISCSITarget::try_from(&uri).unwrap();
        let reconstructed_uri = format!("iscsi://{}/{}/{}", target.host, target.iqn, target.lun);
        assert_eq!(uri.as_str(), reconstructed_uri);
    }

    #[test]
    fn test_iscsi_uri_to_device_path() {
        let uri =
            Url::parse("iscsi://target.example.com:3260/iqn.2026-03.com.fyrastack:test/0").unwrap();
        let actual_device_path = "/dev/disk/by-path/ip-target.example.com:3260-iscsi-iqn.2026-03.com.fyrastack:test-lun-0";
        let target = ISCSITarget::try_from(&uri).unwrap();
        let device_path = target.to_device_path().display().to_string();
        println!("Device path: {device_path}");
        assert_eq!(device_path, actual_device_path);
    }

    #[test]
    fn test_iscsi_nonzero_lun_from_uri() {
        // both numeric (/1) and prefixed (/lun1) URI forms for LUN > 0
        let uri_numeric =
            Url::parse("iscsi://target.example.com:3260/iqn.2026-03.com.fyrastack:boot/1").unwrap();
        let t1 = ISCSITarget::try_from(&uri_numeric).unwrap();
        assert_eq!(t1.lun, 1);

        let uri_prefixed =
            Url::parse("iscsi://target.example.com:3260/iqn.2026-03.com.fyrastack:boot/lun1")
                .unwrap();
        let t2 = ISCSITarget::try_from(&uri_prefixed).unwrap();
        assert_eq!(t2.lun, 1);
    }

    #[test]
    fn accepts_well_formed_iscsi_uris() {
        for (input, host, lun) in [
            (
                "iscsi://san/iqn.2026-03.com.fyrastack:boot/0",
                "san:3260",
                0,
            ),
            (
                "iscsi://san:3261/iqn.2026-03.com.fyrastack:boot/7",
                "san:3261",
                7,
            ),
            (
                "iscsi://[::1]/iqn.2026-03.com.fyrastack:boot/lun2",
                "[::1]:3260",
                2,
            ),
            (
                "iscsi://san/iqn.2026-03.com.fyrastack:boot/4294967295",
                "san:3260",
                u32::MAX,
            ),
        ] {
            let target = ISCSITarget::parse_uri(input).unwrap_or_else(|error| {
                panic!("rejected {input}: {error:#}");
            });
            assert_eq!(target.host, host, "{input}");
            assert_eq!(target.iqn, "iqn.2026-03.com.fyrastack:boot", "{input}");
            assert_eq!(target.lun, lun, "{input}");
        }
    }

    #[test]
    fn rejects_malformed_iscsi_uris_instead_of_guessing_lun_0() {
        for input in [
            // malformed LUNs, which must not fall back to LUN 0
            "iscsi://san/iqn.x:tgt/lun-1",
            "iscsi://san/iqn.x:tgt/-1",
            "iscsi://san/iqn.x:tgt/+1",
            "iscsi://san/iqn.x:tgt/1a",
            "iscsi://san/iqn.x:tgt/0x1",
            "iscsi://san/iqn.x:tgt/4294967296",
            "iscsi://san/iqn.x:tgt/lun",
            "iscsi://san/iqn.x:tgt/",
            "iscsi://san/iqn.x:tgt",
            "iscsi://san/",
            "iscsi://san",
            // extra, empty, or missing segments
            "iscsi://san/iqn.x:tgt/1/garbage",
            "iscsi://san/iqn.x:tgt/1/",
            "iscsi://san//1",
            "iscsi:///iqn.x:tgt/1",
            "iscsi://san/iqn.x:tgt/1?id=disk",
            "iscsi://san/iqn.x:tgt/1#frag",
            // encoded names aren't decoded, so they'd log into the wrong target
            "iscsi://san/iqn.x%3Atgt/1",
            "iscsi://san/iqn.x:has space/1",
            "iscsi://s%61n/iqn.x:tgt/1",
        ] {
            let error = ISCSITarget::parse_uri(input);
            assert!(error.is_err(), "accepted {input}");
            if let Ok(uri) = Url::parse(input) {
                assert!(ISCSITarget::try_from(&uri).is_err(), "accepted {input}");
            }
        }
    }

    #[test]
    fn rejects_iscsi_uris_the_url_parser_would_rewrite() {
        for input in [
            "iscsi://san/iqn.x:other/../iqn.x:tgt/1",
            "iscsi://san/./iqn.x:tgt/1",
            "iscsi://san/iqn.x:tgt/\t1",
            " iscsi://san/iqn.x:tgt/1",
            "ISCSI://san/iqn.x:tgt/1",
        ] {
            assert!(ISCSITarget::parse_uri(input).is_err(), "accepted {input:?}");
        }
    }

    #[test]
    fn portal_host_must_be_an_ip_or_a_plain_hostname() {
        for input in [
            "iscsi://san,1:3261/iqn.x:tgt/0",
            "iscsi://san;x/iqn.x:tgt/0",
            "iscsi://san=x/iqn.x:tgt/0",
            "iscsi://-san/iqn.x:tgt/0",
            "iscsi://san..example/iqn.x:tgt/0",
            "iscsi://san:0/iqn.x:tgt/0",
        ] {
            assert!(ISCSITarget::parse_uri(input).is_err(), "accepted {input}");
        }
        for input in [
            "iscsi://san-01.example.com:3261/iqn.x:tgt/0",
            "iscsi://192.0.2.17/iqn.x:tgt/0",
            "iscsi://[fd00::17]/iqn.x:tgt/0",
        ] {
            ISCSITarget::parse_uri(input).unwrap();
        }
    }

    #[test]
    fn leases_from_older_agents_without_a_lun_still_release() {
        for input in ["iscsi://san:3260/iqn.x:tgt", "iscsi://san:3260/iqn.x:tgt/"] {
            let uri = Url::parse(input).unwrap();
            drop(ISCSITarget::try_from(&uri).unwrap_err());
            let target = ISCSITarget::from_lease(&uri).unwrap();
            assert_eq!(target.iqn, "iqn.x:tgt");
            assert_eq!(target.lun, 0);
        }
        let uri = Url::parse("iscsi://san:3260/iqn.x:tgt/1a").unwrap();
        drop(ISCSITarget::from_lease(&uri).unwrap_err());
    }

    #[tokio::test]
    async fn malformed_lun_fails_before_any_login() {
        let uri = Url::parse("iscsi://192.0.2.17/iqn.test/1a").unwrap();
        let error = ISCSIStorage.canonical_uri(&uri).await.unwrap_err();
        assert!(error.to_string().contains("LUN"), "{error:#}");
        drop(
            ISCSIStorage
                .acquire(&uri)
                .await
                .expect_err("acquire must fail"),
        );
        drop(ISCSIStorage.resource_key(&uri).unwrap_err());
    }
}
