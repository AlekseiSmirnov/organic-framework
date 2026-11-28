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
        let payload = json!({
            "code": code,
            "machine_id": machine_id,
            "pubkey": pubkey,
            "consent": {},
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
/// compiler's `doors/mcp/<door>/<identity>.url`, custom `emit_urls_dir`, and `default.url`),
/// plus a fallback scan of `doors/<door>/<position>.url` and `doors/mcp/<door>/<position>.url`.
fn collect_position_door_urls(lock: &Value, state_dir: &Path, position: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();

    // 1. Authoritative resolution from locked config/access.lua
    if let Some(access) = read_locked_config(lock, "config/access.lua") {
        if let Some(doors) = access.get("doors").and_then(|v| v.as_object()) {
            for (door_name, spec) in doors {
                if spec.get("kind").and_then(|v| v.as_str()) != Some("mcp_door") {
                    continue;
                }
                let emit_dir = spec
                    .get("emit_urls_dir")
                    .and_then(|v| v.as_str())
                    .map(expand_tilde)
                    .unwrap_or_else(|| state_dir.join("doors").join("mcp").join(door_name));
                // Check if position is explicitly listed in a profile or if a default profile exists
                let mut matched_identity: Option<String> = None;
                let mut has_default = false;
                if let Some(profs) = spec.get("profiles").and_then(|v| v.as_object()) {
                    for prof in profs.values() {
                        if prof.get("default").and_then(|v| v.as_bool()) == Some(true) {
                            has_default = true;
                        }
                        if let Some(pos_list) = prof.get("positions").and_then(|v| v.as_array()) {
                            if pos_list.iter().any(|x| x.as_str() == Some(position)) {
                                matched_identity = Some(position.to_string());
                                break;
                            }
                        }
                    }
                }
                let try_ids: Vec<&str> = match matched_identity.as_deref() {
                    Some(id) => vec![id, "default"],
                    None if has_default => vec![position, "default"],
                    None => vec![position],
                };
                for id in try_ids {
                    if let Ok(raw) = fs::read_to_string(emit_dir.join(format!("{id}.url"))) {
                        let url = raw.trim().to_string();
                        if !url.is_empty() {
                            out.insert(door_name.clone(), url);
                            break;
                        }
                    }
                }
            }
        }
    }

    // 2. Fallback directory scan for doors/mcp/<door>/<pos>.url and doors/<door>/<pos>.url
    for base in [state_dir.join("doors").join("mcp"), state_dir.join("doors")] {
        let Ok(rd) = fs::read_dir(&base) else { continue };
        for entry in rd.flatten() {
            let dpath = entry.path();
            if !dpath.is_dir() {
                continue;
            }
            let door_name = entry.file_name().to_string_lossy().to_string();
            if door_name == "mcp" || out.contains_key(&door_name) {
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

fn find_session_rollout(root: &Path, session_id: &str) -> Option<PathBuf> {
    let sessions_dir = root.join("sessions");
    if !sessions_dir.is_dir() {
        return None;
    }
    let mut stack = vec![sessions_dir];
    let mut matches = Vec::new();
    while let Some(dir) = stack.pop() {
        let Ok(rd) = fs::read_dir(&dir) else { continue };
        for entry in rd.flatten() {
            let p = entry.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.is_file() {
                let name = entry.file_name().to_string_lossy().to_string();
                if name.ends_with(".jsonl") && name.contains(session_id) {
                    matches.push(p);
                }
            }
        }
    }
    matches.sort();
    matches.pop()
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
    if let Some(existing) = find_session_rollout(&to_home, sid) {
        return Ok(Some(existing));
    }
    let Some(src) = find_session_rollout(&from_home, sid) else {
        bail!(
            "cannot carry session {sid:?} from {} to {}: rollout file not found in source or destination",
            from_home.display(),
            to_home.display()
        );
    };
    let rel = src
        .strip_prefix(&from_home)
        .with_context(|| format!("computing relative rollout path for {}", src.display()))?;
    let dst = to_home.join(rel);
    let bytes = fs::read(&src)?;
    tx.write(&dst, &bytes, 0o600)?;
    if !dst.is_file() {
        bail!("failed to verify transferred rollout at {}", dst.display());
    }
    Ok(Some(dst))
}

fn check_live_holder(state_dir: &Path, org: &str, position: &str) -> bool {
    let hb_path = state_dir.join("relay-holders.json");
    if let Ok(raw) = fs::read_to_string(&hb_path) {
        if let Ok(v) = serde_json::from_str::<Value>(&raw) {
            if let Some(arr) = v.as_array() {
                return arr.iter().any(|h| {
                    h.get("org").and_then(|x| x.as_str()) == Some(org)
                        && h.get("position").and_then(|x| x.as_str()) == Some(position)
                });
            }
        }
    }
    false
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
    let live_holder = check_live_holder(&state_dir, &org_name, &opts.position);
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

    // Refuse to commit an unbound fresh session when the runtime allocates its own session ID
    // and the caller did not supply `--session` (or `--force`).
    let needs_capture = plan
        .get("needs_session_capture")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if opts.apply && needs_capture && !opts.force {
        bail!(
            "fresh spawn for runtime {:?} has no session ID yet; start the session first or pass `--session <id>` before applying to config/organization.lua (or `--force` to write profile only)",
            plan.get("runtime").and_then(|v| v.as_str()).unwrap_or("?")
        );
    }

    let mut applied_files = Vec::new();
    let mut synced_legacy_yaml = false;
    let mut relocked = false;
    let mut transferred_rollout: Option<String> = None;

    if opts.apply && opts.mode != LifecycleMode::Resume {
        let mut tx = FileTransaction::new();
        let lock_path = project.join("Benchfile.lock");
        tx.snapshot(&lock_path)?;

        let apply_res: Result<()> = (|| {
            // 1. Transfer & verify session history BEFORE changing registry/profiles on cross-seat carry.
            if let Some(xfer) = plan.get("session_transfer") {
                if xfer.is_object() {
                    if let Some(dst) = transfer_session_history(xfer, &mut tx)? {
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
                        tx.write(&dst, content.as_bytes(), mode)?;
                        applied_files.push(dst.display().to_string());
                    }
                }
            }
            // 3. Re-verify source digest hasn't drifted while preparing, then write config/organization.lua.
            let pre_write_drift = of_bench::check_lock(&project)?;
            if !pre_write_drift.is_empty() {
                bail!("config drifted concurrently before writing organization.lua");
            }
            if let Some(org_lua) = plan.get("updated_org_lua").and_then(|v| v.as_str()) {
                let dst = project.join("config").join("organization.lua");
                tx.write(&dst, org_lua.as_bytes(), 0o644)?;
                applied_files.push(dst.display().to_string());
            }
            // 4. Sync legacy registry/positions.yaml if present.
            if let Some(holder) = plan.get("updated_holder") {
                synced_legacy_yaml = sync_legacy_positions_yaml(&project, &opts.position, holder, &mut tx)?;
            }
            // 5. Re-lock Benchfile.lock atomically.
            let _ = of_bench::install_or_validate(&project, true)?;
            relocked = true;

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
            tx.rollback();
            return Err(err);
        }
    }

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
        "transferred_rollout": transferred_rollout,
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
}
