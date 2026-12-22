//! "Clone a repository", as in GitHub Desktop: choose one of your
//! repositories on GitHub, or give an address, and the folder it goes in.
//! The dialog runs the clone too, and keeps running it while it's hidden.
//! The Git side is in `git_clone.rs`, and the list comes from `github.rs`.

use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::StreamExt as _;
use futures::channel::mpsc;
use gpui_kit::assets::IconName as LucideIcon;
use gpui_kit::component::button::*;
use gpui_kit::component::input::{Input, InputEvent, InputState, MoveDown, MoveUp};
use gpui_kit::component::progress::Progress;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::*;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::branches::{dialog_header, filter_input, render_filter};
use crate::git_clone::{self, Canceller, CloneOutcome, CloneProgress, Source};
use crate::github::{self, Account, Repository};
use crate::projects::{Projects, display_path, fuzzy_score};

const KEY_CONTEXT: &str = "Clone";
const ROW_HEIGHT: Pixels = px(30.);

gpui_kit::actions!(
    clone,
    [
        /// Close the clone dialog. A clone that's running goes on.
        Close
    ]
);

pub fn bind_keys(cx: &mut App) {
    cx.bind_keys([KeyBinding::new("escape", Close, Some(KEY_CONTEXT))]);
}

/// What the workspace needs to hear about.
#[derive(Clone)]
pub enum CloneEvent {
    /// The repository is in this folder. The warning is what went wrong
    /// after the clone itself.
    Cloned { folder: PathBuf, warning: Option<String> },
    Failed { name: String },
    /// Hide the dialog.
    Close,
}

#[derive(Clone, Copy, PartialEq)]
enum CloneTab {
    GitHub,
    Url,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Row {
    /// An index into `RepositoryList::owners`.
    Owner(usize),
    /// An index into the account's repositories.
    Repository(usize),
}

/// The user's repositories by owner: their own first, then the others by
/// name. Typing narrows the list.
#[derive(Default)]
struct RepositoryList {
    account: Account,
    owners: Vec<String>,
    query: String,
    rows: Vec<Row>,
    /// The selected row, always a repository.
    selected: Option<usize>,
    scroll: UniformListScrollHandle,
}

impl RepositoryList {
    fn set_account(&mut self, account: Account) {
        let keep = self.selected_repository().map(|repository| repository.url.clone());
        let mut owners: Vec<String> = Vec::new();
        for repository in &account.repositories {
            if !owners.contains(&repository.owner) {
                owners.push(repository.owner.clone());
            }
        }
        owners.sort_by_key(|owner| (*owner != account.login, owner.to_lowercase()));
        self.owners = owners;
        self.account = account;
        self.rebuild(keep);
    }

    fn set_query(&mut self, query: &str) {
        let keep = self.selected_repository().map(|repository| repository.url.clone());
        self.query = query.trim().to_string();
        self.rebuild(keep);
    }

    fn rebuild(&mut self, keep: Option<String>) {
        let all = &self.account.repositories;
        self.rows.clear();
        for (owner_ix, owner) in self.owners.iter().enumerate() {
            let rows: Vec<Row> = (0..all.len())
                .filter(|ix| {
                    all[*ix].owner == *owner
                        && (self.query.is_empty()
                            || fuzzy_score(&self.query, &format!("{owner}/{}", all[*ix].name)).is_some())
                })
                .map(Row::Repository)
                .collect();
            if !rows.is_empty() {
                self.rows.push(Row::Owner(owner_ix));
                self.rows.extend(rows);
            }
        }
        // Typing selects the first match, for Enter to clone.
        let first = || (!self.query.is_empty() && self.rows.len() > 1).then_some(1);
        self.selected = keep
            .and_then(|url| {
                self.rows
                    .iter()
                    .position(|row| matches!(row, Row::Repository(ix) if all[*ix].url == url))
            })
            .or_else(first);
        self.scroll_to_selected();
    }

    fn selected_repository(&self) -> Option<&Repository> {
        match self.rows.get(self.selected?)? {
            Row::Repository(ix) => self.account.repositories.get(*ix),
            Row::Owner(_) => None,
        }
    }

    /// Select the next repository down, or up.
    fn move_selection(&mut self, down: bool) {
        let is_repository = |row: &usize| matches!(self.rows[*row], Row::Repository(_));
        let next = match self.selected {
            None => (0..self.rows.len()).find(is_repository),
            Some(at) if down => (at + 1..self.rows.len()).find(is_repository),
            Some(at) => (0..at).rev().find(is_repository),
        };
        if next.is_some() {
            self.selected = next;
            self.scroll_to_selected();
        }
    }

    fn scroll_to_selected(&self) {
        let row = self.selected.unwrap_or(0);
        // Show the owner above their first repository too.
        let row = if row == 1 { 0 } else { row };
        self.scroll.scroll_to_item(row, ScrollStrategy::Nearest);
    }
}

/// Where the list of the user's repositories stands.
#[derive(Clone, Debug, PartialEq)]
enum Listing {
    Loading,
    Loaded,
    /// Waiting for the user to sign in, in the browser.
    SigningIn,
    /// Git has no login for GitHub. `refused` when GitHub turned down the
    /// one it had.
    SignedOut { refused: bool, error: Option<SharedString> },
    Failed(SharedString),
}

/// A clone in progress.
struct Running {
    name: String,
    folder: PathBuf,
    progress: CloneProgress,
    canceller: Arc<Canceller>,
    cancelling: bool,
}

pub struct CloneDialog {
    tab: CloneTab,
    listing: Listing,
    list: RepositoryList,
    filter: Entity<InputState>,
    url: Entity<InputState>,
    /// Where the clone goes: the repository's own folder.
    path: Entity<InputState>,
    /// The repository name `path` ends in, while one is chosen.
    name: Option<String>,
    /// Why nothing can be cloned into `path`.
    problem: Option<&'static str>,
    /// Why the last clone failed.
    error: Option<SharedString>,
    running: Option<Running>,
    focus_handle: FocusHandle,
    _list_task: Option<Task<()>>,
    _clone_task: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<CloneEvent> for CloneDialog {}

impl Focusable for CloneDialog {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        if self.running.is_some() {
            return self.focus_handle.clone();
        }
        match self.tab {
            CloneTab::GitHub => self.filter.read(cx).focus_handle(cx),
            CloneTab::Url => self.url.read(cx).focus_handle(cx),
        }
    }
}

impl CloneDialog {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let filter = filter_input("Filter your repositories", window, cx);
        let url = filter_input("https://github.com/owner/repository or owner/repository", window, cx);
        let path = filter_input("Folder", window, cx);
        let mut subscriptions = vec![
            cx.subscribe_in(&filter, window, |this, filter, event: &InputEvent, window, cx| {
                if let InputEvent::Change = event {
                    let query = filter.read(cx).value();
                    this.list.set_query(&query);
                    this.choice_changed(window, cx);
                }
            }),
            cx.subscribe_in(&url, window, |this, _, event: &InputEvent, window, cx| {
                if let InputEvent::Change = event {
                    this.choice_changed(window, cx);
                }
            }),
            cx.subscribe_in(&path, window, |this, _, event: &InputEvent, _, cx| {
                if let InputEvent::Change = event {
                    this.error = None;
                    this.check_path(cx);
                }
            }),
        ];
        for field in [&filter, &url, &path] {
            subscriptions.push(cx.subscribe_in(field, window, |this, _, event: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { .. } = event {
                    this.start(window, cx);
                }
            }));
        }
        // Quitting stops a clone, rather than leaving half of one behind.
        subscriptions.push(cx.on_app_quit(|this, _| {
            if let Some(running) = &this.running {
                running.canceller.cancel_and_wait();
            }
            async {}
        }));
        Self {
            tab: CloneTab::GitHub,
            listing: Listing::Loading,
            list: RepositoryList::default(),
            filter,
            url,
            path,
            name: None,
            problem: None,
            error: None,
            running: None,
            focus_handle: cx.focus_handle(),
            _list_task: None,
            _clone_task: None,
            _subscriptions: subscriptions,
        }
    }

    /// The dialog is showing. A clone that's running, or that failed while
    /// hidden, shows as it stands; otherwise the dialog starts afresh.
    pub fn shown(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.running.is_none() && self.error.is_none() {
            for field in [&self.filter, &self.url] {
                field.update(cx, |field, cx| field.set_value("", window, cx));
            }
            self.list.selected = None;
            self.list.set_query("");
            self.name = None;
            let folder = cx.global::<Projects>().clone_folder();
            self.set_path(&folder, window, cx);
            self.load(cx);
        }
        self.focus_handle(cx).focus(window, cx);
        cx.notify();
    }

    /// The dialog has been hidden: an error it showed has been seen.
    pub fn hidden(&mut self) {
        self.error = None;
    }

    /// The name of the repository being cloned, and how far it is, from 0
    /// to 1.
    pub fn running(&self) -> Option<(&str, f32)> {
        self.running
            .as_ref()
            .map(|running| (running.name.as_str(), running.progress.fraction))
    }

    pub fn failed(&self) -> bool {
        self.error.is_some()
    }

    /// How tall the dialog is, for what it shows.
    pub fn height(&self) -> Pixels {
        match self.tab {
            _ if self.running.is_some() => px(230.),
            CloneTab::GitHub => px(560.),
            CloneTab::Url => px(430.),
        }
    }

    // ---- The user's repositories ---------------------------------------------

    fn load(&mut self, cx: &mut Context<Self>) {
        // A list from before keeps showing until the new one is here.
        if self.listing != Listing::Loaded {
            self.listing = Listing::Loading;
        }
        self.list_with(github::account, cx);
    }

    fn sign_in(&mut self, cx: &mut Context<Self>) {
        let again = matches!(self.listing, Listing::SignedOut { refused: true, .. });
        self.listing = Listing::SigningIn;
        self.list_with(move || github::sign_in(again), cx);
    }

    fn list_with(
        &mut self,
        list: impl FnOnce() -> Result<Account, github::Error> + Send + 'static,
        cx: &mut Context<Self>,
    ) {
        cx.notify();
        self._list_task = Some(cx.spawn(async move |this, cx| {
            let account = cx.background_spawn(async move { list() }).await;
            this.update(cx, |this, cx| {
                let signing_in = this.listing == Listing::SigningIn;
                this.listing = match account {
                    Ok(account) => {
                        this.list.set_account(account);
                        Listing::Loaded
                    }
                    Err(github::Error::SignedOut) => Listing::SignedOut {
                        refused: false,
                        error: None,
                    },
                    Err(github::Error::Refused) => Listing::SignedOut {
                        refused: true,
                        error: Some("GitHub didn't accept the login Git has. Sign in again.".into()),
                    },
                    Err(github::Error::Other(err)) if signing_in => Listing::SignedOut {
                        refused: false,
                        error: Some(err.into()),
                    },
                    Err(github::Error::Other(err)) => Listing::Failed(err.into()),
                };
                cx.notify();
            })
            .ok();
        }));
    }

    // ---- What to clone, and where --------------------------------------------

    /// The repository chosen in the tab showing.
    fn source(&self, cx: &App) -> Option<Source> {
        match self.tab {
            CloneTab::GitHub if self.listing == Listing::Loaded => {
                self.list.selected_repository().map(|repository| Source {
                    url: repository.url.clone(),
                    name: repository.name.clone(),
                })
            }
            CloneTab::GitHub => None,
            CloneTab::Url => Source::parse(&self.url.read(cx).value()),
        }
    }

    /// Another repository was chosen: its folder takes the last one's place
    /// at the end of the path.
    fn choice_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.error = None;
        let name = self.source(cx).map(|source| source.name);
        if name != self.name {
            let folder = self.parent_folder(cx);
            self.name = name;
            let path = match &self.name {
                Some(name) => folder.join(name),
                None => folder,
            };
            self.set_path(&path, window, cx);
        }
        cx.notify();
    }

    fn typed_path(&self, cx: &App) -> PathBuf {
        PathBuf::from(self.path.read(cx).value().trim())
    }

    /// The folder the repository's own folder goes in.
    fn parent_folder(&self, cx: &App) -> PathBuf {
        parent_folder(&self.typed_path(cx), self.name.is_some())
            .unwrap_or_else(|| cx.global::<Projects>().clone_folder())
    }

    fn set_path(&mut self, path: &Path, window: &mut Window, cx: &mut Context<Self>) {
        let text = path.display().to_string();
        self.path.update(cx, |field, cx| field.set_value(text, window, cx));
        self.check_path(cx);
    }

    fn check_path(&mut self, cx: &mut Context<Self>) {
        // Without a repository chosen, the path is only where it will go.
        self.problem = self
            .name
            .as_ref()
            .and_then(|_| git_clone::folder_problem(&self.typed_path(cx)));
        cx.notify();
    }

    fn choose_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let chosen = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Choose".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = chosen.await else {
                return;
            };
            let Some(folder) = paths.into_iter().next() else {
                return;
            };
            this.update_in(cx, |this, window, cx| {
                let path = match &this.name {
                    Some(name) => folder.join(name),
                    None => folder,
                };
                this.error = None;
                this.set_path(&path, window, cx);
            })
            .ok();
        })
        .detach();
    }

    fn select_tab(&mut self, tab: CloneTab, window: &mut Window, cx: &mut Context<Self>) {
        self.tab = tab;
        self.choice_changed(window, cx);
        self.focus_handle(cx).focus(window, cx);
    }

    fn click_row(&mut self, row: usize, clicks: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.list.selected = Some(row);
        self.choice_changed(window, cx);
        if clicks == 2 {
            self.start(window, cx);
        }
    }

    // ---- Cloning ----------------------------------------------------------------

    fn start(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(source) = self.source(cx).filter(|_| self.running.is_none()) else {
            return;
        };
        // The folder may have changed since the path was typed.
        self.check_path(cx);
        if self.problem.is_some() {
            return;
        }
        let folder = self.typed_path(cx);
        if let Some(parent) = folder.parent() {
            let parent = parent.to_path_buf();
            cx.update_global::<Projects, _>(|projects, _| {
                projects.set_clone_folder(parent);
                projects.save();
            });
        }

        let canceller = Arc::new(Canceller::default());
        let (sender, mut progress) = mpsc::unbounded();
        let work = cx.background_spawn({
            let (canceller, folder) = (canceller.clone(), folder.clone());
            async move {
                git_clone::clone(&source.url, &folder, &canceller, |progress| {
                    sender.unbounded_send(progress).ok();
                })
            }
        });
        self.error = None;
        self.running = Some(Running {
            name: source.name,
            folder,
            progress: CloneProgress::default(),
            canceller,
            cancelling: false,
        });
        self._clone_task = Some(cx.spawn_in(window, async move |this, cx| {
            // Ends when the clone does, which drops the sender.
            while let Some(progress) = progress.next().await {
                let shown = this.update(cx, |this, cx| {
                    if let Some(running) = &mut this.running {
                        running.progress = progress;
                        cx.notify();
                    }
                });
                if shown.is_err() {
                    return;
                }
            }
            let result = work.await;
            this.update_in(cx, |this, window, cx| this.finished(result, window, cx)).ok();
        }));
        // The fields are gone while it runs: keep Escape working.
        self.focus_handle.focus(window, cx);
        cx.notify();
    }

    fn finished(&mut self, result: Result<CloneOutcome, String>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(running) = self.running.take() else {
            return;
        };
        if self.focus_handle.contains_focused(window, cx) {
            // Back to the fields, unless the dialog is hidden.
            self.focus_handle(cx).focus(window, cx);
        }
        match result {
            Ok(CloneOutcome::Cloned { warning }) => cx.emit(CloneEvent::Cloned {
                folder: running.folder,
                warning,
            }),
            Ok(CloneOutcome::Cancelled) => self.check_path(cx),
            Err(err) => {
                self.error = Some(err.into());
                cx.emit(CloneEvent::Failed { name: running.name });
            }
        }
        cx.notify();
    }

    fn cancel(&mut self, cx: &mut Context<Self>) {
        let Some(running) = &mut self.running else {
            return;
        };
        running.cancelling = true;
        let canceller = running.canceller.clone();
        cx.background_spawn(async move { canceller.cancel() }).detach();
        cx.notify();
    }

    // ---- Drawing ------------------------------------------------------------------

    fn render_tabs(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (border, primary, muted) = (theme.border, theme.primary, theme.muted_foreground);
        let tab = |id: &'static str, label: &'static str, which: CloneTab, cx: &mut Context<Self>| {
            let active = self.tab == which;
            div()
                .id(id)
                .flex_1()
                .h_flex()
                .justify_center()
                .h(px(36.))
                .text_sm()
                .cursor_pointer()
                .border_b_2()
                .border_color(if active { primary } else { gpui_kit::transparent_black() })
                .when(!active, |tab| tab.text_color(muted))
                .child(label)
                .on_click(cx.listener(move |this, _, window, cx| this.select_tab(which, window, cx)))
        };
        h_flex()
            .flex_none()
            .border_b_1()
            .border_color(border)
            .child(tab("clone-tab-github", "GitHub.com", CloneTab::GitHub, cx))
            .child(tab("clone-tab-url", "URL", CloneTab::Url, cx))
    }

    fn render_rows(&mut self, range: Range<usize>, _: &mut Window, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let theme = cx.theme();
        let (muted, hover, active) = (theme.muted_foreground, theme.list_hover, theme.list_active);
        range
            .filter_map(|row| Some((row, *self.list.rows.get(row)?)))
            .map(|(row, item)| match item {
                Row::Owner(ix) => {
                    let owner = &self.list.owners[ix];
                    let title = if *owner == self.list.account.login {
                        "Your repositories".to_string()
                    } else {
                        owner.clone()
                    };
                    div()
                        .h_flex()
                        .items_center()
                        .h(ROW_HEIGHT)
                        .px_3()
                        .text_sm()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(title)
                        .into_any_element()
                }
                Row::Repository(ix) => {
                    let repository = &self.list.account.repositories[ix];
                    let icon = if repository.private {
                        LucideIcon::Lock
                    } else if repository.fork {
                        LucideIcon::GitFork
                    } else {
                        LucideIcon::BookMarked
                    };
                    div()
                        .id(("clone-row", row))
                        .h_flex()
                        .w_full()
                        .items_center()
                        .gap_2()
                        .h(ROW_HEIGHT)
                        .px_3()
                        .cursor_pointer()
                        .when(self.list.selected == Some(row), |item| item.bg(active))
                        .hover(|style| style.bg(hover))
                        .child(Icon::new(icon).small().text_color(muted))
                        .child(div().flex_1().min_w_0().truncate().text_sm().child(repository.name.clone()))
                        .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                            this.click_row(row, event.click_count(), window, cx)
                        }))
                        .into_any_element()
                }
            })
            .collect()
    }

    /// The tab with the user's repositories: a filter over the list, or
    /// what's in the way of having one.
    fn render_github(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let (muted, danger, border) = (theme.muted_foreground, theme.danger, theme.border);
        let message = |title: &'static str| {
            v_flex()
                .flex_1()
                .items_center()
                .justify_center()
                .gap_2()
                .px_6()
                .text_center()
                .child(div().font_weight(FontWeight::SEMIBOLD).child(title))
        };
        let note = |text: SharedString| div().text_sm().text_color(muted).child(text);
        let body = match &self.listing {
            Listing::Loading => message("Getting your repositories…").child(Spinner::new()).into_any_element(),
            Listing::SigningIn => message("Sign in to GitHub in your browser")
                .child(note("Your repositories show here once you're done.".into()))
                .child(Spinner::new())
                .into_any_element(),
            Listing::SignedOut { error, .. } => message("Sign in to see your repositories")
                .child(note(
                    "Git signs in to GitHub and keeps the login, for cloning, pulling and pushing too. \
                     You don't need it to clone a public repository by its URL."
                        .into(),
                ))
                .when_some(error.clone(), |column, error| {
                    column.child(div().text_sm().text_color(danger).child(error))
                })
                .child(
                    Button::new("clone-sign-in")
                        .primary()
                        .small()
                        .mt_2()
                        .icon(LucideIcon::Github)
                        .label("Sign In to GitHub")
                        .on_click(cx.listener(|this, _, _, cx| this.sign_in(cx))),
                )
                .into_any_element(),
            Listing::Failed(err) => message("Your repositories couldn't be listed")
                .child(note(err.clone()))
                .child(
                    Button::new("clone-list-again")
                        .outline()
                        .small()
                        .mt_2()
                        .label("Try Again")
                        .on_click(cx.listener(|this, _, _, cx| this.load(cx))),
                )
                .into_any_element(),
            Listing::Loaded if self.list.rows.is_empty() => message(if self.list.query.is_empty() {
                "You have no repositories on GitHub yet"
            } else {
                "No repository matches"
            })
            .into_any_element(),
            Listing::Loaded => div()
                .relative()
                .size_full()
                .child(
                    uniform_list("clone-repositories", self.list.rows.len(), cx.processor(Self::render_rows))
                        .track_scroll(&self.list.scroll)
                        .size_full(),
                )
                .vertical_scrollbar(&self.list.scroll)
                .into_any_element(),
        };
        v_flex()
            .flex_1()
            .min_h_0()
            .gap_2()
            .child(
                h_flex()
                    .flex_none()
                    .gap_2()
                    .child(div().flex_1().min_w_0().child(render_filter(&self.filter, muted)))
                    .child(
                        Button::new("clone-refresh")
                            .outline()
                            .small()
                            .icon(IconName::RefreshCw)
                            .tooltip("Get the list again")
                            .disabled(matches!(self.listing, Listing::Loading | Listing::SigningIn))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.listing = Listing::Loading;
                                this.load(cx);
                            })),
                    ),
            )
            .child(
                v_flex()
                    .flex_1()
                    .min_h_0()
                    .rounded_md()
                    .border_1()
                    .border_color(border)
                    .overflow_hidden()
                    .child(body),
            )
            .into_any_element()
    }

    fn render_url(&self, cx: &mut Context<Self>) -> AnyElement {
        let muted = cx.theme().muted_foreground;
        v_flex()
            .gap_2()
            .child(div().text_sm().child("Repository URL, or GitHub owner and repository"))
            .child(Input::new(&self.url).small())
            .child(
                div()
                    .text_xs()
                    .text_color(muted)
                    .child("GitLab, Bitbucket and SSH addresses work too."),
            )
            .into_any_element()
    }

    /// The form: the tabs, the folder, and the buttons.
    fn render_form(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let (danger, border, muted) = (theme.danger, theme.border, theme.muted_foreground);
        let can_clone = self.problem.is_none() && self.source(cx).is_some();
        // The path's end, with the repository's name, may not fit its field.
        let into = can_clone.then(|| display_path(&self.typed_path(cx), dirs::home_dir().as_deref()));
        let choice = match self.tab {
            CloneTab::GitHub => self.render_github(cx),
            CloneTab::Url => self.render_url(cx),
        };
        let problem = self.error.clone().or(self.problem.map(SharedString::from));
        v_flex()
            .flex_1()
            .min_h_0()
            .child(self.render_tabs(cx))
            .child(
                v_flex()
                    .flex_1()
                    .min_h_0()
                    .gap_3()
                    .p_3()
                    .child(choice)
                    .child(
                        v_flex()
                            .flex_none()
                            .gap_2()
                            .child(div().text_sm().child("Local path"))
                            .child(
                                h_flex()
                                    .gap_2()
                                    .child(div().flex_1().min_w_0().child(Input::new(&self.path).small()))
                                    .child(
                                        Button::new("clone-choose-folder")
                                            .outline()
                                            .small()
                                            .label("Choose…")
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.choose_folder(window, cx)
                                            })),
                                    ),
                            )
                            .when_some(into.filter(|_| problem.is_none()), |column, into| {
                                column.child(
                                    div()
                                        .text_xs()
                                        .text_color(muted)
                                        .truncate()
                                        .child(format!("Clones into {into}")),
                                )
                            }),
                    )
                    .when_some(problem, |column, problem| {
                        column.child(
                            div()
                                .id("clone-problem")
                                .flex_none()
                                .max_h(px(110.))
                                .overflow_y_scroll()
                                .text_sm()
                                .text_color(danger)
                                .child(problem),
                        )
                    }),
            )
            .child(
                h_flex()
                    .flex_none()
                    .justify_end()
                    .gap_2()
                    .p_3()
                    .border_t_1()
                    .border_color(border)
                    .child(
                        Button::new("clone-close")
                            .ghost()
                            .small()
                            .label("Cancel")
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(CloneEvent::Close))),
                    )
                    .child(
                        Button::new("clone-start")
                            .primary()
                            .small()
                            .label("Clone")
                            .disabled(!can_clone)
                            .on_click(cx.listener(|this, _, window, cx| this.start(window, cx))),
                    ),
            )
            .into_any_element()
    }

    fn render_running(&self, running: &Running, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let (muted, border) = (theme.muted_foreground, theme.border);
        let folder = display_path(&running.folder, dirs::home_dir().as_deref());
        let text = if running.cancelling {
            "Cancelling…".to_string()
        } else if running.progress.text.is_empty() {
            "Connecting…".to_string()
        } else {
            running.progress.text.clone()
        };
        v_flex()
            .flex_1()
            .min_h_0()
            .child(
                v_flex()
                    .flex_1()
                    .min_h_0()
                    .gap_2()
                    .p_4()
                    .child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .truncate()
                            .child(format!("Cloning {}", running.name)),
                    )
                    .child(div().text_sm().text_color(muted).truncate().child(format!("Into {folder}")))
                    .child(
                        div()
                            .py_1()
                            .child(Progress::new("clone-progress").value(running.progress.fraction * 100.)),
                    )
                    .child(div().text_xs().text_color(muted).truncate().child(text)),
            )
            .child(
                h_flex()
                    .flex_none()
                    .justify_end()
                    .gap_2()
                    .p_3()
                    .border_t_1()
                    .border_color(border)
                    .child(
                        Button::new("clone-cancel")
                            .ghost()
                            .small()
                            .label("Cancel Clone")
                            .disabled(running.cancelling)
                            .on_click(cx.listener(|this, _, _, cx| this.cancel(cx))),
                    )
                    .child(
                        Button::new("clone-hide")
                            .outline()
                            .small()
                            .label("Keep Working")
                            .tooltip("The clone goes on, and shows in the status bar")
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(CloneEvent::Close))),
                    ),
            )
            .into_any_element()
    }
}

/// The folder a repository's own folder goes in, from the path typed. With
/// `named`, the path ends in the repository's folder.
fn parent_folder(path: &Path, named: bool) -> Option<PathBuf> {
    let folder = if named { path.parent()? } else { path };
    (!folder.as_os_str().is_empty()).then(|| folder.to_path_buf())
}

impl Render for CloneDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let body = match &self.running {
            Some(running) => self.render_running(running, cx),
            None => self.render_form(cx),
        };
        v_flex()
            .id("clone-dialog")
            .key_context(KEY_CONTEXT)
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|_, _: &Close, _, cx| cx.emit(CloneEvent::Close)))
            // The arrow keys move through the list while the cursor is in
            // the filter.
            .capture_action(cx.listener(|this, _: &MoveUp, window, cx| this.move_selection(false, window, cx)))
            .capture_action(cx.listener(|this, _: &MoveDown, window, cx| this.move_selection(true, window, cx)))
            .size_full()
            .popover_style(cx)
            .occlude()
            .overflow_hidden()
            .child(dialog_header("Clone a repository", CloneEvent::Close, cx))
            .child(body)
    }
}

impl CloneDialog {
    fn move_selection(&mut self, down: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.tab == CloneTab::GitHub && self.running.is_none() && self.listing == Listing::Loaded {
            self.list.move_selection(down);
            self.choice_changed(window, cx);
            cx.stop_propagation();
        }
    }
}

#[cfg(test)]
mod tests {
    // Not `super::*`: the glob of `gpui_kit` would replace `#[test]`.
    use super::{RepositoryList, Row, parent_folder};
    use crate::github::{Account, Repository};
    use std::path::{Path, PathBuf};

    fn list() -> RepositoryList {
        let repository = |owner: &str, name: &str| Repository {
            owner: owner.into(),
            name: name.into(),
            url: format!("https://github.com/{owner}/{name}.git"),
            private: false,
            fork: false,
        };
        let mut list = RepositoryList::default();
        list.set_account(Account {
            login: "me".into(),
            repositories: vec![
                repository("zeta", "tools"),
                repository("me", "app"),
                repository("Acme", "site"),
                repository("me", "notes"),
            ],
        });
        list
    }

    fn selected(list: &RepositoryList) -> Option<&str> {
        list.selected_repository().map(|repository| repository.name.as_str())
    }

    #[test]
    fn your_own_repositories_come_first() {
        let list = list();
        assert_eq!(list.owners, ["me", "Acme", "zeta"]);
        assert_eq!(
            list.rows,
            [
                Row::Owner(0),
                Row::Repository(1),
                Row::Repository(3),
                Row::Owner(1),
                Row::Repository(2),
                Row::Owner(2),
                Row::Repository(0),
            ]
        );
        assert_eq!(selected(&list), None);
    }

    #[test]
    fn typing_narrows_the_list_and_selects_a_match() {
        let mut list = list();
        list.set_query("site");
        assert_eq!(list.rows, [Row::Owner(1), Row::Repository(2)]);
        assert_eq!(selected(&list), Some("site"));
        // The owner counts too.
        list.set_query("zeta/");
        assert_eq!(selected(&list), Some("tools"));
        list.set_query("nothing like it");
        assert!(list.rows.is_empty());
        assert_eq!(selected(&list), None);
    }

    #[test]
    fn the_arrow_keys_skip_the_owners() {
        let mut list = list();
        let mut names = Vec::new();
        for _ in 0..5 {
            list.move_selection(true);
            names.push(selected(&list).unwrap().to_string());
        }
        assert_eq!(names, ["app", "notes", "site", "tools", "tools"]);
        list.move_selection(false);
        assert_eq!(selected(&list), Some("site"));
    }

    #[test]
    fn the_folder_around_the_repository_is_kept() {
        assert_eq!(parent_folder(Path::new("/code/app"), true), Some(PathBuf::from("/code")));
        assert_eq!(parent_folder(Path::new("/code"), false), Some(PathBuf::from("/code")));
        assert_eq!(parent_folder(Path::new(""), false), None);
        assert_eq!(parent_folder(Path::new("app"), true), None);
    }
}
