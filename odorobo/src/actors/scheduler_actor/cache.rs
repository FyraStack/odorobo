use std::time::{Duration, Instant};

use crate::messages::agent::AgentStatus;
use ahash::{AHashMap, AHashSet};
use kameo::prelude::*;
use tracing::trace;
use ulid::Ulid;

use crate::actors::agent_actor::AgentActor;
use crate::manifest::VmManifest;

use super::{CachedVMActor, SchedulerActor, VmLifecycle, VmPlacement};

// gives a pending create time to show up in agent status
const UNRESOLVED_VM_CACHE_TIMEOUT: Duration = Duration::from_secs(120);
// drop a VM we've seen before pretty quickly once status stops listing it
const UNCONFIRMED_RUNNING_PLACEMENT_TIMEOUT: Duration = Duration::from_secs(30);

impl SchedulerActor {
    pub(super) fn shrink_non_migrating_entries<T>(entries: &mut Vec<T>) {
        if entries.len() <= 1 && entries.capacity() >= 4 {
            entries.shrink_to_fit();
        }
    }

    // match by actor id first, then fill the first None placeholder, then append.
    // index i here has nothing to do with index i in vm_placements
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

    // pending placements expire after 2 minutes. we only drop the placement and
    // keep the manifest, so ReconcileVmPlacements will send a new create later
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
    }

    // pulls from status, the index, and placements so affinity doesn't miss VMs
    // that are still in flight. order isn't stable, don't rely on it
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

    pub(super) fn remove_vm_state(
        vmid: Ulid,
        manifests: &mut AHashMap<Ulid, VmManifest>,
        placements: &mut AHashMap<Ulid, Vec<VmPlacement>>,
        data_cache: &mut AHashMap<Ulid, Vec<CachedVMActor>>,
    ) {
        manifests.remove(&vmid);
        placements.remove(&vmid);
        data_cache.remove(&vmid);
    }

    // wipes the actor id mappings too, otherwise reconciliation would bring a
    // stopped or deleted VM back
    pub(super) fn remove_vm_intent(&mut self, vmid: Ulid) {
        Self::remove_vm_state(
            vmid,
            &mut self.vm_manifests,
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

    // empty placement lists stay around on purpose so reconciliation reschedules them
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

    // the actor can still exist if the create errored or the reply got lost.
    // in that case we leave everything alone and let discovery sort it out
    pub(super) fn rollback_failed_create(
        vmid: Ulid,
        actor_exists: bool,
        actor_id: Option<ActorId>,
        actor_map: &mut AHashMap<ActorId, Ulid>,
        manifests: &mut AHashMap<Ulid, VmManifest>,
        placements: &mut AHashMap<Ulid, Vec<VmPlacement>>,
        data_cache: &mut AHashMap<Ulid, Vec<CachedVMActor>>,
    ) {
        if !actor_exists {
            if let Some(actor_id) = actor_id
                && actor_map.get(&actor_id) == Some(&vmid)
            {
                actor_map.remove(&actor_id);
            }
            Self::remove_vm_state(vmid, manifests, placements, data_cache);
        }
    }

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
        self.agent_data_cache.remove(&actor_id);
        self.agent_vm_index.remove(&actor_id);
        self.invalidate_pending_resources();
        Self::remove_agent_placements(actor_id, &reachable_vmids, &mut self.vm_placements);
    }

    // VM actors aren't tied to a specific migration entry, so we only clear
    // placements once no discovered actor is left for the VM. pending ones stay
    // so we don't race a migration that's still going
    pub(super) fn cleanup_vm_actor(&mut self, actor_id: ActorId) {
        if let Some(keepalive_task) = self.vm_keepalive_tasks.remove(&actor_id) {
            trace!(?actor_id, "Aborting VM keepalive task");
            keepalive_task.abort();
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
            // agent status might still list a running VM we just haven't discovered yet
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

    // a removal drops Running placements right away. pending ones wait out their
    // timeout because the create can race the next delta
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

    // agent status can show up before we've asked the VM actor for its manifest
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

    // VMs we don't have a manifest for get ignored. missing Running placements
    // expire after UNCONFIRMED_RUNNING_PLACEMENT_TIMEOUT and missing pending ones
    // stay reserved until UNRESOLVED_VM_CACHE_TIMEOUT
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
