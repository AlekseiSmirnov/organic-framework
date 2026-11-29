-- Pure-Lua external alert normalizers, deterministic fingerprinting, and prompt-injection hygiene.
local M = {}

M.DEFAULT_MAX_TEXT_BYTES = 2048

local function trim(s)
  if type(s) ~= "string" then return "" end
  return (s:gsub("^%s+", ""):gsub("%s+$", ""))
end

local function is_nonempty(s)
  return type(s) == "string" and s:match("%S") ~= nil
end

local function sorted_keys(tbl)
  local keys = {}
  if type(tbl) ~= "table" then return keys end
  for k in pairs(tbl) do
    keys[#keys + 1] = tostring(k)
  end
  table.sort(keys)
  return keys
end

-- UTF-8 safe truncation to <= max_bytes.
local function utf8_truncate(s, max_bytes)
  if #s <= max_bytes then return s, false end
  local cut = max_bytes
  -- Back off past UTF-8 continuation bytes (10xxxxxx = 0x80..0xBF)
  while cut > 0 do
    local b = string.byte(s, cut)
    if b and b >= 0x80 and b <= 0xBF then
      cut = cut - 1
    else
      break
    end
  end
  -- If the last byte is a leading multi-byte byte whose sequence was cut off, drop it too.
  if cut > 0 then
    local b = string.byte(s, cut)
    if b and b >= 0xC0 then
      cut = cut - 1
    end
  end
  return s:sub(1, cut) .. "... [truncated]", true
end

-- Prompt-injection hygiene:
--   1. Strips ANSI escape sequences and non-printable control chars (preserving \n and \t).
--   2. Neutralizes @path / @file mentions so agent harnesses never auto-load referenced files.
--   3. Truncates oversize payloads safely.
function M.sanitize_text(text, max_bytes)
  if text == nil then return "" end
  local s
  if type(text) == "string" then
    s = text
  elseif type(text) == "number" or type(text) == "boolean" then
    s = tostring(text)
  else
    return ""
  end

  local limit = tonumber(max_bytes) or M.DEFAULT_MAX_TEXT_BYTES
  if limit < 32 then limit = 32 end

  -- Normalize CRLF/CR to LF
  s = s:gsub("\r\n", "\n"):gsub("\r", "\n")

  -- Strip ANSI OSC and CSI escape sequences, plus stray ESC
  s = s:gsub("\27%][^\7\27]*[\7\27]", "")
  s = s:gsub("\27%[[0-9;?]*[ -/]*[@-~]", "")
  s = s:gsub("\27", "")

  -- Strip control chars except \t (0x09) and \n (0x0A)
  s = s:gsub("[%z\1-\8\11\12\14-\31\127]", "")

  -- Neutralize @path and @file mentions preceded by start-of-string or non-word delimiter.
  -- Preserves email addresses like ops@acme.example because a word char precedes '@'.
  local padded = " " .. s
  -- Absolute, home, or relative path mentions: @/..., @~/..., @./..., @../..., @.env
  padded = padded:gsub("([^%w_])@([/~\\])", "%1[at]%2")
  padded = padded:gsub("([^%w_])@(%.+[/\\])", "%1[at]%2")
  padded = padded:gsub("([^%w_])@(%.+[%w_%-])", "%1[at]%2")
  -- Word/path mentions: @dir/file, @a/b/c
  padded = padded:gsub("([^%w_])@([%w_%-%.]+[/\\][%S]*)", "%1[at]%2")
  -- Bare filename mentions with extension: @config.yaml, @secrets.json
  padded = padded:gsub("([^%w_])@([%w_%-]+%.[a-zA-Z0-9_%-]+)", "%1[at]%2")
  s = padded:sub(2)

  s = trim(s)
  local truncated
  s, truncated = utf8_truncate(s, limit)
  return s, truncated
end

local function sanitize_labels(tbl, max_bytes)
  local out = {}
  if type(tbl) ~= "table" then return out end
  local limit = tonumber(max_bytes) or 256
  for k, v in pairs(tbl) do
    local sk = M.sanitize_text(tostring(k), 128)
    if sk ~= "" and v ~= nil and type(v) ~= "table" then
      local sv = M.sanitize_text(tostring(v), limit)
      out[sk] = sv
    end
  end
  return out
end

local function has_digit(s)
  return s:find("%d") ~= nil
end

local function has_alpha(s)
  return s:find("[a-z]") ~= nil
end

-- Strips volatile pod/ReplicaSet/Job suffixes, ISO timestamps, unix epochs, UUIDs, and hex IDs.
function M.strip_volatile(str)
  if type(str) ~= "string" then return "" end
  local s = string.lower(trim(str))
  if s == "" then return "" end

  -- Strip ISO-8601 timestamps (2026-11-29T12:34:56.789Z or +00:00)
  s = s:gsub("%d%d%d%d%-%d%d%-%d%d[t ]%d%d:%d%d:%d%d[%.%d]*[z%+%-:%d]*", "")
  -- Strip YYYY-MM-DD dates
  s = s:gsub("%d%d%d%d%-%d%d%-%d%d", "")
  -- Strip UUIDs (8-4-4-4-12)
  s = s:gsub("[0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f]%-[0-9a-f][0-9a-f][0-9a-f][0-9a-f]%-[0-9a-f][0-9a-f][0-9a-f][0-9a-f]%-[0-9a-f][0-9a-f][0-9a-f][0-9a-f]%-[0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f]", "")
  -- Strip 0x-prefixed hex literals
  s = s:gsub("0x[0-9a-f]+", "")

  -- Strip Kubernetes Deployment / CronJob pod suffixes:
  --   <workload>-<7..10 char rs/epoch hash>-<4..6 char pod suffix>
  --   e.g. app-59684f744d-dvgv6 -> app
  s = s:gsub("%-([0-9a-z]+)%-([0-9a-z]+)$", function(rs, pod)
    if #rs >= 6 and #rs <= 12 and has_digit(rs) and #pod >= 4 and #pod <= 6 then
      return ""
    end
    return "-" .. rs .. "-" .. pod
  end)

  -- Strip single trailing ReplicaSet / DaemonSet / Job hash suffix:
  --   e.g. worker-59684f744d -> worker, node-agent-x7k9p (5 chars with digit) -> node-agent
  s = s:gsub("%-([0-9a-f]+)$", function(h)
    if #h >= 8 then return "" end
    return "-" .. h
  end)
  s = s:gsub("%-([0-9a-z]+)$", function(h)
    if #h == 5 and has_digit(h) and has_alpha(h) then return "" end
    return "-" .. h
  end)

  -- Strip standalone unix epoch timestamps (10-13 digits)
  s = s:gsub("%f[%w]%d%d%d%d%d%d%d%d%d%d+%f[%W]", "")

  -- Strip embedded hex IDs (>= 8 hex chars containing both digit and alpha, or >= 12 hex chars)
  s = s:gsub("[0-9a-f]+", function(tok)
    if #tok >= 12 then return "" end
    if #tok >= 8 and has_digit(tok) and has_alpha(tok) then return "" end
    return tok
  end)

  -- Collapse punctuation/whitespace runs
  s = s:gsub("[%s_:/]+", "-")
  s = s:gsub("%-+", "-")
  s = s:gsub("^%-+", ""):gsub("%-+$", "")
  return s
end

-- Portable pure-Lua 64-bit digest (dual 32-bit rolling hash, exact in both 64-bit int and IEEE-754 double).
local function hash64_hex(input)
  local h1 = 5381
  local h2 = 2166136261
  local mod = 4294967296
  for i = 1, #input do
    local b = string.byte(input, i)
    h1 = (h1 * 33 + b) % mod
    h2 = (h2 * 65599 + b) % mod
  end
  return string.format("%08x%08x", h1, h2)
end

-- Deterministic deduplication fingerprint for any normalized signal.
function M.fingerprint(signal)
  local sig = type(signal) == "table" and signal or {}
  local source = string.lower(trim(tostring(sig.source or "generic")))
  local scope  = M.strip_volatile(tostring(sig.scope or sig.channel or ""))
  local entity = M.strip_volatile(tostring(sig.canonical_entity or sig.entity or ""))
  local key    = M.strip_volatile(tostring(sig.alert_key or sig.title or ""))

  local canonical = table.concat({ source, scope, entity, key }, "|")
  return hash64_hex(canonical)
end

local function normalize_severity(raw_sev, default_sev)
  local s = string.lower(trim(tostring(raw_sev or "")))
  if s == "critical" or s == "crit" or s == "fatal" or s == "page" or s == "p0" or s == "sev1" or s == "emergency" then
    return "critical"
  elseif s == "high" or s == "error" or s == "err" or s == "p1" or s == "sev2" or s == "major" then
    return "high"
  elseif s == "warning" or s == "warn" or s == "medium" or s == "p2" or s == "sev3" then
    return "warning"
  elseif s == "info" or s == "informational" or s == "low" or s == "p3" or s == "sev4" or s == "debug" then
    return "info"
  end
  return default_sev or "warning"
end

local function infer_custody_or_money(raw, labels)
  if type(raw) == "table" and raw.custody_or_money == true then
    return true
  end
  if type(labels) == "table" then
    local c = string.lower(tostring(labels.custody or ""))
    local m = string.lower(tostring(labels.money or ""))
    local d = string.lower(tostring(labels.domain or labels.tier_boundary or ""))
    if c == "true" or c == "1" or c == "yes" then return true end
    if m == "true" or m == "1" or m == "yes" then return true end
    if d == "custody" or d == "treasury" or d == "money" or d == "signing" or d == "withdrawals" then
      return true
    end
  end
  return false
end

local function detect_mention_neutralized(orig_parts)
  for _, p in ipairs(orig_parts) do
    if type(p) == "string" then
      local padded = " " .. p
      if padded:find("[^%w_]@[/~\\]")
         or padded:find("[^%w_]@%.+[/\\]")
         or padded:find("[^%w_]@%.+[%w_%-]")
         or padded:find("[^%w_]@[%w_%-%.]+[/\\]")
         or padded:find("[^%w_]@[%w_%-]+%.[a-zA-Z0-9_%-]+") then
        return true
      end
    end
  end
  return false
end

local function normalize_alertmanager(raw, max_bytes)
  local labels = sanitize_labels(raw.labels)
  local ann = type(raw.annotations) == "table" and raw.annotations or {}

  local raw_status = string.lower(trim(tostring(raw.status or "firing")))
  local status = (raw_status == "resolved") and "resolved" or "firing"
  local severity = normalize_severity(labels.severity or raw.severity, "warning")

  local alertname = labels.alertname or ann.summary or raw.title or "AlertmanagerAlert"
  local summary = ann.summary or ""
  local desc = ann.description or ann.message or ""
  local raw_body = summary
  if is_nonempty(desc) and desc ~= summary then
    raw_body = is_nonempty(raw_body) and (raw_body .. "\n" .. desc) or desc
  end

  local scope = labels.namespace or labels.cluster or labels.job or ""
  local entity = labels.pod or labels.deployment or labels.statefulset or labels.daemonset
                 or labels.service or labels.job or labels.instance or ""

  return {
    source      = "alertmanager",
    status      = status,
    severity    = severity,
    alert_key   = alertname,
    title       = M.sanitize_text(alertname, 256),
    body        = M.sanitize_text(raw_body, max_bytes),
    scope       = M.sanitize_text(scope, 128),
    entity      = M.sanitize_text(entity, 128),
    labels      = labels,
    external_id = M.sanitize_text(tostring(raw.fingerprint or ""), 128),
    raw_texts   = { alertname, summary, desc },
  }
end

local function normalize_grafana(raw, max_bytes)
  local labels = sanitize_labels(raw.labels or raw.commonLabels)
  local ann = type(raw.annotations) == "table" and raw.annotations or {}

  local raw_state = string.lower(trim(tostring(raw.state or raw.status or "alerting")))
  local status = (raw_state == "ok" or raw_state == "normal" or raw_state == "resolved") and "resolved" or "firing"
  local severity = normalize_severity(labels.severity or raw.severity, status == "resolved" and "info" or "warning")

  local rule_name = raw.ruleName or raw.title or labels.alertname or "GrafanaAlert"
  local body_parts = {}
  if is_nonempty(raw.message) then body_parts[#body_parts + 1] = raw.message end
  if is_nonempty(ann.summary) and ann.summary ~= raw.message then body_parts[#body_parts + 1] = ann.summary end
  if is_nonempty(ann.description) then body_parts[#body_parts + 1] = ann.description end

  if type(raw.values) == "table" then
    local kv = {}
    for _, k in ipairs(sorted_keys(raw.values)) do
      kv[#kv + 1] = k .. "=" .. tostring(raw.values[k])
    end
    if #kv > 0 then
      body_parts[#body_parts + 1] = "values: " .. table.concat(kv, ", ")
    end
  end

  local raw_body = table.concat(body_parts, "\n")
  local scope = labels.namespace or labels.folder or raw.folderTitle or ""
  local entity = labels.pod or labels.service or labels.instance or raw.ruleUid or ""

  return {
    source      = "grafana",
    status      = status,
    severity    = severity,
    alert_key   = rule_name,
    title       = M.sanitize_text(rule_name, 256),
    body        = M.sanitize_text(raw_body, max_bytes),
    scope       = M.sanitize_text(scope, 128),
    entity      = M.sanitize_text(entity, 128),
    labels      = labels,
    external_id = M.sanitize_text(tostring(raw.ruleUid or raw.fingerprint or ""), 128),
    raw_texts   = { rule_name, raw.message, ann.summary, ann.description },
  }
end

local function normalize_airflow(raw, max_bytes)
  local labels = sanitize_labels(raw.labels)
  local dag_id = tostring(raw.dag_id or "unknown_dag")
  local task_id = tostring(raw.task_id or "")
  local dag_run_id = tostring(raw.dag_run_id or "")
  local state = string.lower(trim(tostring(raw.state or "failed")))

  local status = (state == "success" or state == "resolved") and "resolved" or "firing"
  local severity = normalize_severity(raw.severity or labels.severity, state == "failed" and "high" or "warning")

  local target = is_nonempty(task_id) and (dag_id .. "." .. task_id) or dag_id
  local title = string.format("Airflow DAG %s %s", target, state)
  local body_parts = {
    "dag_id=" .. dag_id,
    is_nonempty(task_id) and ("task_id=" .. task_id) or nil,
    is_nonempty(dag_run_id) and ("dag_run_id=" .. dag_run_id) or nil,
    "state=" .. state,
    is_nonempty(raw.error or raw.message) and tostring(raw.error or raw.message) or nil,
  }
  local compact = {}
  for _, p in ipairs(body_parts) do
    if p then compact[#compact + 1] = p end
  end
  local raw_body = table.concat(compact, "\n")

  labels.dag_id = M.sanitize_text(dag_id, 128)
  if is_nonempty(task_id) then labels.task_id = M.sanitize_text(task_id, 128) end
  labels.state = M.sanitize_text(state, 64)

  return {
    source      = "airflow",
    status      = status,
    severity    = severity,
    alert_key   = "airflow:" .. target,
    title       = M.sanitize_text(title, 256),
    body        = M.sanitize_text(raw_body, max_bytes),
    scope       = M.sanitize_text(dag_id, 128),
    entity      = M.sanitize_text(is_nonempty(task_id) and task_id or dag_id, 128),
    labels      = labels,
    external_id = M.sanitize_text(dag_run_id, 128),
    raw_texts   = { title, raw.error, raw.message },
  }
end

local function normalize_wazuh(raw, max_bytes)
  local labels = sanitize_labels(raw.labels)
  local rule = type(raw.rule) == "table" and raw.rule or {}
  local agent = type(raw.agent) == "table" and raw.agent or {}

  local rule_id = tostring(rule.id or raw.rule_id or "unknown")
  local rule_level = tonumber(rule.level or raw.rule_level) or 5
  local rule_desc = tostring(rule.description or raw.description or "Wazuh security alert")
  local agent_name = tostring(agent.name or raw.agent_name or agent.id or "unknown_agent")

  local status = (string.lower(trim(tostring(raw.status or "firing"))) == "resolved") and "resolved" or "firing"
  local sev_default = "info"
  if rule_level >= 12 then
    sev_default = "critical"
  elseif rule_level >= 8 then
    sev_default = "high"
  elseif rule_level >= 4 then
    sev_default = "warning"
  end
  local severity = normalize_severity(raw.severity or labels.severity, sev_default)

  local title = string.format("Wazuh rule %s (level %d): %s", rule_id, rule_level, rule_desc)
  local raw_body = is_nonempty(raw.full_log) and tostring(raw.full_log) or rule_desc

  labels.rule_id = M.sanitize_text(rule_id, 64)
  labels.rule_level = tostring(rule_level)
  labels.agent = M.sanitize_text(agent_name, 128)

  return {
    source      = "wazuh",
    status      = status,
    severity    = severity,
    alert_key   = "wazuh:rule:" .. rule_id,
    title       = M.sanitize_text(title, 256),
    body        = M.sanitize_text(raw_body, max_bytes),
    scope       = M.sanitize_text(agent_name, 128),
    entity      = M.sanitize_text("rule-" .. rule_id, 128),
    labels      = labels,
    external_id = M.sanitize_text(tostring(raw.id or rule_id), 128),
    raw_texts   = { rule_desc, raw.full_log },
  }
end

local function normalize_ci(raw, max_bytes)
  local labels = sanitize_labels(raw.labels)
  local repo = tostring(raw.repo or "unknown/repo")
  local workflow = tostring(raw.workflow or "ci")
  local job = tostring(raw.job or "default")
  local conclusion = string.lower(trim(tostring(raw.conclusion or raw.status or "failure")))

  local status = (conclusion == "success" or conclusion == "resolved") and "resolved" or "firing"
  local sev_default = (conclusion == "failure" or conclusion == "timed_out") and "high" or "warning"
  local severity = normalize_severity(raw.severity or labels.severity, sev_default)

  local title = string.format("CI %s / %s (%s): %s", repo, workflow, job, conclusion)
  local raw_body = is_nonempty(raw.summary or raw.message) and tostring(raw.summary or raw.message) or title

  labels.repo = M.sanitize_text(repo, 128)
  labels.workflow = M.sanitize_text(workflow, 128)
  labels.job = M.sanitize_text(job, 128)
  labels.conclusion = M.sanitize_text(conclusion, 64)
  if is_nonempty(raw.branch) then labels.branch = M.sanitize_text(raw.branch, 128) end

  return {
    source      = "ci",
    status      = status,
    severity    = severity,
    alert_key   = workflow .. ":" .. job,
    title       = M.sanitize_text(title, 256),
    body        = M.sanitize_text(raw_body, max_bytes),
    scope       = M.sanitize_text(repo, 128),
    entity      = M.sanitize_text(workflow .. ":" .. job, 128),
    labels      = labels,
    external_id = M.sanitize_text(tostring(raw.run_id or ""), 128),
    raw_texts   = { title, raw.summary, raw.message },
  }
end

local function normalize_slack(raw, max_bytes)
  local labels = sanitize_labels(raw.labels)
  local channel_id = tostring(raw.channel_id or "")
  local channel_name = tostring(raw.channel_name or channel_id or "unknown-channel")
  local bot_name = tostring(raw.bot_name or raw.username or "")
  local raw_text = tostring(raw.text or "")

  local upper = string.upper(raw_text)
  local status = "firing"
  if string.lower(trim(tostring(raw.status or ""))) == "resolved"
     or upper:match("^%[?RESOLVED%]?[:%s]") then
    status = "resolved"
  end

  local sev_default = "info"
  if upper:find("CRITICAL") or upper:find("SEV1") or upper:find("P0") then
    sev_default = "critical"
  elseif upper:find("ERROR") or upper:find("HIGH") or upper:find("FAILED") or upper:find("P1") then
    sev_default = "high"
  elseif upper:find("WARN") or upper:find("P2") then
    sev_default = "warning"
  end
  local severity = normalize_severity(raw.severity or labels.severity, sev_default)

  local first_line = raw_text:match("([^\r\n]+)") or "Slack alert"
  local title = M.sanitize_text(first_line, 160)
  local body = M.sanitize_text(raw_text, max_bytes)

  if is_nonempty(channel_id) then labels.channel_id = M.sanitize_text(channel_id, 64) end
  labels.channel_name = M.sanitize_text(channel_name, 128)
  if is_nonempty(bot_name) then labels.bot_name = M.sanitize_text(bot_name, 128) end

  return {
    source      = "slack",
    status      = status,
    severity    = severity,
    alert_key   = title,
    title       = title,
    body        = body,
    scope       = M.sanitize_text(channel_name, 128),
    entity      = M.sanitize_text(bot_name, 128),
    channel     = M.sanitize_text(channel_name, 128),
    labels      = labels,
    external_id = M.sanitize_text(tostring(raw.thread_ts or raw.ts or ""), 128),
    raw_texts   = { raw_text },
  }
end

local function normalize_generic(raw, max_bytes)
  local labels = sanitize_labels(raw.labels)
  local raw_status = string.lower(trim(tostring(raw.status or "firing")))
  local status = (raw_status == "resolved" or raw_status == "ok") and "resolved" or "firing"
  local severity = normalize_severity(raw.severity or labels.severity, "warning")
  local raw_title = tostring(raw.title or raw.alertname or raw.name or "GenericAlert")
  local raw_body = tostring(raw.body or raw.description or raw.message or "")
  local scope = tostring(raw.scope or raw.service or raw.namespace or "")
  local entity = tostring(raw.entity or raw.resource or raw.pod or "")

  return {
    source      = "generic",
    status      = status,
    severity    = severity,
    alert_key   = raw_title,
    title       = M.sanitize_text(raw_title, 256),
    body        = M.sanitize_text(raw_body, max_bytes),
    scope       = M.sanitize_text(scope, 128),
    entity      = M.sanitize_text(entity, 128),
    channel     = is_nonempty(raw.channel) and M.sanitize_text(raw.channel, 128) or nil,
    labels      = labels,
    external_id = M.sanitize_text(tostring(raw.external_id or raw.id or ""), 128),
    raw_texts   = { raw_title, raw_body },
  }
end

local NORMALIZERS = {
  alertmanager = normalize_alertmanager,
  grafana      = normalize_grafana,
  airflow      = normalize_airflow,
  wazuh        = normalize_wazuh,
  ci           = normalize_ci,
  slack        = normalize_slack,
  generic      = normalize_generic,
}

-- Normalize an external signal from any supported source.
-- Supports both:
--   normalize(source_string, raw_table, opts)
--   normalize(raw_table_with_source, opts)
function M.normalize(arg1, arg2, arg3)
  local source, raw, opts
  if type(arg1) == "string" then
    source = string.lower(trim(arg1))
    raw    = type(arg2) == "table" and arg2 or {}
    opts   = type(arg3) == "table" and arg3 or {}
  elseif type(arg1) == "table" then
    raw    = arg1
    source = string.lower(trim(tostring(raw.source or "generic")))
    opts   = type(arg2) == "table" and arg2 or {}
  else
    source = "generic"
    raw    = {}
    opts   = {}
  end

  local max_bytes = tonumber(opts.max_text_bytes) or M.DEFAULT_MAX_TEXT_BYTES
  local fn = NORMALIZERS[source] or normalize_generic
  local norm = fn(raw, max_bytes)

  local sanitized_mentions = detect_mention_neutralized(norm.raw_texts or {})
  local canonical_entity = M.strip_volatile(norm.entity)
  local ts = tonumber(opts.timestamp or raw.timestamp or raw.ts_epoch or 0) or 0

  local signal = {
    authority          = "untrusted_signal",
    source             = norm.source,
    status             = norm.status,
    severity           = norm.severity,
    title              = norm.title,
    body               = norm.body,
    scope              = norm.scope,
    entity             = norm.entity,
    canonical_entity   = canonical_entity,
    channel            = norm.channel,
    labels             = norm.labels,
    external_id        = norm.external_id,
    timestamp          = ts,
    custody_or_money   = infer_custody_or_money(raw, norm.labels),
    sanitized_mentions = sanitized_mentions,
    alert_key          = norm.alert_key,
  }
  signal.fingerprint = M.fingerprint(signal)
  signal.alert_key = nil

  return signal
end

return M
