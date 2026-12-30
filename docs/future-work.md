# Future Work

Planned work that isn't implemented yet.

## Scheduling

- Admission control only reserves a VM's boot vCPUs. Decide whether `max_vcpus` also needs reserving before CPU hotplug is supported.
- RAM isn't overcommitted. Adding that needs testing how Cloud Hypervisor behaves under it, plus host-level safeguards.
- Maybe hold back a configurable fraction of empty agents so they can become dedicated hosts, only scheduling onto them when nothing else has capacity.

## VM state and HA

- After scheduler failover, the new scheduler needs VM state, placements, and agent membership back, and has to reconcile each agent's VMs before scheduling anything new.
- Allocate and publish a VM's MAC address when the VM is created. The router update can be async, but it can't race VM creation or hand out an address that later changes.

## Migration

- Clean up source runtime state and destination reservations after a migration, including failed or interrupted ones.
- Track active migrations scheduler-wide so a restarted process knows the source, destination, and phase of each one.
- Test vsock during live migration and fix whatever breaks before calling the two compatible.

## Networking

Host-only NAT is IPv4 only. See [Network modes](networking.md#network-modes).
