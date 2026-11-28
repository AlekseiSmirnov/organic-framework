//! Zero-opinion native Rust bootstrap, machine enrollment, and generic session lifecycle executor
//! (`of-rs init --apply`, `of-rs enroll`, `of-rs spawn`, `of-rs carry`, `of-rs resume-command`).
//!
//! All harness/terminal/domain policy lives in locked pure-Lua Bench packages; Rust only:
//! - discovers root packages and copies their generator templates (`init`),
//! - manages Ed25519 machine identity & `ship.yaml` (`enroll`),
//! - invokes package-declared lifecycle planners (`lifecycle_spawn`, `lifecycle_carry`,
//!   `lifecycle_resume`), writes rendered configs/profiles atomically, and re-locks `Benchfile.lock`.

use crate::relay::CoordHttpClient;
use anyhow::{anyhow, Context, Result};
use of_lua_core::{bench as of_bench, collect_verified_lib_sources, eval_call, find_command, read_lock};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

const STATIC_INVOKE_LUA: &str = r#"
return {
  invoke = function(mod_path, fn_name, args)
    local m = require(mod_path)
    local fn = type(m) == "table" and m[fn_name] or nil
    if type(fn) ~= "function" then
      error("no function " .. tostring(mod_path) .. "." .. tostring(fn_name))
    end
    return fn(table.unpack(args or {}))
  end,
}
"#;

pub struct InitScaffoldOpts {
    pub project: PathBuf,
    pub org: String,
    pub packages_dir: PathBuf,
    pub from_yaml: Option<PathBuf>,
    pub register: bool,
    pub force: bool,
    pub config_dir: Option<PathBuf>,
}

pub struct EnrollOpts {
    pub server_url: String,
    pub org: Option<String>,
    pub tenant: String,
    pub config_dir: Option<PathBuf>,
    pub state_dir: Option<PathBuf>,
    pub verify: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum LifecycleMode {
    Spawn,
    Carry,
    Resume,
}

pub struct LifecycleOpts {
    pub mode: LifecycleMode,
    pub project: PathBuf,
    pub position: String,
    pub runtime: Option<String>,
    pub session: Option<String>,
    pub account: Option<String>,
    pub cwd: Option<PathBuf>,
    pub pane: Option<String>,
    pub model: Option<String>,
    pub terminal: Option<String>,
    pub terminal_bin: Option<String>,
    pub state_dir: Option<PathBuf>,
    pub apply: bool,
    pub exec: bool,
    pub json_out: bool,
}

fn home_dir() -> PathBuf {
    PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| "/tmp".into()))
}

fn default_config_dir() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        if !xdg.trim().is_empty() {
            return PathBuf::from(xdg).join("of");
        }
    }
    home_dir().join(".config").join("of")
}

fn default_state_dir() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_STATE_HOME") {
        if !xdg.trim().is_empty() {
            return PathBuf::from(xdg).join("of");
        }
    }
    home_dir().join(".local").join("state").join("of")
}

fn expand_tilde(path: &str) -> PathBuf {
    if path == "~" {
        return home_dir();
    }
    if let Some(rest) = path.strip_prefix("~/") {
        return home_dir().join(rest);
    }
    PathBuf::from(path)
}

fn atomic_write_mode(path: &Path, content: &[u8], mode: u32) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    fs::write(&tmp, content)?;
    fs::set_permissions(&tmp, fs::Permissions::from_mode(mode))?;
    fs::rename(&tmp, path)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// YAML -> clean deterministic Lua serializer (for `of-rs init --from-yaml`)
// ---------------------------------------------------------------------------

fn is_lua_ident(s: &str) -> bool {
    const RESERVED: &[&str] = &[
        "and", "break", "do", "else", "elseif", "end", "false", "for", "function", "goto", "if",
        "in", "local", "nil", "not", "or", "repeat", "return", "then", "true", "until", "while",
    ];
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return false;
    }
    if !chars.all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return false;
    }
    !RESERVED.contains(&s)
}

fn lua_escape_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

pub fn render_json_as_lua(v: &Value, depth: usize) -> String {
    let indent = "  ".repeat(depth);
    let child = "  ".repeat(depth + 1);
    match v {
        Value::Null => "nil".into(),
        Value::Bool(b) => if *b { "true" } else { "false" }.into(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => lua_escape_str(s),
        Value::Array(arr) => {
            if arr.is_empty() {
                return "{}".into();
            }
            let short = arr.len() <= 6
                && arr.iter().all(|x| match x {
                    Value::String(s) => s.len() <= 40 && !s.contains('\n'),
                    Value::Number(_) | Value::Bool(_) => true,
                    _ => false,
                });
            if short {
                let parts: Vec<String> = arr.iter().map(|x| render_json_as_lua(x, depth + 1)).collect();
                return format!("{{ {} }}", parts.join(", "));
            }
            let mut lines = vec!["{".to_string()];
            for item in arr {
                lines.push(format!("{child}{},", render_json_as_lua(item, depth + 1)));
            }
            lines.push(format!("{indent}}}"));
            lines.join("\n")
        }
        Value::Object(map) => {
            if map.is_empty() {
                return "{}".into();
            }
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let mut lines = vec!["{".to_string()];
            for k in keys {
                let val = &map[k];
                if val.is_null() {
                    continue;
                }
                let lhs = if is_lua_ident(k) {
                    k.clone()
                } else {
                    format!("[{}]", lua_escape_str(k))
                };
                lines.push(format!("{child}{lhs} = {},", render_json_as_lua(val, depth + 1)));
            }
            lines.push(format!("{indent}}}"));
            lines.join("\n")
        }
    }
}

pub fn yaml_to_org_lua(yaml_text: &str) -> Result<String> {
    let yv: serde_yaml::Value = serde_yaml::from_str(yaml_text).context("parsing registry YAML")?;
    let jv: Value = serde_json::to_value(yv).context("converting registry YAML to JSON")?;
    Ok(format!(
        "-- config/organization.lua\n\
         -- Organization structure, systems, units, positions, works, goals and credentials.\n\
         -- Evaluated inside Bench's closed Lua reader.\n\n\
         return {}\n",
        render_json_as_lua(&jv, 0)
    ))
}

// ---------------------------------------------------------------------------
// Package DAG root discovery + generator copier (zero hardcoded package names)
// ---------------------------------------------------------------------------

struct DiscoveredPkg {
    name: String,
    dir: PathBuf,
    deps: Vec<String>,
}

fn parse_spec_name_and_deps(spec_text: &str) -> Option<(String, Vec<String>)> {
    // Only consider Benchfile.spec files declaring a `package { ... }` block.
    if !spec_text.contains("package") {
        return None;
    }
    let mut name = None;
    let mut deps = Vec::new();
    let mut in_deps = false;
    for raw in spec_text.lines() {
        let line = raw.trim();
        if line.starts_with("--") {
            continue;
        }
        if name.is_none() && line.starts_with("name") {
            if let Some((_, rhs)) = line.split_once('=') {
                if let Some(first_q) = rhs.find('"') {
                    let rest = &rhs[first_q + 1..];
                    if let Some(end_q) = rest.find('"') {
                        name = Some(rest[..end_q].to_string());
                    }
                }
            }
        }
        if line.starts_with("depends") && line.contains('{') {
            in_deps = true;
        }
        if in_deps {
            let mut rest = line;
            while let Some(q1) = rest.find('"') {
                let after = &rest[q1 + 1..];
                let Some(q2) = after.find('"') else { break };
                let token = &after[..q2];
                if let Some(dep_name) = token.split_whitespace().next() {
                    if !dep_name.is_empty() {
                        deps.push(dep_name.to_string());
                    }
                }
                rest = &after[q2 + 1..];
            }
            if line.contains('}') {
                in_deps = false;
            }
        }
    }
    name.map(|n| (n, deps))
}

fn discover_packages(packages_dir: &Path) -> Result<Vec<DiscoveredPkg>> {
    let mut out = Vec::new();
    let rd = fs::read_dir(packages_dir)
        .with_context(|| format!("reading packages dir {}", packages_dir.display()))?;
    for entry in rd.flatten() {
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        let spec_path = dir.join("Benchfile.spec");
        if !spec_path.is_file() {
            continue;
        }
        let text = fs::read_to_string(&spec_path)?;
        if let Some((name, deps)) = parse_spec_name_and_deps(&text) {
            out.push(DiscoveredPkg {
                name,
                dir: fs::canonicalize(&dir).unwrap_or(dir),
                deps,
            });
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

fn copy_dir_generators(pkg_dir: &Path, project: &Path, force: bool, copied: &mut Vec<String>) -> Result<()> {
    let gen_root = pkg_dir.join("generators");
    if !gen_root.is_dir() {
        return Ok(());
    }
    for entry in fs::read_dir(&gen_root)? {
        let entry = entry?;
        let p = entry.path();
        if p.is_file() && p.extension().and_then(|s| s.to_str()) == Some("lua") {
            let fname = entry.file_name();
            let dst = project.join("config").join(&fname);
            if force || !dst.exists() {
                if let Some(parent) = dst.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::copy(&p, &dst)?;
                copied.push(format!("config/{}", fname.to_string_lossy()));
            }
        } else if p.is_dir() {
            copy_tree_relative(&p, &p, project, force, copied)?;
        }
    }
    Ok(())
}

fn copy_tree_relative(
    base: &Path,
    cur: &Path,
    project: &Path,
    force: bool,
    copied: &mut Vec<String>,
) -> Result<()> {
    for entry in fs::read_dir(cur)? {
        let entry = entry?;
        let p = entry.path();
        if p.is_dir() {
            copy_tree_relative(base, &p, project, force, copied)?;
        } else if p.is_file() {
            let rel = p.strip_prefix(base)?;
            let dst = project.join(rel);
            if force || !dst.exists() {
                if let Some(parent) = dst.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::copy(&p, &dst)?;
                copied.push(rel.display().to_string());
            }
        }
    }
    Ok(())
}

fn register_in_orgs_yaml(config_dir: &Path, org: &str, project: &Path) -> Result<()> {
    let orgs_path = config_dir.join("orgs.yaml");
    let mut doc: Value = if orgs_path.is_file() {
        let raw = fs::read_to_string(&orgs_path)?;
        let yv: serde_yaml::Value = serde_yaml::from_str(&raw).unwrap_or(serde_yaml::Value::Null);
        serde_json::to_value(yv).unwrap_or_else(|_| json!({ "orgs": [] }))
    } else {
        json!({ "orgs": [] })
    };
    if !doc.is_object() {
        doc = json!({ "orgs": [] });
    }
    let arr = doc
        .as_object_mut()
        .unwrap()
        .entry("orgs")
        .or_insert_with(|| Value::Array(vec![]))
        .as_array_mut()
        .ok_or_else(|| anyhow!("orgs.yaml: orgs is not a list"))?;
    let canon = fs::canonicalize(project).unwrap_or_else(|_| project.to_path_buf());
    let path_str = canon.display().to_string();
    let mut updated = false;
    for item in arr.iter_mut() {
        if item.get("name").and_then(|v| v.as_str()) == Some(org) {
            if let Some(obj) = item.as_object_mut() {
                obj.insert("path".into(), Value::String(path_str.clone()));
                obj.insert("implementation".into(), Value::String("v2".into()));
            }
            updated = true;
            break;
        }
    }
    if !updated {
        arr.push(json!({
            "name": org,
            "path": path_str,
            "implementation": "v2",
        }));
    }
    let rendered = serde_yaml::to_string(&doc)?;
    atomic_write_mode(&orgs_path, rendered.as_bytes(), 0o600)?;
    Ok(())
}

pub fn run_init_scaffold(opts: InitScaffoldOpts) -> Result<Value> {
    fs::create_dir_all(&opts.project)
        .with_context(|| format!("creating project dir {}", opts.project.display()))?;
    let project = fs::canonicalize(&opts.project).unwrap_or(opts.project.clone());
    let pkgs = discover_packages(&opts.packages_dir)?;
    if pkgs.is_empty() {
        return Err(anyhow!(
            "no Benchfile.spec packages found in {}",
            opts.packages_dir.display()
        ));
    }

    // Root packages: declared in packages_dir and not depended on by any other package there.
    let mut depended: BTreeSet<String> = BTreeSet::new();
    for p in &pkgs {
        for d in &p.deps {
            depended.insert(d.clone());
        }
    }
    let roots: Vec<&DiscoveredPkg> = pkgs.iter().filter(|p| !depended.contains(&p.name)).collect();
    let selected: Vec<&DiscoveredPkg> = if roots.is_empty() {
        pkgs.iter().collect()
    } else {
        roots
    };

    // 1. Write Benchfile if missing or --force
    let benchfile_path = project.join("Benchfile");
    let mut wrote_benchfile = false;
    if opts.force || !benchfile_path.exists() {
        let mut bf = String::from("-- Benchfile (generated by `of-rs init --apply`)\n");
        for p in &selected {
            bf.push_str(&format!(
                "package \"{}\" {{ path = \"{}\" }}\n",
                p.name,
                p.dir.display()
            ));
        }
        atomic_write_mode(&benchfile_path, bf.as_bytes(), 0o644)?;
        wrote_benchfile = true;
    }

    // 2. Copy generators from all discovered packages
    let mut copied = Vec::new();
    for p in &pkgs {
        copy_dir_generators(&p.dir, &project, opts.force, &mut copied)?;
    }

    // 3. Populate config/organization.lua: prefer --from-yaml or existing registry/positions.yaml,
    //    else personalize the starter template with the organization name.
    let org_lua_path = project.join("config").join("organization.lua");
    let yaml_src = opts.from_yaml.clone().or_else(|| {
        let legacy = project.join("registry").join("positions.yaml");
        if legacy.is_file() {
            Some(legacy)
        } else {
            None
        }
    });
    let mut converted_from_yaml = false;
    if let Some(yp) = yaml_src {
        let raw = fs::read_to_string(&yp)
            .with_context(|| format!("reading YAML registry {}", yp.display()))?;
        let rendered = yaml_to_org_lua(&raw)?;
        atomic_write_mode(&org_lua_path, rendered.as_bytes(), 0o644)?;
        converted_from_yaml = true;
    } else if org_lua_path.is_file() {
        let raw = fs::read_to_string(&org_lua_path)?;
        if raw.contains("\"my-org\"") {
            let slug = opts
                .org
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '_' })
                .collect::<String>();
            let keeper = format!("{slug}_org");
            let patched = raw
                .replace("\"my-org\"", &format!("\"{}\"", opts.org))
                .replace("\"org_architect\"", &format!("\"{keeper}\""));
            atomic_write_mode(&org_lua_path, patched.as_bytes(), 0o644)?;
        }
    }

    // 4. Install & verify Benchfile.lock
    let locked_order = of_bench::install_or_validate(&project, true)?;
    let drift = of_bench::check_lock(&project)?;
    if !drift.is_empty() {
        return Err(anyhow!(
            "freshly locked project reported {} drift item(s)",
            drift.len()
        ));
    }

    // 5. Optional registration in ~/.config/of/orgs.yaml
    if opts.register {
        let cfg_dir = opts.config_dir.unwrap_or_else(default_config_dir);
        register_in_orgs_yaml(&cfg_dir, &opts.org, &project)?;
    }

    Ok(json!({
        "ok": true,
        "org": opts.org,
        "project": project.display().to_string(),
        "wrote_benchfile": wrote_benchfile,
        "root_packages": selected.iter().map(|p| p.name.clone()).collect::<Vec<_>>(),
        "locked_packages": locked_order,
        "copied_templates": copied,
        "converted_from_yaml": converted_from_yaml,
        "registered": opts.register,
    }))
}

// ---------------------------------------------------------------------------
// Native Rust `of-rs enroll` (Ed25519 machine identity + ship.yaml + auth check)
// ---------------------------------------------------------------------------

fn ensure_machine_id(state_dir: &Path) -> Result<String> {
    let p = state_dir.join("machine-id");
    if let Ok(raw) = fs::read_to_string(&p) {
        let s = raw.trim().to_string();
        if !s.is_empty() {
            return Ok(s);
        }
    }
    let id = uuid::Uuid::now_v7().to_string();
    atomic_write_mode(&p, format!("{id}\n").as_bytes(), 0o600)?;
    Ok(id)
}

fn ensure_machine_keypair(config_dir: &Path) -> Result<(PathBuf, String, bool)> {
    fs::create_dir_all(config_dir)?;
    let priv_path = config_dir.join("machine_ed25519");
    let pub_path = config_dir.join("machine_ed25519.pub");
    let mut created = false;
    if !priv_path.is_file() {
        let status = Command::new("/usr/bin/ssh-keygen")
            .env("SSH_AUTH_SOCK", "")
            .env("OF_AUTOMATION", "1")
            .args(["-q", "-t", "ed25519", "-N", "", "-C", "of-machine", "-f"])
            .arg(&priv_path)
            .status()
            .context("running ssh-keygen for machine identity")?;
        if !status.success() {
            return Err(anyhow!("ssh-keygen failed with status {status}"));
        }
        fs::set_permissions(&priv_path, fs::Permissions::from_mode(0o600))?;
        created = true;
    }
    let pubkey = fs::read_to_string(&pub_path)
        .with_context(|| format!("reading public key {}", pub_path.display()))?
        .trim()
        .to_string();
    Ok((priv_path, pubkey, created))
}

pub async fn run_enroll(opts: EnrollOpts) -> Result<Value> {
    let config_dir = opts.config_dir.unwrap_or_else(default_config_dir);
    let state_dir = opts.state_dir.unwrap_or_else(default_state_dir);
    fs::create_dir_all(&config_dir)?;
    fs::create_dir_all(&state_dir)?;

    let machine_id = ensure_machine_id(&state_dir)?;
    let (key_path, pubkey, created_key) = ensure_machine_keypair(&config_dir)?;

    // Merge into ship.yaml
    let ship_path = config_dir.join("ship.yaml");
    let mut doc: Value = if ship_path.is_file() {
        let raw = fs::read_to_string(&ship_path)?;
        let yv: serde_yaml::Value = serde_yaml::from_str(&raw).unwrap_or(serde_yaml::Value::Null);
        serde_json::to_value(yv).unwrap_or_else(|_| json!({}))
    } else {
        json!({})
    };
    if !doc.is_object() {
        doc = json!({});
    }
    let obj = doc.as_object_mut().unwrap();
    let url = opts.server_url.trim_end_matches('/').to_string();
    obj.insert("server_url".into(), Value::String(url.clone()));
    obj.insert("tenant".into(), Value::String(opts.tenant.clone()));
    if let Some(ref org) = opts.org {
        let orgs_map = obj
            .entry("orgs")
            .or_insert_with(|| json!({}))
            .as_object_mut()
            .ok_or_else(|| anyhow!("ship.yaml: orgs must be a mapping"))?;
        orgs_map.insert(org.clone(), Value::String(url.clone()));
    }
    let rendered = serde_yaml::to_string(&doc)?;
    atomic_write_mode(&ship_path, rendered.as_bytes(), 0o600)?;

    // Optional live authentication & /v1/health verification
    let (verified, verify_detail) = if opts.verify {
        let client = CoordHttpClient::new(url.clone(), config_dir.clone(), state_dir.clone(), machine_id.clone());
        match client.authed("GET", "/v1/health", None, 10).await {
            Ok((st, body)) if st == 200 => (true, json!({ "status": st, "health": body })),
            Ok((st, body)) => (false, json!({ "status": st, "error": body })),
            Err(e) => (false, json!({ "error": e.to_string() })),
        }
    } else {
        (false, json!({ "skipped": true }))
    };

    Ok(json!({
        "ok": !opts.verify || verified,
        "machine_id": machine_id,
        "key_path": key_path.display().to_string(),
        "created_key": created_key,
        "public_key": pubkey,
        "ship_yaml": ship_path.display().to_string(),
        "server_url": url,
        "org": opts.org,
        "verified": verified,
        "verify_detail": verify_detail,
    }))
}

// ---------------------------------------------------------------------------
// Generic Lua-dispatched lifecycle executor (`spawn`, `carry`, `resume-command`)
// ---------------------------------------------------------------------------

fn read_locked_config(lock: &Value, rel_path: &str) -> Option<Value> {
    let pkgs = lock.as_object()?;
    for entry in pkgs.values() {
        if let Some(val) = entry
            .get("configs")
            .and_then(|c| c.get(rel_path))
            .and_then(|item| item.get("values"))
        {
            return Some(val.clone());
        }
    }
    None
}

fn collect_position_door_urls(state_dir: &Path, position: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let doors_dir = state_dir.join("doors");
    let Ok(rd) = fs::read_dir(&doors_dir) else {
        return out;
    };
    for entry in rd.flatten() {
        let dpath = entry.path();
        if !dpath.is_dir() {
            continue;
        }
        let door_name = entry.file_name().to_string_lossy().to_string();
        let url_file = dpath.join(format!("{position}.url"));
        if let Ok(raw) = fs::read_to_string(&url_file) {
            let url = raw.trim().to_string();
            if !url.is_empty() {
                out.insert(door_name, url);
            }
        }
    }
    out
}

fn sync_legacy_positions_yaml(project: &Path, position: &str, holder: &Value) -> Result<bool> {
    let yaml_path = project.join("registry").join("positions.yaml");
    if !yaml_path.is_file() {
        return Ok(false);
    }
    let raw = fs::read_to_string(&yaml_path)?;
    let mut doc: serde_yaml::Value = serde_yaml::from_str(&raw)?;
    let Some(positions) = doc
        .as_mapping_mut()
        .and_then(|m| m.get_mut(serde_yaml::Value::String("positions".into())))
        .and_then(|v| v.as_sequence_mut())
    else {
        return Ok(false);
    };
    let holder_yaml: serde_yaml::Value = serde_json::from_value(holder.clone())?;
    for item in positions.iter_mut() {
        let is_match = item
            .as_mapping()
            .and_then(|m| m.get(serde_yaml::Value::String("name".into())))
            .and_then(|v| v.as_str())
            == Some(position);
        if is_match {
            if let Some(m) = item.as_mapping_mut() {
                m.insert(serde_yaml::Value::String("holder".into()), holder_yaml);
                let out = serde_yaml::to_string(&doc)?;
                atomic_write_mode(&yaml_path, out.as_bytes(), 0o644)?;
                return Ok(true);
            }
        }
    }
    Ok(false)
}

pub fn run_lifecycle(opts: LifecycleOpts) -> Result<Value> {
    let project = fs::canonicalize(&opts.project).unwrap_or(opts.project.clone());
    let lock = read_lock(&project)?;
    let verb = match opts.mode {
        LifecycleMode::Spawn => "lifecycle_spawn",
        LifecycleMode::Carry => "lifecycle_carry",
        LifecycleMode::Resume => "lifecycle_resume",
    };
    let (pkg, target) = find_command(&lock, verb)?;
    let (module, function) = target
        .split_once(':')
        .ok_or_else(|| anyhow!("invalid command target {target:?}"))?;

    let org_cfg = read_locked_config(&lock, "config/organization.lua")
        .ok_or_else(|| anyhow!("config/organization.lua missing from Benchfile.lock"))?;
    let adapters_cfg = read_locked_config(&lock, "config/adapters.lua").unwrap_or_else(|| json!({}));
    let settings = lock
        .pointer(&format!("/{pkg}/settings/values"))
        .cloned()
        .unwrap_or_else(|| json!({}));

    let state_dir = opts.state_dir.unwrap_or_else(default_state_dir);
    let brief_path = project.join("registry").join("briefs").join(format!("{}.md", opts.position));
    let brief_text = fs::read_to_string(&brief_path).ok();
    let door_urls = collect_position_door_urls(&state_dir, &opts.position);

    let seq_ns = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos().to_string())
        .unwrap_or_else(|_| "1".into());

    let ctx = json!({
        "org": org_cfg,
        "org_name": org_cfg.get("organization").and_then(|v| v.as_str()).unwrap_or("org"),
        "adapters": adapters_cfg,
        "position": opts.position,
        "runtime": opts.runtime,
        "session": opts.session,
        "account": opts.account,
        "cwd": opts.cwd.as_ref().map(|p| p.display().to_string()),
        "pane": opts.pane,
        "model": opts.model,
        "terminal": opts.terminal,
        "terminal_bin": opts.terminal_bin,
        "project_dir": project.display().to_string(),
        "brief_text": brief_text,
        "mcp_doors": door_urls,
        "seq_ns": seq_ns,
    });

    let files = collect_verified_lib_sources(&project, &lock, &pkg, "lib")?;
    let plan = eval_call(
        files,
        STATIC_INVOKE_LUA,
        "invoke",
        &[
            Value::String(module.to_string()),
            Value::String(function.to_string()),
            Value::Array(vec![ctx, settings]),
        ],
    )?;

    if plan.get("ok").and_then(|v| v.as_bool()) != Some(true) {
        let msg = plan
            .get("error")
            .and_then(|v| v.as_str())
            .unwrap_or("lifecycle planner rejected request");
        return Err(anyhow!("{msg}"));
    }

    let mut applied_files = Vec::new();
    let mut synced_legacy_yaml = false;
    let mut relocked = false;

    if opts.apply && opts.mode != LifecycleMode::Resume {
        // 1. Write updated config/organization.lua
        if let Some(org_lua) = plan.get("updated_org_lua").and_then(|v| v.as_str()) {
            let dst = project.join("config").join("organization.lua");
            atomic_write_mode(&dst, org_lua.as_bytes(), 0o644)?;
            applied_files.push(dst.display().to_string());
        }
        // 2. Keep legacy registry/positions.yaml in sync if present
        if let Some(holder) = plan.get("updated_holder") {
            synced_legacy_yaml = sync_legacy_positions_yaml(&project, &opts.position, holder)?;
        }
        // 3. Write declarative profile files (0600)
        if let Some(writes) = plan.get("profile_writes").and_then(|v| v.as_array()) {
            for w in writes {
                if let (Some(p_str), Some(content)) = (
                    w.get("path").and_then(|v| v.as_str()),
                    w.get("content").and_then(|v| v.as_str()),
                ) {
                    let mode = w.get("mode").and_then(|v| v.as_u64()).unwrap_or(0o600) as u32;
                    let dst = expand_tilde(p_str);
                    atomic_write_mode(&dst, content.as_bytes(), mode)?;
                    applied_files.push(dst.display().to_string());
                }
            }
        }
        // 4. Re-lock Benchfile.lock automatically so zero lock_drift occurs
        let _ = of_bench::install_or_validate(&project, true)?;
        relocked = true;
    }

    if opts.exec && opts.mode != LifecycleMode::Resume {
        if let Some(bind_argv) = plan.get("terminal_bind_argv").and_then(|v| v.as_array()) {
            let args: Vec<String> = bind_argv
                .iter()
                .filter_map(|x| x.as_str().map(|s| s.to_string()))
                .collect();
            if let Some((prog, rest)) = args.split_first() {
                let _ = Command::new(prog)
                    .args(rest)
                    .env("SSH_AUTH_SOCK", "")
                    .status();
            }
        }
        if let Some(launch_argv) = plan.get("launch_argv").and_then(|v| v.as_array()) {
            let args: Vec<String> = launch_argv
                .iter()
                .filter_map(|x| x.as_str().map(|s| s.to_string()))
                .collect();
            if let Some((prog, rest)) = args.split_first() {
                let mut cmd = Command::new(prog);
                cmd.args(rest);
                if let Some(cwd_s) = plan.get("cwd").and_then(|v| v.as_str()) {
                    cmd.current_dir(expand_tilde(cwd_s));
                }
                if let Some(env_map) = plan.get("env").and_then(|v| v.as_object()) {
                    for (k, v) in env_map {
                        if let Some(vs) = v.as_str() {
                            let val = if vs.starts_with("~/") {
                                expand_tilde(vs).display().to_string()
                            } else {
                                vs.to_string()
                            };
                            cmd.env(k, val);
                        }
                    }
                }
                let status = cmd.status().with_context(|| format!("executing {prog}"))?;
                if !status.success() {
                    return Err(anyhow!("{prog} exited with {status}"));
                }
            }
        }
    }

    Ok(json!({
        "ok": true,
        "mode": plan.get("mode"),
        "position": plan.get("position"),
        "runtime": plan.get("runtime"),
        "session": plan.get("session"),
        "cwd": plan.get("cwd"),
        "launch_shell": plan.get("launch_shell"),
        "launch_argv": plan.get("launch_argv"),
        "terminal_bind_argv": plan.get("terminal_bind_argv"),
        "applied": opts.apply,
        "applied_files": applied_files,
        "synced_legacy_yaml": synced_legacy_yaml,
        "relocked": relocked,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn yaml_to_org_lua_produces_valid_lua_table() {
        let yaml = r#"
schema: 1
organization: acme
positions:
  - name: acme_org
    title: Structure Keeper
    status: active
    holder:
      kind: agent
      runtime: worker
      session: ses-1
"#;
        let lua = yaml_to_org_lua(yaml).unwrap();
        assert!(lua.contains("organization = \"acme\""));
        assert!(lua.contains("name = \"acme_org\""));
        assert!(lua.contains("session = \"ses-1\""));
        // Verify it parses cleanly inside the closed Lua sandbox
        let out = eval_call(
            BTreeMap::new(),
            &format!("local doc = (function()\n{lua}\nend)()\nreturn {{ get = function() return doc end }}"),
            "get",
            &[],
        )
        .unwrap();
        assert_eq!(out["organization"], "acme");
        assert_eq!(out["positions"][0]["name"], "acme_org");
    }

    #[test]
    fn parse_spec_discovers_root_and_deps() {
        let spec = r#"
package {
  name = "bundle-top",
  version = "1.0.0",
  main = "main.lua",
}
depends {
  "pkg-a ~> 1",
  "pkg-b ~> 2",
}
"#;
        let (name, deps) = parse_spec_name_and_deps(spec).unwrap();
        assert_eq!(name, "bundle-top");
        assert_eq!(deps, vec!["pkg-a", "pkg-b"]);
    }

    #[tokio::test]
    async fn enroll_generates_0600_key_and_ship_yaml() {
        let tmp = std::env::temp_dir().join(format!("of-enroll-test-{}", uuid::Uuid::now_v7()));
        let cfg = tmp.join("cfg");
        let st = tmp.join("state");
        let res = run_enroll(EnrollOpts {
            server_url: "http://127.0.0.1:8787".into(),
            org: Some("acme".into()),
            tenant: "default".into(),
            config_dir: Some(cfg.clone()),
            state_dir: Some(st.clone()),
            verify: false,
        })
        .await
        .unwrap();
        assert_eq!(res["ok"], true);
        assert_eq!(res["created_key"], true);
        assert!(res["public_key"].as_str().unwrap().starts_with("ssh-ed25519 "));
        let ship = fs::read_to_string(cfg.join("ship.yaml")).unwrap();
        assert!(ship.contains("127.0.0.1:8787"));
        assert!(ship.contains("acme"));
        let mode = fs::metadata(cfg.join("machine_ed25519")).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let _ = fs::remove_dir_all(&tmp);
    }
}
