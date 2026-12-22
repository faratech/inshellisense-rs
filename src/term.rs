//! Headless VT tracking + command manager.
//!
//! We feed the (OSC-6973-stripped) PTY output into a vt100 parser so bash +
//! readline can edit their virtual screen line. Combined with prompt-start /
//! prompt-end markers from the shell integration script we can at any moment
//! answer: "what has the user typed on the current command line?".

use crate::ansi::IsEvent;
use std::cell::Cell;

thread_local! {
    /// Set while the terminal emulator runs. Its panics are caught, so the
    /// session's panic hook must not take the terminal out of raw mode.
    static EMULATING: Cell<bool> = const { Cell::new(false) };
}

/// Is a panic on this thread one the tracker is about to catch?
pub fn emulating() -> bool {
    EMULATING.get()
}

/// Longest typeahead kept for telling it apart from prompt text.
const MAX_TYPEAHEAD: usize = 1024;
/// Blanks that separate the command from a right-hand prompt.
const RIGHT_PROMPT_GAP: usize = 4;

pub struct TermTracker {
    parser: vt100::Parser,
    rows: u16,
    cols: u16,
    cwd: String,
    state: CmdState,
    /// Where the last fed byte left the escape-sequence grammar.
    sequence: Sequence,
    /// ConPTY can deliver prompt markers before the paint they belong to. On
    /// a Unix PTY the byte order is exact, so PromptEnd is always the anchor.
    markers_before_paint: bool,
    /// Deferred PromptEnd: ConPTY sends OSC markers in a separate
    /// chunk before the screen-painting bytes, so the cursor is at
    /// (0,0) when PE fires. This flag defers anchor-setting until
    /// after the next batch of bytes updates the vt100 screen.
    pending_prompt_end: bool,
    terminal_app_active: bool,
    saw_prompt_marker: bool,
    /// Whether prompt paint bytes arrived between PromptStart and
    /// PromptEnd. If they did, the cursor at PromptEnd is already the
    /// post-prompt position and must be snapshotted then; deferring to
    /// the next chunk anchors after typeahead echo (#102).
    saw_prompt_paint: bool,
    /// Text sent to the shell since the last submitted line.
    typeahead: Vec<char>,
    /// The command as it stood when the cursor last left its line: what a
    /// continuation prompt continues.
    submitted: String,
    /// `INSH_DUMP_BYTES` debug transcript, opened once at startup.
    byte_dump: Option<std::fs::File>,
}

/// The escape-sequence state the emulator is in between two bytes.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
enum Sequence {
    #[default]
    Ground,
    Escape,
    /// A control sequence, with the value of its first parameter so far.
    Control {
        param: u32,
        more: bool,
    },
    /// OSC, DCS and the like, up to BEL or an escape.
    Text,
}

/// The start of the command: where the prompt ended.
#[derive(Debug, Clone)]
struct Anchor {
    row: u16,
    col: u16,
    /// First row of the logical line `row` is on. A wrapped prompt can start
    /// this line before the anchor.
    line_start: u16,
    /// Text left of the anchor on its row, as last seen.
    prompt: String,
    /// The whole anchor row, as last seen.
    line: String,
    /// The cursor is on some other line, so there is no command to complete.
    away: bool,
    /// Column and text of a right-hand prompt on the anchor row.
    right_prompt: Option<(u16, String)>,
}

#[derive(Debug, Clone, Default)]
pub struct CmdState {
    /// First visible row occupied by the entire prompt, including preceding
    /// lines of a multiline prompt. Popup rows must stay outside this region.
    prompt_start_row: Option<u16>,
    /// `None` before the first prompt is observed. Screen-relative, so it
    /// moves whenever the screen scrolls (see `scrolled`).
    anchor: Option<Anchor>,
    command_last_row: u16,
    /// True between PromptStart and PromptEnd.
    in_prompt: bool,
    /// Earlier lines of a command that is being continued.
    continued: String,
    /// `continued` and the part of `command` before the cursor.
    before_cursor: String,
    /// Is the cursor inside the command, rather than above it?
    cursor_in_command: bool,
    /// First column of a right-hand prompt after the cursor.
    right_prompt_col: Option<u16>,
    /// Last snapshot of the *whole* command line, not just the part before
    /// the cursor.
    pub command: String,
    /// How many characters of `command` sit before the cursor. Equal to
    /// `command.chars().count()` exactly when the cursor is at end-of-line.
    pub cursor_offset: usize,
    pub cursor_row: u16,
    pub cursor_col: u16,
}

impl TermTracker {
    pub fn new(rows: u16, cols: u16) -> Self {
        Self {
            parser: vt100::Parser::new(rows, cols, 0),
            rows,
            cols,
            cwd: String::new(),
            state: CmdState::default(),
            sequence: Sequence::default(),
            markers_before_paint: cfg!(windows),
            pending_prompt_end: false,
            terminal_app_active: false,
            saw_prompt_marker: false,
            saw_prompt_paint: false,
            typeahead: Vec::new(),
            submitted: String::new(),
            byte_dump: open_byte_dump(std::env::var_os("INSH_DUMP_BYTES").as_deref()),
        }
    }

    pub fn terminal_app_active(&self) -> bool {
        self.terminal_app_active
    }

    pub fn cwd(&self) -> &str {
        &self.cwd
    }

    pub fn state(&self) -> &CmdState {
        &self.state
    }

    pub fn has_prompt_anchor(&self) -> bool {
        self.state.anchor.as_ref().is_some_and(|a| !a.away)
    }

    /// Should a keystroke anchor the command at the cursor?
    ///
    /// Only when nothing else will: no prompt marker has ever arrived (the
    /// markerless ConPTY case the fallback exists for), or a `PromptEnd` is
    /// still waiting for its paint. In a shell whose markers work, a missing
    /// anchor means a foreground program owns the terminal — anchoring there
    /// completed whatever was typed into a REPL, `cat`, or typed ahead of a
    /// running command, and drew popups over its output (#213).
    pub fn wants_fallback_anchor(&self) -> bool {
        !self.has_prompt_anchor() && (!self.saw_prompt_marker || self.pending_prompt_end)
    }

    /// Fallback for platforms where OSC 6973 markers are stripped
    /// (e.g. Windows ConPTY). Called when the user starts typing
    /// but no PromptEnd has been received — the cursor is sitting
    /// right after the prompt, so its position IS the prompt end.
    pub fn set_fallback_anchor(&mut self) {
        let (r, c) = self.parser.screen().cursor_position();
        let pending = self.pending_prompt_end;
        self.set_anchor(r, c);
        // The prompt this PromptEnd belongs to has still not been painted.
        self.pending_prompt_end = pending;
        self.state.prompt_start_row = Some(logical_line_start(self.parser.screen(), r));
        self.state.command_last_row = logical_line_end(self.parser.screen(), r, self.rows);
    }

    /// Text on its way to the shell. A prompt whose markers arrive before its
    /// paint can be painted together with the echo of what was typed ahead;
    /// knowing the typed text is what tells the two apart (#160).
    pub fn note_input(&mut self, bytes: &[u8]) {
        if !self.markers_before_paint {
            return;
        }
        if bytes.first() == Some(&0x1b) {
            self.typeahead.clear();
            return;
        }
        for ch in String::from_utf8_lossy(bytes).chars() {
            match ch {
                '\x08' | '\x7f' => {
                    self.typeahead.pop();
                }
                c if c.is_control() => self.typeahead.clear(),
                c if self.typeahead.len() < MAX_TYPEAHEAD => self.typeahead.push(c),
                _ => {}
            }
        }
    }

    pub fn rows(&self) -> u16 {
        self.rows
    }

    pub fn cols(&self) -> u16 {
        self.cols
    }

    /// Rows below the current cursor row, exclusive of the cursor row
    /// itself. Used to decide whether the popup should render below the
    /// prompt (enough room) or flip above it.
    pub fn remaining_lines(&self) -> u16 {
        self.rows
            .saturating_sub(self.state.cursor_row.saturating_add(1))
    }

    /// Inclusive screen rows occupied by the current prompt and whole command.
    /// Cursor movement within a wrapped command must not expose its suffix (or
    /// earlier prompt lines) as space that a popup can draw over and clear.
    pub fn popup_region(&self) -> (u16, u16) {
        let cursor = self.state.cursor_row;
        let first = self.state.prompt_start_row.unwrap_or(cursor).min(cursor);
        let last = self.state.command_last_row.max(cursor).min(self.rows - 1);
        (first.min(self.rows - 1), last)
    }

    /// Is the cursor positioned at the end of the current command
    /// text? Used to suppress ghost-text redraws when the user has
    /// moved their cursor into the middle of their command — in that
    /// case the terminal cells ahead of the cursor are real typed
    /// characters, and writing ghost text over them would corrupt
    /// the line.
    ///
    /// Returns `true` when there's no active command (nothing to be
    /// mid-edit in).
    ///
    /// This compares the cursor against the *full* command line. Comparing it
    /// against the prompt-to-cursor text (which is what `command` used to
    /// hold) made the answer tautologically `true`, so ghost text happily
    /// erased the suffix of a line the user had cursored back into.
    pub fn cursor_at_command_end(&self) -> bool {
        if !self.has_prompt_anchor() {
            return true;
        }
        self.state.cursor_in_command
            && self.state.cursor_offset == self.state.command.chars().count()
    }

    /// Is the cursor within the command? It can be above it, when a program
    /// or a widget moves it there.
    pub fn cursor_in_command(&self) -> bool {
        self.state.cursor_in_command
    }

    /// The command text up to the cursor. Completions are computed from what
    /// precedes the cursor, not from the whole line — with the cursor after
    /// `git s` in `git status`, the candidate is `s`, not `status`. Lines
    /// entered at earlier continuation prompts come first.
    pub fn command_before_cursor(&self) -> &str {
        &self.state.before_cursor
    }

    /// Columns ghost text may use before it reaches a right-hand prompt, or
    /// `None` when the rest of the row is free.
    pub fn room_before_right_prompt(&self) -> Option<usize> {
        let col = self.state.right_prompt_col?;
        // Leave one blank between the two.
        Some(usize::from(col.saturating_sub(self.state.cursor_col)).saturating_sub(1))
    }

    /// Screen row `row` as terminal bytes: its text with the attributes it
    /// was drawn with, up to its last visible cell. A popup painted over
    /// earlier output repaints the rows it covered from this (#211).
    pub fn row_ansi(&self, row: u16) -> Vec<u8> {
        row_ansi(self.parser.screen(), row)
    }

    /// Called on SIGWINCH — tell the headless vt parser about the new
    /// geometry so cursor tracking stays consistent with the real tty.
    pub fn resize(&mut self, rows: u16, cols: u16) {
        self.rebuild(rows.max(1), cols.max(1), 0);
    }

    /// Move everything `by` rows down, or up when negative. Terminals differ
    /// in what a height change does to the rows on screen, so after a resize
    /// the terminal is asked where its cursor is and the tracker follows.
    pub fn shift_rows(&mut self, by: i32) {
        if by != 0 && !self.parser.screen().alternate_screen() {
            self.rebuild(self.rows, self.cols, by);
        }
    }

    /// Replay the screen into a fresh emulator of another size, rewrapping
    /// lines the way terminals do.
    ///
    /// The emulator's own resize cuts rows at the new width. That leaves half
    /// a wide character in the last column, and the next write or erase there
    /// panics (#262); it also drops the bottom rows, where the prompt is,
    /// and loses the column the prompt ended at (#162, #263).
    fn rebuild(&mut self, rows: u16, cols: u16, shift: i32) {
        // A full-screen program repaints itself after a resize; what has to
        // survive is the main screen behind it.
        let alternate = self.parser.screen().alternate_screen();
        if alternate {
            self.emulate(b"\x1b[?47l");
        }
        let replay = {
            let screen = self.parser.screen();
            let anchor = self.state.anchor.as_ref().map(|a| (a.row, a.col));
            let prompt = self.state.prompt_start_row.map(|row| (row, 0));
            Replay::new(screen, cols, shift, [anchor, prompt])
        };
        self.rows = rows;
        self.cols = cols;
        self.parser = vt100::Parser::new(rows, cols, 0);
        self.sequence = Sequence::Ground;
        self.emulate(&replay.bytes);
        let lost = replay.rows.saturating_sub(usize::from(rows));
        let visible = |(row, col): (usize, u16)| {
            let row = u16::try_from(row.checked_sub(lost)?).ok()?;
            Some((row.min(rows - 1), col))
        };
        if let Some((row, col)) = replay.cursor.map(|at| visible(at).unwrap_or((0, at.1))) {
            self.emulate(format!("\x1b[{};{}H", row + 1, col + 1).as_bytes());
        }
        let [anchor, prompt] = replay.marks;
        self.state.prompt_start_row = prompt.map(|at| visible(at).map_or(0, |(row, _)| row));
        let away = self.state.anchor.as_ref().is_some_and(|a| a.away);
        let pending = self.pending_prompt_end;
        match anchor.and_then(visible) {
            Some((row, col)) => {
                self.set_anchor(row, col);
                self.pending_prompt_end = pending;
                if let Some(anchor) = &mut self.state.anchor {
                    anchor.away = away;
                }
            }
            None => self.state.anchor = None,
        }
        if alternate {
            self.emulate(b"\x1b[?1049h");
        }
        self.refresh_command();
    }

    /// Feed cleaned bytes (no OSC 6973) into the parser and refresh cmd state.
    pub fn feed(&mut self, bytes: &[u8], events: &[IsEvent]) {
        self.dump_bytes(bytes);
        self.process(bytes, events);
        self.refresh_command();
    }

    /// Apply markers at their original positions in the cleaned stream.
    /// Refresh the command only once after all spans, avoiding repeated full
    /// line extraction when one read contains several prompt markers.
    pub fn feed_ordered(&mut self, bytes: &[u8], events: &[(usize, IsEvent)]) {
        self.dump_bytes(bytes);
        let mut previous = 0;
        for (offset, event) in events {
            let offset = (*offset).clamp(previous, bytes.len());
            self.process(&bytes[previous..offset], &[]);
            self.process(&[], std::slice::from_ref(event));
            previous = offset;
        }
        self.process(&bytes[previous..], &[]);
        self.refresh_command();
    }

    fn dump_bytes(&mut self, bytes: &[u8]) {
        // Debug: dump bytes (INSH_DUMP_BYTES) for offline analysis.
        if let Some(f) = self.byte_dump.as_mut() {
            use std::io::Write;
            let _ = writeln!(
                f,
                "{}",
                bytes
                    .iter()
                    .map(|b| format!("{:02x}", b))
                    .collect::<Vec<_>>()
                    .join(" ")
            );
        }
    }

    fn process(&mut self, bytes: &[u8], events: &[IsEvent]) {
        // The legacy feed API attaches PromptStart to the prompt paint itself.
        // Capture its starting position before processing those bytes too.
        let starts_prompt = events.iter().any(|ev| matches!(ev, IsEvent::PromptStart));
        self.saw_prompt_marker |= starts_prompt;
        let was_alternate_screen = self.parser.screen().alternate_screen();
        if starts_prompt {
            self.state.prompt_start_row = Some(self.parser.screen().cursor_position().0);
        }
        if self.state.in_prompt && !bytes.is_empty() {
            self.saw_prompt_paint = true;
        }
        self.run(bytes, starts_prompt);
        if self.parser.screen().alternate_screen() {
            if !self.terminal_app_active {
                self.state.anchor = None;
            }
            self.terminal_app_active = true;
        } else if starts_prompt || (was_alternate_screen && !self.saw_prompt_marker) {
            // Markerless shells use the normal first-key anchor after leaving
            // the alternate screen. Integrated shells wait for a fresh prompt.
            self.terminal_app_active = false;
        }
        // Apply deferred PromptEnd from a PREVIOUS feed() call.
        // ConPTY sends OSC markers before screen-paint bytes, so we
        // must wait for a feed() with actual bytes before reading the
        // cursor position.
        if self.pending_prompt_end && !bytes.is_empty() {
            let (row, col) = self.before_typeahead();
            self.set_anchor(row, col);
        }
        for ev in events {
            match ev {
                IsEvent::PromptStart => {
                    self.state.continued.clear();
                    self.submitted.clear();
                    self.begin_prompt(!bytes.is_empty());
                }
                IsEvent::Continuation => {
                    let line = std::mem::take(&mut self.submitted);
                    let escapes = line.len() - line.trim_end_matches('\\').len();
                    if escapes % 2 == 1 {
                        // An escaped newline joins the two lines.
                        self.state.continued.push_str(&line[..line.len() - 1]);
                    } else {
                        self.state.continued.push_str(&line);
                        self.state.continued.push('\n');
                    }
                    self.begin_prompt(!bytes.is_empty());
                }
                // The lines of a here-document are text, not commands.
                IsEvent::PromptEnd if in_here_document(&self.state.continued) => {
                    self.state.in_prompt = false;
                }
                IsEvent::PromptEnd => {
                    self.state.in_prompt = false;
                    if self.saw_prompt_paint || !self.markers_before_paint {
                        // Paint already processed: snapshot the cursor
                        // as of PromptEnd. Deferring would anchor after
                        // the typeahead echo in the next chunk (#102).
                        let (row, col) = self.parser.screen().cursor_position();
                        self.set_anchor(row, col);
                    } else {
                        // ConPTY: markers arrive before the paint bytes,
                        // so defer until the next non-empty chunk.
                        self.pending_prompt_end = true;
                    }
                }
                IsEvent::Cwd(p) => self.cwd = p.clone(),
            }
        }
    }

    fn begin_prompt(&mut self, painted: bool) {
        self.state.in_prompt = true;
        self.state.anchor = None;
        self.pending_prompt_end = false;
        // Bytes in this same chunk are prompt paint.
        self.saw_prompt_paint = painted;
    }

    /// Start the command at this position.
    fn set_anchor(&mut self, row: u16, col: u16) {
        let screen = self.parser.screen();
        self.state.anchor = Some(Anchor {
            row,
            col,
            line_start: logical_line_start(screen, row),
            prompt: row_text(screen, row, 0, col),
            line: row_text(screen, row, 0, self.cols),
            away: false,
            right_prompt: None,
        });
        self.pending_prompt_end = false;
    }

    /// The cursor position, or the start of what was typed ahead when its
    /// echo is already on screen in front of the cursor (#160).
    fn before_typeahead(&self) -> (u16, u16) {
        let screen = self.parser.screen();
        let (row, col) = screen.cursor_position();
        let mut line = Vec::new();
        for r in logical_line_start(screen, row)..=row {
            for c in 0..if r == row { col } else { self.cols } {
                let Some(cell) = screen.cell(r, c).filter(|c| !c.is_wide_continuation()) else {
                    continue;
                };
                if cell.has_contents() {
                    line.extend(cell.contents().chars().map(|ch| (ch, (r, c))));
                } else {
                    line.push((' ', (r, c)));
                }
            }
        }
        (1..=self.typeahead.len().min(line.len()))
            .rev()
            .map(|len| (&line[line.len() - len..], &self.typeahead[..len]))
            .find(|(echo, typed)| echo.iter().map(|(ch, _)| ch).eq(typed.iter()))
            .map_or((row, col), |(echo, _)| echo[0].1)
    }

    /// Feed the emulator, keeping the prompt rows in step with scrolling.
    ///
    /// While the shell owns the line, text and line feeds are fed separately
    /// from everything else: each of them either moves the cursor or scrolls
    /// by one row, and which of the two happened shows in where it ends up.
    /// Judging by the cursor's row alone took a cursor that had moved up for
    /// a screen that had scrolled, and read earlier output as the command
    /// (#161).
    fn run(&mut self, bytes: &[u8], starts_prompt: bool) {
        let mut fed = 0;
        let mut at = 0;
        while at < bytes.len() {
            let byte = bytes[at];
            match &mut self.sequence {
                Sequence::Ground => {
                    let tracked = starts_prompt
                        || self.state.in_prompt
                        || self.pending_prompt_end
                        || self.state.anchor.is_some();
                    let text = bytes[at..]
                        .iter()
                        .position(|b| *b < b' ' || *b == 0x7f)
                        .unwrap_or(bytes.len() - at);
                    if text > 0 {
                        if tracked {
                            self.emulate(&bytes[fed..at]);
                            self.write_text(&bytes[at..at + text]);
                            fed = at + text;
                        }
                        at += text;
                        continue;
                    }
                    match byte {
                        0x1b => self.sequence = Sequence::Escape,
                        b'\n' | 0x0b | 0x0c if tracked => {
                            self.emulate(&bytes[fed..at]);
                            self.line_feed();
                            fed = at + 1;
                        }
                        _ => {}
                    }
                }
                Sequence::Escape => {
                    self.sequence = match byte {
                        b'[' => Sequence::Control {
                            param: 0,
                            more: false,
                        },
                        b']' | b'P' | b'X' | b'^' | b'_' => Sequence::Text,
                        0x18 | 0x1a => Sequence::Ground,
                        0x00..=0x2f => Sequence::Escape,
                        _ => Sequence::Ground,
                    }
                }
                Sequence::Control { param, more } => match byte {
                    b'0'..=b'9' if !*more => {
                        *param = param
                            .saturating_mul(10)
                            .saturating_add((byte - b'0').into());
                    }
                    b';' | b':' => *more = true,
                    0x40..=0x7e => {
                        // The emulator performs these one row or cell at a
                        // time, as often as it is told to: `ESC[65535@` took
                        // it seconds (#272). More than fills the screen has
                        // no further effect.
                        let limit = match byte {
                            b'@' => Some(self.cols),
                            b'L' | b'T' => Some(self.rows),
                            _ => None,
                        };
                        if let Some(limit) = limit.filter(|limit| *param > u32::from(*limit)) {
                            // Its parameters are already in the parser:
                            // cancel the sequence and restate it.
                            self.emulate(&bytes[fed..at]);
                            self.emulate(format!("\x18\x1b[{limit}{}", byte as char).as_bytes());
                            fed = at + 1;
                        }
                        self.sequence = Sequence::Ground;
                    }
                    0x1b => self.sequence = Sequence::Escape,
                    0x18 | 0x1a => self.sequence = Sequence::Ground,
                    _ => {}
                },
                Sequence::Text => match byte {
                    0x1b => self.sequence = Sequence::Escape,
                    0x07 | 0x18 | 0x1a => self.sequence = Sequence::Ground,
                    _ => {}
                },
            }
            at += 1;
        }
        self.emulate(&bytes[fed..]);
    }

    /// Text only moves the cursor right, or on to the next row. Ending
    /// further left on the same row means the screen scrolled under it; half
    /// a row at a time, that cannot happen twice.
    fn write_text(&mut self, text: &[u8]) {
        for piece in text.chunks(usize::from(self.cols / 2).max(1)) {
            let before = self.parser.screen().cursor_position();
            self.emulate(piece);
            let after = self.parser.screen().cursor_position();
            if after.0 == before.0 && after.1 < before.1 {
                self.scrolled();
            }
        }
    }

    fn line_feed(&mut self) {
        if self.has_prompt_anchor() {
            // Possibly Enter: a continuation prompt would need this line.
            self.refresh_command();
            if let Some(anchor) = &self.state.anchor
                && !anchor.away
                && self.state.cursor_row >= anchor.row
            {
                self.submitted.clone_from(&self.state.command);
            }
        }
        let before = self.parser.screen().cursor_position().0;
        self.emulate(b"\n");
        if self.parser.screen().cursor_position().0 == before {
            self.scrolled();
        }
    }

    /// The screen moved up by one row, and the prompt with it.
    fn scrolled(&mut self) {
        if let Some(row) = &mut self.state.prompt_start_row {
            *row = row.saturating_sub(1);
        }
        self.state.anchor = self.state.anchor.take().and_then(|mut anchor| {
            anchor.row = anchor.row.checked_sub(1)?;
            anchor.line_start = anchor.line_start.saturating_sub(1);
            Some(anchor)
        });
    }

    /// Run the emulator. It panics on some input it did not foresee, and this
    /// is the event loop's thread: losing track of one line is recoverable,
    /// losing the user's shell is not.
    fn emulate(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        EMULATING.set(true);
        let parser = &mut self.parser;
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            parser.process(bytes);
        }));
        EMULATING.set(false);
        if outcome.is_err() {
            self.parser = vt100::Parser::new(self.rows, self.cols, 0);
            self.sequence = Sequence::Ground;
            self.pending_prompt_end = false;
            self.state.anchor = None;
            self.state.prompt_start_row = None;
        }
    }

    fn refresh_command(&mut self) {
        let screen = self.parser.screen();
        let (cursor_row, cursor_col) = screen.cursor_position();
        let state = &mut self.state;
        state.cursor_row = cursor_row;
        state.cursor_col = cursor_col;
        state.command.clear();
        state.before_cursor.clear();
        state.cursor_offset = 0;
        state.cursor_in_command = false;
        state.right_prompt_col = None;
        // Without an anchor there is nothing to extract, and an empty command
        // makes renderers draw nothing.
        let Some(anchor) = state.anchor.as_mut() else {
            return;
        };

        // Where does the logical line under the cursor actually begin? A row
        // that wraps into its successor marks the continuation, so walking up
        // through wrapped rows finds the line's first screen row.
        let first_row = logical_line_start(screen, cursor_row);
        if anchor.away || first_row != anchor.line_start {
            let blank = anchor.prompt.trim().is_empty();
            let prompt_at = |row: u16| {
                !blank && row < self.rows && row_text(screen, row, 0, anchor.col) == anchor.prompt
            };
            let in_place = if blank {
                row_text(screen, anchor.row, 0, self.cols) == anchor.line
            } else {
                prompt_at(anchor.row)
            };
            let above = first_row < anchor.line_start;
            let here = first_row + (anchor.row - anchor.line_start);
            if first_row == anchor.line_start || !in_place {
                // Back on the command's line, or the shell repainted its
                // prompt somewhere else, as zsh does to clear the screen.
                // The prompt itself has to be there: a nested shell that
                // never sourced our integration prints its own, and reading
                // from a stale anchor would feed arbitrary output to the
                // suggestion engine.
                if !prompt_at(here) && !(blank && above && !anchor.away) {
                    anchor.away = true;
                    return;
                }
                anchor.away = false;
                anchor.row = here;
                anchor.line_start = first_row;
            } else if !above || anchor.away {
                anchor.away = true;
                return;
            }
            // Otherwise the cursor is above an untouched command line.
        }

        let last_row = logical_line_end(screen, anchor.row, self.rows);
        state.command_last_row = last_row;
        anchor.prompt = row_text(screen, anchor.row, 0, anchor.col);
        anchor.line = row_text(screen, anchor.row, 0, self.cols);
        state.cursor_in_command = (anchor.row..=last_row).contains(&cursor_row)
            && (cursor_row, cursor_col) >= (anchor.row, anchor.col);
        let right_prompt = (state.cursor_in_command && last_row == anchor.row)
            .then(|| right_prompt(screen, anchor, cursor_col))
            .flatten();
        state.right_prompt_col = right_prompt.as_ref().map(|(col, _)| *col);
        if right_prompt.is_some() {
            anchor.right_prompt = right_prompt;
        }

        // Extract the whole line, not merely the part before the cursor.
        let mut after = String::new();
        for row in anchor.row..=last_row {
            let start = if row == anchor.row { anchor.col } else { 0 };
            let end = state
                .right_prompt_col
                .unwrap_or_else(|| text_end(screen, row));
            let split = match row.cmp(&cursor_row) {
                std::cmp::Ordering::Less => end,
                std::cmp::Ordering::Equal => cursor_col.clamp(start, end.max(start)),
                std::cmp::Ordering::Greater => start,
            };
            let split = if state.cursor_in_command {
                split
            } else {
                start
            };
            state.command.push_str(&row_text(screen, row, start, split));
            after.push_str(&row_text(screen, row, split, end));
        }
        // Counted in characters, not cells: a wide character spans two cells,
        // and one with combining marks holds several characters in one (#55,
        // #266).
        state.cursor_offset = state.command.chars().count();
        state.before_cursor = format!("{}{}", state.continued, state.command);
        // The row is padded with blanks out to the last column. Trim them, but
        // never before the cursor: a trailing space the user actually typed
        // (`git `) is indistinguishable from padding except by position.
        state.command.push_str(after.trim_end_matches(' '));
    }
}

/// Do these lines open a here-document? `<<<` does not.
fn in_here_document(lines: &str) -> bool {
    lines
        .split("<<<")
        .any(|part| part.trim_start_matches('<').contains("<<"))
}

/// Find a prompt drawn at the right-hand edge of the command's row, such as
/// zsh's `RPROMPT`, and return its first column and its text.
///
/// Counted as part of the command it kept the cursor from ever being at the
/// end of it, so ghost text never showed (#261).
fn right_prompt(screen: &vt100::Screen, anchor: &Anchor, cursor_col: u16) -> Option<(u16, String)> {
    let cols = screen.size().1;
    // Once seen it is recognized by its text, however close the command gets.
    if let Some((col, text)) = &anchor.right_prompt
        && *col > cursor_col
        && row_text(screen, anchor.row, *col, cols) == *text
    {
        return Some((*col, text.clone()));
    }
    let blank = |col: &u16| {
        screen
            .cell(anchor.row, *col)
            .is_none_or(|cell| cell.contents().trim().is_empty() && !cell.is_wide_continuation())
    };
    // It ends at the last column, or one before it as zsh leaves it.
    let end = (cursor_col..cols).rev().find(|col| !blank(col))? + 1;
    if end + 1 < cols {
        return None;
    }
    let mut col = cursor_col;
    while col < end {
        let gap = (col..end).take_while(blank).count();
        if gap >= RIGHT_PROMPT_GAP {
            let start = col + gap as u16;
            return Some((start, row_text(screen, anchor.row, start, cols)));
        }
        col += gap as u16 + 1;
    }
    None
}

/// The contents of a screen, as bytes that draw them again at another width.
struct Replay<const N: usize> {
    bytes: Vec<u8>,
    /// How many rows drawing them takes, however many the screen has.
    rows: usize,
    /// The cursor's new position, unless drawing already ends there.
    cursor: Option<(usize, u16)>,
    /// Where the positions passed in have moved to.
    marks: [Option<(usize, u16)>; N],
}

impl<const N: usize> Replay<N> {
    /// `shift` adds blank rows at the top, or leaves rows out when negative.
    fn new(screen: &vt100::Screen, cols: u16, shift: i32, marks: [Option<(u16, u16)>; N]) -> Self {
        let old_rows = screen.size().0;
        // A position past the end of a wrapped row is the start of the next.
        let settle = |(row, col): (u16, u16)| {
            if col >= text_end(screen, row) && wraps(screen, row) {
                (row + 1, 0)
            } else {
                (row, col)
            }
        };
        let marks = marks.map(|mark| mark.map(settle));
        let cursor = settle(screen.cursor_position());
        let mut moved = [None; N];
        let mut moved_cursor = None;
        let last = (0..old_rows)
            .rev()
            .find(|&row| row <= cursor.0 || used_cols(screen, row) > 0)
            .unwrap_or(0);
        let first = u16::try_from(-shift).unwrap_or(0).min(last);
        let blank_rows = usize::try_from(shift).unwrap_or(0);
        let mut bytes = b"\r\n".repeat(blank_rows);
        let mut style = None;
        let mut at = (blank_rows, 0u16);
        for row in first..=last {
            if row > first && !wraps(screen, row - 1) {
                bytes.extend_from_slice(b"\r\n");
                at = (at.0 + 1, 0);
            }
            let end = if wraps(screen, row) && row < last {
                text_end(screen, row)
            } else {
                // Blanks up to the cursor may have been typed.
                marks
                    .iter()
                    .flatten()
                    .chain([&cursor])
                    .filter(|mark| mark.0 == row)
                    .map(|mark| mark.1)
                    .fold(used_cols(screen, row), u16::max)
            };
            for col in 0..=end {
                let cell = screen.cell(row, col).filter(|_| col < end);
                if cell.is_some_and(vt100::Cell::is_wide_continuation) {
                    continue;
                }
                let width = match cell {
                    Some(cell) if cell.is_wide() => 2,
                    Some(_) => 1,
                    None => 0,
                };
                if at.1 + width > cols {
                    at = (at.0 + 1, 0);
                }
                let here = |mark: &(u16, u16)| {
                    mark.0 == row && (mark.1 == col || (width == 2 && mark.1 == col + 1))
                };
                for (mark, moved) in marks.iter().zip(&mut moved) {
                    if mark.as_ref().is_some_and(here) {
                        *moved = Some(at);
                    }
                }
                if here(&cursor) {
                    moved_cursor = Some(at);
                }
                match cell {
                    // Too narrow for a wide character at all.
                    Some(_) if width > cols => bytes.push(b'?'),
                    Some(cell) => write_cell(&mut bytes, &mut style, cell),
                    None => {}
                }
                at.1 += width.min(cols);
            }
        }
        if style.is_some() {
            bytes.extend_from_slice(b"\x1b[0m");
        }
        Self {
            bytes,
            rows: at.0 + 1,
            cursor: Some(moved_cursor.unwrap_or((0, 0))).filter(|cursor| *cursor != at),
            marks: moved,
        }
    }
}

/// First screen row of the logical line containing `row`, found by walking up
/// through rows that wrap into their successor.
fn logical_line_start(screen: &vt100::Screen, row: u16) -> u16 {
    let mut first = row;
    while first > 0 && wraps(screen, first - 1) {
        first -= 1;
    }
    first
}

/// Last screen row of the logical line beginning at `row`.
fn logical_line_end(screen: &vt100::Screen, row: u16, rows: u16) -> u16 {
    let mut last = row;
    while last + 1 < rows && wraps(screen, last) {
        last += 1;
    }
    last
}

/// Does this row's line go on in the next row?
///
/// The emulator records that only when the last column was full. A wide
/// character that did not fit there leaves it empty and starts the next row,
/// so a command wrapped at one used to be cut in two.
fn wraps(screen: &vt100::Screen, row: u16) -> bool {
    screen.row_wrapped(row) || wide_gap(screen, row)
}

/// Is the last column of this row empty because a wide character moved on?
fn wide_gap(screen: &vt100::Screen, row: u16) -> bool {
    let cols = screen.size().1;
    let filled = |col: u16| {
        screen
            .cell(row, col)
            .is_some_and(|cell| cell.has_contents() || cell.is_wide_continuation())
    };
    cols >= 2
        && !filled(cols - 1)
        && filled(cols - 2)
        && screen.cell(row + 1, 0).is_some_and(vt100::Cell::is_wide)
}

/// Where the text of a row ends that goes on in the next one.
fn text_end(screen: &vt100::Screen, row: u16) -> u16 {
    screen.size().1 - u16::from(wide_gap(screen, row))
}

type CellStyle = (vt100::Color, vt100::Color, bool, bool, bool, bool, bool);

fn cell_style(cell: &vt100::Cell) -> CellStyle {
    (
        cell.fgcolor(),
        cell.bgcolor(),
        cell.bold(),
        cell.dim(),
        cell.italic(),
        cell.underline(),
        cell.inverse(),
    )
}

/// Append the SGR sequence that selects `style` from a reset state.
fn write_sgr(out: &mut Vec<u8>, style: CellStyle) {
    use std::io::Write;
    let (fg, bg, bold, dim, italic, underline, inverse) = style;
    out.extend_from_slice(b"\x1b[0");
    for (on, code) in [
        (bold, 1),
        (dim, 2),
        (italic, 3),
        (underline, 4),
        (inverse, 7),
    ] {
        if on {
            let _ = write!(out, ";{code}");
        }
    }
    for (color, base, bright, extended) in [(fg, 30, 90, 38), (bg, 40, 100, 48)] {
        let _ = match color {
            vt100::Color::Default => Ok(()),
            vt100::Color::Idx(n) if n < 8 => write!(out, ";{}", base + u16::from(n)),
            vt100::Color::Idx(n) if n < 16 => write!(out, ";{}", bright + u16::from(n) - 8),
            vt100::Color::Idx(n) => write!(out, ";{extended};5;{n}"),
            vt100::Color::Rgb(r, g, b) => write!(out, ";{extended};2;{r};{g};{b}"),
        };
    }
    out.push(b'm');
}

/// Append one cell, switching to its style if that differs from `style`.
fn write_cell(out: &mut Vec<u8>, style: &mut Option<CellStyle>, cell: &vt100::Cell) {
    let this = cell_style(cell);
    if *style != Some(this) {
        write_sgr(out, this);
        *style = Some(this);
    }
    if cell.has_contents() {
        out.extend_from_slice(cell.contents().as_bytes());
    } else {
        out.push(b' ');
    }
}

/// Columns up to and including the last visible cell of a row.
fn used_cols(screen: &vt100::Screen, row: u16) -> u16 {
    let shown = |cell: &vt100::Cell| {
        cell.has_contents()
            || cell.bgcolor() != vt100::Color::Default
            || cell.inverse()
            || cell.underline()
    };
    (0..screen.size().1)
        .rev()
        .find(|&col| screen.cell(row, col).is_some_and(shown))
        .map_or(0, |col| col + 1)
}

fn row_ansi(screen: &vt100::Screen, row: u16) -> Vec<u8> {
    let mut out = Vec::new();
    let mut style = None;
    // Cells past the last visible one are already blank after `ESC[2K`.
    for col in 0..used_cols(screen, row) {
        let Some(cell) = screen.cell(row, col) else {
            break;
        };
        if !cell.is_wide_continuation() {
            write_cell(&mut out, &mut style, cell);
        }
    }
    if style.is_some() {
        out.extend_from_slice(b"\x1b[0m");
    }
    out
}

fn row_text(screen: &vt100::Screen, row: u16, start_col: u16, end_col: u16) -> String {
    let mut s = String::new();
    for col in start_col..end_col.min(screen.size().1) {
        match screen.cell(row, col) {
            // A wide (double-width) character occupies its own cell plus a
            // continuation cell whose contents are empty. Turning that
            // continuation cell into a space (as an earlier version did)
            // inserts one phantom space per wide character, corrupting the
            // tracked CJK command line so no suggestion ever matches (#55).
            Some(cell) if cell.is_wide_continuation() => {}
            Some(cell) if cell.has_contents() => s.push_str(cell.contents()),
            _ => s.push(' '),
        }
    }
    s
}

/// Open the `INSH_DUMP_BYTES` debug transcript, or `None` when it is unset
/// or cannot be opened safely.
///
/// The transcript holds every byte the wrapped shell prints. It used to be
/// appended to the fixed, shared `/tmp/insh-bytes.log` with default
/// permissions (world-readable under a 022 umask), through whatever file or
/// symlink another local user had put there first. It now goes to
/// `~/.inshellisense/insh-bytes.log`, or to the path the variable names when
/// that is absolute (`INSH_DUMP_BYTES=1` keeps working). On Unix the file is
/// opened without following a final symlink, created 0600, and used only if
/// it is a regular file owned by this user; an existing one is tightened to
/// 0600.
fn open_byte_dump(setting: Option<&std::ffi::OsStr>) -> Option<std::fs::File> {
    let setting = setting?;
    let path = if std::path::Path::new(setting).is_absolute() {
        std::path::PathBuf::from(setting)
    } else {
        let root = crate::paths::resource_root()?;
        std::fs::create_dir_all(&root).ok()?;
        root.join("insh-bytes.log")
    };
    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let file = options.open(&path).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let meta = file.metadata().ok()?;
        // SAFETY: geteuid has no preconditions and cannot fail.
        if !meta.is_file() || meta.uid() != unsafe { libc::geteuid() } {
            return None;
        }
        if meta.mode() & 0o077 != 0 {
            file.set_permissions(std::fs::Permissions::from_mode(0o600))
                .ok()?;
        }
    }
    Some(file)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ansi::IsEvent;

    /// A tracker for output whose markers can precede the paint.
    fn conpty(rows: u16, cols: u16) -> TermTracker {
        let mut tracker = TermTracker::new(rows, cols);
        tracker.markers_before_paint = true;
        tracker
    }

    /// A tracker on a Unix PTY, whatever the host.
    fn unix(rows: u16, cols: u16) -> TermTracker {
        let mut tracker = TermTracker::new(rows, cols);
        tracker.markers_before_paint = false;
        tracker
    }

    /// Feed raw output, markers included.
    fn wire(tracker: &mut TermTracker, output: &str) {
        let (bytes, events) = crate::ansi::Scanner::new().scan_ordered(output.as_bytes());
        tracker.feed_ordered(&bytes, &events);
    }

    const PS: &str = "\x1b]6973;PS\x07";
    const PE: &str = "\x1b]6973;PE\x07";
    const PC: &str = "\x1b]6973;PC\x07";

    fn screen_text(tracker: &TermTracker) -> Vec<String> {
        let screen = tracker.parser.screen();
        (0..tracker.rows)
            .map(|row| {
                row_text(screen, row, 0, tracker.cols)
                    .trim_end()
                    .to_string()
            })
            .collect()
    }

    #[test]
    fn terminal_app_remains_active_until_the_next_integrated_prompt() {
        let mut tracker = TermTracker::new(24, 80);
        tracker.feed(b"> ", &[IsEvent::PromptStart, IsEvent::PromptEnd]);
        tracker.feed(b"\x1b[?10", &[]);
        assert!(!tracker.terminal_app_active());
        tracker.feed(b"49happ", &[]);
        assert!(tracker.terminal_app_active());
        assert!(!tracker.has_prompt_anchor());
        tracker.feed(b"\x1b[?1049l", &[]);
        assert!(tracker.terminal_app_active());
        tracker.feed_ordered(
            b"> git c",
            &[(0, IsEvent::PromptStart), (2, IsEvent::PromptEnd)],
        );
        assert!(!tracker.terminal_app_active());
        assert_eq!(tracker.command_before_cursor(), "git c");

        let mut markerless = TermTracker::new(24, 80);
        markerless.feed(b"\x1b[?1049h", &[]);
        assert!(markerless.terminal_app_active());
        markerless.feed(b"\x1b[?1049l", &[]);
        assert!(!markerless.terminal_app_active());
    }

    /// #213: the cursor-position fallback is for sessions with no prompt
    /// markers. Once a marker has been seen, a missing anchor means a
    /// foreground program is running, and keystrokes must not re-anchor.
    #[test]
    fn fallback_anchor_is_only_wanted_without_working_markers() {
        // Markerless (old ConPTY): the fallback is the only anchor source.
        let mut markerless = TermTracker::new(24, 80);
        markerless.feed(b"C:\\> ", &[]);
        assert!(markerless.wants_fallback_anchor());
        markerless.set_fallback_anchor();
        assert!(!markerless.wants_fallback_anchor());
        markerless.feed(b"dir", &[]);
        assert_eq!(markerless.state().command, "dir");

        // Integrated: at the prompt the marker anchor is in place.
        let mut tracker = TermTracker::new(24, 80);
        tracker.feed_ordered(
            b"> cat",
            &[(0, IsEvent::PromptStart), (2, IsEvent::PromptEnd)],
        );
        assert!(tracker.has_prompt_anchor());
        assert!(!tracker.wants_fallback_anchor());
        // Enter: the program now owns the terminal and the anchor is gone…
        tracker.feed(b"\r\n", &[]);
        assert!(!tracker.has_prompt_anchor());
        // …and typing into it must not bring one back.
        assert!(!tracker.wants_fallback_anchor());
        tracker.feed(b"git ch", &[]);
        assert_eq!(tracker.state().command, "");
        // The next real prompt restores completion.
        tracker.feed_ordered(
            b"\r\n> git",
            &[(2, IsEvent::PromptStart), (4, IsEvent::PromptEnd)],
        );
        assert_eq!(tracker.state().command, "git");

        // ConPTY ordering: markers first, paint later. Until the paint
        // arrives the deferred PromptEnd is the anchor in waiting.
        let mut deferred = conpty(24, 80);
        deferred.feed(b"", &[IsEvent::PromptStart, IsEvent::PromptEnd]);
        assert!(deferred.wants_fallback_anchor());
    }

    /// The `INSH_DUMP_BYTES` transcript is private: created 0600, never
    /// written through a planted symlink, and an existing file is tightened
    /// before anything is appended (#88).
    #[cfg(unix)]
    #[test]
    fn byte_dump_is_private_and_never_follows_a_symlink() {
        use std::os::unix::fs::PermissionsExt;
        let dir = crate::test_support::unique_temp_dir("dump");
        let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;

        // A fresh file is created 0600 and receives the dump.
        let log = dir.join("bytes.log");
        let mut tracker = TermTracker::new(24, 80);
        tracker.byte_dump = open_byte_dump(Some(log.as_os_str()));
        tracker.feed(b"hi", &[]);
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "68 69\n");
        assert_eq!(mode(&log), 0o600);

        // A symlink planted at the path is refused; its target is untouched.
        let target = dir.join("victim");
        std::fs::write(&target, "keep").unwrap();
        let link = dir.join("link.log");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(open_byte_dump(Some(link.as_os_str())).is_none());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep");

        // A world-readable file left by an older build is tightened.
        let old = dir.join("old.log");
        std::fs::write(&old, "").unwrap();
        std::fs::set_permissions(&old, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(open_byte_dump(Some(old.as_os_str())).is_some());
        assert_eq!(mode(&old), 0o600);

        // Unset: no transcript at all.
        assert!(open_byte_dump(None).is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// #102: PromptEnd in its own chunk after the paint must anchor at
    /// the prompt end, so typeahead echo in the next chunk is tracked.
    #[test]
    fn typeahead_after_split_prompt_end_is_tracked() {
        let mut tracker = TermTracker::new(24, 80);
        tracker.feed(b"$ ", &[IsEvent::PromptStart]);
        tracker.feed(b"", &[IsEvent::PromptEnd]);
        tracker.feed(b"git", &[]);
        assert_eq!(tracker.state().command, "git");
        // ConPTY control: markers before any paint still defer to paint.
        let mut tracker = conpty(24, 80);
        tracker.feed(b"", &[IsEvent::PromptStart, IsEvent::PromptEnd]);
        tracker.feed(b"$ ", &[]);
        tracker.feed(b"git", &[]);
        assert_eq!(tracker.state().command, "git");
    }

    #[test]
    fn ordered_prompt_and_typeahead_are_independent_of_read_boundaries() {
        let wire =
            "prior\r\n\x1b]6973;CWD;/tmp/café\x07\x1b]6973;PS\x07$ \x1b]6973;PE\x07git add café "
                .as_bytes();
        let check = |chunks: Vec<&[u8]>| {
            let mut scanner = crate::ansi::Scanner::new();
            let mut tracker = TermTracker::new(24, 80);
            for chunk in chunks {
                let (bytes, events) = scanner.scan_ordered(chunk);
                tracker.feed_ordered(&bytes, &events);
            }
            assert_eq!(tracker.state().command, "git add café ");
            assert_eq!(tracker.cwd(), "/tmp/café");
            assert!(tracker.cursor_at_command_end());
        };
        // Covers a fully coalesced read, every possible two-read split
        // (inside markers, their ST/BEL terminators and UTF-8), and bytewise
        // delivery. PromptEnd must anchor before the typed echo in each case.
        for split in 0..=wire.len() {
            check(vec![&wire[..split], &wire[split..]]);
        }
        check(wire.chunks(1).collect());
    }

    #[test]
    fn ordered_markers_preserve_conpty_deferred_paint() {
        for coalesced_paint in [false, true] {
            let mut scanner = crate::ansi::Scanner::new();
            let mut tracker = conpty(24, 80);
            let wire = if coalesced_paint {
                b"\x1b]6973;PS\x07\x1b]6973;PE\x07$ ".as_slice()
            } else {
                b"\x1b]6973;PS\x07\x1b]6973;PE\x07".as_slice()
            };
            let (bytes, events) = scanner.scan_ordered(wire);
            tracker.feed_ordered(&bytes, &events);
            if !coalesced_paint {
                tracker.feed_ordered(b"$ ", &[]);
            }
            tracker.feed_ordered(b"git", &[]);
            assert_eq!(tracker.state().command, "git");
        }
    }

    #[test]
    fn ordered_multiple_prompts_in_one_read_track_only_the_latest_command() {
        let mut scanner = crate::ansi::Scanner::new();
        let mut tracker = TermTracker::new(24, 80);
        let (bytes, events) = scanner.scan_ordered(b"\x1b]6973;PS\x07$ \x1b]6973;PE\x07old\r\noutput\r\n\x1b]6973;PS\x07$ \x1b]6973;PE\x07git");
        tracker.feed_ordered(&bytes, &events);
        assert_eq!(tracker.state().command, "git");
    }

    #[test]
    fn preserves_trailing_space_at_cursor() {
        let mut tracker = TermTracker::new(24, 80);
        tracker.feed(b"$ ", &[IsEvent::PromptStart, IsEvent::PromptEnd]);
        tracker.feed(b"git ", &[]);
        assert_eq!(tracker.state().command, "git ");
        assert!(tracker.cursor_at_command_end());
    }

    /// A wide (double-width) character occupies two vt100 cells; the
    /// continuation cell used to be rendered as a spurious space, corrupting
    /// the tracked command for CJK input so no suggestion could match (#55).
    #[test]
    fn wide_chars_leave_no_phantom_spaces() {
        let mut tracker = TermTracker::new(24, 80);
        tracker.feed(b"$ ", &[IsEvent::PromptStart, IsEvent::PromptEnd]);
        tracker.feed("git add 你好.txt".as_bytes(), &[]);
        assert_eq!(
            tracker.state().command,
            "git add 你好.txt",
            "continuation cells must not become spaces"
        );
    }

    /// Cursoring back into the middle of a line must be detected. The tracker
    /// used to re-extract only the text before the cursor, which made
    /// `cursor_at_command_end()` compare a value against itself and always
    /// return true — so ghost text erased the real `tatus` suffix.
    #[test]
    fn detects_cursor_moved_into_middle_of_line() {
        let mut tracker = TermTracker::new(24, 80);
        tracker.feed(b"$ ", &[IsEvent::PromptStart, IsEvent::PromptEnd]);
        tracker.feed(b"git status", &[]);
        assert_eq!(tracker.state().command, "git status");
        assert!(tracker.cursor_at_command_end());

        // Cursor left five columns: now sitting between `git s` and `tatus`.
        tracker.feed(b"\x1b[5D", &[]);
        assert_eq!(
            tracker.state().command,
            "git status",
            "the whole line must still be tracked, not just the prefix"
        );
        assert_eq!(tracker.state().cursor_offset, 5);
        assert!(
            !tracker.cursor_at_command_end(),
            "ghost text would overwrite the `tatus` suffix"
        );
    }

    /// A command typed on the bottom row wraps and scrolls the screen. The
    /// prompt anchor is screen-relative, so it must follow the scroll —
    /// otherwise the tracked command collapses to its last wrapped fragment.
    #[test]
    fn survives_wrap_scroll_on_bottom_row() {
        let mut tracker = TermTracker::new(5, 10);
        // Push the prompt down to the last row.
        tracker.feed(b"\r\n\r\n\r\n\r\n", &[]);
        tracker.feed(b"$ ", &[IsEvent::PromptStart, IsEvent::PromptEnd]);
        assert_eq!(tracker.state().cursor_row, 4);

        // 8 chars fill the row, the 9th wraps and scrolls the screen up.
        tracker.feed(b"abcdefghijk", &[]);
        assert_eq!(tracker.state().command, "abcdefghijk");
        assert!(tracker.cursor_at_command_end());
    }

    /// Multi-row wraps of any depth are tracked, not just the two the old
    /// staleness heuristic allowed for.
    #[test]
    fn tracks_command_wrapped_across_several_rows() {
        let mut tracker = TermTracker::new(24, 10);
        tracker.feed(b"$ ", &[IsEvent::PromptStart, IsEvent::PromptEnd]);
        // 8 cols on the first row, then 10 per row after: 30 chars spans 4 rows.
        let typed = "abcdefghijklmnopqrstuvwxyz0123";
        tracker.feed(typed.as_bytes(), &[]);
        assert_eq!(tracker.state().command, typed);
        assert!(tracker.cursor_at_command_end());
    }

    #[test]
    fn popup_region_includes_multiline_prompt_and_command_suffix() {
        let mut tracker = TermTracker::new(12, 10);
        tracker.feed_ordered(b"\r\n\r\n", &[]);
        tracker.feed_ordered(
            b"first\r\n$ abcdefghijklmnopq",
            &[(0, IsEvent::PromptStart), (9, IsEvent::PromptEnd)],
        );
        assert_eq!(tracker.state().command, "abcdefghijklmnopq");
        assert_eq!(tracker.popup_region(), (2, 4));
        tracker.feed(b"\x1b[A\r\x1b[4C", &[]);
        assert_eq!(tracker.state().cursor_row, 3);
        assert_eq!(tracker.popup_region(), (2, 4));
        assert_eq!(tracker.state().command, "abcdefghijklmnopq");
    }

    #[test]
    fn wrapped_prompt_is_not_mistaken_for_scrolling() {
        let mut tracker = TermTracker::new(10, 10);
        tracker.feed_ordered(
            b"\r\nabcdefghijkl$ git",
            &[(2, IsEvent::PromptStart), (16, IsEvent::PromptEnd)],
        );
        assert_eq!(tracker.state().command, "git");
        assert_eq!(tracker.popup_region(), (1, 2));
    }

    #[test]
    fn popup_region_follows_prompt_and_command_scroll() {
        let mut tracker = TermTracker::new(5, 10);
        tracker.feed_ordered(b"\r\n\r\n\r\n\r\n", &[]);
        tracker.feed_ordered(
            b"first\r\n$ ",
            &[(0, IsEvent::PromptStart), (9, IsEvent::PromptEnd)],
        );
        assert_eq!(tracker.popup_region(), (3, 4));
        tracker.feed(b"abcdefghijklmnopq", &[]);
        assert_eq!(tracker.state().command, "abcdefghijklmnopq");
        assert_eq!(tracker.popup_region(), (2, 4));
        tracker.feed(b"\x1b[A\r\x1b[4C", &[]);
        assert_eq!(tracker.popup_region(), (2, 4));
    }

    #[test]
    fn scrolling_multiline_prompt_region_is_independent_of_read_boundaries() {
        let wire = b"\x1b]6973;PS\x07abcdefghijklmno\r\n$ \x1b]6973;PE\x07git";
        for split in 0..=wire.len() {
            let mut tracker = TermTracker::new(5, 10);
            tracker.feed(b"\r\n\r\n\r\n\r\n", &[]);
            let mut scanner = crate::ansi::Scanner::new();
            for chunk in [&wire[..split], &wire[split..]] {
                let (bytes, events) = scanner.scan_ordered(chunk);
                tracker.feed_ordered(&bytes, &events);
            }
            assert_eq!(tracker.state().command, "git", "split at {split}");
            assert_eq!(tracker.popup_region(), (2, 4), "split at {split}");
        }
    }

    #[test]
    fn popup_region_remains_bounded_after_resize() {
        let mut tracker = TermTracker::new(12, 10);
        tracker.feed_ordered(
            b"\r\n\r\nfirst\r\n$ abcdefghijklmnopq",
            &[(4, IsEvent::PromptStart), (13, IsEvent::PromptEnd)],
        );
        tracker.resize(4, 20);
        assert_eq!(tracker.popup_region(), (2, 3));
        tracker.resize(12, 20);
        assert_eq!(tracker.popup_region(), (2, 3));
    }

    /// A nested shell that never sourced our integration emits its own prompts
    /// with no PromptEnd, leaving the anchor pointing at an older line. The
    /// tracker must drop the anchor rather than feed prior output to the
    /// suggestion engine.
    #[test]
    fn drops_stale_anchor_when_cursor_leaves_the_line() {
        let mut tracker = TermTracker::new(24, 80);
        tracker.feed(b"$ ", &[IsEvent::PromptStart, IsEvent::PromptEnd]);
        tracker.feed(b"sudo su", &[]);
        assert_eq!(tracker.state().command, "sudo su");

        // Nested shell prints output and its own (unmarked) prompt.
        tracker.feed(b"\r\nroot output\r\nroot# ", &[]);
        assert!(!tracker.has_prompt_anchor());
        assert_eq!(tracker.state().command, "");
    }

    /// #160: prompt paint and the echo of typeahead in one read.
    #[test]
    fn typeahead_painted_with_the_prompt_is_the_command() {
        for (typed, echo, command) in [
            ("git", "git", "git"),
            // Only part of it has been echoed so far.
            ("git", "g", "g"),
            ("git\x7f\x7fo", "go", "go"),
            ("ls\rgit", "git", "git"),
            ("\x1b[Agit", "", ""),
            ("", "", ""),
        ] {
            let mut tracker = conpty(24, 80);
            tracker.feed(b"", &[IsEvent::PromptStart, IsEvent::PromptEnd]);
            for key in typed.split_inclusive('\r') {
                tracker.note_input(key.as_bytes());
            }
            tracker.feed(format!("$ {echo}").as_bytes(), &[]);
            assert_eq!(tracker.state().command, command, "{typed:?}");
            tracker.feed(b"x", &[]);
            assert_eq!(tracker.state().command, format!("{command}x"), "{typed:?}");
        }
    }

    /// #160 on Unix: zsh reports both markers once its prompt is painted, so
    /// nothing is left to wait for. Waiting lost the first character.
    #[test]
    fn markers_after_the_paint_anchor_at_once() {
        let mut tracker = unix(24, 80);
        wire(&mut tracker, &format!("$ {PS}{PE}"));
        assert!(tracker.has_prompt_anchor());
        wire(&mut tracker, "g");
        assert_eq!(tracker.state().command, "g");
    }

    /// #161: the lines of a continued command are completed as one.
    #[test]
    fn continuation_prompts_continue_the_command() {
        for (first, second, before) in [
            ("for f in *; do", "git ch", "for f in *; do\ngit ch"),
            ("echo 'a", "b", "echo 'a\nb"),
            ("git commit \\", "--am", "git commit --am"),
            ("echo a\\\\", "b", "echo a\\\\\nb"),
        ] {
            // At the bottom of the screen Enter also scrolls.
            for rows in [24, 3] {
                let output = format!("\r\n\r\n{PS}$ {PE}{first}\r\n{PC}> {PE}{second}");
                let mut whole = unix(rows, 40);
                wire(&mut whole, &output);
                let mut bytewise = unix(rows, 40);
                let mut scanner = crate::ansi::Scanner::new();
                for byte in output.as_bytes() {
                    let (bytes, events) = scanner.scan_ordered(std::slice::from_ref(byte));
                    bytewise.feed_ordered(&bytes, &events);
                }
                for mut tracker in [whole, bytewise] {
                    assert_eq!(tracker.command_before_cursor(), before);
                    assert_eq!(tracker.state().command, second);
                    assert!(tracker.cursor_at_command_end());
                    // The next command starts afresh.
                    wire(&mut tracker, &format!("\r\nout\r\n{PS}$ {PE}ls"));
                    assert_eq!(tracker.command_before_cursor(), "ls");
                }
            }
        }
    }

    /// #161: moving the cursor above the command line is not scrolling.
    #[test]
    fn cursor_above_the_command_leaves_it_alone() {
        let mut tracker = unix(24, 80);
        wire(&mut tracker, &format!("prev line\r\n{PS}$ {PE}git status"));
        wire(&mut tracker, "\x1b[A");
        assert_eq!(tracker.state().command, "git status");
        assert_eq!(tracker.command_before_cursor(), "");
        assert!(!tracker.cursor_at_command_end());
        assert!(!tracker.cursor_in_command());
        wire(&mut tracker, "\x1b[B");
        assert_eq!(tracker.command_before_cursor(), "git status");
        assert!(tracker.cursor_at_command_end());
    }

    /// zsh lists completions below the line and clears the screen without
    /// drawing a new prompt; both reads can end while it is elsewhere.
    #[test]
    fn command_is_found_again_where_the_shell_put_it() {
        let mut tracker = unix(12, 40);
        wire(&mut tracker, &format!("a\r\nb\r\n{PS}$ {PE}git "));
        wire(&mut tracker, "\r\nadd  branch");
        assert!(!tracker.has_prompt_anchor());
        assert_eq!(tracker.state().command, "");
        wire(&mut tracker, "\x1b[A\x1b[5D");
        assert_eq!(tracker.state().command, "git ");
        assert_eq!(tracker.command_before_cursor(), "git ");
        // Ctrl-L.
        wire(&mut tracker, "\x1b[H\x1b[2J$ git ");
        assert_eq!(tracker.command_before_cursor(), "git ");
        assert_eq!(tracker.popup_region().1, 0);
        // A program that clears the screen shows no prompt of ours.
        wire(&mut tracker, "\r\n");
        wire(&mut tracker, "\x1b[H\x1b[2Jtop - 12:00");
        assert!(!tracker.has_prompt_anchor());
    }

    /// Enter on the last row scrolls, so the cursor stays on that row while
    /// the prompt moves up. The next line is a program's, not a command.
    #[test]
    fn enter_on_the_last_row_leaves_the_command() {
        let mut tracker = unix(4, 40);
        wire(&mut tracker, &format!("a\r\nb\r\nc\r\n{PS}$ {PE}cat"));
        assert_eq!(tracker.state().command, "cat");
        wire(&mut tracker, "\r\n");
        assert!(!tracker.has_prompt_anchor());
        wire(&mut tracker, "some input");
        assert_eq!(tracker.state().command, "");
    }

    /// #162, #262, #263: after any resize the screen is what it would have
    /// been at that size from the start, and the command is still tracked.
    #[test]
    fn resized_screen_equals_one_drawn_at_that_size() {
        let lines = ["an older line of output", "你好 wide 世界 text", "", "last"];
        for command in ["git status", "git add 你好世界.txt && echo done ", ""] {
            let output = format!(
                "{}\r\n{PS}verylongprompt$ {PE}{command}",
                lines.join("\r\n")
            );
            for (rows, cols) in [(24, 80), (6, 30), (12, 9)] {
                for (new_rows, new_cols) in [(24, 80), (24, 10), (5, 17), (9, 7), (30, 16), (4, 3)]
                {
                    let mut tracker = unix(rows, cols);
                    wire(&mut tracker, &output);
                    tracker.resize(new_rows, new_cols);
                    let mut fresh = unix(new_rows, new_cols);
                    wire(&mut fresh, &output);
                    let case = format!("{command:?} {rows}x{cols} to {new_rows}x{new_cols}");
                    // Rows that had already scrolled away cannot come back.
                    let (got, want) = (screen_text(&tracker), screen_text(&fresh));
                    let used = |rows: &[String]| rows.iter().rposition(|r| !r.is_empty());
                    let (got, want) = (
                        &got[..=used(&got).unwrap_or(0)],
                        &want[..=used(&want).unwrap_or(0)],
                    );
                    let kept = got.len().min(want.len());
                    if rows == 24 {
                        assert_eq!(got, want, "{case}");
                    }
                    assert_eq!(
                        got[got.len() - kept + 1..],
                        want[want.len() - kept + 1..],
                        "{case}"
                    );
                    if fresh.has_prompt_anchor() && rows == 24 {
                        assert_eq!(tracker.state().command, command, "{case}");
                        assert_eq!(tracker.command_before_cursor(), command, "{case}");
                        assert_eq!(
                            tracker.state().cursor_row,
                            fresh.state().cursor_row,
                            "{case}"
                        );
                        assert_eq!(
                            tracker.state().cursor_col,
                            fresh.state().cursor_col,
                            "{case}"
                        );
                        assert_eq!(tracker.popup_region(), fresh.popup_region(), "{case}");
                    }
                    // The emulator's own resize left half a character behind,
                    // and this then panicked.
                    wire(&mut tracker, "x\x1b[K\x1b[1;1H\x1b[2K");
                    for row in 1..=new_rows {
                        wire(&mut tracker, &format!("\x1b[{row};{new_cols}Hy\x1b[K"));
                    }
                }
            }
        }
    }

    #[test]
    fn resize_keeps_a_cursor_inside_the_command() {
        let mut tracker = unix(24, 80);
        wire(
            &mut tracker,
            &format!("{PS}$ {PE}git commit --amend\x1b[8D"),
        );
        for cols in [12, 9, 80, 5, 40] {
            tracker.resize(24, cols);
            assert_eq!(tracker.state().command, "git commit --amend", "{cols}");
            assert_eq!(tracker.command_before_cursor(), "git commit", "{cols}");
        }
        wire(&mut tracker, "X");
        assert_eq!(tracker.command_before_cursor(), "git commitX");
    }

    /// Full-screen programs redraw themselves; the main screen behind them
    /// has to come back whole.
    #[test]
    fn resize_behind_a_full_screen_program_keeps_the_main_screen() {
        let mut tracker = unix(10, 40);
        wire(
            &mut tracker,
            &format!("你好 output\r\n{PS}$ {PE}vim\r\n\x1b[?1049h你好你好"),
        );
        tracker.resize(8, 7);
        assert!(tracker.terminal_app_active());
        wire(&mut tracker, "\x1b[H\x1b[2J你好\x1b[1;7Hx\x1b[K\x1b[?1049l");
        assert_eq!(screen_text(&tracker)[..3], ["你好 ou", "tput", "$ vim"]);
        wire(&mut tracker, &format!("{PS}$ {PE}git"));
        assert!(!tracker.terminal_app_active());
        assert_eq!(tracker.state().command, "git");
    }

    /// #263: the terminal says where its cursor is, and the tracker follows.
    #[test]
    fn shifting_rows_moves_prompt_and_output_together() {
        let mut tracker = unix(6, 40);
        wire(
            &mut tracker,
            &format!("one\r\ntwo\r\n{PS}first\r\n$ {PE}git ch"),
        );
        tracker.resize(12, 40);
        assert_eq!(tracker.popup_region(), (2, 3));
        // Growing pulled five rows out of the scrollback.
        tracker.shift_rows(5);
        assert_eq!(tracker.popup_region(), (7, 8));
        assert_eq!(tracker.state().cursor_row, 8);
        assert_eq!(tracker.command_before_cursor(), "git ch");
        assert_eq!(
            screen_text(&tracker)[5..9],
            ["one", "two", "first", "$ git ch"]
        );
        tracker.shift_rows(-6);
        assert_eq!(tracker.popup_region(), (1, 2));
        assert_eq!(screen_text(&tracker)[..3], ["two", "first", "$ git ch"]);
        wire(&mut tracker, "e");
        assert_eq!(tracker.command_before_cursor(), "git che");
    }

    /// #261: zsh's RPROMPT and fish's right prompt are not the command.
    #[test]
    fn right_hand_prompt_is_not_part_of_the_command() {
        let mut tracker = unix(24, 40);
        // zsh stops one column short of the edge, fish does not.
        for (edge, right) in [(39, "main 12:30"), (40, "main 12:30"), (39, "世界")] {
            let width = unicode_width::UnicodeWidthStr::width(right);
            let start = edge - width;
            wire(
                &mut tracker,
                &format!("\r\n{PS}$ {PE}\x1b7\x1b[{}G{right}\x1b8", start + 1),
            );
            for typed in ["", "g", "gi", "git", "git "] {
                if let Some(ch) = typed.chars().last() {
                    wire(&mut tracker, &ch.to_string());
                }
                assert_eq!(tracker.state().command, typed, "{right}");
                assert!(tracker.cursor_at_command_end(), "{right} {typed:?}");
                assert_eq!(
                    tracker.room_before_right_prompt(),
                    Some(start - 2 - typed.len() - 1),
                    "{right} {typed:?}"
                );
            }
            // Still told apart when the command is right next to it.
            let rest = "x".repeat(start - 2 - 4 - 1);
            wire(&mut tracker, &rest);
            assert_eq!(tracker.state().command, format!("git {rest}"));
            assert_eq!(tracker.room_before_right_prompt(), Some(0));
            // With the cursor back in the command, what follows is still text.
            wire(&mut tracker, "\x1b[3D");
            assert_eq!(tracker.state().command, format!("git {rest}"));
            assert!(!tracker.cursor_at_command_end());
        }
        // Text that merely has a gap in it is not a prompt.
        wire(&mut tracker, &format!("\r\n{PS}$ {PE}echo a      b\x1b[8D"));
        assert_eq!(tracker.state().command, "echo a      b");
        assert_eq!(tracker.room_before_right_prompt(), None);
    }

    /// #266: several characters can share a cell.
    #[test]
    fn combining_characters_are_counted_as_characters() {
        for text in [
            "cat e\u{301}te\u{301}",
            "rm ❤\u{fe0f}.txt",
            "ls 👨\u{200d}👩\u{200d}👧 ",
        ] {
            let mut tracker = unix(24, 80);
            wire(&mut tracker, &format!("{PS}$ {PE}{text}"));
            assert_eq!(tracker.command_before_cursor(), text);
            assert_eq!(tracker.state().cursor_offset, text.chars().count());
            assert!(tracker.cursor_at_command_end());
            wire(&mut tracker, "x\x1b[D");
            assert_eq!(tracker.state().command, format!("{text}x"));
            assert_eq!(tracker.command_before_cursor(), text);
        }
    }

    /// #272: counts beyond the screen size do no extra work, wherever a read
    /// boundary falls.
    #[test]
    fn huge_counts_are_limited_to_the_screen() {
        let started = std::time::Instant::now();
        for (huge, plain) in [
            ("\x1b[65535@", "\x1b[20@"),
            ("\x1b[99999999999L", "\x1b[8L"),
            ("\x1b[65535T", "\x1b[8T"),
            ("\x1b[3@", "\x1b[3@"),
            ("\x1b[5;65535@", "\x1b[5@"),
            ("\x1b]0;[65535@\x07", ""),
        ] {
            let paint = |sequence: &str, split: usize| {
                let mut tracker = unix(8, 20);
                let output = format!("{sequence}end");
                for read in [
                    "one\r\ntwo\r\nthree\x1b[2;2H",
                    &output[..split],
                    &output[split..],
                ] {
                    tracker.feed(read.as_bytes(), &[]);
                }
                screen_text(&tracker)
            };
            for split in 0..=huge.len() {
                assert_eq!(paint(huge, split), paint(plain, 0), "{huge:?} at {split}");
            }
        }
        assert!(started.elapsed() < std::time::Duration::from_secs(10));
    }

    /// #262: whatever the emulator chokes on, the session goes on.
    #[test]
    fn emulator_panic_costs_one_line_only() {
        let mut tracker = unix(5, 10);
        wire(&mut tracker, &format!("{PS}$ {PE}git"));
        // A wide character on a screen one column wide.
        tracker.cols = 1;
        tracker.parser = vt100::Parser::new(5, 1, 0);
        wire(&mut tracker, "你你");
        assert!(!emulating());
        assert!(!tracker.has_prompt_anchor());
        tracker.resize(5, 10);
        wire(&mut tracker, &format!("\r\n{PS}$ {PE}git"));
        assert_eq!(tracker.state().command, "git");
    }

    /// A wide character that does not fit in the last column moves to the
    /// next row and leaves that column empty.
    #[test]
    fn command_wrapped_at_a_wide_character_is_one_line() {
        for cols in 8..20 {
            let mut tracker = unix(24, cols);
            wire(&mut tracker, &format!("{PS}$ {PE}"));
            let mut typed = String::new();
            for ch in "git add 你好世界.txt 日本語 done".chars() {
                typed.push(ch);
                wire(&mut tracker, &ch.to_string());
                assert_eq!(tracker.state().command, typed, "{cols} columns");
                assert!(tracker.cursor_at_command_end(), "{cols} columns");
            }
        }
    }
}
