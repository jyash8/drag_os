//! Minimal freedesktop icon-theme loader.
//!
//! Implements the smallest useful subset of the XDG Icon Theme spec:
//! - searches `$XDG_DATA_DIRS/icons` and `/usr/share/icons`,
//! - parses a theme's `index.theme` (`Icon Theme`, `Inherits`, and each
//!   directory's `Size`/`Type`),
//! - resolves `<icon-name>.png` in the directory whose size is closest to
//!   the requested size (preferring Symbolic), walking the Inherits chain
//!   when a themed directory misses.
//!
//! Decoded icons are cached in a process-global map so compositor frames do
//! not re-read/re-decode the small PNGs each time.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

/// A decoded icon image in RGBA byte order (matches `image::RgbaImage`).
#[derive(Clone, Debug)]
pub struct Icon {
    pub rgba: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Debug)]
struct ThemeDir {
    path: PathBuf,
    size: u32,
    typ: String, // "Symbolic" | "Fixed" | "Scalable"
}

#[derive(Debug)]
struct ParsedTheme {
    inherits: Vec<String>,
    dirs: Vec<ThemeDir>,
}

/// Resolve the base search directories for icon themes.
fn base_dirs() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(xdg) = std::env::var("XDG_DATA_DIRS") {
        for seg in xdg.split(':') {
            if !seg.is_empty() {
                out.push(PathBuf::from(seg).join("icons"));
            }
        }
    }
    out.push(PathBuf::from("/usr/local/share/icons"));
    out.push(PathBuf::from("/usr/share/icons"));
    // De-dupe while preserving order.
    let mut seen = std::collections::HashSet::new();
    out.retain(|p| seen.insert(p.clone()));
    out
}

/// Minimal INI parse for `index.theme`. Returns inherits + directory entries.
fn parse_theme(theme_dir: &Path) -> ParsedTheme {
    let mut inherits: Vec<String> = Vec::new();
    let mut dirs: Vec<ThemeDir> = Vec::new();
    let content = match std::fs::read_to_string(theme_dir.join("index.theme")) {
        Ok(c) => c,
        Err(_) => return ParsedTheme { inherits, dirs },
    };

    let mut section = String::new();
    let mut dir_section = String::new();
    let mut dir_size: Option<u32> = None;
    let mut dir_type = String::new();

    let commit_dir = |dir_section: &str,
                      dir_size: Option<u32>,
                      dir_type: &str,
                      theme_dir: &Path,
                      dirs: &mut Vec<ThemeDir>| {
        if !dir_section.is_empty() {
            if let Some(sz) = dir_size {
                dirs.push(ThemeDir {
                    path: theme_dir.join(dir_section),
                    size: sz,
                    typ: if dir_type.is_empty() {
                        "Scalable".to_string()
                    } else {
                        dir_type.to_string()
                    },
                });
            }
        }
    };

    for raw in content.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            commit_dir(&dir_section, dir_size, &dir_type, theme_dir, &mut dirs);
            section = line[1..line.len() - 1].to_string();
            dir_section.clear();
            dir_size = None;
            dir_type.clear();
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            let k = k.trim();
            let v = v.trim();
            if section == "Icon Theme" {
                if k == "Inherits" {
                    inherits = v
                        .split(',')
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect();
                }
            } else {
                if dir_section.is_empty() {
                    dir_section = section.clone();
                }
                if k == "Size" {
                    dir_size = v.parse::<u32>().ok();
                } else if k == "Type" {
                    dir_type = v.to_string();
                }
            }
        }
    }
    commit_dir(&dir_section, dir_size, &dir_type, theme_dir, &mut dirs);
    ParsedTheme { inherits, dirs }
}

/// Find the best directory for a requested size within one parsed theme.
/// Prefers a Symbolic directory at equal-or-better size proximity.
fn best_dir(theme: &ParsedTheme, size: u32) -> Option<ThemeDir> {
    let mut best: Option<ThemeDir> = None;
    let mut best_score = i64::MAX;
    for d in &theme.dirs {
        let score = (d.size as i64 - size as i64).abs();
        let symbolic = d.typ.eq_ignore_ascii_case("symbolic");
        let better = match &best {
            None => true,
            Some(b) => {
                let b_sym = b.typ.eq_ignore_ascii_case("symbolic");
                if symbolic != b_sym {
                    symbolic
                } else {
                    score < best_score
                }
            }
        };
        if better {
            best_score = score;
            best = Some(d.clone());
        }
    }
    best
}

/// An icon loader bound to a theme name. Cheap; does no I/O until `load`.
pub struct IconLoader {
    theme: String,
}

impl IconLoader {
    pub fn new(theme: &str) -> Self {
        Self {
            theme: theme.to_string(),
        }
    }

    pub fn default_theme() -> Self {
        Self::new("Adwaita")
    }

    /// Resolve the first existing `<name>.png` across the theme chain.
    fn resolve_path(&self, name: &str, size: u32) -> Option<PathBuf> {
        let mut seen = std::collections::HashSet::new();
        let mut pending: Vec<String> = vec![self.theme.clone()];
        while let Some(theme) = pending.pop() {
            if !seen.insert(theme.clone()) {
                continue;
            }
            for base in base_dirs() {
                let theme_dir = base.join(&theme);
                let parsed = parse_theme(&theme_dir);
                // Check all directories in the theme, closest size first.
                let mut sorted_dirs = parsed.dirs.clone();
                sorted_dirs.sort_by_key(|d| {
                    let score = (d.size as i64 - size as i64).abs();
                    let sym_penalty = if d.typ.eq_ignore_ascii_case("symbolic") { 0 } else { 1000 };
                    score + sym_penalty
                });
                for d in &sorted_dirs {
                    let p = d.path.join(format!("{name}.png"));
                    if p.exists() {
                        return Some(p);
                    }
                }
                for inh in &parsed.inherits {
                    if !seen.contains(inh) {
                        pending.push(inh.clone());
                    }
                }
            }
        }
        None
    }

    /// Load and decode `<name>` at `size` as `Icon` (RGBA).
    pub fn load(&self, name: &str, size: u32) -> Option<Arc<Icon>> {
        let path = self.resolve_path(name, size)?;
        let img = image::open(&path).ok()?.to_rgba8();
        let rgba = img.as_raw().clone();
        Some(Arc::new(Icon {
            rgba,
            width: img.width(),
            height: img.height(),
        }))
    }
}

/// Process-global decoded-icon cache keyed by (name, size).
fn global_cache() -> &'static Mutex<HashMap<(String, u32), Option<Arc<Icon>>>> {
    static CACHE: OnceLock<Mutex<HashMap<(String, u32), Option<Arc<Icon>>>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Fetched (and cached) icon by name/size. `None` is cached too, so a
/// missing icon doesn't re-hit the filesystem every frame.
pub fn get_icon(name: &str, size: u32) -> Option<Arc<Icon>> {
    let cache = global_cache();
    let mut guard = cache.lock().unwrap();
    let key = (name.to_string(), size);
    if let Some(v) = guard.get(&key) {
        return v.clone();
    }
    let icon = IconLoader::default_theme().load(name, size);
    if icon.is_some() {
        eprintln!("[icons] loaded {name}@{size}");
    } else {
        eprintln!("[icons] MISS {name}@{size} -> text fallback");
    }
    guard.insert(key, icon.clone());
    icon
}
