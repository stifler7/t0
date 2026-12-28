# Tailscale Direct Mobile Control & Web Push

Terminal Zero (`t0`) embeds a zero-Node, zero-Electron Mobile Progressive Web App (PWA) directly inside the `t0` Rust binary via `rust-embed`. You can inspect agent panes, review approvals, monitor multi-profile quotas, and receive push notifications from your phone over your private Tailscale WireGuard mesh—with **zero cloud relays** and **zero third-party accounts**.

---

## Network Architecture

```text
Workstation (Windows / Linux / macOS)                Phone (iOS / Android)
+-----------------------------------+                +----------------------------+
| t0 daemon                         |   WireGuard    | Mobile PWA                 |
| - 127.0.0.1:7420  (hooks + local) | <============> | - Live pane mirror         |
| - 100.x.y.z:7420  (Tailscale IP)  |  100.64.0.0/10 | - Approval action buttons  |
| - Embedded PWA (rust-embed)       |  (Private E2E) | - Quota & DAG overview     |
+-----------------------------------+                | - VAPID Web Push alerts    |
                                                     +----------------------------+
```

- **No public ports:** `t0 daemon` never binds to `0.0.0.0` or LAN interfaces. It binds exclusively to `127.0.0.1` and your host's verified Tailscale CGNAT address (`100.64.0.0/10`).
- **No cloud relay:** Traffic flows peer-to-peer (or via your own Tailscale DERP fallback) encrypted end-to-end by WireGuard.

---

## Quick Setup (Direct Tailscale HTTP)

1. Ensure Tailscale is installed and signed in on both your workstation and your phone.
2. Verify `t0` detects your Tailscale IP:
   ```bash
   t0 info
   ```
   Confirm `tailscale: 100.x.y.z` appears in the output.
3. Start the daemon:
   ```bash
   t0 daemon
   ```
4. Pair your phone via terminal QR code:
   ```bash
   t0 pair
   ```
   Scanning the QR code opens the embedded Mobile PWA on your phone and provisions a cryptographically random bearer token into the session.

---

## Enabling HTTPS & iOS Web Push (`tailscale serve`)

Browsers—and **especially iOS Safari (Add to Home Screen PWA)**—require a trusted **HTTPS** origin for Service Workers and **VAPID Web Push notifications**. Plain `http://100.x.y.z:7420` works for live viewing and approvals on your Tailnet, but cannot register Push Subscriptions on iOS.

Tailscale provides automatic MagicDNS TLS certificates (`https://<machine>.<tailnet>.ts.net`) with one command:

1. Enable **MagicDNS** and **HTTPS Certificates** in your Tailscale Admin Console (`DNS` settings).
2. Proxy your local `t0 daemon` over Tailnet-only HTTPS (never use `tailscale funnel`, which exposes services to the public internet):
   ```bash
   tailscale serve --bg https / http://127.0.0.1:7420
   ```
3. Verify the serve status:
   ```bash
   tailscale serve status
   ```
4. Open `https://<machine>.<tailnet>.ts.net` on your phone (or scan the QR code from `t0 pair`), tap **Share → Add to Home Screen** on iOS (or **Install App** on Android), authenticate with your bearer token, and enable **Push Notifications**.

> **Warning:** Never run `tailscale funnel` on `t0`. Funnel exposes the endpoint to the public internet, defeating the private Tailnet boundary. Use `tailscale serve` exclusively so access remains restricted to authenticated devices on your Tailnet.

---

## Mobile PWA Capabilities

- **Live Pane & Agent Status** — Real-time view of active WezTerm/Kitty/tmux panes, agent states (running, waiting for approval, idle), and current git branches.
- **Terminal Mirror** — Stream sanitized pane output to inspect diffs, test runs, or error tracebacks from away from your desk.
- **Approval Actions** — Respond to waiting agent prompts or `t0 orch` human `decision_gates` without needing to SSH in and attach to a multiplexer.
- **Multi-Profile Quota Gauges** — Live token usage and 80% warn / 95% pause status across all configured Codex, Claude, and Agy profiles.
- **VAPID Web Push** — Native push alerts when an agent stops, requests approval, hits an 80%/95% quota guardrail, or pauses at an orchestration decision gate.

---

## Threat Model & Mobile Security Controls

| Control | How It Protects Your Workstation |
| :--- | :--- |
| **Tailnet-Only Transport** | WireGuard identity + Tailscale ACLs restrict network reachability to your own devices. |
| **Constant-Time Bearer Auth** | Every API request and WebSocket upgrade requires a high-entropy bearer token verified in constant time (timing-attack resistant). |
| **WebSocket Origin Check** | Cross-origin WebSocket upgrades are rejected so a malicious website open in your phone or desktop browser cannot hijack a live `t0` WebSocket (prevents CSWSH). |
| **Loopback-Only `/internal/hook`** | Hook ingestion is unavailable on the Tailscale interface, preventing remote hook spoofing. |
| **Token Rotation / Revocation** | Rotating or revoking a paired token immediately invalidates lost or stolen mobile sessions. |

For the complete security specification, including the owner-allowlisted Telegram bridge, see [`docs/security.md`](security.md).
