# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

Gitstepwise is a small code editor in Rust on [GPUI Kit](https://crates.io/crates/gpui-kit) (`gpui-kit` 0.10, which wraps `gpui-component` and `gpui-base`) for reviewing uncommitted changes — for example a coding agent's — file by file or edit by edit before committing. It is developed and tested on Windows. On Linux it builds, its tests pass, and the app has been run briefly under X11. macOS is untried.

## Commands

```sh
cargo run -- path/to/repo              # show a folder in the explorer
cargo run -- src/main.rs README.md     # open files in tabs (a missing path opens as a new file)
cargo test                             # all unit tests
cargo test relative_links              # one test, by (part of) its name
cargo test markdown::                  # one module's tests
cargo clippy --all-targets -- -D warnings
```

CI (`.github/workflows/ci.yml`, windows-latest) runs `cargo build --locked --all-targets`, `cargo test --locked` and `cargo clippy --locked --all-targets -- -D warnings`. Warnings fail CI, so keep clippy clean. After adding a dependency, run an unlocked build once so `Cargo.lock` is updated before `--locked` runs.

- Git must be on `PATH`: all repository access shells out to `git`.
- On Linux, GPUI links against xcb, freetype and xkbcommon. Without their development packages the build compiles but fails at linking (`unable to find library -lxkbcommon`). On Debian and Ubuntu, install `libxcb1-dev libfreetype-dev libxkbcommon-dev libxkbcommon-x11-dev`.
- `GITSTEPWISE_FPS=1` shows the frame rate in the status bar.
- Release builds use `windows_subsystem = "windows"`, so there is no console and `eprintln!` output isn't visible. On Windows, a running `target\release\gitstepwise.exe` can't be overwritten by a rebuild; close it first.
- `release.yml` builds and publishes a release when a `v*` tag is pushed; the tag must match the version in `Cargo.toml`. Installed copies update themselves to it (see Updates below), so a release reaches users within hours. Keep the file name `gitstepwise-<tag>-windows-x64.exe`: `updater.rs` finds the file by that ending.
- `build.rs` embeds `assets/icon.ico` on Windows. Rebuild the icon from the SVGs with `powershell -ExecutionPolicy Bypass -File assets\make-icon.ps1`.
- `examples/hello.rs` is a standalone GPUI Kit sample, not part of the app.

## Architecture

It's one binary crate. `src/main.rs` holds `Workspace`, the root view, which owns everything else:

- **Documents**: one tab per open file, each with its own `EditorState`.
- **Child views**: `Explorer`, `ChangesView`, `NotesPanel`, `CredentialsPanel`, `BranchesPanel` (and the `MergeDialog`, `NewBranchDialog` and `MessageDialog` while they show), the `CloneDialog` from its first use, the optional `TerminalPanel` (which holds a `TerminalView` for each split terminal), and the `ProjectPicker` while it shows.
- **Repository state**: the `git::Repo` and the `Timeline`.

**How the views talk:**
- **Upward, by events:** child views emit events (`ExplorerEvent`, `ChangesEvent`, `CredentialsEvent`, `BranchesEvent`, `CloneEvent`, `TerminalPanelEvent`) that `Workspace` subscribes to in `Workspace::new`. The terminal panel is created on first use, so its subscription is made in `start_terminal`. Each `TerminalView` emits `TerminalEvent` to its panel.
- **Downward, by direct calls:** `Workspace` calls into child views with `entity.update(cx, ...)`.
- **Rule:** new cross-view behavior goes through an event plus a `Workspace` handler. Child views don't hold references to each other.

**Actions, keys and menus:**
- **Actions:** each module declares its own with `gpui_kit::actions!` and binds keys in its `bind_keys`. `main.rs`'s `bind_keys` calls all of them.
- **Key contexts:** each view has its own key context: `"TextEditor"` for the workspace, and `"Explorer"`, `"Changes"`, `"Terminal"`, `"Credentials"`, `"Branches"` and `"Clone"` inside it. The workspace's bindings apply in every child view too.
- **Taking a key from an outer view:** a binding in a more specific context wins. Key bindings run before `on_key_down` handlers, and a handled action stops there. So a child view that wants a key an outer context binds must bind it in its own context; handling it in `on_key_down` isn't enough. That's why the terminal binds Tab (the window uses it to move focus) and Ctrl+Shift+V (`PasteClipboard`; the workspace binds it to the Markdown preview). The terminal panel's keys are bound in `"Terminal"` too, and their actions bubble up to the panel or the workspace.
- **Keystrokes:** `KeyBinding::new` needs `&'static str` and doesn't resolve `secondary-`. Build keystrokes with the `primary!` macro (`concat!`, Cmd on macOS and Ctrl elsewhere), not `format!`. It's defined separately in `main.rs` and `explorer.rs`, so a new module that needs it gets its own copy. `KeyBinding::new` panics on a keystroke it can't parse, which stops the app at startup; `terminal_panel.rs` builds its list in a function so a test can check it.
- **Menus:** the View menu's check marks come from `MenuChecks`. `sync_menus` runs on every render and reinstalls the menus only when a check changes. A new checked or disabled menu state needs a field there.

**Git (`git.rs`):**
- Every call blocks on the `git` CLI, so callers run it with `cx.background_spawn` and apply the result in `this.update(...)`.
- The repository is found from the explorer's folder or from the active file's folder.
- `check_repo` polls `.git` modification times every 1.5 s (`REPO_POLL`). That's how it notices commits, checkouts and staging made outside the app or in its terminal. It then refreshes the gutter, the Changes view, the commit history and the timeline.

**Timeline (`timeline.rs`):**
- A `notify` watcher records every write to the repository's tracked or trackable files as a step. Quick bursts of writes are merged.
- The timeline is stored in `.git/gitstepwise/timeline.json`; the legacy `.git/gpui-editor/` location is still read.
- It starts afresh when HEAD changes. Reviewed flags live on the steps.
- `Workspace::timelines` keeps every repository's timeline shown in a session, by root. They keep recording while another project shows, and `check_head` runs when one shows again.

**Changes view (`changes.rs`):**
- Modes: Timeline, ByFile, AllFiles and History.
- `Workspace::refresh_changes` computes the changed files and their diffs in the background. Unsaved buffer text counts as a change.
- History lists commits (optionally for one path) and loads each commit's patches lazily, with a small cache.

**Gutter marks:**
- Each `Document` keeps `base`, the file's committed text.
- Marks come from diffing the buffer against it with `similar`, debounced by `MARKER_DELAY`.

**Explorer (`explorer.rs`):**
- The tree is read lazily and virtualized.
- File operations are in free functions at the bottom of the file; trash uses the `trash` crate.
- While the inline name field (new, rename) is open, every explorer action must return early via `naming()`. Keys like Enter propagate from the input to the explorer's own bindings.

**Terminal panel (`terminal_panel.rs`):**
- The terminals are a binary `Tree` of splits. Each split is the kit's `h_resizable` or `v_resizable` group. Its `ResizableState` is kept in the tree, so sizes survive when the tree changes shape.
- A new shell needs the workspace's starting folder. So splitting goes through the workspace: the header's buttons emit `TerminalPanelEvent::Split`, and the `SplitRight` and `SplitDown` actions bubble up to `Workspace`. Moving between terminals and closing them happen in the panel.
- The tree logic and `neighbor` (moving by direction) are generic, so the tests use plain numbers.
- Closing the last terminal emits `Closed`, and the workspace drops the panel. Dropping a `TerminalView` ends its shell.

**Projects (`projects.rs`):**
- A project is a folder opened with Open Folder, the picker, or as a command-line folder. `Projects` is a GPUI global, loaded in `main` and saved to `projects.json` in the config folder (`dirs::config_dir()`).
- `Workspace::sync_project_session` runs on every render, like `sync_menus`. It records the open files in the list and saves only when they change.
- `open_project` asks about unsaved changes with `confirm_close_all`, then `switch_project` swaps the tabs for the ones remembered. The old project's `TerminalPanel` is parked in `parked_terminals` and comes back with it. Events from a parked panel are ignored, except `Closed`.
- `ProjectPicker` wraps the kit's searchable `ListState`. It leaves out the project showing, so Enter goes back to the previous one.

**Notes (`notes.rs`):**
- `NotesPanel` shows the notes and to-dos of the explorer's folder, in a panel at the right. `Workspace` calls `set_project` wherever the explorer's folder changes (`Workspace::new`, `show_folder`, `switch_project`).
- They're stored on the `Project` in `Projects` (`notes`, `todos`), so they live in the config folder, never in the repository. `set_notes` adds a folder to the list the first time it gets notes.
- Each change updates the global at once and writes `projects.json` after `SAVE_DELAY`. `on_app_quit` writes anything still pending.
- `set_value` on a kit input sends no `Change` event, so loading a project's notes doesn't store them back.

**Credentials (`vault.rs`, `credentials.rs`):**
- `vault.rs` is the store, with no UI: one file, `credentials.vault` in the config folder, shared by every project. It's JSON holding the Argon2id cost and salt, and the credentials encrypted with XChaCha20-Poly1305 under the key made from the master password. A wrong password and an altered file both fail decryption (`VaultError::WrongPassword`). The cost is read from the file, and `Cost::is_sane` refuses one that would ask for absurd memory.
- Making the key takes a fraction of a second in a release build, so `Vault::create`, `Vault::unlock` and `NewKey::make` run in `cx.background_spawn`. `Cargo.toml` builds `argon2` and `blake2` optimized in debug builds too; tests use a tiny `TEST_COST`.
- Secrets are wiped where it's cheap: the key is `Zeroizing`, and `Credential` wipes its strings on drop (so it can't be built with `..` from another value). `Credential`'s `Debug` leaves the secret out. Text in the kit's input fields can't be wiped; `clear_form` empties them.
- `CredentialsPanel` is created once in `Workspace::new`, so the vault stays unlocked across project switches. It shows in a tab of the main area, last, after the files and the Changes tab, and handled like it: `credentials_open` and `credentials_active` beside `changes_open` and `changes_active`, `credentials_tab_index`, and `other_tab_active` where code means "a file isn't showing". The tab stays open across project switches. `CredentialsEvent::Close` (Enter copied the password, or Escape) runs `leave_credentials`, which shows the file again and leaves the tab open; Ctrl+W and the tab's × close it. Screens: `Create`, `Locked`, `Open(Vault)`; when open, `Pane` says what the right side shows.
- The chosen credential's notes show in a read-only `Textarea` (`notes_view`), so they can be selected and copied; `sync_notes_view` sets its text on render when the selection changes.
- The list's rows hold copies without secrets (`Credential::without_secret`), searched by `vault::search`. Enter in the list is caught with `capture_action::<Confirm>` to copy the password: a click on a row confirms it too, but without dispatching `Confirm`, so a click only selects.
- `touch` restarts the 15-minute auto-lock (`LOCK_AFTER`). A copied password is cleared from the clipboard after `CLEAR_AFTER` (and on quit) if it's still there.

**Branches (`git_branches.rs`, `branches.rs`):**
- `git_branches.rs` adds branch operations to `git::Repo` (an `impl Repo` block in its own file): `branches()` (local branches, then remote branches no local branch tracks; the default branch from `origin/HEAD`; recent ones from HEAD's reflog), `sync_status()` (upstream, ahead/behind, `FETCH_HEAD`'s time), switching, creating, stashing, merging, fetch, pull and push. Operations go through `op`, which sets `GIT_TERMINAL_PROMPT=0` so Git fails rather than waits for a password, and returns Git's message without its `error:`/`hint:` lines. Its tests make throwaway repositories, with a bare one as the remote.
- Merge and pull outcomes are read from HEAD before and after, not from Git's (translatable) output. `merge_preview` uses `git merge-tree --write-tree` (Git 2.38+), else says `Unknown`.
- Changes left on a branch are a stash whose message is `Gitstepwise: changes left on <branch>`; `stash_for` finds it.
- `branches.rs` has the views: `BranchList` (sections, filter, selection, shared by `BranchesPanel` and `MergeDialog`), `NewBranchDialog` and `MessageDialog`. Their filter is the kit's `InputState`: the views take Up and Down with `capture_action::<MoveUp/MoveDown>` before the input does, and Enter from `InputEvent::PressEnter`.
- `MessageDialog` stands in for `window.prompt` for branch questions and Git's errors: GPUI's fallback prompt on Linux doesn't wrap text. `Workspace::ask` shows one and calls back with the button pressed.
- The views only emit events; `Workspace` runs every operation through `run_git` (one at a time, in the background, with `git_busy` shown on the fetch button), after `confirm_close_all` where files change. `after_git` then reloads tabs without unsaved changes from disk (`reload_clean_documents`; a tab whose file is gone closes), and refreshes the explorer, the gutter, the Changes view, the timeline (a new HEAD starts it afresh) and the list.
- The toolbar under the title bar (`render_toolbar`, `TOOLBAR_HEIGHT` tall) holds "Current project", "Current branch" and the fetch button. The "Current branch" button records where it's drawn (a `canvas` into `branch_button`), so the list opens under it. `Repo::stamp` includes `FETCH_HEAD`, so a fetch made elsewhere updates the fetch button.

**Cloning (`clone.rs`, `git_clone.rs`, `github.rs`):**
- `git_clone.rs` has no UI. `Source::parse` turns what was typed into a URL and a folder name; it refuses anything starting with a hyphen and unknown schemes like `ext::`, which Git would run. `clone` runs `git clone --recursive --progress` with `LC_ALL=C`, so `CloneProgress` can read the stages. `Canceller` kills Git from another thread, and `clone` then removes the folder. A clone that got its `.git` but failed later (a submodule, a file name) counts as `Cloned` with a warning.
- `github.rs` lists the user's repositories with the login from `git credential fill`; the app has no sign-in of its own and doesn't store the token. Unless the user pressed Sign In, `GCM_INTERACTIVE=never` keeps Git Credential Manager from opening a window. A login GitHub refuses is dropped with `git credential reject` only when the user signs in again.
- `CloneDialog` is created on first use and kept, since it runs the clone and goes on while hidden (`clone_visible`). The status bar shows a hidden clone (`render_clone_status`). A clone that ends while the dialog shows opens as a project at once; one that ends while it's hidden is offered in the status bar (`cloned`). `on_app_quit` cancels a running one and waits for it to clear up.
- `Projects::clone_folder` remembers where the last clone went.

**Updates (`updater.rs`):**
- `Updater` is an entity owned by `Workspace`. It asks GitHub's API for the latest release of the repository named by `repository` in `Cargo.toml`, with `ureq`, in `cx.background_spawn`. Versions are compared with `semver` against `CARGO_PKG_VERSION`.
- Release builds check 10 s after starting and every 6 hours, and install what they find, unless Help → Update Automatically is off (kept in `updates.json` in the config folder). Debug builds check only when asked and never install. A check the user asked for asks before installing (`UpdaterEvent::Found`).
- Installing downloads the file to `<exe>.new` and checks its size, its SHA-256 against the `digest` GitHub lists, and the `MZ` header. Then it renames the running exe to `<exe>.old` and moves the new one into its place: Windows can rename a running program but not overwrite it. `clean_up` removes the `.old` file on the next start.
- Restart to Update runs `confirm_close_all`, records the exe with `relaunch_after_quit`, and quits. `main` calls `relaunch_if_asked` after GPUI's run loop returns, so every `on_app_quit` hook has saved by then. Started with no arguments, the new copy reopens the last project.

**Markdown preview:**
- Each `Document` has a `Preview` mode and a `TextViewState`, updated from `InputEvent::Change`.
- `markdown.rs` resolves links and images relative to the file: links starting with `/` start from the repository root (or the explorer's folder outside a repository), and `data:` images are cached.
- The `TextView` callbacks must be `Send + Sync`, so they can't capture the workspace. Link clicks reach it by dispatching the `OpenLinkedPath` action instead.

**Icons:** only part of the Lucide set ships by default. Any other `LucideIcon` must be added to the `icon_assets!(ExtraIcons, [...])` list in `main.rs`, or it renders blank. The kit's defaults are listed in `default-icons.txt` in the `gpui-kit-assets` crate.

## Working with GPUI Kit

The API differs from upstream GPUI and from older gpui-component releases. Check the crate sources in `~/.cargo/registry/src/*/gpui-component-0.10.*`, `gpui-base-0.10.*` and `gpui-pre-*` rather than relying on memory.

## Conventions

- Doc comments, UI text and README are written in short, plain sentences that describe what the user sees.
- Keep the README's feature list, shortcut tables and project layout table in step with changes.
- Unit tests live in a `tests` module at the end of each file. Clippy rejects items after the test module.
- In a file with `use gpui_kit::*`, the glob brings in GPUI's `test` attribute, which replaces `#[test]`. The test module there must import names one by one, not `use super::*` (see `explorer.rs`).
- Some tests are platform-specific (`#[cfg(windows)]` / `#[cfg(not(windows))]`), so the test count differs between Windows and other systems.
