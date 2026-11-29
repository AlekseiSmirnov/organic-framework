//! Hardened closed Lua 5.4 runtime + JSON `Benchfile.lock` verifier for Organic Framework.
//!
//! Security properties (mirroring `bench/bin/bench_sandbox.lua`):
//! - Text-only Lua chunks (`ChunkMode::Text` + leading `0x1b` bytecode rejection).
//! - Strips `io`, `os`, `package`, `debug`, `dofile`, `loadfile`, `load`, `collectgarbage`,
//!   `string.dump`, `math.random`, `math.randomseed`, `getmetatable("")`, `%p` format, `__gc`/`__close`.
//! - Uncatchable instruction kill flag (`pcall` cannot escape budget breach) + 32 MiB Lua heap cap.
//! - Bounded Lua->JSON converter (depth <= 64, cycle detection, 8 MiB output cap).
//! - Strict package-scoped `require()` (no `/`, `\`, `..`, no cross-package escape, circular require error).
//! - Safe file I/O: rejects symlinks, FIFOs/devices, path traversal, and files > 1 MiB.

pub mod bench;
pub mod grants;
pub mod hooks;
pub mod sandbox;

use anyhow::{anyhow, bail, Context, Result};
use mlua::{ChunkMode, HookTriggers, Lua, StdLib, Table, Value, VmState};
use serde_json::{Map, Value as JsonValue};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

pub const DEFAULT_MAX_INSTRUCTIONS: u64 = 5_000_000;
pub const DEFAULT_MAX_MEMORY_BYTES: usize = 32 * 1024 * 1024;
pub const FILE_MAX: usize = 1024 * 1024;
pub const MAX_JSON_DEPTH: usize = 64;
pub const MAX_JSON_BYTES: usize = 8 * 1024 * 1024;

const HARDEN_LUA: &str = r#"
do
  local raw_getmt, raw_setmt, raw_rawset, raw_tostr = getmetatable, setmetatable, rawset, tostring
  local s_find, s_gsub, s_format = string.find, string.gsub, string.format
  local CLOSING = { __gc = true, __close = true }
  local guarded = raw_setmt({}, { __mode = "k" })
  local GUARD = {
    __metatable = false,
    __newindex = function(c, k, v)
      if CLOSING[k] then error("setmetatable: " .. tostring(k) .. " is not allowed", 2) end
      raw_rawset(c, k, v)
    end,
  }
  getmetatable = function(x)
    if type(x) == "string" then return nil end
    return raw_getmt(x)
  end
  setmetatable = function(t, mt)
    if type(mt) ~= "table" then return raw_setmt(t, mt) end
    local copy = {}
    for k, v in next, mt do
      if CLOSING[k] then error("setmetatable: __gc and __close are not allowed", 2) end
      copy[k] = v
    end
    raw_rawset(copy, "__metatable", false)
    raw_setmt(copy, GUARD)
    guarded[copy] = true
    return raw_setmt(t, copy)
  end
  rawset = function(t, k, v)
    if guarded[t] and CLOSING[k] then error("rawset: " .. tostring(k) .. " is not allowed", 2) end
    return raw_rawset(t, k, v)
  end
  tostring = function(v)
    local tv = type(v)
    if tv == "table" or tv == "function" or tv == "thread" or tv == "userdata" then
      return tv
    end
    return raw_tostr(v)
  end
  string.format = function(f, ...)
    local fs = tostring(f)
    if s_find((s_gsub(fs, "%%%%", "")), "%%[-+ #0]*%d*%.?%d*p") then
      error("string.format: %p is not allowed", 2)
    end
    return s_format(fs, ...)
  end
  string.dump = nil
end
"#;

/// Validate a Bench package name (`[a-z][a-z0-9_-]{0,63}`).
pub fn valid_pkg_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes.len() > 64 || !bytes[0].is_ascii_lowercase() {
        return false;
    }
    bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_' || *b == b'-')
}

/// Safely join a relative path inside `root`, rejecting leading `/`, `\`, `..`, and symlinks.
pub fn safe_join_rel(root: &Path, rel: &str) -> Result<PathBuf> {
    if rel.is_empty() || rel.starts_with('/') || rel.contains('\\') || rel.contains('\0') {
        bail!("invalid relative path: {rel:?}");
    }
    let mut out = root.to_path_buf();
    for comp in Path::new(rel).components() {
        match comp {
            Component::Normal(seg) => {
                out.push(seg);
                if let Ok(meta) = fs::symlink_metadata(&out) {
                    if meta.file_type().is_symlink() {
                        bail!("symlink not allowed at {}", out.display());
                    }
                }
            }
            Component::CurDir => {}
            _ => bail!("path traversal rejected in {rel:?}"),
        }
    }
    Ok(out)
}

/// Read a regular, non-symlink file capped at `limit` bytes (refuses FIFOs, devices, symlinks).
pub fn read_regular_bytes(path: &Path, limit: usize) -> Result<Vec<u8>> {
    let meta = fs::symlink_metadata(path).with_context(|| format!("stat {}", path.display()))?;
    if meta.file_type().is_symlink() {
        bail!("symlink refused: {}", path.display());
    }
    if !meta.file_type().is_file() {
        bail!("not a regular file: {}", path.display());
    }
    if meta.len() as usize > limit {
        bail!("{} exceeds {} byte cap", path.display(), limit);
    }
    let f = fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut buf = Vec::with_capacity((meta.len() as usize).min(limit));
    f.take((limit + 1) as u64).read_to_end(&mut buf)?;
    if buf.len() > limit {
        bail!("{} exceeds {} byte cap", path.display(), limit);
    }
    Ok(buf)
}

pub fn read_regular_string(path: &Path, limit: usize) -> Result<String> {
    let bytes = read_regular_bytes(path, limit)?;
    String::from_utf8(bytes).with_context(|| format!("non-UTF-8 file: {}", path.display()))
}

/// Compute `"sha256:<hex>"`; when `check_exec` is true, prefixes executable files with `b"executable\0"`
/// to match `bench/bin/bench.py`'s `folder_files` hashing 100%.
pub fn file_digest_with_mode(path: &Path, check_exec: bool) -> Result<String> {
    let bytes = read_regular_bytes(path, FILE_MAX)?;
    let mut hasher = Sha256::new();
    #[cfg(unix)]
    if check_exec {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::symlink_metadata(path)?.permissions().mode();
        if mode & 0o111 != 0 {
            hasher.update(b"executable\0");
        }
    }
    #[cfg(not(unix))]
    let _ = check_exec;
    hasher.update(&bytes);
    Ok(format!("sha256:{}", hex::encode(hasher.finalize())))
}

pub fn file_digest(path: &Path) -> Result<String> {
    file_digest_with_mode(path, false)
}

/// Read canonical JSON `Benchfile.lock` (`{"lockfile": 1, "packages": {...}}`) and return `packages`.
pub fn read_lock(project: &Path) -> Result<JsonValue> {
    let p = safe_join_rel(project, "Benchfile.lock")?;
    let raw = read_regular_string(&p, MAX_JSON_BYTES)
        .with_context(|| format!("{} missing; run `of-rs bench install`", p.display()))?;
    let doc: JsonValue =
        serde_json::from_str(&raw).with_context(|| format!("parsing JSON {}", p.display()))?;
    if doc.get("lockfile").and_then(|v| v.as_i64()) != Some(1) {
        bail!("{}: expected lockfile version 1", p.display());
    }
    doc.get("packages")
        .cloned()
        .ok_or_else(|| anyhow!("{}: missing packages object", p.display()))
}

/// Find the installed package declaring `command "<verb>"` in `Benchfile.lock`.
pub fn find_command(lock: &JsonValue, verb: &str) -> Result<(String, String)> {
    if let Some(pkgs) = lock.as_object() {
        for (pkg, entry) in pkgs {
            if let Some(target) = entry
                .pointer(&format!("/commands/{verb}/target"))
                .and_then(|v| v.as_str())
            {
                return Ok((pkg.clone(), target.to_string()));
            }
        }
    }
    bail!("no installed package provides command \"{verb}\"")
}

/// Verify SHA-256 of settings + declared/locked `configs` for a single package entry.
pub fn verify_entry_settings_and_configs(
    project: &Path,
    pkg_name: &str,
    entry: &JsonValue,
) -> Result<(Map<String, JsonValue>, Option<JsonValue>)> {
    if !valid_pkg_name(pkg_name) {
        bail!("invalid package name: {pkg_name:?}");
    }
    // 1. Settings file digest
    let s_rel = format!("config/settings/{pkg_name}.lua");
    let s_path = safe_join_rel(project, &s_rel)?;
    let s_want = entry.pointer("/settings/digest").and_then(|v| v.as_str());
    let s_have = if s_path.exists() { Some(file_digest(&s_path)?) } else { None };
    if s_have.as_deref() != s_want {
        bail!("{s_rel} changed since install (run `of-rs bench install`)");
    }

    // 2. Declared & locked config files
    let mut out = Map::new();
    let mut primary = None;
    let locked_cfgs = entry.get("configs").and_then(|v| v.as_object());
    let mut decl_order: Vec<String> = Vec::new();
    if let Some(decl) = entry.get("declared_configs").and_then(|v| v.as_array()) {
        for v in decl {
            if let Some(s) = v.as_str() {
                if !decl_order.iter().any(|x| x == s) {
                    decl_order.push(s.to_string());
                }
            }
        }
    }
    let mut all_rels: Vec<String> = locked_cfgs
        .map(|m| m.keys().cloned().collect())
        .unwrap_or_default();
    for s in &decl_order {
        if !all_rels.iter().any(|x| x == s) {
            all_rels.push(s.clone());
        }
    }
    all_rels.sort();

    for rel in all_rels {
        let cp = safe_join_rel(project, &rel)?;
        let cwant = locked_cfgs
            .and_then(|m| m.get(&rel))
            .and_then(|v| v.get("digest"))
            .and_then(|v| v.as_str());
        let chave = if cp.exists() { Some(file_digest(&cp)?) } else { None };
        if chave.as_deref() != cwant {
            bail!("{rel} changed since install (run `of-rs bench install`)");
        }
        if let Some(meta) = locked_cfgs.and_then(|m| m.get(&rel)) {
            let vals = meta
                .get("values")
                .cloned()
                .unwrap_or_else(|| JsonValue::Object(Default::default()));
            out.insert(rel, vals);
        }
    }
    for rel in &decl_order {
        if let Some(vals) = out.get(rel) {
            primary = Some(vals.clone());
            break;
        }
    }
    if primary.is_none() {
        primary = out.values().next().cloned();
    }
    Ok((out, primary))
}

/// Resolve an installed package's local path from `Benchfile.lock`.
pub fn locked_package_dir(project: &Path, lock: &JsonValue, pkg: &str) -> Result<PathBuf> {
    if !valid_pkg_name(pkg) {
        bail!("invalid package name: {pkg:?}");
    }
    let entry = lock
        .get(pkg)
        .ok_or_else(|| anyhow!("package \"{pkg}\" is not in Benchfile.lock"))?;
    if let Some(p) = entry.pointer("/source/path").and_then(|v| v.as_str()) {
        let pb = PathBuf::from(p);
        return Ok(if pb.is_absolute() { pb } else { project.join(pb) });
    }
    Ok(project.join(".bench").join("packages").join(pkg))
}

/// Collect `lib/**/*.lua` from a package directory, verifying EVERY file's SHA-256 against `Benchfile.lock`!
pub fn collect_verified_lib_sources(
    project: &Path,
    lock: &JsonValue,
    pkg: &str,
    prefix: &str,
) -> Result<BTreeMap<String, String>> {
    let pkg_dir = locked_package_dir(project, lock, pkg)?;
    let locked_files = lock
        .get(pkg)
        .and_then(|e| e.get("files"))
        .and_then(|v| v.as_object())
        .ok_or_else(|| anyhow!("{pkg}: missing locked files map in Benchfile.lock"))?;
    let mut out = BTreeMap::new();
    let lib_dir = pkg_dir.join("lib");
    if !lib_dir.is_dir() {
        return Ok(out);
    }
    fn walk(
        pkg: &str,
        pkg_dir: &Path,
        lib_dir: &Path,
        dir: &Path,
        prefix: &str,
        locked: &Map<String, JsonValue>,
        out: &mut BTreeMap<String, String>,
    ) -> Result<()> {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            let meta = fs::symlink_metadata(&path)?;
            if meta.file_type().is_symlink() {
                bail!("{pkg}: symlink refused at {}", path.display());
            }
            if meta.is_dir() {
                walk(pkg, pkg_dir, lib_dir, &path, prefix, locked, out)?;
            } else if meta.is_file() && path.extension().and_then(|s| s.to_str()) == Some("lua") {
                let rel_pkg = path.strip_prefix(pkg_dir)?.to_string_lossy().replace('\\', "/");
                let want = locked
                    .get(&rel_pkg)
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| anyhow!("{pkg}/{rel_pkg}: untracked file not in Benchfile.lock"))?;
                let have = file_digest_with_mode(&path, true)?;
                if have != want {
                    bail!("{pkg}/{rel_pkg}: digest mismatch vs Benchfile.lock (tampered or drifted)");
                }
                let rel_lib = path.strip_prefix(lib_dir)?.to_string_lossy().replace('\\', "/");
                let key = if prefix.is_empty() { rel_lib } else { format!("{prefix}/{rel_lib}") };
                out.insert(key, read_regular_string(&path, FILE_MAX)?);
            }
        }
        Ok(())
    }
    walk(pkg, &pkg_dir, &lib_dir, &lib_dir, prefix, locked_files, &mut out)?;
    Ok(out)
}

fn pkg_prefix(path: &str) -> Option<String> {
    let rest = path.strip_prefix("pkgs/")?;
    let (pkg, _) = rest.split_once('/')?;
    Some(format!("pkgs/{pkg}"))
}

fn reject_bytecode(src: &str, name: &str) -> Result<()> {
    if src.as_bytes().first() == Some(&0x1b) {
        bail!("{name}: binary Lua bytecode is refused");
    }
    Ok(())
}

/// Create a hardened closed Lua 5.4 VM with memory/instruction budgets and strict scoped `require()`.
pub fn new_closed_vm(
    files: BTreeMap<String, String>,
    max_instructions: u64,
    max_memory: usize,
) -> Result<(Lua, Arc<AtomicBool>)> {
    let libs = StdLib::TABLE | StdLib::STRING | StdLib::MATH | StdLib::UTF8 | StdLib::COROUTINE;
    let lua = Lua::new_with(libs, mlua::LuaOptions::default())?;
    lua.set_memory_limit(max_memory)?;

    let globals = lua.globals();
    for bad in ["io", "os", "package", "debug", "dofile", "loadfile", "load", "collectgarbage"] {
        globals.set(bad, Value::Nil)?;
    }
    if let Ok(math) = globals.get::<Table>("math") {
        math.set("random", Value::Nil)?;
        math.set("randomseed", Value::Nil)?;
    }

    // Apply metatable/tostring/format/string.dump hardening before user code runs
    lua.load(HARDEN_LUA)
        .set_name("=_harden.lua")
        .set_mode(ChunkMode::Text)
        .exec()?;

    // Uncatchable instruction budget hook (`killed` flag prevents pcall escape)
    let counter = Arc::new(AtomicU64::new(0));
    let killed = Arc::new(AtomicBool::new(false));
    let counter_hook = Arc::clone(&counter);
    let killed_hook = Arc::clone(&killed);
    lua.set_hook(
        HookTriggers::new().every_nth_instruction(1000),
        move |_lua, _debug| {
            if killed_hook.load(Ordering::Relaxed) {
                return Err(mlua::Error::RuntimeError(
                    "bench-sandbox: VM killed (instruction limit exceeded)".into(),
                ));
            }
            let n = counter_hook.fetch_add(1000, Ordering::Relaxed) + 1000;
            if n > max_instructions {
                killed_hook.store(true, Ordering::Relaxed);
                Err(mlua::Error::RuntimeError(format!(
                    "bench-sandbox: instruction limit ({max_instructions}) exceeded"
                )))
            } else {
                Ok(VmState::Continue)
            }
        },
    );

    let loaded = lua.create_table()?;
    let files_arc = Arc::new(files);
    let loaded_ref = loaded.clone();
    let pkg_stack: Arc<Mutex<Vec<Option<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let require_frozen = Arc::new(AtomicBool::new(false));
    let req_frozen_check = Arc::clone(&require_frozen);

    let req_fn = lua.create_function(move |lua, name: String| {
        if req_frozen_check.load(Ordering::Relaxed) {
            return Err(mlua::Error::RuntimeError(
                "require: frozen after package load".into(),
            ));
        }
        if name.is_empty()
            || name.contains("..")
            || name.contains('/')
            || name.contains('\\')
            || name.starts_with('.')
            || name.ends_with('.')
        {
            return Err(mlua::Error::RuntimeError(format!(
                "require: invalid module name \"{name}\""
            )));
        }
        let base_path = format!("{}.lua", name.replace('.', "/"));
        let cur_pkg = pkg_stack.lock().unwrap().last().cloned().flatten();
        // Strict isolation: inside a `pkgs/<name>` module, ONLY modules under `pkgs/<name>/` are visible!
        let path = if let Some(ref cp) = cur_pkg {
            format!("{cp}/{base_path}")
        } else {
            base_path.clone()
        };

        let src = files_arc
            .get(&path)
            .ok_or_else(|| mlua::Error::RuntimeError(format!("require: no {base_path} in package")))?;
        if src.as_bytes().first() == Some(&0x1b) {
            return Err(mlua::Error::RuntimeError(format!("{path}: binary bytecode refused")));
        }

        if let Ok(existing) = loaded_ref.get::<Value>(path.as_str()) {
            match existing {
                Value::Nil => {}
                Value::Boolean(false) => {
                    return Err(mlua::Error::RuntimeError(format!(
                        "require: circular dependency on \"{name}\""
                    )));
                }
                other => return Ok(other),
            }
        }
        loaded_ref.set(path.as_str(), Value::Boolean(false))?;
        let next_pkg = pkg_prefix(&path).or(cur_pkg);
        pkg_stack.lock().unwrap().push(next_pkg);
        let eval_res = lua
            .load(src.as_str())
            .set_name(format!("={path}"))
            .set_mode(ChunkMode::Text)
            .eval::<Value>();
        pkg_stack.lock().unwrap().pop();

        let val = eval_res?;
        let stored = if matches!(val, Value::Nil) { Value::Boolean(true) } else { val };
        loaded_ref.set(path.as_str(), stored.clone())?;
        Ok(stored)
    })?;
    globals.set("require", req_fn)?;
    let freeze_flag = Arc::clone(&require_frozen);
    let freeze_fn = lua.create_function(move |lua, ()| {
        freeze_flag.store(true, Ordering::Relaxed);
        lua.globals().set("require", Value::Nil)?;
        lua.globals().set("__freeze_require", Value::Nil)?;
        Ok(())
    })?;
    globals.set("__freeze_require", freeze_fn)?;

    Ok((lua, killed))
}

/// Bounded Lua -> JSON converter (depth <= 64, cycle detection, 8 MiB budget).
pub fn lua_to_json_bounded(val: &Value) -> Result<JsonValue> {
    let mut seen: HashSet<usize> = HashSet::new();
    let mut bytes: usize = 0;
    fn conv(v: &Value, depth: usize, seen: &mut HashSet<usize>, bytes: &mut usize) -> Result<JsonValue> {
        if depth > MAX_JSON_DEPTH {
            bail!("result nested deeper than {MAX_JSON_DEPTH}");
        }
        if *bytes > MAX_JSON_BYTES {
            bail!("result exceeds {MAX_JSON_BYTES} bytes");
        }
        match v {
            Value::Nil => { *bytes += 4; Ok(JsonValue::Null) }
            Value::Boolean(b) => { *bytes += 5; Ok(JsonValue::Bool(*b)) }
            Value::Integer(i) => { *bytes += 20; Ok(JsonValue::from(*i)) }
            Value::Number(f) => {
                if !f.is_finite() { bail!("non-finite number in Lua result"); }
                *bytes += 24;
                Ok(JsonValue::from(*f))
            }
            Value::String(s) => {
                let st = s.to_str()?.to_string();
                *bytes += st.len() + 2;
                if *bytes > MAX_JSON_BYTES { bail!("result exceeds {MAX_JSON_BYTES} bytes"); }
                Ok(JsonValue::String(st))
            }
            Value::Table(t) => {
                let ptr = t.to_pointer() as usize;
                if !seen.insert(ptr) {
                    bail!("cyclic table cannot leave Lua sandbox");
                }
                let mut is_arr = true;
                let mut max_idx: i64 = 0;
                let mut count: usize = 0;
                for pair in t.clone().pairs::<Value, Value>() {
                    let (k, _) = pair?;
                    count += 1;
                    match k {
                        Value::Integer(i) if i >= 1 => { if i > max_idx { max_idx = i; } }
                        _ => { is_arr = false; }
                    }
                }
                let out = if is_arr && count > 0 && max_idx as usize == count {
                    let mut arr = Vec::with_capacity(count);
                    for i in 1..=count {
                        let item: Value = t.raw_get(i)?;
                        arr.push(conv(&item, depth + 1, seen, bytes)?);
                    }
                    JsonValue::Array(arr)
                } else {
                    let mut map = Map::new();
                    for pair in t.clone().pairs::<Value, Value>() {
                        let (k, val) = pair?;
                        let ks = match k {
                            Value::String(s) => s.to_str()?.to_string(),
                            Value::Integer(i) => i.to_string(),
                            _ => bail!("table key must be string or integer"),
                        };
                        *bytes += ks.len() + 4;
                        map.insert(ks, conv(&val, depth + 1, seen, bytes)?);
                    }
                    JsonValue::Object(map)
                };
                seen.remove(&ptr);
                Ok(out)
            }
            Value::LightUserData(ud) if ud.0.is_null() => Ok(JsonValue::Null),
            other => bail!("unsupported value type {:?} cannot leave Lua sandbox", other.type_name()),
        }
    }
    conv(val, 0, &mut seen, &mut bytes)
}

/// Convert JSON into Lua values without injecting `mlua::NULL` lightuserdata.
/// JSON `null` becomes Lua `nil` (omitted in tables) so Lua truthiness checks and round-trips work.
pub fn json_to_lua_value(lua: &Lua, val: &JsonValue) -> Result<Value> {
    fn conv(lua: &Lua, val: &JsonValue, depth: usize) -> Result<Value> {
        if depth > MAX_JSON_DEPTH {
            bail!("json_to_lua_value: nesting depth exceeds {MAX_JSON_DEPTH}");
        }
        match val {
            JsonValue::Null => Ok(Value::Nil),
            JsonValue::Bool(b) => Ok(Value::Boolean(*b)),
            JsonValue::Number(n) => {
                if let Some(i) = n.as_i64() {
                    Ok(Value::Integer(i))
                } else if let Some(u) = n.as_u64() {
                    if u <= i64::MAX as u64 {
                        Ok(Value::Integer(u as i64))
                    } else {
                        Ok(Value::Number(u as f64))
                    }
                } else {
                    let f = n.as_f64().unwrap_or(0.0);
                    if !f.is_finite() {
                        Ok(Value::Nil)
                    } else {
                        Ok(Value::Number(f))
                    }
                }
            }
            JsonValue::String(s) => Ok(Value::String(lua.create_string(s.as_bytes())?)),
            JsonValue::Array(arr) => {
                let t = lua.create_table_with_capacity(arr.len(), 0)?;
                for (i, item) in arr.iter().enumerate() {
                    let lv = conv(lua, item, depth + 1)?;
                    if !matches!(lv, Value::Nil) {
                        t.raw_set(i + 1, lv)?;
                    }
                }
                Ok(Value::Table(t))
            }
            JsonValue::Object(map) => {
                let t = lua.create_table_with_capacity(0, map.len())?;
                for (k, v) in map {
                    if !v.is_null() {
                        let lv = conv(lua, v, depth + 1)?;
                        t.raw_set(k.as_str(), lv)?;
                    }
                }
                Ok(Value::Table(t))
            }
        }
    }
    conv(lua, val, 0)
}

/// Normalize known list-typed keys where Lua empty table `{}` became JSON `{}` -> `[]`.
pub fn normalize_empty_arrays(val: &mut JsonValue) {
    const ARRAY_KEYS: &[&str] = &[
        "warnings", "records", "inject", "args", "allow_egress", "denyRead", "denyWrite",
        "allowedDomains", "allowUnixSockets", "findings", "missing", "actions", "skipped",
        "cards", "panels", "unset_if_nested", "hook_events", "argv", "never_auto_move",
        "deny_read", "deny_write", "command_rules", "deny_commands", "options", "tags", "values",
        "grants", "asks", "groups", "who", "ask_ids", "stale", "dead_end", "escalation_due",
        "positions", "answers", "protected_paths", "deny_endpoints",
    ];
    match val {
        JsonValue::Object(map) => {
            for (k, v) in map.iter_mut() {
                let is_list_key = ARRAY_KEYS.contains(&k.as_str())
                    || k.ends_with("_domains")
                    || k.ends_with("_paths")
                    || k.ends_with("_endpoints");
                if is_list_key {
                    if let JsonValue::Object(inner) = v {
                        if inner.is_empty() {
                            *v = JsonValue::Array(vec![]);
                            continue;
                        }
                    }
                }
                normalize_empty_arrays(v);
            }
        }
        JsonValue::Array(arr) => {
            for item in arr.iter_mut() {
                normalize_empty_arrays(item);
            }
        }
        _ => {}
    }
}

/// Read machine-local `~/.config/of/host.lua` inside a closed Lua VM.
pub fn read_host_lua(path: &Path) -> Result<JsonValue> {
    let raw = read_regular_string(path, FILE_MAX)?;
    let r = bench::eval_dsl(&raw, "host.lua", &[], &[])?;
    Ok(r.get("returned").cloned().unwrap_or_else(|| JsonValue::Object(Default::default())))
}

/// Evaluate a Lua entrypoint returning a table of functions and invoke `fn_name` with JSON args.
pub fn eval_call(
    files: BTreeMap<String, String>,
    entry_src: &str,
    fn_name: &str,
    args: &[JsonValue],
) -> Result<JsonValue> {
    reject_bytecode(entry_src, "_entry.lua")?;
    let (lua, killed) = new_closed_vm(files, DEFAULT_MAX_INSTRUCTIONS, DEFAULT_MAX_MEMORY_BYTES)?;
    let module: Table = lua
        .load(entry_src)
        .set_name("=_entry.lua")
        .set_mode(ChunkMode::Text)
        .eval()?;
    let func: mlua::Function = module.get(fn_name)?;
    let mut lua_args = Vec::with_capacity(args.len());
    for a in args {
        lua_args.push(json_to_lua_value(&lua, a)?);
    }
    let result: Value = func.call(mlua::MultiValue::from_vec(lua_args))?;
    if killed.load(Ordering::Relaxed) {
        bail!("bench-sandbox: instruction limit exceeded");
    }
    let mut json = lua_to_json_bounded(&result)?;
    normalize_empty_arrays(&mut json);
    Ok(json)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closed_vm_blocks_os_io_bytecode_gc_and_isolates_packages() {
        let mut files = BTreeMap::new();
        files.insert("pkgs/p1/lib/helper.lua".into(), "return { val = function() return 10 end }".into());
        files.insert("pkgs/p1/lib/mod.lua".into(), "local h = require 'lib.helper'; return { run = function() return h.val() end }".into());
        files.insert("pkgs/p2/lib/helper.lua".into(), "return { val = function() return 20 end }".into());
        files.insert("pkgs/p2/lib/mod.lua".into(), "local h = require 'lib.helper'; return { run = function() return h.val() end }".into());
        let entry = r#"
            local m1 = require "pkgs.p1.lib.mod"
            local m2 = require "pkgs.p2.lib.mod"
            local ok_gc = pcall(function() setmetatable({}, { __gc = function() end }) end)
            return {
              run = function()
                return {
                  sum = m1.run() + m2.run(),
                  has_os = (os ~= nil),
                  has_io = (io ~= nil),
                  has_dump = (string.dump ~= nil),
                  str_meta = (getmetatable("") ~= nil),
                  gc_allowed = ok_gc,
                  warnings = {},
                }
              end
            }
        "#;
        let out = eval_call(files, entry, "run", &[]).unwrap();
        assert_eq!(out["sum"], 30);
        assert_eq!(out["has_os"], false);
        assert_eq!(out["has_io"], false);
        assert_eq!(out["has_dump"], false);
        assert_eq!(out["str_meta"], false);
        assert_eq!(out["gc_allowed"], false);
        assert_eq!(out["warnings"], JsonValue::Array(vec![]));

        // Binary bytecode must be rejected
        assert!(eval_call(BTreeMap::new(), "\x1bLuaQ", "run", &[]).is_err());
    }

    #[test]
    fn json_nulls_become_lua_nil_and_round_trip_cleanly() {
        let entry = r#"
            return {
              echo = function(x)
                return {
                  rejected_is_nil = (x.rejected == nil),
                  nested_is_nil = (x.nested.a == nil),
                  kept = x.nested.b,
                  copy = x,
                  asks = {},
                  protected_paths = {},
                }
              end
            }
        "#;
        let input = serde_json::json!({
            "rejected": null,
            "nested": { "a": null, "b": "ok" },
            "arr": [1, null, 3]
        });
        let out = eval_call(BTreeMap::new(), entry, "echo", &[input]).unwrap();
        assert_eq!(out["rejected_is_nil"], true);
        assert_eq!(out["nested_is_nil"], true);
        assert_eq!(out["kept"], "ok");
        assert_eq!(out["asks"], JsonValue::Array(vec![]));
        assert_eq!(out["protected_paths"], JsonValue::Array(vec![]));
    }

    #[test]
    fn declared_config_order_preserves_primary_and_exposes_secondary_configs() {
        let dir = std::env::temp_dir().join(format!("of-multi-cfg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("cfg")).unwrap();
        std::fs::write(dir.join("cfg/z_primary.lua"), "return { role = \"primary\" }\n").unwrap();
        std::fs::write(dir.join("cfg/a_secondary.lua"), "return { role = \"secondary\" }\n").unwrap();
        let zd = file_digest(&dir.join("cfg/z_primary.lua")).unwrap();
        let ad = file_digest(&dir.join("cfg/a_secondary.lua")).unwrap();
        let entry = serde_json::json!({
            "declared_configs": ["cfg/z_primary.lua", "cfg/a_secondary.lua"],
            "configs": {
                "cfg/a_secondary.lua": { "digest": ad, "values": { "role": "secondary" } },
                "cfg/z_primary.lua": { "digest": zd, "values": { "role": "primary" } }
            }
        });
        let (cfgs, primary) = verify_entry_settings_and_configs(&dir, "pkg_demo", &entry).unwrap();
        assert_eq!(primary.unwrap()["role"], "primary");
        assert_eq!(cfgs["cfg/a_secondary.lua"]["role"], "secondary");
        assert_eq!(cfgs["cfg/z_primary.lua"]["role"], "primary");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
