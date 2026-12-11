use std::fs::File;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use crate::ExportChunk;

// Progress moves once per write, so this also sets its granularity.
const WRITE_BYTES: usize = 256 << 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WriteOutcome {
    pub rows: usize,
    // If set, `path` is left as it was; `rows` had been written when the stop came.
    pub cancelled: bool,
}

// Writes beside the target and renames over it at the end, so a stop or error keeps the old file.
// An empty export still replaces the file. `progress` gets the rows written so far.
pub fn write_chunks(
    path: &Path,
    chunks: impl IntoIterator<Item = ExportChunk>,
    stop: &AtomicBool,
    progress: impl FnMut(usize),
) -> io::Result<WriteOutcome> {
    if stop.load(Ordering::Relaxed) {
        return Ok(WriteOutcome { rows: 0, cancelled: true });
    }
    let partial = partial_path(path);
    let written = write_file(&partial, chunks, stop, progress);
    let placed = match &written {
        Ok(WriteOutcome { cancelled: false, .. }) => std::fs::rename(&partial, path),
        _ => Ok(()),
    };
    if !matches!(written, Ok(WriteOutcome { cancelled: false, .. })) || placed.is_err() {
        let _ = std::fs::remove_file(&partial);
    }
    placed?;
    written
}

fn partial_path(path: &Path) -> PathBuf {
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    path.with_file_name(format!(".{name}.barsql-partial"))
}

fn write_file(
    path: &Path,
    chunks: impl IntoIterator<Item = ExportChunk>,
    stop: &AtomicBool,
    mut progress: impl FnMut(usize),
) -> io::Result<WriteOutcome> {
    let mut file = File::create(path)?;
    let (mut pending, mut pending_rows, mut written) = (String::new(), 0, 0);
    let mut flush = |pending: &mut String, pending_rows: &mut usize, written: &mut usize| -> io::Result<()> {
        file.write_all(pending.as_bytes())?;
        *written += *pending_rows;
        pending.clear();
        *pending_rows = 0;
        progress(*written);
        Ok(())
    };
    for chunk in chunks {
        if stop.load(Ordering::Relaxed) {
            return Ok(WriteOutcome { rows: written, cancelled: true });
        }
        pending.push_str(&chunk.text);
        pending_rows += chunk.rows;
        if pending.len() >= WRITE_BYTES {
            flush(&mut pending, &mut pending_rows, &mut written)?;
        }
    }
    if !pending.is_empty() {
        flush(&mut pending, &mut pending_rows, &mut written)?;
    }
    Ok(WriteOutcome { rows: written, cancelled: false })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunk(text: &str, rows: usize) -> ExportChunk {
        ExportChunk { text: text.into(), rows }
    }

    #[test]
    fn chunks_land_in_a_fresh_file_with_progress() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out.csv");
        std::fs::write(&path, "old contents that must go").unwrap();
        let big = "x".repeat(WRITE_BYTES);
        let mut seen = Vec::new();
        let outcome = write_chunks(
            &path,
            [chunk("a,b\n", 1), chunk(&big, 2), chunk("\nz", 1)],
            &AtomicBool::new(false),
            |rows| seen.push(rows),
        )
        .unwrap();
        assert_eq!(outcome, WriteOutcome { rows: 4, cancelled: false });
        assert_eq!(seen, [3, 4]);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), format!("a,b\n{big}\nz"));
    }

    #[test]
    fn an_empty_export_empties_the_file_and_a_stop_is_an_outcome() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out.json");
        std::fs::write(&path, "old").unwrap();
        let outcome = write_chunks(&path, [], &AtomicBool::new(false), |_| {}).unwrap();
        assert_eq!(outcome, WriteOutcome { rows: 0, cancelled: false });
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "");
        let stopped = write_chunks(&path, [chunk("[", 0)], &AtomicBool::new(true), |_| {}).unwrap();
        assert_eq!(stopped, WriteOutcome { rows: 0, cancelled: true });
    }

    #[test]
    fn a_stop_midway_keeps_the_previous_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out.csv");
        std::fs::write(&path, "the good export").unwrap();
        let stop = AtomicBool::new(false);
        let big = "x".repeat(WRITE_BYTES);
        let chunks = [chunk(&big, 1), chunk(&big, 1), chunk("tail", 1)].into_iter().enumerate().map(|(i, c)| {
            if i == 2 {
                stop.store(true, Ordering::Relaxed);
            }
            c
        });
        let outcome = write_chunks(&path, chunks, &stop, |_| {}).unwrap();
        assert_eq!(outcome, WriteOutcome { rows: 2, cancelled: true });
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "the good export");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1, "the partial file is gone");
    }
}
