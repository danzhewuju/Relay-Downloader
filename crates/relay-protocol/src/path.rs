//! Portable relative-path rules shared by both ends.
//!
//! Protocol paths always use `/`. The rules are deliberately a little stricter
//! than any single platform: a manifest that both Windows and Linux can safely
//! materialise is the only thing the server should ever publish.

use std::collections::{HashMap, HashSet};
use std::fmt;

pub const MAX_PATH_BYTES: usize = 4096;
pub const MAX_COMPONENT_BYTES: usize = 255;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathValidationError {
    pub reason: &'static str,
}

impl PathValidationError {
    fn new(reason: &'static str) -> Self {
        Self { reason }
    }
}

impl fmt::Display for PathValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.reason)
    }
}

impl std::error::Error for PathValidationError {}

const WINDOWS_RESERVED: &[&str] = &[
    "con", "prn", "aux", "nul", "clock$", "com1", "com2", "com3", "com4", "com5", "com6", "com7",
    "com8", "com9", "lpt1", "lpt2", "lpt3", "lpt4", "lpt5", "lpt6", "lpt7", "lpt8", "lpt9",
];

/// Validate one protocol-relative path (for example `weights/model-00001.gguf`).
///
/// Rejected: absolute paths, drive letters, backslashes, `.`/`..` segments,
/// empty segments, Windows-reserved device names, Windows-invalid characters,
/// trailing dots/spaces, control characters and over-long paths.
pub fn validate_relative_path(path: &str) -> Result<(), PathValidationError> {
    if path.is_empty() {
        return Err(PathValidationError::new("路径为空"));
    }
    if path.len() > MAX_PATH_BYTES {
        return Err(PathValidationError::new("路径过长"));
    }
    if path.starts_with('/') || path.starts_with('\\') {
        return Err(PathValidationError::new("不允许绝对路径"));
    }
    if path.contains('\\') {
        return Err(PathValidationError::new(
            "路径分隔符必须使用 /，不能使用 \\",
        ));
    }
    let bytes = path.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(PathValidationError::new("不允许盘符路径"));
    }
    if path
        .chars()
        .any(|c| c == '\0' || (c as u32) < 0x20 || c == '\u{7f}')
    {
        return Err(PathValidationError::new("路径包含控制字符"));
    }
    for component in path.split('/') {
        validate_component(component)?;
    }
    Ok(())
}

fn validate_component(component: &str) -> Result<(), PathValidationError> {
    if component.is_empty() {
        return Err(PathValidationError::new("路径包含空段（多余的分隔符）"));
    }
    if component == "." || component == ".." {
        return Err(PathValidationError::new("路径不能包含 . 或 .. 段"));
    }
    if component.len() > MAX_COMPONENT_BYTES {
        return Err(PathValidationError::new("路径中的文件名过长"));
    }
    if component.ends_with('.') || component.ends_with(' ') {
        return Err(PathValidationError::new("文件名不能以点或空格结尾"));
    }
    for c in component.chars() {
        if matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*') {
            return Err(PathValidationError::new("文件名包含 Windows 不允许的字符"));
        }
        if (c as u32) < 0x20 {
            return Err(PathValidationError::new("文件名包含控制字符"));
        }
    }
    let stem = component
        .split('.')
        .next()
        .unwrap_or(component)
        .trim()
        .to_ascii_lowercase();
    if WINDOWS_RESERVED.contains(&stem.as_str()) {
        return Err(PathValidationError::new("文件名是 Windows 保留设备名"));
    }
    Ok(())
}

/// Case-folded identity used for collision detection on Windows/macOS volumes.
pub fn path_collision_key(path: &str) -> String {
    path.to_lowercase()
}

/// Check a whole manifest path set for duplicates, case-fold collisions and
/// file/directory conflicts (`a` together with `a/b` cannot both be files).
pub fn validate_path_set<'a, I>(paths: I) -> Result<(), (usize, &'a str, &'static str)>
where
    I: IntoIterator<Item = &'a str>,
{
    let mut files: HashSet<String> = HashSet::new();
    let mut by_key: HashMap<String, &str> = HashMap::new();
    let collected: Vec<&str> = paths.into_iter().collect();

    for (index, path) in collected.iter().enumerate() {
        validate_relative_path(path).map_err(|e| (index, *path, e.reason))?;
        let key = path_collision_key(path);
        if by_key.insert(key, *path).is_some() {
            return Err((index, *path, "与另一项的相对路径仅大小写不同"));
        }
        files.insert(path_collision_key(path));
    }

    for path in &collected {
        let components: Vec<&str> = path.split('/').collect();
        let mut prefix = String::new();
        for component in components.iter().take(components.len().saturating_sub(1)) {
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(&component.to_lowercase());
            if files.contains(&prefix) {
                return Err((0, *path, "与另一个文件路径形成文件/目录冲突"));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_normal_relative_paths() {
        for path in [
            "config.json",
            "weights/model-00001-of-00002.safetensors",
            "中文 目录/权重.bin",
            ".gitattributes",
            "a.b/c.d.txt",
        ] {
            validate_relative_path(path).unwrap_or_else(|e| panic!("{path}: {e}"));
        }
    }

    #[test]
    fn rejects_escape_attempts() {
        for path in [
            "",
            "/etc/passwd",
            "C:/Windows/system32",
            "..",
            "../secret",
            "a/../../b",
            "a//b",
            "a/",
            "a\\b",
            "a/./b",
            "con",
            "dir/CON.txt",
            "trailing.",
            "trailing ",
            "bad:name",
            "bad?name",
            "bad|name",
            "bad*name",
            "bad<name",
            "bad>name",
            "bad\"name",
        ] {
            assert!(
                validate_relative_path(path).is_err(),
                "should reject {path}"
            );
        }
    }

    #[test]
    fn detects_case_fold_and_file_directory_conflicts() {
        assert!(validate_path_set(["a/config.json", "b/config.json"]).is_ok());
        assert!(validate_path_set(["Config.json", "config.json"]).is_err());
        assert!(validate_path_set(["weights", "weights/model.bin"]).is_err());
        assert!(validate_path_set(["weights/", "weights/model.bin"]).is_err());
    }
}
