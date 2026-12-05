use super::{
    CachedActorKind, CachedVMActor, CreateAttempt, CreateDispatchOutcome, DeleteAttempt,
    OwnerDeleteResult, RejectedCreateSettlement, SchedulerActor, VmDeleteOwner, VmLifecycle,
    VmLookup, VmPlacement, VmTombstone,
    handlers::{
        rejected_create_needs_lookup, rejected_create_sends_cleanup, rejected_create_settlement,
    },
    scheduling::{
        affinity_delta, evaluate_affinity_rule, evaluate_table_value, has_capacity,
        pending_resources_for_agent,
    },
};

use crate::manifest::{
    AffinityRequirement, AffinityRule, AffinityStrictness, AffinityType, Boot, Compute,
    DesiredState, Metadata, MetadataTable, Operator, VmManifest,
};
use crate::messages::agent::AgentStatus;
use crate::messages::vm::{CreateVMErrorKind, CreateVMReply};
use crate::types::ObjectMetadata;
use ahash::{AHashMap, AHashSet};
use bytesize::ByteSize;
use std::collections::BTreeMap;
use std::time::{Duration, Instant};
use ulid::Ulid;

fn test_manifest(vcpus: u32, memory_bytes: u64) -> VmManifest {
    VmManifest {
        api_version: crate::manifest::MANIFEST_VERSION,
        id: Ulid::from_string("01ARZ3NDEKTSV4RRFFQ69G5FAV").expect("valid ulid"),
        desired: DesiredState {
            metadata: Metadata {
                name: "test".to_owned(),
                ..Default::default()
            },
            compute: Compute {
                vcpus,
                memory_bytes,
                ..Default::default()
            },
            boot: Boot::default(),
            ..Default::default()
        },
        observed: None,
    }
}

fn requirement(operator: Operator, values: &[&str]) -> AffinityRequirement {
    AffinityRequirement {
        key: "tier".to_owned(),
        table: MetadataTable::Label,
        operator,
        values: values.iter().map(|value| (*value).to_owned()).collect(),
    }
}

#[test]
fn expires_unresolved_vm_placeholder_but_retains_vm_intent() {
    let vmid = Ulid::from_string("01ARZ3NDEKTSV4RRFFQ69G5FAV").expect("valid ulid");
    let agent_id = super::ActorId::new(1);
    let mut placements: AHashMap<Ulid, Vec<VmPlacement>> = AHashMap::new();
    placements.insert(
        vmid,
        vec![VmPlacement {
            agent_id,
            lifecycle: VmLifecycle::Pending,
            created_at: Instant::now()
                .checked_sub(Duration::from_secs(121))
                .expect("test timestamp should be representable"),
            last_confirmed_at: None,
        }],
    );
    let manifests = AHashMap::from([(vmid, test_manifest(1, 1))]);
    let mut data_cache: AHashMap<Ulid, Vec<CachedVMActor>> = AHashMap::new();

    SchedulerActor::cleanup_unresolved_vm_cache(&mut placements, &mut data_cache);

    assert!(manifests.contains_key(&vmid));
    assert!(placements[&vmid].is_empty());
    assert!(!data_cache.contains_key(&vmid));
}

#[test]
fn reserves_pending_vm_resources_until_agent_status_confirms_them() {
    let vmid = Ulid::from_string("01ARZ3NDEKTSV4RRFFQ69G5FAV").expect("valid ulid");
    let agent_id = super::ActorId::new(1);
    let config = test_manifest(4, ByteSize::gib(8).as_u64());
    let mut placements: AHashMap<Ulid, Vec<VmPlacement>> = AHashMap::new();
    placements.insert(
        vmid,
        vec![VmPlacement {
            agent_id,
            lifecycle: VmLifecycle::Pending,
            created_at: Instant::now(),
            last_confirmed_at: None,
        }],
    );

    let manifests = AHashMap::from([(vmid, config)]);
    assert_eq!(
        pending_resources_for_agent(&manifests, &placements, agent_id),
        (4, ByteSize::gib(8).as_u64())
    );
}

#[test]
fn reconciling_source_agent_preserves_destination_migration_placement() {
    let vmid = Ulid::from_string("01ARZ3NDEKTSV4RRFFQ69G5FAV").expect("valid ulid");
    let source_agent = super::ActorId::new(1);
    let destination_agent = super::ActorId::new(2);
    let running_placement = |agent_id| VmPlacement {
        agent_id,
        lifecycle: VmLifecycle::Running,
        created_at: Instant::now(),
        last_confirmed_at: Some(Instant::now()),
    };
    let manifests = AHashMap::from([(vmid, test_manifest(1, 1))]);
    let mut placements = AHashMap::from([(vmid, vec![running_placement(source_agent)])]);
    let destination_status = AgentStatus {
        hostname: "destination".to_owned(),
        vcpus: 1,
        ram: ByteSize::b(1),
        used_vcpus: 0,
        used_ram: ByteSize::b(0),
        vms: vec![vmid],
        metadata: ObjectMetadata::default(),
    };
    SchedulerActor::reconcile_agent_placements(
        destination_agent,
        &destination_status,
        &manifests,
        &mut placements,
    );
    assert_eq!(manifests.len(), 1);

    let source_status = AgentStatus {
        hostname: "source".to_owned(),
        vcpus: 1,
        ram: ByteSize::b(1),
        used_vcpus: 0,
        used_ram: ByteSize::b(0),
        vms: Vec::new(),
        metadata: ObjectMetadata::default(),
    };

    SchedulerActor::reconcile_agent_placements(
        source_agent,
        &source_status,
        &manifests,
        &mut placements,
    );

    let remaining = placements
        .get(&vmid)
        .expect("destination placement remains");
    assert_eq!(remaining.len(), 2);
    assert!(remaining.iter().any(|entry| entry.agent_id == source_agent));
    assert!(
        remaining
            .iter()
            .any(|entry| entry.agent_id == destination_agent)
    );
}

#[test]
fn agent_delta_removal_unplaces_running_placement() {
    let vmid = Ulid::from_string("01ARZ3NDEKTSV4RRFFQ69G5FAV").expect("valid ulid");
    let agent_id = super::ActorId::new(1);
    let manifests = AHashMap::from([(vmid, test_manifest(1, 1))]);
    let mut placements = AHashMap::from([(
        vmid,
        vec![VmPlacement {
            agent_id,
            lifecycle: VmLifecycle::Running,
            created_at: Instant::now(),
            last_confirmed_at: Some(Instant::now()),
        }],
    )]);

    SchedulerActor::reconcile_agent_delta(agent_id, &[], &[vmid], &manifests, &mut placements);

    assert!(placements[&vmid].is_empty());
}

#[test]
fn agent_delta_removal_retains_pending_placement() {
    let vmid = Ulid::from_string("01ARZ3NDEKTSV4RRFFQ69G5FAV").expect("valid ulid");
    let agent_id = super::ActorId::new(1);
    let manifests = AHashMap::from([(vmid, test_manifest(1, 1))]);
    let mut placements = AHashMap::from([(
        vmid,
        vec![VmPlacement {
            agent_id,
            lifecycle: VmLifecycle::Pending,
            created_at: Instant::now(),
            last_confirmed_at: None,
        }],
    )]);

    SchedulerActor::reconcile_agent_delta(agent_id, &[], &[vmid], &manifests, &mut placements);

    assert_eq!(placements[&vmid].len(), 1);
    assert_eq!(placements[&vmid][0].lifecycle, VmLifecycle::Pending);
}

#[test]
fn departed_agent_leaves_empty_placement_for_reconciliation() {
    let vmid = Ulid::from_string("01ARZ3NDEKTSV4RRFFQ69G5FAV").expect("valid ulid");
    let agent_id = super::ActorId::new(1);
    let mut placements = AHashMap::from([(
        vmid,
        vec![VmPlacement {
            agent_id,
            lifecycle: VmLifecycle::Running,
            created_at: Instant::now(),
            last_confirmed_at: Some(Instant::now()),
        }],
    )]);

    SchedulerActor::remove_agent_placements(agent_id, &AHashSet::new(), &mut placements);

    assert!(placements.contains_key(&vmid));
    assert!(placements[&vmid].is_empty());
}

#[test]
fn departed_agent_preserves_placement_while_vm_actor_is_reachable() {
    let vmid = Ulid::from_string("01ARZ3NDEKTSV4RRFFQ69G5FAV").expect("valid ulid");
    let agent_id = super::ActorId::new(1);
    let mut placements = AHashMap::from([(
        vmid,
        vec![VmPlacement {
            agent_id,
            lifecycle: VmLifecycle::Running,
            created_at: Instant::now(),
            last_confirmed_at: Some(Instant::now()),
        }],
    )]);

    SchedulerActor::remove_agent_placements(agent_id, &AHashSet::from([vmid]), &mut placements);

    assert_eq!(placements[&vmid].len(), 1);
}

#[test]
fn discovered_vm_reconciles_agent_snapshot_received_first() {
    let vmid = Ulid::from_string("01ARZ3NDEKTSV4RRFFQ69G5FAV").expect("valid ulid");
    let agent_id = super::ActorId::new(1);
    let manifests = AHashMap::from([(vmid, test_manifest(1, 1))]);
    let agent_vm_index = AHashMap::from([(agent_id, AHashSet::from([vmid]))]);
    let mut placements = AHashMap::new();

    SchedulerActor::reconcile_discovered_vm(vmid, &agent_vm_index, &manifests, &mut placements);

    let placement = &placements[&vmid][0];
    assert_eq!(placement.agent_id, agent_id);
    assert_eq!(placement.lifecycle, VmLifecycle::Running);
}

#[test]
fn pending_placement_survives_full_snapshot_until_pending_timeout() {
    let vmid = Ulid::from_string("01ARZ3NDEKTSV4RRFFQ69G5FAV").expect("valid ulid");
    let agent_id = super::ActorId::new(1);
    let mut placements = AHashMap::from([(
        vmid,
        vec![VmPlacement {
            agent_id,
            lifecycle: VmLifecycle::Pending,
            created_at: Instant::now(),
            last_confirmed_at: None,
        }],
    )]);
    let manifests = AHashMap::from([(vmid, test_manifest(1, 1))]);
    let empty_status = AgentStatus {
        hostname: "agent".to_owned(),
        vcpus: 1,
        ram: ByteSize::b(1),
        used_vcpus: 0,
        used_ram: ByteSize::b(0),
        vms: Vec::new(),
        metadata: ObjectMetadata::default(),
    };

    SchedulerActor::reconcile_agent_placements(
        agent_id,
        &empty_status,
        &manifests,
        &mut placements,
    );

    assert_eq!(placements[&vmid][0].lifecycle, VmLifecycle::Pending);
}

#[test]
fn stale_running_placement_is_expired_by_full_snapshot() {
    let vmid = Ulid::from_string("01ARZ3NDEKTSV4RRFFQ69G5FAV").expect("valid ulid");
    let agent_id = super::ActorId::new(1);
    let mut placements = AHashMap::from([(
        vmid,
        vec![VmPlacement {
            agent_id,
            lifecycle: VmLifecycle::Running,
            created_at: Instant::now(),
            last_confirmed_at: Some(
                Instant::now()
                    .checked_sub(Duration::from_secs(31))
                    .expect("test timestamp should be representable"),
            ),
        }],
    )]);
    let manifests = AHashMap::from([(vmid, test_manifest(1, 1))]);
    let empty_status = AgentStatus {
        hostname: "agent".to_owned(),
        vcpus: 1,
        ram: ByteSize::b(1),
        used_vcpus: 0,
        used_ram: ByteSize::b(0),
        vms: Vec::new(),
        metadata: ObjectMetadata::default(),
    };

    SchedulerActor::reconcile_agent_placements(
        agent_id,
        &empty_status,
        &manifests,
        &mut placements,
    );

    assert!(!placements.contains_key(&vmid));
}

#[test]
fn vm_cleanup_unplaces_vm_without_another_discovered_actor() {
    let agent_id = super::ActorId::new(1);
    let vm_actor_id = super::ActorId::new(2);
    let vmid = Ulid::from_string("01ARZ3NDEKTSV4RRFFQ69G5FAV").expect("valid ulid");
    let mut scheduler = SchedulerActor {
        agent_data_cache: AHashMap::new(),
        agent_keepalive_tasks: AHashMap::new(),
        vm_actorid_ulid_map: AHashMap::from([(vm_actor_id, vmid)]),
        vm_manifests: AHashMap::from([(vmid, test_manifest(1, 1))]),
        vm_effective_manifests: AHashMap::new(),
        vm_tombstones: AHashMap::new(),
        known_agent_refs: AHashMap::new(),
        delete_owner_last_seen: AHashMap::new(),
        vm_delete_targets: AHashMap::new(),
        vm_placements: AHashMap::from([(
            vmid,
            vec![VmPlacement {
                agent_id,
                lifecycle: VmLifecycle::Running,
                created_at: Instant::now(),
                last_confirmed_at: Some(Instant::now()),
            }],
        )]),
        vm_data_cache: AHashMap::from([(vmid, vec![CachedVMActor { actor_ref: None }])]),
        vm_keepalive_tasks: AHashMap::new(),
        pending_resources_cache: None,
        agent_vm_index: AHashMap::new(),
        actor_kinds: AHashMap::new(),
        cache_actor_finder: None,
    };

    scheduler.cleanup_vm_actor(vm_actor_id);

    assert!(scheduler.vm_manifests.contains_key(&vmid));
    assert!(scheduler.vm_placements[&vmid].is_empty());
}

#[test]
fn rejected_create_rolls_back_state_it_reserved() {
    let vmid = Ulid::generate();
    let agent = super::ActorId::new_with_peer_id(1, libp2p::PeerId::random());
    let mut scheduler = empty_scheduler();
    let reservation = scheduler.reserve_create(vmid, test_manifest(1, 1), agent);

    scheduler.rollback_create_reservation(&reservation);

    assert!(!scheduler.vm_manifests.contains_key(&vmid));
    assert!(!scheduler.vm_effective_manifests.contains_key(&vmid));
    assert!(!scheduler.vm_placements.contains_key(&vmid));
    assert!(!scheduler.vm_data_cache.contains_key(&vmid));
    assert!(!scheduler.vm_tombstones.contains_key(&vmid));
}

fn assert_admission_error(
    scheduler: &SchedulerActor,
    vmid: Ulid,
    config: &VmManifest,
    expected: &str,
) {
    let Err(error) = scheduler.admit_create(vmid, config) else {
        panic!("create for {vmid} was admitted, expected an error containing {expected:?}");
    };
    assert!(
        error.to_string().contains(expected),
        "unexpected admission error: {error}"
    );
}

#[test]
fn settled_failed_create_cleanup_allows_corrected_recreate() {
    let vmid = Ulid::generate();
    let agent = super::ActorId::new_with_peer_id(1, libp2p::PeerId::random());
    let rejected = test_manifest(1, 1);
    let corrected = test_manifest(2, 1);
    let mut scheduler = empty_scheduler();
    let reservation = scheduler.reserve_create(vmid, rejected.clone(), agent);
    assert_admission_error(&scheduler, vmid, &corrected, "conflicting");

    scheduler.apply_rejected_create(
        &reservation,
        RejectedCreateSettlement::RollbackAndAwaitCleanup {
            cleanup_confirmed: true,
        },
    );

    assert!(!scheduler.vm_delete_targets.contains_key(&vmid));
    assert!(!scheduler.vm_tombstones.contains_key(&vmid));
    assert!(!scheduler.vm_placements.contains_key(&vmid));
    assert!(matches!(scheduler.admit_create(vmid, &corrected), Ok(None)));
    assert!(matches!(scheduler.admit_create(vmid, &rejected), Ok(None)));
}

#[test]
fn uncertain_failed_create_cleanup_retains_owner_and_blocks_recreate() {
    let vmid = Ulid::generate();
    let agent = super::ActorId::new_with_peer_id(1, libp2p::PeerId::random());
    let owner = super::VmDeleteOwner::agent(agent);
    let mut scheduler = empty_scheduler();
    let reservation = scheduler.reserve_create(vmid, test_manifest(1, 1), agent);

    scheduler.apply_rejected_create(
        &reservation,
        RejectedCreateSettlement::RollbackAndAwaitCleanup {
            cleanup_confirmed: false,
        },
    );

    assert!(!scheduler.vm_delete_targets[&vmid][&owner].confirmed);
    assert_eq!(
        scheduler.vm_tombstones.get(&vmid),
        Some(&VmTombstone::DeleteCleanupPending)
    );
    assert_admission_error(&scheduler, vmid, &test_manifest(1, 1), "cleanup is pending");
}

#[test]
fn accepted_or_possibly_accepted_dispatch_records_an_owner() {
    let owner_peer = libp2p::PeerId::random();
    let agent = super::ActorId::new_with_peer_id(1, owner_peer);
    let mut scheduler = empty_scheduler();

    let timed_out = Ulid::generate();
    scheduler.record_create_dispatch(timed_out, agent, CreateDispatchOutcome::OutcomeUnknown);
    assert!(scheduler.vm_delete_targets[&timed_out].contains_key(&VmDeleteOwner::Peer(owner_peer)));

    let accepted = Ulid::generate();
    let vm_actor = super::ActorId::new_with_peer_id(2, owner_peer);
    scheduler.record_create_dispatch(
        accepted,
        agent,
        CreateDispatchOutcome::Accepted {
            vm_actor: Some(vm_actor),
        },
    );
    assert_eq!(scheduler.vm_delete_targets[&accepted].len(), 1);
    assert_eq!(scheduler.vm_actorid_ulid_map[&vm_actor], accepted);
}

#[test]
fn fan_out_without_responders_does_not_wedge_delete() {
    let vmid = Ulid::generate();
    let confirmed = super::VmDeleteOwner::agent(super::ActorId::new_with_peer_id(
        1,
        libp2p::PeerId::random(),
    ));
    let silent = super::VmDeleteOwner::agent(super::ActorId::new_with_peer_id(
        2,
        libp2p::PeerId::random(),
    ));
    let mut scheduler = empty_scheduler();
    assert!(!scheduler.begin_vm_delete(vmid));

    scheduler.record_delete_attempt(vmid, confirmed, &DeleteAttempt::Confirmed);
    scheduler.record_delete_attempt(
        vmid,
        silent,
        &DeleteAttempt::Failed("request timed out".to_owned()),
    );
    assert!(!scheduler.finish_vm_delete(vmid));
    assert_admission_error(&scheduler, vmid, &test_manifest(1, 1), "cleanup is pending");

    assert_eq!(
        scheduler.forget_departed_delete_owners(Instant::now() + Duration::from_secs(1)),
        Vec::<Ulid>::new()
    );
    let settled = scheduler.forget_departed_delete_owners(
        Instant::now() + super::cache::DEPARTED_DELETE_OWNER_GRACE + Duration::from_secs(1),
    );

    assert_eq!(settled, vec![vmid]);
    assert!(!scheduler.vm_delete_targets.contains_key(&vmid));
    assert_eq!(
        scheduler.vm_tombstones.get(&vmid),
        Some(&VmTombstone::Deleted)
    );
    assert!(matches!(
        scheduler.admit_create(vmid, &test_manifest(1, 1)),
        Ok(None)
    ));
}

#[test]
fn fan_out_confirmations_complete_delete_without_lingering_owners() {
    let vmid = Ulid::generate();
    let mut scheduler = empty_scheduler();
    scheduler.begin_vm_delete(vmid);
    for id in 1..=3 {
        let owner = super::VmDeleteOwner::agent(super::ActorId::new_with_peer_id(
            id,
            libp2p::PeerId::random(),
        ));
        scheduler.record_delete_attempt(vmid, owner, &DeleteAttempt::Confirmed);
    }
    assert!(scheduler.finish_vm_delete(vmid));
    assert!(!scheduler.vm_delete_targets.contains_key(&vmid));
}

#[test]
fn departed_owner_is_forgotten_after_grace_and_delete_completes() {
    let vmid = Ulid::generate();
    let live_vmid = Ulid::generate();
    let departed = super::VmDeleteOwner::agent(super::ActorId::new_with_peer_id(
        1,
        libp2p::PeerId::random(),
    ));
    let finished = super::VmDeleteOwner::agent(super::ActorId::new_with_peer_id(
        2,
        libp2p::PeerId::random(),
    ));
    let mut scheduler = empty_scheduler();
    scheduler.remember_vm_delete_owner(vmid, departed);
    scheduler.remember_vm_delete_owner(vmid, finished);
    scheduler.remember_vm_delete_owner(live_vmid, departed);
    scheduler.mark_delete_owner_seen(departed);
    let last_seen = scheduler.delete_owner_last_seen[&departed];

    scheduler.begin_vm_delete(vmid);
    scheduler.acknowledge_vm_delete_owner(vmid, finished);
    assert!(!scheduler.finish_vm_delete(vmid));

    let within_grace = last_seen
        + super::cache::DEPARTED_DELETE_OWNER_GRACE.saturating_sub(Duration::from_secs(1));
    assert_eq!(
        scheduler.forget_departed_delete_owners(within_grace),
        Vec::<Ulid>::new()
    );
    assert!(scheduler.vm_delete_targets[&vmid].contains_key(&departed));

    let past_grace =
        Instant::now() + super::cache::DEPARTED_DELETE_OWNER_GRACE + Duration::from_secs(1);
    assert_eq!(
        scheduler.forget_departed_delete_owners(past_grace),
        vec![vmid]
    );
    assert!(!scheduler.vm_delete_targets.contains_key(&vmid));
    assert_eq!(
        scheduler.vm_tombstones.get(&vmid),
        Some(&VmTombstone::Deleted)
    );
    assert!(scheduler.vm_delete_targets[&live_vmid].contains_key(&departed));
}

#[test]
fn recently_seen_owner_survives_the_grace_period() {
    let vmid = Ulid::generate();
    let owner = super::VmDeleteOwner::agent(super::ActorId::new_with_peer_id(
        1,
        libp2p::PeerId::random(),
    ));
    let mut scheduler = empty_scheduler();
    scheduler.remember_vm_delete_owner(vmid, owner);
    scheduler.begin_vm_delete(vmid);
    let later = Instant::now() + super::cache::DEPARTED_DELETE_OWNER_GRACE;
    scheduler.delete_owner_last_seen.insert(owner, later);

    assert_eq!(
        scheduler.forget_departed_delete_owners(later + Duration::from_secs(1)),
        Vec::<Ulid>::new()
    );
    assert!(scheduler.vm_delete_targets[&vmid].contains_key(&owner));
    assert_eq!(
        scheduler.vm_tombstones.get(&vmid),
        Some(&VmTombstone::DeleteCleanupPending)
    );
}

#[test]
fn unknown_create_retry_waits_for_acceptance_or_discovery() {
    let vmid = Ulid::generate();
    let mut scheduler = empty_scheduler();
    scheduler.vm_manifests.insert(vmid, test_manifest(1, 1));
    scheduler.vm_placements.insert(
        vmid,
        vec![VmPlacement {
            agent_id: super::ActorId::new(1),
            lifecycle: VmLifecycle::Pending,
            created_at: Instant::now(),
            last_confirmed_at: None,
        }],
    );
    scheduler
        .vm_data_cache
        .insert(vmid, vec![CachedVMActor { actor_ref: None }]);

    assert!(!scheduler.create_is_confirmed(vmid));

    scheduler
        .vm_effective_manifests
        .insert(vmid, test_manifest(1, 1));
    assert!(scheduler.create_is_confirmed(vmid));
}

#[test]
fn accepted_create_actor_id_confirms_idempotent_retry() {
    let vmid = Ulid::generate();
    let actor_id = super::ActorId::new(2);
    let mut scheduler = empty_scheduler();
    scheduler.vm_manifests.insert(vmid, test_manifest(1, 1));
    scheduler.vm_actorid_ulid_map.insert(actor_id, vmid);

    assert!(scheduler.create_is_confirmed(vmid));
}

#[test]
fn explicit_stop_removes_vm_intent_and_actor_mapping() {
    let vmid = Ulid::from_string("01ARZ3NDEKTSV4RRFFQ69G5FAV").expect("valid ulid");
    let vm_actor_id = super::ActorId::new(2);
    let agent_id = super::ActorId::new(1);
    let mut scheduler = SchedulerActor {
        agent_data_cache: AHashMap::new(),
        agent_keepalive_tasks: AHashMap::new(),
        vm_actorid_ulid_map: AHashMap::from([(vm_actor_id, vmid)]),
        vm_manifests: AHashMap::from([(vmid, test_manifest(1, 1))]),
        vm_effective_manifests: AHashMap::new(),
        vm_tombstones: AHashMap::new(),
        known_agent_refs: AHashMap::new(),
        delete_owner_last_seen: AHashMap::new(),
        vm_delete_targets: AHashMap::new(),
        vm_placements: AHashMap::from([(vmid, Vec::new())]),
        vm_data_cache: AHashMap::from([(vmid, vec![CachedVMActor { actor_ref: None }])]),
        vm_keepalive_tasks: AHashMap::new(),
        pending_resources_cache: None,
        agent_vm_index: AHashMap::from([(agent_id, AHashSet::from([vmid]))]),
        actor_kinds: AHashMap::new(),
        cache_actor_finder: None,
    };

    scheduler.remove_vm_intent(vmid);

    assert!(scheduler.vm_tombstones.contains_key(&vmid));
    assert!(!scheduler.vm_manifests.contains_key(&vmid));
    assert!(!scheduler.vm_placements.contains_key(&vmid));
    assert!(!scheduler.vm_data_cache.contains_key(&vmid));
    assert!(!scheduler.vm_actorid_ulid_map.contains_key(&vm_actor_id));
    assert!(!scheduler.agent_vm_index[&agent_id].contains(&vmid));
}

#[test]
fn agent_cleanup_does_not_remove_unrelated_vm_state() {
    let agent_id = super::ActorId::new(1);
    let vm_actor_id = super::ActorId::new(2);
    let placement_agent_id = super::ActorId::new(3);
    let vmid = Ulid::from_string("01ARZ3NDEKTSV4RRFFQ69G5FAV").expect("valid ulid");
    let mut scheduler = SchedulerActor {
        agent_data_cache: AHashMap::new(),
        agent_keepalive_tasks: AHashMap::new(),
        vm_actorid_ulid_map: AHashMap::from([(vm_actor_id, vmid)]),
        vm_manifests: AHashMap::from([(vmid, test_manifest(1, 1))]),
        vm_effective_manifests: AHashMap::new(),
        vm_tombstones: AHashMap::new(),
        known_agent_refs: AHashMap::new(),
        delete_owner_last_seen: AHashMap::new(),
        vm_delete_targets: AHashMap::new(),
        vm_placements: AHashMap::from([(
            vmid,
            vec![VmPlacement {
                agent_id: placement_agent_id,
                lifecycle: VmLifecycle::Running,
                created_at: Instant::now(),
                last_confirmed_at: Some(Instant::now()),
            }],
        )]),
        vm_data_cache: AHashMap::from([(vmid, vec![CachedVMActor { actor_ref: None }])]),
        vm_keepalive_tasks: AHashMap::new(),
        pending_resources_cache: None,
        agent_vm_index: AHashMap::new(),
        actor_kinds: AHashMap::from([(agent_id, CachedActorKind::Agent)]),
        cache_actor_finder: None,
    };

    scheduler.cleanup_agent_actor(agent_id);

    assert!(scheduler.vm_placements.contains_key(&vmid));
    assert!(scheduler.vm_manifests.contains_key(&vmid));
    assert!(scheduler.vm_actorid_ulid_map.contains_key(&vm_actor_id));
    assert!(scheduler.vm_data_cache.contains_key(&vmid));
}

#[test]
fn vm_cleanup_does_not_remove_unrelated_agent_state() {
    let agent_id = super::ActorId::new(1);
    let vm_actor_id = super::ActorId::new(2);
    let vmid = Ulid::from_string("01ARZ3NDEKTSV4RRFFQ69G5FAV").expect("valid ulid");
    let mut scheduler = SchedulerActor {
        agent_data_cache: AHashMap::new(),
        agent_keepalive_tasks: AHashMap::new(),
        vm_actorid_ulid_map: AHashMap::from([(vm_actor_id, vmid)]),
        vm_manifests: AHashMap::from([(vmid, test_manifest(1, 1))]),
        vm_effective_manifests: AHashMap::new(),
        vm_tombstones: AHashMap::new(),
        known_agent_refs: AHashMap::new(),
        delete_owner_last_seen: AHashMap::new(),
        vm_delete_targets: AHashMap::new(),
        vm_placements: AHashMap::new(),
        vm_data_cache: AHashMap::from([(vmid, vec![CachedVMActor { actor_ref: None }])]),
        vm_keepalive_tasks: AHashMap::new(),
        pending_resources_cache: None,
        agent_vm_index: AHashMap::new(),
        actor_kinds: AHashMap::from([(agent_id, CachedActorKind::Agent)]),
        cache_actor_finder: None,
    };

    scheduler.cleanup_vm_actor(vm_actor_id);

    assert!(scheduler.actor_kinds.contains_key(&agent_id));
    assert!(scheduler.vm_manifests.contains_key(&vmid));
    assert!(scheduler.vm_data_cache.contains_key(&vmid));
}

fn empty_scheduler() -> SchedulerActor {
    SchedulerActor {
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
    }
}

fn running_placement(agent_id: super::ActorId) -> VmPlacement {
    VmPlacement {
        agent_id,
        lifecycle: VmLifecycle::Running,
        created_at: Instant::now(),
        last_confirmed_at: Some(Instant::now()),
    }
}

#[test]
fn delete_captures_evicted_and_undiscovered_migration_owners_before_intent_removal() {
    let vmid = Ulid::generate();
    let source = super::ActorId::new_with_peer_id(1, libp2p::PeerId::random());
    let destination = super::ActorId::new_with_peer_id(2, libp2p::PeerId::random());
    let undiscovered_vm = super::ActorId::new_with_peer_id(3, libp2p::PeerId::random());
    let mut scheduler = empty_scheduler();
    scheduler.vm_placements.insert(
        vmid,
        vec![running_placement(source), running_placement(destination)],
    );
    scheduler.vm_actorid_ulid_map.insert(undiscovered_vm, vmid);

    scheduler.cleanup_agent_actor(source);
    assert_eq!(scheduler.vm_placements[&vmid].len(), 1);
    scheduler.remove_vm_intent(vmid);
    assert!(!scheduler.vm_placements.contains_key(&vmid));
    assert!(!scheduler.vm_actorid_ulid_map.contains_key(&undiscovered_vm));
    let targets = &scheduler.vm_delete_targets[&vmid];
    assert_eq!(targets.len(), 3);
    for owner in [
        super::VmDeleteOwner::agent(source),
        super::VmDeleteOwner::agent(destination),
        super::VmDeleteOwner::vm(undiscovered_vm),
    ] {
        assert!(targets.contains_key(&owner));
        assert!(targets[&owner].actor_ref.is_none());
    }
    assert!(!scheduler.finish_vm_delete(vmid));
}

#[test]
fn delete_retains_stopped_lease_owners_after_status_and_placement_removal() {
    let vmid = Ulid::generate();
    let agent = super::ActorId::new_with_peer_id(1, libp2p::PeerId::random());
    let owner = super::VmDeleteOwner::agent(agent);
    let mut scheduler = empty_scheduler();
    scheduler.remember_vm_delete_owner(vmid, owner);
    scheduler.vm_manifests.insert(vmid, test_manifest(1, 1));
    scheduler
        .vm_placements
        .insert(vmid, vec![running_placement(agent)]);
    SchedulerActor::reconcile_agent_delta(
        agent,
        &[],
        &[vmid],
        &scheduler.vm_manifests,
        &mut scheduler.vm_placements,
    );
    assert!(scheduler.vm_placements[&vmid].is_empty());

    scheduler.remove_vm_intent(vmid);
    assert!(scheduler.vm_delete_targets[&vmid].contains_key(&owner));
    assert!(!scheduler.finish_vm_delete(vmid));
    scheduler.acknowledge_vm_delete_owner(vmid, owner);
    assert!(scheduler.finish_vm_delete(vmid));
}

#[test]
fn unrelated_success_cannot_complete_delete_and_failures_survive_retries() {
    let vmid = Ulid::generate();
    let source = super::VmDeleteOwner::agent(super::ActorId::new(1));
    let destination = super::VmDeleteOwner::agent(super::ActorId::new(2));
    let unrelated = super::VmDeleteOwner::agent(super::ActorId::new(3));
    let mut scheduler = empty_scheduler();
    scheduler.vm_manifests.insert(vmid, test_manifest(1, 1));
    scheduler.remember_vm_delete_owner(vmid, source);
    scheduler.remember_vm_delete_owner(vmid, destination);

    assert!(!scheduler.begin_vm_delete(vmid));
    scheduler.record_delete_attempt(vmid, unrelated, &DeleteAttempt::Confirmed);
    scheduler.record_delete_attempt(vmid, source, &DeleteAttempt::Confirmed);
    scheduler.record_delete_attempt(
        vmid,
        destination,
        &DeleteAttempt::Failed("VM teardown failed".to_owned()),
    );
    assert!(scheduler.vm_delete_targets[&vmid][&unrelated].confirmed);
    assert!(!scheduler.finish_vm_delete(vmid));
    assert_admission_error(&scheduler, vmid, &test_manifest(1, 1), "cleanup is pending");

    assert!(!scheduler.begin_vm_delete(vmid));
    assert!(scheduler.vm_delete_targets[&vmid][&source].confirmed);
    assert!(!scheduler.vm_delete_targets[&vmid][&destination].confirmed);
    assert!(!scheduler.finish_vm_delete(vmid));
    assert_eq!(
        scheduler.vm_tombstones.get(&vmid),
        Some(&VmTombstone::DeleteCleanupPending)
    );

    scheduler.record_delete_attempt(vmid, destination, &DeleteAttempt::Confirmed);
    assert!(scheduler.finish_vm_delete(vmid));
    assert!(!scheduler.vm_delete_targets.contains_key(&vmid));
    assert_eq!(
        scheduler.vm_tombstones.get(&vmid),
        Some(&VmTombstone::Deleted)
    );
    assert!(scheduler.begin_vm_delete(vmid));
}

#[test]
fn delete_owner_routes_to_replacement_actor_on_same_peer_only() {
    let peer = libp2p::PeerId::random();
    let old_agent = super::ActorId::new_with_peer_id(1, peer);
    let replacement = super::ActorId::new_with_peer_id(2, peer);
    let vm = super::ActorId::new_with_peer_id(3, peer);
    let unrelated = super::ActorId::new_with_peer_id(2, libp2p::PeerId::random());
    let owner = super::VmDeleteOwner::agent(old_agent);
    assert_eq!(owner, super::VmDeleteOwner::vm(vm));
    assert!(owner.matches_agent(replacement));
    assert!(!owner.matches_agent(unrelated));
    assert!(
        !super::VmDeleteOwner::vm(super::ActorId::new(3)).matches_agent(super::ActorId::new(1))
    );
}

#[test]
fn deleting_one_vm_does_not_include_other_vms_historical_dead_owners() {
    let vmid = Ulid::generate();
    let unrelated_vmid = Ulid::generate();
    let owner = super::VmDeleteOwner::agent(super::ActorId::new(1));
    let unrelated = super::VmDeleteOwner::agent(super::ActorId::new(2));
    let mut scheduler = empty_scheduler();
    scheduler.remember_vm_delete_owner(vmid, owner);
    scheduler.remember_vm_delete_owner(unrelated_vmid, unrelated);
    scheduler.remove_vm_intent(vmid);
    assert_eq!(scheduler.vm_delete_targets[&vmid].len(), 1);
    assert!(!scheduler.vm_delete_targets[&vmid].contains_key(&unrelated));
    scheduler.acknowledge_vm_delete_owner(vmid, owner);
    assert!(scheduler.finish_vm_delete(vmid));
    assert!(scheduler.vm_delete_targets[&unrelated_vmid].contains_key(&unrelated));
}

#[test]
fn late_discovery_adds_new_owner_without_losing_confirmed_progress() {
    let vmid = Ulid::generate();
    let source = super::VmDeleteOwner::agent(super::ActorId::new(1));
    let late_owner = super::VmDeleteOwner::agent(super::ActorId::new(2));
    let mut scheduler = empty_scheduler();
    scheduler.remember_vm_delete_owner(vmid, source);
    scheduler.acknowledge_vm_delete_owner(vmid, source);
    scheduler.remember_vm_delete_owner(vmid, late_owner);
    assert!(scheduler.vm_delete_targets[&vmid][&source].confirmed);
    assert!(!scheduler.finish_vm_delete(vmid));
    scheduler.acknowledge_vm_delete_owner(vmid, late_owner);
    assert!(scheduler.finish_vm_delete(vmid));
}

#[test]
fn agent_replacement_and_vm_actor_on_same_peer_are_one_cleanup_owner() {
    let vmid = Ulid::generate();
    let peer = libp2p::PeerId::random();
    let owner = super::VmDeleteOwner::agent(super::ActorId::new_with_peer_id(1, peer));
    let replacement = super::VmDeleteOwner::agent(super::ActorId::new_with_peer_id(2, peer));
    let vm_owner = super::VmDeleteOwner::vm(super::ActorId::new_with_peer_id(3, peer));
    let mut scheduler = empty_scheduler();
    for candidate in [owner, replacement, vm_owner] {
        scheduler.remember_vm_delete_owner(vmid, candidate);
    }
    assert_eq!(scheduler.vm_delete_targets[&vmid].len(), 1);
    scheduler.acknowledge_vm_delete_owner(vmid, replacement);
    assert!(scheduler.finish_vm_delete(vmid));
}

#[test]
fn delete_without_any_ownership_or_acknowledgement_cannot_finish() {
    let vmid = Ulid::generate();
    let mut scheduler = empty_scheduler();
    assert!(!scheduler.finish_vm_delete(vmid));
    scheduler.vm_delete_targets.insert(vmid, AHashMap::new());
    assert!(!scheduler.finish_vm_delete(vmid));
}

#[test]
fn evaluates_membership_and_missing_keys() {
    let metadata = BTreeMap::from([("tier".to_owned(), "frontend".to_owned())]);
    assert!(evaluate_table_value(
        metadata.get("tier"),
        &requirement(Operator::In, &["frontend", "api"])
    ));
    assert!(!evaluate_table_value(
        metadata.get("tier"),
        &requirement(Operator::In, &["backend"])
    ));
    assert!(!evaluate_table_value(
        None,
        &requirement(Operator::In, &["frontend"])
    ));
    assert!(evaluate_table_value(
        None,
        &requirement(Operator::NotIn, &["frontend"])
    ));
}

#[test]
fn evaluates_not_in_and_numeric_comparisons() {
    let metadata = BTreeMap::from([("tier".to_owned(), "4".to_owned())]);
    assert!(evaluate_table_value(
        metadata.get("tier"),
        &requirement(Operator::NotIn, &["5"])
    ));
    assert!(evaluate_table_value(
        metadata.get("tier"),
        &requirement(Operator::Lt, &["5"])
    ));
    assert!(evaluate_table_value(
        metadata.get("tier"),
        &requirement(Operator::Gt, &["3"])
    ));
    assert!(!evaluate_table_value(
        metadata.get("tier"),
        &requirement(Operator::Lt, &["4", "5"])
    ));
    assert!(!evaluate_table_value(
        metadata.get("tier"),
        &requirement(Operator::Gt, &["not-a-number"])
    ));
}

#[test]
fn evaluates_inverse_and_empty_requirements() {
    let metadata = ObjectMetadata {
        labels: BTreeMap::from([("tier".to_owned(), "frontend".to_owned())]),
        annotations: BTreeMap::new(),
    };
    let rule = AffinityRule {
        strictness: AffinityStrictness::Required,
        affinity_type: AffinityType::Agent,
        inverse: true,
        requirements: vec![requirement(Operator::In, &["frontend"])],
    };
    assert!(!evaluate_affinity_rule(
        &[(&metadata.labels, &metadata.annotations)],
        &rule,
    ));

    let non_matching_rule = AffinityRule {
        strictness: AffinityStrictness::Required,
        affinity_type: AffinityType::Agent,
        inverse: true,
        requirements: vec![requirement(Operator::In, &["backend"])],
    };
    assert!(evaluate_affinity_rule(
        &[(&metadata.labels, &metadata.annotations)],
        &non_matching_rule,
    ));

    let empty_rule = AffinityRule {
        strictness: AffinityStrictness::Required,
        affinity_type: AffinityType::Agent,
        inverse: false,
        requirements: Vec::new(),
    };
    assert!(!evaluate_affinity_rule(&[], &empty_rule));
}

#[test]
fn evaluates_required_preferred_and_capacity_rules() {
    assert_eq!(affinity_delta(&AffinityStrictness::Required, true), Some(0));
    assert_eq!(affinity_delta(&AffinityStrictness::Required, false), None);
    assert_eq!(
        affinity_delta(&AffinityStrictness::Preferred { weight: 7 }, true),
        Some(7)
    );
    assert_eq!(
        affinity_delta(&AffinityStrictness::Preferred { weight: 7 }, false),
        Some(0)
    );
    assert!(has_capacity(8, 2, 2, 16, 4, 4));
    assert!(has_capacity(8, 6, 2, 16, 4, 4));
    assert!(has_capacity(8, 2, 2, 16, 12, 4));
    assert!(!has_capacity(8, 7, 2, 16, 4, 4));
    assert!(!has_capacity(8, 2, 2, 16, 13, 4));
}

fn peer_agent(id: u64) -> super::ActorId {
    super::ActorId::new_with_peer_id(id, libp2p::PeerId::random())
}

#[test]
fn rejection_kinds_pick_lookup_cleanup_and_settlement() {
    let vm = peer_agent(9);
    let nothing = Some(CreateVMErrorKind::NothingStarted);
    let conflict = Some(CreateVMErrorKind::ConflictsWithExistingVm);
    let startup = Some(CreateVMErrorKind::StartupFailed);

    for kind in [nothing, conflict] {
        assert!(!rejected_create_needs_lookup(kind));
        for lookup in [VmLookup::Found(vm), VmLookup::Missing, VmLookup::Failed] {
            assert!(!rejected_create_sends_cleanup(kind, lookup));
            assert_eq!(
                rejected_create_settlement(kind, lookup, Some(true)),
                RejectedCreateSettlement::RollbackReservation
            );
        }
    }

    assert!(rejected_create_needs_lookup(startup));
    assert!(rejected_create_sends_cleanup(startup, VmLookup::Missing));
    assert!(!rejected_create_sends_cleanup(startup, VmLookup::Failed));
    assert!(!rejected_create_sends_cleanup(startup, VmLookup::Found(vm)));
    assert_eq!(
        rejected_create_settlement(startup, VmLookup::Missing, Some(true)),
        RejectedCreateSettlement::RollbackAndAwaitCleanup {
            cleanup_confirmed: true
        }
    );
    assert_eq!(
        rejected_create_settlement(startup, VmLookup::Found(vm), None),
        RejectedCreateSettlement::KeepVmOwner(vm)
    );
    assert_eq!(
        rejected_create_settlement(startup, VmLookup::Failed, None),
        RejectedCreateSettlement::KeepAgentOwner
    );

    assert!(rejected_create_needs_lookup(None));
    for lookup in [VmLookup::Found(vm), VmLookup::Missing, VmLookup::Failed] {
        assert!(!rejected_create_sends_cleanup(None, lookup));
    }
    assert_eq!(
        rejected_create_settlement(None, VmLookup::Missing, None),
        RejectedCreateSettlement::RollbackAndAwaitCleanup {
            cleanup_confirmed: false
        }
    );
    assert_eq!(
        rejected_create_settlement(None, VmLookup::Failed, None),
        RejectedCreateSettlement::KeepAgentOwner
    );
}

#[test]
fn nothing_started_rejection_only_undoes_the_reservation() {
    let vmid = Ulid::generate();
    let agent = peer_agent(1);
    let mut scheduler = empty_scheduler();
    let reservation = scheduler.reserve_create(vmid, test_manifest(1, 1), agent);

    let result = scheduler.settle_create_attempt(
        &reservation,
        CreateAttempt::Rejected {
            error: "invalid manifest".to_owned(),
            settlement: rejected_create_settlement(
                Some(CreateVMErrorKind::NothingStarted),
                VmLookup::Missing,
                None,
            ),
        },
    );

    let error = result.expect_err("create should fail");
    assert!(error.to_string().contains("agent failed to create VM"));
    assert!(!scheduler.vm_delete_targets.contains_key(&vmid));
    assert!(!scheduler.vm_tombstones.contains_key(&vmid));
    assert!(!scheduler.vm_manifests.contains_key(&vmid));
    assert!(!scheduler.vm_placements.contains_key(&vmid));
    assert!(matches!(
        scheduler.admit_create(vmid, &test_manifest(2, 1)),
        Ok(None)
    ));
}

#[test]
fn conflict_rejection_leaves_the_existing_vm_alone() {
    let vmid = Ulid::generate();
    let existing_agent = peer_agent(1);
    let existing_vm_actor = peer_agent(2);
    let target_agent = peer_agent(3);
    let existing_owner = VmDeleteOwner::agent(existing_agent);
    let mut scheduler = empty_scheduler();
    scheduler
        .vm_placements
        .insert(vmid, vec![running_placement(existing_agent)]);
    scheduler
        .vm_actorid_ulid_map
        .insert(existing_vm_actor, vmid);
    scheduler
        .vm_data_cache
        .insert(vmid, vec![CachedVMActor { actor_ref: None }]);
    scheduler
        .agent_vm_index
        .insert(existing_agent, AHashSet::from([vmid]));
    scheduler.remember_vm_delete_owner(vmid, existing_owner);

    let reservation = scheduler.reserve_create(vmid, test_manifest(1, 1), target_agent);
    scheduler.apply_rejected_create(
        &reservation,
        rejected_create_settlement(
            Some(CreateVMErrorKind::ConflictsWithExistingVm),
            VmLookup::Missing,
            None,
        ),
    );

    assert_eq!(scheduler.vm_placements[&vmid].len(), 1);
    assert_eq!(scheduler.vm_placements[&vmid][0].agent_id, existing_agent);
    assert_eq!(scheduler.vm_actorid_ulid_map[&existing_vm_actor], vmid);
    assert_eq!(scheduler.vm_data_cache[&vmid].len(), 1);
    assert!(scheduler.agent_vm_index[&existing_agent].contains(&vmid));
    let targets = &scheduler.vm_delete_targets[&vmid];
    assert_eq!(targets.len(), 1);
    assert!(targets.contains_key(&existing_owner));
    assert!(!targets.contains_key(&VmDeleteOwner::agent(target_agent)));
    assert!(!scheduler.vm_tombstones.contains_key(&vmid));
}

#[test]
fn conflict_rejection_restores_a_finished_delete_tombstone() {
    let vmid = Ulid::generate();
    let mut scheduler = empty_scheduler();
    scheduler.vm_tombstones.insert(vmid, VmTombstone::Deleted);

    let reservation = scheduler.reserve_create(vmid, test_manifest(1, 1), peer_agent(1));
    assert!(!scheduler.vm_tombstones.contains_key(&vmid));
    scheduler.apply_rejected_create(&reservation, RejectedCreateSettlement::RollbackReservation);

    assert_eq!(
        scheduler.vm_tombstones.get(&vmid),
        Some(&VmTombstone::Deleted)
    );
    assert!(!scheduler.vm_manifests.contains_key(&vmid));
}

#[test]
fn startup_failure_with_unconfirmed_cleanup_blocks_recreate() {
    let vmid = Ulid::generate();
    let agent = peer_agent(1);
    let mut scheduler = empty_scheduler();
    let reservation = scheduler.reserve_create(vmid, test_manifest(1, 1), agent);

    scheduler.apply_rejected_create(
        &reservation,
        rejected_create_settlement(
            Some(CreateVMErrorKind::StartupFailed),
            VmLookup::Missing,
            Some(false),
        ),
    );

    assert!(!scheduler.vm_placements.contains_key(&vmid));
    assert!(!scheduler.vm_delete_targets[&vmid][&VmDeleteOwner::agent(agent)].confirmed);
    assert_admission_error(&scheduler, vmid, &test_manifest(1, 1), "cleanup is pending");
}

#[test]
fn untyped_rejection_without_a_vm_actor_waits_for_cleanup_instead_of_deleting() {
    let vmid = Ulid::generate();
    let agent = peer_agent(1);
    let mut scheduler = empty_scheduler();
    let reservation = scheduler.reserve_create(vmid, test_manifest(1, 1), agent);

    scheduler.apply_rejected_create(
        &reservation,
        rejected_create_settlement(None, VmLookup::Missing, None),
    );

    assert!(scheduler.vm_delete_targets[&vmid].contains_key(&VmDeleteOwner::agent(agent)));
    assert_eq!(
        scheduler.vm_tombstones.get(&vmid),
        Some(&VmTombstone::DeleteCleanupPending)
    );
}

#[test]
fn rejection_with_a_failed_lookup_keeps_the_reservation_and_agent_owner() {
    let vmid = Ulid::generate();
    let agent = peer_agent(1);
    let mut scheduler = empty_scheduler();
    let reservation = scheduler.reserve_create(vmid, test_manifest(1, 1), agent);

    scheduler.apply_rejected_create(
        &reservation,
        rejected_create_settlement(
            Some(CreateVMErrorKind::StartupFailed),
            VmLookup::Failed,
            None,
        ),
    );

    assert!(scheduler.vm_manifests.contains_key(&vmid));
    assert_eq!(scheduler.vm_placements[&vmid].len(), 1);
    assert!(scheduler.vm_delete_targets[&vmid].contains_key(&VmDeleteOwner::agent(agent)));
}

#[test]
fn reconcile_rejection_keeps_vm_intent_for_the_next_pass() {
    let vmid = Ulid::generate();
    let agent = peer_agent(1);
    let mut scheduler = empty_scheduler();
    scheduler.vm_manifests.insert(vmid, test_manifest(1, 1));
    let reservation = scheduler.reserve_create(vmid, test_manifest(1, 1), agent);

    let result = scheduler.settle_create_attempt(
        &reservation,
        CreateAttempt::Rejected {
            error: "out of CIDs".to_owned(),
            settlement: RejectedCreateSettlement::RollbackReservation,
        },
    );

    let error = result.expect_err("create should fail");
    assert!(error.to_string().contains("agent failed to create VM"));
    assert!(scheduler.vm_manifests.contains_key(&vmid));
    assert!(scheduler.vm_placements[&vmid].is_empty());
    assert!(!scheduler.vm_data_cache.contains_key(&vmid));
    assert!(!scheduler.vm_delete_targets.contains_key(&vmid));
}

#[test]
fn reconcile_create_outcomes_settle_like_explicit_creates() {
    let agent = peer_agent(1);
    let mut scheduler = empty_scheduler();

    let timed_out = Ulid::generate();
    scheduler
        .vm_manifests
        .insert(timed_out, test_manifest(1, 1));
    let reservation = scheduler.reserve_create(timed_out, test_manifest(1, 1), agent);
    let result = scheduler.settle_create_attempt(
        &reservation,
        CreateAttempt::OutcomeUnknown("request timed out".to_owned()),
    );
    let error = result.expect_err("create should fail");
    assert!(error.to_string().contains("request timed out"));
    assert_eq!(scheduler.vm_placements[&timed_out].len(), 1);
    assert!(scheduler.vm_delete_targets[&timed_out].contains_key(&VmDeleteOwner::agent(agent)));

    let accepted = Ulid::generate();
    let vm_actor = peer_agent(2);
    scheduler.vm_manifests.insert(accepted, test_manifest(1, 1));
    let reservation = scheduler.reserve_create(accepted, test_manifest(1, 1), agent);
    let result = scheduler.settle_create_attempt(
        &reservation,
        CreateAttempt::Accepted(Box::new(CreateVMReply {
            config: Some(test_manifest(1, 1)),
            actor_id: Some(vm_actor.to_bytes()),
            error: None,
            error_kind: None,
        })),
    );
    result.expect("create should be accepted");
    assert_eq!(scheduler.vm_actorid_ulid_map[&vm_actor], accepted);
    assert!(scheduler.vm_effective_manifests.contains_key(&accepted));
    assert!(scheduler.create_is_confirmed(accepted));
}

#[test]
fn reconcile_create_accepted_after_delete_reopens_it_without_intent() {
    let vmid = Ulid::generate();
    let agent = peer_agent(1);
    let vm_actor = peer_agent(2);
    let mut scheduler = empty_scheduler();
    scheduler.vm_manifests.insert(vmid, test_manifest(1, 1));
    let reservation = scheduler.reserve_create(vmid, test_manifest(1, 1), agent);
    scheduler.begin_vm_delete(vmid);
    scheduler.vm_delete_targets.remove(&vmid);
    scheduler.vm_tombstones.insert(vmid, VmTombstone::Deleted);

    let result = scheduler.settle_create_attempt(
        &reservation,
        CreateAttempt::Accepted(Box::new(CreateVMReply {
            config: Some(test_manifest(1, 1)),
            actor_id: Some(vm_actor.to_bytes()),
            error: None,
            error_kind: None,
        })),
    );

    result.expect("create should be accepted");
    assert_eq!(
        scheduler.vm_tombstones.get(&vmid),
        Some(&VmTombstone::DeleteCleanupPending)
    );
    let targets = &scheduler.vm_delete_targets[&vmid];
    assert!(targets.contains_key(&VmDeleteOwner::agent(agent)));
    assert!(targets.contains_key(&VmDeleteOwner::vm(vm_actor)));
    assert!(!scheduler.vm_manifests.contains_key(&vmid));
    assert!(!scheduler.vm_effective_manifests.contains_key(&vmid));
    assert!(!scheduler.vm_actorid_ulid_map.contains_key(&vm_actor));
}

#[test]
fn rollback_after_an_interleaved_delete_does_not_resurrect_intent() {
    let vmid = Ulid::generate();
    let mut scheduler = empty_scheduler();
    scheduler.vm_manifests.insert(vmid, test_manifest(1, 1));
    let reservation = scheduler.reserve_create(vmid, test_manifest(1, 1), peer_agent(1));
    scheduler.begin_vm_delete(vmid);

    scheduler.rollback_create_reservation(&reservation);

    assert!(!scheduler.vm_manifests.contains_key(&vmid));
    assert_eq!(
        scheduler.vm_tombstones.get(&vmid),
        Some(&VmTombstone::DeleteCleanupPending)
    );
}

#[test]
fn concurrent_delete_results_are_all_recorded() {
    let vmid = Ulid::generate();
    let confirmed = VmDeleteOwner::agent(peer_agent(1));
    let refused = VmDeleteOwner::agent(peer_agent(2));
    let unreachable = VmDeleteOwner::agent(peer_agent(3));
    let mut scheduler = empty_scheduler();
    scheduler.begin_vm_delete(vmid);

    let failures = scheduler.record_delete_results(
        vmid,
        vec![
            OwnerDeleteResult {
                owner: confirmed,
                attempt: DeleteAttempt::Confirmed,
                responded: true,
            },
            OwnerDeleteResult {
                owner: refused,
                attempt: DeleteAttempt::Failed("teardown failed".to_owned()),
                responded: true,
            },
            OwnerDeleteResult {
                owner: unreachable,
                attempt: DeleteAttempt::Failed("request timed out".to_owned()),
                responded: false,
            },
        ],
    );

    assert_eq!(failures.len(), 2);
    let targets = &scheduler.vm_delete_targets[&vmid];
    assert!(targets[&confirmed].confirmed);
    assert!(!targets[&refused].confirmed);
    assert!(!targets[&unreachable].confirmed);
    assert!(scheduler.delete_owner_last_seen.contains_key(&confirmed));
    assert!(scheduler.delete_owner_last_seen.contains_key(&refused));
    assert!(!scheduler.delete_owner_last_seen.contains_key(&unreachable));
    assert!(!scheduler.finish_vm_delete(vmid));
}

#[test]
fn deleted_vm_reported_again_reopens_its_delete() {
    let vmid = Ulid::generate();
    let agent = VmDeleteOwner::agent(peer_agent(1));
    let vm_actor = VmDeleteOwner::vm(peer_agent(2));
    let mut scheduler = empty_scheduler();
    scheduler.vm_tombstones.insert(vmid, VmTombstone::Deleted);
    assert!(matches!(
        scheduler.admit_create(vmid, &test_manifest(1, 1)),
        Ok(None)
    ));

    scheduler.track_reported_vm_owner(vmid, agent);
    scheduler.track_reported_vm_owner(vmid, vm_actor);

    assert_eq!(
        scheduler.vm_tombstones.get(&vmid),
        Some(&VmTombstone::DeleteCleanupPending)
    );
    let targets = &scheduler.vm_delete_targets[&vmid];
    assert!(targets.contains_key(&agent));
    assert!(targets.contains_key(&vm_actor));
    assert!(!scheduler.vm_manifests.contains_key(&vmid));
    assert!(!scheduler.vm_placements.contains_key(&vmid));
    assert_admission_error(&scheduler, vmid, &test_manifest(1, 1), "cleanup is pending");
    assert!(!scheduler.begin_vm_delete(vmid));
}

#[test]
fn stopped_vm_with_known_owners_is_not_reopened() {
    let vmid = Ulid::generate();
    let agent = VmDeleteOwner::agent(peer_agent(1));
    let mut scheduler = empty_scheduler();
    scheduler.remember_vm_delete_owner(vmid, agent);
    scheduler.remove_vm_intent(vmid);

    scheduler.track_reported_vm_owner(vmid, agent);

    assert_eq!(
        scheduler.vm_tombstones.get(&vmid),
        Some(&VmTombstone::Deleted)
    );
}
