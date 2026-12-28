# Changelog

## 0.0.1

First release. Linux only (x86_64).

- Dashboard of running AI coding agents with memory, CPU, status and history charts.
- Plan limits and token use for Claude Code, Grok, OpenCode, Antigravity, GitHub Copilot and Kiro.
- Stop, force kill, hibernate and resume agents, with everything closed kept in History.
- Auto-close for idle agents. It is off until you turn it on.
- Rex integration: jump to an agent's pane, and command palette actions.
- Optional access from other devices on your Tailscale network.
- Requests using an unknown host name are refused, which blocks DNS rebinding. Add names with `REX_ALLOWED_HOSTS`.
- Downloads: a static binary for any x86_64 Linux distro, and an Arch Linux package.
