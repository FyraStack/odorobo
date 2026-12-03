use crate::ch_driver::{VMInstance, transform::ConfigTransform};
use async_trait::async_trait;
use cloud_hypervisor_client::models::VmConfig;
use lease_file::PersistedLease;
use stable_eyre::{
    Result,
    eyre::{WrapErr, eyre},
};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError},
    time::Duration,
};
use tracing::warn;
use url::Url;

mod command;
mod file;
mod iscsi;
mod lease_file;
mod rbd;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ownership {
    Owned,
    Borrowed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Acquisition {
    pub ownership: Ownership,
    // the exact local thing our command created, like the /dev/rbdN that
    // `rbd device map` printed. resolve and release go by this instead of
    // looking the resource up again and grabbing whatever matches first
    pub handle: Option<PathBuf>,
}

impl Acquisition {
    pub const fn borrowed() -> Self {
        Self {
            ownership: Ownership::Borrowed,
            handle: None,
        }
    }

    pub const fn owned_handle(handle: PathBuf) -> Self {
        Self {
            ownership: Ownership::Owned,
            handle: Some(handle),
        }
    }
}

impl From<Ownership> for Acquisition {
    fn from(ownership: Ownership) -> Self {
        Self {
            ownership,
            handle: None,
        }
    }
}

#[async_trait]
pub trait StorageDriver: Send + Sync {
    fn scheme(&self) -> &'static str;

    async fn canonical_uri(&self, uri: &Url) -> Result<Url> {
        let mut uri = uri.clone();
        uri.set_query(None);
        uri.set_fragment(None);
        Ok(uri)
    }

    fn resource_key(&self, uri: &Url) -> Result<String> {
        Ok(uri.to_string())
    }

    async fn acquire(&self, uri: &Url) -> Result<Acquisition>;

    async fn is_attached(&self, uri: &Url) -> Result<bool>;

    // `handle` is whatever the owning acquisition recorded, and every VM leasing
    // the same resource gets the same one
    async fn resolve(&self, uri: &Url, handle: Option<&Path>) -> Result<PathBuf>;

    async fn release(&self, uri: &Url, handle: Option<&Path>) -> Result<()>;
}

const UDEV_POLL: Duration = Duration::from_millis(100);
// how long resolve waits for a udev symlink (RBD's /dev/rbd/<pool>/<image>,
// iSCSI's /dev/disk/by-path link) to show up after acquiring
const UDEV_WAIT: Duration = Duration::from_secs(10);

// with a `target`, the link also has to point at it, so a stale or reused link
// for something else doesn't count
async fn wait_for_udev_link(link: &Path, target: Option<&Path>, wait: Duration) -> bool {
    let started = tokio::time::Instant::now();
    loop {
        if let Ok(resolved) = tokio::fs::canonicalize(link).await {
            let Some(target) = target else {
                return true;
            };
            let target = tokio::fs::canonicalize(target)
                .await
                .unwrap_or_else(|_| target.to_path_buf());
            if resolved == target {
                return true;
            }
        }
        if started.elapsed() >= wait {
            return false;
        }
        tokio::time::sleep(UDEV_POLL).await;
    }
}

struct KeyState {
    uri: Url,
    backend: Arc<dyn StorageDriver>,
    ownership: Ownership,
    handle: Option<PathBuf>,
    vmids: HashSet<String>,
    failed_release: Option<String>,
}

type Slot = Arc<tokio::sync::Mutex<Option<KeyState>>>;

#[derive(Default)]
struct Registry {
    slots: HashMap<String, Slot>,
    vm_keys: HashMap<String, Vec<String>>,
    restored: bool,
}

impl Registry {
    fn remember(&mut self, vmid: &str, key: &str) {
        let keys = self.vm_keys.entry(vmid.to_owned()).or_default();
        if !keys.iter().any(|known| known == key) {
            keys.push(key.to_owned());
        }
    }

    fn forget(&mut self, vmid: &str, key: &str) {
        if let Some(keys) = self.vm_keys.get_mut(vmid) {
            keys.retain(|known| known != key);
            if keys.is_empty() {
                self.vm_keys.remove(vmid);
            }
        }
    }
}

fn process_wide_registry() -> Arc<Mutex<Registry>> {
    static REGISTRY: OnceLock<Arc<Mutex<Registry>>> = OnceLock::new();
    Arc::clone(REGISTRY.get_or_init(Arc::default))
}

pub struct StorageDriverTransformer {
    backends: Vec<Arc<dyn StorageDriver>>,
    registry: Arc<Mutex<Registry>>,
    lease_root: Option<PathBuf>,
}

impl StorageDriverTransformer {
    pub fn new() -> Self {
        Self {
            backends: vec![],
            registry: process_wide_registry(),
            lease_root: Some(VMInstance::runtime_root()),
        }
    }

    pub fn with_backend<B: StorageDriver + 'static>(mut self, backend: B) -> Self {
        self.backends.push(Arc::new(backend));
        self
    }

    fn find_backend(&self, uri: &Url) -> Option<&Arc<dyn StorageDriver>> {
        self.backends.iter().find(|b| b.scheme() == uri.scheme())
    }

    fn lock(&self) -> MutexGuard<'_, Registry> {
        self.registry.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /* the in-memory registry is gone after an agent restart, so the first access
     * rebuilds it from every VM's lease file at once
     *
     * all VMs at once matters bc a resource shared by several VMs has to keep all of
     * its holders, or tearing down one of them would log out the others' disk
     */
    fn restored_registry(&self) -> Result<MutexGuard<'_, Registry>> {
        let mut registry = self.lock();
        let Some(root) = self.lease_root.as_deref().filter(|_| !registry.restored) else {
            return Ok(registry);
        };
        let persisted = lease_file::load_all(root)
            .wrap_err_with(|| format!("Failed to load storage leases from {}", root.display()))?;
        let mut states = HashMap::<String, KeyState>::new();
        for (vmid, leases) in persisted {
            for lease in leases {
                let Some(backend) = self.find_backend(&lease.uri) else {
                    warn!(
                        vmid,
                        uri = lease.uri.as_str(),
                        "No storage backend for persisted lease, leaving it unmanaged"
                    );
                    continue;
                };
                registry.remember(&vmid, &lease.key);
                states
                    .entry(lease.key)
                    .or_insert_with(|| KeyState {
                        uri: lease.uri,
                        backend: Arc::clone(backend),
                        ownership: Ownership::Owned,
                        handle: lease.handle,
                        vmids: HashSet::new(),
                        failed_release: None,
                    })
                    .vmids
                    .insert(vmid.clone());
            }
        }
        for (key, state) in states {
            registry
                .slots
                .insert(key, Arc::new(tokio::sync::Mutex::new(Some(state))));
        }
        registry.restored = true;
        Ok(registry)
    }

    /* only drop an empty slot when nobody else holds it, otherwise a waiter could
     * attach into a slot that's no longer in the map and we'd end up with two
     * states for one key. callers have to hold the slot's lock while calling this
     */
    fn prune(&self, key: &str, slot: &Slot) {
        let mut registry = self.lock();
        if Arc::strong_count(slot) == 2 {
            registry.slots.remove(key);
        }
    }

    async fn resolve_disk(
        &self,
        vmid: &str,
        uri: &Url,
        backend: &Arc<dyn StorageDriver>,
    ) -> Result<PathBuf> {
        let uri = backend.canonical_uri(uri).await?;
        let key = backend.resource_key(&uri)?;
        let acquired = self.acquire(vmid, &key, &uri, backend).await;
        let persisted = self.persist(vmid).await;
        let handle = acquired?;
        persisted?;
        backend.resolve(&uri, handle.as_deref()).await
    }

    async fn acquire(
        &self,
        vmid: &str,
        key: &str,
        uri: &Url,
        backend: &Arc<dyn StorageDriver>,
    ) -> Result<Option<PathBuf>> {
        let slot = {
            let mut registry = self.restored_registry()?;
            registry.remember(vmid, key);
            Arc::clone(registry.slots.entry(key.to_owned()).or_default())
        };
        let mut guard = slot.lock().await;
        if let Some(state) = guard.as_mut() {
            if let Some(error) = &state.failed_release {
                return Err(eyre!(
                    "Storage {key} has a failed release ({error}); retry cleanup before reuse"
                ));
            }
            state.vmids.insert(vmid.to_owned());
            return Ok(state.handle.clone());
        }
        let (acquisition, result) = match backend.acquire(uri).await {
            Ok(acquisition) => {
                let handle = acquisition.handle.clone();
                (Some(acquisition), Ok(handle))
            }
            Err(error) => match backend.is_attached(uri).await {
                Ok(attached) => (
                    attached.then(|| Acquisition::from(Ownership::Owned)),
                    Err(error),
                ),
                Err(probe_error) => (
                    None,
                    Err(eyre!(
                        "{error:#}; also failed to check whether {key} is attached: {probe_error:#}"
                    )),
                ),
            },
        };
        if let Some(Acquisition { ownership, handle }) = acquisition {
            *guard = Some(KeyState {
                uri: uri.clone(),
                backend: Arc::clone(backend),
                ownership,
                handle,
                vmids: HashSet::from([vmid.to_owned()]),
                failed_release: None,
            });
        } else {
            self.prune(key, &slot);
        }
        drop(guard);
        result
    }

    pub async fn release_vm(&self, vmid: &str) -> Result<()> {
        let keys = self
            .restored_registry()?
            .vm_keys
            .get(vmid)
            .cloned()
            .unwrap_or_default();
        let mut errors = Vec::new();
        for key in keys.iter().rev() {
            if let Err(error) = self.release(vmid, key).await {
                errors.push(format!("{key}: {error:#}"));
            }
        }
        if let Err(error) = self.persist(vmid).await {
            errors.push(format!("{error:#}"));
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(eyre!("Failed to release storage: {}", errors.join("; ")))
        }
    }

    async fn release(&self, vmid: &str, key: &str) -> Result<()> {
        let slot = self.lock().slots.get(key).cloned();
        let Some(slot) = slot else {
            self.lock().forget(vmid, key);
            return Ok(());
        };
        let mut guard = slot.lock().await;
        let Some(state) = guard.as_mut().filter(|state| state.vmids.contains(vmid)) else {
            self.lock().forget(vmid, key);
            return Ok(());
        };
        let last_holder = state.vmids.len() == 1;
        if last_holder
            && state.ownership == Ownership::Owned
            && let Err(error) = state
                .backend
                .release(&state.uri, state.handle.as_deref())
                .await
        {
            match state.backend.is_attached(&state.uri).await {
                Ok(false) => warn!(
                    key,
                    "Storage release failed but it's detached anyway: {error:#}"
                ),
                Ok(true) => {
                    state.failed_release = Some(format!("{error:#}"));
                    return Err(error);
                }
                Err(probe_error) => {
                    state.failed_release = Some(format!("{error:#}"));
                    return Err(eyre!(
                        "{error:#}; also failed to check whether {key} is still attached: {probe_error:#}"
                    ));
                }
            }
        }
        if last_holder {
            *guard = None;
            self.prune(key, &slot);
        } else {
            state.vmids.remove(vmid);
        }
        drop(guard);
        self.lock().forget(vmid, key);
        Ok(())
    }

    async fn persist(&self, vmid: &str) -> Result<()> {
        let Some(root) = &self.lease_root else {
            return Ok(());
        };
        let slots: Vec<(String, Slot)> = {
            let registry = self.lock();
            registry
                .vm_keys
                .get(vmid)
                .into_iter()
                .flatten()
                .filter_map(|key| Some((key.clone(), Arc::clone(registry.slots.get(key)?))))
                .collect()
        };
        let mut leases = Vec::new();
        for (key, slot) in slots {
            if let Some(state) = slot.lock().await.as_ref()
                && state.ownership == Ownership::Owned
                && state.vmids.contains(vmid)
            {
                leases.push(PersistedLease {
                    key,
                    uri: state.uri.clone(),
                    handle: state.handle.clone(),
                });
            }
        }
        lease_file::save(root, vmid, leases)
            .wrap_err_with(|| format!("Failed to persist storage leases for VM {vmid}"))
    }

    #[cfg(test)]
    async fn holders(&self, key: &str) -> Option<(Ownership, Vec<String>)> {
        let slot = self.lock().slots.get(key).cloned()?;
        let (ownership, mut vmids) = slot
            .lock()
            .await
            .as_ref()
            .map(|state| (state.ownership, Vec::from_iter(state.vmids.iter().cloned())))?;
        vmids.sort();
        Some((ownership, vmids))
    }
}

impl Default for StorageDriverTransformer {
    fn default() -> Self {
        Self::new()
            .with_backend(file::FileStorage)
            .with_backend(rbd::RbdStorage)
            .with_backend(iscsi::ISCSIStorage)
    }
}

fn raw_uri_scheme(path: &str) -> Option<String> {
    // the URL parser ignores these characters in parts of its input and trims
    // leading C0 controls and spaces. we only mirror that preprocessing so we can
    // spot malformed supported URIs. validation still uses `path` as-is.
    // we skip trailing trimming since it can never change the scheme
    let normalized: String = path
        .chars()
        .filter(|&character| !matches!(character, '\t' | '\n' | '\r'))
        .skip_while(|&character| character <= '\u{20}')
        .collect();

    let (scheme, _) = normalized.split_once(':')?;
    let mut characters = scheme.chars();
    // the parser lowercases schemes, so match that to catch e.g. `RBD://`
    (characters.next()?.is_ascii_alphabetic()
        && characters.all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '+' | '-' | '.')
        }))
    .then(|| scheme.to_ascii_lowercase())
}

fn parse_storage_uri(path: &str) -> Result<Option<Url>> {
    match Url::parse(path) {
        Ok(uri) => {
            // check every URL the parser thinks is RBD or iSCSI against the
            // original input. this rejects casing and parser cleanup/normalization
            // instead of quietly mapping a fixed-up URI
            match uri.scheme() {
                "rbd" => {
                    rbd::RbdImage::parse_uri(path)?;
                }
                "iscsi" => {
                    iscsi::ISCSITarget::parse_uri(path)?;
                }
                _ => {}
            }
            Ok(Some(uri))
        }
        // same case-insensitive scheme check for every built-in backend, so
        // `ISCSI://[` or `FILE://[` fails closed just like `RBD://[`
        Err(error)
            if matches!(
                raw_uri_scheme(path).as_deref(),
                Some("rbd" | "iscsi" | "file")
            ) =>
        {
            Err(eyre!("Invalid supported storage URI: {error}"))
        }
        // plain local paths like `/var/lib/disk.img` are supposed to land here
        // and get left alone. only warn when the input looks like a URI
        Err(error) => {
            if let Some(scheme) = raw_uri_scheme(path) {
                warn!(
                    scheme,
                    path,
                    %error,
                    "Disk path looks like a URI but failed to parse, leaving disk path unchanged"
                );
            }
            Ok(None)
        }
    }
}

#[async_trait]
impl ConfigTransform for StorageDriverTransformer {
    async fn teardown(&self, vmid: &str, _config: &mut VmConfig) -> Result<()> {
        self.release_vm(vmid).await
    }

    async fn transform(&self, vmid: &str, config: &mut VmConfig) -> Result<()> {
        let Some(disks) = config.disks.as_mut() else {
            return Ok(());
        };

        for disk in disks {
            let Some(path) = disk.path.as_deref() else {
                continue;
            };
            let Some(uri) = parse_storage_uri(path)? else {
                continue;
            };
            let Some(backend) = self.find_backend(&uri) else {
                warn!(
                    scheme = uri.scheme(),
                    path,
                    "No storage backend registered for URI scheme, leaving disk path unchanged"
                );
                continue;
            };
            let resolved = self.resolve_disk(vmid, &uri, backend).await?;
            let new_disk_id = uri
                .clone()
                .query_pairs_mut()
                .append_pair("id", disk.id.as_deref().unwrap_or("<unknown>"))
                .finish()
                .to_string();
            disk.id = Some(new_disk_id);
            disk.path = Some(resolved.to_string_lossy().into_owned());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cloud_hypervisor_client::models::DiskConfig;

    #[derive(Default)]
    struct MockState {
        acquisitions: Vec<String>,
        releases: Vec<String>,
        attached: HashSet<String>,
        fail_release_once: bool,
        fail_probe: bool,
        handle: Option<PathBuf>,
        resolved_handles: Vec<Option<PathBuf>>,
        released_handles: Vec<Option<PathBuf>>,
    }

    struct MockStorage(Arc<Mutex<MockState>>);

    #[async_trait]
    impl StorageDriver for MockStorage {
        fn scheme(&self) -> &'static str {
            "mock"
        }

        async fn acquire(&self, uri: &Url) -> Result<Acquisition> {
            let mut state = self.0.lock().unwrap();
            state.acquisitions.push(uri.to_string());
            let result = match uri.path() {
                "/fail-acquire" => return Err(eyre!("acquisition failed without resources")),
                "/borrowed" => return Ok(Acquisition::borrowed()),
                "/fail-but-attached" => Err(eyre!("login timed out after the session came up")),
                _ => Ok(state
                    .handle
                    .clone()
                    .map_or_else(|| Ownership::Owned.into(), Acquisition::owned_handle)),
            };
            state.attached.insert(uri.to_string());
            drop(state);
            result
        }

        async fn is_attached(&self, uri: &Url) -> Result<bool> {
            let state = self.0.lock().unwrap();
            if state.fail_probe {
                return Err(eyre!("probe failed"));
            }
            Ok(state.attached.contains(uri.as_str()))
        }

        async fn resolve(&self, uri: &Url, handle: Option<&Path>) -> Result<PathBuf> {
            self.0
                .lock()
                .unwrap()
                .resolved_handles
                .push(handle.map(Path::to_owned));
            if uri.path() == "/fail-resolve" {
                return Err(eyre!("device discovery failed"));
            }
            Ok(PathBuf::from("/dev/mock"))
        }

        async fn release(&self, uri: &Url, handle: Option<&Path>) -> Result<()> {
            let mut state = self.0.lock().unwrap();
            state.releases.push(uri.to_string());
            state.released_handles.push(handle.map(Path::to_owned));
            if std::mem::take(&mut state.fail_release_once) {
                return Err(eyre!("release failed"));
            }
            state.attached.remove(uri.as_str());
            drop(state);
            Ok(())
        }
    }

    fn transformer_with(
        state: &Arc<Mutex<MockState>>,
        registry: &Arc<Mutex<Registry>>,
        lease_root: Option<&Path>,
    ) -> StorageDriverTransformer {
        StorageDriverTransformer {
            registry: Arc::clone(registry),
            lease_root: lease_root.map(Path::to_owned),
            ..StorageDriverTransformer::new()
                .with_backend(file::FileStorage)
                .with_backend(MockStorage(Arc::clone(state)))
        }
    }

    fn transformer(state: &Arc<Mutex<MockState>>) -> StorageDriverTransformer {
        transformer_with(state, &Arc::default(), None)
    }

    fn lease_root() -> PathBuf {
        std::env::temp_dir().join(format!("odorobo-storage-leases-{}", ulid::Ulid::generate()))
    }

    #[test]
    fn malformed_supported_storage_uri_syntax_is_not_passed_through() {
        for path in [
            "rbd://[",
            "RBD://[",
            "file://[",
            "rbd://pool/../other-image",
            "rbd://pool/a/../image",
            "rbd://pool/a/%2e%2e/image",
            "RBD://pool/image",
            "rBd://pool/image",
            " rbd://pool/image",
            "\trbd://pool/image",
            "rbd://pool/\nimage",
            "\u{1}rbd://pool/image",
            "ISCSI://san/iqn.test/0",
            "iscsi://san/iqn.other/../iqn.test/0",
            "iscsi://san/iqn.test/1a",
            "iscsi://san/iqn.test/0/extra",
        ] {
            assert!(parse_storage_uri(path).is_err(), "accepted {path:?}");
        }
        assert!(
            parse_storage_uri("/var/lib/odorobo/disk.raw")
                .unwrap()
                .is_none()
        );
        assert!(
            parse_storage_uri("custom://storage/disk")
                .unwrap()
                .is_some()
        );
        assert!(parse_storage_uri("rbd://pool/image").unwrap().is_some());
        assert!(
            parse_storage_uri("iscsi://san/iqn.test/lun1")
                .unwrap()
                .is_some()
        );
        assert!(
            parse_storage_uri("rbd://rbd-pool_1.ssd/image")
                .unwrap()
                .is_some()
        );
        // Ceph pool names are case-sensitive and the url crate leaves non-special
        // hosts alone, so mixed case is passed through as-is
        assert_eq!(
            parse_storage_uri("rbd://UPPER/image")
                .unwrap()
                .unwrap()
                .host_str(),
            Some("UPPER")
        );
        for path in ["ISCSI://[", "FILE://["] {
            assert!(parse_storage_uri(path).is_err(), "accepted {path:?}");
        }
    }

    #[tokio::test]
    async fn udev_wait_only_accepts_links_to_the_expected_target() {
        let root = std::env::temp_dir().join(format!("odorobo-udev-{}", ulid::Ulid::generate()));
        tokio::fs::create_dir_all(&root).await.unwrap();
        let ours = root.join("rbd3");
        let other = root.join("rbd4");
        tokio::fs::write(&ours, "").await.unwrap();
        tokio::fs::write(&other, "").await.unwrap();
        let link = root.join("link");
        let wait = Duration::from_millis(50);
        assert!(!wait_for_udev_link(&link, None, wait).await);
        tokio::fs::symlink(&other, &link).await.unwrap();
        assert!(wait_for_udev_link(&link, None, wait).await);
        assert!(wait_for_udev_link(&link, Some(&other), wait).await);
        assert!(!wait_for_udev_link(&link, Some(&ours), wait).await);
        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    #[tokio::test]
    async fn owner_handle_reaches_every_resolve_and_the_final_release() {
        let state = Arc::new(Mutex::new(MockState {
            handle: Some(PathBuf::from("/dev/rbd3")),
            ..MockState::default()
        }));
        let transform = transformer(&state);
        transform
            .transform("owner", &mut config(&["mock://handle/disk"]))
            .await
            .unwrap();
        transform
            .transform("borrower", &mut config(&["mock://handle/disk"]))
            .await
            .unwrap();
        transform.release_vm("owner").await.unwrap();
        transform.release_vm("borrower").await.unwrap();
        let ours = Some(PathBuf::from("/dev/rbd3"));
        let state = state.lock().unwrap();
        assert_eq!(state.resolved_handles, [ours.clone(), ours.clone()]);
        assert_eq!(state.released_handles, [ours]);
    }

    #[tokio::test]
    async fn restarted_agent_releases_with_the_persisted_handle() {
        let state = Arc::new(Mutex::new(MockState {
            handle: Some(PathBuf::from("/dev/rbd3")),
            ..MockState::default()
        }));
        let root = lease_root();
        transformer_with(&state, &Arc::default(), Some(&root))
            .transform("vm", &mut config(&["mock://handle/persisted"]))
            .await
            .unwrap();
        assert_eq!(
            lease_file::load(&root, "vm").unwrap()[0].handle,
            Some(PathBuf::from("/dev/rbd3"))
        );

        transformer_with(&state, &Arc::default(), Some(&root))
            .teardown("vm", &mut VmConfig::default())
            .await
            .unwrap();
        assert_eq!(
            state.lock().unwrap().released_handles,
            [Some(PathBuf::from("/dev/rbd3"))]
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    struct RbdMockStorage(Arc<Mutex<MockState>>);

    #[async_trait]
    impl StorageDriver for RbdMockStorage {
        fn scheme(&self) -> &'static str {
            "rbd"
        }

        async fn acquire(&self, uri: &Url) -> Result<Acquisition> {
            self.0.lock().unwrap().acquisitions.push(uri.to_string());
            Ok(Ownership::Owned.into())
        }

        async fn is_attached(&self, _uri: &Url) -> Result<bool> {
            Ok(false)
        }

        async fn resolve(&self, _uri: &Url, _handle: Option<&Path>) -> Result<PathBuf> {
            Ok(PathBuf::from("/dev/fake-rbd"))
        }

        async fn release(&self, uri: &Url, _handle: Option<&Path>) -> Result<()> {
            self.0.lock().unwrap().releases.push(uri.to_string());
            Ok(())
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn malformed_rbd_uris_are_rejected_before_backend_or_lease_changes() {
        let state = Arc::new(Mutex::new(MockState::default()));
        let registry = Arc::<Mutex<Registry>>::default();
        let transformer = StorageDriverTransformer {
            registry: Arc::clone(&registry),
            lease_root: None,
            ..StorageDriverTransformer::new().with_backend(RbdMockStorage(Arc::clone(&state)))
        };

        for (index, path) in [
            "RBD://pool/image",
            "rBd://pool/image",
            " rbd://pool/image",
            "\trbd://pool/image",
            "rbd://pool/\nimage",
            "\u{1}rbd://pool/image",
            "rbd://pool/a/../image",
            "rbd://pool/a/%2e%2e/image",
            "RBD://[",
        ]
        .into_iter()
        .enumerate()
        {
            let vmid = format!("malformed-rbd-{index}");
            let mut vm_config = config(&[path]);
            let error = transformer
                .transform(&vmid, &mut vm_config)
                .await
                .expect_err("an invalid RBD source must fail closed");
            assert!(error.to_string().contains("RBD") || error.to_string().contains("URI"));
            assert_eq!(
                vm_config.disks.as_ref().unwrap()[0].path.as_deref(),
                Some(path)
            );
            assert_eq!(
                vm_config.disks.as_ref().unwrap()[0].id.as_deref(),
                Some("disk")
            );

            assert_eq!(acquisitions(&state), 0, "backend acquired for {path:?}");
            assert_eq!(releases(&state), Vec::<String>::new());
            assert_eq!(registry.lock().unwrap().slots.len(), 0);
            assert_eq!(registry.lock().unwrap().vm_keys.len(), 0);
        }
    }

    fn config(paths: &[&str]) -> VmConfig {
        VmConfig {
            disks: Some(
                paths
                    .iter()
                    .map(|path| DiskConfig {
                        path: Some((*path).to_owned()),
                        id: Some("disk".to_owned()),
                        ..Default::default()
                    })
                    .collect(),
            ),
            ..Default::default()
        }
    }

    fn releases(state: &Arc<Mutex<MockState>>) -> Vec<String> {
        state.lock().unwrap().releases.clone()
    }

    fn acquisitions(state: &Arc<Mutex<MockState>>) -> usize {
        state.lock().unwrap().acquisitions.len()
    }

    #[tokio::test]
    async fn shared_owned_mapping_is_released_only_by_last_vm() {
        for owner_first in [false, true] {
            let state = Arc::new(Mutex::new(MockState::default()));
            let transform = transformer(&state);
            let mut owner_config = config(&["mock://shared/disk"]);
            let mut borrower_config = config(&["mock://shared/disk?id=other"]);
            transform
                .transform("owner", &mut owner_config)
                .await
                .unwrap();
            transform
                .transform("borrower", &mut borrower_config)
                .await
                .unwrap();
            assert_eq!(acquisitions(&state), 1);
            let (first, last) = if owner_first {
                ("owner", "borrower")
            } else {
                ("borrower", "owner")
            };
            transform.release_vm(first).await.unwrap();
            assert_eq!(releases(&state), Vec::<String>::new());
            transform.release_vm(last).await.unwrap();
            assert_eq!(releases(&state), ["mock://shared/disk"]);
            transform.release_vm(last).await.unwrap();
            assert_eq!(releases(&state).len(), 1);
        }
    }

    #[tokio::test]
    async fn duplicate_disk_leases_are_released_exactly_once() {
        let state = Arc::new(Mutex::new(MockState::default()));
        let transform = transformer(&state);
        let mut config = config(&["mock://duplicate/disk", "mock://duplicate/disk?id=second"]);
        transform.transform("vm", &mut config).await.unwrap();
        assert_eq!(acquisitions(&state), 1);
        transform.teardown("vm", &mut config).await.unwrap();
        transform.teardown("vm", &mut config).await.unwrap();
        assert_eq!(releases(&state), ["mock://duplicate/disk"]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn concurrent_vms_share_one_acquisition_and_release() {
        let state = Arc::new(Mutex::new(MockState::default()));
        let transform = transformer(&state);
        let uri = Url::parse("mock://concurrent/disk").unwrap();
        let backend = transform.find_backend(&uri).unwrap();
        let (first, second) = tokio::join!(
            transform.resolve_disk("first", &uri, backend),
            transform.resolve_disk("second", &uri, backend),
        );
        assert_eq!(first.unwrap(), PathBuf::from("/dev/mock"));
        assert_eq!(second.unwrap(), PathBuf::from("/dev/mock"));
        assert_eq!(acquisitions(&state), 1);
        let (first, second) = tokio::join!(
            transform.release_vm("first"),
            transform.release_vm("second")
        );
        first.unwrap();
        second.unwrap();
        assert_eq!(releases(&state), ["mock://concurrent/disk"]);
    }

    #[tokio::test]
    async fn borrowed_external_mapping_is_never_released() {
        let state = Arc::new(Mutex::new(MockState::default()));
        let transform = transformer(&state);
        let mut config = config(&["mock://external/borrowed", "mock://external/fail-acquire"]);
        let error = transform
            .transform("borrower", &mut config)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("acquisition failed"));
        transform.teardown("borrower", &mut config).await.unwrap();
        assert_eq!(releases(&state), Vec::<String>::new());
    }

    #[tokio::test]
    async fn failed_release_blocks_borrowers_until_retry_succeeds() {
        let state = Arc::new(Mutex::new(MockState::default()));
        let registry = Arc::default();
        let transform = transformer_with(&state, &registry, None);
        let mut config = config(&["mock://retry/first", "mock://retry/second"]);
        transform.transform("vm", &mut config).await.unwrap();
        state.lock().unwrap().fail_release_once = true;
        let error = transform.teardown("vm", &mut config).await.unwrap_err();
        assert!(error.to_string().contains("release failed"));
        assert_eq!(
            releases(&state),
            ["mock://retry/second", "mock://retry/first"]
        );

        let error = transform
            .transform("new-vm", &mut self::config(&["mock://retry/second"]))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("retry cleanup before reuse"));
        assert_eq!(
            transform.holders("mock://retry/second").await,
            Some((Ownership::Owned, vec!["vm".to_owned()]))
        );
        drop(transform);

        let retry = transformer_with(&state, &registry, None);
        retry
            .teardown("vm", &mut VmConfig::default())
            .await
            .unwrap();
        retry
            .teardown("vm", &mut VmConfig::default())
            .await
            .unwrap();
        assert_eq!(
            releases(&state),
            [
                "mock://retry/second",
                "mock://retry/first",
                "mock://retry/second"
            ]
        );
        retry
            .transform("new-vm", &mut self::config(&["mock://retry/second"]))
            .await
            .unwrap();
        assert_eq!(acquisitions(&state), 3);
    }

    #[tokio::test]
    async fn first_failure_does_not_release_untouched_later_disk() {
        let state = Arc::new(Mutex::new(MockState::default()));
        let transform = transformer(&state);
        let mut config = config(&["file://remote-host/invalid", "mock://untouched/borrowed"]);
        let error = transform
            .transform("failed", &mut config)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("Failed to convert file URI"));
        transform.teardown("failed", &mut config).await.unwrap();
        assert_eq!(acquisitions(&state), 0);
        assert_eq!(releases(&state), Vec::<String>::new());
        assert_eq!(config.disks.unwrap()[0].id.as_deref(), Some("disk"));
    }

    #[tokio::test]
    async fn second_failure_releases_only_successful_first_disk() {
        let state = Arc::new(Mutex::new(MockState::default()));
        let transform = transformer(&state);
        let mut config = config(&[
            "mock://second-failure/first",
            "mock://second-failure/fail-acquire",
            "mock://second-failure/untouched",
        ]);
        let error = transform
            .transform("failed", &mut config)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("acquisition failed"));
        transform.teardown("failed", &mut config).await.unwrap();
        assert_eq!(acquisitions(&state), 2);
        assert_eq!(releases(&state), ["mock://second-failure/first"]);
    }

    #[tokio::test]
    async fn failed_borrower_cannot_release_running_owner_mapping() {
        let state = Arc::new(Mutex::new(MockState::default()));
        let transform = transformer(&state);
        let mut owner_config = config(&["mock://failed-borrower/shared"]);
        let mut borrower_config = config(&[
            "mock://failed-borrower/shared",
            "mock://failed-borrower/fail-acquire",
        ]);
        transform
            .transform("running", &mut owner_config)
            .await
            .unwrap();
        let error = transform
            .transform("failed", &mut borrower_config)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("acquisition failed"));
        transform
            .teardown("failed", &mut borrower_config)
            .await
            .unwrap();
        assert_eq!(releases(&state), Vec::<String>::new());
        transform
            .teardown("running", &mut owner_config)
            .await
            .unwrap();
        assert_eq!(releases(&state), ["mock://failed-borrower/shared"]);
    }

    #[tokio::test]
    async fn path_resolution_failure_is_released() {
        let state = Arc::new(Mutex::new(MockState::default()));
        let transform = transformer(&state);
        let mut config = config(&["mock://resolve/fail-resolve"]);
        let error = transform
            .transform("failed", &mut config)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("device discovery failed"));
        transform
            .teardown("failed", &mut VmConfig::default())
            .await
            .unwrap();
        assert_eq!(releases(&state), ["mock://resolve/fail-resolve"]);
    }

    #[tokio::test]
    async fn failed_attach_that_left_the_resource_attached_is_owned_and_released() {
        let state = Arc::new(Mutex::new(MockState::default()));
        let transform = transformer(&state);
        let uri = "mock://probe/fail-but-attached";
        let error = transform
            .transform("vm", &mut config(&[uri]))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("login timed out"));
        assert_eq!(
            transform.holders(uri).await,
            Some((Ownership::Owned, vec!["vm".to_owned()]))
        );
        transform
            .teardown("vm", &mut VmConfig::default())
            .await
            .unwrap();
        assert_eq!(releases(&state), [uri]);
        assert_eq!(transform.holders(uri).await, None);
    }

    #[tokio::test]
    async fn failed_attach_that_left_nothing_has_nothing_to_release() {
        let state = Arc::new(Mutex::new(MockState::default()));
        let transform = transformer(&state);
        let uri = "mock://probe/fail-acquire";
        let error = transform
            .transform("vm", &mut config(&[uri]))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("acquisition failed"));
        assert_eq!(transform.holders(uri).await, None);
        transform
            .teardown("vm", &mut VmConfig::default())
            .await
            .unwrap();
        assert_eq!(releases(&state), Vec::<String>::new());
        assert!(transform.lock().vm_keys.is_empty());
    }

    #[tokio::test]
    async fn failed_probe_leaves_no_holders_so_the_next_acquire_retries() {
        let state = Arc::new(Mutex::new(MockState::default()));
        let transform = transformer(&state);
        state.lock().unwrap().fail_probe = true;
        let uri = "mock://probe/fail-but-attached";
        let error = transform
            .transform("vm", &mut config(&[uri]))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("probe failed"));
        assert_eq!(transform.holders(uri).await, None);
        state.lock().unwrap().fail_probe = false;
        let error = transform
            .transform("vm", &mut config(&[uri]))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("login timed out"));
        assert_eq!(acquisitions(&state), 2);
        assert_eq!(
            transform.holders(uri).await,
            Some((Ownership::Owned, vec!["vm".to_owned()]))
        );
    }

    #[tokio::test]
    async fn restarted_agent_releases_persisted_owned_leases_on_teardown() {
        let state = Arc::new(Mutex::new(MockState::default()));
        let root = lease_root();
        let before_restart = transformer_with(&state, &Arc::default(), Some(&root));
        before_restart
            .transform(
                "stopping",
                &mut config(&[
                    "mock://restart/owned",
                    "mock://restart/borrowed",
                    "mock://restart/shared",
                ]),
            )
            .await
            .unwrap();
        before_restart
            .transform("running", &mut config(&["mock://restart/shared"]))
            .await
            .unwrap();
        let persisted: Vec<_> = lease_file::load(&root, "stopping")
            .unwrap()
            .into_iter()
            .map(|lease| lease.key)
            .collect();
        assert_eq!(persisted, ["mock://restart/owned", "mock://restart/shared"]);
        drop(before_restart);

        let after_restart = transformer_with(&state, &Arc::default(), Some(&root));
        after_restart
            .teardown("stopping", &mut VmConfig::default())
            .await
            .unwrap();
        assert_eq!(releases(&state), ["mock://restart/owned"]);
        assert!(!lease_file::lease_path(&root, "stopping").exists());
        after_restart
            .teardown("running", &mut VmConfig::default())
            .await
            .unwrap();
        assert_eq!(
            releases(&state),
            ["mock://restart/owned", "mock://restart/shared"]
        );
        assert!(!lease_file::lease_path(&root, "running").exists());
        assert!(after_restart.lock().slots.is_empty());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn restarted_agent_reacquire_keeps_persisted_ownership() {
        let state = Arc::new(Mutex::new(MockState::default()));
        let root = lease_root();
        transformer_with(&state, &Arc::default(), Some(&root))
            .transform("vm", &mut config(&["mock://reacquire/disk"]))
            .await
            .unwrap();

        let after_restart = transformer_with(&state, &Arc::default(), Some(&root));
        after_restart
            .transform("vm", &mut config(&["mock://reacquire/disk"]))
            .await
            .unwrap();
        assert_eq!(acquisitions(&state), 1);
        assert_eq!(
            after_restart.holders("mock://reacquire/disk").await,
            Some((Ownership::Owned, vec!["vm".to_owned()]))
        );
        assert_eq!(lease_file::load(&root, "vm").unwrap().len(), 1);

        after_restart
            .teardown("vm", &mut VmConfig::default())
            .await
            .unwrap();
        assert_eq!(releases(&state), ["mock://reacquire/disk"]);
        assert!(!lease_file::lease_path(&root, "vm").exists());
        std::fs::remove_dir_all(root).unwrap();
    }
}
