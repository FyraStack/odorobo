use crate::{
    ch_driver::{
        actor::{FailedStartupCleanup, VMActor, VMCleanupRecord},
        transform::{ConfigTransform, storage::StorageDriverTransformer},
    },
    config::Config,
    manifest::{VmManifest, same_create_intent},
    messages::{
        Ping, Pong,
        agent::{
            AgentStatus, AgentStatusUpdate, GetAgentStatus, MembershipChange,
            STATUS_CHANGE_HISTORY_LIMIT, StatusChangeHistory,
        },
        debug::PanicAgent,
        vm::{
            AgentListVMs, AgentListVMsReply, CreateVM, CreateVMErrorKind, CreateVMReply, DeleteVM,
            DeleteVMReply, GetVMInfo, GetVMInfoReply, MigrateVMReceive, MigrateVMReceiveReply,
            ShutdownVM, ShutdownVMReply,
        },
    },
    networking::actor::NetworkAgentActor,
    types::ObjectMetadata,
    utils::actor_names::{NETWORK, VM, vm_actor_id},
    vsock_cid::VsockCidAllocator,
};
use ahash::AHashMap;
use bytesize::ByteSize;
use kameo::prelude::*;
use stable_eyre::{Report, Result};
use std::{ops::ControlFlow, sync::Arc};
use sysinfo::System;
use tracing::{error, info, trace, warn};
use ulid::Ulid;

use kameo::error::PanicError;

pub struct VMCacheData {
    actor_ref: ActorRef<VMActor>,
    config: VmManifest,
    vcpus: u32,
    memory_bytes: u64,
    cleanup: Arc<VMCleanupRecord>,
}

const OPERATION_IN_PROGRESS: &str =
    "another operation is already in progress for this VM ID; retry once it finishes";
const BLOCKED_UNTIL_DELETE: &str =
    "VM ID is blocked because its previous actor teardown failed; delete it before recreating";

enum PendingOperation {
    Create {
        config: Box<VmManifest>,
        waiters: Vec<ReplySender<CreateVMReply>>,
    },
    Delete {
        waiters: Vec<ReplySender<DeleteVMReply>>,
    },
    Receive {
        waiter: Option<ReplySender<MigrateVMReceiveReply>>,
    },
    Reap,
}

struct InFlightOperation {
    operation: PendingOperation,
    actor_died: bool,
}

impl From<PendingOperation> for InFlightOperation {
    fn from(operation: PendingOperation) -> Self {
        Self {
            operation,
            actor_died: false,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum CreateAdmission {
    Proceed,
    JoinInFlight,
    Reject(CreateVMErrorKind, &'static str),
}

fn admit_create(
    blocked: bool,
    in_flight: Option<&PendingOperation>,
    requested: &VmManifest,
) -> CreateAdmission {
    match in_flight {
        Some(PendingOperation::Create { config, .. }) if same_create_intent(config, requested) => {
            CreateAdmission::JoinInFlight
        }
        Some(PendingOperation::Create { .. }) => CreateAdmission::Reject(
            CreateVMErrorKind::ConflictsWithExistingVm,
            "conflicting create request for a VM that is still starting",
        ),
        Some(_) => {
            CreateAdmission::Reject(CreateVMErrorKind::NothingStarted, OPERATION_IN_PROGRESS)
        }
        None if blocked => {
            CreateAdmission::Reject(CreateVMErrorKind::NothingStarted, BLOCKED_UNTIL_DELETE)
        }
        None => CreateAdmission::Proceed,
    }
}

#[allow(
    clippy::struct_excessive_bools,
    reason = "each flag is an independent fact observed after a failed startup"
)]
#[derive(Debug, Clone, Copy)]
struct StartupFailure {
    startup_cleanup_failed: bool,
    vmm_may_be_running: bool,
    shutdown_failed: bool,
    startup_succeeded: bool,
}

impl StartupFailure {
    const fn blocks_id(self) -> bool {
        self.startup_cleanup_failed
            || self.vmm_may_be_running
            || self.shutdown_failed && self.startup_succeeded
    }
}

#[derive(Debug)]
enum DeleteOutcome {
    Deleted,
    StopRequestFailed(String),
    TeardownFailed(String),
    CleanupRetryFailed(String),
}

impl DeleteOutcome {
    fn reply(&self) -> DeleteVMReply {
        match self {
            Self::Deleted => DeleteVMReply { error: None },
            Self::StopRequestFailed(error)
            | Self::TeardownFailed(error)
            | Self::CleanupRetryFailed(error) => DeleteVMReply {
                error: Some(error.clone()),
            },
        }
    }
}

#[derive(Default)]
struct BlockedVmIds(AHashMap<Ulid, Arc<VMCleanupRecord>>);

impl BlockedVmIds {
    fn contains(&self, vmid: Ulid) -> bool {
        self.0.contains_key(&vmid)
    }

    fn get(&self, vmid: Ulid) -> Option<Arc<VMCleanupRecord>> {
        self.0.get(&vmid).cloned()
    }

    fn block_if(&mut self, vmid: Ulid, cleanup: Arc<VMCleanupRecord>, should_block: bool) {
        if should_block {
            self.0.insert(vmid, cleanup);
        }
    }

    fn record_delete(
        &mut self,
        vmid: Ulid,
        outcome: &DeleteOutcome,
        removed_cleanup: Option<Arc<VMCleanupRecord>>,
    ) {
        match outcome {
            DeleteOutcome::Deleted => {
                self.0.remove(&vmid);
            }
            DeleteOutcome::TeardownFailed(_) => {
                if let Some(cleanup) = removed_cleanup {
                    self.0.insert(vmid, cleanup);
                }
            }
            DeleteOutcome::StopRequestFailed(_) | DeleteOutcome::CleanupRetryFailed(_) => {}
        }
    }
}

enum CreateOutcome {
    Started {
        effective_config: Option<Box<VmManifest>>,
        actor_id: Vec<u8>,
    },
    Failed {
        error: String,
        cleanup: Arc<VMCleanupRecord>,
        failure: StartupFailure,
    },
}

struct CreateFinished {
    vmid: Ulid,
    outcome: CreateOutcome,
}

struct DeleteFinished {
    vmid: Ulid,
    outcome: DeleteOutcome,
}

struct ReceiveFinished {
    vmid: Ulid,
    reply: MigrateVMReceiveReply,
    blocks_id: bool,
}

struct VmActorStopped {
    vmid: Ulid,
    actor_id: ActorId,
    teardown: Result<(), String>,
}

#[derive(RemoteActor)]
pub struct AgentActor {
    pub vcpus: u32,
    pub memory: ByteSize,
    used_vcpus: u32,
    used_memory_bytes: u64,
    membership_revision: u64,
    status_history: StatusChangeHistory,
    pub config: Config,
    pub vms: AHashMap<Ulid, VMCacheData>,
    vm_ids_blocked_until_delete: BlockedVmIds,
    in_flight: AHashMap<Ulid, InFlightOperation>,
    vsock_cids: VsockCidAllocator,
    pub metadata: ObjectMetadata,
}

fn startup_cleanup_failed(result: &Result<(), kameo::error::HookError<&Report>>) -> bool {
    match result {
        Err(kameo::error::HookError::Error(error)) => {
            error.downcast_ref::<FailedStartupCleanup>().is_some()
        }
        _ => false,
    }
}

fn clone_create_reply(reply: &CreateVMReply) -> CreateVMReply {
    CreateVMReply {
        config: reply.config.clone(),
        actor_id: reply.actor_id.clone(),
        error: reply.error.clone(),
        error_kind: reply.error_kind,
    }
}

async fn start_vm(
    vmid: Ulid,
    actor_ref: ActorRef<VMActor>,
    cleanup: Arc<VMCleanupRecord>,
    vsock_cids: VsockCidAllocator,
) -> CreateOutcome {
    match actor_ref.ask(GetVMInfo { vmid: Some(vmid) }).await {
        Ok(info) => {
            _ = actor_ref.register(vm_actor_id(vmid)).await;
            _ = actor_ref.register(VM).await;
            CreateOutcome::Started {
                effective_config: info.config.map(Box::new),
                actor_id: actor_ref.id().to_bytes(),
            }
        }
        Err(error) => {
            actor_ref.kill();
            let shutdown_failed = actor_ref
                .wait_for_shutdown_with_result(|result| result.is_err())
                .await;
            let failure = StartupFailure {
                startup_cleanup_failed: actor_ref
                    .with_startup_result(|result| startup_cleanup_failed(&result))
                    .unwrap_or(false),
                vmm_may_be_running: cleanup.vmm_may_be_running(&vsock_cids),
                shutdown_failed,
                startup_succeeded: actor_ref
                    .with_startup_result(|result| result.is_ok())
                    .unwrap_or(false),
            };
            CreateOutcome::Failed {
                error: format!("VM startup failed: {error}"),
                cleanup,
                failure,
            }
        }
    }
}

async fn receive_vm(
    actor_ref: ActorRef<VMActor>,
    msg: MigrateVMReceive,
    cleanup: Arc<VMCleanupRecord>,
    vsock_cids: VsockCidAllocator,
) -> (MigrateVMReceiveReply, bool) {
    let vmid = msg.vmid;
    _ = actor_ref.register(vm_actor_id(vmid)).await;
    _ = actor_ref.register(VM).await;
    let reply = match actor_ref.ask(msg).await {
        Ok(reply) => reply,
        Err(error) => MigrateVMReceiveReply {
            listening_address: String::new(),
            error: Some(format!("failed to start migration receiver: {error}")),
        },
    };
    if reply.error.is_none() {
        return (reply, false);
    }
    actor_ref.kill();
    let shutdown_failed = actor_ref
        .wait_for_shutdown_with_result(|result| result.is_err())
        .await;
    let blocks_id = shutdown_failed || cleanup.vmm_may_be_running(&vsock_cids);
    (reply, blocks_id)
}

async fn delete_vm(
    msg: DeleteVM,
    cached_actor: Option<ActorRef<VMActor>>,
    blocked: Option<Arc<VMCleanupRecord>>,
    vsock_cids: VsockCidAllocator,
) -> DeleteOutcome {
    let actor = match cached_actor {
        Some(actor) => Some(actor),
        None => AgentActor::lookup_vm_actor(msg.vmid).await,
    };
    let Some(actor) = actor else {
        return retry_blocked_cleanup(msg.vmid, blocked, &vsock_cids).await;
    };
    if let Err(error) = actor.ask(msg.clone()).await {
        warn!(vm_id = %msg.vmid, ?error, "failed to stop VM actor for delete");
        return DeleteOutcome::StopRequestFailed(format!("failed to stop VM actor: {error}"));
    }
    match actor
        .wait_for_shutdown_with_result(|result| {
            result.map(|_| ()).map_err(|error| error.to_string())
        })
        .await
    {
        Ok(()) => DeleteOutcome::Deleted,
        Err(error) => DeleteOutcome::TeardownFailed(format!("VM teardown failed: {error}")),
    }
}

async fn retry_blocked_cleanup(
    vmid: Ulid,
    blocked: Option<Arc<VMCleanupRecord>>,
    vsock_cids: &VsockCidAllocator,
) -> DeleteOutcome {
    if let Some(cleanup) = &blocked {
        if cleanup.vmm_may_be_running(vsock_cids) {
            return DeleteOutcome::CleanupRetryFailed("the VM's previous VMM may still be running; refusing to clean up its storage or release its vsock CID".to_owned());
        }
        if let Err(error) = StorageDriverTransformer::default()
            .teardown(
                &vmid.to_string(),
                &mut cloud_hypervisor_client::models::VmConfig::default(),
            )
            .await
        {
            return DeleteOutcome::CleanupRetryFailed(format!(
                "failed to retry VM storage cleanup: {error}"
            ));
        }
        let runtime_dir = crate::ch_driver::VMInstance::runtime_dir_for(&vmid.to_string());
        if let Err(error) = tokio::fs::remove_dir_all(runtime_dir).await
            && error.kind() != std::io::ErrorKind::NotFound
        {
            return DeleteOutcome::CleanupRetryFailed(format!(
                "failed to retry VM runtime cleanup: {error}"
            ));
        }
    }
    let lease_token = blocked.and_then(|cleanup| cleanup.lease_token());
    match vsock_cids.release(vmid, lease_token) {
        Ok(()) => DeleteOutcome::Deleted,
        Err(error) => {
            warn!(vm_id = %vmid, ?error, "failed to release stopped VM CID");
            DeleteOutcome::CleanupRetryFailed(format!("failed to release stopped VM CID: {error}"))
        }
    }
}

impl AgentActor {
    fn record_membership_change(&mut self, vmid: Ulid, added: bool) {
        self.membership_revision = self.membership_revision.saturating_add(1);
        self.status_history.push_back(MembershipChange {
            revision: self.membership_revision,
            vmid,
            added,
        });
        while self.status_history.len() > STATUS_CHANGE_HISTORY_LIMIT {
            self.status_history.pop_front();
        }
    }

    fn insert_vm(&mut self, vmid: Ulid, cache: VMCacheData) {
        let vcpus = cache.vcpus;
        let memory_bytes = cache.memory_bytes;
        if let Some(previous) = self.vms.insert(vmid, cache) {
            self.used_vcpus = self.used_vcpus.saturating_sub(previous.vcpus);
            self.used_memory_bytes = self.used_memory_bytes.saturating_sub(previous.memory_bytes);
        } else {
            self.record_membership_change(vmid, true);
        }
        self.used_vcpus = self.used_vcpus.saturating_add(vcpus);
        self.used_memory_bytes = self.used_memory_bytes.saturating_add(memory_bytes);
    }

    fn remove_vm(&mut self, vmid: Ulid) -> Option<VMCacheData> {
        let removed = self.vms.remove(&vmid)?;
        self.record_membership_change(vmid, false);
        self.used_vcpus = self.used_vcpus.saturating_sub(removed.vcpus);
        self.used_memory_bytes = self.used_memory_bytes.saturating_sub(removed.memory_bytes);
        Some(removed)
    }

    async fn lookup_vm_actor(vmid: Ulid) -> Option<ActorRef<VMActor>> {
        ActorRef::<VMActor>::lookup(format!("vm:{vmid}"))
            .await
            .ok()
            .flatten()
    }

    async fn spawn_vm_actor(
        &mut self,
        agent: &ActorRef<Self>,
        vmid: Ulid,
        config: &VmManifest,
        startup_config: Option<VmManifest>,
    ) -> (ActorRef<VMActor>, Arc<VMCleanupRecord>) {
        let cleanup = Arc::new(VMCleanupRecord::default());
        let actor_ref = VMActor::spawn_link(
            agent,
            (
                vmid,
                startup_config,
                Arc::clone(&cleanup),
                self.vsock_cids.clone(),
            ),
        )
        .await;
        self.insert_vm(
            vmid,
            VMCacheData {
                actor_ref: actor_ref.clone(),
                config: config.clone(),
                vcpus: config.desired.compute.vcpus,
                memory_bytes: config.desired.compute.memory_bytes,
                cleanup: Arc::clone(&cleanup),
            },
        );
        (actor_ref, cleanup)
    }

    fn start_reap(&mut self, vmid: Ulid, agent: ActorRef<Self>) {
        let Some(actor_ref) = self.vms.get(&vmid).map(|vm| vm.actor_ref.clone()) else {
            return;
        };
        self.in_flight.insert(vmid, PendingOperation::Reap.into());
        tokio::spawn(async move {
            let teardown = actor_ref
                .wait_for_shutdown_with_result(|result| {
                    result.map(|_| ()).map_err(|error| error.to_string())
                })
                .await;
            let stopped = VmActorStopped {
                vmid,
                actor_id: actor_ref.id(),
                teardown,
            };
            if let Err(error) = agent.tell(stopped).await {
                error!(%vmid, ?error, "failed to report VM actor shutdown to the agent");
            }
        });
    }

    fn reap_if_actor_died(&mut self, vmid: Ulid, actor_died: bool, agent: &ActorRef<Self>) {
        if actor_died && self.vms.contains_key(&vmid) {
            self.start_reap(vmid, agent.clone());
        }
    }
}

#[allow(clippy::unused_async_trait_impl)]
impl Actor for AgentActor {
    type Args = Config;
    type Error = Report;

    async fn on_start(args: Self::Args, actor_ref: ActorRef<Self>) -> Result<Self> {
        let peer_id = *actor_ref.id().peer_id().unwrap();

        info!(?peer_id, "Agent Actor started!");

        // spawn networking actor
        let network_actor: ActorRef<NetworkAgentActor> =
            NetworkAgentActor::spawn_link(&actor_ref, args.network.clone()).await;
        network_actor.register(NETWORK).await?;

        let sys = System::new_all();

        Ok(Self {
            vcpus: u32::try_from(sys.cpus().len()).unwrap_or(u32::MAX),
            memory: ByteSize::b(sys.total_memory()),
            config: args,
            vms: AHashMap::new(),
            vm_ids_blocked_until_delete: BlockedVmIds::default(),
            in_flight: AHashMap::new(),
            vsock_cids: VsockCidAllocator::from_environment(),
            used_vcpus: 0,
            used_memory_bytes: 0,
            membership_revision: 0,
            status_history: StatusChangeHistory::new(),
            metadata: ObjectMetadata::default(),
        })
    }

    async fn on_panic(
        &mut self,
        _actor_ref: WeakActorRef<Self>,
        err: PanicError,
    ) -> Result<ControlFlow<ActorStopReason>> {
        error!(
            ?err,
            "Agent actor panicked; stopping because its state cannot be safely rebuilt here"
        );
        Ok(ControlFlow::Break(ActorStopReason::Panicked(err)))
    }

    async fn on_link_died(
        &mut self,
        actor_ref: WeakActorRef<Self>,
        id: ActorId,
        reason: ActorStopReason,
    ) -> Result<ControlFlow<ActorStopReason>> {
        warn!("Linked actor {id:?} died with reason {reason:?}");

        let Some(vmid) = self
            .vms
            .iter()
            .find(|(_, vm)| vm.actor_ref.id() == id)
            .map(|(vmid, _)| *vmid)
        else {
            return Ok(ControlFlow::Continue(()));
        };
        // kameo notifies links before the dead actor's on_stop runs, so the teardown
        // result has to be awaited off the agent's loop
        if let Some(in_flight) = self.in_flight.get_mut(&vmid) {
            in_flight.actor_died = true;
        } else if let Some(agent) = actor_ref.upgrade() {
            self.start_reap(vmid, agent);
        }

        Ok(ControlFlow::Continue(()))
    }
}

#[remote_message]
impl Message<CreateVM> for AgentActor {
    type Reply = DelegatedReply<CreateVMReply>;

    async fn handle(&mut self, msg: CreateVM, ctx: &mut Context<Self, Self::Reply>) -> Self::Reply {
        let vmid = msg.vmid;
        match admit_create(
            self.vm_ids_blocked_until_delete.contains(vmid),
            self.in_flight.get(&vmid).map(|op| &op.operation),
            &msg.config,
        ) {
            CreateAdmission::Proceed => {}
            CreateAdmission::JoinInFlight => {
                let (delegated, sender) = ctx.reply_sender();
                if let Some(InFlightOperation {
                    operation: PendingOperation::Create { waiters, .. },
                    ..
                }) = self.in_flight.get_mut(&vmid)
                {
                    waiters.extend(sender);
                }
                return delegated;
            }
            CreateAdmission::Reject(kind, error) => {
                return ctx.reply(CreateVMReply::failed(kind, error));
            }
        }
        if let Some(existing) = self.vms.get(&vmid) {
            if !same_create_intent(&existing.config, &msg.config) {
                warn!(?vmid, actor_id = ?existing.actor_ref.id(), "Rejecting conflicting create for existing VM");
                return ctx.reply(CreateVMReply::failed(
                    CreateVMErrorKind::ConflictsWithExistingVm,
                    "conflicting create request for existing VM ID",
                ));
            }
            if let Err(error) = existing.actor_ref.ask(GetVMInfo { vmid: Some(vmid) }).await {
                return ctx.reply(CreateVMReply::failed(
                    CreateVMErrorKind::NothingStarted,
                    format!("VM ID is retained because its previous actor is not running: {error}"),
                ));
            }
            info!(?vmid, actor_id = ?existing.actor_ref.id(), "VM already exists; treating create as idempotent");
            return ctx.reply(CreateVMReply {
                config: Some(existing.config.clone()),
                actor_id: Some(existing.actor_ref.id().to_bytes()),
                error: None,
                error_kind: None,
            });
        }

        if let Err(error) = self.vsock_cids.ensure_no_active_lease(vmid) {
            return ctx.reply(CreateVMReply::failed(
                CreateVMErrorKind::NothingStarted,
                error.to_string(),
            ));
        }

        let agent = ctx.actor_ref().clone();
        let (actor_ref, cleanup) = self
            .spawn_vm_actor(&agent, vmid, &msg.config, Some(msg.config.clone()))
            .await;
        let (delegated, sender) = ctx.reply_sender();
        self.in_flight.insert(
            vmid,
            PendingOperation::Create {
                config: Box::new(msg.config),
                waiters: sender.into_iter().collect(),
            }
            .into(),
        );
        let vsock_cids = self.vsock_cids.clone();
        tokio::spawn(async move {
            let outcome = start_vm(vmid, actor_ref, cleanup, vsock_cids).await;
            if let Err(error) = agent.tell(CreateFinished { vmid, outcome }).await {
                error!(%vmid, ?error, "failed to report VM startup to the agent");
            }
        });
        delegated
    }
}

#[allow(clippy::unused_async_trait_impl)]
impl Message<CreateFinished> for AgentActor {
    type Reply = ();

    async fn handle(
        &mut self,
        msg: CreateFinished,
        ctx: &mut Context<Self, Self::Reply>,
    ) -> Self::Reply {
        let vmid = msg.vmid;
        let Some(InFlightOperation {
            operation: PendingOperation::Create { waiters, .. },
            actor_died,
        }) = self.in_flight.remove(&vmid)
        else {
            error!(%vmid, "VM startup finished without a matching in-flight create");
            return;
        };
        let reply = match msg.outcome {
            CreateOutcome::Started {
                effective_config,
                actor_id,
            } => {
                let effective_config = effective_config.map(|config| *config);
                if let (Some(config), Some(vm)) = (&effective_config, self.vms.get_mut(&vmid)) {
                    vm.config.clone_from(config);
                }
                info!(?vmid, "VM Spawned successfully");
                CreateVMReply {
                    config: effective_config,
                    actor_id: Some(actor_id),
                    error: None,
                    error_kind: None,
                }
            }
            CreateOutcome::Failed {
                error,
                cleanup,
                failure,
            } => {
                self.remove_vm(vmid);
                self.vm_ids_blocked_until_delete
                    .block_if(vmid, cleanup, failure.blocks_id());
                CreateVMReply::failed(CreateVMErrorKind::StartupFailed, error)
            }
        };
        self.reap_if_actor_died(vmid, actor_died, ctx.actor_ref());
        for waiter in waiters {
            waiter.send(clone_create_reply(&reply));
        }
    }
}

#[remote_message]
impl Message<MigrateVMReceive> for AgentActor {
    type Reply = DelegatedReply<MigrateVMReceiveReply>;

    async fn handle(
        &mut self,
        msg: MigrateVMReceive,
        ctx: &mut Context<Self, Self::Reply>,
    ) -> Self::Reply {
        let vmid = msg.vmid;
        let rejection = if self.in_flight.contains_key(&vmid) {
            Some(OPERATION_IN_PROGRESS.to_owned())
        } else if self.vms.contains_key(&vmid) || self.vm_ids_blocked_until_delete.contains(vmid) {
            Some("VM already exists on this agent".to_owned())
        } else {
            self.vsock_cids
                .ensure_no_active_lease(vmid)
                .err()
                .map(|error| error.to_string())
        };
        if let Some(error) = rejection {
            return ctx.reply(MigrateVMReceiveReply {
                listening_address: String::new(),
                error: Some(error),
            });
        }

        let agent = ctx.actor_ref().clone();
        let (actor_ref, cleanup) = self.spawn_vm_actor(&agent, vmid, &msg.config, None).await;
        let (delegated, waiter) = ctx.reply_sender();
        self.in_flight
            .insert(vmid, PendingOperation::Receive { waiter }.into());
        let vsock_cids = self.vsock_cids.clone();
        tokio::spawn(async move {
            let (reply, blocks_id) = receive_vm(actor_ref, msg, cleanup, vsock_cids).await;
            let finished = ReceiveFinished {
                vmid,
                reply,
                blocks_id,
            };
            if let Err(error) = agent.tell(finished).await {
                error!(%vmid, ?error, "failed to report migration receiver setup to the agent");
            }
        });
        delegated
    }
}

#[allow(clippy::unused_async_trait_impl)]
impl Message<ReceiveFinished> for AgentActor {
    type Reply = ();

    async fn handle(
        &mut self,
        msg: ReceiveFinished,
        ctx: &mut Context<Self, Self::Reply>,
    ) -> Self::Reply {
        let vmid = msg.vmid;
        let Some(InFlightOperation {
            operation: PendingOperation::Receive { waiter },
            actor_died,
        }) = self.in_flight.remove(&vmid)
        else {
            error!(%vmid, "migration receiver setup finished without a matching in-flight receive");
            return;
        };
        if msg.reply.error.is_some()
            && let Some(vm) = self.remove_vm(vmid)
        {
            self.vm_ids_blocked_until_delete
                .block_if(vmid, vm.cleanup, msg.blocks_id);
        }
        self.reap_if_actor_died(vmid, actor_died, ctx.actor_ref());
        if let Some(waiter) = waiter {
            waiter.send(msg.reply);
        }
    }
}

#[remote_message]
#[allow(clippy::unused_async_trait_impl)]
impl Message<DeleteVM> for AgentActor {
    type Reply = DelegatedReply<DeleteVMReply>;

    async fn handle(&mut self, msg: DeleteVM, ctx: &mut Context<Self, Self::Reply>) -> Self::Reply {
        let vmid = msg.vmid;
        if let Some(in_flight) = self.in_flight.get_mut(&vmid) {
            if let PendingOperation::Delete { waiters } = &mut in_flight.operation {
                let (delegated, sender) = ctx.reply_sender();
                waiters.extend(sender);
                return delegated;
            }
            return ctx.reply(DeleteVMReply {
                error: Some(OPERATION_IN_PROGRESS.to_owned()),
            });
        }

        let cached_actor = self.vms.get(&vmid).map(|vm| vm.actor_ref.clone());
        let blocked = self.vm_ids_blocked_until_delete.get(vmid);
        let (delegated, sender) = ctx.reply_sender();
        self.in_flight.insert(
            vmid,
            PendingOperation::Delete {
                waiters: sender.into_iter().collect(),
            }
            .into(),
        );
        let agent = ctx.actor_ref().clone();
        let vsock_cids = self.vsock_cids.clone();
        tokio::spawn(async move {
            let outcome = delete_vm(msg, cached_actor, blocked, vsock_cids).await;
            if let Err(error) = agent.tell(DeleteFinished { vmid, outcome }).await {
                error!(%vmid, ?error, "failed to report VM deletion to the agent");
            }
        });
        delegated
    }
}

#[allow(clippy::unused_async_trait_impl)]
impl Message<DeleteFinished> for AgentActor {
    type Reply = ();

    async fn handle(
        &mut self,
        msg: DeleteFinished,
        ctx: &mut Context<Self, Self::Reply>,
    ) -> Self::Reply {
        let vmid = msg.vmid;
        let Some(InFlightOperation {
            operation: PendingOperation::Delete { waiters },
            actor_died,
        }) = self.in_flight.remove(&vmid)
        else {
            error!(%vmid, "VM deletion finished without a matching in-flight delete");
            return;
        };
        let removed_cleanup = match msg.outcome {
            DeleteOutcome::StopRequestFailed(_) => None,
            _ => self.remove_vm(vmid).map(|vm| vm.cleanup),
        };
        self.vm_ids_blocked_until_delete
            .record_delete(vmid, &msg.outcome, removed_cleanup);
        self.reap_if_actor_died(vmid, actor_died, ctx.actor_ref());
        let reply = msg.outcome.reply();
        for waiter in waiters {
            waiter.send(reply.clone());
        }
    }
}

#[allow(clippy::unused_async_trait_impl)]
impl Message<VmActorStopped> for AgentActor {
    type Reply = ();

    async fn handle(
        &mut self,
        msg: VmActorStopped,
        _ctx: &mut Context<Self, Self::Reply>,
    ) -> Self::Reply {
        let vmid = msg.vmid;
        if matches!(
            self.in_flight.get(&vmid),
            Some(InFlightOperation {
                operation: PendingOperation::Reap,
                ..
            })
        ) {
            self.in_flight.remove(&vmid);
        }
        if self
            .vms
            .get(&vmid)
            .is_none_or(|vm| vm.actor_ref.id() != msg.actor_id)
        {
            return;
        }
        if let Some(vm) = self.remove_vm(vmid) {
            if let Err(error) = &msg.teardown {
                warn!(?vmid, %error, "VM teardown failed; blocking ID reuse until explicit deletion");
            }
            self.vm_ids_blocked_until_delete
                .block_if(vmid, vm.cleanup, msg.teardown.is_err());
        }
    }
}

#[remote_message]
impl Message<ShutdownVM> for AgentActor {
    type Reply = Result<ShutdownVMReply, String>;

    async fn handle(
        &mut self,
        msg: ShutdownVM,
        _ctx: &mut Context<Self, Self::Reply>,
    ) -> Self::Reply {
        if let Some(actor_ref) = Self::lookup_vm_actor(msg.vmid).await {
            trace!(?msg, "Telling VM to shut down");
            let res = actor_ref.tell(msg.clone()).await;
            if let Err(err) = res {
                warn!(vm_id = %msg.vmid, ?err, "failed to shutdown VM actor");
            }
        } else {
            warn!(vm_id = %msg.vmid, "VM actor not found for shutdown");
            return Err("VM actor not found for shutdown".to_owned());
        }

        Ok(ShutdownVMReply)
    }
}
// forward GetVMInfo to VM actor
#[remote_message]
impl Message<GetVMInfo> for AgentActor {
    type Reply = ForwardedReply<GetVMInfo, GetVMInfoReply>;

    async fn handle(
        &mut self,
        msg: GetVMInfo,
        ctx: &mut Context<Self, Self::Reply>,
    ) -> Self::Reply {
        let Some(vmid) = msg.vmid else {
            warn!("No vmid provided for Agent Actor GetVMInfo forwarding");
            return ForwardedReply::from_ok(GetVMInfoReply {
                vmid: Ulid::nil(),
                config: None,
            });
        };

        let Some(actor_ref) = Self::lookup_vm_actor(vmid).await else {
            warn!(vm_id = %vmid, "VM actor not found for info lookup");
            return ForwardedReply::from_ok(GetVMInfoReply { vmid, config: None });
        };

        ctx.forward(&actor_ref, msg).await
    }
}

#[remote_message]
#[allow(clippy::unused_async_trait_impl)]
impl Message<AgentListVMs> for AgentActor {
    type Reply = AgentListVMsReply;

    async fn handle(
        &mut self,
        _msg: AgentListVMs,
        _ctx: &mut Context<Self, Self::Reply>,
    ) -> Self::Reply {
        // look up with cache
        let vms = self.vms.keys().copied().collect();
        // let vms_actors: Vec<_> = RemoteActorRef::<VMActor>::lookup_all("vm").collect().await;

        // let mut vms = Vec::new();
        // for actor in vms_actors.into_iter().flatten() {
        //     trace!(?actor, "looking up VM info");
        //     if let Ok(reply) = actor.ask(&GetVMInfo).await {
        //         vms.push(reply.vmid);
        //     }
        // }

        AgentListVMsReply { vms }
    }
}

#[remote_message]
#[allow(clippy::unused_async_trait_impl)]
impl Message<Ping> for AgentActor {
    type Reply = Pong;

    async fn handle(&mut self, _msg: Ping, _ctx: &mut Context<Self, Self::Reply>) -> Self::Reply {
        Pong
    }
}

#[remote_message]
impl Message<PanicAgent> for AgentActor {
    type Reply = ();

    async fn handle(
        &mut self,
        _msg: PanicAgent,
        _ctx: &mut Context<Self, Self::Reply>,
    ) -> Self::Reply {
        tracing::info!("panicking");
        panic!();
    }
}

#[remote_message]
#[allow(clippy::unused_async_trait_impl)]
impl Message<GetAgentStatus> for AgentActor {
    type Reply = AgentStatusUpdate;

    async fn handle(
        &mut self,
        msg: GetAgentStatus,
        _ctx: &mut Context<Self, Self::Reply>,
    ) -> Self::Reply {
        let used_vcpus = self
            .used_vcpus
            .saturating_add(self.config.get_reserved_vcpus());
        let used_ram = ByteSize::b(self.used_memory_bytes);
        let full_status = || AgentStatus {
            hostname: self.config.get_hostname().to_owned(),
            vcpus: self.vcpus,
            ram: self.memory,
            vms: {
                let mut vms: Vec<_> = self.vms.keys().copied().collect();
                vms.sort_unstable();
                vms
            },
            used_vcpus,
            used_ram,
            metadata: self.metadata.clone(),
        };

        if msg.initial
            || msg.since_revision > self.membership_revision
            || self
                .status_history
                .front()
                .is_some_and(|change| msg.since_revision.saturating_add(1) < change.revision)
        {
            return AgentStatusUpdate::Full {
                revision: self.membership_revision,
                status: full_status(),
            };
        }

        let mut latest_changes = AHashMap::new();
        for change in self
            .status_history
            .iter()
            .filter(|change| change.revision > msg.since_revision)
        {
            latest_changes.insert(change.vmid, change.added);
        }
        let mut added = Vec::with_capacity(latest_changes.len());
        let mut removed = Vec::with_capacity(latest_changes.len());
        for (vmid, added_change) in latest_changes {
            if added_change {
                added.push(vmid);
            } else {
                removed.push(vmid);
            }
        }
        added.sort_unstable();
        removed.sort_unstable();
        AgentStatusUpdate::Delta {
            revision: self.membership_revision,
            added,
            removed,
            used_vcpus,
            used_ram,
        }
    }
}

#[cfg(test)]
mod startup_cleanup_tests {
    use super::startup_cleanup_failed;
    use crate::ch_driver::actor::FailedStartupCleanup;
    use kameo::error::HookError;
    use stable_eyre::Report;

    #[test]
    fn failed_console_cleanup_preserves_quarantine_even_when_startup_failed() {
        let cleanup_error = Report::new(FailedStartupCleanup(
            "cleanup after confirmed reap failed".to_owned(),
        ));
        assert!(startup_cleanup_failed(&Err(HookError::Error(
            &cleanup_error
        ))));
        let wrapped_cleanup_error = cleanup_error.wrap_err("original startup error");
        assert!(startup_cleanup_failed(&Err(HookError::Error(
            &wrapped_cleanup_error
        ))));
        let validation_error = Report::msg("invalid manifest before VMM spawn");
        assert!(!startup_cleanup_failed(&Err(HookError::Error(
            &validation_error
        ))));
        assert!(!startup_cleanup_failed(&Ok(())));
    }
}

#[cfg(test)]
mod blocked_id_tests {
    use super::{
        BLOCKED_UNTIL_DELETE, BlockedVmIds, CreateAdmission, DeleteOutcome, OPERATION_IN_PROGRESS,
        PendingOperation, StartupFailure, admit_create, retry_blocked_cleanup,
    };
    use crate::{
        ch_driver::actor::VMCleanupRecord, manifest::VmManifest, messages::vm::CreateVMErrorKind,
        vsock_cid::VsockCidAllocator,
    };
    use std::sync::Arc;
    use ulid::Ulid;

    const CLEAN_FAILURE: StartupFailure = StartupFailure {
        startup_cleanup_failed: false,
        vmm_may_be_running: false,
        shutdown_failed: false,
        startup_succeeded: false,
    };

    fn manifest() -> VmManifest {
        serde_json::from_str(include_str!("../../../docs/fixtures/manifest/minimal.json"))
            .expect("minimal fixture parses")
    }

    fn blocked_with(vmid: Ulid) -> (BlockedVmIds, Arc<VMCleanupRecord>) {
        let cleanup = Arc::new(VMCleanupRecord::default());
        let mut blocked = BlockedVmIds::default();
        blocked.block_if(vmid, Arc::clone(&cleanup), true);
        (blocked, cleanup)
    }

    #[test]
    fn create_failure_blocks_only_when_the_vmm_or_its_cleanup_is_unsafe() {
        assert!(!CLEAN_FAILURE.blocks_id());
        assert!(
            StartupFailure {
                startup_cleanup_failed: true,
                ..CLEAN_FAILURE
            }
            .blocks_id()
        );
        assert!(
            StartupFailure {
                vmm_may_be_running: true,
                ..CLEAN_FAILURE
            }
            .blocks_id()
        );
        assert!(
            StartupFailure {
                shutdown_failed: true,
                startup_succeeded: true,
                ..CLEAN_FAILURE
            }
            .blocks_id()
        );
        assert!(
            !StartupFailure {
                shutdown_failed: true,
                ..CLEAN_FAILURE
            }
            .blocks_id()
        );
    }

    #[test]
    fn blocked_create_failure_rejects_recreation_until_delete_succeeds() {
        let vmid = Ulid::generate();
        let mut blocked = BlockedVmIds::default();
        let unsafe_failure = StartupFailure {
            vmm_may_be_running: true,
            ..CLEAN_FAILURE
        };

        blocked.block_if(vmid, Arc::default(), CLEAN_FAILURE.blocks_id());
        assert_eq!(
            admit_create(blocked.contains(vmid), None, &manifest()),
            CreateAdmission::Proceed
        );

        blocked.block_if(vmid, Arc::default(), unsafe_failure.blocks_id());
        assert_eq!(
            admit_create(blocked.contains(vmid), None, &manifest()),
            CreateAdmission::Reject(CreateVMErrorKind::NothingStarted, BLOCKED_UNTIL_DELETE)
        );

        blocked.record_delete(vmid, &DeleteOutcome::Deleted, None);
        assert_eq!(
            admit_create(blocked.contains(vmid), None, &manifest()),
            CreateAdmission::Proceed
        );
    }

    #[test]
    fn delete_teardown_failure_blocks_with_the_removed_vms_cleanup_record() {
        let vmid = Ulid::generate();
        let cleanup = Arc::new(VMCleanupRecord::default());
        let mut blocked = BlockedVmIds::default();
        let failed = DeleteOutcome::TeardownFailed("VM teardown failed".to_owned());

        blocked.record_delete(vmid, &failed, None);
        assert!(!blocked.contains(vmid));

        blocked.record_delete(vmid, &failed, Some(Arc::clone(&cleanup)));
        assert!(Arc::ptr_eq(&blocked.get(vmid).unwrap(), &cleanup));
    }

    #[test]
    fn delete_failures_that_tear_nothing_down_leave_the_block_alone() {
        let vmid = Ulid::generate();
        for outcome in [
            DeleteOutcome::StopRequestFailed("actor unreachable".to_owned()),
            DeleteOutcome::CleanupRetryFailed("storage busy".to_owned()),
        ] {
            let (mut blocked, cleanup) = blocked_with(vmid);
            blocked.record_delete(vmid, &outcome, None);
            assert!(Arc::ptr_eq(&blocked.get(vmid).unwrap(), &cleanup));

            let mut unblocked = BlockedVmIds::default();
            unblocked.record_delete(vmid, &outcome, None);
            assert!(!unblocked.contains(vmid));
            assert!(outcome.reply().error.is_some());
        }
        assert!(DeleteOutcome::Deleted.reply().error.is_none());
    }

    #[tokio::test]
    async fn retrying_a_blocked_delete_refuses_while_the_old_vmm_may_be_running() {
        let directory =
            std::env::temp_dir().join(format!("odorobo-blocked-retry-{}", Ulid::generate()));
        let vsock_cids = VsockCidAllocator::new(directory.join("registry.json"));
        let vmid = Ulid::generate();
        let (mut blocked, cleanup) = blocked_with(vmid);
        cleanup.record_vmm(std::process::id());

        let outcome = retry_blocked_cleanup(vmid, blocked.get(vmid), &vsock_cids).await;
        assert!(matches!(outcome, DeleteOutcome::CleanupRetryFailed(_)));
        blocked.record_delete(vmid, &outcome, None);
        assert!(blocked.contains(vmid));
        assert!(!directory.exists());
    }

    #[tokio::test]
    async fn retrying_an_unblocked_delete_releases_the_stopped_vms_cid() {
        let directory =
            std::env::temp_dir().join(format!("odorobo-unblocked-retry-{}", Ulid::generate()));
        let vsock_cids = VsockCidAllocator::new(directory.join("registry.json"));
        let vmid = Ulid::generate();
        let reservation = vsock_cids.reserve(vmid, Some(42)).unwrap();
        vsock_cids
            .record_vmm_process_owned(vmid, reservation.token, u32::MAX)
            .unwrap();

        let outcome = retry_blocked_cleanup(vmid, None, &vsock_cids).await;
        assert!(matches!(outcome, DeleteOutcome::Deleted));
        assert_eq!(
            vsock_cids.reserve(Ulid::generate(), Some(42)).unwrap().cid,
            42
        );
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn in_flight_operations_get_a_clean_answer() {
        let requested = manifest();
        let mut conflicting = manifest();
        conflicting.desired.compute.vcpus = 2;
        let creating = PendingOperation::Create {
            config: Box::new(manifest()),
            waiters: Vec::new(),
        };

        assert_eq!(
            admit_create(false, Some(&creating), &requested),
            CreateAdmission::JoinInFlight
        );
        assert!(matches!(
            admit_create(false, Some(&creating), &conflicting),
            CreateAdmission::Reject(CreateVMErrorKind::ConflictsWithExistingVm, _)
        ));
        for other in [
            PendingOperation::Delete {
                waiters: Vec::new(),
            },
            PendingOperation::Receive { waiter: None },
            PendingOperation::Reap,
        ] {
            assert_eq!(
                admit_create(true, Some(&other), &requested),
                CreateAdmission::Reject(CreateVMErrorKind::NothingStarted, OPERATION_IN_PROGRESS)
            );
        }
    }
}
