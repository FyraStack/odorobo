use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    fs::{self, File, OpenOptions},
    io::Write,
    os::unix::fs::OpenOptionsExt,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

use fs2::FileExt;
use serde::{Deserialize, Serialize};
use stable_eyre::{
    Result,
    eyre::{WrapErr, eyre},
};
use ulid::Ulid;

const FIRST_GUEST_CID: u32 = 3;
const MAX_GUEST_CID: u32 = u32::MAX - 1;
const REGISTRY_VERSION: u32 = 2;
const UNOWNED_LEASES_REGISTRY_VERSION: u32 = 1;
const BOOT_ID_PATH: &str = "/proc/sys/kernel/random/boot_id";
const REGISTRY_ENV: &str = "ODOROBO_VSOCK_CID_REGISTRY";
const DEFAULT_REGISTRY: &str = "/var/lib/odorobo/vsock-cids.json";
static NEXT_TEMP_FILE: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Debug)]
pub struct VsockCidAllocator {
    registry_path: PathBuf,
    #[cfg(test)]
    sync_fault: Option<RegistrySyncFault>,
    #[cfg(test)]
    fake_host: Option<std::sync::Arc<FakeHost>>,
}

#[derive(Debug, thiserror::Error)]
#[error("failed to sync vsock CID registry directory after publishing update: {source}")]
pub struct PublishedRegistryUpdate {
    #[source]
    pub source: std::io::Error,
    pub reservation_token: Option<VsockLeaseToken>,
}

#[derive(Debug, thiserror::Error)]
#[error("VM {0} has an active vsock CID lease; previous process exit must be confirmed")]
pub struct ActiveVsockLease(pub Ulid);

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RegistrySyncFault {
    TemporaryFile,
    Directory,
}

#[cfg(test)]
#[derive(Debug, Default)]
struct FakeHost {
    boot_id: std::sync::Mutex<String>,
    process_start_times: std::sync::Mutex<std::collections::HashMap<u32, u64>>,
}

#[cfg(test)]
impl FakeHost {
    fn boot_id(&self) -> String {
        self.boot_id
            .lock()
            .expect("fake host lock poisoned")
            .clone()
    }

    fn process_start_time(&self, pid: u32) -> Option<u64> {
        self.process_start_times
            .lock()
            .expect("fake host lock poisoned")
            .get(&pid)
            .copied()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct VsockLeaseToken(Ulid);

#[derive(Clone, Copy, Debug)]
pub struct VsockCidReservation {
    pub cid: u32,
    pub token: VsockLeaseToken,
    previous_cid: Option<u32>,
    previous_process_exited: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct VmmProcess {
    pid: u32,
    start_time: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct LeaseHolder {
    boot_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    vmm: Option<VmmProcess>,
}

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Registry {
    version: u32,
    assignments: BTreeMap<String, u32>,
    #[serde(default)]
    process_exited: BTreeSet<String>,
    #[serde(default)]
    lease_tokens: BTreeMap<String, VsockLeaseToken>,
    #[serde(default)]
    holders: BTreeMap<String, LeaseHolder>,
}

impl Registry {
    fn owns_lease(&self, vmid: &str, token: VsockLeaseToken) -> Result<bool> {
        if !self.assignments.contains_key(vmid) {
            return Ok(false);
        }
        if self.lease_tokens.get(vmid) != Some(&token) {
            return Err(eyre!("vsock CID lease ownership changed for VM {vmid}"));
        }
        Ok(true)
    }

    fn remove_lease(&mut self, vmid: &str) {
        self.assignments.remove(vmid);
        self.process_exited.remove(vmid);
        self.lease_tokens.remove(vmid);
        self.holders.remove(vmid);
    }
}

impl VsockCidAllocator {
    pub fn new<P: Into<PathBuf>>(registry_path: P) -> Self {
        Self {
            registry_path: registry_path.into(),
            #[cfg(test)]
            sync_fault: None,
            #[cfg(test)]
            fake_host: None,
        }
    }

    pub fn from_environment() -> Self {
        let path = std::env::var_os(REGISTRY_ENV)
            .map_or_else(|| PathBuf::from(DEFAULT_REGISTRY), PathBuf::from);
        Self::new(path)
    }

    pub fn reserve_with_previous(
        &self,
        vmid: Ulid,
        requested: Option<u32>,
    ) -> Result<VsockCidReservation> {
        let token = VsockLeaseToken(Ulid::generate());
        let boot_id = self.current_boot_id()?;
        self.with_registry_token(Some(token), |registry| {
            let lease_owner = vmid;
            let vmid = vmid.to_string();
            let existing = registry.assignments.get(&vmid).copied();
            let previous_process_exited = registry.process_exited.contains(&vmid);
            if existing.is_some() && !previous_process_exited {
                return Err(stable_eyre::Report::new(ActiveVsockLease(lease_owner)));
            }
            let cid = match requested {
                Some(cid) if cid < FIRST_GUEST_CID => {
                    return Err(eyre!("vsock guest CID {cid} is reserved; use a CID >= 3"));
                }
                Some(cid) if cid > MAX_GUEST_CID => {
                    return Err(eyre!("vsock guest CID {cid} is reserved"));
                }
                Some(cid) => cid,
                None if let Some(cid) = existing => cid,
                None => {
                    let used: HashSet<_> = registry.assignments.values().copied().collect();
                    (FIRST_GUEST_CID..=MAX_GUEST_CID)
                        .find(|cid| !used.contains(cid))
                        .ok_or_else(|| eyre!("no free vsock guest CIDs remain"))?
                }
            };

            if let Some((other_vm, _)) = registry
                .assignments
                .iter()
                .find(|(other_vm, other_cid)| **other_cid == cid && **other_vm != vmid)
            {
                return Err(eyre!(
                    "vsock guest CID {cid} is already assigned to VM {other_vm}"
                ));
            }

            if existing != Some(cid) {
                registry.assignments.insert(vmid.clone(), cid);
            }
            registry.process_exited.remove(&vmid);
            registry.lease_tokens.insert(vmid.clone(), token);
            registry
                .holders
                .insert(vmid, LeaseHolder { boot_id, vmm: None });
            Ok(VsockCidReservation {
                cid,
                token,
                previous_cid: existing,
                previous_process_exited,
            })
        })
    }

    pub fn rollback(&self, vmid: Ulid, reservation: VsockCidReservation) -> Result<()> {
        self.with_registry(|registry| {
            let vmid = vmid.to_string();
            if !registry.owns_lease(&vmid, reservation.token)? {
                return Ok(());
            }
            if let Some(previous_cid) = reservation.previous_cid {
                if registry
                    .assignments
                    .iter()
                    .any(|(other_vm, cid)| *cid == previous_cid && *other_vm != vmid)
                {
                    return Err(eyre!(
                        "cannot restore previous vsock CID {previous_cid}; it was assigned to another VM"
                    ));
                }
                registry.assignments.insert(vmid.clone(), previous_cid);
                if reservation.previous_process_exited {
                    registry.process_exited.insert(vmid);
                } else {
                    registry.process_exited.remove(&vmid);
                }
            } else {
                registry.remove_lease(&vmid);
            }
            Ok(())
        })
    }

    pub fn ensure_no_active_lease(&self, vmid: Ulid) -> Result<()> {
        let registry = self.read_registry()?;
        let key = vmid.to_string();
        if registry.assignments.contains_key(&key) && !registry.process_exited.contains(&key) {
            return Err(stable_eyre::Report::new(ActiveVsockLease(vmid)));
        }
        Ok(())
    }

    pub fn mark_process_exited_owned(&self, vmid: Ulid, token: VsockLeaseToken) -> Result<()> {
        if !self.registry_path.try_exists()? {
            return Ok(());
        }
        self.with_registry(|registry| {
            let vmid = vmid.to_string();
            if registry.owns_lease(&vmid, token)? {
                registry.process_exited.insert(vmid);
            }
            Ok(())
        })
    }

    pub fn record_vmm_process_owned(
        &self,
        vmid: Ulid,
        token: VsockLeaseToken,
        pid: u32,
    ) -> Result<()> {
        if !self.registry_path.try_exists()? {
            return Ok(());
        }
        let boot_id = self.current_boot_id()?;
        let start_time = self.live_process_start_time(pid)?;
        self.with_registry(|registry| {
            let vmid = vmid.to_string();
            if !registry.owns_lease(&vmid, token)? {
                return Ok(());
            }
            let Some(start_time) = start_time else {
                registry.process_exited.insert(vmid);
                return Ok(());
            };
            registry.holders.insert(
                vmid,
                LeaseHolder {
                    boot_id,
                    vmm: Some(VmmProcess { pid, start_time }),
                },
            );
            Ok(())
        })
    }

    pub fn release_owned(&self, vmid: Ulid, token: VsockLeaseToken) -> Result<()> {
        if !self.registry_path.try_exists()? {
            return Ok(());
        }
        self.with_registry(|registry| {
            let vmid = vmid.to_string();
            if registry.owns_lease(&vmid, token)? {
                registry.remove_lease(&vmid);
            }
            Ok(())
        })
    }

    #[cfg(test)]
    fn mark_process_exited_unguarded(&self, vmid: Ulid) -> Result<()> {
        if !self.registry_path.try_exists()? {
            return Ok(());
        }
        self.with_registry(|registry| {
            let vmid = vmid.to_string();
            if registry.assignments.contains_key(&vmid) {
                registry.process_exited.insert(vmid);
            }
            Ok(())
        })
    }

    #[cfg(test)]
    fn release_unguarded(&self, vmid: Ulid) -> Result<()> {
        if !self.registry_path.try_exists()? {
            return Ok(());
        }
        self.with_registry(|registry| {
            let vmid = vmid.to_string();
            registry.remove_lease(&vmid);
            Ok(())
        })
    }

    pub fn release_stopped(&self, vmid: Ulid) -> Result<bool> {
        if !self.registry_path.try_exists()? {
            return Ok(false);
        }
        self.with_registry(|registry| {
            let vmid = vmid.to_string();
            let had_assignment = registry.assignments.contains_key(&vmid);
            if had_assignment && !registry.process_exited.contains(&vmid) {
                return Err(eyre!(
                    "cannot release vsock CID for VM {vmid}: VMM process exit was not confirmed"
                ));
            }
            registry.remove_lease(&vmid);
            Ok(had_assignment)
        })
    }

    fn with_registry<T>(&self, update: impl FnOnce(&mut Registry) -> Result<T>) -> Result<T> {
        self.with_registry_token(None, update)
    }

    fn with_registry_token<T>(
        &self,
        reservation_token: Option<VsockLeaseToken>,
        update: impl FnOnce(&mut Registry) -> Result<T>,
    ) -> Result<T> {
        let parent = self
            .registry_path
            .parent()
            .ok_or_else(|| eyre!("vsock CID registry path has no parent"))?;
        fs::create_dir_all(parent).wrap_err("failed to create vsock CID registry directory")?;

        let lock_path = self.registry_path.with_extension("json.lock");
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .mode(0o600)
            .open(lock_path)
            .wrap_err("failed to open vsock CID registry lock")?;
        lock.lock_exclusive()
            .wrap_err("failed to lock vsock CID registry")?;

        let mut registry = self.read_registry()?;
        let result = update(&mut registry)?;
        self.write_registry(&registry, reservation_token)?;
        drop(lock);
        Ok(result)
    }

    fn read_registry(&self) -> Result<Registry> {
        let mut registry = match fs::read(&self.registry_path) {
            Ok(contents) => serde_json::from_slice::<Registry>(&contents)
                .wrap_err("vsock CID registry is invalid JSON")?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Registry {
                version: REGISTRY_VERSION,
                ..Registry::default()
            },
            Err(error) => return Err(error).wrap_err("failed to read vsock CID registry"),
        };
        match registry.version {
            REGISTRY_VERSION => {}
            UNOWNED_LEASES_REGISTRY_VERSION => {
                // v1 never recorded which boot or VMM held a lease, so every v1 lease
                // has no holder and gets confirmed exited below like one from an old boot
                registry.holders.clear();
                registry.version = REGISTRY_VERSION;
            }
            version => return Err(eyre!("unsupported vsock CID registry version {version}")),
        }
        let mut seen = HashSet::new();
        for (vmid, cid) in &registry.assignments {
            if !(FIRST_GUEST_CID..=MAX_GUEST_CID).contains(cid) {
                return Err(eyre!(
                    "vsock CID registry assigns reserved CID {cid} to {vmid}"
                ));
            }
            if !seen.insert(*cid) {
                return Err(eyre!("vsock CID registry contains duplicate CID {cid}"));
            }
        }
        self.confirm_exits_of_vanished_holders(&mut registry)?;
        Ok(registry)
    }

    fn confirm_exits_of_vanished_holders(&self, registry: &mut Registry) -> Result<()> {
        let boot_id = self.current_boot_id()?;
        let mut vanished = Vec::new();
        for vmid in registry.assignments.keys() {
            if registry.process_exited.contains(vmid) {
                continue;
            }
            if !self.holder_may_be_running(registry.holders.get(vmid), &boot_id)? {
                vanished.push(vmid.clone());
            }
        }
        registry.process_exited.extend(vanished);
        Ok(())
    }

    fn holder_may_be_running(&self, holder: Option<&LeaseHolder>, boot_id: &str) -> Result<bool> {
        let Some(holder) = holder.filter(|holder| holder.boot_id == boot_id) else {
            return Ok(false);
        };
        let Some(vmm) = holder.vmm else {
            return Ok(true);
        };
        Ok(self.live_process_start_time(vmm.pid)? == Some(vmm.start_time))
    }

    #[cfg_attr(not(test), allow(clippy::unused_self))]
    fn current_boot_id(&self) -> Result<String> {
        #[cfg(test)]
        if let Some(host) = &self.fake_host {
            return Ok(host.boot_id());
        }
        let boot_id = fs::read_to_string(BOOT_ID_PATH).wrap_err("failed to read host boot ID")?;
        Ok(boot_id.trim().to_owned())
    }

    #[cfg_attr(not(test), allow(clippy::unused_self))]
    fn live_process_start_time(&self, pid: u32) -> Result<Option<u64>> {
        #[cfg(test)]
        if let Some(host) = &self.fake_host {
            return Ok(host.process_start_time(pid));
        }
        match fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(stat) => live_start_time_from_stat(&stat),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error).wrap_err(format!("failed to inspect process {pid}")),
        }
    }

    fn write_registry(
        &self,
        registry: &Registry,
        reservation_token: Option<VsockLeaseToken>,
    ) -> Result<()> {
        let parent = self
            .registry_path
            .parent()
            .expect("validated registry parent");
        let suffix = NEXT_TEMP_FILE.fetch_add(1, Ordering::Relaxed);
        let temp_path = self
            .registry_path
            .with_extension(format!("json.tmp-{}-{suffix}", std::process::id()));
        let result = (|| -> Result<()> {
            let mut file = OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o600)
                .open(&temp_path)
                .wrap_err("failed to create temporary vsock CID registry")?;
            serde_json::to_writer_pretty(&mut file, registry)
                .wrap_err("failed to serialize vsock CID registry")?;
            file.write_all(b"\n")
                .wrap_err("failed to finish vsock CID registry")?;
            self.sync_temporary_registry(&file)
                .wrap_err("failed to sync temporary vsock CID registry")?;
            fs::rename(&temp_path, &self.registry_path)
                .wrap_err("failed to publish vsock CID registry")?;
            self.sync_registry_directory(parent)
                .map_err(|source| PublishedRegistryUpdate {
                    source,
                    reservation_token,
                })?;
            Ok(())
        })();
        if result.is_err() {
            drop(fs::remove_file(&temp_path));
        }
        result
    }

    #[cfg_attr(not(test), allow(clippy::unused_self))]
    fn sync_temporary_registry(&self, file: &File) -> std::io::Result<()> {
        #[cfg(test)]
        if self.sync_fault == Some(RegistrySyncFault::TemporaryFile) {
            return Err(std::io::Error::other(
                "injected temporary registry sync failure",
            ));
        }
        file.sync_all()
    }

    #[cfg_attr(not(test), allow(clippy::unused_self))]
    fn sync_registry_directory(&self, parent: &std::path::Path) -> std::io::Result<()> {
        #[cfg(test)]
        if self.sync_fault == Some(RegistrySyncFault::Directory) {
            return Err(std::io::Error::other(
                "injected registry directory sync failure",
            ));
        }
        File::open(parent).and_then(|directory| directory.sync_all())
    }
}

fn live_start_time_from_stat(stat: &str) -> Result<Option<u64>> {
    let malformed = || eyre!("malformed /proc stat line: {stat}");
    // comm can contain spaces and parens, so the real fields start after the last ')'
    let (_, fields) = stat.rsplit_once(')').ok_or_else(malformed)?;
    let mut fields = fields.split_whitespace();
    let state = fields.next().ok_or_else(malformed)?;
    if matches!(state, "Z" | "X") {
        return Ok(None);
    }
    let start_time = fields
        .nth(18)
        .ok_or_else(malformed)?
        .parse()
        .map_err(|_| malformed())?;
    Ok(Some(start_time))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn allocator() -> (VsockCidAllocator, PathBuf) {
        let directory =
            std::env::temp_dir().join(format!("odorobo-vsock-cid-{}", Ulid::generate()));
        let path = directory.join("registry.json");
        (VsockCidAllocator::new(path), directory)
    }

    fn reserve(allocator: &VsockCidAllocator, vmid: Ulid, requested: Option<u32>) -> Result<u32> {
        allocator
            .reserve_with_previous(vmid, requested)
            .map(|reservation| reservation.cid)
    }

    #[test]
    fn allocates_unique_cids_and_persists_them_across_allocator_instances() {
        let (allocator, directory) = allocator();
        let first = Ulid::generate();
        let second = Ulid::generate();
        assert_eq!(reserve(&allocator, first, None).unwrap(), FIRST_GUEST_CID);
        assert_eq!(
            reserve(&allocator, second, None).unwrap(),
            FIRST_GUEST_CID + 1
        );

        allocator.mark_process_exited_unguarded(first).unwrap();
        let reopened = VsockCidAllocator::new(allocator.registry_path);
        assert_eq!(reserve(&reopened, first, None).unwrap(), FIRST_GUEST_CID);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn rejects_collisions_and_reserved_cids_but_allows_owner_to_reuse_its_cid() {
        let (allocator, directory) = allocator();
        let first = Ulid::generate();
        let second = Ulid::generate();
        assert_eq!(reserve(&allocator, first, Some(42)).unwrap(), 42);
        drop(reserve(&allocator, first, Some(42)).unwrap_err());
        allocator.mark_process_exited_unguarded(first).unwrap();
        assert_eq!(reserve(&allocator, first, Some(42)).unwrap(), 42);
        drop(reserve(&allocator, second, Some(42)).unwrap_err());
        drop(reserve(&allocator, second, Some(2)).unwrap_err());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn release_frees_a_cid_for_reuse() {
        let (allocator, directory) = allocator();
        let first = Ulid::generate();
        let second = Ulid::generate();
        assert_eq!(reserve(&allocator, first, None).unwrap(), FIRST_GUEST_CID);
        allocator.release_unguarded(first).unwrap();
        assert_eq!(reserve(&allocator, second, None).unwrap(), FIRST_GUEST_CID);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn stopped_release_requires_confirmed_exit_and_reservations_reactivate_the_lease() {
        let (allocator, directory) = allocator();
        let vmid = Ulid::generate();
        assert_eq!(reserve(&allocator, vmid, None).unwrap(), FIRST_GUEST_CID);
        drop(allocator.release_stopped(vmid).unwrap_err());

        allocator.mark_process_exited_unguarded(vmid).unwrap();
        let retry = allocator.reserve_with_previous(vmid, None).unwrap();
        drop(allocator.release_stopped(vmid).unwrap_err());
        allocator.rollback(vmid, retry).unwrap();
        assert!(allocator.release_stopped(vmid).unwrap());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn rollback_removes_new_reservations_and_restores_previous_assignments() {
        let (allocator, directory) = allocator();
        let vmid = Ulid::generate();
        let initial = allocator.reserve_with_previous(vmid, None).unwrap();
        assert_eq!(initial.cid, FIRST_GUEST_CID);
        allocator.rollback(vmid, initial).unwrap();
        assert_eq!(
            reserve(&allocator, Ulid::generate(), None).unwrap(),
            FIRST_GUEST_CID
        );

        let previous = allocator.reserve_with_previous(vmid, Some(42)).unwrap();
        allocator.mark_process_exited_unguarded(vmid).unwrap();
        let replacement = allocator.reserve_with_previous(vmid, Some(43)).unwrap();
        assert_eq!(replacement.previous_cid, Some(42));
        allocator.rollback(vmid, replacement).unwrap();
        let restored = allocator.reserve_with_previous(vmid, None).unwrap();
        assert_eq!(restored.cid, 42);
        allocator.rollback(vmid, restored).unwrap();
        drop(allocator.rollback(vmid, previous).unwrap_err());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn directory_sync_failure_reports_a_published_active_reservation() {
        let (mut allocator, directory) = allocator();
        let vmid = Ulid::generate();
        allocator.sync_fault = Some(RegistrySyncFault::Directory);

        let error = allocator
            .reserve_with_previous(vmid, Some(42))
            .unwrap_err()
            .wrap_err("reservation failed");
        let published = error.downcast_ref::<PublishedRegistryUpdate>().unwrap();
        assert_eq!(published.source.kind(), std::io::ErrorKind::Other);
        assert!(published.to_string().contains("after publishing update"));
        assert!(
            published
                .to_string()
                .contains("injected registry directory sync failure")
        );
        let registry = allocator.read_registry().unwrap();
        assert_eq!(registry.assignments.get(&vmid.to_string()), Some(&42));
        assert!(!registry.process_exited.contains(&vmid.to_string()));
        let token = published
            .reservation_token
            .expect("published reservation carries ownership");
        assert_eq!(registry.lease_tokens.get(&vmid.to_string()), Some(&token));

        let reopened = VsockCidAllocator::new(allocator.registry_path);
        let error = reopened.release_stopped(vmid).unwrap_err();
        assert!(error.downcast_ref::<PublishedRegistryUpdate>().is_none());
        reopened.mark_process_exited_owned(vmid, token).unwrap();
        reopened.release_owned(vmid, token).unwrap();
        assert_eq!(reserve(&reopened, vmid, Some(42)).unwrap(), 42);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn directory_sync_failure_publishes_replacement_and_clears_prior_exit() {
        let (mut allocator, directory) = allocator();
        let vmid = Ulid::generate();
        reserve(&allocator, vmid, Some(42)).unwrap();
        allocator.mark_process_exited_unguarded(vmid).unwrap();
        allocator.sync_fault = Some(RegistrySyncFault::Directory);

        let error = allocator.reserve_with_previous(vmid, Some(43)).unwrap_err();
        let token = error
            .downcast_ref::<PublishedRegistryUpdate>()
            .unwrap()
            .reservation_token
            .expect("published replacement carries ownership");
        let registry = allocator.read_registry().unwrap();
        assert_eq!(registry.assignments.get(&vmid.to_string()), Some(&43));
        assert!(!registry.process_exited.contains(&vmid.to_string()));
        assert_eq!(registry.lease_tokens.get(&vmid.to_string()), Some(&token));
        allocator.sync_fault = None;
        allocator.mark_process_exited_owned(vmid, token).unwrap();
        allocator.release_owned(vmid, token).unwrap();
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn temporary_sync_failure_does_not_publish_or_change_prior_exit() {
        let (mut allocator, directory) = allocator();
        let vmid = Ulid::generate();
        reserve(&allocator, vmid, Some(42)).unwrap();
        allocator.mark_process_exited_unguarded(vmid).unwrap();
        let previous_contents = fs::read(&allocator.registry_path).unwrap();
        allocator.sync_fault = Some(RegistrySyncFault::TemporaryFile);

        let error = allocator.reserve_with_previous(vmid, Some(43)).unwrap_err();
        assert!(error.downcast_ref::<PublishedRegistryUpdate>().is_none());
        assert_eq!(
            fs::read(&allocator.registry_path).unwrap(),
            previous_contents
        );
        assert_eq!(fs::read_dir(&directory).unwrap().count(), 2);
        allocator.sync_fault = None;
        assert!(allocator.release_stopped(vmid).unwrap());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn validation_errors_do_not_claim_publication_or_change_a_live_lease() {
        let (mut allocator, directory) = allocator();
        let active = Ulid::generate();
        let stopped = Ulid::generate();
        reserve(&allocator, active, Some(42)).unwrap();
        reserve(&allocator, stopped, Some(43)).unwrap();
        allocator.mark_process_exited_unguarded(stopped).unwrap();
        let previous_contents = fs::read(&allocator.registry_path).unwrap();
        allocator.sync_fault = Some(RegistrySyncFault::Directory);

        for (vmid, requested) in [
            (active, None),
            (stopped, Some(42)),
            (stopped, Some(2)),
            (stopped, Some(u32::MAX)),
        ] {
            let error = allocator
                .reserve_with_previous(vmid, requested)
                .unwrap_err();
            assert!(error.downcast_ref::<PublishedRegistryUpdate>().is_none());
            assert_eq!(
                fs::read(&allocator.registry_path).unwrap(),
                previous_contents
            );
        }
        allocator.sync_fault = None;
        drop(allocator.release_stopped(active).unwrap_err());
        assert!(allocator.release_stopped(stopped).unwrap());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn cleanup_without_a_registry_does_not_create_runtime_state() {
        let (allocator, directory) = allocator();
        let vmid = Ulid::generate();
        allocator.mark_process_exited_unguarded(vmid).unwrap();
        allocator.release_unguarded(vmid).unwrap();
        assert!(!allocator.release_stopped(vmid).unwrap());
        assert!(!directory.exists());
    }

    #[test]
    fn stale_tokens_cannot_mark_release_or_rollback_newer_same_cid_reservations() {
        let (allocator, directory) = allocator();
        let vmid = Ulid::generate();
        let first = allocator.reserve_with_previous(vmid, Some(42)).unwrap();
        allocator
            .mark_process_exited_owned(vmid, first.token)
            .unwrap();
        let second = allocator.reserve_with_previous(vmid, Some(42)).unwrap();
        assert_ne!(first.token, second.token);
        let before = fs::read(&allocator.registry_path).unwrap();
        drop(
            allocator
                .mark_process_exited_owned(vmid, first.token)
                .unwrap_err(),
        );
        drop(allocator.release_owned(vmid, first.token).unwrap_err());
        drop(allocator.rollback(vmid, first).unwrap_err());
        assert_eq!(fs::read(&allocator.registry_path).unwrap(), before);
        drop(allocator.release_stopped(vmid).unwrap_err());

        allocator
            .mark_process_exited_owned(vmid, second.token)
            .unwrap();
        drop(allocator.release_owned(vmid, first.token).unwrap_err());
        allocator.release_owned(vmid, second.token).unwrap();
        let third = allocator.reserve_with_previous(vmid, Some(42)).unwrap();
        assert_ne!(third.token, second.token);
        drop(
            allocator
                .mark_process_exited_owned(vmid, second.token)
                .unwrap_err(),
        );
        drop(allocator.release_owned(vmid, second.token).unwrap_err());
        drop(allocator.rollback(vmid, second).unwrap_err());
        drop(allocator.ensure_no_active_lease(vmid).unwrap_err());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn rollback_restores_stopped_cid_without_reviving_old_token_authority() {
        let (allocator, directory) = allocator();
        let vmid = Ulid::generate();
        let prior = allocator.reserve_with_previous(vmid, Some(42)).unwrap();
        allocator
            .mark_process_exited_owned(vmid, prior.token)
            .unwrap();
        let receiver = allocator.reserve_with_previous(vmid, Some(47)).unwrap();
        allocator.rollback(vmid, receiver).unwrap();
        let registry = allocator.read_registry().unwrap();
        assert_eq!(registry.assignments.get(&vmid.to_string()), Some(&42));
        assert_eq!(
            registry.lease_tokens.get(&vmid.to_string()),
            Some(&receiver.token)
        );
        assert!(registry.process_exited.contains(&vmid.to_string()));
        drop(allocator.release_owned(vmid, prior.token).unwrap_err());
        allocator.release_owned(vmid, receiver.token).unwrap();
        assert!(!allocator.release_stopped(vmid).unwrap());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn v1_leases_are_migrated_as_exited_holders_from_an_unknown_boot() {
        let (allocator, directory) = allocator();
        fs::create_dir_all(&directory).unwrap();
        let vmid = Ulid::generate();
        let legacy = serde_json::json!({
            "version": 1,
            "assignments": { vmid.to_string(): 42 },
        });
        fs::write(
            &allocator.registry_path,
            serde_json::to_vec(&legacy).unwrap(),
        )
        .unwrap();
        allocator.ensure_no_active_lease(vmid).unwrap();
        let reservation = allocator.reserve_with_previous(vmid, None).unwrap();
        assert_eq!(reservation.cid, 42);
        assert_eq!(allocator.read_registry().unwrap().version, REGISTRY_VERSION);
        drop(allocator.release_stopped(vmid).unwrap_err());
        allocator.rollback(vmid, reservation).unwrap();
        assert!(allocator.release_stopped(vmid).unwrap());

        fs::write(
            &allocator.registry_path,
            serde_json::to_vec(&legacy).unwrap(),
        )
        .unwrap();
        assert!(allocator.release_stopped(vmid).unwrap());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn unsupported_registry_versions_are_rejected() {
        let (allocator, directory) = allocator();
        fs::create_dir_all(&directory).unwrap();
        fs::write(
            &allocator.registry_path,
            br#"{ "version": 3, "assignments": {} }"#,
        )
        .unwrap();
        drop(
            allocator
                .ensure_no_active_lease(Ulid::generate())
                .unwrap_err(),
        );
        std::fs::remove_dir_all(directory).unwrap();
    }

    fn fake_allocator() -> (VsockCidAllocator, std::sync::Arc<FakeHost>, PathBuf) {
        let (mut allocator, directory) = allocator();
        let host = std::sync::Arc::new(FakeHost::default());
        "first-boot".clone_into(&mut host.boot_id.lock().unwrap());
        allocator.fake_host = Some(std::sync::Arc::clone(&host));
        (allocator, host, directory)
    }

    fn reboot(host: &FakeHost, boot_id: &str) {
        boot_id.clone_into(&mut host.boot_id.lock().unwrap());
    }

    fn spawn_fake_vmm(host: &FakeHost, pid: u32, start_time: u64) {
        host.process_start_times
            .lock()
            .unwrap()
            .insert(pid, start_time);
    }

    fn reserve_with_recorded_vmm(
        allocator: &VsockCidAllocator,
        host: &FakeHost,
        vmid: Ulid,
    ) -> VsockCidReservation {
        let reservation = allocator.reserve_with_previous(vmid, Some(42)).unwrap();
        spawn_fake_vmm(host, 1234, 99);
        allocator
            .record_vmm_process_owned(vmid, reservation.token, 1234)
            .unwrap();
        reservation
    }

    #[test]
    fn lease_without_a_recorded_vmm_stays_active_until_the_host_reboots() {
        let (allocator, host, directory) = fake_allocator();
        let vmid = Ulid::generate();
        reserve(&allocator, vmid, Some(42)).unwrap();
        drop(allocator.ensure_no_active_lease(vmid).unwrap_err());
        drop(allocator.release_stopped(vmid).unwrap_err());

        reboot(&host, "second-boot");
        allocator.ensure_no_active_lease(vmid).unwrap();
        assert_eq!(reserve(&allocator, vmid, None).unwrap(), 42);
        drop(allocator.release_stopped(vmid).unwrap_err());
        reboot(&host, "third-boot");
        assert!(allocator.release_stopped(vmid).unwrap());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn lease_from_a_previous_boot_is_exited_even_if_its_pid_is_reused() {
        let (allocator, host, directory) = fake_allocator();
        let vmid = Ulid::generate();
        reserve_with_recorded_vmm(&allocator, &host, vmid);
        drop(allocator.ensure_no_active_lease(vmid).unwrap_err());

        reboot(&host, "second-boot");
        allocator.ensure_no_active_lease(vmid).unwrap();
        assert!(allocator.release_stopped(vmid).unwrap());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn lease_with_a_dead_vmm_is_exited() {
        let (allocator, host, directory) = fake_allocator();
        let vmid = Ulid::generate();
        reserve_with_recorded_vmm(&allocator, &host, vmid);
        drop(allocator.reserve_with_previous(vmid, None).unwrap_err());

        host.process_start_times.lock().unwrap().remove(&1234);
        allocator.ensure_no_active_lease(vmid).unwrap();
        let retry = allocator.reserve_with_previous(vmid, None).unwrap();
        assert_eq!(retry.cid, 42);
        assert_eq!(retry.previous_cid, Some(42));
        assert!(retry.previous_process_exited);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn lease_with_a_live_vmm_and_matching_start_time_is_active() {
        let (allocator, host, directory) = fake_allocator();
        let vmid = Ulid::generate();
        reserve_with_recorded_vmm(&allocator, &host, vmid);
        drop(allocator.ensure_no_active_lease(vmid).unwrap_err());
        drop(allocator.reserve_with_previous(vmid, None).unwrap_err());
        drop(allocator.release_stopped(vmid).unwrap_err());
        let holder = allocator.read_registry().unwrap().holders[&vmid.to_string()].clone();
        assert_eq!(holder.boot_id, "first-boot");
        assert_eq!(
            holder.vmm,
            Some(VmmProcess {
                pid: 1234,
                start_time: 99
            })
        );
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn lease_whose_pid_was_reused_by_another_process_is_exited() {
        let (allocator, host, directory) = fake_allocator();
        let vmid = Ulid::generate();
        reserve_with_recorded_vmm(&allocator, &host, vmid);

        spawn_fake_vmm(&host, 1234, 500);
        allocator.ensure_no_active_lease(vmid).unwrap();
        assert!(allocator.release_stopped(vmid).unwrap());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn recording_a_vmm_that_already_exited_marks_the_lease_exited() {
        let (allocator, _host, directory) = fake_allocator();
        let vmid = Ulid::generate();
        let reservation = allocator.reserve_with_previous(vmid, Some(42)).unwrap();
        allocator
            .record_vmm_process_owned(vmid, reservation.token, 1234)
            .unwrap();
        allocator.ensure_no_active_lease(vmid).unwrap();
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn stale_tokens_cannot_record_a_vmm_for_a_newer_lease() {
        let (allocator, host, directory) = fake_allocator();
        let vmid = Ulid::generate();
        let first = allocator.reserve_with_previous(vmid, Some(42)).unwrap();
        allocator
            .mark_process_exited_owned(vmid, first.token)
            .unwrap();
        allocator.reserve_with_previous(vmid, Some(42)).unwrap();
        spawn_fake_vmm(&host, 1234, 99);
        drop(
            allocator
                .record_vmm_process_owned(vmid, first.token, 1234)
                .unwrap_err(),
        );
        assert_eq!(
            allocator.read_registry().unwrap().holders[&vmid.to_string()].vmm,
            None
        );
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn real_proc_reports_this_process_as_live_with_a_stable_start_time() {
        let (allocator, directory) = allocator();
        let pid = std::process::id();
        let first = allocator.live_process_start_time(pid).unwrap();
        assert!(first.is_some());
        assert_eq!(allocator.live_process_start_time(pid).unwrap(), first);
        assert_ne!(allocator.current_boot_id().unwrap(), "");
        assert!(!directory.exists());
    }

    #[test]
    fn stat_parsing_handles_hostile_comm_and_dead_states() {
        let fields_before_start_time = (4..=21)
            .map(|field| field.to_string())
            .collect::<Vec<_>>()
            .join(" ");
        let running = format!("42 (cloud ) (hv) S {fields_before_start_time} 777 23 24");
        assert_eq!(live_start_time_from_stat(&running).unwrap(), Some(777));
        let zombie = running.replace(") S ", ") Z ");
        assert_eq!(live_start_time_from_stat(&zombie).unwrap(), None);
        drop(live_start_time_from_stat("42 (truncated) S 1 2").unwrap_err());
    }

    #[test]
    fn rejects_wildcard_cid() {
        let (allocator, directory) = allocator();
        drop(
            allocator
                .reserve_with_previous(Ulid::generate(), Some(u32::MAX))
                .unwrap_err(),
        );
        std::fs::remove_dir_all(directory).unwrap();
    }
}
