use anyhow::Context;
use camino::Utf8PathBuf;
use futures::prelude::*;
use globset::GlobBuilder;
use notify::{Config, PollWatcher, RecursiveMode};
use notify_debouncer_full::{FileIdMap, new_debouncer_opt};
use tokio_stream::wrappers::UnboundedReceiverStream;

async fn is_file(path: &std::path::Path) -> bool {
    tokio::fs::metadata(path)
        .await
        .map(|m| m.is_file())
        .unwrap_or(false)
}

/// A raw debounced directory watcher that yields relative paths of all created files.
pub struct RawDirectoryWatcher {
    debouncer: notify_debouncer_full::Debouncer<PollWatcher, FileIdMap>,
}

impl RawDirectoryWatcher {
    /// Starts watching `watch_path` and returns a stream of relative file paths for all created files.
    pub fn new(
        watch_path: Utf8PathBuf,
        interval: std::time::Duration,
        debounce: std::time::Duration,
    ) -> anyhow::Result<(Self, impl Stream<Item = Utf8PathBuf>)> {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();

        // Set up the polling configuration
        let poll_config = Config::default().with_poll_interval(interval);

        // Initialize the full debouncer
        let debouncer = new_debouncer_opt::<_, PollWatcher, FileIdMap>(
            debounce,
            None,
            move |res| {
                let _ = tx.send(res);
            },
            FileIdMap::new(),
            poll_config,
        )
        .context("Failed to create polling debouncer")?;

        let mut watcher = Self { debouncer };
        watcher
            .debouncer
            .watch(watch_path.as_std_path(), RecursiveMode::Recursive)
            .with_context(|| format!("Failed to start watching path: {:?}", watch_path))?;

        let event_stream = UnboundedReceiverStream::new(rx);

        let created_files_stream = event_stream
            .filter_map(|res| future::ready(res.ok()))
            .flat_map(futures::stream::iter)
            .filter(|e| future::ready(matches!(e.event.kind, notify::EventKind::Create(_))))
            .flat_map(|e| futures::stream::iter(e.event.paths))
            .filter(|p| {
                let p = p.clone();
                async move { is_file(&p).await }.boxed()
            })
            .filter_map(move |p| {
                future::ready(Utf8PathBuf::from_path_buf(p).ok().and_then(|utf8_p| {
                    utf8_p
                        .strip_prefix(&watch_path)
                        .ok()
                        .map(|r| r.to_path_buf())
                }))
            });

        Ok((watcher, created_files_stream))
    }
}

/// A debounced directory file watcher with optional glob pattern filtering.
pub struct DirectoryWatcher {
    _raw: RawDirectoryWatcher,
}

impl DirectoryWatcher {
    /// Initializes the debounced poll watcher and applies case-insensitive glob filtering to the output stream.
    pub fn new(
        watch_path: Utf8PathBuf,
        interval: std::time::Duration,
        debounce: std::time::Duration,
        pattern: Option<String>,
    ) -> anyhow::Result<(Self, impl Stream<Item = Utf8PathBuf>)> {
        let matcher = pattern
            .as_deref()
            .map(|pat| {
                GlobBuilder::new(pat)
                    .case_insensitive(true)
                    .literal_separator(true)
                    .build()
                    .with_context(|| format!("Invalid glob pattern: {:?}", pat))
                    .map(|glob| glob.compile_matcher())
            })
            .transpose()?;

        let (raw, raw_stream) = RawDirectoryWatcher::new(watch_path, interval, debounce)?;

        let filtered_stream = raw_stream.filter(move |relative_path| {
            future::ready(match &matcher {
                Some(m) => m.is_match(relative_path.as_str()),
                None => true,
            })
        });

        Ok((Self { _raw: raw }, filtered_stream))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use camino_tempfile::Builder;
    use std::fs;

    #[tokio::test]
    async fn test_raw_directory_watcher() {
        let temp = Builder::new().prefix("raw").tempdir().unwrap();

        let interval = std::time::Duration::from_millis(5);
        let debounce = std::time::Duration::from_millis(10);

        let (_watcher, mut stream) =
            RawDirectoryWatcher::new(temp.path().to_path_buf(), interval, debounce).unwrap();

        // Let the watcher initialize
        tokio::time::sleep(std::time::Duration::from_millis(15)).await;

        // Create a file
        let file_path = temp.path().join("hello.txt");
        fs::write(&file_path, b"hello").unwrap();

        // Create a subdirectory (should be ignored by is_file check)
        let dir_path = temp.path().join("subdir");
        fs::create_dir(&dir_path).unwrap();

        // Await the next event on the stream
        let next_event =
            tokio::time::timeout(std::time::Duration::from_millis(500), stream.next()).await;

        assert!(next_event.is_ok(), "Timeout waiting for event");
        let path = next_event.unwrap().expect("Stream terminated early");
        assert_eq!(path, Utf8PathBuf::from("hello.txt"));
    }

    #[tokio::test]
    async fn test_directory_watcher_with_pattern() {
        let temp = Builder::new().prefix("pattern").tempdir().unwrap();

        let interval = std::time::Duration::from_millis(5);
        let debounce = std::time::Duration::from_millis(10);

        let (_watcher, mut stream) = DirectoryWatcher::new(
            temp.path().to_path_buf(),
            interval,
            debounce,
            Some("*.txt".to_string()),
        )
        .unwrap();

        // Let the watcher initialize
        tokio::time::sleep(std::time::Duration::from_millis(15)).await;

        // Create a file matching the pattern
        let txt_path = temp.path().join("match.txt");
        fs::write(&txt_path, b"match").unwrap();

        // Create a file not matching the pattern
        let log_path = temp.path().join("ignored.log");
        fs::write(&log_path, b"ignored").unwrap();

        // Await the next event on the stream (should be match.txt)
        let next_event =
            tokio::time::timeout(std::time::Duration::from_millis(500), stream.next()).await;

        assert!(next_event.is_ok(), "Timeout waiting for event");
        let path = next_event.unwrap().expect("Stream terminated early");
        assert_eq!(path, Utf8PathBuf::from("match.txt"));

        // There should be no more events for ignored.log.
        // Let's wait a short bit to confirm.
        let quiet =
            tokio::time::timeout(std::time::Duration::from_millis(100), stream.next()).await;
        assert!(quiet.is_err(), "Should not have received log file event");
    }

    #[tokio::test]
    async fn test_directory_watcher_case_insensitive_and_literal_separator() {
        let temp = Builder::new().prefix("case_sep").tempdir().unwrap();

        let interval = std::time::Duration::from_millis(5);
        let debounce = std::time::Duration::from_millis(10);

        let (_watcher, mut stream) = DirectoryWatcher::new(
            temp.path().to_path_buf(),
            interval,
            debounce,
            Some("*.{txt,log}".to_string()),
        )
        .unwrap();

        tokio::time::sleep(std::time::Duration::from_millis(15)).await;

        // Uppercase extension at root should match case-insensitively
        fs::write(temp.path().join("REPORT.TXT"), b"upper").unwrap();

        // Nested file should NOT match `*.{txt,log}` because literal_separator(true) is enabled
        let sub_dir = temp.path().join("nested");
        fs::create_dir(&sub_dir).unwrap();
        fs::write(sub_dir.join("deep.txt"), b"nested").unwrap();

        let next_event =
            tokio::time::timeout(std::time::Duration::from_millis(500), stream.next()).await;
        assert!(next_event.is_ok(), "Timeout waiting for event");
        let path = next_event.unwrap().expect("Stream terminated early");
        assert_eq!(path, Utf8PathBuf::from("REPORT.TXT"));

        // Nested file should not be yielded
        let quiet =
            tokio::time::timeout(std::time::Duration::from_millis(100), stream.next()).await;
        assert!(
            quiet.is_err(),
            "Should not have matched nested file without **"
        );
    }

    #[tokio::test]
    async fn test_directory_watcher_recursive_glob_case_insensitive() {
        let temp = Builder::new().prefix("recursive_case").tempdir().unwrap();

        let interval = std::time::Duration::from_millis(5);
        let debounce = std::time::Duration::from_millis(10);

        let (_watcher, mut stream) = DirectoryWatcher::new(
            temp.path().to_path_buf(),
            interval,
            debounce,
            Some("**/*.mp4".to_string()),
        )
        .unwrap();

        tokio::time::sleep(std::time::Duration::from_millis(15)).await;

        let sub_dir = temp.path().join("Movies");
        fs::create_dir(&sub_dir).unwrap();
        fs::write(sub_dir.join("Clip.MP4"), b"video").unwrap();

        let next_event =
            tokio::time::timeout(std::time::Duration::from_millis(500), stream.next()).await;
        assert!(next_event.is_ok(), "Timeout waiting for event");
        let path = next_event.unwrap().expect("Stream terminated early");
        assert_eq!(path, Utf8PathBuf::from("Movies/Clip.MP4"));
    }

    #[test]
    fn test_directory_watcher_invalid_pattern() {
        let temp = Builder::new().prefix("invalid_pat").tempdir().unwrap();
        let res = DirectoryWatcher::new(
            temp.path().to_path_buf(),
            std::time::Duration::from_millis(5),
            std::time::Duration::from_millis(10),
            Some("[unclosed".to_string()),
        );
        assert!(res.is_err(), "Expected error for invalid glob pattern");
    }
}
