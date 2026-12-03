# Durable cluster state

Odorobo stores desired VM manifests and manager-owned placements in etcd under
`/odorobo/v1`. Records are JSON wrappers with a numeric `version`; readers reject
unsupported versions instead of interpreting them as a known schema.

## Keys and configuration

- `/odorobo/v1/vm-manifests/<vmid>` — provider-neutral `VmManifest` intent.
- `/odorobo/v1/placement/<vmid>` — owning agent hostname, create generation, and
  lifecycle (`active`, `stopping`, or `deleting`). Older version-1 records
  default to active with no generation.

Configuration is available through CLI, environment, or `config.json`:

- `etcd_endpoints` — comma-separated endpoints; defaults to
  `http://127.0.0.1:2379`.
- `etcd_username` and `ODOROBO_ETCD_PASSWORD` — optional authentication.
- `etcd_tls` and `etcd_ca_file` — enable TLS and select the CA PEM file.
- `etcd_cert_file` and `etcd_key_file` — optional client certificate and key
  for etcd clusters that require mTLS. Set both or neither.
- `etcd_timeout_ms` — request/connect timeout, default `5000`.
- `etcd_connect_attempts` — attempts for the first connection, default `3`.

Passwords are not logged or serialized and are zeroed in memory when dropped.
Startup fails if etcd is unavailable or the initial status request fails;
Odorobo does not fall back to writable process-local state.

Placements name their owner by node name: the configured `hostname`, else the
system hostname, else `/etc/machine-id`. An agent with none of those refuses to
start. Two agents reporting the same node name make that owner ambiguous, and
the scheduler refuses to act on its VMs until the names are fixed.

## Mutation and outage behavior

Each single-VM operation reads only that VM's manifest and placement, in one
etcd transaction (or one memory-store lock). Listing reads both prefixes at one
revision. An orphaned, mismatched, or undecodable pair is reported for that VM
only: scheduler startup logs and skips it, and other VMs remain manageable.
Operations on the damaged VM itself fail and leave the records for
investigation.

A create writes both records atomically before dispatch. Retrying the same
active manifest and placement is idempotent; conflicting, incomplete, or
stopping intent is rejected. A timed-out or ambiguous write/dispatch is not
destructively compensated. An agent checks the exact manifest, owner,
generation, and active lifecycle before using a cached actor or starting a
runtime. A runtime that fails to start releases its claimed runtime directory,
so the create can be retried. When the agent rejects a create and confirms that
no runtime directory is left behind, the scheduler compare-and-deletes the exact
active pair it wrote, so a failed create doesn't leave intent nothing will act
on. A create confirmation only maps the VM actor when its generation still
matches the durable placement.

The agent waits for a VM to boot off its own message loop, so a slow start
doesn't hold up status polling or other requests.

Agent startup does not spawn VMs from etcd. Scheduler startup loads paired
intent, while actor discovery remains observational: it does not recreate a VM
or assign an unplaced manifest. A durable placement is not reassigned merely
because its owner is unreachable.

Live migration is refused for VMs with durable state, since nothing moves their
placement to the destination yet.

Shutdown and delete first persist a stop marker, then contact only the recorded
owner, which validates the marker before tearing anything down:

- With a live cached VM actor, the actor tears the runtime down.
- Otherwise (agent restart, failed start, dead actor, or an earlier timed-out
  teardown), the agent inspects the VM's runtime directory. Spawn claims that
  directory exclusively and only a completed cleanup removes it, so its absence
  confirms teardown. If it exists, the VMM is shut down through its API, or,
  when the API is unreachable, cleaned up once the VMM is confirmed gone: no
  process is listening on its socket. A socket that accepts connections but does
  not answer is not confirmation. Teardown releases resources using the
  transformed VM config saved in the runtime directory.
- A VMM process owned by the agent that stops answering its API is killed and
  reaped before cleanup. Every Cloud Hypervisor API call is bounded at 10
  seconds, so a hung VMM cannot wedge its VM actor's mailbox.
- A VMM process that exits on its own (crash, OOM kill) stops its VM actor
  within about a second; the actor's teardown cleans up the runtime directory.
  The durable records stay until an explicit delete or shutdown.

A missing owner, an unconfirmed teardown, a timeout, or a teardown error leaves
the marker and both records in place; retrying the same request is safe. A
delete may take over a stuck shutdown (`stopping` becomes `deleting`, keeping
the owner and generation), but a shutdown is never accepted over a delete. Only a
confirmed teardown allows an exact owner/generation/lifecycle compare-and-delete
of the pair. Finalizing an already-absent pair is idempotent, while an
incomplete pair is rejected and retained for investigation. An etcd error
during that final transaction can have an ambiguous outcome; retry rather than
compensating destructively. If both VM records are absent, delete and shutdown
return success without dispatch.

When the owner node is gone for good, `DELETE /vms/<vmid>?force=true` (or
`odoroboctl delete --force`) finalizes the delete without contacting it. Force
only applies when no agent with the owner's name is known to the scheduler, not
when the name is ambiguous. The operator is vouching that the node is dead: a
partitioned node that comes back would keep running the VM, and its runtime
directory has to be cleaned up by hand.

Shutdown and delete currently finalize identically: there is no stopped-VM
record, so a shut-down VM is removed from durable state and is started again
with a new create.

The scheduler waits up to 60 seconds for a create or stop reply and the agent
bounds each teardown at 45 seconds, so the agent's own timeout error reaches
the caller. These waits run off the scheduler's message loop.

A pre-existing runtime directory still makes create fail rather than adopt the
runtime; delete it first. Crash recovery, automatic actor recreation, and
runtime reattachment are follow-up work (issue 101).

The etcd transactions fence paired persistence operations, not concurrent
scheduler decisions. Operate with one active mutation manager; this is not a
complete active-active scheduling protocol. `MemoryStateStore` exercises the
same versioned records, paired-state checks, and stop fences without etcd.

## Testing against etcd

The paired-state tests run against memory and, when
`ODOROBO_TEST_ETCD_ENDPOINTS` is set, against a real etcd too. They use fresh
VM IDs and remove their keys, so a development etcd is safe to use:

```bash
ODOROBO_TEST_ETCD_ENDPOINTS=http://127.0.0.1:2379 cargo test -p odorobo cluster_state
```
