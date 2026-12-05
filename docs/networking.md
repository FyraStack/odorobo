# Networking

Odorobo rewrites network references in the VM config into TAP device names that Cloud Hypervisor uses directly. We pick the TAP names ourselves instead of letting Cloud Hypervisor generate them, because Cloud Hypervisor doesn't reliably report auto-generated TAP names back in VM info after boot.

To attach a VM to a network, set a network device's `id` to a `net://` URI:

```json
{
  ...
  "net": [
    {
      "id": "net://devnet",
      "mac": "46:59:52:67:67:67"
    }
  ]
}
```

Before creating the VM, Odorobo validates the network ID, strips the `net://` prefix, and adds a TAP name. For a VM with ID `01KPB9AMVWXC2D1PF4W6E7MHWT`:

```json
{
  ...
  "net": [
    {
      "id": "devnet",
      "tap": "vmtap-7mhwt-vnet",
      "mac": "46:59:52:67:67:67"
    }
  ]
}
```

TAP names are always the same for a given VM ID and network ID:

- The format is `vmtap-<vmid-suffix>-<network-id-suffix>`.
- Both parts get truncated to fit Linux's 15-byte interface name limit.
- We keep the end of the VM ID, since ULID prefixes are timestamps and VMs created close together share them.
- Network IDs can only contain ASCII letters, digits, `_`, and `-`.

The transform only touches the config. It doesn't resolve remote or provider-backed networks, keep any kind of network inventory, or do IPv6 routing.

## Network modes

The agent supports two host networking modes:

- **Host-only NAT**: a private bridge that holds the guest gateway IP, with guest TAPs attached to it and outbound NAT through a configured upstream interface. NAT is an IPv4 masquerade rule in an nftables table that Odorobo owns.
- **Bridged**: the agent makes sure the bridge exists, is up, and has the configured host address. Attaching a physical uplink to it is up to the operator.

> [!NOTE]
> Host-only NAT is IPv4 only. The guest subnet and gateway config are IPv4 types, and making the masquerade rule dual-stack would also opt us into NAT66, which needs an actual IPv6 networking design first.

## DHCP

If DHCP is configured, the agent runs `dnsmasq` on the guest bridge and hands out leases from the configured subnet and range. This is meant for host-only networks where Odorobo owns the bridge.
