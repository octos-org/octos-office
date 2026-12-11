use std::path::{Path, PathBuf};

/// Discover font files at runtime from `OCTOS_OFFICE_FONT_DIR` and standard OS font directories.
/// No bundled fonts are embedded into the binary.
pub fn discover_system_fonts() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(custom) = std::env::var("OCTOS_OFFICE_FONT_DIR") {
        for part in std::env::split_paths(&custom) {
            if part.is_dir() {
                dirs.push(part);
            }
        }
    }
    for candidate in default_font_dirs() {
        if candidate.is_dir() {
            dirs.push(candidate);
        }
    }

    let mut fonts = Vec::new();
    for dir in dirs {
        collect_fonts(&dir, &mut fonts, 4);
    }
    fonts.sort();
    fonts.dedup();
    fonts
}

fn default_font_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(home) = std::env::var("HOME") {
        let home = PathBuf::from(home);
        dirs.push(home.join(".local/share/fonts"));
        dirs.push(home.join(".fonts"));
        dirs.push(home.join("Library/Fonts"));
    }
    for sys in [
        "/usr/share/fonts",
        "/usr/local/share/fonts",
        "/Library/Fonts",
        "/System/Library/Fonts",
        r"C:\Windows\Fonts",
    ] {
        dirs.push(PathBuf::from(sys));
    }
    dirs
}

fn collect_fonts(dir: &Path, out: &mut Vec<PathBuf>, depth: usize) {
    if depth == 0 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_fonts(&path, out, depth - 1);
        } else if let Some(ext) = path.extension().and_then(|e| e.to_str())
            && matches!(
                ext.to_ascii_lowercase().as_str(),
                "ttf" | "otf" | "ttc" | "woff2"
            )
        {
            out.push(path);
        }
    }
}
