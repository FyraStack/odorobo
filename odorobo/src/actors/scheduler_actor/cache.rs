//! Cache maintenance, placement reconciliation, and actor cleanup.

use std::time::{Duration, Instant};

use crate::messages::agent::AgentStatus;
use ahash::{AHashMap, AHashSet};
use kameo::prelude::*;
use stable_eyre::{Report, eyre::eyre};
use tracing::{trace, warn};
use ulid::Ulid;

use crate::actors::agent_actor::AgentActor;
use crate::manifest::{VmManifest, same_create_intent};
use crate::messages::vm::CreateVMReply;

use super::{
    CachedVMActor, CreateDispatchOutcome, CreateReservation, DeleteAttempt, SchedulerActor,
    VmDeleteOwner, VmDeleteTarget, VmLifecycle, VmPlacement, VmTombstone,
};

// Pending creates are given time to appear in an agent status update.
const UNRESOLVED_VM_CACHE_TIMEOUT: Duration = Duration::from_secs(120);
// Previously observed VMs are expired promptly when repeated status updates omit them.
const UNCONFIRMED_RUNNING_PLACEMENT_TIMEOUT: Duration = Duration::from_secs(30);
// a peer we haven't heard from in this long gets dropped from pending deletes so they can finish.
// it might still be running the VM, which is why forgetting it logs a warning
pub(super) const DEPARTED_DELETE_OWNER_GRACE: Duration = Duration::from_secs(300);

impl SchedulerActor {
    /// Releases excess allocation once an entry list no longer represents migration.
    pub(super) fn shrink_non_migrating_entries<T>(entries: &mut Vec<T>) {
        if entries.len() <= 1 && entries.capacity() >= 4 {
            entries.shrink_to_fit();
        }
    }

    /// Replaces a matching discovered VM entry, fulfills one unresolved placeholder,
    /// or records an additional entry for a concurrent migration placement.
    ///
    /// Matching is ordered by actor ID, then the first `None` placeholder, then
    /// append. Placement and cache vectors are not positionally correlated.
    pub(super) fn update_cached_vm_entry(
        entries: &mut Vec<CachedVMActor>,
        actor_id: ActorId,
        cached_vm: CachedVMActor,
    ) {
        if let Some(entry) = entries.iter_mut().find(|entry| {
            entry
                .actor_ref
                .as_ref()
                .is_some_and(|actor| actor.id() == actor_id)
        }) {
            *entry = cached_vm;
        } else if let Some(entry) = entries.iter_mut().find(|entry| entry.actor_ref.is_none()) {
            *entry = cached_vm;
        } else {
            entries.push(cached_vm);
        }
        Self::shrink_non_migrating_entries(entries);
    }

    /// Expires pending placements that were never confirmed by agent status.
    ///
    /// Pending entries expire after two minutes. The five-second discovery loop
    /// triggers this maintenance. Expiry removes only the unconfirmed placement:
    /// the manifest remains scheduler intent, allowing periodic reconciliation to
    /// dispatch a replacement create request.
    pub(super) fn cleanup_unresolved_vm_cache(
        placements: &mut AHashMap<Ulid, Vec<VmPlacement>>,
        data_cache: &mut AHashMap<Ulid, Vec<CachedVMActor>>,
    ) {
        let now = Instant::now();
        let discovered_vmids: AHashSet<_> = data_cache
            .iter()
            .filter_map(|(vmid, entries)| {
                entries
                    .iter()
                    .any(|entry| entry.actor_ref.is_some())
                    .then_some(*vmid)
            })
            .collect();
        let empty_vmids: Vec<_> = placements
            .iter_mut()
            .filter_map(|(vmid, entries)| {
                entries.retain(|entry| {
                    entry.lifecycle != VmLifecycle::Pending
                        || discovered_vmids.contains(vmid)
                        || now.duration_since(entry.created_at) < UNRESOLVED_VM_CACHE_TIMEOUT
                });
                Self::shrink_non_migrating_entries(entries);
                entries.is_empty().then_some(*vmid)
            })
            .collect();

        for vmid in empty_vmids {
            if data_cache
                .get(&vmid)
                .is_some_and(|entries| entries.iter().all(|entry| entry.actor_ref.is_none()))
            {
                data_cache.remove(&vmid);
            }
        }

        // Keep manifests and empty placement entries: they represent desired VM
        // state and are consumed by `ReconcileVmPlacements`.
    }

    /// Returns every VM that could be on an agent, deduplicating each source in
    /// constant expected time.
    ///
    /// The union includes current status, the status-derived index, and desired
    /// placements to avoid affinity decisions missing in-flight changes. Output is
    /// observation-first, then hash-map iteration order; callers must not rely on it.
    pub(super) fn placement_vm_ids(
        placements: &AHashMap<Ulid, Vec<VmPlacement>>,
        indexed: Option<&AHashSet<Ulid>>,
        agent_id: ActorId,
        observed: &[Ulid],
    ) -> Vec<Ulid> {
        let indexed_len = indexed.map_or(0, |index| index.len());
        let mut vmids = Vec::with_capacity(observed.len().max(indexed_len));
        let mut seen = AHashSet::with_capacity(observed.len().saturating_add(indexed_len));

        for vmid in observed {
            if seen.insert(*vmid) {
                vmids.push(*vmid);
            }
        }
        if let Some(indexed) = indexed {
            for vmid in indexed {
                if seen.insert(*vmid) {
                    vmids.push(*vmid);
                }
            }
        }
        for vmid in placements.iter().filter_map(|(vmid, entries)| {
            entries
                .iter()
                .any(|entry| entry.agent_id == agent_id)
                .then_some(vmid)
        }) {
            if seen.insert(*vmid) {
                vmids.push(*vmid);
            }
        }
        vmids
    }

    /// Removes all scheduler state correlated with a VM identifier.
    pub(super) fn remove_vm_state(
        vmid: Ulid,
        manifests: &mut AHashMap<Ulid, VmManifest>,
        effective_manifests: &mut AHashMap<Ulid, VmManifest>,
        placements: &mut AHashMap<Ulid, Vec<VmPlacement>>,
        data_cache: &mut AHashMap<Ulid, Vec<CachedVMActor>>,
    ) {
        manifests.remove(&vmid);
        effective_manifests.remove(&vmid);
        placements.remove(&vmid);
        data_cache.remove(&vmid);
    }

    pub(super) fn remember_vm_delete_owner(&mut self, vmid: Ulid, owner: VmDeleteOwner) {
        let agent = self.known_agent_refs.get(&owner).cloned();
        let target = self
            .vm_delete_targets
            .entry(vmid)
            .or_default()
            .entry(owner)
            .or_insert_with(|| VmDeleteTarget {
                actor_ref: None,
                confirmed: false,
                recorded_at: Instant::now(),
            });
        if target.actor_ref.is_none() {
            target.actor_ref = agent;
        }
    }

    pub(super) fn track_reported_vm_owner(&mut self, vmid: Ulid, owner: VmDeleteOwner) {
        let delete_finished = self.vm_tombstones.get(&vmid) == Some(&VmTombstone::Deleted)
            && !self.vm_delete_targets.contains_key(&vmid);
        if delete_finished {
            warn!(vm_id = %vmid, ?owner, "deleted VM was reported again, reopening its delete");
            self.vm_tombstones
                .insert(vmid, VmTombstone::DeleteCleanupPending);
        }
        self.remember_vm_delete_owner(vmid, owner);
    }

    pub(super) fn remember_agent_ref(&mut self, agent: &RemoteActorRef<AgentActor>) {
        let owner = VmDeleteOwner::agent(agent.id());
        if self
            .known_agent_refs
            .get(&owner)
            .is_some_and(|known| known.id() == agent.id())
        {
            return;
        }
        self.known_agent_refs.insert(owner, agent.clone());
        for targets in self.vm_delete_targets.values_mut() {
            if let Some(target) = targets.get_mut(&owner) {
                target.actor_ref = Some(agent.clone());
            }
        }
    }

    pub(super) fn capture_vm_delete_owners(&mut self, vmid: Ulid) {
        if self.vm_tombstones.contains_key(&vmid) {
            return;
        }
        let mut owners = AHashSet::new();
        if let Some(placements) = self.vm_placements.get(&vmid) {
            owners.extend(
                placements
                    .iter()
                    .map(|entry| VmDeleteOwner::agent(entry.agent_id)),
            );
        }
        owners.extend(
            self.vm_actorid_ulid_map
                .iter()
                .filter(|(_, mapped)| **mapped == vmid)
                .map(|(actor_id, _)| VmDeleteOwner::vm(*actor_id)),
        );
        if let Some(entries) = self.vm_data_cache.get(&vmid) {
            owners.extend(entries.iter().filter_map(|entry| {
                entry
                    .actor_ref
                    .as_ref()
                    .map(|actor| VmDeleteOwner::vm(actor.id()))
            }));
        }
        owners.extend(
            self.agent_vm_index
                .iter()
                .filter(|(_, vms)| vms.contains(&vmid))
                .map(|(agent_id, _)| VmDeleteOwner::agent(*agent_id)),
        );
        for agent in self.agent_data_cache.values() {
            if agent.data.vms.contains(&vmid) {
                owners.insert(VmDeleteOwner::agent(agent.actor_ref.id()));
            }
            self.known_agent_refs
                .entry(VmDeleteOwner::agent(agent.actor_ref.id()))
                .or_insert_with(|| agent.actor_ref.clone());
        }
        for owner in owners {
            self.remember_vm_delete_owner(vmid, owner);
        }
    }

    pub(super) fn create_is_confirmed(&self, vmid: Ulid) -> bool {
        self.vm_effective_manifests.contains_key(&vmid)
            || self
                .vm_actorid_ulid_map
                .values()
                .any(|mapped| *mapped == vmid)
            || self
                .vm_data_cache
                .get(&vmid)
                .is_some_and(|entries| entries.iter().any(|entry| entry.actor_ref.is_some()))
            || self.vm_placements.get(&vmid).is_some_and(|entries| {
                entries
                    .iter()
                    .any(|entry| entry.lifecycle == VmLifecycle::Running)
            })
    }

    pub(super) fn admit_create(
        &self,
        vmid: Ulid,
        config: &VmManifest,
    ) -> Result<Option<CreateVMReply>, Report> {
        if self.vm_tombstones.get(&vmid) == Some(&VmTombstone::DeleteCleanupPending) {
            return Err(eyre!(
                "VM deletion cleanup is pending; retry deletion before recreating it"
            ));
        }
        let Some(existing) = self.vm_manifests.get(&vmid) else {
            return Ok(None);
        };
        let effective = self.vm_effective_manifests.get(&vmid);
        let matches_intent = same_create_intent(existing, config)
            || effective.is_some_and(|effective| same_create_intent(effective, config));
        if !matches_intent {
            return Err(eyre!("conflicting create request for existing VM ID"));
        }
        if !self.create_is_confirmed(vmid) {
            return Err(eyre!(
                "create outcome is unknown; VM creation is pending agent acceptance or discovery"
            ));
        }
        let actor_id = self
            .vm_actorid_ulid_map
            .iter()
            .find_map(|(actor_id, mapped)| (*mapped == vmid).then(|| actor_id.to_bytes()));
        Ok(Some(CreateVMReply {
            config: Some(effective.unwrap_or(existing).clone()),
            actor_id,
            error: None,
            error_kind: None,
        }))
    }

    pub(super) fn reserve_create(
        &mut self,
        vmid: Ulid,
        config: VmManifest,
        agent_id: ActorId,
    ) -> CreateReservation {
        let reserved_at = Instant::now();
        let previous_tombstone = self.vm_tombstones.remove(&vmid);
        let previous_manifest = self.vm_manifests.insert(vmid, config);
        self.vm_placements
            .entry(vmid)
            .or_default()
            .push(VmPlacement {
                agent_id,
                lifecycle: VmLifecycle::Pending,
                created_at: reserved_at,
                last_confirmed_at: None,
            });
        self.vm_data_cache
            .entry(vmid)
            .or_default()
            .push(CachedVMActor { actor_ref: None });
        self.invalidate_pending_resources();
        CreateReservation {
            vmid,
            agent_id,
            reserved_at,
            previous_manifest,
            previous_tombstone,
        }
    }

    pub(super) fn rollback_create_reservation(&mut self, reservation: &CreateReservation) {
        let vmid = reservation.vmid;
        let removed_placement = self.vm_placements.get_mut(&vmid).is_some_and(|entries| {
            let reserved = entries.iter().position(|entry| {
                entry.agent_id == reservation.agent_id
                    && entry.lifecycle == VmLifecycle::Pending
                    && entry.created_at == reservation.reserved_at
            });
            if let Some(index) = reserved {
                entries.remove(index);
                Self::shrink_non_migrating_entries(entries);
            }
            reserved.is_some()
        });
        if removed_placement && let Some(entries) = self.vm_data_cache.get_mut(&vmid) {
            if let Some(index) = entries.iter().position(|entry| entry.actor_ref.is_none()) {
                entries.remove(index);
            }
            if entries.is_empty() {
                self.vm_data_cache.remove(&vmid);
            }
        }
        self.invalidate_pending_resources();

        // a delete that landed while the create was in flight owns this VM's state now
        if self.vm_tombstones.contains_key(&vmid) {
            return;
        }
        if let Some(manifest) = &reservation.previous_manifest {
            self.vm_manifests.insert(vmid, manifest.clone());
        } else {
            self.vm_manifests.remove(&vmid);
            if self.vm_placements.get(&vmid).is_some_and(Vec::is_empty) {
                self.vm_placements.remove(&vmid);
            }
        }
        if let Some(tombstone) = reservation.previous_tombstone {
            self.vm_tombstones.insert(vmid, tombstone);
        }
    }

    pub(super) fn record_create_dispatch(
        &mut self,
        vmid: Ulid,
        agent_id: ActorId,
        outcome: CreateDispatchOutcome,
    ) {
        match outcome {
            CreateDispatchOutcome::Accepted { vm_actor } => {
                self.remember_vm_delete_owner(vmid, VmDeleteOwner::agent(agent_id));
                if let Some(vm_actor) = vm_actor {
                    self.remember_vm_delete_owner(vmid, VmDeleteOwner::vm(vm_actor));
                    self.vm_actorid_ulid_map.insert(vm_actor, vmid);
                }
            }
            // the agent might've created it and only the reply got lost, so keep it as a possible owner
            CreateDispatchOutcome::OutcomeUnknown => {
                self.track_reported_vm_owner(vmid, VmDeleteOwner::agent(agent_id));
            }
        }
    }

    pub(super) fn settle_failed_create_cleanup(
        &mut self,
        vmid: Ulid,
        owner: VmDeleteOwner,
        cleanup_confirmed: bool,
    ) {
        if !cleanup_confirmed {
            self.remember_vm_delete_owner(vmid, owner);
            self.vm_tombstones
                .insert(vmid, VmTombstone::DeleteCleanupPending);
            return;
        }

        self.acknowledge_vm_delete_owner(vmid, owner);
        if !self.finish_vm_delete(vmid) && self.vm_delete_targets.contains_key(&vmid) {
            self.vm_tombstones
                .insert(vmid, VmTombstone::DeleteCleanupPending);
        }
    }

    pub(super) fn mark_delete_owner_seen(&mut self, owner: VmDeleteOwner) {
        self.delete_owner_last_seen.insert(owner, Instant::now());
    }

    pub(super) fn begin_vm_delete(&mut self, vmid: Ulid) -> bool {
        let already_deleted = self.vm_tombstones.get(&vmid) == Some(&VmTombstone::Deleted)
            && !self.vm_delete_targets.contains_key(&vmid);
        self.remove_vm_intent(vmid);
        self.vm_tombstones
            .insert(vmid, VmTombstone::DeleteCleanupPending);
        already_deleted
    }

    pub(super) fn record_delete_attempt(
        &mut self,
        vmid: Ulid,
        owner: VmDeleteOwner,
        attempt: &DeleteAttempt,
    ) {
        self.remember_vm_delete_owner(vmid, owner);
        if *attempt == DeleteAttempt::Confirmed {
            self.acknowledge_vm_delete_owner(vmid, owner);
        }
    }

    pub(super) fn forget_departed_delete_owners(&mut self, now: Instant) -> Vec<Ulid> {
        let live_owners: AHashSet<_> = self
            .agent_data_cache
            .keys()
            .map(|agent_id| VmDeleteOwner::agent(*agent_id))
            .collect();
        let mut settled = Vec::new();
        for (vmid, targets) in &mut self.vm_delete_targets {
            if self.vm_tombstones.get(vmid) != Some(&VmTombstone::DeleteCleanupPending) {
                continue;
            }
            let owners_before = targets.len();
            targets.retain(|owner, target| {
                let last_alive = self
                    .delete_owner_last_seen
                    .get(owner)
                    .map_or(target.recorded_at, |seen| (*seen).max(target.recorded_at));
                let departed = !target.confirmed
                    && !live_owners.contains(owner)
                    && now.saturating_duration_since(last_alive) >= DEPARTED_DELETE_OWNER_GRACE;
                if departed {
                    warn!(
                        vm_id = %vmid,
                        ?owner,
                        "forgetting departed delete owner, the VM may still be running on that peer"
                    );
                }
                !departed
            });
            if targets.len() < owners_before && targets.values().all(|target| target.confirmed) {
                settled.push(*vmid);
            }
        }
        for vmid in &settled {
            self.vm_delete_targets.remove(vmid);
            self.vm_tombstones.insert(*vmid, VmTombstone::Deleted);
        }
        settled
    }

    pub(super) fn acknowledge_vm_delete_owner(&mut self, vmid: Ulid, owner: VmDeleteOwner) {
        if let Some(target) = self
            .vm_delete_targets
            .get_mut(&vmid)
            .and_then(|targets| targets.get_mut(&owner))
        {
            target.confirmed = true;
        }
    }

    pub(super) fn finish_vm_delete(&mut self, vmid: Ulid) -> bool {
        if self.vm_delete_targets.get(&vmid).is_some_and(|targets| {
            !targets.is_empty() && targets.values().all(|target| target.confirmed)
        }) {
            self.vm_delete_targets.remove(&vmid);
            self.vm_tombstones.insert(vmid, VmTombstone::Deleted);
            true
        } else {
            false
        }
    }

    /// Removes VM intent and every actor-ID association so reconciliation cannot
    /// recreate a VM after an explicit stop or delete request.
    pub(super) fn remove_vm_intent(&mut self, vmid: Ulid) {
        self.capture_vm_delete_owners(vmid);
        self.vm_tombstones
            .entry(vmid)
            .or_insert(VmTombstone::Deleted);
        Self::remove_vm_state(
            vmid,
            &mut self.vm_manifests,
            &mut self.vm_effective_manifests,
            &mut self.vm_placements,
            &mut self.vm_data_cache,
        );
        self.vm_actorid_ulid_map
            .retain(|_, mapped_vmid| *mapped_vmid != vmid);
        for index in self.agent_vm_index.values_mut() {
            index.remove(&vmid);
        }
        self.invalidate_pending_resources();
    }

    /// Removes a departed actor from every VM cache entry without altering placement intent.
    pub(super) fn remove_vm_actor(
        actor_id: ActorId,
        data_cache: &mut AHashMap<Ulid, Vec<CachedVMActor>>,
    ) {
        let empty_vmids: Vec<_> = data_cache
            .iter_mut()
            .filter_map(|(vmid, entries)| {
                entries.retain(|entry| {
                    entry
                        .actor_ref
                        .as_ref()
                        .is_none_or(|actor| actor.id() != actor_id)
                });
                Self::shrink_non_migrating_entries(entries);
                entries.is_empty().then_some(*vmid)
            })
            .collect();
        for vmid in empty_vmids {
            data_cache.remove(&vmid);
        }
    }

    /// Removes placements assigned to a departed agent while retaining empty
    /// placement entries as VM intent for periodic reconciliation.
    pub(super) fn remove_agent_placements(
        agent_id: ActorId,
        reachable_vmids: &AHashSet<Ulid>,
        placements: &mut AHashMap<Ulid, Vec<VmPlacement>>,
    ) {
        for (vmid, entries) in placements.iter_mut() {
            entries.retain(|entry| entry.agent_id != agent_id || reachable_vmids.contains(vmid));
            Self::shrink_non_migrating_entries(entries);
        }
    }

    /// Aborts polling and removes all cache state owned by a departed agent.
    pub(super) fn cleanup_agent_actor(&mut self, actor_id: ActorId) {
        if let Some(keepalive_task) = self.agent_keepalive_tasks.remove(&actor_id) {
            trace!(?actor_id, "Aborting agent keepalive task");
            keepalive_task.abort();
        }
        let reachable_vmids = self
            .agent_vm_index
            .get(&actor_id)
            .into_iter()
            .flatten()
            .filter(|vmid| {
                self.vm_data_cache
                    .get(vmid)
                    .is_some_and(|entries| entries.iter().any(|entry| entry.actor_ref.is_some()))
            })
            .copied()
            .collect();
        let vmids = Self::placement_vm_ids(
            &self.vm_placements,
            self.agent_vm_index.get(&actor_id),
            actor_id,
            self.agent_data_cache
                .get(&actor_id)
                .map_or(&[], |cached| cached.data.vms.as_slice()),
        );
        for vmid in vmids {
            self.capture_vm_delete_owners(vmid);
        }
        self.agent_data_cache.remove(&actor_id);
        self.agent_vm_index.remove(&actor_id);
        self.invalidate_pending_resources();
        Self::remove_agent_placements(actor_id, &reachable_vmids, &mut self.vm_placements);
    }

    /// Aborts VM polling and makes an unrepresented VM placement recoverable.
    ///
    /// A VM actor is not associated with a particular migration entry. Therefore
    /// placements are cleared only when no discovered actor remains for that VM;
    /// pending destination placements are retained to avoid racing an in-flight
    /// migration. Empty placement entries retain the manifest's desired intent
    /// for periodic reconciliation.
    pub(super) fn cleanup_vm_actor(&mut self, actor_id: ActorId) {
        if let Some(keepalive_task) = self.vm_keepalive_tasks.remove(&actor_id) {
            trace!(?actor_id, "Aborting VM keepalive task");
            keepalive_task.abort();
        }
        if let Some(vmid) = self.vm_actorid_ulid_map.get(&actor_id).copied() {
            self.capture_vm_delete_owners(vmid);
        }
        let vmid = self.vm_actorid_ulid_map.remove(&actor_id);
        self.invalidate_pending_resources();
        Self::remove_vm_actor(actor_id, &mut self.vm_data_cache);

        let Some(vmid) = vmid else {
            return;
        };
        let has_discovered_actor = self
            .vm_data_cache
            .get(&vmid)
            .is_some_and(|entries| entries.iter().any(|entry| entry.actor_ref.is_some()));
        if has_discovered_actor {
            return;
        }
        if let Some(entries) = self.vm_placements.get_mut(&vmid) {
            // Agent status may still represent a running VM actor that has not
            // been discovered yet, so do not remove that placement blindly.
            entries.retain(|entry| {
                entry.lifecycle == VmLifecycle::Pending
                    || self
                        .agent_vm_index
                        .get(&entry.agent_id)
                        .is_some_and(|vmids| vmids.contains(&vmid))
            });
            Self::shrink_non_migrating_entries(entries);
        }
        self.invalidate_pending_resources();
    }

    /// Incorporates additions and removals from a status delta into placement observations.
    ///
    /// A removal is authoritative for a confirmed (`Running`) placement on this
    /// agent. Pending placements are retained through their timeout because a
    /// create can race the next status delta.
    pub(super) fn reconcile_agent_delta(
        agent_id: ActorId,
        added: &[Ulid],
        removed: &[Ulid],
        manifests: &AHashMap<Ulid, VmManifest>,
        placements: &mut AHashMap<Ulid, Vec<VmPlacement>>,
    ) {
        let now = Instant::now();
        for vmid in added {
            if !manifests.contains_key(vmid) {
                continue;
            }
            let entries = placements.entry(*vmid).or_default();
            if let Some(entry) = entries.iter_mut().find(|entry| entry.agent_id == agent_id) {
                entry.lifecycle = VmLifecycle::Running;
                entry.last_confirmed_at = Some(now);
            } else {
                entries.push(VmPlacement {
                    agent_id,
                    lifecycle: VmLifecycle::Running,
                    created_at: now,
                    last_confirmed_at: Some(now),
                });
            }
        }

        for vmid in removed {
            if let Some(entries) = placements.get_mut(vmid) {
                entries.retain(|entry| {
                    entry.agent_id != agent_id || entry.lifecycle == VmLifecycle::Pending
                });
                Self::shrink_non_migrating_entries(entries);
            }
        }
    }

    /// Reconciles a newly discovered VM manifest against agent snapshots that
    /// may have arrived before the VM actor was queried.
    pub(super) fn reconcile_discovered_vm(
        vmid: Ulid,
        agent_vm_index: &AHashMap<ActorId, AHashSet<Ulid>>,
        manifests: &AHashMap<Ulid, VmManifest>,
        placements: &mut AHashMap<Ulid, Vec<VmPlacement>>,
    ) {
        for agent_id in agent_vm_index
            .iter()
            .filter_map(|(agent_id, vmids)| vmids.contains(&vmid).then_some(*agent_id))
        {
            Self::reconcile_agent_delta(agent_id, &[vmid], &[], manifests, placements);
        }
    }

    /// Reconciles scheduler placement observations with a complete agent snapshot.
    ///
    /// Known, reported VMs gain or refresh `Running` placements. Unknown VMs are
    /// ignored because the scheduler has no retained intent for them. An absent
    /// running placement expires after its confirmation timeout; an absent pending
    /// placement stays reserved through its pending timeout.
    pub(super) fn reconcile_agent_placements(
        agent_id: ActorId,
        status: &AgentStatus,
        manifests: &AHashMap<Ulid, VmManifest>,
        placements: &mut AHashMap<Ulid, Vec<VmPlacement>>,
    ) {
        let now = Instant::now();
        let observed: AHashSet<_> = status.vms.iter().copied().collect();
        let missing_agent_placements: Vec<_> = observed
            .iter()
            .filter(|vmid| manifests.contains_key(vmid))
            .filter(|vmid| {
                placements
                    .get(vmid)
                    .is_none_or(|entries| !entries.iter().any(|entry| entry.agent_id == agent_id))
            })
            .copied()
            .collect();
        for vmid in missing_agent_placements {
            placements.entry(vmid).or_default().push(VmPlacement {
                agent_id,
                lifecycle: VmLifecycle::Running,
                created_at: now,
                last_confirmed_at: Some(now),
            });
        }

        let empty_vmids: Vec<_> = placements
            .iter_mut()
            .filter_map(|(vmid, entries)| {
                entries.retain_mut(|entry| {
                    if entry.agent_id != agent_id {
                        return true;
                    }

                    if observed.contains(vmid) {
                        entry.lifecycle = VmLifecycle::Running;
                        entry.last_confirmed_at = Some(now);
                        return true;
                    }

                    match entry.lifecycle {
                        VmLifecycle::Pending => {
                            now.duration_since(entry.created_at) < UNRESOLVED_VM_CACHE_TIMEOUT
                        }
                        VmLifecycle::Running => {
                            entry.last_confirmed_at.is_some_and(|last_confirmed_at| {
                                now.duration_since(last_confirmed_at)
                                    < UNCONFIRMED_RUNNING_PLACEMENT_TIMEOUT
                            })
                        }
                    }
                });
                Self::shrink_non_migrating_entries(entries);
                entries.is_empty().then_some(*vmid)
            })
            .collect();
        for vmid in empty_vmids {
            placements.remove(&vmid);
        }
    }

    #[expect(dead_code, reason = "reserved for explicit placement by actor id")]
    fn lookup_agent_by_actor_id(&self, actor_id: &ActorId) -> Option<RemoteActorRef<AgentActor>> {
        self.agent_data_cache
            .get(actor_id)
            .map(|data| data.actor_ref.clone())
    }

    #[expect(dead_code, reason = "reserved for explicit placement by hostname")]
    fn lookup_agent_by_hostname(&self, hostname: &str) -> Option<RemoteActorRef<AgentActor>> {
        self.agent_data_cache
            .values()
            .find(|data| data.data.hostname == hostname)
            .map(|data| data.actor_ref.clone())
    }
}
