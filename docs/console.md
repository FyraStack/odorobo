# Console

Each VM's serial console is a UNIX socket owned by the agent at `/run/odorobo/vms/<vmid>/console.sock`. You can reach it two ways:

- connect to the socket directly on the host, e.g. with `socat`
- use the agent's WebSocket bridge at `GET /vms/{vmid}/console`, which proxies the socket in both directions

## Why a socket

During config transformation, Odorobo switches the serial console to Cloud Hypervisor's socket mode instead of host TTY passthrough. TTY passthrough doesn't work reliably with systemd-managed VM processes and breaks live migration. A graphical console isn't an option either, since Cloud Hypervisor has no QXL or virtio-gpu support.

The socket path comes from the VM ID and stays the same as long as the runtime directory exists. The socket itself is recreated when the VM restarts or migrates, so clients have to reconnect after either.

## Direct host access

```bash
sudo socat -,rawer UNIX-CONNECT:/run/odorobo/vms/01KPBBXKK0R0M09VN7G6R6R3JF/console.sock
```

`rawer` keeps your local terminal from processing the byte stream. You usually need `sudo` to get into the runtime directory. This is a raw serial stream, so line editing, ANSI handling, and scrollback all come from your terminal.

## WebSocket bridge

Connect to `ws://<agent-host>:8890/vms/<vmid>/console`. The upgrade returns `404` if the VM doesn't exist and `500` if the agent can't open the serial socket. Once it's open, bytes flow until either side disconnects.

The quickest way to check it works:

```bash
websocat --binary ws://127.0.0.1:8890/vms/my-vm/console
```

### Frames

- Client to VM:
  - `Binary` frames are written to the serial socket as-is. Send terminal input this way, not as text.
  - `Text` frames are JSON control messages.
- VM to client:
  - A `{"type":"connected","vm_id":"..."}` text frame arrives right after the upgrade, before any console data.
  - Console output arrives as `Binary` frames, chunked arbitrarily. Don't assume one frame is one line or one message.
  - Errors arrive as JSON text frames. An invalid control message gets `{"type":"error","message":"..."}` and the session stays open.
- `Ping` gets a `Pong`, and `Close` ends the session.

The bridge is transport only. Terminal emulation, ANSI parsing, scrollback, and rendering are up to the client.

### Resize

```json
{"type":"resize","cols":120,"rows":40}
```

Pixel dimensions are optional:

```json
{"type":"resize","cols":120,"rows":40,"x_pixels":960,"y_pixels":720}
```

The agent sets the window size on the host side of the console so the guest picks it up the normal way.

### Reset session

```json
{"type":"reset_session"}
```

This sends `Ctrl-C`, `Enter`, then `Ctrl-D`, trying to interrupt whatever's running, get a prompt, and log out. It's a best guess and the guest decides what those bytes mean. It works with a normal login shell or `agetty` on the serial console, but `Ctrl-D` only logs out if the foreground process treats it as EOF, so `vim`, `less`, and other raw-mode programs won't land you at a login prompt. If you need a fresh session every time, have the guest respawn `getty` on the serial console when the shell exits.

### Browser example

```js
const ws = new WebSocket("ws://127.0.0.1:8890/vms/my-vm/console");
ws.binaryType = "arraybuffer";
const encoder = new TextEncoder();
const decoder = new TextDecoder();

ws.addEventListener("open", () => {
  ws.send(encoder.encode("uname -a\n"));
  ws.send(JSON.stringify({ type: "resize", cols: 120, rows: 40 }));
});

ws.addEventListener("message", async (event) => {
  if (typeof event.data === "string") {
    const control = JSON.parse(event.data);
    if (control.type === "error") {
      console.error(control.message);
    }
    return;
  }

  const data = event.data instanceof ArrayBuffer
    ? new Uint8Array(event.data)
    : new Uint8Array(await event.data.arrayBuffer());

  const text = decoder.decode(data);
  console.log(text);
});

window.addEventListener("keydown", (event) => {
  if (event.key === "Enter") {
    ws.send(new Uint8Array([13]));
    return;
  }

  if (event.key.length === 1) {
    ws.send(encoder.encode(event.key));
  }
});

function resizeTerminal(cols, rows) {
  ws.send(JSON.stringify({ type: "resize", cols, rows }));
}

function resetSession() {
  ws.send(JSON.stringify({ type: "reset_session" }));
}
```
