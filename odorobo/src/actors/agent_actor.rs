use crate::{
    ch_driver::actor::{GetRootfsDigest, VMActor},
    config::Config,
    manifest::VmManifest,
    messages::{
        Ping, Pong,
        agent::{
            AgentStatus, AgentStatusUpdate, CollectRepositoryGarbage,
            CollectRepositoryGarbageReply, GetAgentStatus, MembershipChange, RepositoryGcReport,
            STATUS_CHANGE_HISTORY_LIMIT, StatusChangeHistory,
        },
        debug::PanicAgent,
        network::{EnsureNetwork, EnsureNetworkReply, RemoveNetwork, RemoveNetworkReply},
        vm::{
            AgentListVMs, AgentListVMsReply, CreateVM, CreateVMReply, DeleteVM, DeleteVMReply,
            GetVMInfo, GetVMInfoReply, MigrateVMReceive, MigrateVMReceiveReply, ShutdownVM,
            ShutdownVMReply,
        },
    },
    networking::actor::NetworkAgentActor,
    types::ObjectMetadata,
    utils::actor_names::{NETWORK, VM, vm_actor_id},
};
use ahash::AHashMap;
use bytesize::ByteSize;
use kameo::prelude::*;
use stable_eyre::{Report, Result, eyre::eyre};
use std::ops::ControlFlow;
use sysinfo::System;
use tracing::{error, info, trace, warn};
use ulid::Ulid;

use kameo::error::PanicError;

pub struct VMCacheData {
    actor_ref: ActorRef<VMActor>,
    config: VmManifest,
    vcpus: u32,
    memory_bytes: u64,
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
    // pub network_actor: ActorRef<NetworkAgentActor>,
    pub metadata: ObjectMetadata,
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
}

#[allow(clippy::unused_async_trait_impl)]
impl Actor for AgentActor {
    type Args = Config;
    type Error = Report;

    async fn on_start(args: Self::Args, actor_ref: ActorRef<Self>) -> Result<Self> {
        let peer_id = *actor_ref.id().peer_id().unwrap();

        info!(?peer_id, "Agent Actor started!");

        // spawn networking actor
        let network_actor: ActorRef<NetworkAgentActor> = NetworkAgentActor::spawn_link(
            &actor_ref,
            (
                args.network.clone(),
                crate::ch_driver::instance::VMInstance::configured_runtime_root(),
            ),
        )
        .await;
        network_actor.register(NETWORK).await?;

        let sys = System::new_all();

        Ok(Self {
            vcpus: u32::try_from(sys.cpus().len()).unwrap_or(u32::MAX),
            memory: ByteSize::b(sys.total_memory()),
            metadata: ObjectMetadata {
                labels: args
                    .labels
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect(),
                annotations: args
                    .annotations
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect(),
            },
            config: args,
            vms: AHashMap::new(),
            used_vcpus: 0,
            used_memory_bytes: 0,
            membership_revision: 0,
            status_history: StatusChangeHistory::new(),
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
        _actor_ref: WeakActorRef<Self>,
        id: ActorId,
        reason: ActorStopReason,
    ) -> Result<ControlFlow<ActorStopReason>> {
        warn!("Linked actor {id:?} died with reason {reason:?}");

        let removed: Vec<_> = self
            .vms
            .iter()
            .filter(|(_, vm)| vm.actor_ref.id() == id)
            .map(|(vmid, _)| *vmid)
            .collect();
        for vmid in removed {
            self.remove_vm(vmid);
        }

        Ok(ControlFlow::Continue(()))
    }
}

#[remote_message]
impl Message<CreateVM> for AgentActor {
    // StartVM returns once OCI image preparation is queued; boot progress is in GetVMInfo's observed state.
    type Reply = DelegatedReply<CreateVMReply>;

    async fn handle(&mut self, msg: CreateVM, ctx: &mut Context<Self, Self::Reply>) -> Self::Reply {
        let vmid = msg.vmid;
        if msg.config.id != vmid {
            return ctx.reply(CreateVMReply {
                config: None,
                actor_id: None,
            });
        }
        if let Some(existing) = self.vms.get(&vmid) {
            let actor_ref = existing.actor_ref.clone();
            let config = existing.config.clone();
            if config != msg.config {
                warn!(?vmid, actor_id = ?actor_ref.id(), "Ignoring conflicting create for existing VM");
                return ctx.reply(CreateVMReply {
                    config: Some(config),
                    actor_id: Some(actor_ref.id().to_bytes()),
                });
            }
            return ctx.spawn(async move {
                let actor_id = Some(actor_ref.id().to_bytes());
                if let Err(err) = actor_ref.ask(crate::ch_driver::actor::StartVM).await {
                    warn!(%vmid, ?err, "VM startup failed; lifecycle owner retained");
                    return CreateVMReply {
                        config: None,
                        actor_id,
                    };
                }
                info!(?vmid, actor_id = ?actor_ref.id(), "VM already exists; treating create as idempotent");
                CreateVMReply {
                    config: Some(config),
                    actor_id,
                }
            });
        }

        // Spawn and link at the same time.
        let actor_ref =
            VMActor::spawn_link(ctx.actor_ref(), (vmid, Some(msg.config.clone()))).await;

        _ = actor_ref.register(vm_actor_id(vmid)).await;
        _ = actor_ref.register(VM).await;
        self.insert_vm(
            vmid,
            VMCacheData {
                actor_ref: actor_ref.clone(),
                config: msg.config.clone(),
                vcpus: msg.config.desired.compute.vcpus,
                memory_bytes: msg.config.desired.compute.memory_bytes,
            },
        );

        ctx.spawn(async move {
            let actor_id = Some(actor_ref.id().to_bytes());
            if let Err(err) = actor_ref.ask(crate::ch_driver::actor::StartVM).await {
                warn!(%vmid, ?err, "VM startup failed; lifecycle owner retained for cleanup");
                return CreateVMReply {
                    config: None,
                    actor_id,
                };
            }
            info!(?vmid, "VM Spawned successfully");
            CreateVMReply {
                config: Some(msg.config),
                actor_id,
            }
        })
    }
}

#[remote_message]
impl Message<MigrateVMReceive> for AgentActor {
    type Reply = MigrateVMReceiveReply;

    async fn handle(
        &mut self,
        msg: MigrateVMReceive,
        ctx: &mut Context<Self, Self::Reply>,
    ) -> Self::Reply {
        let vmid = msg.vmid;
        // Reject unsupported OCI receive and occupied identities before any
        // spawning, registry changes or inventory mutation.
        if msg.config.desired.rootfs.is_some()
            || self.vms.contains_key(&vmid)
            || Self::lookup_vm_actor(vmid).await.is_some()
        {
            return MigrateVMReceiveReply {
                listening_address: String::new(),
                error: Some(
                    "OCI migration is unsupported or destination VM ID already owned".into(),
                ),
            };
        }
        let actor_ref = VMActor::spawn_link(ctx.actor_ref(), (vmid, None)).await;

        _ = actor_ref.register(vm_actor_id(vmid)).await;
        _ = actor_ref.register(VM).await;
        self.insert_vm(
            vmid,
            VMCacheData {
                actor_ref: actor_ref.clone(),
                config: msg.config.clone(),
                vcpus: msg.config.desired.compute.vcpus,
                memory_bytes: msg.config.desired.compute.memory_bytes,
            },
        );

        let reply = match actor_ref.ask(msg).await {
            Ok(reply) => reply,
            Err(error) => MigrateVMReceiveReply {
                listening_address: String::new(),
                error: Some(format!("failed to start migration receiver: {error}")),
            },
        };

        if reply.error.is_some() {
            if self
                .vms
                .get(&vmid)
                .is_some_and(|cache| cache.actor_ref.id() == actor_ref.id())
            {
                self.remove_vm(vmid);
            }
            actor_ref.kill();
        }

        reply
    }
}

/// Drop a deleted VM from inventory, but only if it is still the same actor
/// (a newer create may have replaced it while the delete was in flight).
struct ForgetDeletedVM {
    vmid: Ulid,
    actor_id: ActorId,
}

impl Message<ForgetDeletedVM> for AgentActor {
    type Reply = ();

    async fn handle(
        &mut self,
        msg: ForgetDeletedVM,
        _ctx: &mut Context<Self, Self::Reply>,
    ) -> Self::Reply {
        if self
            .vms
            .get(&msg.vmid)
            .is_some_and(|cache| cache.actor_ref.id() == msg.actor_id)
        {
            self.remove_vm(msg.vmid);
        }
    }
}

// Delete and shutdown queue behind the VM actor's own mailbox, which may be
// running a minutes-long StartVM; wait for them off the agent mailbox.
#[remote_message]
impl Message<DeleteVM> for AgentActor {
    type Reply = DelegatedReply<DeleteVMReply>;

    async fn handle(&mut self, msg: DeleteVM, ctx: &mut Context<Self, Self::Reply>) -> Self::Reply {
        let Some(actor_ref) = self.vms.get(&msg.vmid).map(|cache| cache.actor_ref.clone()) else {
            warn!(vm_id = %msg.vmid, "VM actor not found for delete");
            return ctx.reply(DeleteVMReply {
                error: Some("VM actor not found; rootfs cleanup cannot be verified".to_owned()),
            });
        };
        let agent = ctx.actor_ref().clone();
        ctx.spawn(async move {
            match actor_ref.ask(msg.clone()).await {
                Ok(reply) if reply.error.is_none() => {
                    // Update inventory before replying so a follow-up create
                    // for this VM id never sees the deleted actor.
                    let forget = ForgetDeletedVM {
                        vmid: msg.vmid,
                        actor_id: actor_ref.id(),
                    };
                    if let Err(err) = agent.ask(forget).await {
                        warn!(vm_id = %msg.vmid, ?err, "failed to drop deleted VM from agent inventory");
                    }
                    reply
                }
                Ok(reply) => reply,
                Err(err) => {
                    warn!(vm_id = %msg.vmid, ?err, "failed to stop VM actor gracefully; retaining agent inventory for retry");
                    DeleteVMReply {
                        error: Some(err.to_string()),
                    }
                }
            }
        })
    }
}

#[remote_message]
impl Message<ShutdownVM> for AgentActor {
    type Reply = DelegatedReply<Result<ShutdownVMReply, String>>;

    async fn handle(
        &mut self,
        msg: ShutdownVM,
        ctx: &mut Context<Self, Self::Reply>,
    ) -> Self::Reply {
        let Some(actor_ref) = Self::lookup_vm_actor(msg.vmid).await else {
            warn!(vm_id = %msg.vmid, "VM actor not found for shutdown");
            return ctx.reply(Err("VM actor not found for shutdown".to_owned()));
        };
        trace!(?msg, "Telling VM to shut down");
        ctx.spawn(async move {
            actor_ref.ask(msg).await.map_err(|err| err.to_string())?;
            Ok(ShutdownVMReply)
        })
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
                observed: None,
            });
        };

        let Some(actor_ref) = Self::lookup_vm_actor(vmid).await else {
            warn!(vm_id = %vmid, "VM actor not found for info lookup");
            return ForwardedReply::from_ok(GetVMInfoReply {
                vmid,
                config: None,
                observed: None,
            });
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

/// Reclaims repository space after protecting every image still in use.
///
/// VM digests are gathered while the repository write guard is held, so an
/// image that already mounted is never missed and one that is still importing
/// is protected by its own guard. Persistent upper state pins its base digest
/// independently of any VM actor.
#[remote_message]
impl Message<CollectRepositoryGarbage> for AgentActor {
    type Reply = DelegatedReply<CollectRepositoryGarbageReply>;

    async fn handle(
        &mut self,
        msg: CollectRepositoryGarbage,
        ctx: &mut Context<Self, Self::Reply>,
    ) -> Self::Reply {
        let vm_actors: Vec<(Ulid, ActorRef<VMActor>)> = self
            .vms
            .iter()
            .filter(|(_, cache)| cache.config.desired.rootfs.is_some())
            .map(|(vmid, cache)| (*vmid, cache.actor_ref.clone()))
            .collect();
        let dry_run = msg.dry_run;
        ctx.spawn(async move {
            let gather = move || async move {
                let mut digests = Vec::with_capacity(vm_actors.len());
                for (vmid, actor_ref) in vm_actors {
                    match actor_ref.ask(GetRootfsDigest).await {
                        Ok(Some(digest)) => digests.push(digest),
                        Ok(None) => {}
                        Err(err) => {
                            return Err(eyre!("VM {vmid} did not report its rootfs image: {err}"));
                        }
                    }
                }
                Ok(digests)
            };
            let result =
                crate::ch_driver::containers::collect_repository_garbage(gather, dry_run).await;
            match result {
                Ok(gc) => CollectRepositoryGarbageReply {
                    report: Some(RepositoryGcReport {
                        objects_removed: gc.objects_removed,
                        objects_bytes: gc.objects_bytes,
                        images_pruned: gc.images_pruned,
                        streams_pruned: gc.streams_pruned,
                    }),
                    error: None,
                },
                Err(err) => CollectRepositoryGarbageReply {
                    report: None,
                    error: Some(format!("{err:#}")),
                },
            }
        })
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

/// Applies a network object's desired state on this agent's network actor.
#[remote_message]
impl Message<EnsureNetwork> for AgentActor {
    type Reply = EnsureNetworkReply;

    async fn handle(
        &mut self,
        msg: EnsureNetwork,
        _ctx: &mut Context<Self, Self::Reply>,
    ) -> Self::Reply {
        let actor_ref = match ActorRef::<NetworkAgentActor>::lookup(NETWORK).await {
            Ok(Some(actor_ref)) => actor_ref,
            Ok(None) => {
                return EnsureNetworkReply {
                    error: Some("network actor is not running".to_owned()),
                };
            }
            Err(err) => {
                return EnsureNetworkReply {
                    error: Some(err.to_string()),
                };
            }
        };
        actor_ref
            .ask(msg)
            .await
            .unwrap_or_else(|err| EnsureNetworkReply {
                error: Some(err.to_string()),
            })
    }
}

/// Removes a network object from this agent's network actor.
#[remote_message]
impl Message<RemoveNetwork> for AgentActor {
    type Reply = RemoveNetworkReply;

    async fn handle(
        &mut self,
        msg: RemoveNetwork,
        _ctx: &mut Context<Self, Self::Reply>,
    ) -> Self::Reply {
        let actor_ref = match ActorRef::<NetworkAgentActor>::lookup(NETWORK).await {
            Ok(Some(actor_ref)) => actor_ref,
            Ok(None) => {
                return RemoveNetworkReply {
                    error: Some("network actor is not running".to_owned()),
                };
            }
            Err(err) => {
                return RemoveNetworkReply {
                    error: Some(err.to_string()),
                };
            }
        };
        actor_ref
            .ask(msg)
            .await
            .unwrap_or_else(|err| RemoveNetworkReply {
                error: Some(err.to_string()),
            })
    }
}
