use std::{
    collections::VecDeque,
    process::ExitStatus,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use crate::messages::vm::{
    DeleteVM, GetConsoleHistory, GetConsoleHistoryReply, GetVMHeartbeat, GetVMHeartbeatReply,
    GetVMInfo, GetVMInfoReply, MigrateVMReceive, MigrateVMReceiveReply, SendConsoleInput,
    SendConsoleInputReply, ShutdownVM,
};
use crate::{
    ch_driver::{VMInstance, manifest::to_vm_config},
    manifest::VmManifest,
    vsock_cid::{VsockCidAllocator, VsockCidReservation, VsockLeaseToken},
};
use kameo::prelude::*;
use serde::{Deserialize, Serialize};
use stable_eyre::{Report, Result};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{UnixStream, unix::OwnedWriteHalf},
    sync::{Mutex, broadcast},
    task::JoinHandle,
};
use tracing::{debug, error, info, trace, warn};

/// Cloud Hypervisor-specific state for an in-progress receive migration.
pub struct MigrationState {
    pub listening_address: String,
    /// The task handle for the migration process.
    pub migration_task: Option<JoinHandle<Result<()>>>,
    receive_succeeded: Arc<AtomicBool>,
    receive_finished: Arc<AtomicBool>,
    completion_task: Option<JoinHandle<()>>,
    receive_abort: Option<tokio::task::AbortHandle>,
    console_attach_task: Option<JoinHandle<()>>,
    uncommitted_cid_reservation: Option<VsockCidReservation>,
    previous_manifest: Option<VmManifest>,
}

#[derive(Debug, PartialEq, Eq)]
enum ReceiveOutcome {
    InFlight,
    Succeeded,
    Failed,
}

impl MigrationState {
    // MigrationFinished is a remote message, so any swarm peer can send one.
    // only what the receive task itself recorded counts
    fn receive_outcome(&self) -> ReceiveOutcome {
        if self.receive_succeeded.load(Ordering::SeqCst) {
            ReceiveOutcome::Succeeded
        } else if self.receive_finished.load(Ordering::SeqCst) {
            ReceiveOutcome::Failed
        } else {
            ReceiveOutcome::InFlight
        }
    }

    fn uncommitted_reservation(&mut self) -> Option<VsockCidReservation> {
        if self.receive_succeeded.load(Ordering::SeqCst) {
            self.uncommitted_cid_reservation = None;
            None
        } else {
            self.uncommitted_cid_reservation.take()
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error("VM startup cleanup failed: {0}")]
pub struct FailedStartupCleanup(pub String);

#[derive(Debug, Default)]
pub struct VMCleanupRecord {
    vmm_pid: std::sync::Mutex<Option<u32>>,
    lease_token: std::sync::Mutex<Option<VsockLeaseToken>>,
}

impl VMCleanupRecord {
    pub fn vmm_may_be_running(&self, vsock_cids: &VsockCidAllocator) -> bool {
        self.vmm_pid()
            .is_some_and(|pid| vsock_cids.process_may_be_running(pid))
    }

    fn vmm_pid(&self) -> Option<u32> {
        *self.vmm_pid.lock().expect("cleanup record lock poisoned")
    }

    pub(crate) fn record_vmm(&self, pid: u32) {
        *self.vmm_pid.lock().expect("cleanup record lock poisoned") = Some(pid);
    }

    pub fn lease_token(&self) -> Option<VsockLeaseToken> {
        *self
            .lease_token
            .lock()
            .expect("cleanup record lock poisoned")
    }

    fn own_lease(&self, token: VsockLeaseToken) {
        *self
            .lease_token
            .lock()
            .expect("cleanup record lock poisoned") = Some(token);
    }
}

const CONSOLE_SPOOL_SIZE: usize = 1024 * 1024;

/// Bounded serial-console history shared with the task draining the CH socket.
#[derive(Clone)]
pub struct Console {
    inner: Arc<Mutex<ConsoleBuffer>>,
    output: broadcast::Sender<Vec<u8>>,
    writer: Arc<Mutex<Option<OwnedWriteHalf>>>,
}

impl Default for Console {
    fn default() -> Self {
        let (output, _) = broadcast::channel(256);
        Self {
            inner: Arc::new(Mutex::new(ConsoleBuffer::default())),
            output,
            writer: Arc::new(Mutex::new(None)),
        }
    }
}

#[derive(Default)]
struct ConsoleBuffer {
    ring: VecDeque<Vec<u8>>,
    len: usize,
}

impl Console {
    /// Attach to a Cloud Hypervisor serial socket and start spooling its output.
    pub async fn attach_socket(&self, socket_path: std::path::PathBuf) -> Result<()> {
        // Cloud Hypervisor drops its current serial client whenever a new one connects,
        // so we only connect while holding the lock and nobody's attached yet
        let mut writer_guard = self.writer.lock().await;
        if writer_guard.is_some() {
            return Ok(());
        }
        let stream = UnixStream::connect(&socket_path).await.map_err(|err| {
            Report::msg(format!(
                "failed to attach console spool to {}: {err}",
                socket_path.display()
            ))
        })?;
        let (mut reader, writer) = stream.into_split();
        *writer_guard = Some(writer);
        drop(writer_guard);

        let spool = self.clone();
        tokio::spawn(async move {
            let mut buffer = [0_u8; 16 * 1024];
            loop {
                match reader.read(&mut buffer).await {
                    Ok(0) => {
                        debug!("serial console closed");
                        break;
                    }
                    Ok(read) => spool.push(buffer[..read].to_vec()).await,
                    Err(err) => {
                        warn!(?err, "serial console spool stopped reading");
                        break;
                    }
                }
            }
            *spool.writer.lock().await = None;
        });
        Ok(())
    }

    async fn push(&self, chunk: Vec<u8>) {
        trace!(
            bytes = chunk.len(),
            output = %String::from_utf8_lossy(&chunk),
            "serial console output received"
        );
        let _subscribers = self.output.send(chunk.clone());
        let chunk = if chunk.len() > CONSOLE_SPOOL_SIZE {
            chunk[chunk.len().saturating_sub(CONSOLE_SPOOL_SIZE)..].to_vec()
        } else {
            chunk
        };
        {
            let mut buffer = self.inner.lock().await;
            buffer.len = buffer.len.saturating_add(chunk.len());
            buffer.ring.push_back(chunk);
            while buffer.len > CONSOLE_SPOOL_SIZE {
                let excess = buffer.len.saturating_sub(CONSOLE_SPOOL_SIZE);
                if let Some(oldest) = buffer.ring.pop_front() {
                    if oldest.len() > excess {
                        buffer.len = buffer.len.saturating_sub(excess);
                        buffer.ring.push_front(oldest[excess..].to_vec());
                    } else {
                        buffer.len = buffer.len.saturating_sub(oldest.len());
                    }
                } else {
                    buffer.len = 0;
                    break;
                }
            }
            drop(buffer);
        }
    }

    /// Subscribe to live serial output. Chunks are broadcast without replay.
    pub fn subscribe(&self) -> broadcast::Receiver<Vec<u8>> {
        self.output.subscribe()
    }

    /// Write input bytes to the guest serial console.
    pub async fn write_input(&self, input: &[u8]) -> Result<()> {
        {
            let mut writer_guard = self.writer.lock().await;
            let writer = writer_guard
                .as_mut()
                .ok_or_else(|| Report::msg("console is not attached"))?;
            let result = writer
                .write_all(input)
                .await
                .map_err(|err| Report::msg(format!("failed to write to serial console: {err}")));
            drop(writer_guard);
            result
        }
    }

    /// Return the currently retained serial output, oldest bytes first.
    pub async fn history(&self) -> Vec<u8> {
        let mut history = Vec::new();
        {
            let buffer = self.inner.lock().await;
            history.reserve(buffer.len);
            for chunk in &buffer.ring {
                history.extend_from_slice(chunk);
            }
            drop(buffer);
        };
        history
    }
}

#[cfg(test)]
mod tests {
    use super::{CONSOLE_SPOOL_SIZE, Console};

    #[tokio::test]
    async fn console_history_is_bounded_to_one_megabyte() {
        let console = Console::default();
        console.push(vec![b'a'; CONSOLE_SPOOL_SIZE]).await;
        console.push(b"tail".to_vec()).await;

        let history = console.history().await;
        assert_eq!(history.len(), CONSOLE_SPOOL_SIZE);
        assert_eq!(&history[..4], b"aaaa");
        assert_eq!(&history[CONSOLE_SPOOL_SIZE - 4..], b"tail");
    }

    #[tokio::test]
    async fn console_attaches_once_and_reattaches_after_the_spool_closes() {
        use std::time::Duration;
        use tokio::{io::AsyncWriteExt, net::UnixListener};

        let directory =
            std::env::temp_dir().join(format!("odorobo-console-attach-{}", ulid::Ulid::generate()));
        std::fs::create_dir_all(&directory).unwrap();
        let socket = directory.join("console.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let console = Console::default();

        console.attach_socket(socket.clone()).await.unwrap();
        let (mut first, _) = listener.accept().await.unwrap();
        console.attach_socket(socket.clone()).await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(100), listener.accept())
                .await
                .is_err(),
            "a second attach must not open another serial connection"
        );

        first.write_all(b"before migration").await.unwrap();
        drop(first);
        tokio::time::timeout(Duration::from_secs(2), async {
            while console.writer.lock().await.is_some() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();

        console.attach_socket(socket.clone()).await.unwrap();
        let (_second, _) = tokio::time::timeout(Duration::from_secs(1), listener.accept())
            .await
            .unwrap()
            .unwrap();
        console.write_input(b"after reattach").await.unwrap();
        assert_eq!(console.history().await, b"before migration");
        std::fs::remove_dir_all(directory).unwrap();
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MigrationFinished {
    pub succeeded: bool,
}

#[derive(RemoteActor)]
pub struct VMActor {
    pub vmid: ulid::Ulid,
    /// path to the Cloud Hypervisor socket, in /run/odorobo/vms/<VMID>/ch.sock
    pub vm_instance: VMInstance,
    pub migration_state: Option<MigrationState>,
    pub console: Console,
    /// Desired provider-neutral intent retained for VM info and migration.
    /// The translated Cloud Hypervisor config lives only in `VMInstance`.
    pub manifest: Option<VmManifest>,
    delete_requested: bool,
    cleanup: Arc<VMCleanupRecord>,
    vsock_cids: VsockCidAllocator,
    process_watcher: Option<(
        tokio::sync::oneshot::Sender<()>,
        JoinHandle<std::io::Result<ExitStatus>>,
    )>,
}

fn allocate_vsock_cid(
    vsock_cids: &VsockCidAllocator,
    vmid: ulid::Ulid,
    manifest: &mut VmManifest,
    use_observed_cid: bool,
    cleanup: &VMCleanupRecord,
) -> Result<Option<VsockCidReservation>> {
    manifest.validate()?;
    let observed_cid = use_observed_cid
        .then(|| {
            manifest
                .observed
                .as_ref()
                .and_then(|observed| observed.vsock_guest_cid)
        })
        .flatten();
    if let Some(vsock) = manifest.desired.vsock.as_ref() {
        let requested_cid = migration_vsock_cid(vsock.guest_cid, observed_cid, use_observed_cid)?;
        let reservation = vsock_cids.reserve(vmid, requested_cid)?;
        cleanup.own_lease(reservation.token);
        let observed = manifest.observed.get_or_insert_with(Default::default);
        observed.vsock_guest_cid = Some(reservation.cid);
        observed.vsock_socket = Some(
            VMInstance::vsock_socket_path_in(&VMInstance::runtime_dir_for(&vmid.to_string()))
                .to_string_lossy()
                .into_owned(),
        );
        return Ok(Some(reservation));
    }
    vsock_cids.release(vmid, None)?;
    // a CID observed somewhere else isn't in use here, so don't report it
    if let Some(observed) = manifest.observed.as_mut() {
        observed.vsock_guest_cid = None;
        observed.vsock_socket = None;
    }
    Ok(None)
}

fn record_vmm_process(
    vsock_cids: &VsockCidAllocator,
    vmid: ulid::Ulid,
    reservation: Option<&VsockCidReservation>,
    vmm_pid: Option<u32>,
) -> Result<()> {
    match (reservation, vmm_pid) {
        (Some(reservation), Some(pid)) => {
            vsock_cids.record_vmm_process_owned(vmid, reservation.token, pid)
        }
        _ => Ok(()),
    }
}

fn validate_migration_manifest(manifest: &VmManifest) -> Result<()> {
    if manifest.desired.cloud_init.is_some() {
        return Err(Report::msg(
            "live migration of cloud-init VMs is unsupported: destination seed paths cannot be overridden",
        ));
    }
    Ok(())
}

fn migration_vsock_cid(
    desired: Option<u32>,
    observed: Option<u32>,
    migrating: bool,
) -> Result<Option<u32>> {
    if !migrating {
        return Ok(desired);
    }
    if let (Some(desired), Some(observed)) = (desired, observed)
        && desired != observed
    {
        return Err(Report::msg(
            "migration desired and observed vsock CIDs disagree",
        ));
    }
    desired.or(observed).map(Some).ok_or_else(|| {
        Report::msg("vsock migration requires the source guest CID; automatic allocation is unsafe")
    })
}

fn manifest_with_resolved_vsock_cid(manifest: &VmManifest) -> VmManifest {
    let mut resolved = manifest.clone();
    if let Some(vsock) = resolved.desired.vsock.as_mut()
        && vsock.guest_cid.is_none()
    {
        vsock.guest_cid = resolved
            .observed
            .as_ref()
            .and_then(|observed| observed.vsock_guest_cid);
    }
    resolved
}

async fn to_vm_config_off_runtime(
    manifest: VmManifest,
    runtime_dir: std::path::PathBuf,
) -> Result<cloud_hypervisor_client::models::VmConfig> {
    tokio::task::spawn_blocking(move || to_vm_config(&manifest, &runtime_dir))
        .await
        .map_err(|error| Report::msg(format!("VM config translation task failed: {error}")))?
}

async fn remove_runtime_dir_if_present(runtime_dir: &std::path::Path) -> std::io::Result<()> {
    match tokio::fs::remove_dir_all(runtime_dir).await {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

fn rollback_vsock_cid(
    vsock_cids: &VsockCidAllocator,
    vmid: ulid::Ulid,
    reservation: Option<VsockCidReservation>,
) -> Result<()> {
    if let Some(reservation) = reservation {
        vsock_cids
            .release(vmid, Some(reservation.token))
            .map_err(|error| {
                Report::new(FailedStartupCleanup(format!(
                    "failed to roll back vsock CID reservation: {error}"
                )))
            })?;
    }
    Ok(())
}

impl Actor for VMActor {
    // The actor accepts intent; CH conversion happens inside on_start.
    type Args = (
        ulid::Ulid,
        Option<VmManifest>,
        Arc<VMCleanupRecord>,
        VsockCidAllocator,
    );
    type Error = Report;

    #[tracing::instrument(skip_all)]
    #[allow(clippy::too_many_lines)]
    async fn on_start(
        (vmid, mut vm_config, cleanup, vsock_cids): Self::Args,
        actor_ref: ActorRef<Self>,
    ) -> Result<Self> {
        VMInstance::claim_runtime_dir(&vmid.to_string()).await?;
        let cid_reservation = vm_config
            .as_mut()
            .map(|manifest| allocate_vsock_cid(&vsock_cids, vmid, manifest, false, &cleanup))
            .transpose()?
            .flatten();
        // Boot is manifest intent, not a Cloud Hypervisor default. Preserve it
        // separately because VMInstance also supports create-without-boot paths.
        let boot = vm_config
            .as_ref()
            .is_some_and(|manifest| manifest.desired.boot.start);
        let runtime_dir = VMInstance::runtime_dir_for(&vmid.to_string());
        let translated = match vm_config.as_ref().map(manifest_with_resolved_vsock_cid) {
            Some(manifest) => to_vm_config_off_runtime(manifest, runtime_dir.clone())
                .await
                .map(Some),
            None => Ok(None),
        };
        let vm_config_for_ch = match translated {
            Ok(config) => config,
            Err(error) => {
                rollback_vsock_cid(&vsock_cids, vmid, cid_reservation)
                    .map_err(|cleanup_error| cleanup_error.wrap_err(error.to_string()))?;
                return Err(error);
            }
        };
        let mut vmm_recorded = Ok(());
        let mut vminstance = match VMInstance::spawn(
            &vmid.to_string(),
            vm_config_for_ch,
            boot,
            None,
            |pid| {
                cleanup.record_vmm(pid);
                vmm_recorded =
                    record_vmm_process(&vsock_cids, vmid, cid_reservation.as_ref(), Some(pid));
            },
        )
        .await
        {
            Ok(instance) => instance,
            Err(error) => {
                if error
                    .downcast_ref::<super::instance::UnconfirmedProcessExit>()
                    .is_some()
                {
                    warn!(%vmid, ?error, "retaining runtime files and vsock lease because VMM exit was not confirmed");
                    return Err(error.wrap_err(FailedStartupCleanup(
                        "VMM exit was not confirmed".to_owned(),
                    )));
                }
                if error.downcast_ref::<FailedStartupCleanup>().is_some() {
                    return Err(error);
                }
                if let Err(cleanup_error) = remove_runtime_dir_if_present(&runtime_dir).await {
                    return Err(Report::new(FailedStartupCleanup(format!(
                        "{error}; failed to clean VM runtime directory: {cleanup_error}"
                    ))));
                }
                rollback_vsock_cid(&vsock_cids, vmid, cid_reservation)
                    .map_err(|cleanup_error| cleanup_error.wrap_err(error.to_string()))?;
                return Err(error);
            }
        };

        let console = Console::default();
        // a migration receiver has no config yet, so its serial socket doesn't exist
        // until the migrated VM is restored
        let setup_result = match vmm_recorded {
            Ok(()) if vm_config.is_some() => {
                console
                    .attach_socket(vminstance.console_socket_path())
                    .await
            }
            recorded => recorded,
        };
        if let Err(error) = setup_result {
            if let Err(cleanup_error) = vminstance.destroy().await {
                warn!(%vmid, ?cleanup_error, "failed to clean VM after startup failure; retaining vsock CID reservation");
                return Err(Report::new(FailedStartupCleanup(format!(
                    "{error}; {cleanup_error}"
                ))));
            }
            rollback_vsock_cid(&vsock_cids, vmid, cid_reservation)
                .map_err(|cleanup_error| cleanup_error.wrap_err(error.to_string()))?;
            return Err(error);
        }

        // Take the child process out so we can watch for unexpected death.
        // destroy() handles a missing child_process gracefully.
        let process_watcher = if let Some(mut child_process) = vminstance.take_child_process() {
            let (kill_sender, kill_receiver) = tokio::sync::oneshot::channel();
            let actor_ref = actor_ref.clone();
            let watcher = tokio::spawn(async move {
                debug!(%vmid, "watching child process to handle actor cleanup");
                let (result, teardown_requested) = tokio::select! {
                    result = child_process.wait() => (result, false),
                    _ = kill_receiver => {
                        drop(child_process.start_kill());
                        (child_process.wait().await, true)
                    }
                };
                if !teardown_requested {
                    match &result {
                        Ok(status) if status.success() => {
                            warn!(%vmid, "child process exited outside of actor teardown");
                            let actor_ref = actor_ref.clone();
                            tokio::spawn(async move {
                                if let Err(error) = actor_ref.stop_gracefully().await {
                                    error!(%vmid, ?error, "failed to stop actor after VMM exit");
                                }
                            });
                        }
                        Ok(status) => {
                            error!(%vmid, ?status, "child process exited unexpectedly, killing actor");
                            actor_ref.kill();
                        }
                        Err(err) => {
                            error!(%vmid, ?err, "failed to wait on child process, killing actor");
                            actor_ref.kill();
                        }
                    }
                }
                result
            });
            Some((kill_sender, watcher))
        } else {
            warn!(%vmid, "VMInstance has no child process to watch");
            None
        };

        Ok(Self {
            vmid,
            vm_instance: vminstance,
            migration_state: None,
            console,
            manifest: vm_config,
            delete_requested: false,
            cleanup,
            vsock_cids,
            process_watcher,
        })
    }

    async fn on_stop(
        &mut self,
        _actor_ref: WeakActorRef<Self>,
        reason: ActorStopReason,
    ) -> std::result::Result<(), Self::Error> {
        match reason {
            ActorStopReason::Normal => {
                info!(vmid = %self.vmid, "stopping VM instance");
            }
            ActorStopReason::Killed => {
                error!(vmid = %self.vmid, "VM killed");
            }
            ActorStopReason::Panicked(err) => {
                error!(vmid = %self.vmid, ?err, "VM panicked");
            }
            _ => {
                warn!(vmid = %self.vmid, "unknown stop reason");
            }
        }

        if let Some(state) = self.migration_state.as_mut()
            && let Some(task) = state.console_attach_task.take()
        {
            task.abort();
        }
        let mut errors = Vec::new();
        let stop_result = self.vm_instance.stop().await;
        let process_exited = if let Some((kill_sender, watcher)) = self.process_watcher.take() {
            let _send_result: std::result::Result<(), ()> = kill_sender.send(());
            match watcher.await {
                Ok(Ok(_)) => true,
                Ok(Err(error)) => {
                    errors.push(Report::msg(format!(
                        "failed to confirm VM process exit: {error}"
                    )));
                    false
                }
                Err(error) => {
                    errors.push(Report::msg(format!("VM process watcher failed: {error}")));
                    false
                }
            }
        } else {
            errors.push(Report::msg(
                "VM has no process watcher, so its VMM exit can't be confirmed; skipping cleanup",
            ));
            false
        };

        if let Some(state) = self.migration_state.as_mut()
            && let Some(mut task) = state.completion_task.take()
            && tokio::time::timeout(std::time::Duration::from_secs(5), &mut task)
                .await
                .is_err()
        {
            if let Some(abort) = self
                .migration_state
                .as_mut()
                .and_then(|state| state.receive_abort.take())
            {
                abort.abort();
            }
            task.abort();
            drop(task.await);
        }

        if process_exited {
            if let Err(error) = self.vm_instance.cleanup_after_stop().await {
                errors.push(error);
            }

            if let Some(mut state) = self.migration_state.take()
                && let Err(error) =
                    rollback_vsock_cid(&self.vsock_cids, self.vmid, state.uncommitted_reservation())
            {
                errors.push(error);
            }
            if self.delete_requested
                && let Err(error) = self
                    .vsock_cids
                    .release(self.vmid, self.cleanup.lease_token())
            {
                errors.push(error);
            }
        }

        if let Err(stop_error) = stop_result {
            if process_exited && errors.is_empty() {
                warn!(vmid = %self.vmid, ?stop_error, "graceful VM stop reported an error, but the VMM exited and cleanup succeeded");
            } else {
                errors.insert(0, stop_error);
            }
        }

        match errors.len() {
            0 => Ok(()),
            1 => Err(errors.remove(0)),
            _ => Err(Report::msg(format!(
                "VM teardown failed: {}",
                errors
                    .iter()
                    .map(|error| format!("{error:#}"))
                    .collect::<Vec<_>>()
                    .join("; ")
            ))),
        }
    }
}

#[remote_message]
impl Message<GetConsoleHistory> for VMActor {
    type Reply = GetConsoleHistoryReply;

    async fn handle(
        &mut self,
        _msg: GetConsoleHistory,
        _ctx: &mut Context<Self, Self::Reply>,
    ) -> Self::Reply {
        GetConsoleHistoryReply {
            history: self.console.history().await,
        }
    }
}

#[remote_message]
impl Message<SendConsoleInput> for VMActor {
    type Reply = SendConsoleInputReply;

    async fn handle(
        &mut self,
        msg: SendConsoleInput,
        _ctx: &mut Context<Self, Self::Reply>,
    ) -> Self::Reply {
        let written = msg.input.len();
        match self.console.write_input(&msg.input).await {
            Ok(()) => SendConsoleInputReply {
                written,
                error: None,
            },
            Err(err) => {
                error!(vmid = %self.vmid, ?err, "failed to write to serial console");
                SendConsoleInputReply {
                    written: 0,
                    error: Some(err.to_string()),
                }
            }
        }
    }
}

#[remote_message]
impl Message<GetVMInfo> for VMActor {
    type Reply = GetVMInfoReply;
    async fn handle(
        &mut self,
        _msg: GetVMInfo,
        _ctx: &mut Context<Self, Self::Reply>,
    ) -> Self::Reply {
        GetVMInfoReply {
            vmid: self.vmid,
            config: self.manifest.clone(),
        }
    }
}

#[remote_message]
#[allow(clippy::unused_async_trait_impl)]
impl Message<GetVMHeartbeat> for VMActor {
    type Reply = GetVMHeartbeatReply;

    async fn handle(
        &mut self,
        _msg: GetVMHeartbeat,
        _ctx: &mut Context<Self, Self::Reply>,
    ) -> Self::Reply {
        GetVMHeartbeatReply { vmid: self.vmid }
    }
}

#[remote_message]
impl Message<MigrateVMReceive> for VMActor {
    type Reply = MigrateVMReceiveReply;

    #[allow(
        clippy::too_many_lines,
        reason = "keeps migration reservation and receiver setup ordered"
    )]
    async fn handle(
        &mut self,
        msg: MigrateVMReceive,
        ctx: &mut Context<Self, Self::Reply>,
    ) -> Self::Reply {
        // if there's a task already ongoing
        if let Some(migration_state) = &self.migration_state {
            return MigrateVMReceiveReply {
                listening_address: migration_state.listening_address.clone(),
                error: None,
            };
        }

        if self.manifest.is_some() || self.vm_instance.vm_config.is_some() {
            return MigrateVMReceiveReply {
                listening_address: String::new(),
                error: Some(
                    "VM actor is already running or has already received a VM; refusing to receive a migration"
                        .to_owned(),
                ),
            };
        }

        if let Err(error) = validate_migration_manifest(&msg.config) {
            return MigrateVMReceiveReply {
                listening_address: String::new(),
                error: Some(error.to_string()),
            };
        }
        let mut prep_manifest = msg.config.clone();
        let cid_reservation = match allocate_vsock_cid(
            &self.vsock_cids,
            self.vmid,
            &mut prep_manifest,
            true,
            &self.cleanup,
        ) {
            Ok(reservation) => reservation,
            Err(error) => {
                return MigrateVMReceiveReply {
                    listening_address: String::new(),
                    error: Some(error.to_string()),
                };
            }
        };

        let receive_succeeded = Arc::new(AtomicBool::new(false));
        self.migration_state = Some(MigrationState {
            migration_task: None,
            receive_succeeded: Arc::clone(&receive_succeeded),
            receive_finished: Arc::default(),
            completion_task: None,
            receive_abort: None,
            console_attach_task: None,
            listening_address: String::new(),
            uncommitted_cid_reservation: cid_reservation,
            previous_manifest: self.manifest.clone(),
        });
        if let Err(error) = record_vmm_process(
            &self.vsock_cids,
            self.vmid,
            cid_reservation.as_ref(),
            self.cleanup.vmm_pid(),
        ) {
            ctx.stop();
            return MigrateVMReceiveReply {
                listening_address: String::new(),
                error: Some(error.to_string()),
            };
        }

        // translate first so a bad manifest can't leave behind a migration
        // listener that never completes
        let runtime_dir = VMInstance::runtime_dir_for(&self.vmid.to_string());
        let resolved_manifest = manifest_with_resolved_vsock_cid(&prep_manifest);
        let config = match to_vm_config_off_runtime(resolved_manifest, runtime_dir).await {
            Ok(config) => config,
            Err(error) => {
                ctx.stop();
                return MigrateVMReceiveReply {
                    listening_address: String::new(),
                    error: Some(error.to_string()),
                };
            }
        };

        if let Err(error) = self.vm_instance.prep_config(config.clone()).await {
            ctx.stop();
            return MigrateVMReceiveReply {
                listening_address: String::new(),
                error: Some(error.to_string()),
            };
        }

        // Start receiving migration on the destination VM (this actor).
        let (listening_address, migration_task) =
            match self.vm_instance.receive_migration(receive_succeeded).await {
                Ok(result) => result,
                Err(error) => {
                    ctx.stop();
                    return MigrateVMReceiveReply {
                        listening_address: String::new(),
                        error: Some(error.to_string()),
                    };
                }
            };

        self.manifest = Some(prep_manifest);
        if let Some(state) = self.migration_state.as_mut() {
            state.listening_address.clone_from(&listening_address);
            state.migration_task = Some(migration_task);
        }

        let console = self.console.clone();
        let console_socket_path = self.vm_instance.console_socket_path();
        let console_attach_task = tokio::spawn(async move {
            loop {
                match console.attach_socket(console_socket_path.clone()).await {
                    Ok(()) => break,
                    Err(err) => {
                        trace!(?err, "serial console socket not ready during migration");
                        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                    }
                }
            }
        });

        if let Some(state) = self.migration_state.as_mut() {
            state.console_attach_task = Some(console_attach_task);
        }

        if let Some(migration_state) = self.migration_state.as_mut()
            && let Some(migration_task) = migration_state.migration_task.take()
        {
            let actor_ref = ctx.actor_ref().clone();
            let receive_finished = Arc::clone(&migration_state.receive_finished);
            migration_state.receive_abort = Some(migration_task.abort_handle());
            migration_state.completion_task = Some(tokio::spawn(async move {
                let succeeded = match migration_task.await {
                    Ok(Ok(())) => true,
                    Ok(Err(error)) => {
                        error!(?error, "migration receiver failed");
                        false
                    }
                    Err(error) => {
                        error!(?error, "migration receiver task failed");
                        false
                    }
                };
                receive_finished.store(true, Ordering::SeqCst);
                if let Err(error) = actor_ref.tell(MigrationFinished { succeeded }).await {
                    error!(?error, "failed to notify actor that migration finished");
                }
            }));
        }

        MigrateVMReceiveReply {
            listening_address,
            error: None,
        }
    }
}

#[remote_message]
#[allow(clippy::unused_async_trait_impl)]
impl Message<MigrationFinished> for VMActor {
    type Reply = ();

    async fn handle(
        &mut self,
        msg: MigrationFinished,
        ctx: &mut Context<Self, Self::Reply>,
    ) -> Self::Reply {
        let outcome = self
            .migration_state
            .as_ref()
            .map(MigrationState::receive_outcome);
        match outcome {
            None => {
                warn!(vmid = %self.vmid, reported = msg.succeeded, "received migration finished notification with no active migration state");
            }
            Some(ReceiveOutcome::InFlight) => {
                warn!(vmid = %self.vmid, reported = msg.succeeded, "ignoring migration finished notice while the receive is still running");
            }
            Some(ReceiveOutcome::Succeeded) => {
                if !msg.succeeded {
                    warn!(vmid = %self.vmid, "migration finished notice reports failure but the receive succeeded");
                }
                if let Some(mut state) = self.migration_state.take()
                    && let Some(task) = state.console_attach_task.take()
                {
                    task.abort();
                }
                // a no-op when the retry task already attached, since attach_socket
                // refuses to open a second connection that would kick the first one off
                if let Err(error) = self
                    .console
                    .attach_socket(self.vm_instance.console_socket_path())
                    .await
                {
                    warn!(vmid = %self.vmid, ?error, "failed to attach console after migration");
                }
                info!(vmid = %self.vmid, "migration finished successfully");
            }
            Some(ReceiveOutcome::Failed) => {
                if msg.succeeded {
                    warn!(vmid = %self.vmid, "ignoring migration success notice without a successful receive");
                }
                if let Some(state) = self.migration_state.as_ref() {
                    self.manifest.clone_from(&state.previous_manifest);
                }
                warn!(vmid = %self.vmid, "migration failed; stopping receiver before rolling back CID reservation");
                ctx.stop();
            }
        }
    }
}

#[cfg(test)]
mod vsock_manifest_tests {
    use super::{
        FailedStartupCleanup, MigrationState, ReceiveOutcome, VMCleanupRecord, allocate_vsock_cid,
        manifest_with_resolved_vsock_cid, migration_vsock_cid, rollback_vsock_cid,
        validate_migration_manifest,
    };
    use crate::manifest::{ObservedState, ObservedStatus, VmManifest};
    use crate::vsock_cid::VsockCidAllocator;

    #[test]
    fn failed_cid_rollback_is_quarantined_and_recoverable_after_registry_repair() {
        let directory = std::env::temp_dir().join(format!(
            "odorobo-rollback-failure-{}",
            ulid::Ulid::generate()
        ));
        let registry_path = directory.join("registry.json");
        let allocator = VsockCidAllocator::new(&registry_path);
        let vmid = ulid::Ulid::generate();
        let reservation = allocator.reserve(vmid, Some(42)).unwrap();
        let valid_registry = std::fs::read(&registry_path).unwrap();
        std::fs::write(&registry_path, b"invalid registry").unwrap();
        let error = rollback_vsock_cid(&allocator, vmid, Some(reservation)).unwrap_err();
        assert!(error.downcast_ref::<FailedStartupCleanup>().is_some());
        std::fs::write(&registry_path, valid_registry).unwrap();
        rollback_vsock_cid(&allocator, vmid, Some(reservation)).unwrap();
        assert_eq!(allocator.reserve(vmid, Some(42)).unwrap().cid, 42);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn local_stop_returns_reply_with_a_full_bounded_mailbox() {
        use kameo::prelude::*;
        use std::sync::Arc;
        use tokio::sync::Notify;

        struct StopActor;
        impl Actor for StopActor {
            type Args = Self;
            type Error = stable_eyre::Report;
            async fn on_start(args: Self, _actor_ref: ActorRef<Self>) -> Result<Self, Self::Error> {
                Ok(args)
            }
        }
        struct StopAfterPreparation {
            entered: Arc<Notify>,
            proceed: Arc<Notify>,
        }
        impl Message<StopAfterPreparation> for StopActor {
            type Reply = ();
            async fn handle(
                &mut self,
                msg: StopAfterPreparation,
                ctx: &mut Context<Self, Self::Reply>,
            ) {
                msg.entered.notify_one();
                msg.proceed.notified().await;
                ctx.stop();
            }
        }
        impl Message<()> for StopActor {
            type Reply = ();
            async fn handle(&mut self, _msg: (), _ctx: &mut Context<Self, Self::Reply>) {}
        }
        let actor = StopActor::spawn_with_mailbox(StopActor, kameo::mailbox::bounded(1));
        actor.wait_for_startup().await;
        let entered = Arc::new(Notify::new());
        let proceed = Arc::new(Notify::new());
        let requester = actor.clone();
        let request = StopAfterPreparation {
            entered: Arc::clone(&entered),
            proceed: Arc::clone(&proceed),
        };
        let reply = tokio::spawn(async move { requester.ask(request).await });
        entered.notified().await;
        actor.tell(()).await.unwrap();
        proceed.notify_one();
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            reply.await.unwrap().unwrap();
            actor.wait_for_shutdown().await;
        })
        .await
        .unwrap();
    }

    #[test]
    fn cleanup_record_only_reports_a_live_vmm_as_running() {
        let vsock_cids = VsockCidAllocator::new(std::env::temp_dir().join("unused.json"));
        let cleanup = VMCleanupRecord::default();
        assert!(!cleanup.vmm_may_be_running(&vsock_cids));
        cleanup.record_vmm(std::process::id());
        assert!(cleanup.vmm_may_be_running(&vsock_cids));
        cleanup.record_vmm(u32::MAX);
        assert!(!cleanup.vmm_may_be_running(&vsock_cids));
    }

    #[test]
    fn successful_receive_commits_cid_before_notification_is_delivered() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };
        let directory = std::env::temp_dir().join(format!(
            "odorobo-migration-commit-{}",
            ulid::Ulid::generate()
        ));
        let allocator = VsockCidAllocator::new(directory.join("registry.json"));
        let vmid = ulid::Ulid::generate();
        let reservation = allocator.reserve(vmid, Some(47)).unwrap();
        let receive_succeeded = Arc::new(AtomicBool::new(false));
        let mut state = MigrationState {
            listening_address: String::new(),
            migration_task: None,
            receive_succeeded: Arc::clone(&receive_succeeded),
            receive_finished: Arc::default(),
            completion_task: None,
            receive_abort: None,
            console_attach_task: None,
            uncommitted_cid_reservation: Some(reservation),
            previous_manifest: None,
        };
        receive_succeeded.store(true, Ordering::SeqCst);
        rollback_vsock_cid(&allocator, vmid, state.uncommitted_reservation()).unwrap();
        drop(allocator.ensure_no_active_lease(vmid).unwrap_err());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn migration_notices_only_count_once_the_receive_task_finished() {
        use std::sync::{Arc, atomic::Ordering};
        let state = MigrationState {
            listening_address: String::new(),
            migration_task: None,
            receive_succeeded: Arc::default(),
            receive_finished: Arc::default(),
            completion_task: None,
            receive_abort: None,
            console_attach_task: None,
            uncommitted_cid_reservation: None,
            previous_manifest: None,
        };
        // a forged failure mid-receive must not roll anything back
        assert_eq!(state.receive_outcome(), ReceiveOutcome::InFlight);
        state.receive_finished.store(true, Ordering::SeqCst);
        assert_eq!(state.receive_outcome(), ReceiveOutcome::Failed);
        state.receive_succeeded.store(true, Ordering::SeqCst);
        assert_eq!(state.receive_outcome(), ReceiveOutcome::Succeeded);
    }

    #[test]
    fn dropping_vsock_from_the_manifest_releases_a_stopped_vms_cid() {
        let directory =
            std::env::temp_dir().join(format!("odorobo-vsock-removed-{}", ulid::Ulid::generate()));
        let allocator = VsockCidAllocator::new(directory.join("registry.json"));
        let vmid = ulid::Ulid::generate();
        let cleanup = VMCleanupRecord::default();
        let mut manifest: VmManifest =
            serde_json::from_str(include_str!("../../../docs/fixtures/manifest/vsock.json"))
                .expect("vsock fixture parses");
        manifest.desired.vsock.as_mut().unwrap().guest_cid = Some(42);

        let reservation = allocate_vsock_cid(&allocator, vmid, &mut manifest, false, &cleanup)
            .unwrap()
            .unwrap();
        drop(
            allocate_vsock_cid(&allocator, vmid, &mut manifest.clone(), false, &cleanup)
                .unwrap_err(),
        );
        allocator
            .record_vmm_process_owned(vmid, reservation.token, u32::MAX)
            .unwrap();

        manifest.desired.vsock = None;
        assert!(
            allocate_vsock_cid(&allocator, vmid, &mut manifest, false, &cleanup)
                .unwrap()
                .is_none()
        );
        let observed = manifest.observed.as_ref().unwrap();
        assert_eq!(observed.vsock_guest_cid, None);
        assert_eq!(observed.vsock_socket, None);
        assert_eq!(
            allocator
                .reserve(ulid::Ulid::generate(), Some(42))
                .unwrap()
                .cid,
            42
        );
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn cloud_init_migration_is_rejected_before_creating_artifacts() {
        let manifest: VmManifest = serde_json::from_str(include_str!(
            "../../../docs/fixtures/manifest/cloud-init.json"
        ))
        .unwrap();
        drop(validate_migration_manifest(&manifest).unwrap_err());
    }

    #[test]
    fn migration_requires_and_preserves_the_source_vsock_cid() {
        drop(migration_vsock_cid(None, None, true).unwrap_err());
        drop(migration_vsock_cid(Some(42), Some(43), true).unwrap_err());
        assert_eq!(migration_vsock_cid(None, Some(42), true).unwrap(), Some(42));
        assert_eq!(migration_vsock_cid(Some(42), None, true).unwrap(), Some(42));
        assert_eq!(migration_vsock_cid(None, Some(42), false).unwrap(), None);
    }

    #[test]
    fn resolved_automatic_cid_does_not_become_desired_intent() {
        let mut manifest: VmManifest =
            serde_json::from_str(include_str!("../../../docs/fixtures/manifest/vsock.json"))
                .expect("vsock fixture parses");
        manifest.desired.vsock.as_mut().unwrap().guest_cid = None;
        manifest.observed = Some(ObservedState {
            status: ObservedStatus::Running,
            vsock_guest_cid: Some(47),
            ..Default::default()
        });

        let resolved = manifest_with_resolved_vsock_cid(&manifest);

        assert_eq!(manifest.desired.vsock.unwrap().guest_cid, None);
        assert_eq!(resolved.desired.vsock.unwrap().guest_cid, Some(47));
    }
}

#[remote_message]
impl Message<ShutdownVM> for VMActor {
    type Reply = ();
    async fn handle(
        &mut self,
        _msg: ShutdownVM,
        ctx: &mut Context<Self, Self::Reply>,
    ) -> Self::Reply {
        trace!(vmid = %self.vmid, "Shutting down VM actor");
        ctx.stop();
    }
}
#[remote_message]
impl Message<DeleteVM> for VMActor {
    type Reply = ();
    async fn handle(
        &mut self,
        _msg: DeleteVM,
        ctx: &mut Context<Self, Self::Reply>,
    ) -> Self::Reply {
        trace!(vmid = %self.vmid, "Shutting down VM actor");
        self.delete_requested = true;
        ctx.stop();
    }
}
