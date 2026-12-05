# Storage

Odorobo lets you use URIs in place of disk paths in the VM config. Before the VM is created, a storage transformer attaches the backing device and swaps in its local path, then detaches it again when the VM goes away.

Supported schemes:

- **`file://`**: a local disk image, e.g. `file:///var/lib/odorobo/images/my-disk.qcow2`. The prefix is stripped and the path goes straight to Cloud Hypervisor. This one mostly exists to exercise the transformer API.
- **`rbd://`**: a Ceph RBD image, e.g. `rbd://my-pool/my-image`. Odorobo maps it with the `rbd` CLI and hands Cloud Hypervisor the block device.
- **`iscsi://`**: an iSCSI LUN, e.g. `iscsi://<target-ip>:<port>/<iqn>/<lun>`. Odorobo logs in with `iscsiadm` and uses `/dev/disk/by-path/ip-<target-ip>:<port>-iscsi-<iqn>-lun-<lun>`.

Put the URI in a disk's `path`:

```json
{
  ...
  "disks": [
    {
      "path": "rbd://my-pool/my-image",
      "id": "disk0",
    }
  ],
}
```

After the transform:

```json
{
  ...
  "disks": [
    {
      "path": "/dev/rbd/my-pool/my-image",
      "id": "rbd://my-pool/my-image?id=disk0",
    }
  ],
}
```

The original URI moves into `id` so teardown and provisioning hooks can tell which device belongs to which disk.

> [!NOTE]
> RBD wants Ceph's udev rule so the mapped device shows up under `/dev/rbd/<pool>/<image>`:
>
> ```
> # /etc/udev/rules.d/50-rbd.rules
> KERNEL=="rbd[0-9]*", ENV{DEVTYPE}=="disk", PROGRAM="/usr/bin/ceph-rbdnamer %k", SYMLINK+="rbd/%c"
> KERNEL=="rbd[0-9]*", ENV{DEVTYPE}=="partition", PROGRAM="/usr/bin/ceph-rbdnamer %k", SYMLINK+="rbd/%c-part%n"
> ```
>
> Ceph packages usually ship it (`ceph-common` on Fedora). Without it, the agent falls back to the kernel device name like `/dev/rbd0`.
