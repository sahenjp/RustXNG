use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::path::Path;

pub(crate) fn open_regular(path: &Path) -> io::Result<File> {
    if !path.symlink_metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "not a regular file",
        ));
    }
    open_checked(path, OpenOptions::new().read(true))
}

pub(super) fn open_checked(path: &Path, options: &mut OpenOptions) -> io::Result<File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(no_follow_flags()?);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "not a regular file",
        ));
    }
    Ok(file)
}

#[cfg(unix)]
fn no_follow_flags() -> io::Result<i32> {
    // These ABIs assign different values to O_NOFOLLOW and O_NONBLOCK.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        let no_follow = if cfg!(any(
            target_arch = "arm",
            target_arch = "aarch64",
            target_arch = "powerpc",
            target_arch = "powerpc64"
        )) {
            0x8000
        } else {
            0x20000
        };
        let nonblock = if cfg!(any(target_arch = "mips", target_arch = "mips64")) {
            0x80
        } else if cfg!(target_arch = "sparc64") {
            0x4000
        } else {
            0x800
        };
        Ok(no_follow | nonblock)
    }
    #[cfg(any(
        target_vendor = "apple",
        target_os = "freebsd",
        target_os = "dragonfly",
        target_os = "netbsd",
        target_os = "openbsd"
    ))]
    {
        Ok(0x100 | 0x4)
    }
    #[cfg(not(any(
        target_os = "linux",
        target_os = "android",
        target_vendor = "apple",
        target_os = "freebsd",
        target_os = "dragonfly",
        target_os = "netbsd",
        target_os = "openbsd"
    )))]
    {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "no-follow file open",
        ))
    }
}

pub(crate) fn read_bounded(path: &Path, limit: u64) -> io::Result<Vec<u8>> {
    let file = open_regular(path)?;
    check_size(&file, limit)?;
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(size_error(limit));
    }
    Ok(bytes)
}

pub(super) fn check_size(file: &File, limit: u64) -> io::Result<u64> {
    let size = file.metadata()?.len();
    if size > limit {
        return Err(size_error(limit));
    }
    Ok(size)
}

fn size_error(limit: u64) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("file exceeds the {limit}-byte limit"),
    )
}

pub(crate) struct LimitedString<const LIMIT: usize>(pub(crate) String);

impl<'de, const LIMIT: usize> serde::Deserialize<'de> for LimitedString<LIMIT> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor<const LIMIT: usize>;

        impl<const LIMIT: usize> serde::de::Visitor<'_> for Visitor<LIMIT> {
            type Value = LimitedString<LIMIT>;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(formatter, "a string of at most {LIMIT} bytes")
            }

            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
                if value.len() > LIMIT {
                    return Err(E::custom(format!("string exceeds the {LIMIT}-byte limit")));
                }
                Ok(LimitedString(value.to_owned()))
            }
        }

        deserializer.deserialize_str(Visitor::<LIMIT>)
    }
}

pub(crate) fn limited_string<'de, D: serde::Deserializer<'de>, const LIMIT: usize>(
    deserializer: D,
) -> Result<String, D::Error> {
    serde::Deserialize::deserialize(deserializer).map(|value: LimitedString<LIMIT>| value.0)
}
