//! The files of the workspace that `@` lists in the composer.

use std::collections::VecDeque;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::thread;

use super::attachments::is_image_marker;

const MAX_FILES: usize = 20_000;

/// Paths relative to the workspace, with `/` between the names.
#[derive(Debug, Default)]
pub(super) struct FileScan {
    pub(super) files: Vec<String>,
    /// False when there are more files than those listed.
    pub(super) complete: bool,
}

/// Lists the files of a folder. The second argument turns false when nobody
/// waits for the result any more.
pub(super) type FileSource = Arc<dyn Fn(&Path, &dyn Fn() -> bool) -> FileScan + Send + Sync>;

/// The open `@` list. Its scan runs on a thread, which stops early when the
/// list is dropped.
pub(super) struct FileList {
    /// The offset of the `@` in the draft.
    pub(super) start: usize,
    pub(super) selected: usize,
    query: String,
    /// Indices into the files of the scan.
    matches: Vec<usize>,
    /// `None` while the scan runs.
    scan: Option<FileScan>,
    result: Receiver<FileScan>,
    _open: Arc<()>,
}

impl FileList {
    pub(super) fn open(start: usize, workspace: PathBuf, source: FileSource) -> Self {
        let (sender, result) = mpsc::channel();
        let open = Arc::new(());
        let waiting = Arc::downgrade(&open);
        // Without a thread the sender is dropped, which ends the scan.
        let _ = thread::Builder::new().spawn(move || {
            let scan = source(&workspace, &|| waiting.strong_count() > 0);
            let _ = sender.send(scan);
        });
        Self {
            start,
            selected: 0,
            query: String::new(),
            matches: Vec::new(),
            scan: None,
            result,
            _open: open,
        }
    }

    /// Takes the result of the scan. Returns whether it arrived now.
    pub(super) fn receive(&mut self) -> bool {
        if self.scan.is_some() {
            return false;
        }
        self.scan = match self.result.try_recv() {
            Ok(scan) => Some(scan),
            Err(TryRecvError::Disconnected) => Some(FileScan::default()),
            Err(TryRecvError::Empty) => return false,
        };
        self.filter();
        true
    }

    pub(super) fn set_query(&mut self, query: String) {
        if query != self.query {
            self.query = query;
            self.filter();
        }
    }

    fn filter(&mut self) {
        self.selected = 0;
        self.matches = self
            .scan
            .as_ref()
            .map(|scan| matching(&scan.files, &self.query))
            .unwrap_or_default();
    }

    pub(super) fn is_reading(&self) -> bool {
        self.scan.is_none()
    }

    pub(super) fn move_selection(&mut self, down: bool) {
        self.selected = if down {
            (self.selected + 1).min(self.matches.len().saturating_sub(1))
        } else {
            self.selected.saturating_sub(1)
        };
    }

    pub(super) fn selected_file(&self) -> Option<&str> {
        self.file(self.selected)
    }

    /// The matching file of a row.
    pub(super) fn file(&self, row: usize) -> Option<&str> {
        let index = *self.matches.get(row)?;
        Some(self.scan.as_ref()?.files[index].as_str())
    }

    /// What the list says besides the files; each line fits 46 columns.
    pub(super) fn notes(&self) -> Vec<String> {
        let Some(scan) = &self.scan else {
            return vec!["Reading the files: not complete yet.".to_string()];
        };
        let mut notes = Vec::new();
        if self.matches.is_empty() {
            notes.push("No file matches.".to_string());
        }
        if !scan.complete {
            notes.push(format!(
                "Not complete: only the first {} files.",
                scan.files.len()
            ));
        }
        notes
    }
}

/// How the draft names a file.
pub(super) fn mention(path: &str) -> String {
    if path.contains(char::is_whitespace) {
        format!("@\"{path}\"")
    } else {
        format!("@{path}")
    }
}

/// The files with the query in their path, in any case. Those whose name
/// starts with it come first.
fn matching(files: &[String], query: &str) -> Vec<usize> {
    let query = query.to_lowercase();
    let (mut first, mut rest) = (Vec::new(), Vec::new());
    for (index, file) in files.iter().enumerate() {
        let file = file.to_lowercase();
        let name = file.rsplit('/').next().unwrap_or_default();
        if name.starts_with(&query) {
            first.push(index);
        } else if file.contains(&query) {
            rest.push(index);
        }
    }
    first.append(&mut rest);
    first
}

/// The files git knows or would add. Outside a work tree, or without git, all
/// files that are not in a hidden folder.
pub(super) fn scan(workspace: &Path, wanted: &dyn Fn() -> bool) -> FileScan {
    let mut scan = git_files(workspace, MAX_FILES, wanted)
        .unwrap_or_else(|| walk(workspace, MAX_FILES, wanted));
    scan.files.sort_unstable();
    // git names a file with a merge conflict once per version.
    scan.files.dedup();
    scan
}

/// A path the composer can hold as it is.
fn is_plain(path: &str) -> bool {
    !path
        .chars()
        .any(|character| character.is_control() || is_image_marker(character))
}

fn git_files(workspace: &Path, limit: usize, wanted: &dyn Fn() -> bool) -> Option<FileScan> {
    // A repository can name a program as its file monitor; listing files must
    // not run it.
    let mut child = Command::new("git")
        .arg("-C")
        .arg(workspace)
        .args(["-c", "core.fsmonitor=false"])
        .args(["ls-files", "-z", "-co", "--exclude-standard"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut files = Vec::new();
    let mut stopped = false;
    if let Some(output) = child.stdout.take() {
        for path in BufReader::new(output).split(0) {
            let Ok(path) = path else { break };
            stopped = !wanted();
            if stopped {
                break;
            }
            let Some(path) = String::from_utf8(path).ok().filter(|path| is_plain(path)) else {
                continue;
            };
            // Deleted files and submodules are in the index too.
            if !workspace.join(&path).is_file() {
                continue;
            }
            stopped = files.len() == limit;
            if stopped {
                break;
            }
            files.push(path);
        }
    }
    if stopped {
        let _ = child.kill();
    }
    let status = child.wait().ok()?;
    (stopped || status.success()).then_some(FileScan {
        files,
        complete: !stopped,
    })
}

/// Nearer files come first, so that the limit cuts the deepest ones. Linked
/// folders are not entered: they can lead back.
fn walk(workspace: &Path, limit: usize, wanted: &dyn Fn() -> bool) -> FileScan {
    let mut files = Vec::new();
    let mut folders = VecDeque::from([(workspace.to_path_buf(), String::new())]);
    while let Some((folder, prefix)) = folders.pop_front() {
        let Ok(entries) = fs::read_dir(folder) else {
            continue;
        };
        for entry in entries.flatten() {
            if !wanted() {
                return FileScan {
                    files,
                    complete: false,
                };
            }
            let (Ok(kind), Ok(name)) = (entry.file_type(), entry.file_name().into_string()) else {
                continue;
            };
            if !is_plain(&name) {
                continue;
            }
            let path = format!("{prefix}{name}");
            if kind.is_dir() {
                if !name.starts_with('.') {
                    folders.push_back((entry.path(), format!("{path}/")));
                }
            } else if kind.is_file() || (kind.is_symlink() && entry.path().is_file()) {
                if files.len() == limit {
                    return FileScan {
                        files,
                        complete: false,
                    };
                }
                files.push(path);
            }
        }
    }
    FileScan {
        files,
        complete: true,
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::{FileScan, git_files, matching, mention, scan, walk};

    struct Folder(PathBuf);

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    impl Folder {
        fn new(name: &str, files: &[&str]) -> Self {
            let unique = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let folder = Self(std::env::temp_dir().join(format!(
                "leg-tui-files-{name}-{}-{unique}",
                std::process::id()
            )));
            for file in files {
                let path = folder.0.join(file);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, "text").unwrap();
            }
            folder
        }

        fn git(&self, arguments: &[&str]) {
            let output = Command::new("git")
                .arg("-C")
                .arg(&self.0)
                .args(arguments)
                .output()
                .expect("git runs");
            assert!(output.status.success(), "{arguments:?}: {output:?}");
        }
    }

    fn wanted() -> bool {
        true
    }

    fn listed(folder: &Path) -> Vec<String> {
        let FileScan { files, complete } = scan(folder, &wanted);
        assert!(complete);
        files
    }

    #[test]
    fn git_lists_tracked_and_new_files_but_not_ignored_or_deleted_ones() {
        let folder = Folder::new(
            "git",
            &[
                "src/main.rs",
                "src/gone.rs",
                "a b/é.txt",
                "target/out.o",
                ".github/ci.yml",
            ],
        );
        std::fs::write(folder.0.join(".gitignore"), "target/\n").unwrap();
        folder.git(&["init", "-q"]);
        folder.git(&["add", "src"]);
        std::fs::remove_file(folder.0.join("src/gone.rs")).unwrap();
        assert_eq!(
            listed(&folder.0),
            [".github/ci.yml", ".gitignore", "a b/é.txt", "src/main.rs"]
        );
        // In a folder of the work tree the paths start there.
        assert_eq!(listed(&folder.0.join("src")), ["main.rs"]);
    }

    #[test]
    fn listing_files_does_not_run_the_file_monitor_of_the_repository() {
        let folder = Folder::new("monitor", &["one"]);
        folder.git(&["init", "-q"]);
        folder.git(&["add", "one"]);
        folder.git(&["config", "core.fsmonitor", "touch ran; false"]);
        assert_eq!(listed(&folder.0), ["one"]);
    }

    #[test]
    fn without_git_hidden_folders_are_left_out() {
        let folder = Folder::new(
            "walk",
            &["top.txt", ".env", "a/b/deep.txt", ".hidden/x", "a/.cache/y"],
        );
        assert_eq!(listed(&folder.0), [".env", "a/b/deep.txt", "top.txt"]);
        assert!(git_files(&folder.0, 9, &wanted).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn a_walk_does_not_follow_a_linked_folder() {
        let folder = Folder::new("links", &["a/file"]);
        std::os::unix::fs::symlink(&folder.0, folder.0.join("a/back")).unwrap();
        std::os::unix::fs::symlink("file", folder.0.join("a/link")).unwrap();
        assert_eq!(listed(&folder.0), ["a/file", "a/link"]);
    }

    #[test]
    fn both_sources_stop_at_the_limit_and_when_nobody_waits() {
        let folder = Folder::new("limit", &["1", "2", "a/3"]);
        let check = |list: &dyn Fn(usize, &dyn Fn() -> bool) -> FileScan| {
            for (limit, complete) in [(2, false), (3, true)] {
                let scan = list(limit, &wanted);
                assert_eq!((scan.files.len(), scan.complete), (limit, complete));
            }
            let scan = list(3, &|| false);
            assert!(scan.files.is_empty() && !scan.complete);
        };
        check(&|limit, wanted| walk(&folder.0, limit, wanted));
        folder.git(&["init", "-q"]);
        check(&|limit, wanted| git_files(&folder.0, limit, wanted).expect("a work tree"));
    }

    #[test]
    fn names_that_start_with_the_query_come_before_other_matches() {
        let files = [
            "domain/x.rs",
            "main/y.rs",
            "src/Main.rs",
            "src/other.rs",
            "z/remain.rs",
        ]
        .map(String::from);
        let names = |query| {
            matching(&files, query)
                .into_iter()
                .map(|index| files[index].as_str())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            names("mai"),
            ["src/Main.rs", "domain/x.rs", "main/y.rs", "z/remain.rs"]
        );
        assert_eq!(names("SRC/o"), ["src/other.rs"]);
        assert_eq!(names("").len(), files.len());
        assert!(names("nothing").is_empty());
    }

    #[test]
    fn a_path_with_a_space_is_quoted() {
        assert_eq!(mention("src/main.rs"), "@src/main.rs");
        assert_eq!(mention("a b/c.txt"), "@\"a b/c.txt\"");
    }
}
