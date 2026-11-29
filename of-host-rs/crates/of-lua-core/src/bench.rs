//! Native Rust Bench package resolver, state-machine verifier, extension locker, and drift checker.
//!
//! 100% parity with `bench/bin/bench.py` + `of_method.py` (text-only Lua, executable-mode file digests,
//! flat `objects.binds`, static reachability & dead-end verification, `expects`, `declared_configs`,
//! `extensions/<pkg>/*.lua` locking, and unified `check_lock()`).

use crate::{
    file_digest, file_digest_with_mode, locked_package_dir, lua_to_json_bounded, new_closed_vm,
    read_lock, read_regular_string, safe_join_rel, valid_pkg_name, DEFAULT_MAX_INSTRUCTIONS,
    DEFAULT_MAX_MEMORY_BYTES, FILE_MAX,
};
use anyhow::{anyhow, bail, Context, Result};
use mlua::ChunkMode;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const HOOK_EVENTS: &[&str] = &[
    "before_tool", "after_tool", "turn_end", "session_start",
    "session_end", "prompt_submitted", "before_compact", "session_action",
];
const STATE_CLASSES: &[&str] = &["open", "waiting", "closed"];

const DSL_HARNESS: &str = r#"
local DECLS = {}
local VALUE_META
VALUE_META = {
  __call = function(self, body)
    return setmetatable({ ["@"] = self["@"], args = self.args, body = body }, VALUE_META)
  end,
}
local function value_word(w)
  return function(...) return setmetatable({ ["@"] = w, args = { ... } }, VALUE_META) end
end
local function decl_word(w)
  return function(a, b)
    local d = { word = w }
    DECLS[#DECLS + 1] = d
    if type(a) == "table" and b == nil then d.body = a; return nil end
    d.name = a
    if b ~= nil then d.body = b; return nil end
    return function(body) d.body = body end
  end
end
local function normalize(v, seen)
  if type(v) ~= "table" then
    if type(v) == "function" then return { ["@"] = "function" } end
    return v
  end
  seen = seen or {}
  if seen[v] then error("cyclic table in declaration") end
  seen[v] = true
  local has_str, has_int = false, false
  for k in pairs(v) do
    if type(k) == "string" then has_str = true
    elseif type(k) == "number" then has_int = true end
  end
  local out = {}
  if has_str and has_int then
    for k, val in pairs(v) do out[tostring(k)] = normalize(val, seen) end
  else
    for k, val in pairs(v) do out[k] = normalize(val, seen) end
  end
  seen[v] = nil
  return out
end
return {
  install_words = function(decl_words, val_words)
    for _, w in ipairs(decl_words or {}) do _G[w] = decl_word(w) end
    for _, w in ipairs(val_words or {}) do _G[w] = value_word(w) end
  end,
  get_decls = function() return normalize(DECLS) end,
}
"#;

pub fn eval_dsl_with_files(
    files: BTreeMap<String, String>,
    src: &str,
    name: &str,
    decl_words: &[&str],
    value_words: &[&str],
) -> Result<Value> {
    if src.as_bytes().first() == Some(&0x1b) {
        bail!("{name}: binary Lua bytecode is refused");
    }
    let (lua, killed) = new_closed_vm(files, DEFAULT_MAX_INSTRUCTIONS, DEFAULT_MAX_MEMORY_BYTES)?;
    let harness: mlua::Table = lua
        .load(DSL_HARNESS)
        .set_name("=_dsl.lua")
        .set_mode(ChunkMode::Text)
        .eval()?;
    let install: mlua::Function = harness.get("install_words")?;
    let dw: Vec<&str> = decl_words.to_vec();
    let vw: Vec<&str> = value_words.to_vec();
    install.call::<()>((dw, vw))?;
    let returned: mlua::Value = lua
        .load(src)
        .set_name(format!("={name}"))
        .set_mode(ChunkMode::Text)
        .eval()?;
    let get_decls: mlua::Function = harness.get("get_decls")?;
    let decls: mlua::Value = get_decls.call(())?;
    if killed.load(std::sync::atomic::Ordering::Relaxed) {
        bail!("{name}: instruction limit exceeded");
    }
    Ok(json!({
        "decls": lua_to_json_bounded(&decls)?,
        "returned": lua_to_json_bounded(&returned)?,
    }))
}

pub fn eval_dsl(src: &str, name: &str, decl_words: &[&str], value_words: &[&str]) -> Result<Value> {
    eval_dsl_with_files(BTreeMap::new(), src, name, decl_words, value_words)
}

fn collect_all_lua(folder: &Path) -> Result<BTreeMap<String, String>> {
    let mut out = BTreeMap::new();
    fn rec(root: &Path, dir: &Path, out: &mut BTreeMap<String, String>) -> Result<()> {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            let meta = fs::symlink_metadata(&path)?;
            if meta.file_type().is_symlink() {
                bail!("symlink refused in package: {}", path.display());
            }
            if meta.is_dir() {
                if entry.file_name() == ".git" || entry.file_name() == "generators" { continue; }
                rec(root, &path, out)?;
            } else if meta.is_file() && path.extension().and_then(|s| s.to_str()) == Some("lua") {
                let rel = path.strip_prefix(root)?.to_string_lossy().replace('\\', "/");
                out.insert(rel, read_regular_string(&path, FILE_MAX)?);
            }
        }
        Ok(())
    }
    rec(folder, folder, &mut out)?;
    Ok(out)
}

fn parse_ver(v: &str) -> Result<(u64, u64, u64)> {
    let core = v.split(['-', '+']).next().unwrap_or(v);
    let parts: Vec<&str> = core.split('.').collect();
    if parts.is_empty() || parts.len() > 3 {
        bail!("invalid version {v:?}");
    }
    let parse_num = |s: &str| -> Result<u64> {
        if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
            bail!("invalid version component {s:?} in {v:?}");
        }
        Ok(s.parse()?)
    };
    let maj = parse_num(parts[0])?;
    let min = if parts.len() > 1 { parse_num(parts[1])? } else { 0 };
    let pat = if parts.len() > 2 { parse_num(parts[2])? } else { 0 };
    Ok((maj, min, pat))
}

fn satisfies(ver_str: &str, constraint: &str) -> Result<bool> {
    let v = parse_ver(ver_str)?;
    for p in constraint.split(',').map(|s| s.trim()).filter(|s| !s.is_empty()) {
        if let Some(rest) = p.strip_prefix("~>") {
            let r = rest.trim();
            let dots = r.matches('.').count();
            let low = parse_ver(r)?;
            let high = if dots <= 1 { (low.0 + 1, 0, 0) } else { (low.0, low.1 + 1, 0) };
            if !(v >= low && v < high) { return Ok(false); }
        } else if let Some(rest) = p.strip_prefix(">=") {
            if v < parse_ver(rest.trim())? { return Ok(false); }
        } else if let Some(rest) = p.strip_prefix("<=") {
            if v > parse_ver(rest.trim())? { return Ok(false); }
        } else if let Some(rest) = p.strip_prefix('>') {
            if v <= parse_ver(rest.trim())? { return Ok(false); }
        } else if let Some(rest) = p.strip_prefix('<') {
            if v >= parse_ver(rest.trim())? { return Ok(false); }
        } else if let Some(rest) = p.strip_prefix('=') {
            if v != parse_ver(rest.trim())? { return Ok(false); }
        } else if v != parse_ver(p)? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn walk_regular_files(root: &Path) -> Result<BTreeMap<String, String>> {
    let mut out = BTreeMap::new();
    fn rec(root: &Path, dir: &Path, out: &mut BTreeMap<String, String>) -> Result<()> {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            let meta = fs::symlink_metadata(&path)?;
            if meta.file_type().is_symlink() {
                bail!("symlink not allowed inside package: {}", path.display());
            }
            if meta.is_dir() {
                if entry.file_name() == ".git" { continue; }
                rec(root, &path, out)?;
            } else if meta.is_file() {
                let rel = path.strip_prefix(root)?.to_string_lossy().replace('\\', "/");
                out.insert(rel, file_digest_with_mode(&path, true)?);
            }
        }
        Ok(())
    }
    rec(root, root, &mut out)?;
    Ok(out)
}

fn tree_digest(files: &BTreeMap<String, String>) -> String {
    let mut hasher = Sha256::new();
    for (k, v) in files {
        hasher.update(k.as_bytes());
        hasher.update(b"\0");
        hasher.update(v.as_bytes());
        hasher.update(b"\n");
    }
    format!("sha256:{}", hex::encode(hasher.finalize()))
}

fn read_spec(folder: &Path, expect: &str) -> Result<Value> {
    let sp = safe_join_rel(folder, "Benchfile.spec")?;
    let raw = read_regular_string(&sp, FILE_MAX)?;
    let r = eval_dsl(&raw, "Benchfile.spec", &["package", "depends", "needs", "includes"], &[])?;
    let mut meta = Map::new();
    let mut deps = Vec::new();
    for d in r["decls"].as_array().into_iter().flatten() {
        match d["word"].as_str() {
            Some("package") => {
                if let Some(obj) = d["body"].as_object() {
                    for (k, v) in obj { meta.insert(k.clone(), v.clone()); }
                }
            }
            Some("depends") => {
                if let Some(arr) = d["body"].as_array() {
                    for x in arr {
                        if let Some(s) = x.as_str() { deps.push(Value::String(s.into())); }
                    }
                }
            }
            _ => {}
        }
    }
    if meta.get("name").and_then(|v| v.as_str()) != Some(expect) {
        bail!("{}: package name does not match {expect:?}", sp.display());
    }
    meta.insert("depends".into(), Value::Array(deps));
    Ok(Value::Object(meta))
}

struct MethodMeta {
    subscriptions: Vec<Value>,
    commands: Map<String, Value>,
    configs: BTreeMap<String, bool>,
    config_order: Vec<String>,
    setting_names: HashSet<String>,
    setting_specs: BTreeMap<String, (String, Vec<String>)>,
    setting_defaults: Map<String, Value>,
    setting_durations: Vec<String>,
    expects: BTreeMap<String, Vec<String>>,
    extendable: HashSet<String>,
    webapps: Vec<Value>,
}

fn validate_setting_value(set_rel: &str, k: &str, v: &Value, ty: &str, enum_vals: &[String]) -> Result<Value> {
    match ty {
        "number" | "float" => {
            if !v.is_number() {
                bail!("{set_rel}: setting {k:?} expects type {ty:?}, got {v}");
            }
            Ok(v.clone())
        }
        "integer" | "int" => {
            if !(v.is_i64() || v.is_u64()) {
                bail!("{set_rel}: setting {k:?} expects type {ty:?}, got {v}");
            }
            Ok(v.clone())
        }
        "boolean" | "bool" => {
            if !v.is_boolean() {
                bail!("{set_rel}: setting {k:?} expects type {ty:?}, got {v}");
            }
            Ok(v.clone())
        }
        "string" => {
            if !v.is_string() {
                bail!("{set_rel}: setting {k:?} expects type \"string\", got {v}");
            }
            Ok(v.clone())
        }
        "duration" => {
            if let Some(s) = v.as_str() {
                let valid = s.len() >= 2
                    && matches!(s.as_bytes()[s.len() - 1], b's' | b'm' | b'h' | b'd' | b'w')
                    && s[..s.len() - 1].bytes().all(|b| b.is_ascii_digit());
                if !valid {
                    bail!("{set_rel}: setting {k:?} expects duration (e.g. \"30m\", \"2h\"), got {v}");
                }
                Ok(v.clone())
            } else if v.is_number() {
                Ok(v.clone())
            } else {
                bail!("{set_rel}: setting {k:?} expects type \"duration\", got {v}");
            }
        }
        "enum" => {
            let Some(s) = v.as_str() else {
                bail!("{set_rel}: setting {k:?} expects enum string, got {v}");
            };
            if !enum_vals.is_empty() && !enum_vals.iter().any(|x| x == s) {
                bail!("{set_rel}: setting {k:?} must be one of {enum_vals:?}, got {s:?}");
            }
            Ok(v.clone())
        }
        "list" | "array" => {
            if v.is_array() {
                Ok(v.clone())
            } else if v.as_object().map(|m| m.is_empty()).unwrap_or(false) {
                Ok(Value::Array(vec![]))
            } else {
                bail!("{set_rel}: setting {k:?} expects type \"list\", got {v}");
            }
        }
        _ => Ok(v.clone()),
    }
}

fn extract_method_meta(folder: &Path, main_file: &str) -> Result<MethodMeta> {
    let mp = safe_join_rel(folder, main_file)?;
    let mut meta = MethodMeta {
        subscriptions: Vec::new(),
        commands: Map::new(),
        configs: BTreeMap::new(),
        config_order: Vec::new(),
        setting_names: HashSet::new(),
        setting_specs: BTreeMap::new(),
        setting_defaults: Map::new(),
        setting_durations: Vec::new(),
        expects: BTreeMap::new(),
        extendable: HashSet::new(),
        webapps: Vec::new(),
    };
    if !mp.is_file() { return Ok(meta); }
    let raw = read_regular_string(&mp, FILE_MAX)?;
    let mut val_words = vec!["skill", "tool", "command", "record", "schedule", "act", "role", "classifier", "bound"];
    val_words.extend_from_slice(HOOK_EVENTS);
    let pkg_lua = collect_all_lua(folder)?;
    let r = eval_dsl_with_files(
        pkg_lua,
        &raw,
        main_file,
        &["roles", "subject", "setting", "config", "module", "extendable", "event", "expects", "generator", "webapp"],
        &val_words,
    )?;
    for d in r["decls"].as_array().into_iter().flatten() {
        match d["word"].as_str() {
            Some("setting") => {
                if let Some(sname) = d["name"].as_str() {
                    meta.setting_names.insert(sname.to_string());
                    let body = &d["body"];
                    if let Some(ty) = body.get("type").and_then(|v| v.as_str()) {
                        let vals: Vec<String> = body
                            .get("values")
                            .and_then(|v| v.as_array())
                            .into_iter()
                            .flatten()
                            .filter_map(|x| x.as_str().map(String::from))
                            .collect();
                        meta.setting_specs.insert(sname.to_string(), (ty.to_string(), vals));
                    }
                    if body.get("type").and_then(|v| v.as_str()) == Some("duration") {
                        meta.setting_durations.push(sname.to_string());
                    }
                    if let Some(def) = body.get("default") {
                        let norm_def = if body.get("type").and_then(|v| v.as_str()) == Some("list")
                            && def.as_object().map(|m| m.is_empty()).unwrap_or(false)
                        {
                            Value::Array(vec![])
                        } else {
                            def.clone()
                        };
                        meta.setting_defaults.insert(sname.to_string(), norm_def);
                    }
                }
            }
            Some("config") => {
                if let Some(rel) = d["name"].as_str() {
                    // Reject absolute or traversal config paths at install time
                    let _ = safe_join_rel(Path::new("."), rel)?;
                    let req = d["body"].get("required").and_then(|v| v.as_bool()).unwrap_or(false);
                    if !meta.configs.contains_key(rel) {
                        meta.config_order.push(rel.to_string());
                    }
                    meta.configs.insert(rel.to_string(), req);
                }
            }
            Some("expects") => {
                if let Some(obj_name) = d["name"].as_str() {
                    let req: Vec<String> = d["body"]["required"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|x| x.as_str().map(String::from))
                        .collect();
                    meta.expects.insert(obj_name.to_string(), req);
                }
            }
            Some("extendable") => {
                for m in d["body"].as_array().into_iter().flatten() {
                    if let Some(s) = m.as_str() { meta.extendable.insert(s.to_string()); }
                }
            }
            Some("module") => {
                let mname = d["name"].as_str().unwrap_or("");
                let body = &d["body"];
                let Some(run) = body.get("run").and_then(|v| v.as_str()) else { continue };
                if !run.contains(':') { continue; }
                let prio = body.get("priority").and_then(|v| v.as_i64()).unwrap_or(100);
                let on = &body["on"];
                if on.get("@").and_then(|v| v.as_str()) == Some("command") {
                    if let Some(verb) = on.pointer("/args/0").and_then(|v| v.as_str()) {
                        meta.commands.insert(verb.to_string(), json!({ "module": mname, "target": run }));
                    }
                    continue;
                }
                let items: Vec<&Value> = if let Some(arr) = on.as_array() {
                    arr.iter().collect()
                } else if on.is_object() {
                    vec![on]
                } else {
                    vec![]
                };
                for item in items {
                    if let Some(ev) = item.get("@").and_then(|v| v.as_str()) {
                        if HOOK_EVENTS.contains(&ev) {
                            meta.subscriptions.push(json!({ "event": ev, "module": mname, "target": run, "priority": prio }));
                        }
                    }
                }
            }
            Some("webapp") => {
                if let Some(wname) = d["name"].as_str() {
                    let body = &d["body"];
                    let mount = body
                        .get("mount")
                        .and_then(|v| v.as_str())
                        .unwrap_or("/ui")
                        .trim_end_matches('/');
                    let mount = if mount.is_empty() { "/ui" } else { mount };
                    if !mount.starts_with('/') || mount.contains("..") {
                        bail!("{main_file}: webapp {wname:?} has invalid mount {mount:?}");
                    }
                    let dir = body
                        .get("dir")
                        .and_then(|v| v.as_str())
                        .unwrap_or("web");
                    let _ = safe_join_rel(folder, dir)?;
                    let index = body
                        .get("index")
                        .and_then(|v| v.as_str())
                        .unwrap_or("index.html");
                    meta.webapps.push(json!({
                        "name": wname,
                        "mount": mount,
                        "dir": dir,
                        "index": index,
                    }));
                }
            }
            _ => {}
        }
    }
    meta.setting_durations.sort();
    Ok(meta)
}

/// Parse and statically verify all `app/objects/*.lua` state machines (reachability, dead-ends, binds).
fn parse_and_verify_objects(project: &Path) -> Result<Map<String, Value>> {
    let dir = safe_join_rel(project, "app/objects")?;
    let mut out = Map::new();
    if !dir.is_dir() {
        return Ok(out);
    }
    for entry in fs::read_dir(&dir)? {
        let entry = entry?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() {
            bail!("symlink refused in app/objects: {}", path.display());
        }
        if !meta.is_file() || path.extension().and_then(|s| s.to_str()) != Some("lua") {
            continue;
        }
        let rel = path.strip_prefix(project)?.to_string_lossy().replace('\\', "/");
        let raw = read_regular_string(&path, FILE_MAX)?;
        let digest = file_digest(&path)?;
        let r = eval_dsl(&raw, &rel, &["object"], &["transition", "binds"])?;
        for d in r["decls"].as_array().into_iter().flatten() {
            if d["word"].as_str() != Some("object") { continue; }
            let oname = d["name"].as_str().ok_or_else(|| anyhow!("{rel}: object needs a name"))?;
            let body = &d["body"];
            let fields = body.get("fields").and_then(|v| v.as_object())
                .ok_or_else(|| anyhow!("{rel}: object {oname:?} needs fields"))?;
            let states = body.get("states").and_then(|v| v.as_object())
                .ok_or_else(|| anyhow!("{rel}: object {oname:?} needs states"))?;
            for (sname, scls) in states {
                let c = scls.as_str().unwrap_or("");
                if !STATE_CLASSES.contains(&c) {
                    bail!("{rel}: object {oname:?}.states.{sname} has invalid class {c:?}");
                }
            }

            let mut transitions = Map::new();
            let mut binds = Map::new();
            let mut initial_states: HashSet<String> = HashSet::new();
            let mut outgoing: HashMap<String, HashSet<String>> =
                states.keys().map(|s| (s.clone(), HashSet::new())).collect();

            if let Some(bobj) = body.as_object() {
                for (k, item) in bobj {
                    if !k.chars().all(|c| c.is_ascii_digit()) { continue; }
                    let tag = item.get("@").and_then(|v| v.as_str()).unwrap_or("");
                    let arg0 = item.pointer("/args/0").and_then(|v| v.as_str()).unwrap_or("");
                    let ibody = &item["body"];
                    if tag == "transition" && !arg0.is_empty() {
                        if transitions.contains_key(arg0) {
                            bail!("{rel}: object {oname:?} declares transition {arg0:?} twice");
                        }
                        let from: Vec<String> = match &ibody["from"] {
                            Value::String(s) => vec![s.clone()],
                            Value::Array(a) => a.iter().filter_map(|x| x.as_str().map(String::from)).collect(),
                            _ => vec![],
                        };
                        let to = ibody.get("to").and_then(|v| v.as_str())
                            .ok_or_else(|| anyhow!("{rel}: transition {arg0:?} missing to"))?;
                        if to != "same" && !states.contains_key(to) {
                            bail!("{rel}: transition {arg0:?} targets unknown state {to:?}");
                        }
                        let by: Vec<String> = match &ibody["by"] {
                            Value::String(s) => vec![s.clone()],
                            Value::Array(a) => a.iter().filter_map(|x| x.as_str().map(String::from)).collect(),
                            _ => vec![],
                        };
                        if by.is_empty() {
                            bail!("{rel}: transition {arg0:?} missing performer `by`");
                        }
                        if from.is_empty() {
                            if to == "same" { bail!("{rel}: initial transition {arg0:?} cannot use to=\"same\""); }
                            initial_states.insert(to.to_string());
                        } else {
                            for fs_name in &from {
                                if !states.contains_key(fs_name) {
                                    bail!("{rel}: transition {arg0:?} references unknown from state {fs_name:?}");
                                }
                                let dst = if to == "same" { fs_name.clone() } else { to.to_string() };
                                outgoing.entry(fs_name.clone()).or_default().insert(dst);
                            }
                        }
                        transitions.insert(arg0.to_string(), json!({ "from": from, "to": to, "by": by }));
                    } else if tag == "binds" && !arg0.is_empty() {
                        binds.insert(arg0.to_string(), ibody.clone());
                    }
                }
            }

            if initial_states.is_empty() {
                bail!("{rel}: object {oname:?} has no initial creation transition");
            }
            // BFS reachability check
            let mut reachable = initial_states.clone();
            let mut q: VecDeque<String> = initial_states.into_iter().collect();
            while let Some(cur) = q.pop_front() {
                for nxt in outgoing.get(&cur).into_iter().flatten() {
                    if reachable.insert(nxt.clone()) { q.push_back(nxt.clone()); }
                }
            }
            for s in states.keys() {
                if !reachable.contains(s) {
                    bail!("{rel}: object {oname:?} has unreachable state {s:?}");
                }
                if states[s].as_str() != Some("closed") {
                    let has_exit = outgoing.get(s).map(|set| set.iter().any(|d| d != s)).unwrap_or(false);
                    if !has_exit {
                        bail!("{rel}: object {oname:?} non-closed state {s:?} has no exit transition");
                    }
                }
            }
            // Validate every bind target names an existing transition or field
            for (pkg, bmap) in &binds {
                if let Some(m) = bmap.as_object() {
                    for (pt, tgt) in m {
                        let ts = tgt.as_str().unwrap_or("");
                        if !transitions.contains_key(ts) && !fields.contains_key(ts) {
                            bail!("{rel}: object {oname:?} binds {pkg}.{pt} -> {ts:?}, neither transition nor field");
                        }
                    }
                }
            }

            out.insert(oname.to_string(), json!({
                "file": rel,
                "digest": digest,
                "fields": fields,
                "states": states,
                "transitions": transitions,
                "binds": binds,
            }));
        }
    }
    Ok(out)
}

fn read_pkg_extensions(project: &Path, pkg: &str, version: &str, extendable: &HashSet<String>) -> Result<Vec<Value>> {
    let dir = safe_join_rel(project, &format!("extensions/{pkg}"))?;
    let mut out = Vec::new();
    if !dir.is_dir() { return Ok(out); }
    let major = version.split('.').next().unwrap_or("1");
    let mut entries: Vec<PathBuf> = Vec::new();
    for e in fs::read_dir(&dir)? {
        let p = e?.path();
        if p.extension().and_then(|s| s.to_str()) == Some("lua") { entries.push(p); }
    }
    entries.sort();
    for p in entries {
        let rel = p.strip_prefix(project)?.to_string_lossy().replace('\\', "/");
        let raw = read_regular_string(&p, FILE_MAX)?;
        let digest = file_digest(&p)?;
        let r = eval_dsl(&raw, &rel, &["before", "after", "around", "instead"], &[])?;
        for d in r["decls"].as_array().into_iter().flatten() {
            let when = d["word"].as_str().unwrap_or("");
            let module = d["name"].as_str().unwrap_or("");
            let body = &d["body"];
            if !extendable.contains(module) {
                bail!("{rel}: {pkg} module {module:?} is not extendable");
            }
            let wf = body.get("written_for").and_then(|v| v.as_str()).unwrap_or("");
            if wf != format!("{pkg} {major}") {
                bail!("{rel}: written_for must be \"{pkg} {major}\" (got {wf:?})");
            }
            out.push(json!({ "file": rel, "digest": digest, "when": when, "module": module }));
        }
    }
    Ok(out)
}

/// Resolve the cache root for remote Git packages (`OF_BENCH_CACHE_DIR` or `$XDG_DATA_HOME/of/bench-cache`,
/// defaulting to `~/.local/share/of/bench-cache`).
pub fn bench_cache_root() -> PathBuf {
    if let Ok(v) = std::env::var("OF_BENCH_CACHE_DIR") {
        let t = v.trim();
        if !t.is_empty() {
            return PathBuf::from(t);
        }
    }
    let data_home = std::env::var("XDG_DATA_HOME")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| {
            format!(
                "{}/.local/share",
                std::env::var("HOME").unwrap_or_else(|_| "/tmp".into())
            )
        });
    PathBuf::from(data_home).join("of").join("bench-cache")
}

/// Validate a Git repository URL, rejecting option-injection (`-...`), `ext::` helpers, and control/whitespace chars.
pub fn validate_git_url(url: &str) -> Result<()> {
    if url.is_empty() || url.trim() != url {
        bail!("invalid git url {url:?}: must be non-empty without surrounding whitespace");
    }
    if url.starts_with('-') {
        bail!("invalid git url {url:?}: leading '-' is refused (option injection)");
    }
    if url.chars().any(|c| c.is_whitespace() || c.is_control()) {
        bail!("invalid git url {url:?}: whitespace and control characters are refused");
    }
    if url.to_ascii_lowercase().starts_with("ext::") {
        bail!("invalid git url {url:?}: ext:: transport is refused");
    }
    Ok(())
}

/// Validate a Git ref name (`tag` or `branch`), rejecting option injection, control/whitespace chars, and traversal.
pub fn validate_git_ref(kind: &str, val: &str) -> Result<()> {
    if val.is_empty() || val.trim() != val {
        bail!("invalid git {kind} {val:?}: must be non-empty");
    }
    if val.chars().any(|c| c.is_whitespace() || c.is_control()) {
        bail!("invalid git {kind} {val:?}: whitespace and control characters are refused");
    }
    if val.starts_with('-') {
        bail!("invalid git {kind} {val:?}: leading '-' is refused");
    }
    if val.starts_with('/') || val.ends_with('/') || val.contains("..") || val.contains('\\') {
        bail!("invalid git {kind} {val:?}: unsafe ref syntax");
    }
    Ok(())
}

/// Validate and lowercase-normalize a 40-hex Git commit SHA.
pub fn validate_git_sha(rev: &str) -> Result<String> {
    if rev.len() != 40 || !rev.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("invalid git rev {rev:?}: expected 40-character hex commit SHA");
    }
    Ok(rev.to_ascii_lowercase())
}

struct TmpDirGuard(Option<PathBuf>);

impl TmpDirGuard {
    fn new(path: PathBuf) -> Self {
        Self(Some(path))
    }
    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for TmpDirGuard {
    fn drop(&mut self) {
        if let Some(ref p) = self.0 {
            let _ = fs::remove_dir_all(p);
        }
    }
}

fn git_cmd() -> Command {
    let mut cmd = Command::new("git");
    cmd.env("SSH_AUTH_SOCK", "")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("OF_AUTOMATION", "1")
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "protocol.ext.allow=never",
        ]);
    cmd
}

fn run_git_capture(mut cmd: Command, context_msg: &str) -> Result<String> {
    let out = cmd
        .output()
        .with_context(|| format!("failed to run git ({context_msg})"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let detail = if !stderr.is_empty() { stderr } else { stdout };
        bail!("git {context_msg} failed: {detail}");
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn build_git_source_json(
    url: &str,
    rev: &str,
    tag: Option<&str>,
    branch: Option<&str>,
    subdir: Option<&str>,
    cached_pkg_dir: &Path,
) -> Value {
    let mut src = Map::new();
    src.insert("git".into(), Value::String(url.to_string()));
    src.insert("rev".into(), Value::String(rev.to_string()));
    if let Some(t) = tag {
        src.insert("tag".into(), Value::String(t.to_string()));
    }
    if let Some(b) = branch {
        src.insert("branch".into(), Value::String(b.to_string()));
    }
    if let Some(sd) = subdir {
        src.insert("subdir".into(), Value::String(sd.to_string()));
    }
    src.insert(
        "path".into(),
        Value::String(cached_pkg_dir.display().to_string()),
    );
    Value::Object(src)
}

fn resolve_git_package(
    cache_root: &Path,
    name: &str,
    url: &str,
    tag: Option<&str>,
    rev: Option<&str>,
    branch: Option<&str>,
    subdir: Option<&str>,
) -> Result<(PathBuf, Value)> {
    if !valid_pkg_name(name) {
        bail!("Benchfile: invalid package name {name:?}");
    }
    validate_git_url(url)?;
    if let Some(t) = tag {
        validate_git_ref("tag", t)?;
    }
    if let Some(b) = branch {
        validate_git_ref("branch", b)?;
    }
    let rev_norm = match rev {
        Some(r) => Some(validate_git_sha(r)?),
        None => None,
    };
    if branch.is_some() && (tag.is_some() || rev_norm.is_some()) {
        bail!("Benchfile: {name} cannot combine branch with tag or rev");
    }
    if let Some(sd) = subdir {
        let _ = safe_join_rel(Path::new("."), sd)?;
    }

    let pkg_cache_parent = cache_root.join(name);

    // Offline cache hit for pinned 40-hex `rev`: never touch git/network if already cached!
    if let Some(ref pinned_rev) = rev_norm {
        let rev_dir = pkg_cache_parent.join(pinned_rev);
        let candidate = match subdir {
            Some(sd) => safe_join_rel(&rev_dir, sd)?,
            None => rev_dir,
        };
        if candidate.join("Benchfile.spec").is_file() {
            let canon = fs::canonicalize(&candidate).unwrap_or(candidate);
            let src = build_git_source_json(url, pinned_rev, tag, branch, subdir, &canon);
            return Ok((canon, src));
        }
    }

    fs::create_dir_all(&pkg_cache_parent).with_context(|| {
        format!(
            "creating bench cache directory {}",
            pkg_cache_parent.display()
        )
    })?;
    let tmp_dir = pkg_cache_parent.join(format!(
        ".tmp-{}-{}",
        std::process::id(),
        uuid::Uuid::now_v7()
    ));
    fs::create_dir_all(&tmp_dir)?;
    let mut cleanup = TmpDirGuard::new(tmp_dir.clone());

    let resolved_sha = if let Some(t) = tag {
        let mut init = git_cmd();
        init.args(["init", "-q"]).arg(&tmp_dir);
        run_git_capture(init, "init")?;

        let mut fetch = git_cmd();
        fetch.arg("-C").arg(&tmp_dir).args([
            "fetch",
            "--depth",
            "1",
            "--no-tags",
            "--",
            url,
            &format!("refs/tags/{t}"),
        ]);
        run_git_capture(fetch, &format!("fetch tag {t:?}"))?;

        let mut rp = git_cmd();
        rp.arg("-C")
            .arg(&tmp_dir)
            .args(["rev-parse", "--verify", "FETCH_HEAD^{commit}"]);
        let sha = validate_git_sha(&run_git_capture(rp, "rev-parse FETCH_HEAD")?)?;
        if let Some(ref expected) = rev_norm {
            if &sha != expected {
                bail!(
                    "Benchfile: {name} tag {t:?} resolved to {sha}, which does not match pinned rev {expected}"
                );
            }
        }
        sha
    } else if let Some(ref pinned_rev) = rev_norm {
        let mut init = git_cmd();
        init.args(["init", "-q"]).arg(&tmp_dir);
        run_git_capture(init, "init")?;

        let mut fetch = git_cmd();
        fetch.arg("-C").arg(&tmp_dir).args([
            "fetch",
            "--depth",
            "1",
            "--no-tags",
            "--",
            url,
            pinned_rev,
        ]);
        if run_git_capture(fetch, &format!("fetch rev {pinned_rev}")).is_ok() {
            let mut rp = git_cmd();
            rp.arg("-C")
                .arg(&tmp_dir)
                .args(["rev-parse", "--verify", "FETCH_HEAD^{commit}"]);
            let sha = validate_git_sha(&run_git_capture(rp, "rev-parse FETCH_HEAD")?)?;
            if &sha != pinned_rev {
                bail!("Benchfile: {name} fetched {sha}, expected {pinned_rev}");
            }
            sha
        } else {
            // Fallback when server/local bare repo refuses unadvertised SHA in shallow fetch
            let _ = fs::remove_dir_all(&tmp_dir);
            let mut clone = git_cmd();
            clone
                .args(["clone", "--no-checkout", "-q", "--", url])
                .arg(&tmp_dir);
            run_git_capture(clone, &format!("clone for rev {pinned_rev}"))?;

            let mut rp = git_cmd();
            rp.arg("-C").arg(&tmp_dir).args([
                "rev-parse",
                "--verify",
                &format!("{pinned_rev}^{{commit}}"),
            ]);
            let sha = validate_git_sha(&run_git_capture(rp, "rev-parse pinned rev")?)?;
            if &sha != pinned_rev {
                bail!("Benchfile: {name} resolved {sha}, expected {pinned_rev}");
            }
            sha
        }
    } else if let Some(b) = branch {
        let mut init = git_cmd();
        init.args(["init", "-q"]).arg(&tmp_dir);
        run_git_capture(init, "init")?;

        let mut fetch = git_cmd();
        fetch.arg("-C").arg(&tmp_dir).args([
            "fetch",
            "--depth",
            "1",
            "--no-tags",
            "--",
            url,
            &format!("refs/heads/{b}"),
        ]);
        run_git_capture(fetch, &format!("fetch branch {b:?}"))?;

        let mut rp = git_cmd();
        rp.arg("-C")
            .arg(&tmp_dir)
            .args(["rev-parse", "--verify", "FETCH_HEAD^{commit}"]);
        validate_git_sha(&run_git_capture(rp, "rev-parse FETCH_HEAD")?)?
    } else {
        let mut init = git_cmd();
        init.args(["init", "-q"]).arg(&tmp_dir);
        run_git_capture(init, "init")?;

        let mut fetch = git_cmd();
        fetch.arg("-C").arg(&tmp_dir).args([
            "fetch",
            "--depth",
            "1",
            "--no-tags",
            "--",
            url,
            "HEAD",
        ]);
        run_git_capture(fetch, "fetch HEAD")?;

        let mut rp = git_cmd();
        rp.arg("-C")
            .arg(&tmp_dir)
            .args(["rev-parse", "--verify", "FETCH_HEAD^{commit}"]);
        validate_git_sha(&run_git_capture(rp, "rev-parse FETCH_HEAD")?)?
    };

    let rev_dir = pkg_cache_parent.join(&resolved_sha);
    let existing_pkg = match subdir {
        Some(sd) => safe_join_rel(&rev_dir, sd).ok(),
        None => Some(rev_dir.clone()),
    };
    if let Some(ref existing) = existing_pkg {
        if existing.join("Benchfile.spec").is_file() {
            let canon = fs::canonicalize(existing).unwrap_or_else(|_| existing.clone());
            let src = build_git_source_json(url, &resolved_sha, tag, branch, subdir, &canon);
            return Ok((canon, src));
        }
    }

    let mut checkout = git_cmd();
    checkout.arg("-C").arg(&tmp_dir).args([
        "-c",
        "advice.detachedHead=false",
        "checkout",
        "-q",
        "--detach",
        &resolved_sha,
    ]);
    run_git_capture(checkout, &format!("checkout {resolved_sha}"))?;

    let dot_git = tmp_dir.join(".git");
    if dot_git.exists() {
        fs::remove_dir_all(&dot_git)
            .with_context(|| format!("removing .git from {}", tmp_dir.display()))?;
    }

    let staged_pkg = match subdir {
        Some(sd) => safe_join_rel(&tmp_dir, sd)?,
        None => tmp_dir.clone(),
    };
    let staged_spec = safe_join_rel(&staged_pkg, "Benchfile.spec")?;
    if !staged_spec.is_file() {
        bail!(
            "Benchfile: git package {name:?} ({url} @ {resolved_sha}) is missing Benchfile.spec"
        );
    }

    match fs::rename(&tmp_dir, &rev_dir) {
        Ok(()) => cleanup.disarm(),
        Err(e) => {
            let raced = match subdir {
                Some(sd) => safe_join_rel(&rev_dir, sd).ok(),
                None => Some(rev_dir.clone()),
            };
            if !raced
                .as_ref()
                .map(|p| p.join("Benchfile.spec").is_file())
                .unwrap_or(false)
            {
                return Err(anyhow!(
                    "moving cached git package into {}: {e}",
                    rev_dir.display()
                ));
            }
        }
    }

    let final_pkg = match subdir {
        Some(sd) => safe_join_rel(&rev_dir, sd)?,
        None => rev_dir,
    };
    let canon = fs::canonicalize(&final_pkg).unwrap_or(final_pkg);
    let src = build_git_source_json(url, &resolved_sha, tag, branch, subdir, &canon);
    Ok((canon, src))
}

fn opt_str_field(body: &Value, pkg: &str, field: &str) -> Result<Option<String>> {
    match body.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => bail!("Benchfile: {pkg}.{field} must be a string"),
    }
}

/// Package source declaration for `Benchfile` upsert (`of-rs bench add`).
#[derive(Debug, Clone)]
pub enum BenchPackageDecl {
    Local {
        path: String,
    },
    Git {
        url: String,
        tag: Option<String>,
        rev: Option<String>,
        branch: Option<String>,
        subdir: Option<String>,
    },
}

fn lua_escape_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\0' => out.push_str("\\0"),
            c => out.push(c),
        }
    }
    out
}

fn render_package_block(name: &str, decl: &BenchPackageDecl) -> Result<String> {
    if !valid_pkg_name(name) {
        bail!("invalid package name {name:?}");
    }
    let mut lines = vec![format!("package \"{}\" {{", lua_escape_string(name))];
    match decl {
        BenchPackageDecl::Local { path } => {
            if path.trim().is_empty() {
                bail!("package {name:?}: path cannot be empty");
            }
            lines.push(format!("  path = \"{}\",", lua_escape_string(path)));
        }
        BenchPackageDecl::Git {
            url,
            tag,
            rev,
            branch,
            subdir,
        } => {
            validate_git_url(url)?;
            if let Some(ref t) = tag {
                validate_git_ref("tag", t)?;
            }
            if let Some(ref b) = branch {
                validate_git_ref("branch", b)?;
            }
            let rev_norm = match rev {
                Some(ref r) => Some(validate_git_sha(r)?),
                None => None,
            };
            if branch.is_some() && (tag.is_some() || rev_norm.is_some()) {
                bail!("package {name:?}: cannot combine branch with tag or rev");
            }
            if let Some(ref sd) = subdir {
                let _ = safe_join_rel(Path::new("."), sd)?;
            }
            lines.push(format!("  git = \"{}\",", lua_escape_string(url)));
            if let Some(ref t) = tag {
                lines.push(format!("  tag = \"{}\",", lua_escape_string(t)));
            }
            if let Some(ref r) = rev_norm {
                lines.push(format!("  rev = \"{}\",", lua_escape_string(r)));
            }
            if let Some(ref b) = branch {
                lines.push(format!("  branch = \"{}\",", lua_escape_string(b)));
            }
            if let Some(ref sd) = subdir {
                lines.push(format!("  subdir = \"{}\",", lua_escape_string(sd)));
            }
        }
    }
    lines.push("}".into());
    Ok(lines.join("\n"))
}

fn is_lua_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn skip_ws_and_comments(bytes: &[u8], mut i: usize) -> usize {
    let n = bytes.len();
    loop {
        while i < n && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i + 1 < n && bytes[i] == b'-' && bytes[i + 1] == b'-' {
            if i + 3 < n && bytes[i + 2] == b'[' && bytes[i + 3] == b'[' {
                i += 4;
                while i + 1 < n && !(bytes[i] == b']' && bytes[i + 1] == b']') {
                    i += 1;
                }
                i = (i + 2).min(n);
            } else {
                i += 2;
                while i < n && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            continue;
        }
        break;
    }
    i
}

fn parse_lua_quoted_string(bytes: &[u8], start: usize) -> Option<(String, usize)> {
    let n = bytes.len();
    if start >= n || (bytes[start] != b'"' && bytes[start] != b'\'') {
        return None;
    }
    let quote = bytes[start];
    let mut i = start + 1;
    let mut val = String::new();
    while i < n {
        let b = bytes[i];
        if b == b'\\' && i + 1 < n {
            i += 1;
            match bytes[i] {
                b'n' => val.push('\n'),
                b'r' => val.push('\r'),
                b't' => val.push('\t'),
                other => val.push(other as char),
            }
            i += 1;
        } else if b == quote {
            return Some((val, i + 1));
        } else {
            val.push(b as char);
            i += 1;
        }
    }
    None
}

fn skip_lua_table(bytes: &[u8], start: usize) -> Option<usize> {
    let n = bytes.len();
    if start >= n || bytes[start] != b'{' {
        return None;
    }
    let mut depth = 0usize;
    let mut i = start;
    while i < n {
        if i + 1 < n && bytes[i] == b'-' && bytes[i + 1] == b'-' {
            i = skip_ws_and_comments(bytes, i);
            continue;
        }
        if bytes[i] == b'"' || bytes[i] == b'\'' {
            let (_, next) = parse_lua_quoted_string(bytes, i)?;
            i = next;
            continue;
        }
        if bytes[i] == b'{' {
            depth += 1;
        } else if bytes[i] == b'}' {
            depth -= 1;
            if depth == 0 {
                return Some(i + 1);
            }
        }
        i += 1;
    }
    None
}

fn find_package_block_spans(src: &str, target_name: &str) -> Vec<(usize, usize)> {
    let bytes = src.as_bytes();
    let n = bytes.len();
    let mut spans = Vec::new();
    let mut i = 0;
    while i < n {
        if i + 1 < n && bytes[i] == b'-' && bytes[i + 1] == b'-' {
            i = skip_ws_and_comments(bytes, i);
            continue;
        }
        if bytes[i] == b'"' || bytes[i] == b'\'' {
            if let Some((_, next)) = parse_lua_quoted_string(bytes, i) {
                i = next;
                continue;
            }
            break;
        }
        let prev_ok = i == 0 || !is_lua_ident_byte(bytes[i - 1]);
        if prev_ok
            && bytes[i..].starts_with(b"package")
            && (i + 7 == n || !is_lua_ident_byte(bytes[i + 7]))
        {
            let start = i;
            let mut j = skip_ws_and_comments(bytes, i + 7);
            let mut has_paren = false;
            if j < n && bytes[j] == b'(' {
                has_paren = true;
                j = skip_ws_and_comments(bytes, j + 1);
            }
            if let Some((pkg_name, after_str)) = parse_lua_quoted_string(bytes, j) {
                let mut k = skip_ws_and_comments(bytes, after_str);
                if has_paren && k < n && bytes[k] == b',' {
                    k = skip_ws_and_comments(bytes, k + 1);
                }
                if let Some(after_tbl) = skip_lua_table(bytes, k) {
                    let mut end = after_tbl;
                    if has_paren {
                        let m = skip_ws_and_comments(bytes, after_tbl);
                        if m < n && bytes[m] == b')' {
                            end = m + 1;
                        }
                    }
                    if pkg_name == target_name {
                        spans.push((start, end));
                    }
                    i = end;
                    continue;
                }
            }
        }
        i += 1;
    }
    spans
}

/// Read an optional `source { git_host = "..." }` base URL from `Benchfile`.
pub fn read_benchfile_git_host(project: &Path) -> Option<String> {
    let bf_path = safe_join_rel(project, "Benchfile").ok()?;
    let raw = read_regular_string(&bf_path, FILE_MAX).ok()?;
    let bf = eval_dsl(&raw, "Benchfile", &["source", "package"], &[]).ok()?;
    for d in bf["decls"].as_array().into_iter().flatten() {
        if d["word"].as_str() == Some("source") {
            if let Some(h) = d["body"]["git_host"].as_str() {
                let trimmed = h.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_string());
                }
            }
        }
    }
    None
}

/// Insert or replace `package "<name>" { ... }` in `<project>/Benchfile`, returning the previous file content
/// (`None` if `Benchfile` did not exist yet) so callers can roll back on install failure.
pub fn upsert_benchfile_package(
    project: &Path,
    name: &str,
    decl: &BenchPackageDecl,
) -> Result<Option<String>> {
    let project = fs::canonicalize(project)?;
    let bf_path = safe_join_rel(&project, "Benchfile")?;
    let prev = if bf_path.exists() {
        Some(read_regular_string(&bf_path, FILE_MAX)?)
    } else {
        None
    };
    let existing = prev.as_deref().unwrap_or("");
    let block = render_package_block(name, decl)?;

    let spans = find_package_block_spans(existing, name);
    let mut updated = if !spans.is_empty() {
        let mut out = String::with_capacity(existing.len() + block.len());
        let mut cursor = 0usize;
        for (idx, &(start, end)) in spans.iter().enumerate() {
            out.push_str(&existing[cursor..start]);
            if idx == 0 {
                out.push_str(&block);
            }
            cursor = end;
        }
        out.push_str(&existing[cursor..]);
        out
    } else if existing.trim().is_empty() {
        format!("{block}\n")
    } else {
        let mut out = existing.to_string();
        if !out.ends_with('\n') {
            out.push('\n');
        }
        if !out.ends_with("\n\n") {
            out.push('\n');
        }
        out.push_str(&block);
        out.push('\n');
        out
    };
    if !updated.ends_with('\n') {
        updated.push('\n');
    }

    // Verify the resulting Benchfile parses cleanly in the closed DSL VM before touching disk
    let _ = eval_dsl(&updated, "Benchfile", &["source", "package"], &[])?;

    let tmp = project.join(format!(
        ".Benchfile.{}.{}.tmp",
        std::process::id(),
        uuid::Uuid::now_v7()
    ));
    fs::write(&tmp, &updated)?;
    fs::rename(&tmp, &bf_path)?;
    Ok(prev)
}

fn scaffold_missing_generators(project: &Path, pkg_dir: &Path) -> Result<()> {
    let gens_dir = pkg_dir.join("generators");
    if !gens_dir.is_dir() {
        return Ok(());
    }
    let mut gen_entries: Vec<PathBuf> = fs::read_dir(&gens_dir)?
        .filter_map(|e| e.ok().map(|x| x.path()))
        .filter(|p| p.is_dir())
        .collect();
    gen_entries.sort();

    fn copy_tree_if_missing(src_root: &Path, cur: &Path, project: &Path) -> Result<()> {
        let mut entries: Vec<fs::DirEntry> = fs::read_dir(cur)?.filter_map(|e| e.ok()).collect();
        entries.sort_by_key(|e| e.file_name());
        for ent in entries {
            let p = ent.path();
            let ft = ent.file_type()?;
            if ft.is_symlink() {
                continue;
            }
            if ft.is_dir() {
                copy_tree_if_missing(src_root, &p, project)?;
            } else if ft.is_file() {
                let rel = p.strip_prefix(src_root)?;
                if rel.components().any(|c| {
                    matches!(
                        c,
                        std::path::Component::ParentDir | std::path::Component::RootDir
                    )
                }) {
                    continue;
                }
                let dst = project.join(rel);
                if !dst.exists() {
                    if let Some(parent) = dst.parent() {
                        fs::create_dir_all(parent)?;
                    }
                    fs::copy(&p, &dst)?;
                }
            }
        }
        Ok(())
    }

    for g in gen_entries {
        copy_tree_if_missing(&g, &g, project)?;
    }
    Ok(())
}

/// Resolve all explicit + transitive packages, statically verify everything, and optionally write `Benchfile.lock`.
pub fn install_or_validate(project: &Path, write: bool) -> Result<Vec<String>> {
    install_or_validate_with_cache(project, write, None)
}

/// Like `install_or_validate`, with an optional explicit Git package cache directory override.
pub fn install_or_validate_with_cache(
    project: &Path,
    write: bool,
    cache_root_override: Option<&Path>,
) -> Result<Vec<String>> {
    let project = fs::canonicalize(project)?;
    let bf_path = safe_join_rel(&project, "Benchfile")?;
    let raw_bf = read_regular_string(&bf_path, FILE_MAX)?;
    let bf = eval_dsl(&raw_bf, "Benchfile", &["source", "package"], &[])?;
    let cache_root = cache_root_override
        .map(PathBuf::from)
        .unwrap_or_else(bench_cache_root);

    let mut roots: Vec<PathBuf> = Vec::new();
    // (abs_folder, locked_source_json, is_transitive)
    let mut pkg_paths: BTreeMap<String, (PathBuf, Value, bool)> = BTreeMap::new();
    let mut queue: VecDeque<String> = VecDeque::new();

    for d in bf["decls"].as_array().into_iter().flatten() {
        match d["word"].as_str() {
            Some("source") => {
                if let Some(p) = d["body"]["path"].as_str() {
                    let pb = PathBuf::from(p);
                    roots.push(if pb.is_absolute() { pb } else { project.join(pb) });
                }
            }
            Some("package") => {
                let name = d["name"]
                    .as_str()
                    .ok_or_else(|| anyhow!("Benchfile: package needs a name"))?
                    .to_string();
                if !valid_pkg_name(&name) {
                    bail!("Benchfile: invalid package name {name:?}");
                }
                let body = &d["body"];
                let path_opt = opt_str_field(body, &name, "path")?;
                let git_opt = opt_str_field(body, &name, "git")?;
                match (path_opt, git_opt) {
                    (Some(_), Some(_)) => {
                        bail!("Benchfile: {name} cannot specify both path and git");
                    }
                    (None, None) => {
                        bail!("Benchfile: {name} needs path = ... or git = ...");
                    }
                    (Some(p), None) => {
                        let pb = PathBuf::from(&p);
                        let full = if pb.is_absolute() { pb } else { project.join(pb) };
                        if let Some(parent) = full.parent() {
                            if !roots.iter().any(|r| r == parent) {
                                roots.push(parent.to_path_buf());
                            }
                        }
                        pkg_paths.insert(name.clone(), (full, json!({ "path": p }), false));
                        queue.push_back(name);
                    }
                    (None, Some(git_url)) => {
                        let tag = opt_str_field(body, &name, "tag")?;
                        let rev = opt_str_field(body, &name, "rev")?;
                        let branch = opt_str_field(body, &name, "branch")?;
                        let subdir = opt_str_field(body, &name, "subdir")?;
                        let (full, source_val) = resolve_git_package(
                            &cache_root,
                            &name,
                            &git_url,
                            tag.as_deref(),
                            rev.as_deref(),
                            branch.as_deref(),
                            subdir.as_deref(),
                        )?;
                        pkg_paths.insert(name.clone(), (full, source_val, false));
                        queue.push_back(name);
                    }
                }
            }
            _ => {}
        }
    }

    let provided: HashMap<&str, &str> = HashMap::from([("organic-framework", "1.0.0")]);
    let mut specs: BTreeMap<String, Value> = BTreeMap::new();

    while let Some(name) = queue.pop_front() {
        if specs.contains_key(&name) { continue; }
        let (folder, _, _) = pkg_paths.get(&name).cloned().ok_or_else(|| anyhow!("missing package {name}"))?;
        let spec = read_spec(&folder, &name)?;
        for dep_val in spec["depends"].as_array().into_iter().flatten() {
            let req = dep_val.as_str().unwrap_or("").trim();
            let dep_name = req.split_whitespace().next().unwrap_or("");
            if dep_name.is_empty() || provided.contains_key(dep_name) || pkg_paths.contains_key(dep_name) {
                continue;
            }
            if !valid_pkg_name(dep_name) { bail!("{name}: invalid dependency name {dep_name:?}"); }
            for root in &roots {
                let cand = root.join(dep_name);
                if cand.join("Benchfile.spec").is_file() {
                    let stored = cand.display().to_string();
                    pkg_paths.insert(dep_name.to_string(), (cand, json!({ "path": stored }), true));
                    queue.push_back(dep_name.to_string());
                    break;
                }
            }
        }
        specs.insert(name, spec);
    }

    let mut edges: HashMap<String, Vec<String>> = HashMap::new();
    for (name, spec) in &specs {
        let mut deps_out = Vec::new();
        for dep_val in spec["depends"].as_array().into_iter().flatten() {
            let req = dep_val.as_str().unwrap_or("").trim();
            let mut it = req.splitn(2, char::is_whitespace);
            let dep = it.next().unwrap_or("");
            let constraint = it.next().unwrap_or("").trim();
            let ver = if let Some(pv) = provided.get(dep) {
                (*pv).to_string()
            } else if let Some(sp) = specs.get(dep) {
                deps_out.push(dep.to_string());
                sp["version"].as_str().unwrap_or("0.0.0").to_string()
            } else {
                bail!("{name}: missing dependency {dep:?}");
            };
            if !constraint.is_empty() && !satisfies(&ver, constraint)? {
                bail!("{name}: requires {req:?}, found {dep} {ver}");
            }
        }
        edges.insert(name.clone(), deps_out);
    }

    let mut state: HashMap<String, u8> = HashMap::new();
    let mut order = Vec::new();
    fn visit(n: &str, edges: &HashMap<String, Vec<String>>, state: &mut HashMap<String, u8>, order: &mut Vec<String>) -> Result<()> {
        match state.get(n).copied().unwrap_or(0) {
            2 => return Ok(()),
            1 => bail!("dependency cycle involving {n}"),
            _ => {}
        }
        state.insert(n.to_string(), 1);
        for d in edges.get(n).into_iter().flatten() { visit(d, edges, state, order)?; }
        state.insert(n.to_string(), 2);
        order.push(n.to_string());
        Ok(())
    }
    let names: Vec<String> = specs.keys().cloned().collect();
    for n in &names { visit(n, &edges, &mut state, &mut order)?; }

    // On `install` (write=true), copy any missing generator templates shipped by resolved packages
    // (never overwriting existing project files), so `bench add` / `bench install` work out of the box
    // for standalone packages that declare `expects` + `generators/`.
    if write {
        for name in &order {
            if let Some((folder, _, _)) = pkg_paths.get(name) {
                scaffold_missing_generators(&project, folder)?;
            }
        }
    }

    // Validate objects, method metadata, expects, settings, configs, and extensions even on `validate` (write=false)!
    let org_objects = parse_and_verify_objects(&project)?;
    let mut locked_pkgs = Map::new();
    let mut seen: HashSet<String> = HashSet::new();

    for name in &order {
        if !seen.insert(name.clone()) { continue; }
        let (folder, source_val, is_trans) = &pkg_paths[name];
        let spec = &specs[name];
        let files = walk_regular_files(folder)?;
        let digest = tree_digest(&files);
        let main_f = spec.get("main").and_then(|v| v.as_str()).unwrap_or("main.lua");
        let meta = extract_method_meta(folder, main_f)?;
        let ver_str = spec["version"].as_str().unwrap_or("1.0.0");

        // Verify `expects` against org app/objects/*.lua
        let mut pkg_objs = Map::new();
        for (obj_name, req_pts) in &meta.expects {
            let oval = org_objects.get(obj_name).ok_or_else(|| {
                anyhow!("{name} expects object {obj_name:?} in app/objects/{obj_name}.lua")
            })?;
            let flat_binds = oval
                .pointer(&format!("/binds/{name}"))
                .and_then(|v| v.as_object())
                .ok_or_else(|| anyhow!("{name}: object {obj_name:?} missing binds \"{name}\""))?;
            for pt in req_pts {
                if !flat_binds.contains_key(pt) {
                    bail!("{name}: object {obj_name:?} missing required bind {pt:?}");
                }
            }
            pkg_objs.insert(obj_name.clone(), json!({
                "file": oval["file"],
                "digest": oval["digest"],
                "fields": oval["fields"],
                "states": oval["states"],
                "transitions": oval["transitions"],
                "binds": flat_binds,
            }));
        }

        let mut entry = Map::new();
        entry.insert("version".into(), spec["version"].clone());
        entry.insert("source".into(), source_val.clone());
        entry.insert("digest".into(), Value::String(digest));
        entry.insert("files".into(), serde_json::to_value(&files)?);
        if *is_trans { entry.insert("transitive".into(), Value::Bool(true)); }
        if !spec["depends"].as_array().map(|a| a.is_empty()).unwrap_or(true) {
            entry.insert("depends".into(), spec["depends"].clone());
        }
        if !meta.subscriptions.is_empty() {
            entry.insert("subscriptions".into(), Value::Array(meta.subscriptions));
        }
        if !meta.commands.is_empty() {
            entry.insert("commands".into(), Value::Object(meta.commands));
        }
        if !pkg_objs.is_empty() {
            entry.insert("objects".into(), Value::Object(pkg_objs));
        }

        // Settings: validate keys against declared main.lua settings and merge defaults
        let mut merged_settings = meta.setting_defaults.clone();
        let set_rel = format!("config/settings/{name}.lua");
        let set_p = safe_join_rel(&project, &set_rel)?;
        let mut set_digest = None;
        if set_p.is_file() {
            let sraw = read_regular_string(&set_p, FILE_MAX)?;
            let sr = eval_dsl(&sraw, &set_rel, &[], &[])?;
            let got = sr["returned"]
                .as_object()
                .ok_or_else(|| anyhow!("{set_rel}: must return a Lua table of settings"))?;
            for (k, v) in got {
                if !meta.setting_names.contains(k) {
                    bail!("{set_rel}: unknown setting {k:?} for {name}");
                }
                let checked = if let Some((ty, vals)) = meta.setting_specs.get(k) {
                    validate_setting_value(&set_rel, k, v, ty, vals)?
                } else {
                    v.clone()
                };
                merged_settings.insert(k.clone(), checked);
            }
            set_digest = Some(file_digest(&set_p)?);
        }
        if set_digest.is_some() || !merged_settings.is_empty() {
            let mut sobj = Map::new();
            sobj.insert("values".into(), Value::Object(merged_settings));
            sobj.insert("durations".into(), json!(meta.setting_durations));
            if let Some(d) = set_digest {
                sobj.insert("file".into(), Value::String(set_rel));
                sobj.insert("digest".into(), Value::String(d));
            }
            entry.insert("settings".into(), Value::Object(sobj));
        }

        // Declared & present configs (preserve declaration order so first config is primary)
        if !meta.config_order.is_empty() {
            entry.insert("declared_configs".into(), json!(meta.config_order));
        } else if !meta.configs.is_empty() {
            let decl: Vec<String> = meta.configs.keys().cloned().collect();
            entry.insert("declared_configs".into(), json!(decl));
        }
        let mut locked_cfgs = Map::new();
        for (crel, required) in &meta.configs {
            let cp = safe_join_rel(&project, crel)?;
            if cp.is_file() {
                let craw = read_regular_string(&cp, FILE_MAX)?;
                let cr = eval_dsl(&craw, crel, &[], &[])?;
                locked_cfgs.insert(crel.clone(), json!({
                    "digest": file_digest(&cp)?,
                    "values": cr["returned"],
                }));
            } else if *required {
                bail!("{name}: required config file {crel} is missing");
            }
        }
        if !locked_cfgs.is_empty() {
            entry.insert("configs".into(), Value::Object(locked_cfgs));
        }

        // Declared webapps (static/SPA web bundles hosted by of-supervisor with locked SHA-256 verification)
        if !meta.webapps.is_empty() {
            entry.insert("webapps".into(), Value::Array(meta.webapps.clone()));
        }

        // Organization extensions/<name>/*.lua
        let hooks = read_pkg_extensions(&project, name, ver_str, &meta.extendable)?;
        if !hooks.is_empty() {
            entry.insert("hooks".into(), Value::Array(hooks));
        }

        locked_pkgs.insert(name.clone(), Value::Object(entry));
    }

    if !write {
        return Ok(order);
    }

    let doc = json!({ "lockfile": 1, "packages": locked_pkgs });
    let tmp = project.join(format!(".Benchfile.lock.{}.tmp", std::process::id()));
    fs::write(&tmp, serde_json::to_string_pretty(&doc)? + "\n")?;
    fs::rename(&tmp, project.join("Benchfile.lock"))?;
    Ok(order)
}

/// Unified lock drift checker: verifies package `files`, `settings`, `configs`, `declared_configs`, `objects`, `hooks`.
pub fn check_lock(project: &Path) -> Result<Vec<Value>> {
    let lock = read_lock(project)?;
    let mut drift = Vec::new();
    let Some(pkgs) = lock.as_object() else { return Ok(drift) };

    for (pkg, entry) in pkgs {
        // 1. Package source files (both modified/missing AND newly added untracked files!)
        match locked_package_dir(project, &lock, pkg) {
            Err(e) => {
                drift.push(json!({ "package": pkg, "file": "", "reason": e.to_string() }));
            }
            Ok(pkg_dir) => {
                let locked_files: BTreeMap<String, String> = entry
                    .get("files")
                    .and_then(|v| v.as_object())
                    .map(|m| m.iter().filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string()))).collect())
                    .unwrap_or_default();
                match walk_regular_files(&pkg_dir) {
                    Err(e) => {
                        drift.push(json!({ "package": pkg, "file": "", "reason": e.to_string() }));
                    }
                    Ok(now_files) => {
                        let mut all_keys: HashSet<&String> = locked_files.keys().collect();
                        all_keys.extend(now_files.keys());
                        let mut sorted_keys: Vec<&String> = all_keys.into_iter().collect();
                        sorted_keys.sort();
                        for rel in sorted_keys {
                            match (locked_files.get(rel), now_files.get(rel)) {
                                (Some(a), Some(b)) if a == b => {}
                                (None, Some(_)) => drift.push(json!({ "package": pkg, "file": rel, "reason": "untracked file added since install" })),
                                (Some(_), None) => drift.push(json!({ "package": pkg, "file": rel, "reason": "package file removed since install" })),
                                _ => drift.push(json!({ "package": pkg, "file": rel, "reason": "package file changed since install" })),
                            }
                        }
                    }
                }
            }
        }
        // 2. Settings (do not swallow symlink errors!)
        let s_rel = format!("config/settings/{pkg}.lua");
        let s_want = entry.pointer("/settings/digest").and_then(|v| v.as_str());
        match safe_join_rel(project, &s_rel) {
            Err(e) => drift.push(json!({ "package": pkg, "file": s_rel, "reason": e.to_string() })),
            Ok(sp) => {
                let s_have = if sp.exists() { file_digest(&sp).ok() } else { None };
                if s_have.as_deref() != s_want {
                    drift.push(json!({ "package": pkg, "file": s_rel, "reason": "changed since install" }));
                }
            }
        }
        // 3. Declared & locked configs
        let locked_cfgs = entry.get("configs").and_then(|v| v.as_object());
        let mut all_cfgs: HashSet<String> = locked_cfgs.map(|m| m.keys().cloned().collect()).unwrap_or_default();
        if let Some(arr) = entry.get("declared_configs").and_then(|v| v.as_array()) {
            for x in arr { if let Some(s) = x.as_str() { all_cfgs.insert(s.to_string()); } }
        }
        let mut sorted_cfgs: Vec<String> = all_cfgs.into_iter().collect();
        sorted_cfgs.sort();
        for rel in sorted_cfgs {
            let want = locked_cfgs.and_then(|m| m.get(&rel)).and_then(|v| v.get("digest")).and_then(|v| v.as_str());
            match safe_join_rel(project, &rel) {
                Err(e) => drift.push(json!({ "package": pkg, "file": rel, "reason": e.to_string() })),
                Ok(cp) => {
                    let have = if cp.exists() { file_digest(&cp).ok() } else { None };
                    if have.as_deref() != want {
                        drift.push(json!({ "package": pkg, "file": rel, "reason": "changed since install" }));
                    }
                }
            }
        }
        // 4. Objects
        if let Some(objs) = entry.get("objects").and_then(|v| v.as_object()) {
            for (_oname, o) in objs {
                if let (Some(rel), Some(want)) = (o.get("file").and_then(|v| v.as_str()), o.get("digest").and_then(|v| v.as_str())) {
                    match safe_join_rel(project, rel) {
                        Err(e) => drift.push(json!({ "package": pkg, "file": rel, "reason": e.to_string() })),
                        Ok(op) => {
                            let have = if op.exists() { file_digest(&op).ok().unwrap_or_default() } else { String::new() };
                            if have != want {
                                drift.push(json!({ "package": pkg, "file": rel, "reason": "changed since install" }));
                            }
                        }
                    }
                }
            }
        }
        // 5. Organization extensions (both modified AND newly added untracked .lua files!)
        let mut locked_exts: HashMap<String, String> = HashMap::new();
        if let Some(hooks) = entry.get("hooks").and_then(|v| v.as_array()) {
            for h in hooks {
                if let (Some(rel), Some(want)) = (h.get("file").and_then(|v| v.as_str()), h.get("digest").and_then(|v| v.as_str())) {
                    locked_exts.insert(rel.to_string(), want.to_string());
                }
            }
        }
        if let Ok(ext_dir) = safe_join_rel(project, &format!("extensions/{pkg}")) {
            if ext_dir.is_dir() {
                if let Ok(rd) = fs::read_dir(&ext_dir) {
                    for e in rd.flatten() {
                        let p = e.path();
                        if p.extension().and_then(|s| s.to_str()) == Some("lua") {
                            if let Ok(rel) = p.strip_prefix(project).map(|r| r.to_string_lossy().replace('\\', "/")) {
                                if !locked_exts.contains_key(&rel) {
                                    drift.push(json!({ "package": pkg, "file": rel, "reason": "untracked extension added since install" }));
                                }
                            }
                        }
                    }
                }
            }
        }
        for (rel, want) in locked_exts {
            match safe_join_rel(project, &rel) {
                Err(e) => drift.push(json!({ "package": pkg, "file": rel, "reason": e.to_string() })),
                Ok(ep) => {
                    let have = if ep.exists() { file_digest(&ep).ok().unwrap_or_default() } else { String::new() };
                    if have != want {
                        drift.push(json!({ "package": pkg, "file": rel, "reason": "extension changed since install" }));
                    }
                }
            }
        }
    }
    Ok(drift)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{collect_verified_lib_sources, eval_call};

    struct TestDir(PathBuf);

    impl TestDir {
        fn new(label: &str) -> Self {
            let p = std::env::temp_dir().join(format!(
                "of-bench-test-{label}-{}-{}",
                std::process::id(),
                uuid::Uuid::now_v7()
            ));
            fs::create_dir_all(&p).unwrap();
            Self(p)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn run_test_git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .env("SSH_AUTH_SOCK", "")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_AUTHOR_NAME", "Bench Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
            .env("GIT_COMMITTER_NAME", "Bench Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("git invocation");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// Create a local bare `file://` git repository with a valid Bench package and annotated tag `v0.1.0`.
    /// Returns `(bare_repo_path, file_url, commit_sha)`.
    fn make_bare_pkg_repo(base: &Path, pkg_name: &str, subdir: Option<&str>) -> (PathBuf, String, String) {
        let work = base.join(format!("work-{pkg_name}"));
        let bare = base.join(format!("{pkg_name}.git"));
        fs::create_dir_all(&work).unwrap();
        fs::create_dir_all(&bare).unwrap();
        run_test_git(&bare, &["init", "--bare", "-q"]);
        run_test_git(&work, &["init", "-q", "-b", "main"]);

        let pkg_root = match subdir {
            Some(sd) => work.join(sd),
            None => work.clone(),
        };
        fs::create_dir_all(pkg_root.join("lib")).unwrap();
        fs::write(
            pkg_root.join("Benchfile.spec"),
            format!(
                "package {{\n  name = \"{pkg_name}\",\n  version = \"0.1.0\",\n  main = \"main.lua\",\n}}\n"
            ),
        )
        .unwrap();
        fs::write(
            pkg_root.join("main.lua"),
            "-- test package manifest\n",
        )
        .unwrap();
        fs::write(
            pkg_root.join("lib/greet.lua"),
            "return { hello = function(who) return \"hi \" .. tostring(who) end }\n",
        )
        .unwrap();

        run_test_git(&work, &["add", "."]);
        run_test_git(&work, &["commit", "-q", "-m", "initial package"]);
        let sha = run_test_git(&work, &["rev-parse", "HEAD"]);
        run_test_git(&work, &["tag", "-a", "v0.1.0", "-m", "release v0.1.0"]);
        run_test_git(&work, &["push", "-q", bare.to_str().unwrap(), "main", "--tags"]);

        let canon_bare = fs::canonicalize(&bare).unwrap();
        let url = format!("file://{}", canon_bare.display());
        (canon_bare, url, sha)
    }

    #[test]
    fn git_tag_install_caches_seals_and_checks_offline() {
        let td = TestDir::new("git-tag");
        let (bare, url, expected_sha) = make_bare_pkg_repo(td.path(), "demo-pkg", None);
        let cache = td.path().join("cache");
        let proj = td.path().join("proj");
        fs::create_dir_all(&proj).unwrap();
        fs::write(
            proj.join("Benchfile"),
            format!("package \"demo-pkg\" {{\n  git = \"{url}\",\n  tag = \"v0.1.0\",\n}}\n"),
        )
        .unwrap();

        let order = install_or_validate_with_cache(&proj, true, Some(&cache)).unwrap();
        assert_eq!(order, vec!["demo-pkg"]);

        let lock = read_lock(&proj).unwrap();
        let src = &lock["demo-pkg"]["source"];
        assert_eq!(src["git"].as_str(), Some(url.as_str()));
        assert_eq!(src["rev"].as_str(), Some(expected_sha.as_str()));
        assert_eq!(src["tag"].as_str(), Some("v0.1.0"));
        let cached_path = PathBuf::from(src["path"].as_str().unwrap());
        assert!(cached_path.is_dir());
        assert!(!cached_path.join(".git").exists(), ".git must be stripped from cache");
        assert!(lock["demo-pkg"]["files"]["lib/greet.lua"].as_str().unwrap().starts_with("sha256:"));

        // Delete remote bare repo to prove check_lock + runtime call work 100% offline
        fs::remove_dir_all(&bare).unwrap();

        let drift = check_lock(&proj).unwrap();
        assert!(drift.is_empty(), "expected clean offline check, got: {drift:?}");

        let files = collect_verified_lib_sources(&proj, &lock, "demo-pkg", "lib").unwrap();
        let out = eval_call(
            files,
            "local g = require('lib.greet'); return { run = function(x) return g.hello(x) end }",
            "run",
            &[json!("world")],
        )
        .unwrap();
        assert_eq!(out, json!("hi world"));
    }

    #[test]
    fn git_cached_file_tamper_fails_check_lock() {
        let td = TestDir::new("git-tamper");
        let (_bare, url, _sha) = make_bare_pkg_repo(td.path(), "demo-pkg", None);
        let cache = td.path().join("cache");
        let proj = td.path().join("proj");
        fs::create_dir_all(&proj).unwrap();
        fs::write(
            proj.join("Benchfile"),
            format!("package \"demo-pkg\" {{\n  git = \"{url}\",\n  tag = \"v0.1.0\",\n}}\n"),
        )
        .unwrap();

        install_or_validate_with_cache(&proj, true, Some(&cache)).unwrap();
        let lock = read_lock(&proj).unwrap();
        let cached_path = PathBuf::from(lock["demo-pkg"]["source"]["path"].as_str().unwrap());

        // Tamper with a cached Lua file
        let target = cached_path.join("lib/greet.lua");
        let orig = fs::read_to_string(&target).unwrap();
        fs::write(&target, "return { hello = function() return 'pwned' end }\n").unwrap();

        let drift = check_lock(&proj).unwrap();
        assert!(!drift.is_empty(), "tampered cached file must fail check_lock");
        assert!(drift.iter().any(|d| d["file"].as_str() == Some("lib/greet.lua")));
        assert!(collect_verified_lib_sources(&proj, &lock, "demo-pkg", "lib").is_err());

        // Restore original content and add an untracked file
        fs::write(&target, orig).unwrap();
        assert!(check_lock(&proj).unwrap().is_empty());
        fs::write(cached_path.join("lib/extra.lua"), "return {}\n").unwrap();
        let drift2 = check_lock(&proj).unwrap();
        assert!(drift2.iter().any(|d| d["file"].as_str() == Some("lib/extra.lua")));
    }

    #[test]
    fn git_option_injection_url_and_refs_rejected() {
        let td = TestDir::new("git-inject");
        let cache = td.path().join("cache");
        let proj = td.path().join("proj");
        fs::create_dir_all(&proj).unwrap();
        let marker = td.path().join("should-not-exist");

        // Option injection in git URL
        fs::write(
            proj.join("Benchfile"),
            format!(
                "package \"bad-pkg\" {{\n  git = \"--upload-pack=touch {}\",\n  tag = \"v0.1.0\",\n}}\n",
                marker.display()
            ),
        )
        .unwrap();
        let err = install_or_validate_with_cache(&proj, true, Some(&cache)).unwrap_err();
        assert!(err.to_string().contains("leading '-'"), "unexpected err: {err}");
        assert!(!marker.exists(), "git option injection executed!");

        // ext:: transport must be refused
        assert!(validate_git_url("ext::sh -c id").is_err());

        // Leading '-' in tag / branch must be refused
        assert!(validate_git_ref("tag", "--all").is_err());
        assert!(validate_git_ref("branch", "-f").is_err());

        // Non-40-hex rev must be refused
        assert!(validate_git_sha("deadbeef").is_err());
        assert!(validate_git_sha("--upload-pack=foo").is_err());
    }

    #[test]
    fn git_pinned_rev_reinstall_uses_cache_offline() {
        let td = TestDir::new("git-rev");
        let (bare, url, sha) = make_bare_pkg_repo(td.path(), "pin-pkg", None);
        let cache = td.path().join("cache");
        let proj = td.path().join("proj");
        fs::create_dir_all(&proj).unwrap();
        fs::write(
            proj.join("Benchfile"),
            format!("package \"pin-pkg\" {{\n  git = \"{url}\",\n  rev = \"{sha}\",\n}}\n"),
        )
        .unwrap();

        install_or_validate_with_cache(&proj, true, Some(&cache)).unwrap();
        assert!(check_lock(&proj).unwrap().is_empty());

        // Delete the bare remote repo completely, then re-run bench install:
        // pinned 40-hex rev MUST hit cache 100% offline!
        fs::remove_dir_all(&bare).unwrap();
        let order = install_or_validate_with_cache(&proj, true, Some(&cache)).unwrap();
        assert_eq!(order, vec!["pin-pkg"]);
        assert!(check_lock(&proj).unwrap().is_empty());
    }

    #[test]
    fn git_subdir_install_and_lock_check() {
        let td = TestDir::new("git-subdir");
        let (_bare, url, sha) = make_bare_pkg_repo(td.path(), "sub-pkg", Some("pkgs/sub-pkg"));
        let cache = td.path().join("cache");
        let proj = td.path().join("proj");
        fs::create_dir_all(&proj).unwrap();
        fs::write(
            proj.join("Benchfile"),
            format!(
                "package \"sub-pkg\" {{\n  git = \"{url}\",\n  tag = \"v0.1.0\",\n  subdir = \"pkgs/sub-pkg\",\n}}\n"
            ),
        )
        .unwrap();

        install_or_validate_with_cache(&proj, true, Some(&cache)).unwrap();
        let lock = read_lock(&proj).unwrap();
        assert_eq!(lock["sub-pkg"]["source"]["rev"].as_str(), Some(sha.as_str()));
        assert_eq!(lock["sub-pkg"]["source"]["subdir"].as_str(), Some("pkgs/sub-pkg"));
        assert!(check_lock(&proj).unwrap().is_empty());
    }

    #[test]
    fn upsert_benchfile_package_creates_appends_and_replaces() {
        let td = TestDir::new("upsert");
        let proj = td.path();

        // 1. Creates new Benchfile
        let prev = upsert_benchfile_package(
            proj,
            "pkg-a",
            &BenchPackageDecl::Local {
                path: "../pkgs/pkg-a".into(),
            },
        )
        .unwrap();
        assert!(prev.is_none());

        // 2. Appends second package with git + tag
        let prev2 = upsert_benchfile_package(
            proj,
            "pkg-b",
            &BenchPackageDecl::Git {
                url: "https://example.org/org/pkg-b.git".into(),
                tag: Some("v0.1.0".into()),
                rev: None,
                branch: None,
                subdir: None,
            },
        )
        .unwrap();
        assert!(prev2.is_some());

        // 3. Replaces existing package block cleanly while keeping other entries
        upsert_benchfile_package(
            proj,
            "pkg-b",
            &BenchPackageDecl::Git {
                url: "https://example.org/org/pkg-b.git".into(),
                tag: Some("v0.2.0".into()),
                rev: None,
                branch: None,
                subdir: None,
            },
        )
        .unwrap();

        let content = fs::read_to_string(proj.join("Benchfile")).unwrap();
        assert!(content.contains("package \"pkg-a\""));
        assert!(content.contains("tag = \"v0.2.0\""));
        assert!(!content.contains("v0.1.0"));
        assert_eq!(content.matches("package \"pkg-b\"").count(), 1);
    }
}
