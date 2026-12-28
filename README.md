# Rex Agent Monitor

A local dashboard for every AI coding agent on this machine (Claude Code, opencode, Codex, Gemini CLI, Antigravity, Aider, Goose, Amp, Crush, Qwen, Copilot, Kiro, Cursor Agent, plus Ollama/llama.cpp runtimes). Charts show RAM, memory and CPU by agent, plan limits, token use, and memory freed by auto-close. Each agent's memory and CPU are broken down, and you can stop the agents you don't need.

![The Agents tab: memory in use, plan limits left, and each running agent](docs/screenshots/agents.png)

| Tokens | History | Phone |
|---|---|---|
| ![Plan limits and tokens per agent](docs/screenshots/tokens.png) | ![Closed agents, ready to resume](docs/screenshots/history.png) | ![The dashboard on a phone](docs/screenshots/phone.png) |

*Screenshots use made-up data.*

It's a single Rust binary with the web UI built in. It runs on Linux only for now, because it reads processes from `/proc`.

## Install

Download the files from the [Releases page](https://github.com/gambhirsharma/rex-agent-monitor/releases).

**Arch Linux (x86_64)**

```sh
sudo pacman -U rex-agent-monitor-0.0.1-1-x86_64.pkg.tar.zst
systemctl --user enable --now rex-agent-monitor
```

Remove it with `sudo pacman -R rex-agent-monitor`.

**Any other Linux distro (x86_64)**

```sh
tar xzf rex-agent-monitor-0.0.1-linux-x86_64.tar.gz
cd rex-agent-monitor-0.0.1-linux-x86_64
./install.sh               # installs to ~/.local/bin and starts a user service, no root needed
./install.sh --uninstall   # removes it again
```

Then open http://127.0.0.1:18742. Config and History are kept in `~/.local/state/rex-agent-monitor/`.

To check a download, put `SHA256SUMS` next to it and run `sha256sum -c --ignore-missing SHA256SUMS`.

**Latest `main` on Arch**

```sh
git clone https://github.com/gambhirsharma/rex-agent-monitor.git
cd rex-agent-monitor/packaging/arch
makepkg -si
```

This builds `rex-agent-monitor-git`. To update, run `git pull` and `makepkg -si` again, then restart the service.

## Settings

Set these as environment variables. For the service, run `systemctl --user edit rex-agent-monitor`, add them under `[Service]` as `Environment=NAME=value`, then restart it.

| Variable | Default | What it does |
|---|---|---|
| `PORT` | `18742` | Port to listen on. If it's taken, the server exits instead of sharing it. |
| `HOST` | `127.0.0.1` | Address to listen on. |
| `REX_LISTEN` | `local` | `tailscale` also listens on this machine's Tailscale addresses, so other devices on the tailnet can open the dashboard. |
| `REX_ALLOWED_HOSTS` | none | Extra host names the dashboard may be opened with, separated by commas. IP addresses, `localhost`, this machine's name and `*.ts.net` always work. |
| `REX_BIN` | `rex` | The Rex command to run. |
| `REX_SERVER` | local server | The Rex host label to query instead of the local server. |
| `REX_AGENTS_DATA` | see below | Where config and History are kept. |
| `REX_AGENTS_PUBLIC` | built-in copy | Serve the UI from this folder instead, handy while editing `public/`. |

Data is kept in `~/.local/state/rex-agent-monitor/` for the downloads and packages, and in `data/` when you build from source yourself.

## Development

```sh
cargo run --release                          # then open http://127.0.0.1:18742
cargo test && cargo clippy --all-targets     # what CI checks on main
node scripts/demo-server.mjs                 # the UI with made-up data, on port 18799
```

To release: update the version in `Cargo.toml` and `packaging/`, add notes to `CHANGELOG.md`, then push a matching tag such as `v0.0.1`. GitHub Actions builds the downloads into a draft release for you to publish.

## How it works

- **Processes**: `/proc` is scanned every 2s. An agent is the outermost process that matches a known agent signature. Its whole process tree is counted as part of it: MCP servers, headless browsers, language servers and running tool commands.
- **Memory** is **PSS** (proportional set size) from `smaps_rollup`, so pages shared between processes (Chrome especially) are counted only once. RSS is shown as well for comparison.
- **Rex**: `rex api call` maps each agent to its session, window and block, and reads the `program_status` that agents report to Rex: working, idle or done, the current task, and how long since the last update. Each call starts a `rex` process (about 30 ms of CPU), so blocks are polled in tiers: blocks with an agent or a reported status every 4 s, other blocks about every 30 s, and each block's shell process once a minute or when it exits.
- **Analysis** produces hints for each agent: which child processes dominate, headless browsers, a large agent heap (a long conversation), memory growth per minute, swap use, and agents that have been idle for a long time while holding memory. It also gives machine-wide insights, such as the same MCP server running once in every agent.
- **Tokens**: the Tokens tab shows each running agent's input, output, cache and total tokens, plus the plan limits those agents use. Claude Code limits come from the usage reading Claude Code already saved on this computer. Codex CLI token totals come from the session log held open by the process. The monitor shows the latest recorded Codex plan limits from open logs while their reset windows are current. The Grok plan limit comes from `grok usage --json`. OpenCode limits come from the signed-in Console workspace (`opencode api get /api/experimental/usage/limits`): Go allowances and Console budgets when those apply. The prepaid OpenCode credit balance and the free-model quota stay on the Console Billing page. opencode session totals and the last 7 days of local cost come from its session database. Antigravity remaining quota comes from `agy usage --json`, and Antigravity session tokens come from the saved conversation databases. GitHub Copilot remaining AI credits or premium requests come from the signed-in GitHub account, and Copilot CLI session tokens come from each session's event log. Kiro remaining credits come from the signed-in Kiro account, and Kiro session tokens come from the saved CLI session files when those files include token counts. The Agents tab shows one ring per plan with how much is left of the limit you'd hit first and when it refills. Hover for every limit on that plan, or click to open it in the Tokens tab.

## Actions

| Action | What it does |
|---|---|
| Stop agent | Saves the agent to **History**, then sends SIGTERM to the agent **and its whole subtree**, so MCP servers and browsers don't keep running as orphans |
| Force kill | Same, but with SIGKILL. Still saved to History first |
| Kill component | Stops one child subtree, such as a single MCP server and its browser, while the agent keeps running |
| Jump | Focuses the agent's block in Rex |
| Close Rex block | Closes the terminal block and everything running in it |
| Show terminal | Shows the last lines of the block's screen (`rex capture`) |

Safety measures:
- Every action asks for confirmation first.
- The server only signals PIDs that are currently inside a tracked agent tree, and it checks the process start time so a reused PID can't be hit.
- Any request that changes something needs an `x-rex-agents: 1` header, which stops other websites from triggering actions through your browser.
- Requests that use an unknown host name are refused. This stops a website from pointing its own domain at your computer to reach the dashboard (DNS rebinding).
- By default the server listens on localhost only. With `REX_LISTEN=tailscale` it also listens on this machine's Tailscale addresses, so any device on the same tailnet can open the dashboard and use its actions.

Deep link to an agent's analysis: `http://127.0.0.1:18742/#agent=<pid>:<starttime>`.

## Auto-close idle agents and History

Auto-close is **off** until you turn it on in the bar under the Agents list. Once it's on, agents that have been idle for longer than the threshold (default **4 h**) are closed automatically, and each one is saved to the **History** tab. A manual **Stop**, **Force kill**, or **Close Rex block** is saved the same way. If you cancel a run, press Ctrl-C, or the agent otherwise exits, the monitor records that too once the process is gone. History shows the chat title, which agent it was, the folder, where it ran in Rex, when it was closed, how long it had been idle, and how much memory closing it freed. Click **▶ Resume** to reopen the same conversation in a new window in the same Rex session (`claude --resume <id>` / `opencode -s <id>` / `kiro-cli --resume-id <id>`). Agents whose session can't be identified still appear in History, without Resume. Runs that T3 Code started and ended by itself are hidden unless you turn on **Show T3 Code runs**, and agents that exited on their own don't count towards the memory freed.

- **Idle** means the agent reports itself idle: Claude Code through `~/.claude/sessions/<pid>.json`, opencode through its `session_v2` table and Rex's program status. The threshold counts from its last state change.
- **Never closed:**
  - agents that are working;
  - agents with a running tool command, background shell or sub-agent;
  - agents using a lot of CPU;
  - agents pinned with **Keep alive**;
  - the agent this dashboard itself runs inside;
  - agents launched by T3 Code, which manages them itself (they're labelled **T3 Code**, and the T3 server has its own **service** row);
  - any agent whose session can't be identified for certain, since it couldn't be resumed.
- **Closing** saves the History entry first, then sends SIGTERM to the agent's whole process tree, then SIGKILL to anything still running after 5 s. If nothing else is left running in the agent's Rex block, the block is closed too.
- **Settings** are in the bar under the Agents list: on/off, hours, dry run, and whether to close the Rex block. They're stored in `data/config.json`. Every close, resume, and activity-log line is stored in SQLite at `data/monitor.db` (or `~/.local/state/rex-agent-monitor/monitor.db` for the Arch package), so the History tab still shows past closes after a restart.
- **Hibernate** in an agent's details does the same thing manually.
- **Stop** in the Agents list, **Stop agent** / **Force kill** in an agent's details, and cancelling or exiting the agent yourself all write a History entry as well. The conversation stays on disk; History is the list of closed runs.

The checks only run while the server is running. The downloads and packages come with a user service. If you build from source and want the service to run your checkout, with Tailscale access on, use:

```sh
./scripts/install-user-service.sh
```

That builds the release binary, checks that TCP port 18742 is free, enables `rex-agent-monitor`, and prints the local and Tailscale URLs. If lingering is off, run `loginctl enable-linger $USER` once so the user service starts at boot without a login.

Open `http://127.0.0.1:18742` on this computer, or `http://<tailscale-ip>:18742` / `http://<magicdns-name>:18742` from any other device on the tailnet. Port 18742 is reserved for this dashboard: it is unregistered with IANA, unused by common dev servers such as Vite, Next.js, and webpack, and outside the ephemeral port range. The install script stops if another application already has it.

## In the Rex app

`rex/agent-monitor.lua` adds the monitor to the Rex command palette (search **Agents**):

| Action | Key (with the `Ctrl-s` prefix) | What it does |
|---|---|---|
| Agents: Running Agents… | `m` | Lists every agent by memory, with idle time and where it runs. ⚠ marks agents idle for 30+ min that use 500+ MB. Pick one to jump to its pane, open it in the dashboard, or close it and save it to History. |
| Agents: Analyze This Pane's Agent | `M` | Opens the dashboard on the agent in the focused pane (`#block=<id>`). |
| Agents: Open Dashboard | — | Opens the dashboard. |

Install:

```sh
# Arch package; otherwise use the agent-monitor.lua from the download, or rex/agent-monitor.lua in this repo
ln -s /usr/share/rex-agent-monitor/agent-monitor.lua ~/.config/rex/agent-monitor.lua
```

```lua
-- in ~/.config/rex/init.lua
require("agent-monitor").setup({ open_url = "http://127.0.0.1:18742" })
rex.bind("ctrl+s>m", "agents_list")
rex.bind("ctrl+s>shift+m", "agents_this")
```

The list reads `GET /api/brief` from the server's machine, so the monitor has to be running there, and it's shown inside Rex.

Opening the dashboard with a localhost `open_url` runs `rex open`, which forwards the port over the Rex connection, so it also works when the Rex app is on another device. For this, turn on **Remote Control** in the app (Settings > General > Client Info). It lets programs on the Rex server perform actions in the app. Any other `open_url` is opened as is, so that device must be able to reach it.

## License

[MIT](LICENSE). Agent logos are trademarks of their owners, and most come from [LobeHub Icons](https://github.com/lobehub/lobe-icons) (MIT). This project isn't affiliated with any of the companies whose tools it shows.
