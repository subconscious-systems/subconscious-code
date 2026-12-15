//! The `/menu` overlay: projects, their sessions, and an editable settings
//! page.
//!
//! A small state machine over four pages ([`MenuPage`]) plus a uniform row
//! model ([`Row`]), so navigation, selection clamping, and rendering are
//! written once instead of per page. The page is a full-area modal: while it's
//! open the composer keymap is bypassed entirely (see `app::handle_key`), which
//! is what lets plain `↑/↓/←/→/Enter` drive it without colliding with editing
//! keys.
//!
//! **Projects are derived, not stored.** There is no project registry — a
//! "project" is a distinct `cwd` across the session files in `~/.sc/sessions`
//! ([`rc_session::list`]). That means the list is always truthful about where
//! work actually happened, and nothing has to be kept in sync. Directories that
//! no longer exist still appear (with a marker): they are real history, and
//! silently dropping them would look like data loss.
//!
//! Resuming can't happen in-process: a different session means a different
//! `cwd`, hence a different tool set and permission roots, all built in
//! `rc-cli` above this crate. So selection returns an [`Outcome`] that
//! `app::run` propagates out of the TUI for `main.rs` to act on.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use rc_config::edit::{FieldKind, FieldSpec, EDITABLE};
use rc_config::Settings;
use rc_session::SessionInfo;

/// A machine saved in the `/session` selector: a display name and the connect
/// target, which is `addr` or `addr#token` (the `#token` form lets one saved
/// string carry a session's shared secret). Persisted at `~/.sc/peers.json`.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct PeerEntry {
    pub name: String,
    pub target: String,
}

impl PeerEntry {
    /// The address half (before any `#token`), for display.
    pub fn addr(&self) -> &str {
        self.target.split('#').next().unwrap_or(&self.target)
    }

    /// Split the target into `(addr, token?)` for an [`Outcome::Connect`].
    pub fn connect_parts(&self) -> (String, Option<String>) {
        match self.target.split_once('#') {
            Some((addr, token)) if !token.is_empty() => (addr.to_string(), Some(token.to_string())),
            _ => (self.target.clone(), None),
        }
    }
}

/// `~/.sc/peers.json` — the saved-machines book. Mirrors `sc_history_path`'s
/// home lookup so a missing `HOME` yields an empty list rather than an error.
fn peers_path() -> Option<PathBuf> {
    #[cfg(not(windows))]
    {
        std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".sc").join("peers.json"))
    }
    #[cfg(windows)]
    {
        rc_config::user_dir().map(|dir| dir.join("peers.json"))
    }
}

fn load_peers() -> Vec<PeerEntry> {
    peers_path()
        .and_then(|path| std::fs::read_to_string(path).ok())
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

fn save_peers(peers: &[PeerEntry]) -> std::io::Result<()> {
    let Some(path) = peers_path() else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "no home directory for the peers book",
        ));
    };
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let json = serde_json::to_string_pretty(peers).map_err(std::io::Error::other)?;
    std::fs::write(path, json)
}

/// Parse the `/session` add-machine input: `name address[#token]`, or just
/// `address` (the name defaults to the address). `None` when there is no
/// address to save.
fn parse_peer_entry(value: &str) -> Option<PeerEntry> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    let mut parts = value.splitn(2, char::is_whitespace);
    let first = parts.next().unwrap_or("");
    let rest = parts.next().unwrap_or("").trim();
    let (name, target) = if rest.is_empty() {
        (first.to_string(), first.to_string())
    } else {
        (first.to_string(), rest.to_string())
    };
    (!target.is_empty()).then_some(PeerEntry { name, target })
}

/// What the menu asks the host to do after it closes. Anything that changes
/// which session is running has to leave the TUI, since the agent loop and its
/// cwd-scoped tools are constructed a layer up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Resume the session stored at this path.
    Resume(PathBuf),
    /// Start a fresh session with this working directory.
    NewIn(PathBuf),
    /// Rebuild the agent for the session that is already running and re-enter
    /// the TUI. The conversation is preserved (it is reloaded from the session
    /// file); the point is a fresh HTTP client, which is required when a
    /// newly-saved API key or request transport setting changes.
    Reload,
    /// Share the running session so another machine can join it. `bind` is the
    /// listen address; `None` means the default host:port. The host starts a
    /// collaboration listener and re-enters the TUI.
    Share { bind: Option<String> },
    /// Join a session another machine is sharing. `token` is the shared secret
    /// (usually taken from `SC_COLLAB_TOKEN` when `None`).
    Connect { addr: String, token: Option<String> },
    /// Switch the active model (from `/model <name>`). Persisted to the roster
    /// and settings, then the client is rebuilt against it.
    SetModel(String),
}

/// Which page is showing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MenuPage {
    Root,
    Projects,
    /// Sessions belonging to one project directory.
    Sessions(PathBuf),
    Settings,
    /// The model selector: the provider's advertised models (or the saved
    /// roster as a fallback).
    Models(Vec<String>),
    /// Share this session or connect to a saved machine (`/session`).
    Session,
}

/// A project: one working directory, with the sessions recorded against it.
#[derive(Debug, Clone)]
pub(crate) struct Project {
    pub dir: PathBuf,
    pub sessions: Vec<SessionInfo>,
    /// Most recent session mtime — the sort key and the "last worked on" label.
    pub last: SystemTime,
}

impl Project {
    /// The directory's final component, the name worth reading in a list. Falls
    /// back to the full path for a root-ish directory with no file name.
    pub fn name(&self) -> String {
        self.dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.dir.display().to_string())
    }
}

/// One selectable line. Pages differ in what they list; navigation doesn't.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Row {
    /// Go to another page.
    Goto(MenuPage),
    Project(PathBuf),
    Session(PathBuf),
    /// Start a fresh session in this project's directory.
    NewSession(PathBuf),
    /// A settings field, by index into [`EDITABLE`].
    Field(usize),
    /// One model in the `/model` selector.
    Model(String),
    /// `/session` selector: start hosting this session.
    Share,
    /// `/session` selector: connect to the saved machine at this index.
    Peer(usize),
    /// `/session` selector: add a machine (opens the name/address editor).
    AddPeer,
    /// `/session` selector: type an address and connect immediately.
    ConnectTo,
    /// Open the masked API-key editor. Writes `~/.sc/key` (mode 0600) on save —
    /// not a `settings.json` field, so it has its own commit path rather than a
    /// [`FieldSpec`](rc_config::edit::FieldSpec).
    ChangeApiKey,
    Close,
}

/// The open menu. `Clone` because it lives in `ViewState`, which render tests
/// clone wholesale.
#[derive(Clone)]
pub(crate) struct MenuState {
    pub page: MenuPage,
    /// Selected row on the current page.
    pub selected: usize,
    /// Sessions grouped into projects, read once when the menu opens. A menu
    /// that re-scanned the disk every frame would stat every session file at
    /// the render rate; the listing is a snapshot and `r` refreshes it.
    pub projects: Vec<Project>,
    /// Resolved settings, re-read after each successful save so the page shows
    /// what the loader would now produce.
    pub settings: Settings,
    /// The in-progress text buffer while editing a field, if any.
    pub editing: Option<String>,
    /// True when `editing` holds a new API key: the buffer renders masked, and
    /// [`Self::commit`] routes to `~/.sc/key` instead of `settings.json`.
    pub editing_api_key: bool,
    /// True when `editing` holds a `/session` connect address: [`Self::commit`]
    /// connects immediately instead of only saving the machine.
    pub editing_connect: bool,
    /// A transient line under the page: a save confirmation or an error.
    pub status: Option<String>,
    /// Set when a commit needs the host to act — currently only a saved API
    /// key, which requires a rebuilt client. `app` takes this after each
    /// commit and leaves the TUI with it.
    pub pending_outcome: Option<Outcome>,
    /// Resolved provenance of the active API key ("(set via $…)", "(saved,
    /// ~/.sc/key)", "(unset)"), computed once per open/refresh/commit. The
    /// root page renders it from here so a per-frame redraw doesn't repeat
    /// the env-var lookup and key-file `stat` per row.
    pub api_key_source: String,
    /// Saved machines for the `/session` selector, read from
    /// `~/.sc/peers.json` at open/refresh.
    pub peers: Vec<PeerEntry>,
}

impl MenuState {
    /// Open the menu, reading the session listing from `sessions_dir` and
    /// resolving settings against `project_dir`.
    pub fn new(sessions_dir: &Path, project_dir: &Path) -> Self {
        let mut menu = Self {
            page: MenuPage::Root,
            selected: 0,
            projects: group_projects(rc_session::list(sessions_dir)),
            settings: Settings::load(project_dir),
            editing: None,
            editing_api_key: false,
            editing_connect: false,
            status: None,
            pending_outcome: None,
            api_key_source: String::new(),
            peers: load_peers(),
        };
        menu.resolve_api_key_source();
        menu
    }

    /// Resolve where the active API key would come from. Env wins, so a set
    /// env var is reported even when a key file also exists. Originally done
    /// per row per frame; cached at open/refresh/save instead.
    pub fn resolve_api_key_source(&mut self) {
        let env_set = std::env::var(&self.settings.api_key_env)
            .ok()
            .filter(|s| !s.is_empty())
            .is_some();
        self.api_key_source = if env_set {
            format!("(set via ${})", self.settings.api_key_env)
        } else if rc_config::key_file_path()
            .map(|p| p.exists())
            .unwrap_or(false)
        {
            "(saved, ~/.sc/key)".to_string()
        } else {
            "(unset)".to_string()
        };
    }

    /// The current page's rows, in display order.
    pub fn rows(&self) -> Vec<Row> {
        match &self.page {
            MenuPage::Root => vec![
                Row::Goto(MenuPage::Projects),
                Row::Goto(MenuPage::Settings),
                Row::ChangeApiKey,
                Row::Close,
            ],
            MenuPage::Projects => self
                .projects
                .iter()
                .map(|p| Row::Project(p.dir.clone()))
                .collect(),
            MenuPage::Sessions(dir) => {
                let mut rows: Vec<Row> = self
                    .project(dir)
                    .map(|p| {
                        p.sessions
                            .iter()
                            .map(|s| Row::Session(s.path.clone()))
                            .collect()
                    })
                    .unwrap_or_default();
                rows.push(Row::NewSession(dir.clone()));
                rows
            }
            MenuPage::Settings => (0..EDITABLE.len()).map(Row::Field).collect(),
            MenuPage::Models(list) => list.iter().cloned().map(Row::Model).collect(),
            MenuPage::Session => {
                let mut rows = vec![Row::Share];
                rows.extend((0..self.peers.len()).map(Row::Peer));
                rows.push(Row::AddPeer);
                rows.push(Row::ConnectTo);
                rows
            }
        }
    }

    pub fn project(&self, dir: &Path) -> Option<&Project> {
        self.projects.iter().find(|p| p.dir == dir)
    }

    /// The selected row, if the page has any.
    pub fn current_row(&self) -> Option<Row> {
        self.rows().get(self.selected).cloned()
    }

    /// Move the selection by `delta`, wrapping at both ends so holding a
    /// direction never dead-ends.
    pub fn move_selection(&mut self, delta: i32) {
        let n = self.rows().len();
        if n == 0 {
            self.selected = 0;
            return;
        }
        self.selected = (self.selected as i32 + delta).rem_euclid(n as i32) as usize;
    }

    /// Switch pages, resetting the selection and clearing transient state.
    pub fn goto(&mut self, page: MenuPage) {
        self.page = page;
        self.selected = 0;
        self.editing = None;
        self.editing_api_key = false;
        self.status = None;
    }

    /// Go up one level. `None` from the root means "close the menu".
    pub fn back(&mut self) -> bool {
        match &self.page {
            MenuPage::Root => false,
            MenuPage::Projects | MenuPage::Settings => {
                self.goto(MenuPage::Root);
                true
            }
            MenuPage::Sessions(_) => {
                self.goto(MenuPage::Projects);
                true
            }
            MenuPage::Models(_) => {
                self.goto(MenuPage::Root);
                true
            }
            MenuPage::Session => {
                self.goto(MenuPage::Root);
                true
            }
        }
    }

    /// Re-read the session listing and settings from disk.
    pub fn refresh(&mut self, sessions_dir: &Path, project_dir: &Path) {
        self.projects = group_projects(rc_session::list(sessions_dir));
        self.settings = Settings::load(project_dir);
        self.peers = load_peers();
        self.resolve_api_key_source();
        let n = self.rows().len();
        self.selected = self.selected.min(n.saturating_sub(1));
        self.status = Some("refreshed".into());
    }

    /// The settings field under the cursor, if the settings page is open.
    pub fn current_field(&self) -> Option<&'static FieldSpec> {
        match self.current_row() {
            Some(Row::Field(i)) => EDITABLE.get(i),
            _ => None,
        }
    }

    /// Begin editing the selected field. A `Choice`/`Bool` field has nothing to
    /// type — those cycle with ←/→ — so this only opens a buffer for the typed
    /// kinds.
    pub fn begin_edit(&mut self) {
        let Some(field) = self.current_field() else {
            return;
        };
        if matches!(field.kind, FieldKind::Choice(_) | FieldKind::Bool) {
            return;
        }
        // A model is typed to *add* one, so start from an empty buffer rather
        // than the current name — the common case is entering something new,
        // and pre-filling would mean clearing it first every time.
        self.editing = Some(match field.kind {
            FieldKind::Model => String::new(),
            _ => field.current(&self.settings),
        });
        self.status = None;
    }

    /// Open the masked API-key editor with a fresh buffer. The key is never
    /// prefilled — re-entering a key is the common case, and showing the
    /// current secret inline (even masked) would invite a shoulder-surfing
    /// mistake. An empty Enter later is a cancel, not a clear.
    pub fn begin_api_key_edit(&mut self) {
        self.editing = Some(String::new());
        self.editing_api_key = true;
        self.status = None;
    }

    /// Insert pasted text into the open edit buffer. Returns `false` when no
    /// editor is open, so the caller can fall through to its own handling.
    ///
    /// The menu has to accept a native bracketed paste on its own: with
    /// bracketed paste enabled the terminal delivers the payload as one
    /// `Event::Paste`, and no `Char` key events ever arrive — which is why an
    /// API key, the one value nobody types by hand, could not be pasted at
    /// all. Only the first line is taken: a key copied from a browser or a
    /// password manager carries a trailing newline, and an embedded newline
    /// must not reach the key handler as Enter, which would save a
    /// half-entered value.
    pub fn paste(&mut self, text: &str) -> bool {
        let Some(buf) = self.editing.as_mut() else {
            return false;
        };
        let first = text.lines().next().unwrap_or("");
        // Control characters (a stray tab, an ANSI escape from a styled copy)
        // would render as garbage in a single-line field and, masked, be
        // invisible in a key.
        let cleaned: String = first.chars().filter(|c| !c.is_control()).collect();
        if cleaned.is_empty() {
            return true;
        }
        buf.push_str(&cleaned);
        // Dropping the rest of a multi-line paste silently would look like a
        // successful paste of the whole thing.
        self.status = (text.lines().filter(|l| !l.trim().is_empty()).count() > 1)
            .then(|| "pasted the first line only".to_string());
        true
    }

    /// Commit `value` to the selected field, writing `~/.sc/settings.json`.
    /// Sets [`Self::status`] either way; reloads settings on success so the
    /// page reflects the new resolved state.
    pub fn commit(&mut self, value: &str, project_dir: &Path) {
        if self.editing_api_key {
            self.commit_api_key(value, project_dir);
            return;
        }
        if matches!(self.page, MenuPage::Session) {
            if self.editing_connect {
                self.commit_connect(value);
            } else {
                self.commit_peer(value);
            }
            return;
        }
        let Some(field) = self.current_field() else {
            return;
        };
        // Typing a model both selects it and remembers it, so the roster grows
        // as you use it instead of needing separate "add" and "switch" steps.
        let written = match field.kind {
            FieldKind::Model => field
                .parse(value)
                .and_then(|_| rc_config::edit::add_model(value, &self.settings)),
            _ => field
                .parse(value)
                .and_then(|v| rc_config::edit::set_user_setting(field, v)),
        };
        match written {
            Ok(path) => {
                self.editing = None;
                self.settings = Settings::load(project_dir);
                // A saved value that an env var outranks would look like a
                // no-op; say so rather than let the user think it took effect.
                let reload_client = field.name == "dlr_enabled";
                self.status = Some(match field.env_override() {
                    Some(_) => format!(
                        "saved to {} — but ${} overrides it in this shell",
                        path.display(),
                        field.env
                    ),
                    None if reload_client => {
                        format!("saved to {} — reloading marathon", path.display())
                    }
                    None => format!("saved to {}", path.display()),
                });
                if reload_client {
                    self.pending_outcome = Some(Outcome::Reload);
                }
            }
            Err(e) => self.status = Some(e),
        }
    }

    /// Commit a typed API key to `~/.sc/key` (mode 0600). An empty value is a
    /// cancel, not a clear — removing the file is not offered from the menu
    /// (delete `~/.sc/key` by hand to revert to env-only).
    ///
    /// On success this asks the host for an [`Outcome::Reload`] rather than
    /// telling the user to restart `marathon`. The running client holds the key it
    /// was built with, so a save with no rebuild looks like it did nothing —
    /// which is exactly how it read. The reload keeps the conversation and
    /// adopts the key that was just typed even when the env var would outrank
    /// it at startup: the user typed it into *this* process, so it is what
    /// they mean for this run.
    fn commit_api_key(&mut self, value: &str, project_dir: &Path) {
        let value = value.trim();
        if value.is_empty() {
            self.editing = None;
            self.editing_api_key = false;
            self.status = Some("unchanged".into());
            return;
        }
        // Read the env override *before* reload — env doesn't change, but the
        // post-reload settings is the clean source of the resolved env-var name.
        let env_name = self.settings.api_key_env.clone();
        let env_set = std::env::var(&env_name)
            .ok()
            .filter(|s| !s.is_empty())
            .is_some();
        match rc_config::set_api_key(value) {
            Ok(path) => {
                self.editing = None;
                self.editing_api_key = false;
                self.settings = Settings::load(project_dir);
                self.resolve_api_key_source();
                // The env var is still what a *fresh* `marathon` resolves first, so
                // a saved key that differs from it reverts on the next launch.
                // Reloading now is honest about both halves.
                self.status = Some(if env_set {
                    format!(
                        "saved to {} — reloading; ${env_name} still wins at next launch",
                        path.display()
                    )
                } else {
                    format!("saved to {} — reloading marathon", path.display())
                });
                self.pending_outcome = Some(Outcome::Reload);
            }
            Err(e) => self.status = Some(e),
        }
    }
    pub fn cycle_current(&mut self, delta: i32, project_dir: &Path) {
        let Some(field) = self.current_field() else {
            return;
        };
        let current = field.current(&self.settings);
        let Some(next) = field.cycle(&current, delta, &self.settings) else {
            // Nothing to cycle to. For a model roster of one that's worth
            // saying, since ←/→ visibly doing nothing reads as a bug.
            if field.kind == FieldKind::Model {
                self.status = Some("only one saved model — press ↵ to add another".into());
            }
            return;
        };
        self.commit(&next, project_dir);
    }

    /// Remove the model under the cursor from the saved roster (the `d` key on
    /// the settings page). A no-op on any other field.
    pub fn remove_current_model(&mut self, project_dir: &Path) {
        let Some(field) = self.current_field() else {
            return;
        };
        if field.kind != FieldKind::Model {
            return;
        }
        let current = field.current(&self.settings);
        match rc_config::edit::remove_model(&current, &self.settings) {
            Ok(_) => {
                self.settings = Settings::load(project_dir);
                self.status = Some(format!("removed {current} from the saved list"));
            }
            Err(e) => self.status = Some(e),
        }
    }

    /// Open the editor for a new `/session` machine. Accepts
    /// `name address[#token]`, or just `address` (the name defaults to it).
    pub fn begin_add_peer(&mut self) {
        self.editing = Some(String::new());
        self.editing_api_key = false;
        self.status =
            Some("name address  (e.g. laptop 100.64.0.5:8790) — ↵ save · Esc cancel".into());
    }

    /// Commit a typed machine to `~/.sc/peers.json`, replacing one of the same
    /// name. Sets [`Self::status`] either way.
    fn commit_peer(&mut self, value: &str) {
        if value.trim().is_empty() {
            self.editing = None;
            self.status = Some("unchanged".into());
            return;
        }
        let Some(entry) = parse_peer_entry(value) else {
            self.status = Some("need an address like 100.x.y.z:8790".into());
            return;
        };
        match self.peers.iter_mut().find(|p| p.name == entry.name) {
            Some(existing) => existing.target = entry.target,
            None => self.peers.push(entry),
        }
        self.status = Some(match save_peers(&self.peers) {
            Ok(()) => "machine saved".to_string(),
            Err(e) => format!("could not save machines: {e}"),
        });
        self.editing = None;
    }

    /// Open the editor for connecting straight to an address. On commit the
    /// machine is remembered and the session connects without a separate step.
    pub fn begin_connect_input(&mut self) {
        self.editing = Some(String::new());
        self.editing_api_key = false;
        self.editing_connect = true;
        self.status = Some(
            "address to connect  (e.g. 100.64.0.5:8790#token) — ↵ connect · Esc cancel".into(),
        );
    }

    /// Commit and connect: remember the machine, then ask the host to join it.
    fn commit_connect(&mut self, value: &str) {
        self.editing = None;
        self.editing_connect = false;
        if value.trim().is_empty() {
            self.status = Some("unchanged".into());
            return;
        }
        let Some(entry) = parse_peer_entry(value) else {
            self.status = Some("need an address like 100.x.y.z:8790".into());
            return;
        };
        match self.peers.iter_mut().find(|p| p.name == entry.name) {
            Some(existing) => existing.target = entry.target.clone(),
            None => self.peers.push(entry.clone()),
        }
        let _ = save_peers(&self.peers);
        let (addr, token) = entry.connect_parts();
        self.pending_outcome = Some(Outcome::Connect { addr, token });
    }

    /// Remove the selected saved machine (`d` on the `/session` page).
    pub fn remove_current_peer(&mut self) {
        let Some(Row::Peer(i)) = self.current_row() else {
            return;
        };
        if i >= self.peers.len() {
            return;
        }
        let removed = self.peers.remove(i);
        let n = self.rows().len();
        self.selected = self.selected.min(n.saturating_sub(1));
        self.status = Some(match save_peers(&self.peers) {
            Ok(()) => format!("removed {}", removed.name),
            Err(e) => format!("could not save machines: {e}"),
        });
    }
}

/// Group sessions by their working directory, newest project first.
///
/// `BTreeMap` keyed by the project-identity key gives a deterministic
/// grouping — and on case-insensitive filesystems (macOS default APFS, NTFS)
/// `rc_session::project_key` folds case, so `/Repo` and `/repo` are one
/// project instead of two near-empty ones (opencode #52501). The final sort
/// is by recency, which is the order a picker wants.
pub(crate) fn group_projects(sessions: Vec<SessionInfo>) -> Vec<Project> {
    // (identity key → (display spelling from the first session, sessions))
    let mut by_dir: BTreeMap<PathBuf, (PathBuf, Vec<SessionInfo>)> = BTreeMap::new();
    for s in sessions {
        by_dir
            .entry(rc_session::project_key(&s.cwd))
            .or_insert_with(|| (s.cwd.clone(), Vec::new()))
            .1
            .push(s);
    }
    let mut projects: Vec<Project> = by_dir
        .into_iter()
        .map(|(_, (dir, mut sessions))| {
            sessions.sort_by_key(|a| std::cmp::Reverse(a.modified));
            let last = sessions
                .first()
                .map(|s| s.modified)
                .unwrap_or(SystemTime::UNIX_EPOCH);
            Project {
                dir,
                sessions,
                last,
            }
        })
        .collect();
    projects.sort_by_key(|a| std::cmp::Reverse(a.last));
    projects
}

/// A compact "how long ago" for a timestamp — the menu's recency column.
/// Deliberately coarse: the useful distinction is "just now" vs "last week",
/// not exact minutes.
pub(crate) fn ago(t: SystemTime, now: SystemTime) -> String {
    let Ok(d) = now.duration_since(t) else {
        return "just now".into();
    };
    let secs = d.as_secs();
    match secs {
        0..=59 => "just now".into(),
        60..=3599 => format!("{}m ago", secs / 60),
        3600..=86_399 => format!("{}h ago", secs / 3600),
        _ => format!("{}d ago", secs / 86_400),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn info(id: &str, cwd: &str, secs: u64, prompt: &str) -> SessionInfo {
        SessionInfo {
            path: PathBuf::from(format!("/sessions/{id}.jsonl")),
            id: id.into(),
            cwd: PathBuf::from(cwd),
            model: "m".into(),
            modified: SystemTime::UNIX_EPOCH + Duration::from_secs(secs),
            first_prompt: Some(prompt.into()),
        }
    }

    /// Sessions collapse into one entry per directory, newest project first,
    /// and each project's sessions are newest first too.
    #[test]
    fn groups_sessions_by_directory_newest_first() {
        let projects = group_projects(vec![
            info("a", "/work/one", 100, "older one"),
            info("b", "/work/two", 500, "newest overall"),
            info("c", "/work/one", 300, "newer one"),
        ]);

        assert_eq!(projects.len(), 2, "two distinct directories");
        assert_eq!(
            projects[0].dir,
            PathBuf::from("/work/two"),
            "most recent project leads"
        );
        assert_eq!(projects[1].dir, PathBuf::from("/work/one"));
        let ids: Vec<&str> = projects[1].sessions.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["c", "a"],
            "sessions newest first within a project"
        );
    }

    #[test]
    fn project_name_is_the_directory_leaf() {
        let projects = group_projects(vec![info("a", "/home/d/subconscious-code", 1, "x")]);
        assert_eq!(projects[0].name(), "subconscious-code");
    }

    /// opencode #52501: a case-spelling difference (`/Repo` vs `/repo`) is one
    /// project on case-insensitive filesystems (macOS default APFS, NTFS),
    /// not two near-empty groups. On Linux they remain distinct.
    #[test]
    fn case_spellings_of_one_project_do_not_split_the_group() {
        let projects = group_projects(vec![
            info("a", "/Alpaca/Cases", 100, "one"),
            info("b", "/alpaca/cases", 300, "two"),
        ]);
        if cfg!(any(target_os = "macos", target_os = "windows")) {
            assert_eq!(projects.len(), 1, "one project, one group");
            assert_eq!(projects[0].sessions.len(), 2);
        } else {
            assert_eq!(projects.len(), 2, "Linux paths are case-sensitive");
        }
    }

    /// Selection wraps at both ends, so holding a direction never dead-ends.
    #[test]
    fn selection_wraps_in_both_directions() {
        let mut m = state_with(vec![info("a", "/w/one", 1, "x")]);
        m.goto(MenuPage::Root);
        let n = m.rows().len();
        assert!(n >= 2);

        m.move_selection(-1);
        assert_eq!(m.selected, n - 1, "up from the top wraps to the bottom");
        m.move_selection(1);
        assert_eq!(m.selected, 0, "and back around");
    }

    /// The sessions page always offers "new session here" after the existing
    /// ones — a project with history must still be startable fresh.
    #[test]
    fn sessions_page_offers_a_new_session_row() {
        let mut m = state_with(vec![
            info("a", "/w/one", 1, "x"),
            info("b", "/w/one", 2, "y"),
        ]);
        m.goto(MenuPage::Sessions(PathBuf::from("/w/one")));

        let rows = m.rows();
        assert_eq!(rows.len(), 3, "two sessions + new: {rows:?}");
        assert_eq!(rows[2], Row::NewSession(PathBuf::from("/w/one")));
    }

    /// Back walks Sessions → Projects → Root, then reports "nothing left to
    /// pop" so the caller closes the menu.
    #[test]
    fn back_walks_up_then_signals_close() {
        let mut m = state_with(vec![info("a", "/w/one", 1, "x")]);
        m.goto(MenuPage::Sessions(PathBuf::from("/w/one")));

        assert!(m.back());
        assert_eq!(m.page, MenuPage::Projects);
        assert!(m.back());
        assert_eq!(m.page, MenuPage::Root);
        assert!(!m.back(), "root has nowhere to go; the caller closes");
    }

    /// Typed fields open an edit buffer; cycled ones don't (←/→ handles those).
    #[test]
    fn begin_edit_only_opens_a_buffer_for_typed_fields() {
        let mut m = state_with(vec![]);
        m.goto(MenuPage::Settings);

        let text_idx = EDITABLE
            .iter()
            .position(|f| f.kind == FieldKind::Text)
            .unwrap();
        m.selected = text_idx;
        m.begin_edit();
        assert!(m.editing.is_some(), "a text field opens an editor");

        let choice_idx = EDITABLE
            .iter()
            .position(|f| matches!(f.kind, FieldKind::Choice(_)))
            .unwrap();
        m.goto(MenuPage::Settings);
        m.selected = choice_idx;
        m.begin_edit();
        assert!(
            m.editing.is_none(),
            "a choice field cycles instead of opening an editor"
        );
    }

    /// Opening the model editor starts empty (you're adding a name, not
    /// correcting one), while other text fields start from their value.
    #[test]
    fn model_editor_starts_empty_but_text_fields_prefill() {
        let mut m = state_with(vec![]);
        m.goto(MenuPage::Settings);

        m.selected = EDITABLE
            .iter()
            .position(|f| f.kind == FieldKind::Model)
            .unwrap();
        m.begin_edit();
        assert_eq!(
            m.editing.as_deref(),
            Some(""),
            "adding a model starts from a blank buffer"
        );

        m.goto(MenuPage::Settings);
        m.selected = EDITABLE
            .iter()
            .position(|f| f.kind == FieldKind::Text)
            .unwrap();
        m.begin_edit();
        assert!(
            m.editing.as_deref().is_some_and(|b| !b.is_empty()),
            "a plain text field prefills its current value for editing"
        );
    }

    /// Cycling a one-entry roster says so rather than silently doing nothing —
    /// a dead ←/→ reads as a bug.
    #[test]
    fn cycling_a_lone_model_explains_itself() {
        let mut m = state_with(vec![]);
        m.goto(MenuPage::Settings);
        m.selected = EDITABLE
            .iter()
            .position(|f| f.kind == FieldKind::Model)
            .unwrap();
        m.settings.models = vec![m.settings.model.clone()];

        m.cycle_current(1, Path::new("/nonexistent-project-dir"));
        assert!(
            m.status
                .as_deref()
                .is_some_and(|s| s.contains("only one saved model")),
            "expected an explanation, got {:?}",
            m.status
        );
    }

    /// `d` only means "remove a model" on the model row; on any other field it
    /// must not touch settings.
    #[test]
    fn remove_model_is_a_noop_on_other_fields() {
        let mut m = state_with(vec![]);
        m.goto(MenuPage::Settings);
        m.selected = EDITABLE
            .iter()
            .position(|f| f.kind == FieldKind::Number)
            .unwrap();

        m.remove_current_model(Path::new("/nonexistent-project-dir"));
        assert!(
            m.status.is_none(),
            "no action on a non-model field, got {:?}",
            m.status
        );
    }

    /// The root menu offers "Change API key" alongside Projects and Settings —
    /// it's the one setting that can't live in `settings.json`.
    #[test]
    fn root_menu_offers_change_api_key() {
        let m = state_with(vec![]);
        assert!(m.rows().contains(&Row::ChangeApiKey));
    }

    /// The API-key editor opens an empty, masked buffer (never prefilled with
    /// the current secret) and flags itself so `commit` routes to `~/.sc/key`.
    #[test]
    fn api_key_editor_opens_empty_and_masked() {
        let mut m = state_with(vec![]);
        m.begin_api_key_edit();
        assert_eq!(m.editing.as_deref(), Some(""));
        assert!(m.editing_api_key, "must be flagged so render masks it");
    }

    /// An empty Enter in the API-key editor cancels without touching the key
    /// file — clearing the key is not offered from the menu.
    #[test]
    fn api_key_empty_enter_cancels_without_clearing() {
        let mut m = state_with(vec![]);
        m.begin_api_key_edit();
        m.commit("", Path::new("/nonexistent-project-dir"));
        assert!(m.editing.is_none());
        assert!(!m.editing_api_key);
        assert_eq!(m.status.as_deref(), Some("unchanged"));
        assert!(
            m.pending_outcome.is_none(),
            "a cancel must not reload the agent"
        );
    }

    /// A bracketed paste lands in the open editor — the whole point of the
    /// API-key row, since a key is pasted and never typed.
    #[test]
    fn paste_fills_the_open_editor() {
        let mut m = state_with(vec![]);
        m.begin_api_key_edit();
        assert!(
            m.paste("sk-pasted-key"),
            "an open editor consumes the paste"
        );
        assert_eq!(m.editing.as_deref(), Some("sk-pasted-key"));
        assert!(m.status.is_none(), "a clean paste needs no remark");
    }

    /// A key copied from a browser or password manager usually carries a
    /// trailing newline; it must not survive into the value, and it must not
    /// reach the key handler as Enter.
    #[test]
    fn paste_strips_a_trailing_newline_and_takes_one_line() {
        let mut m = state_with(vec![]);
        m.begin_api_key_edit();
        m.paste("sk-pasted-key\n");
        assert_eq!(m.editing.as_deref(), Some("sk-pasted-key"));

        m.begin_api_key_edit();
        m.paste("sk-first\nsk-second\n");
        assert_eq!(m.editing.as_deref(), Some("sk-first"));
        assert!(
            m.status
                .as_deref()
                .is_some_and(|s| s.contains("first line")),
            "the dropped lines are called out, got {:?}",
            m.status
        );
    }

    /// With no editor open the menu declines the paste, so the caller can drop
    /// it instead of feeding the hidden composer behind the modal.
    #[test]
    fn paste_is_declined_when_no_editor_is_open() {
        let mut m = state_with(vec![]);
        assert!(!m.paste("some text"));
        assert!(m.editing.is_none());
        assert!(m.status.is_none());
    }

    #[test]
    fn ago_reads_coarsely() {
        let base = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        assert_eq!(ago(base, base), "just now");
        assert_eq!(ago(base, base + Duration::from_secs(120)), "2m ago");
        assert_eq!(ago(base, base + Duration::from_secs(7200)), "2h ago");
        assert_eq!(ago(base, base + Duration::from_secs(172_800)), "2d ago");
        // A file dated in the future (clock skew) must not panic.
        assert_eq!(ago(base + Duration::from_secs(60), base), "just now");
    }

    /// Build a menu without touching the real `~/.sc` — `MenuState::new` reads
    /// the disk, which a unit test must not depend on.
    fn state_with(sessions: Vec<SessionInfo>) -> MenuState {
        let mut m = MenuState {
            page: MenuPage::Root,
            selected: 0,
            projects: group_projects(sessions),
            settings: Settings::load(Path::new("/nonexistent-project-dir")),
            editing: None,
            editing_api_key: false,
            editing_connect: false,
            status: None,
            pending_outcome: None,
            api_key_source: String::new(),
            peers: Vec::new(),
        };
        m.resolve_api_key_source();
        m
    }

    #[test]
    fn session_page_lists_share_peers_and_add() {
        let mut m = state_with(vec![]);
        m.peers = vec![
            PeerEntry {
                name: "laptop".into(),
                target: "100.64.0.5:8790".into(),
            },
            PeerEntry {
                name: "desktop".into(),
                target: "100.64.0.9:8790#tok".into(),
            },
        ];
        m.goto(MenuPage::Session);
        let rows = m.rows();
        assert_eq!(rows.len(), 5, "share + two peers + add + connect: {rows:?}");
        assert!(matches!(rows[0], Row::Share));
        assert!(matches!(rows[1], Row::Peer(0)));
        assert!(matches!(rows[2], Row::Peer(1)));
        assert!(matches!(rows[3], Row::AddPeer));
        assert!(matches!(rows[4], Row::ConnectTo));
    }

    #[test]
    fn connect_input_sets_the_connect_flag() {
        let mut m = state_with(vec![]);
        m.goto(MenuPage::Session);
        m.begin_connect_input();
        assert!(m.editing_connect, "connect editor is flagged as a connect");
        assert_eq!(m.editing.as_deref(), Some(""));
    }

    #[test]
    fn parse_peer_entry_accepts_name_addr_and_bare_addr() {
        let p = parse_peer_entry("laptop 100.64.0.5:8790").unwrap();
        assert_eq!(p.name, "laptop");
        assert_eq!(p.target, "100.64.0.5:8790");

        // A bare address uses itself as the name.
        let p = parse_peer_entry("100.64.0.5:8790").unwrap();
        assert_eq!(p.name, "100.64.0.5:8790");
        assert_eq!(p.target, "100.64.0.5:8790");

        // `addr#token` keeps the token out of the display address.
        let p = parse_peer_entry("desk 100.64.0.9:8790#s3cret").unwrap();
        assert_eq!(p.addr(), "100.64.0.9:8790");
        assert_eq!(
            p.connect_parts(),
            ("100.64.0.9:8790".to_string(), Some("s3cret".to_string()))
        );

        assert!(parse_peer_entry("   ").is_none());
    }
}
