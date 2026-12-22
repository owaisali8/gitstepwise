//! Cloning a repository with the `git` command: reading what was typed as
//! its address, following the clone's progress, and stopping it.
//!
//! `clone` blocks until Git is done, so callers run it on a background
//! thread.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use crate::git::git;
use crate::git_branches::error_text;

/// A repository to clone.
#[derive(Clone, Debug, PartialEq)]
pub struct Source {
    /// What Git is given: a URL, an SSH address or a local path.
    pub url: String,
    /// The repository's name, for the folder it goes in.
    pub name: String,
}

impl Source {
    /// Read an address as people type or paste it: a URL (a page inside a
    /// GitHub repository will do), an SSH address, `owner/name` for one on
    /// GitHub, a local path, or a whole `git clone …` command.
    pub fn parse(typed: &str) -> Option<Self> {
        let typed = typed.trim();
        let typed = typed.strip_prefix("git clone ").unwrap_or(typed).trim();
        let typed = typed.trim_matches(['"', '\'']);
        // Git would read a leading hyphen as an option.
        if typed.is_empty() || typed.starts_with('-') {
            return None;
        }
        let path = Path::new(typed);
        if path.is_absolute() {
            return Some(Self {
                url: typed.to_string(),
                name: folder_name(path.file_name()?.to_str()?)?,
            });
        }
        if typed.contains(char::is_whitespace) {
            return None;
        }

        if let Some((scheme, rest)) = typed.split_once("://") {
            if !["https", "http", "ssh", "git", "file"].contains(&scheme.to_ascii_lowercase().as_str()) {
                return None;
            }
            let rest = rest.split(['?', '#']).next()?.trim_end_matches('/');
            let (host, path) = rest.split_once('/')?;
            if scheme.to_ascii_lowercase().starts_with("http")
                && ["github.com", "www.github.com"].contains(&host.to_ascii_lowercase().as_str())
            {
                return Self::on_github(path);
            }
            return Some(Self {
                url: format!("{scheme}://{rest}"),
                name: folder_name(path)?,
            });
        }
        // Like git@github.com:owner/name.git.
        if let Some((host, path)) = typed.split_once(':') {
            let is_host = host.contains('@') && !host.contains('/');
            return is_host.then_some(())
                .and_then(|()| folder_name(path))
                .map(|name| Self { url: typed.to_string(), name });
        }

        let parts: Vec<&str> = typed.trim_end_matches('/').split('/').collect();
        match parts[..] {
            [_, _] => Self::on_github(typed),
            // github.com/owner/name, without the https://.
            [host, _, _, ..] if host.contains('.') && !host.starts_with('.') => Self::parse(&format!("https://{typed}")),
            _ => None,
        }
    }

    /// The GitHub repository a path like `owner/name/tree/main` is in.
    fn on_github(path: &str) -> Option<Self> {
        let mut parts = path.split('/').filter(|part| !part.is_empty());
        let (owner, name) = (parts.next()?, parts.next()?);
        let name = name.strip_suffix(".git").unwrap_or(name);
        let plain = |part: &str| {
            !matches!(part, "" | "." | "..")
                && part.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        };
        (plain(owner) && plain(name)).then(|| Self {
            url: format!("https://github.com/{owner}/{name}.git"),
            name: name.to_string(),
        })
    }
}

/// The folder a repository goes in, from the last part of its address.
/// Characters Windows doesn't allow in a name become hyphens.
fn folder_name(path: &str) -> Option<String> {
    let last = path.trim_end_matches(['/', '\\']).rsplit(['/', '\\']).next()?;
    let last = last.strip_suffix(".git").unwrap_or(last);
    let name: String = last
        .chars()
        .map(|c| if c.is_control() || "<>:\"|?*".contains(c) { '-' } else { c })
        .collect();
    (!matches!(name.as_str(), "" | "." | "..")).then_some(name)
}

/// Why a repository can't be cloned into `path`, if it can't.
pub fn folder_problem(path: &Path) -> Option<&'static str> {
    if !path.is_absolute() {
        return Some("Give the whole path, from the drive or the root folder.");
    }
    if path.is_file() {
        return Some("There's a file with this name already.");
    }
    let has_files = std::fs::read_dir(path).is_ok_and(|mut entries| entries.next().is_some());
    has_files.then_some("This folder already has files in it. Git can only clone to an empty folder.")
}

/// How far a clone has come.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CloneProgress {
    /// From 0 to 1, over the whole clone.
    pub fraction: f32,
    /// What Git says it's doing.
    pub text: String,
}

impl CloneProgress {
    /// Take in a line of Git's output. Returns whether it was progress,
    /// rather than something Git had to say.
    fn read(&mut self, line: &str) -> bool {
        // Where each stage starts, and how much of the whole it is.
        const STAGES: [(&str, f32, f32); 6] = [
            ("Enumerating objects", 0., 0.),
            ("Counting objects", 0., 0.),
            ("Compressing objects", 0., 0.1),
            ("Receiving objects", 0.1, 0.6),
            ("Resolving deltas", 0.7, 0.1),
            ("Updating files", 0.8, 0.2),
        ];
        let line = line.strip_prefix("remote: ").unwrap_or(line).trim();
        if line.starts_with("Cloning into ") || line.starts_with("Total ") {
            return true;
        }
        let Some((stage, start, share)) = STAGES.iter().find(|(stage, _, _)| line.starts_with(stage)) else {
            return false;
        };
        let percent = line[stage.len()..]
            .trim_start_matches(':')
            .split_once('%')
            .and_then(|(percent, _)| percent.trim().parse::<f32>().ok());
        if let Some(percent) = percent {
            // Submodules go through the stages again: never step back.
            self.fraction = self.fraction.max(start + share * percent / 100.);
        }
        self.text = line.to_string();
        true
    }
}

/// Stops a clone from another thread.
#[derive(Default)]
pub struct Canceller {
    cancelled: AtomicBool,
    /// `clone` has returned, and has cleared up if it was cancelled.
    done: AtomicBool,
    child: Mutex<Option<Child>>,
}

impl Canceller {
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        if let Some(child) = self.child.lock().unwrap_or_else(PoisonError::into_inner).as_mut() {
            stop(child);
        }
    }

    /// Stop the clone and wait a moment for it to clear up, when the app
    /// quits.
    pub fn cancel_and_wait(&self) {
        self.cancel();
        for _ in 0..100 {
            if self.done.load(Ordering::SeqCst) {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }
}

/// End a running Git. On Windows, `git` can be a small program that starts
/// the real one, so everything it started ends too.
fn stop(child: &mut Child) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        std::process::Command::new("taskkill")
            .args(["/T", "/F", "/PID", &child.id().to_string()])
            .creation_flags(CREATE_NO_WINDOW)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .ok();
    }
    child.kill().ok();
}

#[derive(Clone, Debug, PartialEq)]
pub enum CloneOutcome {
    /// It's there. The warning is what went wrong after the clone itself,
    /// like a submodule that couldn't be fetched.
    Cloned { warning: Option<String> },
    Cancelled,
}

/// Clone the repository at `url`, and its submodules, into `folder`, which
/// mustn't exist or must be empty. Nothing is left there if it fails or is
/// cancelled.
pub fn clone(
    url: &str,
    folder: &Path,
    canceller: &Canceller,
    on_progress: impl FnMut(CloneProgress),
) -> Result<CloneOutcome, String> {
    let result = run_clone(url, folder, canceller, on_progress);
    canceller.done.store(true, Ordering::SeqCst);
    result
}

fn run_clone(
    url: &str,
    folder: &Path,
    canceller: &Canceller,
    mut on_progress: impl FnMut(CloneProgress),
) -> Result<CloneOutcome, String> {
    if let Some(problem) = folder_problem(folder) {
        return Err(problem.to_string());
    }
    let existed = folder.is_dir();
    let start = dirs::home_dir().filter(|home| home.is_dir()).unwrap_or_else(|| PathBuf::from("."));
    let mut child = git(&start)
        .args(["clone", "--recursive", "--progress", "--", url])
        .arg(folder)
        // In English, for `CloneProgress` to read.
        .env("LC_ALL", "C")
        // Fail rather than wait for a password nobody is asked for. A
        // credential helper can still show its own window.
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| format!("Couldn't run git: {err}"))?;
    let stderr = child.stderr.take();
    *canceller.child.lock().unwrap_or_else(PoisonError::into_inner) = Some(child);
    if canceller.is_cancelled() {
        // Cancelled before there was anything to stop.
        canceller.cancel();
    }

    let mut progress = CloneProgress::default();
    let mut said = String::new();
    if let Some(stderr) = stderr {
        read_lines(stderr, |line| {
            if progress.read(line) {
                on_progress(progress.clone());
            } else {
                said.push_str(line);
                said.push('\n');
            }
        });
    }
    let child = canceller.child.lock().unwrap_or_else(PoisonError::into_inner).take();
    let succeeded = child
        .and_then(|mut child| child.wait().ok())
        .is_some_and(|status| status.success());

    if canceller.is_cancelled() {
        remove(folder, existed);
        return Ok(CloneOutcome::Cancelled);
    }
    if succeeded {
        return Ok(CloneOutcome::Cloned { warning: None });
    }
    let mut error = error_text(said.as_bytes(), b"");
    if error.is_empty() {
        error = "Git stopped with an error.".into();
    }
    // Git clears up after a clone that failed, but keeps one that only
    // stumbled on a submodule or on writing the files.
    if folder.join(".git").exists() {
        return Ok(CloneOutcome::Cloned { warning: Some(error) });
    }
    if error.contains("could not read Username") || error.contains("could not read Password") {
        error = format!(
            "Git has no login for this repository. It may be private, or the address may be wrong.\n\n{error}"
        );
    }
    Err(error)
}

/// Call `each` with every line of `from`. Git ends a line that it's going
/// to write over with a carriage return.
fn read_lines(mut from: impl Read, mut each: impl FnMut(&str)) {
    let mut line = Vec::new();
    let mut buffer = [0; 4096];
    let mut end = |line: &mut Vec<u8>| {
        let text = String::from_utf8_lossy(line);
        if !text.trim().is_empty() {
            each(text.trim_end());
        }
        line.clear();
    };
    loop {
        let read = match from.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => read,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        for &byte in &buffer[..read] {
            if byte == b'\r' || byte == b'\n' {
                end(&mut line);
            } else {
                line.push(byte);
            }
        }
    }
    end(&mut line);
}

/// Remove a clone that was cancelled. The folder itself stays if it was
/// there before. Windows can hold on to files for a moment after a program
/// ends, so it tries a few times.
fn remove(folder: &Path, existed: bool) {
    for _ in 0..15 {
        if !folder.exists() || std::fs::remove_dir_all(folder).is_ok() {
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    if existed {
        std::fs::create_dir_all(folder).ok();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn parsed(typed: &str) -> Option<(String, String)> {
        Source::parse(typed).map(|source| (source.url, source.name))
    }

    #[test]
    fn github_repositories_are_read_however_they_are_typed() {
        let expected = Some(("https://github.com/owner/my.app.git".to_string(), "my.app".to_string()));
        for typed in [
            "owner/my.app",
            " https://github.com/owner/my.app ",
            "https://github.com/owner/my.app.git",
            "https://github.com/owner/my.app/",
            "https://github.com/owner/my.app/tree/main/src?tab=readme#top",
            "github.com/owner/my.app",
            "git clone https://github.com/owner/my.app.git",
        ] {
            assert_eq!(parsed(typed), expected, "{typed}");
        }
    }

    #[test]
    fn other_addresses_are_kept_as_they_are() {
        for (typed, name) in [
            ("git@github.com:owner/app.git", "app"),
            ("ssh://git@example.com:2222/team/app.git", "app"),
            ("https://gitlab.com/group/sub/app", "app"),
            ("https://user@dev.azure.com/org/project/_git/app", "app"),
        ] {
            assert_eq!(parsed(typed), Some((typed.to_string(), name.to_string())));
        }
    }

    #[test]
    fn half_typed_and_unsafe_addresses_are_refused() {
        for typed in [
            "",
            "owner",
            "owner/",
            "https://",
            "https://github.com",
            "https://github.com/owner",
            "--upload-pack=touch x",
            "ext::sh -c touch% x",
            "ext::x/y",
            "../up",
            "./here",
            "owner/..",
            "some words/here",
            "https://example.com/..",
        ] {
            assert_eq!(parsed(typed), None, "{typed}");
        }
    }

    #[test]
    fn progress_moves_through_the_stages() {
        let mut progress = CloneProgress::default();
        assert!(progress.read("Cloning into '/code/app'..."));
        assert!(progress.read("remote: Enumerating objects: 120, done."));
        assert_eq!(progress.fraction, 0.);
        assert!(progress.read("remote: Compressing objects: 100% (80/80), done."));
        assert!((progress.fraction - 0.1).abs() < 0.001);
        assert!(progress.read("Receiving objects:  50% (60/120), 1.20 MiB | 2.40 MiB/s"));
        assert!((progress.fraction - 0.4).abs() < 0.001);
        assert_eq!(progress.text, "Receiving objects:  50% (60/120), 1.20 MiB | 2.40 MiB/s");
        // A submodule starts over; the bar doesn't.
        assert!(progress.read("Receiving objects:   1% (1/90)"));
        assert!((progress.fraction - 0.4).abs() < 0.001);
        assert!(!progress.read("fatal: repository 'x' not found"));
        assert!(!progress.read("remote: Repository not found."));
    }

    #[test]
    fn lines_end_with_either_kind_of_return() {
        let mut lines = Vec::new();
        read_lines("a 1%\ra 2%\r\nb\n\nc".as_bytes(), |line| lines.push(line.to_string()));
        assert_eq!(lines, ["a 1%", "a 2%", "b", "c"]);
    }

    fn sh(dir: &Path, args: &[&str]) {
        let output = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=Test", "-c", "user.email=test@example.com", "-c", "commit.gpgsign=false"])
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
    }

    /// A folder with a repository in `source`, holding one file.
    fn with_source(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("gitstepwise-clone-{}-{name}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        let source = dir.join("source");
        std::fs::create_dir_all(&source).unwrap();
        sh(&source, &["init", "-q", "-b", "main"]);
        std::fs::write(source.join("a.txt"), "one").unwrap();
        sh(&source, &["add", "a.txt"]);
        sh(&source, &["commit", "-q", "-m", "First"]);
        dir
    }

    #[test]
    fn a_repository_is_cloned_into_a_new_or_empty_folder() {
        let dir = with_source("new");
        let source = dir.join("source");
        let url = source.to_str().unwrap();
        // Folders on the way are made too.
        let target = dir.join("some/where/app");
        let done = clone(url, &target, &Canceller::default(), |_| {});
        assert_eq!(done, Ok(CloneOutcome::Cloned { warning: None }));
        assert_eq!(std::fs::read_to_string(target.join("a.txt")).unwrap(), "one");

        // It's not empty any more: what's there is left alone.
        assert!(folder_problem(&target).is_some());
        assert!(clone(url, &target, &Canceller::default(), |_| {}).is_err());
        assert!(target.join("a.txt").exists());

        let empty = dir.join("empty");
        std::fs::create_dir(&empty).unwrap();
        assert!(clone(url, &empty, &Canceller::default(), |_| {}).is_ok());
        assert!(empty.join("a.txt").exists());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_failed_or_cancelled_clone_leaves_nothing_behind() {
        let dir = with_source("failed");
        let target = dir.join("app");
        let missing = dir.join("missing");
        let err = clone(missing.to_str().unwrap(), &target, &Canceller::default(), |_| {}).unwrap_err();
        assert!(err.contains("missing"), "{err}");
        assert!(!target.exists());

        let canceller = Canceller::default();
        canceller.cancel();
        let source = dir.join("source");
        let done = clone(source.to_str().unwrap(), &target, &canceller, |_| {});
        assert_eq!(done, Ok(CloneOutcome::Cancelled));
        assert!(!target.exists());

        // An empty folder that was there before stays.
        std::fs::create_dir(&target).unwrap();
        let done = clone(source.to_str().unwrap(), &target, &canceller, |_| {});
        assert_eq!(done, Ok(CloneOutcome::Cancelled));
        assert_eq!(std::fs::read_dir(&target).unwrap().count(), 0);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_relative_folder_is_refused() {
        assert!(folder_problem(Path::new("code/app")).is_some());
    }
}
