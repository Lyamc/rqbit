//! Make downloaded file names safe on every platform rqbit runs on.
//!
//! Torrent metadata is written by other clients and may contain names that
//! Linux accepts but Windows or macOS do not (`:` in a movie name, `?`, `*`,
//! names ending in a dot, `CON`, ...). Those names make the download fail or
//! produce files some tools cannot open, so by default the names are adjusted
//! when a torrent is added.
//!
//! The adjustment is deterministic and applied once, at add time, through the
//! torrent's file renames (which are persisted), so restarts and file moves use
//! the same names. Existing torrents are never renamed.

use std::{
    collections::{HashMap, HashSet},
    path::{Component, Path, PathBuf},
};

use serde::{Deserialize, Serialize};

/// How downloaded file names are adjusted for cross-platform compatibility.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FilenameSanitization {
    /// Keep the torrent's file names exactly as they are.
    Off,
    /// Replace characters that are illegal on Windows, macOS or Linux, fix
    /// Windows reserved names and trailing dots/spaces, shorten over-long
    /// components and disambiguate names that would collide on a
    /// case-insensitive filesystem. Non-ASCII names are kept.
    #[default]
    Portable,
    /// [`Portable`](Self::Portable), and also replace non-ASCII characters.
    /// Useful for filesystems or tools that mangle Unicode names.
    Strict,
}

impl FilenameSanitization {
    pub fn is_off(self) -> bool {
        matches!(self, Self::Off)
    }
}

/// Longest file name component most filesystems accept (ext4, APFS, NTFS).
const MAX_COMPONENT_BYTES: usize = 255;
/// What a shortened component is cut to (leaving room for the `-hash` suffix).
const TRUNCATED_COMPONENT_BYTES: usize = 200;
const TRUNCATION_SUFFIX_BYTES: usize = 9; // "-" + 8 hex digits

/// Characters that are invalid in a file name on Windows (and some on macOS).
/// `\` and `/` are rejected earlier by torrent validation, but are handled here
/// too in case a name reaches us another way.
fn is_illegal(c: char) -> bool {
    matches!(
        c,
        '\u{0}'..='\u{1f}' | '\u{7f}' | '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*'
    )
}

/// Windows device names. They are reserved with or without an extension
/// (`CON`, `CON.txt`), so the comparison uses the part before the first dot.
fn is_windows_reserved(name: &str) -> bool {
    let before_dot = name.split('.').next().unwrap_or(name);
    let name = before_dot.trim_end_matches([' ', '.']).to_ascii_lowercase();
    if matches!(
        name.as_str(),
        "con" | "prn" | "aux" | "nul" | "conin$" | "conout$"
    ) {
        return true;
    }
    if let Some(rest) = name
        .strip_prefix("com")
        .or_else(|| name.strip_prefix("lpt"))
    {
        return rest.len() == 1 && matches!(rest.as_bytes()[0], b'1'..=b'9');
    }
    false
}

fn fnv1a(bytes: &[u8]) -> u32 {
    let mut h: u32 = 0x811c_9dc5;
    for b in bytes {
        h ^= u32::from(*b);
        h = h.wrapping_mul(0x0100_0193);
    }
    h
}

fn truncate_component(name: &str) -> String {
    if name.len() <= MAX_COMPONENT_BYTES {
        return name.to_owned();
    }
    let hash = fnv1a(name.as_bytes());
    let suffix = format!("-{hash:08x}");
    // Keep a short extension so the file still opens with the right program.
    let ext = name
        .rfind('.')
        .filter(|i| *i > 0 && name.len() - i <= 16)
        .map(|i| &name[i..])
        .unwrap_or("");
    let mut budget = TRUNCATED_COMPONENT_BYTES
        .saturating_sub(TRUNCATION_SUFFIX_BYTES)
        .saturating_sub(ext.len());
    budget = budget.min(name.len() - ext.len());
    while budget > 0 && !name.is_char_boundary(budget) {
        budget -= 1;
    }
    let stem = name[..budget].trim_end();
    let stem = if stem.is_empty() { "_" } else { stem };
    format!("{stem}{suffix}{ext}")
}

/// Adjust one path component (file or directory name) for portability.
fn sanitize_component(name: &str, mode: FilenameSanitization) -> String {
    let mut out = String::with_capacity(name.len());
    for c in name.chars() {
        let replaced = is_illegal(c) || (mode == FilenameSanitization::Strict && !c.is_ascii());
        out.push(if replaced { '_' } else { c });
    }
    // Windows silently drops trailing dots and spaces; do it explicitly so the
    // name we create is the name we report.
    while out.ends_with(' ') || out.ends_with('.') {
        out.pop();
    }
    if out.is_empty() || out.chars().all(|c| c == '.') {
        out.clear();
        out.push('_');
    }
    if is_windows_reserved(&out) {
        out.insert(0, '_');
    }
    truncate_component(&out)
}

/// `name (N)`, keeping the extension: `Movie.mkv` -> `Movie (2).mkv`.
fn with_collision_suffix(name: &str, n: u32) -> String {
    match name.rfind('.') {
        Some(i) if i > 0 && i + 1 < name.len() => {
            format!("{} ({n}).{}", &name[..i], &name[i + 1..])
        }
        _ => format!("{name} ({n})"),
    }
}

/// Applies [`FilenameSanitization`] while remembering the names already used in
/// each directory, case-insensitively, so renamed files never collide on
/// Windows/macOS.
struct Sanitizer {
    mode: FilenameSanitization,
    used: HashMap<PathBuf, HashSet<String>>,
}

impl Sanitizer {
    fn new(mode: FilenameSanitization) -> Self {
        Self {
            mode,
            used: HashMap::new(),
        }
    }

    fn sanitize(&mut self, path: &Path) -> PathBuf {
        // Only relative paths made of plain components describe the torrent's
        // layout. Absolute/rooted paths are explicit user choices (e.g. a file
        // moved out of the output folder); never rewrite those.
        if self.mode.is_off()
            || path.is_absolute()
            || path.has_root()
            || path
                .components()
                .any(|c| !matches!(c, Component::Normal(_)))
        {
            return path.to_path_buf();
        }
        let mut out = PathBuf::new();
        for component in path.components() {
            let Component::Normal(os) = component else {
                continue;
            };
            let name = sanitize_component(&os.to_string_lossy(), self.mode);
            let name = self.unique_name(&out, name);
            out.push(name);
        }
        out
    }

    fn unique_name(&mut self, parent: &Path, name: String) -> String {
        let used = self.used.entry(parent.to_path_buf()).or_default();
        let mut candidate = name.clone();
        let mut n = 2u32;
        while !used.insert(candidate.to_lowercase()) {
            candidate = with_collision_suffix(&name, n);
            n += 1;
        }
        candidate
    }
}

/// Sanitize a single relative path (e.g. the default subfolder derived from a
/// torrent's name). Absolute paths are returned unchanged.
pub fn sanitize_relative_path(mode: FilenameSanitization, path: &Path) -> PathBuf {
    Sanitizer::new(mode).sanitize(path)
}

/// Effective per-file names for a torrent that is about to be added.
///
/// `files` is `(file_id, relative path, is_padding)` in metadata order; `explicit`
/// holds user-requested renames, which are sanitized too but keep priority over
/// names derived from the torrent.
///
/// Returns the full rename map: unchanged files are left out (their metadata
/// name is used), changed ones are mapped to their new relative path.
pub fn sanitize_file_renames(
    mode: FilenameSanitization,
    files: &[(usize, PathBuf, bool)],
    explicit: &HashMap<usize, PathBuf>,
) -> HashMap<usize, PathBuf> {
    let mut out = explicit.clone();
    if mode.is_off() {
        return out;
    }
    let mut sanitizer = Sanitizer::new(mode);

    // Explicit renames first so they keep their name if two files collide.
    for (id, _, padding) in files {
        if *padding {
            continue;
        }
        if let Some(explicit_path) = explicit.get(id) {
            let sanitized = sanitizer.sanitize(explicit_path);
            if sanitized != *explicit_path {
                out.insert(*id, sanitized);
            }
        }
    }

    for (id, path, padding) in files {
        if *padding || explicit.contains_key(id) {
            continue;
        }
        let sanitized = sanitizer.sanitize(path);
        if sanitized != *path {
            out.insert(*id, sanitized);
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sanitize(path: &str, mode: FilenameSanitization) -> String {
        sanitize_path(path, mode).to_string_lossy().into_owned()
    }

    fn sanitize_path(path: &str, mode: FilenameSanitization) -> PathBuf {
        Sanitizer::new(mode).sanitize(Path::new(path))
    }

    #[test]
    fn off_keeps_everything() {
        let input = "Movie: Part 1?.mkv";
        assert_eq!(sanitize(input, FilenameSanitization::Off), input);
    }

    #[test]
    fn portable_replaces_illegal_characters() {
        assert_eq!(
            sanitize("Movie: Part 1?.mkv", FilenameSanitization::Portable),
            "Movie_ Part 1_.mkv"
        );
        assert_eq!(
            sanitize("a<b>c\"d|e?f*g", FilenameSanitization::Portable),
            "a_b_c_d_e_f_g"
        );
        assert_eq!(
            sanitize("tab\there", FilenameSanitization::Portable),
            "tab_here"
        );
    }

    #[test]
    fn portable_fixes_windows_names() {
        assert_eq!(sanitize("CON", FilenameSanitization::Portable), "_CON");
        assert_eq!(
            sanitize("con.txt", FilenameSanitization::Portable),
            "_con.txt"
        );
        assert_eq!(sanitize("LPT9", FilenameSanitization::Portable), "_LPT9");
        assert_eq!(sanitize("COM10", FilenameSanitization::Portable), "COM10");
        assert_eq!(sanitize("name. . ", FilenameSanitization::Portable), "name");
        assert_eq!(sanitize("...", FilenameSanitization::Portable), "_");
    }

    #[test]
    fn strict_replaces_non_ascii() {
        assert_eq!(
            sanitize("Ünïcode.mkv", FilenameSanitization::Strict),
            "_n_code.mkv"
        );
        assert_eq!(
            sanitize("Ünïcode.mkv", FilenameSanitization::Portable),
            "Ünïcode.mkv"
        );
    }

    #[test]
    fn keeps_directories() {
        let out = sanitize_path(
            "Show: name/Season 1/ep?1.mkv",
            FilenameSanitization::Portable,
        );
        assert_eq!(
            out,
            PathBuf::from("Show_ name")
                .join("Season 1")
                .join("ep_1.mkv")
        );
    }

    #[test]
    fn disambiguates_case_insensitive_collisions() {
        let files = vec![
            (0, PathBuf::from("a.txt"), false),
            (1, PathBuf::from("A.TXT"), false),
            (2, PathBuf::from("dir/x.mkv"), false),
            (3, PathBuf::from("DIR/x.mkv"), false),
        ];
        let renames =
            sanitize_file_renames(FilenameSanitization::Portable, &files, &HashMap::new());
        assert_eq!(renames.get(&0), None);
        assert_eq!(renames.get(&1), Some(&PathBuf::from("A (2).TXT")));
        assert_eq!(renames.get(&2), None);
        // The second directory collides, so the file goes into a new one.
        assert_eq!(renames.get(&3), Some(&PathBuf::from("DIR (2)/x.mkv")));
    }

    #[test]
    fn truncates_long_components() {
        let long = format!("{}.mkv", "a".repeat(600));
        let out = sanitize(&long, FilenameSanitization::Portable);
        assert!(out.len() <= MAX_COMPONENT_BYTES, "len = {}", out.len());
        assert!(out.ends_with(".mkv"));
        // Deterministic.
        assert_eq!(out, sanitize(&long, FilenameSanitization::Portable));
    }

    #[test]
    fn explicit_renames_keep_priority() {
        let files = vec![
            (0, PathBuf::from("orig.txt"), false),
            (1, PathBuf::from("other.txt"), false),
        ];
        let mut explicit = HashMap::new();
        explicit.insert(1, PathBuf::from("orig.txt"));
        let renames = sanitize_file_renames(FilenameSanitization::Portable, &files, &explicit);
        // File 1 keeps the explicit name; file 0 is disambiguated.
        assert_eq!(renames.get(&1), Some(&PathBuf::from("orig.txt")));
        assert_eq!(renames.get(&0), Some(&PathBuf::from("orig (2).txt")));
    }

    #[test]
    fn padding_and_absolute_paths_are_left_alone() {
        let files = vec![
            (0, PathBuf::from(".pad/10"), true),
            (1, PathBuf::from("/abs/path:1.mkv"), false),
        ];
        let renames =
            sanitize_file_renames(FilenameSanitization::Portable, &files, &HashMap::new());
        assert!(renames.is_empty());
    }

    #[test]
    fn serializes_as_snake_case_with_default() {
        let p: FilenameSanitization = serde_json::from_str("\"portable\"").unwrap();
        assert_eq!(p, FilenameSanitization::Portable);
        assert_eq!(
            FilenameSanitization::default(),
            FilenameSanitization::Portable
        );
        assert_eq!(
            serde_json::to_string(&FilenameSanitization::Strict).unwrap(),
            "\"strict\""
        );
    }
}
