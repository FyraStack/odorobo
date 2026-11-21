# Odorobo VM manifest contract

The manifest is the provider-neutral description of VM intent. It is not a Cloud Hypervisor `VmConfig`: the driver owns conversion, node-local paths and runtime details. The contract is version `1`, represented by `odorobo::manifest::VmManifest`.

## What the manifest replaces

`odorobo/src/types.rs` still carries `VMData` and `VirtualMachine`, which mix intent with runtime data: identity, name, vCPU limits, memory, image, volumes, network IDs, node, status, metadata and affinity. The manifest keeps the intent half, so the control plane no longer depends on the legacy shape.

The conversion in `odorobo/src/ch_driver/actor.rs` consumes vCPUs, maximum vCPUs, memory, and the image as a disk. Firmware and serial/platform defaults are driver-owned. Network, volume-to-disk, cloud-init and vsock conversion are still provider work; their fields are defined here so that work has a fixed target.

## State ownership

`desired` comes from the control plane and is the source of truth for what Odorobo should provision:

- `metadata`: stable name, labels, and annotations.
- `compute`: boot vCPUs, optional scaling ceiling, and memory in bytes.
- `storage`: ordered storage attachments, each referencing either a storage URI or a provisioned volume ID. The array order is the attachment order and the preferred disk boot order: the first attachment is the preferred boot disk. Cloud Hypervisor has no per-disk boot index, so providers must preserve that order when translating the manifest. The control plane owns attachment identity and ordering; the storage transform resolves the URI or volume ID to a node-local device path.
- `networks`: network IDs, optional guest MAC addresses, and optional published ports for OCI-mode VMs. The control plane owns the attachment identity and the requested MAC; the networking transform resolves the network to a host interface or tap device. `ports` entries use `<host>:<guest>` with an optional `/udp` suffix (`8080:80`, `5353:53/udp`), and publishing requires a `rootfs`. A NIC without `mac_address` gets a stable MAC derived from the VM and network IDs (`46:59:52:xx:xx:xx`), which Cloud Hypervisor, the guest config document and DHCP lease lookups all share. An `uplink` NIC joins the node's public uplink instead of a network object: it needs a static `address` from the uplink pool, cannot publish ports, and needs an OCI `rootfs`, because the kernel's `ip=` token cannot express a `/32`. Its ID names the tap, so two uplink NICs need different IDs.
- `placement`: an optional node, required node labels, and affinity rules. Rules match VMs or agents, required or weighted-preferred; `inverse` selects anti-affinity, and label or annotation requirements inside one rule are OR-ed.
- `boot`: whether to start after provisioning, plus optional firmware, kernel, initramfs and command-line intent.
- `rootfs`: optional OCI image used as the guest root filesystem for container workloads (issues #112/#113). `mode` selects read-only with bounded scratch, ephemeral writable (the default), or persistent writable. For compatibility, `read_only: true` or `false` is accepted only when `mode` is absent and maps to `read_only` or `ephemeral`; the boolean is never serialized. `stdin` attaches the workload's stdin to its workload console and is off by default, so containers that probe stdin for interactivity see it closed. `entrypoint` and `cmd` replace the image's OCI entrypoint and command for this VM, and an empty list clears the image value; the init still composes arguments as entrypoint followed by command. Rootfs VMs cannot be live-migrated; see [`containers.md`](containers.md) for storage details.
- `cloud_init`: paired NoCloud user-data and meta-data.
- `vsock`: guest CID and the desired host-side socket location.

`observed` is reported by Odorobo and never read as desired input. It records status, the node running the VM, the provider's runtime state, and an error message when applicable. Cloud Hypervisor configuration and generated paths are driver-owned implementation details, not manifest fields.

## Validation and evolution

A manifest must use a supported `api_version`, have a non-empty metadata name, non-zero vCPUs and memory, and satisfy these relationships:

- `max_vcpus` must be at least `vcpus`.
- Every storage attachment must have a non-empty ID and exactly one usable source (URI or volume reference).
- Affinity requirements within a rule are OR-ed; rules combine according to their strictness, and `inverse` negates a rule's result. `lt` and `gt` comparisons require exactly one finite numeric value.
- Every network must have a non-empty, non-whitespace ID.
- An `uplink` NIC must carry a static `address`, must not publish ports, and requires a `rootfs`.
- Published ports require a `rootfs`, and a host port may be published only once per protocol.
- Cloud-init must be non-empty, with user-data and meta-data supplied together.
- A vsock guest CID must be non-zero and its socket an absolute path.
- A `rootfs` must reference a non-empty OCI image reference. The guest boots the agent's microVM kernel and initramfs, which mounts the virtiofs root; supported write modes and the host preparation pipeline are in [`containers.md`](containers.md).

Unknown fields and invalid combinations are rejected during deserialization rather than silently interpreted. Providers may reject a valid field they cannot implement, with a clear unsupported-field error, and must never drop storage, network, boot, cloud-init or vsock intent. New fields that change semantics are added in a future manifest version; unreleased formats need no compatibility layer, so this contract evolves forward rather than accommodating Proxmox or unreleased Odorobo shapes.

## Examples

Representative fixtures are in [`fixtures/manifest`](fixtures/manifest): [`minimal.json`](fixtures/manifest/minimal.json), [`storage-backed.json`](fixtures/manifest/storage-backed.json), [`networked.json`](fixtures/manifest/networked.json), [`cloud-init.json`](fixtures/manifest/cloud-init.json) and [`vsock.json`](fixtures/manifest/vsock.json).

Storage attachments are listed in preferred disk boot order, so here `root` is presented before `data`:

```json
"storage": [
  { "id": "root", "uri": "rbd://vms/root" },
  { "id": "data", "volume_id": "01J00000000000000000000002" }
]
```

A minimal manifest with a vsock device:

```json
{
  "api_version": 1,
  "id": "01J00000000000000000000005",
  "desired": {
    "metadata": { "name": "vm", "labels": {}, "annotations": {} },
    "compute": { "vcpus": 2, "memory_bytes": 2147483648 },
    "storage": [],
    "networks": [],
    "placement": {},
    "boot": { "start": true },
    "vsock": { "guest_cid": 42, "socket": "/run/odorobo/vms/vm/vsock.sock" }
  }
}
```
