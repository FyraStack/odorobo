# Odorobo VM manifest

The manifest describes the VM the control plane wants, without any Cloud Hypervisor details. The Cloud Hypervisor driver turns it into a `VmConfig` and handles node-local paths and runtime state itself. The current version is `1`, defined as `odorobo::manifest::VmManifest`.

## Relationship to the old types

`VirtualMachine` and `VMData` in `odorobo/src/types.rs` mix desired config (name, vCPUs, memory, image, volumes, networks) with runtime data (node, status). The manifest splits those apart so the control plane doesn't have to depend on the old shape.

Conversion lives in `odorobo/src/ch_driver/manifest.rs`. It currently handles compute, URI-backed storage, networks, boot firmware/kernel/cmdline, and vsock. Volume ID storage and cloud-init are rejected with an error until they're implemented.

## `desired` and `observed`

`desired` comes from the control plane and is what Odorobo provisions:

- `metadata`: name, labels, and annotations.
- `compute`: boot vCPUs, an optional `max_vcpus`, and memory in bytes.
- `storage`: ordered attachments, each pointing at either a storage URI or a volume ID. The first attachment is the boot disk. Cloud Hypervisor has no per-disk boot index and boots from the first bootable disk in its array, so drivers have to keep this order. The storage transform resolves each URI to a device path on the node.
- `networks`: network IDs and optional guest MAC addresses. The networking transform resolves each network to a TAP device.
- `placement`: an optional node, required node labels, and affinity rules. Rules can be required or weighted-preferred and match VMs or agents. `inverse` turns a rule into anti-affinity.
- `boot`: whether to start after provisioning, plus optional firmware, kernel, and command line.
- `cloud_init`: NoCloud user-data and meta-data, always as a pair.
- `vsock`: guest CID and the host-side socket path.

`observed` is reported by Odorobo: status, the node currently running the VM, the provider's raw state, and an error message if there is one. It's never read back as input. Generated Cloud Hypervisor config and paths aren't part of the manifest at all.

A driver that can't implement a field has to reject the manifest with an error saying so. It can't drop storage, network, boot, cloud-init, or vsock settings silently.

## Validation

A manifest is rejected unless:

- `api_version` is supported, the name is non-empty, and vCPUs and memory are non-zero.
- `max_vcpus` is at least `vcpus`.
- Every storage attachment has a non-empty ID and exactly one source (URI or volume ID).
- Every network ID is non-empty and not just whitespace.
- `lt` and `gt` affinity requirements have exactly one finite numeric value. Requirements within a rule are OR-ed, rules are combined by strictness, and `inverse` negates a rule.
- Cloud-init config is non-empty and has both user-data and meta-data.
- The vsock guest CID is non-zero and the socket path is absolute.

Unknown fields are rejected during deserialization too. If a new field changes semantics, it goes in a new manifest version. There's no compatibility layer for Proxmox or older unreleased Odorobo formats.

## Examples

JSON fixtures live in [`fixtures/manifest`](fixtures/manifest):

- [`minimal.json`](fixtures/manifest/minimal.json)
- [`storage-backed.json`](fixtures/manifest/storage-backed.json)
- [`networked.json`](fixtures/manifest/networked.json)
- [`cloud-init.json`](fixtures/manifest/cloud-init.json)
- [`vsock.json`](fixtures/manifest/vsock.json)

Storage in boot order, with `root` booting before `data`:

```json
"storage": [
  { "id": "root", "uri": "rbd://vms/root" },
  { "id": "data", "volume_id": "01J00000000000000000000002" }
]
```

A full manifest with vsock:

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
