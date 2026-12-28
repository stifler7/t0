# Mobile access over Tailscale

Install Tailscale on your computer and phone and connect both devices to the same tailnet.

1. Check your detected Tailscale IP:
   ```sh
   t0 info
   ```
2. Start the daemon and leave it running in its own terminal:
   ```sh
   t0 daemon
   ```
3. In a **second terminal**, print a pairing QR code:
   ```sh
   t0 pair
   ```
4. Scan the QR code on your phone. The PWA loads directly over `http://<tailscale-ip>:7420/`, stores the bearer token in `localStorage`, and immediately strips `?token=` from the URL bar.

Keep the pairing URL and QR code private; they contain your bearer token.

## HTTPS (optional)

For HTTPS on your tailnet (never expose publicly with `tailscale funnel`):

```sh
tailscale serve --bg https / http://127.0.0.1:7420
```

## Capabilities

- View panes and hook states (`Working`, `Waiting for approval`, `Needs input`, `Done`, `Error`, `Idle`).
- Read structured JSONL transcripts (`Chat`) and send replies.
- Send `Approve` / `Deny` to supported terminals (WezTerm, Kitty, tmux).
- Mirror raw terminal output and send soft keys (`Esc`, `Tab`, `^C`, `y`, `n`, `Enter`).
- Inspect daily token usage and quota readings (`80% warn`, `95% pause`).

Windows Terminal lacks `get-text`/`send-text` IPC, so live terminal mirror and remote approvals are unavailable on that adapter.
