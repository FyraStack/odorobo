# Cloud Hypervisor Passthrough API

The agent exposes a passthrough route for the local Cloud Hypervisor API at:

`/{vmid}/ch/{*path}`

so you can call Cloud Hypervisor's Unix-socket API over the agent's normal HTTP listener. It's meant for debugging and for endpoints that don't have a proper agent route yet. Use the agent routes when they exist, since those validate input and won't change when Cloud Hypervisor's API does.

## Path mapping

The path gets `/api/v1/` prepended and is forwarded to the VM's `ch.sock`, so `/{vmid}/ch/vm.info` becomes `/api/v1/vm.info`.

## Behavior

- Any HTTP method works
- Request bodies are forwarded as-is
- Query strings are preserved
- Headers are forwarded except `Host` and `Content-Length`, which get rebuilt for the socket request
- Cloud Hypervisor's status, headers, and body come back unchanged

## Error handling

- If the VM does not exist, the agent returns `404`
- If the agent cannot reach the VM's Cloud Hypervisor socket, the agent returns `500`
- Errors from Cloud Hypervisor itself are passed back as-is

## Examples

Fetch VM information:

```bash
curl http://127.0.0.1:8890/vms/my-vm/ch/vm.info
```

Ping the VMM:

```bash
curl http://127.0.0.1:8890/vms/my-vm/ch/vmm.ping
```

Pause a VM:

```bash
curl -X PUT http://127.0.0.1:8890/vms/my-vm/ch/vm.pause
```

Resume a VM:

```bash
curl -X PUT http://127.0.0.1:8890/vms/my-vm/ch/vm.resume
```

Resize a VM with a JSON body:

```bash
curl -X PUT \
  -H 'content-type: application/json' \
  -d '{"desired_vcpus":2,"desired_ram":1073741824}' \
  http://127.0.0.1:8890/vms/my-vm/ch/vm.resize
```

Pass through a query string:

```bash
curl "http://127.0.0.1:8890/vms/my-vm/ch/some.endpoint?foo=bar&baz=qux"
```
