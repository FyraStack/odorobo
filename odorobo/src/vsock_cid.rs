use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    fs::{self, File, OpenOptions},
    io::Write,
    os::unix::fs::OpenOptionsExt,
    path::PathBuf,
};

use serde::{Deserialize, Serialize};
use stable_eyre::{
    Report, Result,
    eyre::{WrapErr, eyre},
};
use tracing::warn;
use ulid::Ulid;

// `Path::parent` gives `""` for a bare file name, which can't be opened or
// created. that means the current directory. this is also in utils, but the lib
// crate doesn't build that module
fn parent_dir(path: &std::path::Path) -> Option<&std::path::Path> {
    path.parent().map(|parent| {
        if parent.as_os_str().is_empty() {
            std::path::Path::new(".")
        } else {
            parent
        }
    })
}

const FIRST_GUEST_CID: u32 = 3;
const MAX_GUEST_CID: u32 = u32::MAX - 1;
const REGISTRY_VERSION: u32 = 3;
const BOOT_ID_PATH: &str = "/proc/sys/kernel/random/boot_id";
const REGISTRY_ENV: &str = "ODOROBO_VSOCK_CID_REGISTRY";
const DEFAULT_REGISTRY: &str = "/var/lib/odorobo/vsock-cids.json";

#[derive(Clone, Debug)]
pub struct VsockCidAllocator {
    registry_path: PathBuf,
    #[cfg(test)]
    fail_temporary_sync: bool,
    #[cfg(test)]
    fake_host: Option<std::sync::Arc<FakeHost>>,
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

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Lease {
    cid: u32,
    token: VsockLeaseToken,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    holder: Option<LeaseHolder>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Registry {
    version: u32,
    leases: BTreeMap<String, Lease>,
}

#[derive(Deserialize)]
struct RegistryVersion {
    version: u32,
}

#[derive(Deserialize)]
struct LegacyRegistry {
    assignments: BTreeMap<String, u32>,
    #[serde(default)]
    process_exited: BTreeSet<String>,
    #[serde(default)]
    holders: BTreeMap<String, LeaseHolder>,
}

impl LegacyRegistry {
    fn migrate(mut self) -> Registry {
        let leases = self
            .assignments
            .into_iter()
            .map(|(vmid, cid)| {
                let holder = self
                    .holders
                    .remove(&vmid)
                    .filter(|_| !self.process_exited.contains(&vmid));
                let lease = Lease {
                    cid,
                    token: VsockLeaseToken::generate(),
                    holder,
                };
                (vmid, lease)
            })
            .collect();
        Registry {
            version: REGISTRY_VERSION,
            leases,
        }
    }
}

impl VsockLeaseToken {
    fn generate() -> Self {
        Self(Ulid::generate())
    }
}

fn active_lease(vmid: impl std::fmt::Display) -> Report {
    eyre!("VM {vmid} has an active vsock CID lease; its previous VMM may still be running")
}

fn validate_requested_cid(requested: Option<u32>) -> Result<()> {
    match requested {
        Some(cid) if cid < FIRST_GUEST_CID => {
            Err(eyre!("vsock guest CID {cid} is reserved; use a CID >= 3"))
        }
        Some(cid) if cid > MAX_GUEST_CID => Err(eyre!("vsock guest CID {cid} is reserved")),
        _ => Ok(()),
    }
}

impl VsockCidAllocator {
    pub fn new<P: Into<PathBuf>>(registry_path: P) -> Self {
        Self {
            registry_path: registry_path.into(),
            #[cfg(test)]
            fail_temporary_sync: false,
            #[cfg(test)]
            fake_host: None,
        }
    }

    pub fn from_environment() -> Self {
        let path = std::env::var_os(REGISTRY_ENV)
            .map_or_else(|| PathBuf::from(DEFAULT_REGISTRY), PathBuf::from);
        Self::new(path)
    }

    pub fn reserve(&self, vmid: Ulid, requested: Option<u32>) -> Result<VsockCidReservation> {
        validate_requested_cid(requested)?;
        let token = VsockLeaseToken::generate();
        let boot_id = self.current_boot_id()?;
        self.with_registry(|registry| {
            let key = vmid.to_string();
            let existing = registry.leases.get(&key);
            if let Some(lease) = existing
                && self.lease_is_active(lease, &boot_id)?
            {
                return Err(active_lease(vmid));
            }
            let cid = match (requested, existing) {
                (Some(cid), _) => cid,
                (None, Some(lease)) => lease.cid,
                (None, None) => {
                    let used: HashSet<_> =
                        registry.leases.values().map(|lease| lease.cid).collect();
                    (FIRST_GUEST_CID..=MAX_GUEST_CID)
                        .find(|cid| !used.contains(cid))
                        .ok_or_else(|| eyre!("no free vsock guest CIDs remain"))?
                }
            };
            if let Some((other_vm, _)) = registry
                .leases
                .iter()
                .find(|(other_vm, lease)| lease.cid == cid && **other_vm != key)
            {
                return Err(eyre!(
                    "vsock guest CID {cid} is already assigned to VM {other_vm}"
                ));
            }
            let holder = Some(LeaseHolder { boot_id, vmm: None });
            registry.leases.insert(key, Lease { cid, token, holder });
            Ok(VsockCidReservation { cid, token })
        })
    }

    pub fn ensure_no_active_lease(&self, vmid: Ulid) -> Result<()> {
        let registry = self.read_registry()?;
        if let Some(lease) = registry.leases.get(&vmid.to_string())
            && self.lease_is_active(lease, &self.current_boot_id()?)?
        {
            return Err(active_lease(vmid));
        }
        Ok(())
    }

    pub fn record_vmm_process_owned(
        &self,
        vmid: Ulid,
        token: VsockLeaseToken,
        pid: u32,
    ) -> Result<()> {
        let boot_id = self.current_boot_id()?;
        let start_time = self.live_process_start_time(pid)?;
        self.with_registry(|registry| {
            let lease = registry
                .leases
                .get_mut(&vmid.to_string())
                .filter(|lease| lease.token == token)
                .ok_or_else(|| eyre!("VM {vmid} no longer owns its vsock CID lease"))?;
            lease.holder = start_time.map(|start_time| LeaseHolder {
                boot_id,
                vmm: Some(VmmProcess { pid, start_time }),
            });
            Ok(())
        })
    }

    pub fn release(&self, vmid: Ulid, token: Option<VsockLeaseToken>) -> Result<()> {
        if !self.registry_path.try_exists()? {
            return Ok(());
        }
        let boot_id = self.current_boot_id()?;
        self.with_registry(|registry| {
            let key = vmid.to_string();
            let Some(lease) = registry.leases.get(&key) else {
                return Ok(());
            };
            if Some(lease.token) != token && self.lease_is_active(lease, &boot_id)? {
                return Err(active_lease(vmid));
            }
            registry.leases.remove(&key);
            Ok(())
        })
    }

    #[must_use]
    pub fn process_may_be_running(&self, pid: u32) -> bool {
        !matches!(self.live_process_start_time(pid), Ok(None))
    }

    fn lease_is_active(&self, lease: &Lease, boot_id: &str) -> Result<bool> {
        let Some(holder) = lease
            .holder
            .as_ref()
            .filter(|holder| holder.boot_id == boot_id)
        else {
            return Ok(false);
        };
        let Some(vmm) = holder.vmm else {
            return Ok(true);
        };
        Ok(self.live_process_start_time(vmm.pid)? == Some(vmm.start_time))
    }

    fn with_registry<T>(&self, update: impl FnOnce(&mut Registry) -> Result<T>) -> Result<T> {
        let parent = parent_dir(&self.registry_path)
            .ok_or_else(|| eyre!("vsock CID registry path has no parent"))?;
        fs::create_dir_all(parent).wrap_err("failed to create vsock CID registry directory")?;

        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .mode(0o600)
            .open(self.registry_path.with_extension("json.lock"))
            .wrap_err("failed to open vsock CID registry lock")?;
        lock.lock().wrap_err("failed to lock vsock CID registry")?;

        let mut registry = self.read_registry()?;
        let result = update(&mut registry)?;
        self.write_registry(&registry)?;
        drop(lock);
        Ok(result)
    }

    fn read_registry(&self) -> Result<Registry> {
        let contents = match fs::read(&self.registry_path) {
            Ok(contents) => contents,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Registry {
                    version: REGISTRY_VERSION,
                    leases: BTreeMap::new(),
                });
            }
            Err(error) => return Err(error).wrap_err("failed to read vsock CID registry"),
        };
        let invalid = "vsock CID registry is invalid JSON";
        let registry = match serde_json::from_slice::<RegistryVersion>(&contents)
            .wrap_err(invalid)?
            .version
        {
            REGISTRY_VERSION => serde_json::from_slice::<Registry>(&contents).wrap_err(invalid)?,
            1 | 2 => serde_json::from_slice::<LegacyRegistry>(&contents)
                .wrap_err(invalid)?
                .migrate(),
            version => return Err(eyre!("unsupported vsock CID registry version {version}")),
        };
        let mut seen = HashSet::new();
        for (vmid, lease) in &registry.leases {
            if !(FIRST_GUEST_CID..=MAX_GUEST_CID).contains(&lease.cid) {
                return Err(eyre!(
                    "vsock CID registry assigns reserved CID {} to {vmid}",
                    lease.cid
                ));
            }
            if !seen.insert(lease.cid) {
                return Err(eyre!(
                    "vsock CID registry contains duplicate CID {}",
                    lease.cid
                ));
            }
        }
        Ok(registry)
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

    fn write_registry(&self, registry: &Registry) -> Result<()> {
        let parent = parent_dir(&self.registry_path).expect("validated registry parent");
        // a pid and counter can repeat after a crash and reboot and trip over a
        // leftover temp file, a ULID won't
        let temp_path = self
            .registry_path
            .with_extension(format!("json.tmp-{}", Ulid::generate()));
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
                .wrap_err("failed to publish vsock CID registry")
        })();
        if result.is_err() {
            drop(fs::remove_file(&temp_path));
            return result;
        }
        // the rename is already visible to everyone, so a failed directory sync only matters
        // if the host crashes. that starts a new boot, which makes every lease inactive anyway
        if let Err(error) = File::open(parent).and_then(|directory| directory.sync_all()) {
            warn!(?error, "failed to sync vsock CID registry directory");
        }
        Ok(())
    }

    #[cfg_attr(not(test), allow(clippy::unused_self))]
    fn sync_temporary_registry(&self, file: &File) -> std::io::Result<()> {
        #[cfg(test)]
        if self.fail_temporary_sync {
            return Err(std::io::Error::other(
                "injected temporary registry sync failure",
            ));
        }
        file.sync_all()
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
    use std::sync::Arc;

    struct Harness {
        allocator: VsockCidAllocator,
        host: Arc<FakeHost>,
        directory: PathBuf,
    }

    impl Harness {
        fn new() -> Self {
            let directory =
                std::env::temp_dir().join(format!("odorobo-vsock-cid-{}", Ulid::generate()));
            let host = Arc::new(FakeHost::default());
            let mut allocator = VsockCidAllocator::new(directory.join("registry.json"));
            allocator.fake_host = Some(Arc::clone(&host));
            let harness = Self {
                allocator,
                host,
                directory,
            };
            harness.reboot("first-boot");
            harness
        }

        fn reboot(&self, boot_id: &str) {
            boot_id.clone_into(&mut self.host.boot_id.lock().unwrap());
        }

        fn set_process(&self, pid: u32, start_time: Option<u64>) {
            let mut processes = self.host.process_start_times.lock().unwrap();
            match start_time {
                Some(start_time) => processes.insert(pid, start_time),
                None => processes.remove(&pid),
            };
        }

        fn reserve(&self, vmid: Ulid, requested: Option<u32>) -> Result<u32> {
            self.allocator
                .reserve(vmid, requested)
                .map(|reservation| reservation.cid)
        }

        fn start_vmm(&self, vmid: Ulid, requested: Option<u32>) -> VsockCidReservation {
            let reservation = self.allocator.reserve(vmid, requested).unwrap();
            self.set_process(1234, Some(99));
            self.allocator
                .record_vmm_process_owned(vmid, reservation.token, 1234)
                .unwrap();
            reservation
        }

        fn is_active(&self, vmid: Ulid) -> bool {
            self.allocator.ensure_no_active_lease(vmid).is_err()
        }

        fn write_registry(&self, contents: &serde_json::Value) {
            fs::create_dir_all(&self.directory).unwrap();
            fs::write(
                &self.allocator.registry_path,
                serde_json::to_vec(contents).unwrap(),
            )
            .unwrap();
        }
    }

    impl Drop for Harness {
        fn drop(&mut self) {
            drop(fs::remove_dir_all(&self.directory));
        }
    }

    #[test]
    fn allocates_unique_cids_and_reuses_a_stopped_vms_assignment() {
        let harness = Harness::new();
        let first = Ulid::generate();
        let second = Ulid::generate();
        let third = Ulid::generate();
        harness.start_vmm(first, None);
        assert_eq!(harness.reserve(second, None).unwrap(), FIRST_GUEST_CID + 1);
        drop(harness.reserve(third, Some(FIRST_GUEST_CID)).unwrap_err());
        drop(harness.reserve(third, Some(2)).unwrap_err());
        drop(harness.reserve(third, Some(u32::MAX)).unwrap_err());

        harness.set_process(1234, None);
        let mut reopened = VsockCidAllocator::new(harness.allocator.registry_path.clone());
        reopened.fake_host = Some(Arc::clone(&harness.host));
        assert_eq!(reopened.reserve(first, None).unwrap().cid, FIRST_GUEST_CID);
    }

    #[test]
    fn concurrent_allocations_get_unique_cids() {
        let harness = Harness::new();
        #[allow(
            clippy::needless_collect,
            reason = "every thread must start before any join"
        )]
        let threads: Vec<_> = (0..16)
            .map(|_| {
                let allocator = harness.allocator.clone();
                std::thread::spawn(move || allocator.reserve(Ulid::generate(), None).unwrap().cid)
            })
            .collect();
        let cids: HashSet<_> = threads
            .into_iter()
            .map(|thread| thread.join().unwrap())
            .collect();
        assert_eq!(cids.len(), 16);
        assert_eq!(harness.allocator.read_registry().unwrap().leases.len(), 16);
    }

    #[test]
    fn lease_without_a_recorded_vmm_stays_active_until_the_host_reboots() {
        let harness = Harness::new();
        let vmid = Ulid::generate();
        harness.reserve(vmid, Some(42)).unwrap();
        assert!(harness.is_active(vmid));
        drop(harness.reserve(vmid, None).unwrap_err());
        drop(harness.allocator.release(vmid, None).unwrap_err());

        harness.reboot("second-boot");
        assert!(!harness.is_active(vmid));
        assert_eq!(harness.reserve(vmid, None).unwrap(), 42);
    }

    #[test]
    fn lease_from_a_previous_boot_is_inactive_even_if_its_pid_is_reused() {
        let harness = Harness::new();
        let vmid = Ulid::generate();
        harness.start_vmm(vmid, Some(42));
        harness.reboot("second-boot");
        assert!(!harness.is_active(vmid));
        harness.allocator.release(vmid, None).unwrap();
        assert!(harness.allocator.read_registry().unwrap().leases.is_empty());
    }

    #[test]
    fn lease_with_a_live_vmm_and_matching_start_time_is_active() {
        let harness = Harness::new();
        let vmid = Ulid::generate();
        harness.start_vmm(vmid, Some(42));
        assert!(harness.is_active(vmid));
        drop(harness.reserve(vmid, None).unwrap_err());
        drop(harness.allocator.release(vmid, None).unwrap_err());
        let lease = harness.allocator.read_registry().unwrap().leases[&vmid.to_string()].clone();
        assert_eq!(
            lease.holder,
            Some(LeaseHolder {
                boot_id: "first-boot".to_owned(),
                vmm: Some(VmmProcess {
                    pid: 1234,
                    start_time: 99
                }),
            })
        );
    }

    #[test]
    fn lease_with_a_dead_vmm_is_inactive_and_keeps_its_cid() {
        let harness = Harness::new();
        let vmid = Ulid::generate();
        harness.start_vmm(vmid, Some(42));
        harness.set_process(1234, None);
        assert!(!harness.is_active(vmid));
        assert_eq!(harness.reserve(vmid, None).unwrap(), 42);
    }

    #[test]
    fn lease_whose_pid_was_reused_by_another_process_is_inactive() {
        let harness = Harness::new();
        let vmid = Ulid::generate();
        harness.start_vmm(vmid, Some(42));
        harness.set_process(1234, Some(500));
        assert!(!harness.is_active(vmid));
        harness.allocator.release(vmid, None).unwrap();
    }

    #[test]
    fn recording_a_vmm_that_already_exited_leaves_the_lease_inactive() {
        let harness = Harness::new();
        let vmid = Ulid::generate();
        let reservation = harness.allocator.reserve(vmid, Some(42)).unwrap();
        harness
            .allocator
            .record_vmm_process_owned(vmid, reservation.token, 1234)
            .unwrap();
        assert!(!harness.is_active(vmid));
    }

    #[test]
    fn only_the_owning_token_can_record_or_release_an_active_lease() {
        let harness = Harness::new();
        let vmid = Ulid::generate();
        let stale = harness.start_vmm(vmid, Some(42));
        harness.set_process(1234, None);
        let current = harness.allocator.reserve(vmid, Some(42)).unwrap();
        assert_ne!(stale.token, current.token);

        harness.set_process(1234, Some(99));
        drop(
            harness
                .allocator
                .record_vmm_process_owned(vmid, stale.token, 1234)
                .unwrap_err(),
        );
        assert_eq!(
            harness.allocator.read_registry().unwrap().leases[&vmid.to_string()]
                .holder
                .as_ref()
                .unwrap()
                .vmm,
            None
        );
        drop(
            harness
                .allocator
                .release(vmid, Some(stale.token))
                .unwrap_err(),
        );
        drop(harness.allocator.release(vmid, None).unwrap_err());
        harness
            .allocator
            .release(vmid, Some(current.token))
            .unwrap();
        assert!(!harness.is_active(vmid));
    }

    #[test]
    fn rollback_frees_the_cid_and_ignores_a_missing_lease() {
        let harness = Harness::new();
        let vmid = Ulid::generate();
        let reservation = harness.allocator.reserve(vmid, Some(42)).unwrap();
        harness
            .allocator
            .release(vmid, Some(reservation.token))
            .unwrap();
        harness
            .allocator
            .release(vmid, Some(reservation.token))
            .unwrap();
        assert_eq!(harness.reserve(Ulid::generate(), Some(42)).unwrap(), 42);
    }

    #[test]
    fn release_without_a_registry_does_not_create_runtime_state() {
        let harness = Harness::new();
        harness.allocator.release(Ulid::generate(), None).unwrap();
        assert!(!harness.directory.exists());
    }

    #[test]
    fn failed_writes_and_rejected_reservations_leave_the_registry_unchanged() {
        let mut harness = Harness::new();
        let active = Ulid::generate();
        let other = Ulid::generate();
        harness.reserve(active, Some(42)).unwrap();
        let previous_contents = fs::read(&harness.allocator.registry_path).unwrap();

        for (vmid, requested) in [(active, None), (other, Some(42)), (other, Some(2))] {
            drop(harness.reserve(vmid, requested).unwrap_err());
        }
        harness.allocator.fail_temporary_sync = true;
        drop(harness.reserve(other, Some(43)).unwrap_err());

        assert_eq!(
            fs::read(&harness.allocator.registry_path).unwrap(),
            previous_contents
        );
        assert_eq!(fs::read_dir(&harness.directory).unwrap().count(), 2);
    }

    #[test]
    fn legacy_registries_keep_assignments_and_only_live_holders() {
        let harness = Harness::new();
        let v1_vm = Ulid::generate();
        harness.write_registry(&serde_json::json!({
            "version": 1,
            "assignments": { v1_vm.to_string(): 42 },
        }));
        assert!(!harness.is_active(v1_vm));
        assert_eq!(harness.reserve(v1_vm, None).unwrap(), 42);
        assert_eq!(
            harness.allocator.read_registry().unwrap().version,
            REGISTRY_VERSION
        );

        let exited = Ulid::generate();
        let running = Ulid::generate();
        let holder = serde_json::json!({ "boot_id": "first-boot" });
        harness.write_registry(&serde_json::json!({
            "version": 2,
            "assignments": { exited.to_string(): 43, running.to_string(): 44 },
            "process_exited": [exited.to_string()],
            "lease_tokens": {},
            "holders": { exited.to_string(): holder, running.to_string(): holder },
        }));
        assert!(!harness.is_active(exited));
        assert!(harness.is_active(running));
        assert_eq!(harness.reserve(exited, None).unwrap(), 43);
    }

    #[test]
    fn unsupported_registry_versions_are_rejected() {
        let harness = Harness::new();
        harness.write_registry(&serde_json::json!({ "version": 4, "leases": {} }));
        drop(
            harness
                .allocator
                .ensure_no_active_lease(Ulid::generate())
                .unwrap_err(),
        );
    }

    #[test]
    fn real_proc_reports_this_process_as_live_with_a_stable_start_time() {
        let allocator = VsockCidAllocator::new(std::env::temp_dir().join("unused.json"));
        let pid = std::process::id();
        let first = allocator.live_process_start_time(pid).unwrap();
        assert!(first.is_some());
        assert_eq!(allocator.live_process_start_time(pid).unwrap(), first);
        assert!(allocator.process_may_be_running(pid));
        assert_ne!(allocator.current_boot_id().unwrap(), "");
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
    fn temp_files_left_by_an_earlier_boot_dont_block_writes() {
        let harness = Harness::new();
        fs::create_dir_all(&harness.directory).unwrap();
        // what the old pid-and-counter naming would pick first after a reboot
        let leftover = harness
            .allocator
            .registry_path
            .with_extension(format!("json.tmp-{}-0", std::process::id()));
        fs::write(&leftover, b"half written").unwrap();
        for _ in 0..3 {
            harness.reserve(Ulid::generate(), None).unwrap();
        }
        assert_eq!(fs::read(&leftover).unwrap(), b"half written");
    }

    #[test]
    fn bare_file_name_registry_uses_the_current_directory() {
        // cargo runs unit tests from the package directory, so this lands there
        let name = format!("odorobo-relative-cids-{}.json", Ulid::generate());
        let mut allocator = VsockCidAllocator::new(&name);
        allocator.fake_host = Some(Arc::new(FakeHost::default()));
        let vmid = Ulid::generate();
        let reserved = allocator.reserve(vmid, Some(42));
        let released = reserved
            .as_ref()
            .map(|reservation| allocator.release(vmid, Some(reservation.token)));
        drop(fs::remove_file(&name));
        drop(fs::remove_file(
            std::path::Path::new(&name).with_extension("json.lock"),
        ));
        released.unwrap().unwrap();
        assert_eq!(reserved.unwrap().cid, 42);
    }
}
