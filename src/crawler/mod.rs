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

fn save_json(path: &Path, value: &impl Serialize, max_bytes: u64) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
    {
        let mut writer = BoundedWriter {
            output: BufWriter::new(temporary.as_file_mut()),
            remaining: max_bytes,
        };
        serde_json::to_writer(&mut writer, value).map_err(|error| {
            io::Error::new(
                error.io_error_kind().unwrap_or(io::ErrorKind::InvalidData),
                error,
            )
        })?;
        writer.flush()?;
    }
    temporary.as_file().sync_all()?;
    temporary.persist(path).map_err(|error| error.error)?;
    #[cfg(unix)]
    File::open(parent)?.sync_all()?;
    Ok(())
}

struct BoundedWriter<W> {
    output: W,
    remaining: u64,
}

impl<W: Write> Write for BoundedWriter<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() as u64 > self.remaining {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "JSON exceeds its byte limit",
            ));
        }
        let written = self.output.write(bytes)?;
        self.remaining -= written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.output.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checkpoint_serialization_stops_at_the_limit_and_preserves_previous_state() {
        let mut writer = BoundedWriter {
            output: Vec::new(),
            remaining: 8,
        };
        let error = serde_json::to_writer(&mut writer, &["one", "two"]).unwrap_err();
        assert_eq!(error.io_error_kind(), Some(io::ErrorKind::InvalidData));
        assert!(writer.output.len() <= 8);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("frontier.json");
        fs::write(&path, "existing checkpoint").unwrap();
        assert_eq!(
            save_json(&path, &["one", "two"], 8).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(fs::read_to_string(path).unwrap(), "existing checkpoint");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}
