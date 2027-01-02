# Security Policy

A paired viewer can see your screen, send keyboard and pointer input, change shared video quality and receive system audio when enabled. Keyboard focus and relative pointer motion can reach other monitors.

## Reporting a vulnerability

Please do not open a public issue. Use GitHub's private vulnerability reporting: the **Security** tab of this repository, then **Report a vulnerability**. You will get an answer within seven days.

## Design

- A new random token for every session; the server refuses connections without it.
- The server listens on a private IPv4 address or on loopback for ADB reverse. Optional Avahi discovery publishes connection metadata without the token.
- Profile matching uses an untrusted viewer label. Any paired viewer can choose a matching name. Keep all configured profiles safe for anyone you pair with.
- Only trusted local config supplies hook commands. Hooks run as the desktop user. Treat event variables as data, quote shell expansions and avoid evaluating them as code. Native desktop IPC is local only.
- One client at a time by default.
- Always over TLS, with a self-signed certificate made for your local address on first use and kept, with its private key readable only by you, in `~/.local/share/yuxta/`. Browsers need a secure page for the video decoder and the app install, so there is no plain-HTTP mode. The first time, the browser warns about the certificate; accept it once.
- Every request head must arrive within 3 s and fit in 8 KiB; at most 16 connections, 4 per address, may be that far at once.
- Nothing is exposed to the internet, and Yuxta never opens ports on your router.

## Supported versions

Only the latest release receives security fixes.
