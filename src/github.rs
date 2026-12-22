//! The user's repositories on GitHub, for the clone dialog.
//!
//! There's no sign-in of the app's own: it uses the GitHub login Git
//! already has, from Git's credential helper (Git Credential Manager comes
//! with Git for Windows, and signs in through the browser). The login is
//! sent to GitHub's API only, and isn't kept.
//!
//! Everything here blocks, so callers run it on a background thread.

use std::io::Write as _;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use serde::Deserialize;
use zeroize::Zeroizing;

use crate::git::git;
use crate::git_branches::error_text;

const API: &str = "https://api.github.com";
const TIMEOUT: Duration = Duration::from_secs(30);
/// Repositories per request, the most GitHub gives, and how many requests
/// to make at most.
const PAGE: usize = 100;
const MAX_PAGES: usize = 20;

/// A repository the user can get to.
#[derive(Clone, Debug, PartialEq)]
pub struct Repository {
    pub owner: String,
    pub name: String,
    pub url: String,
    pub private: bool,
    pub fork: bool,
}

/// The signed-in user, and their repositories.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Account {
    pub login: String,
    pub repositories: Vec<Repository>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Error {
    /// Git has no login for GitHub.
    SignedOut,
    /// GitHub turned down the login Git has.
    Refused,
    Other(String),
}

/// A login from Git's credential helper, as `git credential` writes it.
struct Login {
    fields: Zeroizing<String>,
}

impl Login {
    /// Ask Git for its GitHub login. Unless `ask`, one it already has: no
    /// window opens.
    fn get(ask: bool) -> Result<Self, Error> {
        let request = Zeroizing::new("protocol=https\nhost=github.com\n\n".to_string());
        let fields = credential("fill", &request, ask).map_err(|err| {
            if ask {
                Error::Other(format!("Git couldn't sign in to GitHub.\n{err}"))
            } else {
                Error::SignedOut
            }
        })?;
        let login = Self { fields };
        if login.token().is_none() {
            return Err(Error::SignedOut);
        }
        Ok(login)
    }

    fn token(&self) -> Option<&str> {
        self.fields
            .lines()
            .find_map(|line| line.strip_prefix("password="))
            .filter(|token| !token.is_empty())
    }

    /// Tell the credential helper to keep the login, or to forget it.
    fn report(&self, works: bool) {
        credential(if works { "approve" } else { "reject" }, &self.fields, false).ok();
    }
}

/// Run `git credential`, with `input` for what it reads.
fn credential(action: &str, input: &str, ask: bool) -> Result<Zeroizing<String>, String> {
    let start = dirs::home_dir().filter(|home| home.is_dir()).unwrap_or_else(|| PathBuf::from("."));
    let mut command = git(&start);
    command
        .args(["credential", action])
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if ask {
        // Git Credential Manager may be told not to ask, but the user
        // pressed Sign In.
        command.env("GCM_INTERACTIVE", "auto");
    } else {
        // For Git Credential Manager, and for Git's own password window.
        command.env("GCM_INTERACTIVE", "never").env("GIT_ASKPASS", "");
    }
    let mut child = command.spawn().map_err(|err| format!("Couldn't run git: {err}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(input.as_bytes()).ok();
        stdin.write_all(b"\n").ok();
    }
    let output = child
        .wait_with_output()
        .map_err(|err| format!("Couldn't run git: {err}"))?;
    if !output.status.success() {
        return Err(error_text(&output.stderr, b""));
    }
    String::from_utf8(output.stdout)
        .map(Zeroizing::new)
        .map_err(|_| "Git's answer couldn't be read.".to_string())
}

/// The signed-in user's repositories, the ones changed last first.
pub fn account() -> Result<Account, Error> {
    load(&Login::get(false)?)
}

/// Sign in to GitHub through Git's credential helper, which opens the
/// browser or its own window, then list the repositories. `again` when
/// GitHub refused the login Git had, for it to be forgotten first.
pub fn sign_in(again: bool) -> Result<Account, Error> {
    if again && let Ok(old) = Login::get(false) {
        old.report(false);
    }
    let login = Login::get(true)?;
    let account = load(&login);
    match &account {
        Ok(_) => login.report(true),
        Err(Error::Refused) => login.report(false),
        Err(_) => {}
    }
    account
}

fn load(login: &Login) -> Result<Account, Error> {
    let token = login.token().ok_or(Error::SignedOut)?;
    let user: User = parse(&get("/user", token)?)?;
    let mut repositories = Vec::new();
    for page in 1..=MAX_PAGES {
        let path = format!(
            "/user/repos?per_page={PAGE}&page={page}&sort=pushed&affiliation=owner,collaborator,organization_member"
        );
        let found = parse_repositories(&get(&path, token)?)?;
        let last = found.len() < PAGE;
        repositories.extend(found);
        if last {
            break;
        }
    }
    Ok(Account {
        login: user.login,
        repositories,
    })
}

fn get(path: &str, token: &str) -> Result<Vec<u8>, Error> {
    let authorization = Zeroizing::new(format!("Bearer {token}"));
    let mut response = ureq::get(format!("{API}{path}"))
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .header("User-Agent", concat!("Gitstepwise/", env!("CARGO_PKG_VERSION")))
        .header("Authorization", authorization.as_str())
        .config()
        .https_only(true)
        .timeout_global(Some(TIMEOUT))
        .build()
        .call()
        .map_err(|err| match err {
            ureq::Error::StatusCode(401) => Error::Refused,
            ureq::Error::StatusCode(403 | 429) => {
                Error::Other("GitHub is turning requests away for now. Try again later.".into())
            }
            ureq::Error::StatusCode(code) => Error::Other(format!("GitHub answered with error {code}.")),
            err => Error::Other(format!("Couldn't reach GitHub: {err}")),
        })?;
    response
        .body_mut()
        .read_to_vec()
        .map_err(|err| Error::Other(format!("Couldn't read GitHub's answer: {err}")))
}

#[derive(Deserialize)]
struct User {
    login: String,
}

#[derive(Deserialize)]
struct ListedRepository {
    name: String,
    owner: User,
    clone_url: String,
    #[serde(default)]
    private: bool,
    #[serde(default)]
    fork: bool,
}

fn parse<'a, T: Deserialize<'a>>(json: &'a [u8]) -> Result<T, Error> {
    serde_json::from_slice(json).map_err(|err| Error::Other(format!("Couldn't read GitHub's answer: {err}")))
}

fn parse_repositories(json: &[u8]) -> Result<Vec<Repository>, Error> {
    let listed: Vec<ListedRepository> = parse(json)?;
    Ok(listed
        .into_iter()
        .map(|repository| Repository {
            owner: repository.owner.login,
            name: repository.name,
            url: repository.clone_url,
            private: repository.private,
            fork: repository.fork,
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repositories_are_read_from_github_json() {
        let json = br#"[
            {"name": "app", "full_name": "me/app", "private": true, "fork": false, "description": null,
             "owner": {"login": "me", "id": 1}, "clone_url": "https://github.com/me/app.git"},
            {"name": "lib", "owner": {"login": "team"}, "clone_url": "https://github.com/team/lib.git", "fork": true}
        ]"#;
        let repositories = parse_repositories(json).unwrap();
        assert_eq!(repositories.len(), 2);
        assert_eq!(repositories[0].owner, "me");
        assert!(repositories[0].private && !repositories[0].fork);
        assert_eq!(repositories[1].url, "https://github.com/team/lib.git");
        assert!(!repositories[1].private && repositories[1].fork);
        assert!(matches!(parse_repositories(b"{}"), Err(Error::Other(_))));
    }

    #[test]
    fn the_token_is_taken_from_gits_answer() {
        let login = |fields: &str| Login {
            fields: Zeroizing::new(fields.to_string()),
        };
        let answer = "protocol=https\nhost=github.com\nusername=me\npassword=abc=1\n";
        assert_eq!(login(answer).token(), Some("abc=1"));
        assert_eq!(login("username=me\npassword=\n").token(), None);
        assert_eq!(login("username=me\n").token(), None);
    }
}
