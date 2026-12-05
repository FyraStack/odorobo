# Odorobo

> [Umicha - Odorobo](https://youtu.be/D_UC0WJmLnc)

Stack Virtualization Platform - Powered by Cloud Hypervisor

Odorobo<sup>(robot dance)</sup> is a hypervisor platform built on
[Cloud Hypervisor](https://www.cloudhypervisor.org/), a lightweight
VMM built on rust-vmm, for running stateful VMs that can move between nodes.

The gateway keeps VM configuration so it isn't tied to one node. Disk images can live on distributed storage so the whole VM can move, or stay node-local if you don't need that.

## Components

- **Agent**: runs on each node and creates, deletes, and manages the Cloud Hypervisor instances there.
- **Gateway**: the central controller that decides where VMs go and handles reconciliation and migration across nodes (unimplemented).
- **CLI**: a debugging and management tool for developers and operators, not end users.

## Usage

Run the agent as a system service on every bare-metal node (or nested-virt VM) that hosts VMs. It takes commands from the gateway to create, manage, and delete VMs.

```bash
# Install dependencies (fedora)
sudo dnf in -y clang-devel nftables cloud-hypervisor

# Build the Agent
cargo build --release

# Run the Agent & Manager (requires write permissions to /run/odorobo)
sudo ./target/release/odorobo --manager-enabled # or set ODOROBO_MANAGER_ENABLED=true

# Run on other boxes
sudo ./target/release/odorobo
```

You can run multiple managers for load balancing and HA, but you don't have to.

### Sentry error reporting

Sentry uses the DSN from `sentry_dsn` in `odorobo/config.json`. Default PII like user IPs and HTTP headers isn't sent.

### CLI

Install the CLI helper:

```bash
cargo install --path odoroboctl
```

`odoroboctl` talks to the manager directly. Create a VM from a disk image with `--image`:

```bash
odoroboctl create --image file:///var/lib/odorobo/disk.img
```

Other settings and their defaults:

| Option | Default | Description |
| --- | --- | --- |
| `--name <NAME>` | `test_vm` | VM name |
| `--vcpus <VCPUS>` | `4` | Number of virtual CPUs |
| `--memory <MEMORY>` | `4GiB` | VM memory size; accepts byte-size values such as `2GiB` or `512MiB` |

For example, a VM named `web` with 2 vCPUs and 8 GiB of memory:

```bash
odoroboctl create --image file:///var/lib/odorobo/disk.img --name web --vcpus 2 --memory 8GiB
```

The image has to be a `file://`, `rbd://`, or `iscsi://` URI. `file:///absolute/path` points at a path on the agent host.
You can also set `ODOROBO_VM_IMAGE` instead of passing `--image`.

To get a serial console on the host, connect to the VM's console socket:

```bash
sudo socat -,rawer UNIX-CONNECT:/run/odorobo/vms/01KPBBXKK0R0M09VN7G6R6R3JF/console.sock
```

The socket lives at `/run/odorobo/vms/<vmid>/console.sock`. See [docs/console.md](docs/console.md) for the WebSocket console too.

The agent can also pass requests straight through to the VM's Cloud Hypervisor API. See [docs/ch-passthrough.md](docs/ch-passthrough.md).

Planned scheduler, migration, and HA work is in [docs/future-work.md](docs/future-work.md).

## Note about CI Tests

We don't have an RVA23 runner, so the `test-riscv-rva23` workflow only checks that the tests compile. It doesn't run them.
