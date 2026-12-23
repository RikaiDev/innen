//! Reading the journal one line at a time, so no reader holds all of it.

use std::fs;
use std::path::{Path, PathBuf};

/// The journal file of a knowledge base.
pub(crate) fn journal_file(root: &Path) -> PathBuf {
    root.join(".innen").join("journal.jsonl")
}

/// One non-blank journal line, without its line break.
pub(crate) struct Line<'a> {
    /// 1-based line number in the file.
    pub number: usize,
    /// Byte offset of the line in the file.
    pub offset: u64,
    pub bytes: &'a [u8],
}

/// Read the journal one line at a time. A missing journal has no lines.
pub(crate) fn for_each_line<E: From<std::io::Error>>(
    root: &Path,
    each: impl FnMut(Line<'_>) -> Result<(), E>,
) -> Result<(), E> {
    match fs::File::open(journal_file(root)) {
        Ok(file) => for_each_line_in(file, each),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// [`for_each_line`] over an already open journal.
pub(crate) fn for_each_line_in<E: From<std::io::Error>>(
    file: fs::File,
    mut each: impl FnMut(Line<'_>) -> Result<(), E>,
) -> Result<(), E> {
    use std::io::BufRead as _;
    let mut reader = std::io::BufReader::with_capacity(1 << 20, file);
    let mut buffer = Vec::new();
    let (mut number, mut offset) = (0, 0);
    loop {
        buffer.clear();
        let read = reader.read_until(b'\n', &mut buffer)?;
        if read == 0 {
            return Ok(());
        }
        number += 1;
        let bytes = buffer.strip_suffix(b"\n").unwrap_or(&buffer);
        if !bytes.trim_ascii().is_empty() {
            each(Line {
                number,
                offset,
                bytes,
            })?;
        }
        offset += read as u64;
    }
}
