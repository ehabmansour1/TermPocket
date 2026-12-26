# Self-hosting the TermPocket relay (optional)

**You do not need this if you use Tailscale**, which is the default and recommended way to reach your PC
(see [Connect your phone](../README.md#connect-your-phone)). The relay is for phones or laptops that can't
run Tailscale — a work laptop, a borrowed computer, a network that blocks VPNs. There is no hosted
TermPocket service: you run the relay yourself, on your own server and your own domain.

**You do need it for Upload/Get, auto-sync and for working when the PC is off** (copies of your projects,
the terminals' last output, and the website's server copy): those keep their encrypted data on the relay. Use
relay **1.5** with TermPocket 2.4: it keeps much more of your
[terminals and Claude conversations](#keeping-work-when-a-computer-is-off-relay-15) on a small server, and your
computers get [their app updates from it](#updates-through-your-server-relay-15-termpocket-24), at once. Relay 1.4
works with smaller daily budgets (the [server copy](#browsers-and-the-server-copy-relay-14) needs 1.4), and relay
1.3 still serves everything else.

- [How it works](#how-it-works)
- [What you need](#what-you-need)
- [1. Get the relay and the app files](#1-get-the-relay-and-the-app-files)
- [2. Configure it](#2-configure-it)
- [3. Run it](#3-run-it) — [plain Node](#plain-node) · [systemd](#systemd) · [pm2](#pm2) · [Docker](#docker) · [shared hosting](#shared-hosting-with-a-reserved-port)
- [4. HTTPS reverse proxy](#4-https-reverse-proxy) — [Caddy](#caddy) · [nginx](#nginx)
- [5. Connect the PC](#5-connect-the-pc)
- [Several PCs on one relay](#several-pcs-on-one-relay)
- [Upload/Get storage](#uploadget-storage-relay-12) · [the vault](#the-vault-relay-13) · [browsers and the server copy](#browsers-and-the-server-copy-relay-14) · [keeping work when a computer is off](#keeping-work-when-a-computer-is-off-relay-15)
- [Updates through your server](#updates-through-your-server-relay-15-termpocket-24)
- [Updating](#updating) — [to relay 1.1](#updating-to-relay-11-several-pcs) · [to relay 1.2](#updating-to-relay-12-uploadget) · [to relay 1.3](#updating-to-relay-13-the-vault) · [to relay 1.4](#updating-to-relay-14-browsers) · [to relay 1.5](#updating-to-relay-15-short-lived-records)
- [Security notes](#security-notes)
- [Troubleshooting the relay](#troubleshooting-the-relay)

## How it works

```
 phone / laptop ──wss /ws──────────► relay on your server ◄──wss /agent (control)──── agent on your PC
                                           ▲                ◄──wss /agent/data?id=… ─┘ (one per client)
                                           │                                         │
                                 HTTPS reverse proxy                     local ws://127.0.0.1:8765/ws
                                 (Caddy, nginx, panel)
```

- The agent opens an **outbound** WebSocket (`/agent`) to the relay and keeps it open, so the PC needs no
  open port and no port forwarding.
- When a phone connects to `wss://pc.example.com/ws`, the relay asks the PC to open a data socket
  (`/agent/data?id=…`); the agent opens it plus a local connection to itself and splices the two. The relay
  splices the phone onto that data socket. Every client gets its own pair of sockets.
- The relay is a dumb, authenticated pipe. The PC proves itself with the **relay key**; phones still have
  to log in to the agent with the **pairing token**, exactly as over Tailscale. The relay itself never checks
  or stores the pairing token.
- The relay also serves the app's static files (`web/`), so loading the app does not use the PC's upload.
- Since relay **1.1** one relay serves **several PCs** (say a desktop and a laptop): each PC registers
  under its own machine id and clients ask for one (`/ws?m=<machineId>`). Links without a machine id
  (phones paired before) reach the **default PC**. See [Several PCs on one relay](#several-pcs-on-one-relay).
- Since relay **1.2** it also keeps your computers' **Upload/Get** uploads (`/sync/v1`): changed files a
  computer uploads for your other computers, **encrypted on the computer** with a sync key the relay never
  sees. See [Upload/Get storage](#uploadget-storage-relay-12).
- Since relay **1.4** a browser can open the **server copy** of your projects while your computers are off
  and edit it: it reads and writes the same encrypted storage with a credential of its own. See
  [Browsers and the server copy](#browsers-and-the-server-copy-relay-14).
- Since relay **1.5** the vault also has **short-lived records**: what only their replaced versions listed expires
  a day after its last use instead of after `SYNC_TTL_DAYS`, so a small server can keep your terminals' history
  and Claude conversations while a computer is off. See
  [Keeping work when a computer is off](#keeping-work-when-a-computer-is-off-relay-15).
- Relay **1.5** also keeps a copy of the newest **TermPocket desktop app** and tells your computers about it at
  once; they download the update from your server (GitHub stays the fallback). See
  [Updates through your server](#updates-through-your-server-relay-15-termpocket-24).
- **Who on the PC talks to the relay.** In the desktop app the app itself runs the relay client and the
  Upload/Get transport (Rust, in the app's own process: since 0.8, and as part of its front door since 0.9,
  with no Node at all); the old 1.x agent (the scripts install) does it itself. Both open the same sockets with
  the same headers, read the same `relay.json` and `sync.json`, and log the same `[relay]` / `[sync]` lines.
  The app's client checks the relay's certificate against the public web root certificates (it does not
  use the operating system's certificate store, so a company TLS-inspecting proxy with its own root is not
  trusted), and it does **not** read `HTTPS_PROXY` / `HTTP_PROXY`: the PC must reach the relay directly.
  It does not offer WebSocket compression on the relay sockets either.
- TLS ends at your server's reverse proxy. That server can therefore see the traffic it carries, including
  the pairing token in each connection's first message. **Run the relay only on a server you control and
  trust.** (With Tailscale, no server sits in between.)

## What you need

- A server that can run **Node.js 20+** permanently: a small Linux VPS, a home server, or a shared host with
  a Node.js / reserved-port feature.
- A **domain or sub-domain** pointing at it, e.g. `pc.example.com`, with an **HTTPS certificate**
  (Let's Encrypt through Caddy, certbot, or your host's panel).
- A reverse proxy that forwards plain HTTP and **WebSocket upgrades** for `/ws`, `/agent` and
  `/agent/data` to the relay. The relay itself speaks plain HTTP on `127.0.0.1`. For Upload/Get the proxy
  must also accept request bodies of a little over **1 MB**, and up to **5 MB** for the vault of relay 1.3
  (see [4. HTTPS reverse proxy](#4-https-reverse-proxy)).
- For Upload/Get: disk space for the uploads, **512 MB** by default (`SYNC_QUOTA_MB`), plus the 500 MB the
  relay always leaves free. To keep your work while a computer is off (TermPocket 2.4), see the
  [settings for a small host](#settings-for-a-small-host).
- For [updates through your server](#updates-through-your-server-relay-15-termpocket-24) (relay 1.5): about **60
  MB** of disk for the copy of the app (120 MB for a while when a new version comes), and HTTPS access from the
  server to GitHub.

## 1. Get the relay and the app files

**From a desktop release (simplest).** Desktop releases carry
`termpocket-relay-<version>.tar.gz`: the relay (`server.js`, `sync.js`, `updates.js`, `package.json`,
`package-lock.json`) and, in `relay/web/`, the matching app files with their vendored libraries. Download it
**on the server itself**, not at home to upload it again; use the version of the TermPocket app on your PCs.
`termpocket-relay-2.4.0.tar.gz` contains relay 1.5.0.

```sh
ver=2.4.0        # the version of the TermPocket app on your PCs
curl -fLO "https://github.com/ehabmansour1/TermPocket/releases/download/desktop-v$ver/termpocket-relay-$ver.tar.gz"
tar -xzf "termpocket-relay-$ver.tar.gz"     # makes relay/, with the app in relay/web/
cd relay && npm ci --omit=dev --no-fund --no-audit
```

A preview release's tag ends in `-preview` (`…/download/desktop-v$ver-preview/termpocket-relay-$ver.tar.gz`).
`WEB_ROOT` keeps its default (`./web`). The archive never contains `.env`, `data/` or `node_modules/`.

**From git** (any version, or a relay without a desktop release):

```sh
git clone https://github.com/ehabmansour1/TermPocket.git
cd TermPocket

# the app needs its vendored libraries (xterm.js, Monaco) in web/vendor/
cd agent && npm install --ignore-scripts --no-fund --no-audit && node scripts/vendor.js && cd ..

# the relay and the app it serves
cd relay && npm install --omit=dev --no-fund --no-audit
cp -r ../web ./web                # or set WEB_ROOT to ../web
```

`web/vendor/` is not in git, which is why the `agent` step is needed. Use the same version as the app (or
the agent) on your PC.

## 2. Configure it

The relay reads its settings from the environment or from a `.env` file next to `server.js`
(`relay/.env`). Keep that file private (`chmod 600 .env`); it is ignored by git.

| Variable | Required | Default | Meaning |
|---|---|---|---|
| `RELAY_KEY` | yes | – | Shared secret the PC presents. At least 32 characters; the relay refuses to start without it. |
| `PORT` | yes | – | The local port the relay listens on (the one your reverse proxy forwards to). |
| `HOST` | no | `127.0.0.1` | Listen address. Keep loopback when the proxy runs on the same machine. |
| `WEB_ROOT` | no | `./web` | Folder with the app's static files (relative to `relay/`). |
| `RELAY_DATA` | no | `./data` | Folder for `machines.json` (the PCs the relay has seen and which one is the default, kept across restarts) and, since 1.2, `sync/` (the Upload/Get storage). Created with mode `0700`; the relay's user must be able to write it. Not writable, or inside `WEB_ROOT`: the relay logs a `WARN` line and keeps the list in memory only (after a restart the first PC that connects becomes the default again). |
| `RELAY_DEFAULT_MACHINE` | no | – | The machine id of the PC that links without a machine id (phones paired before 1.1) should reach. Empty = the first PC that registered (and allows it), remembered in `RELAY_DATA`. Must be 8–64 characters of `0-9 A-Z a-z _ -`, or the relay refuses to start. |
| `RELAY_MAX_MACHINES` | no | `16` | How many PC ids the relay knows at most (online and remembered, 1–256). When full, a new PC replaces the remembered, offline, non-default one seen longest ago; with all of them online it is refused (`503 Too many PCs`). |
| `RELAY_ALLOW_INDEXING` | no | – | By default the relay serves `robots.txt` with `Disallow: /` and an `X-Robots-Tag: noindex` header on every response, so search engines never list your relay's address. Set to `1` to turn that off. |
| `SYNC` | no | `1` | Upload/Get storage (relay 1.2, in `RELAY_DATA/sync`). `0` turns it off: `/sync/v1` answers `503` and `/healthz` shows `"sync":0`. It is also off, with a `WARN` line, when `RELAY_DATA` is not writable or lies inside `WEB_ROOT`. |
| `SYNC_QUOTA_MB` | no | `512` | Most space the uploads may take: encrypted files plus the upload log (1–65536). When it is full, new uploads are refused (`507`) until older ones expire. |
| `SYNC_TTL_DAYS` | no | `30` | Days an upload is kept (1–365). An encrypted file that a newer upload still uses is kept as long as that one. Since 1.5, what only replaced versions of a [short-lived record](#keeping-work-when-a-computer-is-off-relay-15) listed is kept for 1 day after its last use instead. |
| `SYNC_MIN_FREE_MB` | no | `500` | Free disk space the relay always leaves; below it, uploads are refused (`507`). |
| `SYNC_MAX_OBJ` | no | `1048576` | Largest encrypted piece per request, in bytes (65536–1048576). Set `524288` if your proxy refuses 1 MB request bodies (see [Updating to relay 1.2](#updating-to-relay-12-uploadget), step 6). |
| `SYNC_SWEEP_MS` | no | `21600000` | How often expired uploads are deleted (every 6 hours; the first time 30 s after the start). |
| `SYNC_MAX_DEVICES` | no | `32` | How many computers may use Upload/Get on this relay (1–256; since 1.4 the browsers of the server copy count too). |
| `VAULT_QUOTA_MB` | no | `256` | Relay 1.3: the part of `SYNC_QUOTA_MB` the [vault](#the-vault-relay-13) may keep (1–65536; never more than `SYNC_QUOTA_MB`, a larger value is logged as a `WARN` and cut). When it is full, vault changes that keep more are refused (`507`); uploads are not affected. |
| `WEB_DEVICE_MB` | no | `32` | Relay 1.4: what one [browser](#browsers-and-the-server-copy-relay-14) may keep in the vault, its records, their older versions and the pieces they list (1–65536). More is refused (`507` with `"web":true`). |
| `WEB_UPLOAD_MB` | no | `128` | Relay 1.4: new encrypted pieces one browser may store in one day (UTC; 1–65536). More is refused (`429` with `"web":true`) until the next day. The count starts again when the relay restarts. |
| `SYNC_MAX_BROWSERS` | no | `8` | Relay 1.4: how many browsers may use the server copy (0–256; they count in `SYNC_MAX_DEVICES` too). With `0` no new browser can be set up; browsers set up already keep working until a computer removes them. |
| `UPDATES` | no | on | Relay 1.5: [updates through your server](#updates-through-your-server-relay-15-termpocket-24), a copy of the newest desktop app in `RELAY_DATA/updates`. `0` turns it off. It is also off, with a log line, when `RELAY_DATA` is not writable or lies inside `WEB_ROOT`. |
| `UPDATES_FEED` | no | GitHub's feed | The update feed the relay copies: `https://github.com/ehabmansour1/TermPocket/releases/download/desktop-updates/latest.json`. It must be an `https://` address; anything else turns the copy off (`WARN updates: off (UPDATES_FEED must be an https URL)`). |
| `UPDATES_POLL_MIN` | no | `10` | Minutes between two checks of the feed (1–1440; the first check is 20 s after the start). |
| `UPDATES_MAX_MB` | no | `150` | Largest update package the relay downloads, in MiB (1–2048). A larger package is not copied, and the log says so. |

A `SYNC_*`, `VAULT_QUOTA_MB`, `WEB_*` or `UPDATES_*` value that is out of range is logged as a `WARN` and replaced by
its default.

Make a key:

```sh
node -e "console.log(require('crypto').randomBytes(32).toString('base64url'))"
```

`relay/.env`:

```ini
RELAY_KEY=<paste the key here>
PORT=8080
# HOST=127.0.0.1
# WEB_ROOT=./web
# RELAY_DATA=./data
# RELAY_DEFAULT_MACHINE=<the main PC's machineId>
# Upload/Get (relay 1.2); the defaults suit most servers:
# SYNC_QUOTA_MB=512
# SYNC_TTL_DAYS=30
# SYNC_MAX_OBJ=1048576
# the vault (relay 1.3), a share of SYNC_QUOTA_MB:
# VAULT_QUOTA_MB=256
# browsers and the server copy (relay 1.4):
# WEB_DEVICE_MB=32
# WEB_UPLOAD_MB=128
# SYNC_MAX_BROWSERS=8
# a small host keeping your work while a computer is off (relay 1.5, see "Settings for a small host"):
# SYNC_QUOTA_MB=1800
# VAULT_QUOTA_MB=1200
# SYNC_TTL_DAYS=14
# updates through your server (relay 1.5, on by default; see "Updates through your server"):
# UPDATES=0
# UPDATES_FEED=https://github.com/ehabmansour1/TermPocket/releases/download/desktop-updates/latest.json
# UPDATES_POLL_MIN=10
# UPDATES_MAX_MB=150
```

Create the state folder once (the relay creates it too, if it may):

```sh
mkdir -p relay/data && chmod 700 relay/data
```

## 3. Run it

### Plain Node

```sh
cd relay
npm start            # = node server.js
```

It logs `TermPocket relay 1.5.0 on 127.0.0.1:8080, web …/relay/web, data …/relay/data`, then
`sync: ready (epoch …, 0 device(s), quota 512 MB, uploads kept 30 days, objects ≤ 1048576 bytes, vault 0 ref(s), ≤ 256 MB)`
and `updates: on (feed https://github.com/…/latest.json, every 10 min)`.
Check it locally:

```sh
curl http://127.0.0.1:8080/healthz
# {"ok":true,"relay":"1.5.0","multi":true,"pcOnline":false,"sync":1,"updates":null}
```

`"updates"` shows the app version the relay keeps for your computers (for example `"2.4.0"`) once its copy is
complete, a minute or two after the first start; `null` until then (see
[Updates through your server](#updates-through-your-server-relay-15-termpocket-24)).

Keep it running with one of the options below.

### systemd

`/etc/systemd/system/termpocket-relay.service` (adjust the user and paths):

```ini
[Unit]
Description=TermPocket relay
After=network-online.target
Wants=network-online.target

[Service]
User=termpocket
WorkingDirectory=/opt/TermPocket/relay
ExecStart=/usr/bin/node server.js
Restart=always
RestartSec=3
# the relay reads relay/.env itself; EnvironmentFile works too:
# EnvironmentFile=/opt/TermPocket/relay/.env
NoNewPrivileges=true
ProtectSystem=strict
# the only folder the relay writes (RELAY_DATA: machines.json, the Upload/Get storage sync/ and the copy of
# the app's updates updates/). Create it
# first (owned by the User above); the leading "-" lets the unit start without it (the relay then keeps the
# list in memory, turns Upload/Get off and logs a WARN)
ReadWritePaths=-/opt/TermPocket/relay/data
ProtectHome=true
PrivateTmp=true

[Install]
WantedBy=multi-user.target
```

```sh
sudo systemctl daemon-reload
sudo systemctl enable --now termpocket-relay
journalctl -u termpocket-relay -f
```

### pm2

```sh
cd relay
pm2 start server.js --name termpocket-relay
pm2 save
pm2 startup          # prints the command that starts pm2 at boot
```

### Docker

There is no published image; build a tiny one yourself. `relay/Dockerfile`:

```dockerfile
FROM node:24-alpine
WORKDIR /app
COPY package.json package-lock.json ./
RUN npm ci --omit=dev --no-fund --no-audit
COPY server.js sync.js updates.js ./
COPY web ./web
# RELAY_DATA (machines.json, sync/, updates/): owned by the node user, so a new volume mounted here is writable too
RUN mkdir -p /app/data && chown node:node /app/data && chmod 700 /app/data
ENV HOST=127.0.0.1
USER node
CMD ["node", "server.js"]
```

```sh
cd relay
docker build -t termpocket-relay .
docker run -d --name termpocket-relay --restart unless-stopped \
  --network host --env-file .env -v termpocket-relay-data:/app/data termpocket-relay
```

The volume keeps `machines.json` (the default PC), the Upload/Get storage (`sync/`) and the copy of the app's
updates (`updates/`) across container rebuilds; it must be writable by the image's `node` user (a new named
volume takes the folder's owner from the image, so it is).

Use `--network host` with the reverse proxy on the same machine. The relay trusts the client address in
`X-Forwarded-For` only when the proxy connects **from loopback**; behind Docker's bridge network (`-p
8080:8080`, `HOST=0.0.0.0`) every phone would appear with the proxy's address, so the per-address limits
(60 new connections a minute, 10 bad relay keys in 10 minutes) would count all clients together. If you
must use a bridge network, bind it to loopback only (`-p 127.0.0.1:8080:8080` with `HOST=0.0.0.0`) and
accept that trade-off.

### Shared hosting with a reserved port

Some shared hosts with a control panel let you run a Node.js process on a **reserved TCP port**
and put their own HTTPS proxy in front of it:

1. Reserve a port in the panel and set `PORT` in `relay/.env` to it. If the host requires the process to
   listen on a specific address instead of `127.0.0.1`, set `HOST` to that.
2. Create the (sub-)domain as a "proxy" / "Node.js" site that forwards to that port, and turn on its
   Let's Encrypt certificate in the panel. Make sure the proxy passes WebSocket upgrades.
3. Start the relay with the host's tools (its Node.js app manager, `pm2`, or a cron `@reboot` entry such as
   `@reboot cd ~/TermPocket/relay && node server.js >> relay.log 2>&1`). Make sure `relay/data` exists and
   is writable by the user the relay runs as. A cron job that starts the relay again every few minutes is
   fine too: a second copy finds the port taken and exits without touching `relay/data`.
4. If the host's proxy does not connect from `127.0.0.1`, the relay sees every client as the proxy's address
   (see the Docker note above): the limits then apply to all clients together.
5. Check the account's **disk quota**: it must hold `SYNC_QUOTA_MB` (512 MB by default) on top of what you
   already use. When the disk or the quota is full, uploads are refused (`507`); everything else keeps
   working. `SYNC_MIN_FREE_MB` looks at the whole disk, not at the account's quota, so on a shared host only
   `SYNC_QUOTA_MB` keeps the account from filling up (see [Settings for a small host](#settings-for-a-small-host)).
6. Many panels cap request bodies at 1 MB: test it once ([Updating to relay 1.2](#updating-to-relay-12-uploadget),
   step 6) and set `SYNC_MAX_OBJ=524288` if the test fails.
7. Relay 1.5 downloads the app's updates from GitHub for your computers
   ([Updates through your server](#updates-through-your-server-relay-15-termpocket-24)): about 60 MB per new
   version, 120 MB at most for a while. Count it in the account's quota. If the host blocks outgoing HTTPS, the
   log says `updates: …; trying again in 10 min` every 10 minutes: set `UPDATES=0` (your computers then use GitHub
   themselves).

## 4. HTTPS reverse proxy

The proxy must: terminate TLS for your domain, forward everything to `http://127.0.0.1:<PORT>`, pass
WebSocket upgrades, keep connections open for hours (the relay pings every 25 s, so a 60 s idle timeout is
enough), append the client address to `X-Forwarded-For`, and accept request bodies of at least **1.1 MB**
for Upload/Get (one encrypted piece of up to 1 MB per request: Caddy has no limit by default, nginx needs
`client_max_body_size` as below). If you cannot raise the proxy's limit, set `SYNC_MAX_OBJ=524288`. The
[vault](#the-vault-relay-13) (relay 1.3) sends a list of up to 4.2 MB once in a while for a very large
project (most are far smaller); nginx: `client_max_body_size 5m;` covers it.

### Caddy

Caddy gets and renews the certificate itself and handles WebSockets and `X-Forwarded-For` by default:

```caddy
pc.example.com {
	reverse_proxy 127.0.0.1:8080
}
```

### nginx

```nginx
map $http_upgrade $connection_upgrade {
    default upgrade;
    ''      close;
}

server {
    listen 443 ssl;
    http2 on;
    server_name pc.example.com;

    ssl_certificate     /etc/letsencrypt/live/pc.example.com/fullchain.pem;
    ssl_certificate_key /etc/letsencrypt/live/pc.example.com/privkey.pem;

    # Upload/Get sends encrypted pieces of up to 1 MB (SYNC_MAX_OBJ) per request; the vault (relay 1.3)
    # sends lists of up to 4.2 MB
    client_max_body_size 5m;

    location / {
        proxy_pass http://127.0.0.1:8080;
        proxy_http_version 1.1;
        proxy_set_header Upgrade $http_upgrade;
        proxy_set_header Connection $connection_upgrade;
        proxy_set_header Host $host;
        proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
        proxy_set_header X-Forwarded-Proto $scheme;
        proxy_read_timeout 3600s;
        proxy_send_timeout 3600s;
        proxy_buffering off;
    }
}

server {
    listen 80;
    server_name pc.example.com;
    return 301 https://$host$request_uri;
}
```

Get the certificate with `sudo certbot --nginx -d pc.example.com` (or `certonly` and the paths above).

Check from anywhere:

```sh
curl https://pc.example.com/healthz
# {"ok":true,"relay":"1.5.0","multi":true,"pcOnline":false,"sync":1,"updates":"2.4.0"}
```

The relay answers `/healthz` with `Access-Control-Allow-Origin: *` (the desktop app reads it to show
whether a PC is online and since when); it carries no secret and never lists your PCs.

## 5. Connect the PC

Create `relay.json` in the TermPocket settings folder (`%APPDATA%\TermPocket` on Windows,
`~/Library/Application Support/TermPocket` on a Mac):

```json
{ "url": "wss://pc.example.com", "key": "<the same RELAY_KEY>" }
```

- `url` must start with `wss://` (`ws://` only for local tests); `key` must be at least 32 characters.
- Quit TermPocket from the tray (**Quit (terminals keep running)**) and start it again (old 1.x agent: tray
  icon → **Restart agent**). The tray's *Phone access* line and Welcome › This PC show the relay as
  connected, `engine.log` has the `[relay]` lines (`connected to relay wss://pc.example.com`), and
  `https://pc.example.com/healthz` says `"pcOnline": true`.
- The pairing link and QR code (`http://127.0.0.1:8765/pair`) now use `https://pc.example.com`, unless you
  set `publicUrl` yourself. Pair your phone with that link and install the app from it.
- TermPocket accepts `pc.example.com` as a host name automatically (no `allowedHosts` entry needed).
- If `relay.json` is invalid, the dashboard (`http://127.0.0.1:8765/monitor`) and the tray show why.
- **Run self-test** on the dashboard (`http://127.0.0.1:8765/monitor`): steps 3 and 4 go through the relay,
  the same path a phone takes.

You can use Tailscale and the relay at the same time: phones on the tailnet keep using the `*.ts.net`
address. To stop using the relay, delete `relay.json` and restart TermPocket. If the app set the relay up
itself, use Welcome › This PC › **Stop using the relay**.

Two optional fields of `relay.json`:

- `"default": false` — this PC must never become the relay's [default PC](#several-pcs-on-one-relay). Put
  it on every PC except the main one.
- `"app": true` — written by the TermPocket app when it set the relay up itself ("Use the same relay on
  this PC"); the app may then remove the file again. Leave it out in a file you write by hand: the app never
  overwrites or deletes such a file without keeping a copy (`relay.json.bak`, `relay.json.removed`).

## Several PCs on one relay

Relay 1.1 serves several PCs with the same `RELAY_KEY`, for example your desktop and your laptop:

- Each PC with a current TermPocket app registers under its **machine id** (the `"machineId"` of
  its `config.json`): `/agent?m=<machineId>`. Clients that know the PC connect to `/ws?m=<machineId>`; the
  relay **never** sends them to another PC (an offline PC closes them with `4503 PC offline`).
- Links without a machine id — phones paired before 1.1 — reach the **default PC**: `RELAY_DEFAULT_MACHINE`
  if set, else the first PC that registered without `"default": false`, remembered in `RELAY_DATA`. While
  the default PC is offline they reach a PC running an older TermPocket (one that registers without a
  machine id), if one is connected, else they get `4503 PC offline`.
- A pairing code shown on a PC is announced to the relay as a hash (never the code itself), so a new device
  that only knows the relay's address reaches the PC showing that code (`/ws?pair=<hash>`).
- The easiest way to add the second PC: pair it with the first one (Welcome › PCs › Add a PC), then
  **Use the same relay on this PC**. The app copies the relay address and key from the first PC and writes
  `relay.json` with `"default": false` on the second one. It refuses a relay older than 1.1.
- By hand: copy `relay.json` to the second PC and **add `"default": false`**, or that PC may become the
  default and receive the old phones (which then fail to log in to it and lock your home address out for
  10 minutes).
- "Old phone links open this PC" in the app (Welcome › This PC) makes the PC it runs on the default.
- Check a PC: `curl "https://pc.example.com/healthz?m=<machineId>"` →
  `{"ok":true,"relay":"1.5.0","multi":true,"online":true,"pcOnline":true,"lastSeen":…,"default":true,"sync":1,"updates":"2.4.0"}`.

A relay **1.0** ignores all of this and keeps a single PC: two PCs with the same relay would push each
other out (each retries only every 30 s after being replaced). Update the relay first.

## Upload/Get storage (relay 1.2)

With Upload/Get, a computer **uploads** changed files of a repository and your other computers **get** them
(see the [user guide](user-guide.md)). Relay 1.2 keeps those uploads for `SYNC_TTL_DAYS` (30) days in
`RELAY_DATA/sync/`:

- **Everything is encrypted on the computer** with your sync key (AES-256-GCM). The key never reaches the
  relay or the proxy; the relay stores only ciphertext. Without the key nobody (the server, its admin, a
  holder of the relay key) can read file names, contents, branch names or commit messages.
- What the relay **can** see: which computers use it (machine id and name), when they upload, how big each
  upload is, and random-looking repository tags (32 hex characters derived from the key: uploads of one
  repository share a tag, but the repository cannot be identified from it).
- Each computer has its **own credential** (`TP-Sync`): the computer with `relay.json` registers itself with
  the relay key and registers your other computers when you pair them (a computer without the relay key
  never receives it). The relay stores only a hash of each credential. Removing a computer in the app
  (Welcome › Upload/Get › Sync devices) stops its credential at once.
- Limits: `SYNC_QUOTA_MB` in total, one encrypted piece of at most `SYNC_MAX_OBJ` (1 MB) per request,
  `SYNC_MAX_DEVICES` computers, 600 requests a minute per computer, 10 bad credentials per address in 10
  minutes. A full quota or disk refuses new uploads (`507`); remote access keeps working.
- Layout: `sync/meta.json`, `sync/devices.json`, `sync/log/<day>.jsonl` (the upload records, one file per
  day), `sync/idx/` (one index per repository tag), `sync/obj/` (the encrypted pieces), `sync/tmp/`. Folders
  are `0700`, files `0600`. Expired days and pieces are deleted every `SYNC_SWEEP_MS`. A backup is optional:
  losing the folder loses only uploads nobody has got yet.
- `SYNC=0` turns it off. The app then says the server has no Upload/Get; **Get directly from an online PC**
  (which stores nothing on the relay) still works.

## The vault (relay 1.3)

Relay 1.3 adds a **vault** to the same storage: a few small encrypted records per computer that are
replaced in place, for example the list of a computer's projects or the last output of its terminals, so
your other devices can still see them while that computer is off. It uses the same credentials, the same
encryption on the computer (the relay never sees what a record says) and `SYNC=0` turns it off with the rest.

- Each record has a random-looking name (32 hex characters) and a version number; a change names the version
  it replaces, so two computers can never overwrite each other unseen. The relay keeps the current version
  and the 9 before it.
- What a kept version lists (encrypted pieces, and lists of pieces) **does not expire**, unlike uploads. Once
  no kept version lists it, it expires like an upload: at the first sweep after nothing has referred to it for
  `SYNC_TTL_DAYS` (so often at the next sweep); since relay 1.5, a day after its last use when only a
  [short-lived record](#keeping-work-when-a-computer-is-off-relay-15) listed it. The vault may keep at most
  `VAULT_QUOTA_MB` (256 MB, part of `SYNC_QUOTA_MB`); a full vault refuses changes that keep more (`507`), uploads still work.
  Each computer may have at most 256 records.
- What the relay **can** see in addition: how many records there are, their size, when and from which
  computer they change, and which of your computers are online.
- Layout: `sync/vault/refs/<name>.json` (the current version) and `<name>.hist.jsonl` (the ones before),
  `sync/vault/pins/` (lists of pieces), and since relay 1.5 `sync/vault/short.ids` (the short list). A **reset**
  of the storage (in the app) empties the vault too.
- **Back it up** with the rest of `RELAY_DATA/sync/` if your devices should see an offline computer's
  projects after the server is lost; without a backup, each computer has to write its records again. Since
  relay 1.4 it may also hold the only copy of edits made in the website (see below).

## Browsers and the server copy (relay 1.4)

With TermPocket 2.3, when your PC and Mac are both off, the website can open the **server copy**: a copy of
your projects that your computers keep **encrypted on your server**, in the vault. You can read and edit files
there (no terminals, Git or Claude); the edits reach your computers when they are on again. This needs relay
1.4; with relay 1.2 or 1.3 everything else works as before.

- Each browser that opens the server copy is a **browser device** of the storage, with its own `TP-Sync`
  credential. A computer that is on registers it (Welcome › Server copy must be on there), after the browser
  has shown that it knows the sync code. The sync code is typed only in that browser: it never reaches the
  relay or the computer.
- A browser device may read the encrypted pieces and records, store encrypted pieces, and change or remove
  only the records it made itself (the edits it sends). It cannot list or register devices, use the
  Upload/Get log, store lists of pieces, or remove other devices or records. When a computer writes a record
  that a browser made, the record is the computer's from then on. Your computers may remove any browser
  device (Welcome › Server copy › Remove). A removed browser that is set up again gets the same device back,
  with a new credential, so the edits it had sent are its own again (`sync/devices.json` keeps the last 256
  removed browser devices for this). A record that a computer wrote while the browser was removed stays the
  computer's.
- Limits for each browser: at most `WEB_DEVICE_MB` (32 MB) kept in the vault, in at most 64 records, and at
  most `WEB_UPLOAD_MB` (128 MB) of new pieces a day (UTC; the count starts again when the relay restarts).
  Browsers may not use the last 15% of `VAULT_QUOTA_MB`: that room is kept for your computers. At most
  `SYNC_MAX_BROWSERS` (8) browsers; they count in `SYNC_MAX_DEVICES` too.
- The website must be opened from the relay's own address (`https://pc.example.com`): the server copy works
  only there.
- What the relay **can** see in addition: which pieces and records a browser reads or writes while your
  computers are off, their sizes and the times.
- **Back up `RELAY_DATA/sync/vault`** (best with the rest of `RELAY_DATA/sync/`): until a computer is on
  again, it may hold the only copy of the edits made in the website. A reset of the storage or a lost server
  drops them on the relay; the browser that made them still has them and sends them again.

## Keeping work when a computer is off (relay 1.5)

With TermPocket 2.4 each computer keeps uploading its work to your server, so your other computer can continue it
while this one is off: its projects and worktrees, its terminals with their output, and the Claude conversations of
its terminals (see the [user guide](user-guide.md)). Everything is encrypted on the computer with your sync key, as
for Upload/Get. Terminals and Claude need relay 1.3 or newer; relay 1.5 lets a small server keep much more of them.

### What it stores

- **Files:** the changed files of every project and worktree, as Upload/Get uploads (they expire after
  `SYNC_TTL_DAYS`), and one record per computer with the list of its projects and worktrees.
- **Terminals:** up to 33 records per computer, with each terminal's last 200 lines, its full history (up to 3000
  lines) as encrypted pieces, and one index record per computer.
- **Claude conversations** of the terminals, at most 32 per computer, one record each: the transcript in pieces of
  256 KiB, its growing end in pieces of 32 KiB plus less than 32 KiB inside the record, and the session's folder (at
  most 16 MiB and 128 files). A transcript larger than 64 MiB is not kept, and a computer keeps at most 384 MiB of
  conversations on the server. A conversation's record is removed 24 hours after no terminal carries it.
- **Hand-over requests** between your computers: a small record each, removed within 10 minutes.

The relay sees the records' random-looking names, their sizes, the times and which computer writes them, never
what they say.

### The storage model

- What a kept version of a record lists stays. Everything else stays until nothing has used it for
  `SYNC_TTL_DAYS` + 1 day. So the disk holds about **the pieces kept versions list + what was uploaded in the last
  `SYNC_TTL_DAYS` + 1 days**.
- A record that changes often (a growing conversation, a terminal's history) would therefore keep the pieces of
  each replaced version for weeks. Relay 1.5 adds **short-lived records**: TermPocket 2.4 marks the records of
  conversations, terminals and hand-over requests short (never the server copy's records, whose pieces are also
  uploads). When a version of a short-lived record leaves the 10 kept ones, or the record is removed, the pieces
  and lists of pieces that only it listed go on the **short list** (`sync/vault/short.ids`). The sweep removes them
  **1 day** after their last use.
- Nothing that a kept version of any record lists is removed. A piece that a record or an upload lists again leaves
  the short list and follows the normal rule.
- The short list keeps at most 262,144 ids; more follow the normal rule (the relay logs a `WARN`). It is kept across
  restarts, and a reset of the storage empties it.
- Relay 1.4 and older ignore the mark. TermPocket then keeps smaller daily budgets (below) and Welcome says
  "Update your server to relay 1.5 to keep more conversations."

### Budgets

TermPocket 2.4 shares `SYNC_QUOTA_MB` between kinds of data. Each day it stores new pieces of a kind only while
that kind's budget lasts; then it says "Your server is nearly full for conversations: some changes were not kept
today." (or terminal history) and tries again the next day. The last lines of each terminal and the growing end of
each conversation (inside their records) are always kept.

| Kind | Share (of 1,800 MB) | New pieces a day, relay 1.5 | Relay 1.4 |
|---|---|---|---|
| Files (Upload/Get) | 40% (720 MB) | never skipped; Welcome warns when 7 days' average × (`SYNC_TTL_DAYS` + 1) is more than 720 MB | the same |
| Claude conversations | 35% (630 MB) | at most 384 MiB kept; new pieces ≤ (630 MB − kept) / 2 | ≤ 630 MB / (`SYNC_TTL_DAYS` + 1), 42 MB with 14 days |
| Terminal history | 5% (90 MB) | ≤ (90 MB − kept) / 2 | ≤ 90 MB / (`SYNC_TTL_DAYS` + 1), 6 MB with 14 days |
| Server copy | 10% (180 MB) | as in TermPocket 2.3 | the same |
| Headroom | 10% (180 MB) | – | – |

For example, a busy day with relay 1.5 and `SYNC_TTL_DAYS=14`: 3 Claude conversations that each grow by 20 MB make at
most 120 MB of new pieces (each byte is stored at most twice, and the replaced ones go within 2 days); 10 terminals
that store 60 KB of history every 30 minutes for 10 hours make 12 MB; files are about 20 MB a day × 15 days =
300 MB. In all about 384 + 240 + 24 + 300 + 25 MB of records ≈ **1 GB**, well within 1,800 MB.

### Settings for a small host

For a shared host with a quota of about 3 GB, in `relay/.env`:

```ini
SYNC_QUOTA_MB=1800
VAULT_QUOTA_MB=1200
SYNC_TTL_DAYS=14
```

- `VAULT_QUOTA_MB` is a share of `SYNC_QUOTA_MB` (a larger value is cut to it).
- `SYNC_MIN_FREE_MB` looks at the free space of the whole disk, not at your account's quota: on a shared host only
  `SYNC_QUOTA_MB` keeps the account from filling up. Check the quota in the hosting panel, and what you use already,
  before you raise it. When the quota is full, uploads are refused (`507`) and files stop syncing too.
- **A computer that stays off longer than `SYNC_TTL_DAYS`** (14 days here) loses its uncommitted changes on the
  relay: they expire like every upload. Your other computer keeps what it got already (its copy shows the time of
  the last change) but can get nothing newer. The off computer's records (its list of projects, terminals and
  conversations) stay, and commits pushed to your Git remote are not affected. Turn each computer on at least once
  within `SYNC_TTL_DAYS`, or raise it (that needs more disk).

### 256 records per computer

Each computer may create at most 256 records in the vault (relay 1.3). TermPocket 2.4 uses at most:

- the list of projects 1, the terminal index 1, terminals 33, the server copy's index 1;
- conversations 32, hand-over requests 4 (each removed within 10 minutes);
- the server copy's file trees: 0 with the server copy off, 128 with it on.

That is at most **72** with the server copy off, or **200** with it on. A computer creates no new conversation
record once it has 208 records, so at least 48 are always free; it then says "Too many conversations are kept on
your server. Close old Claude terminals."

## Updates through your server (relay 1.5, TermPocket 2.4)

Relay 1.5 keeps a copy of the newest TermPocket desktop app, so your computers update from your own server, and at
once. It is on by default; you only need to keep the relay running.

- **The relay looks for a new version.** 20 seconds after it starts, and then every 10 minutes, it reads the app's
  update feed on GitHub (`latest.json` of this project's `desktop-updates` release, the same file the app reads).
  When the feed has a newer version, the relay downloads its update packages (Windows, Mac with Apple silicon, Mac
  with Intel) into `RELAY_DATA/updates/<version>/`. It offers the new version only when every package is complete,
  never a half-downloaded one. A download that fails is tried again 10 minutes later.
- **It tells your computers at once.** Every computer connected to the relay hears about the new version as soon as
  the copy is complete, and a computer that was off hears about it when it connects again. With **Check for updates
  automatically** on (Welcome › This PC), the computer then checks for updates within half a minute, instead of
  waiting up to 6 hours. So a new version usually reaches your computers within 15 minutes of its release.
- **Your computers download from your server.** A computer that connects to the relay with the relay key (its
  `relay.json`) asks your relay and GitHub. It takes the newer version, and downloads it from your relay when the
  relay has it. When your relay is off, older than 1.5, has the copy turned off or has no copy yet, the computer
  uses GitHub, as before. A computer without `relay.json` (for example one that only uses Upload/Get through a
  paired PC) checks GitHub only.
- **The update itself** works as always: the app shows the **TermPocket update** window, and your terminals keep
  running (see the [user guide](user-guide.md#updating-the-desktop-app)).

**Safety.** Every package is signed with TermPocket's key. The app checks the signature and the signed version before
it installs anything, so a changed package is refused. The relay only copies the signatures; it never has the
signing key, so it cannot make an update of its own. A relay can at most leave a new version out, and the app asks
GitHub too, so the update still comes. The app sends the relay key only to your relay (the address in
`relay.json`), never to GitHub. The relay needs no GitHub account or token: the feed and the packages are public.

**Disk.** About **60 MB** per version (three packages of about 17–20 MB each). While a new version downloads, the
old one stays until the new one is complete, so for a while about 120 MB. Older versions are removed. The relay
also leaves `SYNC_MIN_FREE_MB` (500 MB) free on the disk, as for uploads. On a shared host, count it in the
account's quota.

**Network.** The server must reach GitHub over HTTPS (`github.com` and the address it sends downloads to,
`release-assets.githubusercontent.com`). Each new version is downloaded once for all your computers.

**Settings** (in `relay/.env`, see [2. Configure it](#2-configure-it)):

| Variable | Default | Meaning |
|---|---|---|
| `UPDATES` | on | `0` turns the copy off. |
| `UPDATES_FEED` | GitHub's feed | The update feed to copy (an `https://` address). |
| `UPDATES_POLL_MIN` | `10` | Minutes between two checks of the feed (1–1440). |
| `UPDATES_MAX_MB` | `150` | Largest package the relay downloads, in MiB (1–2048). |

**When it is off** (`UPDATES=0`, or `RELAY_DATA` is not writable or lies inside `WEB_ROOT`): the relay answers
`/updates/v1/…` with `404` as relay 1.4 does, it sends no update messages, and `/healthz` has no `updates` field.
Your computers then get their updates from GitHub, exactly as before. You can delete `RELAY_DATA/updates/`.

**Check it.** The relay log shows `updates: on (feed …, every 10 min)` at the start, and
`updates: 2.4.1 is ready (3 files, 56.7 MB)` once a version is complete. `curl https://pc.example.com/healthz` shows
`"updates":"2.4.1"` (`null` until the first copy is complete). On a computer, the app's log (`host.log`) says
`update: 2.4.1 is ready (from server)` when it downloaded the update from your relay.

**Newer only.** The relay never goes back to an older version. If the feed goes back (a release was taken back), the
relay keeps its newer copy and logs `updates: the feed has 2.4.0, older than the mirrored 2.4.1: keeping 2.4.1
(remove …/updates to follow the feed back)`. Installed apps never go back to an older version either. To follow the
feed back: stop the relay, delete `RELAY_DATA/updates/`, start it again.

**Behind a proxy.** Nothing to set: the relay works behind your host's HTTPS proxy as it is (Caddy and the nginx
example above pass everything it needs). The download address in the relay's answer uses the host name of the
request, and the app moves it onto its own `relay.json` address anyway. Packages are sent with
`Cache-Control: no-transform`, so a proxy does not compress them. What the relay is asked for: `GET
/updates/v1/<os>/<arch>/<installed version>` and `GET /updates/v1/files/<version>/<file>`, both with the relay key
([PROTOCOL.md §10.20](../PROTOCOL.md#1020-relay-15-desktop-updates-updatesv1-termpocket-24)).

## Updating

From a desktop release, on the server, in the folder that holds `relay/` (your `.env` and `data/` are not
in the archive, so they stay):

```sh
ver=2.4.0        # the version of the TermPocket app on your PCs
curl -fLO "https://github.com/ehabmansour1/TermPocket/releases/download/desktop-v$ver/termpocket-relay-$ver.tar.gz"
rm -rf relay/web && tar -xzf "termpocket-relay-$ver.tar.gz"
cd relay && npm ci --omit=dev && sudo systemctl restart termpocket-relay   # or pm2 restart / docker build + run
```

From git:

```sh
cd TermPocket && git pull
cd agent && npm install --ignore-scripts && node scripts/vendor.js && cd ..
rm -rf relay/web && cp -r web relay/web
cd relay && npm install --omit=dev && sudo systemctl restart termpocket-relay   # or pm2 restart / docker build + run
```

Keep `relay/web` at the same version as the app (or the agent) on your PC.

### Updating to relay 1.1 (several PCs)

Relay 1.1 works with every older agent and with phones paired before, so update the relay **before** the
app on your PCs:

1. Back up `relay/.env` and the current `relay/server.js` (rolling back = copying it back and restarting).
2. Upload the new `relay/server.js`, `relay/package.json`, `relay/package-lock.json`, and the new `web/`
   (with `vendor/`) into the relay's `WEB_ROOT` (the new app understands pairing codes). From a desktop
   release: all of them are in `termpocket-relay-<version>.tar.gz` (`relay/`, with `relay/web/`); download
   it on the server as in [Updating](#updating).
3. In `relay/`: `npm ci --omit=dev` (`ws` is unchanged).
4. Create the state folder: `mkdir -p relay/data && chmod 700 relay/data`, owned by the relay's user.
   systemd: add `ReadWritePaths=<relay dir>/data` (the unit has `ProtectSystem=strict`). Docker: mount
   `-v termpocket-relay-data:/app/data`, writable by `USER node`. Shared host with a reserved port: just the
   write permission.
5. Optional: `RELAY_DEFAULT_MACHINE=<the desktop's machineId>` in `.env` (the `"machineId"` of
   `%APPDATA%\TermPocket\config.json` on that PC).
6. Restart the relay the way it runs today.
7. Check `curl https://pc.example.com/healthz` → `"relay":"1.1.0"` (or newer), `"multi":true`, `"pcOnline":true` (a PC
   with the older app is in the "legacy" slot; phones still work). Open an old phone once: it must connect.
8. Then update the app on the main PC; check
   `curl "https://pc.example.com/healthz?m=<desktop machineId>"` → `"online":true,"default":true`, and an
   old phone again. Only then install and pair the second PC.
9. Rollback: restore the old `server.js` and restart. Relay 1.0 ignores `data/` and every new parameter.
   If the second PC has a `relay.json`, remove it (Welcome › This PC › Relay › Stop using the relay, or
   delete the file), or the two PCs replace each other. Rolling `web/` back too is safe.
10. A `relay.json` copied by hand to a second PC must contain `"default": false`.
11. If a computer that received the relay key (Devices shows "had your relay key") is lost or revoked: set
    a new `RELAY_KEY` in `.env`, restart the relay, and put the new key into `relay.json` on every PC that
    uses it.

### Updating to relay 1.2 (Upload/Get)

Relay 1.2 adds the Upload/Get storage and works with every older app, so update the relay **before** the
app on your computers:

1. Back up `relay/.env` and the current `relay/server.js` (rolling back = copying it back and restarting;
   relay 1.1 ignores `data/sync/`).
2. Upload `relay/server.js`, **`relay/sync.js` (a new file)**, `relay/package.json` and
   `relay/package-lock.json`. There is no new dependency: `npm ci --omit=dev` is not needed (running it is
   harmless). Docker: the Dockerfile above copies `sync.js` too (`COPY server.js sync.js ./`); rebuild the
   image.
3. `RELAY_DATA` must be writable (as for 1.1, step 4 above); the relay creates `data/sync/` (`0700`) when it
   starts.
4. Optional, in `.env`: `SYNC_QUOTA_MB`, `SYNC_TTL_DAYS`, `SYNC_MIN_FREE_MB`, `SYNC_MAX_OBJ` (see
   [2. Configure it](#2-configure-it)).
5. Restart the relay; its log shows `sync: ready (…)`. Check `curl https://pc.example.com/healthz` →
   `"relay":"1.2.0"`, `"sync":1`. `"sync":0` means it is off and the relay log says why (`SYNC=0`, or
   `RELAY_DATA` is not writable or lies inside `WEB_ROOT`).
6. **Proxy body check** (once, after the app on one computer is updated): Welcome › Upload/Get › **Test
   upload size**. It uploads one random 1 MB piece (nothing is removed; it expires after `SYNC_TTL_DAYS`).
   If it reports that the proxy refuses 1 MB uploads (the proxy answered `413` or dropped the connection),
   raise the proxy's body limit (nginx: `client_max_body_size 2m;`) or set `SYNC_MAX_OBJ=524288` in `.env`
   and restart the relay; the app reads the new limit by itself. The same check without the app:
   ```sh
   head -c 1048576 /dev/urandom > /tmp/tp-1m.bin
   curl -s -o /dev/null -w '%{http_code}\n' -X PUT --data-binary @/tmp/tp-1m.bin \
     https://pc.example.com/sync/v1/obj/0000000000000000000000000000000000000000000000000000000000000000
   ```
   `413` means the proxy refuses 1 MB bodies. `401` means the body got through to the relay (which refuses
   it: no credential). Some proxies answer `502` instead of `401` here, because the relay drops a refused
   upload without reading it; that also means the proxy let the size through (step 5 already showed the
   relay is up). Each run counts as one bad credential for your address (10 in 10 minutes block it for a
   while), so prefer the app's **Test upload size**.
7. Check that the disk (or the account's quota on a shared host) holds `SYNC_QUOTA_MB` plus the 500 MB the
   relay leaves free. When a quota the relay cannot see is reached, uploads are refused (`507`).
8. Then update the app on your computers. Rollback: restore the old `server.js`, delete `sync.js` and
   restart; the app then says the server needs relay 1.2 for Upload/Get and everything else works as
   before. `data/sync/` can stay or be deleted.

### Updating to relay 1.3 (the vault)

Relay 1.3 adds the [vault](#the-vault-relay-13); Upload/Get and every older app work as before, so update the
relay **before** the app on your computers:

1. Back up `relay/.env`, `relay/server.js`, `relay/sync.js`, `relay/package.json` and
   `relay/package-lock.json` (rolling back = copying them back and restarting; relay 1.2 ignores
   `data/sync/vault/`).
2. Upload `relay/server.js`, `relay/sync.js`, `relay/package.json` and `relay/package-lock.json` (from a
   desktop release: all in `termpocket-relay-<version>.tar.gz`, see [Updating](#updating)). There is no new
   file and no new dependency.
3. Optional, in `.env`: `VAULT_QUOTA_MB` (256 by default, part of `SYNC_QUOTA_MB`).
4. nginx: raise `client_max_body_size` to `5m` (see [nginx](#nginx)) and reload it.
5. Restart the relay; its log shows `sync: ready (…, vault 0 ref(s), ≤ 256 MB)`. Check
   `curl https://pc.example.com/healthz` → `"relay":"1.3.0"`, `"sync":1`.
6. Then update the app on your computers. Rollback: restore the backed-up files and restart; the app then
   says the server needs relay 1.3 for what uses the vault, and everything else works as before. Relay 1.2
   does not keep what the vault lists (its sweep expires those pieces like uploads), so delete
   `data/sync/vault/` after a rollback; your computers write their records again once the relay is 1.3.

### Updating to relay 1.4 (browsers)

Relay 1.4 adds [browser devices](#browsers-and-the-server-copy-relay-14) for the website's server copy;
Upload/Get, the vault and every older app work as before, so update the relay **before** the app on your
computers:

1. Back up `relay/.env`, `relay/server.js`, `relay/sync.js`, `relay/package.json` and
   `relay/package-lock.json` (rolling back = copying them back and restarting).
2. Upload `relay/server.js`, `relay/sync.js`, `relay/package.json` and `relay/package-lock.json`, and the new
   `web/` into `WEB_ROOT` (from a desktop release: all in `termpocket-relay-<version>.tar.gz`, see
   [Updating](#updating)). There is no new file and no new dependency.
3. Optional, in `.env`: `WEB_DEVICE_MB` (32), `WEB_UPLOAD_MB` (128), `SYNC_MAX_BROWSERS` (8).
4. Restart the relay. Check `curl https://pc.example.com/healthz` → `"relay":"1.4.0"`, `"sync":1`.
5. Then update the app on your computers, turn on Welcome › Server copy on one of them, and set up the
   browser from the website while that computer is on.
6. Rollback: **first remove the browsers** on a computer (Welcome › Server copy › Remove on each), because
   relay 1.3 does not limit what a browser device may do. Then restore the backed-up files and restart. The
   computers and the website then say the server needs relay 1.4 for the server copy; everything else works
   as before. Edits that only the relay had stay in the browsers that made them.

### Updating to relay 1.5 (short-lived records)

Relay 1.5 adds [short-lived records](#keeping-work-when-a-computer-is-off-relay-15) and
[updates through your server](#updates-through-your-server-relay-15-termpocket-24); Upload/Get, the vault, the
server copy and every older app work as before, so update the relay **before** the app on your computers:

1. Back up `relay/.env`, `relay/server.js`, `relay/sync.js`, `relay/package.json` and
   `relay/package-lock.json` (rolling back = copying them back and restarting).
2. Upload `relay/server.js`, `relay/sync.js`, **`relay/updates.js` (a new file: `server.js` does not start
   without it)**, `relay/package.json` and `relay/package-lock.json`, and the new `web/` into `WEB_ROOT` (from a
   desktop release: all in `termpocket-relay-<version>.tar.gz`, see [Updating](#updating)). There is no new
   dependency. Docker: the Dockerfile above copies `updates.js` too (`COPY server.js sync.js updates.js ./`);
   rebuild the image.
3. Optional, in `.env`: the [settings for a small host](#settings-for-a-small-host) (`SYNC_QUOTA_MB`,
   `VAULT_QUOTA_MB`, `SYNC_TTL_DAYS`), and `UPDATES=0` if the relay should not keep the app's updates.
4. Restart the relay; its log shows `updates: on (…)`. Check `curl https://pc.example.com/healthz` →
   `"relay":"1.5.0"`, `"sync":1`, and a minute or two later `"updates":"<the newest app version>"`.
5. Then update the app on your computers. From TermPocket 2.4 on, they get their next updates from the relay.
6. Rollback: restore the backed-up files, delete `relay/updates.js` and `data/updates/` (relay 1.4 does not use
   them), delete `data/sync/vault/short.ids` (relay 1.4 does not keep it up to date) and restart. The pieces on the
   short list then expire after `SYNC_TTL_DAYS` + 1 day like the others, TermPocket goes back to its smaller daily
   budgets, and your computers get their updates from GitHub again.

## Security notes

- **`RELAY_KEY` lets a PC register with the relay; it gives no access to the PC.** Keep it secret anyway:
  with it, someone could register under your PC's machine id, take its place on the relay (the newest
  connection for a machine id replaces the old one; the replaced PC tries again every 30 s) and receive the
  connections meant for it — including the token each device sends first. The key is shared by all your
  PCs on the relay, so give it only to your own computers (the app shares it only with paired computers,
  never with phones). The tray monitor turns amber when your PC loses the relay; rotate the key (and revoke
  or re-pair devices) if you suspect it leaked.
- **The pairing token gives full control of the PC.** The relay only forwards it. Anyone who can read the
  relay's traffic (the server, its admin, its proxy) can read it: that is why the relay must run on a
  server you trust.
- **Rotate the relay key:** put a new `RELAY_KEY` in `relay/.env`, restart the relay, put the same key in
  `relay.json` on every PC that uses the relay, restart their agents (or the app).
- **Limits built into the relay:** at most 60 new client connections per address per minute, at most 64
  clients at once (32 per PC), 10 bad relay keys per address in 10 minutes, 16 MB per message, 4 MB
  buffered per client while the PC opens its side (15 s), `RELAY_MAX_MACHINES` PCs. The agent itself
  additionally locks out an address after 10 failed pairing attempts in 10 minutes — it sees the phone's
  real address, forwarded by the relay.
- Pairing codes never reach the relay's or the proxy's logs: the PC announces only a hash of each live
  code, and a joining device connects with that hash (`/ws?pair=…`). The code itself travels inside the
  encrypted connection, and nothing is added without your **Allow** on the PC.
- `/healthz?m=<id>` tells anyone whether that PC is online (and since when it was last seen). Machine ids
  are not secrets; `/healthz` never lists them.
- The relay compares the key in constant time, serves only files inside `WEB_ROOT` (no dot-files, no path
  traversal) and sends `nosniff`, `no-referrer`, `X-Frame-Options: DENY` and HSTS headers.
- **Upload/Get (relay 1.2)** stores only ciphertext: the sync key stays on your computers. The relay (and
  anyone with access to the server) sees which computers upload, when, how much, and opaque repository
  tags, never names or contents. A computer's `TP-Sync` credential lets it store and fetch encrypted
  uploads until it is removed; it cannot read them without the sync key and gives no access to any PC. The
  relay key can register and remove sync computers and empty the storage. `/sync/v1` answers `401` before
  reading any request body, writes nothing for unauthenticated requests, and serves only files of
  `RELAY_DATA/sync/obj` by their 64-hex id.
- **Browser devices (relay 1.4)** have a `TP-Sync` credential limited to the server copy (see
  [Browsers and the server copy](#browsers-and-the-server-copy-relay-14)). Without the sync key it reads
  nothing, but it can download all the ciphertext and fill its own share. A lost browser: remove it on a
  computer (Welcome › Server copy › Remove), then rotate the sync key there if someone could have copied it.
  The relay serves the website's code, so a changed server could read what a browser opens: run the relay
  only on a server you trust (more in [security.md](security.md)).
- **Short-lived records (relay 1.5)** change nothing in what the relay can read: it also sees which records are
  marked short-lived (so, most likely, which hold terminals and conversations), how often they change and their
  sizes, never what they say.
- **Updates through your server (relay 1.5).** `/updates/v1` needs the relay key, like `/agent` (10 bad keys per
  address in 10 minutes block it for a while), and serves only the files of the complete copy, by their names in
  its own list. The app installs a package only when TermPocket's signature and the signed version match, so a
  changed server can hold an update back but cannot install anything of its own. The relay sees when each computer
  checks for updates, which version it has, and when it downloads one. The relay key never goes to GitHub, and the
  relay needs no GitHub token.
- Keep the relay process unprivileged (the systemd unit above), keep Node.js updated, and don't run other
  untrusted sites on the same domain.
- The tray monitor and the dashboard show whether the relay is connected and notify you when a **new
  device** connects through it or someone fails to pair.

More: [security.md](security.md).

## Troubleshooting the relay

| Symptom | Fix |
|---|---|
| Relay exits with `RELAY_KEY missing or too short` / `PORT missing` | `relay/.env` is missing, not next to `server.js`, or the key has fewer than 32 characters. |
| `/healthz` says `"pcOnline": false` | The PC is not connected: check `relay.json` (url, key), restart the agent, look at the dashboard's *Public access* card and `%APPDATA%\TermPocket\agent.log`. |
| Agent log: `401` / `bad relay key` in the relay log | The keys differ. Copy `RELAY_KEY` again (no quotes or spaces). After 10 bad keys the address waits 10 minutes (`429`). |
| The app loads but says offline / reconnecting forever | WebSocket upgrades don't reach the relay: check the proxy's `Upgrade` / `Connection` headers (nginx) and that `/ws` is not blocked. |
| Phone gets close code `4503 PC offline` | The relay runs but the PC isn't connected (see above). Old links (no machine id) go to the default PC: check `/healthz?m=<id>` shows `"default":true` for the PC you expect, or set `RELAY_DEFAULT_MACHINE`. |
| Close code `4503 unknown PC` | The relay has never seen that machine id (a new relay, a different `RELAY_DATA`, or the PC was forgotten after `RELAY_MAX_MACHINES`): start TermPocket on that PC so it registers again. |
| Close code `4404 unknown pairing code` | No PC on that relay is showing that code: make a new code on the PC (tray › Pair a device…) and check that PC uses this relay. |
| Close code `1013 too many connections to this PC` | 32 clients are connected to that PC through the relay; close some windows or tabs. |
| PC log: `503 Too many PCs` | `RELAY_MAX_MACHINES` PCs are online; raise it in `.env`. |
| Two PCs keep disconnecting each other (`another PC with the same machine id took this PC's place`) | The relay is older than 1.1, or two PCs have the same `machineId` (a copied `config.json`): update the relay, or delete `machineId` from one `config.json` (a new one is made). |
| Relay log: `RELAY_DATA … is not writable` | Create `relay/data` and give the relay's user write access (systemd: `ReadWritePaths`, Docker: a volume). Until then the default PC is chosen again after each restart. |
| Phone gets `4504 PC did not answer` | The PC did not open its data socket within 15 s: the PC is asleep or its connection is very slow. |
| Blank page or missing styles from the relay | `relay/web` is missing or has no `vendor/` folder (see step 1). |
| `/healthz` says `"sync":0`, or the app says the server has no Upload/Get | The relay log line `sync: off: …` says why: `SYNC=0` in `.env`, or `RELAY_DATA` is not writable or lies inside `WEB_ROOT`. A relay older than 1.2 has no `"sync"` field at all: update it ([Updating to relay 1.2](#updating-to-relay-12-uploadget)). |
| Upload: "your server's proxy refuses 1 MB uploads" / `413` | The proxy caps request bodies: nginx `client_max_body_size 5m;`, or set `SYNC_MAX_OBJ=524288` and restart the relay. |
| Upload: the server is full (`507`) | `SYNC_QUOTA_MB` is used up, or the disk has less than `SYNC_MIN_FREE_MB` free. Raise the quota, free disk space, or wait: uploads expire after `SYNC_TTL_DAYS`. |
| The vault is full (`507` with `"vault":true`) | `VAULT_QUOTA_MB` is used up (relay 1.3). Raise it (within `SYNC_QUOTA_MB`) and restart the relay. What only removed records or versions older than the 10 kept listed is freed by the sweep once nothing has referred to it for `SYNC_TTL_DAYS`. |
| "Update your server to relay 1.5 to keep more conversations." | The relay is 1.4: TermPocket keeps smaller daily budgets for conversations and terminal history. [Update it](#updating-to-relay-15-short-lived-records). |
| "Your server is nearly full for conversations: some changes were not kept today." (or terminal history) | That kind used its [budget](#budgets) for today: its new pieces wait until tomorrow; the last lines of each terminal and the end of each conversation still go. Update the relay to 1.5, or raise `SYNC_QUOTA_MB` (within the disk or the account's quota) and restart the relay. |
| "Too many conversations are kept on your server. Close old Claude terminals." | This computer has 208 records on the relay ([256 records per computer](#256-records-per-computer)). Close Claude terminals you no longer need: their conversation records are removed 24 hours later. |
| Relay log: `sync: the short list is full (262144 ids)` | More than 262,144 pieces wait to expire after a day; the others are kept for `SYNC_TTL_DAYS` + 1 day. The list empties as they expire. If the server gets full, lower `SYNC_TTL_DAYS`. |
| "Your server needs relay 1.4 for the server copy." | The relay is older than 1.4: [update it](#updating-to-relay-14-browsers). `/healthz` shows the version. |
| A computer cannot set up a browser (`409` `E_TOOMANY` with `"web":true`) | `SYNC_MAX_BROWSERS` browsers are set up already: remove an old one on a computer (Welcome › Server copy), or raise the setting and restart the relay. |
| The website keeps its edits in the browser (`507` or `429` with `"web":true`) | The browser's share is full (`WEB_DEVICE_MB`), the vault is more than 85% full (`VAULT_QUOTA_MB`), or the browser stored `WEB_UPLOAD_MB` today. Turn on a computer: it applies the edits and frees the browser's records. Or raise the setting and restart the relay. |
| Relay log: `sync: bad credential from …` | A removed computer, or an old credential. After 10 in 10 minutes that address waits (`429`). In the app: Welcome › Upload/Get › "this computer was removed: Set up again". |
| Connections drop after about a minute | The proxy's idle timeout is too short; set `proxy_read_timeout 3600s` (nginx) or the panel's equivalent. |
| Relay log: `updates: …; trying again in 10 min` | The relay could not get the update feed or a package: the server cannot reach GitHub over HTTPS (a firewall, or a host that blocks outgoing connections), the disk or quota is too full (`not enough free disk space`), or a package is larger than `UPDATES_MAX_MB`. It keeps the copy it has and tries again. Your computers still get updates from GitHub. If the server can never reach GitHub, set `UPDATES=0`. |
| `/healthz` says `"updates":null` for a long time | The first copy is not complete yet: see the relay log (the row above). |
| `/healthz` has no `"updates"` field | The copy is off (`UPDATES=0`, or `RELAY_DATA` is not writable or lies inside `WEB_ROOT`: the log line `updates: off (…)` says why), or the relay is older than 1.5. Your computers get their updates from GitHub. |
| Relay log: `updates: the feed has …, older than the mirrored …` | A release was taken back. The relay keeps its newer copy; to follow the feed back, stop the relay, delete `RELAY_DATA/updates/` and start it again. |
| Relay exits with `Cannot find module …/updates.js` | `relay/updates.js` (new in relay 1.5) is missing: copy it next to `server.js` ([Updating to relay 1.5](#updating-to-relay-15-short-lived-records)). |
| Desktop app: `relay refused the connection` | Same causes as with the agent: the key (`401`), the address waiting after bad keys (`429`), or the proxy (`502`). The app's log (`engine.log`) has the `[relay]` lines. |
| Desktop app: the relay works from a browser on the PC but the app cannot connect | The app checks certificates against the public web roots only and does not use a proxy from `HTTPS_PROXY`: a network that requires a proxy, or a relay with a self-signed or private-CA certificate, does not work with the app's relay client. Use a public certificate (Let's Encrypt) and a network that reaches the relay directly. |
