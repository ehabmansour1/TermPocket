# TermPocket FAQ

Questions about TermPocket: the desktop app, terminals, VS Code, and using your PC or Mac from a phone or
another computer. Something missing? [Open a discussion or an issue](https://github.com/ehabmansour1/TermPocket/issues).

- [General](#general)
- [Claude Code and AI coding agents](#claude-code-and-ai-coding-agents)
- [VS Code](#vs-code)
- [Connecting](#connecting)
- [Security and privacy](#security-and-privacy)
- [Alternatives](#alternatives)
- [Screen and Remote Desktop](#screen-and-remote-desktop)
- [Using it day to day](#using-it-day-to-day)
- [بالعربية](#بالعربية)

## General

### What is TermPocket?
A free, open-source desktop app for Windows and macOS: a light VS Code-like editor with terminals that keep
running (also after a PC restart), Git Source Control, and access from your phone or a laptop browser to the
same terminals, files and Claude Code sessions. On Windows PCs also the screen with mouse and keyboard, and
system controls. The phone app is an installable web app (PWA) that your PC serves.

### How do I control VS Code from my phone?
1. [Install TermPocket](../README.md#install) on the PC (the desktop app, plus the VS Code extension).
2. [Connect your phone](../README.md#connect-your-phone) with Tailscale and scan the pairing QR code.
3. Open the **Code** tab, pick a VS Code window, and browse, edit and save its files; see Problems; run
   commands from the command list. Its terminals are in the **Terminals** tab.

Every VS Code window on the PC connects to TermPocket by itself.

### Can I use it from another computer, not just a phone?
Yes. Open the same pairing link in Chrome or Edge on a laptop (any OS) and install it as an app. The
desktop layout gives you terminal tabs, a full VS Code workbench (Monaco editor, explorer, Source Control,
Command Palette) and a Remote Desktop mode.

### Does it work on iPhone or iPad?
The app is tested on Android with Chrome and on laptop browsers. iPhone / iPad Safari is untested; it may
work in the browser, but installing it as an app and some keyboard features are not verified.

### Can the PC run macOS or Linux?
**macOS: yes.** The desktop app runs on macOS 11 or newer (Apple Silicon and Intel). Screen and System
control need a Windows PC. **Linux:** not yet. The phone and laptop side runs in any modern browser.

### Is it free? What is the license?
Free and open source under the [MIT license](../LICENSE). There is no paid tier and no hosted service.
Tailscale, which it uses by default, has a free plan for personal use.

### Do I need to install an app from the Play Store?
No. The app is a PWA: open the pairing link in Chrome and choose **Install app** / **Add to Home screen**.
It then opens full-screen like a normal app, and updates itself when TermPocket on the PC updates.

## Claude Code and AI coding agents

### How do I use Claude Code from my phone / Android?
Open the **Terminals** tab, start a new terminal (in your project folder) and run `claude`. It is a real
shell on your PC, so Claude Code works with your files, Git, Node, Python and everything else installed
there. The extra-keys row gives you Esc, Tab, Ctrl, arrows and ^C, which Claude Code's interface needs.

### Will my Claude Code session keep running if my phone locks or loses signal?
Yes. Terminals run on the PC in the *terminals host*, not on the phone. Close the app, switch networks or
lose signal — the session keeps working, and when you come back the terminal reconnects with its full
scrollback. It even survives quitting or updating TermPocket. After a PC restart the shell comes back in its
folder and Claude Code resumes the conversation.

### Can I see a Claude Code session I started in a VS Code terminal?
Yes. VS Code's terminals appear under their window in the Terminals tab:

- **Mirrored terminals** (profile *TermPocket (mirrored)*) show everything from the first line, live, and you
  can type into them from both sides. Turn on **Phone-visible VS Code terminals** to make every new VS Code
  terminal mirrored.
- **Ordinary terminals** open in the **Live** view: you see exactly what VS Code draws — Claude Code's
  full-screen interface included — and can type into it. A session that was already running before the
  extension started (for example after a VS Code reload) shows its current screen, and live output from
  the next command on.

### Does it work with other terminal AI agents — Codex CLI, Gemini CLI, Aider, OpenCode…?
Yes. Anything that runs in a Windows terminal runs in TermPocket: it is a real ConPTY shell with 256
colours, true colour and full-screen apps.

### Can I approve Claude Code's prompts or answer its questions from my phone?
Yes — you type into the same terminal, so menus, `y/n` prompts and arrow-key selections work with the
extra-keys row.

## VS Code

### Is this a VS Code in the browser like vscode.dev?
No. The Code tab is a VS Code-like workbench for a folder of your PC, or for a VS Code window already open
there. It runs in your browser, but files, Git and terminals stay on the PC.

### Do I need VS Code at all?
No. The desktop app has its own editor, and the phone's Code tab opens the PC's folders without VS Code.
Only VS Code's own windows and terminals need the extension.

### Does it see unsaved changes?
Yes. If a file is open in VS Code, the app reads the editor's current text, and saving writes through VS
Code. On a laptop, Ctrl+S first checks that the file didn't change on the PC meanwhile and asks before
overwriting.

### Can I run VS Code commands, tasks and Git from my phone?
Yes: the Command Palette (laptop) or command list (phone) runs any VS Code command in that window. Source
Control can stage, unstage, discard and commit.

### Does it work with VS Code Insiders, VSCodium, Cursor or other forks?
It is built and tested with VS Code (stable API only, version 1.93+). Forks that can install a `.vsix` may
work but are untested.

### Does it work in remote windows (WSL, SSH, Dev Containers)?
The extension is a UI extension, so it runs on the PC side of a remote window and connects to TermPocket.
Files and editors work through VS Code; Git status isn't available there (the Git extension runs on the
remote side).

## Connecting

### Does it need port forwarding, a public IP or dynamic DNS?
**No.** With Tailscale, your phone reaches the PC through your private tailnet, even behind CGNAT or
mobile data. With the self-hosted relay, the PC connects *out* to your server. **Never forward port 8765
on your router.**

### Why Tailscale?
It is the simplest secure option: a private WireGuard network between only your devices, with a real HTTPS
certificate for `https://<pc>.<tailnet>.ts.net` through `tailscale serve`. HTTPS is what makes the app
installable, lets it start offline, and enables clipboard sync and keyboard lock. Nothing on your PC is
exposed to the internet.

### Can I use it without Tailscale?
Yes, two ways:

- your own **relay** on a server and domain you control ([docs/relay.md](relay.md)) — for devices that can't
  run Tailscale;
- **LAN only**: set `"host": "0.0.0.0"` in `config.json` and open `http://<pc-ip>:8765` at home. Plain HTTP
  means no app install, no clipboard sync, no keyboard lock, and everyone on that network can reach the
  login. Only on networks you trust.

### Can I use ZeroTier, WireGuard or another VPN instead?
Anything that gives the phone a route to the PC can work, but you lose the automatic HTTPS that
`tailscale serve` gives you. Bind TermPocket to the VPN address (`"host"`) and add any host name you use to
`allowedHosts`.

### Is there a hosted TermPocket service?
No, by design. Your PC talks to your devices over your tailnet or through a relay **you** run.

### How much data does it use?
Terminals, files and system info use very little. The screen is the heavy part: the default Medium preset
sends 2 fps at 1280 px, typically 20–80 KB per frame and only when something changed; HD Remote Desktop
can use up to about 1.8 MB/s while video plays. Numbers: [user guide](user-guide.md#bandwidth-screen-streaming).

### Can I control several PCs?
Yes. Install the app on each one, then add them in Welcome › PCs › **Add a PC**. One relay can serve all of
them; the website lists them under Menu › **Computers**.

### Can several phones connect at once?
Yes. They share terminals (each one sees the same output) and each can stream the screen.

## Security and privacy

### Is TermPocket safe?
It is designed to be: TermPocket listens on localhost only, Tailscale (or your own relay) is the only way
in, every connection needs a 256-bit pairing token, failed logins are rate-limited, DNS-rebinding and
cross-site WebSocket attacks are refused, and the VS Code extension and the terminals host authenticate
with challenge-response so the token never crosses the wire there. The token gives full control of the
PC, so keep it like a password. Full threat model: [security.md](security.md).

### What happens if someone sees my QR code?
They have your token. They would still need to reach TermPocket (be on your tailnet or relay), but rotate
the token: delete `token` from `config.json`, restart TermPocket, pair again.
[How](security.md#rotate-the-token-revoke-every-phone). A pairing **code** someone saw is harmless: it works
once, for 10 minutes, and only after you press **Allow** on the PC; a device paired with a code can be
revoked on its own ([Devices](security.md#turn-off-legacy-pairing--revoke-a-device)).

### Does TermPocket send my code or data anywhere?
No. No telemetry, no analytics, no accounts, no CDN. Traffic goes only between your devices (or through
your own relay).

### Does TermPocket run as administrator?
No, it runs as you, and it should. Windows then doesn't let it type into apps running as administrator, and
UAC prompts can't be seen or clicked remotely.

### Who can open the dashboard and the pairing page?
Only the PC itself: `/pair`, `/status` and `/monitor` refuse anything that isn't a direct local request.

## Alternatives

### TermPocket vs code-server
[code-server](https://github.com/coder/code-server) runs a separate VS Code server you open in a browser.
TermPocket instead drives the VS Code windows you already have open on your Windows desktop, adds durable
terminals, the screen and system control, and has a phone-first UI. code-server is the better choice for
a headless Linux server.

### TermPocket vs VS Code Remote Tunnels / vscode.dev
Tunnels give you a full VS Code in the browser connected to your machine, through Microsoft's tunnel
service and a GitHub / Microsoft sign-in. TermPocket uses no third-party relay (Tailscale's traffic is
end-to-end encrypted between your devices, or you run your own relay), works with your desktop windows and
terminals as they are, and adds screen and system control. Tunnels' browser UI is not built for phones.

### TermPocket vs Chrome Remote Desktop, AnyDesk, TeamViewer, RDP
Remote-desktop apps send pixels: reading code or a terminal on a phone screen is painful. TermPocket gives
you native terminals and files sized for the phone — and a screen view / Remote Desktop mode when you do
need the desktop. Windows' own RDP also signs your desktop session out of the PC's screen; TermPocket
doesn't.

### TermPocket vs Termius, JuiceSSH or another SSH client
SSH clients need an SSH server on Windows, keys, and a way to reach port 22. Their sessions end when the
connection drops unless you add tmux-like tools. TermPocket needs no SSH server, keeps terminals alive by
itself, and also shows VS Code's terminals, files and the screen.

### TermPocket vs GitHub Codespaces
Codespaces runs your project in the cloud. TermPocket uses your own PC, with your local tools, data and
hardware, for free.

## Screen and Remote Desktop

### Can I see and control the PC's screen?
Yes: the **Screen** tab streams any monitor (or all of them) with touch or trackpad mouse control and a
keyboard. On a laptop, **Remote Desktop mode** gives a full-screen, RDP-like experience with keyboard lock
and clipboard sync.

### Why is the screen black?
UAC prompts and the lock screen run on Windows' secure desktop, which can't be captured. The stream
continues when they close.

### Can I send Ctrl+Alt+Del?
No app can. Use the **Task Manager** button (Ctrl+Shift+Esc), and **Win** / **Alt+Tab**.

### Does it work with two or more monitors?
Yes. Pick a monitor or **All displays**; coordinates follow Windows' display scaling.

## Using it day to day

### Does the PC have to stay awake?
Yes. A sleeping or hibernated PC can't be reached, and TermPocket can't wake it (no Wake-on-LAN). Set
Windows' sleep timer accordingly when you plan to work remotely. With a second computer (for example a Mac)
and your own relay 1.3, you can keep working while the PC is off:
[Keep a copy of every project](user-guide.md#mirror-and-working-when-the-pc-is-off). With relay 1.4 the
website can also edit an encrypted copy of your projects when both computers are off:
[the server copy](user-guide.md#when-both-computers-are-off-the-server-copy).

### Can I continue my terminals when the PC is off?
**Yes, with TermPocket 2.4 on both computers** and a one-time setup: Welcome › *Keep working when a
computer is off* › **Set up**, first on the PC, then on the Mac (both on, your own relay 1.3 or newer;
1.5 keeps the most). From then on each computer keeps its work on your relay, end-to-end encrypted, and
when the PC is off the Mac continues it:

- **files**: every Git project the PC works in, with its uncommitted changes, as a copy on the Mac;
- **terminals with their output** (up to 3000 lines): press Enter on one to continue it in your copy of
  its folder;
- **Claude conversations**: a Claude terminal resumes the same conversation. Only one computer writes it
  at a time; when the PC is back it shows *Continued on MACBOOK* with **Take back**;
- **worktrees**, for example one Claude made, on their branch with the commits not pushed yet.

What does not continue: programs that were running (a continued terminal is a new shell, so start your
dev server again), `.env` and other files Git ignores, files whose names look like keys, and folders
without Git. Uploads and downloads are speed-limited (150 KB/s and 300 KB/s by default); Git over ssh
(`git@…` remotes) is not. Run the relay on a host only you use; on a shared host keep Welcome ›
**Server copy for the website** off. Details:
[Keep working when a computer is off](user-guide.md#keep-working-when-a-computer-is-off).

### Does it keep working when the PC is locked?
Terminals, files, VS Code and system actions keep working; the screen view shows nothing until it is
unlocked.

### Does it start automatically?
Yes. The desktop app starts at login (tray › **Start at login**). The old 1.x agent used
`scripts\install-autostart.ps1`.

### How do I update?
The desktop app updates itself: it downloads a new version in the background and shows the **TermPocket
update** window with **Update now**; your terminals keep running, and you never need to uninstall it
([README › Updating](../README.md#updating)). With your own relay, it gets updates from your server. Old
1.x agent: run the [install one-liner](../README.md#one-liner-powershell) again (with `-Version 1.0.0`).
The phone app updates itself on its next start.

### Can I type Arabic or other languages?
Yes. Terminals take whatever your phone's keyboard types, and the Screen keyboard types Unicode text into
the PC.

### I used VS Control before. Do I need to re-pair?
No. TermPocket was called VS Control before 1.0 and keeps your pairing.
[Upgrading from VS Control](user-guide.md#upgrading-from-vs-control).

## بالعربية

<div dir="rtl">

### ما هو TermPocket؟
تطبيق مجاني ومفتوح المصدر لنظامي Windows و macOS: محرر خفيف يشبه VS Code، مع طرفيات (Terminals) تبقى تعمل
حتى بعد إغلاق البرنامج أو إعادة تشغيل الكمبيوتر، و Git. ومن هاتفك الأندرويد أو من متصفح أي لابتوب تصل إلى نفس
الطرفيات والملفات وجلسات Claude Code، وإلى شاشة الكمبيوتر والتحكم فيه (على Windows).

### كيف أتحكم في VS Code من الهاتف؟
ثبّت تطبيق TermPocket على الكمبيوتر، وثبّت إضافة VS Code (ملف ‎`.vsix`‎ في إصدار 1.0.0). صِل الهاتف بالكمبيوتر
عبر Tailscale أو الـ relay الخاص بك، ثم اختر **Pair a device…** على الكمبيوتر، وامسح رمز QR بالهاتف، واضغط
**Allow**. ستجد نوافذ VS Code ومجلدات الكمبيوتر في تبويب Code.

### كيف أستخدم Claude Code من الهاتف؟
افتح تبويب Terminals، وأنشئ طرفية جديدة في مجلد مشروعك، واكتب `claude`. الجلسة تعمل على الكمبيوتر نفسه،
لذلك تستمر حتى لو أُغلق الهاتف أو انقطع الإنترنت، وتعود إليها بكل ما فيها.

### هل أحتاج إلى فتح منفذ (Port Forwarding) في الراوتر؟
لا. الاتصال يتم عبر شبكة Tailscale الخاصة بك، أو عبر خادم وسيط (Relay) تستضيفه بنفسك. لا تفتح المنفذ 8765
في الراوتر أبدًا.

### هل هو آمن؟
الوكيل يستمع على الجهاز المحلي فقط، وكل اتصال يحتاج رمز اقتران (Token) عشوائي طوله 256 بت، ومحاولات الدخول
الخاطئة محدودة. لكن رمز الاقتران يعطي تحكمًا كاملًا في الكمبيوتر، فاحفظه مثل كلمة المرور ولا تنشر صورة رمز QR.

### هل يرسل TermPocket بياناتي إلى أي خادم؟
لا. لا توجد خدمة سحابية ولا حسابات ولا تتبع. البيانات تنتقل بين أجهزتك فقط.

### هل يعمل على الآيفون أو على ماك؟
تطبيق الكمبيوتر يعمل على Windows 10 و 11 وعلى macOS 11 أو أحدث (Apple Silicon و Intel). الشاشة والتحكم في
النظام لأجهزة Windows فقط. تطبيق الهاتف مُختبَر على أندرويد (Chrome) وعلى متصفحات اللابتوب؛ الآيفون غير مُختبَر.

### هل يمكنني الكتابة بالعربية؟
نعم، في الطرفيات وفي لوحة مفاتيح الشاشة.

</div>
