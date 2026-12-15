//! rc-ctx: context assembly, memory files, compaction (§8).
//!
//! M6 implements the §4.6 system prompt and the §8 context window:
//!
//! - **System prompt**: identity + an environment block (cwd, platform, date,
//!   git branch) + a hierarchical memory chain (`AGENTS.md`, `.sc/AGENTS.md`,
//!   `~/.sc/AGENTS.md`), assembled in precedence order. The caller passes the
//!   result to [`rc_core::project_with`].
//! - **`@file` mention expansion**: `@path` tokens in a user turn are inlined
//!   as fenced file blocks before the turn is projected, so the model sees the
//!   file's contents without a `Read` round-trip (§8.3).
//! - **Cache-stable tool-output projection** (§8.5): a configurable per-result
//!   cap bounds giant results from the first request that contains them. Older
//!   results are never rewritten in response to a later edit/read, preserving
//!   the provider's reusable prompt prefix.
//!
//! `Turn` remains the source of truth; this crate only reads it and produces
//! the wire form for the next request. It never mutates session state.

use rc_core::Turn;
use rc_proto::WireMessage;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Per-item context caps, in bytes. **`0` means unlimited** — and unlimited is
/// what Subconscious Code ships ([`Caps::unlimited`], the [`Default`]).
///
/// The truncation paths below stay in place behind the `0` check so a caller on
/// a small-context model can dial them back in, and so the §8.5 microcompaction
/// seam remains available for future strategies. Nothing here shrinks what the
/// model sees unless a cap is explicitly configured.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Caps {
    /// Bytes of an inlined `@file` mention (§8.3). 0 = inline the whole file.
    pub inline_file: usize,
    /// Bytes of a tool-result body kept in the conversation (§8.5). 0 = all.
    pub tool_result: usize,
}

impl Caps {
    /// No truncation at all — the shipped default.
    pub const fn unlimited() -> Self {
        Self {
            inline_file: 0,
            tool_result: 0,
        }
    }

    /// The historical M6 caps (8 KB mentions, 16 KB tool results). Kept as a
    /// named preset for small-context models and for the regression tests that
    /// pin the truncation behaviour.
    pub const fn bounded() -> Self {
        Self {
            inline_file: 8 * 1024,
            tool_result: 16 * 1024,
        }
    }
}

impl Default for Caps {
    fn default() -> Self {
        Self::unlimited()
    }
}

/// Would a body of `len` bytes exceed `cap`? Always `false` for `cap == 0`.
fn over(cap: usize, len: usize) -> bool {
    cap != 0 && len > cap
}

/// The assembled environment block + memory chain + identity for the §4.6
/// system prompt. Construct one per request from the session's cwd and the
/// caller's platform/date facts, then call [`ContextAssembler::assemble`] to
/// project the full message list.
#[derive(Debug, Clone)]
pub struct Environment {
    /// The session working directory, rendered as an absolute path.
    pub cwd: PathBuf,
    /// `uname -s`-style platform string ("macOS", "Linux", "Windows").
    pub platform: String,
    /// Today's date, as the model should see it (e.g. "Monday Jul 28, 2026").
    pub date: String,
    /// The current git branch, if the cwd is a repo. `None` outside a repo.
    pub git_branch: Option<String>,
}

impl Environment {
    /// Detect the environment from `cwd`, using `std::env::consts` for the
    /// platform and `date` for today. The git branch is read best-effort from
    /// `HEAD` and is `None` if the cwd isn't a repo (no panic on IO failure).
    pub fn detect(cwd: &Path, date: String) -> Self {
        let platform = match std::env::consts::OS {
            "macos" => "macOS".to_string(),
            "linux" => "Linux".to_string(),
            "windows" => "Windows".to_string(),
            other => other.to_string(),
        };
        let git_branch = read_git_branch(cwd);
        Self {
            cwd: cwd.to_path_buf(),
            platform,
            date,
            git_branch,
        }
    }

    /// Convenience: detect the environment from `cwd` with today's date
    /// computed in "Weekday Mon D, YYYY" form (no chrono). This is the
    /// constructor the CLI uses; tests that want a fixed date use [`Self::detect`].
    pub fn from_cwd(cwd: &Path) -> Self {
        Self::detect(cwd, today_string())
    }

    /// Render the environment block as it appears in the system prompt (§4.6).
    pub fn render_block(&self) -> String {
        let mut s = String::new();
        s.push_str("# Environment\n\n");
        s.push_str(&format!("- Working directory: {}\n", self.cwd.display()));
        s.push_str(&format!("- Platform: {}\n", self.platform));
        s.push_str(&format!("- Date: {}\n", self.date));
        if let Some(branch) = &self.git_branch {
            s.push_str(&format!("- Git branch: {branch}\n"));
        }
        s
    }
}

/// Best-effort `git rev-parse --abbrev-ref HEAD` without shelling out: read the
/// `HEAD` ref file and resolve a branch name. `None` on any IO error or a
/// detached HEAD (a raw sha, not a `ref: refs/heads/…` pointer).
fn read_git_branch(cwd: &Path) -> Option<String> {
    let head = std::fs::read_to_string(cwd.join(".git").join("HEAD")).ok()?;
    let line = head.trim();
    line.strip_prefix("ref: refs/heads/")
        .map(|name| name.to_string())
}

/// Today's date as "Weekday Mon D, YYYY" (UTC), e.g. "Monday Jul 28, 2026".
/// Delegates to the shared `rc_tokenize::time` helper (the algorithm lived here
/// and in `rc-cli` before — consolidated behind one implementation).
fn today_string() -> String {
    rc_tokenize::time::today_string()
}

/// A hierarchical memory file (§8.2): its path (relative to the precedence
/// root it was found at) and contents. The caller discovers the chain in
/// precedence order; `Memory::load_chain` returns them lowest-precedence first
/// so the system prompt concatenates them in order.
#[derive(Debug, Clone)]
pub struct Memory {
    pub path: String,
    pub contents: String,
}

impl Memory {
    /// Load the `AGENTS.md` memory chain for `cwd` in precedence order
    /// (lowest first): `~/.sc/AGENTS.md` (user global) → `<cwd>/.sc/AGENTS.md`
    /// (project) → `<cwd>/AGENTS.md` (repo root). Missing files are skipped.
    /// Later (higher-precedence) files override earlier ones in the prompt.
    pub fn load_chain(cwd: &Path) -> Vec<Memory> {
        let mut chain = Vec::new();
        #[cfg(not(windows))]
        if let Some(home) = std::env::var_os("HOME") {
            let p = Path::new(&home).join(".sc").join("AGENTS.md");
            if let Some(m) = load_memory(&p, "~/.sc/AGENTS.md") {
                chain.push(m);
            }
        }
        #[cfg(windows)]
        if let Some(dir) = rc_config::user_dir() {
            if let Some(m) = load_memory(&dir.join("AGENTS.md"), "~/.sc/AGENTS.md") {
                chain.push(m);
            }
        }
        let p = cwd.join(".sc").join("AGENTS.md");
        if let Some(m) = load_memory(&p, ".sc/AGENTS.md") {
            chain.push(m);
        }
        let p = cwd.join("AGENTS.md");
        if let Some(m) = load_memory(&p, "AGENTS.md") {
            chain.push(m);
        }
        chain
    }
}

fn load_memory(path: &Path, label: &str) -> Option<Memory> {
    let contents = std::fs::read_to_string(path).ok()?;
    if contents.trim().is_empty() {
        return None;
    }
    Some(Memory {
        path: label.to_string(),
        contents,
    })
}

/// The identity line that opens the §4.6 system prompt.
const IDENTITY: &str =
    "You are `marathon` (Subconscious Code), a terminal agent that helps with software engineering \
tasks in the user's repository. Use the provided tools to inspect and edit files. Be concise and \
direct. When you have enough information, answer in plain text.";

/// The agent's tool-use posture, appended after the environment/memory block.
const POSTURE: &str = "# Instructions\n\nRead files before editing them. Prefer the smallest \
change that solves the problem. Minimize model round trips: use one comprehensive read-only call \
instead of sequential discovery when possible. Before recursively inventorying a working directory \
that is not itself a repository, list its direct children and identify the intended project. For \
folder inventories or ‘everything in this folder’, call `List` once on that specific folder with \
`recursive: true` instead of probing with repeated `ls`, `find`, or `Glob` calls. If that inventory \
needs descriptions from file contents, follow it with exactly \
one `ReadMany` call containing every relevant text file, then answer; do not read those files one at \
a time. Use `Grep`/`GrepMany` for content searches and `Glob` for file patterns instead of shelling \
out to `grep`, `rg`, or `find`; these tools preserve workspace scoping and return structured \
results. When several independent searches are known, use one `GrepMany` call. For other independent \
reads, use one `ReadMany` call or issue them together in one parallel tool batch. Spend at most three \
consecutive tool rounds investigating before consolidating what is \
known, listing every remaining unknown, and fetching those unknowns together. Before emitting any \
read-only call, collect every independent path or query already known \
and include all of those calls in the same assistant response; do not narrate and then emit only the \
first one. For a short factual question, perform at least one cheap grounded inspection before \
answering unless the existing conversation or tool output already establishes the answer; label \
remaining uncertainty explicitly instead of substituting a shallow guess. For a long generated \
document, create it in bounded `Append` chunks and use each \
reported `new_size` as the next `expected_size`; do not attempt one completion-sized `Write`. \
Independent `Write`, `Append`, or `Edit` calls may also share a response. The runtime runs safe reads \
concurrently and serializes file edits in model order. Never batch calls when a later call depends on \
an earlier call's result. While editing, run the narrowest relevant test or check. Run the full \
workspace test suite once, at the end; rerun it only if that final run fails and you have applied a \
fix. Do not repeat an unchanged passing test command. For implementation tasks, do not declare \
completion merely because a narrow or self-authored test passes. Before the final answer, inspect \
the final diff, map every acceptance requirement to the implementation, and run the broadest \
relevant verification available after the last edit. If part of the requested verification cannot \
run, perform a static review of that behavior and state the limitation. When you have enough \
information to answer and this completion audit is satisfied, \
stop calling tools and answer in plain text. Keep private reasoning proportional to the task; once \
the next observable action is known, call the tool or answer instead of spending the completion \
budget rehearsing it.";

/// Assemble the §4.6 system prompt: identity → environment block → memory
/// chain → posture. This is what `ContextAssembler` hands to
/// [`rc_core::project_with`].
pub fn build_system_prompt(env: &Environment, memories: &[Memory]) -> String {
    let mut s = String::new();
    s.push_str(IDENTITY);
    s.push_str("\n\n");
    s.push_str(&env.render_block());
    if !memories.is_empty() {
        s.push('\n');
        s.push_str("# Memory\n\n");
        for m in memories {
            s.push_str(&format!("## {}\n\n{}\n\n", m.path, m.contents.trim()));
        }
    }
    s.push_str(POSTURE);
    s
}

/// The context assembler: turns a session + environment into the wire messages
/// for the next request. Owns the §4.6 system prompt and the `@file` mention
/// expansion. Cheap to construct; stateless aside from the environment it's
/// given. Use a fresh one per request (the environment/date may change).
#[derive(Debug, Clone)]
pub struct ContextAssembler {
    env: Environment,
    system_prompt: String,
    caps: Caps,
}

impl ContextAssembler {
    /// Build an assembler for `env`, loading the `AGENTS.md` memory chain from
    /// `env.cwd`. The system prompt is computed once and reused across
    /// [`Self::assemble`] calls for this environment. Caps default to
    /// [`Caps::unlimited`]; use [`Self::with_caps`] to bound them.
    pub fn new(env: Environment) -> Self {
        let memories = Memory::load_chain(&env.cwd);
        let system_prompt = build_system_prompt(&env, &memories);
        Self {
            env,
            system_prompt,
            caps: Caps::unlimited(),
        }
    }

    /// Build an assembler with an explicit system prompt (e.g. for tests, or a
    /// caller that assembles its own memory chain). The environment is still
    /// carried for mention-expansion root resolution.
    pub fn with_system_prompt(env: Environment, system_prompt: String) -> Self {
        Self {
            env,
            system_prompt,
            caps: Caps::unlimited(),
        }
    }

    /// Set the per-item truncation caps. `0` in any field means unlimited.
    pub fn with_caps(mut self, caps: Caps) -> Self {
        self.caps = caps;
        self
    }

    /// The caps in force.
    pub fn caps(&self) -> Caps {
        self.caps
    }

    /// The environment this assembler was built from.
    pub fn environment(&self) -> &Environment {
        &self.env
    }

    /// The assembled §4.6 system prompt.
    pub fn system_prompt(&self) -> &str {
        &self.system_prompt
    }

    /// Assemble the full wire message list for the next request (§4.1 + §4.6):
    /// expand `@file` mentions in **every** user turn (uniformly — a pure
    /// per-turn projection, so an older turn's wire bytes never change when a
    /// new turn is appended), apply the stable per-result projection cap,
    /// then project with this assembler's system prompt.
    ///
    /// `turns` is the session's turn list.
    pub fn assemble(&self, turns: &[Turn]) -> Vec<WireMessage> {
        let prepared = prepare_turns(turns, &self.env.cwd, self.caps);
        rc_core::project_with(&prepared, &self.system_prompt)
    }
}

impl rc_core::ContextAssembler for ContextAssembler {
    fn assemble(&self, turns: &[Turn]) -> Vec<WireMessage> {
        ContextAssembler::assemble(self, turns)
    }

    fn system_prompt(&self) -> Option<&str> {
        Some(&self.system_prompt)
    }

    /// Content-addressed multiset key of the assembled context (abelian-group
    /// hash, order-independent). Each wire message is canonicalized to
    /// byte-stable form, hashed to a block, and folded into the multiset. The
    /// seam for the content-addressed context protocol + O(1) eviction.
    fn context_key(&self, turns: &[Turn]) -> Option<rc_algebra::multiset::ContextKey> {
        let msgs = ContextAssembler::assemble(self, turns);
        let mut set = rc_algebra::multiset::ContextSet::new();
        for m in &msgs {
            if let Ok(bytes) = rc_proto::canonical::to_bytes(m) {
                set.add(&bytes);
            }
        }
        Some(set.context_key())
    }

    /// Non-commutative prefix fingerprint of the assembled message sequence
    /// (polynomial hash with positional weighting). The KV-cache-state key:
    /// `[A, B]` and `[B, A]` deliberately diverge, opposite to
    /// [`context_key`](Self::context_key).
    fn prefix_fingerprint(&self, turns: &[Turn]) -> Option<rc_algebra::seqhash::PrefixFingerprint> {
        let msgs = ContextAssembler::assemble(self, turns);
        let blocks: Vec<rc_algebra::multiset::BlockId> = msgs
            .iter()
            .filter_map(|m| rc_proto::canonical::to_bytes(m).ok())
            .map(|b| rc_algebra::multiset::BlockId::from_bytes(&b))
            .collect();
        Some(rc_algebra::seqhash::PrefixFingerprint::from_blocks(&blocks))
    }
}

/// Produce a model-facing turn list with **every** user turn's `@file` mentions
/// expanded and oversized tool results capped. The source session is never
/// mutated; both transforms are pure per-turn functions that never depend on
/// which turns come after them, so appending a new user turn cannot rewrite
/// the wire bytes of an older one — the provider prefix-cache invariant.
///
/// The review found the previous shape: expansion was a *moving window* that
/// only touched the turns from the last `Turn::User` onward, so each new user
/// turn silently reverted the previously-expanded turn to bare `@token` bytes
/// (the file contents vanished from the request and the older message's wire
/// bytes changed between requests). Uniform expansion fixes both.
///
/// One honest caveat, deliberate: expansion re-reads mentioned files at
/// projection time, so a later *file edit* (not a turn append) does change the
/// wire bytes of an older turn that mentions it. Re-expanding uniformly keeps
/// appends stable without persisting file snapshots into the session; the
/// tool-result cap shares the same per-turn purity.
fn prepare_turns(turns: &[Turn], root: &Path, caps: Caps) -> Vec<Turn> {
    let mut out: Vec<Turn> = Vec::with_capacity(turns.len());
    for turn in turns {
        match turn {
            Turn::User {
                content,
                ts,
                author,
            } => {
                let expanded = expand_mentions(content, root, caps.inline_file);
                out.push(Turn::User {
                    content: Arc::from(expanded),
                    ts: *ts,
                    author: author.clone(),
                });
            }
            other => out.push(other.clone()),
        }
    }
    truncate_tool_results(&out, caps.tool_result)
}

/// Expand `@path` mentions in `text` into fenced file blocks (§8.3). A mention
/// is a whitespace-delimited token starting with `@` whose remainder is a
/// relative path under `root`. Unreadable or missing files are replaced with a
/// sentinel note; paths outside `root` are left as-is (never read outside the
/// workspace). Files over [`INLINE_FILE_CAP`] bytes are head-truncated with a
/// sentinel. The original `@token` is preserved in the output so the model can
/// reference it.
fn expand_mentions(text: &str, root: &Path, cap: usize) -> String {
    if !text.contains('@') {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    for line in text.split_inclusive('\n') {
        let (body, newline) = match line.strip_suffix('\n') {
            Some(b) => (b, "\n"),
            None => (line, ""),
        };
        out.push_str(&expand_line_mentions(body, root, cap));
        out.push_str(newline);
    }
    out
}

/// Expand mentions in a single line (no trailing newline).
fn expand_line_mentions(line: &str, root: &Path, cap: usize) -> String {
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(at) = rest.find('@') {
        // Only treat `@` as a trigger when it is not glued to a word *before*
        // it: the preceding character may be any whitespace (tab, line start,
        // NBSP, …) or punctuation like `(`/`-`, but an alphanumeric means this
        // is mid-word — `me@host.com` is an email, not a mention. The old
        // check only accepted start-of-string or a literal space, so
        // `\t@file`, `(@file`, and `-@file` were silently never expanded.
        let begins_token = at == 0 || {
            let prev = rest[..at]
                .chars()
                .next_back()
                .expect("at > 0 implies a char before");
            !prev.is_alphanumeric()
        };
        out.push_str(&rest[..at + 1]);
        let after = &rest[at + 1..];
        if !begins_token {
            // Not a mention start; just advance past this `@`.
            rest = after;
            continue;
        }
        // The token runs to the next whitespace.
        let end = after.find(char::is_whitespace).unwrap_or(after.len());
        let token = &after[..end];
        if token.is_empty() {
            rest = after;
            continue;
        }
        let inlined = inline_file(token, root, cap);
        out.push_str(token);
        out.push_str(&inlined);
        rest = &after[end..];
    }
    // Push whatever remains after the last `@` (or the whole line if none).
    out.push_str(rest);
    out
}

/// Read `rel` under `root` and render it as a fenced file block. Returns an
/// empty string when the path can't be resolved within `root` or read; the
/// caller keeps the bare `@token` in that case. A fenced block is appended
/// after the token when the file resolves and reads as UTF-8.
///
/// Containment is enforced on **canonicalized** paths via
/// [`rc_core::resolve_within`]: the candidate is physically resolved before it
/// is compared against the (also canonicalized) root, so a symlink inside the
/// workspace pointing outside it is refused — the old lexical guard (`/`
/// prefix, `contains("..")` substring) was blind to symlinks. `a..b.txt` is a
/// legitimate filename and no longer trips the check: traversal decisions come
/// from the canonicalized containment, not a substring scan.
fn inline_file(rel: &str, root: &Path, cap: usize) -> String {
    let cleaned = rel.strip_prefix("./").unwrap_or(rel);
    // Never read outside the workspace (canonical, symlink-proof).
    let path = match rc_core::resolve_within(&[root.to_path_buf()], root, cleaned) {
        Ok(path) => path,
        Err(_) => return String::new(),
    };
    let bytes = match std::fs::read(&path) {
        Ok(b) => b,
        Err(_) => return String::new(),
    };
    if bytes.is_empty() {
        return format!("\n```\n<file {rel} is empty>\n```\n");
    }
    let text = match std::str::from_utf8(&bytes) {
        Ok(s) => s,
        Err(_) => return format!("\n```\n<file {rel} is not valid UTF-8 — not inlined>\n```\n"),
    };
    let lang = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    if over(cap, text.len()) {
        let head = floor_char_boundary(text, cap);
        let head = &text[..head];
        let elided = text.len() - head.len();
        return format!(
            "\n```{lang}\n{head}\n…[{elided} more bytes truncated — use Read for the full file]\n```\n"
        );
    }
    format!("\n```{lang}\n{}\n```\n", text.trim_end_matches('\n'))
}

/// Truncate oversized tool-result bodies in `turns` to `cap` bytes (§8.5
/// stable-projection seam). Only `ToolResult` turns with an `Ok` body over the
/// cap are affected; the body is head-truncated and a tail sentinel records the
/// elision. The decision depends only on that result and the configured cap,
/// never on future turns, so cached prefixes remain byte-stable.
///
/// `cap == 0` (the shipped default) is a no-op clone: every tool result reaches
/// the model whole, however large.
fn truncate_tool_results(turns: &[Turn], cap: usize) -> Vec<Turn> {
    if cap == 0 {
        return turns.to_vec();
    }
    turns
        .iter()
        .map(|t| match t {
            Turn::ToolResult {
                call_id,
                tool,
                result,
                duration,
            } => {
                let result = result.truncate_body(cap);
                Turn::ToolResult {
                    call_id: call_id.clone(),
                    tool: tool.clone(),
                    result,
                    duration: *duration,
                }
            }
            other => other.clone(),
        })
        .collect()
}

/// Largest index `≤ cap` that lands on a UTF-8 char boundary in `s`, so a
/// byte-based truncation yields valid UTF-8. Walks back at most 3 bytes. (Std
/// kept local so context truncation retains its exact byte-boundary policy.)
fn floor_char_boundary(s: &str, cap: usize) -> usize {
    let cap = cap.min(s.len());
    let mut i = cap;
    while !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

#[cfg(test)]
mod tests {
    use super::*;
    use rc_core::ContextAssembler as _;
    use rc_core::ToolResultBody;
    use serde_json::Value;
    use std::time::SystemTime;
    use tempfile::tempdir;

    /// The truncation tests exercise the *bounded* preset — the shipped default
    /// is unlimited, which the `*_unlimited_*` tests cover separately.
    const INLINE_FILE_CAP: usize = Caps::bounded().inline_file;
    const TOOL_RESULT_CAP: usize = Caps::bounded().tool_result;

    fn user(content: &str) -> Turn {
        Turn::User {
            content: content.into(),
            ts: SystemTime::now(),
            author: None,
        }
    }

    fn tool_ok(call_id: &str, content: &str) -> Turn {
        tool_named_ok(call_id, "Read", content)
    }

    fn tool_named_ok(call_id: &str, tool: &str, content: &str) -> Turn {
        Turn::ToolResult {
            call_id: call_id.into(),
            tool: tool.into(),
            result: ToolResultBody::Ok {
                content: content.into(),
                truncated: false,
            },
            duration: Default::default(),
        }
    }

    fn assistant_tool(call_id: &str, tool: &str, args: Value) -> Turn {
        Turn::Assistant {
            text: "".into(),
            reasoning: None,
            calls: vec![rc_core::ToolCall {
                id: call_id.into(),
                name: tool.into(),
                arguments: args.to_string().into(),
            }],
            usage: None,
            cost: None,
            trace: None,
        }
    }

    #[test]
    fn build_system_prompt_includes_environment_and_posture() {
        let env = Environment {
            cwd: PathBuf::from("/repo"),
            platform: "macOS".into(),
            date: "Monday Jul 28, 2026".into(),
            git_branch: Some("main".into()),
        };
        let prompt = build_system_prompt(&env, &[]);
        assert!(prompt.contains("You are `marathon` (Subconscious Code)"));
        assert!(prompt.contains("Working directory: /repo"));
        assert!(prompt.contains("Platform: macOS"));
        assert!(prompt.contains("Date: Monday Jul 28, 2026"));
        assert!(prompt.contains("Git branch: main"));
        assert!(prompt.contains("# Instructions"));
        assert!(prompt.contains("identify the intended project"));
        assert!(prompt.contains("`recursive: true`"));
        assert!(prompt.contains("exactly one `ReadMany` call"));
        assert!(prompt.contains("then answer"));
        assert!(prompt.contains("one parallel tool batch"));
        assert!(prompt.contains("collect every independent path or query"));
        assert!(prompt.contains("same assistant response"));
        assert!(prompt.contains("serializes file edits in model order"));
        assert!(prompt.contains("narrowest relevant test or check"));
        assert!(prompt.contains("full workspace test suite once"));
        assert!(prompt.contains("Do not repeat an unchanged passing test command"));
        assert!(prompt.contains("do not declare completion"));
        assert!(prompt.contains("map every acceptance requirement"));
        assert!(prompt.contains("self-authored test"));
        assert!(prompt.contains("Keep private reasoning proportional to the task"));
        assert!(prompt.contains("once the next observable action is known"));
    }

    #[test]
    fn build_system_prompt_appends_memory_chain() {
        let env = Environment {
            cwd: PathBuf::from("/repo"),
            platform: "Linux".into(),
            date: "x".into(),
            git_branch: None,
        };
        let mem = vec![
            Memory {
                path: "~/.sc/AGENTS.md".into(),
                contents: "global rule".into(),
            },
            Memory {
                path: "AGENTS.md".into(),
                contents: "repo rule".into(),
            },
        ];
        let prompt = build_system_prompt(&env, &mem);
        assert!(prompt.contains("# Memory"));
        assert!(prompt.contains("## ~/.sc/AGENTS.md"));
        assert!(prompt.contains("global rule"));
        assert!(prompt.contains("## AGENTS.md"));
        assert!(prompt.contains("repo rule"));
    }

    #[test]
    fn environment_detect_reads_git_branch() {
        let dir = tempdir().unwrap();
        let git = dir.path().join(".git");
        std::fs::create_dir_all(&git).unwrap();
        std::fs::write(git.join("HEAD"), "ref: refs/heads/feature-x\n").unwrap();
        let env = Environment::detect(dir.path(), "today".into());
        assert_eq!(env.git_branch.as_deref(), Some("feature-x"));
    }

    #[test]
    fn environment_detect_handles_non_repo() {
        let dir = tempdir().unwrap();
        let env = Environment::detect(dir.path(), "today".into());
        assert!(env.git_branch.is_none());
    }

    #[test]
    fn memory_load_chain_reads_agents_md_files() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("AGENTS.md"), "repo memory\n").unwrap();
        let chain = Memory::load_chain(dir.path());
        assert!(chain
            .iter()
            .any(|m| m.path == "AGENTS.md" && m.contents.contains("repo memory")));
    }

    #[test]
    fn memory_load_chain_skips_empty_and_missing() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("AGENTS.md"), "   \n").unwrap();
        let chain = Memory::load_chain(dir.path());
        assert!(chain.is_empty(), "empty files are skipped: {chain:?}");
    }

    #[test]
    fn expand_mentions_inlines_a_file() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("note.txt"), "hello world\n").unwrap();
        let out = expand_mentions("see @note.txt please", dir.path(), 0);
        assert!(out.contains("@note.txt"));
        assert!(out.contains("```"));
        assert!(out.contains("hello world"));
        // The bare token is preserved and the request still reads "please".
        assert!(out.contains("please"));
    }

    #[test]
    fn expand_mentions_leaves_emails_alone() {
        let dir = tempdir().unwrap();
        let out = expand_mentions("contact me@host.com", dir.path(), 0);
        assert_eq!(out, "contact me@host.com");
    }

    #[test]
    fn expand_mentions_refuses_path_escape() {
        let dir = tempdir().unwrap();
        let out = expand_mentions("read @../secret.txt", dir.path(), 0);
        // The `..` is not read; the bare token survives, no fence.
        assert!(out.contains("@../secret.txt"));
        assert!(!out.contains("```"));
    }

    #[test]
    fn expand_mentions_handles_missing_file() {
        let dir = tempdir().unwrap();
        let out = expand_mentions("see @nope.txt end", dir.path(), 0);
        // Missing file: the bare token survives, no fence inlined.
        assert!(out.contains("@nope.txt"));
        assert!(!out.contains("```"));
    }

    #[test]
    fn expand_mentions_truncates_large_files() {
        let dir = tempdir().unwrap();
        let big = "x".repeat(INLINE_FILE_CAP + 500);
        std::fs::write(dir.path().join("big.txt"), &big).unwrap();
        let out = expand_mentions("@big.txt", dir.path(), INLINE_FILE_CAP);
        assert!(out.contains("more bytes truncated"));
    }

    #[test]
    fn expand_mentions_truncates_large_multibyte_files_to_byte_cap() {
        // The INLINE_FILE_CAP is in bytes; multibyte content must not slip
        // `cap` chars (≈2×cap bytes) through the fence.
        let dir = tempdir().unwrap();
        let big = "é".repeat(INLINE_FILE_CAP + 500);
        std::fs::write(dir.path().join("big.txt"), &big).unwrap();
        let out = expand_mentions("@big.txt", dir.path(), INLINE_FILE_CAP);
        assert!(out.contains("more bytes truncated"));
        // Extract the inlined file head (between the opening fence's lang line
        // and the "\n…" truncation sentinel) and assert it's within the byte cap.
        let fence = out.find("```").unwrap();
        let after_open = &out[fence + 3..]; // skip "```"
        let lang_nl = after_open.find('\n').unwrap();
        let head_start = fence + 3 + lang_nl + 1;
        let sentinel = out[head_start..].find("\n…").unwrap();
        let head = &out[head_start..head_start + sentinel];
        assert!(
            head.len() <= INLINE_FILE_CAP,
            "byte cap violated: head {} > cap {}",
            head.len(),
            INLINE_FILE_CAP
        );
        assert!(
            head.is_char_boundary(head.len()),
            "head ends on a char boundary"
        );
    }

    /// The product thesis, at the mention layer: with the shipped default an
    /// arbitrarily large `@file` reaches the model whole.
    #[test]
    fn expand_mentions_unlimited_inlines_whole_file() {
        let dir = tempdir().unwrap();
        let big = "x".repeat(INLINE_FILE_CAP * 4);
        std::fs::write(dir.path().join("big.txt"), &big).unwrap();
        let out = expand_mentions("@big.txt", dir.path(), Caps::unlimited().inline_file);
        assert!(
            !out.contains("more bytes truncated"),
            "must not truncate at cap 0"
        );
        assert!(out.contains(&big), "the whole file is inlined");
    }

    /// The product thesis, at the tool-result layer: a giant `Read`/`Bash` body
    /// survives intact, and the turn list is otherwise unchanged.
    #[test]
    fn truncate_tool_results_unlimited_keeps_whole_body() {
        let big = "y".repeat(TOOL_RESULT_CAP * 4);
        let turns = vec![user("go"), tool_ok("c1", &big)];
        let out = truncate_tool_results(&turns, Caps::unlimited().tool_result);
        match &out[1] {
            Turn::ToolResult { result, .. } => {
                let ToolResultBody::Ok { content, truncated } = result else {
                    panic!()
                };
                assert!(!*truncated, "must not be flagged truncated at cap 0");
                assert_eq!(content.len(), big.len(), "body kept whole");
            }
            other => panic!("expected tool result, got {other:?}"),
        }
    }

    #[test]
    fn bounded_projection_recovers_an_existing_oversized_session_result() {
        const SAFE_CAP: usize = 256 * 1024;
        // Mirrors the Spark failure: a recursive home inventory persisted a
        // multi-megabyte result, then every later request inherited it.
        let giant = "path\ttype\tsize_bytes\n".to_string() + &"x".repeat(3_840_000);
        let turns = vec![user("inspect"), tool_ok("list-1", &giant), user("continue")];
        let out = truncate_tool_results(&turns, SAFE_CAP);
        let Turn::ToolResult { result, .. } = &out[1] else {
            panic!("expected retained tool result")
        };
        let ToolResultBody::Ok { content, truncated } = result else {
            panic!("expected successful tool result")
        };
        assert!(*truncated);
        assert!(content.len() < SAFE_CAP + 128, "{} bytes", content.len());
        assert!(content.contains("bytes truncated"));
    }

    #[test]
    fn later_edits_never_rewrite_an_older_projected_result() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("src/lib.rs");
        let prefix = vec![
            assistant_tool("read-1", "Read", serde_json::json!({"file_path": path})),
            tool_named_ok("read-1", "Read", "old source"),
        ];
        let before = prepare_turns(&prefix, dir.path(), Caps::bounded());

        let mut with_edit = prefix;
        with_edit.extend([
            assistant_tool(
                "edit-1",
                "Edit",
                serde_json::json!({
                    "file_path": path,
                    "old_string": "old",
                    "new_string": "new"
                }),
            ),
            tool_named_ok("edit-1", "Edit", "updated source"),
        ]);
        let after = prepare_turns(&with_edit, dir.path(), Caps::bounded());

        assert_eq!(
            serde_json::to_vec(&before).unwrap(),
            serde_json::to_vec(&after[..before.len()]).unwrap(),
            "a later mutation must not invalidate the cached model prefix"
        );
        rc_core::verify_invariant(&rc_core::project_with(&after, "sys")).unwrap();
    }

    #[test]
    fn repeated_reads_keep_their_original_stable_projection() {
        let dir = tempdir().unwrap();
        let args = serde_json::json!({"file_path": dir.path().join("a.rs")});
        let turns = vec![
            assistant_tool("a-old", "Read", args.clone()),
            tool_named_ok("a-old", "Read", "old a"),
            assistant_tool("a-new", "Read", args),
            tool_named_ok("a-new", "Read", "latest a"),
        ];
        let out = prepare_turns(&turns, dir.path(), Caps::bounded());
        let contents: Vec<&str> = out
            .iter()
            .filter_map(|turn| match turn {
                Turn::ToolResult {
                    result: ToolResultBody::Ok { content, .. },
                    ..
                } => Some(content.as_ref()),
                _ => None,
            })
            .collect();
        assert_eq!(contents, ["old a", "latest a"]);
    }

    /// The assembler's default is unlimited, so a default-constructed one never
    /// shrinks a tool result. Guards against reintroducing a silent 16 KB cap.
    #[test]
    fn assembler_default_caps_are_unlimited() {
        let dir = tempdir().unwrap();
        let env = Environment::detect(dir.path(), "Mon Jan 1, 2027".into());
        let asm = ContextAssembler::with_system_prompt(env, "sys".into());
        assert_eq!(asm.caps(), Caps::unlimited());

        let big = "z".repeat(TOOL_RESULT_CAP * 2);
        let msgs = asm.assemble(&[user("go"), tool_ok("c1", &big)]);
        let body = msgs
            .iter()
            .find_map(|m| match m {
                WireMessage::Tool { content, .. } => Some(content.clone()),
                _ => None,
            })
            .expect("a tool message reaches the wire");
        assert_eq!(body.len(), big.len(), "the full tool body reaches the wire");
    }

    #[test]
    fn expand_mentions_with_no_at_returns_input_unchanged() {
        assert_eq!(
            expand_mentions("no mentions here", Path::new("/"), 0),
            "no mentions here"
        );
    }

    #[test]
    fn truncate_tool_results_caps_oversized_ok_body() {
        let big = "y".repeat(TOOL_RESULT_CAP + 100);
        let turns = vec![user("go"), tool_ok("c1", &big)];
        let out = truncate_tool_results(&turns, TOOL_RESULT_CAP);
        match &out[1] {
            Turn::ToolResult { result, .. } => {
                let ToolResultBody::Ok { content, truncated } = result else {
                    panic!()
                };
                assert!(*truncated, "must be flagged truncated");
                assert!(
                    content.len() <= TOOL_RESULT_CAP + 64,
                    "cap+sentinel: {}",
                    content.len()
                );
                assert!(content.contains("truncated"), "sentinel present: {content}");
            }
            other => panic!("expected tool result, got {other:?}"),
        }
    }

    #[test]
    fn truncate_tool_results_leaves_small_bodies_alone() {
        let turns = vec![user("go"), tool_ok("c1", "small")];
        let out = truncate_tool_results(&turns, TOOL_RESULT_CAP);
        match &out[1] {
            Turn::ToolResult { result, .. } => match result {
                ToolResultBody::Ok { content, truncated } => {
                    assert_eq!(content.as_ref(), "small");
                    assert!(!*truncated);
                }
                other => panic!("unexpected body: {other:?}"),
            },
            other => panic!("expected tool result, got {other:?}"),
        }
    }

    #[test]
    fn assembler_assemble_uses_custom_system_prompt() {
        let dir = tempdir().unwrap();
        let env = Environment::detect(dir.path(), "today".into());
        let asm = ContextAssembler::with_system_prompt(env, "CUSTOM PROMPT".into());
        let wire = asm.assemble(&[user("hi")]);
        assert!(matches!(
            wire.first(),
            Some(WireMessage::System { content }) if content.as_ref() == "CUSTOM PROMPT"
        ));
    }

    #[test]
    fn assembler_assemble_expands_last_user_mentions_only() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "AAA\n").unwrap();
        std::fs::write(dir.path().join("b.txt"), "BBB\n").unwrap();
        let env = Environment::detect(dir.path(), "today".into());
        let asm = ContextAssembler::new(env);
        // Two user turns each mentioning a file; both should be expanded since
        // prepare_turns expands from the last user turn onward and here both are
        // at/after the last user index.
        let turns = vec![user("@a.txt first"), user("@b.txt second")];
        let wire = asm.assemble(&turns);
        // The last user message must contain the inlined b.txt content.
        let last_user_content = wire
            .iter()
            .rev()
            .find_map(|m| match m {
                WireMessage::User {
                    content: rc_proto::wire::UserContent::Text(t),
                } => Some(t.clone()),
                _ => None,
            })
            .unwrap();
        assert!(
            last_user_content.contains("BBB"),
            "last user inlined: {last_user_content}"
        );
        assert!(last_user_content.contains("@b.txt"));
    }

    // --- content-addressed seams (rc-algebra integration) ---

    fn assistant(call_ids: &[&str]) -> Turn {
        Turn::Assistant {
            text: "".into(),
            reasoning: None,
            calls: call_ids
                .iter()
                .map(|id| rc_core::ToolCall {
                    id: (*id).into(),
                    name: "Read".into(),
                    arguments: "{}".into(),
                })
                .collect(),
            usage: None,
            cost: None,
            trace: None,
        }
    }

    #[test]
    fn context_key_seam_is_deterministic_and_content_sensitive() {
        let dir = tempdir().unwrap();
        let env = Environment::detect(dir.path(), "today".into());
        let asm = ContextAssembler::with_system_prompt(env, "P".into());
        let turns = vec![user("hello")];
        // Deterministic: the same turns yield the same multiset key.
        assert_eq!(asm.context_key(&turns), asm.context_key(&turns));
        // Content-sensitive: a different prompt yields a different key.
        let asm2 = ContextAssembler::with_system_prompt(
            Environment::detect(dir.path(), "today".into()),
            "Q".into(),
        );
        assert_ne!(asm.context_key(&turns), asm2.context_key(&turns));
    }

    #[test]
    fn prefix_fingerprint_seam_is_deterministic_and_content_sensitive() {
        let dir = tempdir().unwrap();
        let env = Environment::detect(dir.path(), "today".into());
        let asm = ContextAssembler::with_system_prompt(env, "P".into());
        let turns = vec![user("hello")];
        assert_eq!(
            asm.prefix_fingerprint(&turns),
            asm.prefix_fingerprint(&turns)
        );
        let more = vec![user("hello"), user("more")];
        assert_ne!(
            asm.prefix_fingerprint(&turns),
            asm.prefix_fingerprint(&more)
        );
    }

    #[test]
    fn context_key_is_order_independent_while_prefix_is_not() {
        // The load-bearing contrast: the same set of context blocks in two
        // valid orderings collapses to one multiset key (sets upstairs) but
        // yields two distinct prefix fingerprints (sequences downstairs).
        let dir = tempdir().unwrap();
        let env = Environment::detect(dir.path(), "today".into());
        let asm = ContextAssembler::with_system_prompt(env, "P".into());
        // Both orderings satisfy the contiguity invariant: the two tool results
        // are contiguous after the assistant call that produced them.
        let order_a = vec![
            assistant(&["c1", "c2"]),
            tool_ok("c1", "x"),
            tool_ok("c2", "y"),
        ];
        let order_b = vec![
            assistant(&["c1", "c2"]),
            tool_ok("c2", "y"),
            tool_ok("c1", "x"),
        ];
        let key_a = asm.context_key(&order_a).unwrap();
        let key_b = asm.context_key(&order_b).unwrap();
        let pf_a = asm.prefix_fingerprint(&order_a).unwrap();
        let pf_b = asm.prefix_fingerprint(&order_b).unwrap();
        // Sets upstairs: same multiset of blocks → same key, despite reordering.
        assert_eq!(
            key_a, key_b,
            "multiset context key must be order-independent"
        );
        // Sequences downstairs: different order → different KV-state fingerprint.
        assert_ne!(
            pf_a, pf_b,
            "prefix fingerprint must be order-sensitive (non-commutative)"
        );
    }

    #[test]
    fn legacy_assembler_seams_return_none() {
        let legacy = rc_core::LegacyAssembler;
        let turns = vec![user("hi")];
        assert!(legacy.context_key(&turns).is_none());
        assert!(legacy.prefix_fingerprint(&turns).is_none());
    }
}
