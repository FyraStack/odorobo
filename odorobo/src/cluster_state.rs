use std::{collections::BTreeMap, fmt::Display, sync::Arc, time::Duration};

use etcd_client::{
    Certificate, Client, Compare, CompareOp, ConnectOptions, GetOptions, Identity, TlsOptions, Txn,
    TxnOp, TxnOpResponse,
};
use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use thiserror::Error;
use tokio::sync::RwLock;
use ulid::Ulid;

pub const VM_MANIFESTS_PREFIX: &str = "/odorobo/v1/vm-manifests";
pub const PLACEMENT_PREFIX: &str = "/odorobo/v1/placement";
pub const RECORD_VERSION: u16 = 1;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlacementLifecycle {
    #[default]
    Active,
    Stopping,
    Deleting,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlacementRecord {
    pub vmid: Ulid,
    pub node: String,
    // fences late requests meant for an older incarnation of the same VM ID
    #[serde(default)]
    pub generation: Option<Ulid>,
    #[serde(default)]
    pub lifecycle: PlacementLifecycle,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VmState<T> {
    pub manifest: T,
    pub placement: PlacementRecord,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopIntent {
    Shutdown,
    Delete,
}

impl StopIntent {
    const fn lifecycle(self) -> PlacementLifecycle {
        match self {
            Self::Shutdown => PlacementLifecycle::Stopping,
            Self::Delete => PlacementLifecycle::Deleting,
        }
    }
}

#[derive(Debug, Error)]
pub enum StateError {
    #[error("state store operation failed: {0}")]
    Backend(String),
    #[error("state record has unsupported version {0}")]
    UnsupportedVersion(u16),
    #[error("state record is missing")]
    Missing,
    #[error("state record already exists with different intent")]
    AlreadyExists,
    #[error("manifest and placement are incomplete or inconsistent")]
    Incomplete,
    #[error("state changed concurrently or stop lifecycle conflicts")]
    Conflict,
    #[error("state serialization failed: {0}")]
    Serialization(#[from] serde_json::Error),
}

#[derive(Debug)]
pub struct InvalidVmState {
    pub id: String,
    pub error: StateError,
}

#[derive(Debug)]
pub struct VmStateSnapshot<T> {
    pub states: Vec<VmState<T>>,
    pub invalid: Vec<InvalidVmState>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct VersionedRecord<T> {
    version: u16,
    value: T,
}

fn decode_record<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, StateError> {
    let record: VersionedRecord<serde_json::Value> = serde_json::from_slice(bytes)?;
    if record.version != RECORD_VERSION {
        return Err(StateError::UnsupportedVersion(record.version));
    }
    Ok(serde_json::from_value(record.value)?)
}

fn encode_record<T: Serialize>(value: &T) -> Result<Vec<u8>, StateError> {
    Ok(serde_json::to_vec(&VersionedRecord {
        version: RECORD_VERSION,
        value,
    })?)
}

fn list_prefix(prefix: &str) -> String {
    format!("{}/", prefix.trim_end_matches('/'))
}

fn backend_error(error: impl Display) -> StateError {
    StateError::Backend(error.to_string())
}

#[derive(Debug, Default)]
struct RawVmPair {
    manifest: Option<Vec<u8>>,
    placement: Option<Vec<u8>>,
}

fn decode_pair<T: DeserializeOwned>(
    vmid: Ulid,
    raw: &RawVmPair,
) -> Result<Option<VmState<T>>, StateError> {
    match (&raw.manifest, &raw.placement) {
        (None, None) => Ok(None),
        (Some(manifest), Some(placement)) => {
            let placement: PlacementRecord = decode_record(placement)?;
            if placement.vmid != vmid {
                return Err(StateError::Incomplete);
            }
            Ok(Some(VmState {
                manifest: decode_record(manifest)?,
                placement,
            }))
        }
        _ => Err(StateError::Incomplete),
    }
}

fn pair_vm_state<T: DeserializeOwned>(entries: Vec<(String, Vec<u8>)>) -> VmStateSnapshot<T> {
    let manifest_prefix = list_prefix(VM_MANIFESTS_PREFIX);
    let placement_prefix = list_prefix(PLACEMENT_PREFIX);
    let mut raw = BTreeMap::<String, RawVmPair>::new();
    for (record_key, bytes) in entries {
        if let Some(id) = record_key.strip_prefix(&manifest_prefix) {
            raw.entry(id.to_owned()).or_default().manifest = Some(bytes);
        } else if let Some(id) = record_key.strip_prefix(&placement_prefix) {
            raw.entry(id.to_owned()).or_default().placement = Some(bytes);
        }
    }

    let mut snapshot = VmStateSnapshot {
        states: Vec::new(),
        invalid: Vec::new(),
    };
    for (id, pair) in raw {
        let decoded = id
            .parse::<Ulid>()
            .map_err(|_| StateError::Incomplete)
            .and_then(|vmid| decode_pair(vmid, &pair));
        match decoded {
            Ok(Some(state)) => snapshot.states.push(state),
            Ok(None) => {}
            Err(error) => snapshot.invalid.push(InvalidVmState { id, error }),
        }
    }
    snapshot
}

enum StopPlan {
    AlreadyMarked(PlacementRecord),
    Mark {
        placement: PlacementRecord,
        encoded: Vec<u8>,
    },
}

fn plan_stop(vmid: Ulid, intent: StopIntent, raw: &RawVmPair) -> Result<StopPlan, StateError> {
    let Some(mut placement) = decode_pair::<serde_json::Value>(vmid, raw)?.map(|s| s.placement)
    else {
        return Err(StateError::Missing);
    };
    if placement.lifecycle == intent.lifecycle() {
        return Ok(StopPlan::AlreadyMarked(placement));
    }
    // shutdown and delete finalize the same way, so a delete can take over a
    // stuck shutdown. a delete never gets downgraded back to a shutdown though.
    let escalates_stop =
        placement.lifecycle == PlacementLifecycle::Stopping && intent == StopIntent::Delete;
    if placement.lifecycle != PlacementLifecycle::Active && !escalates_stop {
        return Err(StateError::Conflict);
    }
    placement.lifecycle = intent.lifecycle();
    let encoded = encode_record(&placement)?;
    Ok(StopPlan::Mark { placement, encoded })
}

fn pair_awaits_finalization(
    expected: &PlacementRecord,
    raw: &RawVmPair,
) -> Result<bool, StateError> {
    match decode_pair::<serde_json::Value>(expected.vmid, raw)? {
        None => Ok(false),
        Some(state) if state.placement == *expected => Ok(true),
        Some(_) => Err(StateError::Conflict),
    }
}

pub fn key<T: Display + ?Sized>(prefix: &str, id: &T) -> String {
    format!("{prefix}/{id}")
}

#[derive(Clone)]
pub struct EtcdStateStore {
    client: Arc<Client>,
}

fn read_pem(path: &str, what: &str) -> Result<Vec<u8>, StateError> {
    std::fs::read(path).map_err(|error| StateError::Backend(format!("read etcd {what}: {error}")))
}

impl TlsConfig {
    fn options(&self) -> Result<TlsOptions, StateError> {
        let ca = Certificate::from_pem(read_pem(&self.ca_file, "CA file")?);
        let mut options = TlsOptions::new().ca_certificate(ca);
        if let Some(identity) = &self.client_identity {
            options = options.identity(Identity::from_pem(
                read_pem(&identity.cert_file, "client certificate")?,
                read_pem(&identity.key_file, "client key")?,
            ));
        }
        Ok(options)
    }
}

impl EtcdStateStore {
    pub async fn connect(settings: &EtcdSettings) -> Result<Self, StateError> {
        let mut options = ConnectOptions::default()
            .with_timeout(settings.timeout)
            .with_connect_timeout(settings.timeout);
        if let Some(credentials) = &settings.credentials {
            options = options.with_user(
                credentials.username.as_str(),
                credentials.password.expose_secret(),
            );
        }
        if let Some(tls) = &settings.tls {
            options = options.with_tls(tls.options()?);
        }

        let attempts = settings.connect_attempts.max(1);
        let mut last_error = None;
        for attempt in 0..attempts {
            let result = match Client::connect(&settings.endpoints, Some(options.clone())).await {
                Ok(mut client) => client.status().await.map(|_| client),
                Err(error) => Err(error),
            };
            match result {
                Ok(client) => {
                    return Ok(Self {
                        client: Arc::new(client),
                    });
                }
                Err(error) => last_error = Some(error.to_string()),
            }
            let next_attempt = attempt.saturating_add(1);
            if next_attempt < attempts {
                let delay_ms = 100_u64.saturating_mul(u64::from(next_attempt));
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            }
        }
        Err(StateError::Backend(format!(
            "unable to connect to etcd after {attempts} attempts: {}",
            last_error.unwrap_or_else(|| "unknown error".to_owned())
        )))
    }

    fn client(&self) -> Client {
        Client::clone(&self.client)
    }

    // one txn so every read sees the same revision
    async fn snapshot(
        &self,
        reads: Vec<(String, Option<GetOptions>)>,
    ) -> Result<Vec<Vec<(String, Vec<u8>)>>, StateError> {
        let ops: Vec<_> = reads
            .into_iter()
            .map(|(read_key, options)| TxnOp::get(read_key, options))
            .collect();
        let response = self
            .client()
            .txn(Txn::new().and_then(ops))
            .await
            .map_err(backend_error)?;
        response
            .op_responses()
            .into_iter()
            .map(|op| match op {
                TxnOpResponse::Get(get) => get
                    .kvs()
                    .iter()
                    .map(|kv| {
                        Ok((
                            kv.key_str().map_err(backend_error)?.to_owned(),
                            kv.value().to_vec(),
                        ))
                    })
                    .collect(),
                _ => Err(StateError::Backend(
                    "unexpected etcd transaction response".to_owned(),
                )),
            })
            .collect()
    }

    async fn read_vm_pair(&self, vmid: Ulid) -> Result<RawVmPair, StateError> {
        let mut results = self
            .snapshot(vec![
                (key(VM_MANIFESTS_PREFIX, &vmid), None),
                (key(PLACEMENT_PREFIX, &vmid), None),
            ])
            .await?
            .into_iter();
        let mut first_value = || {
            results
                .next()
                .and_then(|values| values.into_iter().next())
                .map(|(_, value)| value)
        };
        let manifest = first_value();
        let placement = first_value();
        Ok(RawVmPair {
            manifest,
            placement,
        })
    }

    async fn read_vm_entries(&self) -> Result<Vec<(String, Vec<u8>)>, StateError> {
        let prefix_read =
            |prefix: &str| (list_prefix(prefix), Some(GetOptions::new().with_prefix()));
        Ok(self
            .snapshot(vec![
                prefix_read(VM_MANIFESTS_PREFIX),
                prefix_read(PLACEMENT_PREFIX),
            ])
            .await?
            .into_iter()
            .flatten()
            .collect())
    }

    async fn create_vm_state(
        &self,
        manifest_key: &str,
        manifest: Vec<u8>,
        placement_key: &str,
        placement: Vec<u8>,
    ) -> Result<(), StateError> {
        let transaction = Txn::new()
            .when([
                Compare::version(manifest_key, CompareOp::Equal, 0),
                Compare::version(placement_key, CompareOp::Equal, 0),
            ])
            .and_then([
                TxnOp::put(manifest_key, manifest, None),
                TxnOp::put(placement_key, placement, None),
            ]);
        let response = self
            .client()
            .txn(transaction)
            .await
            .map_err(backend_error)?;
        if response.succeeded() {
            Ok(())
        } else {
            Err(StateError::AlreadyExists)
        }
    }

    async fn begin_vm_stop(
        &self,
        vmid: Ulid,
        intent: StopIntent,
    ) -> Result<PlacementRecord, StateError> {
        let manifest_key = key(VM_MANIFESTS_PREFIX, &vmid);
        let placement_key = key(PLACEMENT_PREFIX, &vmid);
        let raw = self.read_vm_pair(vmid).await?;
        let (placement, encoded) = match plan_stop(vmid, intent, &raw)? {
            StopPlan::AlreadyMarked(placement) => return Ok(placement),
            StopPlan::Mark { placement, encoded } => (placement, encoded),
        };
        let (Some(previous_manifest), Some(previous_placement)) = (raw.manifest, raw.placement)
        else {
            return Err(StateError::Incomplete);
        };
        let response = self
            .client()
            .txn(
                Txn::new()
                    .when([
                        Compare::value(
                            placement_key.as_str(),
                            CompareOp::Equal,
                            previous_placement,
                        ),
                        Compare::value(manifest_key.as_str(), CompareOp::Equal, previous_manifest),
                    ])
                    .and_then([TxnOp::put(placement_key.as_str(), encoded, None)]),
            )
            .await
            .map_err(backend_error)?;
        if response.succeeded() {
            return Ok(placement);
        }
        // lost the race, which is only fine if the winner set the same marker
        match plan_stop(vmid, intent, &self.read_vm_pair(vmid).await?)? {
            StopPlan::AlreadyMarked(current) => Ok(current),
            StopPlan::Mark { .. } => Err(StateError::Conflict),
        }
    }

    async fn delete_exact_pair(&self, expected: &PlacementRecord) -> Result<(), StateError> {
        let manifest_key = key(VM_MANIFESTS_PREFIX, &expected.vmid);
        let placement_key = key(PLACEMENT_PREFIX, &expected.vmid);
        let raw = self.read_vm_pair(expected.vmid).await?;
        if !pair_awaits_finalization(expected, &raw)? {
            return Ok(());
        }
        let (Some(manifest), Some(placement)) = (raw.manifest, raw.placement) else {
            return Err(StateError::Incomplete);
        };
        let response = self
            .client()
            .txn(
                Txn::new()
                    .when([
                        Compare::value(placement_key.as_str(), CompareOp::Equal, placement),
                        Compare::value(manifest_key.as_str(), CompareOp::Equal, manifest),
                    ])
                    .and_then([
                        TxnOp::delete(manifest_key.as_str(), None),
                        TxnOp::delete(placement_key.as_str(), None),
                    ]),
            )
            .await
            .map_err(backend_error)?;
        if response.succeeded() {
            Ok(())
        } else {
            Err(StateError::Conflict)
        }
    }
}

#[derive(Clone)]
pub enum StateStore {
    Etcd(EtcdStateStore),
    Memory(MemoryStateStore),
}

impl StateStore {
    pub async fn connect(settings: &EtcdSettings) -> Result<Self, StateError> {
        Ok(Self::Etcd(EtcdStateStore::connect(settings).await?))
    }

    pub async fn list_vm_state<T: DeserializeOwned + Send>(
        &self,
    ) -> Result<VmStateSnapshot<T>, StateError> {
        let entries = match self {
            Self::Etcd(store) => store.read_vm_entries().await?,
            Self::Memory(store) => store.read_vm_entries().await,
        };
        Ok(pair_vm_state(entries))
    }

    pub async fn get_vm_state<T: DeserializeOwned + Send>(
        &self,
        vmid: Ulid,
    ) -> Result<Option<VmState<T>>, StateError> {
        let raw = match self {
            Self::Etcd(store) => store.read_vm_pair(vmid).await?,
            Self::Memory(store) => store.read_vm_pair(vmid).await,
        };
        decode_pair(vmid, &raw)
    }

    pub async fn create_vm_state<T: Serialize + DeserializeOwned + PartialEq + Send + Sync>(
        &self,
        vmid: Ulid,
        manifest: &T,
        placement: &PlacementRecord,
    ) -> Result<(), StateError> {
        if placement.vmid != vmid || placement.lifecycle != PlacementLifecycle::Active {
            return Err(StateError::Conflict);
        }
        let is_same = |existing: &VmState<T>| {
            existing.manifest == *manifest && existing.placement == *placement
        };
        if let Some(existing) = self.get_vm_state::<T>(vmid).await? {
            return if is_same(&existing) {
                Ok(())
            } else {
                Err(StateError::AlreadyExists)
            };
        }

        let manifest_key = key(VM_MANIFESTS_PREFIX, &vmid);
        let placement_key = key(PLACEMENT_PREFIX, &vmid);
        let manifest_bytes = encode_record(manifest)?;
        let placement_bytes = encode_record(placement)?;

        let result = match self {
            Self::Etcd(store) => {
                store
                    .create_vm_state(
                        &manifest_key,
                        manifest_bytes,
                        &placement_key,
                        placement_bytes,
                    )
                    .await
            }
            Self::Memory(store) => {
                let mut values = store.values.write().await;
                if values.contains_key(&manifest_key) || values.contains_key(&placement_key) {
                    Err(StateError::AlreadyExists)
                } else {
                    values.insert(manifest_key, manifest_bytes);
                    values.insert(placement_key, placement_bytes);
                    drop(values);
                    Ok(())
                }
            }
        };
        if matches!(result, Err(StateError::AlreadyExists))
            && let Some(existing) = self.get_vm_state::<T>(vmid).await?
            && is_same(&existing)
        {
            return Ok(());
        }
        result
    }

    pub async fn begin_vm_stop(
        &self,
        vmid: Ulid,
        intent: StopIntent,
    ) -> Result<PlacementRecord, StateError> {
        match self {
            Self::Etcd(store) => store.begin_vm_stop(vmid, intent).await,
            Self::Memory(store) => {
                let mut values = store.values.write().await;
                let raw = MemoryStateStore::pair_from(&values, vmid);
                let placement = match plan_stop(vmid, intent, &raw)? {
                    StopPlan::AlreadyMarked(placement) => placement,
                    StopPlan::Mark { placement, encoded } => {
                        values.insert(key(PLACEMENT_PREFIX, &vmid), encoded);
                        placement
                    }
                };
                drop(values);
                Ok(placement)
            }
        }
    }

    pub async fn complete_vm_stop(&self, expected: &PlacementRecord) -> Result<(), StateError> {
        if expected.lifecycle == PlacementLifecycle::Active {
            return Err(StateError::Conflict);
        }
        self.delete_exact_pair(expected).await
    }

    pub async fn discard_failed_create(
        &self,
        expected: &PlacementRecord,
    ) -> Result<(), StateError> {
        if expected.lifecycle != PlacementLifecycle::Active {
            return Err(StateError::Conflict);
        }
        self.delete_exact_pair(expected).await
    }

    async fn delete_exact_pair(&self, expected: &PlacementRecord) -> Result<(), StateError> {
        match self {
            Self::Etcd(store) => store.delete_exact_pair(expected).await,
            Self::Memory(store) => {
                let mut values = store.values.write().await;
                let raw = MemoryStateStore::pair_from(&values, expected.vmid);
                if pair_awaits_finalization(expected, &raw)? {
                    values.remove(&key(PLACEMENT_PREFIX, &expected.vmid));
                    values.remove(&key(VM_MANIFESTS_PREFIX, &expected.vmid));
                }
                drop(values);
                Ok(())
            }
        }
    }
}

#[cfg(test)]
impl StateStore {
    async fn put<T: Serialize + Send + Sync>(
        &self,
        key: &str,
        value: &T,
    ) -> Result<(), StateError> {
        match self {
            Self::Etcd(store) => store.put(key, value).await,
            Self::Memory(store) => store.put(key, value).await,
        }
    }
    async fn get<T: DeserializeOwned + Send>(&self, key: &str) -> Result<Option<T>, StateError> {
        match self {
            Self::Etcd(store) => store.get(key).await,
            Self::Memory(store) => store.get(key).await,
        }
    }
    async fn delete(&self, key: &str) -> Result<(), StateError> {
        match self {
            Self::Etcd(store) => store.delete(key).await,
            Self::Memory(store) => store.delete(key).await,
        }
    }
}

#[derive(Debug, Clone)]
pub struct EtcdSettings {
    pub endpoints: Vec<String>,
    pub credentials: Option<EtcdCredentials>,
    pub tls: Option<TlsConfig>,
    pub timeout: Duration,
    pub connect_attempts: u32,
}

#[derive(Debug, Clone)]
pub struct EtcdCredentials {
    pub username: String,
    pub password: SecretString,
}

#[derive(Debug, Clone)]
pub struct TlsConfig {
    pub ca_file: String,
    pub client_identity: Option<ClientIdentity>,
}

#[derive(Debug, Clone)]
pub struct ClientIdentity {
    pub cert_file: String,
    pub key_file: String,
}

#[cfg(test)]
impl EtcdStateStore {
    async fn put<T: Serialize + Send + Sync>(
        &self,
        key: &str,
        value: &T,
    ) -> Result<(), StateError> {
        self.client()
            .put(key, encode_record(value)?, None)
            .await
            .map(|_| ())
            .map_err(backend_error)
    }

    async fn get<T: DeserializeOwned + Send>(&self, key: &str) -> Result<Option<T>, StateError> {
        let response = self.client().get(key, None).await.map_err(backend_error)?;
        let Some(value) = response.kvs().first() else {
            return Ok(None);
        };
        Ok(Some(decode_record(value.value())?))
    }

    async fn delete(&self, key: &str) -> Result<(), StateError> {
        self.client()
            .delete(key, None)
            .await
            .map(|_| ())
            .map_err(backend_error)
    }
}

#[derive(Clone, Default)]
pub struct MemoryStateStore {
    values: Arc<RwLock<BTreeMap<String, Vec<u8>>>>,
}

impl MemoryStateStore {
    fn pair_from(values: &BTreeMap<String, Vec<u8>>, vmid: Ulid) -> RawVmPair {
        RawVmPair {
            manifest: values.get(&key(VM_MANIFESTS_PREFIX, &vmid)).cloned(),
            placement: values.get(&key(PLACEMENT_PREFIX, &vmid)).cloned(),
        }
    }

    async fn read_vm_pair(&self, vmid: Ulid) -> RawVmPair {
        Self::pair_from(&*self.values.read().await, vmid)
    }

    async fn read_vm_entries(&self) -> Vec<(String, Vec<u8>)> {
        let manifest_prefix = list_prefix(VM_MANIFESTS_PREFIX);
        let placement_prefix = list_prefix(PLACEMENT_PREFIX);
        self.values
            .read()
            .await
            .iter()
            .filter(|(record_key, _)| {
                record_key.starts_with(&manifest_prefix)
                    || record_key.starts_with(&placement_prefix)
            })
            .map(|(record_key, value)| (record_key.clone(), value.clone()))
            .collect()
    }
}

#[cfg(test)]
impl MemoryStateStore {
    async fn put<T: Serialize + Send + Sync>(
        &self,
        key: &str,
        value: &T,
    ) -> Result<(), StateError> {
        let record = encode_record(value)?;
        self.values.write().await.insert(key.to_owned(), record);
        Ok(())
    }
    async fn get<T: DeserializeOwned + Send>(&self, key: &str) -> Result<Option<T>, StateError> {
        let value = self.values.read().await.get(key).cloned();
        let Some(value) = value else {
            return Ok(None);
        };
        Ok(Some(decode_record(&value)?))
    }
    async fn list<T: DeserializeOwned + Send>(
        &self,
        prefix: &str,
    ) -> Result<Vec<(String, T)>, StateError> {
        let prefix = list_prefix(prefix);
        self.values
            .read()
            .await
            .iter()
            .filter(|(key, _)| key.starts_with(&prefix))
            .map(|(key, value)| Ok((key.clone(), decode_record(value)?)))
            .collect()
    }
    async fn delete(&self, key: &str) -> Result<(), StateError> {
        self.values.write().await.remove(key);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{
        MemoryStateStore, PLACEMENT_PREFIX, PlacementLifecycle, PlacementRecord, StateError,
        StateStore, StopIntent, VM_MANIFESTS_PREFIX, key,
    };
    use std::time::Duration;
    use ulid::Ulid;

    // set to comma-separated endpoints (like http://127.0.0.1:2379) to also
    // run the scenarios against a real etcd
    const ETCD_TEST_ENDPOINTS: &str = "ODOROBO_TEST_ETCD_ENDPOINTS";

    fn memory_store() -> StateStore {
        StateStore::Memory(MemoryStateStore::default())
    }

    async fn etcd_store() -> Option<StateStore> {
        let endpoints: Vec<String> = std::env::var(ETCD_TEST_ENDPOINTS)
            .ok()?
            .split(',')
            .map(str::to_owned)
            .collect();
        Some(
            StateStore::connect(&super::EtcdSettings {
                endpoints,
                credentials: None,
                tls: None,
                timeout: Duration::from_secs(5),
                connect_attempts: 3,
            })
            .await
            .expect("connect to test etcd"),
        )
    }

    // scenarios use fresh VM IDs and clean up after themselves, so a shared etcd is fine
    macro_rules! store_scenario {
        ($name:ident, $scenario:ident) => {
            mod $name {
                #[tokio::test]
                async fn memory() {
                    super::$scenario(&super::memory_store()).await;
                }

                #[tokio::test]
                async fn etcd() {
                    if let Some(store) = super::etcd_store().await {
                        super::$scenario(&store).await;
                    }
                }
            }
        };
    }

    fn placement(vmid: Ulid) -> PlacementRecord {
        PlacementRecord {
            vmid,
            node: "manager-owned-node".to_owned(),
            generation: Some(Ulid::generate()),
            lifecycle: PlacementLifecycle::Active,
        }
    }

    async fn create_pair(store: &StateStore, vmid: Ulid) -> (serde_json::Value, PlacementRecord) {
        let manifest = serde_json::json!({"id": vmid, "name": "demo"});
        let placement = placement(vmid);
        store
            .create_vm_state(vmid, &manifest, &placement)
            .await
            .unwrap();
        (manifest, placement)
    }

    async fn remove_pair(store: &StateStore, vmid: Ulid) {
        store
            .delete(&key(VM_MANIFESTS_PREFIX, &vmid))
            .await
            .unwrap();
        store.delete(&key(PLACEMENT_PREFIX, &vmid)).await.unwrap();
    }

    async fn paired_create_is_atomic_idempotent_and_conflict_safe(store: &StateStore) {
        let vmid = Ulid::generate();
        let (manifest, placement) = create_pair(store, vmid).await;
        store
            .create_vm_state(vmid, &manifest, &placement)
            .await
            .unwrap();
        assert!(matches!(
            store
                .create_vm_state(vmid, &serde_json::json!({"other": true}), &placement)
                .await,
            Err(StateError::AlreadyExists)
        ));
        let state = store
            .get_vm_state::<serde_json::Value>(vmid)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(state.manifest, manifest);
        assert_eq!(state.placement, placement);
        remove_pair(store, vmid).await;
    }
    store_scenario!(
        paired_create,
        paired_create_is_atomic_idempotent_and_conflict_safe
    );

    async fn orphan_is_reported_without_hiding_other_vms(store: &StateStore) {
        let orphan = Ulid::generate();
        let healthy = Ulid::generate();
        let (_, healthy_placement) = create_pair(store, healthy).await;
        store
            .put(
                &key(VM_MANIFESTS_PREFIX, &orphan),
                &serde_json::json!({"id": orphan}),
            )
            .await
            .unwrap();

        let snapshot = store.list_vm_state::<serde_json::Value>().await.unwrap();
        assert!(
            snapshot
                .states
                .iter()
                .any(|state| state.placement == healthy_placement)
        );
        assert!(snapshot.invalid.iter().any(|invalid| {
            invalid.id == orphan.to_string() && matches!(invalid.error, StateError::Incomplete)
        }));
        assert!(matches!(
            store.get_vm_state::<serde_json::Value>(orphan).await,
            Err(StateError::Incomplete)
        ));
        // the orphan shouldn't break anything for other VMs
        store
            .begin_vm_stop(healthy, StopIntent::Delete)
            .await
            .unwrap();
        assert!(matches!(
            store.begin_vm_stop(orphan, StopIntent::Delete).await,
            Err(StateError::Incomplete)
        ));

        let placement = placement(orphan);
        store
            .put(&key(PLACEMENT_PREFIX, &orphan), &placement)
            .await
            .unwrap();
        let state = store
            .get_vm_state::<serde_json::Value>(orphan)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(state.placement, placement);
        remove_pair(store, orphan).await;
        remove_pair(store, healthy).await;
    }
    store_scenario!(
        orphan_reporting,
        orphan_is_reported_without_hiding_other_vms
    );

    async fn placement_for_another_vm_is_rejected(store: &StateStore) {
        let vmid = Ulid::generate();
        store
            .put(&key(VM_MANIFESTS_PREFIX, &vmid), &serde_json::json!({}))
            .await
            .unwrap();
        store
            .put(&key(PLACEMENT_PREFIX, &vmid), &placement(Ulid::generate()))
            .await
            .unwrap();
        assert!(matches!(
            store.begin_vm_stop(vmid, StopIntent::Delete).await,
            Err(StateError::Incomplete)
        ));
        remove_pair(store, vmid).await;
    }
    store_scenario!(mismatched_placement, placement_for_another_vm_is_rejected);

    async fn stop_marker_is_durable_and_preserves_manager_owner_and_generation(store: &StateStore) {
        let vmid = Ulid::generate();
        let (manifest, original) = create_pair(store, vmid).await;
        let stopping = store.begin_vm_stop(vmid, StopIntent::Delete).await.unwrap();
        assert_eq!(stopping.node, original.node);
        assert_eq!(stopping.generation, original.generation);
        assert_eq!(stopping.lifecycle, PlacementLifecycle::Deleting);
        assert_eq!(
            store.begin_vm_stop(vmid, StopIntent::Delete).await.unwrap(),
            stopping
        );
        assert!(matches!(
            store.begin_vm_stop(vmid, StopIntent::Shutdown).await,
            Err(StateError::Conflict)
        ));
        let state = store
            .get_vm_state::<serde_json::Value>(vmid)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(state.manifest, manifest);
        assert_eq!(state.placement, stopping);
        assert!(matches!(
            store.create_vm_state(vmid, &manifest, &original).await,
            Err(StateError::AlreadyExists)
        ));
        assert!(matches!(
            store
                .begin_vm_stop(Ulid::generate(), StopIntent::Delete)
                .await,
            Err(StateError::Missing)
        ));
        remove_pair(store, vmid).await;
    }
    store_scenario!(
        stop_marker,
        stop_marker_is_durable_and_preserves_manager_owner_and_generation
    );

    async fn delete_takes_over_a_stuck_shutdown(store: &StateStore) {
        let vmid = Ulid::generate();
        let (_, original) = create_pair(store, vmid).await;
        let stopping = store
            .begin_vm_stop(vmid, StopIntent::Shutdown)
            .await
            .unwrap();
        let deleting = store.begin_vm_stop(vmid, StopIntent::Delete).await.unwrap();
        assert_eq!(deleting.lifecycle, PlacementLifecycle::Deleting);
        assert_eq!(deleting.node, original.node);
        assert_eq!(deleting.generation, original.generation);
        assert!(matches!(
            store.complete_vm_stop(&stopping).await,
            Err(StateError::Conflict)
        ));
        assert!(matches!(
            store.begin_vm_stop(vmid, StopIntent::Shutdown).await,
            Err(StateError::Conflict)
        ));
        store.complete_vm_stop(&deleting).await.unwrap();
        assert!(
            store
                .get_vm_state::<serde_json::Value>(vmid)
                .await
                .unwrap()
                .is_none()
        );
    }
    store_scenario!(delete_escalation, delete_takes_over_a_stuck_shutdown);

    async fn failed_create_discards_only_its_own_active_pair(store: &StateStore) {
        let vmid = Ulid::generate();
        let (_, placement) = create_pair(store, vmid).await;
        let mut stale = placement.clone();
        stale.generation = Some(Ulid::generate());
        assert!(matches!(
            store.discard_failed_create(&stale).await,
            Err(StateError::Conflict)
        ));
        let deleting = store.begin_vm_stop(vmid, StopIntent::Delete).await.unwrap();
        assert!(matches!(
            store.discard_failed_create(&deleting).await,
            Err(StateError::Conflict)
        ));
        assert!(matches!(
            store.discard_failed_create(&placement).await,
            Err(StateError::Conflict)
        ));
        store.complete_vm_stop(&deleting).await.unwrap();

        let (_, placement) = create_pair(store, vmid).await;
        store.discard_failed_create(&placement).await.unwrap();
        store.discard_failed_create(&placement).await.unwrap();
        assert!(
            store
                .get_vm_state::<serde_json::Value>(vmid)
                .await
                .unwrap()
                .is_none()
        );
    }
    store_scenario!(
        failed_create,
        failed_create_discards_only_its_own_active_pair
    );

    async fn completion_compare_rejects_stale_generation_and_retries_exactly(store: &StateStore) {
        let vmid = Ulid::generate();
        create_pair(store, vmid).await;
        let expected = store.begin_vm_stop(vmid, StopIntent::Delete).await.unwrap();
        let mut stale = expected.clone();
        stale.generation = Some(Ulid::generate());
        assert!(matches!(
            store.complete_vm_stop(&stale).await,
            Err(StateError::Conflict)
        ));
        assert!(
            store
                .get_vm_state::<serde_json::Value>(vmid)
                .await
                .unwrap()
                .is_some()
        );
        store.complete_vm_stop(&expected).await.unwrap();
        store.complete_vm_stop(&expected).await.unwrap();
        assert!(
            store
                .get_vm_state::<serde_json::Value>(vmid)
                .await
                .unwrap()
                .is_none()
        );
    }
    store_scenario!(
        completion_compare,
        completion_compare_rejects_stale_generation_and_retries_exactly
    );

    async fn completion_rejects_incomplete_pairs_without_deleting_the_remaining_record(
        store: &StateStore,
    ) {
        let vmid = Ulid::generate();
        create_pair(store, vmid).await;
        let expected = store.begin_vm_stop(vmid, StopIntent::Delete).await.unwrap();
        let placement_key = key(PLACEMENT_PREFIX, &vmid);
        store
            .delete(&key(VM_MANIFESTS_PREFIX, &vmid))
            .await
            .unwrap();

        assert!(matches!(
            store.complete_vm_stop(&expected).await,
            Err(StateError::Incomplete)
        ));
        assert!(
            store
                .get::<PlacementRecord>(&placement_key)
                .await
                .unwrap()
                .is_some()
        );
        remove_pair(store, vmid).await;
    }
    store_scenario!(
        incomplete_completion,
        completion_rejects_incomplete_pairs_without_deleting_the_remaining_record
    );

    #[tokio::test]
    async fn versioned_crud_is_non_destructive_and_rejects_future_versions() {
        let store = MemoryStateStore::default();
        let record_key = key(VM_MANIFESTS_PREFIX, &"vm-1");
        store
            .put(&record_key, &serde_json::json!({"name": "demo"}))
            .await
            .unwrap();
        assert_eq!(
            store.get::<serde_json::Value>(&record_key).await.unwrap(),
            Some(serde_json::json!({"name": "demo"}))
        );
        assert_eq!(
            store
                .list::<serde_json::Value>(VM_MANIFESTS_PREFIX)
                .await
                .unwrap()
                .len(),
            1
        );
        assert!(
            store
                .get::<serde_json::Value>("missing")
                .await
                .unwrap()
                .is_none()
        );
        store.values.write().await.insert(
            record_key.clone(),
            serde_json::to_vec(&serde_json::json!({"version": 2, "value": {}})).unwrap(),
        );
        assert!(matches!(
            store.get::<serde_json::Value>(&record_key).await,
            Err(StateError::UnsupportedVersion(2))
        ));
        assert!(store.values.read().await.contains_key(&record_key));
        store.delete(&record_key).await.unwrap();
        assert!(
            store
                .get::<serde_json::Value>(&record_key)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn prefix_listing_excludes_similarly_named_keys() {
        let store = MemoryStateStore::default();
        store
            .put(&key(PLACEMENT_PREFIX, &"vm-1"), &serde_json::json!(1))
            .await
            .unwrap();
        store
            .put(
                &format!("{PLACEMENT_PREFIX}-backup/vm-2"),
                &serde_json::json!(2),
            )
            .await
            .unwrap();
        assert_eq!(
            store
                .list::<serde_json::Value>(PLACEMENT_PREFIX)
                .await
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn legacy_placement_defaults_to_active_without_a_generation() {
        let placement: PlacementRecord = serde_json::from_value(serde_json::json!({
            "vmid": Ulid::generate(), "node": "legacy-node"
        }))
        .unwrap();
        assert_eq!(placement.lifecycle, PlacementLifecycle::Active);
        assert_eq!(placement.generation, None);
    }
}
