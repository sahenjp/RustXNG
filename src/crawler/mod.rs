//! Scheduling, pacing, and persistent state for the native crawler.

pub mod adaptive;
pub mod frontier;
pub mod metadata;
pub mod politeness;

use std::fs;
#[cfg(unix)]
use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::Path;

use serde::Serialize;

fn save_json(path: &Path, value: &impl Serialize, max_bytes: Option<u64>) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
    {
        let mut writer = BufWriter::new(temporary.as_file_mut());
        serde_json::to_writer(&mut writer, value)?;
        writer.flush()?;
    }
    let file = temporary.as_file();
    if let Some(limit) = max_bytes
        && file.metadata()?.len() > limit
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("checkpoint exceeds the {limit}-byte limit"),
        ));
    }
    file.sync_all()?;
    temporary.persist(path).map_err(|error| error.error)?;
    #[cfg(unix)]
    File::open(parent)?.sync_all()?;
    Ok(())
}
