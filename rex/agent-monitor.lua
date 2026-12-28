-- Rex Agent Monitor in the Rex command palette.
--
-- Install: link this file next to init.lua and load it there:
--   ln -s /path/to/rex-agent-monitor/rex/agent-monitor.lua ~/.config/rex/agent-monitor.lua
--   require("agent-monitor").setup({ open_url = "http://127.0.0.1:18742" })
--
-- Actions (search "Agents" in the palette, or `rex do <name>`):
--   agents_list       list every agent, worst memory first; pick one to jump / open / close it
--   agents_this       open the dashboard on the agent in the focused pane
--   agents_dashboard  open the dashboard
--
-- `api_url` is where this Lua reaches the monitor (Lua runs on the Rex server's machine).
-- `open_url` is what the Rex *app* opens. A localhost address works from any device: `rex open`
-- forwards the port over the Rex connection first. Any other address must be reachable from there.

local M = {}

local cfg = {
  api_url = "http://127.0.0.1:18742",
  open_url = "http://127.0.0.1:18742",
  idle_warn_min = 30, -- mark agents idle longer than this
  mem_warn_mb = 500,  -- and using more memory than this
}

local NOT_RUNNING = "Agent Monitor isn't running. Start it with: systemctl --user start rex-agent-monitor"

local function get(path)
  local r, err = rex.exec({ "curl", "-sS", "-m", "4", "--fail-with-body", cfg.api_url .. path }, { timeout = 6 })
  if r == nil then error(err, 0) end
  if not r.ok then error(NOT_RUNNING, 0) end
  return rex.json.decode(r.stdout)
end

local function post(path, body)
  local r, err = rex.exec({
    "curl", "-sS", "-m", "15", "--fail-with-body", "-X", "POST",
    "-H", "content-type: application/json", "-H", "x-rex-agents: 1",
    "--data-binary", rex.json.encode(body), cfg.api_url .. path,
  }, { timeout = 20 })
  if r == nil then error(err, 0) end
  local ok, res = pcall(rex.json.decode, r.stdout)
  if not r.ok then error((ok and type(res) == "table" and res.error) or NOT_RUNNING, 0) end
  return res
end

local function open(ctx, hash)
  local url = cfg.open_url .. "/" .. (hash or "")
  local host = url:match("^https?://([^/:]+)")
  if host ~= "localhost" and host ~= "127.0.0.1" then
    rex.client.queue("client.url.open", { url = url })
    return
  end
  local argv = { "rex", "open" }
  if ctx.client_id then
    argv[#argv + 1] = "--client"
    argv[#argv + 1] = ctx.client_id
  end
  argv[#argv + 1] = url
  local r, err = rex.exec(argv, { timeout = 15 })
  if r == nil then error(err, 0) end
  if not r.ok then
    if r.stderr:find("not accepting actions", 1, true) then
      error("Turn on Remote Control in the Rex app (Settings > General > Client Info) to open the dashboard from here.", 0)
    end
    error("Couldn't open the dashboard: " .. (r.stderr ~= "" and r.stderr:gsub("^Error: ", "") or "rex open failed"), 0)
  end
end

local function idle_text(a)
  if a.state == "working" then return "working" end
  if a.idleMin == nil then return a.state end
  if a.idleMin < 60 then return ("idle %dm"):format(a.idleMin) end
  return ("idle %dh%02dm"):format(math.floor(a.idleMin / 60), a.idleMin % 60)
end

local function is_waste(a)
  return a.idleMin ~= nil and a.idleMin >= cfg.idle_warn_min and a.memMb >= cfg.mem_warn_mb
end

local function label(a)
  local name = a.cwd:match("([^/]+)$") or a.cwd
  return a.app .. " · " .. name
end

local function pick_action(ctx, a)
  local items = {}
  if a.blockId then
    items[#items + 1] = { id = "jump", title = "Jump to it", subtitle = a.where, icon = "terminal" }
  end
  items[#items + 1] = { id = "open", title = "Open in dashboard", subtitle = "Memory breakdown, processes, hints", icon = "globe" }
  if a.resumable and a.plan.state ~= "blocked" then
    items[#items + 1] = { id = "hibernate", title = "Close and save to History",
      subtitle = ("Frees about %d MB; resume it later from History"):format(a.memMb), icon = "clock" }
  elseif a.resumable then
    items[#items + 1] = { id = "hibernate", title = "Close and save to History",
      subtitle = "Not recommended: " .. a.plan.reason, icon = "clock" }
  end

  local choice = rex.ui.pick{ title = label(a), items = items }
  if choice == nil then return end

  if choice == "jump" then
    local _, err = rex.call("session.focus_block", { session_id = a.sessionId, block_id = a.blockId })
    if err ~= nil then error(err, 0) end
    rex.client.queue("session.select", { session_id = a.sessionId })
  elseif choice == "open" then
    open(ctx, "#agent=" .. a.key)
  elseif choice == "hibernate" then
    local sure = rex.ui.pick{
      title = ("Close %s (pid %d)?"):format(label(a), a.pid),
      items = {
        { id = "yes", title = "Yes, close it", subtitle = "Saved to History first, then stopped with its whole process tree", icon = "clock" },
        { id = "no", title = "Cancel" },
      },
    }
    if sure ~= "yes" then return end
    local res = post("/api/hibernate/now", { key = a.key })
    rex.log("info", ("agent-monitor: closed %s, freed about %d MB"):format(label(a), a.memMb))
    return res
  end
end

function M.setup(opts)
  for k, v in pairs(opts or {}) do cfg[k] = v end

  rex.action{
    name = "agents_list",
    title = "Agents: Running Agents…",
    description = "Every AI agent on this machine with its memory and idle time",
    category = "Agents",
    keywords = "agent monitor claude opencode memory idle kill hibernate",
    run = function(ctx, args)
      local agents = get("/api/brief")
      if #agents == 0 then
        rex.ui.pick{ title = "No agents are running", items = { { id = "ok", title = "OK" } } }
        return
      end
      local items, total = {}, 0
      for _, a in ipairs(agents) do
        total = total + a.memMb
        local sub = idle_text(a) .. " · " .. (a.where or "outside Rex")
        if a.title ~= "" then sub = sub .. " · " .. a.title end
        items[#items + 1] = {
          id = a.key,
          title = (is_waste(a) and "⚠ " or "") .. label(a),
          subtitle = sub,
          detail = a.memMb .. " MB",
          icon = a.blockId == ctx.block_id and "star" or "terminal",
        }
      end
      local key = rex.ui.pick{
        title = ("Agents: %d running, %d MB"):format(#agents, total),
        placeholder = "Filter agents",
        items = items,
      }
      if key == nil then return end
      for _, a in ipairs(agents) do
        if a.key == key then return pick_action(ctx, a) end
      end
      error("That agent has exited.", 0)
    end,
  }

  rex.action{
    name = "agents_this",
    title = "Agents: Analyze This Pane's Agent",
    description = "Open the Agent Monitor dashboard on the agent in the focused pane",
    category = "Agents",
    keywords = "agent monitor dashboard memory",
    run = function(ctx, args)
      if ctx.block_id == nil then error("No focused pane.", 0) end
      open(ctx, "#block=" .. ctx.block_id)
    end,
  }

  rex.action{
    name = "agents_dashboard",
    title = "Agents: Open Dashboard",
    category = "Agents",
    keywords = "agent monitor dashboard memory history",
    run = function(ctx) open(ctx, "") end,
  }
end

return M
