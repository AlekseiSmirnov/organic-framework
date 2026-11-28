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
use anyhow::{anyhow, bail, Result};
use mlua::ChunkMode;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};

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

/// Resolve all explicit + transitive packages, statically verify everything, and optionally write `Benchfile.lock`.
pub fn install_or_validate(project: &Path, write: bool) -> Result<Vec<String>> {
    let project = fs::canonicalize(project)?;
    let bf_path = safe_join_rel(&project, "Benchfile")?;
    let raw_bf = read_regular_string(&bf_path, FILE_MAX)?;
    let bf = eval_dsl(&raw_bf, "Benchfile", &["source", "package"], &[])?;

    let mut roots: Vec<PathBuf> = Vec::new();
    // (abs_folder, stored_source_path, is_transitive)
    let mut pkg_paths: BTreeMap<String, (PathBuf, String, bool)> = BTreeMap::new();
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
                let name = d["name"].as_str().ok_or_else(|| anyhow!("Benchfile: package needs a name"))?.to_string();
                if !valid_pkg_name(&name) { bail!("Benchfile: invalid package name {name:?}"); }
                let p = d["body"]["path"].as_str().ok_or_else(|| anyhow!("Benchfile: {name} needs path = ..."))?;
                let pb = PathBuf::from(p);
                let full = if pb.is_absolute() { pb } else { project.join(pb) };
                if let Some(parent) = full.parent() {
                    if !roots.iter().any(|r| r == parent) { roots.push(parent.to_path_buf()); }
                }
                pkg_paths.insert(name.clone(), (full, p.to_string(), false));
                queue.push_back(name);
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
                    pkg_paths.insert(dep_name.to_string(), (cand, stored, true));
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

    // Validate objects, method metadata, expects, settings, configs, and extensions even on `validate` (write=false)!
    let org_objects = parse_and_verify_objects(&project)?;
    let mut locked_pkgs = Map::new();
    let mut seen: HashSet<String> = HashSet::new();

    for name in &order {
        if !seen.insert(name.clone()) { continue; }
        let (folder, stored_path, is_trans) = &pkg_paths[name];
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
        entry.insert("source".into(), json!({ "path": stored_path }));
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

        // Declared & present configs
        if !meta.configs.is_empty() {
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
                let now_files = walk_regular_files(&pkg_dir).unwrap_or_default();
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
