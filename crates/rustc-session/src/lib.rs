//! what an entry in a crate's incremental directory is, by its name, as rustc names them. the Rust
//! builder and the engine both read these names.

/// an entry of a crate's incremental directory, by its name, as rustc 1.99.0 and 1.100.0 name them
/// (`rustc_incremental/src/persist/fs.rs`, `extract_timestamp_from_session_dir` and
/// `lock_file_path`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionName {
    /// `s-` and a stem that doesn't end in `-working`: a finished session. rustc names one
    /// `s-<time>-<random>-<hash>`, its time in base 36. `time` is that time, or none for a stem of
    /// another shape, whose time can't be read.
    Finished { time: Option<u128> },
    /// `s-<stem>-working`: a session rustc is still writing.
    Working,
    /// `s-<stem>.lock`: a session's lock file.
    Lock,
    /// anything else.
    Other,
}

impl SessionName {
    pub fn of(name: &str) -> Self {
        let Some(stem) = name.strip_prefix("s-") else {
            return Self::Other;
        };
        if name.ends_with(".lock") {
            return Self::Lock;
        }
        if name.ends_with("-working") {
            return Self::Working;
        }
        let mut parts = stem.splitn(3, '-');
        let time = match (parts.next(), parts.next(), parts.next()) {
            (Some(time), Some(_), Some(_)) => u128::from_str_radix(time, 36).ok(),
            _ => None,
        };
        Self::Finished { time }
    }

    /// whether the entry is a session, finished or still being written.
    pub fn is_session(self) -> bool {
        matches!(self, Self::Finished { .. } | Self::Working)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_kind_of_entry_is_read_by_its_name() {
        assert_eq!(
            SessionName::of("s-h2nkd1v1zv-1sk5zf8-6yq9c4f3d4aw8oe9vk0xgrb5h"),
            SessionName::Finished {
                time: Some(u128::from_str_radix("h2nkd1v1zv", 36).unwrap())
            }
        );
        assert_eq!(
            SessionName::of("s-h2nkd1v1zv-1sk5zf8-working"),
            SessionName::Working
        );
        assert_eq!(
            SessionName::of("s-h2nkd1v1zv-1sk5zf8.lock"),
            SessionName::Lock
        );
        assert_eq!(SessionName::of("query-cache.bin"), SessionName::Other);
        assert!(SessionName::Working.is_session() && !SessionName::Lock.is_session());
    }

    // a session's stem of another shape is still a session, whose time can't be read.
    #[test]
    fn a_stem_of_another_shape_is_a_session_without_a_time() {
        assert_eq!(
            SessionName::of("s-old"),
            SessionName::Finished { time: None }
        );
        assert_eq!(
            SessionName::of("s-not!base36-a-b"),
            SessionName::Finished { time: None }
        );
        assert_eq!(SessionName::of("s-new-working"), SessionName::Working);
    }
}
