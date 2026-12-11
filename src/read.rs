use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};

use eyre::{Context, Result, bail};
use quick_xml::Reader;
use quick_xml::events::Event;
use zip::ZipArchive;
use zip::write::{SimpleFileOptions, ZipWriter};

const MAX_ARCHIVE_ENTRIES: usize = 2_048;
const MAX_ENTRY_BYTES: u64 = 16 * 1024 * 1024;
const MAX_TOTAL_BYTES: u64 = 64 * 1024 * 1024;

/// Extract readable text from a `.docx`, `.xlsx`, or `.pptx` file.
pub fn extract_text(path: &Path) -> Result<String> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    match ext.as_str() {
        "docx" => extract_docx(path),
        "xlsx" => extract_xlsx(path),
        "pptx" => extract_pptx(path),
        other => {
            bail!("unsupported office file extension '.{other}' (expected .docx, .xlsx, .pptx)")
        }
    }
}

fn open_zip(path: &Path) -> Result<ZipArchive<File>> {
    let file = File::open(path).wrap_err_with(|| format!("open {}", path.display()))?;
    let archive = ZipArchive::new(file).wrap_err_with(|| format!("read zip {}", path.display()))?;
    if archive.len() > MAX_ARCHIVE_ENTRIES {
        bail!(
            "archive has {} entries (limit {MAX_ARCHIVE_ENTRIES})",
            archive.len()
        );
    }
    Ok(archive)
}

fn read_entry_string(archive: &mut ZipArchive<File>, name: &str) -> Result<String> {
    let entry = archive
        .by_name(name)
        .wrap_err_with(|| format!("missing zip entry '{name}'"))?;
    let mut buf = Vec::new();
    entry
        .take(MAX_ENTRY_BYTES + 1)
        .read_to_end(&mut buf)
        .wrap_err_with(|| format!("read zip entry '{name}'"))?;
    if buf.len() as u64 > MAX_ENTRY_BYTES {
        bail!("zip entry '{name}' exceeds {MAX_ENTRY_BYTES} byte limit");
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

fn extract_docx(path: &Path) -> Result<String> {
    let mut archive = open_zip(path)?;
    let xml = read_entry_string(&mut archive, "word/document.xml")?;
    let paragraphs = collect_tag_blocks(&xml, b"w:p", b"w:t");
    Ok(paragraphs.join("\n"))
}

fn extract_pptx(path: &Path) -> Result<String> {
    let mut archive = open_zip(path)?;
    let mut slides: Vec<(u32, String)> = (0..archive.len())
        .filter_map(|i| {
            let name = archive.by_index(i).ok()?.name().ok()?.into_owned();
            let rest = name
                .strip_prefix("ppt/slides/slide")?
                .strip_suffix(".xml")?;
            let num: u32 = rest.parse().ok()?;
            Some((num, name))
        })
        .collect();
    slides.sort_by_key(|(n, _)| *n);

    let mut out = String::new();
    for (num, name) in slides {
        let xml = read_entry_string(&mut archive, &name)?;
        let lines = collect_tag_blocks(&xml, b"a:p", b"a:t");
        out.push_str(&format!("--- Slide {num} ---\n"));
        for line in lines {
            out.push_str(&line);
            out.push('\n');
        }
        out.push('\n');
    }
    Ok(out.trim_end().to_string())
}

fn extract_xlsx(path: &Path) -> Result<String> {
    let mut archive = open_zip(path)?;
    let shared = read_entry_string(&mut archive, "xl/sharedStrings.xml")
        .ok()
        .map(|xml| collect_tag_blocks(&xml, b"si", b"t"))
        .unwrap_or_default();

    let sheet_names = parse_workbook_sheet_names(&mut archive);
    let mut sheets: Vec<(u32, String)> = (0..archive.len())
        .filter_map(|i| {
            let name = archive.by_index(i).ok()?.name().ok()?.into_owned();
            let rest = name
                .strip_prefix("xl/worksheets/sheet")?
                .strip_suffix(".xml")?;
            let num: u32 = rest.parse().ok()?;
            Some((num, name))
        })
        .collect();
    sheets.sort_by_key(|(n, _)| *n);

    let mut out = String::new();
    for (idx, (num, entry_name)) in sheets.into_iter().enumerate() {
        let title = sheet_names
            .get(idx)
            .cloned()
            .unwrap_or_else(|| format!("Sheet{num}"));
        let xml = read_entry_string(&mut archive, &entry_name)?;
        out.push_str(&format!("=== Sheet: {title} ===\n"));
        for row in parse_xlsx_rows(&xml, &shared) {
            out.push_str(&row.join("\t"));
            out.push('\n');
        }
        out.push('\n');
    }
    Ok(out.trim_end().to_string())
}

fn parse_workbook_sheet_names(archive: &mut ZipArchive<File>) -> Vec<String> {
    let Ok(xml) = read_entry_string(archive, "xl/workbook.xml") else {
        return Vec::new();
    };
    let mut reader = Reader::from_str(&xml);
    let mut names = Vec::new();
    loop {
        match reader.read_event() {
            Ok(Event::Empty(e)) | Ok(Event::Start(e)) if e.name().as_ref() == b"sheet" => {
                for attr in e.attributes().flatten() {
                    if attr.key.as_ref() == b"name"
                        && let Ok(val) = attr.unescape_value()
                    {
                        names.push(val.into_owned());
                    }
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    names
}

fn parse_xlsx_rows(xml: &str, shared: &[String]) -> Vec<Vec<String>> {
    let mut reader = Reader::from_str(xml);
    let mut rows = Vec::new();
    let mut cur_row: Vec<String> = Vec::new();
    let mut cell_type = String::new();
    let mut in_value = false;
    let mut in_inline_t = false;
    let mut cur_cell = String::new();

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => match e.name().as_ref() {
                b"row" => cur_row.clear(),
                b"c" => {
                    cell_type.clear();
                    cur_cell.clear();
                    for attr in e.attributes().flatten() {
                        if attr.key.as_ref() == b"t"
                            && let Ok(v) = attr.unescape_value()
                        {
                            cell_type = v.into_owned();
                        }
                    }
                }
                b"v" => in_value = true,
                b"t" => in_inline_t = true,
                _ => {}
            },
            Ok(Event::Text(e)) if in_value || in_inline_t => {
                if let Ok(t) = e.decode() {
                    cur_cell.push_str(&t);
                }
            }
            Ok(Event::End(e)) => match e.name().as_ref() {
                b"v" => in_value = false,
                b"t" => in_inline_t = false,
                b"c" => {
                    let resolved = if cell_type == "s" {
                        cur_cell
                            .trim()
                            .parse::<usize>()
                            .ok()
                            .and_then(|i| shared.get(i))
                            .cloned()
                            .unwrap_or_else(|| cur_cell.clone())
                    } else {
                        cur_cell.clone()
                    };
                    cur_row.push(resolved);
                    cur_cell.clear();
                }
                b"row" if cur_row.iter().any(|c| !c.trim().is_empty()) => {
                    rows.push(std::mem::take(&mut cur_row));
                }
                _ => {}
            },
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    rows
}

fn collect_tag_blocks(xml: &str, block_tag: &[u8], text_tag: &[u8]) -> Vec<String> {
    let mut reader = Reader::from_str(xml);
    let mut blocks = Vec::new();
    let mut in_block = false;
    let mut in_text = false;
    let mut cur = String::new();

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                if e.name().as_ref() == block_tag {
                    in_block = true;
                    cur.clear();
                } else if in_block && e.name().as_ref() == text_tag {
                    in_text = true;
                }
            }
            Ok(Event::Text(e)) if in_block && in_text => {
                if let Ok(t) = e.decode() {
                    cur.push_str(&t);
                }
            }
            Ok(Event::End(e)) => {
                if e.name().as_ref() == text_tag {
                    in_text = false;
                } else if e.name().as_ref() == block_tag {
                    in_block = false;
                    let trimmed = cur.trim();
                    if !trimmed.is_empty() {
                        blocks.push(trimmed.to_string());
                    }
                    cur.clear();
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    blocks
}

/// Safely unpack an OOXML archive to `output_dir` (blocks path traversal and zip bombs).
pub fn unpack_ooxml(file: &Path, output_dir: &Path) -> Result<usize> {
    let mut archive = open_zip(file)?;
    fs::create_dir_all(output_dir)?;
    let mut total_bytes: u64 = 0;
    let mut count = 0usize;

    for i in 0..archive.len() {
        let entry = archive.by_index(i)?;
        let raw_name = entry.name()?.into_owned();
        let rel = sanitize_archive_path(&raw_name)?;
        let dest = output_dir.join(&rel);
        if entry.is_dir() {
            fs::create_dir_all(&dest)?;
            continue;
        }
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut buf = Vec::new();
        entry.take(MAX_ENTRY_BYTES + 1).read_to_end(&mut buf)?;
        if buf.len() as u64 > MAX_ENTRY_BYTES {
            bail!(
                "entry '{}' exceeds {MAX_ENTRY_BYTES} byte cap",
                rel.display()
            );
        }
        total_bytes += buf.len() as u64;
        if total_bytes > MAX_TOTAL_BYTES {
            bail!("unpacked archive exceeds {MAX_TOTAL_BYTES} byte total cap");
        }
        fs::write(&dest, &buf)?;
        count += 1;
    }
    Ok(count)
}

/// Pack a directory into an OOXML zip archive (`.docx`, `.xlsx`, `.pptx`).
pub fn pack_ooxml(input_dir: &Path, output_file: &Path) -> Result<usize> {
    if !input_dir.is_dir() {
        bail!("input directory does not exist: {}", input_dir.display());
    }
    if let Some(parent) = output_file.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let mut files = Vec::new();
    walk_dir(input_dir, input_dir, &mut files)?;
    files.sort_by(|a, b| a.0.cmp(&b.0));

    let out = File::create(output_file)?;
    let mut writer = ZipWriter::new(out);
    let options = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    let mut seen: HashMap<String, ()> = HashMap::new();
    for (rel, full) in &files {
        if seen.insert(rel.clone(), ()).is_some() {
            continue;
        }
        writer.start_file(rel, options)?;
        let bytes = fs::read(full)?;
        writer.write_all(&bytes)?;
    }
    writer.finish()?;
    Ok(files.len())
}

fn sanitize_archive_path(raw: &str) -> Result<PathBuf> {
    let path = Path::new(raw);
    let mut clean = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Normal(part) => clean.push(part),
            Component::CurDir => {}
            _ => bail!("unsafe archive path: {raw}"),
        }
    }
    if clean.as_os_str().is_empty() {
        bail!("empty archive path");
    }
    Ok(clean)
}

fn walk_dir(root: &Path, cur: &Path, out: &mut Vec<(String, PathBuf)>) -> Result<()> {
    for entry in fs::read_dir(cur)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            walk_dir(root, &path, out)?;
        } else if path.is_file() {
            let rel = path
                .strip_prefix(root)?
                .to_string_lossy()
                .replace('\\', "/");
            out.push((rel, path));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unique_test_dir(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "octos-office-sec-{tag}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_test_zip(path: &Path, entries: &[(&str, &[u8])]) {
        let f = File::create(path).unwrap();
        let mut zw = ZipWriter::new(f);
        let opts =
            SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        for (name, data) in entries {
            zw.start_file(*name, opts).unwrap();
            zw.write_all(data).unwrap();
        }
        zw.finish().unwrap();
    }

    #[test]
    fn unpack_rejects_zip_slip_relative_and_absolute_paths() {
        let dir = unique_test_dir("zipslip");
        let out_dir = dir.join("out");

        // Relative parent traversal (`../escape.txt`)
        let rel_zip = dir.join("rel.zip");
        write_test_zip(&rel_zip, &[("../escape.txt", b"pwned")]);
        let err = unpack_ooxml(&rel_zip, &out_dir).expect_err("must reject ../ zip-slip");
        assert!(err.to_string().contains("unsafe archive path"), "{err}");
        assert!(!dir.join("escape.txt").exists());

        // Absolute path (`/etc/evil.txt`)
        let abs_zip = dir.join("abs.zip");
        write_test_zip(&abs_zip, &[("/etc/evil.txt", b"pwned")]);
        let err = unpack_ooxml(&abs_zip, &out_dir).expect_err("must reject absolute path");
        assert!(err.to_string().contains("unsafe archive path"), "{err}");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unpack_rejects_zip_bomb_exceeding_entry_limit() {
        let dir = unique_test_dir("zipbomb");
        let bomb_zip = dir.join("bomb.zip");
        let out_dir = dir.join("out");

        // 17 MiB of zeros compresses to ~17 KiB via Deflate, exceeding MAX_ENTRY_BYTES (16 MiB).
        let payload = vec![0u8; (MAX_ENTRY_BYTES as usize) + 1024 * 1024];
        write_test_zip(&bomb_zip, &[("word/bomb.xml", &payload)]);

        let err = unpack_ooxml(&bomb_zip, &out_dir).expect_err("must reject zip bomb");
        assert!(err.to_string().contains("exceeds"), "{err}");
        assert!(!out_dir.join("word/bomb.xml").exists());

        let _ = fs::remove_dir_all(&dir);
    }
}
