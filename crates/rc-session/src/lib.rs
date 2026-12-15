//! rc-session: transcript persistence (§9, M5).
//!
//! Append-only JSONL per session: one header line (session metadata) followed
//! by one line per [`Turn`]. The store flushes after every append so a crash
//! mid-conversation leaves a valid, replayable file — the worst case is a
//! truncated final line, where [`load`] stops replaying and reports what was
//! dropped. A failed append poisons the store: it never writes again through
//! that handle, so a later turn can't get concatenated onto a corrupt tail.
//!
//! ```text
//! {"type":"header","id":"…","cwd":"…","model":"…","mode":"default",…}
//! {"type":"user","content":"hi","ts":1000000}
//! {"type":"assistant","text":"hello",…}
//! {"type":"tool_result","call_id":"c1",…}
//! ```
//!
//! Session files live under a caller-chosen directory (e.g. `~/.sc/sessions/`);
//! this crate is I/O, not policy. M10 will layer CAS checkpoints and `/rewind`
//! on top — rewind restores only files the agent touched; Bash side effects
//! (build artifacts, clones) are outside the CAS and not rolled back.

use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};

#[cfg(unix)]
use std::os::fd::AsRawFd;

pub mod rewind;

use anyhow::{Context, Result};
use rc_core::{AgentMode, NoteKind, Session, Turn};
use serde::{Deserialize, Serialize};

/// The first line of a session file: enough to reconstruct a fresh [`Session`]
/// on `--resume`/`--continue`. The `mode` and `extra_dirs` are restored so a
/// resumed session picks up where it left off.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct SessionHeader {
    id: String,
    cwd: PathBuf,
    model: String,
    mode: AgentMode,
    #[serde(default)]
    extra_dirs: Vec<PathBuf>,
}

/// An append-only handle to a session's JSONL file. Flushes on every append
/// so a crash leaves a valid prefix (crash recovery, §9).
///
/// If any append fails, the store is **poisoned**: the file may now hold a
/// partial line, so every later `append_turn` through this handle errors
/// immediately instead of concatenating fresh JSON onto the corrupt tail.
pub struct SessionStore {
    writer: Option<Box<dyn Write + Send>>,
    path: PathBuf,
    /// Serialized header held until the first turn for a lazy fresh session.
    /// Resumed and eagerly-created stores have already written it.
    pending_header: Option<String>,
    /// Set by the first failed append; every later append fails fast with
    /// this reason rather than writing after a corrupt tail.
    poisoned: Option<String>,
}

impl SessionStore {
    fn serialized_header(session: &Session) -> Result<String> {
        let header = SessionHeader {
            id: session.id.clone(),
            cwd: session.cwd.clone(),
            model: session.model.clone(),
            mode: session.mode,
            extra_dirs: session.extra_dirs.clone(),
        };
        serde_json::to_string(&header).context("serializing session header")
    }

    /// Create (or overwrite) a session file at `path`, writing the header.
    /// The caller picks the path — typically `~/.sc/sessions/<id>.jsonl`.
    pub fn create(path: PathBuf, session: &Session) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating session dir {}", parent.display()))?;
        }
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&path)
            .with_context(|| format!("creating session file {}", path.display()))?;
        let mut writer = BufWriter::new(file);
        let line = Self::serialized_header(session)?;
        writeln!(writer, "{line}")?;
        writer.flush()?;
        Ok(Self {
            writer: Some(Box::new(writer)),
            path,
            pending_header: None,
            poisoned: None,
        })
    }

    /// Prepare a fresh session store without touching the filesystem. The
    /// header and first turn are created together on the first append, so
    /// opening and quitting the TUI leaves no header-only orphan.
    pub fn create_lazy(path: PathBuf, session: &Session) -> Result<Self> {
        Ok(Self {
            writer: None,
            path,
            pending_header: Some(Self::serialized_header(session)?),
            poisoned: None,
        })
    }

    /// Make sure a writer exists, opening the file (and writing the lazy
    /// header) on the first append of a lazy session.
    fn ensure_writer(&mut self) -> Result<()> {
        if self.writer.is_some() {
            return Ok(());
        }
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating session dir {}", parent.display()))?;
        }
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&self.path)
            .with_context(|| format!("creating session file {}", self.path.display()))?;
        let mut writer = BufWriter::new(file);
        let header = self
            .pending_header
            .take()
            .ok_or_else(|| anyhow::anyhow!("lazy session store is missing its pending header"))?;
        writeln!(writer, "{header}")?;
        self.writer = Some(Box::new(writer));
        Ok(())
    }

    /// Write one pre-serialized line and flush it.
    fn write_line(&mut self, line: &str) -> Result<()> {
        self.ensure_writer()?;
        let Some(writer) = self.writer.as_deref_mut() else {
            anyhow::bail!("session writer was not initialized");
        };
        writeln!(writer, "{line}").context("writing to session file")?;
        writer.flush().context("flushing session file")
    }

    /// Append a turn as one JSON line, then flush (crash recovery: the file is
    /// always a valid prefix up to the last completed turn).
    ///
    /// A failed append poisons the store: every later append through this
    /// handle errors immediately, so the next turn's JSON can never be glued
    /// onto a partial line left by the failed write.
    pub fn append_turn(&mut self, turn: &Turn) -> Result<()> {
        let line = serde_json::to_string(turn).context("serializing turn")?;
        if let Some(reason) = &self.poisoned {
            anyhow::bail!(
                "session store stopped persisting after an earlier write failure: {reason}"
            );
        }
        match self.write_line(&line) {
            Ok(()) => Ok(()),
            Err(error) => {
                // Best-effort recovery: terminate whatever partial bytes made
                // it out so a future appender (e.g. a resumed process) starts
                // on a fresh line rather than continuing the corrupt one.
                if let Some(writer) = self.writer.as_deref_mut() {
                    let _ = writer.write_all(b"\n");
                    let _ = writer.flush();
                }
                self.poisoned = Some(format!("append to {} failed", self.path.display()));
                Err(error)
            }
        }
    }

    /// The path this store writes to.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Test/injection seam: a store that writes through `writer` instead of the
    /// filesystem at `path`. Not part of the stable API — it exists so tests
    /// can simulate a failing disk without depending on platform quirks.
    #[doc(hidden)]
    pub fn from_writer(path: PathBuf, writer: impl Write + Send + 'static) -> Self {
        Self {
            writer: Some(Box::new(writer)),
            path,
            pending_header: None,
            poisoned: None,
        }
    }

    /// Take an exclusive advisory lock on an already-open session file, so a
    /// second process can't interleave appends with ours (the lock lives until
    /// the store — and so the file handle — is dropped). Contention fails with
    /// a clear error rather than a corrupt interleaved transcript.
    #[cfg(unix)]
    fn lock_exclusive(file: &File, path: &Path) -> Result<()> {
        // SAFETY: `flock` only touches this owned file descriptor.
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc != 0 {
            anyhow::bail!("session is open in another process: {}", path.display());
        }
        Ok(())
    }

    #[cfg(not(unix))]
    fn lock_exclusive(_file: &File, _path: &Path) -> Result<()> {
        // Windows build: std exposes no advisory file lock, and a lockfile
        // scheme needs stale-detection to be safe. Inter-process interleaving
        // remains possible there; the poisoning/recovery behavior in
        // `append_turn` still keeps a single handle's tail intact.
        // TODO: LockFileEx for first-party Windows builds.
        Ok(())
    }

    /// Open an existing session file in append mode (for `--resume`: keep the
    /// header and all prior turns, append new ones after). The file must already
    /// exist with a valid header — use [`SessionStore::create`] for a fresh
    /// session. Returns an error if the file is missing or empty, or if another
    /// process already holds the session open: interleaved appends from two
    /// processes would corrupt the transcript mid-file.
    pub fn open_append(path: PathBuf) -> Result<Self> {
        let file = OpenOptions::new()
            .create(false)
            .append(true)
            .open(&path)
            .with_context(|| format!("opening session file for append: {}", path.display()))?;
        Self::lock_exclusive(&file, &path)?;
        Ok(Self {
            writer: Some(Box::new(BufWriter::new(file))),
            path,
            pending_header: None,
            poisoned: None,
        })
    }
}

/// What a [`load_with_report`] recovered, including where replay stopped when
/// the file isn't intact.
#[derive(Debug)]
pub struct LoadReport {
    /// The replayed session (header plus every turn up to the stop point).
    pub session: Session,
    /// The 1-based line at which replay stopped: the first malformed line,
    /// or the first line that couldn't be read. `None` when the file was
    /// intact end to end.
    pub stopped_at_line: Option<usize>,
    /// How many lines were abandoned at/after [`LoadReport::stopped_at_line`]
    /// — treated as truncated, never replayed.
    pub dropped_lines: usize,
}

/// Load a session file: read the header and replay the turns into a
/// [`Session`]. Replay stops at the **first** malformed line: a crash or an
/// interleaved write means everything from there onward cannot be trusted —
/// skipping the bad line and continuing could pair a tool result with a call
/// that never ran, so the whole remainder is treated as truncated. Intact
/// callers learn what was dropped via `tracing::warn!`; programmatic callers
/// use [`load_with_report`].
pub fn load(path: &Path) -> Result<Session> {
    let report = load_with_report(path)?;
    if let Some(line) = report.stopped_at_line {
        tracing::warn!(
            "session {}: stopped replaying at line {line}; {} line(s) after the corruption were dropped",
            path.display(),
            report.dropped_lines
        );
    }
    Ok(report.session)
}

/// [`load`], but reporting where replay stopped and how much was dropped.
pub fn load_with_report(path: &Path) -> Result<LoadReport> {
    let file =
        File::open(path).with_context(|| format!("opening session file {}", path.display()))?;
    let reader = BufReader::new(file);
    let mut lines = reader.lines();

    let header_line = lines
        .next()
        .ok_or_else(|| anyhow::anyhow!("session file {} is empty", path.display()))??;
    let header: SessionHeader =
        serde_json::from_str(&header_line).context("parsing session header (first line)")?;

    let mut session = Session::new(header.id, header.cwd, header.model);
    session.mode = header.mode;
    session.extra_dirs = header.extra_dirs;

    // The header is line 1; the first turn line is line 2.
    let mut line_no = 1usize;
    let mut stopped_at_line = None;
    let mut dropped_lines = 0usize;
    for line in lines {
        line_no += 1;
        let line = match line {
            Ok(l) => l,
            Err(_) => {
                // A read error mid-file: this line is lost, and nothing
                // behind it can even be counted.
                if stopped_at_line.is_none() {
                    stopped_at_line = Some(line_no);
                }
                dropped_lines += 1;
                break;
            }
        };
        if stopped_at_line.is_some() {
            // Past the stop point the file is truncated: lines are counted
            // (so the user learns what was dropped) but never replayed.
            dropped_lines += 1;
            continue;
        }
        match serde_json::from_str::<Turn>(&line) {
            Ok(turn) => {
                if let Turn::SystemNote {
                    kind: NoteKind::ModeChange,
                    text,
                } = &turn
                {
                    if let Some(mode) = mode_from_note(text) {
                        session.mode = mode;
                    }
                }
                if let Turn::Assistant { usage, cost, .. } = &turn {
                    // Accumulate independently: a persisted turn may carry usage
                    // without cost (e.g. records written before cost accounting,
                    // or a `cost: None` placeholder), and the cost monoid's
                    // identity is `Cost::ZERO` — so a missing cost contributes
                    // nothing and must not suppress usage accumulation.
                    if let Some(usage) = usage {
                        session.total_usage.add(usage);
                    }
                    if let Some(cost) = cost {
                        session.total_cost.add(cost);
                    }
                }
                session.messages.push(turn);
            }
            Err(_) => {
                // First malformed line = the write interleaved or died here.
                // Everything after it is truncated, not skipped: replay must
                // stop so call/result pairing stays intact. The remaining
                // lines are still counted (below) so the user learns how much
                // was dropped.
                stopped_at_line = Some(line_no);
                dropped_lines += 1;
            }
        }
    }
    Ok(LoadReport {
        session,
        stopped_at_line,
        dropped_lines,
    })
}

/// Decode append-only mode metadata written after the immutable header.
fn mode_from_note(text: &str) -> Option<AgentMode> {
    match text {
        "default" => Some(AgentMode::Default),
        "accept_edits" | "acceptEdits" => Some(AgentMode::AcceptEdits),
        "plan" => Some(AgentMode::Plan),
        "ask" => Some(AgentMode::Ask),
        "auto" | "bypass_permissions" => Some(AgentMode::Auto),
        _ => None,
    }
}

/// A session file's metadata, for a picker UI (`/menu`): the header fields
/// plus a human label taken from the first user prompt.
///
/// Deliberately **does not** carry a turn count. Building this for every file
/// in the sessions directory has to stay cheap, and this project's whole point
/// is that a session may be enormous — counting turns would mean reading every
/// byte of every session just to draw a menu. Everything here comes from the
/// first few lines ([`HEAD_SCAN_LINES`]).
#[derive(Debug, Clone)]
pub struct SessionInfo {
    pub path: PathBuf,
    pub id: String,
    pub cwd: PathBuf,
    pub model: String,
    /// File mtime — "how recently was this worked on", for sorting/display.
    pub modified: std::time::SystemTime,
    /// The session's first user prompt, collapsed to a single line. `None` for
    /// a session whose opening turn isn't a user message (or is unreadable).
    pub first_prompt: Option<String>,
}

/// How many lines into a session file [`list`] looks for the first user turn.
/// The opening turn is line 1 in practice; this is a bound against a
/// pathological file, not a real search depth.
const HEAD_SCAN_LINES: usize = 32;

/// Every readable session in `dir`, newest first.
///
/// Header-only files are skipped for the same reason [`latest`] skips them: a
/// session that died at startup has nothing to resume, and showing it in a
/// picker is an invitation to resume nothing. Unparseable files are skipped
/// rather than failing the whole listing — one corrupt file must not take the
/// menu down.
pub fn list(dir: &Path) -> Vec<SessionInfo> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<SessionInfo> = entries
        .filter_map(|e| e.ok())
        .filter(|e| e.path().extension().is_some_and(|x| x == "jsonl"))
        .filter_map(|e| {
            let path = e.path();
            let modified = e.metadata().ok()?.modified().ok()?;
            read_info(&path, modified)
        })
        .collect();
    // Newest first: the session you want is nearly always the one you just left.
    out.sort_by_key(|a| std::cmp::Reverse(a.modified));
    out
}

/// Read one session's [`SessionInfo`] from its first few lines. `None` if the
/// header is missing/unparseable or the file holds no turns.
fn read_info(path: &Path, modified: std::time::SystemTime) -> Option<SessionInfo> {
    let file = File::open(path).ok()?;
    let mut lines = BufReader::new(file)
        .lines()
        .map_while(Result::ok)
        .filter(|l| !l.trim().is_empty());

    let header: SessionHeader = serde_json::from_str(&lines.next()?).ok()?;

    // The first user turn is the label. Taking it also proves the file has at
    // least one turn beyond the header (the `latest` "no orphans" rule).
    let mut first_prompt = None;
    let mut has_turn = false;
    for line in lines.take(HEAD_SCAN_LINES) {
        has_turn = true;
        if let Ok(Turn::User { content, .. }) = serde_json::from_str::<Turn>(&line) {
            first_prompt = Some(one_line(&content));
            break;
        }
    }
    if !has_turn {
        return None;
    }

    Some(SessionInfo {
        path: path.to_path_buf(),
        id: header.id,
        cwd: header.cwd,
        model: header.model,
        modified,
        first_prompt,
    })
}

/// Collapse a prompt to a single display line: newlines and runs of whitespace
/// become single spaces, so a pasted multi-line prompt can't break the menu's
/// row layout. Length is the caller's business (it knows the column width).
fn one_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Find the most recently modified `.jsonl` session file in `dir`, for
/// `--continue` (resume the last session). `None` if the dir is empty/absent.
///
/// Files holding only a header and no turns are skipped: a session that died
/// during startup (or one the user opened and immediately quit) has nothing to
/// resume, and picking it as "the last session" would silently strip the history
/// the user actually meant to continue.
pub fn latest(dir: &Path) -> Option<PathBuf> {
    let entries = std::fs::read_dir(dir).ok()?;
    entries
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let p = e.path();
            if p.extension().is_some_and(|x| x == "jsonl") {
                let m = e.metadata().ok()?;
                let mtime = m.modified().ok()?;
                Some((p, mtime))
            } else {
                None
            }
        })
        .filter(|(p, _)| has_turns(p))
        .max_by_key(|(_, m)| *m)
        .map(|(p, _)| p)
}

/// The `--continue` target: the newest session **of this directory** (codex
/// #50334). A globally-newest pick silently resumed an unrelated project's
/// conversation the moment two projects shared the session store.
pub struct LatestIn {
    pub path: PathBuf,
}

/// Find the most recently modified session whose recorded working directory is
/// the same project as `cwd` (newest first). Sessions from other projects are
/// skipped entirely; the caller's error message should say so.
pub fn latest_in_project(dir: &Path, cwd: &Path) -> Option<LatestIn> {
    let wanted = project_key(cwd);
    for info in list(dir) {
        if project_key(&info.cwd) == wanted {
            return Some(LatestIn { path: info.path });
        }
        // list() is newest-first: keep scanning for a same-project session.
    }
    None
}

/// Project-identity key for a session's cwd (opencode #52501): the canonicalized
/// path, ASCII case-folded on case-insensitive filesystems (macOS's default
/// APFS, Windows NTFS). `/Repo` and `/repo` are one project there, and both
/// spellings occur because shells and configs disagree about case.
pub fn project_key(cwd: &Path) -> PathBuf {
    let canon = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    {
        PathBuf::from(canon.to_string_lossy().to_ascii_lowercase())
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        canon
    }
}

/// Does this session file hold at least one turn line beyond the header? Cheap:
/// stops at the second line rather than parsing the file.
fn has_turns(path: &Path) -> bool {
    let Ok(file) = File::open(path) else {
        return false;
    };
    BufReader::new(file)
        .lines()
        .map_while(Result::ok)
        .filter(|l| !l.trim().is_empty())
        .nth(1)
        .is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rc_core::NoteKind;
    use rc_core::ToolCall;
    use rc_core::ToolResultBody;
    use std::time::{Duration, UNIX_EPOCH};
    use tempfile::tempdir;

    fn sample_session(dir: &Path) -> Session {
        let mut s = Session::new("test-id".into(), dir.to_path_buf(), "mock-model".into());
        s.mode = AgentMode::AcceptEdits;
        s.extra_dirs = vec![PathBuf::from("/tmp/extra")];
        s
    }

    fn sample_turns() -> Vec<Turn> {
        vec![
            Turn::User {
                content: "hello".into(),
                ts: UNIX_EPOCH + Duration::from_secs(1000),
                author: None,
            },
            Turn::Assistant {
                text: "hi there".into(),
                reasoning: None,
                calls: vec![ToolCall {
                    id: "c1".into(),
                    name: "Read".into(),
                    arguments: r#"{"file_path":"a"}"#.into(),
                }],
                usage: Some(rc_core::Usage {
                    prompt_tokens: 40,
                    completion_tokens: 3,
                    total_tokens: 43,
                    prompt_tokens_details: None,
                }),
                cost: None,
                trace: None,
            },
            Turn::ToolResult {
                call_id: "c1".into(),
                tool: "Read".into(),
                result: ToolResultBody::Ok {
                    content: "body".into(),
                    truncated: false,
                },
                duration: Duration::from_millis(42),
            },
            Turn::SystemNote {
                kind: NoteKind::Notice,
                text: "note".into(),
            },
        ]
    }

    #[test]
    fn round_trips_a_session() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("test-id.jsonl");
        let session = sample_session(dir.path());
        let turns = sample_turns();

        let mut store = SessionStore::create(path.clone(), &session).unwrap();
        for t in &turns {
            store.append_turn(t).unwrap();
        }
        drop(store);

        let loaded = load(&path).unwrap();
        assert_eq!(loaded.id, "test-id");
        assert_eq!(loaded.model, "mock-model");
        assert_eq!(loaded.cwd, dir.path());
        assert_eq!(loaded.mode, AgentMode::AcceptEdits);
        assert_eq!(loaded.extra_dirs, vec![PathBuf::from("/tmp/extra")]);
        assert_eq!(loaded.messages.len(), turns.len());
        assert_eq!(loaded.total_usage.prompt_tokens, 40);
        assert_eq!(loaded.total_usage.total_tokens, 43);
        // Spot-check a couple of turns survive structurally.
        assert!(
            matches!(&loaded.messages[0], Turn::User { content, .. } if content.as_ref() == "hello")
        );
        assert!(matches!(&loaded.messages[2], Turn::ToolResult { tool, .. } if tool == "Read"));
    }

    #[test]
    fn latest_mode_change_note_overrides_the_immutable_header() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("mode-resume.jsonl");
        let session = sample_session(dir.path());
        let mut store = SessionStore::create(path.clone(), &session).unwrap();
        store
            .append_turn(&Turn::SystemNote {
                kind: NoteKind::ModeChange,
                text: "plan".into(),
            })
            .unwrap();
        store
            .append_turn(&Turn::SystemNote {
                kind: NoteKind::ModeChange,
                text: "auto".into(),
            })
            .unwrap();
        drop(store);

        let loaded = load(&path).unwrap();
        assert_eq!(loaded.mode, AgentMode::Auto);
        assert_eq!(
            loaded.messages.len(),
            2,
            "metadata remains append-only history"
        );
    }

    #[test]
    fn crash_recovery_stops_at_truncated_trailing_line() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("crash.jsonl");
        let session = sample_session(dir.path());
        let turns = sample_turns();

        let mut store = SessionStore::create(path.clone(), &session).unwrap();
        for t in &turns {
            store.append_turn(t).unwrap();
        }
        drop(store);

        // Simulate a crash mid-write: append a partial/garbled line (not
        // truncate-and-write — that would erase the good turns).
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        f.write_all(b"{\"type\":\"user\",\"content\":\"par")
            .unwrap();
        f.flush().unwrap();
        drop(f);

        let report = load_with_report(&path).unwrap();
        // The 4 well-formed turns are recovered; replay stopped at the
        // truncated 5th (line 6 = header + 4 turns + the partial line).
        assert_eq!(report.session.messages.len(), turns.len());
        assert_eq!(report.stopped_at_line, Some(6));
        assert_eq!(report.dropped_lines, 1);

        let loaded = load(&path).unwrap();
        assert_eq!(loaded.messages.len(), turns.len());
    }

    #[test]
    fn mid_file_corruption_truncates_replay_and_keeps_call_pairing() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("mid.jsonl");
        let session = sample_session(dir.path());
        let turns = sample_turns();

        // User + Assistant(calls Read) are intact; then a corrupt line; then
        // the tool result and a later note.
        let mut store = SessionStore::create(path.clone(), &session).unwrap();
        store.append_turn(&turns[0]).unwrap();
        store.append_turn(&turns[1]).unwrap();
        drop(store);
        {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .unwrap();
            writeln!(f, "{{\"type\":\"user\",\"content\":\"corrupt").unwrap();
            f.flush().unwrap();
            drop(f);
        }
        let mut store = SessionStore::open_append(path.clone()).unwrap();
        store.append_turn(&turns[2]).unwrap();
        store.append_turn(&turns[3]).unwrap();
        drop(store);

        // Replay must stop at the corrupt line: the ToolResult behind it is
        // abandoned rather than replayed against a call whose assistant turn
        // is itself fine — the file is simply treated as truncated there.
        let report = load_with_report(&path).unwrap();
        assert_eq!(report.session.messages.len(), 2);
        assert!(
            matches!(&report.session.messages[1], Turn::Assistant { calls, .. } if calls.len() == 1)
        );
        assert!(
            !report
                .session
                .messages
                .iter()
                .any(|t| matches!(t, Turn::ToolResult { .. })),
            "no orphaned tool result may be replayed past the corruption"
        );
        assert_eq!(report.stopped_at_line, Some(4));
        assert_eq!(report.dropped_lines, 3); // the corrupt line + 2 valid ones behind it

        let loaded = load(&path).unwrap();
        assert_eq!(loaded.messages.len(), 2);
    }

    /// Write a session file with a header and, optionally, one turn.
    fn write_session_file(dir: &Path, name: &str, with_turn: bool) -> PathBuf {
        let path = dir.join(name);
        let session = sample_session(dir);
        let mut store = SessionStore::create(path.clone(), &session).unwrap();
        if with_turn {
            store.append_turn(&sample_turns()[0]).unwrap();
        }
        path
    }

    #[test]
    fn latest_finds_newest_jsonl() {
        let dir = tempdir().unwrap();
        // No sessions yet.
        assert!(latest(dir.path()).is_none());

        write_session_file(dir.path(), "old.jsonl", true);

        // Ensure a measurable mtime gap.
        std::thread::sleep(Duration::from_millis(50));
        write_session_file(dir.path(), "new.jsonl", true);

        let found = latest(dir.path()).unwrap();
        assert_eq!(found.file_name().unwrap(), "new.jsonl");
    }

    /// A header-only file is an aborted session — startup failed, or the user
    /// quit before saying anything. `--continue` must skip it and resume the
    /// newest session that actually has history, not silently start blank.
    #[test]
    fn latest_skips_turnless_orphan_files() {
        let dir = tempdir().unwrap();
        write_session_file(dir.path(), "real.jsonl", true);

        std::thread::sleep(Duration::from_millis(50));
        write_session_file(dir.path(), "orphan.jsonl", false);

        let found = latest(dir.path()).expect("the real session is still found");
        assert_eq!(
            found.file_name().unwrap(),
            "real.jsonl",
            "the newer header-only orphan must not win"
        );
    }

    #[test]
    fn latest_is_none_when_every_file_is_an_orphan() {
        let dir = tempdir().unwrap();
        write_session_file(dir.path(), "a.jsonl", false);
        write_session_file(dir.path(), "b.jsonl", false);
        assert!(latest(dir.path()).is_none(), "nothing resumable here");
    }

    #[test]
    fn create_makes_parent_dirs() {
        let dir = tempdir().unwrap();
        let nested = dir.path().join("a/b/c/session.jsonl");
        let session = sample_session(dir.path());
        let store = SessionStore::create(nested.clone(), &session).unwrap();
        assert!(nested.exists());
        assert_eq!(store.path(), nested);
    }

    #[test]
    fn lazy_store_creates_nothing_until_first_turn() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("nested/lazy.jsonl");
        let session = Session::new("lazy".into(), dir.path().to_path_buf(), "model".into());
        let mut store = SessionStore::create_lazy(path.clone(), &session).unwrap();

        assert!(!path.exists(), "a turnless session must not create a file");
        store
            .append_turn(&Turn::User {
                content: "hello".into(),
                ts: std::time::SystemTime::now(),
                author: None,
            })
            .unwrap();

        assert!(path.exists());
        let loaded = load(&path).unwrap();
        assert_eq!(loaded.id, "lazy");
        assert!(matches!(
            loaded.messages.as_slice(),
            [Turn::User { content, .. }] if content.as_ref() == "hello"
        ));
    }

    #[test]
    fn open_append_keeps_prior_turns_and_adds_new_ones() {
        // A resumed session: write a header + some turns with `create`, drop the
        // store, re-open with `open_append`, add more turns, and confirm `load`
        // sees both batches in order (no truncation, no rewrite).
        let dir = tempdir().unwrap();
        let path = dir.path().join("resume.jsonl");
        let session = sample_session(dir.path());
        let turns = sample_turns();

        let mut store = SessionStore::create(path.clone(), &session).unwrap();
        for t in &turns {
            store.append_turn(t).unwrap();
        }
        drop(store);

        // Re-open in append mode and add one more user turn.
        let mut store = SessionStore::open_append(path.clone()).unwrap();
        store
            .append_turn(&Turn::User {
                content: "after resume".into(),
                ts: UNIX_EPOCH + Duration::from_secs(2000),
                author: None,
            })
            .unwrap();
        drop(store);

        let loaded = load(&path).unwrap();
        assert_eq!(loaded.messages.len(), turns.len() + 1);
        assert!(
            matches!(loaded.messages.last(), Some(Turn::User { content, .. }) if content.as_ref() == "after resume")
        );
    }

    #[test]
    fn open_append_errors_on_missing_file() {
        let dir = tempdir().unwrap();
        let missing = dir.path().join("nope.jsonl");
        assert!(SessionStore::open_append(missing).is_err());
    }

    /// Codex #50334: `--continue` must scope to the current directory's
    /// project — a newer session from another project is never the pick.
    #[test]
    fn latest_in_project_scopes_to_the_current_directory() {
        let dir = tempdir().unwrap();
        let repo_a = dir.path().join("repo-a");
        let repo_b = dir.path().join("repo-b");
        std::fs::create_dir_all(&repo_a).unwrap();
        std::fs::create_dir_all(&repo_b).unwrap();
        let sessions = dir.path().join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();

        // An older session in repo-a, then a newer one in repo-b.
        write_session(&sessions, "in-a-1", &repo_a, "older prompt");
        std::thread::sleep(std::time::Duration::from_millis(20));
        write_session(&sessions, "in-b-1", &repo_b, "newer prompt");

        // `--continue` from repo-a picks repo-a's session, never repo-b's
        // newer one.
        let pick = latest_in_project(&sessions, &repo_a).expect("repo-a has a session");
        assert!(pick.path.ends_with("in-a-1.jsonl"), "{:?}", pick.path);
        let pick_b = latest_in_project(&sessions, &repo_b).expect("repo-b has a session");
        assert!(pick_b.path.ends_with("in-b-1.jsonl"), "{:?}", pick_b.path);
        // A directory with no sessions at all yields None.
        let empty = dir.path().join("empty-sessions");
        std::fs::create_dir_all(&empty).unwrap();
        assert!(latest_in_project(&empty, &repo_a).is_none());
    }

    /// opencode #52501: project identity folds case on case-insensitive
    /// filesystems (macOS default APFS, Windows NTFS), stays exact on Linux.
    #[test]
    fn project_key_folds_case_on_case_insensitive_filesystems() {
        let upper = PathBuf::from("/Definitely/A/Repo");
        let lower = PathBuf::from("/definitely/a/repo");
        if cfg!(any(target_os = "macos", target_os = "windows")) {
            assert_eq!(project_key(&upper), project_key(&lower));
        } else {
            assert_ne!(project_key(&upper), project_key(&lower));
        }
    }

    #[test]
    #[cfg(unix)]
    fn open_append_refuses_a_second_concurrent_handle() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("locked.jsonl");
        let session = sample_session(dir.path());
        let mut store = SessionStore::create(path.clone(), &session).unwrap();
        store.append_turn(&sample_turns()[0]).unwrap();
        drop(store);

        let first = SessionStore::open_append(path.clone()).unwrap();
        let error = match SessionStore::open_append(path.clone()) {
            Err(error) => error,
            Ok(_) => panic!("a second concurrent opener must be refused"),
        };
        assert!(error.to_string().contains("another process"), "{error}");

        drop(first);
        let _ =
            SessionStore::open_append(path).expect("the lock is released when the holder drops");
    }

    /// A disk that accepts the line itself but fails on the newline — a
    /// partial line is on "disk" with no way to terminate it.
    struct FlakyDiskWriter {
        bytes: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
        writes_left: usize,
    }

    impl std::io::Write for FlakyDiskWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            if self.writes_left == 0 {
                return Err(std::io::Error::other("disk gone"));
            }
            self.writes_left -= 1;
            self.bytes.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_failed_append_poisons_the_store_and_never_glues_new_lines() {
        let dir = tempdir().unwrap();
        let bytes = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut store = SessionStore::from_writer(
            dir.path().join("poison.jsonl"),
            FlakyDiskWriter {
                bytes: bytes.clone(),
                writes_left: 1, // the JSON makes it out; the newline doesn't
            },
        );

        let turn = sample_turns()[0].clone();
        store
            .append_turn(&turn)
            .expect_err("the failing newline write must surface");

        // Every later append fails fast — the store never writes again, so
        // the next turn's JSON can't be concatenated onto the corrupt tail.
        store.append_turn(&turn).unwrap_err();
        store.append_turn(&sample_turns()[3]).unwrap_err();
        let error = store.append_turn(&sample_turns()[3]).unwrap_err();
        assert!(
            error.to_string().contains("stopped persisting"),
            "the error must say the store gave up: {error}"
        );

        // Exactly the one partial (newline-less) line ever reached the disk.
        let written = String::from_utf8(bytes.lock().unwrap().clone()).unwrap();
        assert_eq!(written, serde_json::to_string(&turn).unwrap());
        assert!(
            !written.ends_with('\n'),
            "the corrupt tail was never terminated or extended"
        );
    }

    /// Write a session file with `id`/`cwd` and one user turn, for the
    /// `list`/project-grouping tests.
    fn write_session(dir: &Path, id: &str, cwd: &Path, prompt: &str) -> PathBuf {
        let path = dir.join(format!("{id}.jsonl"));
        let mut session = Session::new(id.into(), cwd.to_path_buf(), "mock-model".into());
        session.mode = AgentMode::Default;
        let mut store = SessionStore::create(path.clone(), &session).unwrap();
        store
            .append_turn(&Turn::User {
                content: prompt.into(),
                ts: UNIX_EPOCH + Duration::from_secs(1000),
                author: None,
            })
            .unwrap();
        path
    }

    /// `list` reports each session's header plus a first-prompt label, which is
    /// what the `/menu` picker shows for a row.
    #[test]
    fn list_reports_header_and_first_prompt() {
        let dir = tempdir().unwrap();
        let proj = PathBuf::from("/tmp/project-a");
        write_session(dir.path(), "s1", &proj, "add a rotating logo");

        let infos = list(dir.path());
        assert_eq!(infos.len(), 1, "one session: {infos:?}");
        assert_eq!(infos[0].id, "s1");
        assert_eq!(infos[0].cwd, proj);
        assert_eq!(
            infos[0].first_prompt.as_deref(),
            Some("add a rotating logo")
        );
    }

    /// A multi-line prompt collapses to one display line — a pasted block must
    /// not break the picker's row layout.
    #[test]
    fn list_collapses_a_multiline_prompt_to_one_line() {
        let dir = tempdir().unwrap();
        write_session(
            dir.path(),
            "s1",
            Path::new("/tmp/p"),
            "first line\n\nsecond   line",
        );

        let infos = list(dir.path());
        assert_eq!(
            infos[0].first_prompt.as_deref(),
            Some("first line second line")
        );
    }

    /// Header-only sessions (died at startup) are skipped, exactly as `latest`
    /// skips them — offering one in a picker resumes nothing.
    #[test]
    fn list_skips_sessions_with_no_turns() {
        let dir = tempdir().unwrap();
        let session = sample_session(dir.path());
        SessionStore::create(dir.path().join("orphan.jsonl"), &session).unwrap();
        write_session(dir.path(), "real", Path::new("/tmp/p"), "hi");

        let infos = list(dir.path());
        assert_eq!(infos.len(), 1, "only the session with turns: {infos:?}");
        assert_eq!(infos[0].id, "real");
    }

    /// One corrupt file must not take the whole listing down — the menu still
    /// shows every session it can read.
    #[test]
    fn list_skips_unreadable_files_without_failing() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("garbage.jsonl"), "not json\nnor this\n").unwrap();
        write_session(dir.path(), "good", Path::new("/tmp/p"), "hi");

        let infos = list(dir.path());
        assert_eq!(infos.len(), 1, "the readable one survives: {infos:?}");
        assert_eq!(infos[0].id, "good");
    }

    /// An absent sessions directory lists empty rather than erroring — a
    /// first run has no `~/.sc/sessions` yet and must still open the menu.
    #[test]
    fn list_of_a_missing_dir_is_empty() {
        let dir = tempdir().unwrap();
        assert!(list(&dir.path().join("nope")).is_empty());
    }
}
