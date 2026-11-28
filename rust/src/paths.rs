use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::error::{DriverError, Result};

pub const APP_NAME: &str = "Gemini";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VersionDir {
    pub name: String,
    pub version: String,
    pub dir: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InstallInfo {
    pub root: PathBuf,
    pub version: String,
    pub version_dir: PathBuf,
    pub asar_path: PathBuf,
    pub launcher_exe: PathBuf,
    pub app_exe: PathBuf,
    pub user_data_dir: PathBuf,
}

pub fn gemini_root() -> PathBuf {
    let base = env::var_os("LOCALAPPDATA")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let home = env::var_os("USERPROFILE")
                .map(PathBuf::from)
                .unwrap_or_default();
            home.join("AppData").join("Local")
        });
    base.join("Google").join(APP_NAME)
}

pub fn user_data_dir() -> PathBuf {
    let base = env::var_os("APPDATA")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let home = env::var_os("USERPROFILE")
                .map(PathBuf::from)
                .unwrap_or_default();
            home.join("AppData").join("Roaming")
        });
    base.join(APP_NAME)
}

pub fn parse_version(name: &str) -> Option<Vec<u64>> {
    let mut parts = Vec::new();
    for part in name.split('.') {
        if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        parts.push(part.parse::<u64>().ok()?);
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts)
    }
}

pub fn compare_versions(a: &str, b: &str) -> std::cmp::Ordering {
    let left = parse_version(a).unwrap_or_default();
    let right = parse_version(b).unwrap_or_default();
    let max_len = left.len().max(right.len());
    for i in 0..max_len {
        let l = left.get(i).copied().unwrap_or(0);
        let r = right.get(i).copied().unwrap_or(0);
        match l.cmp(&r) {
            std::cmp::Ordering::Equal => continue,
            non_eq => return non_eq,
        }
    }
    std::cmp::Ordering::Equal
}

fn is_app_version_name(name: &str) -> Option<&str> {
    let rest = name.strip_prefix("app-")?;
    let mut segments = rest.split('.');
    let a = segments.next()?;
    let b = segments.next()?;
    let c = segments.next()?;
    if segments.next().is_some() {
        return None;
    }
    if [a, b, c]
        .iter()
        .all(|s| !s.is_empty() && s.bytes().all(|ch| ch.is_ascii_digit()))
    {
        Some(rest)
    } else {
        None
    }
}

pub fn find_version_dir_in(root: &Path) -> Result<VersionDir> {
    if !root.exists() {
        return Err(DriverError::NotInstalled(format!(
            "Gemini desktop app is not installed (missing {}).",
            root.display()
        )));
    }

    let mut versions: Vec<VersionDir> = fs::read_dir(root)?
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_type().map(|ft| ft.is_dir()).unwrap_or(false))
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            let version = is_app_version_name(&name)?.to_owned();
            Some(VersionDir {
                name,
                version,
                dir: entry.path(),
            })
        })
        .collect();

    versions.sort_by(|a, b| compare_versions(&a.version, &b.version));

    versions.pop().ok_or_else(|| {
        DriverError::NotInstalled(format!(
            "No app-<version> directory found in {}.",
            root.display()
        ))
    })
}

pub fn find_version_dir() -> Result<VersionDir> {
    find_version_dir_in(&gemini_root())
}

pub fn resolve_install_in(root: &Path, user_data: &Path) -> Result<InstallInfo> {
    let version_dir = find_version_dir_in(root)?;
    let asar_path = version_dir.dir.join("resources").join("app.asar");
    if !asar_path.exists() {
        return Err(DriverError::NotInstalled(format!(
            "app.asar not found at {}.",
            asar_path.display()
        )));
    }
    Ok(InstallInfo {
        root: root.to_path_buf(),
        version: version_dir.version,
        version_dir: version_dir.dir.clone(),
        asar_path,
        launcher_exe: root.join("Gemini.exe"),
        app_exe: version_dir.dir.join("Gemini.exe"),
        user_data_dir: user_data.to_path_buf(),
    })
}

pub fn resolve_install() -> Result<InstallInfo> {
    resolve_install_in(&gemini_root(), &user_data_dir())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cmp::Ordering;
    use tempfile::TempDir;

    #[test]
    fn numeric_version_ordering() {
        assert_eq!(compare_versions("1.9.0", "1.21.1"), Ordering::Less);
        assert_eq!(compare_versions("1.21.10", "1.21.2"), Ordering::Greater);
        assert_eq!(compare_versions("1.21.1", "1.21.1"), Ordering::Equal);
    }

    #[test]
    fn finds_newest_app_version_and_ignores_non_matching_dirs() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join("app-1.9.3/resources")).unwrap();
        fs::create_dir_all(root.join("app-1.21.1/resources")).unwrap();
        fs::create_dir_all(root.join("app-1.2.0/resources")).unwrap();
        fs::create_dir_all(root.join("app-beta")).unwrap();
        fs::write(root.join("app-1.21.1/resources/app.asar"), b"asar").unwrap();

        let install = resolve_install_in(root, Path::new("C:\\Users\\test\\AppData\\Roaming\\Gemini")).unwrap();
        assert_eq!(install.version, "1.21.1");
        assert_eq!(install.asar_path, root.join("app-1.21.1/resources/app.asar"));
        assert_eq!(install.launcher_exe, root.join("Gemini.exe"));
        assert_eq!(install.app_exe, root.join("app-1.21.1/Gemini.exe"));
    }
}
