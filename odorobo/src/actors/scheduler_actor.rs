// the scheduler only scores against cached agent status, so it never does
// network calls while picking an agent. none of this state is durable, it's
// all rebuilt from discovery

mod cache;
mod discovery;
mod handlers;
mod scheduling;

#[cfg(test)]
mod tests;

use std::time::Instant;

use ahash::{AHashMap, AHashSet};
use kameo::prelude::*;
use tokio::task::JoinHandle;
use ulid::Ulid;

use crate::actors::agent_actor::AgentActor;
use crate::ch_driver::actor::VMActor;
use crate::manifest::VmManifest;
use crate::messages::agent::{AgentStatus, AgentStatusUpdate};
use crate::messages::vm::GetVMInfoReply;

#[derive(Debug)]
struct VmActorDiscovered {
    actor_ref: RemoteActorRef<VMActor>,
}

#[derive(Debug)]
struct AgentActorDiscovered {
    actor_ref: RemoteActorRef<AgentActor>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CachedActorKind {
    Agent,
    Vm,
}

#[derive(Debug)]
struct VmUpdated {
    actor_ref: RemoteActorRef<VMActor>,
    data: GetVMInfoReply,
}

#[derive(Debug)]
struct VmUpdaterStopped {
    actor_id: ActorId,
}

#[derive(Debug)]
struct AgentUpdated {
    actor_id: ActorId,
    actor_ref: RemoteActorRef<AgentActor>,
    update: AgentStatusUpdate,
}

#[derive(Debug)]
struct AgentUpdaterStopped {
    actor_id: ActorId,
}

#[derive(Debug)]
struct ReconcileVmPlacements;

// the first update we accept has to be a full snapshot. after that we only
// take newer revisions and drop stale or duplicate ones
#[derive(Debug, Clone)]
pub struct CachedAgentActor {
    pub actor_ref: RemoteActorRef<AgentActor>,
    pub data: AgentStatus,
    pub status_revision: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VmLifecycle {
    // we sent the create and reserved resources, but the agent hasn't reported
    // the VM yet, so the process might not even exist
    Pending,
    Running,
}

// a VM can have more than one of these while it's migrating
#[derive(Debug, Clone)]
pub struct VmPlacement {
    pub agent_id: ActorId,
    pub lifecycle: VmLifecycle,
    // only used to expire pending placements that never got confirmed
    pub created_at: Instant,
    // only ever set from agent status
    pub last_confirmed_at: Option<Instant>,
}

#[derive(Debug, Clone)]
pub struct CachedVMActor {
    // None means we reserved the placement but haven't discovered the actor yet
    pub actor_ref: Option<RemoteActorRef<VMActor>>,
}

// the caches are pub so you can look at them, but go through the message
// handlers to change them. a lot of these maps have to be updated together or
// the pending resource accounting drifts
#[derive(RemoteActor)]
pub struct SchedulerActor {
    pub agent_data_cache: AHashMap<ActorId, CachedAgentActor>,
    pub agent_keepalive_tasks: AHashMap<ActorId, JoinHandle<()>>,
    pub vm_actorid_ulid_map: AHashMap<ActorId, Ulid>,
    pub vm_manifests: AHashMap<Ulid, VmManifest>,
    pub vm_placements: AHashMap<Ulid, Vec<VmPlacement>>,
    pub vm_data_cache: AHashMap<Ulid, Vec<CachedVMActor>>,
    pub vm_keepalive_tasks: AHashMap<ActorId, JoinHandle<()>>,
    // computed lazily and thrown out whenever status or placements change capacity
    pending_resources_cache: Option<AHashMap<ActorId, (u32, u64)>>,
    // built from agent status just to make affinity checks fast.
    // vm_placements is still the real answer if they disagree
    agent_vm_index: AHashMap<ActorId, AHashSet<Ulid>>,
    // lets link-death cleanup only touch the cache that owns the actor
    actor_kinds: AHashMap<ActorId, CachedActorKind>,
    pub cache_actor_finder: Option<JoinHandle<()>>,
}
