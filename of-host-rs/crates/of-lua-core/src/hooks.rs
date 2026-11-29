//! Single shared hook & declared-command runner used by both `of-hook` and `of-server/supervisor`.
//!
//! 100% package-agnostic:
//! - Loads active signed grants directly from `<project>/registry/grants.yaml` (never from untrusted clients!).
//! - Freezes `require = nil` after loading subscribed modules so handlers cannot cross-require at runtime.
//! - Runs matching org `extensions/<pkg>/*.lua` `before` hooks BEFORE dispatch (event-filtered, deduplicated, fail-closed).
//! - Verifies SHA-256 digests of active package `.lua` files, `settings`, `configs`, and `extensions`.

use crate::{
    collect_verified_lib_sources, eval_call, file_digest, find_command, grants::load_active_grants,
    read_lock, read_regular_string, safe_join_rel, verify_entry_settings_and_configs, FILE_MAX,
};
use anyhow::{bail, Result};
use chrono::Utc;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashSet};
use std::path::Path;

const NORMALIZE_ONLY_LUA: &str = r#"
local normalize = require "hooks.normalize"
return {
  normalize = function(raw_event, payload, harness)
    return normalize.normalize(raw_event, payload, harness)
  end,
}
"#;

const DISPATCH_ENTRY_LUA: &str = r#"
local normalize = require "hooks.normalize"
local dispatch  = require "hooks.dispatch"

return {
  run = function(raw_event, payload, harness, subs, pkg_configs, grants, ctx)
    local event = normalize.normalize(raw_event, payload, harness)
    local handlers = {}
    for _, sub in ipairs(subs or {}) do
      if sub.event == event.event then
        local mod_path, fn_name = sub.target:match("^([^:]+):(.+)$")
        if not (mod_path and fn_name) then
          error("invalid subscription target for " .. tostring(sub.package) .. ": " .. tostring(sub.target))
        end
        local mod = require("pkgs." .. sub.package .. "." .. mod_path)
        local fn = type(mod) == "table" and mod[fn_name] or nil
        if type(fn) ~= "function" then
          error("missing hook handler " .. tostring(sub.package) .. "." .. tostring(sub.target))
        end
        local pcfg = (pkg_configs or {})[sub.package] or {}
        local cfg = pcfg.primary_config or pcfg.settings or {}
        local pkg_cfgs = pcfg.configs or {}
        local pkg_settings = pcfg.settings or {}
        handlers[#handlers + 1] = {
          name = sub.package,
          fn = function(ev, c)
            local hc = {}
            for k, v in pairs(c or {}) do hc[k] = v end
            hc.configs = pkg_cfgs
            hc.settings = pkg_settings
            return fn(ev, cfg, grants, hc)
          end,
        }
      end
    end
    -- Freeze `require` (both global AND any upvalue-captured reference!) before executing any handler
    if __freeze_require then __freeze_require() else require = nil end
    local res = dispatch.run(event, handlers, ctx)
    res.event = event
    return res
  end,
}
"#;

const CMD_ENTRY_LUA: &str = r#"
return {
  run_command = function(pkg, target, args)
    local mod_path, fn_name = target:match("^([^:]+):(.+)$")
    if not (mod_path and fn_name) then
      error("invalid command target: " .. tostring(target))
    end
    local mod = require("pkgs." .. pkg .. "." .. mod_path)
    local fn = type(mod) == "table" and mod[fn_name] or nil
    if type(fn) ~= "function" then
      error("missing command function " .. tostring(target))
    end
    if __freeze_require then __freeze_require() else require = nil end
    return fn(table.unpack(args or {}))
  end,
}
"#;

const EXT_ENTRY_LUA: &str = r#"
local HOOKS = {}
local function decl(when)
  return function(mod_name)
    return function(body)
      HOOKS[#HOOKS + 1] = { when = when, module = mod_name, run = body and body.run }
    end
  end
end
before  = decl("before")
after   = decl("after")
around  = decl("around")
instead = decl("instead")

return {
  run_before = function(target_module, event, ctx)
    require "ext"
    if type(__freeze_require) == "function" then __freeze_require() end
    require = nil
    for _, h in ipairs(HOOKS) do
      if h.when == "before" and h.module == target_module then
        if type(h.run) ~= "function" then
          return { decision = "stop", reason = "extension hook missing run function" }
        end
        local out = h.run(event, ctx)
        if out == nil or out == "pass" then
          -- continue
        elseif out == "stop" or out == "deny" then
          return { decision = "stop", reason = "stopped by organization extension" }
        elseif type(out) == "table" then
          local dec = out.decision
          if out.ok == false or out.allow == false or dec == "stop" or dec == "deny" then
            return { decision = "stop", reason = out.reason or out.error or "stopped by organization extension" }
          elseif dec == "pass" or (dec == nil and (out.ok == true or out.allow == true)) then
            -- continue
          elseif dec == "hand" or dec == "hold" then
            return { decision = "stop", reason = "unsupported extension decision " .. tostring(dec) .. " on hook" }
          else
            return { decision = "stop", reason = "invalid extension decision: " .. tostring(dec) }
          end
        else
          return { decision = "stop", reason = "invalid extension return type: " .. type(out) }
        end
      end
    end
    return { decision = "pass" }
  end,
}
"#;

struct ExtItem {
    pkg: String,
    module: String,
    events: HashSet<String>,
    rel: String,
    digest: String,
    settings: Value,
}

struct HookBundle {
    files: BTreeMap<String, String>,
    bus_files: BTreeMap<String, String>,
    subs: Value,
    pkg_configs: Value,
    extensions: Vec<ExtItem>,
}

fn load_hook_bundle(project: &Path, lock: &Value) -> Result<HookBundle> {
    let (bus_pkg, _) = find_command(lock, "hook")?;
    verify_entry_settings_and_configs(project, &bus_pkg, &lock[&bus_pkg])?;
    let bus_files = collect_verified_lib_sources(project, lock, &bus_pkg, "hooks")?;
    let mut files = bus_files.clone();

    let mut subs: Vec<(i64, String, String, Value)> = Vec::new();
    let mut pkg_configs = Map::new();
    let mut loaded: HashSet<String> = HashSet::new();
    let mut extensions: Vec<ExtItem> = Vec::new();
    let mut ext_seen: HashSet<(String, String, String)> = HashSet::new();

    if let Some(pkgs) = lock.as_object() {
        for (pkg_name, entry) in pkgs {
            let Some(pkg_subs) = entry.get("subscriptions").and_then(|v| v.as_array()) else {
                continue;
            };
            if pkg_subs.is_empty() {
                continue;
            }
            let (cfgs, primary) = verify_entry_settings_and_configs(project, pkg_name, entry)?;
            let pkg_settings = entry.pointer("/settings/values").cloned().unwrap_or_else(|| json!({}));

            if loaded.insert(pkg_name.clone()) {
                files.extend(collect_verified_lib_sources(
                    project,
                    lock,
                    pkg_name,
                    &format!("pkgs/{pkg_name}/lib"),
                )?);
                let mut cfg = Map::new();
                cfg.insert("settings".into(), pkg_settings.clone());
                cfg.insert("configs".into(), Value::Object(cfgs));
                if let Some(p) = primary {
                    cfg.insert("primary_config".into(), p);
                }
                pkg_configs.insert(pkg_name.clone(), Value::Object(cfg));
            }

            let mut mod_events: std::collections::HashMap<String, HashSet<String>> = std::collections::HashMap::new();
            for s in pkg_subs {
                let prio = s.get("priority").and_then(|v| v.as_i64()).unwrap_or(100);
                let module = s.get("module").and_then(|v| v.as_str()).unwrap_or("").to_string();
                let ev = s.get("event").and_then(|v| v.as_str()).unwrap_or("").to_string();
                mod_events.entry(module.clone()).or_default().insert(ev.clone());
                subs.push((
                    prio,
                    pkg_name.clone(),
                    module.clone(),
                    json!({
                        "package": pkg_name,
                        "event": ev,
                        "module": module,
                        "target": s.get("target").and_then(|v| v.as_str()).unwrap_or(""),
                        "priority": prio,
                    }),
                ));
            }

            if let Some(hooks) = entry.get("hooks").and_then(|v| v.as_array()) {
                for h in hooks {
                    if h.get("when").and_then(|v| v.as_str()) == Some("before") {
                        if let (Some(rel), Some(dig), Some(m)) = (
                            h.get("file").and_then(|v| v.as_str()),
                            h.get("digest").and_then(|v| v.as_str()),
                            h.get("module").and_then(|v| v.as_str()),
                        ) {
                            if ext_seen.insert((pkg_name.clone(), m.to_string(), rel.to_string())) {
                                let evs = mod_events.get(m).cloned().unwrap_or_default();
                                extensions.push(ExtItem {
                                    pkg: pkg_name.clone(),
                                    module: m.to_string(),
                                    events: evs,
                                    rel: rel.to_string(),
                                    digest: dig.to_string(),
                                    settings: pkg_settings.clone(),
                                });
                            }
                        }
                    }
                }
            }
        }
    }
    subs.sort_by(|a, b| (a.0, &a.1, &a.2).cmp(&(b.0, &b.1, &b.2)));
    let sub_list = Value::Array(subs.into_iter().map(|x| x.3).collect());
    Ok(HookBundle {
        files,
        bus_files,
        subs: sub_list,
        pkg_configs: Value::Object(pkg_configs),
        extensions,
    })
}

/// Run all locked `before "<target_module>"` extensions from `Benchfile.lock` (`entry["hooks"]`),
/// verifying each file path via `safe_join_rel` and SHA-256 `digest` before evaluation.
pub fn run_before_extensions(project: &Path, target_module: &str, event: &Value) -> Result<()> {
    let lock_path = project.join("Benchfile.lock");
    if !lock_path.is_file() {
        return Ok(());
    }
    let lock = read_lock(project)?;
    let Some(pkgs) = lock.as_object() else {
        return Ok(());
    };
    let home = std::env::var("HOME").unwrap_or_default();
    let cwd = project.display().to_string();
    let now_iso = Utc::now().to_rfc3339();
    let mut seen: HashSet<(String, String)> = HashSet::new();

    for (pkg_name, entry) in pkgs {
        let Some(hooks) = entry.get("hooks").and_then(|v| v.as_array()) else {
            continue;
        };
        let settings = entry
            .pointer("/settings/values")
            .cloned()
            .unwrap_or_else(|| json!({}));
        for h in hooks {
            if h.get("when").and_then(|v| v.as_str()) != Some("before") {
                continue;
            }
            if h.get("module").and_then(|v| v.as_str()) != Some(target_module) {
                continue;
            }
            let Some(rel) = h.get("file").and_then(|v| v.as_str()) else {
                continue;
            };
            let Some(expected_dig) = h.get("digest").and_then(|v| v.as_str()) else {
                bail!("{rel}: missing SHA-256 digest in Benchfile.lock");
            };
            if !seen.insert((pkg_name.clone(), rel.to_string())) {
                continue;
            }
            let ep = safe_join_rel(project, rel)?;
            let have = file_digest(&ep)?;
            if have != expected_dig {
                bail!("{rel}: changed since install (SHA-256 lock drift)");
            }
            let src = read_regular_string(&ep, FILE_MAX)?;
            let mut ext_files = BTreeMap::new();
            ext_files.insert("ext.lua".into(), src);
            let ext_ctx = json!({
                "home": home,
                "cwd": cwd,
                "now_iso": now_iso,
                "package": pkg_name,
                "settings": settings,
            });
            let out = eval_call(
                ext_files,
                EXT_ENTRY_LUA,
                "run_before",
                &[Value::String(target_module.to_string()), event.clone(), ext_ctx],
            )?;
            if matches!(out.get("decision").and_then(|v| v.as_str()), Some("stop") | Some("deny")) {
                let reason = out
                    .get("reason")
                    .and_then(|v| v.as_str())
                    .unwrap_or("rejected by organization extension");
                bail!("{rel}: {reason}");
            }
        }
    }
    Ok(())
}

/// Evaluate a harness hook against trusted org grants, matching `before` extensions, and all subscribers.
pub fn eval_hook(project: &Path, event: &str, harness: &str, payload: Value) -> Value {
    if !payload.is_object() {
        return json!({
            "decision": "deny",
            "by": "hook_bus",
            "rule": "invalid_payload",
            "reason": "hook payload must be a JSON object",
            "warnings": [],
            "records": [],
        });
    }

    let mut fail_closed = true;
    let lock = match read_lock(project) {
        Ok(l) => l,
        Err(e) => {
            return json!({
                "decision": "deny",
                "by": "hook_bus",
                "rule": "lock_drift",
                "reason": e.to_string(),
                "warnings": [],
                "records": [],
            });
        }
    };
    if let Ok((bus_pkg, _)) = find_command(&lock, "hook") {
        if let Some(fc) = lock.pointer(&format!("/{bus_pkg}/settings/values/fail_closed")).and_then(|v| v.as_bool()) {
            fail_closed = fc;
        }
    }

    // Load trusted active grants directly from project/registry/grants.yaml (never from untrusted clients!)
    let grants = match load_active_grants(project) {
        Ok(g) => g,
        Err(e) => {
            return json!({
                "decision": "deny",
                "by": "hook_bus",
                "rule": "grants_error",
                "reason": e.to_string(),
                "warnings": [],
                "records": [],
            });
        }
    };

    let bundle = match load_hook_bundle(project, &lock) {
        Ok(b) => b,
        Err(e) => {
            return if fail_closed {
                json!({ "decision": "deny", "by": "hook_bus", "rule": "lock_drift", "reason": e.to_string(), "warnings": [], "records": [] })
            } else {
                json!({ "decision": "allow", "warnings": [{ "by": "hook_bus", "rule": "lock_drift", "reason": e.to_string() }], "records": [] })
            };
        }
    };

    let home = std::env::var("HOME").unwrap_or_default();
    let cwd = payload
        .get("cwd")
        .and_then(|v| v.as_str())
        .map(String::from)
        .unwrap_or_else(|| project.display().to_string());
    let now_iso = Utc::now().to_rfc3339();
    let ctx = json!({ "home": home, "cwd": cwd, "now_iso": now_iso });

    // 1. Run matching org `before` extensions BEFORE subscribed packages (when any exist)
    if !bundle.extensions.is_empty() {
        let norm_ev = match eval_call(
            bundle.bus_files,
            NORMALIZE_ONLY_LUA,
            "normalize",
            &[Value::String(event.to_string()), payload.clone(), Value::String(harness.to_string())],
        ) {
            Ok(v) => v,
            Err(e) => {
                return json!({ "decision": "deny", "by": "hook_bus", "rule": "runtime_error", "reason": e.to_string(), "warnings": [], "records": [] });
            }
        };
        let ev_kind = norm_ev.get("event").and_then(|v| v.as_str()).unwrap_or("");
        for ext in &bundle.extensions {
            if !ext.events.contains(ev_kind) {
                continue;
            }
            let ep = match safe_join_rel(project, &ext.rel) {
                Ok(p) => p,
                Err(e) => return json!({ "decision": "deny", "by": ext.rel, "rule": "lock_drift", "reason": e.to_string(), "event": norm_ev, "warnings": [], "records": [] }),
            };
            let have = file_digest(&ep).unwrap_or_default();
            if have != ext.digest {
                return json!({ "decision": "deny", "by": ext.rel, "rule": "lock_drift", "reason": format!("{} changed since install", ext.rel), "event": norm_ev, "warnings": [], "records": [] });
            }
            let Ok(src) = read_regular_string(&ep, FILE_MAX) else {
                return json!({ "decision": "deny", "by": ext.rel, "rule": "lock_drift", "reason": format!("cannot read {}", ext.rel), "event": norm_ev, "warnings": [], "records": [] });
            };
            let mut ext_files = BTreeMap::new();
            ext_files.insert("ext.lua".into(), src);
            let ext_ctx = json!({ "home": home, "cwd": cwd, "now_iso": now_iso, "package": ext.pkg, "settings": ext.settings });
            match eval_call(ext_files, EXT_ENTRY_LUA, "run_before", &[Value::String(ext.module.clone()), norm_ev.clone(), ext_ctx]) {
                Ok(out) if matches!(out.get("decision").and_then(|v| v.as_str()), Some("stop") | Some("deny")) => {
                    return json!({
                        "decision": "deny",
                        "by": format!("{}: before \"{}\"", ext.rel, ext.module),
                        "rule": "org_extension",
                        "reason": out.get("reason").and_then(|v| v.as_str()).unwrap_or("denied by organization extension"),
                        "event": norm_ev,
                        "warnings": [],
                        "records": [],
                    });
                }
                Err(e) => {
                    if fail_closed {
                        return json!({ "decision": "deny", "by": format!("extensions/{}", ext.pkg), "rule": "runtime_error", "reason": e.to_string(), "event": norm_ev, "warnings": [], "records": [] });
                    }
                }
                _ => {}
            }
        }
    }

    // 2. Run all subscribed packages in priority order
    let args = vec![
        Value::String(event.to_string()),
        payload,
        Value::String(harness.to_string()),
        bundle.subs,
        bundle.pkg_configs,
        grants,
        ctx,
    ];
    match eval_call(bundle.files, DISPATCH_ENTRY_LUA, "run", &args) {
        Ok(v) => v,
        Err(e) => {
            if fail_closed {
                json!({ "decision": "deny", "by": "hook_bus", "rule": "runtime_error", "reason": e.to_string(), "warnings": [], "records": [] })
            } else {
                json!({ "decision": "allow", "warnings": [{ "by": "hook_bus", "rule": "runtime_error", "reason": e.to_string() }], "records": [] })
            }
        }
    }
}

/// Invoke any package's declared `command "<verb>"` cleanly (decoupled from hook bus).
pub fn run_declared_command_with_config(project: &Path, verb: &str, extra_args: Vec<Value>) -> Result<Value> {
    let lock = read_lock(project)?;
    let (pkg, target) = find_command(&lock, verb)?;
    let (_, primary) = verify_entry_settings_and_configs(project, &pkg, &lock[&pkg])?;
    let files = collect_verified_lib_sources(project, &lock, &pkg, &format!("pkgs/{pkg}/lib"))?;
    let mut args = Vec::with_capacity(extra_args.len() + 1);
    if !extra_args.is_empty() {
        args.push(extra_args[0].clone());
        args.push(primary.unwrap_or_else(|| json!({})));
        args.extend_from_slice(&extra_args[1..]);
    } else {
        args.push(primary.unwrap_or_else(|| json!({})));
    }
    eval_call(
        files,
        CMD_ENTRY_LUA,
        "run_command",
        &[Value::String(pkg), Value::String(target), Value::Array(args)],
    )
}
