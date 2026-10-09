# Odorobo VM manifest contract

The Odorobo VM manifest is the provider-neutral description of VM intent. It is
not a Cloud Hypervisor `VmConfig`; the Cloud Hypervisor driver owns conversion,
node-local paths, and runtime details. The current contract is version `1` and
is represented by `odorobo::manifest::VmManifest`.

## Existing field inventory

The legacy `VirtualMachine` model in `odorobo/src/types.rs` currently combines
intent and runtime data: `VMData` contains identity, name, vCPU limits, memory,
an image, volumes, and network IDs, while `VirtualMachine` adds node, status,
metadata, and affinity. The manifest separates those concerns so the control
plane can provide stable intent without depending on the legacy shape.

The Cloud Hypervisor driver consumes compute and boot settings, resolves
network and storage references through node-local transforms, and translates
cloud-init into a NoCloud seed disk. Firmware and serial/platform defaults are
driver-owned. Vsock is passed to Cloud Hypervisor directly after the node-local
agent allocates or reserves its guest CID.

## State ownership

`desired` is supplied by the control plane and is the source of truth for what
Odorobo should provision. It contains:

- `metadata`: stable name, labels, and annotations.
- `compute`: boot vCPUs, optional scaling ceiling, and memory in bytes.
- `storage`: ordered storage attachments. An attachment references either a storage URI or a
  provisioned volume ID. The array order is the attachment order and preferred disk boot
  order: the first attachment is the preferred boot disk, followed by later attachments.
  Cloud Hypervisor has no per-disk boot index, so providers must preserve this order when
  translating the manifest. The control plane owns attachment identity and ordering; the
  provider driver/storage transform resolves the URI or volume ID to a node-local device path.
  Current URI support and attachment lifecycle are documented in [the storage contract](storage.md).
- `networks`: stable network IDs and optional guest MAC addresses. The control plane owns
  the attachment identity and requested MAC; the provider networking transform resolves
  the network to a host interface or tap device.
- `placement`: scheduling hints, including an optional node, required node labels,
  and affinity rules. Affinity rules support required or weighted-preferred
  VM/agent matching; `inverse` selects anti-affinity, with OR-ed
  label/annotation requirements.
- `boot`: whether to start after provisioning and optional firmware/kernel/
  command-line intent.
- `cloud_init`: paired NoCloud user-data and meta-data, plus optional
  vendor-data. The Cloud Hypervisor driver attaches them as a read-only
  `CIDATA` seed disk.
- `vsock`: optional guest CID. If it's omitted, the node-local agent allocates
  one and reports it under `observed.vsock_guest_cid`, leaving
  `desired.vsock.guest_cid` unset so another node can allocate its own. A
  requested CID that's already in use on the node fails creation. The host-side
  socket isn't part of the manifest. The driver derives it and reports it as
  `observed.vsock_socket`.

See [guest provisioning](provisioning.md) for guest requirements, CID leases,
and migration limits.

`observed` is reported by Odorobo and is never used as desired input. It records
status, the node currently running the VM, the provider's runtime state, an
error message when applicable, and the effective node-local vsock guest CID and
host-side vsock socket path (`vsock_socket`), which the driver always places in
the VM runtime directory.
Cloud Hypervisor configuration and generated paths are observed/driver-owned
implementation details, not manifest fields.

Providers may reject a valid manifest field when they cannot implement it, but
must report that explicitly. They must not silently discard storage, network,
boot, cloud-init, or vsock intent.

## Validation and evolution

A manifest must use a supported `api_version`, have a non-empty metadata name,
non-zero vCPUs and memory, and satisfy these relationships:

- `max_vcpus` must be at least `vcpus`.
- Every storage attachment must have a non-empty ID and exactly one usable source (URI or volume reference).
  Storage order must be preserved when attachments are translated to the provider.
- Affinity requirements within a rule are OR-ed; rules are combined according to
  their strictness, and `inverse` negates a rule's result. `lt` and `gt` comparisons require exactly one
  finite numeric value.
- Every network must have a non-empty, non-whitespace ID.
- Cloud-init must provide non-empty user-data and meta-data together,
  meta-data must declare an `instance-id`, and vendor-data, if present, must
  not be empty. Keep the snippets well under
  1 MiB, the actor request limit for the whole manifest.
- An explicit vsock guest CID must be between 3 and 4294967294.

Invalid field combinations are rejected during deserialization, as are unknown
fields, rather than silently interpreted. New fields should be added in a future manifest version when they
change semantics; unreleased formats do not require Proxmox compatibility
layers. Providers may reject a valid manifest field they cannot implement, with
a clear unsupported-field error, rather than dropping it. This contract is
therefore intentionally forward-evolving, not a compatibility layer for
Proxmox or unreleased Odorobo formats.

## Examples

Representative JSON fixtures are in [`fixtures/manifest`](fixtures/manifest):

- [`minimal.json`](fixtures/manifest/minimal.json)
- [`storage-backed.json`](fixtures/manifest/storage-backed.json)
- [`networked.json`](fixtures/manifest/networked.json)
- [`cloud-init.json`](fixtures/manifest/cloud-init.json)
- [`vsock.json`](fixtures/manifest/vsock.json)

For example, storage attachments are listed in preferred disk boot order. Here `root` is
presented before `data`:

```json
"storage": [
  { "id": "root", "uri": "rbd://vms/root" },
  { "id": "data", "volume_id": "01J00000000000000000000002" }
]
```

For example:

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
    "vsock": { "guest_cid": 42 }
  }
}
```
