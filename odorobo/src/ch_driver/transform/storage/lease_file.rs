use serde::{Deserialize, Serialize};
use std::{
    fs, io,
    path::{Path, PathBuf},
};
use tracing::warn;
use url::Url;

const LEASE_FILE_NAME: &str = "storage-leases.json";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedLease {
    pub key: String,
    pub uri: Url,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handle: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed_release: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pending: bool,
}

impl PersistedLease {
    pub const fn pending(key: String, uri: Url) -> Self {
        Self {
            key,
            uri,
            handle: None,
            failed_release: None,
            pending: true,
        }
    }
}

#[derive(Serialize, Deserialize)]
struct LeaseFile {
    leases: Vec<PersistedLease>,
}

pub fn lease_path(root: &Path, vmid: &str) -> PathBuf {
    root.join(vmid).join(LEASE_FILE_NAME)
}

pub fn save(root: &Path, vmid: &str, leases: Vec<PersistedLease>) -> io::Result<()> {
    let path = lease_path(root, vmid);
    if leases.is_empty() {
        return match fs::remove_file(&path) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        };
    }
    let vm_dir = root.join(vmid);
    fs::create_dir_all(&vm_dir)?;
    let temp_path = vm_dir.join(format!("{LEASE_FILE_NAME}.tmp"));
    let mut file = fs::File::create(&temp_path)?;
    serde_json::to_writer(&mut file, &LeaseFile { leases })?;
    file.sync_all()?;
    fs::rename(&temp_path, &path)
}

pub fn load(root: &Path, vmid: &str) -> io::Result<Vec<PersistedLease>> {
    match fs::read(lease_path(root, vmid)) {
        Ok(contents) => Ok(serde_json::from_slice::<LeaseFile>(&contents)?.leases),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error),
    }
}

pub fn load_all(root: &Path) -> io::Result<Vec<(String, Vec<PersistedLease>)>> {
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut persisted = Vec::new();
    for entry in entries {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let vmid = entry.file_name().to_string_lossy().into_owned();
        match load(root, &vmid) {
            Ok(leases) if leases.is_empty() => {}
            Ok(leases) => persisted.push((vmid, leases)),
            Err(error) => {
                warn!(vmid, %error, "Skipping unreadable persisted storage leases");
            }
        }
    }
    Ok(persisted)
}
