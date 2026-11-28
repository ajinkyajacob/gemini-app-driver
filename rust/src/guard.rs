use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::bytes::Regex;
use serde::{Deserialize, Deserializer, Serialize};
use sha2::{Digest, Sha256};

use crate::error::{DriverError, Result};
use crate::paths::{InstallInfo, resolve_install};

const MAX_ASAR_HEADER_BYTES: usize = 32 * 1024 * 1024;
const MAX_RSRC_BYTES: usize = 16 * 1024 * 1024;
const MAX_MANIFEST_SPAN_BYTES: usize = 4096;

static GUARD_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?-u)[A-Za-z_$][A-Za-z0-9_$]*\.app\.isPackaged&&[A-Za-z_$][A-Za-z0-9_$]*!=="dev""#)
        .expect("valid guard regex")
});

static PATCHED_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?-u)!1 {2,},process\.argv,process\.execArgv\)").expect("valid patched regex")
});

fn de_string_or_u64<'de, D>(deserializer: D) -> std::result::Result<Option<u64>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum StringOrU64 {
        Str(String),
        Num(u64),
    }

    let opt = Option::<StringOrU64>::deserialize(deserializer)?;
    match opt {
        None => Ok(None),
        Some(StringOrU64::Num(n)) => Ok(Some(n)),
        Some(StringOrU64::Str(s)) => s
            .parse::<u64>()
            .map(Some)
            .map_err(serde::de::Error::custom),
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct AsarIntegrityNode {
    pub algorithm: Option<String>,
    pub hash: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct AsarNode {
    pub files: Option<BTreeMap<String, AsarNode>>,
    #[serde(default, deserialize_with = "de_string_or_u64")]
    pub offset: Option<u64>,
    pub size: Option<u64>,
    pub unpacked: Option<bool>,
    pub integrity: Option<AsarIntegrityNode>,
}

#[derive(Debug, Clone)]
pub struct AsarHeader {
    pub header_size: usize,
    pub header_str: String,
    pub header: AsarNode,
    pub header_sha256: String,
    pub base_offset: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AsarIntegrityManifest {
    pub file: Option<String>,
    pub alg: Option<String>,
    pub value: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AsarIntegrityResult {
    pub protected: bool,
    pub valid: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected_header_hash: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actual_header_hash: Option<String>,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum GuardState {
    Patched,
    Unpatched,
    Unknown,
}

impl GuardState {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Patched => "patched",
            Self::Unpatched => "unpatched",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GuardStatus {
    pub state: GuardState,
    pub integrity_protected: bool,
    pub integrity_manifest: Option<AsarIntegrityManifest>,
    #[serde(flatten)]
    pub install: InstallInfo,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ApplyGuardResult {
    pub changed: bool,
    pub state: GuardState,
    pub integrity_protected: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub integrity_manifest: Option<AsarIntegrityManifest>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub offset: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backup_path: Option<PathBuf>,
    #[serde(flatten)]
    pub install: InstallInfo,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RestoreGuardResult {
    pub changed: bool,
    pub state: GuardState,
    #[serde(flatten)]
    pub install: InstallInfo,
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

pub fn read_asar_header(asar_path: &Path) -> Option<AsarHeader> {
    let mut file = File::open(asar_path).ok()?;
    let mut prefix = [0u8; 16];
    file.read_exact(&mut prefix).ok()?;
    let header_size = u32::from_le_bytes(prefix[12..16].try_into().ok()?) as usize;
    if header_size == 0 || header_size > MAX_ASAR_HEADER_BYTES {
        return None;
    }
    let mut header_buf = vec![0u8; header_size];
    file.read_exact(&mut header_buf).ok()?;
    let header_sha256 = sha256_hex(&header_buf);
    let header_str = String::from_utf8(header_buf).ok()?;
    let header: AsarNode = serde_json::from_str(&header_str).ok()?;
    let base_offset = 16 + ((header_size + 3) & !3);
    Some(AsarHeader {
        header_size,
        header_str,
        header,
        header_sha256,
        base_offset,
    })
}

/// Electron embeds ASAR integrity metadata in the Windows PE `.rsrc` section as JSON:
/// `[{"file":"resources\\app.asar","alg":"SHA256","value":"<hex>"}]`.
pub fn read_exe_asar_integrity(exe_path: &Path) -> Option<AsarIntegrityManifest> {
    if !exe_path.exists() {
        return None;
    }
    let mut file = File::open(exe_path).ok()?;
    let mut hdr = Vec::with_capacity(4096);
    file.by_ref().take(4096).read_to_end(&mut hdr).ok()?;
    let bytes_read = hdr.len();
    if bytes_read < 64 || u16::from_le_bytes([hdr[0], hdr[1]]) != 0x5a4d {
        return None;
    }
    let pe_off = u32::from_le_bytes(hdr[0x3c..0x40].try_into().ok()?) as usize;
    if pe_off + 24 >= bytes_read || &hdr[pe_off..pe_off + 4] != b"PE\0\0" {
        return None;
    }

    let num_sec = u16::from_le_bytes([hdr[pe_off + 6], hdr[pe_off + 7]]) as usize;
    let opt_size = u16::from_le_bytes([hdr[pe_off + 20], hdr[pe_off + 21]]) as usize;
    let sec_table = pe_off + 24 + opt_size;

    let mut rsrc_ptr = 0u64;
    let mut rsrc_size = 0usize;
    for i in 0..num_sec {
        let off = sec_table + i * 40;
        if off + 40 > bytes_read {
            break;
        }
        let raw_name = &hdr[off..off + 8];
        let trimmed = raw_name
            .iter()
            .position(|&b| b == 0)
            .map(|end| &raw_name[..end])
            .unwrap_or(raw_name);
        if trimmed == b".rsrc" {
            rsrc_size = u32::from_le_bytes(hdr[off + 16..off + 20].try_into().ok()?) as usize;
            rsrc_ptr = u32::from_le_bytes(hdr[off + 20..off + 24].try_into().ok()?) as u64;
            break;
        }
    }

    if rsrc_ptr == 0 || rsrc_size == 0 || rsrc_size > MAX_RSRC_BYTES {
        return None;
    }

    file.seek(SeekFrom::Start(rsrc_ptr)).ok()?;
    let mut rsrc = vec![0u8; rsrc_size];
    file.read_exact(&mut rsrc).ok()?;

    let marker = br#""resources\\app.asar""#;
    let idx = rsrc.windows(marker.len()).position(|w| w == marker)?;

    let start = rsrc[..idx].iter().rposition(|&b| b == b'[')?;
    let end = idx + rsrc[idx..].iter().position(|&b| b == b']')?;
    if end < start || end - start > MAX_MANIFEST_SPAN_BYTES {
        return None;
    }

    let slice = std::str::from_utf8(&rsrc[start..=end]).ok()?;
    let entries: Vec<AsarIntegrityManifest> = serde_json::from_str(slice).ok()?;
    entries
        .iter()
        .find(|entry| {
            entry
                .file
                .as_deref()
                .map(|f| f.to_ascii_lowercase().ends_with("app.asar"))
                .unwrap_or(false)
        })
        .cloned()
        .or_else(|| entries.into_iter().next())
}

fn verify_node_integrity(buf: &[u8], base_offset: usize, node: &AsarNode, rel: &str) -> Option<String> {
    if let Some(files) = &node.files {
        for (k, v) in files {
            let next_rel = if rel.is_empty() {
                k.clone()
            } else {
                format!("{rel}/{k}")
            };
            if let Some(err) = verify_node_integrity(buf, base_offset, v, &next_rel) {
                return Some(err);
            }
        }
        return None;
    }

    if !node.unpacked.unwrap_or(false)
        && let Some(integrity) = &node.integrity
        && let Some(expected_hash) = &integrity.hash
    {
        let offset = node.offset.unwrap_or(0) as usize;
        let size = node.size.unwrap_or(0) as usize;
        let start = base_offset.saturating_add(offset);
        let end = start.saturating_add(size);
        if end > buf.len() {
            return Some(format!("{rel}: out-of-bounds slice ({start}..{end} > {})", buf.len()));
        }
        let actual = sha256_hex(&buf[start..end]);
        if !actual.eq_ignore_ascii_case(expected_hash) {
            return Some(format!(
                "{rel}: hash mismatch (got {actual}, expected {expected_hash})"
            ));
        }
    }
    None
}

pub fn verify_asar_integrity(install: &InstallInfo) -> AsarIntegrityResult {
    let manifest = read_exe_asar_integrity(&install.app_exe);
    let Some(parsed) = read_asar_header(&install.asar_path) else {
        return AsarIntegrityResult {
            protected: manifest.is_some(),
            valid: false,
            expected_header_hash: None,
            actual_header_hash: None,
            reason: Some("invalid app.asar header".to_string()),
        };
    };

    let Some(manifest) = manifest else {
        return AsarIntegrityResult {
            protected: false,
            valid: true,
            expected_header_hash: None,
            actual_header_hash: None,
            reason: None,
        };
    };

    let expected_header_hash = manifest
        .value
        .as_deref()
        .unwrap_or("")
        .to_ascii_lowercase();
    if !expected_header_hash.is_empty() && parsed.header_sha256 != expected_header_hash {
        return AsarIntegrityResult {
            protected: true,
            valid: false,
            expected_header_hash: Some(expected_header_hash),
            actual_header_hash: Some(parsed.header_sha256),
            reason: Some("app.asar header hash does not match Gemini.exe integrity manifest".to_string()),
        };
    }

    let buf = match fs::read(&install.asar_path) {
        Ok(bytes) => bytes,
        Err(err) => {
            return AsarIntegrityResult {
                protected: true,
                valid: false,
                expected_header_hash: Some(expected_header_hash),
                actual_header_hash: Some(parsed.header_sha256),
                reason: Some(format!("failed to read app.asar: {err}")),
            };
        }
    };

    if let Some(file_err) = verify_node_integrity(&buf, parsed.base_offset, &parsed.header, "") {
        return AsarIntegrityResult {
            protected: true,
            valid: false,
            expected_header_hash: Some(expected_header_hash),
            actual_header_hash: Some(parsed.header_sha256),
            reason: Some(file_err),
        };
    }

    AsarIntegrityResult {
        protected: true,
        valid: true,
        expected_header_hash: Some(expected_header_hash),
        actual_header_hash: Some(parsed.header_sha256),
        reason: None,
    }
}

pub fn guard_status_for(install: &InstallInfo) -> Result<GuardStatus> {
    let integrity_manifest = read_exe_asar_integrity(&install.app_exe);
    let integrity_protected = integrity_manifest.is_some();
    let bytes = fs::read(&install.asar_path)?;

    let state = if PATCHED_PATTERN.is_match(&bytes) {
        GuardState::Patched
    } else if GUARD_PATTERN.is_match(&bytes) {
        GuardState::Unpatched
    } else {
        GuardState::Unknown
    };

    Ok(GuardStatus {
        state,
        integrity_protected,
        integrity_manifest,
        install: install.clone(),
    })
}

pub fn guard_status() -> Result<GuardStatus> {
    let install = resolve_install()?;
    guard_status_for(&install)
}

pub fn backup_path_for(asar_path: &Path) -> PathBuf {
    let mut os = asar_path.as_os_str().to_os_string();
    os.push(".driver-backup");
    PathBuf::from(os)
}

fn tmp_path_for(asar_path: &Path) -> PathBuf {
    let mut os = asar_path.as_os_str().to_os_string();
    os.push(".driver-tmp");
    PathBuf::from(os)
}

pub fn apply_guard_for(install: &InstallInfo) -> Result<ApplyGuardResult> {
    let status = guard_status_for(install)?;
    if status.integrity_protected {
        return Err(DriverError::Guard(format!(
            "Gemini v{} enforces Electron ASAR integrity validation in Gemini.exe; app.asar cannot be patched without triggering an ASAR Integrity Violation. Use UIA mode instead.",
            install.version
        )));
    }
    if status.state == GuardState::Patched {
        return Ok(ApplyGuardResult {
            changed: false,
            state: GuardState::Patched,
            integrity_protected: status.integrity_protected,
            integrity_manifest: status.integrity_manifest,
            offset: None,
            backup_path: None,
            install: install.clone(),
        });
    }
    if status.state == GuardState::Unknown {
        return Err(DriverError::Guard(format!(
            "Unsupported Gemini build {}: the debug-switch guard signature was not found in app.asar. Update gemini-app-driver for this version.",
            install.version
        )));
    }

    let mut bytes = fs::read(&install.asar_path)?;
    let matches: Vec<_> = GUARD_PATTERN.find_iter(&bytes).collect();
    if matches.is_empty() {
        return Err(DriverError::Guard(
            "Guard signature disappeared while patching.".to_string(),
        ));
    }
    if matches.len() > 1 {
        return Err(DriverError::Guard(
            "Guard signature is not unique; refusing to patch.".to_string(),
        ));
    }

    let (m_start, m_end) = (matches[0].start(), matches[0].end());
    let sig_len = m_end - m_start;
    let mut replacement = Vec::with_capacity(sig_len);
    replacement.extend_from_slice(b"!1");
    replacement.resize(sig_len, b' ');

    let backup = backup_path_for(&install.asar_path);
    if !backup.exists() {
        fs::copy(&install.asar_path, &backup)?;
    }

    bytes[m_start..m_end].copy_from_slice(&replacement);
    let tmp = tmp_path_for(&install.asar_path);
    if let Err(err) = fs::write(&tmp, &bytes).and_then(|_| fs::rename(&tmp, &install.asar_path)) {
        let _ = fs::remove_file(&tmp);
        return Err(DriverError::Guard(format!(
            "Could not patch app.asar ({err}). Close Gemini completely and retry."
        )));
    }

    Ok(ApplyGuardResult {
        changed: true,
        state: GuardState::Patched,
        integrity_protected: status.integrity_protected,
        integrity_manifest: status.integrity_manifest,
        offset: Some(m_start),
        backup_path: Some(backup),
        install: install.clone(),
    })
}

pub fn apply_guard() -> Result<ApplyGuardResult> {
    let install = resolve_install()?;
    apply_guard_for(&install)
}

pub fn restore_guard_for(install: &InstallInfo) -> Result<RestoreGuardResult> {
    let backup = backup_path_for(&install.asar_path);
    if !backup.exists() {
        let state = guard_status_for(install)?.state;
        return Ok(RestoreGuardResult {
            changed: false,
            state,
            install: install.clone(),
        });
    }

    let tmp = tmp_path_for(&install.asar_path);
    if let Err(err) = fs::copy(&backup, &tmp).and_then(|_| fs::rename(&tmp, &install.asar_path)) {
        let _ = fs::remove_file(&tmp);
        return Err(DriverError::Guard(format!(
            "Could not restore app.asar ({err}). Close Gemini completely and retry."
        )));
    }
    let _ = fs::remove_file(&backup);

    Ok(RestoreGuardResult {
        changed: true,
        state: GuardState::Unpatched,
        install: install.clone(),
    })
}

pub fn restore_guard() -> Result<RestoreGuardResult> {
    let install = resolve_install()?;
    restore_guard_for(&install)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn build_synthetic_asar(files: &[(&str, &[u8])]) -> (Vec<u8>, String) {
        let mut payload = Vec::new();
        let mut file_entries = serde_json::Map::new();

        for (name, content) in files {
            let offset = payload.len();
            payload.extend_from_slice(content);
            let hash = sha256_hex(content);
            let mut entry = serde_json::Map::new();
            entry.insert("offset".to_string(), serde_json::Value::String(offset.to_string()));
            entry.insert("size".to_string(), serde_json::Value::Number((content.len() as u64).into()));
            let mut integrity = serde_json::Map::new();
            integrity.insert("algorithm".to_string(), serde_json::Value::String("SHA256".to_string()));
            integrity.insert("hash".to_string(), serde_json::Value::String(hash));
            entry.insert("integrity".to_string(), serde_json::Value::Object(integrity));
            file_entries.insert((*name).to_string(), serde_json::Value::Object(entry));
        }

        let mut root = serde_json::Map::new();
        root.insert("files".to_string(), serde_json::Value::Object(file_entries));
        let header_json = serde_json::to_vec(&serde_json::Value::Object(root)).unwrap();
        let header_sha = sha256_hex(&header_json);
        let header_size = header_json.len() as u32;
        let aligned_len = (header_json.len() + 3) & !3;

        let mut asar = Vec::new();
        asar.extend_from_slice(&4u32.to_le_bytes());
        asar.extend_from_slice(&(aligned_len as u32 + 8).to_le_bytes());
        asar.extend_from_slice(&(aligned_len as u32 + 4).to_le_bytes());
        asar.extend_from_slice(&header_size.to_le_bytes());
        asar.extend_from_slice(&header_json);
        asar.resize(16 + aligned_len, 0);
        asar.extend_from_slice(&payload);
        (asar, header_sha)
    }

    fn build_synthetic_pe(header_sha: &str) -> Vec<u8> {
        let pe_off = 0x80usize;
        let num_sec = 1u16;
        let opt_size = 0xf0u16;
        let sec_table = pe_off + 24 + opt_size as usize;
        let rsrc_ptr = 0x400usize;
        let manifest = format!(
            "[{{\"file\":\"resources\\\\app.asar\",\"alg\":\"SHA256\",\"value\":\"{header_sha}\"}}]"
        );
        let rsrc_bytes = [b"PAD".as_slice(), manifest.as_bytes(), b"\0"].concat();

        let mut exe = vec![0u8; rsrc_ptr + rsrc_bytes.len()];
        exe[0..2].copy_from_slice(b"MZ");
        exe[0x3c..0x40].copy_from_slice(&(pe_off as u32).to_le_bytes());
        exe[pe_off..pe_off + 4].copy_from_slice(b"PE\0\0");
        exe[pe_off + 6..pe_off + 8].copy_from_slice(&num_sec.to_le_bytes());
        exe[pe_off + 20..pe_off + 22].copy_from_slice(&opt_size.to_le_bytes());

        exe[sec_table..sec_table + 8].copy_from_slice(b".rsrc\0\0\0");
        exe[sec_table + 16..sec_table + 20].copy_from_slice(&(rsrc_bytes.len() as u32).to_le_bytes());
        exe[sec_table + 20..sec_table + 24].copy_from_slice(&(rsrc_ptr as u32).to_le_bytes());
        exe[rsrc_ptr..rsrc_ptr + rsrc_bytes.len()].copy_from_slice(&rsrc_bytes);
        exe
    }

    fn dummy_install(dir: &Path, asar_bytes: &[u8], exe_bytes: Option<&[u8]>) -> InstallInfo {
        let resources = dir.join("resources");
        fs::create_dir_all(&resources).unwrap();
        let asar_path = resources.join("app.asar");
        fs::write(&asar_path, asar_bytes).unwrap();
        let app_exe = dir.join("Gemini.exe");
        if let Some(exe) = exe_bytes {
            fs::write(&app_exe, exe).unwrap();
        }
        InstallInfo {
            root: dir.to_path_buf(),
            version: "1.21.1".to_string(),
            version_dir: dir.to_path_buf(),
            asar_path,
            launcher_exe: dir.join("launcher.exe"),
            app_exe,
            user_data_dir: dir.join("userdata"),
        }
    }

    #[test]
    fn verifies_asar_and_pe_integrity_with_string_offsets() {
        let (asar, header_sha) = build_synthetic_asar(&[
            ("main.js", b"var x=guard(h.app.isPackaged&&ENV!==\"dev\",process.argv,process.execArgv);"),
            ("other.txt", b"hello world"),
        ]);
        let pe = build_synthetic_pe(&header_sha);
        let tmp = TempDir::new().unwrap();
        let install = dummy_install(tmp.path(), &asar, Some(&pe));

        let res = verify_asar_integrity(&install);
        assert!(res.protected);
        assert!(res.valid, "unexpected reason: {:?}", res.reason);

        let err = apply_guard_for(&install).unwrap_err();
        assert!(err.to_string().contains("ASAR integrity validation"));
    }

    #[test]
    fn patches_and_restores_legacy_asar_byte_for_byte() {
        let main_js = b"var X=vw(w.app.isPackaged&&N!==\"dev\",process.argv,process.execArgv);";
        let (asar, _) = build_synthetic_asar(&[("main.js", main_js)]);
        let tmp = TempDir::new().unwrap();
        let install = dummy_install(tmp.path(), &asar, None);

        assert_eq!(guard_status_for(&install).unwrap().state, GuardState::Unpatched);

        let applied = apply_guard_for(&install).unwrap();
        assert!(applied.changed);
        assert_eq!(applied.state, GuardState::Patched);
        let patched_bytes = fs::read(&install.asar_path).unwrap();
        assert_eq!(patched_bytes.len(), asar.len());
        assert_eq!(guard_status_for(&install).unwrap().state, GuardState::Patched);

        let restored = restore_guard_for(&install).unwrap();
        assert!(restored.changed);
        assert_eq!(restored.state, GuardState::Unpatched);
        assert_eq!(fs::read(&install.asar_path).unwrap(), asar);
    }

    #[test]
    fn refuses_non_unique_guard_signature() {
        let main_js = b"a.app.isPackaged&&b!==\"dev\"; c.app.isPackaged&&d!==\"dev\";";
        let (asar, _) = build_synthetic_asar(&[("main.js", main_js)]);
        let tmp = TempDir::new().unwrap();
        let install = dummy_install(tmp.path(), &asar, None);

        let err = apply_guard_for(&install).unwrap_err();
        assert!(err.to_string().contains("not unique"));
    }
}
