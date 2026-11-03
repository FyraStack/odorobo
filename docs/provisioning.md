# Guest provisioning and devices

## Cloud-init (NoCloud)

When `desired.cloud_init` is set, Odorobo writes `user_data`, `meta_data`, and
optional `vendor_data` verbatim to a VFAT image labelled `CIDATA` and attaches
it to Cloud Hypervisor as a read-only raw disk after the manifest's boot disks.
The image lives in the VM runtime directory and is removed with it when the VM
actor stops or is deleted. This is the same NoCloud seed layout that
[`pi-vm`](https://github.com/TheHeroBrine422/pi-vm/blob/main/src/vm.rs) uses
in its [`bake` command](https://github.com/TheHeroBrine422/pi-vm/blob/main/src/commands/bake.rs),
except `pi-vm` builds an ISO9660 image.

The guest image needs cloud-init with the NoCloud datasource enabled, and a
kernel that can see the seed disk. Odorobo doesn't validate or rewrite the
YAML, generate a `network-config`, or run a metadata service. `meta_data` must
declare an `instance-id`, either as a top-level YAML key or a JSON key, and the
manifest is rejected otherwise. Keep it stable: cloud-init applies user-data
once per instance, so editing the manifest won't re-run it. VMs with cloud-init
also get `ds=nocloud` as their SMBIOS serial number. The seed disk itself
doesn't depend on it, so it works with any firmware.

The seed image is private on the host, but guest root can read it and host
administrators can read the runtime directory. Prefer short-lived credentials
in user-data, and keep them out of logs.

## Vsock

`desired.vsock` adds a Cloud Hypervisor virtio-vsock device. The guest kernel
needs `VSOCKETS` and `VIRTIO_VSOCKETS`, and a guest service has to listen on
`AF_VSOCK`. Odorobo doesn't ship a guest agent. Cloud Hypervisor proxies vsock
connections through a host-side Unix socket that Odorobo places in the VM's
runtime directory, at `/run/odorobo/vms/<vmid>/vsock.sock`. The path isn't
configurable. `GetVMInfo` reports it in `observed.vsock_socket`. A host
integration connects to it and speaks whatever protocol the guest service
expects. The socket goes away with the rest of the runtime directory when the
VM stops, and a stale one left behind by a crash is removed before the next
start. The host is CID 2, guest CIDs 0–2 and `u32::MAX` are reserved, and
Odorobo assigns guest CIDs from 3 through 4294967294.

If `guest_cid` is omitted, the agent picks the lowest free CID and records it
in a locked, atomically updated registry at `/var/lib/odorobo/vsock-cids.json`
(override with `ODOROBO_VSOCK_CID_REGISTRY`). Assignments survive VM shutdown
and agent restarts, and are released when the VM is deleted. A requested CID
that's already taken fails VM creation instead of falling back to another one.
`GetVMInfo` reports the effective CID in `observed.vsock_guest_cid` and leaves
`desired.vsock.guest_cid` unset when the agent allocated it.

Each lease records the host boot ID and, once Cloud Hypervisor is spawned, its
pid and process start time. Whether a lease is active is decided only from
that record, never from bookkeeping: a lease is active when it's from the
current boot and either has no pid yet (creation is still in progress) or its
pid is alive with the same start time. A lease from an earlier boot, or whose
pid is gone or now belongs to a different process, is inactive. So after the
VMM exits, the host reboots, or the agent crashes, recreating or deleting the
VM works without manual recovery. The one exception is an agent crash in the
short window between reserving a CID and spawning Cloud Hypervisor: with no
pid to check, that lease stays active until the host reboots.

A VM ID with an active lease can't be recreated, and its lease can't be
released, so a CID is never reused while its old VMM might still be running.
Each reservation also gets its own lease token. A failed startup rolls back by
removing the lease its token still owns, and a delete releases a lease if it's
inactive or owned by the deleting run's token. An old run's token can't touch
a newer run's lease while that lease is active.

The registry format is version 3. Registries from older builds are migrated
when read: CID assignments are kept, version 1 leases have no holder and are
inactive, and version 2 leases keep their holder unless they were already
marked exited.

Before starting a VM, the agent checks its `ch.sock`. If a Cloud Hypervisor
left over from a crashed agent still answers there, the start is refused and
the orphan's storage and runtime directory are left alone. Stop or kill the
orphan first.

The single-instance lockfile (`/var/lock/odorobo.lock`) is an flock, so an
agent that was killed outright doesn't block the next start.

The scheduler tracks which node owns a VM's cleanup by libp2p peer ID, so each
node keeps a persistent identity key at `/var/lib/odorobo/peer-key`
(`--peer-key-path` or `ODOROBO_PEER_KEY_PATH`). This lets a restarted agent
confirm deletes for VMs it owned. Agents sharing a host need different key
paths.

## Deletion and storage cleanup

A delete is acknowledged only after every agent that owned the VM confirms the
process exited and finished node-local cleanup. If an owner is unreachable, the
delete stays pending until it comes back. The scheduler remembers owners
through discovery-cache eviction but not across its own restarts, so keep node
identities stable when recovering agents.

An owner that never confirmed and has been gone from discovery for 5 minutes
is dropped from the pending delete with a warning, since it might still be
running the VM. If an agent later reports a VM whose delete already finished,
the delete is reopened and `CreateVM` for that ID stays blocked until another
delete succeeds.

Agents run VM startup, teardown and migration receive in the background, so
status polls keep working during slow storage attaches or guest shutdowns. A
second create or delete for a VM that's mid-operation waits for the same
result, and anything else for that VM gets an "operation in progress" error.

Agents and the scheduler exchange messages with no version negotiation, so
upgrade every node in a cluster together.

Storage teardown only releases what Odorobo acquired. Shared mappings are
reference-counted within the agent, and mappings that already existed are
borrowed, never detached. Each VM's owned leases are also written to
`storage-leases.json` in its runtime directory, so a restarted agent rebuilds
the reference counts and still releases them on teardown.

A failed release keeps the VM as a holder and blocks new borrowers of that
resource until a retry succeeds. The delete retry refuses to run while the
VM's old VMM process is still alive.

Operations on the same resource are serialized. Unrelated resources don't wait
on each other. iSCSI login and RBD map get longer command timeouts than other
storage commands (150s and 90s).

When an attach or detach command fails, Odorobo checks whether the resource is
actually present (the iSCSI session in sysfs, or `rbd device list`) and records
that state instead of guessing. If that check also fails, the error is returned
and the next attempt checks again.

## Payload limits

The seed builder caps images at 64 MiB, but actor requests are limited to
1 MiB (including the rest of the manifest) and HTTP JSON bodies to 2 MiB. Keep
cloud-init snippets well under 1 MiB.

## Live migration

Live migration of a VM with vsock carries the source guest CID. The destination
reserves that exact CID or rejects the migration, since the migration stream
restores the device with its original CID.

Cloud Hypervisor's receive API restores the source's device paths and can't
override the destination config, and Odorobo's transforms don't rewrite the
incoming stream. Disk mappings and runtime paths have to match across hosts.
Live migration of VMs with cloud-init is rejected until the destination seed
path can be verified. Importing cloud-init snippets into a new VM isn't
affected.

## Mapping Proxmox VMs

This repository doesn't include a Proxmox importer, and the manifest isn't a
Proxmox compatibility format. An importer should translate the resolved
cloud-init inputs, not copy Proxmox's generated cloud-init drive or raw QEMU
arguments:

| Proxmox input | Odorobo target |
| --- | --- |
| `cicustom` user snippet | `desired.cloud_init.user_data` (the content, not the Proxmox storage reference) |
| `cicustom` meta snippet | `desired.cloud_init.meta_data`. Keep or deliberately regenerate `instance-id` |
| `cicustom` vendor snippet | `desired.cloud_init.vendor_data` |
| Generated user, SSH key, DNS, and other cloud-init settings | Rewrite into `user_data` or `vendor_data` in cloud-init's format. Don't copy Proxmox-specific keys |
| `ipconfigN` / network-config drive | No manifest field yet. Report it as unsupported or translate it into something the guest supports. Don't silently drop static addressing |
| `args` or custom QEMU vsock arguments | Not translated. Set `desired.vsock` and confirm the guest/host protocol and socket |

Passwords and rendered snippets can contain secrets. Importers shouldn't log
them or put plaintext passwords in manifests until there's a reviewed
secret-handling design.
