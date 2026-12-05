//! Actor lifecycle implementation and public scheduler message handlers.

use std::ops::ControlFlow;
use std::time::Instant;

use ahash::AHashMap;
use futures_util::future::join_all;
use kameo::prelude::*;
use libp2p::futures::TryStreamExt;
use stable_eyre::{Report, eyre::eyre};
use tracing::{info, warn};
use ulid::Ulid;

use crate::actors::agent_actor::AgentActor;
use crate::ch_driver::actor::VMActor;
use crate::messages::vm::{
    AgentListVMs, AgentListVMsReply, CreateVM, CreateVMErrorKind, CreateVMReply, DeleteVM,
    DeleteVMReply, GetConsoleHistory, GetConsoleHistoryReply, GetVMInfo, GetVMInfoReply,
    SendConsoleInput, SendConsoleInputReply, ShutdownVM, ShutdownVMReply,
};
use crate::messages::{Ping, Pong};
use crate::utils::actor_names::{AGENT, vm_actor_id};

use super::{
    CachedActorKind, CreateAttempt, CreateDispatchOutcome, CreateReservation, DeleteAttempt,
    OwnerDeleteResult, RejectedCreateSettlement, SchedulerActor, VmDeleteOwner, VmLookup,
    VmTombstone,
};

/// Owns scheduler initialization and cleanup for linked remote actors.
///
/// Losing an agent removes its placements. Losing a VM removes only its actor
/// cache entry unless no discovered actor or placeholder remains for that VM.
impl Actor for SchedulerActor {
    type Args = ();
    type Error = Report;

    async fn on_start(_state: Self::Args, actor_ref: ActorRef<Self>) -> Result<Self, Self::Error> {
        let peer_id = *actor_ref.id().peer_id().unwrap();

        info!(?peer_id, "Scheduler Actor started!");

        let mut scheduler_actor = Self {
            agent_data_cache: AHashMap::new(),
            agent_keepalive_tasks: AHashMap::new(),
            vm_actorid_ulid_map: AHashMap::new(),
            vm_manifests: AHashMap::new(),
            vm_effective_manifests: AHashMap::new(),
            vm_tombstones: AHashMap::new(),
            known_agent_refs: AHashMap::new(),
            delete_owner_last_seen: AHashMap::new(),
            vm_delete_targets: AHashMap::new(),
            vm_placements: AHashMap::new(),
            vm_data_cache: AHashMap::new(),
            vm_keepalive_tasks: AHashMap::new(),
            pending_resources_cache: None,
            agent_vm_index: AHashMap::new(),
            actor_kinds: AHashMap::new(),
            cache_actor_finder: None,
        };

        scheduler_actor.start_actor_finder(actor_ref);

        Ok(scheduler_actor)
    }

    async fn on_link_died(
        &mut self,
        actor_ref: WeakActorRef<Self>,
        id: ActorId,
        reason: ActorStopReason,
    ) -> Result<ControlFlow<ActorStopReason>, Self::Error> {
        warn!(?id, ?reason, "Linked actor died");

        // check that scheduler actor is still alive.
        let Some(_) = actor_ref.upgrade() else {
            return Ok(ControlFlow::Break(ActorStopReason::Killed));
        };

        match self.actor_kinds.remove(&id) {
            Some(CachedActorKind::Agent) => self.cleanup_agent_actor(id),
            Some(CachedActorKind::Vm) => self.cleanup_vm_actor(id),
            None => {}
        }

        Ok(ControlFlow::Continue(()))
    }
}
/// Optimistically reserves a placement, then forwards VM creation to the chosen agent.
///
/// A successful reply confirms agent acceptance, not observed VM execution. A rejection
/// rolls back only this request's reservation. Startup failures are also checked for a
/// leftover VM actor, and a lost or delayed reply keeps the agent as a possible owner.
impl Message<CreateVM> for SchedulerActor {
    type Reply = Result<CreateVMReply, Report>;

    async fn handle(
        &mut self,
        msg: CreateVM,
        _ctx: &mut Context<Self, Self::Reply>,
    ) -> Self::Reply {
        if let Some(reply) = self.admit_create(msg.vmid, &msg.config)? {
            return Ok(reply);
        }

        let target_agent = self.schedule_agent(&msg)?;
        self.remember_agent_ref(&target_agent);
        let reservation = self.reserve_create(msg.vmid, msg.config.clone(), target_agent.id());
        let attempt = attempt_create(&target_agent, &msg).await;
        self.settle_create_attempt(&reservation, attempt)
    }
}

pub(super) async fn attempt_create(
    agent: &RemoteActorRef<AgentActor>,
    msg: &CreateVM,
) -> CreateAttempt {
    match agent.ask(msg).await {
        Ok(CreateVMReply {
            error: Some(error),
            error_kind,
            ..
        }) => CreateAttempt::Rejected {
            error,
            settlement: probe_rejected_create(agent, msg.vmid, error_kind).await,
        },
        Ok(reply) => CreateAttempt::Accepted(Box::new(reply)),
        Err(error) => CreateAttempt::OutcomeUnknown(error.to_string()),
    }
}

async fn probe_rejected_create(
    agent: &RemoteActorRef<AgentActor>,
    vmid: Ulid,
    kind: Option<CreateVMErrorKind>,
) -> RejectedCreateSettlement {
    if !rejected_create_needs_lookup(kind) {
        return RejectedCreateSettlement::RollbackReservation;
    }
    let lookup = match RemoteActorRef::<VMActor>::lookup(vm_actor_id(vmid)).await {
        Ok(Some(vm)) => VmLookup::Found(vm.id()),
        Ok(None) => VmLookup::Missing,
        Err(error) => {
            warn!(?error, %vmid, "could not check for a VM actor after a rejected create");
            VmLookup::Failed
        }
    };
    let cleanup_confirmed = if rejected_create_sends_cleanup(kind, lookup) {
        Some(matches!(
            agent.ask(&DeleteVM { vmid }).await,
            Ok(DeleteVMReply { error: None })
        ))
    } else {
        None
    };
    rejected_create_settlement(kind, lookup, cleanup_confirmed)
}

pub(super) const fn rejected_create_needs_lookup(kind: Option<CreateVMErrorKind>) -> bool {
    !matches!(
        kind,
        Some(CreateVMErrorKind::NothingStarted | CreateVMErrorKind::ConflictsWithExistingVm)
    )
}

pub(super) fn rejected_create_sends_cleanup(
    kind: Option<CreateVMErrorKind>,
    lookup: VmLookup,
) -> bool {
    kind == Some(CreateVMErrorKind::StartupFailed) && lookup == VmLookup::Missing
}

pub(super) fn rejected_create_settlement(
    kind: Option<CreateVMErrorKind>,
    lookup: VmLookup,
    cleanup_confirmed: Option<bool>,
) -> RejectedCreateSettlement {
    if !rejected_create_needs_lookup(kind) {
        return RejectedCreateSettlement::RollbackReservation;
    }
    match lookup {
        VmLookup::Found(vm) => RejectedCreateSettlement::KeepVmOwner(vm),
        VmLookup::Failed => RejectedCreateSettlement::KeepAgentOwner,
        VmLookup::Missing => RejectedCreateSettlement::RollbackAndAwaitCleanup {
            cleanup_confirmed: cleanup_confirmed.unwrap_or(false),
        },
    }
}

async fn attempt_vm_delete(
    msg: &DeleteVM,
    owner: VmDeleteOwner,
    candidates: Vec<RemoteActorRef<AgentActor>>,
) -> OwnerDeleteResult {
    let mut errors = Vec::new();
    let mut responded = false;
    for agent in candidates {
        match agent.ask(msg).await {
            Ok(reply) => {
                responded = true;
                match reply.error {
                    None => {
                        return OwnerDeleteResult {
                            owner,
                            attempt: DeleteAttempt::Confirmed,
                            responded,
                        };
                    }
                    Some(error) => errors.push(error),
                }
            }
            Err(error) => errors.push(error.to_string()),
        }
    }
    let attempt = if errors.is_empty() {
        DeleteAttempt::Failed("missing agent for known VM owner".to_owned())
    } else {
        DeleteAttempt::Failed(errors.join("; "))
    };
    OwnerDeleteResult {
        owner,
        attempt,
        responded,
    }
}

impl SchedulerActor {
    pub(super) fn settle_create_attempt(
        &mut self,
        reservation: &CreateReservation,
        attempt: CreateAttempt,
    ) -> Result<CreateVMReply, Report> {
        let vmid = reservation.vmid;
        let agent_id = reservation.agent_id;
        match attempt {
            CreateAttempt::Accepted(reply) => {
                let CreateVMReply {
                    config, actor_id, ..
                } = *reply;
                self.mark_delete_owner_seen(VmDeleteOwner::agent(agent_id));
                let vm_actor = actor_id
                    .as_deref()
                    .and_then(|bytes| ActorId::from_bytes(bytes).ok());
                if self.vm_tombstones.contains_key(&vmid) {
                    self.track_reported_vm_owner(vmid, VmDeleteOwner::agent(agent_id));
                    if let Some(vm_actor) = vm_actor {
                        self.track_reported_vm_owner(vmid, VmDeleteOwner::vm(vm_actor));
                    }
                } else {
                    self.record_create_dispatch(
                        vmid,
                        agent_id,
                        CreateDispatchOutcome::Accepted { vm_actor },
                    );
                    if let Some(effective_config) = &config {
                        self.vm_effective_manifests
                            .insert(vmid, effective_config.clone());
                    }
                }
                Ok(CreateVMReply {
                    config,
                    actor_id,
                    error: None,
                    error_kind: None,
                })
            }
            CreateAttempt::Rejected { error, settlement } => {
                self.mark_delete_owner_seen(VmDeleteOwner::agent(agent_id));
                self.apply_rejected_create(reservation, settlement);
                Err(eyre!("agent failed to create VM: {error}"))
            }
            CreateAttempt::OutcomeUnknown(error) => {
                self.record_create_dispatch(vmid, agent_id, CreateDispatchOutcome::OutcomeUnknown);
                Err(eyre!(error))
            }
        }
    }

    pub(super) fn apply_rejected_create(
        &mut self,
        reservation: &CreateReservation,
        settlement: RejectedCreateSettlement,
    ) {
        let vmid = reservation.vmid;
        let agent_owner = VmDeleteOwner::agent(reservation.agent_id);
        match settlement {
            RejectedCreateSettlement::RollbackReservation => {
                self.rollback_create_reservation(reservation);
            }
            RejectedCreateSettlement::KeepVmOwner(vm) => {
                self.track_reported_vm_owner(vmid, VmDeleteOwner::vm(vm));
            }
            RejectedCreateSettlement::KeepAgentOwner => {
                self.track_reported_vm_owner(vmid, agent_owner);
            }
            RejectedCreateSettlement::RollbackAndAwaitCleanup { cleanup_confirmed } => {
                self.rollback_create_reservation(reservation);
                self.settle_failed_create_cleanup(vmid, agent_owner, cleanup_confirmed);
            }
        }
    }

    pub(super) fn record_delete_results(
        &mut self,
        vmid: Ulid,
        results: Vec<OwnerDeleteResult>,
    ) -> Vec<String> {
        let mut failures = Vec::new();
        for result in results {
            if result.responded {
                self.mark_delete_owner_seen(result.owner);
            }
            if let DeleteAttempt::Failed(error) = &result.attempt {
                failures.push(format!("{:?}: {error}", result.owner));
            }
            self.record_delete_attempt(vmid, result.owner, &result.attempt);
        }
        failures
    }
}

impl Message<GetConsoleHistory> for SchedulerActor {
    type Reply = Result<GetConsoleHistoryReply, Report>;

    async fn handle(
        &mut self,
        msg: GetConsoleHistory,
        _ctx: &mut Context<Self, Self::Reply>,
    ) -> Self::Reply {
        let vm = RemoteActorRef::<VMActor>::lookup(vm_actor_id(msg.vmid)).await?;
        tracing::trace!(?vm, vmid = %msg.vmid, "GetConsoleHistory");
        if let Some(vm) = vm {
            Ok(vm.ask(&msg).await?)
        } else {
            Err(eyre!("VM not found"))
        }
    }
}

impl Message<SendConsoleInput> for SchedulerActor {
    type Reply = Result<SendConsoleInputReply, Report>;

    async fn handle(
        &mut self,
        msg: SendConsoleInput,
        _ctx: &mut Context<Self, Self::Reply>,
    ) -> Self::Reply {
        let vm = RemoteActorRef::<VMActor>::lookup(vm_actor_id(msg.vmid)).await?;
        tracing::trace!(
            ?vm,
            vmid = %msg.vmid,
            bytes = msg.input.len(),
            "SendConsoleInput"
        );
        if let Some(vm) = vm {
            Ok(vm.ask(&msg).await?)
        } else {
            Err(eyre!("VM not found"))
        }
    }
}

/// Looks up a VM actor, forwards deletion, and removes desired intent.
impl Message<DeleteVM> for SchedulerActor {
    type Reply = Result<DeleteVMReply, Report>;

    async fn handle(
        &mut self,
        msg: DeleteVM,
        _ctx: &mut Context<Self, Self::Reply>,
    ) -> Self::Reply {
        let already_deleted = self.begin_vm_delete(msg.vmid);
        let mut vms = RemoteActorRef::<VMActor>::lookup_all(vm_actor_id(msg.vmid));
        while let Some(vm) = vms.try_next().await? {
            let owner = VmDeleteOwner::vm(vm.id());
            self.mark_delete_owner_seen(owner);
            self.remember_vm_delete_owner(msg.vmid, owner);
        }
        let forgotten = self.forget_departed_delete_owners(Instant::now());
        if forgotten.contains(&msg.vmid)
            || (already_deleted && !self.vm_delete_targets.contains_key(&msg.vmid))
        {
            self.vm_tombstones.insert(msg.vmid, VmTombstone::Deleted);
            return Ok(DeleteVMReply { error: None });
        }
        let mut discovered = RemoteActorRef::<AgentActor>::lookup_all(AGENT);
        let mut available = AHashMap::new();
        while let Some(agent) = discovered.try_next().await? {
            available.insert(agent.id(), agent.clone());
            self.remember_agent_ref(&agent);
        }
        let mut attempts: AHashMap<VmDeleteOwner, AHashMap<ActorId, _>> = AHashMap::new();
        if self
            .vm_delete_targets
            .get(&msg.vmid)
            .is_none_or(|targets| targets.is_empty())
        {
            available.extend(
                self.agent_data_cache
                    .values()
                    .map(|agent| (agent.actor_ref.id(), agent.actor_ref.clone())),
            );
            for (id, agent) in &available {
                attempts
                    .entry(VmDeleteOwner::agent(*id))
                    .or_default()
                    .insert(*id, agent.clone());
            }
        } else {
            let unconfirmed = self
                .vm_delete_targets
                .get(&msg.vmid)
                .into_iter()
                .flatten()
                .filter(|(_, target)| !target.confirmed);
            for (owner, target) in unconfirmed {
                let candidates = attempts.entry(*owner).or_default();
                candidates.extend(
                    available
                        .iter()
                        .filter(|(id, _)| owner.matches_agent(**id))
                        .map(|(id, agent)| (*id, agent.clone())),
                );
                if let Some(agent) = target
                    .actor_ref
                    .clone()
                    .filter(|agent| owner.matches_agent(agent.id()))
                {
                    candidates.entry(agent.id()).or_insert(agent);
                }
            }
        }
        if attempts.is_empty() {
            return if self.finish_vm_delete(msg.vmid) {
                Ok(DeleteVMReply { error: None })
            } else {
                Err(eyre!("no agents can confirm VM teardown and CID release"))
            };
        }

        let results = join_all(attempts.into_iter().map(|(owner, candidates)| {
            attempt_vm_delete(&msg, owner, candidates.into_values().collect())
        }))
        .await;
        let failures = self.record_delete_results(msg.vmid, results);
        if failures.is_empty() && self.finish_vm_delete(msg.vmid) {
            Ok(DeleteVMReply { error: None })
        } else {
            Err(eyre!(
                "failed to release VM CID on one or more agents: {}",
                failures.join("; ")
            ))
        }
    }
}

/// Looks up a VM actor, forwards shutdown, and suppresses automatic recreation.
impl Message<ShutdownVM> for SchedulerActor {
    type Reply = Result<ShutdownVMReply, Report>;

    async fn handle(
        &mut self,
        msg: ShutdownVM,
        _ctx: &mut Context<Self, Self::Reply>,
    ) -> Self::Reply {
        let vm = RemoteActorRef::<VMActor>::lookup(vm_actor_id(msg.vmid)).await?;
        tracing::trace!(?vm, "ShutdownVM");
        if let Some(vm) = vm {
            vm.tell(&msg).send()?;
            self.remember_vm_delete_owner(msg.vmid, VmDeleteOwner::vm(vm.id()));
            self.remove_vm_intent(msg.vmid);
            Ok(ShutdownVMReply)
        } else {
            Err(eyre!("VM not found"))
        }
    }
}

/// Looks up a VM actor and forwards an info request.
impl Message<GetVMInfo> for SchedulerActor {
    type Reply = Result<GetVMInfoReply, Report>;

    async fn handle(
        &mut self,
        msg: GetVMInfo,
        _ctx: &mut Context<Self, Self::Reply>,
    ) -> Self::Reply {
        let vmid = msg.vmid.ok_or_else(|| eyre!("VM ID is required"))?;
        let vm = RemoteActorRef::<VMActor>::lookup(vm_actor_id(vmid)).await?;

        let Some(vm) = vm else {
            return Ok(GetVMInfoReply { vmid, config: None });
        };

        Ok(vm.ask(&msg).await?)
    }
}

/// Returns the concatenated VM IDs from cached agent status snapshots.
///
/// This is a potentially stale, non-deduplicated observation rather than an
/// authoritative inventory; it performs neither polling nor direct VM-actor queries.
impl Message<AgentListVMs> for SchedulerActor {
    type Reply = Result<AgentListVMsReply, Report>;

    async fn handle(
        &mut self,
        _msg: AgentListVMs,
        _ctx: &mut Context<Self, Self::Reply>,
    ) -> Self::Reply {
        let total_vms = self
            .agent_data_cache
            .values()
            .map(|agent| agent.data.vms.len())
            .sum();
        let mut vms = Vec::with_capacity(total_vms);

        for agent in self.agent_data_cache.values() {
            vms.extend_from_slice(agent.data.vms.as_slice());
        }

        Ok(AgentListVMsReply { vms })
    }
}

/// Provides scheduler actor liveness only; it does not imply cache freshness or readiness.
impl Message<Ping> for SchedulerActor {
    type Reply = Pong;

    async fn handle(&mut self, _msg: Ping, _ctx: &mut Context<Self, Self::Reply>) -> Self::Reply {
        Pong
    }
}

#[cfg(test)]
mod create_intent_tests {
    use crate::manifest::{VmManifest, same_create_intent};

    fn vsock_manifest() -> VmManifest {
        serde_json::from_str(include_str!(
            "../../../../docs/fixtures/manifest/vsock.json"
        ))
        .expect("vsock fixture parses")
    }

    #[test]
    fn automatic_and_explicit_cids_are_different_create_intents() {
        let mut automatic = vsock_manifest();
        automatic.desired.vsock.as_mut().unwrap().guest_cid = None;
        let explicit = vsock_manifest();
        assert!(!same_create_intent(&explicit, &automatic));
        assert!(!same_create_intent(&automatic, &explicit));
    }

    #[test]
    fn automatically_assigned_observed_cid_does_not_change_create_intent() {
        let mut effective = vsock_manifest();
        effective.desired.vsock.as_mut().unwrap().guest_cid = None;
        effective.observed = Some(crate::manifest::ObservedState {
            vsock_guest_cid: Some(42),
            ..Default::default()
        });
        let mut requested = effective.clone();
        requested.observed = None;

        assert!(same_create_intent(&effective, &requested));
    }

    #[test]
    fn requested_cid_or_other_manifest_changes_still_conflict() {
        let existing = vsock_manifest();
        let mut different_cid = vsock_manifest();
        different_cid.desired.vsock.as_mut().unwrap().guest_cid = Some(43);
        assert!(!same_create_intent(&existing, &different_cid));

        let mut different_compute = vsock_manifest();
        different_compute.desired.compute.vcpus = 8;
        assert!(!same_create_intent(&existing, &different_compute));
    }
}
