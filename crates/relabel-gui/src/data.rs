//! CSV data loading and beside-label path checks for batch preview and printing.
//!
//! Pure Rust with no toolkit types so every rule is reached by unit tests.

use relabel_core::table::read_csv;
use relabel_render::bind::Table;
use relabel_render::document::{DataBinding, Element, KnownBinding, Label};
use relabel_render::template;
use std::fs::{File, OpenOptions};
use std::io::Read;
use std::path::{Component, Path, PathBuf};

/// Same 64 MiB ceiling as `relabel-cli label` and `disk::read_label`.
pub const MAX_CSV_BYTES: u64 = 64 << 20;

/// A parsed CSV table loaded from disk (or supplied in memory for tests).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedCsv {
    pub path: PathBuf,
    pub name: String,
    pub table: Table,
    pub lines: Vec<u32>,
    pub delimiter: char,
    pub has_header: bool,
}

/// Result of attempting to auto-load the CSV referenced by a label's own
/// `data` binding from the label's directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CsvAuto {
    /// Label has no `CsvFile` binding.
    None,
    /// Successfully read from beside the label.
    Loaded(LoadedCsv),
    /// Label has a `CsvFile` binding that could not be auto-loaded.
    Unavailable {
        file: String,
        beside: bool,
        reason: String,
    },
}

/// Whether `path` names a single plain filename (safe to look for beside a
/// saved `.relabel` file).
pub fn is_beside_name(path: &str) -> bool {
    let comps: Vec<Component<'_>> = Path::new(path).components().collect();
    comps.len() == 1
        && matches!(comps[0], Component::Normal(_))
        && !path.contains(['/', '\\'])
        && !is_windows_device_name(path)
}

fn is_windows_device_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name).trim_end_matches(' ');
    let upper = stem.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

/// Resolve a label's own `CsvFile.path` strictly inside the label's directory,
/// refusing paths that traverse out or symlinks escaping the label directory.
pub fn resolve_beside(label_path: &Path, csv_rel: &str) -> Result<PathBuf, String> {
    if !is_beside_name(csv_rel) {
        return Err(format!(
            "{} is not beside the label",
            crate::choose::clean_display(csv_rel, 80)
        ));
    }
    let dir = match label_path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let joined = dir.join(csv_rel);
    let meta = std::fs::symlink_metadata(&joined).map_err(|e| {
        format!(
            "could not read {}: {e}",
            crate::choose::clean_display(csv_rel, 80)
        )
    })?;
    let canon_dir = std::fs::canonicalize(dir)
        .map_err(|e| format!("could not verify the label's directory: {e}"))?;
    let canon_file = std::fs::canonicalize(&joined).map_err(|e| {
        format!(
            "could not resolve {}: {e}",
            crate::choose::clean_display(csv_rel, 80)
        )
    })?;
    if !canon_file.starts_with(&canon_dir) {
        return Err(format!(
            "{} points outside the label's directory",
            crate::choose::clean_display(csv_rel, 80)
        ));
    }
    if meta.file_type().is_dir() {
        return Err(format!(
            "{} is a directory, not a CSV file",
            crate::choose::clean_display(csv_rel, 80)
        ));
    }
    Ok(canon_file)
}

/// Read and parse a CSV file from `path`, capped at [`MAX_CSV_BYTES`].
pub fn read_csv_file(path: &Path, delimiter: char, has_header: bool) -> Result<LoadedCsv, String> {
    let display = crate::choose::clean_display(
        &path
            .file_name()
            .unwrap_or(path.as_os_str())
            .to_string_lossy(),
        80,
    );
    let file = open_nonblocking(path).map_err(|e| format!("could not open {display}: {e}"))?;
    let meta = file
        .metadata()
        .map_err(|e| format!("could not read {display}: {e}"))?;
    if !meta.is_file() {
        return Err(format!("{display} is not a regular file"));
    }
    if meta.len() > MAX_CSV_BYTES {
        return Err(format!("{display} is larger than 64 MB"));
    }
    let mut bytes = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0));
    file.take(MAX_CSV_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("could not read {display}: {e}"))?;
    if bytes.len() as u64 > MAX_CSV_BYTES {
        return Err(format!("{display} is larger than 64 MB"));
    }
    let parsed = read_csv(&bytes, delimiter, has_header)
        .map_err(|e| format!("could not parse {display}: {e}"))?;
    Ok(LoadedCsv {
        path: path.to_path_buf(),
        name: display,
        table: Table {
            columns: parsed.columns,
            rows: parsed.rows,
        },
        lines: parsed.lines,
        delimiter,
        has_header,
    })
}

fn open_nonblocking(path: &Path) -> std::io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(all(
        target_os = "linux",
        any(
            target_arch = "x86_64",
            target_arch = "x86",
            target_arch = "aarch64",
            target_arch = "arm",
            target_arch = "riscv64",
        )
    ))]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(0o4000);
    }
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(0x0004);
    }
    opts.open(path)
}

/// Auto-load the CSV referenced by `label.data` when `label_path` is known and
/// the referenced CSV sits safely beside it.
pub fn auto_load(label: &Label, label_path: Option<&Path>) -> CsvAuto {
    let Some(DataBinding::Known(KnownBinding::CsvFile(f))) = &label.data else {
        return CsvAuto::None;
    };
    let beside = is_beside_name(&f.path);
    if !beside {
        return CsvAuto::Unavailable {
            file: f.path.clone(),
            beside: false,
            reason: "it is not beside the label".into(),
        };
    }
    let Some(lp) = label_path else {
        return CsvAuto::Unavailable {
            file: f.path.clone(),
            beside: true,
            reason: "the label has not been saved yet".into(),
        };
    };
    match resolve_beside(lp, &f.path).and_then(|p| read_csv_file(&p, f.delimiter, f.has_header)) {
        Ok(loaded) => CsvAuto::Loaded(loaded),
        Err(reason) => CsvAuto::Unavailable {
            file: f.path.clone(),
            beside: true,
            reason,
        },
    }
}

/// Whether any drawable element in `label` contains a non-`dt` template
/// placeholder such as `{sku}` or `{name}`. Used to show the CSV row browser
/// in the print pane without adding height to plain static labels.
pub fn has_row_placeholders(label: &Label) -> bool {
    label.drawable().any(|el| {
        let field = match el {
            Element::Text(e) => &e.text,
            Element::Barcode(e) => &e.data,
            Element::Qr(e) => &e.data,
            Element::DataMatrix(e) => &e.data,
            Element::Image(_) | Element::Rect(_) | Element::Line(_) => return false,
        };
        template::placeholders(field).any(|p| p.key != "dt")
    })
}

/// Delimiter and header preference for reading an explicitly picked CSV:
/// honours the label's existing `CsvFile` binding if it has one, else defaults
/// to comma with a header row (or tab for `.tsv`).
pub fn csv_format_for(label: &Label, picked: &Path) -> (char, bool) {
    if let Some(DataBinding::Known(KnownBinding::CsvFile(f))) = &label.data {
        return (f.delimiter, f.has_header);
    }
    let is_tsv = picked
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("tsv"));
    (if is_tsv { '\t' } else { ',' }, true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use relabel_render::document::CsvFile;
    use relabel_render::target::Dpmm;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn scratch_dir(tag: &str) -> PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("relabel-data-{tag}-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn auto_loads_beside_csv_and_refuses_traversal() {
        let dir = scratch_dir("auto_load");
        let label_path = dir.join("a.relabel");
        let csv_path = dir.join("items.csv");
        std::fs::write(&csv_path, "sku,name,$times\nA1,Bolt,2\nB2,Nut,1\n").unwrap();

        let mut label = Label::new(320, 96, Dpmm::DPI_203);
        label.data = Some(DataBinding::Known(KnownBinding::CsvFile(CsvFile {
            path: "items.csv".into(),
            delimiter: ',',
            has_header: true,
            unknown: serde_json::Map::new(),
        })));

        match auto_load(&label, Some(&label_path)) {
            CsvAuto::Loaded(csv) => {
                assert_eq!(csv.name, "items.csv");
                assert_eq!(csv.table.columns, ["sku", "name", "$times"]);
                assert_eq!(csv.table.rows.len(), 2);
                assert_eq!(csv.lines, [2, 3]);
            }
            other => panic!("expected loaded CSV, got {other:?}"),
        }

        // Traversal path is refused for auto-load.
        label.data = Some(DataBinding::Known(KnownBinding::CsvFile(CsvFile {
            path: "../items.csv".into(),
            delimiter: ',',
            has_header: true,
            unknown: serde_json::Map::new(),
        })));
        assert!(matches!(
            auto_load(&label, Some(&label_path)),
            CsvAuto::Unavailable { beside: false, .. }
        ));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn resolve_beside_rejects_escaping_symlink() {
        let outer = scratch_dir("symlink_outer");
        let inner = outer.join("label_dir");
        std::fs::create_dir_all(&inner).unwrap();
        let secret = outer.join("secret.csv");
        std::fs::write(&secret, "a\n1\n").unwrap();
        let link = inner.join("escape.csv");
        std::os::unix::fs::symlink(&secret, &link).unwrap();

        let err = resolve_beside(&inner.join("a.relabel"), "escape.csv").unwrap_err();
        assert!(err.contains("outside"), "{err}");

        let _ = std::fs::remove_dir_all(&outer);
    }
}
