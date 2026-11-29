//! Trusted organization signed-grants loader (`registry/grants.yaml`) with cryptographic Ed25519 verification.
//!
//! Always loaded inside the trusted Rust host (never accepted from untrusted hook clients).
//! Matches legacy `of_grants.py` canonical JSON + `ssh-keygen -Y verify` (namespace `"of-grant"`,
//! principal `"tenant"`), with `SSH_AUTH_SOCK=""` and `OF_AUTOMATION=1` so the owner's SSH agent
//! is never touched.
//!
//! Security invariants:
//! - Verifies EVERY grant's Ed25519 signature BEFORE filtering revoked/expired (prevents tampering
//!   a signed `deny` grant with `revoked: true` or an expired timestamp).
//! - Validates OpenSSH pubkey lines (no newlines/options injection).
//! - Uses atomic `0o700` temp dirs with random UUIDv4 names (`EEXIST` fails closed).
//! - Parses `expires` strictly via RFC3339 (`DateTime::parse_from_rfc3339`), failing closed on invalid non-null values.
//! - Bounds in-process verification cache to `MAX_CACHE_ENTRIES` and ignores `BrokenPipe` on child stdin.

use crate::{read_regular_string, safe_join_rel, FILE_MAX};
use anyhow::{anyhow, bail, Context, Result};
use chrono::{DateTime, Utc};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, DirBuilder};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use uuid::Uuid;

const ED_PREFIX: &str = "ssh-ed25519:";
const NAMESPACE: &str = "of-grant";
const PRINCIPAL: &str = "tenant";
const MAX_CACHE_ENTRIES: usize = 4096;

static VERIFY_CACHE: OnceLock<Mutex<HashMap<(String, String, Vec<String>), bool>>> = OnceLock::new();

struct TempDirGuard(PathBuf);
impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Deterministic canonical JSON matching Python:
/// `json.dumps({k: v for k, v in grant.items() if k != "signature"}, sort_keys=True, separators=(",", ":"), ensure_ascii=False)`
pub fn canonical_grant_json(grant: &Value) -> Result<Vec<u8>> {
    let Some(map) = grant.as_object() else {
        bail!("grant entry must be an object");
    };
    let mut filtered = serde_json::Map::new();
    for (k, v) in map {
        if k != "signature" {
            filtered.insert(k.clone(), v.clone());
        }
    }
    let mut out = String::new();
    write_canonical(&Value::Object(filtered), &mut out)?;
    Ok(out.into_bytes())
}

fn write_canonical(v: &Value, out: &mut String) -> Result<()> {
    match v {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => out.push_str(&n.to_string()),
        Value::String(s) => out.push_str(&serde_json::to_string(s)?),
        Value::Array(arr) => {
            out.push('[');
            for (i, item) in arr.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_canonical(item, out)?;
            }
            out.push(']');
        }
        Value::Object(map) => {
            let sorted: BTreeMap<&String, &Value> = map.iter().collect();
            out.push('{');
            for (i, (k, val)) in sorted.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::to_string(k)?);
                out.push(':');
                write_canonical(val, out)?;
            }
            out.push('}');
        }
    }
    Ok(())
}

/// Minimal strict RFC 4648 base64 decoder (zero external crate dependency).
fn decode_base64(input: &str) -> Result<Vec<u8>> {
    let bytes: Vec<u8> = input
        .bytes()
        .filter(|b| !b.is_ascii_whitespace())
        .collect();
    if bytes.is_empty() || bytes.len() % 4 != 0 {
        bail!("invalid base64 length");
    }
    fn val(b: u8) -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let mut out = Vec::with_capacity((bytes.len() / 4) * 3);
    for (idx, chunk) in bytes.chunks_exact(4).enumerate() {
        let is_last = (idx + 1) * 4 == bytes.len();
        let a = val(chunk[0]).ok_or_else(|| anyhow!("invalid base64 char"))?;
        let b = val(chunk[1]).ok_or_else(|| anyhow!("invalid base64 char"))?;
        let pad2 = chunk[2] == b'=';
        let pad3 = chunk[3] == b'=';
        if (pad2 || pad3) && !is_last {
            bail!("unexpected base64 padding");
        }
        if pad2 && !pad3 {
            bail!("malformed base64 padding");
        }
        out.push((a << 2) | (b >> 4));
        if !pad2 {
            let c = val(chunk[2]).ok_or_else(|| anyhow!("invalid base64 char"))?;
            out.push((b << 4) | (c >> 2));
            if !pad3 {
                let d = val(chunk[3]).ok_or_else(|| anyhow!("invalid base64 char"))?;
                out.push((c << 6) | d);
            }
        }
    }
    Ok(out)
}

/// Strictly validate an OpenSSH public key line (`<key-type> <base64>[ <comment>]`)
/// and reject control characters / newlines that could inject extra entries into `allowed_signers`.
fn sanitize_pubkey_line(line: &str) -> Result<String> {
    if line.contains('\n') || line.contains('\r') || line.bytes().any(|b| b < 0x20 || b == 0x7f) {
        bail!("invalid control character in grant public key");
    }
    let trimmed = line.trim();
    let mut parts = trimmed.split_whitespace();
    let ktype = parts.next().ok_or_else(|| anyhow!("empty grant public key"))?;
    let kblob = parts.next().ok_or_else(|| anyhow!("grant public key missing key material"))?;
    if !matches!(ktype, "ssh-ed25519" | "sk-ssh-ed25519@openssh.com") {
        bail!("unsupported grant public key type {ktype:?}");
    }
    decode_base64(kblob).context("invalid base64 in grant public key")?;
    // Emit strictly `<type> <base64>` (strip comments so no weird characters reach allowed_signers)
    Ok(format!("{ktype} {kblob}"))
}

fn parse_pubkey_text(txt: &str) -> Result<Vec<String>> {
    let mut keys = Vec::new();
    for line in txt.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        keys.push(sanitize_pubkey_line(t)?);
    }
    Ok(keys)
}

/// Load pinned trusted grant Ed25519 public keys from:
/// 1. `OF_GRANT_PUBKEY` (literal single-line OpenSSH key OR path to regular `.pub` file), else
/// 2. `$OF_CONFIG_DIR/grant_ed25519.pub` or `$HOME/.config/of/grant_ed25519.pub`.
pub fn load_trusted_pubkeys() -> Result<Vec<String>> {
    if let Ok(raw) = std::env::var("OF_GRANT_PUBKEY") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            if trimmed.starts_with("ssh-") || trimmed.starts_with("sk-ssh-") {
                return Ok(vec![sanitize_pubkey_line(trimmed)?]);
            }
            let p = PathBuf::from(trimmed);
            let txt = read_regular_string(&p, 64 * 1024)
                .with_context(|| format!("reading OF_GRANT_PUBKEY {}", p.display()))?;
            let keys = parse_pubkey_text(&txt)?;
            if !keys.is_empty() {
                return Ok(keys);
            }
        }
    }
    let cfg_dir = if let Ok(d) = std::env::var("OF_CONFIG_DIR") {
        PathBuf::from(d)
    } else if let Ok(h) = std::env::var("HOME") {
        PathBuf::from(h).join(".config/of")
    } else {
        return Ok(vec![]);
    };
    let pub_path = cfg_dir.join("grant_ed25519.pub");
    if !pub_path.exists() {
        return Ok(vec![]);
    }
    let txt = read_regular_string(&pub_path, 64 * 1024)
        .with_context(|| format!("reading {}", pub_path.display()))?;
    parse_pubkey_text(&txt)
}

/// Cryptographically verify a single grant's `ssh-ed25519:<base64(SSHSIG)>` signature
/// using `ssh-keygen -Y verify` with `SSH_AUTH_SOCK=""` and `OF_AUTOMATION=1`.
pub fn verify_grant_signature(grant: &Value, pubkeys: &[String]) -> Result<bool> {
    let sig_str = grant.get("signature").and_then(|v| v.as_str()).unwrap_or("");
    let Some(b64) = sig_str.strip_prefix(ED_PREFIX) else {
        return Ok(false);
    };
    if pubkeys.is_empty() {
        bail!("no trusted grant Ed25519 public key configured (~/.config/of/grant_ed25519.pub)");
    }
    let clean_keys: Vec<String> = pubkeys
        .iter()
        .map(|k| sanitize_pubkey_line(k))
        .collect::<Result<_>>()?;

    let data = canonical_grant_json(grant)?;
    let data_hash = format!("{:x}", Sha256::digest(&data));
    let cache_key = (data_hash, sig_str.to_string(), clean_keys.clone());

    let cache = VERIFY_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(&cached) = cache.lock().unwrap().get(&cache_key) {
        return Ok(cached);
    }

    let sig_bytes = match decode_base64(b64) {
        Ok(b) => b,
        Err(_) => {
            cache_insert(cache, cache_key, false);
            return Ok(false);
        }
    };

    // Atomic 0o700 temp dir with random UUIDv7 name (fails on EEXIST, immune to /tmp symlink races)
    let tmp_dir = std::env::temp_dir().join(format!("of-grant-verify-{}", Uuid::now_v7()));
    let mut builder = DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .create(&tmp_dir)
        .with_context(|| format!("creating temp dir {}", tmp_dir.display()))?;
    let _guard = TempDirGuard(tmp_dir.clone());

    let allowed_path = tmp_dir.join("allowed");
    let sig_path = tmp_dir.join("sig");
    {
        let mut allowed = String::new();
        for k in &clean_keys {
            allowed.push_str(&format!("{PRINCIPAL} namespaces=\"{NAMESPACE}\" {k}\n"));
        }
        fs::write(&allowed_path, allowed)?;
        fs::write(&sig_path, &sig_bytes)?;
    }

    let mut child = Command::new("/usr/bin/ssh-keygen")
        .args([
            "-Y",
            "verify",
            "-f",
            allowed_path.to_str().ok_or_else(|| anyhow!("non-utf8 temp path"))?,
            "-I",
            PRINCIPAL,
            "-n",
            NAMESPACE,
            "-s",
            sig_path.to_str().ok_or_else(|| anyhow!("non-utf8 temp path"))?,
        ])
        .env_remove("SSH_AUTH_SOCK")
        .env("SSH_AUTH_SOCK", "")
        .env("OF_AUTOMATION", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("spawning ssh-keygen -Y verify")?;

    // Ignore BrokenPipe if ssh-keygen rejects a malformed signature early; always wait() to avoid zombies.
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(&data);
    }
    let status = child.wait()?;
    let ok = status.success();
    cache_insert(cache, cache_key, ok);
    Ok(ok)
}

fn cache_insert(
    cache: &Mutex<HashMap<(String, String, Vec<String>), bool>>,
    key: (String, String, Vec<String>),
    val: bool,
) {
    let mut guard = cache.lock().unwrap();
    if guard.len() >= MAX_CACHE_ENTRIES {
        guard.clear();
    }
    guard.insert(key, val);
}

#[derive(Debug, Clone)]
pub struct GrantsSummary {
    pub total: usize,
    pub verified: usize,
    pub active: usize,
    pub invalid_ids: Vec<String>,
}

/// Strict active check with RFC3339 timestamp parsing (fails closed on invalid non-null `expires`).
pub fn is_grant_currently_active(g: &Value, now: DateTime<Utc>) -> Result<bool> {
    if let Some(rev) = g.get("revoked") {
        match rev {
            Value::Null | Value::Bool(false) => {}
            Value::String(s) if s.is_empty() => {}
            _ => return Ok(false),
        }
    }
    if let Some(exp_val) = g.get("expires") {
        match exp_val {
            Value::Null => {}
            Value::String(s) if s.is_empty() => {}
            Value::String(s) => {
                let dt = DateTime::parse_from_rfc3339(s)
                    .with_context(|| format!("invalid RFC3339 expires timestamp {s:?}"))?
                    .with_timezone(&Utc);
                if dt <= now {
                    return Ok(false);
                }
            }
            other => bail!("invalid non-string expires value {other:?}"),
        }
    }
    Ok(true)
}

/// Cryptographically verify EVERY grant in `<project>/registry/grants.yaml` (including expired/revoked).
pub fn audit_grants_file(project: &Path, now_iso: Option<&str>) -> Result<GrantsSummary> {
    let gp = safe_join_rel(project, "registry/grants.yaml")?;
    if !gp.exists() {
        return Ok(GrantsSummary { total: 0, verified: 0, active: 0, invalid_ids: vec![] });
    }
    let raw = read_regular_string(&gp, FILE_MAX)?;
    let doc: Value = serde_yaml::from_str(&raw)?;
    let list = doc.get("grants").and_then(|v| v.as_array()).cloned().unwrap_or_default();
    let pubkeys = load_trusted_pubkeys()?;
    let now = match now_iso {
        Some(s) => DateTime::parse_from_rfc3339(s)?.with_timezone(&Utc),
        None => Utc::now(),
    };

    let mut verified = 0;
    let mut active = 0;
    let mut invalid_ids = Vec::new();
    for g in &list {
        let gid = g.get("id").and_then(|v| v.as_str()).unwrap_or("?").to_string();
        if verify_grant_signature(g, &pubkeys)? {
            verified += 1;
            if is_grant_currently_active(g, now)? {
                active += 1;
            }
        } else {
            invalid_ids.push(gid);
        }
    }
    Ok(GrantsSummary {
        total: list.len(),
        verified,
        active,
        invalid_ids,
    })
}

/// Load all currently active, unrevoked, non-expired grants from `<project>/registry/grants.yaml`.
/// ALWAYS verifies EVERY grant's Ed25519 signature BEFORE filtering revoked/expired, so tampering
/// a signed `deny` grant with `revoked: true` or an expired date fails closed.
pub fn load_active_grants(project: &Path) -> Result<Value> {
    let gp = safe_join_rel(project, "registry/grants.yaml")?;
    if !gp.exists() {
        return Ok(Value::Array(vec![]));
    }
    let raw = read_regular_string(&gp, FILE_MAX)?;
    let doc: Value = serde_yaml::from_str(&raw)?;
    let Some(list) = doc.get("grants").and_then(|v| v.as_array()) else {
        return Ok(Value::Array(vec![]));
    };

    let now = Utc::now();
    let pubkeys = load_trusted_pubkeys()?;
    let mut active = Vec::new();

    for g in list {
        let gid = g.get("id").and_then(|v| v.as_str()).unwrap_or("?");
        // 1. ALWAYS verify cryptographic signature FIRST (even on revoked/expired entries!)
        if !verify_grant_signature(g, &pubkeys)? {
            bail!("registry/grants.yaml: grant {gid:?} failed Ed25519 signature verification");
        }
        // 2. Then filter revoked / expired strictly via RFC3339
        if is_grant_currently_active(g, now)? {
            active.push(g.clone());
        }
    }

    Ok(Value::Array(active))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn canonical_json_sorts_keys_recursively_and_strips_signature() {
        let g = json!({
            "signature": "ssh-ed25519:abc",
            "scope": { "to_positions": ["a"], "to_org": ["b"] },
            "id": "g-1",
            "note": "«Approved»"
        });
        let s = String::from_utf8(canonical_grant_json(&g).unwrap()).unwrap();
        assert_eq!(
            s,
            r#"{"id":"g-1","note":"«Approved»","scope":{"to_org":["b"],"to_positions":["a"]}}"#
        );
    }

    #[test]
    fn pubkey_sanitizer_blocks_newline_injection() {
        assert!(sanitize_pubkey_line("ssh-ed25519 AAAAC3NzaC1lZDI1NTE5\nattacker ssh-ed25519 AAAA").is_err());
        assert!(sanitize_pubkey_line("ssh-rsa AAAAB3NzaC1yc2E=").is_err());
    }

    #[test]
    fn ed25519_keygen_sign_and_verify_roundtrip_and_tamper_detection() {
        let dir = std::env::temp_dir().join(format!("of-grant-test-{}", Uuid::now_v7()));
        fs::create_dir_all(&dir).unwrap();
        let _guard = TempDirGuard(dir.clone());

        let key_path = dir.join("test_ed25519");
        let st = Command::new("ssh-keygen")
            .args(["-q", "-t", "ed25519", "-N", "", "-f", key_path.to_str().unwrap()])
            .env_remove("SSH_AUTH_SOCK")
            .env("SSH_AUTH_SOCK", "")
            .status()
            .expect("ssh-keygen keygen");
        assert!(st.success());

        let pubkey = fs::read_to_string(dir.join("test_ed25519.pub")).unwrap().trim().to_string();
        let mut grant = json!({
            "id": "g-test-1",
            "subject": "of_platform",
            "effect": "deny",
            "tier": "act_and_report",
            "scope": { "commands": ["of grant *"] },
            "expires": null,
            "revoked": null
        });

        let msg_path = dir.join("grant.msg");
        fs::write(&msg_path, canonical_grant_json(&grant).unwrap()).unwrap();
        let st2 = Command::new("ssh-keygen")
            .args(["-Y", "sign", "-q", "-f", key_path.to_str().unwrap(), "-n", NAMESPACE, msg_path.to_str().unwrap()])
            .env_remove("SSH_AUTH_SOCK")
            .env("SSH_AUTH_SOCK", "")
            .status()
            .expect("ssh-keygen sign");
        assert!(st2.success());

        let sig_raw = fs::read(dir.join("grant.msg.sig")).unwrap();
        const TBL: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut b64 = String::new();
        for chunk in sig_raw.chunks(3) {
            let b0 = chunk[0] as u32;
            let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
            let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
            let n = (b0 << 16) | (b1 << 8) | b2;
            b64.push(TBL[((n >> 18) & 63) as usize] as char);
            b64.push(TBL[((n >> 12) & 63) as usize] as char);
            b64.push(if chunk.len() > 1 { TBL[((n >> 6) & 63) as usize] as char } else { '=' });
            b64.push(if chunk.len() > 2 { TBL[(n & 63) as usize] as char } else { '=' });
        }
        grant["signature"] = Value::String(format!("{ED_PREFIX}{b64}"));

        // Valid signature passes
        assert!(verify_grant_signature(&grant, &[pubkey.clone()]).unwrap());

        // Tampering `revoked: true` on a signed deny grant fails signature verification!
        let mut tampered_revoked = grant.clone();
        tampered_revoked["revoked"] = Value::Bool(true);
        assert!(!verify_grant_signature(&tampered_revoked, &[pubkey]).unwrap());
    }
}
