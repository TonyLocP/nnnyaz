use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    env,
    ffi::{OsStr, OsString},
    fs,
    io::{self, BufRead, Read, Write},
    ops::Range,
    os::unix::{
        ffi::OsStrExt,
        fs::{symlink, MetadataExt, PermissionsExt},
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, TryRecvError},
        Arc, Mutex, OnceLock,
    },
    time::{Duration, Instant, SystemTime},
};

use serde::{Deserialize, Serialize};

use ratatui::{
    crossterm::{
        event::{
            self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind,
            KeyModifiers, KeyboardEnhancementFlags, MouseButton, MouseEvent, MouseEventKind,
            PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
        },
        execute,
    },
    layout::{Constraint, Layout, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Clear, List, ListItem, ListState, Paragraph, Wrap},
    DefaultTerminal, Frame,
};

use crate::{
    action::Action,
    config::{
        self,
        keymap::{Context, KeyChord},
        Config, WhichSortBy, MOUSE_CLICK, MOUSE_DRAG, MOUSE_MOVE, MOUSE_SCROLL, MOUSE_TOUCH,
    },
    defaultapp, openwith,
    preview::{
        detect::{self, Kind},
        kitty, yazi, ImageProtocol, Key as PreviewKey, Preview,
    },
    translit, update,
    util::human,
};

// ───────────────────────── data ─────────────────────────

#[derive(Clone)]
struct Entry {
    name: String,
    path: PathBuf,
    is_dir: bool,
    link_target: Option<PathBuf>,
    size: u64,
    modified: Option<SystemTime>,
    created: Option<SystemTime>,
    mode: u32,
    uid: u32,
    gid: u32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Sort {
    Name,
    Natural,
    Size,
    Time,
    Btime,
    Extension,
    Random,
}

/// Tie-break for equal primary sort keys (Yazi's `mgr.sort_fallback`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum SortFallback {
    Alphabetical,
    Natural,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Prompt {
    Create,
    Rename,
    Delete,
    Cd,
    SearchFd,
    SearchRg,
    Shell,
    TabRename,
    Bookmark,
    BookmarkName,
    /// nnn's session manager: press `s`, `l`, or `r`.
    Session,
    SessionSave,
    SessionLoad,
    SessionDelete,
}

impl Prompt {
    /// Prompts that show the completion/list overlay.
    fn completes(self) -> bool {
        matches!(self, Prompt::Cd | Prompt::SessionLoad)
    }
}

/// Confirmation prompts treat `y` and Enter as yes; anything else cancels.
/// In raw mode crossterm reports LF as Ctrl+J rather than `KeyCode::Enter`,
/// but many terminals send LF for Enter, so accept both encodings.
fn confirm_yes(key: &KeyEvent) -> bool {
    matches!(
        key.code,
        KeyCode::Char('y') | KeyCode::Enter | KeyCode::Char('\n')
    ) || (key.code == KeyCode::Char('j') && key.modifiers.contains(KeyModifiers::CONTROL))
}

/// A pending mark operation waiting for its single-character key.
#[derive(Clone, Copy, Debug, PartialEq)]
enum MarkOp {
    Set,
    Jump,
}

/// A single-line prompt buffer with a cursor and an optional selection.
///
/// Indices are byte offsets on char boundaries, so editing multibyte names is
/// safe. The rename prompt starts with the stem selected and the cursor just
/// before the extension, like nnn and Yazi.
#[derive(Default)]
struct Input {
    text: String,
    cursor: usize,
    /// Selection anchor; the selection runs between this and `cursor`.
    anchor: Option<usize>,
    /// Previous `(text, cursor, anchor)` states for Ctrl+Z, oldest first.
    undo: Vec<(String, usize, Option<usize>)>,
    /// True while the last edit was part of a typing run, so consecutive
    /// insertions share one undo step instead of one per character.
    typing: bool,
}

impl Input {
    fn new(text: impl Into<String>) -> Self {
        let text = text.into();
        let cursor = text.len();
        Self {
            text,
            cursor,
            ..Self::default()
        }
    }

    /// Start renaming `name`: select the stem, leave the extension intact.
    fn rename(name: &str) -> Self {
        let cursor = rename_stem_end(name);
        Self {
            text: name.to_string(),
            cursor,
            anchor: (cursor > 0).then_some(0),
            ..Self::default()
        }
    }

    fn as_str(&self) -> &str {
        &self.text
    }

    fn clear(&mut self) {
        self.text.clear();
        self.cursor = 0;
        self.anchor = None;
        self.undo.clear();
        self.typing = false;
    }

    fn set(&mut self, text: impl Into<String>) {
        *self = Self::new(text);
    }

    /// Remember the current state before a change, for Ctrl+Z.
    fn save(&mut self) {
        const LIMIT: usize = 100;
        self.undo
            .push((self.text.clone(), self.cursor, self.anchor));
        if self.undo.len() > LIMIT {
            self.undo.remove(0);
        }
    }

    /// Restore the state before the last edit.
    fn undo(&mut self) {
        if let Some((text, cursor, anchor)) = self.undo.pop() {
            self.text = text;
            self.cursor = cursor;
            self.anchor = anchor;
        }
        self.typing = false;
    }

    fn selection(&self) -> Option<Range<usize>> {
        let anchor = self.anchor?;
        (anchor != self.cursor).then(|| anchor.min(self.cursor)..anchor.max(self.cursor))
    }

    /// Text to copy from a prompt: the selection when present, else the whole
    /// buffer. Rename starts with the stem selected, so `Ctrl+y` there copies
    /// the name without its extension until the selection is cleared.
    fn copy_text(&self) -> &str {
        match self.selection() {
            Some(range) => &self.text[range],
            None => &self.text,
        }
    }

    /// Replace the selection, if any, with `with`.
    fn replace_selection(&mut self, with: &str) {
        if let Some(range) = self.selection() {
            self.text.replace_range(range.clone(), with);
            self.cursor = range.start + with.len();
            self.anchor = None;
        }
    }

    fn insert(&mut self, c: char) {
        if !self.typing {
            self.save();
            self.typing = true;
        }
        self.replace_selection("");
        self.text.insert(self.cursor, c);
        self.cursor += c.len_utf8();
    }

    fn backspace(&mut self) {
        self.typing = false;
        if self.selection().is_some() {
            self.save();
            self.replace_selection("");
            return;
        }
        if let Some(prev) = self.prev_boundary() {
            self.save();
            self.text.remove(prev);
            self.cursor = prev;
        }
    }

    fn delete(&mut self) {
        self.typing = false;
        if self.selection().is_some() {
            self.save();
            self.replace_selection("");
            return;
        }
        if self.cursor < self.text.len() {
            self.save();
            self.text.remove(self.cursor);
        }
    }

    fn prev_boundary(&self) -> Option<usize> {
        self.text[..self.cursor]
            .char_indices()
            .next_back()
            .map(|(i, _)| i)
    }

    fn next_boundary(&self) -> Option<usize> {
        self.text[self.cursor..]
            .char_indices()
            .nth(1)
            .map(|(i, _)| self.cursor + i)
    }

    fn move_left(&mut self) {
        self.typing = false;
        if let Some(range) = self.selection() {
            self.cursor = range.start;
            self.anchor = None;
        } else if let Some(prev) = self.prev_boundary() {
            self.cursor = prev;
        }
    }

    fn move_right(&mut self) {
        self.typing = false;
        if let Some(range) = self.selection() {
            self.cursor = range.end;
            self.anchor = None;
        } else if let Some(next) = self.next_boundary() {
            self.cursor = next;
        }
    }

    fn move_home(&mut self) {
        self.typing = false;
        self.cursor = 0;
        self.anchor = None;
    }

    fn move_end(&mut self) {
        self.typing = false;
        self.cursor = self.text.len();
        self.anchor = None;
    }

    fn select_left(&mut self) {
        self.typing = false;
        let anchor = *self.anchor.get_or_insert(self.cursor);
        if let Some(prev) = self.prev_boundary() {
            self.cursor = prev;
        }
        if self.cursor == anchor {
            self.anchor = None;
        }
    }

    fn select_right(&mut self) {
        self.typing = false;
        let anchor = *self.anchor.get_or_insert(self.cursor);
        if let Some(next) = self.next_boundary() {
            self.cursor = next;
        }
        if self.cursor == anchor {
            self.anchor = None;
        }
    }

    fn select_home(&mut self) {
        self.typing = false;
        let anchor = *self.anchor.get_or_insert(self.cursor);
        self.cursor = 0;
        if self.cursor == anchor {
            self.anchor = None;
        }
    }

    fn select_end(&mut self) {
        self.typing = false;
        let anchor = *self.anchor.get_or_insert(self.cursor);
        self.cursor = self.text.len();
        if self.cursor == anchor {
            self.anchor = None;
        }
    }

    fn select_all(&mut self) {
        self.typing = false;
        self.cursor = self.text.len();
        self.anchor = (self.cursor > 0).then_some(0);
    }

    /// Delete from the cursor to the start of the line.
    fn kill_to_start(&mut self) {
        self.typing = false;
        if self.selection().is_some() {
            self.save();
            self.replace_selection("");
            return;
        }
        if self.cursor > 0 {
            self.save();
            self.text.drain(..self.cursor);
            self.cursor = 0;
        }
    }

    /// Delete from the cursor to the end of the line.
    fn kill_to_end(&mut self) {
        self.typing = false;
        if self.selection().is_some() {
            self.save();
            self.replace_selection("");
            return;
        }
        if self.cursor < self.text.len() {
            self.save();
            self.text.truncate(self.cursor);
        }
    }

    /// Delete the word before the cursor (Ctrl+W).
    fn delete_word(&mut self) {
        self.typing = false;
        if self.selection().is_some() {
            self.save();
            self.replace_selection("");
            return;
        }
        let start = self.prev_word_start_from(self.cursor);
        if start < self.cursor {
            self.save();
            self.text.drain(start..self.cursor);
            self.cursor = start;
        }
    }

    /// Byte offset just after the character at `at`, for Vim's `a`/`x`/`e`.
    fn boundary_after(&self, at: usize) -> usize {
        self.text[at..]
            .char_indices()
            .nth(1)
            .map_or(self.text.len(), |(i, _)| at + i)
    }

    fn char_at(&self, at: usize) -> Option<char> {
        self.text[at..].chars().next()
    }

    fn prev_word_start_from(&self, from: usize) -> usize {
        let mut chars = self.text[..from].char_indices().rev().peekable();
        while chars
            .peek()
            .is_some_and(|(_, c)| prompt_word_class(*c) == 0)
        {
            chars.next();
        }
        let Some((_, first)) = chars.peek().copied() else {
            return 0;
        };
        let class = prompt_word_class(first);
        let mut start = 0;
        while let Some((i, c)) = chars.peek().copied() {
            if prompt_word_class(c) != class {
                break;
            }
            start = i;
            chars.next();
        }
        start
    }

    fn next_word_start_from(&self, from: usize) -> usize {
        let mut i = from;
        let Some(first) = self.char_at(i) else {
            return self.text.len();
        };
        let class = prompt_word_class(first);
        if class == 0 {
            while self.char_at(i).is_some_and(|c| prompt_word_class(c) == 0) {
                i = self.boundary_after(i);
            }
            return i;
        }
        while self
            .char_at(i)
            .is_some_and(|c| prompt_word_class(c) == class)
        {
            i = self.boundary_after(i);
        }
        while self.char_at(i).is_some_and(|c| prompt_word_class(c) == 0) {
            i = self.boundary_after(i);
        }
        i
    }

    /// Start of the last character of the current or next word, for Vim's `e`.
    fn word_end_from(&self, from: usize) -> usize {
        let mut i = from;
        while self.char_at(i).is_some_and(|c| prompt_word_class(c) == 0) {
            i = self.boundary_after(i);
        }
        let Some(first) = self.char_at(i) else {
            return i;
        };
        let class = prompt_word_class(first);
        let mut last = i;
        while self
            .char_at(i)
            .is_some_and(|c| prompt_word_class(c) == class)
        {
            last = i;
            i = self.boundary_after(i);
        }
        last
    }

    fn delete_range(&mut self, range: Range<usize>) -> String {
        self.save();
        let removed = self.text.drain(range.clone()).collect();
        self.cursor = range.start.min(self.text.len());
        self.anchor = None;
        removed
    }

    /// Leave normal mode at a valid insertion point. Vim's `a` moves past the
    /// character under the cursor; the others put the cursor on a boundary.
    fn enter_insert(&mut self, kind: char) {
        self.cursor = match kind {
            'A' => self.text.len(),
            'a' => self.boundary_after(self.cursor),
            'I' => 0,
            _ => self.cursor,
        };
        self.anchor = None;
        self.typing = false;
    }

    fn normal_end(&self) -> usize {
        self.text.char_indices().next_back().map_or(0, |(i, _)| i)
    }

    fn first_non_whitespace(&self) -> usize {
        self.text
            .char_indices()
            .find(|(_, c)| !c.is_whitespace())
            .map_or(0, |(i, _)| i)
    }

    fn insert_str_at(&mut self, at: usize, text: &str) {
        if text.is_empty() {
            return;
        }
        self.save();
        self.text.insert_str(at, text);
        self.cursor = at + text.len();
        self.anchor = None;
        self.typing = false;
    }

    fn replace_range(&mut self, range: Range<usize>, with: &str) {
        self.save();
        self.text.replace_range(range.clone(), with);
        self.cursor = range.start + with.len();
        self.anchor = None;
        self.typing = false;
    }

    fn replace_char_at_cursor(&mut self, c: char) -> bool {
        let start = self.cursor;
        let end = self.boundary_after(start);
        if end <= start {
            return false;
        }
        self.save();
        self.text
            .replace_range(start..end, c.encode_utf8(&mut [0; 4]));
        self.cursor = start;
        self.anchor = None;
        self.typing = false;
        true
    }

    /// Clear the pre-selected rename stem and put normal-mode cursor on a
    /// character, so `cw` changes the stem instead of the extension dot.
    fn begin_normal(&mut self) {
        if let Some(range) = self.selection() {
            self.cursor = range.start;
        }
        self.anchor = None;
        self.typing = false;
        if !self.text.is_empty() && self.cursor >= self.text.len() {
            self.cursor = self.normal_end();
        }
    }
}

/// Apply a Ctrl+letter edit to a prompt.
///
/// Terminals disagree on Ctrl+Shift+letter: some set the SHIFT modifier, others
/// just send an uppercase char. Treat an uppercase letter as shifted so
/// Ctrl+Shift+H/L extends the selection either way.
fn apply_ctrl_edit(input: &mut Input, c: char, shift: bool) -> bool {
    let shift = shift || c.is_ascii_uppercase();
    match c.to_ascii_lowercase() {
        'h' if shift => {
            input.select_left();
            false
        }
        'l' if shift => {
            input.select_right();
            false
        }
        'a' if shift => {
            input.select_all();
            false
        }
        's' if shift => {
            input.select_all();
            false
        }
        'h' => {
            input.move_left();
            false
        }
        'l' => {
            input.move_right();
            false
        }
        'a' => {
            input.move_home();
            false
        }
        'e' => {
            input.move_end();
            false
        }
        'u' => {
            input.kill_to_start();
            true
        }
        'k' => {
            input.kill_to_end();
            true
        }
        'w' => {
            input.delete_word();
            true
        }
        'z' => {
            input.undo();
            true
        }
        _ => false,
    }
}

/// tmux's mode-2 output is only parseable by crossterm when tmux reports
/// modified keys in CSI-u form. With `extended-keys-format xterm` it emits
/// `CSI 27;…~` instead, so leave the legacy encoding alone in that case.
fn tmux_uses_csi_u() -> bool {
    static CSI_U: OnceLock<bool> = OnceLock::new();
    *CSI_U.get_or_init(|| {
        Command::new("tmux")
            .args(["show-options", "-gv", "extended-keys-format"])
            .output()
            .map(|out| String::from_utf8_lossy(&out.stdout).trim() != "xterm")
            .unwrap_or(true)
    })
}

/// Character class for the rename prompt's Vim word motions. Vim treats
/// punctuation as its own word class, so `cw` on `notes.txt` changes `notes`.
fn prompt_word_class(c: char) -> u8 {
    if c.is_whitespace() {
        0
    } else if c.is_alphanumeric() || c == '_' {
        1
    } else {
        2
    }
}

/// Byte offset of the last extension dot, or the name length when the whole
/// name is the stem (no extension, a dotfile, or a trailing dot).
fn rename_stem_end(name: &str) -> usize {
    let Some(dot) = name.rfind('.') else {
        return name.len();
    };
    let stem = &name[..dot];
    let suffix = &name[dot + 1..];
    if suffix.is_empty() || stem.is_empty() || stem.chars().all(|c| c == '.') {
        name.len()
    } else {
        dot
    }
}

/// Prompt editing hints for rename, longest first. `draw_prompt_status` picks
/// the longest one that still leaves room for the filename.
const RENAME_HINTS: [&str; 5] = [
    "^Y copy · ^H/^L move · ⇧ select · ⌫/Del edit · ^Z undo · ^A/^E start/end · ⇧^S all · ^U/^K kill · ^W word · Esc normal · Enter save · ^C cancel",
    "^Y copy · ^H/^L move · ⇧ select · ⌫/Del edit · ^Z undo · ^A/^E start/end · Esc normal · Enter save",
    "^Y copy · ⇧ select · ^A/^E start/end · ^Z undo · Esc normal · Enter save",
    "^Y copy · ^Z undo · Esc normal · Enter save",
    "Enter save · Esc normal",
];

/// Normal-mode hints for the rename prompt. Longest first, like RENAME_HINTS.
const RENAME_NORMAL_HINTS: [&str; 5] = [
    "NORMAL · h/l w/b/e 0/^/$ move · v/V visual · x/X delete · d/c/y motion · dd/cc/yy line · p/P paste · r char · u undo · i/a/I/A insert · Enter save",
    "NORMAL · h/l w/b/e 0/$ move · v visual · x delete · d/c motion · p/P paste · u undo · i/a insert · Enter save",
    "NORMAL · h/l w/b/e move · v visual · x delete · d/c motion · i/a insert · Enter save",
    "NORMAL · h/l move · v visual · x delete · i insert · Enter save",
    "NORMAL · v visual · i insert · Enter save",
];

/// Visual-mode hints for the rename prompt. Longest first.
const RENAME_VISUAL_HINTS: [&str; 5] = [
    "VISUAL · h/l w/b/e 0/^/$ extend · d/x delete · c change · y yank · p/P replace · r char · o swap · v/Esc exit · Enter save · ^C cancel",
    "VISUAL · h/l w/b/e extend · d/x delete · c change · y yank · p/P replace · r char · v/Esc exit · Enter save",
    "VISUAL · h/l w/b/e extend · d/x delete · y yank · p/P replace · v/Esc exit · Enter save",
    "VISUAL · h/l move · d/x delete · y yank · v/Esc exit · Enter save",
    "VISUAL · v/Esc exit · Enter save",
];

/// Help-search editing hints, longest first.
const HELP_SEARCH_HINTS: [&str; 3] = [
    "^W word · ^U/^K kill · ⇧ select · ^Z undo · ^A/^E · Enter keep · Esc",
    "⇧ select · ^W word · ^Z undo · Enter keep · Esc",
    "Enter keep · Esc cancel",
];

/// Display width of one character in terminal cells.
fn char_width(c: char) -> usize {
    Span::raw(c.to_string()).width()
}

/// Byte offset of the first character that starts at or after display column
/// `col`.
fn byte_at_col(text: &str, col: usize) -> usize {
    let mut used = 0;
    for (i, c) in text.char_indices() {
        if used >= col {
            return i;
        }
        used += char_width(c);
    }
    text.len()
}

/// What a `d` / `D` confirmation should do when accepted.
#[derive(Clone, Copy, PartialEq)]
enum DeleteMode {
    Trash,
    Permanent,
    FromTrash,
    EmptyTrash,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Mode {
    Normal,
    Filter,
    Find,
    Prompt(Prompt),
    Help,
    Info,
    Properties,
    Spot,
    OpenWith,
    Tasks,
}

/// nnn's three filter styles (`-g` regex, `-z` fuzzy, default substring).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FilterMode {
    String,
    Fuzzy,
    Regex,
}

impl FilterMode {
    fn label(self) -> &'static str {
        match self {
            FilterMode::String => "str",
            FilterMode::Fuzzy => "fzy",
            FilterMode::Regex => "reg",
        }
    }

    /// nnn cycles string → fuzzy → regex with `/` inside the filter prompt.
    fn cycle(self) -> Self {
        match self {
            FilterMode::String => FilterMode::Fuzzy,
            FilterMode::Fuzzy => FilterMode::Regex,
            FilterMode::Regex => FilterMode::String,
        }
    }
}

/// Case handling for filters. Smart case keeps nnnyaz's Yazi-style substring
/// behavior (an uppercase needle is case-sensitive); `:` cycles through the
/// explicit nnn modes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FilterCase {
    Smart,
    Insensitive,
    Sensitive,
}

impl FilterCase {
    fn label(self) -> &'static str {
        match self {
            FilterCase::Smart => "sc",
            FilterCase::Insensitive => "ic",
            FilterCase::Sensitive => "noic",
        }
    }

    fn cycle(self) -> Self {
        match self {
            FilterCase::Smart => FilterCase::Insensitive,
            FilterCase::Insensitive => FilterCase::Sensitive,
            FilterCase::Sensitive => FilterCase::Smart,
        }
    }

    fn sensitive(self) -> bool {
        self == FilterCase::Sensitive
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Linemode {
    Size,
    Permissions,
    Btime,
    Mtime,
    Owner,
    /// nnn's detail line: time, permissions, owner:group, and size.
    Detail,
    None,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum SearchKind {
    Fd,
    Rg,
}

#[derive(Clone)]
struct Search {
    kind: SearchKind,
    query: String,
    root: PathBuf,
    results: Vec<Entry>,
    done: bool,
}

/// Messages streamed from the background `fd`/`rg` search process.
enum SearchMsg {
    Entry(Entry),
    Done,
    Error(String),
}

/// Spawn `fd`/`rg` in the background and stream matching entries back. The
/// returned cancellation sender kills the child when dropped.
fn spawn_search(search: Search, show_hidden: bool) -> (Receiver<SearchMsg>, mpsc::Sender<()>) {
    let (tx, rx) = mpsc::channel();
    let (cancel_tx, cancel_rx) = mpsc::channel();
    std::thread::spawn(move || {
        let hidden_flag = if show_hidden {
            "--hidden"
        } else {
            "--no-hidden"
        };
        let prog = match search.kind {
            SearchKind::Fd => "fd",
            SearchKind::Rg => "rg",
        };
        let mut cmd = Command::new(prog);
        cmd.current_dir(&search.root)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        match search.kind {
            SearchKind::Fd => {
                cmd.args(["--color", "never"]);
                cmd.arg(hidden_flag);
                cmd.arg("--").arg(&search.query);
            }
            SearchKind::Rg => {
                cmd.args(["--color=never", "--files-with-matches", "--smart-case"]);
                cmd.arg(hidden_flag);
                cmd.arg("--").arg(&search.query);
            }
        }
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                let _ = tx.send(SearchMsg::Error(format!("{prog}: {e}")));
                return;
            }
        };
        let Some(stdout) = child.stdout.take() else {
            return;
        };
        let stderr = child.stderr.take().map(|mut s| {
            std::thread::spawn(move || {
                let mut buf = String::new();
                let _ = s.read_to_string(&mut buf);
                buf
            })
        });

        // Kill the child as soon as the app drops the cancellation sender, so
        // cancelling a slow scan does not leave `rg` running in the background.
        let child = Arc::new(Mutex::new(child));
        let killer = Arc::clone(&child);
        std::thread::spawn(move || {
            let _ = cancel_rx.recv();
            if let Ok(mut c) = killer.lock() {
                let _ = c.kill();
            }
        });

        let mut count = 0usize;
        let mut cancelled = false;
        for line in io::BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            let line = line.trim().trim_start_matches("./");
            if line.is_empty() {
                continue;
            }
            let path = search.root.join(line);
            let Some(entry) = entry_for(path, line.to_string()) else {
                continue;
            };
            if tx.send(SearchMsg::Entry(entry)).is_err() {
                cancelled = true;
                break;
            }
            count += 1;
            if count >= 5000 {
                cancelled = true;
                break;
            }
        }
        if cancelled {
            if let Ok(mut c) = child.lock() {
                let _ = c.kill();
            }
        }
        let status = child.lock().ok().and_then(|mut c| c.wait().ok());
        let err = stderr.and_then(|h| h.join().ok()).unwrap_or_default();
        if cancelled {
            return;
        }
        // `rg` exits 1 when nothing matched; that is not an error.
        let failed = status
            .map(|s| !s.success() && s.code() != Some(1))
            .unwrap_or(true);
        if failed && count == 0 {
            let msg = err.lines().next().unwrap_or("search failed");
            let _ = tx.send(SearchMsg::Error(format!("{prog}: {msg}")));
        } else {
            let _ = tx.send(SearchMsg::Done);
        }
    });
    (rx, cancel_tx)
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum CopyKind {
    Path,
    Url,
    DirPath,
    DirUrl,
    FileName,
    NameNoExt,
}

#[derive(Clone, Copy)]
enum VisualKind {
    Select,
    Unselect,
}

#[derive(Clone)]
struct Visual {
    anchor: usize,
    kind: VisualKind,
    before: BTreeSet<PathBuf>,
}

#[derive(Clone)]
struct Completion {
    display: String,
    path: PathBuf,
}

/// A saved tab. The active tab lives in `App`'s fields; inactive tabs are
/// snapshots in `App::tabs`.
#[derive(Clone)]
struct TabSnapshot {
    cwd: PathBuf,
    entries: Vec<Entry>,
    cursor: Option<usize>,
    filter: String,
    show_hidden: bool,
    sort: Sort,
    sort_reverse: bool,
    linemode: Linemode,
    selected: BTreeSet<PathBuf>,
    visual: Option<Visual>,
    search: Option<Search>,
    history: Vec<PathBuf>,
    history_pos: usize,
    focus: Option<String>,
    tab_name: Option<String>,
}

/// nnn-style sessions: a named list of tabs persisted under
/// `<config>/sessions`. `@` is the "last session" name nnn uses.
const SESSION_VERSION: u32 = 1;

#[derive(Serialize, Deserialize, Default)]
struct SessionFile {
    version: u32,
    active: usize,
    #[serde(default)]
    tabs: Vec<SessionTab>,
}

#[derive(Serialize, Deserialize, Default)]
struct SessionTab {
    cwd: String,
    #[serde(default)]
    cursor: Option<String>,
    #[serde(default)]
    filter: String,
    #[serde(default)]
    show_hidden: bool,
    #[serde(default)]
    sort: String,
    #[serde(default)]
    sort_reverse: bool,
    #[serde(default)]
    linemode: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    selected: Vec<String>,
    #[serde(default)]
    history: Vec<String>,
    #[serde(default)]
    history_pos: usize,
}

/// The session file's spelling of a sort order.
fn sort_key(sort: Sort) -> &'static str {
    match sort {
        Sort::Name => "name",
        Sort::Natural => "natural",
        Sort::Size => "size",
        Sort::Time => "mtime",
        Sort::Btime => "btime",
        Sort::Extension => "extension",
        Sort::Random => "random",
    }
}

/// The session file's spelling of a linemode.
fn linemode_key(linemode: Linemode) -> &'static str {
    match linemode {
        Linemode::Size => "size",
        Linemode::Permissions => "permissions",
        Linemode::Btime => "btime",
        Linemode::Mtime => "mtime",
        Linemode::Owner => "owner",
        Linemode::Detail => "detail",
        Linemode::None => "none",
    }
}

fn session_dir() -> Option<PathBuf> {
    config::config_dir().map(|dir| dir.join("sessions"))
}

/// Reject names that would escape the sessions directory.
fn session_path(name: &str) -> Option<PathBuf> {
    if name.is_empty() || name == "." || name == ".." || name.contains('/') {
        return None;
    }
    Some(session_dir()?.join(name))
}

fn load_session(name: &str) -> Option<SessionFile> {
    let path = session_path(name)?;
    let text = fs::read_to_string(path).ok()?;
    let file: SessionFile = toml::from_str(&text).ok()?;
    (file.version == SESSION_VERSION).then_some(file)
}

/// nnn keeps its command history at `<config>/.history`.
const SHELL_HISTORY_MAX: usize = 16;

/// Drop the oldest commands so the history stays at `SHELL_HISTORY_MAX`.
fn cap_shell_history(history: &mut Vec<String>) {
    if history.len() > SHELL_HISTORY_MAX {
        history.drain(..history.len() - SHELL_HISTORY_MAX);
    }
}

fn shell_history_path() -> Option<PathBuf> {
    config::config_dir().map(|dir| dir.join(".history"))
}

/// Read one command per line, keeping at most the newest entries.
fn load_shell_history(path: &Path) -> Option<Vec<String>> {
    let text = fs::read_to_string(path).ok()?;
    let mut history: Vec<String> = text
        .lines()
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect();
    cap_shell_history(&mut history);
    Some(history)
}

/// Append a command, moving a repeat to the end, and cap the list like nnn.
fn push_shell_history(history: &mut Vec<String>, cmd: &str) {
    if cmd.is_empty() {
        return;
    }
    if let Some(pos) = history.iter().position(|entry| entry == cmd) {
        history.remove(pos);
    }
    history.push(cmd.to_string());
    cap_shell_history(history);
}

/// nnn's Up/Down behavior: Up starts at the newest and wraps at the oldest;
/// Down starts at the oldest and wraps at the newest.
fn shell_history_step(len: usize, pos: Option<usize>, up: bool) -> Option<usize> {
    if len == 0 {
        return None;
    }
    match (pos, up) {
        (None, true) => Some(len - 1),
        (None, false) => Some(0),
        (Some(0), true) => Some(len - 1),
        (Some(i), true) => Some(i.saturating_sub(1)),
        (Some(i), false) => Some((i + 1) % len),
    }
}

/// One row in the `Tab` (spot/info) overlay.
enum InfoLine {
    Section(&'static str),
    Field(&'static str, String),
    Text(String),
}

/// Metadata shown by the `Tab` (spot/info) overlay.
struct Info {
    lines: Vec<InfoLine>,
}

/// The properties overlay, with an editable octal permissions field.
struct Properties {
    paths: Vec<PathBuf>,
    name: String,
    path: String,
    kind: String,
    size: String,
    modified: String,
    owner: String,
    mode: String,
    input: Input,
}

#[derive(Clone, Copy, PartialEq)]
enum OpenWithPurpose {
    Open,
    SetDefault,
}

/// The modal open-with menu (`O`, `O` + default-app option).
struct OpenWith {
    paths: Vec<PathBuf>,
    options: Vec<openwith::Opener>,
    index: usize,
    purpose: OpenWithPurpose,
    /// Extra metadata used only when the menu sets a default application.
    defaults: Vec<defaultapp::Candidate>,
}

const UNDO_LIMIT: usize = 100;

/// A completed file operation that can be reversed with `u`.
#[derive(Clone)]
enum UndoRecord {
    /// Rename or move: `(new path, old path)` pairs.
    Move { pairs: Vec<(PathBuf, PathBuf)> },
    /// Copy or link: remove these newly created paths.
    Create { paths: Vec<PathBuf> },
    /// Trash: restore these `.trashinfo` files.
    Trash { infos: Vec<PathBuf> },
    /// chmod: restore these permissions.
    Mode { entries: Vec<(PathBuf, u32)> },
}

impl UndoRecord {
    fn label(&self) -> &'static str {
        match self {
            Self::Move { .. } => "rename/move",
            Self::Create { .. } => "copy/link",
            Self::Trash { .. } => "trash",
            Self::Mode { .. } => "chmod",
        }
    }
}

/// What `open` should do for the current selection or hovered entry.
#[derive(Debug, PartialEq)]
enum OpenAction {
    Nothing,
    Pick,
    EnterDirectory(PathBuf),
    External(Vec<PathBuf>),
}

/// Picker mode wins over normal opening (even for directories). Otherwise a
/// lone directory is entered and everything else is opened externally. Like
/// yazi, opening acts on the whole selection when there is one.
fn open_action(chooser: bool, targets: Vec<PathBuf>) -> OpenAction {
    if targets.is_empty() {
        OpenAction::Nothing
    } else if chooser {
        OpenAction::Pick
    } else if targets.len() == 1 && targets[0].is_dir() {
        OpenAction::EnterDirectory(targets[0].clone())
    } else {
        OpenAction::External(targets)
    }
}

pub struct App {
    config: Config,
    cwd: PathBuf,
    entries: Vec<Entry>,
    state: ListState,
    filter: String,
    /// `-g`/`-z` or `/` inside the filter prompt select the filter style.
    filter_mode: FilterMode,
    /// `:` inside the filter prompt cycles smart/explicit case handling.
    filter_case: FilterCase,
    show_hidden: bool,
    show_preview: bool,
    /// `-i`: append `file -b`'s description to the status line.
    show_file_info: bool,
    /// Cached `file -b` output, keyed by path and mtime.
    file_info_cache: Option<(PathBuf, Option<SystemTime>, String)>,
    sort: Sort,
    sort_reverse: bool,
    selected: BTreeSet<PathBuf>,
    yank: Option<(Vec<PathBuf>, bool)>, // (paths, is_cut)
    mode: Mode,
    pending: Vec<KeyChord>,
    visual: Option<Visual>,
    completions: Vec<Completion>,
    completion_index: usize,
    search: Option<Search>,
    search_rx: Option<Receiver<SearchMsg>>,
    search_cancel: Option<mpsc::Sender<()>>,
    find_query: String,
    find_forward: bool,
    find_origin: Option<usize>,
    last_find: Option<String>,
    linemode: Linemode,
    history: Vec<PathBuf>,
    history_pos: usize,
    /// Saved directory marks, keyed by a single character.
    marks: BTreeMap<char, PathBuf>,
    /// Where marks are persisted (`<config>/marks`).
    marks_path: Option<PathBuf>,
    /// Set by `mark_set`/`mark_jump` while waiting for the mark key.
    mark_pending: Option<MarkOp>,
    input: Input,
    /// Vim-style normal mode for rename prompts; Esc enters it, `i`/`a` leave it.
    prompt_normal: bool,
    /// Characterwise visual mode inside the rename prompt's normal mode.
    prompt_visual: bool,
    prompt_op: Option<char>,
    prompt_yank: String,
    shell_block: bool,
    /// Shell commands run this session (oldest first, at most 16).
    shell_history: Vec<String>,
    /// Index while browsing `shell_history`; `None` when editing a new one.
    shell_history_pos: Option<usize>,
    /// `-f`: load and save the shell history at `<config>/.history`.
    shell_history_file: Option<PathBuf>,
    status: String,
    /// Help overlay: index of the top visible row.
    help_scroll: usize,
    /// Help overlay: visible row count, updated while drawing.
    help_page: usize,
    /// Help overlay: committed search query.
    help_query: String,
    /// Help overlay: index of the current search match.
    help_match: Option<usize>,
    /// Help overlay: true while the `/` query is being typed.
    help_search: bool,
    focus: Option<String>,
    page: usize,
    /// Lines moved per mouse-wheel tick (`-l`).
    scroll_lines: usize,
    /// `-t`: lock the terminal after this many idle seconds.
    lock_after: Option<u64>,
    /// Move to the next entry after toggling a selection (`-J` disables it).
    auto_advance: bool,
    tabs: Vec<TabSnapshot>,
    tab_index: usize,
    tab_name: Option<String>,
    /// `-S`: save the session under this name when nnnyaz exits.
    session_name: Option<String>,
    info: Option<Info>,
    info_cursor: usize,
    info_scroll: usize,
    info_from_tasks: bool,
    properties: Option<Properties>,
    /// Reversible file operations, oldest first; `u` pops the last one.
    undo: Vec<UndoRecord>,
    open_with: Option<OpenWith>,
    tasks: Vec<Task>,
    task_next_id: usize,
    task_cursor: usize,
    pending_delete: Option<DeleteMode>,
    /// Session name awaiting a `y` confirmation in the load list.
    pending_session_delete: Option<String>,
    quit_warned: bool,
    /// `-Q`: quit without the running-task warning.
    confirm_quit: bool,
    /// `-o`: `Action::Enter` only descends into directories.
    open_on_enter_only: bool,
    /// `-n`: nnn's type-to-nav (persistent filter) behavior.
    type_to_nav: bool,
    /// `-A`: disable type-to-nav directory auto-entry.
    type_to_nav_autoenter: bool,
    /// `-e`: open text files in the editor instead of the external opener.
    open_text_in_editor: bool,
    /// `-E`: use `$EDITOR` (not `$VISUAL`) for internal undetached edits.
    internal_editor: bool,
    /// `-c`: run the opener attached to the terminal instead of detaching it.
    cli_opener: bool,
    /// Set when picker mode chooses an entry; the run loop exits at the next
    /// opportunity.
    quit: bool,
    /// Where `quit_cwd` writes the current directory for a shell wrapper.
    cwd_file: Option<PathBuf>,
    /// Where picker mode writes selected paths (`-` means stdout).
    chooser_file: Option<PathBuf>,
    /// Separate picker paths with NUL instead of newline (`-0`).
    chooser_null: bool,
    /// Deferred `-p -` output, flushed after the terminal is restored.
    chooser_stdout: Option<Vec<u8>>,
    /// Local UTC offset captured at startup (before any threads spawn), used
    /// to render mtimes in local time without shelling out to `date`.
    local_offset: time::UtcOffset,
    preview: Preview,
    list: List<'static>,
    list_dirty: bool,
    list_width: u16,
    // Layout rectangles from the last frame, used for mouse hit-testing.
    title_area: Rect,
    list_area: Rect,
    preview_area: Rect,
    tab_spans: Vec<(u16, u16)>,
}

// ───────────────────────── helpers ─────────────────────────

fn remove(p: &Path) -> io::Result<()> {
    if fs::symlink_metadata(p)?.is_dir() {
        fs::remove_dir_all(p)
    } else {
        fs::remove_file(p)
    }
}

/// A directory cannot be copied into itself.
fn check_copy_recursion(src: &Path, dst: &Path) -> io::Result<()> {
    if dst.starts_with(src) {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "cannot copy a directory into itself",
        ))
    } else {
        Ok(())
    }
}

fn copy_rec(src: &Path, dst: &Path) -> io::Result<()> {
    if fs::symlink_metadata(src)?.is_dir() {
        check_copy_recursion(src, dst)?;
        fs::create_dir_all(dst)?;
        for e in fs::read_dir(src)? {
            let e = e?;
            copy_rec(&e.path(), &dst.join(e.file_name()))?;
        }
        Ok(())
    } else {
        fs::copy(src, dst).map(|_| ())
    }
}

fn unique(mut p: PathBuf) -> PathBuf {
    while p.exists() {
        let mut s = p.into_os_string();
        s.push(".copy");
        p = PathBuf::from(s);
    }
    p
}

/// Validate the names typed into a bulk-rename buffer and return the
/// source→destination pairs that actually change.
fn bulk_rename_plan(
    sources: &[PathBuf],
    names: &[String],
) -> Result<Vec<(PathBuf, PathBuf)>, String> {
    if sources.len() != names.len() {
        return Err(format!(
            "expected {} name(s), found {} — nothing was renamed",
            sources.len(),
            names.len()
        ));
    }
    let mut destinations = Vec::with_capacity(names.len());
    let mut seen = BTreeSet::new();
    for (i, name) in names.iter().enumerate() {
        if name.is_empty() {
            return Err(format!("line {}: empty name", i + 1));
        }
        if name == "." || name == ".." || name.contains('/') || name.contains('\0') {
            return Err(format!("line {}: invalid name '{name}'", i + 1));
        }
        let Some(parent) = sources[i].parent() else {
            return Err(format!("line {}: cannot find the parent directory", i + 1));
        };
        let dst = parent.join(name);
        if !seen.insert(dst.clone()) {
            return Err(format!("line {}: duplicate name '{name}'", i + 1));
        }
        destinations.push(dst);
    }
    let source_set: BTreeSet<&PathBuf> = sources.iter().collect();
    for (i, dst) in destinations.iter().enumerate() {
        if dst != &sources[i] && !source_set.contains(dst) && fs::symlink_metadata(dst).is_ok() {
            return Err(format!("'{}' already exists", names[i]));
        }
    }
    Ok(sources
        .iter()
        .cloned()
        .zip(destinations)
        .filter(|(src, dst)| src != dst)
        .collect())
}

/// Ignore unset or whitespace-only environment values.
fn nonblank(value: Option<&str>) -> Option<String> {
    value.filter(|v| !v.trim().is_empty()).map(str::to_string)
}

/// Pick the editor for internal edits. `-E` prefers `$EDITOR`; otherwise
/// `$VISUAL` wins, then `$EDITOR`, then `vi` (nnn's order).
fn pick_internal_editor(internal: bool, visual: Option<&str>, editor: Option<&str>) -> String {
    if internal {
        nonblank(editor)
    } else {
        nonblank(visual).or_else(|| nonblank(editor))
    }
    .unwrap_or_else(|| "vi".into())
}

/// The external opener: nnnyaz's `OPENER`, then nnn's `NNN_OPENER`, then the
/// platform default. Blank values are ignored.
fn opener_command(opener: Option<&str>, nnn_opener: Option<&str>) -> String {
    nonblank(opener)
        .or_else(|| nonblank(nnn_opener))
        .unwrap_or_else(|| {
            if cfg!(target_os = "macos") {
                "open".into()
            } else {
                "xdg-open".into()
            }
        })
}

/// The terminal locker for `-t`: `$NNN_LOCKER`, else nnn's platform default.
fn locker_command(nnn_locker: Option<&str>) -> String {
    nnn_locker
        .filter(|v| !v.trim().is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            if cfg!(target_os = "macos") {
                "bashlock"
            } else if cfg!(any(
                target_os = "freebsd",
                target_os = "openbsd",
                target_os = "netbsd",
                target_os = "dragonfly"
            )) {
                "lock"
            } else if cfg!(target_os = "haiku") {
                "peaclock"
            } else {
                "vlock"
            }
            .into()
        })
}

/// Apply a bulk rename through temporary names, so swaps like `a ↔ b` work.
/// If a later step fails, restore the untouched temporary files where their
/// original names are free instead of overwriting anything.
fn apply_bulk_rename(plan: &[(PathBuf, PathBuf)]) -> io::Result<()> {
    let pid = std::process::id();
    let mut staged: Vec<(PathBuf, PathBuf)> = Vec::with_capacity(plan.len());
    for (i, (src, _)) in plan.iter().enumerate() {
        let Some(parent) = src.parent() else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "source has no parent directory",
            ));
        };
        let mut suffix = 0usize;
        let mut temp = parent.join(format!(".nnnyaz-rename-{pid}-{i}"));
        while fs::symlink_metadata(&temp).is_ok() {
            suffix += 1;
            temp = parent.join(format!(".nnnyaz-rename-{pid}-{i}-{suffix}"));
        }
        if let Err(e) = fs::rename(src, &temp) {
            restore_staged(&staged);
            return Err(e);
        }
        staged.push((temp, src.clone()));
    }
    for (i, (temp, _)) in staged.iter().enumerate() {
        if let Err(e) = fs::rename(temp, &plan[i].1) {
            let leftovers = restore_staged(&staged[i..]);
            if leftovers.is_empty() {
                return Err(e);
            }
            return Err(io::Error::new(
                e.kind(),
                format!(
                    "{e}; left {} temporary file(s), starting with {}",
                    leftovers.len(),
                    leftovers[0].display()
                ),
            ));
        }
    }
    Ok(())
}

fn restore_staged(staged: &[(PathBuf, PathBuf)]) -> Vec<PathBuf> {
    let mut leftovers = Vec::new();
    for (temp, original) in staged.iter().rev() {
        if fs::symlink_metadata(temp).is_err() {
            continue;
        }
        if fs::symlink_metadata(original).is_err() && fs::rename(temp, original).is_ok() {
            continue;
        }
        leftovers.push(temp.clone());
    }
    leftovers
}

fn extension(name: &str) -> String {
    Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase()
}

/// Smart-case substring match: lowercase needles ignore case, mixed/upper
/// needles are case-sensitive (mirrors Yazi's `--smart` matching).
fn smart_contains(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    if needle.chars().any(|c| c.is_ascii_uppercase()) {
        haystack.contains(needle)
    } else {
        haystack.to_lowercase().contains(&needle.to_lowercase())
    }
}

/// nnn's fuzzy normalization: spaces, underscores, and hyphens compare equal.
fn fuzzy_norm(c: char) -> char {
    match c {
        ' ' | '_' | '-' => ' ',
        c => c,
    }
}

/// Greedy fuzzy match returning nnn's score (lower is better) when every
/// needle character appears in order. `None` means no match.
fn fuzzy_score(haystack: &str, needle: &str, sensitive: bool) -> Option<i64> {
    if needle.is_empty() {
        return Some(0);
    }
    let prepare = |s: &str| -> Vec<char> {
        if sensitive {
            s.chars().collect()
        } else {
            s.chars()
                .flat_map(|c| c.to_lowercase())
                .collect::<Vec<char>>()
        }
    };
    let hay = prepare(haystack);
    let pat = prepare(needle);
    let mut positions = Vec::with_capacity(pat.len());
    let mut p = 0;
    for (i, c) in hay.iter().enumerate() {
        if p < pat.len() && fuzzy_norm(*c) == fuzzy_norm(pat[p]) {
            positions.push(i);
            p += 1;
        }
    }
    if p != pat.len() {
        return None;
    }
    let first = positions[0];
    let last = positions[positions.len() - 1];
    let span = last - first + 1;
    let gaps = span - pat.len();
    let mut consec = 0;
    let mut word_starts = 0;
    for (i, pos) in positions.iter().enumerate() {
        if i > 0 && *pos == positions[i - 1] + 1 {
            consec += 1;
        }
        if *pos == 0 || fuzzy_norm(hay[pos - 1]) == ' ' {
            word_starts += 1;
        }
    }
    Some((gaps * 1000 + first * 100 + (span - consec) * 10) as i64 - word_starts as i64 * 5)
}

/// Collect metadata for a directory in parallel when it is large. Each worker
/// handles a contiguous chunk and the results are concatenated in readdir
/// order, so the list is identical to the sequential path. Below the threshold
/// we stay sequential to avoid thread startup cost on small directories.
fn entries_for(paths: Vec<(PathBuf, String)>) -> Vec<Entry> {
    const PARALLEL_THRESHOLD: usize = 512;
    if paths.len() < PARALLEL_THRESHOLD {
        return paths
            .into_iter()
            .filter_map(|(path, name)| entry_for(path, name))
            .collect();
    }
    let threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .clamp(1, 16);
    let chunk_size = paths.len().div_ceil(threads);
    let mut remaining = paths.into_iter();
    let chunks: Vec<Vec<_>> = std::iter::repeat_with(|| {
        remaining
            .by_ref()
            .take(chunk_size)
            .collect::<Vec<(PathBuf, String)>>()
    })
    .take_while(|chunk| !chunk.is_empty())
    .collect();
    std::thread::scope(|scope| {
        let workers: Vec<_> = chunks
            .into_iter()
            .map(|chunk| {
                scope.spawn(move || {
                    chunk
                        .into_iter()
                        .filter_map(|(path, name)| entry_for(path, name))
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        let mut out = Vec::new();
        for worker in workers {
            out.extend(worker.join().expect("entry worker panicked"));
        }
        out
    })
}

fn entry_for(path: PathBuf, name: String) -> Option<Entry> {
    let lmd = fs::symlink_metadata(&path).ok();
    let is_symlink = lmd
        .as_ref()
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false);
    let link_target = if is_symlink {
        fs::read_link(&path).ok()
    } else {
        None
    };
    // Non-symlinks can reuse the lstat result; only symlinks need a second
    // call to stat the target. This halves the syscalls in a big directory.
    let md = if is_symlink {
        fs::metadata(&path).ok().or(lmd)?
    } else {
        lmd?
    };
    Some(Entry {
        name,
        path,
        is_dir: md.is_dir(),
        link_target,
        size: md.len(),
        modified: md.modified().ok(),
        created: md.created().ok(),
        mode: md.mode(),
        uid: md.uid(),
        gid: md.gid(),
    })
}

/// Order the which-key entries according to Yazi's `[which]` settings.
///
/// Yazi compares keys/descriptions with its natural-sort comparator, applies
/// transliteration when configured, and leaves the original order alone for
/// `sort_by = "none"` (including `sort_reverse`).
fn sort_which_items(
    items: &mut [(String, String)],
    by: WhichSortBy,
    sensitive: bool,
    reverse: bool,
    translit: bool,
) {
    if by == WhichSortBy::None {
        return;
    }
    let field = |item: &(String, String)| match by {
        WhichSortBy::Key => item.0.clone(),
        WhichSortBy::Desc => item.1.clone(),
        WhichSortBy::None => String::new(),
    };
    items.sort_by(|a, b| {
        let (a, b) = (field(a), field(b));
        let order = if translit {
            natural_cmp(
                &translit::transliterate(&a),
                &translit::transliterate(&b),
                sensitive,
            )
        } else {
            natural_cmp(&a, &b, sensitive)
        };
        if reverse {
            order.reverse()
        } else {
            order
        }
    });
}

fn natural_cmp(a: &str, b: &str, sensitive: bool) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let mut ai = a.chars().peekable();
    let mut bi = b.chars().peekable();
    loop {
        match (ai.peek().copied(), bi.peek().copied()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(x), Some(y)) => {
                if x.is_ascii_digit() && y.is_ascii_digit() {
                    let mut an = String::new();
                    while let Some(c) = ai.peek().copied().filter(|c| c.is_ascii_digit()) {
                        an.push(c);
                        ai.next();
                    }
                    let mut bn = String::new();
                    while let Some(c) = bi.peek().copied().filter(|c| c.is_ascii_digit()) {
                        bn.push(c);
                        bi.next();
                    }
                    let an = an.trim_start_matches('0');
                    let bn = bn.trim_start_matches('0');
                    let ord = an.len().cmp(&bn.len()).then_with(|| an.cmp(bn));
                    if ord != Ordering::Equal {
                        return ord;
                    }
                } else {
                    let ord = if sensitive {
                        x.cmp(&y)
                    } else {
                        x.to_ascii_lowercase().cmp(&y.to_ascii_lowercase())
                    };
                    if ord != Ordering::Equal {
                        return ord;
                    }
                    ai.next();
                    bi.next();
                }
            }
        }
    }
}

/// Turn relative pane weights (Yazi-style) into percentages that sum to 100.
fn ratio_percentages((list, preview): (u16, u16)) -> (u16, u16) {
    let total = u32::from(list) + u32::from(preview);
    if total == 0 {
        return (50, 50);
    }
    let first = ((u32::from(list) * 100) / total).clamp(1, 99) as u16;
    (first, 100 - first)
}

/// Parse the properties editor's octal field, accepting an optional `0o`.
fn octal_mode(input: &str) -> Option<u32> {
    let raw = input.trim();
    let raw = raw.strip_prefix("0o").unwrap_or(raw);
    u32::from_str_radix(raw, 8).ok().filter(|m| *m <= 0o7777)
}

fn permissions(mode: u32) -> String {
    let bits = mode & 0o777;
    let mut out = String::with_capacity(9);
    for shift in [6, 3, 0] {
        let b = (bits >> shift) & 0o7;
        out.push(if b & 0o4 != 0 { 'r' } else { '-' });
        out.push(if b & 0o2 != 0 { 'w' } else { '-' });
        out.push(if b & 0o1 != 0 { 'x' } else { '-' });
    }
    out
}

/// `ls`/nnn-style mode string such as `drwxr-xr-x` or `-rw-r--r--`.
fn mode_string(mode: u32) -> String {
    let kind = match mode & 0o170000 {
        0o040000 => 'd',
        0o120000 => 'l',
        0o010000 => 'p',
        0o020000 => 'c',
        0o060000 => 'b',
        0o140000 => 's',
        _ => '-',
    };
    let mut out = String::with_capacity(10);
    out.push(kind);
    let bits = mode & 0o777;
    for (i, shift) in [6, 3, 0].into_iter().enumerate() {
        let b = (bits >> shift) & 0o7;
        out.push(if b & 0o4 != 0 { 'r' } else { '-' });
        out.push(if b & 0o2 != 0 { 'w' } else { '-' });
        let special = match i {
            0 => mode & 0o4000 != 0,
            1 => mode & 0o2000 != 0,
            _ => mode & 0o1000 != 0,
        };
        let x = if b & 0o1 != 0 { 'x' } else { '-' };
        out.push(if special {
            match (i, x) {
                (2, 'x') => 't',
                (2, _) => 'T',
                (_, 'x') => 's',
                (_, _) => 'S',
            }
        } else {
            x
        });
    }
    out
}

fn format_age(t: Option<SystemTime>) -> String {
    let Some(t) = t else {
        return "-".into();
    };
    let secs = match SystemTime::now().duration_since(t) {
        Ok(d) => d.as_secs(),
        Err(_) => return "future".into(),
    };
    const MIN: u64 = 60;
    const HOUR: u64 = 60 * MIN;
    const DAY: u64 = 24 * HOUR;
    const WEEK: u64 = 7 * DAY;
    const MONTH: u64 = 30 * DAY;
    const YEAR: u64 = 365 * DAY;
    match secs {
        0..=59 => "now".into(),
        60..=3599 => format!("{}m", secs / MIN),
        3600..=86399 => format!("{}h", secs / HOUR),
        86400..=604799 => format!("{}d", secs / DAY),
        604800..=2591999 => format!("{}w", secs / WEEK),
        2592000..=31535999 => format!("{}mo", secs / MONTH),
        _ => format!("{}y", secs / YEAR),
    }
}

/// Absolute local timestamp, via `date` (no timezone crate in the tree).
fn format_time(t: Option<SystemTime>) -> String {
    let Some(t) = t else {
        return "-".into();
    };
    let secs = t
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    match Command::new("date")
        .arg("-d")
        .arg(format!("@{secs}"))
        .arg("+%Y-%m-%d %H:%M:%S")
        .output()
    {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).trim().to_string(),
        _ => format!("@{secs}"),
    }
}

/// Cache of uid/gid → name lookups, keyed by (`/etc/passwd` or `/etc/group`, id).
type IdCache = HashMap<(String, u32), Option<String>>;

/// Look up a uid/gid name in `/etc/passwd` or `/etc/group` (field 2).
///
/// Results (including misses) are cached: the status line asks for the
/// hovered entry's owner and group on every frame, and re-reading the files
/// each time would be needlessly expensive.
fn id_name(file: &str, id: u32) -> Option<String> {
    static CACHE: OnceLock<Mutex<IdCache>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let key = (file.to_string(), id);
    if let Ok(c) = cache.lock() {
        if let Some(hit) = c.get(&key) {
            return hit.clone();
        }
    }
    let name = id_lookup(file, id);
    if let Ok(mut c) = cache.lock() {
        c.insert(key, name.clone());
    }
    name
}

fn id_lookup(file: &str, id: u32) -> Option<String> {
    let text = fs::read_to_string(file).ok()?;
    for line in text.lines() {
        let mut parts = line.split(':');
        let name = parts.next()?;
        if parts.nth(1)?.parse::<u32>().ok() == Some(id) {
            return Some(name.to_string());
        }
    }
    None
}

/// Local `YYYY-MM-DD HH:MM` timestamp for the status line, like nnn.
fn format_mtime(t: Option<SystemTime>, offset: time::UtcOffset) -> String {
    let Some(t) = t else {
        return "-".into();
    };
    let Ok(age) = t.duration_since(SystemTime::UNIX_EPOCH) else {
        return "-".into();
    };
    let Ok(dt) = time::OffsetDateTime::from_unix_timestamp(age.as_secs() as i64) else {
        return "-".into();
    };
    let dt = dt.to_offset(offset);
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}",
        dt.year(),
        dt.month() as u8,
        dt.day(),
        dt.hour(),
        dt.minute()
    )
}

/// nnn-style trailing field: the symlink target (`->foo`) for links, the
/// extension (`.txt`) for files, and nothing for directories.
fn extension_label(entry: &Entry, md: Option<&fs::Metadata>) -> String {
    if md.map(|m| m.file_type().is_symlink()).unwrap_or(false) {
        return fs::read_link(&entry.path)
            .map(|t| format!("->{}", t.display()))
            .unwrap_or_default();
    }
    if entry.is_dir {
        return String::new();
    }
    match entry.name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() && !ext.is_empty() => format!(".{ext}"),
        _ => String::new(),
    }
}

fn format_duration(secs: f64) -> String {
    let total = secs.max(0.0) as u64;
    let (h, m, s) = (total / 3600, (total % 3600) / 60, total % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

#[derive(Default)]
struct VideoInfo {
    width: Option<u32>,
    height: Option<u32>,
    duration: Option<f64>,
    codec: Option<String>,
}

/// Resolution, duration and codec of a video, via `ffprobe` when installed.
fn video_info(path: &Path) -> VideoInfo {
    let mut info = VideoInfo::default();
    let Ok(out) = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=width,height,codec_name:format=duration",
            "-of",
            "default=noprint_wrappers=1",
        ])
        .arg(path)
        .output()
    else {
        return info;
    };
    if !out.status.success() {
        return info;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    for line in text.lines() {
        if let Some(v) = line.strip_prefix("width=") {
            info.width = v.trim().parse::<u32>().ok();
        } else if let Some(v) = line.strip_prefix("height=") {
            info.height = v.trim().parse::<u32>().ok();
        } else if let Some(v) = line.strip_prefix("duration=") {
            info.duration = v.trim().parse::<f64>().ok();
        } else if let Some(v) = line.strip_prefix("codec_name=") {
            info.codec = Some(v.trim().to_string());
        }
    }
    info
}

/// Recursively total the regular files under `path`, stopping after `limit`
/// so a huge tree can't freeze the UI. The bool is false when the walk was
/// cut short (shown as `(?)`, like yazi's live folder size).
fn dir_size(path: &Path, limit: Duration) -> (u64, bool) {
    let start = std::time::Instant::now();
    let mut total = 0u64;
    let mut stack = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        if start.elapsed() > limit {
            return (total, false);
        }
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        for ent in rd.flatten() {
            let Ok(ft) = ent.file_type() else {
                continue;
            };
            if ft.is_dir() {
                stack.push(ent.path());
            } else if ft.is_file() {
                if let Ok(meta) = ent.metadata() {
                    total = total.saturating_add(meta.len());
                }
            }
        }
    }
    (total, true)
}

fn truncate_chars(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(n.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

/// Relative path from `base` to `target` (both absolute), e.g. `../Pictures/x`.
fn relative_path(base: &Path, target: &Path) -> PathBuf {
    let base: Vec<_> = base.components().collect();
    let target: Vec<_> = target.components().collect();
    let mut i = 0;
    while i < base.len() && i < target.len() && base[i] == target[i] {
        i += 1;
    }
    let mut out = PathBuf::new();
    for _ in i..base.len() {
        out.push("..");
    }
    for c in &target[i..] {
        out.push(c.as_os_str());
    }
    if out.as_os_str().is_empty() {
        out.push(".");
    }
    out
}

/// Encode a path as a `file://` URI suitable for `text/uri-list` clipboards.
fn file_uri(path: &Path) -> String {
    use std::os::unix::ffi::OsStrExt;
    let mut out = String::from("file://");
    for &b in path.as_os_str().as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Decode a `file://` URI back into a path (percent-decoding included).
fn uri_path(uri: &str) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    let rest = uri.strip_prefix("file://")?;
    let rest = if rest.starts_with('/') {
        rest
    } else {
        &rest[rest.find('/')?..]
    };
    let bytes = rest.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok();
            if let Some(v) = hex.and_then(|s| u8::from_str_radix(s, 16).ok()) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    Some(PathBuf::from(std::ffi::OsString::from_vec(out)))
}

// ───────────────────────── trash ─────────────────────────

/// Freedesktop trash root (`$XDG_DATA_HOME/Trash` or `~/.local/share/Trash`).
fn trash_root() -> Option<PathBuf> {
    if let Some(dir) = env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(dir).join("Trash"));
    }
    env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share/Trash"))
}

fn trash_files_dir() -> Option<PathBuf> {
    trash_root().map(|root| root.join("files"))
}

fn trash_info_dir() -> Option<PathBuf> {
    trash_root().map(|root| root.join("info"))
}

/// The trash directory as the app sees it (canonicalized when possible).
fn trash_view_path() -> Option<PathBuf> {
    let files = trash_files_dir()?;
    Some(fs::canonicalize(&files).unwrap_or(files))
}

fn ensure_trash_dirs() -> io::Result<(PathBuf, PathBuf)> {
    let root = trash_root().ok_or_else(|| {
        io::Error::new(io::ErrorKind::NotFound, "HOME and XDG_DATA_HOME are unset")
    })?;
    let files = root.join("files");
    let info = root.join("info");
    fs::create_dir_all(&files)?;
    fs::create_dir_all(&info)?;
    Ok((files, info))
}

/// Percent-encode a path for the `Path=` key of a `.trashinfo` file.
fn percent_encode_path(path: &Path) -> String {
    use std::os::unix::ffi::OsStrExt;
    let mut out = String::new();
    for &b in path.as_os_str().as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn percent_decode_path(value: &str) -> PathBuf {
    use std::os::unix::ffi::OsStringExt;
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(v) = u8::from_str_radix(hex, 16) {
                    out.push(v);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    PathBuf::from(std::ffi::OsString::from_vec(out))
}

fn deletion_date() -> String {
    Command::new("date")
        .arg("+%Y-%m-%dT%H:%M:%S")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_else(|| "1970-01-01T00:00:00".into())
}

#[derive(Clone)]
struct TrashInfo {
    name: String,
    original: PathBuf,
    date: String,
}

fn parse_trashinfo(path: &Path) -> Option<TrashInfo> {
    let text = fs::read_to_string(path).ok()?;
    let mut original = None;
    let mut date = String::new();
    for line in text.lines() {
        if let Some(v) = line.strip_prefix("Path=") {
            original = Some(percent_decode_path(v.trim_end()));
        } else if let Some(v) = line.strip_prefix("DeletionDate=") {
            date = v.trim().to_string();
        }
    }
    let name = path
        .file_name()?
        .to_string_lossy()
        .strip_suffix(".trashinfo")?
        .to_string();
    Some(TrashInfo {
        name,
        original: original?,
        date,
    })
}

fn trash_info_for_name(name: &OsStr) -> Option<PathBuf> {
    let info = trash_info_dir()?;
    let mut file = name.to_os_string();
    file.push(".trashinfo");
    let path = info.join(file);
    path.is_file().then_some(path)
}

/// Reserve a unique slot in the trash and write its `.trashinfo` file.
/// Returns `(path inside files/, path of the .trashinfo)`.
fn prepare_trash(path: &Path) -> io::Result<(PathBuf, PathBuf)> {
    let (files, info) = ensure_trash_dirs()?;
    if let Some(root) = trash_root() {
        if path.starts_with(&root) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "already in the trash",
            ));
        }
    }
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "cannot trash a root path"))?;

    let mut candidate = name.to_os_string();
    let mut n = 1usize;
    let (mut dst, mut info_path) = {
        let mut info_name = candidate.clone();
        info_name.push(".trashinfo");
        (files.join(&candidate), info.join(info_name))
    };
    while dst.exists() || info_path.exists() {
        candidate = name.to_os_string();
        candidate.push(format!(".{n}"));
        let mut info_name = candidate.clone();
        info_name.push(".trashinfo");
        dst = files.join(&candidate);
        info_path = info.join(info_name);
        n += 1;
    }

    let original = if path.is_absolute() {
        path.to_path_buf()
    } else {
        env::current_dir()?.join(path)
    };
    let body = format!(
        "[Trash Info]\nPath={}\nDeletionDate={}\n",
        percent_encode_path(&original),
        deletion_date()
    );
    fs::write(&info_path, body)?;
    Ok((dst, info_path))
}

fn unique_restore(path: PathBuf) -> PathBuf {
    if !path.exists() {
        return path;
    }
    let base = path;
    let mut n = 1usize;
    loop {
        let mut candidate = base.clone().into_os_string();
        if n == 1 {
            candidate.push(".restored");
        } else {
            candidate.push(format!(".restored.{n}"));
        }
        let candidate = PathBuf::from(candidate);
        if !candidate.exists() {
            return candidate;
        }
        n += 1;
    }
}

fn restore_trash(info_path: &Path) -> io::Result<PathBuf> {
    let info = parse_trashinfo(info_path)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid .trashinfo file"))?;
    let files = trash_files_dir()
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "trash is unavailable"))?;
    let src = files.join(&info.name);
    let target = unique_restore(info.original);
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    match fs::rename(&src, &target) {
        Ok(()) => {}
        Err(_) => {
            copy_rec(&src, &target)?;
            remove(&src)?;
        }
    }
    let _ = fs::remove_file(info_path);
    Ok(target)
}

// ───────────────────────── tasks ─────────────────────────

#[derive(Clone, Copy, PartialEq, Eq)]
enum TaskKind {
    Copy,
    Move,
    Delete,
    Trash,
    Restore,
    EmptyTrash,
    Link,
    Hardlink,
    Shell,
    Undo,
}

impl TaskKind {
    fn label(self) -> &'static str {
        match self {
            TaskKind::Copy => "copy",
            TaskKind::Move => "move",
            TaskKind::Delete => "delete",
            TaskKind::Trash => "trash",
            TaskKind::Restore => "restore",
            TaskKind::EmptyTrash => "empty trash",
            TaskKind::Link => "symlink",
            TaskKind::Hardlink => "hardlink",
            TaskKind::Shell => "shell",
            TaskKind::Undo => "undo",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TaskStatus {
    Running,
    Done,
    Failed,
    Cancelled,
}

impl TaskStatus {
    fn label(self) -> &'static str {
        match self {
            TaskStatus::Running => "running",
            TaskStatus::Done => "done",
            TaskStatus::Failed => "failed",
            TaskStatus::Cancelled => "cancelled",
        }
    }
}

#[derive(Clone, Default)]
struct TaskProgress {
    total: usize,
    done: usize,
    current: String,
    errors: Vec<String>,
    output: Vec<String>,
}

struct TaskState {
    status: TaskStatus,
    progress: TaskProgress,
    /// Set by workers when the operation succeeded far enough to be undone.
    undo: Option<UndoRecord>,
}

struct Task {
    id: usize,
    kind: TaskKind,
    title: String,
    state: Arc<Mutex<TaskState>>,
    cancel: Arc<AtomicBool>,
    started: Instant,
    finished: Option<Instant>,
}

enum TaskOp {
    Paste {
        pairs: Vec<(PathBuf, PathBuf)>,
        cut: bool,
        record_undo: bool,
    },
    Delete {
        paths: Vec<PathBuf>,
    },
    DeleteTrash {
        paths: Vec<PathBuf>,
        infos: Vec<PathBuf>,
    },
    Trash {
        paths: Vec<PathBuf>,
    },
    Restore {
        infos: Vec<PathBuf>,
    },
    EmptyTrash,
    Link {
        pairs: Vec<(PathBuf, PathBuf)>,
        relative: bool,
    },
    Hardlink {
        pairs: Vec<(PathBuf, PathBuf)>,
    },
    Shell {
        command: String,
        cwd: PathBuf,
    },
    Undo {
        record: UndoRecord,
    },
}

fn task_lock(state: &Arc<Mutex<TaskState>>) -> Option<std::sync::MutexGuard<'_, TaskState>> {
    state.lock().ok()
}

fn task_set_total(state: &Arc<Mutex<TaskState>>, total: usize) {
    if let Some(mut s) = task_lock(state) {
        s.progress.total = total;
    }
}

fn task_add(state: &Arc<Mutex<TaskState>>, n: usize) {
    if let Some(mut s) = task_lock(state) {
        s.progress.done = s.progress.done.saturating_add(n);
    }
}

fn task_current(state: &Arc<Mutex<TaskState>>, path: &Path) {
    if let Some(mut s) = task_lock(state) {
        s.progress.current = path.display().to_string();
    }
}

fn task_error(state: &Arc<Mutex<TaskState>>, message: String) {
    if let Some(mut s) = task_lock(state) {
        if s.progress.errors.len() < 50 {
            s.progress.errors.push(message);
        }
    }
}

fn task_output(state: &Arc<Mutex<TaskState>>, text: &str) {
    if let Some(mut s) = task_lock(state) {
        for line in text.lines() {
            if s.progress.output.len() >= 200 {
                break;
            }
            s.progress.output.push(line.to_string());
        }
    }
}

fn task_cancelled(cancel: &AtomicBool) -> bool {
    cancel.load(Ordering::Relaxed)
}

fn cancelled_error() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, "cancelled")
}

fn task_percent(progress: &TaskProgress) -> u16 {
    if progress.total == 0 {
        return if progress.done > 0 { 100 } else { 0 };
    }
    ((progress.done.min(progress.total) * 100) / progress.total) as u16
}

fn progress_bar(percent: u16, width: usize) -> String {
    let filled = (percent as usize * width / 100).min(width);
    format!("{}{}", "█".repeat(filled), "░".repeat(width - filled))
}

const TASK_COUNT_LIMIT: usize = 200_000;

/// Count entries in a tree (without following symlinks), capped so a huge
/// directory cannot spend forever just preparing a progress total.
fn count_tree(paths: &[PathBuf]) -> usize {
    let mut total = 0usize;
    let mut stack: Vec<PathBuf> = paths.to_vec();
    while let Some(path) = stack.pop() {
        total += 1;
        if total >= TASK_COUNT_LIMIT {
            break;
        }
        if let Ok(md) = fs::symlink_metadata(&path) {
            if md.is_dir() {
                if let Ok(rd) = fs::read_dir(&path) {
                    for entry in rd.flatten() {
                        stack.push(entry.path());
                    }
                }
            }
        }
    }
    total
}

fn copy_task(
    src: &Path,
    dst: &Path,
    state: &Arc<Mutex<TaskState>>,
    cancel: &AtomicBool,
) -> io::Result<()> {
    if task_cancelled(cancel) {
        return Err(cancelled_error());
    }
    let md = fs::symlink_metadata(src)?;
    if md.is_dir() {
        check_copy_recursion(src, dst)?;
        fs::create_dir_all(dst)?;
        task_add(state, 1);
        for entry in fs::read_dir(src)? {
            let entry = entry?;
            copy_task(&entry.path(), &dst.join(entry.file_name()), state, cancel)?;
        }
        Ok(())
    } else {
        task_current(state, src);
        fs::copy(src, dst)?;
        task_add(state, 1);
        Ok(())
    }
}

/// Remove a path without touching progress (used after a cross-device copy).
fn remove_raw(path: &Path) -> io::Result<()> {
    if fs::symlink_metadata(path)?.is_dir() {
        for entry in fs::read_dir(path)? {
            remove_raw(&entry?.path())?;
        }
        fs::remove_dir(path)
    } else {
        fs::remove_file(path)
    }
}

fn remove_task(path: &Path, state: &Arc<Mutex<TaskState>>, cancel: &AtomicBool) -> io::Result<()> {
    if task_cancelled(cancel) {
        return Err(cancelled_error());
    }
    let md = fs::symlink_metadata(path)?;
    if md.is_dir() {
        for entry in fs::read_dir(path)? {
            let entry = entry?;
            remove_task(&entry.path(), state, cancel)?;
        }
        fs::remove_dir(path)?;
    } else {
        fs::remove_file(path)?;
    }
    task_add(state, 1);
    Ok(())
}

fn run_task(op: TaskOp, state: &Arc<Mutex<TaskState>>, cancel: &Arc<AtomicBool>) {
    let result = match op {
        TaskOp::Paste {
            pairs,
            cut,
            record_undo,
        } => run_paste(pairs, cut, record_undo, state, cancel),
        TaskOp::Delete { paths } => run_delete(paths, state, cancel),
        TaskOp::DeleteTrash { paths, infos } => run_delete_trash(paths, infos, state, cancel),
        TaskOp::Trash { paths } => run_trash(paths, state, cancel),
        TaskOp::Restore { infos } => run_restore(infos, state, cancel),
        TaskOp::EmptyTrash => run_empty_trash(state, cancel),
        TaskOp::Link { pairs, relative } => run_link(pairs, relative, state, cancel),
        TaskOp::Hardlink { pairs } => run_hardlink(pairs, state, cancel),
        TaskOp::Shell { command, cwd } => run_shell_task(command, cwd, state, cancel),
        TaskOp::Undo { record } => run_undo(record, state, cancel),
    };
    if let Some(mut s) = task_lock(state) {
        s.status = if task_cancelled(cancel) {
            TaskStatus::Cancelled
        } else if result.is_ok() {
            TaskStatus::Done
        } else {
            TaskStatus::Failed
        };
        if let Err(e) = result {
            if s.progress.errors.len() < 50 {
                s.progress.errors.push(e.to_string());
            }
        }
    }
}

fn run_paste(
    pairs: Vec<(PathBuf, PathBuf)>,
    cut: bool,
    record_undo: bool,
    state: &Arc<Mutex<TaskState>>,
    cancel: &Arc<AtomicBool>,
) -> io::Result<()> {
    let counts: Vec<usize> = pairs
        .iter()
        .map(|(src, _)| count_tree(std::slice::from_ref(src)))
        .collect();
    task_set_total(state, counts.iter().sum());
    let mut first_err = None;
    let mut moved: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut created: Vec<PathBuf> = Vec::new();
    for (i, (src, dst)) in pairs.iter().enumerate() {
        if task_cancelled(cancel) {
            return Err(cancelled_error());
        }
        task_current(state, src);
        let r = if cut {
            match fs::rename(src, dst) {
                Ok(()) => {
                    task_add(state, counts[i]);
                    Ok(())
                }
                Err(_) => copy_task(src, dst, state, cancel).and_then(|_| remove_raw(src)),
            }
        } else {
            copy_task(src, dst, state, cancel)
        };
        if r.is_ok() {
            if cut {
                moved.push((dst.clone(), src.clone()));
            } else {
                created.push(dst.clone());
            }
        }
        if let Err(e) = r {
            if task_cancelled(cancel) {
                return Err(cancelled_error());
            }
            task_error(state, format!("{}: {e}", src.display()));
            first_err.get_or_insert(e);
        }
    }
    if record_undo {
        if let Some(mut s) = task_lock(state) {
            if cut && !moved.is_empty() {
                s.undo = Some(UndoRecord::Move { pairs: moved });
            } else if !cut && !created.is_empty() {
                s.undo = Some(UndoRecord::Create { paths: created });
            }
        }
    }
    first_err.map_or(Ok(()), Err)
}

fn run_delete(
    paths: Vec<PathBuf>,
    state: &Arc<Mutex<TaskState>>,
    cancel: &Arc<AtomicBool>,
) -> io::Result<()> {
    task_set_total(state, count_tree(&paths));
    let mut first_err = None;
    for path in &paths {
        if task_cancelled(cancel) {
            return Err(cancelled_error());
        }
        task_current(state, path);
        if let Err(e) = remove_task(path, state, cancel) {
            if task_cancelled(cancel) {
                return Err(cancelled_error());
            }
            task_error(state, format!("{}: {e}", path.display()));
            first_err.get_or_insert(e);
        }
    }
    first_err.map_or(Ok(()), Err)
}

fn run_delete_trash(
    paths: Vec<PathBuf>,
    infos: Vec<PathBuf>,
    state: &Arc<Mutex<TaskState>>,
    cancel: &Arc<AtomicBool>,
) -> io::Result<()> {
    task_set_total(state, count_tree(&paths) + infos.len());
    let mut first_err = None;
    for path in &paths {
        if task_cancelled(cancel) {
            return Err(cancelled_error());
        }
        task_current(state, path);
        if let Err(e) = remove_task(path, state, cancel) {
            if task_cancelled(cancel) {
                return Err(cancelled_error());
            }
            task_error(state, format!("{}: {e}", path.display()));
            first_err.get_or_insert(e);
        }
    }
    for info in &infos {
        if task_cancelled(cancel) {
            return Err(cancelled_error());
        }
        if let Err(e) = fs::remove_file(info) {
            if e.kind() != io::ErrorKind::NotFound {
                task_error(state, format!("{}: {e}", info.display()));
                first_err.get_or_insert(e);
            }
        }
        task_add(state, 1);
    }
    first_err.map_or(Ok(()), Err)
}

fn run_trash(
    paths: Vec<PathBuf>,
    state: &Arc<Mutex<TaskState>>,
    cancel: &Arc<AtomicBool>,
) -> io::Result<()> {
    let counts: Vec<usize> = paths
        .iter()
        .map(|path| count_tree(std::slice::from_ref(path)))
        .collect();
    task_set_total(state, counts.iter().sum());
    let mut first_err = None;
    let mut undone: Vec<PathBuf> = Vec::new();
    for (i, path) in paths.iter().enumerate() {
        if task_cancelled(cancel) {
            return Err(cancelled_error());
        }
        task_current(state, path);
        let (dst, info) = match prepare_trash(path) {
            Ok(v) => v,
            Err(e) => {
                task_error(state, format!("{}: {e}", path.display()));
                first_err.get_or_insert(e);
                continue;
            }
        };
        let r = match fs::rename(path, &dst) {
            Ok(()) => {
                task_add(state, counts[i]);
                undone.push(info.clone());
                Ok(())
            }
            Err(_) => match copy_task(path, &dst, state, cancel) {
                Ok(()) => match remove_raw(path) {
                    Ok(()) => {
                        undone.push(info.clone());
                        Ok(())
                    }
                    Err(e) => Err(e),
                },
                Err(e) => {
                    let _ = remove_raw(&dst);
                    Err(e)
                }
            },
        };
        if let Err(e) = r {
            let _ = fs::remove_file(&info);
            if task_cancelled(cancel) {
                return Err(cancelled_error());
            }
            task_error(state, format!("{}: {e}", path.display()));
            first_err.get_or_insert(e);
        }
    }
    if !undone.is_empty() {
        if let Some(mut s) = task_lock(state) {
            s.undo = Some(UndoRecord::Trash { infos: undone });
        }
    }
    first_err.map_or(Ok(()), Err)
}

fn run_restore(
    infos: Vec<PathBuf>,
    state: &Arc<Mutex<TaskState>>,
    cancel: &Arc<AtomicBool>,
) -> io::Result<()> {
    task_set_total(state, infos.len());
    let mut first_err = None;
    for info in &infos {
        if task_cancelled(cancel) {
            return Err(cancelled_error());
        }
        task_current(state, info);
        if let Err(e) = restore_trash(info) {
            if task_cancelled(cancel) {
                return Err(cancelled_error());
            }
            task_error(state, format!("{}: {e}", info.display()));
            first_err.get_or_insert(e);
        }
        task_add(state, 1);
    }
    first_err.map_or(Ok(()), Err)
}

fn run_empty_trash(state: &Arc<Mutex<TaskState>>, cancel: &Arc<AtomicBool>) -> io::Result<()> {
    let (files, info) = ensure_trash_dirs()?;
    let mut paths = Vec::new();
    if let Ok(rd) = fs::read_dir(&files) {
        for entry in rd.flatten() {
            paths.push(entry.path());
        }
    }
    let mut infos = Vec::new();
    if let Ok(rd) = fs::read_dir(&info) {
        for entry in rd.flatten() {
            infos.push(entry.path());
        }
    }
    task_set_total(state, count_tree(&paths) + infos.len());
    let mut first_err = None;
    for path in &paths {
        if task_cancelled(cancel) {
            return Err(cancelled_error());
        }
        task_current(state, path);
        if let Err(e) = remove_task(path, state, cancel) {
            if task_cancelled(cancel) {
                return Err(cancelled_error());
            }
            task_error(state, format!("{}: {e}", path.display()));
            first_err.get_or_insert(e);
        }
    }
    for info_path in &infos {
        if task_cancelled(cancel) {
            return Err(cancelled_error());
        }
        if let Err(e) = fs::remove_file(info_path) {
            if e.kind() != io::ErrorKind::NotFound {
                task_error(state, format!("{}: {e}", info_path.display()));
                first_err.get_or_insert(e);
            }
        }
        task_add(state, 1);
    }
    first_err.map_or(Ok(()), Err)
}

fn run_link(
    pairs: Vec<(PathBuf, PathBuf)>,
    relative: bool,
    state: &Arc<Mutex<TaskState>>,
    cancel: &Arc<AtomicBool>,
) -> io::Result<()> {
    task_set_total(state, pairs.len());
    let mut first_err = None;
    let mut created: Vec<PathBuf> = Vec::new();
    for (src, dst) in &pairs {
        if task_cancelled(cancel) {
            return Err(cancelled_error());
        }
        task_current(state, src);
        let target = if relative {
            relative_path(dst.parent().unwrap_or(Path::new(".")), src)
        } else {
            src.clone()
        };
        if let Err(e) = std::os::unix::fs::symlink(&target, dst) {
            task_error(state, format!("{}: {e}", dst.display()));
            first_err.get_or_insert(e);
        } else {
            created.push(dst.clone());
        }
        task_add(state, 1);
    }
    if !created.is_empty() {
        if let Some(mut s) = task_lock(state) {
            s.undo = Some(UndoRecord::Create { paths: created });
        }
    }
    first_err.map_or(Ok(()), Err)
}

fn run_hardlink(
    pairs: Vec<(PathBuf, PathBuf)>,
    state: &Arc<Mutex<TaskState>>,
    cancel: &Arc<AtomicBool>,
) -> io::Result<()> {
    task_set_total(state, pairs.len());
    let mut first_err = None;
    let mut created: Vec<PathBuf> = Vec::new();
    for (src, dst) in &pairs {
        if task_cancelled(cancel) {
            return Err(cancelled_error());
        }
        task_current(state, src);
        if let Err(e) = fs::hard_link(src, dst) {
            task_error(state, format!("{}: {e}", dst.display()));
            first_err.get_or_insert(e);
        } else {
            created.push(dst.clone());
        }
        task_add(state, 1);
    }
    if !created.is_empty() {
        if let Some(mut s) = task_lock(state) {
            s.undo = Some(UndoRecord::Create { paths: created });
        }
    }
    first_err.map_or(Ok(()), Err)
}

fn undo_step(
    state: &Arc<Mutex<TaskState>>,
    path: &Path,
    result: io::Result<()>,
    first_err: &mut Option<io::Error>,
) {
    task_current(state, path);
    if let Err(e) = result {
        if e.kind() != io::ErrorKind::NotFound {
            task_error(state, format!("{}: {e}", path.display()));
            first_err.get_or_insert(e);
        }
    }
    task_add(state, 1);
}

/// Apply an undo record in the background. Missing targets are treated as
/// already undone; anything that cannot be safely reversed stays on the stack.
/// In particular, a move is never undone over an existing file.
fn run_undo(
    record: UndoRecord,
    state: &Arc<Mutex<TaskState>>,
    cancel: &Arc<AtomicBool>,
) -> io::Result<()> {
    let total = match &record {
        UndoRecord::Move { pairs } => pairs.len(),
        UndoRecord::Create { paths } => paths.len(),
        UndoRecord::Trash { infos } => infos.len(),
        UndoRecord::Mode { entries } => entries.len(),
    };
    task_set_total(state, total);
    let mut first_err = None;

    let remaining = match record {
        UndoRecord::Move { pairs } => {
            let mut pending = Vec::new();
            for (new, old) in pairs {
                if task_cancelled(cancel) {
                    pending.push((new, old));
                    break;
                }
                if fs::symlink_metadata(&new).is_err() {
                    undo_step(state, &new, Ok(()), &mut first_err);
                    continue;
                }
                if fs::symlink_metadata(&old).is_ok() {
                    let err = io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        format!("destination exists: {}", old.display()),
                    );
                    undo_step(state, &new, Err(err), &mut first_err);
                    pending.push((new, old));
                    continue;
                }
                let r = fs::rename(&new, &old);
                if r.is_err() {
                    pending.push((new.clone(), old));
                }
                undo_step(state, &new, r, &mut first_err);
            }
            (!pending.is_empty()).then_some(UndoRecord::Move { pairs: pending })
        }
        UndoRecord::Create { paths } => {
            let mut pending = Vec::new();
            for path in paths {
                if task_cancelled(cancel) {
                    pending.push(path);
                    break;
                }
                if fs::symlink_metadata(&path).is_err() {
                    undo_step(state, &path, Ok(()), &mut first_err);
                    continue;
                }
                let r = remove_raw(&path);
                if r.is_err() {
                    pending.push(path.clone());
                }
                undo_step(state, &path, r, &mut first_err);
            }
            (!pending.is_empty()).then_some(UndoRecord::Create { paths: pending })
        }
        UndoRecord::Trash { infos } => {
            let mut pending = Vec::new();
            for info in infos {
                if task_cancelled(cancel) {
                    pending.push(info);
                    break;
                }
                if fs::symlink_metadata(&info).is_err() {
                    undo_step(state, &info, Ok(()), &mut first_err);
                    continue;
                }
                let r = restore_trash(&info).map(|_| ());
                if r.is_err() {
                    pending.push(info.clone());
                }
                undo_step(state, &info, r, &mut first_err);
            }
            (!pending.is_empty()).then_some(UndoRecord::Trash { infos: pending })
        }
        UndoRecord::Mode { entries } => {
            let mut pending = Vec::new();
            for (path, mode) in entries {
                if task_cancelled(cancel) {
                    pending.push((path, mode));
                    break;
                }
                if fs::symlink_metadata(&path).is_err() {
                    undo_step(state, &path, Ok(()), &mut first_err);
                    continue;
                }
                let r = fs::set_permissions(&path, fs::Permissions::from_mode(mode));
                if r.is_err() {
                    pending.push((path.clone(), mode));
                }
                undo_step(state, &path, r, &mut first_err);
            }
            (!pending.is_empty()).then_some(UndoRecord::Mode { entries: pending })
        }
    };
    if let Some(mut s) = task_lock(state) {
        s.undo = remaining;
    }
    first_err.map_or(Ok(()), Err)
}

/// Run a background shell command (`;`), capturing its output for the task
/// inspector. `:` uses the blocking path instead and hands over the terminal.
fn run_shell_task(
    command: String,
    cwd: PathBuf,
    state: &Arc<Mutex<TaskState>>,
    cancel: &Arc<AtomicBool>,
) -> io::Result<()> {
    if task_cancelled(cancel) {
        return Err(cancelled_error());
    }
    task_current(state, &cwd);
    task_set_total(state, 1);
    let shell = env::var("SHELL").unwrap_or_else(|_| "/bin/sh".into());
    let output = Command::new(&shell)
        .arg("-c")
        .arg(&command)
        .current_dir(&cwd)
        .stdin(Stdio::null())
        .output()?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !stdout.trim().is_empty() {
        task_output(state, stdout.trim_end());
    }
    if !stderr.trim().is_empty() {
        task_output(state, stderr.trim_end());
    }
    task_add(state, 1);
    if task_cancelled(cancel) {
        return Err(cancelled_error());
    }
    if output.status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!("exited with {}", output.status)))
    }
}

// ───────────────────────── app ─────────────────────────

/// Command-line options. nnnyaz has no argument-parser dependency, so this stays
/// deliberately small: one optional starting path, `--cwd-file`, the picker
/// options (`--chooser-file` / `-p`, `-0`), `--help` / `--version`, and nnn's
/// `-H` / `-T` startup overrides.
#[derive(Debug, Default, PartialEq)]
struct Cli {
    path: Option<PathBuf>,
    cwd_file: Option<PathBuf>,
    chooser_file: Option<PathBuf>,
    chooser_null: bool,
    help: bool,
    version: bool,
    /// `--generate-config`: print a commented default config and exit.
    generate_config: bool,
    /// `--check-config`: report config warnings without starting the TUI.
    check_config: bool,
    /// `--update`: download the newest release and replace this binary.
    update: bool,
    /// `-H`: show hidden files at startup.
    show_hidden: bool,
    /// `-T key`: startup sort order and direction.
    sort: Option<(Sort, bool)>,
    /// `-l n`: lines moved per mouse-wheel scroll.
    scroll_lines: Option<usize>,
    /// `-t secs`: lock the terminal after this many idle seconds.
    lock_after: Option<u64>,
    /// `-i`: show `file -b` output for the hovered entry in the status line.
    show_file_info: bool,
    /// `-d`: start in nnn's detail linemode.
    detail: bool,
    /// `-U`: start with the owner linemode.
    show_owner: bool,
    /// `-J`: keep the cursor on an entry after toggling its selection.
    no_auto_advance: bool,
    /// `-b key`: start in a bookmark (ignored when a path is given).
    bookmark: Option<String>,
    /// `-Q`: skip the running-task quit warning.
    no_confirm_quit: bool,
    /// `-o`: only Enter opens files; `l`/`→` just enter directories.
    open_on_enter_only: bool,
    /// `-s name`: load a named session (`@` is the last session).
    session: Option<String>,
    /// `-S`: save the session on exit.
    persistent_session: bool,
    /// `-n`: start in type-to-nav mode (nnn's persistent filter mode).
    type_to_nav: bool,
    /// `-A`: do not auto-enter a directory when the filter matches only it.
    no_autoenter: bool,
    /// `-g`: use regex matching for filters.
    regex_filter: bool,
    /// `-z`: use fuzzy matching for filters.
    fuzzy_filter: bool,
    /// `-e`: open text files in `$VISUAL`/`$EDITOR`/`vi`.
    editor_text: bool,
    /// `-E`: use `$EDITOR` (not `$VISUAL`) for internal undetached edits.
    internal_editor: bool,
    /// `-c`: run `NNN_OPENER` attached to the terminal (nnn's CLI-only opener).
    cli_opener: bool,
    /// `-f`: keep a persistent shell command history.
    history: bool,
    /// `-K`: print keymap collisions and exit.
    key_collisions: bool,
}

/// Parse nnn's `-T` sort key. Lowercase sorts ascending, uppercase reverses;
/// `d` (disk usage) falls back to apparent size because nnnyaz only tracks the
/// latter.
fn parse_sort_key(key: &str) -> Result<(Sort, bool), String> {
    let ch = key
        .chars()
        .next()
        .ok_or_else(|| "-T requires a sort key".to_string())?;
    if key.chars().count() != 1 {
        return Err(format!("-T: expected one sort key, got '{key}'"));
    }
    let reverse = ch.is_ascii_uppercase();
    let sort = match ch.to_ascii_lowercase() {
        'a' | 'd' | 's' => Sort::Size,
        'e' => Sort::Extension,
        't' => Sort::Time,
        'v' => Sort::Natural,
        'r' => return Err("-T: 'r' is not a sort key; use an uppercase key to reverse".into()),
        other => {
            return Err(format!(
                "-T: unknown sort key '{other}' (expected a, d, e, s, t, or v)"
            ))
        }
    };
    Ok((sort, reverse))
}

/// Parse nnn's `-l` mouse-wheel line count.
fn parse_scroll_lines(value: &str) -> Result<usize, String> {
    value
        .parse::<usize>()
        .map_err(|_| format!("-l: expected a non-negative number, got '{value}'"))
}

/// Parse `-t`: a non-negative idle timeout in seconds; 0 disables locking.
fn parse_lock_after(value: &str) -> Result<Option<u64>, String> {
    let secs = value
        .parse::<u64>()
        .map_err(|_| format!("-t: expected a number of seconds, got '{value}'"))?;
    Ok((secs > 0).then_some(secs))
}

/// Print the command-line help that `-h` / `--help` shows.
fn print_help() {
    println!(
        "\
nnnyaz — a small nnn/Yazi-style terminal file manager

Usage: nnnyaz [OPTIONS] [PATH]

Arguments:
  [PATH]  Starting directory or file [default: .]

Options:
  -h, --help                 Print this help and exit
  -V, --version              Print the version and exit
      --generate-config      Print a commented default config.toml and exit
      --check-config         Report config warnings and exit (1 if any)
      --update               Download the newest release and replace this binary
      --cwd-file <PATH>      Write the current directory here on Q
      --chooser-file <PATH>  Picker mode: write chosen paths here
  -p <PATH>                  Alias for --chooser-file (- writes to stdout)
  -0, --null                 Separate picker paths with NUL instead of newline
  -H, --hidden               Show hidden files at startup
  -i, --file-info            Show the hovered file's type in the status line
  -d, --detail               Start with the detail linemode
  -U, --owner                Start with the owner linemode
  -J, --no-auto-advance      Keep the cursor after toggling a selection
  -b <KEY>, --bookmark <KEY> Start in a bookmark (ignored if PATH is given)
  -Q, --no-confirm-quit      Quit without warning about running tasks
  -o, --open-on-enter        Only Enter opens files (l/→ just enter directories)
  -n, --type-to-nav          Start in type-to-nav (persistent filter) mode
  -A, --no-autoenter         Do not auto-enter a lone matching directory
  -g, --regex                Use regex filters (default: smart substring)
  -z, --fuzzy                Use fuzzy filters
  -e, --editor               Open text files in $VISUAL/$EDITOR/vi
  -E, --internal-editor      Use $EDITOR (not $VISUAL) for internal edits
  -c, --cli-opener           Run NNN_OPENER in the terminal (trumps -e)
  -f, --history              Keep a persistent shell command history
  -K, --key-collisions       Report keymap collisions and exit
  -u, --use-selection        Accepted for nnn compatibility (nnnyaz always uses the selection)
  -R, --no-rollover          Accepted for nnn compatibility (nnnyaz never rolls over)
  -s <NAME>, --session <NAME> Load a session (@ is the last session)
  -S, --persistent-session   Save the session on exit
  -T <KEY>, --sort <KEY>     Sort order: a/d/s size, e extension, t time,
                             v natural; an uppercase key reverses
  -l <N>, --scroll <N>       Lines moved per mouse-wheel scroll [default: 1]
  -t <N>, --lock-after <N>   Lock the terminal after N idle seconds

Environment:
  NNNYAZ_CWD_FILE      Default for --cwd-file
  NNNYAZ_CHOOSER_FILE  Default for --chooser-file
  NNNYAZ_CONFIG_HOME   Configuration directory (default: $XDG_CONFIG_HOME/nnnyaz)
  NNNYAZ_IMAGE_PROTOCOL  Force kitty, sixel, or none
  NNN_LOCKER           Terminal locker for -t (default: vlock)"
    );
}

/// Parse nnnyaz's command line. `--cwd-file <path>` and `--cwd-file=<path>` are
/// accepted; so are `--chooser-file <path>`, `--chooser-file=<path>`, nnn's
/// `-p <path>` (or `-p<path>`), `-0` for NUL-separated picker output, and
/// `-h`/`--help` or `-V`/`--version`. The first non-option argument is the
/// starting path.
fn parse_cli<I: IntoIterator<Item = OsString>>(args: I) -> Result<Cli, String> {
    let mut cli = Cli::default();
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        let text = arg.to_string_lossy();
        if text == "-h" || text == "--help" {
            cli.help = true;
        } else if text == "-V" || text == "--version" {
            cli.version = true;
        } else if text == "--generate-config" {
            cli.generate_config = true;
        } else if text == "--check-config" {
            cli.check_config = true;
        } else if text == "--update" {
            cli.update = true;
        } else if text == "-H" || text == "--hidden" {
            cli.show_hidden = true;
        } else if text == "-i" || text == "--file-info" {
            cli.show_file_info = true;
        } else if text == "-d" || text == "--detail" {
            cli.detail = true;
        } else if text == "-U" || text == "--owner" {
            cli.show_owner = true;
        } else if text == "-J" || text == "--no-auto-advance" {
            cli.no_auto_advance = true;
        } else if text == "-b" || text == "--bookmark" {
            let value = args
                .next()
                .ok_or_else(|| "-b requires a bookmark key".to_string())?;
            let value = value.to_string_lossy().into_owned();
            if value.is_empty() {
                return Err("-b requires a bookmark key".into());
            }
            cli.bookmark = Some(value);
        } else if text == "-Q" || text == "--no-confirm-quit" {
            cli.no_confirm_quit = true;
        } else if text == "-o" || text == "--open-on-enter" {
            cli.open_on_enter_only = true;
        } else if text == "-n" || text == "--type-to-nav" {
            cli.type_to_nav = true;
        } else if text == "-A" || text == "--no-autoenter" {
            cli.no_autoenter = true;
        } else if text == "-g" || text == "--regex" {
            cli.regex_filter = true;
        } else if text == "-z" || text == "--fuzzy" {
            cli.fuzzy_filter = true;
        } else if text == "-e" || text == "--editor" {
            cli.editor_text = true;
        } else if text == "-E" || text == "--internal-editor" {
            cli.internal_editor = true;
        } else if text == "-c" || text == "--cli-opener" {
            cli.cli_opener = true;
        } else if text == "-f" || text == "--history" {
            cli.history = true;
        } else if text == "-K" || text == "--key-collisions" {
            cli.key_collisions = true;
        } else if text == "-u" || text == "--use-selection" {
            // nnnyaz already acts on the selection without prompting, so nnn's
            // `-u` is accepted as a compatibility no-op.
        } else if text == "-R" || text == "--no-rollover" {
            // nnnyaz never rolls over at the edges (Yazi behavior); accept nnn's
            // flag so scripts written for nnn keep working.
        } else if text == "-S" || text == "--persistent-session" {
            cli.persistent_session = true;
        } else if text == "-s" || text == "--session" {
            let value = args
                .next()
                .ok_or_else(|| "-s requires a session name".to_string())?;
            let value = value.to_string_lossy().into_owned();
            if value.is_empty() {
                return Err("-s requires a session name".into());
            }
            cli.session = Some(value);
        } else if let Some(value) = text.strip_prefix("--session=") {
            if value.is_empty() {
                return Err("-s requires a session name".into());
            }
            cli.session = Some(value.to_string());
        } else if let Some(value) = text.strip_prefix("-s") {
            if value.is_empty() {
                return Err("-s requires a session name".into());
            }
            cli.session = Some(value.to_string());
        } else if let Some(value) = text.strip_prefix("--bookmark=") {
            if value.is_empty() {
                return Err("-b requires a bookmark key".into());
            }
            cli.bookmark = Some(value.to_string());
        } else if let Some(value) = text.strip_prefix("-b") {
            if value.is_empty() {
                return Err("-b requires a bookmark key".into());
            }
            cli.bookmark = Some(value.to_string());
        } else if text == "-T" || text == "--sort" {
            let value = args
                .next()
                .ok_or_else(|| "-T requires a sort key".to_string())?;
            cli.sort = Some(parse_sort_key(&value.to_string_lossy())?);
        } else if let Some(value) = text.strip_prefix("-T") {
            cli.sort = Some(parse_sort_key(value)?);
        } else if let Some(value) = text.strip_prefix("--sort=") {
            cli.sort = Some(parse_sort_key(value)?);
        } else if text == "-l" || text == "--scroll" {
            let value = args
                .next()
                .ok_or_else(|| "-l requires a number".to_string())?;
            cli.scroll_lines = Some(parse_scroll_lines(&value.to_string_lossy())?);
        } else if let Some(value) = text.strip_prefix("-l") {
            cli.scroll_lines = Some(parse_scroll_lines(value)?);
        } else if let Some(value) = text.strip_prefix("--scroll=") {
            cli.scroll_lines = Some(parse_scroll_lines(value)?);
        } else if text == "-t" || text == "--lock-after" {
            let value = args
                .next()
                .ok_or_else(|| "-t requires a number of seconds".to_string())?;
            cli.lock_after = parse_lock_after(&value.to_string_lossy())?;
        } else if let Some(value) = text.strip_prefix("-t") {
            cli.lock_after = parse_lock_after(value)?;
        } else if let Some(value) = text.strip_prefix("--lock-after=") {
            cli.lock_after = parse_lock_after(value)?;
        } else if text == "--cwd-file" {
            let value = args
                .next()
                .ok_or_else(|| "--cwd-file requires a path".to_string())?;
            cli.cwd_file = Some(PathBuf::from(value));
        } else if let Some(value) = text.strip_prefix("--cwd-file=") {
            if value.is_empty() {
                return Err("--cwd-file requires a path".into());
            }
            cli.cwd_file = Some(PathBuf::from(value));
        } else if text == "--chooser-file" {
            let value = args
                .next()
                .ok_or_else(|| "--chooser-file requires a path".to_string())?;
            if value.is_empty() {
                return Err("--chooser-file requires a path".into());
            }
            cli.chooser_file = Some(PathBuf::from(value));
        } else if let Some(value) = text.strip_prefix("--chooser-file=") {
            if value.is_empty() {
                return Err("--chooser-file requires a path".into());
            }
            cli.chooser_file = Some(PathBuf::from(value));
        } else if text == "-p" {
            let value = args
                .next()
                .ok_or_else(|| "-p requires a path".to_string())?;
            if value.is_empty() {
                return Err("-p requires a path".into());
            }
            cli.chooser_file = Some(PathBuf::from(value));
        } else if let Some(value) = text.strip_prefix("-p") {
            if value.is_empty() {
                return Err("-p requires a path".into());
            }
            cli.chooser_file = Some(PathBuf::from(value));
        } else if text == "-0" || text == "--null" {
            cli.chooser_null = true;
        } else if text == "--" {
            if let Some(path) = args.next() {
                if cli.path.replace(PathBuf::from(path)).is_some() {
                    return Err("too many arguments".into());
                }
            }
            if args.next().is_some() {
                return Err("too many arguments".into());
            }
        } else if text.starts_with('-') && text != "-" {
            return Err(format!("unknown option '{text}'"));
        } else if cli.path.replace(PathBuf::from(arg)).is_some() {
            return Err("too many arguments".into());
        }
    }
    if cli.regex_filter && cli.fuzzy_filter {
        return Err("-g and -z are mutually exclusive".into());
    }
    Ok(cli)
}

/// Serialize picker paths: separated by newlines, or by NULs with `-0`.
/// Like Yazi and nnn, the separator goes *between* paths, with no trailing
/// separator.
fn chooser_bytes(paths: &[PathBuf], null: bool) -> Vec<u8> {
    let sep = if null { b'\0' } else { b'\n' };
    let mut out = Vec::new();
    for (i, path) in paths.iter().enumerate() {
        if i > 0 {
            out.push(sep);
        }
        out.extend_from_slice(path.as_os_str().as_bytes());
    }
    out
}

/// Write a small state file atomically: put the new content in a sibling temp
/// file first, then rename it over the target. A crash or a concurrent reader
/// never sees a partially written session, marks, or history file.
fn write_state_file(path: &Path, content: impl AsRef<[u8]>) -> io::Result<()> {
    let mut tmp_name = path.as_os_str().to_os_string();
    tmp_name.push(format!(".tmp-{}", std::process::id()).as_str());
    let tmp = PathBuf::from(tmp_name);
    fs::write(&tmp, content)?;
    match fs::rename(&tmp, path) {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = fs::remove_file(&tmp);
            Err(e)
        }
    }
}

/// Write `cwd` to the cwd file so a shell wrapper can `cd` there after nnnyaz
/// exits. Failures are reported on stderr, which is visible once the terminal
/// is restored, and do not prevent quitting.
fn write_cwd_file(path: &Path, cwd: &Path) {
    if let Err(e) = write_state_file(path, format!("{}\n", cwd.display())) {
        eprintln!("nnnyaz: cannot write cwd file {}: {e}", path.display());
    }
}

/// Read directory marks. Each line is `<key><TAB><path>`; unknown lines are
/// ignored so a partially written file never breaks startup.
fn load_marks(path: &Path) -> Option<BTreeMap<char, PathBuf>> {
    let text = fs::read_to_string(path).ok()?;
    Some(parse_marks(&text))
}

fn parse_marks(text: &str) -> BTreeMap<char, PathBuf> {
    let mut marks = BTreeMap::new();
    for line in text.lines() {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut chars = line.chars();
        let Some(key) = chars.next() else {
            continue;
        };
        let rest: String = chars.collect();
        let rest = rest.strip_prefix('\t').unwrap_or(rest.as_str());
        if rest.is_empty() {
            continue;
        }
        marks.insert(key, PathBuf::from(rest));
    }
    marks
}

fn format_marks(marks: &BTreeMap<char, PathBuf>) -> String {
    let mut out = String::new();
    for (key, path) in marks {
        out.push(*key);
        out.push('\t');
        out.push_str(&path.to_string_lossy());
        out.push('\n');
    }
    out
}

/// nnn's bookmarks directory (`<config>/nnn/bookmarks`), shared with nnn so
/// symlinked bookmarks work in both file managers.
fn bookmarks_dir() -> Option<PathBuf> {
    let base = env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))?;
    Some(base.join("nnn").join("bookmarks"))
}

/// Parse nnn's `NNN_BMS` (`d:$HOME/Docs;u:/tmp`) into key/path pairs.
fn parse_nnn_bms(raw: &str) -> Vec<(char, String)> {
    raw.split(';')
        .filter_map(|item| {
            let (key, path) = item.split_once(':')?;
            let key = key.trim().chars().next()?;
            let path = path.trim();
            (!path.is_empty()).then(|| (key, path.to_string()))
        })
        .collect()
}

/// Expand `~` and resolve relative paths against `base`.
fn expand_path(raw: &str, base: &Path) -> PathBuf {
    if raw.is_empty() {
        return base.to_path_buf();
    }
    if raw == "~" {
        if let Some(h) = env::var_os("HOME") {
            return PathBuf::from(h);
        }
    } else if let Some(rest) = raw.strip_prefix("~/") {
        if let Some(h) = env::var_os("HOME") {
            return PathBuf::from(h).join(rest);
        }
    }
    let p = PathBuf::from(raw);
    if p.is_absolute() {
        p
    } else {
        base.join(p)
    }
}

/// Resolve a bookmark key (from `NNN_BMS`) or a symlink name in nnn's
/// bookmarks directory. Relative `NNN_BMS` paths are anchored at `base`.
fn resolve_bookmark(name: &str, base: &Path) -> Option<PathBuf> {
    if name.contains('/') || name == "." || name == ".." {
        return None;
    }
    if name.chars().count() == 1 {
        let key = name.chars().next().unwrap();
        if let Some((_, raw)) = parse_nnn_bms(&env::var("NNN_BMS").unwrap_or_default())
            .into_iter()
            .find(|(k, _)| *k == key)
        {
            return Some(expand_path(&raw, base));
        }
    }

    let dir = bookmarks_dir()?;
    let candidate = dir.join(name);
    let meta = fs::symlink_metadata(&candidate).ok()?;
    if meta.file_type().is_symlink() {
        let link = fs::read_link(&candidate).ok()?;
        let link = if link.is_absolute() {
            link
        } else {
            dir.join(link)
        };
        Some(fs::canonicalize(&link).unwrap_or(link))
    } else if meta.is_dir() {
        Some(candidate)
    } else {
        None
    }
}

/// Expand Yazi's `{n}` and `{s}` placeholders in a confirm title.
fn confirm_title(template: &str, n: usize) -> String {
    template
        .replace("{n}", &n.to_string())
        .replace("{s}", if n == 1 { "" } else { "s" })
}

/// Format a prompt title as a prefix, tolerating Yazi's trailing colon.
fn title_prefix(title: &str) -> String {
    let title = title.trim().trim_end_matches(':').trim_end();
    if title.is_empty() {
        String::new()
    } else {
        format!("{title}: ")
    }
}

/// Rows shown by the `~` help overlay. An empty key string marks a section.
const HELP_ROWS: &[(&str, &str)] = &[
    ("", "Navigation"),
    ("j/k, ↑/↓", "move"),
    ("gg / G", "top / bottom"),
    ("h/l, ←/→", "parent / open"),
    ("H / L", "history back / forward"),
    ("Ctrl+u/d", "half page"),
    ("Ctrl+b/f", "full page"),
    ("g<Space>", "go to path (live menu)"),
    ("gh gc gd", "home / config / downloads"),
    ("go gp gv", "osu / pictures / videos"),
    ("gf / gt", "follow symlink / trash"),
    ("", "Opening"),
    ("o / Enter", "open"),
    ("O / S-Enter", "open with…"),
    ("e / i", "editor / pager"),
    ("l / →", "enter directory (or open file)"),
    ("O in trash", "restore / empty"),
    ("", "Selection and clipboard"),
    ("Space", "toggle selection"),
    ("Ctrl+a/r", "select all / invert"),
    ("v / V", "visual select / unset"),
    ("y / x", "yank / cut"),
    ("p / P", "paste / paste-force"),
    ("Y / X", "cancel yank"),
    ("Ctrl+y/p", "clipboard copy / paste"),
    ("c …", "copy path / url / dir / name"),
    ("d / D", "trash / delete (confirm)"),
    ("", "Files"),
    ("r / a", "rename / create"),
    ("in rename", "Esc normal mode · Ctrl+y copies name"),
    (
        "in normal",
        "h/l w/b/e 0/$ · x · d/c/y · p/P · i/a · v visual",
    ),
    (
        "in visual",
        "motions extend · d/x · c · y · p/P · r · o · Esc/v exit",
    ),
    ("A", "bulk create"),
    ("b / B", "bookmarks / add this dir"),
    ("' x", "jump to mark x"),
    ("m …", "linemode; m x sets mark"),
    ("_ / Alt+-", "symlink relative / absolute"),
    ("Ctrl+-", "hardlink"),
    ("u", "undo last operation"),
    ("Alt+p", "properties / chmod permissions"),
    ("Alt+d", "set default app"),
    ("", "View"),
    ("J / K", "seek preview"),
    ("+ / - / 0", "zoom in / out / fit"),
    ("T", "toggle preview pane"),
    ("F", "full-screen preview"),
    (".", "hidden files"),
    ("Tab", "info (j/k h/l c c)"),
    ("", "Search and sort"),
    ("f", "filter"),
    ("/ ?", "find next / previous"),
    ("n / N", "next / previous found"),
    ("s / S", "search fd / rg"),
    ("z", "fzf jump"),
    ("Z", "zoxide jump"),
    (",a ,n ,s", "sort name / natural / size"),
    (",m ,b ,e", "sort time / btime / ext"),
    (",r", "sort randomly"),
    ("", "Tabs"),
    ("t t/n", "new tab here / home"),
    ("t r/c/S", "rename / close / session"),
    ("1-9 [ ]", "switch tab"),
    ("{ / }", "swap tab"),
    ("Ctrl+c", "close tab / quit"),
    ("", "Shell and tasks"),
    ("; / :", "shell background / block"),
    ("Ctrl+z", "suspend"),
    ("w", "task manager"),
    ("Ctrl+n", "create"),
    ("", "Help"),
    ("~ / F1", "help"),
    ("j/k, ↑/↓", "scroll"),
    ("g / G", "top / bottom"),
    ("/", "search keys and descriptions"),
    ("n / N", "next / previous match"),
    ("q / Esc / Enter", "close"),
];

/// Split `text` into spans, reversing every case-insensitive occurrence of
/// `query`. ASCII lowering keeps byte offsets stable for slicing.
fn help_spans(text: &str, query: &str, base: Style) -> Vec<Span<'static>> {
    let query = query.trim();
    if query.is_empty() {
        return vec![Span::styled(text.to_string(), base)];
    }
    let hay = text.to_ascii_lowercase();
    let needle = query.to_ascii_lowercase();
    let mut spans = Vec::new();
    let mut start = 0;
    while let Some(pos) = hay[start..].find(&needle) {
        let abs = start + pos;
        if abs > start {
            spans.push(Span::styled(text[start..abs].to_string(), base));
        }
        let end = abs + needle.len();
        spans.push(Span::styled(
            text[abs..end].to_string(),
            base.add_modifier(Modifier::REVERSED),
        ));
        start = end;
    }
    if start < text.len() {
        spans.push(Span::styled(text[start..].to_string(), base));
    }
    spans
}

/// Indices of the help rows whose keys or description contain `query`.
fn help_match_indices(query: &str) -> Vec<usize> {
    let needle = query.trim().to_ascii_lowercase();
    if needle.is_empty() {
        return Vec::new();
    }
    HELP_ROWS
        .iter()
        .enumerate()
        .filter(|(_, (keys, desc))| {
            keys.to_ascii_lowercase().contains(&needle)
                || desc.to_ascii_lowercase().contains(&needle)
        })
        .map(|(index, _)| index)
        .collect()
}

/// The next match, wrapping around. With no current match, forward starts at
/// the first and backward at the last.
fn help_next_match(matches: &[usize], current: Option<usize>, forward: bool) -> Option<usize> {
    if matches.is_empty() {
        return None;
    }
    let next = match current.and_then(|m| matches.iter().position(|&x| x == m)) {
        Some(pos) if forward => matches[(pos + 1) % matches.len()],
        Some(pos) => matches[(pos + matches.len() - 1) % matches.len()],
        None if forward => matches[0],
        None => *matches.last().unwrap(),
    };
    Some(next)
}

/// Resolve a starting path. A directory is used as-is; a file starts the
/// browser in its parent directory and returns the file name to focus on first
/// reload. This mirrors Yazi's `yazi path/to/file` behavior.
fn start_directory_and_focus(start: PathBuf) -> io::Result<(PathBuf, Option<String>)> {
    let start = fs::canonicalize(start)?;
    if start.is_dir() {
        return Ok((start, None));
    }
    let focus = start
        .file_name()
        .map(|name| name.to_string_lossy().into_owned());
    let parent = start
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("/"));
    Ok((parent, focus))
}

impl App {
    pub fn new(loaded: config::Loaded) -> io::Result<Self> {
        let cli = parse_cli(env::args_os().skip(1))
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        if cli.help {
            print_help();
            std::process::exit(0);
        }
        if cli.version {
            println!("nnnyaz {}", env!("CARGO_PKG_VERSION"));
            std::process::exit(0);
        }
        if cli.generate_config {
            print!("{}", config::DEFAULT_CONFIG);
            let _ = io::stdout().flush();
            std::process::exit(0);
        }
        let cwd_file = cli.cwd_file.or_else(|| {
            env::var_os("NNNYAZ_CWD_FILE")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        });
        let chooser_file = cli.chooser_file.or_else(|| {
            env::var_os("NNNYAZ_CHOOSER_FILE")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        });
        let chooser_null = cli.chooser_null;
        let config::Loaded { config, warnings } = loaded;
        if cli.update {
            match update::run() {
                Ok(update::Outcome::UpToDate(version)) => {
                    println!("nnnyaz {version} is already up to date");
                    std::process::exit(0);
                }
                Ok(update::Outcome::Updated { from, to, path }) => {
                    println!("updated nnnyaz {from} -> {to} ({})", path.display());
                    std::process::exit(0);
                }
                Err(err) => {
                    eprintln!("nnnyaz: update failed: {err}");
                    std::process::exit(1);
                }
            }
        }
        if cli.check_config {
            if warnings.is_empty() {
                println!("config: OK");
            } else {
                for warning in &warnings {
                    eprintln!("nnnyaz: {warning}");
                }
                println!("config: {} warning(s)", warnings.len());
                std::process::exit(1);
            }
            std::process::exit(0);
        }
        if cli.key_collisions {
            for warning in &warnings {
                eprintln!("nnnyaz: {warning}");
            }
            for collision in config.keymap.collisions() {
                println!("key collision! [{collision}]");
            }
            std::process::exit(0);
        }
        let start = match (cli.path, &cli.bookmark) {
            (Some(path), _) => path,
            (None, Some(key)) => {
                let base = env::current_dir()?;
                let Some(path) = resolve_bookmark(key, &base) else {
                    eprintln!("nnnyaz: bookmark '{key}' not set");
                    std::process::exit(1);
                };
                if !path.is_dir() {
                    eprintln!(
                        "nnnyaz: bookmark '{key}': {} is not a directory",
                        path.display()
                    );
                    std::process::exit(1);
                }
                path
            }
            (None, None) => env::current_dir()?,
        };
        // A file argument starts in its parent directory with the cursor on the
        // file, like Yazi and yazi.nvim. Directories keep their old behavior.
        let (cwd, initial_focus) = start_directory_and_focus(start)?;
        let status = warnings.join(" · ");
        let mgr = config.mgr;
        let show_hidden = mgr.show_hidden || cli.show_hidden;
        let (sort, sort_reverse) = cli.sort.unwrap_or((mgr.sort, mgr.sort_reverse));
        // `time` refuses to read the local offset once the process is
        // multi-threaded, so capture it now (main is still single-threaded).
        let local_offset = time::UtcOffset::current_local_offset().unwrap_or(time::UtcOffset::UTC);
        let preview_cfg = config.preview.clone();
        yazi::set_cache_dir(preview_cfg.cache_dir.clone());
        let preview_settings = kitty::Settings {
            max: (preview_cfg.max_width, preview_cfg.max_height),
            filter: preview_cfg.image_filter,
            quality: preview_cfg.image_quality,
        };
        let image_delay = std::time::Duration::from_millis(u64::from(preview_cfg.image_delay));
        let marks_path = config::config_dir().map(|dir| dir.join("marks"));
        let marks = marks_path
            .as_deref()
            .and_then(load_marks)
            .unwrap_or_default();
        let shell_history_file = cli.history.then(shell_history_path).flatten();
        let shell_history = shell_history_file
            .as_deref()
            .and_then(load_shell_history)
            .unwrap_or_default();
        let mut app = App {
            config,
            cwd: cwd.clone(),
            entries: vec![],
            state: ListState::default(),
            filter: String::new(),
            filter_mode: if cli.regex_filter {
                FilterMode::Regex
            } else if cli.fuzzy_filter {
                FilterMode::Fuzzy
            } else {
                FilterMode::String
            },
            filter_case: FilterCase::Smart,
            show_hidden,
            show_preview: mgr.show_preview,
            show_file_info: cli.show_file_info,
            file_info_cache: None,
            sort,
            sort_reverse,
            selected: BTreeSet::new(),
            yank: None,
            mode: Mode::Normal,
            pending: Vec::new(),
            visual: None,
            completions: Vec::new(),
            completion_index: 0,
            search: None,
            search_rx: None,
            search_cancel: None,
            find_query: String::new(),
            find_forward: true,
            find_origin: None,
            last_find: None,
            linemode: if cli.detail {
                Linemode::Detail
            } else if cli.show_owner {
                Linemode::Owner
            } else {
                mgr.linemode
            },
            history: vec![cwd],
            history_pos: 0,
            marks,
            marks_path,
            mark_pending: None,
            input: Input::default(),
            prompt_normal: false,
            prompt_visual: false,
            prompt_op: None,
            prompt_yank: String::new(),
            shell_block: false,
            shell_history,
            shell_history_pos: None,
            shell_history_file,
            status,
            help_scroll: 0,
            help_page: 10,
            help_query: String::new(),
            help_match: None,
            help_search: false,
            focus: initial_focus,
            page: 10,
            scroll_lines: cli.scroll_lines.unwrap_or(1),
            lock_after: cli.lock_after,
            auto_advance: !cli.no_auto_advance,
            tabs: Vec::new(),
            tab_index: 0,
            tab_name: None,
            session_name: None,
            info: None,
            info_cursor: 0,
            info_scroll: 0,
            info_from_tasks: false,
            properties: None,
            undo: Vec::new(),
            open_with: None,
            tasks: Vec::new(),
            task_next_id: 1,
            task_cursor: 0,
            pending_delete: None,
            pending_session_delete: None,
            quit_warned: false,
            confirm_quit: !cli.no_confirm_quit,
            open_on_enter_only: cli.open_on_enter_only,
            type_to_nav: cli.type_to_nav,
            type_to_nav_autoenter: !cli.no_autoenter,
            open_text_in_editor: cli.editor_text && !cli.cli_opener,
            internal_editor: cli.internal_editor,
            cli_opener: cli.cli_opener,
            quit: false,
            cwd_file,
            chooser_file,
            chooser_null,
            chooser_stdout: None,
            local_offset,
            preview: Preview::new(
                preview_settings,
                image_delay,
                usize::from(preview_cfg.tab_size),
            ),
            list: List::new(Vec::<ListItem>::new()),
            list_dirty: true,
            list_width: 0,
            title_area: Rect::default(),
            list_area: Rect::default(),
            preview_area: Rect::default(),
            tab_spans: Vec::new(),
        };
        app.preview.set_cache_size(app.config.preview.cache_size);
        app.reload();
        app.tabs = vec![app.snapshot()];
        // nnn's `-s name` loads a session (which wins over PATH); `-S` saves
        // the session back on exit, defaulting to `@` like nnn.
        let session_name = cli
            .session
            .clone()
            .or_else(|| cli.persistent_session.then(|| "@".to_string()));
        if let Some(name) = session_name.as_deref() {
            app.load_session_by_name(name);
        }
        app.session_name = if cli.persistent_session {
            session_name
        } else {
            None
        };
        if cli.type_to_nav {
            app.mode = Mode::Filter;
        }
        Ok(app)
    }

    // ─────────────── tabs ───────────────

    /// Capture the active tab's state. The active tab is also stored as a
    /// (possibly stale) snapshot in `tabs[tab_index]`; it is refreshed before
    /// every switch or structural change.
    fn snapshot(&self) -> TabSnapshot {
        TabSnapshot {
            cwd: self.cwd.clone(),
            entries: self.entries.clone(),
            cursor: self.state.selected(),
            filter: self.filter.clone(),
            show_hidden: self.show_hidden,
            sort: self.sort,
            sort_reverse: self.sort_reverse,
            linemode: self.linemode,
            selected: self.selected.clone(),
            visual: self.visual.clone(),
            search: self.search.clone(),
            history: self.history.clone(),
            history_pos: self.history_pos,
            focus: self.focus.clone(),
            tab_name: self.tab_name.clone(),
        }
    }

    fn save_active(&mut self) {
        let snap = self.snapshot();
        if let Some(slot) = self.tabs.get_mut(self.tab_index) {
            *slot = snap;
        }
    }

    fn restore_tab(&mut self, tab: TabSnapshot) {
        self.cwd = tab.cwd;
        self.entries = tab.entries;
        self.filter = tab.filter;
        self.show_hidden = tab.show_hidden;
        self.sort = tab.sort;
        self.sort_reverse = tab.sort_reverse;
        self.linemode = tab.linemode;
        self.selected = tab.selected;
        self.visual = tab.visual;
        self.search = tab.search;
        self.history = tab.history;
        self.history_pos = tab.history_pos;
        self.focus = tab.focus;
        self.tab_name = tab.tab_name;
        self.stop_search_job();
        self.state
            .select(tab.cursor.filter(|i| *i < self.entries.len()));
        self.pending.clear();
        self.mode = Mode::Normal;
        self.info = None;
        self.input.clear();
        self.completions.clear();
        self.list_dirty = true;
    }

    /// Capture every tab (including the active one) in the on-disk format.
    fn session_file(&self) -> SessionFile {
        let mut tabs = self.tabs.clone();
        if let Some(slot) = tabs.get_mut(self.tab_index) {
            *slot = self.snapshot();
        }
        SessionFile {
            version: SESSION_VERSION,
            active: self.tab_index.min(tabs.len().saturating_sub(1)),
            tabs: tabs
                .iter()
                .map(|t| SessionTab {
                    cwd: t.cwd.to_string_lossy().into_owned(),
                    cursor: t
                        .cursor
                        .and_then(|i| t.entries.get(i))
                        .map(|e| e.name.clone()),
                    filter: t.filter.clone(),
                    show_hidden: t.show_hidden,
                    sort: sort_key(t.sort).into(),
                    sort_reverse: t.sort_reverse,
                    linemode: linemode_key(t.linemode).into(),
                    name: t.tab_name.clone(),
                    selected: t
                        .selected
                        .iter()
                        .map(|p| p.to_string_lossy().into_owned())
                        .collect(),
                    history: t
                        .history
                        .iter()
                        .map(|p| p.to_string_lossy().into_owned())
                        .collect(),
                    history_pos: t.history_pos,
                })
                .collect(),
        }
    }

    fn save_session(&mut self, name: &str) -> io::Result<()> {
        let path = session_path(name).ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, "no config directory available")
        })?;
        self.save_active();
        let text = toml::to_string(&self.session_file()).map_err(io::Error::other)?;
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        write_state_file(&path, text)
    }

    /// Save the session at exit when started with `-S`.
    pub fn save_persistent_session(&mut self) {
        let Some(name) = self.session_name.clone() else {
            return;
        };
        let _ = self.save_session(&name);
    }

    /// Load a session interactively or at startup. Loading a named session
    /// preserves the current state in `@` first, like nnn; restoring `@`
    /// itself skips that save.
    fn load_session_by_name(&mut self, name: &str) {
        if name != "@" {
            let _ = self.save_session("@");
        }
        match load_session(name) {
            Some(file) => self.restore_session(file),
            None => self.status = format!("session '{name}' not found"),
        }
    }

    fn start_session_menu(&mut self) {
        self.input.clear();
        self.completions.clear();
        self.prompt_normal = false;
        self.prompt_op = None;
        self.mode = Mode::Prompt(Prompt::Session);
    }

    /// `Ctrl+d`/`Delete` in the session list: ask before removing the
    /// highlighted session file.
    fn start_session_delete(&mut self) {
        let Some(name) = self
            .completions
            .get(self.completion_index)
            .map(|c| c.display.clone())
        else {
            return;
        };
        self.pending_session_delete = Some(name);
        self.mode = Mode::Prompt(Prompt::SessionDelete);
    }

    /// The user answered `y` to the session delete confirmation. Returns to
    /// the list so the remaining sessions stay visible.
    fn confirm_session_delete(&mut self) {
        let Some(name) = self.pending_session_delete.take() else {
            return;
        };
        let result = session_path(&name)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "invalid session name"))
            .and_then(fs::remove_file);
        self.mode = Mode::Prompt(Prompt::SessionLoad);
        self.refresh_completions();
        if let Err(e) = result {
            self.status = format!("session '{name}': {e}");
        }
    }

    fn restore_session(&mut self, file: SessionFile) {
        if file.tabs.is_empty() {
            return;
        }
        let fallback = self.cwd.clone();
        let mut tabs = Vec::with_capacity(file.tabs.len());
        for t in file.tabs {
            let cwd = PathBuf::from(&t.cwd);
            let cwd = if cwd.is_dir() { cwd } else { fallback.clone() };
            let sort = crate::action::parse_sort(&t.sort).unwrap_or(self.sort);
            let linemode = crate::action::parse_linemode(&t.linemode).unwrap_or(self.linemode);
            let selected = t
                .selected
                .into_iter()
                .map(PathBuf::from)
                .filter(|p| p.exists())
                .collect();
            let history: Vec<PathBuf> = if t.history.is_empty() {
                vec![cwd.clone()]
            } else {
                t.history.into_iter().map(PathBuf::from).collect()
            };
            let history_pos = t.history_pos.min(history.len().saturating_sub(1));
            tabs.push(TabSnapshot {
                cwd,
                entries: Vec::new(),
                cursor: None,
                filter: t.filter,
                show_hidden: t.show_hidden,
                sort,
                sort_reverse: t.sort_reverse,
                linemode,
                selected,
                visual: None,
                search: None,
                history,
                history_pos,
                focus: t.cursor,
                tab_name: t.name,
            });
        }
        let active = file.active.min(tabs.len() - 1);
        self.tabs = tabs;
        self.tab_index = active;
        let tab = self.tabs[active].clone();
        self.restore_tab(tab);
        self.reload();
        self.status = format!("session loaded ({} tab(s))", self.tabs.len());
    }

    fn new_tab(&mut self, path: PathBuf) {
        if let Err(e) = fs::read_dir(&path) {
            self.status = format!("{}: {e}", path.display());
            return;
        }
        self.save_active();
        let mut tab = self.snapshot();
        tab.cwd = path.clone();
        tab.entries.clear();
        tab.cursor = None;
        tab.filter.clear();
        tab.selected.clear();
        tab.visual = None;
        tab.search = None;
        tab.history = vec![path];
        tab.history_pos = 0;
        tab.focus = None;
        tab.tab_name = None;
        self.tabs.push(tab);
        self.tab_index = self.tabs.len() - 1;
        let tab = self.tabs[self.tab_index].clone();
        self.restore_tab(tab);
        self.reload();
        self.status = format!("tab {} created", self.tab_index + 1);
    }

    fn switch_tab(&mut self, index: usize) {
        if index >= self.tabs.len() || index == self.tab_index {
            return;
        }
        self.save_active();
        self.tab_index = index;
        let tab = self.tabs[index].clone();
        self.restore_tab(tab);
    }

    fn next_tab(&mut self, delta: isize) {
        if self.tabs.len() <= 1 {
            return;
        }
        let n = self.tabs.len() as isize;
        let index = (self.tab_index as isize + delta).rem_euclid(n) as usize;
        self.switch_tab(index);
    }

    fn close_tab(&mut self) {
        if self.tabs.len() <= 1 {
            self.status = "last tab".into();
            return;
        }
        let closed = self.tab_index;
        self.tabs.remove(closed);
        if self.tab_index >= self.tabs.len() {
            self.tab_index = self.tabs.len() - 1;
        }
        let tab = self.tabs[self.tab_index].clone();
        self.restore_tab(tab);
        self.status = format!("closed tab {}", closed + 1);
    }

    /// Swap the active tab's position with its neighbour (`{` / `}`).
    fn swap_tab(&mut self, delta: isize) {
        if self.tabs.len() <= 1 {
            return;
        }
        self.save_active();
        let n = self.tabs.len() as isize;
        let target = (self.tab_index as isize + delta).rem_euclid(n) as usize;
        self.tabs.swap(self.tab_index, target);
        self.tab_index = target;
    }

    fn tab_cwd(&self, index: usize) -> &Path {
        if index == self.tab_index {
            &self.cwd
        } else {
            &self.tabs[index].cwd
        }
    }

    /// Label shown for a tab in the tab bar (custom name, else cwd name).
    fn tab_label(&self, index: usize) -> String {
        let name = if index == self.tab_index {
            self.tab_name.as_ref()
        } else {
            self.tabs.get(index).and_then(|t| t.tab_name.as_ref())
        };
        if let Some(name) = name {
            return name.clone();
        }
        let cwd = self.tab_cwd(index);
        if trash_view_path().as_deref() == Some(cwd) {
            return "trash".into();
        }
        cwd.file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| cwd.display().to_string())
    }

    /// Enable image previews (call before `run`).
    pub fn preview_configure(&mut self, protocol: ImageProtocol, font: (u16, u16), shm: bool) {
        self.preview.configure(protocol, font, shm);
    }

    fn current(&self) -> Option<&Entry> {
        self.state.selected().and_then(|i| self.entries.get(i))
    }

    /// Preload up to two image/video/PDF/font neighbours on each side (into the
    /// preview's disk + memory caches) so navigating to them is instant, like
    /// yazi's previewer does. PDFs preload their first page.
    fn preload_neighbours(&mut self) {
        if self.config.tasks.suppress_preload || !self.preview.kitty_enabled() {
            return;
        }
        let Some(i) = self.state.selected() else {
            return;
        };
        let n = self.entries.len();
        for j in [i.saturating_sub(2), i.saturating_sub(1), i + 1, i + 2] {
            if j >= n || j == i {
                continue;
            }
            let Some(e) = self.entries.get(j) else {
                continue;
            };
            if e.is_dir
                || !matches!(
                    detect::detect(&e.path),
                    Kind::Image | Kind::Video | Kind::Pdf | Kind::Font
                )
            {
                continue;
            }
            self.preview.preload((e.path.clone(), e.modified, e.size));
        }
    }

    fn reload(&mut self) {
        let started = std::time::Instant::now();
        self.visual = None;
        let keep = self
            .focus
            .take()
            .or_else(|| self.current().map(|e| e.name.clone()));

        let mut v: Vec<Entry> = if let Some(search) = &self.search {
            search.results.clone()
        } else {
            let mut paths = Vec::new();
            match fs::read_dir(&self.cwd) {
                Ok(rd) => {
                    for e in rd.flatten() {
                        let name = e.file_name().to_string_lossy().into_owned();
                        if !self.show_hidden && name.starts_with('.') {
                            continue;
                        }
                        paths.push((e.path(), name));
                    }
                }
                Err(e) => self.status = format!("{}: {e}", self.cwd.display()),
            }
            entries_for(paths)
        };
        let collected = std::time::Instant::now();

        if !self.filter.is_empty() {
            match self.filter_mode {
                FilterMode::String => {
                    let needle = self.filter.clone();
                    match self.filter_case {
                        FilterCase::Smart => v.retain(|e| smart_contains(&e.name, &needle)),
                        FilterCase::Insensitive => {
                            let needle = needle.to_lowercase();
                            v.retain(|e| e.name.to_lowercase().contains(&needle));
                        }
                        FilterCase::Sensitive => v.retain(|e| e.name.contains(&needle)),
                    }
                }
                FilterMode::Fuzzy => {
                    let needle = self.filter.clone();
                    let sensitive = self.filter_case.sensitive();
                    v.retain(|e| fuzzy_score(&e.name, &needle, sensitive).is_some());
                }
                FilterMode::Regex => {
                    // An invalid pattern leaves the list unfiltered, like nnn
                    // keeping the previous matches while the regex is typed.
                    if let Ok(re) = regex::RegexBuilder::new(&self.filter)
                        .case_insensitive(!self.filter_case.sensitive())
                        .build()
                    {
                        v.retain(|e| re.is_match(&e.name));
                    }
                }
            }
        }

        let sort = self.sort;
        let reverse = self.sort_reverse;
        let sensitive = self.config.mgr.sort_sensitive;
        let dir_first = self.config.mgr.sort_dir_first;
        let fallback = self.config.mgr.sort_fallback;
        let translit = self.config.mgr.sort_translit;
        if matches!(sort, Sort::Random) {
            // Fisher–Yates with a time-seeded xorshift; no extra dependency.
            let mut seed = SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .map(|d| d.as_nanos() as u64)
                .unwrap_or(0x9e37_79b9_7f4a_7c15)
                | 1;
            for i in (1..v.len()).rev() {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                let j = (seed % (i as u64 + 1)) as usize;
                v.swap(i, j);
            }
        } else {
            v.sort_by(|a, b| {
                let dir = if dir_first {
                    b.is_dir.cmp(&a.is_dir)
                } else {
                    std::cmp::Ordering::Equal
                };
                dir.then_with(|| {
                    let mut order = match sort {
                        Sort::Name => {
                            if sensitive {
                                a.name.cmp(&b.name)
                            } else {
                                a.name.to_lowercase().cmp(&b.name.to_lowercase())
                            }
                        }
                        Sort::Natural => {
                            if translit {
                                natural_cmp(
                                    &translit::transliterate(&a.name),
                                    &translit::transliterate(&b.name),
                                    sensitive,
                                )
                            } else {
                                natural_cmp(&a.name, &b.name, sensitive)
                            }
                        }
                        Sort::Size => a.size.cmp(&b.size),
                        Sort::Time => a.modified.cmp(&b.modified),
                        Sort::Btime => a.created.cmp(&b.created),
                        Sort::Extension => {
                            let (ea, eb) = (extension(&a.name), extension(&b.name));
                            if sensitive {
                                ea.cmp(&eb)
                            } else {
                                ea.to_lowercase().cmp(&eb.to_lowercase())
                            }
                        }
                        Sort::Random => std::cmp::Ordering::Equal,
                    };
                    // Yazi's sort_fallback breaks ties for size/time/extension
                    // (and is case-sensitive, unlike sort_sensitive).
                    if order == std::cmp::Ordering::Equal
                        && !matches!(sort, Sort::Name | Sort::Natural | Sort::Random)
                    {
                        order = match fallback {
                            SortFallback::Alphabetical => a.name.cmp(&b.name),
                            SortFallback::Natural => natural_cmp(&a.name, &b.name, true),
                        };
                    }
                    if reverse {
                        order.reverse()
                    } else {
                        order
                    }
                })
            });
        }
        // nnn ranks fuzzy matches by score (best first), keeping directories
        // above files. A stable sort preserves the normal order for ties.
        if self.filter_mode == FilterMode::Fuzzy && !self.filter.is_empty() {
            let needle = self.filter.clone();
            let sensitive = self.filter_case.sensitive();
            v.sort_by(|a, b| {
                let dir = if dir_first {
                    b.is_dir.cmp(&a.is_dir)
                } else {
                    std::cmp::Ordering::Equal
                };
                dir.then_with(|| {
                    let sa = fuzzy_score(&a.name, &needle, sensitive).unwrap_or(i64::MAX);
                    let sb = fuzzy_score(&b.name, &needle, sensitive).unwrap_or(i64::MAX);
                    if reverse {
                        sb.cmp(&sa)
                    } else {
                        sa.cmp(&sb)
                    }
                })
            });
        }
        let sorted = std::time::Instant::now();
        self.entries = v;

        if self.entries.is_empty() {
            self.state.select(None);
        } else {
            let idx = keep
                .and_then(|k| self.entries.iter().position(|e| e.name == k))
                .unwrap_or(0);
            self.state.select(Some(idx));
        }
        self.list_dirty = true;
        if std::env::var_os("NNNYAZ_DEBUG").is_some() {
            eprintln!(
                "reload: {} entries in {:?} (collect {:?}, sort {:?})",
                self.entries.len(),
                started.elapsed(),
                collected.duration_since(started),
                sorted.duration_since(collected),
            );
        }
    }

    /// Stop any running search job without clearing the search view.
    fn stop_search_job(&mut self) {
        self.search_rx = None;
        self.search_cancel = None;
        if let Some(search) = self.search.as_mut() {
            search.done = true;
        }
    }

    /// Start a streaming `fd`/`rg` search in the background.
    fn start_search_job(&mut self, search: Search) {
        self.stop_search_job();
        self.search = Some(search.clone());
        self.reload();
        let (rx, cancel) = spawn_search(search, self.show_hidden);
        self.search_rx = Some(rx);
        self.search_cancel = Some(cancel);
    }

    /// Drain any results the background search has produced so far.
    fn poll_search(&mut self) -> bool {
        let Some(rx) = self.search_rx.as_ref() else {
            return false;
        };
        let mut incoming = Vec::new();
        let mut done = false;
        let mut error = None;
        loop {
            match rx.try_recv() {
                Ok(SearchMsg::Entry(e)) => incoming.push(e),
                Ok(SearchMsg::Done) => {
                    done = true;
                    break;
                }
                Ok(SearchMsg::Error(e)) => {
                    error = Some(e);
                    done = true;
                    break;
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    done = true;
                    break;
                }
            }
        }
        let got = !incoming.is_empty() || done;
        if let Some(search) = self.search.as_mut() {
            search.results.extend(incoming);
            if done {
                search.done = true;
            }
        }
        if done {
            self.search_rx = None;
            self.search_cancel = None;
        }
        if let Some(e) = error {
            self.status = e;
        }
        if got {
            self.reload();
        }
        got
    }

    fn cancel_search(&mut self) {
        self.search_rx = None;
        self.search_cancel = None;
        if self.search.take().is_some() {
            self.reload();
        }
    }

    fn cd(&mut self, path: PathBuf, focus: Option<String>) {
        if !self.cd_inner(path, focus) {
            return;
        }
        self.history.truncate(self.history_pos + 1);
        if self.history.last() != Some(&self.cwd) {
            self.history.push(self.cwd.clone());
        }
        self.history_pos = self.history.len().saturating_sub(1);
    }

    /// Change directory without touching history (used by `H`/`L`).
    fn cd_inner(&mut self, path: PathBuf, focus: Option<String>) -> bool {
        if let Err(e) = fs::read_dir(&path) {
            self.status = format!("{}: {e}", path.display());
            return false;
        }
        self.cwd = path;
        self.filter.clear();
        self.search = None;
        self.search_rx = None;
        self.search_cancel = None;
        self.entries.clear();
        self.state.select(None);
        self.pending.clear();
        self.visual = None;
        self.focus = focus;
        self.reload();
        true
    }

    fn history_back(&mut self) {
        if self.history_pos == 0 {
            return;
        }
        let old = self.history_pos;
        self.history_pos -= 1;
        let path = self.history[self.history_pos].clone();
        if !self.cd_inner(path, None) {
            self.history_pos = old;
        }
    }

    fn history_forward(&mut self) {
        if self.history_pos + 1 >= self.history.len() {
            return;
        }
        let old = self.history_pos;
        self.history_pos += 1;
        let path = self.history[self.history_pos].clone();
        if !self.cd_inner(path, None) {
            self.history_pos = old;
        }
    }

    fn go_parent(&mut self) {
        if self.search.is_some() {
            self.cancel_search();
            return;
        }
        if let Some(p) = self.cwd.parent().map(Path::to_path_buf) {
            let name = self
                .cwd
                .file_name()
                .map(|s| s.to_string_lossy().into_owned());
            self.cd(p, name);
        }
    }

    fn move_by(&mut self, d: isize) {
        if self.entries.is_empty() {
            return;
        }
        let i = self.state.selected().unwrap_or(0) as isize;
        let n = (i + d).clamp(0, self.entries.len() as isize - 1);
        self.state.select(Some(n as usize));
        self.apply_visual();
    }

    /// nnn's type-to-nav autoenter: when the filter leaves exactly one
    /// directory, descend into it and keep filtering.
    fn type_to_nav_auto_enter(&mut self, term: &mut DefaultTerminal) {
        if !self.type_to_nav
            || !self.type_to_nav_autoenter
            || self.entries.len() != 1
            || !self.entries[0].is_dir
        {
            return;
        }
        self.enter(term);
        self.mode = Mode::Filter;
    }

    fn select_all(&mut self) {
        self.visual = None;
        self.selected = self.entries.iter().map(|e| e.path.clone()).collect();
        self.list_dirty = true;
    }

    fn invert_selection(&mut self) {
        self.visual = None;
        self.selected = self
            .entries
            .iter()
            .filter(|e| !self.selected.contains(&e.path))
            .map(|e| e.path.clone())
            .collect();
        self.list_dirty = true;
    }

    fn enter_visual(&mut self, kind: VisualKind) {
        let Some(anchor) = self.state.selected() else {
            return;
        };
        self.visual = Some(Visual {
            anchor,
            kind,
            before: self.selected.clone(),
        });
        self.apply_visual();
    }

    fn apply_visual(&mut self) {
        let Some(visual) = self.visual.as_ref() else {
            return;
        };
        let Some(cur) = self.state.selected() else {
            return;
        };
        let (anchor, kind) = (visual.anchor, visual.kind);
        let mut selected = visual.before.clone();
        let (lo, hi) = if anchor <= cur {
            (anchor, cur)
        } else {
            (cur, anchor)
        };
        for i in lo..=hi {
            if let Some(e) = self.entries.get(i) {
                match kind {
                    VisualKind::Select => {
                        selected.insert(e.path.clone());
                    }
                    VisualKind::Unselect => {
                        selected.remove(&e.path);
                    }
                }
            }
        }
        if selected != self.selected {
            self.selected = selected;
            self.list_dirty = true;
        }
    }

    fn targets(&self) -> Vec<PathBuf> {
        if !self.selected.is_empty() {
            self.selected.iter().cloned().collect()
        } else {
            self.current()
                .map(|e| vec![e.path.clone()])
                .unwrap_or_default()
        }
    }

    /// Resolve a user-typed path, expanding `~` and relative paths.
    fn expand_path(&self, raw: &str) -> PathBuf {
        expand_path(raw, &self.cwd)
    }

    /// Split the current `go to` input into `(directory to list, display
    /// prefix, name prefix)`.
    fn completion_context(&self) -> Option<(PathBuf, String, String)> {
        let raw = self.input.as_str();
        if raw.is_empty() {
            return Some((self.cwd.clone(), String::new(), String::new()));
        }
        if raw == "~" {
            let home = env::var_os("HOME").map(PathBuf::from)?;
            return Some((home, "~/".into(), String::new()));
        }
        if raw == "." {
            return Some((self.cwd.clone(), "./".into(), String::new()));
        }
        if raw == ".." {
            let p = self
                .cwd
                .parent()
                .unwrap_or(self.cwd.as_path())
                .to_path_buf();
            return Some((p, "../".into(), String::new()));
        }
        let (dir_part, prefix) = match raw.rfind('/') {
            Some(i) => (&raw[..=i], &raw[i + 1..]),
            None => ("", raw),
        };
        let base = if dir_part.is_empty() {
            self.cwd.clone()
        } else {
            self.expand_path(dir_part)
        };
        Some((base, dir_part.to_string(), prefix.to_string()))
    }

    fn refresh_completions(&mut self) {
        self.completions.clear();
        self.completion_index = 0;
        match self.mode {
            Mode::Prompt(Prompt::Cd) => self.refresh_cd_completions(),
            Mode::Prompt(Prompt::SessionLoad) => self.refresh_session_completions(),
            _ => {}
        }
    }

    /// List saved sessions for the load prompt, `@` first, then alphabetical.
    /// The prefix narrows the list with the same smart-case substring rule as
    /// the directory completions.
    fn refresh_session_completions(&mut self) {
        let Some(dir) = session_dir() else {
            return;
        };
        let prefix = self.input.as_str().trim().to_string();
        let smart = !prefix.chars().any(|c| c.is_ascii_uppercase());
        let Ok(rd) = fs::read_dir(&dir) else {
            return;
        };
        let mut names: Vec<String> = rd
            .flatten()
            .filter(|e| e.path().is_file())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|name| {
                if prefix.is_empty() {
                    return true;
                }
                if smart {
                    name.to_lowercase().contains(&prefix.to_lowercase())
                } else {
                    name.contains(&prefix)
                }
            })
            .collect();
        names.sort_by(|a, b| {
            (b == "@")
                .cmp(&(a == "@"))
                .then_with(|| a.to_lowercase().cmp(&b.to_lowercase()))
        });
        self.completions = names
            .into_iter()
            .map(|name| Completion {
                path: dir.join(&name),
                display: name,
            })
            .collect();
    }

    fn refresh_cd_completions(&mut self) {
        let Some((base, display, prefix)) = self.completion_context() else {
            return;
        };
        let Ok(rd) = fs::read_dir(&base) else {
            return;
        };
        // Yazi matches hidden entries too: exact prefix matches come first,
        // then fuzzy substring matches (so typing `cache` finds `.cache`).
        let smart = !prefix.chars().any(|c| c.is_ascii_uppercase());
        const LIMIT: usize = 30;
        let mut exact = Vec::new();
        let mut fuzzy = Vec::new();
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let path = e.path();
            if !fs::metadata(&path).map(|m| m.is_dir()).unwrap_or(false) {
                continue;
            }
            let item = Completion {
                display: format!("{display}{name}/"),
                path,
            };
            let starts = if smart {
                name.to_lowercase().starts_with(&prefix.to_lowercase())
            } else {
                name.starts_with(&prefix)
            };
            if starts {
                exact.push(item);
            } else if !prefix.is_empty() && name.contains(&prefix) {
                fuzzy.push(item);
            }
        }
        exact.sort_by_key(|a| a.display.to_lowercase());
        fuzzy.sort_by_key(|a| a.display.to_lowercase());
        exact.extend(fuzzy);
        exact.truncate(LIMIT);
        self.completions = exact;
    }

    fn move_completion(&mut self, delta: isize) {
        if self.completions.is_empty() {
            return;
        }
        let n = self.completions.len() as isize;
        let i = self.completion_index as isize;
        self.completion_index = ((i + delta).rem_euclid(n)) as usize;
    }

    fn accept_completion(&mut self) {
        if let Some(c) = self.completions.get(self.completion_index).cloned() {
            self.input.set(c.display);
            self.refresh_completions();
        }
    }

    fn submit_cd(&mut self) {
        let name = self.input.as_str().trim().to_string();
        if !name.is_empty() {
            let path = self.expand_path(&name);
            let path = fs::canonicalize(&path).unwrap_or(path);
            if path.is_dir() {
                self.cd(path, None);
                return;
            }
        }
        if let Some(c) = self.completions.get(self.completion_index).cloned() {
            self.cd(c.path, None);
            return;
        }
        if !name.is_empty() {
            self.submit(Prompt::Cd);
        }
    }

    fn start_create(&mut self) {
        self.input.clear();
        self.completions.clear();
        self.prompt_normal = false;
        self.prompt_op = None;
        self.mode = Mode::Prompt(Prompt::Create);
    }

    fn start_cd(&mut self) {
        self.input.clear();
        self.prompt_normal = false;
        self.prompt_op = None;
        self.mode = Mode::Prompt(Prompt::Cd);
        self.refresh_completions();
    }

    // ─────────────── marks and bookmarks ───────────────

    fn set_mark(&mut self, key: char) {
        if key.is_control() || key.is_whitespace() {
            return;
        }
        self.marks.insert(key, self.cwd.clone());
        self.save_marks();
        self.status = format!("mark '{key}' → {}", self.cwd.display());
    }

    fn jump_to_mark(&mut self, key: char) {
        let Some(path) = self.marks.get(&key).cloned() else {
            self.status = format!("mark '{key}' not set");
            return;
        };
        if !path.is_dir() {
            self.status = format!("mark '{key}': {} is not a directory", path.display());
            return;
        }
        self.cd(path.clone(), None);
        if self.cwd == path {
            self.status = format!("jumped to mark '{key}'");
        }
    }

    fn save_marks(&mut self) {
        let Some(path) = self.marks_path.clone() else {
            self.status = "marks: no config directory".into();
            return;
        };
        if let Some(parent) = path.parent() {
            if let Err(e) = fs::create_dir_all(parent) {
                self.status = format!("marks: {e}");
                return;
            }
        }
        if let Err(e) = write_state_file(&path, format_marks(&self.marks)) {
            self.status = format!("marks: {e}");
        }
    }

    fn start_bookmark(&mut self) {
        self.input.clear();
        self.completions.clear();
        self.prompt_normal = false;
        self.prompt_op = None;
        self.mode = Mode::Prompt(Prompt::Bookmark);
    }

    fn start_add_bookmark(&mut self) {
        let name = self
            .cwd
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("root");
        self.input = Input::new(name);
        self.completions.clear();
        self.prompt_normal = false;
        self.prompt_op = None;
        self.mode = Mode::Prompt(Prompt::BookmarkName);
    }

    /// Resolve a bookmark key (from `NNN_BMS`) or a symlink name in nnn's
    /// bookmarks directory.
    fn bookmark_target(&self, name: &str) -> Option<PathBuf> {
        resolve_bookmark(name, &self.cwd)
    }

    /// Keys shown in the bookmark prompt hint: `NNN_BMS` keys plus the names
    /// of symlinked bookmarks.
    fn bookmark_keys(&self) -> String {
        let mut keys: Vec<String> = parse_nnn_bms(&env::var("NNN_BMS").unwrap_or_default())
            .into_iter()
            .map(|(key, _)| key.to_string())
            .collect();
        if let Some(dir) = bookmarks_dir() {
            if let Ok(entries) = fs::read_dir(dir) {
                for entry in entries.flatten() {
                    if entry.file_type().map(|t| t.is_symlink()).unwrap_or(false) {
                        if let Some(name) = entry.file_name().to_str() {
                            keys.push(name.to_string());
                        }
                    }
                }
            }
        }
        keys.sort();
        keys.dedup();
        keys.join(" ")
    }

    fn open_bookmark(&mut self, name: &str) {
        if name.is_empty() {
            let Some(dir) = bookmarks_dir() else {
                self.status = "bookmarks: no config directory".into();
                return;
            };
            if let Err(e) = fs::create_dir_all(&dir) {
                self.status = format!("bookmarks: {e}");
                return;
            }
            self.cd(dir, None);
            return;
        }
        let Some(path) = self.bookmark_target(name) else {
            self.status = format!("bookmark '{name}' not set");
            return;
        };
        if !path.is_dir() {
            self.status = format!("bookmark '{name}': {} is not a directory", path.display());
            return;
        }
        self.cd(path, None);
    }

    fn create_bookmark(&mut self, name: &str) {
        let name = name.trim();
        if name.is_empty() {
            return;
        }
        if name.contains('/') || name == "." || name == ".." {
            self.status = "bookmark name cannot contain '/'".into();
            return;
        }
        let Some(dir) = bookmarks_dir() else {
            self.status = "bookmarks: no config directory".into();
            return;
        };
        if let Err(e) = fs::create_dir_all(&dir) {
            self.status = format!("bookmarks: {e}");
            return;
        }
        let target = dir.join(name);
        let cwd = fs::canonicalize(&self.cwd).unwrap_or_else(|_| self.cwd.clone());
        match fs::symlink_metadata(&target) {
            Ok(meta) => {
                let same = meta.file_type().is_symlink()
                    && fs::read_link(&target)
                        .ok()
                        .map(|link| {
                            let link = if link.is_absolute() {
                                link
                            } else {
                                dir.join(link)
                            };
                            fs::canonicalize(&link).unwrap_or(link) == cwd
                        })
                        .unwrap_or(false);
                self.status = if same {
                    format!("already bookmarked as {name}")
                } else {
                    format!("bookmark '{name}' already exists")
                };
                return;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => {
                self.status = format!("bookmark: {e}");
                return;
            }
        }
        match symlink(&cwd, &target) {
            Ok(()) => self.status = format!("bookmark {name} → {}", cwd.display()),
            Err(e) => self.status = format!("bookmark: {e}"),
        }
    }

    /// Editor for internal undetached edits (bulk rename/create, `-E` renames).
    /// nnn uses `$VISUAL` by default and `$EDITOR` when `-E` is passed, because
    /// a GUI `$VISUAL` returns immediately and cannot edit a temp file.
    fn internal_editor_cmd(&self) -> String {
        pick_internal_editor(
            self.internal_editor,
            env::var("VISUAL").ok().as_deref(),
            env::var("EDITOR").ok().as_deref(),
        )
    }

    fn external(&mut self, term: &mut DefaultTerminal, prog: &str, path: &Path) {
        self.spawn_attached(term, prog, Some(path));
    }

    /// Run a program with real stdio and wait for it, then restore the TUI.
    /// Used by editors, `-c` openers, and the `-t` locker.
    fn spawn_attached(&mut self, term: &mut DefaultTerminal, prog: &str, arg: Option<&Path>) {
        let mut parts = prog.split_whitespace();
        let Some(p) = parts.next() else { return };
        self.restore_terminal();
        let mut cmd = Command::new(p);
        cmd.args(parts);
        if let Some(arg) = arg {
            cmd.arg(arg);
        }
        let r = cmd.status();
        *term = self.init_terminal();
        if let Err(e) = r {
            self.status = format!("{p}: {e}");
        }
    }

    /// `-t`: lock the terminal after the idle timeout.
    fn lock_terminal(&mut self, term: &mut DefaultTerminal) {
        let locker = locker_command(env::var("NNN_LOCKER").ok().as_deref());
        self.spawn_attached(term, &locker, None);
    }

    /// `A`: edit a temporary file and create every non-empty line in it.
    fn bulk_create(&mut self, term: &mut DefaultTerminal) {
        let editor = self.internal_editor_cmd();
        let tmp = env::temp_dir().join(format!("nnnyaz-bulk-create-{}.txt", std::process::id()));
        if let Err(e) = fs::write(&tmp, "") {
            self.status = format!("bulk create: {e}");
            return;
        }
        self.external(term, &editor, &tmp);
        let content = fs::read_to_string(&tmp).unwrap_or_default();
        let _ = fs::remove_file(&tmp);

        let mut n = 0;
        let mut last = None;
        for line in content.lines() {
            let name = line.trim();
            if name.is_empty() {
                continue;
            }
            let target = self.cwd.join(name);
            let r = if name.ends_with('/') {
                fs::create_dir_all(&target)
            } else {
                fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&target)
                    .map(|_| ())
            };
            match r {
                Ok(()) => {
                    n += 1;
                    last = Some(name.trim_end_matches('/').to_string());
                }
                Err(e) => self.status = format!("{}: {e}", target.display()),
            }
        }
        self.focus = last;
        self.reload();
        if n > 0 {
            self.status = format!("created {n} item(s)");
        }
    }

    /// `r` with several entries selected: edit their names in `$EDITOR` and
    /// apply the changes as one batch (Yazi's bulk rename).
    fn bulk_rename(&mut self, term: &mut DefaultTerminal) {
        let sources = self.targets();
        if sources.len() < 2 {
            return;
        }
        let editor = self.internal_editor_cmd();
        let tmp = env::temp_dir().join(format!("nnnyaz-bulk-rename-{}.txt", std::process::id()));
        let mut content = String::new();
        for src in &sources {
            let Some(name) = src.file_name().and_then(|n| n.to_str()) else {
                self.status = "bulk rename: name is not valid UTF-8".into();
                return;
            };
            content.push_str(name);
            content.push('\n');
        }
        if let Err(e) = fs::write(&tmp, content) {
            self.status = format!("bulk rename: {e}");
            return;
        }
        self.external(term, &editor, &tmp);
        let content = match fs::read_to_string(&tmp) {
            Ok(content) => content,
            Err(e) => {
                let _ = fs::remove_file(&tmp);
                self.status = format!("bulk rename: {e}");
                return;
            }
        };
        let _ = fs::remove_file(&tmp);

        let names: Vec<String> = content.lines().map(ToString::to_string).collect();
        let plan = match bulk_rename_plan(&sources, &names) {
            Ok(plan) => plan,
            Err(e) => {
                self.status = format!("bulk rename: {e}");
                return;
            }
        };
        if plan.is_empty() {
            self.status = "bulk rename: no changes".into();
            return;
        }
        match apply_bulk_rename(&plan) {
            Ok(()) => {
                let n = plan.len();
                self.push_undo(UndoRecord::Move {
                    pairs: plan
                        .iter()
                        .map(|(src, dst)| (dst.clone(), src.clone()))
                        .collect(),
                });
                self.focus = plan[0]
                    .1
                    .file_name()
                    .and_then(|n| n.to_str())
                    .map(ToString::to_string);
                self.selected.clear();
                self.reload();
                self.status = format!("renamed {n} item(s)");
            }
            Err(e) => self.status = format!("bulk rename: {e}"),
        }
    }

    /// `-E`: rename the hovered entry by editing its name in `$EDITOR`.
    fn rename_in_editor(&mut self, term: &mut DefaultTerminal) {
        let Some(entry) = self.current().cloned() else {
            return;
        };
        let editor = self.internal_editor_cmd();
        let tmp = env::temp_dir().join(format!("nnnyaz-rename-{}.txt", std::process::id()));
        if let Err(e) = fs::write(&tmp, &entry.name) {
            self.status = format!("rename: {e}");
            return;
        }
        self.external(term, &editor, &tmp);
        let content = fs::read_to_string(&tmp).unwrap_or_default();
        let _ = fs::remove_file(&tmp);

        let name = content.trim();
        if name.is_empty() || name == entry.name {
            self.status = "rename: no change".into();
            return;
        }
        if name == "." || name == ".." || name.contains('/') || name.contains('\0') {
            self.status = format!("rename: invalid name '{name}'");
            return;
        }
        let dest = self.cwd.join(name);
        if dest != entry.path && fs::symlink_metadata(&dest).is_ok() {
            self.status = format!("rename: '{name}' already exists");
            return;
        }
        match fs::rename(&entry.path, &dest) {
            Ok(()) => {
                self.push_undo(UndoRecord::Move {
                    pairs: vec![(dest.clone(), entry.path.clone())],
                });
                self.focus = Some(name.to_string());
                self.reload();
                self.status = format!("renamed to {name}");
            }
            Err(e) => self.status = format!("rename: {e}"),
        }
    }

    /// Open a path with the external opener. `OPENER` wins over nnn's
    /// `NNN_OPENER`; either one suppresses the browser redirect. `-c` runs the
    /// opener attached to the terminal instead of detaching it.
    fn open_external(&mut self, term: &mut DefaultTerminal, path: &Path) {
        let explicit = env::var_os("OPENER").is_some() || env::var_os("NNN_OPENER").is_some();
        // Browser-associated files (PDFs, XML, …) should follow the browser the
        // user chose as the system default, not whatever browser owns the MIME
        // type. An explicit opener is an override, so leave it alone.
        if !explicit {
            if let Some((browser, uri)) = openwith::browser_redirect(path) {
                if openwith::launch_desktop(&browser, &uri) {
                    return;
                }
            }
            // Extension fallbacks such as `*.osz` -> osu! come from the same
            // Yazi rules the open-with menu uses.
            if let Some(op) = openwith::extension_opener_for(path, self.config.open.as_ref()) {
                self.run_rule_opener(term, &op, path);
                return;
            }
        }
        let opener = opener_command(
            env::var("OPENER").ok().as_deref(),
            env::var("NNN_OPENER").ok().as_deref(),
        );
        if self.cli_opener {
            self.external(term, &opener, path);
            return;
        }
        let mut parts = opener.split_whitespace();
        let Some(prog) = parts.next() else {
            return;
        };
        let r = Command::new(prog)
            .args(parts)
            .arg(path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        if let Err(err) = r {
            self.status = format!("{opener}: {err}");
        }
    }

    /// Run an opener taken from the Yazi `[open]` rules on one file.
    fn run_rule_opener(&mut self, term: &mut DefaultTerminal, op: &openwith::Opener, path: &Path) {
        let shell = env::var("SHELL").unwrap_or_else(|_| "/bin/sh".into());
        let cmd = op.command_for(&[path.to_path_buf()]);
        if op.block {
            self.restore_terminal();
            let status = Command::new(&shell)
                .arg("-c")
                .arg(&cmd)
                .current_dir(&self.cwd)
                .status();
            *term = self.init_terminal();
            match status {
                Ok(s) if s.success() => self.status = format!("opened with {}", op.label()),
                Ok(s) => self.status = format!("{}: {s}", op.name),
                Err(e) => self.status = format!("{}: {e}", op.name),
            }
            self.reload();
        } else {
            let r = Command::new(&shell)
                .arg("-c")
                .arg(&cmd)
                .current_dir(&self.cwd)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn();
            match r {
                Ok(_) => self.status = format!("opened with {}", op.label()),
                Err(e) => self.status = format!("{}: {e}", op.name),
            }
        }
    }

    /// Open a file, honouring nnn's `-e`: text files go to the editor while
    /// everything else uses the external opener.
    fn open_target(&mut self, term: &mut DefaultTerminal, path: &Path) {
        if self.open_text_in_editor && path.is_file() {
            if path.metadata().map(|m| m.len() == 0).unwrap_or(false) {
                self.status = "empty file".into();
                return;
            }
            if matches!(detect::detect(path), Kind::Text) {
                let editor = env::var("VISUAL")
                    .or_else(|_| env::var("EDITOR"))
                    .unwrap_or_else(|_| "vi".into());
                self.external(term, &editor, path);
                self.reload();
                return;
            }
        }
        self.open_external(term, path);
    }

    fn open(&mut self, term: &mut DefaultTerminal) {
        match open_action(self.chooser_file.is_some(), self.targets()) {
            OpenAction::Nothing => {}
            OpenAction::Pick => {
                // Picker mode: Enter/o picks the selection (or the hovered
                // entry) and exits — including when the hovered entry is a
                // directory. Yazi's chooser check runs before its normal open
                // handling, so directories are picked rather than entered;
                // `l` still navigates.
                self.write_chooser(true);
                self.quit = true;
            }
            OpenAction::EnterDirectory(path) => self.cd(path, None),
            OpenAction::External(paths) => {
                if paths.len() == 1 {
                    self.open_target(term, &paths[0]);
                } else {
                    for path in &paths {
                        self.open_external(term, path);
                    }
                }
            }
        }
    }

    /// `l`/`<Right>`: enter a directory, or open the hovered file. Unlike
    /// `open`, this ignores the selection so it always acts on the cursor. In
    /// picker mode a hovered file is picked instead of launched.
    fn enter(&mut self, term: &mut DefaultTerminal) {
        let Some(e) = self.current().cloned() else {
            return;
        };
        if e.is_dir {
            self.cd(e.path, None);
        } else if !self.open_on_enter_only {
            if self.chooser_file.is_some() {
                self.write_chooser(true);
                self.quit = true;
            } else {
                self.open_target(term, &e.path);
            }
        }
    }

    /// `O`: build the open-with menu from the user's Yazi config.
    fn start_open_with(&mut self) {
        let paths = self.targets();
        if paths.is_empty() {
            return;
        }
        let mut options = Vec::new();
        if self.is_trash_view() {
            options.push(openwith::Opener {
                name: "trash-restore".into(),
                desc: Some("Restore selected files".into()),
                command: "nnnyaz:trash-restore".into(),
                block: false,
            });
            options.push(openwith::Opener {
                name: "trash-empty".into(),
                desc: Some("Empty trash bin".into()),
                command: "nnnyaz:trash-empty".into(),
                block: false,
            });
        }
        options.extend(openwith::options_for(&paths, self.config.open.as_ref()));
        if options.is_empty() {
            self.status = "open with: no openers configured".into();
            return;
        }
        self.open_with = Some(OpenWith {
            paths,
            options,
            index: 0,
            purpose: OpenWithPurpose::Open,
            defaults: Vec::new(),
        });
        self.mode = Mode::OpenWith;
    }

    /// `<A-d>`: reuse the current file's configured openers as default-app
    /// candidates. The menu writes first-match rules into both configs and asks
    /// XDG to use the matching desktop entry system-wide.
    fn start_set_default_app(&mut self) {
        let Some(path) = self
            .current()
            .map(|e| e.path.clone())
            .or_else(|| self.targets().into_iter().next())
        else {
            return;
        };
        let Some(mime) = openwith::file_mime(&path) else {
            self.status = "set default app: unknown mimetype".into();
            return;
        };
        let defaults = defaultapp::candidates(&path, self.config.open.as_ref());
        if defaults.is_empty() {
            self.status = format!("no configurable openers for {mime}");
            return;
        }
        let options = defaults
            .iter()
            .map(|c| openwith::Opener {
                name: c.name.clone(),
                desc: Some(c.desc.clone()),
                command: format!("nnnyaz:set-default:{}", c.name),
                block: false,
            })
            .collect();
        self.open_with = Some(OpenWith {
            paths: vec![path],
            options,
            index: 0,
            purpose: OpenWithPurpose::SetDefault,
            defaults,
        });
        self.mode = Mode::OpenWith;
    }

    fn handle_open_with_key(&mut self, key: KeyEvent, term: &mut DefaultTerminal) {
        let Some(state) = self.open_with.as_ref() else {
            self.mode = Mode::Normal;
            return;
        };
        let len = state.options.len();
        if len == 0 {
            self.open_with = None;
            self.mode = Mode::Normal;
            return;
        }
        let mut index = state.index.min(len - 1);
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => {
                self.open_with = None;
                self.mode = Mode::Normal;
                return;
            }
            KeyCode::Char('j') | KeyCode::Down => index = (index + 1) % len,
            KeyCode::Char('k') | KeyCode::Up => index = (index + len - 1) % len,
            KeyCode::Char('g') | KeyCode::Home => index = 0,
            KeyCode::Char('G') | KeyCode::End => index = len - 1,
            KeyCode::Char(c @ '1'..='9') => {
                let i = c as usize - '1' as usize;
                if i >= len {
                    return;
                }
                index = i;
                if let Some(s) = self.open_with.as_mut() {
                    s.index = index;
                }
                self.run_opener(term, index);
                return;
            }
            KeyCode::Enter => {
                self.run_opener(term, index);
                return;
            }
            _ => return,
        }
        if let Some(s) = self.open_with.as_mut() {
            s.index = index;
        }
    }

    fn run_opener(&mut self, term: &mut DefaultTerminal, index: usize) {
        let Some(state) = self.open_with.take() else {
            return;
        };
        let Some(op) = state.options.get(index).cloned() else {
            self.mode = Mode::Normal;
            return;
        };
        self.mode = Mode::Normal;
        if state.purpose == OpenWithPurpose::SetDefault {
            let Some(candidate) = state.defaults.get(index).cloned() else {
                return;
            };
            let Some(path) = state.paths.first() else {
                return;
            };
            let Some(mime) = openwith::file_mime(path) else {
                return;
            };
            self.status = match defaultapp::apply(&mime, &candidate, &mut self.config.open) {
                Ok(message) => message,
                Err(e) => e,
            };
            return;
        }
        if op.command.starts_with("nnnyaz:trash-restore") {
            self.restore_selected();
            return;
        }
        if op.command.starts_with("nnnyaz:trash-empty") {
            self.start_delete(DeleteMode::EmptyTrash);
            return;
        }
        if op.command == "nnnyaz:open" {
            if state.paths.len() == 1 {
                self.open_target(term, &state.paths[0]);
            } else {
                for path in &state.paths {
                    self.open_external(term, path);
                }
            }
            return;
        }

        // Yazi runs the opener once over all targets when the command has an
        // unnumbered `%s`; otherwise it runs once per file.
        let chunks: Vec<&[PathBuf]> = if op.spread() {
            vec![state.paths.as_slice()]
        } else {
            state.paths.iter().map(std::slice::from_ref).collect()
        };
        let shell = env::var("SHELL").unwrap_or_else(|_| "/bin/sh".into());
        let opened = |name: &str| {
            if state.paths.len() > 1 {
                format!("opened {} item(s) with {name}", state.paths.len())
            } else {
                format!("opened with {name}")
            }
        };

        if op.block {
            self.restore_terminal();
            let mut failure: Option<String> = None;
            for chunk in &chunks {
                let cmd = op.command_for(chunk);
                match Command::new(&shell)
                    .arg("-c")
                    .arg(&cmd)
                    .current_dir(&self.cwd)
                    .status()
                {
                    Ok(s) if !s.success() => failure = Some(format!("{}: {s}", op.name)),
                    Err(e) => failure = Some(format!("{}: {e}", op.name)),
                    _ => {}
                }
            }
            *term = self.init_terminal();
            self.status = failure.unwrap_or_else(|| opened(&op.name));
            self.reload();
        } else {
            let mut failure: Option<String> = None;
            for chunk in &chunks {
                let cmd = op.command_for(chunk);
                let r = Command::new(&shell)
                    .arg("-c")
                    .arg(&cmd)
                    .current_dir(&self.cwd)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn();
                if let Err(e) = r {
                    failure = Some(format!("{}: {e}", op.name));
                }
            }
            self.status = failure.unwrap_or_else(|| opened(&op.name));
        }
    }

    fn follow_symlink(&mut self, term: &mut DefaultTerminal) {
        let Some(e) = self.current().cloned() else {
            return;
        };
        let Ok(target) = fs::read_link(&e.path) else {
            self.status = "not a symlink".into();
            return;
        };
        let target = if target.is_absolute() {
            target
        } else {
            e.path.parent().unwrap_or(self.cwd.as_path()).join(target)
        };
        if target.is_dir() {
            self.cd(target, None);
        } else if target.exists() {
            self.open_target(term, &target);
        } else {
            self.status = format!("{}: broken symlink", target.display());
        }
    }

    fn fzf_jump(&mut self, term: &mut DefaultTerminal) {
        let preview = env::var_os("HOME").map(|h| {
            PathBuf::from(h)
                .join(".config/yazi/fzf-preview.sh")
                .display()
                .to_string()
        });
        let mut cmd = Command::new("fzf");
        cmd.arg("-m");
        if let Some(p) = preview.filter(|p| Path::new(p).exists()) {
            cmd.arg("--preview")
                .arg(format!("{p} {{}}"))
                .arg("--preview-window")
                .arg("right,50%,border-left");
        }
        cmd.current_dir(&self.cwd)
            .stdin(Stdio::inherit())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        self.restore_terminal();
        let out = cmd.output();
        *term = self.init_terminal();
        let out = match out {
            Ok(o) => o,
            Err(e) => {
                self.status = format!("fzf: {e}");
                return;
            }
        };
        if !out.status.success() && out.status.code() != Some(130) {
            self.status = format!("fzf exited with {}", out.status);
            return;
        }
        let lines: Vec<String> = String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(str::to_string)
            .collect();
        match lines.len() {
            0 => {}
            1 => {
                let path = self.cwd.join(&lines[0]);
                let path = fs::canonicalize(&path).unwrap_or(path);
                if path.is_dir() {
                    self.cd(path, None);
                } else if let Some(name) = path.file_name() {
                    let name = name.to_string_lossy().into_owned();
                    match path.parent() {
                        Some(parent) if parent != self.cwd.as_path() => {
                            self.cd(parent.to_path_buf(), Some(name));
                        }
                        _ => {
                            self.focus = Some(name);
                            self.reload();
                        }
                    }
                }
            }
            _ => {
                let paths: Vec<PathBuf> = lines
                    .iter()
                    .map(|l| self.cwd.join(l))
                    .map(|p| fs::canonicalize(&p).unwrap_or(p))
                    .filter(|p| p.exists())
                    .collect();
                let parent = paths
                    .first()
                    .and_then(|p| p.parent())
                    .map(Path::to_path_buf);
                let same_parent =
                    parent.is_some() && paths.iter().all(|p| p.parent() == parent.as_deref());
                if let (true, Some(parent)) = (same_parent, parent) {
                    if parent != self.cwd {
                        self.cd(parent.clone(), None);
                    }
                    self.selected = paths
                        .into_iter()
                        .filter(|p| p.parent() == Some(parent.as_path()))
                        .collect();
                } else {
                    self.selected = paths
                        .into_iter()
                        .filter(|p| p.parent() == Some(self.cwd.as_path()))
                        .collect();
                }
                self.list_dirty = true;
                self.status = format!("selected {} item(s)", self.selected.len());
            }
        }
    }

    /// Jump to a directory from zoxide's database using its interactive
    /// picker (which delegates to fzf when available).
    fn zoxide_jump(&mut self, term: &mut DefaultTerminal) {
        let mut cmd = Command::new("zoxide");
        cmd.args(["query", "--interactive"])
            .stdin(Stdio::inherit())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        self.restore_terminal();
        let out = cmd.output();
        *term = self.init_terminal();
        let out = match out {
            Ok(o) => o,
            Err(e) => {
                self.status = format!("zoxide: {e}");
                return;
            }
        };
        if !out.status.success() {
            if out.status.code() != Some(130) {
                self.status = format!("zoxide exited with {}", out.status);
            }
            return;
        }
        let path = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if path.is_empty() {
            return;
        }
        let path = PathBuf::from(path);
        if path.is_dir() {
            self.cd(path, None);
        } else {
            self.status = format!("zoxide: not a directory: {}", path.display());
        }
    }

    /// Put `text` on the system clipboard using the given MIME type.
    fn clipboard_set(&mut self, text: String, mime: &str, ok: String) {
        let mut cmd = if env::var_os("WAYLAND_DISPLAY").is_some() {
            let mut c = Command::new("wl-copy");
            c.arg("--type").arg(mime);
            c
        } else if env::var_os("DISPLAY").is_some() {
            let mut c = Command::new("xclip");
            c.args(["-selection", "clipboard", "-t", mime]);
            c
        } else {
            self.status = "no clipboard backend (wl-copy/xclip)".into();
            return;
        };
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        match cmd.spawn() {
            Ok(mut child) => {
                if let Some(mut stdin) = child.stdin.take() {
                    let _ = stdin.write_all(text.as_bytes());
                }
                match child.wait() {
                    Ok(_) => self.status = ok,
                    Err(e) => self.status = format!("clipboard: {e}"),
                }
            }
            Err(e) => self.status = format!("clipboard: {e}"),
        }
    }

    fn clipboard_copy(&mut self) {
        let targets: Vec<PathBuf> = self.targets().into_iter().filter(|p| !p.is_dir()).collect();
        if targets.is_empty() {
            self.status = "nothing to copy".into();
            return;
        }
        let text = targets
            .iter()
            .map(|p| file_uri(p))
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        let msg = format!("copied {} file(s)", targets.len());
        self.clipboard_set(text, "text/uri-list", msg);
    }

    /// Yazi's `c` prefix: copy paths, URLs, dir paths, names, etc.
    fn copy_paths(&mut self, kind: CopyKind) {
        let targets = self.targets();
        if targets.is_empty() {
            self.status = "nothing to copy".into();
            return;
        }
        let mut lines = Vec::new();
        for p in &targets {
            let value = match kind {
                CopyKind::Path => p.display().to_string(),
                CopyKind::Url => file_uri(p),
                CopyKind::DirPath => p
                    .parent()
                    .unwrap_or(self.cwd.as_path())
                    .display()
                    .to_string(),
                CopyKind::DirUrl => file_uri(p.parent().unwrap_or(self.cwd.as_path())),
                CopyKind::FileName => p
                    .file_name()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default(),
                CopyKind::NameNoExt => p
                    .file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default(),
            };
            if !value.is_empty() {
                lines.push(value);
            }
        }
        if lines.is_empty() {
            self.status = "nothing to copy".into();
            return;
        }
        let text = lines.join("\n") + "\n";
        let msg = format!("copied {} item(s)", lines.len());
        self.clipboard_set(text, "text/plain", msg);
    }

    fn clipboard_paste(&mut self) {
        let (prog, args): (&str, &[&str]) = if env::var_os("WAYLAND_DISPLAY").is_some() {
            ("wl-paste", &["--no-newline"])
        } else if env::var_os("DISPLAY").is_some() {
            ("xclip", &["-selection", "clipboard", "-o"])
        } else {
            self.status = "no clipboard backend (wl-paste/xclip)".into();
            return;
        };
        let out = match Command::new(prog).args(args).output() {
            Ok(o) => o,
            Err(e) => {
                self.status = format!("{prog}: {e}");
                return;
            }
        };
        let text = String::from_utf8_lossy(&out.stdout);
        let mut paths = Vec::new();
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            if line.starts_with("file://") {
                if let Some(p) = uri_path(line) {
                    paths.push(p);
                }
            } else {
                let p = PathBuf::from(line);
                if p.is_absolute() {
                    paths.push(p);
                }
            }
        }
        if paths.is_empty() {
            self.status = "clipboard has no file paths".into();
            return;
        }
        let pairs: Vec<(PathBuf, PathBuf)> = paths
            .into_iter()
            .filter(|src| src.exists())
            .filter_map(|src| {
                let name = src.file_name()?;
                let dst = unique(self.cwd.join(name));
                Some((src, dst))
            })
            .collect();
        if pairs.is_empty() {
            self.status = "clipboard has no file paths".into();
            return;
        }
        let n = pairs.len();
        self.spawn_task(
            TaskKind::Copy,
            format!("Paste {n} item(s) from clipboard"),
            TaskOp::Paste {
                pairs,
                cut: false,
                record_undo: true,
            },
        );
        self.status = format!("pasting {n} file(s) from clipboard…");
    }

    fn submit(&mut self, p: Prompt) {
        let name = self.input.as_str().trim().to_string();

        if p == Prompt::TabRename {
            self.tab_name = if name.is_empty() { None } else { Some(name) };
            self.save_active();
            return;
        }

        if p == Prompt::Bookmark {
            self.open_bookmark(&name);
            return;
        }

        if matches!(p, Prompt::SessionSave | Prompt::SessionLoad) {
            // Loading accepts the highlighted entry, so Enter on the list
            // works without typing. An exact typed name still wins.
            let name = if p == Prompt::SessionLoad {
                let typed = name;
                if session_path(&typed).is_some_and(|path| path.is_file()) {
                    typed
                } else {
                    self.completions
                        .get(self.completion_index)
                        .map(|c| c.display.clone())
                        .unwrap_or(typed)
                }
            } else {
                name
            };
            if name.is_empty() {
                return;
            }
            if p == Prompt::SessionSave {
                self.status = match self.save_session(&name) {
                    Ok(()) => format!("session '{name}' saved"),
                    Err(e) => format!("session '{name}': {e}"),
                };
            } else {
                self.load_session_by_name(&name);
            }
            return;
        }

        if name.is_empty() {
            return;
        }

        if p == Prompt::BookmarkName {
            self.create_bookmark(&name);
            return;
        }

        if p == Prompt::Cd {
            let path = self.expand_path(&name);
            let path = fs::canonicalize(&path).unwrap_or(path);
            self.cd(path, None);
            return;
        }

        if matches!(p, Prompt::SearchFd | Prompt::SearchRg) {
            let kind = if p == Prompt::SearchFd {
                SearchKind::Fd
            } else {
                SearchKind::Rg
            };
            self.start_search_job(Search {
                kind,
                query: name,
                root: self.cwd.clone(),
                results: Vec::new(),
                done: false,
            });
            return;
        }

        let r = match p {
            Prompt::Create => {
                if name.ends_with('/') {
                    fs::create_dir_all(self.cwd.join(name.trim_end_matches('/')))
                } else {
                    fs::OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(self.cwd.join(&name))
                        .map(|_| ())
                }
            }
            Prompt::Rename => match self.current() {
                Some(e) => {
                    let src = e.path.clone();
                    let dst = self.cwd.join(&name);
                    match fs::rename(&src, &dst) {
                        Ok(()) => {
                            self.push_undo(UndoRecord::Move {
                                pairs: vec![(dst, src)],
                            });
                            Ok(())
                        }
                        Err(e) => Err(e),
                    }
                }
                None => return,
            },
            Prompt::Delete
            | Prompt::Cd
            | Prompt::SearchFd
            | Prompt::SearchRg
            | Prompt::Shell
            | Prompt::Bookmark
            | Prompt::BookmarkName
            | Prompt::Session
            | Prompt::SessionSave
            | Prompt::SessionLoad
            | Prompt::SessionDelete => return,
            Prompt::TabRename => return,
        };
        match r {
            Ok(()) => {
                self.focus = Some(name.trim_end_matches('/').to_string());
                self.reload();
            }
            Err(e) => self.status = e.to_string(),
        }
    }

    /// Begin a `d` / `D` confirmation.
    fn start_delete(&mut self, mode: DeleteMode) {
        if mode != DeleteMode::EmptyTrash && self.targets().is_empty() {
            return;
        }
        self.visual = None;
        self.pending_delete = Some(mode);
        self.prompt_normal = false;
        self.prompt_op = None;
        self.mode = Mode::Prompt(Prompt::Delete);
    }

    /// The user answered `y` to a delete confirmation.
    fn confirm_delete(&mut self) {
        match self.pending_delete.take() {
            Some(DeleteMode::Trash) => self.trash_selected(),
            Some(DeleteMode::Permanent) => self.delete_selected(),
            Some(DeleteMode::FromTrash) => self.delete_from_trash(),
            Some(DeleteMode::EmptyTrash) => self.empty_trash(),
            None => {}
        }
    }

    fn is_trash_view(&self) -> bool {
        trash_view_path().as_deref() == Some(self.cwd.as_path())
    }

    /// `d` in the trash view permanently removes the selected entries.
    fn delete_from_trash(&mut self) {
        let targets = self.targets();
        if targets.is_empty() {
            return;
        }
        let infos: Vec<PathBuf> = targets
            .iter()
            .filter_map(|p| p.file_name().and_then(trash_info_for_name))
            .collect();
        self.selected.clear();
        self.visual = None;
        let n = targets.len();
        self.spawn_task(
            TaskKind::Delete,
            format!("Purge {n} item(s) from trash"),
            TaskOp::DeleteTrash {
                paths: targets,
                infos,
            },
        );
        self.status = format!("purging {n} item(s) from trash…");
    }

    fn empty_trash(&mut self) {
        self.selected.clear();
        self.visual = None;
        self.spawn_task(
            TaskKind::EmptyTrash,
            "Empty trash".into(),
            TaskOp::EmptyTrash,
        );
        self.status = "emptying trash…".into();
    }

    /// Restore the selected trash entries to their original locations.
    fn restore_selected(&mut self) {
        let targets = self.targets();
        let infos: Vec<PathBuf> = targets
            .iter()
            .filter_map(|p| p.file_name().and_then(trash_info_for_name))
            .collect();
        if infos.is_empty() {
            self.status = "no trash info for the selection".into();
            return;
        }
        self.selected.clear();
        self.visual = None;
        let n = infos.len();
        self.spawn_task(
            TaskKind::Restore,
            format!("Restore {n} item(s)"),
            TaskOp::Restore { infos },
        );
        self.status = format!("restoring {n} item(s)…");
    }

    fn trash_selected(&mut self) {
        let targets = self.targets();
        if targets.is_empty() {
            return;
        }
        self.selected.clear();
        self.visual = None;
        let n = targets.len();
        self.spawn_task(
            TaskKind::Trash,
            format!("Trash {n} item(s)"),
            TaskOp::Trash { paths: targets },
        );
        self.status = format!("trashing {n} item(s)…");
    }

    fn delete_selected(&mut self) {
        let targets = self.targets();
        if targets.is_empty() {
            return;
        }
        self.selected.clear();
        self.visual = None;
        let n = targets.len();
        self.spawn_task(
            TaskKind::Delete,
            format!("Delete {n} item(s)"),
            TaskOp::Delete { paths: targets },
        );
        self.status = format!("deleting {n} item(s)…");
    }

    fn paste(&mut self, force: bool) {
        let Some((paths, cut)) = self.yank.clone() else {
            self.status = "nothing to paste".into();
            return;
        };
        let pairs: Vec<(PathBuf, PathBuf)> = paths
            .into_iter()
            .filter_map(|src| {
                let name = src.file_name()?;
                let target = self.cwd.join(name);
                let dst = if force { target } else { unique(target) };
                Some((src, dst))
            })
            .collect();
        if pairs.is_empty() {
            self.status = "nothing to paste".into();
            return;
        }
        let n = pairs.len();
        self.selected.clear();
        self.visual = None;
        self.list_dirty = true;
        self.spawn_task(
            if cut { TaskKind::Move } else { TaskKind::Copy },
            format!("{} {n} item(s)", if cut { "Move" } else { "Copy" }),
            TaskOp::Paste {
                pairs,
                cut,
                record_undo: true,
            },
        );
        if cut {
            self.yank = None;
        }
        self.status = format!("{} {n} item(s)…", if cut { "moving" } else { "copying" });
    }

    /// Destination paths for symlink/hardlink tasks from the current yank.
    fn link_pairs(&self) -> Vec<(PathBuf, PathBuf)> {
        let Some((paths, _)) = self.yank.clone() else {
            return Vec::new();
        };
        paths
            .into_iter()
            .filter_map(|src| {
                let name = src.file_name()?;
                let dst = unique(self.cwd.join(name));
                Some((src, dst))
            })
            .collect()
    }

    /// Symlink yanked files into the cwd (Yazi's `-` and `_`).
    fn link(&mut self, relative: bool) {
        let pairs = self.link_pairs();
        if pairs.is_empty() {
            self.status = "nothing to link".into();
            return;
        }
        let n = pairs.len();
        self.spawn_task(
            TaskKind::Link,
            format!("Symlink {n} item(s)"),
            TaskOp::Link { pairs, relative },
        );
        self.status = format!("linking {n} item(s)…");
    }

    /// Hardlink yanked files into the cwd (Yazi's `Ctrl+-`).
    fn hardlink(&mut self) {
        let pairs = self.link_pairs();
        if pairs.is_empty() {
            self.status = "nothing to link".into();
            return;
        }
        let n = pairs.len();
        self.spawn_task(
            TaskKind::Hardlink,
            format!("Hardlink {n} item(s)"),
            TaskOp::Hardlink { pairs },
        );
        self.status = format!("hardlinking {n} item(s)…");
    }

    fn push_undo(&mut self, record: UndoRecord) {
        self.undo.push(record);
        if self.undo.len() > UNDO_LIMIT {
            self.undo.drain(0..self.undo.len() - UNDO_LIMIT);
        }
    }

    /// `u`: reverse the most recent completed operation. A partial undo puts
    /// the unfinished part back on the stack when its task finishes.
    fn undo_last(&mut self) {
        let Some(record) = self.undo.pop() else {
            self.status = "nothing to undo".into();
            return;
        };
        let title = format!("Undo {}", record.label());
        self.spawn_task(TaskKind::Undo, title, TaskOp::Undo { record });
        self.status = "undoing…".into();
    }

    fn spawn_task(&mut self, kind: TaskKind, title: String, op: TaskOp) {
        let state = Arc::new(Mutex::new(TaskState {
            status: TaskStatus::Running,
            progress: TaskProgress::default(),
            undo: None,
        }));
        let cancel = Arc::new(AtomicBool::new(false));
        let thread_state = Arc::clone(&state);
        let thread_cancel = Arc::clone(&cancel);
        std::thread::spawn(move || run_task(op, &thread_state, &thread_cancel));
        self.tasks.push(Task {
            id: self.task_next_id,
            kind,
            title,
            state,
            cancel,
            started: Instant::now(),
            finished: None,
        });
        self.task_next_id = self.task_next_id.wrapping_add(1);
    }

    /// Refresh task progress. Returns true while the overlay needs redrawing.
    fn poll_tasks(&mut self) -> bool {
        let mut changed = false;
        let mut finished = None;
        let mut undo_count = 0;
        let mut records = Vec::new();
        for task in &mut self.tasks {
            let (status, undo) = match task.state.lock() {
                Ok(s) => (s.status, s.undo.clone()),
                Err(_) => continue,
            };
            if status == TaskStatus::Running {
                changed = true;
            } else if task.finished.is_none() {
                task.finished = Some(Instant::now());
                changed = true;
                if let Some(record) = undo {
                    records.push(record);
                    undo_count += 1;
                }
                finished = Some((task.title.clone(), status));
            }
        }
        for record in records {
            self.push_undo(record);
        }
        if finished.is_some() {
            self.reload();
        }
        if let Some((title, status)) = finished {
            self.status = if undo_count > 0 {
                format!("{title}: {} · u to undo", status.label())
            } else {
                format!("{title}: {}", status.label())
            };
        }
        if !self.tasks_running() {
            self.quit_warned = false;
        }
        changed
    }

    /// Whether quitting is allowed now. With unfinished tasks running, warn
    /// once and return false; `retry` is the key named in the warning.
    fn quit_allowed(&mut self, retry: &str) -> bool {
        if self.confirm_quit
            && self.config.confirm.quit_with_tasks
            && self.tasks_running()
            && !self.quit_warned
        {
            self.quit_warned = true;
            self.status = format!("unfinished tasks — press {retry} again to quit");
            false
        } else {
            true
        }
    }

    fn tasks_running(&self) -> bool {
        self.tasks.iter().any(|task| {
            task.state
                .lock()
                .map(|s| s.status == TaskStatus::Running)
                .unwrap_or(false)
        })
    }

    /// Write the current selection to the chooser file. On a plain quit only
    /// an existing selection is written (like nnn); picker-mode `Enter` also
    /// includes the hovered entry when nothing is selected.
    fn write_chooser(&mut self, include_hovered: bool) {
        let Some(dest) = self.chooser_file.clone() else {
            return;
        };
        let mut paths: Vec<PathBuf> = self.selected.iter().cloned().collect();
        if paths.is_empty() && include_hovered {
            if let Some(e) = self.current() {
                paths.push(e.path.clone());
            }
        }
        if paths.is_empty() {
            return;
        }
        let out = chooser_bytes(&paths, self.chooser_null);
        if dest == Path::new("-") {
            self.chooser_stdout = Some(out);
        } else if let Err(e) = fs::write(&dest, &out) {
            eprintln!("nnnyaz: cannot write chooser file {}: {e}", dest.display());
        }
    }

    /// When picker output goes to stdout, point fd 1 at the controlling
    /// terminal for the duration of the TUI so escape sequences do not pollute
    /// the picked paths. Returns the original stdout fd for restoration.
    pub fn redirect_stdout_for_chooser(&self) -> Option<rustix::fd::OwnedFd> {
        if self.chooser_file.as_deref() != Some(Path::new("-")) {
            return None;
        }
        let tty = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/tty")
            .ok()?;
        let saved = rustix::io::dup(rustix::stdio::stdout()).ok()?;
        rustix::stdio::dup2_stdout(&tty).ok()?;
        Some(saved)
    }

    /// Flush deferred `-p -` output after the terminal has been restored, so
    /// the picked paths are visible in the caller's shell.
    pub fn flush_chooser_stdout(&mut self) {
        if let Some(out) = self.chooser_stdout.take() {
            let mut stdout = io::stdout();
            let _ = stdout.write_all(&out);
            let _ = stdout.flush();
        }
    }

    fn task_move(&mut self, delta: isize) {
        if self.tasks.is_empty() {
            self.task_cursor = 0;
            return;
        }
        let current = self.task_cursor.min(self.tasks.len() - 1) as isize;
        self.task_cursor = (current + delta).clamp(0, self.tasks.len() as isize - 1) as usize;
    }

    fn cancel_task(&mut self) {
        let Some(task) = self.tasks.get(self.task_cursor) else {
            return;
        };
        let running = task
            .state
            .lock()
            .map(|s| s.status == TaskStatus::Running)
            .unwrap_or(false);
        if running {
            task.cancel.store(true, Ordering::Relaxed);
            self.status = format!("cancelling: {}", task.title);
        } else {
            self.status = "task already finished".into();
        }
    }

    fn inspect_task(&mut self) {
        let Some(task) = self.tasks.get(self.task_cursor) else {
            return;
        };
        let (status, progress, elapsed) = {
            let state = match task.state.lock() {
                Ok(s) => s,
                Err(_) => return,
            };
            (
                state.status,
                state.progress.clone(),
                task.started.elapsed().as_secs_f64(),
            )
        };
        let mut lines = vec![
            InfoLine::Section("Task"),
            InfoLine::Field("ID", task.id.to_string()),
            InfoLine::Field("Title", task.title.clone()),
            InfoLine::Field("Kind", task.kind.label().to_string()),
            InfoLine::Field("Status", status.label().to_string()),
            InfoLine::Field(
                "Progress",
                format!(
                    "{} / {} ({}%)",
                    progress.done.min(progress.total),
                    progress.total,
                    task_percent(&progress)
                ),
            ),
            InfoLine::Field("Elapsed", format_duration(elapsed)),
        ];
        if !progress.current.is_empty() {
            lines.push(InfoLine::Field("Current", progress.current.clone()));
        }
        lines.push(InfoLine::Section("Errors"));
        if progress.errors.is_empty() {
            lines.push(InfoLine::Text("  (none)".into()));
        } else {
            for error in &progress.errors {
                lines.push(InfoLine::Text(format!("  {error}")));
            }
        }
        if !progress.output.is_empty() {
            lines.push(InfoLine::Section("Output"));
            for line in &progress.output {
                lines.push(InfoLine::Text(format!("  {line}")));
            }
        }
        self.info = Some(Info { lines });
        self.info_cursor = 0;
        self.info_scroll = 0;
        self.info_from_tasks = true;
        self.mode = Mode::Info;
    }

    fn close_info(&mut self) {
        self.info = None;
        self.mode = if self.info_from_tasks {
            Mode::Tasks
        } else {
            Mode::Normal
        };
        self.info_from_tasks = false;
    }

    fn open_help(&mut self) {
        self.mode = Mode::Help;
        self.help_scroll = 0;
        self.help_query.clear();
        self.help_match = None;
        self.help_search = false;
        self.input.clear();
    }

    fn close_help(&mut self) {
        self.mode = Mode::Normal;
        self.help_search = false;
        self.input.clear();
        self.pending.clear();
    }

    fn handle_help_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        if self.help_search {
            match key.code {
                KeyCode::Esc => {
                    self.help_search = false;
                    self.input.clear();
                    self.help_query.clear();
                    self.help_match = None;
                }
                KeyCode::Enter => {
                    self.help_query = self.input.as_str().trim().to_string();
                    self.help_search = false;
                    if self.help_match.is_none() {
                        self.help_jump(true);
                    }
                }
                KeyCode::Char('c') if ctrl => {
                    self.help_search = false;
                    self.input.clear();
                    self.help_query.clear();
                    self.help_match = None;
                }
                KeyCode::Backspace => {
                    self.input.backspace();
                    self.help_sync_query();
                }
                KeyCode::Delete => {
                    self.input.delete();
                    self.help_sync_query();
                }
                KeyCode::Left if shift => self.input.select_left(),
                KeyCode::Right if shift => self.input.select_right(),
                KeyCode::Home if shift => self.input.select_home(),
                KeyCode::End if shift => self.input.select_end(),
                KeyCode::Left => self.input.move_left(),
                KeyCode::Right => self.input.move_right(),
                KeyCode::Home => self.input.move_home(),
                KeyCode::End => self.input.move_end(),
                KeyCode::Up => self.help_jump(false),
                KeyCode::Down => self.help_jump(true),
                KeyCode::Char(c) if ctrl => {
                    if apply_ctrl_edit(&mut self.input, c, shift) {
                        self.help_sync_query();
                    }
                }
                KeyCode::Char(c) => {
                    self.input.insert(c);
                    self.help_sync_query();
                }
                _ => {}
            }
            return;
        }
        if self.handle_help_mapped_key(key) {
            return;
        }
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('~') | KeyCode::F(1) => {
                self.close_help()
            }
            KeyCode::Char('c') if ctrl => self.close_help(),
            KeyCode::Char('/') => {
                self.help_search = true;
                self.input.set(self.help_query.clone());
            }
            KeyCode::Char('n') => self.help_jump(true),
            KeyCode::Char('N') => self.help_jump(false),
            KeyCode::Char('j') | KeyCode::Down => self.help_scroll_by(1),
            KeyCode::Char('k') | KeyCode::Up => self.help_scroll_by(-1),
            KeyCode::Char('d') if ctrl => self.help_scroll_by(self.help_page as isize / 2),
            KeyCode::Char('u') if ctrl => self.help_scroll_by(-(self.help_page as isize / 2)),
            KeyCode::Char('f') if ctrl => self.help_scroll_by(self.help_page as isize),
            KeyCode::Char('b') if ctrl => self.help_scroll_by(-(self.help_page as isize)),
            KeyCode::PageDown => self.help_scroll_by(self.help_page as isize),
            KeyCode::PageUp => self.help_scroll_by(-(self.help_page as isize)),
            KeyCode::Char('g') | KeyCode::Home => self.help_scroll = 0,
            KeyCode::Char('G') | KeyCode::End => {
                self.help_scroll = HELP_ROWS.len().saturating_sub(self.help_page.max(1));
            }
            _ => {}
        }
    }

    /// Feed a key into Yazi's `[help]` keymap. Returns `true` when the key was
    /// consumed; unbound keys fall through to nnnyaz's built-in help keys.
    fn handle_help_mapped_key(&mut self, key: KeyEvent) -> bool {
        // Esc cancels a pending `[help]` prefix instead of closing the overlay.
        if !self.pending.is_empty() && key.code == KeyCode::Esc {
            self.pending.clear();
            return true;
        }
        let next = {
            let root = self.config.keymap.node(Context::Help);
            let Some(node) = root.walk(&self.pending) else {
                self.pending.clear();
                return false;
            };
            node.child(&key)
                .map(|(chord, child)| (*chord, child.has_children(), child.action().cloned()))
        };
        let Some((chord, has_children, action)) = next else {
            self.pending.clear();
            return false;
        };
        if has_children {
            self.pending.push(chord);
            return true;
        }
        self.pending.clear();
        if let Some(action) = action {
            self.run_help_action(action);
        }
        true
    }

    /// Run a Yazi help-menu action (`close`, `escape`, `arrow …`).
    fn run_help_action(&mut self, action: Action) {
        match action {
            Action::Chain(actions) => {
                for action in actions {
                    self.run_help_action(action);
                }
            }
            Action::Close | Action::Escape => self.close_help(),
            Action::Move(n) => self.help_scroll_by(n),
            Action::HalfPage(n) => self.help_scroll_by(n as isize * self.help_page as isize / 2),
            Action::Page(n) => self.help_scroll_by(n as isize * self.help_page as isize),
            Action::Top => self.help_scroll = 0,
            Action::Bottom => {
                self.help_scroll = HELP_ROWS.len().saturating_sub(self.help_page.max(1));
            }
            _ => {}
        }
    }

    /// Keep the live query in sync while typing in the help search prompt.
    fn help_sync_query(&mut self) {
        self.help_query = self.input.as_str().trim().to_string();
        self.help_match = None;
        self.help_jump(true);
    }

    fn help_matches(&self) -> Vec<usize> {
        help_match_indices(&self.help_query)
    }

    /// Move to the next/previous match, wrapping around. `None` starts at the
    /// first match going forward and the last going backward.
    fn help_jump(&mut self, forward: bool) {
        let matches = self.help_matches();
        let Some(next) = help_next_match(&matches, self.help_match, forward) else {
            self.help_match = None;
            return;
        };
        self.help_match = Some(next);
        self.help_reveal(next);
    }

    fn help_reveal(&mut self, index: usize) {
        let page = self.help_page.max(1);
        if index < self.help_scroll {
            self.help_scroll = index;
        } else if index >= self.help_scroll + page {
            self.help_scroll = index + 1 - page;
        }
        self.help_scroll = self.help_scroll.min(HELP_ROWS.len().saturating_sub(page));
    }

    fn help_scroll_by(&mut self, delta: isize) {
        let max = HELP_ROWS.len().saturating_sub(self.help_page.max(1)) as isize;
        self.help_scroll = (self.help_scroll as isize + delta).clamp(0, max) as usize;
    }

    fn goto_trash(&mut self) {
        if let Err(e) = ensure_trash_dirs() {
            self.status = format!("trash: {e}");
            return;
        }
        let Some(files) = trash_view_path() else {
            self.status = "trash: HOME is not set".into();
            return;
        };
        self.cd(files, None);
        if self.entries.is_empty() {
            self.status = "trash is empty".into();
        }
    }

    fn start_search(&mut self, kind: SearchKind) {
        self.stop_search_job();
        self.input.clear();
        self.completions.clear();
        self.prompt_normal = false;
        self.prompt_op = None;
        self.mode = Mode::Prompt(match kind {
            SearchKind::Fd => Prompt::SearchFd,
            SearchKind::Rg => Prompt::SearchRg,
        });
    }

    fn start_shell(&mut self, block: bool) {
        self.input.clear();
        self.completions.clear();
        self.shell_block = block;
        self.shell_history_pos = None;
        self.prompt_normal = false;
        self.prompt_op = None;
        self.mode = Mode::Prompt(Prompt::Shell);
    }

    /// `<A-p>`: show the hovered/selection's metadata with an editable octal
    /// permissions field. Enter applies chmod to every target.
    fn start_properties(&mut self) {
        let paths = self.targets();
        let Some(first) = paths.first().cloned() else {
            return;
        };
        let meta = fs::metadata(&first)
            .or_else(|_| fs::symlink_metadata(&first))
            .ok();
        let lmeta = fs::symlink_metadata(&first).ok();
        let is_link = lmeta.as_ref().is_some_and(|m| m.file_type().is_symlink());
        let kind = if is_link {
            "symlink"
        } else if meta.as_ref().is_some_and(|m| m.is_dir()) {
            "directory"
        } else {
            match detect::detect(&first) {
                Kind::Text => "text",
                Kind::Json => "json",
                Kind::Image => "image",
                Kind::Video => "video",
                Kind::Pdf => "pdf",
                Kind::Font => "font",
                Kind::Archive => "archive",
                Kind::Binary => "binary",
            }
        };
        let mode = meta
            .as_ref()
            .map(|m| format!("{:04o}", m.mode() & 0o7777))
            .unwrap_or_else(|| "----".into());
        let owner = match meta.as_ref() {
            Some(m) => {
                let user = id_name("/etc/passwd", m.uid()).unwrap_or_else(|| m.uid().to_string());
                let group = id_name("/etc/group", m.gid()).unwrap_or_else(|| m.gid().to_string());
                format!("{user}:{group}")
            }
            None => "-".into(),
        };
        let name = if paths.len() == 1 {
            first
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("?")
                .to_string()
        } else {
            format!("{} selected items", paths.len())
        };
        let mut input = Input::new(mode.clone());
        input.select_all();
        self.properties = Some(Properties {
            paths,
            name,
            path: first.display().to_string(),
            kind: kind.to_string(),
            size: meta
                .as_ref()
                .map(|m| human(m.len()))
                .unwrap_or_else(|| "-".into()),
            modified: format_time(meta.as_ref().and_then(|m| m.modified().ok())),
            owner,
            mode,
            input,
        });
        self.mode = Mode::Properties;
    }

    fn handle_properties_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        if !ctrl && matches!(key.code, KeyCode::Esc | KeyCode::Char('q')) {
            self.properties = None;
            self.mode = Mode::Normal;
            return;
        }
        match key.code {
            KeyCode::Enter if !ctrl => self.apply_properties(),
            KeyCode::Backspace => {
                if let Some(p) = &mut self.properties {
                    p.input.backspace();
                }
            }
            KeyCode::Delete => {
                if let Some(p) = &mut self.properties {
                    p.input.delete();
                }
            }
            KeyCode::Left if shift => {
                if let Some(p) = &mut self.properties {
                    p.input.select_left();
                }
            }
            KeyCode::Right if shift => {
                if let Some(p) = &mut self.properties {
                    p.input.select_right();
                }
            }
            KeyCode::Home if shift => {
                if let Some(p) = &mut self.properties {
                    p.input.select_home();
                }
            }
            KeyCode::End if shift => {
                if let Some(p) = &mut self.properties {
                    p.input.select_end();
                }
            }
            KeyCode::Left => {
                if let Some(p) = &mut self.properties {
                    p.input.move_left();
                }
            }
            KeyCode::Right => {
                if let Some(p) = &mut self.properties {
                    p.input.move_right();
                }
            }
            KeyCode::Home => {
                if let Some(p) = &mut self.properties {
                    p.input.move_home();
                }
            }
            KeyCode::End => {
                if let Some(p) = &mut self.properties {
                    p.input.move_end();
                }
            }
            KeyCode::Char(c) if ctrl => {
                if let Some(p) = &mut self.properties {
                    apply_ctrl_edit(&mut p.input, c, shift);
                }
            }
            KeyCode::Char(c) if !ctrl && ('0'..='7').contains(&c) => {
                if let Some(p) = &mut self.properties {
                    p.input.insert(c);
                }
            }
            _ => {}
        }
    }

    /// Validate the octal field, chmod every target, and record the old modes
    /// so `u` can restore them.
    fn apply_properties(&mut self) {
        let Some(state) = self.properties.take() else {
            self.mode = Mode::Normal;
            return;
        };
        self.mode = Mode::Normal;
        let Some(mode) = octal_mode(state.input.as_str()) else {
            self.status = "chmod: enter an octal mode from 0000 to 7777".into();
            return;
        };
        let mut entries = Vec::new();
        let mut errors = Vec::new();
        for path in &state.paths {
            match fs::metadata(path) {
                Ok(meta) => {
                    let old = meta.mode() & 0o7777;
                    if old == mode {
                        continue;
                    }
                    match fs::set_permissions(path, fs::Permissions::from_mode(mode)) {
                        Ok(()) => entries.push((path.clone(), old)),
                        Err(e) => errors.push(format!("{}: {e}", path.display())),
                    }
                }
                Err(e) => errors.push(format!("{}: {e}", path.display())),
            }
        }
        if !entries.is_empty() {
            self.push_undo(UndoRecord::Mode { entries });
            self.status = format!("chmod {:04o} on {} item(s)", mode, state.paths.len());
        } else if errors.is_empty() {
            self.status = "permissions unchanged".into();
        }
        if !errors.is_empty() {
            self.status = format!("chmod: {}", errors.join("; "));
        }
        self.reload();
    }

    /// Recall a command with Up/Down in the shell prompt, following nnn's
    /// wrap-around behavior.
    fn shell_history_move(&mut self, up: bool) {
        let Some(pos) = shell_history_step(self.shell_history.len(), self.shell_history_pos, up)
        else {
            return;
        };
        self.shell_history_pos = Some(pos);
        self.input.set(self.shell_history[pos].clone());
    }

    fn record_shell_command(&mut self, cmd: &str) {
        push_shell_history(&mut self.shell_history, cmd);
        self.shell_history_pos = None;
    }

    /// Editing the recalled command leaves history-browsing mode.
    fn note_prompt_edit(&mut self, p: Prompt) {
        if p == Prompt::Shell {
            self.shell_history_pos = None;
        }
    }

    /// Persist the shell history on exit when `-f` was given. nnn skips this
    /// in picker mode, and so do we.
    pub fn save_shell_history(&self) {
        if self.chooser_file.is_some() {
            return;
        }
        let Some(path) = self.shell_history_file.as_deref() else {
            return;
        };
        let mut text = self.shell_history.join("\n");
        if !text.is_empty() {
            text.push('\n');
        }
        if let Some(dir) = path.parent() {
            let _ = fs::create_dir_all(dir);
        }
        let _ = write_state_file(path, text);
    }

    /// Run a shell command in the current directory. Yazi's `;` runs it in the
    /// background as a task; `:` (`--block`) hands the terminal over to it.
    fn run_shell(&mut self, term: &mut DefaultTerminal) {
        let cmd = self.input.as_str().trim().to_string();
        if cmd.is_empty() {
            return;
        }
        self.record_shell_command(&cmd);
        if !self.shell_block {
            self.spawn_task(
                TaskKind::Shell,
                format!("Shell: {cmd}"),
                TaskOp::Shell {
                    command: cmd.clone(),
                    cwd: self.cwd.clone(),
                },
            );
            self.status = format!("shell: {cmd}…");
            return;
        }
        let shell = env::var("SHELL").unwrap_or_else(|_| "/bin/sh".into());
        self.restore_terminal();
        let r = Command::new(&shell)
            .arg("-c")
            .arg(&cmd)
            .current_dir(&self.cwd)
            .status();
        *term = self.init_terminal();
        match r {
            Ok(s) if !s.success() => self.status = format!("shell: {s}"),
            Err(e) => self.status = format!("shell: {e}"),
            _ => {}
        }
        self.reload();
    }

    fn suspend(&mut self, term: &mut DefaultTerminal) {
        self.restore_terminal();
        let _ =
            rustix::process::kill_process(rustix::process::getpid(), rustix::process::Signal::Tstp);
        *term = self.init_terminal();
        self.reload();
    }

    fn start_find(&mut self, forward: bool) {
        self.find_origin = self.state.selected();
        self.find_query.clear();
        self.find_forward = forward;
        self.mode = Mode::Find;
    }

    fn find_match(&mut self, from: usize, forward: bool, query: &str, include_from: bool) {
        let n = self.entries.len();
        if n == 0 || query.is_empty() {
            return;
        }
        let start = if include_from {
            from
        } else if forward {
            (from + 1) % n
        } else {
            (from + n - 1) % n
        };
        let mut i = start;
        for _ in 0..n {
            if smart_contains(&self.entries[i].name, query) {
                self.state.select(Some(i));
                return;
            }
            i = if forward {
                (i + 1) % n
            } else {
                (i + n - 1) % n
            };
        }
    }

    fn find_next(&mut self, forward: bool) {
        let Some(query) = self.last_find.clone() else {
            return;
        };
        let from = self.state.selected().unwrap_or(0);
        self.find_match(from, forward, &query, false);
    }

    /// 1-based position of the cursor among entries matching `query`, plus the
    /// total number of matches. Returns `(0, 0)` when the query is empty.
    fn find_progress(&self, query: &str) -> (usize, usize) {
        if query.is_empty() {
            return (0, 0);
        }
        let current = self.state.selected();
        let mut pos = 0;
        let mut total = 0;
        for (i, entry) in self.entries.iter().enumerate() {
            if smart_contains(&entry.name, query) {
                total += 1;
                if Some(i) == current {
                    pos = total;
                }
            }
        }
        (pos, total)
    }

    fn set_linemode(&mut self, mode: Linemode) {
        self.linemode = mode;
        self.list_dirty = true;
    }

    /// Enter the Yazi-style spot: the preview fills the screen and `j`/`k`
    /// scroll it while `h`/`l` swipe through neighbouring files. Metadata stays
    /// available with `<Tab>` (the info overlay).
    fn open_spot(&mut self) {
        if self.current().is_none() {
            return;
        }
        self.preview.set_preview_seek(0);
        self.mode = Mode::Spot;
    }

    /// Build the `Tab` overlay for the hovered entry.
    fn open_info(&mut self) {
        let Some(e) = self.current().cloned() else {
            return;
        };
        let meta = fs::symlink_metadata(&e.path).ok();
        let is_link = meta
            .as_ref()
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false);
        let kind = if is_link {
            "symlink"
        } else if e.is_dir {
            "directory"
        } else {
            match detect::detect(&e.path) {
                Kind::Text => "text",
                Kind::Json => "json",
                Kind::Image => "image",
                Kind::Video => "video",
                Kind::Pdf => "pdf",
                Kind::Font => "font",
                Kind::Archive => "archive",
                Kind::Binary => "binary",
            }
        };

        let mut lines: Vec<InfoLine> = vec![InfoLine::Section("Base")];
        lines.push(InfoLine::Field("Name", e.name.clone()));
        lines.push(InfoLine::Field("Path", e.path.display().to_string()));
        lines.push(InfoLine::Field("Type", kind.to_string()));
        if let Some(mime) = openwith::file_mime(&e.path) {
            lines.push(InfoLine::Field("Mimetype", mime));
        }
        if let Ok(target) = fs::read_link(&e.path) {
            lines.push(InfoLine::Field("Link to", target.display().to_string()));
        }
        if self.is_trash_view() {
            if let Some(name) = e.path.file_name() {
                if let Some(info_path) = trash_info_for_name(name) {
                    if let Some(info) = parse_trashinfo(&info_path) {
                        lines.push(InfoLine::Section("Trash"));
                        lines.push(InfoLine::Field(
                            "Original",
                            info.original.display().to_string(),
                        ));
                        lines.push(InfoLine::Field("Deleted", info.date));
                    }
                }
            }
        }
        lines.push(InfoLine::Field(
            "Created",
            format!("{} ({})", format_time(e.created), format_age(e.created)),
        ));
        lines.push(InfoLine::Field(
            "Modified",
            format!("{} ({})", format_time(e.modified), format_age(e.modified)),
        ));
        if let Some(m) = &meta {
            if let Ok(accessed) = m.accessed() {
                lines.push(InfoLine::Field("Accessed", format_time(Some(accessed))));
            }
        }

        if e.is_dir {
            lines.push(InfoLine::Section("Folder"));
            let (bytes, complete) = dir_size(&e.path, Duration::from_millis(400));
            let size = if complete {
                human(bytes)
            } else {
                format!("{} (?)", human(bytes))
            };
            lines.push(InfoLine::Field("Size", size));
            if let Ok(rd) = fs::read_dir(&e.path) {
                lines.push(InfoLine::Field("Entries", rd.flatten().count().to_string()));
            }
        } else {
            lines.push(InfoLine::Section("File"));
            lines.push(InfoLine::Field(
                "Size",
                format!("{} ({} bytes)", human(e.size), e.size),
            ));
        }

        match detect::detect(&e.path) {
            Kind::Image => {
                lines.push(InfoLine::Section("Image"));
                if let Ok(Some(fmt)) = infer::get_from_path(&e.path) {
                    lines.push(InfoLine::Field("Format", fmt.extension().to_uppercase()));
                }
                if let Ok((w, h)) = image::image_dimensions(&e.path) {
                    lines.push(InfoLine::Field("Size", format!("{w}×{h}")));
                }
            }
            Kind::Video => {
                lines.push(InfoLine::Section("Video"));
                let v = video_info(&e.path);
                if let Some(d) = v.duration {
                    lines.push(InfoLine::Field("Duration", format_duration(d)));
                }
                if let (Some(w), Some(h)) = (v.width, v.height) {
                    lines.push(InfoLine::Field("Size", format!("{w}×{h}")));
                }
                if let Some(codec) = v.codec {
                    lines.push(InfoLine::Field("Codec", codec));
                }
            }
            _ => {}
        }

        if let Some(m) = &meta {
            lines.push(InfoLine::Section("Metadata"));
            let owner = id_name("/etc/passwd", e.uid)
                .map(|n| format!("{n} ({})", e.uid))
                .unwrap_or_else(|| e.uid.to_string());
            let group = id_name("/etc/group", e.gid)
                .map(|n| format!("{n} ({})", e.gid))
                .unwrap_or_else(|| e.gid.to_string());
            lines.push(InfoLine::Field("Owner", format!("{owner} : {group}")));
            lines.push(InfoLine::Field(
                "Permissions",
                format!("{} ({:04o})", permissions(e.mode), e.mode & 0o7777),
            ));
            lines.push(InfoLine::Field(
                "Inode",
                format!("{} · {} link(s)", m.ino(), m.nlink()),
            ));
        }

        if let Some((pkind, n)) = self.preview.artifact_meta() {
            lines.push(InfoLine::Section("Preview"));
            lines.push(InfoLine::Field("Kind", pkind.to_string()));
            lines.push(InfoLine::Field("Lines", n.to_string()));
            if let Some(pages) = self.preview.pdf_pages() {
                lines.push(InfoLine::Field(
                    "Page",
                    format!("{} / {pages}", self.preview.page() + 1),
                ));
            }
        }
        self.info = Some(Info { lines });
        self.info_cursor = 0;
        self.info_scroll = 0;
        self.info_from_tasks = false;
        self.mode = Mode::Info;
    }

    fn info_move(&mut self, delta: isize) {
        let Some(info) = &self.info else {
            return;
        };
        let len = info.lines.len();
        if len == 0 {
            return;
        }
        let cur = self.info_cursor.min(len - 1) as isize;
        self.info_cursor = (cur + delta).clamp(0, len as isize - 1) as usize;
        let page = self.page.max(1);
        if self.info_cursor < self.info_scroll {
            self.info_scroll = self.info_cursor;
        } else if self.info_cursor >= self.info_scroll + page {
            self.info_scroll = self.info_cursor + 1 - page;
        }
    }

    fn info_swipe(&mut self, delta: isize) {
        self.move_by(delta);
        self.open_info();
    }

    fn copy_spot_target(&mut self) {
        let Some(entry) = self.current() else {
            return;
        };
        let text = format!("{}\n", entry.path.display());
        self.clipboard_set(text, "text/plain", "copied path".into());
    }

    /// `file -b`'s description of the hovered entry, cached by path and mtime.
    /// Mirrors nnn's `-i`, which runs `file -b` for the info bar.
    fn file_description(&mut self, path: &Path, mtime: Option<SystemTime>) -> String {
        if let Some((cached_path, cached_mtime, desc)) = &self.file_info_cache {
            if cached_path == path && *cached_mtime == mtime {
                return desc.clone();
            }
        }
        let desc = match Command::new("file").arg("-b").arg("--").arg(path).output() {
            Ok(out) if out.status.success() => {
                String::from_utf8_lossy(&out.stdout).trim().to_string()
            }
            _ => String::new(),
        };
        self.file_info_cache = Some((path.to_path_buf(), mtime, desc.clone()));
        desc
    }

    fn info_copy_cell(&mut self) {
        let Some(info) = &self.info else {
            return;
        };
        let Some(line) = info.lines.get(self.info_cursor) else {
            return;
        };
        let text = match line {
            InfoLine::Field(_, value) => value.clone(),
            InfoLine::Section(title) => title.to_string(),
            InfoLine::Text(value) => value.clone(),
        };
        self.clipboard_set(text + "\n", "text/plain", "copied cell".into());
    }

    fn clamp_prompt_normal(&mut self) {
        if !self.prompt_normal || self.input.as_str().is_empty() {
            return;
        }
        let end = self.input.normal_end();
        if self.input.cursor > end {
            self.input.cursor = end;
        }
    }

    fn visual_active(&self) -> bool {
        self.prompt_normal && self.prompt_visual && self.input.anchor.is_some()
    }

    /// Characterwise visual selection. Vim's default `selection=inclusive`, so
    /// the character under the cursor is part of the selection too.
    fn visual_range(&self) -> Option<Range<usize>> {
        if !self.visual_active() || self.input.as_str().is_empty() {
            return None;
        }
        let anchor = self.input.anchor?;
        let start = anchor.min(self.input.cursor);
        let end = self.input.boundary_after(anchor.max(self.input.cursor));
        Some(start..end)
    }

    fn prompt_selection(&self) -> Option<Range<usize>> {
        if self.visual_active() {
            self.visual_range()
        } else {
            self.input.selection()
        }
    }

    fn handle_rename_normal_key(&mut self, p: Prompt, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl {
            if matches!(key.code, KeyCode::Char('y')) {
                let selection = self.prompt_selection();
                let selected = selection.is_some();
                let text = match selection {
                    Some(range) => self.input.as_str()[range].to_string(),
                    None => self.input.as_str().to_string(),
                };
                if text.is_empty() {
                    self.status = "nothing to copy".into();
                } else {
                    let msg = if selected {
                        "copied selection".to_string()
                    } else {
                        "copied name".to_string()
                    };
                    self.clipboard_set(text, "text/plain", msg);
                }
            }
            self.prompt_op = None;
            return;
        }
        match key.code {
            KeyCode::Esc if self.visual_active() => {
                self.prompt_visual = false;
                self.input.anchor = None;
            }
            KeyCode::Esc if self.prompt_op.is_some() => self.prompt_op = None,
            KeyCode::Esc => {
                self.mode = Mode::Normal;
                self.prompt_normal = false;
                self.prompt_visual = false;
                self.prompt_op = None;
                self.input.clear();
                self.completions.clear();
            }
            KeyCode::Enter => {
                self.submit(p);
                self.mode = Mode::Normal;
                self.prompt_normal = false;
                self.prompt_visual = false;
                self.prompt_op = None;
                self.input.clear();
                self.completions.clear();
            }
            KeyCode::Left => {
                self.prompt_op = None;
                self.input.move_left();
                self.clamp_prompt_normal();
            }
            KeyCode::Right => {
                self.prompt_op = None;
                let end = self.input.normal_end();
                if self.input.cursor < end {
                    self.input.cursor = self.input.next_boundary().unwrap_or(end);
                }
            }
            KeyCode::Home => {
                self.prompt_op = None;
                self.input.move_home();
            }
            KeyCode::End => {
                self.prompt_op = None;
                self.input.cursor = self.input.normal_end();
            }
            KeyCode::Backspace if self.visual_active() => self.handle_rename_motion('h'),
            KeyCode::Delete if self.visual_active() => self.handle_rename_visual_char(p, 'x'),
            KeyCode::Backspace | KeyCode::Delete => {
                self.prompt_op = None;
                self.input.backspace();
                self.note_prompt_edit(p);
                self.clamp_prompt_normal();
            }
            KeyCode::Char(c) => self.handle_rename_normal_char(p, c),
            _ => self.prompt_op = None,
        }
    }

    fn handle_rename_motion(&mut self, c: char) {
        match c {
            'h' => {
                self.input.move_left();
                self.clamp_prompt_normal();
            }
            'l' => {
                let end = self.input.normal_end();
                if self.input.cursor < end {
                    self.input.cursor = self.input.next_boundary().unwrap_or(end);
                }
            }
            '0' => self.input.cursor = 0,
            '^' => self.input.cursor = self.input.first_non_whitespace(),
            '$' => self.input.cursor = self.input.normal_end(),
            'w' => {
                self.input.cursor = self
                    .input
                    .next_word_start_from(self.input.cursor)
                    .min(self.input.normal_end())
            }
            'b' => self.input.cursor = self.input.prev_word_start_from(self.input.cursor),
            'e' => self.input.cursor = self.input.word_end_from(self.input.cursor),
            _ => {}
        }
    }

    fn handle_rename_normal_char(&mut self, p: Prompt, c: char) {
        if self.visual_active() {
            self.handle_rename_visual_char(p, c);
            return;
        }
        if let Some(op) = self.prompt_op.take() {
            self.apply_rename_normal_op(p, op, c);
            return;
        }
        match c {
            'h' | 'l' | '0' | '^' | '$' | 'w' | 'b' | 'e' => self.handle_rename_motion(c),
            'x' => {
                if self.input.as_str().is_empty() {
                    return;
                }
                let start = self.input.cursor;
                let end = self.input.boundary_after(start);
                if end > start {
                    self.prompt_yank = self.input.delete_range(start..end);
                    self.note_prompt_edit(p);
                    self.clamp_prompt_normal();
                }
            }
            'X' => {
                if let Some(start) = self.input.prev_boundary() {
                    self.prompt_yank = self.input.delete_range(start..self.input.cursor);
                    self.note_prompt_edit(p);
                    self.clamp_prompt_normal();
                }
            }
            'p' | 'P' => {
                if self.prompt_yank.is_empty() {
                    return;
                }
                let at = if c == 'p' {
                    self.input.boundary_after(self.input.cursor)
                } else {
                    self.input.cursor
                };
                let y = self.prompt_yank.clone();
                self.input.insert_str_at(at, &y);
                self.note_prompt_edit(p);
                self.clamp_prompt_normal();
            }
            'u' => {
                self.input.undo();
                self.prompt_visual = false;
                self.input.anchor = None;
                self.note_prompt_edit(p);
                self.clamp_prompt_normal();
            }
            'i' | 'a' | 'I' | 'A' => {
                self.input.enter_insert(c);
                self.prompt_normal = false;
                self.prompt_visual = false;
            }
            'v' => {
                self.prompt_op = None;
                self.prompt_visual = true;
                self.input.anchor = Some(self.input.cursor);
            }
            'V' => {
                self.prompt_op = None;
                self.prompt_visual = true;
                self.input.anchor = Some(0);
                if !self.input.as_str().is_empty() {
                    self.input.cursor = self.input.normal_end();
                }
            }
            'd' | 'c' | 'y' | 'r' => self.prompt_op = Some(c),
            _ => {}
        }
    }

    fn handle_rename_visual_char(&mut self, p: Prompt, c: char) {
        if let Some(op) = self.prompt_op.take() {
            if op == 'r' {
                self.visual_replace(p, c);
            }
            return;
        }
        match c {
            'v' => {
                self.prompt_visual = false;
                self.input.anchor = None;
            }
            'V' => {
                self.input.anchor = Some(0);
                if !self.input.as_str().is_empty() {
                    self.input.cursor = self.input.normal_end();
                }
            }
            'o' => {
                if let Some(anchor) = self.input.anchor.replace(self.input.cursor) {
                    self.input.cursor = anchor;
                }
            }
            'h' | 'l' | '0' | '^' | '$' | 'w' | 'b' | 'e' => self.handle_rename_motion(c),
            'd' | 'x' | 'X' => self.visual_delete_or_change(p, false),
            'c' => self.visual_delete_or_change(p, true),
            'y' => self.visual_yank(),
            'p' | 'P' => self.visual_paste(p),
            'r' => self.prompt_op = Some('r'),
            'i' | 'I' | 'a' | 'A' => self.visual_enter_insert(c == 'a' || c == 'A'),
            _ => self.prompt_op = None,
        }
    }

    fn visual_delete_or_change(&mut self, p: Prompt, change: bool) {
        if let Some(range) = self.visual_range() {
            if range.start < range.end {
                self.prompt_yank = self.input.delete_range(range);
                self.note_prompt_edit(p);
            }
        }
        self.prompt_visual = false;
        self.input.anchor = None;
        self.clamp_prompt_normal();
        if change {
            self.prompt_normal = false;
        }
    }

    fn visual_yank(&mut self) {
        if let Some(range) = self.visual_range() {
            if range.start < range.end {
                self.prompt_yank = self.input.as_str()[range.clone()].to_string();
                self.input.cursor = range.start;
                self.status = "yanked".into();
            }
        }
        self.prompt_visual = false;
        self.input.anchor = None;
        self.clamp_prompt_normal();
    }

    fn visual_paste(&mut self, p: Prompt) {
        if let Some(range) = self.visual_range() {
            if !self.prompt_yank.is_empty() {
                let yanked = self.prompt_yank.clone();
                self.input.replace_range(range, &yanked);
                self.note_prompt_edit(p);
            }
        }
        self.prompt_visual = false;
        self.input.anchor = None;
        self.clamp_prompt_normal();
    }

    fn visual_replace(&mut self, p: Prompt, c: char) {
        if let Some(range) = self.visual_range() {
            let count = self.input.as_str()[range.clone()].chars().count();
            if count > 0 {
                self.input
                    .replace_range(range, &c.to_string().repeat(count));
                self.note_prompt_edit(p);
            }
        }
        self.prompt_visual = false;
        self.input.anchor = None;
        self.clamp_prompt_normal();
    }

    fn visual_enter_insert(&mut self, at_end: bool) {
        if let Some(range) = self.visual_range() {
            self.input.cursor = if at_end { range.end } else { range.start };
        }
        self.input.enter_insert('i');
        self.prompt_normal = false;
        self.prompt_visual = false;
    }

    fn apply_rename_normal_op(&mut self, p: Prompt, op: char, arg: char) {
        if op == 'r' {
            if self.input.replace_char_at_cursor(arg) {
                self.note_prompt_edit(p);
                self.clamp_prompt_normal();
            }
            return;
        }
        let Some(range) = self.rename_normal_range(op, arg) else {
            return;
        };
        if op == 'y' {
            if range.start < range.end {
                self.prompt_yank = self.input.as_str()[range.clone()].to_string();
                self.status = "yanked".into();
            }
            return;
        }
        if range.start < range.end {
            self.prompt_yank = self.input.delete_range(range);
            self.note_prompt_edit(p);
        }
        self.clamp_prompt_normal();
        if op == 'c' {
            self.prompt_normal = false;
        }
    }

    fn rename_normal_range(&self, op: char, arg: char) -> Option<Range<usize>> {
        let cur = self.input.cursor;
        let len = self.input.as_str().len();
        let end = self.input.normal_end();
        match arg {
            'h' => (cur > 0).then(|| self.input.prev_boundary().unwrap_or(0)..cur),
            'l' => (cur < len).then(|| cur..self.input.boundary_after(cur)),
            '0' => Some(0..cur),
            '^' => {
                let first = self.input.first_non_whitespace();
                Some(first.min(cur)..first.max(cur))
            }
            '$' => (cur <= end).then_some(cur..len),
            'w' => Some(cur..self.input.next_word_start_from(cur).min(len)),
            'b' => Some(self.input.prev_word_start_from(cur)..cur),
            'e' => (cur < len).then(|| {
                cur..self
                    .input
                    .boundary_after(self.input.word_end_from(cur))
                    .min(len)
            }),
            'd' if op == 'd' => Some(0..len),
            'c' if op == 'c' => Some(0..len),
            'y' if op == 'y' => Some(0..len),
            _ => None,
        }
    }

    // ─────────────── input ───────────────

    fn handle_key(&mut self, key: KeyEvent, term: &mut DefaultTerminal) -> io::Result<bool> {
        self.status.clear();

        let ctrl_c =
            key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c');

        // A mark command is waiting for its single-character key.
        if let Some(op) = self.mark_pending.take() {
            if !ctrl_c && key.code != KeyCode::Esc {
                if let KeyCode::Char(c) = key.code {
                    if !key.modifiers.contains(KeyModifiers::CONTROL)
                        && !key.modifiers.contains(KeyModifiers::ALT)
                    {
                        match op {
                            MarkOp::Set => self.set_mark(c),
                            MarkOp::Jump => self.jump_to_mark(c),
                        }
                    }
                }
            }
            return Ok(false);
        }

        match self.mode {
            Mode::Filter => {
                if ctrl_c {
                    self.filter.clear();
                    self.mode = Mode::Normal;
                    self.reload();
                    return Ok(false);
                }
                match key.code {
                    KeyCode::Esc => {
                        self.filter.clear();
                        self.mode = Mode::Normal;
                        self.reload();
                    }
                    KeyCode::Enter => {
                        if self.type_to_nav {
                            self.enter(term);
                            // nnn keeps type-to-nav active after opening.
                            self.mode = Mode::Filter;
                        } else {
                            self.mode = Mode::Normal;
                        }
                    }
                    // nnn cycles string/fuzzy/regex with `/` and toggles case
                    // handling with `:` while the filter prompt is open.
                    KeyCode::Char('/') => {
                        self.filter_mode = self.filter_mode.cycle();
                        self.reload();
                        self.type_to_nav_auto_enter(term);
                    }
                    KeyCode::Char(':') => {
                        self.filter_case = self.filter_case.cycle();
                        self.reload();
                        self.type_to_nav_auto_enter(term);
                    }
                    KeyCode::Backspace => {
                        if self.type_to_nav && self.filter.is_empty() {
                            self.mode = Mode::Normal;
                        } else {
                            self.filter.pop();
                            self.reload();
                            self.type_to_nav_auto_enter(term);
                        }
                    }
                    KeyCode::Char(c) => {
                        self.filter.push(c);
                        self.reload();
                        self.type_to_nav_auto_enter(term);
                    }
                    _ => {}
                }
                return Ok(false);
            }
            Mode::Find => {
                if ctrl_c {
                    if let Some(o) = self.find_origin.take() {
                        if !self.entries.is_empty() {
                            self.state.select(Some(o.min(self.entries.len() - 1)));
                        }
                    }
                    self.find_query.clear();
                    self.mode = Mode::Normal;
                    return Ok(false);
                }
                match key.code {
                    KeyCode::Esc => {
                        if let Some(o) = self.find_origin.take() {
                            if !self.entries.is_empty() {
                                self.state.select(Some(o.min(self.entries.len() - 1)));
                            }
                        }
                        self.find_query.clear();
                        self.mode = Mode::Normal;
                    }
                    KeyCode::Enter => {
                        self.last_find = Some(self.find_query.clone());
                        self.find_origin = None;
                        self.mode = Mode::Normal;
                    }
                    KeyCode::Backspace => {
                        self.find_query.pop();
                        if let Some(o) = self.find_origin {
                            if self.find_query.is_empty() {
                                if !self.entries.is_empty() {
                                    self.state.select(Some(o.min(self.entries.len() - 1)));
                                }
                            } else {
                                let fwd = self.find_forward;
                                let q = self.find_query.clone();
                                self.find_match(o, fwd, &q, true);
                            }
                        }
                    }
                    KeyCode::Char(c) => {
                        self.find_query.push(c);
                        if let Some(o) = self.find_origin {
                            let fwd = self.find_forward;
                            let q = self.find_query.clone();
                            self.find_match(o, fwd, &q, true);
                        }
                    }
                    _ => {}
                }
                return Ok(false);
            }
            Mode::Prompt(p) => {
                if ctrl_c {
                    self.mode = Mode::Normal;
                    self.prompt_normal = false;
                    self.prompt_op = None;
                    self.input.clear();
                    self.completions.clear();
                    self.pending_delete = None;
                    self.pending_session_delete = None;
                    return Ok(false);
                }
                if p == Prompt::Delete {
                    if confirm_yes(&key) {
                        self.confirm_delete();
                    } else {
                        self.pending_delete = None;
                    }
                    self.mode = Mode::Normal;
                    return Ok(false);
                }
                if p == Prompt::SessionDelete {
                    if confirm_yes(&key) {
                        self.confirm_session_delete();
                    } else {
                        self.pending_session_delete = None;
                        self.prompt_normal = false;
                        self.prompt_op = None;
                        self.mode = Mode::Prompt(Prompt::SessionLoad);
                        self.refresh_completions();
                    }
                    return Ok(false);
                }
                if p == Prompt::Session {
                    match key.code {
                        KeyCode::Char('s') => {
                            self.input.clear();
                            self.prompt_normal = false;
                            self.prompt_op = None;
                            self.mode = Mode::Prompt(Prompt::SessionSave);
                        }
                        KeyCode::Char('l') => {
                            self.input.clear();
                            self.prompt_normal = false;
                            self.prompt_op = None;
                            self.mode = Mode::Prompt(Prompt::SessionLoad);
                            // Show every saved session immediately, so `l`
                            // doubles as the session list.
                            self.refresh_completions();
                        }
                        KeyCode::Char('r') => {
                            self.mode = Mode::Normal;
                            self.load_session_by_name("@");
                        }
                        _ => self.mode = Mode::Normal,
                    }
                    return Ok(false);
                }
                let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
                let shift = key.modifiers.contains(KeyModifiers::SHIFT);
                if matches!(p, Prompt::Rename | Prompt::TabRename) && self.prompt_normal {
                    self.handle_rename_normal_key(p, key);
                    return Ok(false);
                }
                match key.code {
                    KeyCode::Esc if matches!(p, Prompt::Rename | Prompt::TabRename) => {
                        self.prompt_normal = true;
                        self.prompt_visual = false;
                        self.prompt_op = None;
                        self.input.begin_normal();
                    }
                    KeyCode::Esc => {
                        self.mode = Mode::Normal;
                        self.prompt_normal = false;
                        self.prompt_op = None;
                        self.input.clear();
                        self.completions.clear();
                    }
                    KeyCode::Enter => {
                        if p == Prompt::Shell {
                            self.run_shell(term);
                        } else if p == Prompt::Cd {
                            self.submit_cd();
                        } else {
                            self.submit(p);
                        }
                        self.mode = Mode::Normal;
                        self.prompt_normal = false;
                        self.prompt_op = None;
                        self.input.clear();
                        self.completions.clear();
                    }
                    KeyCode::Backspace => {
                        self.input.backspace();
                        self.note_prompt_edit(p);
                        if p.completes() {
                            self.refresh_completions();
                        }
                    }
                    KeyCode::Delete => {
                        self.input.delete();
                        self.note_prompt_edit(p);
                        if p.completes() {
                            self.refresh_completions();
                        }
                    }
                    KeyCode::Left if shift => self.input.select_left(),
                    KeyCode::Right if shift => self.input.select_right(),
                    KeyCode::Home if shift => self.input.select_home(),
                    KeyCode::End if shift => self.input.select_end(),
                    KeyCode::Left => self.input.move_left(),
                    KeyCode::Right => self.input.move_right(),
                    KeyCode::Home => self.input.move_home(),
                    KeyCode::End => self.input.move_end(),
                    // Plain j/k always type into the filter; J/K and
                    // Ctrl+j/k move through the list.
                    KeyCode::Char('j') if ctrl && p == Prompt::SessionLoad => {
                        self.move_completion(1)
                    }
                    KeyCode::Char('k') if ctrl && p == Prompt::SessionLoad => {
                        self.move_completion(-1)
                    }
                    KeyCode::Char('J') if p == Prompt::SessionLoad => self.move_completion(1),
                    KeyCode::Char('K') if p == Prompt::SessionLoad => self.move_completion(-1),
                    KeyCode::Char('d')
                        if ctrl && p == Prompt::SessionLoad && !self.completions.is_empty() =>
                    {
                        self.start_session_delete()
                    }
                    KeyCode::Char('y')
                        if ctrl && matches!(p, Prompt::Rename | Prompt::TabRename) =>
                    {
                        let selected = self.input.selection().is_some();
                        let text = self.input.copy_text().to_string();
                        if text.is_empty() {
                            self.status = "nothing to copy".into();
                        } else {
                            let msg = if selected {
                                "copied selection".to_string()
                            } else {
                                "copied name".to_string()
                            };
                            self.clipboard_set(text, "text/plain", msg);
                        }
                    }
                    KeyCode::Char(c) if ctrl => {
                        apply_ctrl_edit(&mut self.input, c, shift);
                        self.note_prompt_edit(p);
                    }
                    KeyCode::Char(c) if !ctrl => {
                        self.input.insert(c);
                        self.note_prompt_edit(p);
                        if p.completes() {
                            self.refresh_completions();
                        }
                    }
                    KeyCode::Up if p == Prompt::Shell => self.shell_history_move(true),
                    KeyCode::Down if p == Prompt::Shell => self.shell_history_move(false),
                    KeyCode::Up if p.completes() => self.move_completion(-1),
                    KeyCode::Down if p.completes() => self.move_completion(1),
                    KeyCode::Tab if p.completes() => self.accept_completion(),
                    _ => {}
                }
                return Ok(false);
            }
            Mode::Help => {
                self.handle_help_key(key);
                return Ok(false);
            }
            Mode::OpenWith => {
                self.handle_open_with_key(key, term);
                return Ok(false);
            }
            Mode::Properties => {
                self.handle_properties_key(key);
                return Ok(false);
            }
            Mode::Info | Mode::Spot | Mode::Tasks | Mode::Normal => {}
        }

        // Ctrl+c is a safety net: it always cancels or quits, even when the
        // user has rebound it.
        if ctrl_c {
            match self.mode {
                Mode::Info => self.close_info(),
                Mode::Properties => {
                    self.properties = None;
                    self.mode = Mode::Normal;
                }
                Mode::Spot => self.mode = Mode::Normal,
                Mode::Tasks => self.mode = Mode::Normal,
                Mode::Normal => {
                    if self.tabs.len() > 1 {
                        self.close_tab();
                    } else if self.confirm_quit
                        && self.config.confirm.quit_with_tasks
                        && self.tasks_running()
                        && !self.quit_warned
                    {
                        self.quit_warned = true;
                        self.status = "unfinished tasks — press Ctrl+c again to quit".into();
                    } else {
                        return Ok(true);
                    }
                }
                _ => {}
            }
            return Ok(false);
        }

        if !self.pending.is_empty() && key.code == KeyCode::Esc {
            self.pending.clear();
            return Ok(false);
        }

        let ctx = match self.mode {
            Mode::Normal => Context::Mgr,
            Mode::Tasks => Context::Tasks,
            Mode::Info | Mode::Spot => Context::Info,
            Mode::Properties => Context::Mgr,
            _ => return Ok(false),
        };
        if let Some(quit) = self.handle_mapped_key(ctx, key, term)? {
            return Ok(quit);
        }
        Ok(false)
    }

    /// Action attached to the currently pending key sequence, if any.
    fn pending_action(&self, ctx: Context) -> Option<Action> {
        if self.pending.is_empty() {
            return None;
        }
        self.config
            .keymap
            .node(ctx)
            .walk(&self.pending)?
            .action()
            .cloned()
    }

    /// Feed a key into the active keymap trie. Returns `Some(quit)` when an
    /// action decided to exit nnnyaz.
    fn handle_mapped_key(
        &mut self,
        ctx: Context,
        key: KeyEvent,
        term: &mut DefaultTerminal,
    ) -> io::Result<Option<bool>> {
        let next = {
            let root = self.config.keymap.node(ctx);
            let Some(node) = root.walk(&self.pending) else {
                self.pending.clear();
                return Ok(None);
            };
            node.child(&key)
                .map(|(chord, child)| (*chord, child.has_children(), child.action().cloned()))
        };
        let Some((chord, has_children, action)) = next else {
            // `m` is both a prefix (linemode) and the mark command. A key that
            // isn't a linemode binding after it names the mark to set.
            if let Some(Action::MarkSet) = self.pending_action(ctx) {
                if let KeyCode::Char(c) = key.code {
                    if !key.modifiers.contains(KeyModifiers::CONTROL)
                        && !key.modifiers.contains(KeyModifiers::ALT)
                    {
                        self.pending.clear();
                        self.set_mark(c);
                        return Ok(None);
                    }
                }
            }
            self.pending.clear();
            return Ok(None);
        };
        if has_children {
            self.pending.push(chord);
            return Ok(None);
        }
        if let Some(action) = action {
            self.pending.clear();
            return self.dispatch(action, term).map(Some);
        }
        self.pending.clear();
        Ok(None)
    }

    fn dispatch(&mut self, action: Action, term: &mut DefaultTerminal) -> io::Result<bool> {
        match action {
            Action::Chain(actions) => {
                for action in actions {
                    if self.dispatch(action, term)? {
                        return Ok(true);
                    }
                }
            }
            Action::Nop => {}
            Action::Quit => {
                if self.quit_allowed("q") {
                    self.write_chooser(false);
                    return Ok(true);
                }
            }
            Action::QuitCwd => {
                if self.quit_allowed("Q") {
                    self.write_chooser(false);
                    if let Some(path) = &self.cwd_file {
                        write_cwd_file(path, &self.cwd);
                    }
                    return Ok(true);
                }
            }
            Action::QuitOrClose => {
                if self.tabs.len() > 1 {
                    self.close_tab();
                } else if self.quit_allowed("Ctrl+c") {
                    self.write_chooser(false);
                    return Ok(true);
                }
            }
            Action::Close => match self.mode {
                Mode::Tasks => self.mode = Mode::Normal,
                Mode::Info => self.close_info(),
                Mode::Properties => {
                    self.properties = None;
                    self.mode = Mode::Normal;
                }
                Mode::Spot => self.mode = Mode::Normal,
                _ => {}
            },
            Action::Escape => {
                if self.mode == Mode::Spot {
                    self.mode = Mode::Normal;
                    return Ok(false);
                }
                if self.visual.is_some() {
                    self.visual = None;
                } else if !self.filter.is_empty() {
                    self.filter.clear();
                    self.reload();
                } else if self.search.is_some() {
                    self.cancel_search();
                } else {
                    self.selected.clear();
                    self.list_dirty = true;
                }
            }
            Action::Help => self.open_help(),
            Action::Tasks => {
                self.task_cursor = self.task_cursor.min(self.tasks.len().saturating_sub(1));
                self.mode = Mode::Tasks;
            }
            Action::Info => self.open_info(),
            Action::Spot => self.open_spot(),
            Action::Session => self.start_session_menu(),
            Action::Move(n) => match self.mode {
                Mode::Tasks => self.task_move(n),
                Mode::Info => self.info_move(n),
                Mode::Spot => self.seek_preview(n),
                _ => self.move_by(n),
            },
            Action::HalfPage(n) => self.move_by((self.page / 2) as isize * n as isize),
            Action::Page(n) => self.move_by(self.page as isize * n as isize),
            Action::Top => match self.mode {
                Mode::Tasks => self.task_cursor = 0,
                Mode::Info => self.info_move(isize::MIN / 2),
                Mode::Spot => self.seek_preview(isize::MIN / 2),
                _ => self.select_top(),
            },
            Action::Bottom => match self.mode {
                Mode::Tasks => self.task_cursor = self.tasks.len().saturating_sub(1),
                Mode::Info => self.info_move(isize::MAX / 2),
                Mode::Spot => self.seek_preview(isize::MAX / 2),
                _ => self.select_bottom(),
            },
            Action::Parent => self.go_parent(),
            Action::Open => self.open(term),
            Action::Enter => self.enter(term),
            Action::OpenWith => self.start_open_with(),
            Action::Properties => self.start_properties(),
            Action::SetDefaultApp => self.start_set_default_app(),
            Action::Undo => self.undo_last(),
            Action::History(n) => {
                if n < 0 {
                    self.history_back();
                } else {
                    self.history_forward();
                }
            }
            Action::Follow => self.follow_symlink(term),
            Action::Goto(path) => self.goto(&path),
            Action::GotoTrash => self.goto_trash(),
            Action::Cd => self.start_cd(),
            Action::MarkSet => self.mark_pending = Some(MarkOp::Set),
            Action::MarkJump => self.mark_pending = Some(MarkOp::Jump),
            Action::Bookmark => self.start_bookmark(),
            Action::AddBookmark => self.start_add_bookmark(),
            Action::Hidden => {
                self.show_hidden = !self.show_hidden;
                self.reload();
            }
            Action::TogglePreview => self.show_preview = !self.show_preview,
            Action::Zoom(n) => match n {
                0 => self.zoom_reset(),
                n if n > 0 => self.zoom_in(),
                _ => self.zoom_out(),
            },
            Action::Seek(n) => self.seek_preview(n as isize),
            Action::Toggle => {
                self.visual = None;
                if let Some(e) = self.current() {
                    let p = e.path.clone();
                    if !self.selected.remove(&p) {
                        self.selected.insert(p);
                    }
                    self.list_dirty = true;
                }
            }
            Action::ToggleSelect => {
                self.visual = None;
                if let Some(e) = self.current() {
                    let p = e.path.clone();
                    if !self.selected.remove(&p) {
                        self.selected.insert(p);
                    }
                    self.list_dirty = true;
                    if self.auto_advance {
                        self.move_by(1);
                    }
                }
            }
            Action::SelectAll => self.select_all(),
            Action::InvertSelection => self.invert_selection(),
            Action::VisualSelect => {
                if matches!(
                    self.visual.as_ref().map(|v| v.kind),
                    Some(VisualKind::Select)
                ) {
                    self.visual = None;
                } else {
                    self.enter_visual(VisualKind::Select);
                }
            }
            Action::VisualUnset => {
                if matches!(
                    self.visual.as_ref().map(|v| v.kind),
                    Some(VisualKind::Unselect)
                ) {
                    self.visual = None;
                } else {
                    self.enter_visual(VisualKind::Unselect);
                }
            }
            Action::Yank => self.yank_selection(false),
            Action::Cut => self.yank_selection(true),
            Action::Paste(force) => self.paste(force),
            Action::Unyank => {
                if self.yank.take().is_some() {
                    self.status = "unyanked".into();
                }
            }
            Action::ClipboardCopy => self.clipboard_copy(),
            Action::ClipboardPaste => self.clipboard_paste(),
            Action::Trash => {
                let mode = if self.is_trash_view() {
                    DeleteMode::FromTrash
                } else {
                    DeleteMode::Trash
                };
                self.start_delete(mode);
            }
            Action::Delete => {
                let mode = if self.is_trash_view() {
                    DeleteMode::FromTrash
                } else {
                    DeleteMode::Permanent
                };
                self.start_delete(mode);
            }
            Action::Rename => {
                self.visual = None;
                if self.targets().len() > 1 {
                    self.bulk_rename(term);
                } else if self.internal_editor {
                    self.rename_in_editor(term);
                } else if let Some(e) = self.current() {
                    self.input = Input::rename(&e.name);
                    self.prompt_normal = false;
                    self.prompt_op = None;
                    self.mode = Mode::Prompt(Prompt::Rename);
                }
            }
            Action::Create => self.start_create(),
            Action::BulkCreate => self.bulk_create(term),
            Action::Filter => self.mode = Mode::Filter,
            Action::Find(forward) => self.start_find(forward),
            Action::FindNext(forward) => self.find_next(forward),
            Action::Search(kind) => self.start_search(kind),
            Action::CancelSearch => self.cancel_search(),
            Action::Shell => self.start_shell(false),
            Action::ShellBlock => self.start_shell(true),
            Action::Fzf => self.fzf_jump(term),
            Action::Zoxide => self.zoxide_jump(term),
            Action::Suspend => self.suspend(term),
            Action::Editor => {
                if let Some(e) = self.current().cloned().filter(|e| !e.is_dir) {
                    let ed = env::var("VISUAL")
                        .or_else(|_| env::var("EDITOR"))
                        .unwrap_or_else(|_| "vi".into());
                    self.external(term, &ed, &e.path);
                    self.reload();
                }
            }
            Action::Pager => {
                if let Some(e) = self.current().cloned().filter(|e| !e.is_dir) {
                    let pg = env::var("PAGER").unwrap_or_else(|_| "less".into());
                    self.external(term, &pg, &e.path);
                }
            }
            Action::CopyPath(kind) => self.copy_paths(kind),
            Action::SetLinemode(mode) => self.set_linemode(mode),
            Action::SetSort(sort, reverse) => {
                self.set_sort(sort, reverse);
                match sort {
                    Sort::Size => self.set_linemode(Linemode::Size),
                    Sort::Time => self.set_linemode(Linemode::Mtime),
                    Sort::Btime => self.set_linemode(Linemode::Btime),
                    _ => {}
                }
            }
            Action::Link(relative) => self.link(relative),
            Action::Hardlink => self.hardlink(),
            Action::NewTab(home) => {
                let path = if home {
                    match env::var_os("HOME") {
                        Some(home) => PathBuf::from(home),
                        None => {
                            self.status = "HOME is not set".into();
                            return Ok(false);
                        }
                    }
                } else {
                    self.cwd.clone()
                };
                self.new_tab(path);
            }
            Action::RenameTab => {
                self.input.set(
                    self.tab_name
                        .clone()
                        .unwrap_or_else(|| self.tab_label(self.tab_index)),
                );
                self.prompt_normal = false;
                self.prompt_op = None;
                self.mode = Mode::Prompt(Prompt::TabRename);
            }
            Action::CloseTab => self.close_tab(),
            Action::SwitchTab(index) => self.switch_tab(index),
            Action::NextTab(delta) => self.next_tab(delta),
            Action::SwapTab(delta) => self.swap_tab(delta),
            Action::TaskMove(delta) => self.task_move(delta),
            Action::TaskTop => self.task_cursor = 0,
            Action::TaskBottom => self.task_cursor = self.tasks.len().saturating_sub(1),
            Action::TaskInspect => self.inspect_task(),
            Action::TaskCancel => self.cancel_task(),
            Action::InfoMove(delta) => match self.mode {
                Mode::Spot => self.seek_preview(delta),
                _ => self.info_move(delta),
            },
            Action::InfoSwipe(delta) => {
                if self.mode == Mode::Spot {
                    self.move_by(delta);
                } else if !self.info_from_tasks {
                    self.info_swipe(delta);
                }
            }
            Action::InfoCopyCell => {
                if self.mode == Mode::Spot {
                    self.copy_spot_target();
                } else {
                    self.info_copy_cell();
                }
            }
            Action::Custom(name) => {
                let result = self
                    .config
                    .lua
                    .as_ref()
                    .map(|lua| config::lua::run_action(lua, &name));
                match result {
                    Some(Ok(Some(message))) => {
                        self.status = message;
                    }
                    Some(Ok(None)) => {}
                    Some(Err(e)) => {
                        self.status = e;
                    }
                    None => {
                        self.status = format!("unknown action '{name}'");
                    }
                }
            }
        }
        Ok(false)
    }

    fn yank_selection(&mut self, cut: bool) {
        let targets = self.targets();
        self.visual = None;
        if !targets.is_empty() {
            self.status = format!(
                "{} item(s) {}",
                targets.len(),
                if cut { "cut" } else { "yanked" }
            );
            self.yank = Some((targets, cut));
            self.selected.clear();
            self.list_dirty = true;
        }
    }
    fn goto(&mut self, path: &str) {
        let path = if path == "~" {
            env::var_os("HOME").map(PathBuf::from)
        } else if let Some(rest) = path.strip_prefix("~/") {
            env::var_os("HOME").map(|h| PathBuf::from(h).join(rest))
        } else {
            Some(PathBuf::from(path))
        };
        let Some(path) = path else {
            self.status = "HOME is not set".into();
            return;
        };
        let path = fs::canonicalize(&path).unwrap_or(path);
        self.cd(path, None);
    }

    fn set_sort(&mut self, sort: Sort, reverse: bool) {
        self.sort = sort;
        self.sort_reverse = reverse;
        self.reload();
    }

    fn select_top(&mut self) {
        if !self.entries.is_empty() {
            self.state.select(Some(0));
            self.apply_visual();
        }
    }

    fn select_bottom(&mut self) {
        if !self.entries.is_empty() {
            self.state.select(Some(self.entries.len() - 1));
            self.apply_visual();
        }
    }

    fn zoom_in(&mut self) {
        match self.preview.zoom_in() {
            None => self.status = "zoom: image preview only".into(),
            Some(z) if z <= 1.0 => self.status = "zoom fit".into(),
            Some(_) => {}
        }
    }

    fn zoom_out(&mut self) {
        match self.preview.zoom_out() {
            None => self.status = "zoom: image preview only".into(),
            Some(z) if z <= 1.0 => self.status = "zoom fit".into(),
            Some(_) => {}
        }
    }

    fn zoom_reset(&mut self) {
        if self.preview.zoom_reset() {
            self.status = "zoom fit".into();
        } else {
            self.status = "zoom: image preview only".into();
        }
    }

    // ─────────────── drawing ───────────────

    fn rebuild_list(&mut self, width: u16) {
        let inner = width.saturating_sub(1) as usize;
        let linemode = self.linemode;
        let show_symlink = self.config.mgr.show_symlink;
        let items: Vec<ListItem> = self
            .entries
            .iter()
            .map(|e| {
                let mark = if self.selected.contains(&e.path) {
                    "▌"
                } else {
                    " "
                };
                let mut left = format!("{mark}{}{}", e.name, if e.is_dir { "/" } else { "" });
                if show_symlink {
                    if let Some(target) = &e.link_target {
                        left.push_str(&format!(" -> {}", target.display()));
                    }
                }
                let right = match linemode {
                    Linemode::Size => {
                        if e.is_dir {
                            String::new()
                        } else {
                            human(e.size)
                        }
                    }
                    Linemode::Permissions => permissions(e.mode),
                    Linemode::Btime => format_age(e.created),
                    Linemode::Mtime => format_age(e.modified),
                    Linemode::Owner => format!("{}:{}", e.uid, e.gid),
                    Linemode::Detail => {
                        let size = if e.is_dir {
                            String::new()
                        } else {
                            human(e.size)
                        };
                        format!(
                            "{} {} {}:{} {}",
                            format_age(e.modified),
                            permissions(e.mode),
                            e.uid,
                            e.gid,
                            size
                        )
                        .trim_end()
                        .to_string()
                    }
                    Linemode::None => String::new(),
                };
                let used = left.chars().count() + right.chars().count();
                let pad = inner.saturating_sub(used).max(1);
                let style = if e.is_dir {
                    self.config.theme.directory
                } else {
                    self.config.theme.fg
                };
                ListItem::new(Line::from(vec![
                    Span::styled(left, style),
                    Span::raw(" ".repeat(pad)),
                    Span::styled(right, self.config.theme.dim),
                ]))
            })
            .collect();
        self.list = List::new(items).highlight_style(self.config.theme.selection);
        self.list_width = width;
        self.list_dirty = false;
    }

    /// Keep `scrolloff` rows of context above and below the cursor. Ratatui
    /// only scrolls far enough to keep the selection visible, so adjust the
    /// offset ourselves before rendering.
    fn apply_scrolloff(&mut self, height: usize) {
        let Some(selected) = self.state.selected() else {
            return;
        };
        let offset = self.state.offset();
        let next = scrolloff_offset(
            selected,
            offset,
            height,
            self.entries.len(),
            self.config.mgr.scrolloff,
        );
        if next != offset {
            *self.state.offset_mut() = next;
        }
    }

    fn draw(&mut self, f: &mut Frame) {
        let rows = Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).split(f.area());
        self.page = rows[0].height.saturating_sub(1) as usize;

        if self.mode == Mode::Spot {
            // Spot fills the screen with the preview; the list and tab bar are
            // hidden and do not receive mouse hit-tests.
            self.title_area = Rect::default();
            self.list_area = Rect::default();
            self.preview_area = rows[0];
            self.tab_spans.clear();
            self.draw_preview(f, rows[0]);
        } else {
            let cols = if self.show_preview {
                let (list_pct, preview_pct) = ratio_percentages(self.config.mgr.ratio);
                Layout::horizontal([
                    Constraint::Percentage(list_pct),
                    Constraint::Percentage(preview_pct),
                ])
                .split(rows[0])
            } else {
                Layout::horizontal([Constraint::Percentage(100)]).split(rows[0])
            };

            // file list
            if self.list_dirty || self.list_width != cols[0].width {
                self.rebuild_list(cols[0].width);
            }
            let title_area = Rect::new(
                cols[0].x,
                cols[0].y,
                cols[0].width.saturating_sub(1),
                cols[0].height.min(1),
            );
            let list_area = Rect::new(
                cols[0].x,
                cols[0].y + 1,
                cols[0].width,
                cols[0].height.saturating_sub(1),
            );
            self.title_area = title_area;
            self.list_area = list_area;
            self.preview_area = if self.show_preview {
                cols.get(1).copied().unwrap_or_default()
            } else {
                Rect::default()
            };

            let mut tab_spans = Vec::with_capacity(self.tabs.len());
            let mut spans = Vec::with_capacity(self.tabs.len());
            let mut x = title_area.x;
            for i in 0..self.tabs.len() {
                let name = self.tab_label(i);
                let style = if i == self.tab_index {
                    self.config.theme.tab_active
                } else {
                    self.config.theme.tab_inactive
                };
                let span = Span::styled(format!(" {}:{} ", i + 1, name), style);
                let width = span.width() as u16;
                tab_spans.push((x, x.saturating_add(width)));
                x = x.saturating_add(width);
                spans.push(span);
            }
            self.tab_spans = tab_spans;
            f.render_widget(Paragraph::new(Line::from(spans)), title_area);
            self.apply_scrolloff(list_area.height as usize);
            f.render_stateful_widget(&self.list, list_area, &mut self.state);

            // preview pane
            if self.show_preview {
                self.draw_preview(f, cols[1]);
            } else {
                self.preview.set_target(None);
            }
        }

        // status line
        let sort = match self.sort {
            Sort::Name => "name",
            Sort::Natural => "natural",
            Sort::Size => "size",
            Sort::Time => "time",
            Sort::Btime => "btime",
            Sort::Extension => "ext",
            Sort::Random => "random",
        };
        let direction = if self.sort_reverse { "↓" } else { "↑" };
        let mut text = match self.mode {
            Mode::Filter => format!(
                "{}{}  {} [/], {} [:]",
                title_prefix(&self.config.input.filter_title),
                self.filter,
                self.filter_mode.label(),
                self.filter_case.label()
            ),
            Mode::Find => {
                let title = if self.find_forward {
                    &self.config.input.find_title[0]
                } else {
                    &self.config.input.find_title[1]
                };
                if self.find_query.is_empty() {
                    title_prefix(title)
                } else {
                    let (pos, total) = self.find_progress(&self.find_query);
                    format!(
                        "{}{}  [{pos}/{total}]",
                        title_prefix(title),
                        self.find_query
                    )
                }
            }
            Mode::Help => {
                if self.help_search {
                    let total = self.help_matches().len();
                    let plural = if total == 1 { "match" } else { "matches" };
                    if self.input.as_str().is_empty() {
                        "help search: type to filter · Esc cancel".into()
                    } else {
                        format!(
                            "help search: {}  [{total} {plural}] · Enter keep · Esc cancel",
                            self.input.as_str()
                        )
                    }
                } else if !self.help_query.is_empty() {
                    let matches = self.help_matches();
                    let pos = self
                        .help_match
                        .and_then(|m| matches.iter().position(|&x| x == m))
                        .map_or(0, |p| p + 1);
                    format!(
                        "help — / search · n/N next · {pos}/{} matches for '{}' · q close",
                        matches.len(),
                        self.help_query
                    )
                } else {
                    "help — j/k or ↑/↓ scroll · / search · q close".into()
                }
            }
            Mode::Info => {
                if self.info_from_tasks {
                    "task — j/k scroll · c c copy · Esc close".into()
                } else {
                    "info — j/k scroll · h/l swipe · c c copy · Esc close".into()
                }
            }
            Mode::Spot => "spot — j/k scroll · h/l swipe · c c copy path · Esc close".into(),
            Mode::Tasks => "tasks — j/k move · Enter inspect · x cancel · Esc/w close".into(),
            Mode::OpenWith => {
                if self
                    .open_with
                    .as_ref()
                    .is_some_and(|s| s.purpose == OpenWithPurpose::SetDefault)
                {
                    "set default app — j/k move · Enter apply · Esc cancel".into()
                } else {
                    "open with — j/k move · Enter open · Esc cancel".into()
                }
            }
            Mode::Properties => "properties — octal mode · Enter apply · Esc close".into(),
            Mode::Prompt(Prompt::Delete) => {
                let n = self.targets().len();
                match self.pending_delete {
                    Some(DeleteMode::Trash) => format!(
                        "{} (y/Enter/N)",
                        confirm_title(&self.config.confirm.trash_title, n)
                    ),
                    Some(DeleteMode::Permanent) | Some(DeleteMode::FromTrash) => format!(
                        "{} (y/Enter/N)",
                        confirm_title(&self.config.confirm.delete_title, n)
                    ),
                    Some(DeleteMode::EmptyTrash) => "empty trash? (y/Enter/N)".into(),
                    None => "delete? (y/Enter/N)".into(),
                }
            }
            Mode::Prompt(Prompt::SessionDelete) => match &self.pending_session_delete {
                Some(name) => format!("delete session '{name}'? (y/Enter/N)"),
                None => "delete session? (y/Enter/N)".into(),
            },
            Mode::Prompt(p) => {
                format!("{}{}", self.prompt_prefix(p), self.input.as_str())
            }
            Mode::Normal if !self.status.is_empty() => self.status.clone(),
            Mode::Normal => {
                let mut s = String::new();
                if let Some(entry) = self.current() {
                    // nnn-style: cursor position, local mtime, then mode/size.
                    // lstat supplies the type, link length, and mtime; the
                    // permission bits come from the followed metadata so a
                    // valid symlink shows its target's bits (like nnn).
                    let md = entry.path.symlink_metadata().ok();
                    let lmode = md.as_ref().map(|m| m.mode()).unwrap_or(entry.mode);
                    let mode = (lmode & 0o170000) | (entry.mode & 0o7777);
                    let size = md.as_ref().map(|m| m.len()).unwrap_or(entry.size);
                    let mtime = md
                        .as_ref()
                        .and_then(|m| m.modified().ok())
                        .or(entry.modified);
                    let pos = self.state.selected().map_or(0, |i| i + 1);
                    s.push_str(&format!("{pos}/{}  ", self.entries.len()));
                    s.push_str(&format_mtime(mtime, self.local_offset));
                    s.push(' ');
                    s.push_str(&mode_string(mode));
                    s.push(' ');
                    s.push_str(&human(size));
                    let ext = extension_label(entry, md.as_ref());
                    if !ext.is_empty() {
                        s.push(' ');
                        s.push_str(&ext);
                    }
                    s.push_str(" | ");
                } else {
                    s.push_str(&format!("{} items | ", self.entries.len()));
                }
                s.push_str(&format!(
                    "{} selected | sort:{sort}{direction}",
                    self.selected.len()
                ));
                if self.chooser_file.is_some() {
                    s.push_str(" | picker");
                }
                if let Some(query) = self.last_find.as_deref().filter(|q| !q.is_empty()) {
                    let (pos, total) = self.find_progress(query);
                    if pos > 0 {
                        s.push_str(&format!(" | find: {query} [{pos}/{total}]"));
                    }
                }
                if let Some(search) = &self.search {
                    let kind = match search.kind {
                        SearchKind::Fd => "fd",
                        SearchKind::Rg => "rg",
                    };
                    s.push_str(&format!(
                        " | {kind}: {}{}",
                        search.query,
                        if search.done { "" } else { " …" }
                    ));
                }
                if self.show_hidden {
                    s.push_str(" | hidden");
                }
                if !self.filter.is_empty() {
                    s.push_str(&format!(" | filter:{}", self.filter));
                }
                if self.linemode != Linemode::Size {
                    let lm = match self.linemode {
                        Linemode::Size => "size",
                        Linemode::Permissions => "perms",
                        Linemode::Btime => "btime",
                        Linemode::Mtime => "mtime",
                        Linemode::Owner => "owner",
                        Linemode::Detail => "detail",
                        Linemode::None => "none",
                    };
                    s.push_str(&format!(" | lm:{lm}"));
                }
                let running = self
                    .tasks
                    .iter()
                    .filter(|task| {
                        task.state
                            .lock()
                            .map(|s| s.status == TaskStatus::Running)
                            .unwrap_or(false)
                    })
                    .count();
                if running > 0 {
                    s.push_str(&format!(" | tasks {running}"));
                }
                s
            }
        };
        if self.show_file_info && self.mode == Mode::Normal {
            let current = self.current().map(|e| (e.path.clone(), e.modified));
            if let Some((path, mtime)) = current {
                let desc = self.file_description(&path, mtime);
                if !desc.is_empty() {
                    text.push_str(" | ");
                    text.push_str(&desc);
                }
            }
        }
        if !self.pending.is_empty() {
            let keys: Vec<String> = self.pending.iter().map(|c| c.label()).collect();
            text.push_str(&format!(" | {}…", keys.join(" ")));
        }
        if let Some(visual) = &self.visual {
            text.push_str(match visual.kind {
                VisualKind::Select => " | VISUAL",
                VisualKind::Unselect => " | VISUAL-UNSET",
            });
        }
        if self.preview.preview_seek() > 0 {
            text.push_str(&format!(" | seek +{}", self.preview.preview_seek()));
        }
        if let Some(z) = self.preview.zoom() {
            if z > 1.0 {
                text.push_str(&format!(" | zoom {z}x"));
            }
        }
        let status_style = match self.mode {
            Mode::Prompt(Prompt::Delete | Prompt::SessionDelete) => self.config.theme.status_error,
            Mode::Prompt(_) | Mode::Filter | Mode::Find => self.config.theme.status_info,
            Mode::Normal if !self.status.is_empty() => self.config.theme.status_info,
            _ => self.config.theme.status,
        };
        match self.mode {
            Mode::Prompt(Prompt::Delete | Prompt::SessionDelete) => {
                f.render_widget(Paragraph::new(text).style(status_style), rows[1]);
            }
            Mode::Prompt(p) => self.draw_prompt_status(f, rows[1], p),
            Mode::Help if self.help_search => self.draw_help_search_status(f, rows[1]),
            Mode::Properties => {
                let prefix = "chmod (octal): ".to_string();
                let hint = (Span::raw("Enter apply · Esc close").width() + 16
                    <= rows[1].width as usize)
                    .then_some("Enter apply · Esc close");
                let input = self
                    .properties
                    .as_ref()
                    .map(|p| &p.input)
                    .unwrap_or(&self.input);
                let selection = input.selection();
                self.draw_input_status(f, rows[1], &prefix, hint, input, selection);
            }
            _ => f.render_widget(Paragraph::new(text).style(status_style), rows[1]),
        }
        self.draw_completions(f);

        if matches!(self.mode, Mode::Help) {
            self.draw_help(f);
        }
        if matches!(self.mode, Mode::Info) {
            self.draw_info(f);
        }
        if matches!(self.mode, Mode::Properties) {
            self.draw_properties(f);
        }
        if matches!(self.mode, Mode::OpenWith) {
            self.draw_open_with(f);
        }
        if matches!(self.mode, Mode::Tasks) {
            self.draw_tasks(f);
        }
        // Which-key is drawn last so it stays visible over the help/tasks/info
        // overlays, including `[help]` prefixes.
        if !self.pending.is_empty() {
            self.draw_prefix_menu(f);
        }
    }

    fn draw_prefix_menu(&self, f: &mut Frame) {
        if self.pending.is_empty() {
            return;
        }
        let ctx = match self.mode {
            Mode::Tasks => Context::Tasks,
            Mode::Info | Mode::Spot => Context::Info,
            Mode::Properties => Context::Mgr,
            Mode::Help => Context::Help,
            _ => Context::Mgr,
        };
        let root = self.config.keymap.node(ctx);
        let Some(node) = root.walk(&self.pending) else {
            return;
        };
        let mut items: Vec<(String, String)> = node
            .children()
            .iter()
            .map(|(chord, child)| {
                let desc = child
                    .desc()
                    .map(str::to_string)
                    .or_else(|| child.action().map(|action| action.label()))
                    .unwrap_or_else(|| {
                        if child.has_children() {
                            "…".to_string()
                        } else {
                            String::new()
                        }
                    });
                (chord.label(), desc)
            })
            .collect();
        if items.is_empty() {
            return;
        }
        sort_which_items(
            &mut items,
            self.config.which.sort_by,
            self.config.which.sort_sensitive,
            self.config.which.sort_reverse,
            self.config.which.sort_translit,
        );
        let area = f.area();
        if area.width < 16 || area.height < 5 {
            return;
        }

        let max_rows = area.height.saturating_sub(3).max(1) as usize;
        let cols = items.len().div_ceil(max_rows).max(1);
        let rows = items.len().div_ceil(cols);

        let key_w = items
            .iter()
            .map(|(k, _)| k.chars().count())
            .max()
            .unwrap_or(1);
        let desc_w = items
            .iter()
            .map(|(_, d)| d.chars().count())
            .max()
            .unwrap_or(0);
        let gap = 2usize;
        let max_width = area.width.saturating_sub(2) as usize;
        let overhead = 2 + cols * (key_w + 2) + cols.saturating_sub(1) * gap;
        let desc_w = desc_w.min(max_width.saturating_sub(overhead) / cols).max(4);
        let col_w = key_w + 2 + desc_w;
        let width = (cols * col_w + cols.saturating_sub(1) * gap + 2).min(max_width.max(8)) as u16;
        let height = (rows + 2).min(area.height.saturating_sub(1) as usize) as u16;
        let rect = Rect::new(
            area.x + area.width - width,
            area.y + area.height - 1 - height,
            width,
            height,
        );

        let mut lines = Vec::new();
        for r in 0..rows {
            let mut spans = Vec::new();
            for c in 0..cols {
                let Some((key, desc)) = items.get(c * rows + r) else {
                    continue;
                };
                if c > 0 {
                    spans.push(Span::raw(" ".repeat(gap)));
                }
                let key_pad = key_w - key.chars().count();
                spans.push(Span::styled(
                    format!("{key}{}", " ".repeat(key_pad + 2)),
                    self.config.theme.prefix_key,
                ));
                let desc_pad = desc_w.saturating_sub(desc.chars().count());
                spans.push(Span::styled(
                    format!("{desc}{}", " ".repeat(desc_pad)),
                    self.config.theme.prefix_desc,
                ));
            }
            lines.push(Line::from(spans));
        }

        let keys: Vec<String> = self.pending.iter().map(|c| c.label()).collect();
        let title = Line::from(vec![
            Span::styled(
                format!(" {} ", keys.join(" ")),
                self.config.theme.prefix_key,
            ),
            Span::styled("· Esc ", self.config.theme.dim),
        ]);
        f.render_widget(Clear, rect);
        f.render_widget(
            Paragraph::new(lines).block(
                Block::bordered()
                    .border_style(self.config.theme.border)
                    .title(title),
            ),
            rect,
        );
    }

    fn draw_properties(&self, f: &mut Frame) {
        let Some(p) = &self.properties else {
            return;
        };
        let area = f.area();
        if area.width < 30 || area.height < 6 {
            return;
        }
        let width = 72.min(area.width.saturating_sub(4));
        let avail = width.saturating_sub(20) as usize;
        let rows: Vec<(&str, &str)> = vec![
            ("Name", &p.name),
            ("Path", &p.path),
            ("Type", &p.kind),
            ("Size", &p.size),
            ("Modified", &p.modified),
            ("Owner", &p.owner),
            ("Mode", &p.mode),
        ];
        let mut lines: Vec<Line<'static>> = rows
            .into_iter()
            .map(|(label, value)| {
                Line::from(vec![
                    Span::styled(format!("  {label:<10}"), self.config.theme.info_label),
                    Span::raw(truncate_chars(value, avail)),
                ])
            })
            .collect();
        if p.paths.len() > 1 {
            lines.push(Line::from(Span::styled(
                format!("  chmod applies to {} items", p.paths.len()),
                self.config.theme.dim,
            )));
        }
        let height = (lines.len() as u16 + 2).min(area.height.saturating_sub(2));
        let rect = Rect::new(
            area.x + (area.width - width) / 2,
            area.y + (area.height - height) / 2,
            width,
            height,
        );
        f.render_widget(Clear, rect);
        f.render_widget(
            Paragraph::new(lines).block(
                Block::bordered()
                    .border_style(self.config.theme.border)
                    .title(" properties "),
            ),
            rect,
        );
    }

    fn draw_info(&mut self, f: &mut Frame) {
        let Some(info) = &self.info else {
            return;
        };
        let area = f.area();
        if area.width < 24 || area.height < 5 {
            return;
        }
        let longest = info
            .lines
            .iter()
            .filter_map(|line| match line {
                InfoLine::Field(label, value) => {
                    Some(2 + label.chars().count() + 2 + value.chars().count())
                }
                InfoLine::Text(value) => Some(value.chars().count()),
                InfoLine::Section(_) => None,
            })
            .max()
            .unwrap_or(20)
            .min(110) as u16;
        let width = (longest + 4).max(60).min(area.width.saturating_sub(4));
        let avail = width.saturating_sub(4) as usize;
        let total = info.lines.len();
        let cursor = self.info_cursor.min(total.saturating_sub(1));

        // Expand sections into display rows (sections get a blank separator).
        let mut rows: Vec<(Option<usize>, Line<'static>)> = Vec::new();
        for (i, line) in info.lines.iter().enumerate() {
            let selected = i == cursor;
            let base = if selected {
                self.config.theme.selection
            } else {
                Style::new()
            };
            match line {
                InfoLine::Section(title) => {
                    if !rows.is_empty() {
                        rows.push((None, Line::from("")));
                    }
                    rows.push((
                        Some(i),
                        Line::from(Span::styled(*title, self.config.theme.info_section))
                            .style(base),
                    ));
                }
                InfoLine::Field(label, value) => rows.push((
                    Some(i),
                    Line::from(vec![
                        Span::styled(format!("  {label:<12}"), self.config.theme.info_label),
                        Span::raw(truncate_chars(value, avail.saturating_sub(16))),
                    ])
                    .style(base),
                )),
                InfoLine::Text(value) => rows.push((
                    Some(i),
                    Line::from(Span::raw(truncate_chars(value, avail))).style(base),
                )),
            }
        }

        let height = (rows.len() as u16 + 2).min(area.height.saturating_sub(2));
        let rect = Rect::new(
            area.x + (area.width - width) / 2,
            area.y + (area.height - height) / 2,
            width,
            height,
        );
        let max = height.saturating_sub(2) as usize;
        let cursor_row = rows
            .iter()
            .position(|(i, _)| *i == Some(cursor))
            .unwrap_or(0);
        let mut scroll = self.info_scroll;
        if cursor_row < scroll {
            scroll = cursor_row;
        } else if max > 0 && cursor_row >= scroll + max {
            scroll = cursor_row + 1 - max;
        }
        scroll = scroll.min(rows.len().saturating_sub(max));
        self.info_scroll = scroll;

        let lines: Vec<Line<'static>> = rows
            .into_iter()
            .skip(scroll)
            .take(max)
            .map(|(_, line)| line)
            .collect();
        let title = if self.info_from_tasks {
            " task ".to_string()
        } else {
            format!(" info {}/{} ", cursor + 1, total)
        };
        f.render_widget(Clear, rect);
        f.render_widget(
            Paragraph::new(lines).block(
                Block::bordered()
                    .border_style(self.config.theme.border)
                    .title(title),
            ),
            rect,
        );
    }

    fn draw_tasks(&mut self, f: &mut Frame) {
        let area = f.area();
        if area.width < 30 || area.height < 6 {
            return;
        }
        let width = (area.width as u32 * 80 / 100)
            .max(40)
            .min(area.width as u32) as u16;
        let height = (area.height as u32 * 80 / 100)
            .max(8)
            .min(area.height as u32) as u16;
        let rect = Rect::new(
            area.x + (area.width - width) / 2,
            area.y + (area.height - height) / 2,
            width,
            height,
        );
        let inner_width = width.saturating_sub(4) as usize;
        let inner_height = height.saturating_sub(2) as usize;

        let total = self.tasks.len();
        let running = self
            .tasks
            .iter()
            .filter(|task| {
                task.state
                    .lock()
                    .map(|s| s.status == TaskStatus::Running)
                    .unwrap_or(false)
            })
            .count();
        let cursor = self.task_cursor.min(total.saturating_sub(1));
        let visible = (inner_height / 2).max(1);
        let start = if cursor >= visible {
            cursor + 1 - visible
        } else {
            0
        };

        let mut lines: Vec<Line<'static>> = Vec::new();
        if total == 0 {
            lines.push(Line::from(Span::styled(
                "  no tasks",
                self.config.theme.dim,
            )));
        } else {
            for (i, task) in self.tasks.iter().enumerate().skip(start).take(visible) {
                let (status, progress) = match task.state.lock() {
                    Ok(state) => (state.status, state.progress.clone()),
                    Err(_) => (TaskStatus::Failed, TaskProgress::default()),
                };
                let percent = if status == TaskStatus::Done {
                    100
                } else {
                    task_percent(&progress)
                };
                let (icon, color) = match status {
                    TaskStatus::Running => ("▶", self.config.theme.task_running),
                    TaskStatus::Done => ("✓", self.config.theme.task_done),
                    TaskStatus::Failed => ("✗", self.config.theme.task_failed),
                    TaskStatus::Cancelled => ("⊘", self.config.theme.task_cancelled),
                };
                let selected = i == cursor;
                let base = if selected {
                    self.config.theme.selection
                } else {
                    Style::new()
                };
                let marker = if selected { "▸ " } else { "  " };
                let show_progress = self.config.tasks.show_progress;
                let bar_width = 20usize.min(inner_width.saturating_sub(30)).max(6);
                let bar = if show_progress {
                    progress_bar(percent, bar_width)
                } else {
                    String::new()
                };
                let title_width = inner_width
                    .saturating_sub(if show_progress { bar_width + 12 } else { 8 })
                    .max(8);
                let title = truncate_chars(&task.title, title_width);
                let mut spans = vec![
                    Span::styled(
                        format!("{marker}{icon} "),
                        color.add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(title, base),
                ];
                if show_progress {
                    spans.push(Span::raw(" "));
                    spans.push(Span::styled(bar, color));
                    spans.push(Span::styled(
                        format!(" {percent:>3}%"),
                        self.config.theme.task_percent,
                    ));
                }
                lines.push(Line::from(spans).style(base));
                let detail = if let Some(error) = progress.errors.last() {
                    error.clone()
                } else if !progress.current.is_empty() {
                    progress.current.clone()
                } else {
                    match status {
                        TaskStatus::Running => "…".into(),
                        TaskStatus::Done => format!("{} item(s)", progress.done),
                        TaskStatus::Cancelled => "cancelled".into(),
                        TaskStatus::Failed => "failed".into(),
                    }
                };
                lines.push(
                    Line::from(Span::styled(
                        format!(
                            "    {}",
                            truncate_chars(&detail, inner_width.saturating_sub(6))
                        ),
                        self.config.theme.dim,
                    ))
                    .style(base),
                );
            }
        }

        let title = format!(" tasks {running} running · {total} total ");
        f.render_widget(Clear, rect);
        f.render_widget(
            Paragraph::new(lines).block(
                Block::bordered()
                    .border_style(self.config.theme.border)
                    .title(title),
            ),
            rect,
        );
    }

    fn draw_open_with(&self, f: &mut Frame) {
        let Some(state) = &self.open_with else {
            return;
        };
        let area = f.area();
        if area.width < 30 || area.height < 5 {
            return;
        }
        let height = (state.options.len() as u16 + 2).min(area.height.saturating_sub(2));
        let width = 68.min(area.width.saturating_sub(4));
        let rect = Rect::new(
            area.x + (area.width - width) / 2,
            area.y + (area.height - height) / 2,
            width,
            height,
        );
        let inner = width.saturating_sub(4) as usize;
        let visible = height.saturating_sub(2) as usize;
        let start = if state.index >= visible {
            state.index + 1 - visible
        } else {
            0
        };
        let lines: Vec<Line<'static>> = state
            .options
            .iter()
            .enumerate()
            .skip(start)
            .take(visible)
            .map(|(i, op)| {
                let marker = if i == state.index { "▸ " } else { "  " };
                let desc = op.label();
                let label = if desc.is_empty() { &op.name } else { &desc };
                let text = format!("{marker}{}. {}", i + 1, label);
                let style = if i == state.index {
                    Style::new().add_modifier(Modifier::REVERSED | Modifier::BOLD)
                } else {
                    Style::new()
                };
                Line::from(Span::styled(truncate_chars(&text, inner), style))
            })
            .collect();
        let title = if state.purpose == OpenWithPurpose::SetDefault {
            " set default app "
        } else {
            " open with "
        };
        f.render_widget(Clear, rect);
        f.render_widget(
            Paragraph::new(lines).block(Block::bordered().title(title)),
            rect,
        );
    }

    /// Prefix for the active prompt, from Yazi's `[input]` titles.
    fn prompt_prefix(&self, p: Prompt) -> String {
        let input = &self.config.input;
        let prefix = match p {
            Prompt::Create => {
                let dir = self.input.as_str().trim_end().ends_with('/');
                title_prefix(&input.create_title[usize::from(dir)])
            }
            Prompt::Rename => title_prefix(&input.rename_title),
            Prompt::Cd => title_prefix(&input.cd_title),
            Prompt::SearchFd => "fd: ".into(),
            Prompt::SearchRg => "rg: ".into(),
            Prompt::Shell => title_prefix(&input.shell_title[usize::from(self.shell_block)]),
            Prompt::TabRename => "rename tab: ".into(),
            Prompt::Bookmark => "bookmark: ".into(),
            Prompt::BookmarkName => "bookmark name: ".into(),
            Prompt::Session => "'s'ave/'l'oad/'r'estore? ".into(),
            Prompt::SessionSave | Prompt::SessionLoad => "session name: ".into(),
            Prompt::SessionDelete => String::new(),
            Prompt::Delete => String::new(),
        };
        if self.visual_active() && matches!(p, Prompt::Rename | Prompt::TabRename) {
            format!("{} [visual]: ", prefix.trim_end_matches(": "))
        } else if self.prompt_normal && matches!(p, Prompt::Rename | Prompt::TabRename) {
            format!("{} [normal]: ", prefix.trim_end_matches(": "))
        } else {
            prefix
        }
    }

    /// Render a prompt label and editable buffer, highlighting the selection
    /// and placing the terminal cursor so the caret stays visible.
    fn draw_prompt_status(&self, f: &mut Frame, area: Rect, p: Prompt) {
        let prefix = self.prompt_prefix(p);
        let avail = (area.width as usize).saturating_sub(Span::raw(prefix.as_str()).width());
        let bookmark_hint = (p == Prompt::Bookmark)
            .then(|| {
                let keys = self.bookmark_keys();
                (!keys.is_empty()).then(|| format!("keys: {keys}"))
            })
            .flatten();
        let hint = if !self.status.is_empty() {
            Some(self.status.as_str())
        } else if matches!(p, Prompt::Rename | Prompt::TabRename) {
            let hints: &[&str] = if self.visual_active() {
                &RENAME_VISUAL_HINTS
            } else if self.prompt_normal {
                &RENAME_NORMAL_HINTS
            } else {
                &RENAME_HINTS
            };
            hints
                .iter()
                .copied()
                .find(|hint| Span::raw(*hint).width() + 16 <= avail)
        } else if p == Prompt::SessionLoad {
            (!self.completions.is_empty()).then_some("J/K move · Enter load · Ctrl+d delete")
        } else if p == Prompt::Bookmark {
            bookmark_hint.as_deref()
        } else {
            None
        };
        let selection = self.prompt_selection();
        self.draw_input_status(f, area, &prefix, hint, &self.input, selection);
    }

    /// Render the help search line with the same editing affordances as the
    /// rename prompt.
    fn draw_help_search_status(&self, f: &mut Frame, area: Rect) {
        let total = self.help_matches().len();
        let prefix = if self.input.as_str().is_empty() {
            "help search: ".to_string()
        } else {
            format!("help search [{total}]: ")
        };
        let avail = (area.width as usize).saturating_sub(Span::raw(prefix.as_str()).width());
        let hint = HELP_SEARCH_HINTS
            .into_iter()
            .find(|hint| Span::raw(*hint).width() + 12 <= avail);
        let selection = self.input.selection();
        self.draw_input_status(f, area, &prefix, hint, &self.input, selection);
    }

    /// Render a label and editable buffer, highlighting the selection and
    /// placing the terminal cursor so the caret stays visible.
    fn draw_input_status(
        &self,
        f: &mut Frame,
        area: Rect,
        prefix: &str,
        hint: Option<&str>,
        input: &Input,
        selection: Option<Range<usize>>,
    ) {
        let prefix_w = Span::raw(prefix).width();
        if prefix_w >= area.width as usize {
            f.render_widget(
                Paragraph::new(prefix).style(self.config.theme.status_info),
                area,
            );
            return;
        }
        let avail = area.width as usize - prefix_w;
        let hint_w = hint.map_or(0, |hint| Span::raw(hint).width());
        let hint_gap = usize::from(hint_w > 0) * 2;
        let avail = avail.saturating_sub(hint_w + hint_gap).max(1);
        let text = input.as_str();
        let cursor_col = Span::raw(&text[..input.cursor]).width();
        let scroll = cursor_col.saturating_sub(avail.saturating_sub(1));
        let start = byte_at_col(text, scroll);
        let end = byte_at_col(text, scroll + avail);

        let mut spans = vec![Span::raw(prefix)];
        let mut pos = start;
        if let Some(sel) = selection {
            let sel_start = sel.start.max(start).min(end);
            let sel_end = sel.end.min(end).max(sel_start);
            if sel_start > pos {
                spans.push(Span::raw(&text[pos..sel_start]));
            }
            if sel_end > sel_start {
                spans.push(Span::styled(
                    &text[sel_start..sel_end],
                    self.config.theme.selection,
                ));
            }
            pos = sel_end.max(pos);
        }
        if end > pos {
            spans.push(Span::raw(&text[pos..end]));
        }

        f.render_widget(
            Paragraph::new(Line::from(spans)).style(self.config.theme.status_info),
            area,
        );
        if let Some(hint) = hint {
            let hint_area = Rect::new(
                area.x + area.width - hint_w as u16,
                area.y,
                hint_w as u16,
                1,
            );
            f.render_widget(Paragraph::new(hint).style(self.config.theme.dim), hint_area);
        }
        let x = area.x + (prefix_w + cursor_col - scroll) as u16;
        f.set_cursor_position((x.min(area.right().saturating_sub(1)), area.y));
    }

    fn draw_completions(&self, f: &mut Frame) {
        let sessions = matches!(self.mode, Mode::Prompt(Prompt::SessionLoad));
        if !matches!(self.mode, Mode::Prompt(Prompt::Cd)) && !sessions
            || self.completions.is_empty()
        {
            return;
        }
        let area = f.area();
        let visible = self.completions.len().min(10);
        let height = visible as u16 + 2;
        if area.height <= height + 1 || area.width < 20 {
            return;
        }
        let longest = self
            .completions
            .iter()
            .map(|c| c.display.chars().count())
            .max()
            .unwrap_or(0) as u16;
        let width = (longest + 4).max(30).min(area.width.saturating_sub(4));
        let rect = Rect::new(
            area.x + (area.width - width) / 2,
            area.y + area.height - height - 1,
            width,
            height,
        );
        let items: Vec<ListItem> = self
            .completions
            .iter()
            .map(|c| ListItem::new(c.display.clone()))
            .collect();
        let mut state = ListState::default();
        state.select(Some(
            self.completion_index
                .min(self.completions.len().saturating_sub(1)),
        ));
        f.render_widget(Clear, rect);
        f.render_stateful_widget(
            List::new(items)
                .block(Block::bordered().title(if sessions {
                    " sessions "
                } else {
                    " directories "
                }))
                .highlight_style(Style::new().add_modifier(Modifier::REVERSED)),
            rect,
            &mut state,
        );
    }

    fn draw_help(&mut self, f: &mut Frame) {
        let area = f.area();
        if area.width < 10 || area.height < 5 {
            return;
        }
        let width = area.width.saturating_sub(4).min(88);
        let height = area.height.saturating_sub(4).max(5);
        let rect = Rect::new(
            area.x + (area.width - width) / 2,
            area.y + (area.height - height) / 2,
            width,
            height,
        );
        let inner = Rect::new(
            rect.x + 1,
            rect.y + 1,
            rect.width.saturating_sub(2),
            rect.height.saturating_sub(2),
        );
        self.help_page = inner.height.max(1) as usize;
        let max_scroll = HELP_ROWS.len().saturating_sub(self.help_page);
        self.help_scroll = self.help_scroll.min(max_scroll);
        let start = self.help_scroll;
        let end = (start + self.help_page).min(HELP_ROWS.len());
        let title = format!(
            " nnnyaz keys · {}-{}/{} ",
            start + 1,
            end.max(start + 1),
            HELP_ROWS.len()
        );
        let query = self.help_query.clone();
        let mut lines = Vec::with_capacity(end - start);
        for (index, (keys, desc)) in HELP_ROWS.iter().enumerate().take(end).skip(start) {
            if keys.is_empty() {
                lines.push(Line::from(Span::styled(
                    format!(" {desc}"),
                    self.config.theme.info_section,
                )));
                continue;
            }
            let marker = if Some(index) == self.help_match {
                "▸ "
            } else {
                "  "
            };
            let mut spans = vec![Span::styled(marker, self.config.theme.dim)];
            spans.extend(help_spans(keys, &query, self.config.theme.prefix_key));
            let pad = 16usize.saturating_sub(keys.chars().count()).max(1);
            spans.push(Span::raw(" ".repeat(pad)));
            spans.extend(help_spans(desc, &query, self.config.theme.fg));
            lines.push(Line::from(spans));
        }
        f.render_widget(Clear, rect);
        f.render_widget(
            Paragraph::new(lines).block(
                Block::bordered()
                    .title(title)
                    .border_style(self.config.theme.border),
            ),
            rect,
        );
    }

    fn draw_preview(&mut self, f: &mut Frame, area: Rect) {
        let title_area = Rect::new(area.x, area.y, area.width, area.height.min(1));
        let inner = Rect::new(
            area.x,
            area.y + 1,
            area.width,
            area.height.saturating_sub(1),
        );

        let target: Option<PreviewKey> =
            self.current().map(|e| (e.path.clone(), e.modified, e.size));
        if self.preview.set_target(target.as_ref()) {
            self.preview.set_preview_seek(0);
            self.preload_neighbours();
        }
        // Erase a stale sixel before this frame's text is written, and erase
        // it when the pane moved (ratio change, preview toggled).
        self.preview.clear_sixel_pending();
        self.preview.clear_sixel_if_moved(inner);
        let meta = self.preview.artifact_meta();
        let name = self
            .current()
            .map(|e| e.name.clone())
            .unwrap_or_else(|| "preview".into());

        let mut title = format!(" {name} ");
        if let Some((kind, total)) = meta {
            title = format!(" {name} · {kind} ");
            if kind == "pdf" {
                if let Some(pages) = self.preview.pdf_pages() {
                    title.push_str(&format!("[{}/{}] ", self.preview.page() + 1, pages));
                }
            }
            let h = inner.height as usize;
            if total > h {
                let max_seek = total.saturating_sub(h);
                let seek = self.preview.preview_seek().min(max_seek);
                title.push_str(&format!(
                    "[{}–{} of {total}] ",
                    seek + 1,
                    (seek + h).min(total)
                ));
            }
        }
        if self.preview.is_loading() {
            title.push('…');
        }
        f.render_widget(
            Paragraph::new(title).style(self.config.theme.preview_title),
            title_area,
        );

        for y in inner.y..inner.y + inner.height {
            for x in inner.x..inner.x + inner.width {
                if let Some(c) = f.buffer_mut().cell_mut((x, y)) {
                    *c = ratatui::buffer::Cell::default();
                }
            }
        }
        let is_image = meta
            .map(|(k, _)| k == "image" || k == "video" || k == "pdf")
            .unwrap_or(false);
        if is_image {
            match self.preview.protocol() {
                ImageProtocol::Kitty => {
                    if let Some(s) = self.preview.image_state_mut() {
                        s.render(inner, f.buffer_mut());
                    } else {
                        f.render_widget(
                            Paragraph::new(Line::styled(
                                "image preview needs kitty or ghostty",
                                self.config.theme.dim,
                            )),
                            inner,
                        );
                    }
                }
                ImageProtocol::Sixel => {
                    // Cells stay blank; the sixel is painted directly after
                    // ratatui flushes this frame (see `flush_sixel`).
                    self.preview.prepare_sixel(inner);
                }
                ImageProtocol::None => {
                    f.render_widget(
                        Paragraph::new(Line::styled(
                            "image preview needs a kitty or sixel terminal",
                            self.config.theme.dim,
                        )),
                        inner,
                    );
                }
            }
        } else {
            let h = inner.height as usize;
            if self.config.preview.wrap {
                // Wrap needs more than `h` logical lines to fill the pane, so
                // hand the paragraph everything after the seek and let it clip.
                let lines = self.preview.lines_slice(usize::MAX).unwrap_or_default();
                f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
            } else {
                let lines = self.preview.lines_slice(h).unwrap_or_default();
                f.render_widget(Paragraph::new(lines), inner);
            }
        }
    }

    /// Full-screen views that cover the preview pane, so sixels must not be
    /// painted over them.
    fn overlay_open(&self) -> bool {
        if !self.pending.is_empty() {
            return true;
        }
        if matches!(
            self.mode,
            Mode::Help | Mode::Info | Mode::Tasks | Mode::OpenWith
        ) {
            return true;
        }
        matches!(
            self.mode,
            Mode::Prompt(Prompt::Cd) | Mode::Prompt(Prompt::SessionLoad)
        ) && !self.completions.is_empty()
    }

    // ─────────────── terminal / mouse ───────────────

    /// Mouse capture is enabled iff at least one event kind is configured,
    /// matching Yazi's `mgr.mouse_events` semantics.
    pub fn mouse_enabled(&self) -> bool {
        self.config.mgr.mouse_events != 0
    }

    pub fn enable_mouse(&self) {
        if self.mouse_enabled() {
            let _ = execute!(io::stdout(), EnableMouseCapture);
        }
    }

    pub fn disable_mouse(&self) {
        if self.mouse_enabled() {
            let _ = execute!(io::stdout(), DisableMouseCapture);
        }
    }

    /// Ask the terminal for a keyboard protocol that reports modified keys
    /// distinctly (e.g. Ctrl+Shift+H vs Ctrl+H). tmux implements xterm's
    /// modifyOtherKeys (mode 2 reports every key as CSI-u), while other
    /// terminals use kitty's push protocol. Both are parsed by crossterm;
    /// terminals without support ignore the request.
    pub fn enable_keyboard_protocol(&self) {
        let mut out = io::stdout();
        if crate::preview::tmux_active() {
            if tmux_uses_csi_u() {
                let _ = out.write_all(b"\x1b[>4;2m");
            }
        } else {
            let _ = execute!(
                out,
                PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
            );
        }
        let _ = out.flush();
    }

    /// Undo [`Self::enable_keyboard_protocol`].
    pub fn disable_keyboard_protocol(&self) {
        let mut out = io::stdout();
        if crate::preview::tmux_active() {
            if tmux_uses_csi_u() {
                let _ = out.write_all(b"\x1b[>4;0m");
            }
        } else {
            let _ = execute!(out, PopKeyboardEnhancementFlags);
        }
        let _ = out.flush();
    }

    /// Leave the alternate screen and release the mouse before handing the
    /// terminal to an external program or suspending.
    fn restore_terminal(&self) {
        self.disable_mouse();
        self.disable_keyboard_protocol();
        ratatui::restore();
    }

    /// Re-enter the alternate screen and restore mouse capture afterwards.
    fn init_terminal(&mut self) -> DefaultTerminal {
        let term = ratatui::init();
        self.enable_keyboard_protocol();
        self.enable_mouse();
        self.preview.force_sixel_redraw();
        term
    }

    /// Translate a crossterm mouse event into its `mgr.mouse_events` flag.
    fn mouse_flag(kind: MouseEventKind) -> u8 {
        match kind {
            MouseEventKind::Down(_) | MouseEventKind::Up(_) => MOUSE_CLICK,
            MouseEventKind::ScrollDown | MouseEventKind::ScrollUp => MOUSE_SCROLL,
            MouseEventKind::ScrollLeft | MouseEventKind::ScrollRight => MOUSE_TOUCH,
            MouseEventKind::Moved => MOUSE_MOVE,
            MouseEventKind::Drag(_) => MOUSE_DRAG,
        }
    }

    /// Handle a mouse event in the manager view. Returns whether the screen
    /// needs to be redrawn. Overlays and prompts ignore mouse input, mirroring
    /// Yazi routing events to the `mgr` layer only.
    fn handle_mouse(&mut self, mouse: MouseEvent, term: &mut DefaultTerminal) -> io::Result<bool> {
        if self.config.mgr.mouse_events & Self::mouse_flag(mouse.kind) == 0 {
            return Ok(false);
        }
        if std::env::var_os("NNNYAZ_DEBUG").is_some() {
            eprintln!(
                "mouse: {:?} at ({}, {}) mode={:?}",
                mouse.kind, mouse.column, mouse.row, self.mode
            );
        }
        if self.mode != Mode::Normal {
            return Ok(false);
        }

        let x = mouse.column;
        let y = mouse.row;
        let inside = |r: Rect| {
            r.width > 0 && r.height > 0 && x >= r.x && x < r.right() && y >= r.y && y < r.bottom()
        };
        let left = mouse.kind == MouseEventKind::Down(MouseButton::Left);
        let right = mouse.kind == MouseEventKind::Down(MouseButton::Right);

        // Tab bar: left or right click switches to the clicked tab.
        if (left || right) && inside(self.title_area) {
            if let Some(index) = tab_at(&self.tab_spans, x) {
                self.begin_mouse_action();
                self.switch_tab(index);
                return Ok(true);
            }
        }

        if inside(self.list_area) {
            match mouse.kind {
                MouseEventKind::Down(MouseButton::Left)
                | MouseEventKind::Down(MouseButton::Right) => {
                    if let Some(index) = list_index_at(
                        self.list_area,
                        self.state.offset(),
                        self.entries.len(),
                        x,
                        y,
                    ) {
                        self.begin_mouse_action();
                        self.state.select(Some(index));
                        self.apply_visual();
                        if std::env::var_os("NNNYAZ_DEBUG").is_some() {
                            eprintln!("mouse: select {index} ({})", self.entries[index].name);
                        }
                        if right {
                            self.open(term);
                        }
                        return Ok(true);
                    }
                }
                MouseEventKind::ScrollDown => {
                    self.begin_mouse_action();
                    self.move_by(self.scroll_lines.min(isize::MAX as usize) as isize);
                    return Ok(true);
                }
                MouseEventKind::ScrollUp => {
                    self.begin_mouse_action();
                    self.move_by(-(self.scroll_lines.min(isize::MAX as usize) as isize));
                    return Ok(true);
                }
                _ => {}
            }
        }

        if inside(self.preview_area) {
            match mouse.kind {
                MouseEventKind::Down(MouseButton::Left) => {
                    self.begin_mouse_action();
                    self.open(term);
                    return Ok(true);
                }
                MouseEventKind::ScrollDown => {
                    self.begin_mouse_action();
                    self.seek_preview(1);
                    return Ok(true);
                }
                MouseEventKind::ScrollUp => {
                    self.begin_mouse_action();
                    self.seek_preview(-1);
                    return Ok(true);
                }
                _ => {}
            }
        }

        Ok(false)
    }

    fn begin_mouse_action(&mut self) {
        self.pending.clear();
        self.status.clear();
    }

    fn seek_preview(&mut self, delta: isize) {
        // PDFs page through the document; everything else scrolls text.
        if self.preview.is_pdf() {
            let current = self.preview.page();
            let next = if delta >= 0 {
                let max = self.preview.pdf_pages().map(|n| n.saturating_sub(1));
                max.map(|m| (current + 1).min(m)).unwrap_or(current + 1)
            } else {
                current.saturating_sub(1)
            };
            self.preview.set_page(next);
            return;
        }
        let current = self.preview.preview_seek();
        let seek = if delta >= 0 {
            current.saturating_add(delta as usize)
        } else {
            current.saturating_sub((-delta) as usize)
        };
        self.preview.set_preview_seek(seek);
    }

    // ─────────────── main loop ───────────────

    pub fn run(&mut self, term: &mut DefaultTerminal) -> io::Result<()> {
        let time = std::env::var_os("NNNYAZ_TIME").is_some();
        let mut last_search_poll = std::time::Instant::now();
        let mut last_task_poll = std::time::Instant::now();
        let lock_after = self.lock_after.map(Duration::from_secs);
        let mut idle_since = std::time::Instant::now();
        self.preview.begin_sixel(!self.overlay_open());
        term.draw(|f| self.draw(f))?;
        self.preview.flush_sixel(!self.overlay_open());
        loop {
            let mut dirty = false;
            let mut key_ms = None;
            if event::poll(Duration::from_millis(10))? {
                match event::read()? {
                    Event::Key(k) if k.kind == KeyEventKind::Press => {
                        let t = std::time::Instant::now();
                        if self.handle_key(k, term)? {
                            return Ok(());
                        }
                        if time {
                            key_ms = Some(t.elapsed());
                        }
                        dirty = true;
                    }
                    Event::Mouse(m) => {
                        if self.handle_mouse(m, term)? {
                            dirty = true;
                        }
                    }
                    Event::Resize(_, _) => {
                        self.preview.force_sixel_redraw();
                        dirty = true;
                    }
                    _ => {}
                }
                // Any input resets the `-t` idle timer. Reset after handling
                // too, so a blocking editor or pager does not count as idle.
                idle_since = std::time::Instant::now();
            } else if let Some(limit) = lock_after {
                if idle_since.elapsed() >= limit {
                    self.lock_terminal(term);
                    idle_since = std::time::Instant::now();
                    dirty = true;
                }
            }
            if self.quit {
                return Ok(());
            }
            self.preview.poll();
            if self.preview.take_changed() {
                dirty = true;
            }
            if self.search_rx.is_some() && last_search_poll.elapsed() >= Duration::from_millis(50) {
                last_search_poll = std::time::Instant::now();
                if self.poll_search() {
                    dirty = true;
                }
            }
            if last_task_poll.elapsed() >= Duration::from_millis(100) {
                last_task_poll = std::time::Instant::now();
                if self.poll_tasks() {
                    dirty = true;
                }
            }
            if dirty {
                let t = std::time::Instant::now();
                let mut closure = Duration::ZERO;
                self.preview.begin_sixel(!self.overlay_open());
                term.draw(|f| {
                    let tc = std::time::Instant::now();
                    self.draw(f);
                    closure = tc.elapsed();
                })?;
                self.preview.flush_sixel(!self.overlay_open());
                if time {
                    eprintln!(
                        "nnnyaz-t: key={} draw={:?} render={:?} flush={:?}",
                        key_ms.map(|d| format!("{d:?}")).unwrap_or_default(),
                        t.elapsed(),
                        closure,
                        t.elapsed().saturating_sub(closure)
                    );
                }
            }
        }
    }
}

/// The tab at `x`. Like Yazi, pick the last tab whose start is at or before
/// `x`, so clicking empty space to the right of the last tab selects it.
fn tab_at(spans: &[(u16, u16)], x: u16) -> Option<usize> {
    spans.iter().rposition(|&(start, _)| x >= start)
}

/// The entry index at a screen position inside the list area. `offset` is the
/// first visible row (as reported by `ListState`), so this stays correct after
/// scrolloff scrolling.
fn list_index_at(area: Rect, offset: usize, len: usize, x: u16, y: u16) -> Option<usize> {
    if area.width == 0
        || area.height == 0
        || x < area.x
        || x >= area.right()
        || y < area.y
        || y >= area.bottom()
    {
        return None;
    }
    let index = offset + (y - area.y) as usize;
    (index < len).then_some(index)
}

/// Compute the list offset that keeps `margin` rows of context above and below
/// the selected item, clamped so the list never scrolls past its end.
fn scrolloff_offset(
    selected: usize,
    offset: usize,
    height: usize,
    len: usize,
    margin: usize,
) -> usize {
    if height == 0 || margin == 0 {
        return offset;
    }
    let margin = margin.min(height.saturating_sub(1) / 2);
    let mut next = offset;
    if selected < offset + margin {
        next = selected.saturating_sub(margin);
    } else if selected + margin >= offset + height {
        next = selected + margin + 1 - height;
    }
    next.min(len.saturating_sub(height))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_dir(tag: &str) -> PathBuf {
        let dir = env::temp_dir().join(format!(
            "nnnyaz-test-{tag}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn file_start_path_uses_parent_directory_and_focus() {
        let dir = tmp_dir("start-file");
        let file = dir.join("picked.txt");
        fs::write(&file, b"hello").unwrap();

        let (cwd, focus) = start_directory_and_focus(file).unwrap();
        assert_eq!(cwd, fs::canonicalize(&dir).unwrap());
        assert_eq!(focus.as_deref(), Some("picked.txt"));

        let (cwd, focus) = start_directory_and_focus(dir.clone()).unwrap();
        assert_eq!(cwd, fs::canonicalize(&dir).unwrap());
        assert_eq!(focus, None);

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn parallel_entry_collection_preserves_order_and_metadata() {
        let dir = tmp_dir("parallel-entries");
        let paths: Vec<(PathBuf, String)> = (0..1200)
            .map(|i| {
                let name = format!("file-{i:04}.txt");
                let path = dir.join(&name);
                fs::write(&path, b"x").unwrap();
                (path, name)
            })
            .collect();
        let entries = entries_for(paths.clone());
        assert_eq!(entries.len(), paths.len());
        for (entry, (path, name)) in entries.iter().zip(&paths) {
            assert_eq!(&entry.name, name);
            assert_eq!(&entry.path, path);
            assert!(!entry.is_dir);
            assert_eq!(entry.size, 1);
        }
        // Entries that vanished before the stat are skipped, as before.
        let missing = dir.join("gone.txt");
        let before = entries_for(vec![(missing.clone(), "gone.txt".into())]);
        assert!(before.is_empty());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn enter_confirms_prompts() {
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        assert!(confirm_yes(&key(KeyCode::Enter)));
        assert!(confirm_yes(&key(KeyCode::Char('\n'))));
        assert!(confirm_yes(&KeyEvent::new(
            KeyCode::Char('j'),
            KeyModifiers::CONTROL
        )));
        assert!(confirm_yes(&key(KeyCode::Char('y'))));
        assert!(!confirm_yes(&key(KeyCode::Char('n'))));
        assert!(!confirm_yes(&key(KeyCode::Esc)));
    }

    #[test]
    fn write_state_file_replaces_content_atomically() {
        let dir = tmp_dir("state-write");
        let path = dir.join("state");
        fs::write(&path, "old").unwrap();
        write_state_file(&path, "new").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "new");
        // The temp file is renamed away, not left behind.
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
    }

    #[test]
    fn small_helpers_keep_their_contracts() {
        let mut history: Vec<String> = (0..20).map(|i| i.to_string()).collect();
        cap_shell_history(&mut history);
        assert_eq!(history.len(), SHELL_HISTORY_MAX);
        assert_eq!(history.first().unwrap(), "4");
        assert_eq!(history.last().unwrap(), "19");

        assert_eq!(nonblank(Some("  ")), None);
        assert_eq!(nonblank(Some(" vi ")), Some(" vi ".to_string()));

        let dir = tmp_dir("copy-recursion");
        assert!(check_copy_recursion(&dir, &dir.join("child")).is_err());
        assert!(check_copy_recursion(&dir, &dir.with_extension("other")).is_ok());
    }

    #[test]
    fn session_file_round_trips() {
        let file = SessionFile {
            version: SESSION_VERSION,
            active: 1,
            tabs: vec![
                SessionTab {
                    cwd: "/tmp".into(),
                    cursor: Some("notes.txt".into()),
                    filter: "note".into(),
                    show_hidden: true,
                    sort: "mtime".into(),
                    sort_reverse: true,
                    linemode: "detail".into(),
                    name: Some("work".into()),
                    selected: vec!["/tmp/a".into(), "/tmp/b".into()],
                    history: vec!["/tmp".into(), "/home".into()],
                    history_pos: 1,
                },
                SessionTab::default(),
            ],
        };
        let text = toml::to_string(&file).unwrap();
        let back: SessionFile = toml::from_str(&text).unwrap();
        assert_eq!(back.version, SESSION_VERSION);
        assert_eq!(back.active, 1);
        assert_eq!(back.tabs.len(), 2);
        assert_eq!(back.tabs[0].cwd, "/tmp");
        assert_eq!(back.tabs[0].cursor.as_deref(), Some("notes.txt"));
        assert_eq!(back.tabs[0].filter, "note");
        assert!(back.tabs[0].show_hidden);
        assert_eq!(back.tabs[0].sort, "mtime");
        assert!(back.tabs[0].sort_reverse);
        assert_eq!(back.tabs[0].linemode, "detail");
        assert_eq!(back.tabs[0].name.as_deref(), Some("work"));
        assert_eq!(back.tabs[0].selected.len(), 2);
        assert_eq!(back.tabs[0].history_pos, 1);
    }

    #[test]
    fn session_names_cannot_escape_the_sessions_dir() {
        assert!(session_path("").is_none());
        assert!(session_path("..").is_none());
        assert!(session_path("../x").is_none());
        assert!(session_path("a/b").is_none());
    }

    #[test]
    fn shell_history_moves_repeats_to_the_end() {
        let mut history = Vec::new();
        push_shell_history(&mut history, "ls");
        push_shell_history(&mut history, "pwd");
        push_shell_history(&mut history, "ls");
        assert_eq!(history, vec!["pwd", "ls"]);
        push_shell_history(&mut history, "");
        assert_eq!(history, vec!["pwd", "ls"]);
    }

    #[test]
    fn shell_history_keeps_the_newest_entries() {
        let mut history = Vec::new();
        for i in 0..20 {
            push_shell_history(&mut history, &format!("cmd{i}"));
        }
        assert_eq!(history.len(), SHELL_HISTORY_MAX);
        assert_eq!(history.first().unwrap(), "cmd4");
        assert_eq!(history.last().unwrap(), "cmd19");
    }

    #[test]
    fn shell_history_steps_wrap_like_nnn() {
        assert_eq!(shell_history_step(0, None, true), None);
        assert_eq!(shell_history_step(3, None, true), Some(2));
        assert_eq!(shell_history_step(3, None, false), Some(0));
        assert_eq!(shell_history_step(3, Some(2), true), Some(1));
        assert_eq!(shell_history_step(3, Some(0), true), Some(2));
        assert_eq!(shell_history_step(3, Some(2), false), Some(0));
        assert_eq!(shell_history_step(3, Some(1), false), Some(2));
    }

    #[test]
    fn internal_editor_prefers_visual_unless_dash_e() {
        assert_eq!(pick_internal_editor(false, Some("vis"), Some("ed")), "vis");
        assert_eq!(pick_internal_editor(true, Some("vis"), Some("ed")), "ed");
        assert_eq!(pick_internal_editor(false, None, Some("ed")), "ed");
        assert_eq!(pick_internal_editor(true, Some("vis"), None), "vi");
        assert_eq!(pick_internal_editor(false, Some("  "), None), "vi");
        assert_eq!(pick_internal_editor(false, None, None), "vi");
    }

    #[test]
    fn locker_prefers_nnn_locker() {
        assert_eq!(locker_command(Some("mylock")), "mylock");
        assert!(!locker_command(Some("  ")).trim().is_empty());
        let default = locker_command(None);
        assert!(["vlock", "lock", "bashlock", "peaclock"].contains(&default.as_str()));
    }

    #[test]
    fn opener_prefers_opener_then_nnn_opener() {
        assert_eq!(opener_command(Some("mine"), Some("nnn")), "mine");
        assert_eq!(opener_command(None, Some("nnn")), "nnn");
        assert_eq!(opener_command(Some("  "), Some("nnn")), "nnn");
        let fallback = opener_command(None, None);
        assert!(fallback == "open" || fallback == "xdg-open");
    }

    #[test]
    fn help_search_matches_keys_and_descriptions() {
        let matches = help_match_indices("zoom");
        assert!(matches.contains(
            &HELP_ROWS
                .iter()
                .position(|(k, _)| *k == "+ / - / 0")
                .unwrap()
        ));
        let matches = help_match_indices("PANE");
        assert!(matches.contains(&HELP_ROWS.iter().position(|(k, _)| *k == "T").unwrap()));
        assert!(help_match_indices("  ").is_empty());
        assert!(help_match_indices("nothing-matches-this").is_empty());
    }

    #[test]
    fn help_search_wraps_between_matches() {
        let matches = [2, 5, 9];
        assert_eq!(help_next_match(&matches, None, true), Some(2));
        assert_eq!(help_next_match(&matches, None, false), Some(9));
        assert_eq!(help_next_match(&matches, Some(2), true), Some(5));
        assert_eq!(help_next_match(&matches, Some(9), true), Some(2));
        assert_eq!(help_next_match(&matches, Some(2), false), Some(9));
        assert_eq!(help_next_match(&[], None, true), None);
    }

    #[test]
    fn help_spans_reverse_every_match() {
        let spans = help_spans("open with open", "open", Style::new());
        let text: String = spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(text, "open with open");
        let reversed: Vec<_> = spans
            .iter()
            .filter(|s| s.style.add_modifier.contains(Modifier::REVERSED))
            .map(|s| s.content.to_string())
            .collect();
        assert_eq!(reversed, vec!["open", "open"]);
    }

    #[test]
    fn confirm_titles_expand_placeholders() {
        assert_eq!(
            confirm_title("Trash {n} selected file{s}?", 1),
            "Trash 1 selected file?"
        );
        assert_eq!(
            confirm_title("Trash {n} selected file{s}?", 3),
            "Trash 3 selected files?"
        );
        assert_eq!(confirm_title("No placeholders", 2), "No placeholders");
    }

    #[test]
    fn title_prefix_tolerates_yazi_colons() {
        assert_eq!(title_prefix("create"), "create: ");
        assert_eq!(title_prefix("Change directory:"), "Change directory: ");
        assert_eq!(title_prefix("  Rename :  "), "Rename: ");
        assert_eq!(title_prefix(""), "");
    }

    #[test]
    fn fuzzy_filter_matches_in_order_and_normalizes_separators() {
        assert!(fuzzy_score("foo_bar.txt", "fbt", false).is_some());
        assert!(fuzzy_score("foo-bar.txt", "f b", false).is_some());
        assert!(fuzzy_score("foobar", "fbr", false).is_some());
        assert!(fuzzy_score("foobar", "fro", false).is_none());
        assert!(fuzzy_score("Foobar", "fb", false).is_some());
        assert!(fuzzy_score("Foobar", "fb", true).is_none());
        assert!(fuzzy_score("Foobar", "Fo", true).is_some());
        // Contiguous, earlier, and word-start matches score better.
        let prefix = fuzzy_score("report.txt", "rep", false).unwrap();
        let scattered = fuzzy_score("r_e_p.txt", "rep", false).unwrap();
        assert!(prefix < scattered);
    }

    #[test]
    fn which_menu_sorts_like_yazi() {
        let item = |k: &str, d: &str| (k.to_string(), d.to_string());
        let mut items = vec![
            item("b", "zebra"),
            item("a10", "apple"),
            item("a2", "Banana"),
        ];

        // `none` keeps the configured order, even with reverse set.
        sort_which_items(&mut items, WhichSortBy::None, false, true, false);
        assert_eq!(
            items.iter().map(|i| i.0.as_str()).collect::<Vec<_>>(),
            ["b", "a10", "a2"]
        );

        // Keys use natural, case-insensitive comparison by default.
        sort_which_items(&mut items, WhichSortBy::Key, false, false, false);
        assert_eq!(
            items.iter().map(|i| i.0.as_str()).collect::<Vec<_>>(),
            ["a2", "a10", "b"]
        );

        sort_which_items(&mut items, WhichSortBy::Key, false, true, false);
        assert_eq!(
            items.iter().map(|i| i.0.as_str()).collect::<Vec<_>>(),
            ["b", "a10", "a2"]
        );

        sort_which_items(&mut items, WhichSortBy::Desc, false, false, false);
        assert_eq!(
            items.iter().map(|i| i.1.as_str()).collect::<Vec<_>>(),
            ["apple", "Banana", "zebra"]
        );

        // Case-sensitive ordering puts uppercase first.
        sort_which_items(&mut items, WhichSortBy::Desc, true, false, false);
        assert_eq!(
            items.iter().map(|i| i.1.as_str()).collect::<Vec<_>>(),
            ["Banana", "apple", "zebra"]
        );

        // Transliteration lets accented descriptions sort under their base letter.
        let mut accented = vec![item("a", "Éclair"), item("b", "Eddy")];
        sort_which_items(&mut accented, WhichSortBy::Desc, false, false, false);
        assert_eq!(accented[0].1, "Eddy");
        sort_which_items(&mut accented, WhichSortBy::Desc, false, false, true);
        assert_eq!(accented[0].1, "Éclair");
    }

    #[test]
    fn natural_sort_honours_case_sensitivity() {
        use std::cmp::Ordering;
        // Numbers compare by value, not as text.
        assert_eq!(natural_cmp("file10", "file2", false), Ordering::Greater);
        assert_eq!(natural_cmp("a2", "A10", false), Ordering::Less);
        // Sensitive: uppercase sorts before lowercase in ASCII.
        assert_eq!(natural_cmp("Apple", "Banana", true), Ordering::Less);
        assert_eq!(natural_cmp("apple", "Banana", true), Ordering::Greater);
        // Insensitive ignores case.
        assert_eq!(natural_cmp("apple", "Banana", false), Ordering::Less);
        assert_eq!(natural_cmp("Apple", "alpha", false), Ordering::Greater);
    }

    #[test]
    fn picker_precedes_directory_entering() {
        let dir = tmp_dir("picker-dir");
        let file = dir.join("file.txt");
        fs::write(&file, b"x").unwrap();

        assert_eq!(
            open_action(true, vec![dir.clone()]),
            OpenAction::Pick,
            "picker mode must pick a hovered directory, not enter it"
        );
        assert_eq!(
            open_action(false, vec![dir.clone()]),
            OpenAction::EnterDirectory(dir.clone())
        );
        assert_eq!(
            open_action(false, vec![dir.clone(), file.clone()]),
            OpenAction::External(vec![dir.clone(), file])
        );
        assert_eq!(open_action(false, Vec::new()), OpenAction::Nothing);
        assert_eq!(open_action(true, Vec::new()), OpenAction::Nothing);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn marks_roundtrip_and_ignore_junk() {
        let text = "a\t/tmp\n# comment\nb\t/home/u\nc\r\n\n";
        let marks = parse_marks(text);
        assert_eq!(marks.get(&'a'), Some(&PathBuf::from("/tmp")));
        assert_eq!(marks.get(&'b'), Some(&PathBuf::from("/home/u")));
        assert_eq!(marks.len(), 2);

        let formatted = format_marks(&marks);
        assert_eq!(parse_marks(&formatted), marks);
    }

    #[test]
    fn parses_nnn_bms_pairs() {
        assert_eq!(
            parse_nnn_bms("d:$HOME/Docs;u:/tmp; bad; x: "),
            vec![('d', "$HOME/Docs".into()), ('u', "/tmp".into())]
        );
        assert!(parse_nnn_bms("").is_empty());
    }

    #[test]
    fn mode_string_matches_ls_style() {
        assert_eq!(mode_string(0o100644), "-rw-r--r--");
        assert_eq!(mode_string(0o040755), "drwxr-xr-x");
        assert_eq!(mode_string(0o120777), "lrwxrwxrwx");
        assert_eq!(mode_string(0o104755), "-rwsr-xr-x");
        assert_eq!(mode_string(0o102755), "-rwxr-sr-x");
        assert_eq!(mode_string(0o041777), "drwxrwxrwt");
        assert_eq!(mode_string(0o104644), "-rwSr--r--");
    }

    #[test]
    fn rename_stem_stops_before_extension() {
        assert_eq!(rename_stem_end("file.txt"), 4);
        assert_eq!(rename_stem_end("archive.tar.gz"), 11);
        assert_eq!(rename_stem_end("README"), 6);
        assert_eq!(rename_stem_end("file."), 5);
        assert_eq!(rename_stem_end(""), 0);
    }

    #[test]
    fn rename_stem_keeps_dotfiles_whole() {
        assert_eq!(rename_stem_end(".bashrc"), 7);
        assert_eq!(rename_stem_end(".."), 2);
        assert_eq!(rename_stem_end("..."), 3);
    }

    #[test]
    fn rename_input_selects_stem_and_keeps_extension() {
        let mut input = Input::rename("notes.txt");
        assert_eq!(input.as_str(), "notes.txt");
        assert_eq!(input.cursor, 5);
        assert_eq!(input.selection(), Some(0..5));
        input.insert('x');
        assert_eq!(input.as_str(), "x.txt");
        assert_eq!(input.cursor, 1);
        assert_eq!(input.selection(), None);
    }

    #[test]
    fn rename_input_selects_whole_dotfile() {
        let input = Input::rename(".bashrc");
        assert_eq!(input.cursor, 7);
        assert_eq!(input.selection(), Some(0..7));
    }

    #[test]
    fn prompt_copy_text_uses_selection_or_whole_buffer() {
        let input = Input::rename("notes.txt");
        assert_eq!(input.copy_text(), "notes");

        let input = Input::new("notes.txt");
        assert_eq!(input.copy_text(), "notes.txt");

        let mut input = Input::rename("notes.txt");
        input.select_all();
        assert_eq!(input.copy_text(), "notes.txt");

        let input = Input::rename(".bashrc");
        assert_eq!(input.copy_text(), ".bashrc");
    }

    #[test]
    fn rename_normal_collapses_stem_selection_to_the_start() {
        let mut input = Input::rename("notes.txt");
        input.begin_normal();
        assert_eq!(input.selection(), None);
        assert_eq!(input.cursor, 0);
    }

    #[test]
    fn rename_normal_word_motions_stop_at_punctuation() {
        let input = Input::new("notes.txt");
        assert_eq!(input.next_word_start_from(0), 5);
        assert_eq!(input.next_word_start_from(5), 6);
        assert_eq!(input.word_end_from(0), 4);
        assert_eq!(input.word_end_from(5), 5);
        assert_eq!(input.prev_word_start_from(6), 5);
        assert_eq!(input.prev_word_start_from(9), 6);
    }

    #[test]
    fn rename_normal_delete_insert_and_replace() {
        let mut input = Input::rename("notes.txt");
        input.begin_normal();
        let removed = input.delete_range(0..5);
        assert_eq!(removed, "notes");
        assert_eq!(input.as_str(), ".txt");
        input.insert_str_at(0, "draft");
        assert_eq!(input.as_str(), "draft.txt");
        input.cursor = 0;
        assert!(input.replace_char_at_cursor('D'));
        assert_eq!(input.as_str(), "Draft.txt");
    }

    #[test]
    fn rename_normal_replace_range_keeps_the_cursor_at_the_end() {
        let mut input = Input::rename("notes.txt");
        input.begin_normal();
        input.replace_range(0..5, "draft");
        assert_eq!(input.as_str(), "draft.txt");
        assert_eq!(input.cursor, 5);
        assert_eq!(input.selection(), None);
    }

    #[test]
    fn bulk_rename_plan_validates_names() {
        let dir = tmp_dir("bulk-plan");
        let a = dir.join("a.txt");
        let b = dir.join("b.txt");
        let c = dir.join("c.txt");
        for path in [&a, &b, &c] {
            fs::write(path, b"x").unwrap();
        }
        let sources = vec![a.clone(), b.clone()];

        assert!(bulk_rename_plan(&sources, &["a.txt".into()]).is_err());
        assert!(bulk_rename_plan(&sources, &["".into(), "b.txt".into()]).is_err());
        assert!(bulk_rename_plan(&sources, &["x".into(), "x".into()]).is_err());
        assert!(bulk_rename_plan(&sources, &["sub/x".into(), "b.txt".into()]).is_err());
        assert!(bulk_rename_plan(&sources, &["c.txt".into(), "b.txt".into()]).is_err());
        assert!(
            bulk_rename_plan(&sources, &["a.txt".into(), "b.txt".into()])
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            bulk_rename_plan(&sources, &["b.txt".into(), "a.txt".into()])
                .unwrap()
                .len(),
            2
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn bulk_rename_applies_swaps_through_temporaries() {
        let dir = tmp_dir("bulk-apply");
        let a = dir.join("a");
        let b = dir.join("b");
        fs::write(&a, b"A").unwrap();
        fs::write(&b, b"B").unwrap();
        let plan = bulk_rename_plan(&[a.clone(), b.clone()], &["b".into(), "a".into()]).unwrap();
        apply_bulk_rename(&plan).unwrap();

        assert_eq!(fs::read_to_string(&a).unwrap(), "B");
        assert_eq!(fs::read_to_string(&b).unwrap(), "A");
        assert!(fs::read_dir(&dir).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".nnnyaz-rename-")
        }));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn background_shell_task_captures_output_and_failure() {
        let dir = tmp_dir("shell-task");
        let state = Arc::new(Mutex::new(TaskState {
            status: TaskStatus::Running,
            progress: TaskProgress::default(),
            undo: None,
        }));
        let cancel = Arc::new(AtomicBool::new(false));
        let result = run_shell_task(
            "printf 'hello\\n' && printf 'oops\\n' >&2 && exit 3".into(),
            dir.clone(),
            &state,
            &cancel,
        );
        assert!(result.is_err());
        let state = state.lock().unwrap();
        assert!(state.progress.output.iter().any(|line| line == "hello"));
        assert!(state.progress.output.iter().any(|line| line == "oops"));
        assert_eq!(state.progress.done, 1);
        drop(state);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn octal_mode_accepts_permissions_field_values() {
        assert_eq!(octal_mode("0755"), Some(0o755));
        assert_eq!(octal_mode(" 640 "), Some(0o640));
        assert_eq!(octal_mode("0o7777"), Some(0o7777));
        assert_eq!(octal_mode(""), None);
        assert_eq!(octal_mode("0888"), None);
        assert_eq!(octal_mode("10000"), None);
    }

    #[test]
    fn undo_move_keeps_a_partial_record_when_destination_exists() {
        let dir = tmp_dir("undo-move");
        let old = dir.join("old.txt");
        let new = dir.join("new.txt");
        fs::write(&old, b"moved").unwrap();
        fs::rename(&old, &new).unwrap();
        fs::write(&old, b"created since the move").unwrap();

        let state = Arc::new(Mutex::new(TaskState {
            status: TaskStatus::Running,
            progress: TaskProgress::default(),
            undo: None,
        }));
        let cancel = Arc::new(AtomicBool::new(false));
        run_task(
            TaskOp::Undo {
                record: UndoRecord::Move {
                    pairs: vec![(new.clone(), old.clone())],
                },
            },
            &state,
            &cancel,
        );

        assert_eq!(fs::read_to_string(&old).unwrap(), "created since the move");
        assert!(new.is_file());
        assert!(matches!(
            state.lock().unwrap().undo,
            Some(UndoRecord::Move { .. })
        ));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn copy_records_undo_and_undo_removes_the_copy() {
        let dir = tmp_dir("undo-copy");
        let src = dir.join("source.txt");
        let dst = dir.join("copy.txt");
        fs::write(&src, b"data").unwrap();
        let state = Arc::new(Mutex::new(TaskState {
            status: TaskStatus::Running,
            progress: TaskProgress::default(),
            undo: None,
        }));
        let cancel = Arc::new(AtomicBool::new(false));
        run_task(
            TaskOp::Paste {
                pairs: vec![(src.clone(), dst.clone())],
                cut: false,
                record_undo: true,
            },
            &state,
            &cancel,
        );
        assert!(dst.is_file());
        let record = state.lock().unwrap().undo.clone().unwrap();

        let undo_state = Arc::new(Mutex::new(TaskState {
            status: TaskStatus::Running,
            progress: TaskProgress::default(),
            undo: None,
        }));
        run_task(TaskOp::Undo { record }, &undo_state, &cancel);
        assert!(!dst.exists());
        assert!(src.is_file());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn links_record_undo_and_undo_removes_only_the_link() {
        let dir = tmp_dir("undo-links");
        let src = dir.join("source.txt");
        let link = dir.join("link.txt");
        let hard = dir.join("hard.txt");
        fs::write(&src, b"data").unwrap();
        let cancel = Arc::new(AtomicBool::new(false));

        let link_state = Arc::new(Mutex::new(TaskState {
            status: TaskStatus::Running,
            progress: TaskProgress::default(),
            undo: None,
        }));
        run_task(
            TaskOp::Link {
                pairs: vec![(src.clone(), link.clone())],
                relative: false,
            },
            &link_state,
            &cancel,
        );
        let record = link_state.lock().unwrap().undo.clone().unwrap();
        let undo_state = Arc::new(Mutex::new(TaskState {
            status: TaskStatus::Running,
            progress: TaskProgress::default(),
            undo: None,
        }));
        run_task(TaskOp::Undo { record }, &undo_state, &cancel);
        assert!(fs::symlink_metadata(&link).is_err());

        let hard_state = Arc::new(Mutex::new(TaskState {
            status: TaskStatus::Running,
            progress: TaskProgress::default(),
            undo: None,
        }));
        run_task(
            TaskOp::Hardlink {
                pairs: vec![(src.clone(), hard.clone())],
            },
            &hard_state,
            &cancel,
        );
        let record = hard_state.lock().unwrap().undo.clone().unwrap();
        let undo_state = Arc::new(Mutex::new(TaskState {
            status: TaskStatus::Running,
            progress: TaskProgress::default(),
            undo: None,
        }));
        run_task(TaskOp::Undo { record }, &undo_state, &cancel);
        assert!(!hard.exists());
        assert_eq!(fs::read_to_string(&src).unwrap(), "data");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn input_editing_respects_char_boundaries() {
        let mut input = Input::new("héllo");
        assert_eq!(input.cursor, 6);
        input.backspace();
        assert_eq!(input.as_str(), "héll");
        input.move_home();
        input.delete();
        assert_eq!(input.as_str(), "éll");
        assert_eq!(input.cursor, 0);
        input.insert('x');
        assert_eq!(input.as_str(), "xéll");
    }

    #[test]
    fn input_selection_edits_and_collapses() {
        let mut input = Input::new("abc.def");
        input.select_all();
        assert_eq!(input.selection(), Some(0..7));
        input.insert('z');
        assert_eq!(input.as_str(), "z");
        assert_eq!(input.cursor, 1);
        assert_eq!(input.selection(), None);

        let mut input = Input::new("abc.def");
        input.move_end();
        for _ in 0..3 {
            input.select_left();
        }
        assert_eq!(input.selection(), Some(4..7));
        input.backspace();
        assert_eq!(input.as_str(), "abc.");
        assert_eq!(input.cursor, 4);

        let mut input = Input::new("abc");
        input.select_left();
        input.select_home();
        assert_eq!(input.selection(), Some(0..3));
        input.move_right();
        assert_eq!(input.cursor, 3);
        assert_eq!(input.selection(), None);
    }

    #[test]
    fn input_kill_and_word_delete() {
        let mut input = Input::new("alpha beta ");
        input.move_end();
        input.delete_word();
        assert_eq!(input.as_str(), "alpha ");
        input.insert('g');
        assert_eq!(input.as_str(), "alpha g");
        input.kill_to_start();
        assert_eq!(input.as_str(), "");
        assert_eq!(input.cursor, 0);

        let mut input = Input::new("one two three");
        input.move_home();
        input.kill_to_end();
        assert_eq!(input.as_str(), "");

        let mut input = Input::new("one two");
        input.move_end();
        input.kill_to_end();
        assert_eq!(input.as_str(), "one two");
    }

    #[test]
    fn input_undo_restores_text_cursor_and_selection() {
        let mut input = Input::rename("notes.txt");
        input.insert('x');
        input.insert('y');
        assert_eq!(input.as_str(), "xy.txt");
        input.undo();
        assert_eq!(input.as_str(), "notes.txt");
        assert_eq!(input.selection(), Some(0..5));
        assert_eq!(input.cursor, 5);
        input.undo();
        assert_eq!(input.as_str(), "notes.txt");
    }

    #[test]
    fn input_undo_groups_typing_until_movement() {
        let mut input = Input::new("");
        input.insert('a');
        input.insert('b');
        input.move_left();
        input.insert('X');
        assert_eq!(input.as_str(), "aXb");
        input.undo();
        assert_eq!(input.as_str(), "ab");
        assert_eq!(input.cursor, 1);
        input.undo();
        assert_eq!(input.as_str(), "");
        assert_eq!(input.cursor, 0);
    }

    #[test]
    fn input_undo_covers_deletes_and_kills() {
        let mut input = Input::new("alpha beta");
        input.backspace();
        assert_eq!(input.as_str(), "alpha bet");
        input.undo();
        assert_eq!(input.as_str(), "alpha beta");

        input.move_home();
        input.kill_to_end();
        assert_eq!(input.as_str(), "");
        input.undo();
        assert_eq!(input.as_str(), "alpha beta");
        assert_eq!(input.cursor, 0);

        input.move_end();
        input.delete_word();
        assert_eq!(input.as_str(), "alpha ");
        input.undo();
        assert_eq!(input.as_str(), "alpha beta");
        assert_eq!(input.cursor, 10);
    }

    #[test]
    fn input_noop_edits_do_not_fill_undo() {
        let mut input = Input::new("abc");
        input.delete();
        input.move_home();
        input.backspace();
        assert!(input.undo.is_empty());
        input.undo();
        assert_eq!(input.as_str(), "abc");
        assert_eq!(input.cursor, 0);
    }

    #[test]
    fn input_shift_selection_extend_and_collapse() {
        let mut input = Input::new("notes.txt");
        input.move_home();
        input.select_right();
        input.select_right();
        assert_eq!(input.selection(), Some(0..2));
        input.select_left();
        assert_eq!(input.selection(), Some(0..1));
        input.select_left();
        assert_eq!(input.selection(), None);
    }

    #[test]
    fn ctrl_shift_letters_select_with_or_without_modifier() {
        // Some terminals send Ctrl+Shift+L as uppercase 'L' without SHIFT.
        let mut input = Input::new("notes.txt");
        input.move_home();
        apply_ctrl_edit(&mut input, 'L', false);
        assert_eq!(input.selection(), Some(0..1));
        apply_ctrl_edit(&mut input, 'l', true);
        assert_eq!(input.selection(), Some(0..2));
        apply_ctrl_edit(&mut input, 'H', false);
        assert_eq!(input.selection(), Some(0..1));
        apply_ctrl_edit(&mut input, 'h', false);
        assert_eq!(input.cursor, 0);
        assert_eq!(input.selection(), None);
    }

    #[test]
    fn ctrl_edit_reports_when_help_query_needs_sync() {
        let mut input = Input::new("alpha beta");
        assert!(apply_ctrl_edit(&mut input, 'w', false));
        assert_eq!(input.as_str(), "alpha ");
        assert!(!apply_ctrl_edit(&mut input, 'a', false));
        assert_eq!(input.cursor, 0);
        assert!(!apply_ctrl_edit(&mut input, 's', true));
        assert_eq!(input.selection(), Some(0..6));
        assert!(apply_ctrl_edit(&mut input, 'u', false));
        assert_eq!(input.as_str(), "");
    }

    #[test]
    fn ctrl_a_moves_home_and_shift_s_selects_all() {
        let mut input = Input::new("notes.txt");
        apply_ctrl_edit(&mut input, 'a', false);
        assert_eq!(input.cursor, 0);
        assert_eq!(input.selection(), None);
        // Uppercase without SHIFT still counts as Shift+S.
        apply_ctrl_edit(&mut input, 'S', false);
        assert_eq!(input.selection(), Some(0..9));
        assert_eq!(input.cursor, 9);
        apply_ctrl_edit(&mut input, 'e', false);
        assert_eq!(input.selection(), None);
        assert_eq!(input.cursor, 9);
        // Ctrl+Shift+A works where the terminal passes it through.
        apply_ctrl_edit(&mut input, 'A', false);
        assert_eq!(input.selection(), Some(0..9));
    }

    #[test]
    fn format_mtime_uses_supplied_offset() {
        let epoch = Some(SystemTime::UNIX_EPOCH);
        assert_eq!(
            format_mtime(epoch, time::UtcOffset::UTC),
            "1970-01-01 00:00"
        );
        let mst = time::UtcOffset::from_hms(-7, 0, 0).unwrap();
        assert_eq!(format_mtime(epoch, mst), "1969-12-31 17:00");
        assert_eq!(format_mtime(None, mst), "-");
    }

    #[test]
    fn extension_label_matches_nnn() {
        let dir = tmp_dir("extlabel");
        let file = dir.join("a.tar.gz");
        fs::write(&file, b"x").unwrap();
        let entry = entry_for(file.clone(), "a.tar.gz".into()).unwrap();
        let md = fs::symlink_metadata(&file).unwrap();
        assert_eq!(extension_label(&entry, Some(&md)), ".gz");

        let plain = dir.join("plain.");
        fs::write(&plain, b"x").unwrap();
        let entry = entry_for(plain.clone(), "plain.".into()).unwrap();
        let md = fs::symlink_metadata(&plain).unwrap();
        assert_eq!(extension_label(&entry, Some(&md)), "");

        let link = dir.join("link.sh");
        std::os::unix::fs::symlink("a.tar.gz", &link).unwrap();
        let entry = entry_for(link.clone(), "link.sh".into()).unwrap();
        let md = fs::symlink_metadata(&link).unwrap();
        assert_eq!(extension_label(&entry, Some(&md)), "->a.tar.gz");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn percent_path_round_trip() {
        for path in [
            Path::new("/tmp/plain.txt"),
            Path::new("/tmp/with space/and#hash"),
            Path::new("/tmp/unicode-λ/文件"),
            Path::new("/tmp/percent%25"),
        ] {
            let encoded = percent_encode_path(path);
            assert_eq!(percent_decode_path(&encoded), path);
        }
        assert_eq!(percent_encode_path(Path::new("/a b")), "/a%20b");
        assert_eq!(percent_decode_path("/a%20b"), Path::new("/a b"));
    }

    #[test]
    fn parse_trashinfo_reads_path_and_date() {
        let dir = tmp_dir("trashinfo");
        let info = dir.join("notes.txt.trashinfo");
        fs::write(
            &info,
            "[Trash Info]\nPath=/home/user/My%20Notes/notes.txt\nDeletionDate=2024-01-02T03:04:05\n",
        )
        .unwrap();
        let parsed = parse_trashinfo(&info).unwrap();
        assert_eq!(parsed.name, "notes.txt");
        assert_eq!(parsed.original, Path::new("/home/user/My Notes/notes.txt"));
        assert_eq!(parsed.date, "2024-01-02T03:04:05");
        assert!(parse_trashinfo(&dir.join("missing.trashinfo")).is_none());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn task_percent_clamps_and_handles_empty() {
        let empty = TaskProgress::default();
        assert_eq!(task_percent(&empty), 0);

        let done_only = TaskProgress {
            done: 3,
            ..Default::default()
        };
        assert_eq!(task_percent(&done_only), 100);

        let half = TaskProgress {
            total: 4,
            done: 2,
            ..Default::default()
        };
        assert_eq!(task_percent(&half), 50);

        let over = TaskProgress {
            total: 4,
            done: 9,
            ..Default::default()
        };
        assert_eq!(task_percent(&over), 100);
    }

    #[test]
    fn count_tree_walks_directories() {
        let dir = tmp_dir("count");
        fs::write(dir.join("a"), b"a").unwrap();
        fs::create_dir_all(dir.join("sub/deep")).unwrap();
        fs::write(dir.join("sub/b"), b"b").unwrap();
        fs::write(dir.join("sub/deep/c"), b"c").unwrap();

        // dir + a + sub + b + deep + c
        assert_eq!(count_tree(std::slice::from_ref(&dir)), 6);
        assert_eq!(count_tree(&[dir.join("a")]), 1);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn scrolloff_keeps_context_around_cursor() {
        // 20 rows, margin 5: the cursor stays at least five rows from the edge.
        assert_eq!(scrolloff_offset(14, 0, 20, 100, 5), 0);
        assert_eq!(scrolloff_offset(15, 0, 20, 100, 5), 1);
        assert_eq!(scrolloff_offset(16, 0, 20, 100, 5), 2);
        // Scrolling up keeps the cursor five rows below the top.
        assert_eq!(scrolloff_offset(14, 10, 20, 100, 5), 9);
        assert_eq!(scrolloff_offset(3, 10, 20, 100, 5), 0);
        // The list never scrolls past its end.
        assert_eq!(scrolloff_offset(99, 80, 20, 100, 5), 80);
        assert_eq!(scrolloff_offset(98, 0, 20, 100, 5), 80);
        // A short list cannot scroll.
        assert_eq!(scrolloff_offset(4, 0, 20, 10, 5), 0);
        // Margin is capped at half the height and 0 disables it.
        assert_eq!(scrolloff_offset(4, 0, 6, 100, 5), 1);
        assert_eq!(scrolloff_offset(10, 0, 20, 100, 0), 0);
    }

    #[test]
    fn mouse_hit_testing() {
        let area = Rect::new(0, 1, 32, 10);
        assert_eq!(list_index_at(area, 0, 5, 2, 1), Some(0));
        assert_eq!(list_index_at(area, 0, 5, 2, 5), Some(4));
        // Below the last entry or outside the pane.
        assert_eq!(list_index_at(area, 0, 5, 2, 6), None);
        assert_eq!(list_index_at(area, 0, 5, 2, 0), None);
        assert_eq!(list_index_at(area, 0, 5, 32, 2), None);
        // The visible offset is added to the clicked row.
        assert_eq!(list_index_at(area, 3, 10, 2, 2), Some(4));
        assert_eq!(list_index_at(area, 3, 10, 2, 9), None);
        // An empty pane never hits.
        assert_eq!(list_index_at(Rect::default(), 0, 5, 0, 0), None);

        let tabs = [(0, 13), (13, 26), (26, 39)];
        assert_eq!(tab_at(&tabs, 0), Some(0));
        assert_eq!(tab_at(&tabs, 12), Some(0));
        assert_eq!(tab_at(&tabs, 13), Some(1));
        assert_eq!(tab_at(&tabs, 38), Some(2));
        // Empty space right of the last tab selects it, as in Yazi.
        assert_eq!(tab_at(&tabs, 100), Some(2));
        assert_eq!(tab_at(&[], 0), None);
    }

    #[test]
    fn mouse_flags_match_event_kinds() {
        assert_eq!(
            App::mouse_flag(MouseEventKind::Down(MouseButton::Left)),
            MOUSE_CLICK
        );
        assert_eq!(
            App::mouse_flag(MouseEventKind::Up(MouseButton::Right)),
            MOUSE_CLICK
        );
        assert_eq!(App::mouse_flag(MouseEventKind::ScrollDown), MOUSE_SCROLL);
        assert_eq!(App::mouse_flag(MouseEventKind::ScrollUp), MOUSE_SCROLL);
        assert_eq!(App::mouse_flag(MouseEventKind::ScrollLeft), MOUSE_TOUCH);
        assert_eq!(App::mouse_flag(MouseEventKind::ScrollRight), MOUSE_TOUCH);
        assert_eq!(App::mouse_flag(MouseEventKind::Moved), MOUSE_MOVE);
        assert_eq!(
            App::mouse_flag(MouseEventKind::Drag(MouseButton::Left)),
            MOUSE_DRAG
        );
    }

    #[test]
    fn cli_parses_path_and_cwd_file() {
        let args = |list: &[&str]| list.iter().map(OsString::from).collect::<Vec<_>>();

        assert_eq!(parse_cli(args(&[])).unwrap(), Cli::default());
        assert_eq!(
            parse_cli(args(&["--cwd-file", "/tmp/cwd", "/tmp/start"])).unwrap(),
            Cli {
                path: Some(PathBuf::from("/tmp/start")),
                cwd_file: Some(PathBuf::from("/tmp/cwd")),
                ..Cli::default()
            }
        );
        assert_eq!(
            parse_cli(args(&["--cwd-file=/tmp/cwd"])).unwrap(),
            Cli {
                cwd_file: Some(PathBuf::from("/tmp/cwd")),
                ..Cli::default()
            }
        );
        assert_eq!(
            parse_cli(args(&["--", "-weird-dir"])).unwrap(),
            Cli {
                path: Some(PathBuf::from("-weird-dir")),
                ..Cli::default()
            }
        );
        assert!(parse_cli(args(&["--cwd-file"])).is_err());
        assert!(parse_cli(args(&["--cwd-file="])).is_err());
        assert!(parse_cli(args(&["--nope"])).is_err());
        assert!(parse_cli(args(&["one", "two"])).is_err());
    }

    #[test]
    fn cli_parses_help_and_version() {
        let args = |list: &[&str]| list.iter().map(OsString::from).collect::<Vec<_>>();

        assert!(parse_cli(args(&["--help"])).unwrap().help);
        assert!(parse_cli(args(&["-h"])).unwrap().help);
        assert!(parse_cli(args(&["--update"])).unwrap().update);
        assert!(!parse_cli(args(&["--version"])).unwrap().update);
        assert!(parse_cli(args(&["--version"])).unwrap().version);
        assert!(parse_cli(args(&["-V"])).unwrap().version);
        // Help and version win over a starting path without being one.
        let cli = parse_cli(args(&["--help", "/tmp/start"])).unwrap();
        assert!(cli.help);
        assert_eq!(cli.path, Some(PathBuf::from("/tmp/start")));
    }

    #[test]
    fn cli_parses_nnn_startup_overrides() {
        let args = |list: &[&str]| list.iter().map(OsString::from).collect::<Vec<_>>();

        assert!(parse_cli(args(&["-H"])).unwrap().show_hidden);
        assert!(parse_cli(args(&["--hidden"])).unwrap().show_hidden);
        assert!(parse_cli(args(&["-i"])).unwrap().show_file_info);
        assert!(parse_cli(args(&["--file-info"])).unwrap().show_file_info);
        assert!(parse_cli(args(&["-d"])).unwrap().detail);
        assert!(parse_cli(args(&["--detail"])).unwrap().detail);
        assert!(parse_cli(args(&["-U"])).unwrap().show_owner);
        assert!(parse_cli(args(&["--owner"])).unwrap().show_owner);
        assert!(parse_cli(args(&["-J"])).unwrap().no_auto_advance);
        assert!(
            parse_cli(args(&["--no-auto-advance"]))
                .unwrap()
                .no_auto_advance
        );
        assert_eq!(
            parse_cli(args(&["-b", "d"])).unwrap().bookmark.as_deref(),
            Some("d")
        );
        assert_eq!(
            parse_cli(args(&["-bd"])).unwrap().bookmark.as_deref(),
            Some("d")
        );
        assert_eq!(
            parse_cli(args(&["--bookmark", "docs"]))
                .unwrap()
                .bookmark
                .as_deref(),
            Some("docs")
        );
        assert_eq!(
            parse_cli(args(&["--bookmark=docs"]))
                .unwrap()
                .bookmark
                .as_deref(),
            Some("docs")
        );
        assert!(parse_cli(args(&["-b"])).is_err());
        assert!(parse_cli(args(&["--bookmark="])).is_err());
        assert!(parse_cli(args(&["-Q"])).unwrap().no_confirm_quit);
        assert!(
            parse_cli(args(&["--no-confirm-quit"]))
                .unwrap()
                .no_confirm_quit
        );
        assert!(parse_cli(args(&["-o"])).unwrap().open_on_enter_only);
        assert!(
            parse_cli(args(&["--open-on-enter"]))
                .unwrap()
                .open_on_enter_only
        );
        assert!(parse_cli(args(&["-n"])).unwrap().type_to_nav);
        assert!(parse_cli(args(&["--type-to-nav"])).unwrap().type_to_nav);
        assert!(parse_cli(args(&["-A"])).unwrap().no_autoenter);
        assert!(parse_cli(args(&["--no-autoenter"])).unwrap().no_autoenter);
        assert!(parse_cli(args(&["-g"])).unwrap().regex_filter);
        assert!(parse_cli(args(&["--regex"])).unwrap().regex_filter);
        assert!(parse_cli(args(&["-z"])).unwrap().fuzzy_filter);
        assert!(parse_cli(args(&["--fuzzy"])).unwrap().fuzzy_filter);
        assert!(parse_cli(args(&["-g", "-z"])).is_err());
        assert!(parse_cli(args(&["-e"])).unwrap().editor_text);
        assert!(parse_cli(args(&["--editor"])).unwrap().editor_text);
        assert!(parse_cli(args(&["-E"])).unwrap().internal_editor);
        assert!(
            parse_cli(args(&["--internal-editor"]))
                .unwrap()
                .internal_editor
        );
        assert!(parse_cli(args(&["-c"])).unwrap().cli_opener);
        assert!(parse_cli(args(&["--cli-opener"])).unwrap().cli_opener);
        assert!(parse_cli(args(&["-f"])).unwrap().history);
        assert!(parse_cli(args(&["--history"])).unwrap().history);
        assert!(parse_cli(args(&["-K"])).unwrap().key_collisions);
        assert!(
            parse_cli(args(&["--key-collisions"]))
                .unwrap()
                .key_collisions
        );
        assert!(parse_cli(args(&["-u"])).is_ok());
        assert!(parse_cli(args(&["--use-selection"])).is_ok());
        assert!(parse_cli(args(&["-R"])).is_ok());
        assert!(parse_cli(args(&["--no-rollover"])).is_ok());
        assert_eq!(
            parse_cli(args(&["-s", "work"])).unwrap().session.as_deref(),
            Some("work")
        );
        assert_eq!(
            parse_cli(args(&["-swork"])).unwrap().session.as_deref(),
            Some("work")
        );
        assert_eq!(
            parse_cli(args(&["--session=work"]))
                .unwrap()
                .session
                .as_deref(),
            Some("work")
        );
        assert!(parse_cli(args(&["-s"])).is_err());
        assert!(parse_cli(args(&["--session="])).is_err());
        assert!(parse_cli(args(&["-S"])).unwrap().persistent_session);
        assert!(
            parse_cli(args(&["--persistent-session"]))
                .unwrap()
                .persistent_session
        );
        assert_eq!(
            parse_cli(args(&["-T", "e"])).unwrap().sort,
            Some((Sort::Extension, false))
        );
        assert_eq!(
            parse_cli(args(&["-TE"])).unwrap().sort,
            Some((Sort::Extension, true))
        );
        assert_eq!(
            parse_cli(args(&["--sort=t"])).unwrap().sort,
            Some((Sort::Time, false))
        );
        assert_eq!(
            parse_cli(args(&["--sort", "V"])).unwrap().sort,
            Some((Sort::Natural, true))
        );
        assert_eq!(
            parse_cli(args(&["-T", "d"])).unwrap().sort,
            Some((Sort::Size, false))
        );
        assert!(parse_cli(args(&["-T"])).is_err());
        assert!(parse_cli(args(&["-Tz"])).is_err());
        assert!(parse_cli(args(&["-Tr"])).is_err());

        assert_eq!(parse_cli(args(&["-l", "3"])).unwrap().scroll_lines, Some(3));
        assert_eq!(parse_cli(args(&["-l3"])).unwrap().scroll_lines, Some(3));
        assert_eq!(
            parse_cli(args(&["--scroll=5"])).unwrap().scroll_lines,
            Some(5)
        );
        assert!(parse_cli(args(&["-l"])).is_err());
        assert_eq!(parse_cli(args(&["-t", "30"])).unwrap().lock_after, Some(30));
        assert_eq!(parse_cli(args(&["-t30"])).unwrap().lock_after, Some(30));
        assert_eq!(
            parse_cli(args(&["--lock-after", "30"])).unwrap().lock_after,
            Some(30)
        );
        assert_eq!(
            parse_cli(args(&["--lock-after=30"])).unwrap().lock_after,
            Some(30)
        );
        assert_eq!(parse_cli(args(&["-t", "0"])).unwrap().lock_after, None);
        assert!(parse_cli(args(&["-t"])).is_err());
        assert!(parse_cli(args(&["-t", "soon"])).is_err());
        assert!(parse_cli(args(&["-l", "-1"])).is_err());
    }

    #[test]
    fn cli_parses_picker_options() {
        let args = |list: &[&str]| list.iter().map(OsString::from).collect::<Vec<_>>();
        let expected = |path: Option<&str>, null: bool| Cli {
            chooser_file: path.map(PathBuf::from),
            chooser_null: null,
            ..Cli::default()
        };

        assert_eq!(
            parse_cli(args(&["--chooser-file", "/tmp/pick"])).unwrap(),
            expected(Some("/tmp/pick"), false)
        );
        assert_eq!(
            parse_cli(args(&["--chooser-file=/tmp/pick"])).unwrap(),
            expected(Some("/tmp/pick"), false)
        );
        assert_eq!(
            parse_cli(args(&["-p", "/tmp/pick"])).unwrap(),
            expected(Some("/tmp/pick"), false)
        );
        assert_eq!(
            parse_cli(args(&["-p/tmp/pick"])).unwrap(),
            expected(Some("/tmp/pick"), false)
        );
        assert_eq!(
            parse_cli(args(&["-p", "-", "-0"])).unwrap(),
            expected(Some("-"), true)
        );
        assert!(parse_cli(args(&["--chooser-file"])).is_err());
        assert!(parse_cli(args(&["--chooser-file="])).is_err());
        assert!(parse_cli(args(&["--chooser-file", ""])).is_err());
        assert!(parse_cli(args(&["-p"])).is_err());
        assert!(parse_cli(args(&["-p", ""])).is_err());
    }

    #[test]
    fn chooser_bytes_uses_the_requested_separator() {
        let paths = vec![PathBuf::from("/tmp/a"), PathBuf::from("/tmp/b c")];
        assert_eq!(chooser_bytes(&paths, false), b"/tmp/a\n/tmp/b c");
        assert_eq!(chooser_bytes(&paths, true), b"/tmp/a\0/tmp/b c");
        assert_eq!(chooser_bytes(&[], false), b"");
        assert_eq!(chooser_bytes(&[PathBuf::from("/tmp/a")], false), b"/tmp/a");
    }

    #[test]
    fn cwd_file_gets_the_current_directory() {
        let path = std::env::temp_dir().join(format!(
            "nnnyaz-cwd-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        write_cwd_file(&path, Path::new("/tmp/some dir"));
        assert_eq!(fs::read_to_string(&path).unwrap(), "/tmp/some dir\n");
        let _ = fs::remove_file(path);
    }
}
