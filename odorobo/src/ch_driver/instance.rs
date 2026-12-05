use cloud_hypervisor_client::{
    SocketBasedApiClient,
    apis::{DefaultApi, Error as ChClientError},
    models::{self, VmConfig, VmInfo, VmmPingResponse},
};
use hyper::{Request, Response, body::Bytes};
use stable_eyre::{
    Report, Result,
    eyre::{Context, eyre},
};
use std::{
    env,
    fs::{self, File},
    io::BufWriter,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use thiserror::Error;
use tokio::task::JoinHandle;
use tracing::{debug, info, trace, warn};

use crate::ch_driver::{
    provisioning::hooks::HookManager,
    transform::{ConfigTransform, TransformChain},
};

use super::{actor::FailedStartupCleanup, api::call_request};

pub const CONFIG_FILE_NAME: &str = "config.json";
const SOCKET_FILE_NAME: &str = "ch.sock";
const CONSOLE_SOCKET_FILE_NAME: &str = "console.sock";
const VSOCK_SOCKET_FILE_NAME: &str = "vsock.sock";
const API_SOCKET_ATTEMPTS: u32 = 31;
const API_SOCKET_RETRY_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);
pub const VMS_DIR_NAME: &str = "vms";
pub type ConsoleStream = std::fs::File;

const DEFAULT_RUNTIME_ROOT_DIR: &str = "/run/odorobo";
const RUNTIME_ROOT_ENV_VAR: &str = "ODOROBO_RUNTIME_DIR";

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
#[error("failed to confirm VMM process exit after startup failure: {0}")]
pub struct UnconfirmedProcessExit(std::io::Error);

#[derive(Debug, Error)]
#[error(
    "Cloud Hypervisor API socket {} is already served by another VMM (pid {}); refusing to start over it or touch its runtime state",
    socket.display(),
    pid.map_or_else(|| "unknown".to_owned(), |pid| pid.to_string())
)]
pub struct ApiSocketOwnedByAnotherVmm {
    socket: PathBuf,
    pid: Option<i64>,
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

    /// Takes the child process out of this instance, transferring ownership to the caller.
    /// Useful for watching the process lifecycle externally (e.g. in an actor watcher task).
    /// After calling this, `destroy()` will skip the child-kill step.
    pub const fn take_child_process(&mut self) -> Option<tokio::process::Child> {
        self.child_process.take()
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
    pub async fn receive_migration(
        &self,
        succeeded: Arc<AtomicBool>,
    ) -> Result<(String, JoinHandle<Result<()>>)> {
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
            conn.vm_receive_migration_put(receive_migration_data)
                .await
                .map_err(ChApiError::from)
                .wrap_err(eyre!("Failed to prepare VM for migration {}", vm_id))?;
            succeeded.store(true, Ordering::SeqCst);
            info!(vm_id, "Migration receiver completed successfully");
            Ok(())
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
        self.runtime_dir().join(CONSOLE_SOCKET_FILE_NAME)
    }

    pub fn vsock_socket_path_in(runtime_dir: &Path) -> PathBuf {
        runtime_dir.join(VSOCK_SOCKET_FILE_NAME)
    }

    pub async fn claim_runtime_dir(id: &str) -> Result<()> {
        claim_runtime_dir_at(&Self::runtime_dir_for(id)).await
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

    async fn cleanup_failed_start(&mut self) -> Result<()> {
        if let Some(mut child) = self.child_process.take() {
            _ = child.start_kill();
            child.wait().await.map_err(UnconfirmedProcessExit)?;
        }
        self.cleanup_after_stop().await
    }

    pub async fn info(&self) -> Result<VmInfo> {
        self.conn()
            .vm_info_get()
            .await
            .map_err(ChApiError::from)
            .wrap_err(eyre!("Failed to get VM info for {}", self.vm_id()))
    }

    pub async fn shutdown(&self) -> Result<()> {
        self.conn()
            .shutdown_vm()
            .await
            .map_err(ChApiError::from)
            .wrap_err(eyre!("Failed to shutdown VM {}", self.vm_id()))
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
        self.conn()
            .vmm_ping_get()
            .await
            .map_err(ChApiError::from)
            .wrap_err(eyre!("Failed to ping VM {}", self.vm_id()))
    }

    /// Spawn a Cloud Hypervisor process and optionally create/boot its VM.
    ///
    /// `vm_config` is already translated by the CH manifest boundary. The
    /// separate `boot` flag preserves the manifest's desired start behavior;
    /// callers can create a stopped VM without changing its provider config.
    /// The socket is polled for up to roughly 30 seconds before failing.
    #[tracing::instrument(skip_all)]
    pub async fn spawn<F: FnOnce(u32)>(
        id: &str,
        vm_config: Option<VmConfig>,
        boot: bool,
        transformer: Option<TransformChain>,
        on_vmm_spawned: F,
    ) -> Result<Self> {
        let runtime_dir = Self::runtime_dir_for(id);
        let ch_socket_path = runtime_dir.join(SOCKET_FILE_NAME);
        info!(?ch_socket_path, "Spawning VM");
        fs::create_dir_all(&runtime_dir)?;
        let ch_process = tokio::process::Command::new("cloud-hypervisor")
            .arg("--api-socket")
            .arg(&ch_socket_path)
            .kill_on_drop(true)
            .spawn()?;
        if let Some(pid) = ch_process.id() {
            on_vmm_spawned(pid);
        }
        let mut instance = Self::new(id, ch_socket_path, transformer, Some(ch_process));

        if let Err(error) = instance
            .wait_for_api_socket(API_SOCKET_ATTEMPTS, API_SOCKET_RETRY_INTERVAL)
            .await
        {
            return Err(startup_failure_error(
                error,
                instance.cleanup_failed_start().await,
            ));
        }
        if let Some(vm_config) = vm_config {
            info!(boot, ?vm_config, "Creating VM config");
            let create_result = tokio::time::timeout(
                std::time::Duration::from_secs(60),
                instance.create_config(vm_config, boot),
            )
            .await
            .unwrap_or_else(|_| Err(eyre!("VM creation timed out")));
            if let Err(error) = create_result {
                return Err(startup_failure_error(
                    error,
                    instance.cleanup_failed_start().await,
                ));
            }
        }
        Ok(instance)
    }

    async fn wait_for_api_socket(
        &mut self,
        attempts: u32,
        retry_interval: std::time::Duration,
    ) -> Result<()> {
        for attempt in 0..attempts {
            if let Some(child) = self.child_process.as_mut()
                && let Some(status) = child
                    .try_wait()
                    .wrap_err("failed to check Cloud Hypervisor process status")?
            {
                return Err(eyre!(
                    "Cloud Hypervisor exited during startup of VM {} with {status}",
                    self.vm_id()
                ));
            }
            info!(
                vm_id = self.vm_id(),
                attempt, "Checking if CH socket is available"
            );
            if ping_api_socket(&self.ch_socket_path).await.is_some() {
                info!(vm_id = self.vm_id(), "CH socket available");
                return Ok(());
            }
            if attempt.saturating_add(1) < attempts {
                tokio::time::sleep(retry_interval).await;
            }
        }
        Err(eyre!(
            "CH socket not available after {attempts} attempts for VM {}",
            self.vm_id()
        ))
    }

    pub async fn stop(&self) -> Result<()> {
        self.stop_with_timeouts(
            std::time::Duration::from_secs(10),
            std::time::Duration::from_secs(5),
        )
        .await
    }

    async fn stop_with_timeouts(
        &self,
        guest_timeout: std::time::Duration,
        vmm_timeout: std::time::Duration,
    ) -> Result<()> {
        info!(
            vm_id = self.vm_id(),
            "Destroying VM instance, shutting down VM and cleaning up runtime state"
        );
        let stop_result = tokio::time::timeout(guest_timeout, async {
            if let Ok(info) = self.info().await {
                trace!(vm_id = self.vm_id(), state = ?info.state, "Checking VM state before destroy");
                self.hook_manager.before_stop(self.vm_id(), &info).await?;
                if matches!(
                    info.state,
                    models::VmState::Running | models::VmState::Paused
                ) {
                    info!(vm_id = self.vm_id(), "Shutting down VM before destroy");
                    self.shutdown().await?;
                }
            } else {
                warn!(
                    vm_id = self.vm_id(),
                    "Failed to get VM info before destroy, proceeding with shutdown and cleanup anyway"
                );
            }
            Ok(())
        })
        .await
        .unwrap_or_else(|_| {
            warn!(vm_id = self.vm_id(), "graceful VM shutdown timed out; forcing process exit");
            Ok(())
        });

        if matches!(
            tokio::time::timeout(vmm_timeout, self.conn().shutdown_vmm()).await,
            Ok(Ok(()))
        ) {
            debug!(vm_id = self.vm_id(), "VMM shutdown successfully");
        } else {
            warn!(
                vm_id = self.vm_id(),
                "Failed to shutdown VMM, assuming it is already stopped or unresponsive"
            );
        }
        stop_result
    }

    pub async fn destroy(&mut self) -> Result<()> {
        let stop_result = self.stop().await;
        if let Some(mut child) = self.child_process.take() {
            trace!("VMM stopped... checking child process");
            _ = child.start_kill();
            child.wait().await.map_err(UnconfirmedProcessExit)?;
        }

        let cleanup_result = self.cleanup_after_stop().await;
        stop_result?;
        cleanup_result
    }

    pub async fn cleanup_after_stop(&mut self) -> Result<()> {
        let vm_config = self.vm_config.clone().unwrap_or_default();
        let hook_result = self.hook_manager.after_stop(self.vm_id(), &vm_config).await;
        let purge_result = self.purge_instance_data();
        match (hook_result, purge_result) {
            (Err(hook_error), Err(purge_error)) => Err(hook_error.wrap_err(format!(
                "also failed to purge instance data: {purge_error:#}"
            ))),
            (hook_result, purge_result) => hook_result.and(purge_result),
        }
    }

    /// Purge the runtime data for this VM instance.
    ///
    /// This removes the runtime directory and all its contents if it exists.
    pub fn purge_instance_data(&mut self) -> Result<()> {
        self.purge_instance_data_at(&self.runtime_dir())
    }

    fn purge_instance_data_at(&mut self, runtime_dir: &Path) -> Result<()> {
        let mut vm_config = self.vm_config.clone().unwrap_or_default();
        self.transformer.teardown(self.vm_id(), &mut vm_config)?;
        remove_runtime_directory(runtime_dir, self.vm_id())?;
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
        let transform_result = self
            .transformer
            .transform(self.vm_id(), &mut transformed_config);
        self.vm_config = Some(transformed_config.clone());
        transform_result.wrap_err(eyre!(
            "Failed to apply config transforms for VM {}",
            self.vm_id()
        ))?;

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
    pub async fn prep_config(&mut self, mut config: models::VmConfig) -> Result<()> {
        info!(vm_id = self.vm_id(), "Preparing VM config for migration");
        let transform_result = self.transformer.transform(self.vm_id(), &mut config);
        self.vm_config = Some(config.clone());
        transform_result.wrap_err(eyre!(
            "Failed to apply config transforms for VM {}",
            self.vm_id()
        ))?;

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
        match fs::remove_file(self.config_path()) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => {
                Err(error).wrap_err(eyre!("Failed to remove config file for {}", self.vm_id()))
            }
        }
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

fn startup_failure_error(startup_error: Report, cleanup_result: Result<()>) -> Report {
    match cleanup_result {
        Ok(()) => startup_error,
        Err(cleanup_error) => {
            if cleanup_error
                .downcast_ref::<UnconfirmedProcessExit>()
                .is_some()
            {
                cleanup_error.wrap_err(format!("VM startup failed: {startup_error:#}"))
            } else {
                let marker = FailedStartupCleanup(format!(
                    "startup failed: {startup_error:#}; cleanup failed: {cleanup_error:#}"
                ));
                cleanup_error.wrap_err(marker)
            }
        }
    }
}

async fn ping_api_socket(socket: &Path) -> Option<VmmPingResponse> {
    let client = cloud_hypervisor_client::socket_based_api_client(socket);
    tokio::time::timeout(std::time::Duration::from_millis(500), client.vmm_ping_get())
        .await
        .ok()?
        .ok()
}

async fn claim_runtime_dir_at(runtime_dir: &Path) -> Result<()> {
    let ch_socket_path = runtime_dir.join(SOCKET_FILE_NAME);
    if ch_socket_path.try_exists()?
        && let Some(ping) = ping_api_socket(&ch_socket_path).await
    {
        return Err(Report::new(ApiSocketOwnedByAnotherVmm {
            socket: ch_socket_path,
            pid: ping.pid,
        }));
    }
    for socket in [
        SOCKET_FILE_NAME,
        CONSOLE_SOCKET_FILE_NAME,
        VSOCK_SOCKET_FILE_NAME,
    ] {
        match fs::remove_file(runtime_dir.join(socket)) {
            Ok(()) => debug!(?runtime_dir, socket, "removed stale VM socket"),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).wrap_err(eyre!(
                    "failed to remove stale {socket} in {}",
                    runtime_dir.display()
                ));
            }
        }
    }
    Ok(())
}

fn remove_runtime_directory(runtime_dir: &Path, vmid: &str) -> Result<()> {
    match fs::remove_dir_all(runtime_dir) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).wrap_err(eyre!("Failed to remove runtime directory for {vmid}")),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        FailedStartupCleanup, UnconfirmedProcessExit, VMInstance, remove_runtime_directory,
        startup_failure_error,
    };
    use crate::ch_driver::cloud_init::create_seed_image;
    use crate::ch_driver::transform::{ConfigTransform, TransformChain};
    use crate::manifest::CloudInit;
    use cloud_hypervisor_client::models::VmConfig;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::UnixListener,
    };
    use ulid::Ulid;

    struct RecordTeardown(Arc<AtomicBool>);

    impl ConfigTransform for RecordTeardown {
        fn transform(&self, _vmid: &str, _config: &mut VmConfig) -> stable_eyre::Result<()> {
            Ok(())
        }

        fn teardown(&self, _vmid: &str, _config: &mut VmConfig) -> stable_eyre::Result<()> {
            self.0.store(true, Ordering::SeqCst);
            Ok(())
        }
    }

    struct FailTeardownOnce(Arc<AtomicBool>);

    impl ConfigTransform for FailTeardownOnce {
        fn transform(&self, _vmid: &str, _config: &mut VmConfig) -> stable_eyre::Result<()> {
            Ok(())
        }

        fn teardown(&self, _vmid: &str, config: &mut VmConfig) -> stable_eyre::Result<()> {
            if self.0.swap(false, Ordering::SeqCst) {
                config.disks = None;
                return Err(stable_eyre::eyre::eyre!(
                    "injected transform cleanup failure"
                ));
            }
            assert!(
                config.disks.is_some(),
                "retry must retain disk cleanup metadata"
            );
            Ok(())
        }
    }

    #[test]
    fn startup_and_runtime_cleanup_failure_preserves_error_marker_and_config() {
        let runtime_path =
            std::env::temp_dir().join(format!("odorobo-cleanup-failure-{}", Ulid::generate()));
        std::fs::write(&runtime_path, "cloud-init credentials").unwrap();
        let mut instance = VMInstance::new(
            &Ulid::generate().to_string(),
            runtime_path.join("ch.sock"),
            Some(TransformChain::new()),
            None,
        );
        instance.vm_config = Some(VmConfig::default());
        let cleanup_result = instance.purge_instance_data_at(&runtime_path);
        let error = startup_failure_error(
            stable_eyre::eyre::eyre!("VM creation timed out"),
            cleanup_result,
        );
        assert!(error.downcast_ref::<FailedStartupCleanup>().is_some());
        assert!(error.downcast_ref::<std::io::Error>().is_some());
        let details = format!("{error:#}");
        assert!(details.contains("VM creation timed out"));
        assert!(details.contains("Failed to remove runtime directory"));
        assert!(instance.vm_config.is_some());
        assert!(runtime_path.exists());

        std::fs::remove_file(&runtime_path).unwrap();
        instance.purge_instance_data_at(&runtime_path).unwrap();
        assert!(instance.vm_config.is_none());
    }

    #[test]
    fn transform_cleanup_failure_retains_runtime_files_and_config_for_retry() {
        let runtime_dir =
            std::env::temp_dir().join(format!("odorobo-teardown-retry-{}", Ulid::generate()));
        std::fs::create_dir_all(&runtime_dir).unwrap();
        let config_path = runtime_dir.join(super::CONFIG_FILE_NAME);
        std::fs::write(&config_path, "retained cleanup metadata").unwrap();
        let transformer =
            TransformChain::new().add(FailTeardownOnce(Arc::new(AtomicBool::new(true))));
        let mut instance = VMInstance::new(
            &Ulid::generate().to_string(),
            runtime_dir.join("ch.sock"),
            Some(transformer),
            None,
        );
        instance.vm_config = Some(VmConfig {
            disks: Some(vec![cloud_hypervisor_client::models::DiskConfig {
                id: Some("file:///retained-disk".to_owned()),
                ..Default::default()
            }]),
            ..Default::default()
        });
        let error = startup_failure_error(
            stable_eyre::eyre::eyre!("failed to create VM"),
            instance.purge_instance_data_at(&runtime_dir),
        );
        assert!(error.downcast_ref::<FailedStartupCleanup>().is_some());
        assert!(format!("{error:#}").contains("injected transform cleanup failure"));
        assert!(instance.vm_config.as_ref().unwrap().disks.is_some());
        assert!(config_path.exists());

        instance.purge_instance_data_at(&runtime_dir).unwrap();
        assert!(instance.vm_config.is_none());
        assert!(!runtime_dir.exists());
    }

    #[test]
    fn startup_cleanup_keeps_unconfirmed_process_exit_downcastable() {
        let error = startup_failure_error(
            stable_eyre::eyre::eyre!("CH socket not available"),
            Err(stable_eyre::Report::new(UnconfirmedProcessExit(
                std::io::Error::other("injected wait failure"),
            ))),
        );
        assert!(error.downcast_ref::<UnconfirmedProcessExit>().is_some());
        assert!(error.downcast_ref::<FailedStartupCleanup>().is_none());
        let details = format!("{error:#}");
        assert!(details.contains("CH socket not available"));
        assert!(details.contains("injected wait failure"));
    }

    #[test]
    fn successful_startup_cleanup_returns_original_startup_error() {
        let error = startup_failure_error(
            stable_eyre::Report::new(std::io::Error::other("injected startup failure")),
            Ok(()),
        );
        assert!(error.downcast_ref::<std::io::Error>().is_some());
        assert!(error.downcast_ref::<FailedStartupCleanup>().is_none());
    }

    #[tokio::test]
    async fn migration_receive_publishes_success_only_after_successful_api_response() {
        for success in [true, false] {
            let directory =
                std::env::temp_dir().join(format!("odorobo-migration-result-{}", Ulid::generate()));
            std::fs::create_dir_all(&directory).unwrap();
            let socket = directory.join("ch.sock");
            let listener = UnixListener::bind(&socket).unwrap();
            let succeeded = Arc::new(AtomicBool::new(false));
            let server = tokio::spawn(async move {
                let (mut connection, _) = listener.accept().await.unwrap();
                let mut request = [0; 4096];
                let read = connection.read(&mut request).await.unwrap();
                assert!(read > 0);
                let response = if success {
                    "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                } else {
                    "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                };
                connection.write_all(response.as_bytes()).await.unwrap();
            });
            let instance = VMInstance::new(
                &Ulid::generate().to_string(),
                socket,
                Some(TransformChain::new()),
                None,
            );
            let (_, task) = instance
                .receive_migration(Arc::clone(&succeeded))
                .await
                .unwrap();
            let result = tokio::time::timeout(std::time::Duration::from_secs(2), task)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(result.is_ok(), success);
            assert_eq!(succeeded.load(Ordering::SeqCst), success);
            server.await.unwrap();
            std::fs::remove_dir_all(directory).unwrap();
        }
    }

    #[tokio::test]
    async fn failed_start_reaps_child_and_tears_down_provisioned_resources() {
        let directory =
            std::env::temp_dir().join(format!("odorobo-failed-start-{}", Ulid::generate()));
        let child = tokio::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        let teardown = Arc::new(AtomicBool::new(false));
        let transformer = TransformChain::new().add(RecordTeardown(Arc::clone(&teardown)));
        let mut instance = VMInstance::new(
            &Ulid::generate().to_string(),
            directory.join("ch.sock"),
            Some(transformer),
            Some(child),
        );
        instance.vm_config = Some(VmConfig::default());
        instance.cleanup_failed_start().await.unwrap();
        assert!(instance.child_process.is_none());
        assert!(teardown.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn unresponsive_api_cannot_block_force_kill_fallback() {
        let directory =
            std::env::temp_dir().join(format!("odorobo-stop-timeout-{}", Ulid::generate()));
        std::fs::create_dir_all(&directory).unwrap();
        let socket = directory.join("ch.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let server = tokio::spawn(async move {
            let first = listener.accept().await.unwrap().0;
            let second = listener.accept().await.unwrap().0;
            std::future::pending::<()>().await;
            drop((first, second));
        });
        let instance = VMInstance::new(
            &Ulid::generate().to_string(),
            socket,
            Some(TransformChain::new()),
            None,
        );
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            instance.stop_with_timeouts(
                std::time::Duration::from_millis(20),
                std::time::Duration::from_millis(20),
            ),
        )
        .await
        .unwrap()
        .unwrap();
        server.abort();
        std::fs::remove_dir_all(directory).unwrap();
    }

    async fn answer_one_ping(listener: UnixListener) {
        let (mut connection, _) = listener.accept().await.unwrap();
        let mut request = [0; 4096];
        let read = connection.read(&mut request).await.unwrap();
        assert!(read > 0);
        let body = r#"{"version":"orphan","pid":4242}"#;
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        connection.write_all(response.as_bytes()).await.unwrap();
    }

    #[tokio::test]
    async fn claim_refuses_a_live_api_socket_without_touching_runtime_state() {
        let runtime_dir =
            std::env::temp_dir().join(format!("odorobo-claim-live-{}", Ulid::generate()));
        std::fs::create_dir_all(&runtime_dir).unwrap();
        let listener = UnixListener::bind(runtime_dir.join(super::SOCKET_FILE_NAME)).unwrap();
        let vsock_socket = VMInstance::vsock_socket_path_in(&runtime_dir);
        std::fs::write(&vsock_socket, "orphan vsock").unwrap();
        let server = tokio::spawn(answer_one_ping(listener));

        let error = super::claim_runtime_dir_at(&runtime_dir).await.unwrap_err();
        let owned = error
            .downcast_ref::<super::ApiSocketOwnedByAnotherVmm>()
            .unwrap();
        assert_eq!(owned.pid, Some(4242));
        assert!(runtime_dir.join(super::SOCKET_FILE_NAME).exists());
        assert!(vsock_socket.exists());
        server.await.unwrap();
        std::fs::remove_dir_all(runtime_dir).unwrap();
    }

    #[tokio::test]
    async fn claim_removes_stale_sockets_nobody_answers_on() {
        let runtime_dir =
            std::env::temp_dir().join(format!("odorobo-claim-stale-{}", Ulid::generate()));
        std::fs::create_dir_all(&runtime_dir).unwrap();
        drop(UnixListener::bind(runtime_dir.join(super::SOCKET_FILE_NAME)).unwrap());
        drop(UnixListener::bind(runtime_dir.join(super::CONSOLE_SOCKET_FILE_NAME)).unwrap());
        drop(UnixListener::bind(VMInstance::vsock_socket_path_in(&runtime_dir)).unwrap());
        let seed = runtime_dir.join("cloud-init.img");
        std::fs::write(&seed, "seed").unwrap();

        super::claim_runtime_dir_at(&runtime_dir).await.unwrap();
        assert!(!runtime_dir.join(super::SOCKET_FILE_NAME).exists());
        assert!(!runtime_dir.join(super::CONSOLE_SOCKET_FILE_NAME).exists());
        assert!(!VMInstance::vsock_socket_path_in(&runtime_dir).exists());
        assert!(seed.exists());
        std::fs::remove_dir_all(runtime_dir).unwrap();
    }

    #[tokio::test]
    async fn api_socket_wait_fails_fast_when_the_vmm_exits() {
        let directory = std::env::temp_dir().join(format!("odorobo-vmm-exit-{}", Ulid::generate()));
        let child = tokio::process::Command::new("sh")
            .args(["-c", "exit 3"])
            .spawn()
            .unwrap();
        let mut instance = VMInstance::new(
            &Ulid::generate().to_string(),
            directory.join("ch.sock"),
            Some(TransformChain::new()),
            Some(child),
        );
        let error = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            instance.wait_for_api_socket(1000, std::time::Duration::from_millis(10)),
        )
        .await
        .unwrap()
        .unwrap_err();
        assert!(format!("{error:#}").contains("exited during startup"));
        assert!(format!("{error:#}").contains('3'));
    }

    #[test]
    fn runtime_cleanup_removes_cloud_init_seed_artifacts() {
        let runtime_dir =
            std::env::temp_dir().join(format!("odorobo-runtime-cleanup-{}", Ulid::generate()));
        let cloud_init = CloudInit {
            user_data: Some("#cloud-config\n".to_owned()),
            meta_data: Some("instance-id: cleanup-test\n".to_owned()),
            vendor_data: None,
        };
        let seed_path = create_seed_image(&runtime_dir, &cloud_init).expect("seed image created");
        assert!(seed_path.exists());

        remove_runtime_directory(&runtime_dir, "cleanup-test").expect("runtime data removed");
        assert!(!runtime_dir.exists());
    }
}
