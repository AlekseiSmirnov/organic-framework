//! Zero-opinion native Rust bootstrap, machine enrollment, and generic session lifecycle executor
//! (`of-rs init --apply`, `of-rs enroll`, `of-rs spawn`, `of-rs carry`, `of-rs resume-command`).
//!
//! All harness/terminal/domain policy lives in locked pure-Lua Bench packages; Rust only:
//! - discovers root packages and copies their generator templates (`init`),
//! - manages Ed25519 machine identity, `/v1/enroll` invite redemption & routes (`enroll`),
//! - checks lock drift, transfers session history when planned, invokes package-declared
//!   lifecycle planners (`lifecycle_spawn`, `lifecycle_carry`, `lifecycle_resume`), writes
//!   rendered configs/profiles transactionally with rollback on failure, and re-locks `Benchfile.lock`.

use crate::relay::CoordHttpClient;
use anyhow::{anyhow, bail, Context, Result};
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
    pub apply: bool,
    pub register: bool,
    pub force: bool,
    pub config_dir: Option<PathBuf>,
}

pub struct EnrollOpts {
    pub server_url: String,
    pub org: Option<String>,
    pub invite_code: Option<String>,
    pub raw: bool,
    pub terms: Option<String>,
    pub set_default: bool,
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
    pub force: bool,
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

/// Snapshot/rollback helper so multi-file lifecycle applies never leave partial state.
struct FileTransaction {
    backups: Vec<(PathBuf, Option<(Vec<u8>, u32)>)>,
    recorded: BTreeSet<PathBuf>,
}

impl FileTransaction {
    fn new() -> Self {
        Self {
            backups: Vec::new(),
            recorded: BTreeSet::new(),
        }
    }

    fn snapshot(&mut self, path: &Path) -> Result<()> {
        let p = path.to_path_buf();
        if !self.recorded.insert(p.clone()) {
            return Ok(());
        }
        if p.exists() {
            let bytes = fs::read(&p)?;
            let mode = fs::metadata(&p)?.permissions().mode() & 0o777;
            self.backups.push((p, Some((bytes, mode))));
        } else {
            self.backups.push((p, None));
        }
        Ok(())
    }

    fn write(&mut self, path: &Path, content: &[u8], mode: u32) -> Result<()> {
        self.snapshot(path)?;
        atomic_write_mode(path, content, mode)
    }

    fn rollback(&self) {
        for (path, prev) in self.backups.iter().rev() {
            match prev {
                Some((bytes, mode)) => {
                    let _ = atomic_write_mode(path, bytes, *mode);
                }
                None => {
                    let _ = fs::remove_file(path);
                }
            }
        }
    }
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

fn collect_generator_plan(
    pkg_dir: &Path,
    project: &Path,
    force: bool,
    planned: &mut Vec<(PathBuf, PathBuf, String)>,
) -> Result<()> {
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
                planned.push((p, dst, format!("config/{}", fname.to_string_lossy())));
            }
        } else if p.is_dir() {
            collect_tree_relative(&p, &p, project, force, planned)?;
        }
    }
    Ok(())
}

fn collect_tree_relative(
    base: &Path,
    cur: &Path,
    project: &Path,
    force: bool,
    planned: &mut Vec<(PathBuf, PathBuf, String)>,
) -> Result<()> {
    for entry in fs::read_dir(cur)? {
        let entry = entry?;
        let p = entry.path();
        if p.is_dir() {
            collect_tree_relative(base, &p, project, force, planned)?;
        } else if p.is_file() {
            let rel = p.strip_prefix(base)?;
            let rel_str = rel.display().to_string();
            let dst = project.join(rel);
            if force || !dst.exists() {
                planned.push((p, dst, rel_str));
            }
        }
    }
    Ok(())
}

fn update_orgs_yaml_entry(
    config_dir: &Path,
    org: &str,
    project: Option<&Path>,
    server_url: Option<&str>,
) -> Result<()> {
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
    let path_str = project.map(|p| fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf()).display().to_string());
    let mut updated = false;
    for item in arr.iter_mut() {
        if item.get("name").and_then(|v| v.as_str()) == Some(org) {
            if let Some(obj) = item.as_object_mut() {
                if let Some(ref ps) = path_str {
                    obj.insert("path".into(), Value::String(ps.clone()));
                    obj.insert("implementation".into(), Value::String("v2".into()));
                }
                if let Some(srv) = server_url {
                    obj.insert("server".into(), Value::String(srv.to_string()));
                }
            }
            updated = true;
            break;
        }
    }
    if !updated {
        let mut entry = serde_json::Map::new();
        entry.insert("name".into(), Value::String(org.to_string()));
        if let Some(ps) = path_str {
            entry.insert("path".into(), Value::String(ps));
            entry.insert("implementation".into(), Value::String("v2".into()));
        }
        if let Some(srv) = server_url {
            entry.insert("server".into(), Value::String(srv.to_string()));
        }
        arr.push(Value::Object(entry));
    }
    let rendered = serde_yaml::to_string(&doc)?;
    atomic_write_mode(&orgs_path, rendered.as_bytes(), 0o600)?;
    Ok(())
}

pub fn run_init_scaffold(opts: InitScaffoldOpts) -> Result<Value> {
    let pkgs = discover_packages(&opts.packages_dir)?;
    if pkgs.is_empty() {
        return Err(anyhow!(
            "no Benchfile.spec packages found in {}",
            opts.packages_dir.display()
        ));
    }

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

    let benchfile_path = opts.project.join("Benchfile");
    let will_write_benchfile = opts.force || !benchfile_path.exists();
    let mut gen_plan = Vec::new();
    for p in &pkgs {
        collect_generator_plan(&p.dir, &opts.project, opts.force, &mut gen_plan)?;
    }

    let org_lua_path = opts.project.join("config").join("organization.lua");
    let org_lua_existed = org_lua_path.is_file();
    // Preserve existing config/organization.lua unless --force or explicit --from-yaml is supplied.
    let yaml_src = if let Some(ref explicit) = opts.from_yaml {
        if !org_lua_existed || opts.force {
            Some(explicit.clone())
        } else {
            None
        }
    } else if !org_lua_existed {
        let legacy = opts.project.join("registry").join("positions.yaml");
        if legacy.is_file() {
            Some(legacy)
        } else {
            None
        }
    } else {
        None
    };

    // Dry-run when --apply is not set: report planned actions and perform ZERO filesystem writes.
    if !opts.apply {
        return Ok(json!({
            "ok": true,
            "dry_run": true,
            "org": opts.org,
            "project": opts.project.display().to_string(),
            "would_write_benchfile": will_write_benchfile,
            "root_packages": selected.iter().map(|p| p.name.clone()).collect::<Vec<_>>(),
            "would_copy_templates": gen_plan.iter().map(|(_, _, rel)| rel.clone()).collect::<Vec<_>>(),
            "would_convert_from_yaml": yaml_src.is_some(),
            "would_register": opts.register,
            "hint": "pass --apply to write files and generate Benchfile.lock",
        }));
    }

    fs::create_dir_all(&opts.project)
        .with_context(|| format!("creating project dir {}", opts.project.display()))?;
    let project = fs::canonicalize(&opts.project).unwrap_or(opts.project.clone());

    // 1. Write Benchfile
    if will_write_benchfile {
        let mut bf = String::from("-- Benchfile (generated by `of-rs init --apply`)\n");
        for p in &selected {
            bf.push_str(&format!(
                "package \"{}\" {{ path = \"{}\" }}\n",
                p.name,
                p.dir.display()
            ));
        }
        atomic_write_mode(&project.join("Benchfile"), bf.as_bytes(), 0o644)?;
    }

    // 2. Copy missing generator templates
    let mut copied = Vec::new();
    for (src, dst, rel) in &gen_plan {
        if opts.force || !dst.exists() {
            if let Some(parent) = dst.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::copy(src, dst)?;
            copied.push(rel.clone());
        }
    }

    // 3. Convert YAML -> config/organization.lua only when allowed, else personalize fresh starter
    let org_lua_canon = project.join("config").join("organization.lua");
    let mut converted_from_yaml = false;
    if let Some(yp) = yaml_src {
        let raw = fs::read_to_string(&yp)
            .with_context(|| format!("reading YAML registry {}", yp.display()))?;
        let rendered = yaml_to_org_lua(&raw)?;
        atomic_write_mode(&org_lua_canon, rendered.as_bytes(), 0o644)?;
        converted_from_yaml = true;
    } else if !org_lua_existed && org_lua_canon.is_file() {
        let raw = fs::read_to_string(&org_lua_canon)?;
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
            atomic_write_mode(&org_lua_canon, patched.as_bytes(), 0o644)?;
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
        update_orgs_yaml_entry(&cfg_dir, &opts.org, Some(&project), None)?;
    }

    Ok(json!({
        "ok": true,
        "dry_run": false,
        "org": opts.org,
        "project": project.display().to_string(),
        "wrote_benchfile": will_write_benchfile,
        "root_packages": selected.iter().map(|p| p.name.clone()).collect::<Vec<_>>(),
        "locked_packages": locked_order,
        "copied_templates": copied,
        "converted_from_yaml": converted_from_yaml,
        "registered": opts.register,
    }))
}

// ---------------------------------------------------------------------------
// Native Rust `of-rs enroll` (canonical machine_id + /v1/enroll + verified route)
// ---------------------------------------------------------------------------

fn ensure_machine_id(state_dir: &Path) -> Result<String> {
    // Canonical file name shared with Python store, relay, and CLI is `machine_id`.
    let canonical = state_dir.join("machine_id");
    if let Ok(raw) = fs::read_to_string(&canonical) {
        let s = raw.trim().to_string();
        if !s.is_empty() {
            return Ok(s);
        }
    }
    // Migrate legacy hyphenated `machine-id` if present.
    let legacy = state_dir.join("machine-id");
    let id = if let Ok(raw) = fs::read_to_string(&legacy) {
        let s = raw.trim().to_string();
        if !s.is_empty() { s } else { uuid::Uuid::now_v7().to_string() }
    } else {
        uuid::Uuid::now_v7().to_string()
    };
    atomic_write_mode(&canonical, format!("{id}\n").as_bytes(), 0o600)?;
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

fn write_ship_yaml_route(
    config_dir: &Path,
    url: &str,
    tenant: &str,
    org: Option<&str>,
    set_default: bool,
) -> Result<PathBuf> {
    let ship_path = config_dir.join("ship.yaml");
    let existed = ship_path.is_file();
    let mut doc: Value = if existed {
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
    // Preserve existing global default server_url when enrolling a specific org unless --set-default.
    if !existed || set_default || org.is_none() || obj.get("server_url").is_none() {
        obj.insert("server_url".into(), Value::String(url.to_string()));
    }
    if !existed || obj.get("tenant").is_none() {
        obj.insert("tenant".into(), Value::String(tenant.to_string()));
    }
    if let Some(org_name) = org {
        let orgs_map = obj
            .entry("orgs")
            .or_insert_with(|| json!({}))
            .as_object_mut()
            .ok_or_else(|| anyhow!("ship.yaml: orgs must be a mapping"))?;
        orgs_map.insert(org_name.to_string(), Value::String(url.to_string()));
    }
    let rendered = serde_yaml::to_string(&doc)?;
    atomic_write_mode(&ship_path, rendered.as_bytes(), 0o600)?;
    Ok(ship_path)
}

fn build_enroll_consent(orgs: &[String], include_raw: bool, terms: &str) -> Value {
    let tiers = if include_raw {
        json!(["typed", "raw"])
    } else {
        json!(["typed"])
    };
    let mut map = serde_json::Map::new();
    for o in orgs {
        map.insert(
            o.clone(),
            json!({
                "tiers": tiers,
                "terms": terms,
            }),
        );
    }
    Value::Object(map)
}

fn configured_org_names(config_dir: &Path) -> Vec<String> {
    let path = config_dir.join("orgs.yaml");
    let Ok(raw) = fs::read_to_string(&path) else {
        return Vec::new();
    };
    let Ok(doc) = serde_yaml::from_str::<Value>(&raw) else {
        return Vec::new();
    };
    doc.get("orgs")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|item| item.get("name").and_then(|n| n.as_str()).map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

pub async fn run_enroll(opts: EnrollOpts) -> Result<Value> {
    let config_dir = opts.config_dir.unwrap_or_else(default_config_dir);
    let state_dir = opts.state_dir.unwrap_or_else(default_state_dir);
    fs::create_dir_all(&config_dir)?;
    fs::create_dir_all(&state_dir)?;

    let machine_id = ensure_machine_id(&state_dir)?;
    let (key_path, pubkey, created_key) = ensure_machine_keypair(&config_dir)?;
    let url = opts.server_url.trim_end_matches('/').to_string();

    let client = CoordHttpClient::new(url.clone(), config_dir.clone(), state_dir.clone(), machine_id.clone());

    // 1. If an invite code was provided, redeem it via POST /v1/enroll BEFORE authenticating.
    let mut enrolled_via_invite = false;
    let mut enroll_detail = Value::Null;
    if let Some(ref code) = opts.invite_code {
        let consent_orgs: Vec<String> = match opts.org.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(o) => vec![o.to_string()],
            None => configured_org_names(&config_dir),
        };
        if consent_orgs.is_empty() {
            return Ok(json!({
                "ok": false,
                "machine_id": machine_id,
                "public_key": pubkey,
                "server_url": url,
                "error": "cannot build non-empty enrollment consent: pass `--org <org>` when redeeming an invite",
            }));
        }
        let terms_ver = match opts.terms.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(t) => t.to_string(),
            None => match client.raw_request("GET", "/v1/terms", None, None, 10).await {
                Ok((200, body)) => body
                    .get("current")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or("v1")
                    .to_string(),
                _ => "v1".to_string(),
            },
        };
        let consent = build_enroll_consent(&consent_orgs, opts.raw, &terms_ver);
        let payload = json!({
            "code": code,
            "machine_id": machine_id,
            "pubkey": pubkey,
            "consent": consent,
        });
        let (st, resp) = client
            .raw_request("POST", "/v1/enroll", None, Some(&payload), 15)
            .await
            .context("redeeming invite at POST /v1/enroll")?;
        if st != 200 && st != 201 {
            return Ok(json!({
                "ok": false,
                "machine_id": machine_id,
                "public_key": pubkey,
                "server_url": url,
                "error": format!("POST /v1/enroll rejected (HTTP {st}): {resp}"),
            }));
        }
        enrolled_via_invite = true;
        enroll_detail = resp;
    }

    // 2. Verify live challenge-response authentication + /v1/health BEFORE committing routes.
    let (verified, verify_detail) = if opts.verify {
        match client.authed("GET", "/v1/health", None, 10).await {
            Ok((st, body)) if st == 200 => (true, json!({ "status": st, "health": body })),
            Ok((st, body)) => (false, json!({ "status": st, "error": body })),
            Err(e) => (
                false,
                json!({
                    "error": e.to_string(),
                    "hint": if opts.invite_code.is_none() {
                        "fresh machines must pass `--invite <code>` to redeem an enrollment invite first"
                    } else {
                        "check server reachability and invite validity"
                    }
                }),
            ),
        }
    } else {
        (false, json!({ "skipped": true }))
    };

    let ok = !opts.verify || verified;
    let mut ship_yaml_written = None;
    let mut orgs_yaml_updated = false;

    // 3. Commit routes ONLY after verification succeeds (or when --no-verify was explicitly passed).
    if ok {
        let sp = write_ship_yaml_route(
            &config_dir,
            &url,
            &opts.tenant,
            opts.org.as_deref(),
            opts.set_default,
        )?;
        ship_yaml_written = Some(sp.display().to_string());
        if let Some(ref org_name) = opts.org {
            update_orgs_yaml_entry(&config_dir, org_name, None, Some(&url))?;
            orgs_yaml_updated = true;
        }
    }

    Ok(json!({
        "ok": ok,
        "machine_id": machine_id,
        "key_path": key_path.display().to_string(),
        "created_key": created_key,
        "public_key": pubkey,
        "enrolled_via_invite": enrolled_via_invite,
        "enroll_detail": enroll_detail,
        "ship_yaml": ship_yaml_written,
        "orgs_yaml_updated": orgs_yaml_updated,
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

/// Resolve per-position MCP door URLs from locked `config/access.lua` (matching the profile
/// compiler's `emit_tokens_dir`, fallback `emit_urls_dir`, `mcp_name`, `default_profile`, and
/// `mcp_http` entries), plus a fallback scan for undeclared doors under `doors/mcp` and `doors`.
fn collect_position_door_urls(lock: &Value, state_dir: &Path, position: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let mut declared_doors: BTreeSet<String> = BTreeSet::new();

    // 1. Authoritative resolution from locked config/access.lua
    if let Some(access) = read_locked_config(lock, "config/access.lua") {
        if let Some(doors) = access.get("doors").and_then(|v| v.as_object()) {
            let mut door_names: Vec<&String> = doors.keys().collect();
            door_names.sort();
            for door_name in door_names {
                declared_doors.insert(door_name.clone());
                let Some(spec) = doors.get(door_name) else { continue };
                let kind = spec.get("kind").and_then(|v| v.as_str()).unwrap_or("");
                let mname = spec
                    .get("mcp_name")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(door_name.as_str());
                declared_doors.insert(mname.to_string());

                if kind == "mcp_http" {
                    let is_default = spec.get("default").and_then(|v| v.as_bool()) == Some(true);
                    let listed = spec
                        .get("positions")
                        .and_then(|v| v.as_array())
                        .map(|arr| arr.iter().any(|x| x.as_str() == Some(position)))
                        .unwrap_or(false);
                    if is_default || listed {
                        if let Some(url) = spec
                            .get("url")
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            out.insert(mname.to_string(), url.to_string());
                        }
                    }
                    continue;
                }

                if kind != "mcp_door" {
                    continue;
                }
                let emit_dir = spec
                    .get("emit_tokens_dir")
                    .and_then(|v| v.as_str())
                    .or_else(|| spec.get("emit_urls_dir").and_then(|v| v.as_str()))
                    .map(expand_tilde)
                    .unwrap_or_else(|| state_dir.join("doors").join("mcp").join(door_name));

                let mut matched_identity: Option<String> = None;
                let mut fallback_profile: Option<String> = spec
                    .get("default_profile")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.trim().is_empty())
                    .map(String::from);

                if let Some(profs) = spec.get("profiles").and_then(|v| v.as_object()) {
                    let mut pnames: Vec<&String> = profs.keys().collect();
                    pnames.sort();
                    for pk in pnames {
                        let Some(prof) = profs.get(pk) else { continue };
                        if prof.get("default").and_then(|v| v.as_bool()) == Some(true)
                            && fallback_profile.is_none()
                        {
                            fallback_profile = Some(pk.clone());
                        }
                        if let Some(pos_list) = prof.get("positions").and_then(|v| v.as_array()) {
                            if pos_list.iter().any(|x| x.as_str() == Some(position)) {
                                matched_identity = Some(position.to_string());
                                break;
                            }
                        }
                    }
                }
                if matched_identity.is_none() && fallback_profile.is_some() {
                    matched_identity = Some("default".to_string());
                }
                let Some(id) = matched_identity else {
                    continue;
                };
                let mut try_ids: Vec<&str> = vec![id.as_str()];
                if id != "default" && fallback_profile.is_some() {
                    try_ids.push("default");
                }
                for cand in try_ids {
                    if let Ok(raw) = fs::read_to_string(emit_dir.join(format!("{cand}.url"))) {
                        let url = raw.trim().to_string();
                        if !url.is_empty() {
                            out.insert(mname.to_string(), url);
                            break;
                        }
                    }
                }
            }
        }
    }

    // 2. Fallback directory scan for undeclared doors under doors/mcp/<door>/<pos>.url and doors/<door>/<pos>.url
    for base in [state_dir.join("doors").join("mcp"), state_dir.join("doors")] {
        let Ok(rd) = fs::read_dir(&base) else { continue };
        for entry in rd.flatten() {
            let dpath = entry.path();
            if !dpath.is_dir() {
                continue;
            }
            let door_name = entry.file_name().to_string_lossy().to_string();
            if door_name == "mcp" || out.contains_key(&door_name) || declared_doors.contains(&door_name) {
                continue;
            }
            if let Ok(raw) = fs::read_to_string(dpath.join(format!("{position}.url"))) {
                let url = raw.trim().to_string();
                if !url.is_empty() {
                    out.insert(door_name, url);
                }
            }
        }
    }
    out
}

fn collect_matching_session_files(root: &Path, subdirs: &[String], session_id: &str) -> Result<Vec<PathBuf>> {
    let mut matches = Vec::new();
    for sub in subdirs {
        let base = root.join(sub);
        let Ok(meta) = fs::symlink_metadata(&base) else { continue };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            continue;
        }
        let mut stack = vec![base];
        while let Some(dir) = stack.pop() {
            let Ok(rd) = fs::read_dir(&dir) else { continue };
            for entry in rd.flatten() {
                let p = entry.path();
                let Ok(m) = fs::symlink_metadata(&p) else { continue };
                if m.file_type().is_symlink() {
                    // Never follow symlinks inside session trees.
                    continue;
                }
                let name = entry.file_name().to_string_lossy().to_string();
                if m.is_dir() {
                    if name == session_id {
                        // Copy all regular files inside a session-specific directory.
                        let mut sub_stack = vec![p];
                        while let Some(sd) = sub_stack.pop() {
                            let Ok(srd) = fs::read_dir(&sd) else { continue };
                            for se in srd.flatten() {
                                let sp = se.path();
                                let Ok(sm) = fs::symlink_metadata(&sp) else { continue };
                                if sm.file_type().is_symlink() {
                                    bail!("refusing to carry symlink inside session tree: {}", sp.display());
                                }
                                if sm.is_dir() {
                                    sub_stack.push(sp);
                                } else if sm.is_file() {
                                    matches.push(sp);
                                }
                            }
                        }
                    } else {
                        stack.push(p);
                    }
                } else if m.is_file() && name.ends_with(".jsonl") && name.contains(session_id) {
                    matches.push(p);
                }
            }
        }
    }
    matches.sort();
    Ok(matches)
}

fn transfer_session_history(transfer: &Value, tx: &mut FileTransaction) -> Result<Option<PathBuf>> {
    let sid = transfer
        .get("session_id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow!("session_transfer missing session_id"))?;
    let from_home = expand_tilde(
        transfer
            .get("from_home")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow!("session_transfer missing from_home"))?,
    );
    let to_home = expand_tilde(
        transfer
            .get("to_home")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow!("session_transfer missing to_home"))?,
    );
    let subdirs: Vec<String> = transfer
        .get("search_dirs")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_str().map(String::from))
                .collect::<Vec<_>>()
        })
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| vec!["sessions".to_string()]);

    let existing = collect_matching_session_files(&to_home, &subdirs, sid)?;
    if let Some(first_existing) = existing.last() {
        return Ok(Some(first_existing.clone()));
    }
    let sources = collect_matching_session_files(&from_home, &subdirs, sid)?;
    if sources.is_empty() {
        bail!(
            "cannot carry session {sid:?} from {} to {}: session files not found in source or destination",
            from_home.display(),
            to_home.display()
        );
    }
    let mut last_dst = None;
    for src in sources {
        let rel = src
            .strip_prefix(&from_home)
            .with_context(|| format!("computing relative session path for {}", src.display()))?;
        let dst = to_home.join(rel);
        if let Ok(dm) = fs::symlink_metadata(&dst) {
            if dm.file_type().is_symlink() {
                fs::remove_file(&dst)?;
            }
        }
        let bytes = fs::read(&src)?;
        tx.write(&dst, &bytes, 0o600)?;
        if !dst.is_file() {
            bail!("failed to verify transferred session file at {}", dst.display());
        }
        last_dst = Some(dst);
    }
    Ok(last_dst)
}

const LIVE_SNAPSHOT_MAX_AGE_SECS: f64 = 120.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LiveHolderCheck {
    Live,
    Offline,
    Unknown,
}

/// Exclusive per-project lifecycle lock backed by `O_CREAT | O_EXCL` with RAII cleanup.
struct LifecycleLock {
    path: PathBuf,
}

impl LifecycleLock {
    fn acquire(project: &Path) -> Result<Self> {
        let lock_path = project.join(".of-lifecycle.lock");
        for attempt in 0..10 {
            let res = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&lock_path);
            match res {
                Ok(mut f) => {
                    use std::io::Write as _;
                    let ts = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_secs())
                        .unwrap_or(0);
                    let _ = writeln!(f, "pid={}\nts={}", std::process::id(), ts);
                    let _ = f.sync_all();
                    return Ok(Self { path: lock_path });
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    if attempt < 9 {
                        std::thread::sleep(std::time::Duration::from_millis(50));
                        continue;
                    }
                    let holder = fs::read_to_string(&lock_path)
                        .unwrap_or_default()
                        .replace('\n', ", ");
                    bail!(
                        "another lifecycle operation holds {} ({})",
                        lock_path.display(),
                        holder.trim_end_matches(", ")
                    );
                }
                Err(e) => {
                    return Err(anyhow!(
                        "creating lifecycle lock {}: {e}",
                        lock_path.display()
                    ));
                }
            }
        }
        bail!("timed out acquiring lifecycle lock {}", lock_path.display())
    }
}

impl Drop for LifecycleLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn sha256_file_hex(path: &Path) -> Result<String> {
    use sha2::{Digest, Sha256};
    let bytes = fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    let mut h = Sha256::new();
    h.update(&bytes);
    Ok(hex::encode(h.finalize()))
}

fn verify_plan_revisions(
    project: &Path,
    expected_lock_sha: &str,
    expected_org_sha: &str,
) -> Result<()> {
    let lock_path = project.join("Benchfile.lock");
    let org_path = project.join("config").join("organization.lua");
    let cur_lock_sha = sha256_file_hex(&lock_path)?;
    if cur_lock_sha != expected_lock_sha {
        bail!("Benchfile.lock changed concurrently after planning (expected {expected_lock_sha}, got {cur_lock_sha})");
    }
    let cur_org_sha = sha256_file_hex(&org_path)?;
    if cur_org_sha != expected_org_sha {
        bail!("config/organization.lua changed concurrently after planning (expected {expected_org_sha}, got {cur_org_sha})");
    }
    let drift = of_bench::check_lock(project)?;
    if !drift.is_empty() {
        bail!(
            "config drifted concurrently before writing organization.lua ({} item(s))",
            drift.len()
        );
    }
    Ok(())
}

fn existing_position_holder(org_cfg: &Value, position: &str) -> (Option<String>, Option<String>) {
    let positions = org_cfg.get("positions");
    let mut entry: Option<&Value> = None;
    if let Some(arr) = positions.and_then(|v| v.as_array()) {
        entry = arr
            .iter()
            .find(|p| p.get("name").and_then(|n| n.as_str()) == Some(position));
    } else if let Some(map) = positions.and_then(|v| v.as_object()) {
        entry = map.get(position).or_else(|| {
            map.values()
                .find(|p| p.get("name").and_then(|n| n.as_str()) == Some(position))
        });
    }
    let Some(holder) = entry.and_then(|p| p.get("holder")).and_then(|h| h.as_object()) else {
        return (None, None);
    };
    let session = holder
        .get("session")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);
    let pane = holder
        .get("pane")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);
    (session, pane)
}

fn resolve_terminal_bin(
    explicit: Option<&str>,
    terminal_name: Option<&str>,
    adapters_cfg: &Value,
) -> Option<String> {
    if let Some(b) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(b.to_string());
    }
    if let Ok(env_b) = std::env::var("OF_TERMINAL_BIN") {
        let t = env_b.trim();
        if !t.is_empty() {
            return Some(t.to_string());
        }
    }
    let tname = terminal_name
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            adapters_cfg
                .get("default_terminal")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
        });
    if let Some(tn) = tname {
        if let Some(bin) = adapters_cfg
            .get("terminals")
            .and_then(|t| t.get(tn))
            .and_then(|t| t.get("binary"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(bin.to_string());
        }
    }
    None
}

fn check_live_holder(
    state_dir: &Path,
    org: &str,
    position: &str,
    existing_session: Option<&str>,
    existing_pane: Option<&str>,
    terminal_bin: Option<&str>,
) -> LiveHolderCheck {
    // 1. Live terminal multiplexer query when a terminal binary is configured and responds cleanly.
    if let Some(bin) = terminal_bin.filter(|s| !s.trim().is_empty()) {
        if let Ok(out) = Command::new(bin)
            .args(["agent", "list"])
            .env("OF_AUTOMATION", "1")
            .env("SSH_AUTH_SOCK", "")
            .output()
        {
            if out.status.success() {
                if let Ok(val) = serde_json::from_slice::<Value>(&out.stdout) {
                    let arr = val
                        .pointer("/result/agents")
                        .or_else(|| val.get("agents"))
                        .and_then(|v| v.as_array())
                        .or_else(|| val.as_array());
                    if let Some(agents) = arr {
                        let is_live = agents.iter().any(|item| {
                            let pane_match = existing_pane.is_some()
                                && item.get("pane_id").and_then(|v| v.as_str()) == existing_pane;
                            let sid = item
                                .pointer("/agent_session/value")
                                .or_else(|| item.get("session_id"))
                                .and_then(|v| v.as_str());
                            let sid_match = existing_session.is_some() && sid == existing_session;
                            pane_match || sid_match
                        });
                        return if is_live {
                            LiveHolderCheck::Live
                        } else {
                            LiveHolderCheck::Offline
                        };
                    }
                }
            }
        }
    }

    // 2. Fresh relay-holders.json snapshot produced by the relay loop.
    let hb_path = state_dir.join("relay-holders.json");
    if let Ok(raw) = fs::read_to_string(&hb_path) {
        if let Ok(v) = serde_json::from_str::<Value>(&raw) {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs_f64())
                .unwrap_or(0.0);
            if let Some(obj) = v.as_object() {
                let at = obj.get("at").and_then(|x| x.as_f64()).unwrap_or(0.0);
                if (now - at).abs() <= LIVE_SNAPSHOT_MAX_AGE_SECS {
                    if let Some(arr) = obj.get("holders").and_then(|x| x.as_array()) {
                        let is_live = arr.iter().any(|h| {
                            h.get("org").and_then(|x| x.as_str()) == Some(org)
                                && h.get("position").and_then(|x| x.as_str()) == Some(position)
                        });
                        return if is_live {
                            LiveHolderCheck::Live
                        } else {
                            LiveHolderCheck::Offline
                        };
                    }
                }
            } else if let Some(arr) = v.as_array() {
                let fresh_mtime = fs::metadata(&hb_path)
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| std::time::SystemTime::now().duration_since(t).ok())
                    .map(|age| age.as_secs_f64() <= LIVE_SNAPSHOT_MAX_AGE_SECS)
                    .unwrap_or(false);
                if fresh_mtime {
                    let is_live = arr.iter().any(|h| {
                        h.get("org").and_then(|x| x.as_str()) == Some(org)
                            && h.get("position").and_then(|x| x.as_str()) == Some(position)
                    });
                    return if is_live {
                        LiveHolderCheck::Live
                    } else {
                        LiveHolderCheck::Offline
                    };
                }
            }
        }
    }

    LiveHolderCheck::Unknown
}

fn sync_legacy_positions_yaml(
    project: &Path,
    position: &str,
    holder: &Value,
    tx: &mut FileTransaction,
) -> Result<bool> {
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
                tx.write(&yaml_path, out.as_bytes(), 0o644)?;
                return Ok(true);
            }
        }
    }
    Ok(false)
}

pub fn run_lifecycle(opts: LifecycleOpts) -> Result<Value> {
    let project = fs::canonicalize(&opts.project).unwrap_or(opts.project.clone());

    // Serialize lifecycle applies across processes via an exclusive per-project lockfile.
    let apply_guard = if opts.apply && opts.mode != LifecycleMode::Resume {
        Some(LifecycleLock::acquire(&project)?)
    } else {
        None
    };

    // Verify Benchfile.lock has zero drift before planning/mutating config/organization.lua
    // so manual edits made since the last lock are never silently overwritten.
    if opts.apply && opts.mode != LifecycleMode::Resume {
        let drift = of_bench::check_lock(&project)?;
        if !drift.is_empty() {
            bail!(
                "refusing to modify holder: Benchfile.lock drift detected ({} item(s)); run `of-rs bench install` first so manual edits are not overwritten",
                drift.len()
            );
        }
    }

    let planned_revisions = if opts.apply && opts.mode != LifecycleMode::Resume {
        Some((
            sha256_file_hex(&project.join("Benchfile.lock"))?,
            sha256_file_hex(&project.join("config").join("organization.lua"))?,
        ))
    } else {
        None
    };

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
    let org_name = org_cfg
        .get("organization")
        .and_then(|v| v.as_str())
        .unwrap_or("org")
        .to_string();
    let adapters_cfg = read_locked_config(&lock, "config/adapters.lua").unwrap_or_else(|| json!({}));
    let settings = lock
        .pointer(&format!("/{pkg}/settings/values"))
        .cloned()
        .unwrap_or_else(|| json!({}));

    let state_dir = opts.state_dir.unwrap_or_else(default_state_dir);
    let brief_path = project.join("registry").join("briefs").join(format!("{}.md", opts.position));
    let brief_text = fs::read_to_string(&brief_path).ok();
    let door_urls = collect_position_door_urls(&lock, &state_dir, &opts.position);
    let (existing_session, existing_pane) = existing_position_holder(&org_cfg, &opts.position);
    let resolved_term_bin = resolve_terminal_bin(
        opts.terminal_bin.as_deref(),
        opts.terminal.as_deref(),
        &adapters_cfg,
    );
    let live_check = check_live_holder(
        &state_dir,
        &org_name,
        &opts.position,
        existing_session.as_deref(),
        existing_pane.as_deref(),
        resolved_term_bin.as_deref(),
    );
    if opts.mode == LifecycleMode::Spawn
        && !opts.force
        && live_check == LiveHolderCheck::Unknown
        && (existing_session.is_some() || existing_pane.is_some())
    {
        bail!(
            "cannot verify whether existing holder for position {:?} is offline: no live terminal query or fresh presence snapshot available (use `carry` or pass `--force`)",
            opts.position
        );
    }
    let live_holder = live_check == LiveHolderCheck::Live;
    let new_session_id = uuid::Uuid::now_v7().to_string();

    let seq_ns = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos().to_string())
        .unwrap_or_else(|_| "1".into());

    let ctx = json!({
        "org": org_cfg,
        "org_name": org_name,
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
        "state_dir": state_dir.display().to_string(),
        "home_dir": home_dir().display().to_string(),
        "brief_text": brief_text,
        "mcp_doors": door_urls,
        "seq_ns": seq_ns,
        "live_holder": live_holder,
        "force": opts.force,
        "new_session_id": new_session_id,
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

    // Never publish a sessionless holder to config/organization.lua:
    // without --force, refuse outright; with --force, keep apply profile-only.
    let needs_capture = plan
        .get("needs_session_capture")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let planned_session = plan
        .get("session")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("");
    let missing_session = needs_capture || planned_session.is_empty();
    if opts.apply && opts.mode != LifecycleMode::Resume && missing_session && !opts.force {
        bail!(
            "fresh spawn for runtime {:?} has no session ID yet; start the session first or pass `--session <id>` before applying to config/organization.lua (or `--force` to write profile only)",
            plan.get("runtime").and_then(|v| v.as_str()).unwrap_or("?")
        );
    }
    let publish_holder = !missing_session;

    let mut applied_files = Vec::new();
    let mut synced_legacy_yaml = false;
    let mut relocked = false;
    let mut holder_published = false;
    let mut transferred_rollout: Option<String> = None;
    let mut tx: Option<FileTransaction> = None;

    if opts.apply && opts.mode != LifecycleMode::Resume {
        let mut file_tx = FileTransaction::new();
        let lock_path = project.join("Benchfile.lock");
        file_tx.snapshot(&lock_path)?;

        let apply_res: Result<()> = (|| {
            // 1. Transfer & verify session history BEFORE changing registry/profiles on cross-seat carry.
            if let Some(xfer) = plan.get("session_transfer") {
                if xfer.is_object() {
                    if let Some(dst) = transfer_session_history(xfer, &mut file_tx)? {
                        transferred_rollout = Some(dst.display().to_string());
                    }
                }
            }
            // 2. Write declarative profile files (0600) first so unwritable paths fail cleanly.
            if let Some(writes) = plan.get("profile_writes").and_then(|v| v.as_array()) {
                for w in writes {
                    if let (Some(p_str), Some(content)) = (
                        w.get("path").and_then(|v| v.as_str()),
                        w.get("content").and_then(|v| v.as_str()),
                    ) {
                        let mode = w.get("mode").and_then(|v| v.as_u64()).unwrap_or(0o600) as u32;
                        let dst = expand_tilde(p_str);
                        file_tx.write(&dst, content.as_bytes(), mode)?;
                        applied_files.push(dst.display().to_string());
                    }
                }
            }
            // 3-5. Publish updated holder ONLY when a valid session ID exists.
            if publish_holder {
                if let Some((ref lock_sha, ref org_sha)) = planned_revisions {
                    verify_plan_revisions(&project, lock_sha, org_sha)?;
                }
                if let Some(org_lua) = plan.get("updated_org_lua").and_then(|v| v.as_str()) {
                    let dst = project.join("config").join("organization.lua");
                    file_tx.write(&dst, org_lua.as_bytes(), 0o644)?;
                    applied_files.push(dst.display().to_string());
                    holder_published = true;
                }
                if let Some(holder) = plan.get("updated_holder") {
                    synced_legacy_yaml =
                        sync_legacy_positions_yaml(&project, &opts.position, holder, &mut file_tx)?;
                }
                let _ = of_bench::install_or_validate(&project, true)?;
                relocked = true;
            }

            // 6. If --exec with terminal binding, require binder success BEFORE launching harness.
            if opts.exec {
                if let Some(bind_argv) = plan.get("terminal_bind_argv").and_then(|v| v.as_array()) {
                    let args: Vec<String> = bind_argv
                        .iter()
                        .filter_map(|x| x.as_str().map(|s| s.to_string()))
                        .collect();
                    if let Some((prog, rest)) = args.split_first() {
                        let status = Command::new(prog)
                            .args(rest)
                            .env("SSH_AUTH_SOCK", "")
                            .status()
                            .with_context(|| format!("failed to run terminal binder {prog}"))?;
                        if !status.success() {
                            bail!("terminal binder {prog} exited with {status}");
                        }
                    }
                }
            }
            Ok(())
        })();

        if let Err(err) = apply_res {
            file_tx.rollback();
            return Err(err);
        }
        tx = Some(file_tx);
    }

    // Release the apply lock before executing a potentially long-lived harness process.
    drop(apply_guard);

    if opts.exec && opts.mode != LifecycleMode::Resume {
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
                if let Some(unset_arr) = plan.get("unset_env").and_then(|v| v.as_array()) {
                    for k in unset_arr.iter().filter_map(|x| x.as_str()) {
                        cmd.env_remove(k);
                    }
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
                let exec_res = cmd.status().with_context(|| format!("executing {prog}"));
                let launch_err = match exec_res {
                    Ok(status) if status.success() => None,
                    Ok(status) => Some(anyhow!("{prog} exited with {status}")),
                    Err(e) => Some(e),
                };
                if let Some(err) = launch_err {
                    if let Some(ref file_tx) = tx {
                        let _rb_lock = LifecycleLock::acquire(&project).ok();
                        file_tx.rollback();
                        return Err(err.context(
                            "harness launch failed; rolled back applied holder/config changes",
                        ));
                    }
                    return Err(err);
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
        "transferred_rollout": transferred_rollout,
        "applied": opts.apply,
        "holder_published": holder_published,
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

    #[test]
    fn file_transaction_restores_previous_state_on_rollback() {
        let tmp = std::env::temp_dir().join(format!("of-tx-test-{}", uuid::Uuid::now_v7()));
        fs::create_dir_all(&tmp).unwrap();
        let existing = tmp.join("existing.lua");
        let created = tmp.join("new.toml");
        fs::write(&existing, b"old-content").unwrap();

        let mut tx = FileTransaction::new();
        tx.write(&existing, b"new-content", 0o644).unwrap();
        tx.write(&created, b"secret", 0o600).unwrap();
        assert_eq!(fs::read(&existing).unwrap(), b"new-content");
        assert!(created.is_file());

        tx.rollback();
        assert_eq!(fs::read(&existing).unwrap(), b"old-content");
        assert!(!created.exists());
        let _ = fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn enroll_generates_canonical_machine_id_and_preserves_default_route() {
        let tmp = std::env::temp_dir().join(format!("of-enroll-test-{}", uuid::Uuid::now_v7()));
        let cfg = tmp.join("cfg");
        let st = tmp.join("state");
        fs::create_dir_all(&cfg).unwrap();
        fs::write(cfg.join("ship.yaml"), "server_url: http://127.0.0.1:9999\ntenant: default\n").unwrap();

        let res = run_enroll(EnrollOpts {
            server_url: "http://127.0.0.1:8787".into(),
            org: Some("acme".into()),
            invite_code: None,
            raw: false,
            terms: None,
            set_default: false,
            tenant: "default".into(),
            config_dir: Some(cfg.clone()),
            state_dir: Some(st.clone()),
            verify: false,
        })
        .await
        .unwrap();
        assert_eq!(res["ok"], true);
        assert_eq!(res["created_key"], true);
        assert!(st.join("machine_id").is_file());
        let ship = fs::read_to_string(cfg.join("ship.yaml")).unwrap();
        // Existing global default server_url must be preserved when enrolling a single org without --set-default
        assert!(ship.contains("http://127.0.0.1:9999"));
        assert!(ship.contains("http://127.0.0.1:8787"));
        let orgs = fs::read_to_string(cfg.join("orgs.yaml")).unwrap();
        assert!(orgs.contains("acme") && orgs.contains("http://127.0.0.1:8787"));
        let mode = fs::metadata(cfg.join("machine_ed25519")).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn build_enroll_consent_emits_typed_and_optional_raw_tiers() {
        let typed = build_enroll_consent(&["acme".into()], false, "v1");
        assert_eq!(typed["acme"]["tiers"], json!(["typed"]));
        assert_eq!(typed["acme"]["terms"], "v1");

        let with_raw = build_enroll_consent(&["acme".into(), "beta".into()], true, "v1");
        assert_eq!(with_raw["acme"]["tiers"], json!(["typed", "raw"]));
        assert_eq!(with_raw["beta"]["tiers"], json!(["typed", "raw"]));
    }

    #[test]
    fn collect_position_door_urls_resolves_emit_tokens_dir_and_default_profile() {
        let tmp = std::env::temp_dir().join(format!("of-door-url-test-{}", uuid::Uuid::now_v7()));
        let tokens_dir = tmp.join("tokens-svc");
        let urls_dir = tmp.join("urls-svc");
        let restricted_dir = tmp.join("restricted-svc");
        fs::create_dir_all(&tokens_dir).unwrap();
        fs::create_dir_all(&urls_dir).unwrap();
        fs::create_dir_all(&restricted_dir).unwrap();

        fs::write(tokens_dir.join("acme_ops.url"), "http://127.0.0.1:9001/mcp\n").unwrap();
        fs::write(tokens_dir.join("default.url"), "http://127.0.0.1:9001/default\n").unwrap();
        fs::write(urls_dir.join("default.url"), "http://127.0.0.1:9002/default\n").unwrap();
        fs::write(restricted_dir.join("acme_ops.url"), "http://127.0.0.1:9003/leak\n").unwrap();

        let lock = json!({
            "pkg-access": {
                "configs": {
                    "config/access.lua": {
                        "values": {
                            "doors": {
                                "metrics_door": {
                                    "kind": "mcp_door",
                                    "mcp_name": "metrics",
                                    "emit_tokens_dir": tokens_dir.display().to_string(),
                                    "default_profile": "ro",
                                    "profiles": {
                                        "rw": { "positions": ["acme_ops"] },
                                        "ro": { "default": true }
                                    }
                                },
                                "legacy_door": {
                                    "kind": "mcp_door",
                                    "emit_urls_dir": urls_dir.display().to_string(),
                                    "profiles": {
                                        "ro": { "default": true }
                                    }
                                },
                                "restricted_door": {
                                    "kind": "mcp_door",
                                    "emit_tokens_dir": restricted_dir.display().to_string(),
                                    "profiles": {
                                        "admin": { "positions": ["acme_admin"] }
                                    }
                                },
                                "docs_http": {
                                    "kind": "mcp_http",
                                    "default": true,
                                    "url": "http://127.0.0.1:9004/docs"
                                }
                            }
                        }
                    }
                }
            }
        });

        // acme_ops gets matched identity from emit_tokens_dir, default from emit_urls_dir,
        // direct mcp_http URL, and does NOT get restricted_door
        let ops_urls = collect_position_door_urls(&lock, &tmp, "acme_ops");
        assert_eq!(ops_urls.get("metrics").map(String::as_str), Some("http://127.0.0.1:9001/mcp"));
        assert_eq!(ops_urls.get("legacy_door").map(String::as_str), Some("http://127.0.0.1:9002/default"));
        assert_eq!(ops_urls.get("docs_http").map(String::as_str), Some("http://127.0.0.1:9004/docs"));
        assert!(!ops_urls.contains_key("restricted_door"));

        // acme_other falls back to default_profile on emit_tokens_dir
        let other_urls = collect_position_door_urls(&lock, &tmp, "acme_other");
        assert_eq!(other_urls.get("metrics").map(String::as_str), Some("http://127.0.0.1:9001/default"));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn lifecycle_lock_serializes_and_releases_on_drop() {
        let tmp = std::env::temp_dir().join(format!("of-lclock-test-{}", uuid::Uuid::now_v7()));
        fs::create_dir_all(&tmp).unwrap();
        {
            let _g1 = LifecycleLock::acquire(&tmp).unwrap();
            assert!(tmp.join(".of-lifecycle.lock").is_file());
            let err = LifecycleLock::acquire(&tmp);
            assert!(err.is_err(), "second concurrent lock acquisition must fail");
        }
        assert!(!tmp.join(".of-lifecycle.lock").exists());
        let _g2 = LifecycleLock::acquire(&tmp).unwrap();
        drop(_g2);
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn verify_plan_revisions_rejects_concurrent_drift() {
        let tmp = std::env::temp_dir().join(format!("of-rev-test-{}", uuid::Uuid::now_v7()));
        fs::create_dir_all(tmp.join("config")).unwrap();
        let lock_path = tmp.join("Benchfile.lock");
        let org_path = tmp.join("config/organization.lua");
        fs::write(&lock_path, b"{\"a\":1}").unwrap();
        fs::write(&org_path, b"return { organization = 'acme' }\n").unwrap();

        let lock_sha = sha256_file_hex(&lock_path).unwrap();
        let org_sha = sha256_file_hex(&org_path).unwrap();

        // Mutate organization.lua after planning
        fs::write(&org_path, b"return { organization = 'acme', changed = true }\n").unwrap();
        let err = verify_plan_revisions(&tmp, &lock_sha, &org_sha);
        assert!(err.is_err());
        assert!(err.unwrap_err().to_string().contains("organization.lua changed concurrently"));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn check_live_holder_reads_fresh_snapshot_and_reports_unknown_when_missing() {
        let tmp = std::env::temp_dir().join(format!("of-live-test-{}", uuid::Uuid::now_v7()));
        fs::create_dir_all(&tmp).unwrap();

        assert_eq!(
            check_live_holder(&tmp, "acme", "acme_ops", Some("ses-1"), None, None),
            LiveHolderCheck::Unknown
        );

        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs_f64();
        fs::write(
            tmp.join("relay-holders.json"),
            serde_json::to_string(&json!({
                "at": now,
                "holders": [{ "org": "acme", "position": "acme_ops", "session_id": "ses-1" }]
            }))
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            check_live_holder(&tmp, "acme", "acme_ops", Some("ses-1"), None, None),
            LiveHolderCheck::Live
        );
        assert_eq!(
            check_live_holder(&tmp, "acme", "acme_dev", Some("ses-2"), None, None),
            LiveHolderCheck::Offline
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn run_lifecycle_rolls_back_on_exec_failure_and_keeps_force_profile_only_without_session() {
        let tmp = std::env::temp_dir().join(format!("of-lc-e2e-{}", uuid::Uuid::now_v7()));
        let pkg_dir = tmp.join("pkgs").join("demo-lc");
        fs::create_dir_all(pkg_dir.join("lib")).unwrap();
        fs::create_dir_all(tmp.join("config")).unwrap();
        let profile_out = tmp.join("profile.toml");

        fs::write(
            pkg_dir.join("Benchfile.spec"),
            r#"
package {
  name = "demo-lc",
  version = "1.0.0",
  main = "main.lua",
}
"#,
        )
        .unwrap();
        fs::write(
            pkg_dir.join("main.lua"),
            r#"
config "config/organization.lua" { required = true }
module "lifecycle_carry" { on = command "lifecycle_carry", run = "lib.lc:plan_carry" }
module "lifecycle_spawn" { on = command "lifecycle_spawn", run = "lib.lc:plan_spawn" }
"#,
        )
        .unwrap();
        fs::write(
            pkg_dir.join("lib").join("lc.lua"),
            format!(
                r#"
local M = {{}}
function M.plan_carry(ctx)
  return {{
    ok = true,
    mode = "carry",
    position = ctx.position,
    runtime = "worker",
    session = "ses-new-99",
    cwd = ctx.project_dir,
    launch_argv = {{ "/bin/sh", "-c", "exit 42" }},
    launch_shell = "/bin/sh -c 'exit 42'",
    profile_writes = {{ {{ path = {prof:?}, mode = 384, content = "profile = 'new'\n" }} }},
    updated_holder = {{ kind = "agent", runtime = "worker", session = "ses-new-99" }},
    updated_org_lua = "return {{\n  organization = \"acme\",\n  positions = {{\n    {{ name = \"acme_ops\", status = \"active\", holder = {{ kind = \"agent\", runtime = \"worker\", session = \"ses-new-99\" }} }},\n  }},\n}}\n",
  }}
end
function M.plan_spawn(ctx)
  return {{
    ok = true,
    mode = "spawn",
    position = ctx.position,
    runtime = "worker",
    session = "",
    needs_session_capture = true,
    cwd = ctx.project_dir,
    launch_argv = {{ "/bin/sh", "-c", "exit 0" }},
    launch_shell = "/bin/sh -c 'exit 0'",
    profile_writes = {{ {{ path = {prof:?}, mode = 384, content = "profile = 'force-only'\n" }} }},
    updated_holder = {{ kind = "agent", runtime = "worker" }},
    updated_org_lua = "return {{\n  organization = \"acme\",\n  positions = {{\n    {{ name = \"acme_ops\", status = \"active\", holder = {{ kind = \"agent\", runtime = \"worker\" }} }},\n  }},\n}}\n",
  }}
end
return M
"#,
                prof = profile_out.display().to_string()
            ),
        )
        .unwrap();

        let orig_org = "return {\n  organization = \"acme\",\n  positions = {\n    { name = \"acme_ops\", status = \"active\", holder = { kind = \"agent\", runtime = \"worker\", session = \"ses-orig-1\" } },\n  },\n}\n";
        fs::write(tmp.join("config/organization.lua"), orig_org).unwrap();
        fs::write(
            tmp.join("Benchfile"),
            format!("package \"demo-lc\" {{ path = \"{}\" }}\n", pkg_dir.display()),
        )
        .unwrap();
        of_bench::install_or_validate(&tmp, true).unwrap();
        let orig_lock = fs::read_to_string(tmp.join("Benchfile.lock")).unwrap();

        // 1. carry --apply --exec where harness exits 42 MUST roll back organization.lua, Benchfile.lock, and profile
        let carry_err = run_lifecycle(LifecycleOpts {
            mode: LifecycleMode::Carry,
            project: tmp.clone(),
            position: "acme_ops".into(),
            runtime: Some("worker".into()),
            session: Some("ses-new-99".into()),
            account: None,
            cwd: None,
            pane: None,
            model: None,
            terminal: None,
            terminal_bin: None,
            state_dir: Some(tmp.join("state")),
            apply: true,
            exec: true,
            force: false,
            json_out: true,
        });
        assert!(carry_err.is_err());
        assert_eq!(fs::read_to_string(tmp.join("config/organization.lua")).unwrap(), orig_org);
        assert_eq!(fs::read_to_string(tmp.join("Benchfile.lock")).unwrap(), orig_lock);
        assert!(!profile_out.exists(), "profile write must be rolled back on failed --exec");

        // 2. spawn --apply --force with needs_session_capture=true writes profile ONLY without corrupting organization.lua
        let force_res = run_lifecycle(LifecycleOpts {
            mode: LifecycleMode::Spawn,
            project: tmp.clone(),
            position: "acme_ops".into(),
            runtime: Some("worker".into()),
            session: None,
            account: None,
            cwd: None,
            pane: None,
            model: None,
            terminal: None,
            terminal_bin: None,
            state_dir: Some(tmp.join("state")),
            apply: true,
            exec: false,
            force: true,
            json_out: true,
        })
        .unwrap();
        assert_eq!(force_res["holder_published"], false);
        assert_eq!(fs::read_to_string(&profile_out).unwrap(), "profile = 'force-only'\n");
        assert_eq!(fs::read_to_string(tmp.join("config/organization.lua")).unwrap(), orig_org);
        assert_eq!(fs::read_to_string(tmp.join("Benchfile.lock")).unwrap(), orig_lock);

        // 3. spawn without --force when existing session exists and no presence source is available MUST fail closed
        let unknown_err = run_lifecycle(LifecycleOpts {
            mode: LifecycleMode::Spawn,
            project: tmp.clone(),
            position: "acme_ops".into(),
            runtime: Some("worker".into()),
            session: None,
            account: None,
            cwd: None,
            pane: None,
            model: None,
            terminal: None,
            terminal_bin: None,
            state_dir: Some(tmp.join("state")),
            apply: false,
            exec: false,
            force: false,
            json_out: true,
        });
        assert!(unknown_err.is_err());
        assert!(unknown_err
            .unwrap_err()
            .to_string()
            .contains("cannot verify whether existing holder"));

        let _ = fs::remove_dir_all(&tmp);
    }
}
