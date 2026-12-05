# Local Ceph and Odorobo with Compose

This directory runs the local development stack in containers:

- `ceph` provides a single-node Ceph cluster and a file-backed OSD.
- `odorobo` runs the agent, sharing Ceph's network and PID namespaces and the host's `/dev`.

Odorobo runs in a container so `rbd://` storage works without host setup. It runs `rbd device map` with the generated Ceph credentials and hands the resulting kernel block device to Cloud Hypervisor, and the container already has the credentials, device access, and shared namespaces that needs.

You need Linux and a rootful container engine. The containers are privileged because RBD mapping, Cloud Hypervisor, networking, and Ceph's daemons all need host kernel access.

## Prerequisites

Install Podman with a working Compose provider. Docker Compose v2 also works.

For Fedora, the host needs the container engine and kernel modules:

```bash
sudo dnf install -y podman podman-compose kmod
sudo modprobe rbd loop
sudo losetup -f
```

`podman compose` prefers the `docker-compose` plugin when it is installed, and that provider talks to Podman's API socket, which must be running (`systemctl --user enable --now podman.socket` for rootless, `sudo systemctl enable --now podman.socket` for rootful). If you hit `failed to connect to the docker API at unix:///run/user/<uid>/podman/podman.sock`, either enable that socket or select the standalone tool as the provider: `compose_providers = ["podman-compose"]` in `~/.config/containers/containers.conf` (or `export PODMAN_COMPOSE_PROVIDER=podman-compose`).

The engine has to be **rootful**. The Ceph container attaches its OSD file through a host loop device, and the loop driver needs `CAP_SYS_ADMIN` in the initial user namespace, which rootless containers never get (`privileged` and a `/dev` bind mount don't help). Run `sudo bash .local/dev/init.sh` and use `sudo` with the `podman compose` commands below.

You also need:

- **SELinux**: the Ceph entrypoint `chown`s its state directories and drops the daemons to the `ceph` user. On an enforcing SELinux host, container processes (`container_t`) are not allowed to chown host-created files, so bootstrap fails with `Permission denied`. Set the host to permissive (`sudo setenforce 0`, persist with `SELINUX=permissive` in `/etc/selinux/config`) or write a policy for the container domain.
- **Ceph udev rule (recommended)**: the agent prefers the stable `/dev/rbd/<pool>/<image>` device path, which the host's `udevd` creates from the rbd kernel uevent using Ceph's `50-rbd.rules` and `ceph-rbdnamer` (shipped with the Ceph package). Install them on the host (e.g. `sudo dnf install ceph-common` or copy them from the Ceph container) for stable names; without them the agent falls back to the kernel device name (e.g. `/dev/rbd0`). `rbd device map` hangs in containers with udev enabled (the default), since the CLI waits for a udev event in its own network namespace and the device shows up in the host's. That's why the agent and `test.sh` map with `--options noudev`.

The Ceph image is based on `quay.io/ceph/ceph` and starts the MON and OSD daemons itself, without `cephadm`, nested Podman, or systemd. It skips MGR because MGR's Python modules want host udev and system services the container doesn't have. The OSD is a raw file on a host loop device, set up with `ceph-osd` directly instead of `ceph-volume`.

## Usage

Initialize Ceph and start Odorobo:

```bash
sudo bash .local/dev/init.sh
```

This builds both images, starts Ceph, waits up to two minutes for it to go healthy, creates the `odorobo-blockpool/dev-disk` RBD image, and starts Odorobo in manager mode. If Ceph fails to bootstrap, it prints the last 200 Ceph log lines and exits. It uses `podman compose` if it can and `docker compose` otherwise.

Start and stop the stack without losing data. `start` only works on existing containers, so run `init.sh` again after a reset:

```bash
sudo podman compose -f .local/dev/compose.yml start ceph odorobo
sudo podman compose -f .local/dev/compose.yml stop odorobo ceph
```

Delete the containers and all Ceph state (`--volumes` removes the named volumes):

```bash
sudo podman compose -f .local/dev/compose.yml down --remove-orphans --volumes
```

Useful direct commands:

```bash
sudo podman compose -f .local/dev/compose.yml ps
sudo podman compose -f .local/dev/compose.yml logs -f ceph odorobo
sudo podman compose -f .local/dev/compose.yml exec ceph ceph -s
sudo podman compose -f .local/dev/compose.yml exec -it odorobo sh
```

`odorobo` shares Ceph's network namespace, which is why the generated Ceph config points at `127.0.0.1` for the monitor.

## Application development

The repository is mounted at `/workspace` in the Odorobo container. Rebuild and restart the application after source changes:

```bash
podman compose -f .local/dev/compose.yml build odorobo
podman compose -f .local/dev/compose.yml up -d odorobo
podman compose -f .local/dev/compose.yml logs -f odorobo
```

The container limits Cargo to two build jobs so the first release build doesn't eat your laptop. Raise it with `CARGO_BUILD_JOBS=4 bash .local/dev/init.sh`.

The agent runs as:

```text
cargo run --release -p odorobo -- --manager-enabled true
```

Its runtime directory, `/run/odorobo`, only exists inside the container. Cloud Hypervisor processes and RBD devices share the agent's namespaces.

## Verify the image

Run Ceph commands inside the Ceph container:

```bash
podman compose -f .local/dev/compose.yml exec ceph rbd \
  --conf=/etc/ceph/ceph.conf --id=odorobo \
  --keyfile=/var/lib/odorobo-ceph/client.odorobo.key \
  ls --pool odorobo-blockpool
```

You should see `dev-disk`. `HEALTH_WARN` is normal here, since there's one monitor, no redundancy, and no MGR.

Don't map the image from the host. Use a manifest with `rbd://odorobo-blockpool/dev-disk` and let the agent map it, so you're testing the real code path.

## Configuration

The following environment variables can be set before `init.sh` or passed through Compose:

```bash
CEPH_IMAGE=quay.io/ceph/ceph:v20.2.3
CEPH_MON_IP=127.0.0.1
CEPH_POOL=odorobo-blockpool
CEPH_CLIENT=odorobo
CEPH_IMAGE_NAME=dev-disk
CEPH_IMAGE_SIZE=1G
CEPH_OSD_SIZE=10G
```

Leave `CEPH_MON_IP` at `127.0.0.1` unless you change the network layout, in which case it has to be reachable from both services.

## End-to-end test

`test.sh` boots a guest OS via rust-hypervisor-firmware (UEFI, no
direct kernel boot) from the `odorobo-blockpool/dev-disk` RBD image, then
hands the serial console to you so you can log in and verify by hand:

```bash
sudo bash .local/dev/test.sh
```

The default image is Fedora 44 Cloud Base (login `fedora`/`fedora`), but
rust-hypervisor-firmware 0.5.0 can't load GRUB from newer distro images
([cloud-hypervisor/rust-hypervisor-firmware#412](https://github.com/cloud-hypervisor/rust-hypervisor-firmware/issues/412),
also in HACKING.md). It finds the EFI partition and bootloader on the RBD disk,
then fails with `Error loading executable: FileError`. Ubuntu 22.04 (jammy),
which the firmware was developed against, boots all the way to a login prompt.
Use the `IMAGE_URL`/`IMAGE_SHA256` overrides (the qcow2 generic image converted
with `qemu-img convert -f qcow2 -O raw`, then xz-compressed):

```bash
IMAGE_URL="https://cloud-images.ubuntu.com/jammy/current/jammy-server-cloudimg-amd64-raw.img.xz" \
IMAGE_SHA256=28bd1513fb0903e37a483279d83fd34b79ddf9785c3d033df99067e14fc1abdc \
  sudo bash .local/dev/test.sh
```

(For the jammy run, log in as `ubuntu`/`ubuntu` if the image allows password
login; the login prompt itself proves the OS booted.)

It caches the firmware and image in `test-assets/`, writes the image into the
pool with a host-side `dd` into the mapped RBD device, creates the VM through
the agent with a firmware boot, watches the boot stages, and cleans up after
you detach. The comment at the top of `test.sh` lists the steps and overrides.

## Layout

- `init.sh`: builds and starts the stack, waits for Ceph, and prints logs if bootstrap fails.
- `test.sh`: the end-to-end firmware boot test, run from the host.
- `compose.yml`: the Ceph and Odorobo services.
- `ceph/Containerfile`: pinned Ceph image.
- `ceph/entrypoint.sh`: MON bootstrap, OSD setup, pool/client/image provisioning, and daemon lifecycle.
- `odorobo/Containerfile`: the Odorobo dev image.
- `test-assets/`: firmware and guest image downloaded by `test.sh`, ignored by git.

Ceph state and the generated credentials live in named volumes (`ceph_etc`, `ceph_lib`, `ceph_log`, `ceph_run`, `ceph_osd`, `ceph_creds`). `ceph_creds` is mounted read-only into Odorobo. `compose down --volumes` removes them all.

Don't use this for production. It has one monitor, one OSD, no redundancy, and privileged containers.
