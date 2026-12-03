# Odorobo

> [Umicha - Odorobo](https://youtu.be/D_UC0WJmLnc)

Stack Virtualization Platform - Powered by Cloud Hypervisor

Odorobo<sup>(robot dance)</sup> is a hypervisor platform built on top of
[Cloud Hypervisor](https://www.cloudhypervisor.org/), a lightweight
VMM built on rust-vmm, with a focus on providing lightweight,
stateful, and portable virtual machines.

VM configuration is persisted by the gateway and portable across nodes;
disk images can be backed by distributed storage for full portability, or kept node-local for simplicity.

## Components

- **Agent**: A lightweight agent that handles VM lifecycle management, including creation, deletion, and state management.
- **Gateway**: A central controller that orchestrates the deployment and management of VMs, reconciling and handling migration across nodes (unimplemented).
- **CLI**: Debugging and management command-line interface for interacting with the platform, not intended for end-users but useful for developers and operators.

The Gateway orchestrates across nodes;
Agents run on each node and manage Cloud Hypervisor instances directly via systemd.

## Usage

Odorobo Agent is meant to be run as a system agent on each bare-metal node (or a VM with nested virtualization support) that will host VMs. The agent manages the lifecycle of Cloud Hypervisor instances on the node it runs on.

Build the Agent binary with `cargo build --release` and run it on the host machine. The Agent will listen for commands from the Gateway to create, manage, and delete VMs.

```bash
# Install dependencies (fedora)
sudo dnf in -y clang-devel nftables cloud-hypervisor protobuf-compiler protobuf-devel

# Build the Agent
cargo build --release

# Run the Agent & Manager (requires write permissions to /run/odorobo)
sudo ./target/release/odorobo --manager-enabled true # or set ODOROBO_MANAGER_ENABLED=true

# Run on other boxes
sudo ./target/release/odorobo
```

Agent startup requires a reachable etcd v3 endpoint for durable cluster
state. The default is `http://127.0.0.1:2379`; configure another endpoint with
`ODOROBO_ETCD_ENDPOINTS` (comma-separated for multiple endpoints). All nodes in
a cluster must use the same etcd store. Set a stable, unique `ODOROBO_HOSTNAME`
for each node sharing that store and retain it across restarts. For systemd,
put both values in `/etc/odorobo/config.env`, loaded by the service:

```ini
ODOROBO_ETCD_ENDPOINTS=http://etcd.example.net:2379
ODOROBO_HOSTNAME=node-1
```

The [local development stack](.local/dev/README.md) includes persistent etcd.
`etcd-client` needs `protoc` and the protobuf well-known types at build time,
which Fedora ships as `protobuf-compiler` and `protobuf-devel`. This is the
persistence foundation (issue #100), not automatic VM restart or HA: run only
one active mutation manager until runtime fencing and recovery are implemented
(issue #101).

### Sentry error reporting

Sentry is initialized with the project DSN from the `sentry_dsn` field in
`odorobo/config.json`. Odorobo does not send default PII to Sentry, including
user IPs or potentially sensitive HTTP headers.

Install the CLI helper

```bash
cargo install --path odoroboctl
```

You can then use `odoroboctl` to directly interact with the Manager. Create a VM by providing a disk image with `--image`:

```bash
odoroboctl create --image file:///var/lib/odorobo/disk.img
```

The create command accepts basic VM settings. If omitted, they default to the values shown below:

| Option | Default | Description |
| --- | --- | --- |
| `--name <NAME>` | `test_vm` | VM name |
| `--vcpus <VCPUS>` | `4` | Number of virtual CPUs |
| `--memory <MEMORY>` | `4GiB` | VM memory size; accepts byte-size values such as `2GiB` or `512MiB` |

For example, to create a VM named `web` with 2 virtual CPUs and 8 GiB of memory:

```bash
odoroboctl create --image file:///var/lib/odorobo/disk.img --name web --vcpus 2 --memory 8GiB
```

The image must use a supported storage URI: `file://`, `rbd://`, or `iscsi://`. For a
local disk image, use a `file:///absolute/path` URI; the path is on the agent host.
The image can also be supplied through the `ODOROBO_VM_IMAGE` environment variable
instead of `--image`.

To connect directly on the host, connect to the VM's serial console socket in its runtime directory:

```bash
sudo socat -,rawer UNIX-CONNECT:/run/odorobo/vms/01KPBBXKK0R0M09VN7G6R6R3JF/console.sock
```

Replace the VM ID in the socket path with your VM's ID. The serial console socket is created at:

```text
/run/odorobo/vms/<vmid>/console.sock
```

See [docs/console.md](docs/console.md) for direct serial socket access, WebSocket console usage, and integration details.

For more advanced usage, Odorobo Agent also exposes a passthrough route for the local Cloud Hypervisor API, allowing you to call the full Cloud Hypervisor API directly through the agent's REST API

See `docs/ch-passthrough.md` for Cloud Hypervisor API passthrough usage.

See [docs/future-work.md](docs/future-work.md) for planned scheduler,
migration, and high-availability work that is not implemented yet.

## Note about CI Tests

Because we don't have an RVA23 runner, the `test-riscv-rva23` workflow will not actually run the test suite. It will only build the tests and verify they compile successfully.
