//! Cloud Hypervisor-specific conversion of the Odorobo VM manifest.
//!
//! The manifest is intentionally provider-neutral. This module is the only
//! place where the Cloud Hypervisor `VmConfig` representation is assembled
//! from manifest intent.

use cloud_hypervisor_client::models::{
    CpusConfig, DiskConfig, FsConfig, ImageType, MemoryConfig, NetConfig, PayloadConfig,
    PlatformConfig, VmConfig, VsockConfig,
};
use stable_eyre::{Result, eyre::eyre};

use crate::ch_driver::containers;
use crate::manifest::{Storage, VmManifest};

/// Convert a validated Odorobo manifest to a Cloud Hypervisor configuration.
///
/// This is the provider boundary: callers provide only Odorobo intent, while
/// this module chooses Cloud Hypervisor defaults and emits logical storage and
/// network references for the node-local transform pipeline to resolve.
/// Fields without a defined Cloud Hypervisor transport are rejected rather than
/// silently omitted.
pub fn to_vm_config(manifest: &VmManifest) -> Result<VmConfig> {
    manifest.validate()?;

    let desired = &manifest.desired;
    // Keep URI-backed disks logical until StorageDriverTransformer resolves them
    // to node-local paths. This preserves enough source identity for teardown.
    // Cloud Hypervisor has no per-disk boot index; it uses the disks array
    // order when selecting a bootable device. Keep the manifest order intact.
    let disks = desired
        .storage
        .iter()
        .map(storage_to_disk)
        .collect::<Result<Vec<_>>>()?;
    // NetworkTransform recognizes these net:// IDs and assigns deterministic TAP
    // names without making the provider-neutral manifest host-specific.
    let networks = desired
        .networks
        .iter()
        .map(|network| NetConfig {
            id: Some(format!("net://{}", network.id)),
            mac: Some(network.mac(manifest.id)),
            ..Default::default()
        })
        .collect::<Vec<_>>();

    if desired.cloud_init.is_some() {
        return Err(eyre!(
            "Cloud Hypervisor cloud-init conversion is not implemented yet"
        ));
    }
    // Unlike cloud-init, vsock has a direct Cloud Hypervisor representation, so
    // the declarative manifest fields can be passed through without a sidecar.
    let vsock = desired.vsock.as_ref().map(|vsock| VsockConfig {
        cid: i64::from(vsock.guest_cid),
        socket: vsock.socket.clone(),
        id: Some("odorobo-vsock".to_owned()),
        ..Default::default()
    });

    // Container rootfs: the agent serves a digest-pinned composefs layer
    // stack of the OCI image over virtiofs (see containers.rs). The fs device's
    // socket lives in the VM runtime dir, where containers::mount_rootfs and the
    // actor's virtiofsd supervisor put it. A second share carries the image's
    // OCI config document for the guest init. vhost-user requires shared guest
    // memory, so rootfs VMs always boot with memory shared=on. Boot defaults
    // to the tiny microvm kernel + initramfs unless the manifest overrides
    // them; the init mounts the virtiofs root itself.
    let has_rootfs = desired.rootfs.is_some();
    let fs = has_rootfs.then(|| {
        let socket = containers::socket_path_for(&manifest.id.to_string());
        let mut rootfs = FsConfig::new(
            containers::ROOTFS_TAG.to_owned(),
            socket.display().to_string(),
            1,
            1024,
        );
        rootfs.id = Some("odorobo-rootfs".to_owned());
        vec![rootfs]
    });
    let kernel = desired
        .boot
        .kernel
        .clone()
        .or_else(|| has_rootfs.then(|| containers::MICROVM_KERNEL_PATH.to_owned()));
    let initramfs = desired
        .boot
        .initramfs
        .clone()
        .or_else(|| has_rootfs.then(|| containers::MICROVM_INITRAMFS_PATH.to_owned()));
    let cmdline = desired
        .boot
        .cmdline
        .clone()
        .or_else(|| has_rootfs.then(|| containers::DEFAULT_ROOTFS_CMDLINE.to_owned()));

    Ok(VmConfig {
        cpus: Some(CpusConfig {
            boot_vcpus: i32::try_from(desired.compute.vcpus)
                .map_err(|_| eyre!("vCPU count exceeds Cloud Hypervisor limits"))?,
            max_vcpus: i32::try_from(desired.compute.max_vcpus.unwrap_or(desired.compute.vcpus))
                .map_err(|_| eyre!("maximum vCPU count exceeds Cloud Hypervisor limits"))?,
            ..Default::default()
        }),
        memory: Some(MemoryConfig {
            size: i64::try_from(desired.compute.memory_bytes)
                .map_err(|_| eyre!("memory size exceeds Cloud Hypervisor limits"))?,
            shared: has_rootfs.then_some(true),
            ..Default::default()
        }),
        payload: PayloadConfig {
            firmware: desired.boot.firmware.clone().or_else(|| {
                // Only default to the firmware when doing a firmware boot
                // (no kernel specified). Direct kernel boot must not set a
                // firmware, or Cloud Hypervisor rejects the config with
                // "Specifying a kernel is not supported when a firmware is
                // provided".
                if kernel.is_some() {
                    None
                } else {
                    Some("/var/lib/odorobo/CLOUDHV.fd".to_owned())
                }
            }),
            kernel,
            initramfs,
            cmdline,
            ..Default::default()
        },
        disks: (!disks.is_empty()).then_some(disks),
        net: (!networks.is_empty()).then_some(networks),
        vsock,
        fs,
        platform: Some(PlatformConfig {
            serial_number: Some("ds=nocloud".to_owned()),
            ..Default::default()
        }),
        ..Default::default()
    })
}

/// Build a logical disk config while retaining the source URI for the storage
/// transform. Volume IDs are rejected until their resolution contract defines
/// how an agent obtains a device path.
fn storage_to_disk(storage: &Storage) -> Result<DiskConfig> {
    let path = match (&storage.uri, storage.volume_id) {
        (Some(uri), None)
            if uri.starts_with("file://")
                || uri.starts_with("rbd://")
                || uri.starts_with("iscsi://") =>
        {
            uri.clone()
        }
        (Some(uri), None) => {
            return Err(eyre!(
                "storage {} URI scheme is unsupported: {uri}",
                storage.id
            ));
        }
        (None, Some(volume_id)) => {
            return Err(eyre!(
                "storage {} references volume {volume_id}; volume resolution contract is not defined yet",
                storage.id
            ));
        }
        _ => return Err(eyre!("storage {} has no usable source", storage.id)),
    };

    Ok(DiskConfig {
        id: Some(storage.id.clone()),
        path: Some(path),
        readonly: Some(storage.read_only),
        image_type: Some(ImageType::Raw),
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::{Boot, Compute, DesiredState, Metadata};
    use ulid::Ulid;

    fn minimal() -> VmManifest {
        VmManifest {
            api_version: crate::manifest::MANIFEST_VERSION,
            id: Ulid::generate(),
            desired: DesiredState {
                metadata: Metadata {
                    name: "test".to_owned(),
                    ..Default::default()
                },
                compute: Compute {
                    vcpus: 2,
                    memory_bytes: 1024,
                    ..Default::default()
                },
                boot: Boot::default(),
                ..Default::default()
            },
            observed: None,
        }
    }

    #[test]
    fn converts_compute_and_defaults() {
        let config = to_vm_config(&minimal()).expect("minimal manifest converts");
        assert_eq!(config.cpus.expect("cpus").boot_vcpus, 2);
        assert_eq!(config.memory.expect("memory").size, 1024);
        assert_eq!(
            config.platform.expect("platform").serial_number.as_deref(),
            Some("ds=nocloud")
        );
    }

    #[test]
    fn firmware_default_only_for_firmware_boot() {
        // No kernel, no explicit firmware -> defaults to the firmware.
        let config = to_vm_config(&minimal()).expect("minimal manifest converts");
        assert_eq!(
            config.payload.firmware.as_deref(),
            Some("/var/lib/odorobo/CLOUDHV.fd")
        );

        // Kernel set, no explicit firmware -> no firmware (direct kernel boot).
        let mut manifest = minimal();
        manifest.desired.boot.kernel = Some("/tmp/vmlinuz".to_owned());
        let config = to_vm_config(&manifest).expect("kernel manifest converts");
        assert_eq!(config.payload.firmware, None);
        assert_eq!(config.payload.kernel.as_deref(), Some("/tmp/vmlinuz"));

        // Explicit firmware wins even when a kernel is also set.
        let mut manifest = minimal();
        manifest.desired.boot.kernel = Some("/tmp/vmlinuz".to_owned());
        manifest.desired.boot.firmware = Some("/custom/fw.fd".to_owned());
        let config = to_vm_config(&manifest).expect("explicit firmware manifest converts");
        assert_eq!(config.payload.firmware.as_deref(), Some("/custom/fw.fd"));
    }

    #[test]
    fn converts_rootfs_to_fs_shared_memory_and_direct_kernel_boot() {
        let mut manifest = minimal();
        manifest.desired.rootfs = Some(crate::manifest::Rootfs {
            oci: "docker://busybox:latest".to_owned(),
            mode: crate::manifest::RootfsMode::ReadOnly,
            stdin: false,
            entrypoint: None,
            cmd: None,
        });
        let config = to_vm_config(&manifest).expect("rootfs manifest converts");

        // one fs device: the share carries the rootfs and the image config
        let fs = config.fs.as_ref().expect("fs device for rootfs");
        assert_eq!(fs.len(), 1);
        assert_eq!(fs[0].tag, "rootfs");
        assert_eq!(
            fs[0].socket,
            format!("/run/odorobo/vms/{}/rootfs.sock", manifest.id)
        );
        assert_eq!(fs[0].num_queues, 1);

        // vhost-user requires shared guest memory
        assert_eq!(config.memory.expect("memory").shared, Some(true));

        // direct kernel boot defaults (tiny microvm kernel + PID 1 initramfs)
        assert_eq!(
            config.payload.kernel.as_deref(),
            Some(super::containers::MICROVM_KERNEL_PATH)
        );
        assert_eq!(
            config.payload.initramfs.as_deref(),
            Some(super::containers::MICROVM_INITRAMFS_PATH)
        );
        assert_eq!(
            config.payload.cmdline.as_deref(),
            Some(super::containers::DEFAULT_ROOTFS_CMDLINE)
        );
        assert_eq!(config.payload.firmware, None);
    }

    #[test]
    fn rootfs_boot_overrides_win() {
        let mut manifest = minimal();
        manifest.desired.rootfs = Some(crate::manifest::Rootfs {
            oci: "docker://busybox:latest".to_owned(),
            mode: crate::manifest::RootfsMode::Ephemeral,
            stdin: false,
            entrypoint: None,
            cmd: None,
        });
        manifest.desired.boot.kernel = Some("/custom/vmlinux".to_owned());
        manifest.desired.boot.initramfs = Some("/custom/initramfs.img".to_owned());
        manifest.desired.boot.cmdline = Some("console=hvc0".to_owned());
        let config = to_vm_config(&manifest).expect("rootfs manifest converts");
        assert_eq!(config.payload.kernel.as_deref(), Some("/custom/vmlinux"));
        assert_eq!(
            config.payload.initramfs.as_deref(),
            Some("/custom/initramfs.img")
        );
        assert_eq!(config.payload.cmdline.as_deref(), Some("console=hvc0"));
    }

    #[test]
    fn non_rootfs_vms_have_no_fs_device_and_keep_firmware_default() {
        let config = to_vm_config(&minimal()).expect("minimal converts");
        assert!(config.fs.is_none());
        assert_eq!(config.memory.expect("memory").shared, None);
        assert_eq!(
            config.payload.firmware.as_deref(),
            Some("/var/lib/odorobo/CLOUDHV.fd")
        );
    }

    #[test]
    fn converts_networks_for_the_transform_pipeline() {
        let mut manifest = minimal();
        manifest.desired.networks.push(crate::manifest::Nic {
            id: "private".to_owned(),
            mac_address: Some("02:00:00:00:00:01".to_owned()),
            address: None,
            ports: Vec::new(),
            uplink: false,
        });
        manifest.desired.networks.push(crate::manifest::Nic {
            id: "public".to_owned(),
            ..Default::default()
        });
        let config = to_vm_config(&manifest).expect("network manifest converts");
        let networks = config.net.expect("network config");
        assert_eq!(networks[0].id.as_deref(), Some("net://private"));
        assert_eq!(networks[0].mac.as_deref(), Some("02:00:00:00:00:01"));
        assert_eq!(
            networks[1].mac,
            Some(manifest.desired.networks[1].mac(manifest.id)),
            "a NIC without a requested MAC reaches Cloud Hypervisor with the derived one"
        );
    }

    #[test]
    fn preserves_manifest_storage_order_for_cloud_hypervisor_boot() {
        let mut manifest = minimal();
        manifest.desired.storage = vec![
            Storage {
                id: "data".to_owned(),
                uri: Some("file:///var/lib/data.img".to_owned()),
                ..Default::default()
            },
            Storage {
                id: "root".to_owned(),
                uri: Some("file:///var/lib/root.img".to_owned()),
                ..Default::default()
            },
        ];

        let config = to_vm_config(&manifest).expect("ordered storage manifest converts");
        let disks = config.disks.as_ref().expect("disk configs");
        let serialized = serde_json::to_value(&config).expect("config serializes");

        assert_eq!(
            disks
                .iter()
                .filter_map(|disk| disk.id.as_deref())
                .collect::<Vec<_>>(),
            ["data", "root"]
        );
        assert_eq!(serialized["disks"][0]["id"].as_str(), Some("data"));
        assert_eq!(serialized["disks"][1]["id"].as_str(), Some("root"));
    }

    #[test]
    fn converts_multiple_storage_attachments_for_storage_transforms() {
        let mut manifest = minimal();
        manifest.desired.storage = vec![
            Storage {
                id: "root".to_owned(),
                uri: Some("rbd://pool/root".to_owned()),
                ..Default::default()
            },
            Storage {
                id: "data".to_owned(),
                uri: Some("file:///var/lib/data.img".to_owned()),
                read_only: true,
                ..Default::default()
            },
        ];
        let config = to_vm_config(&manifest).expect("storage manifest converts");
        let disks = config.disks.expect("disk configs");
        assert_eq!(disks.len(), 2);
        assert_eq!(disks[0].id.as_deref(), Some("root"));
        assert_eq!(disks[0].path.as_deref(), Some("rbd://pool/root"));
        assert_eq!(disks[1].id.as_deref(), Some("data"));
        assert_eq!(disks[1].readonly, Some(true));
    }

    #[test]
    fn converts_vsock_configuration() {
        let mut manifest = minimal();
        manifest.desired.vsock = Some(crate::manifest::Vsock {
            guest_cid: 42,
            socket: "/run/odorobo/vsock.sock".to_owned(),
        });
        let config = to_vm_config(&manifest).expect("vsock manifest converts");
        let vsock = config.vsock.expect("vsock config");
        assert_eq!(vsock.cid, 42);
        assert_eq!(vsock.socket, "/run/odorobo/vsock.sock");
        assert_eq!(vsock.id.as_deref(), Some("odorobo-vsock"));
    }

    #[test]
    fn rejects_cloud_init_without_a_transport_contract() {
        let mut manifest = minimal();
        manifest.desired.cloud_init = Some(crate::manifest::CloudInit {
            user_data: Some("#cloud-config\n".to_owned()),
            meta_data: Some("instance-id: test\n".to_owned()),
        });
        let error = to_vm_config(&manifest).expect_err("cloud-init transport is not defined");
        assert!(error.to_string().contains("cloud-init"));
    }
}
