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
YAML, generate a `network-config`, or run a metadata service. Give `meta_data`
a stable `instance-id`: cloud-init applies user-data once per instance, so
editing the manifest won't re-run it. The seed disk doesn't depend on DMI
serial numbers, so it works with any firmware.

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

Each reservation gets its own lease token. Startup rollback, exit recording,
and delete retries all go through that token, so an old run can't release a
newer run's lease. A lease stays active, even for the same VM ID, until the
VMM is known to have exited, and failed startups only roll back after that.

Each lease also records the host boot ID and, once Cloud Hypervisor is
spawned, its pid and process start time. A lease counts as exited when the
agent confirms the exit, when it comes from an earlier boot, or when its
recorded pid is gone or now belongs to a process with a different start time.
So after a host reboot or an agent crash, deleting or recreating the VM works
without manual recovery. The one exception is an agent crash in the short
window between reserving a CID and spawning Cloud Hypervisor: with no pid to
check, that lease stays active until the host reboots. Registries written by
older builds (version 1) never recorded any of this, so their leases are
treated as coming from an unknown earlier boot.

Before starting a VM, the agent checks its `ch.sock`. If a Cloud Hypervisor
left over from a crashed agent still answers there, the start is refused and
the orphan's storage and runtime directory are left alone. Stop or kill the
orphan first.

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

Storage teardown only releases what Odorobo acquired. Shared mappings are
reference-counted within the agent, and mappings that already existed are
borrowed, never detached. A failed release keeps its cleanup state and blocks
reuse of that ID until a delete retry succeeds. That state lives in agent
memory, so after an unclean agent restart, leftover host mappings have to be
reconciled by hand.

Storage commands run as agent-owned tasks. A caller timing out or getting
cancelled doesn't abort an in-flight map or logout, and the resource stays
reserved until the release finishes. Unrelated resources don't wait on each
other's backend I/O.

Some outcomes are ambiguous: a map or login command fails but the resource
shows up anyway, or a release times out and the daemon might still finish it
later. Odorobo quarantines these and never detaches them automatically, and a
missing device doesn't count as proof. To clear quarantine, stop the affected
VMs, reconcile the mappings and sessions with any other users, then restart the
agent. A restart alone doesn't prove the old VMM exited or that storage is safe
to detach.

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
