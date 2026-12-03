use cloud_hypervisor_client::{
    SocketBasedApiClient,
    apis::{DefaultApi, Error as ChClientError},
    models::{self, VmConfig, VmInfo, VmmPingResponse},
};
use hyper::{Request, Response, body::Bytes};
use stable_eyre::{
    Result,
    eyre::{Context, eyre},
};
use std::{
    env,
    fs::{self, File},
    future::Future,
    io::BufWriter,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    time::Duration,
};
use thiserror::Error;
use tokio::task::JoinHandle;
use tracing::{debug, error, info, trace};

use crate::ch_driver::{
    provisioning::hooks::HookManager,
    transform::{ConfigTransform, TransformChain},
};

use super::api::call_request;

pub const CONFIG_FILE_NAME: &str = "config.json";
const SOCKET_FILE_NAME: &str = "ch.sock";
pub const VMS_DIR_NAME: &str = "vms";
pub type ConsoleStream = std::fs::File;

const DEFAULT_RUNTIME_ROOT_DIR: &str = "/run/odorobo";
const RUNTIME_ROOT_ENV_VAR: &str = "ODOROBO_RUNTIME_DIR";
// the CH client has no request timeout, so a VMM that accepts on its socket but
// never answers would otherwise wedge whoever is waiting on it forever
const CH_API_TIMEOUT: Duration = Duration::from_secs(10);

pub struct VMInstance {
    pub id: String,
    pub ch_socket_path: PathBuf,
    transformer: TransformChain,
    hook_manager: HookManager,
    child_process: Option<tokio::process::Child>,
    /// Pre-transformed VM config, if available
    pub vm_config: Option<models::VmConfig>,
}

impl std::fmt::Debug for VMInstance {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VMInstance")
            .field("id", &self.id)
            .field("ch_socket_path", &self.ch_socket_path)
            .field("vm_config", &self.vm_config)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Error)]
pub enum ChApiError {
    #[error("Cloud Hypervisor API error {status}: {errors:?}")]
    Api {
        status: hyper::StatusCode,
        errors: Vec<String>,
    },
    #[error(transparent)]
    Client(ChClientError),
}

impl From<ChClientError> for ChApiError {
    fn from(error: ChClientError) -> Self {
        match error {
            ChClientError::Api(api) => Self::Api {
                status: api.code,
                errors: serde_json::from_str::<Vec<String>>(&api.body)
                    .unwrap_or_else(|_| vec![api.body]),
            },
            other => Self::Client(other),
        }
    }
}

impl VMInstance {
    fn new(
        id: &str,
        ch_socket_path: PathBuf,
        transformer: Option<TransformChain>,
        child_process: Option<tokio::process::Child>,
    ) -> Self {
        Self {
            id: id.to_owned(),
            ch_socket_path,
            transformer: transformer.unwrap_or_default(),
            hook_manager: HookManager::default(),
            child_process,
            vm_config: None,
        }
    }

    /// Get a VM instance by its ID through the filesystem database
    ///
    /// Not reliable as of 0.2
    #[deprecated(since = "0.2.0")]
    pub fn get(vmid: &str) -> Option<Self> {
        #[expect(
            deprecated,
            reason = "deprecated filesystem getter is implemented in terms of the deprecated filesystem listing"
        )]
        let instances = Self::list().ok()?;

        instances.into_iter().find(|i| i.id == vmid)
    }

    pub async fn boot(&self) -> Result<()> {
        // boot hooks

        let vm_config = self.info().await?.config;

        debug!(vmid = self.vm_id(), "before_boot hooks invoked");
        self.hook_manager
            .before_boot(self.vm_id(), &vm_config)
            .await?;

        debug!(vmid = self.vm_id(), "boot_vm invoked");
        self.conn()
            .boot_vm()
            .await
            .map_err(ChApiError::from)
            .wrap_err(eyre!("Failed to boot VM {}", self.vm_id()))?;

        // get VM info after boot

        let vm_info_postboot = self.info().await?;

        debug!(vmid = self.vm_id(), "after_boot hooks invoked");
        self.hook_manager
            .after_boot(self.vm_id(), &vm_info_postboot)
            .await?;

        Ok(())
    }

    pub async fn pause(&self) -> Result<()> {
        self.conn()
            .pause_vm()
            .await
            .map_err(ChApiError::from)
            .wrap_err(eyre!("Failed to pause VM {}", self.vm_id()))
    }

    pub async fn resume(&self) -> Result<()> {
        self.conn()
            .resume_vm()
            .await
            .map_err(ChApiError::from)
            .wrap_err(eyre!("Failed to resume VM {}", self.vm_id()))
    }

    /// Initiates a migration from this VM to the specified destination URI.
    ///
    /// Options:
    /// - `dest`: the destination URI to migrate to, in the format expected by CH (e.g. "tcp:<`IP_ADDRESS>:12345`")
    /// - `local`: if true, indicates that the migration is local (e.g. within the same host, for renaming a VM). This is passed to CH and may affect how the migration is performed.
    #[tracing::instrument]
    pub async fn send_migration(&mut self, dest: &str, local: bool) -> Result<()> {
        let conn = self.conn();
        trace!(destination = dest, "Sending migration command to VM");

        let send_migration_data = models::SendMigrationData {
            destination_url: dest.to_owned(),
            local: Some(local),
            ..Default::default()
        };

        conn.vm_send_migration_put(send_migration_data)
            .await
            .map_err(ChApiError::from)
            .wrap_err(eyre!(
                "Failed to send migration command for {}",
                self.vm_id()
            ))?;

        // if migration is successful, we can assume the VM is effectively "gone" from this host, so we can clean up runtime state.
        self.purge_instance_data()
            .wrap_err("Failed to purge instance data after migration")?;

        Ok(())
    }

    /// Prepares the VM to receive a migration by starting a migration receiver in the background.
    /// Returns the URI that the sender should connect to for migration.
    ///
    /// Note: This does not currently track migration state,
    /// so it's currently up to the caller to make sure that the receiver is ready before the sender tries to connect.
    /// Future improvement: add some kind of global tracker for active migrations and their states.
    #[tracing::instrument]
    pub async fn receive_migration(&self) -> Result<(String, JoinHandle<()>)> {
        let conn = self.conn();
        trace!("Preparing VM for migration");

        let rand_port = random_port::PortPicker::new()
            .port_range(49152u16..=65535u16)
            .pick()?;

        trace!(port = rand_port, "Selected random port for migration");

        let receiver_uri = format!("tcp:0.0.0.0:{rand_port}");

        let receive_migration_data = models::ReceiveMigrationData {
            receiver_url: receiver_uri.clone(),
        };

        let vm_id = self.vm_id().to_owned();
        info!(
            vm_id,
            port = rand_port,
            "Preparing VM for migration, spawning receiver in background"
        );

        let migration_task = tokio::spawn(async move {
            match conn
                .vm_receive_migration_put(receive_migration_data)
                .await
                .map_err(ChApiError::from)
                .wrap_err(eyre!("Failed to prepare VM for migration {}", vm_id))
            {
                Ok(()) => {
                    info!(vm_id, "Migration receiver completed successfully");
                    // shut down vm
                    if let Err(e) = conn.shutdown_vmm().await {
                        error!(vm_id, error = ?e, "Failed to shut down VM after migration");
                    }
                }
                Err(e) => error!(vm_id, error = ?e, "Migration receiver failed"),
            }
        });

        Ok((receiver_uri, migration_task))
    }

    pub fn runtime_root() -> PathBuf {
        Self::configured_runtime_root().join(VMS_DIR_NAME)
    }

    pub fn validate_vmid(vmid: &str) -> Result<()> {
        if vmid.is_empty() {
            return Err(eyre!("VM ID cannot be empty"));
        }
        if vmid.contains("..") {
            return Err(eyre!("VM ID cannot contain path traversal sequences"));
        }
        if vmid.contains('/') || vmid.contains('\\') {
            return Err(eyre!("VM ID cannot contain path separators"));
        }
        if vmid.starts_with('.') {
            return Err(eyre!("VM ID cannot start with a dot"));
        }
        Ok(())
    }

    pub fn runtime_dir_for(id: &str) -> PathBuf {
        Self::runtime_root().join(id)
    }

    pub fn runtime_dir(&self) -> PathBuf {
        Self::runtime_dir_for(&self.id)
    }

    pub fn config_path(&self) -> PathBuf {
        self.runtime_dir().join(CONFIG_FILE_NAME)
    }

    pub fn configured_runtime_root() -> PathBuf {
        env::var_os(RUNTIME_ROOT_ENV_VAR)
            .map_or_else(|| PathBuf::from(DEFAULT_RUNTIME_ROOT_DIR), PathBuf::from)
    }

    pub fn conn(&self) -> SocketBasedApiClient {
        cloud_hypervisor_client::socket_based_api_client(self.ch_socket_path.clone())
    }

    pub fn vm_id(&self) -> &str {
        &self.id
    }

    /// Returns the configured PTY/file path for this VM's serial console.
    #[tracing::instrument]
    pub async fn console_path(&self) -> Result<PathBuf> {
        trace!("Getting console file path from CH API");
        let serial = self
            .info()
            .await?
            .config
            .serial
            .ok_or_else(|| eyre!("No serial console configured for {}", self.vm_id()))?;
        let path = serial.file.ok_or_else(|| {
            eyre!(
                "Serial console is not configured as a file for {}",
                self.vm_id()
            )
        })?;
        Ok(PathBuf::from(path))
    }

    /// Returns the configured UNIX socket path for this VM's serial console.
    pub fn console_socket_path(&self) -> PathBuf {
        self.runtime_dir().join("console.sock")
    }

    /// Opens the PTY console device for this VM and returns a connected stream.
    #[tracing::instrument]
    pub async fn open_console(&self) -> Result<ConsoleStream> {
        let pty_path = self.console_path().await?;
        trace!(pty_path = ?pty_path, "Opening console PTY device");
        fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&pty_path)
            .wrap_err_with(|| {
                eyre!(
                    "Failed to open console PTY for {} at {}",
                    self.vm_id(),
                    pty_path.display()
                )
            })
    }

    pub fn ch_socket_path(&self) -> &Path {
        &self.ch_socket_path
    }

    // `create_dir` is intentional: exclusive creation prevents taking over a live/stale VM.
    #[allow(clippy::create_dir)]
    fn claim_runtime_dir(runtime_dir: &Path) -> Result<()> {
        fs::create_dir_all(runtime_dir.parent().unwrap())?;
        fs::create_dir(runtime_dir).wrap_err_with(|| {
            eyre!(
                "VM runtime directory {} already exists or cannot be claimed; refusing takeover",
                runtime_dir.display()
            )
        })
    }

    /// Undoes a failed spawn. This instance claimed the runtime directory, so
    /// removing it (after releasing any transformed resources) is safe and lets
    /// a later create retry instead of tripping the takeover guard.
    async fn cleanup_failed_start(&mut self) {
        if let Some(mut child) = self.child_process.take() {
            _ = child.start_kill();
            _ = child.wait().await;
        }
        if let Err(error) = self.purge_instance_data() {
            error!(
                vm_id = self.vm_id(),
                ?error,
                "Failed to clean up after unsuccessful VM start; runtime directory retained"
            );
        }
    }

    async fn bounded<T, E, F>(&self, operation: &str, request: F) -> Result<T>
    where
        F: Future<Output = std::result::Result<T, E>>,
        ChApiError: From<E>,
    {
        tokio::time::timeout(CH_API_TIMEOUT, request)
            .await
            .map_err(|_| {
                eyre!(
                    "CH API timed out after {CH_API_TIMEOUT:?} during {operation} for VM {}",
                    self.vm_id()
                )
            })?
            .map_err(ChApiError::from)
            .wrap_err(eyre!("Failed to {operation} for VM {}", self.vm_id()))
    }

    pub async fn info(&self) -> Result<VmInfo> {
        self.bounded("get VM info", self.conn().vm_info_get()).await
    }

    pub async fn shutdown(&self) -> Result<()> {
        self.bounded("shut down VM", self.conn().shutdown_vm())
            .await
    }

    async fn shutdown_vmm(&self) -> Result<()> {
        self.bounded("shut down VMM", self.conn().shutdown_vmm())
            .await
    }

    pub async fn acpi_power_button(&self) -> Result<()> {
        self.conn()
            .power_button_vm()
            .await
            .map_err(ChApiError::from)
            .wrap_err(eyre!(
                "Failed to send ACPI power button event to VM {}",
                self.vm_id()
            ))
    }

    pub async fn ping(&self) -> Result<VmmPingResponse> {
        self.bounded("ping VMM", self.conn().vmm_ping_get()).await
    }

    pub fn vmm_exited(&mut self) -> Result<bool> {
        match self.child_process.as_mut() {
            Some(child) => Ok(child.try_wait()?.is_some()),
            None => Ok(false),
        }
    }

    /// Spawn a Cloud Hypervisor process and optionally create/boot its VM.
    ///
    /// `vm_config` is already translated by the CH manifest boundary. The
    /// separate `boot` flag preserves the manifest's desired start behavior;
    /// callers can create a stopped VM without changing its provider config.
    /// The socket is polled for up to roughly 30 seconds before failing.
    #[tracing::instrument(skip_all)]
    pub async fn spawn(
        id: &str,
        vm_config: Option<VmConfig>,
        boot: bool,
        transformer: Option<TransformChain>,
    ) -> Result<Self> {
        let ch_socket_path = Self::runtime_dir_for(id).join(SOCKET_FILE_NAME);
        info!(?ch_socket_path, "Spawning VM");
        let runtime_dir = ch_socket_path.parent().unwrap();
        Self::claim_runtime_dir(runtime_dir)?;

        let ch_process = match tokio::process::Command::new("cloud-hypervisor")
            .arg("--api-socket")
            .arg(&ch_socket_path)
            .spawn()
        {
            Ok(child) => child,
            Err(error) => {
                _ = fs::remove_dir_all(runtime_dir);
                return Err(error.into());
            }
        };
        let mut instance = Self::new(id, ch_socket_path, transformer, Some(ch_process));

        const MAX_ATTEMPTS: u32 = 31;
        for attempt in 0..MAX_ATTEMPTS {
            info!(vm_id = id, attempt, "Checking if CH socket is available");
            if instance.ping().await.is_ok() {
                info!(vm_id = id, "CH socket available");
                if let Some(vm_config) = vm_config {
                    info!(boot, ?vm_config, "Creating VM config");
                    if let Err(error) = instance.create_config(vm_config, boot).await {
                        instance.cleanup_failed_start().await;
                        return Err(error);
                    }
                }
                return Ok(instance);
            }

            if attempt < MAX_ATTEMPTS - 1 {
                tokio::time::sleep(tokio::time::Duration::from_secs(1)).await;
            }
        }

        instance.cleanup_failed_start().await;
        Err(eyre!(
            "CH socket not available after {} attempts for VM {}",
            MAX_ATTEMPTS,
            id
        ))
    }

    /// Gracefully shutdown the VM and VMM, then clean up runtime state.
    ///
    /// If the VMM API is unreachable, cleanup proceeds only once the VMM is
    /// confirmed gone: our child process has exited (or was killed and reaped),
    /// or, without a child handle, nothing is listening on the API socket.
    pub async fn destroy(&mut self) -> Result<()> {
        info!(
            vm_id = self.vm_id(),
            "Destroying VM instance, shutting down VM and cleaning up runtime state"
        );
        match self.info().await {
            Ok(info) => {
                trace!(vm_id = self.vm_id(), state = ?info.state, "Checking VM state before destroy");
                self.hook_manager.before_stop(self.vm_id(), &info).await?;
                if matches!(
                    info.state,
                    models::VmState::Running | models::VmState::Paused
                ) {
                    self.shutdown().await?;
                }
                // CH can exit before it flushes the shutdown reply, so a failed
                // call only matters if the VMM is actually still around
                match self.shutdown_vmm().await {
                    Ok(()) => self.reap_child().await?,
                    Err(error) => self.confirm_vmm_gone().await.map_err(|gone_error| {
                        eyre!(
                            "failed to confirm VMM shutdown; runtime data retained: \
                             {gone_error:#} (API error: {error:#})"
                        )
                    })?,
                }
                if self.vm_config.is_none() {
                    self.vm_config = Some(info.config);
                }
            }
            Err(error) => {
                self.confirm_vmm_gone().await.map_err(|gone_error| {
                    eyre!(
                        "cannot confirm VMM state; refusing destructive cleanup: \
                         {gone_error:#} (API error: {error:#})"
                    )
                })?;
                info!(
                    vm_id = self.vm_id(),
                    "VMM is no longer running; cleaning up its runtime state"
                );
                if let Some(config) = self.vm_config.clone() {
                    let info = VmInfo::new(config, models::VmState::Shutdown);
                    self.hook_manager.before_stop(self.vm_id(), &info).await?;
                }
            }
        }

        let vm_config = self.vm_config.clone().unwrap_or_default();
        self.hook_manager
            .after_stop(self.vm_id(), &vm_config)
            .await?;
        self.purge_instance_data()?;
        Ok(())
    }

    /// Waits for our VMM child to exit after a confirmed shutdown, killing it if
    /// it lingers.
    async fn reap_child(&mut self) -> Result<()> {
        if let Some(child) = self.child_process.as_mut() {
            match tokio::time::timeout(std::time::Duration::from_secs(5), child.wait()).await {
                Ok(Ok(_)) => {}
                Ok(Err(error)) => return Err(eyre!("failed waiting for VMM process: {error}")),
                Err(_) => {
                    child.start_kill().map_err(|error| {
                        eyre!("failed to stop confirmed-shutdown VMM process: {error}")
                    })?;
                    tokio::time::timeout(std::time::Duration::from_secs(5), child.wait())
                        .await
                        .map_err(|_| eyre!("VMM process did not exit after termination"))?
                        .map_err(|error| eyre!("failed waiting for VMM process: {error}"))?;
                }
            }
        }
        self.child_process.take();
        Ok(())
    }

    /// Proves the VMM is not running when its API cannot be reached.
    ///
    /// With a child handle, an exited child is proof; a live but unresponsive
    /// child is ours, so it is killed and reaped. Without one (an orphan left
    /// by an earlier agent process), a refused or missing API socket is proof,
    /// while a socket that still accepts connections is not.
    async fn confirm_vmm_gone(&mut self) -> Result<()> {
        if let Some(child) = self.child_process.as_mut() {
            if child.try_wait()?.is_none() {
                info!(vm_id = %self.id, "VMM API is unresponsive; killing VMM process");
                child.start_kill()?;
            }
            tokio::time::timeout(std::time::Duration::from_secs(5), child.wait())
                .await
                .map_err(|_| eyre!("VMM process did not exit after termination"))??;
            self.child_process.take();
            return Ok(());
        }
        match std::os::unix::net::UnixStream::connect(&self.ch_socket_path) {
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound
                ) =>
            {
                Ok(())
            }
            Ok(_) => Err(eyre!(
                "VMM socket accepts connections but its API is unresponsive"
            )),
            Err(error) => Err(eyre!("cannot probe VMM socket: {error}")),
        }
    }

    /// Tears down a VM runtime this process does not hold an instance for, such
    /// as one left by a previous agent process or a timed-out teardown.
    ///
    /// An absent runtime directory is confirmation: spawn claims it exclusively
    /// and only a completed cleanup removes it. Otherwise the VMM is destroyed
    /// through its API, or cleaned up if it is confirmed gone.
    pub async fn teardown_orphan(id: &str) -> Result<()> {
        let runtime_dir = Self::runtime_dir_for(id);
        if !runtime_dir.exists() {
            return Ok(());
        }
        let mut instance = Self::new(id, runtime_dir.join(SOCKET_FILE_NAME), None, None);
        if instance.config_path().exists() {
            instance.vm_config = Some(instance.load_config()?);
        }
        instance.destroy().await
    }

    /// Purge the runtime data for this VM instance.
    ///
    /// This removes the runtime directory and all its contents if it exists.
    pub fn purge_instance_data(&mut self) -> Result<()> {
        let mut vm_config = self.vm_config.clone().unwrap_or_default();
        self.transformer.teardown(self.vm_id(), &mut vm_config)?;
        let runtime_dir = self.runtime_dir();
        if runtime_dir.exists() {
            fs::remove_dir_all(runtime_dir).wrap_err(eyre!(
                "Failed to remove runtime directory for {}",
                self.vm_id()
            ))?;
        }
        self.vm_config = None;
        Ok(())
    }

    /// Load desired VM config from disk.
    pub fn load_config(&self) -> Result<models::VmConfig> {
        serde_json::from_reader(
            File::open(self.config_path())
                .wrap_err(eyre!("Failed to read config file for {}", self.vm_id()))?,
        )
        .wrap_err(eyre!("Failed to parse config JSON for {}", self.vm_id()))
    }

    /// Save desired VM config to disk.
    pub fn save_config(&self, config: &models::VmConfig) -> Result<()> {
        let file = File::create(self.config_path())
            .wrap_err(eyre!("Failed to open config file for {}", self.vm_id()))?;
        serde_json::to_writer_pretty(BufWriter::new(file), config)
            .wrap_err(eyre!("Failed to write config file for {}", self.vm_id()))
    }

    /// Create and boot a VM with the given config.
    ///
    /// Applies node-specific transforms, saves config to disk, then:
    /// 1. Creates the VM via CH API
    /// 2. Boots the VM (if boot is true)
    pub async fn create_config(&mut self, config: models::VmConfig, boot: bool) -> Result<()> {
        trace!(vm_id = self.vm_id(), "Creating VM with provided config");

        trace!(vm_id = self.vm_id(), "Applying config transforms");
        let mut transformed_config = config;
        self.transformer
            .transform(self.vm_id(), &mut transformed_config)
            .wrap_err(eyre!(
                "Failed to apply config transforms for VM {}",
                self.vm_id()
            ))?;

        self.vm_config = Some(transformed_config.clone());
        // Persist what teardown needs to release, so a runtime orphaned by an
        // agent restart can still be cleaned up.
        self.save_config(&transformed_config)?;

        trace!(vm_id = self.vm_id(), "Creating VM via CH API");
        self.conn()
            .create_vm(transformed_config)
            .await
            .map_err(ChApiError::from)
            .wrap_err(eyre!("Failed to create VM {}", self.vm_id()))?;

        if boot {
            debug!(vm_id = self.vm_id(), "Booting VM");
            self.boot()
                .await
                .wrap_err(eyre!("Failed to boot VM {}", self.vm_id()))?;
        }
        info!(vm_id = self.vm_id(), "VM created and booted");
        Ok(())
    }

    /// Dry-apply a VM config without actually setting it in Cloud Hypervisor,
    /// allowing for live migration of the VM.
    pub async fn prep_config(&mut self, config: models::VmConfig) -> Result<()> {
        self.vm_config = Some(config.clone());

        info!(vm_id = self.vm_id(), "Preparing VM config for migration");
        // simply "transform" the config here without actually setting it in CH, the migrator will do that for us

        let mut transformed_config = config.clone();
        self.transformer
            .transform(self.vm_id(), &mut transformed_config)
            .wrap_err(eyre!(
                "Failed to apply config transforms for VM {}",
                self.vm_id()
            ))?;

        self.save_config(&transformed_config)?;
        self.hook_manager.before_boot(self.vm_id(), &config).await?;

        Ok(())
    }

    pub async fn delete_config(&self) -> Result<()> {
        let conn = self.conn();
        trace!(vm_id = self.vm_id(), "Deleting VM via CH API");
        conn.delete_vm()
            .await
            .map_err(ChApiError::from)
            .wrap_err(eyre!("Failed to delete VM {}", self.vm_id()))?;
        let config_path = self.config_path();
        if config_path.exists() {
            fs::remove_file(config_path)
                .wrap_err(eyre!("Failed to remove config file for {}", self.vm_id()))?;
        }
        Ok(())
    }

    /// Proxy a raw HTTP request to the CH API socket.
    pub async fn call_request(&self, request: Request<Bytes>) -> Result<Response<Bytes>> {
        call_request(self.ch_socket_path(), request)
            .await
            .wrap_err(eyre!("Failed to proxy CH API request for {}", self.vm_id()))
    }

    /// List running VM instances.
    ///
    /// Scans runtime root for directories with valid sockets.
    #[deprecated(since = "0.2.0")]
    pub fn list() -> Result<Vec<Self>> {
        let root = Self::runtime_root();
        fs::create_dir_all(&root)?;
        Ok(fs::read_dir(root)?
            .filter_map(|entry| {
                entry.ok().and_then(|entry| {
                    if !entry.file_type().ok()?.is_dir() {
                        return None;
                    }

                    let id = entry.file_name().to_string_lossy().to_string();
                    let ch_socket_path = Self::runtime_dir_for(&id).join(SOCKET_FILE_NAME);

                    Some(Self::new(&id, ch_socket_path, None, None))
                })
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::VMInstance;
    use std::{fs, path::Path};

    #[test]
    fn existing_runtime_directory_is_never_taken_over_or_purged() {
        let runtime_dir =
            std::env::temp_dir().join(format!("odorobo-runtime-{}", ulid::Ulid::generate()));
        fs::create_dir_all(&runtime_dir).expect("create runtime dir");
        let marker = runtime_dir.join("config.json");
        fs::write(&marker, b"keep").expect("write marker");

        assert!(VMInstance::claim_runtime_dir(Path::new(&runtime_dir)).is_err());
        assert_eq!(fs::read(&marker).expect("marker remains"), b"keep");
        fs::remove_dir_all(runtime_dir).expect("remove fixture");
    }

    fn scratch_dir() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("odorobo-vmm-{}", ulid::Ulid::generate()));
        fs::create_dir_all(&dir).expect("create scratch dir");
        dir
    }

    fn instance(socket: std::path::PathBuf, child: Option<tokio::process::Child>) -> VMInstance {
        VMInstance::new("test-vm", socket, None, child)
    }

    #[tokio::test]
    async fn missing_or_refused_socket_confirms_an_orphaned_vmm_is_gone() {
        let dir = scratch_dir();
        let socket = dir.join("ch.sock");
        instance(socket.clone(), None)
            .confirm_vmm_gone()
            .await
            .unwrap();

        // A stale socket file with no listener refuses connections.
        drop(std::os::unix::net::UnixListener::bind(&socket).expect("bind"));
        instance(socket, None).confirm_vmm_gone().await.unwrap();
        fs::remove_dir_all(dir).expect("remove fixture");
    }

    #[tokio::test]
    async fn listening_socket_without_a_child_is_not_proof_of_absence() {
        let dir = scratch_dir();
        let socket = dir.join("ch.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&socket).expect("bind");
        assert!(instance(socket, None).confirm_vmm_gone().await.is_err());
        fs::remove_dir_all(dir).expect("remove fixture");
    }

    #[tokio::test]
    async fn vmm_exit_is_detected_without_blocking() {
        let dir = scratch_dir();
        let mut no_child = instance(dir.join("ch.sock"), None);
        assert!(!no_child.vmm_exited().unwrap());

        let running = tokio::process::Command::new("sleep")
            .arg("600")
            .spawn()
            .expect("spawn");
        let mut vm = instance(dir.join("ch.sock"), Some(running));
        assert!(!vm.vmm_exited().unwrap());
        vm.confirm_vmm_gone().await.unwrap();

        let mut exited = tokio::process::Command::new("true").spawn().expect("spawn");
        exited.wait().await.expect("wait");
        let mut vm = instance(dir.join("ch.sock"), Some(exited));
        assert!(vm.vmm_exited().unwrap());
        fs::remove_dir_all(dir).expect("remove fixture");
    }

    #[tokio::test]
    async fn owned_child_is_reaped_or_killed_before_cleanup() {
        let dir = scratch_dir();
        let exited = tokio::process::Command::new("true").spawn().expect("spawn");
        let mut vm = instance(dir.join("ch.sock"), Some(exited));
        vm.confirm_vmm_gone().await.unwrap();
        assert!(vm.child_process.is_none());

        let hung = tokio::process::Command::new("sleep")
            .arg("600")
            .spawn()
            .expect("spawn");
        let mut vm = instance(dir.join("ch.sock"), Some(hung));
        vm.confirm_vmm_gone().await.unwrap();
        assert!(vm.child_process.is_none());
        fs::remove_dir_all(dir).expect("remove fixture");
    }
}
