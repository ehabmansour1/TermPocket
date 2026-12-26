# TermPocket documentation

TermPocket is one product family: the **desktop app** for Windows and macOS (a light VS Code-like editor
with durable terminals), **phone access** (an installable web app through your own relay or Tailscale),
the optional **VS Code extension** and the optional **self-hosted relay**.

| Guide | What's in it |
|---|---|
| [User guide](user-guide.md) | Every feature in detail: pairing with codes and devices, terminals (restarts, sizes, Claude Code resume, Arabic), VS Code Live view and mirrored terminals, the editor and Source Control, the one-window switcher, New Repository, Upload / Get and Continue on this Mac, the mirror (same folder and files on every device), keeping a copy of every project and working when the PC is off, keeping work going when a computer is off (2.4: continue its terminals and Claude conversations on the other computer), Screen and Remote Desktop, System, configuration, bandwidth, updating the desktop app, upgrading from VS Control |
| [Desktop app](../apps/desktop/README.md) | Installing on Windows and macOS (unsigned builds), in-app updates, moving the old agent install in, the command line, where files live, CI builds and releases, local development |
| [FAQ](faq.md) | Claude Code and VS Code from a phone, connecting without port forwarding, security, alternatives (code-server, VS Code tunnels, Chrome Remote Desktop, Termius), Arabic |
| [Troubleshooting](troubleshooting.md) | Fixes for pairing, Tailscale, VS Code, terminals, screen, laptop browser and autostart problems |
| [Security model](security.md) | What protects your PC, what an attacker with a token could do, how to revoke devices and rotate the token |
| [Self-hosted relay](relay.md) | Reach your PC without Tailscale through your own server, for example `pc.example.com` (Docker, systemd, pm2, Caddy, nginx), and Upload / Get storage, and the vault for working when the PC is off (relay 1.3), and the short-lived records and budgets for keeping work when a computer is off (relay 1.5) |
| [VS Code extension](../vscode-extension/README.md) | Your open VS Code windows and their terminals on the phone and in a laptop browser |
| [Architecture](architecture.md) | How the app and its front door, the terminal host, the VS Code extension, the phone app, the relay and the reference agent fit together |
| [Wire protocol](../PROTOCOL.md) | The exact messages between all parts |

Start with the [README](../README.md) to download TermPocket and connect your phone.
