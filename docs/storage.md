# VM storage contract

Odorobo takes storage attachments from the manifest's ordered `desired.storage`
list. Each attachment has a stable ID, one source (`uri` or `volume_id`), and
an optional `read_only` flag. When creating a VM, the Cloud Hypervisor driver
resolves each URI to a host-local file or block device path. `volume_id`
resolution isn't defined yet, so use a URI.

The supported URI schemes are `file://`, `rbd://`, and `iscsi://`. Odorobo
attaches existing storage and never creates, copies, resizes, or deletes
images. Deleting a VM releases its attachments but leaves the backing files,
RBD images, and iSCSI LUNs alone.

The first storage entry is the preferred boot disk, and the driver keeps the
manifest's disk order.

## Local file images

Use an absolute `file://` URI:

```json
{ "id": "root", "uri": "file:///var/lib/odorobo/images/root.raw" }
```

The file has to exist on the node running the VM, be readable (and writable
unless the attachment is read-only) by the service account, and be visible
inside Cloud Hypervisor's mount namespace. There's nothing to unmap on
teardown.

## Ceph RBD images

Use `rbd://<pool>/<image>` for an existing image:

```json
{
  "id": "root",
  "uri": "rbd://odorobo-vms/root-01",
  "read_only": false
}
```

Pool and image names use ASCII letters, digits, `.`, `_`, or `-`, can't be
empty or start with `-`, and are case-sensitive as in Ceph. The URI must have
exactly one image segment and no credentials, port, query, fragment,
namespace, or snapshot, so `rbd://pool/ns/image` and `rbd://pool/image@snap`
are rejected. Odorobo also rejects any URI that URL parsing would rewrite (dot
segments, stray whitespace, uppercase schemes) so an ambiguous URI can't select
a different image than the one it tracks.

`read_only: true` makes the Cloud Hypervisor disk read-only. Reference counting
keeps a shared mapping from being unmapped under another VM, but it doesn't make
concurrent writers safe. Only share a writable image when the guest filesystem
is built for multiple writers. Read-only sharing is the safe default.

### Node setup

Each node needs the `rbd` CLI (from `ceph-common`), the kernel RBD module,
permission to map block devices, and access to the cluster. Ceph release
Nautilus or newer is required, since Odorobo reads the `namespace` field from
`rbd device list --format json`. These optional environment variables are passed
through to `rbd`, and every RBD attachment on the node uses the same client:

| Environment variable | `rbd` option | Purpose |
| --- | --- | --- |
| `CEPH_CONFIG` | `--conf` | Ceph configuration file path |
| `CEPH_ID` | `--id` | Ceph client identity, such as `odorobo` |
| `CEPH_KEYFILE` | `--keyfile` | Path to the client key file. Never put key contents in a manifest |
| `CEPH_CLUSTER` | `--cluster` | Ceph cluster name |

Keep key files readable only by the Odorobo service account, and grant the
client only the pool capabilities the node needs.

The driver prefers the stable `/dev/rbd/<pool>/<image>` link from Ceph's udev
rule. Without the rule, it falls back to the kernel device (`/dev/rbdN`). Most
Ceph packages ship the rule. If yours doesn't, install it as
`/etc/udev/rules.d/50-rbd.rules`:

```udev
KERNEL=="rbd[0-9]*", ENV{DEVTYPE}=="disk", PROGRAM="/usr/bin/ceph-rbdnamer %k", SYMLINK+="rbd/%c"
KERNEL=="rbd[0-9]*", ENV{DEVTYPE}=="partition", PROGRAM="/usr/bin/ceph-rbdnamer %k", SYMLINK+="rbd/%c-part%n"
```

### Which mapping is Odorobo's

`rbd device map` happily maps an already-mapped image a second time, and
`rbd device unmap <pool>/<image>` drops whichever mapping it finds first. To
avoid unmapping someone else's device, Odorobo records the device node that
`rbd device map` prints (like `/dev/rbd3`) in the VM's storage lease and later
unmaps that exact device. A stable link is only used for an Odorobo-created
mapping when it points at the recorded device.

If the listing right after the map shows more than one mapping of the image, or
the printed device doesn't match it, Odorobo keeps the mapping as its own but
with no recorded device. Teardown then refuses to unmap it, and the resource
stays blocked until an operator sorts it out.

Odorobo maps with `--options noudev` because the `rbd` CLI otherwise waits for
a udev event in its own network namespace, which never arrives inside a
container.

## iSCSI LUNs

iSCSI URIs must be exactly `iscsi://<portal>[:<port>]/<iqn>/<lun>`. The port
defaults to 3260. The LUN is required and must be plain decimal digits that fit
in 32 bits, optionally written `lun<n>`. A malformed or out-of-range LUN, extra
path segments, credentials (`user:secret@`), a query or fragment, or a
percent-encoded portal or IQN is rejected before login instead of falling back
to LUN 0. Configure CHAP credentials in the open-iscsi node record.

After login, the driver waits up to 10 seconds for udev to create the LUN's
`/dev/disk/by-path/ip-<address>:<port>-iscsi-<iqn>-lun-<n>` link. It's named the
way systemd's `path_id` names it: IPv6 addresses appear without brackets, and
LUNs of 256 or more use the `lun-0x…` form.

## Attachment lifecycle

The control plane owns the attachment ID, source, read-only setting, and disk
order. On the node, the storage provider owns mapping and cleanup, and Cloud
Hypervisor only sees the resolved path.

Before mapping or logging in, the provider records which VM is acquiring the
resource. Once a VM's acquisitions finish, its owned leases are written to
`storage-leases.json` in its runtime directory, so a restarted agent rebuilds
its reference counts and still releases them on teardown.

VMs using the same resource share one acquisition and bump its reference count.
After a VM's process exits, teardown drops its lease, and an Odorobo-owned
mapping or session is detached only when its last lease goes. A mapping that
existed before Odorobo touched it is borrowed and never detached. Releasing an
already-released lease is a no-op.

Operations on the same resource are serialized, and unrelated resources don't
wait on each other. iSCSI login and RBD map get longer command timeouts (150s
and 90s) than other storage commands (30s).

When an attach or detach command fails, Odorobo checks whether the resource is
actually present (the iSCSI session in sysfs, or `rbd device list`) and records
that instead of guessing. If the check fails too, the error is returned and the
next attempt checks again.

A failed release keeps the VM as a holder and blocks new borrowers of that
resource until a retry succeeds. The delete retry refuses to run while the VM's
old VMM is still alive. Don't manually unmap a device while a VM that might be
using it is still running.

## Tests

Lifecycle tests use fake storage providers to cover shared leases, borrowed
mappings, partial failures, ambiguous command results, retries, restarts, and
idempotent cleanup without a live Ceph cluster. The local Ceph development
environment is documented in [`.local/dev/README.md`](../.local/dev/README.md).
