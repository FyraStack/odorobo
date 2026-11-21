# VM networking

odorobo provides an EVPN-based L3 overlay for VPC networking between VMs across nodes, with VXLAN encapsulation and iBGP peering between agents.

operator setup for nodes (underlay, `config.json`, FRR baseline, bring-up order and checks) is in `docs/node-networking.md`.

## Networks

> [!NOTE]
> todo: persist this in etcd or netbox once one of them is part of the stack.

a `Network` object is a tenant-owned VPC with a unique VNI, generated from a hash of the network ID. it has a name, optional description, and a CIDR for the VPC.

the object and the registry that holds it live in process memory today, meant to be persisted and created per Stack project.

when you create a network, the manager hashes its ID to a 24-bit VNI, probing forward past the reserved values if that number is taken, and publishes the object to every known agent as a revisioned `SyncNetwork`. agents ack it, and the manager retries every five seconds until all of them have.

once an agent has the network, it creates the VRF and VXLAN devices for it (`vrf<vni>`, `vrfbr<vni>` and `vrfvx<vni>`, with the VRF on routing table `16777216 + vni`), then tells FRR to announce that VNI.

## FRR integration

odorobo talks to FRR over vtysh to create the iBGP sessions between agents and to announce per-VM routes. it changes the running config and never writes `frr.conf`.

keep the FRR config minimal: enable BGP and VRF support, and let the agent manage the rest ephemerally. the agent re-applies its whole config every 30 seconds and reconciles it across the cluster, so nothing else belongs in FRR's config.

agents discover each other with libp2p mDNS, look each other up and call `GetVtep`. with the same underlay and ASN on both sides, the higher VTEP dials the lower one and the lower accepts, which builds a full mesh of iBGP sessions. VNIs and per-VM routes then travel between them as EVPN.

## CH taps

when a VM boots with a routed network attachment, CH creates a tap device and passes it into the VM. the transform pins the tap name (`vmtap-<digest>` of the vmid and network id) so the agent knows the device before the VM boots. right after boot the agent brings the tap down (CH created it up), enslaves it to the network's VRF, stamps the `odorobo <vmid> <network-id>` alias, puts the per-tap gateway (`.1` as a `/32`) on it, installs the anti-spoof rule and `rp_filter`, and only then brings it back up: it never forwards before its guard exists. the VM's `/32` route goes in after that, because the kernel rejects a nexthop route whose device is down. FRR picks the route up through that VRF's `redistribute kernel` and announces it to the other agents as an EVPN type-5 route.

## Public addresses

the modes share one address model. the VM keeps its public `/32`, an on-link route to the gateway and a default through it, and its L2 domain ends at its tap: no bridge, no VLAN stretch, and the uplink port carries the node's MAC instead of one MAC per VM. what differs is who answers for the gateway.

| mode | who answers for the gateway | state |
|---|---|---|
| shared segment | the node, by proxy ARP; the pool is a connected route on the router | implemented |
| announced `/32`s | the router, per VM, from a BGP announcement the node sends | planned |
| NAT masquerade | the node, out of its own uplink, for guests on a private pool | planned, for development nodes |

### On the shared segment (implemented)

bring the interface up on the segment the pool lives in and leave it unnumbered. a VLAN subinterface over the trunk is the usual setup:

```shell
nmcli con add type vlan con-name odo-pub ifname odo-pub dev bond0 id 1040 ipv4.method disabled ipv6.method disabled
nmcli con up odo-pub
```

then name it in `config.json`, with the pool the router routes to this node and the gateway guests must use:

```json
{"network":{"uplink":{"interface":"odo-pub","pool":"144.225.80.0/24","gateway":"144.225.80.254"}}}
```

the block is optional and there is at most one per node. without it the node has no uplink at all, and a NIC with `uplink: true` is rejected with `this node has no uplink configured`.

a guest joins through a manifest NIC with a static address from the pool; the agent refuses an address outside it, ports on an uplink NIC, and uplink NICs without an OCI `rootfs` (the kernel's `ip=` token cannot express a `/32`):

```json
"networks": [{"id": "public", "uplink": true, "address": "144.225.80.21"}]
```

the agent moves the interface into a VRF of its own (`vrfpublic`, table `33554433`), leaves it unnumbered, puts the gateway on-link in that table and sends the guests through it. the node holds no address in the segment, and its own ARP for the router leaves with an empty sender, which routers answer. proxy ARP answers the router because the guest's `/32` route exists in the uplink VRF; an address nobody holds has no route, so it stays silent.

the tap carries no address either: its proxy ARP answers the guest's ARP for the gateway, and the guest's `/32` route, the anti-spoof rule, `rp_filter` off and `proxy_arp` on match a routed network's. holding the gateway on the tap the way a routed network does breaks the uplink, because the kernel then sources its ARP for the router from that address and the router ignores a request whose sender is not in the segment.

after a boot, check that the table has the gateway and one `/32` per guest, and that the guard lists the same TAPs:

```shell
ip -4 route show table 33554433
nft list chain ip odorobo uplink_guard
```

the router needs three things: the pool as a connected route, ARP answers for the addresses it routes to this node (proxy ARP on the uplink vif, on VyOS), and a forward policy that accepts the guests. nothing is announced, so two nodes on one segment would fight over it, and any host may claim any address in the `/24`.

same-node guests do not reach each other. two local `/32`s route between their TAPs inside the uplink VRF, so the packet skips the router that holds the policy; `uplink_guard` drops it instead. the rule sits at prerouting, because under a VRF the forward hook sees the VRF master as the ingress device and a TAP match there never fires: `iifname { <uplink taps> } ip daddr { <their addresses> } counter drop`. it is rewritten on every attach and detach and cleared when the agent starts, so it always lists the current members. traffic between nodes still takes the router.

### Announced `/32`s (planned)

> [!NOTE]
> not implemented. the router currently does static routes and connected interfaces; the announcement path below is the design.

the uplink VRF holds the uplink interface, every public tap on the node, the per-VM `/32`s and the unreachable default route every VRF gets. a VM that is also in a VPC has a second tap in that VPC's VRF, and its own routing picks the path.

announcements follow the routes: attaching a VM installs `<address>/32 dev vmtap-…`, and one `redistribute kernel` with a route-map limited to the public subnet turns its presence into an eBGP advertisement. detaching deletes the route and withdraws the address, so no FRR config churns per VM. the session runs per uplink in its own BGP instance on the uplink VRF, over the interface's link-local address with RFC 5549 next hops, since the node has no address on the segment. the node's private ASN is stripped on the way to the upstreams.

both sides filter: the node announces only the `/32`s the orchestrator assigned it, and the router accepts only those per neighbor, with a `maximum-prefix` backstop. the aggregate blackhole stays, so unallocated addresses still don't loop, and draining a node just shuts its session down and lets the blackhole take over.

IPv6 rides the same session: the `/128` transit plus any delegated `/64` is announced with the node as the next hop, which removes the orchestrator's per-VM static route pushes.

a shared per-uplink table routes between two local `/32`s directly, so the prerouting guard above drops that traffic and the router stays the only policy point on the segment.

uplinks are node-level config (`config.json`, like the EVPN underlay), not manager-synced `Network` objects, which stay for VPCs. an existing VLAN can keep running next to the announced `/32`s because both live in the same public subnet.
