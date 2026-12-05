//! Actor lifecycle implementation and public scheduler message handlers.

use std::ops::ControlFlow;
use std::time::Instant;

use ahash::AHashMap;
use kameo::prelude::*;
use libp2p::futures::TryStreamExt;
use stable_eyre::{Report, eyre::eyre};
use tracing::{info, warn};
use ulid::Ulid;

use crate::actors::agent_actor::AgentActor;
use crate::ch_driver::actor::VMActor;
use crate::messages::vm::{
    AgentListVMs, AgentListVMsReply, CreateVM, CreateVMReply, DeleteVM, DeleteVMReply,
    GetConsoleHistory, GetConsoleHistoryReply, GetVMInfo, GetVMInfoReply, SendConsoleInput,
    SendConsoleInputReply, ShutdownVM, ShutdownVMReply,
};
use crate::messages::{Ping, Pong};
use crate::utils::actor_names::{AGENT, vm_actor_id};

use super::{
    CachedActorKind, CreateDispatchOutcome, DeleteAttempt, SchedulerActor, VmDeleteOwner,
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
/// A successful reply confirms agent acceptance, not observed VM execution. A failed
/// request is rolled back only when discovery cannot find a VM actor, preserving state
/// for eventual reconciliation when the request result was lost or delayed.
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
        let agent_id = target_agent.id();
        self.remember_agent_ref(&target_agent);
        self.reserve_create(msg.vmid, msg.config.clone(), agent_id);

        match target_agent.ask(&msg).await {
            Ok(CreateVMReply {
                config,
                actor_id,
                error: None,
            }) => {
                self.mark_delete_owner_seen(VmDeleteOwner::agent(agent_id));
                let vm_actor = actor_id
                    .as_deref()
                    .and_then(|bytes| ActorId::from_bytes(bytes).ok());
                self.record_create_dispatch(
                    msg.vmid,
                    agent_id,
                    CreateDispatchOutcome::Accepted { vm_actor },
                );
                if let Some(effective_config) = &config {
                    self.vm_effective_manifests
                        .insert(msg.vmid, effective_config.clone());
                }
                Ok(CreateVMReply {
                    config,
                    actor_id,
                    error: None,
                })
            }
            Ok(CreateVMReply {
                actor_id,
                error: Some(error),
                ..
            }) => {
                self.mark_delete_owner_seen(VmDeleteOwner::agent(agent_id));
                self.record_create_dispatch(msg.vmid, agent_id, CreateDispatchOutcome::Rejected);
                let rejected_actor_id = actor_id
                    .as_deref()
                    .and_then(|bytes| ActorId::from_bytes(bytes).ok());
                self.settle_rejected_create(&target_agent, msg.vmid, rejected_actor_id)
                    .await;
                Err(eyre!("agent failed to create VM: {error}"))
            }
            Err(error) => {
                self.record_create_dispatch(
                    msg.vmid,
                    agent_id,
                    CreateDispatchOutcome::OutcomeUnknown,
                );
                Err(eyre!(error.to_string()))
            }
        }
    }
}

impl SchedulerActor {
    async fn settle_rejected_create(
        &mut self,
        agent: &RemoteActorRef<AgentActor>,
        vmid: Ulid,
        rejected_actor_id: Option<ActorId>,
    ) {
        let agent_owner = VmDeleteOwner::agent(agent.id());
        match RemoteActorRef::<VMActor>::lookup(vm_actor_id(vmid)).await {
            Ok(None) => {
                Self::rollback_failed_create(
                    vmid,
                    false,
                    rejected_actor_id,
                    &mut self.vm_actorid_ulid_map,
                    &mut self.vm_manifests,
                    &mut self.vm_effective_manifests,
                    &mut self.vm_placements,
                    &mut self.vm_data_cache,
                );
                let cleanup_confirmed = matches!(
                    agent.ask(&DeleteVM { vmid }).await,
                    Ok(DeleteVMReply { error: None })
                );
                self.settle_failed_create_cleanup(vmid, agent_owner, cleanup_confirmed);
            }
            Ok(Some(vm)) => self.remember_vm_delete_owner(vmid, VmDeleteOwner::vm(vm.id())),
            Err(error) => {
                warn!(?error, %vmid, "could not check for a VM actor after a rejected create");
                self.remember_vm_delete_owner(vmid, agent_owner);
            }
        }
    }

    async fn attempt_vm_delete(
        &mut self,
        msg: &DeleteVM,
        owner: VmDeleteOwner,
        candidates: Vec<RemoteActorRef<AgentActor>>,
    ) -> DeleteAttempt {
        let mut errors = Vec::new();
        for agent in candidates {
            match agent.ask(msg).await {
                Ok(reply) => {
                    self.mark_delete_owner_seen(owner);
                    match reply.error {
                        None => return DeleteAttempt::Confirmed,
                        Some(error) => errors.push(error),
                    }
                }
                Err(error) => errors.push(error.to_string()),
            }
        }
        if errors.is_empty() {
            DeleteAttempt::Failed("missing agent for known VM owner".to_owned())
        } else {
            DeleteAttempt::Failed(errors.join("; "))
        }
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

        let mut failures = Vec::new();
        for (owner, candidates) in attempts {
            let attempt = self
                .attempt_vm_delete(&msg, owner, candidates.into_values().collect())
                .await;
            if let DeleteAttempt::Failed(error) = &attempt {
                failures.push(format!("{owner:?}: {error}"));
            }
            self.record_delete_attempt(msg.vmid, owner, &attempt);
        }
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
