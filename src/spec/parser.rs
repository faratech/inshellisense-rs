//! Tokenizer — Rust port of inshellisense's lex() from
//! upstream inshellisense's `src/runtime/parser.ts`.
//!
//! Long options with `=` (`--foo=bar`) split at `=` — but only in a word that
//! starts with `-`; upstream parser.ts splits ANY word at `=`, killing
//! completion for `VAR=value cmd` lines (#53). Combined shorts stay joined.
//! Unclosed quotes at EOL emit a token with `complete = false`.
//!
//! Escape and quote characters are shell-dependent (#81): POSIX shells use
//! `\`, PowerShell uses `` ` `` (and does not treat it as a quote), cmd uses
//! `^`. The default remains the POSIX behavior for parity tests.
//!
//! We take only the last segment of a compound command (split on `||`/`&&`/
//! `;`/`|`/`&`) for suggestion purposes, matching parseCommand(). Unlike
//! upstream, an open `$(`, `(`, `<(` or backtick starts a segment of its own,
//! and redirections are not arguments. Both steps read the line through one
//! `Scanner`, so they agree on what is quoted.

use std::sync::{Arc, OnceLock};

/// Which family of escape/quote rules to tokenize with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ShellFlavor {
    /// bash/zsh/xonsh/nushell: `'` `"` `` ` `` quote, `\` escapes.
    #[default]
    Posix,
    /// fish: `'` and `"` quote; backslashes can escape single quotes too.
    Fish,
    /// pwsh/PowerShell: `'` `"` quote, `` ` `` escapes (NOT a quote char).
    PowerShell,
    /// cmd.exe: `"` quotes, `^` escapes.
    Cmd,
}

impl ShellFlavor {
    fn esc(self) -> char {
        match self {
            Self::Posix | Self::Fish => '\\',
            Self::PowerShell => '`',
            Self::Cmd => '^',
        }
    }

    fn is_quote(self, ch: char) -> bool {
        match self {
            Self::Posix => ch == '\'' || ch == '"' || ch == '`',
            Self::Fish | Self::PowerShell => ch == '\'' || ch == '"',
            // cmd.exe has no single-quote string syntax; `'…'` stays literal.
            Self::Cmd => ch == '"',
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CommandToken {
    pub token: String,
    pub complete: bool,
    pub is_option: bool,
    pub is_quoted: bool,
    pub is_quote_continued: bool,
    pub is_persistent: bool,
    /// Set on every token that follows a bare `--` in the stream. Treated as
    /// positional-only by the resolver (a small improvement beyond the
    /// upstream TS parser).
    pub is_raw: bool,
    /// Number of characters this token occupies on the command line,
    /// INCLUDING surrounding quote characters (`"checkout` → 9, `"a b"` → 5).
    /// Differs from `token.len()` for quoted/escaped tokens. Mirrors
    /// upstream's `tokenLength` used for replacement math.
    pub token_length: usize,
    /// Set on an option token whose value was attached with `=`
    /// (`--opt=value`). Distinguishes it from `--opt value`, which the
    /// resolver must not treat as an attached value for a
    /// `requiresSeparator` option.
    pub separated: bool,
    /// The shell word before `=` splitting. Required option arguments consume
    /// this word as data, while ordinary options retain the split tokens.
    pub unsplit: Option<Box<UnsplitToken>>,
    /// The file name being typed after a redirection such as `>`. Always the
    /// last token: finished redirections are left out of the stream.
    pub is_redirect_target: bool,
    /// See [`CommandToken::tail_from`].
    tail: OnceLock<Box<CommandToken>>,
}

impl CommandToken {
    /// The part of an unquoted word from byte `at` on, as a token of its own:
    /// `al` in `-D:al`, `/tmp` in `if=/tmp`. The resolver decides where a word
    /// divides, so the result is stored here for it to borrow.
    pub(crate) fn tail_from(&self, at: usize) -> &CommandToken {
        self.tail.get_or_init(|| {
            Box::new(CommandToken {
                token: self.token[at..].to_owned(),
                complete: self.complete,
                token_length: self
                    .token_length
                    .saturating_sub(self.token[..at].chars().count()),
                ..Default::default()
            })
        })
    }
}

#[derive(Debug, Clone)]
pub struct UnsplitToken {
    word: Arc<str>,
    offset: usize,
    token_length: usize,
    complete: bool,
    parts: usize,
    token: OnceLock<CommandToken>,
}

impl PartialEq for UnsplitToken {
    fn eq(&self, other: &Self) -> bool {
        self.word == other.word
            && self.offset == other.offset
            && self.token_length == other.token_length
            && self.complete == other.complete
            && self.parts == other.parts
    }
}

impl Eq for UnsplitToken {}

impl UnsplitToken {
    pub(crate) fn token(&self) -> &CommandToken {
        self.token.get_or_init(|| CommandToken {
            token: self.word[self.offset..].to_owned(),
            complete: self.complete,
            token_length: self.token_length,
            ..Default::default()
        })
    }

    pub(crate) fn parts(&self) -> usize {
        self.parts
    }
}

/// Parse a command line into tokens for the *last* pipeline segment.
pub fn parse_command(line: &str) -> Vec<CommandToken> {
    parse_command_for(line, ShellFlavor::Posix)
}

/// Tokenize with a specific shell's escape/quote rules (#81).
pub fn parse_command_for(line: &str, flavor: ShellFlavor) -> Vec<CommandToken> {
    let last = last_segment(line, flavor).trim_start();
    let (mut tokens, spans) = lex_with(last, flavor);
    retain_unsplit_words(&mut tokens, &spans, last);
    mark_raw_after_dashdash(&mut tokens);
    tokens
}

fn last_segment(line: &str, flavor: ShellFlavor) -> &str {
    &line[segment_start(line, flavor)..]
}

/// Is `token` a leading `NAME=value` assignment, as in `LANG=C git log`?
fn is_assignment(token: &CommandToken, flavor: ShellFlavor) -> bool {
    if token.is_quoted || matches!(flavor, ShellFlavor::PowerShell | ShellFlavor::Cmd) {
        return false;
    }
    let Some((name, _)) = token.token.split_once('=') else {
        return false;
    };
    // `NAME+=value` appends, `NAME[key]=value` sets an array element.
    let name = name.strip_suffix('+').unwrap_or(name);
    let name = match name.split_once('[') {
        Some((array, key)) if key.ends_with(']') => array,
        Some(_) => return false,
        None => name,
    };
    name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// How many assignments precede the command word (#152).
pub(crate) fn leading_assignments(tokens: &[CommandToken], flavor: ShellFlavor) -> usize {
    tokens
        .iter()
        .take_while(|token| is_assignment(token, flavor))
        .count()
}

/// Byte range of the active segment's command word, past any assignments and
/// redirections in front of it.
pub(crate) fn command_word(line: &str, flavor: ShellFlavor) -> Option<std::ops::Range<usize>> {
    let segment = last_segment(line, flavor).trim_start();
    let offset = line.len() - segment.len();
    let (tokens, spans) = lex_with(segment, flavor);
    let at = leading_assignments(&tokens, flavor);
    if tokens.get(at)?.is_redirect_target {
        return None;
    }
    let (start, end) = spans[at];
    Some(offset + start..offset + end)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Frame {
    /// Inside quotes opened by this character.
    Quote(char),
    /// Inside a command substitution, subshell or process substitution that
    /// this character closes. Its content is code again.
    Group(char),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Nesting {
    Unchanged,
    Opened(Frame),
    Closed(Frame),
}

/// Follows quotes, escapes and groups through a command line, one character at
/// a time. It only moves forward: looking back over every preceding escape run
/// made a long pasted run quadratic (#121).
struct Scanner {
    flavor: ShellFlavor,
    stack: Vec<Frame>,
    escape_pending: bool,
    /// The next character is the second half of PowerShell's `''`.
    doubled: bool,
}

impl Scanner {
    fn new(flavor: ShellFlavor) -> Self {
        Self {
            flavor,
            stack: Vec::new(),
            escape_pending: false,
            doubled: false,
        }
    }

    /// Outside quotes, at any group depth.
    fn in_code(&self) -> bool {
        !matches!(self.stack.last(), Some(Frame::Quote(_)))
    }

    /// Take the next character. `prev` is the one before it unless that was
    /// escaped. `subshell` says whether a bare `(` may open a group here.
    /// Returns whether `ch` was escaped, and what it opened or closed.
    fn step(
        &mut self,
        ch: char,
        prev: Option<char>,
        next: Option<char>,
        subshell: bool,
    ) -> (bool, Nesting) {
        let escaped = std::mem::take(&mut self.escape_pending);
        if std::mem::take(&mut self.doubled) {
            return (true, Nesting::Unchanged);
        }
        let top = self.stack.last().copied();
        // POSIX and PowerShell single quotes treat the escape character
        // literally. PowerShell embeds an apostrophe by doubling it.
        if top == Some(Frame::Quote('\'')) && self.flavor != ShellFlavor::Fish {
            if ch != '\'' {
                return (false, Nesting::Unchanged);
            }
            if self.flavor == ShellFlavor::PowerShell && next == Some('\'') {
                self.doubled = true;
                return (false, Nesting::Unchanged);
            }
            return (false, self.close());
        }
        if escaped {
            return (true, Nesting::Unchanged);
        }
        if ch == self.flavor.esc() {
            self.escape_pending = true;
            return (false, Nesting::Unchanged);
        }
        let backtick = ch == '`' && self.flavor == ShellFlavor::Posix;
        let nesting = match top {
            Some(Frame::Quote(quote)) => {
                if ch == quote {
                    self.close()
                } else if quote == '"' && backtick {
                    self.open(Frame::Group('`'))
                } else if quote == '"'
                    && ch == '('
                    && prev == Some('$')
                    && self.flavor != ShellFlavor::Cmd
                {
                    self.open(Frame::Group(')'))
                } else {
                    Nesting::Unchanged
                }
            }
            Some(Frame::Group(closer)) if ch == closer => self.close(),
            _ if backtick => self.open(Frame::Group('`')),
            _ if self.flavor.is_quote(ch) => self.open(Frame::Quote(ch)),
            _ if ch == '(' && subshell => self.open(Frame::Group(')')),
            _ => Nesting::Unchanged,
        };
        (false, nesting)
    }

    fn open(&mut self, frame: Frame) -> Nesting {
        self.stack.push(frame);
        Nesting::Opened(frame)
    }

    fn close(&mut self) -> Nesting {
        self.stack.pop().map_or(Nesting::Unchanged, Nesting::Closed)
    }
}

/// Byte index at which the command being typed starts: past the last compound
/// delimiter, or inside the innermost substitution that is still open (#181).
pub(crate) fn segment_start(line: &str, flavor: ShellFlavor) -> usize {
    let mut scanner = Scanner::new(flavor);
    let mut chars = line.char_indices().peekable();
    let mut start = 0;
    // Where the enclosing segments started, one for each open frame.
    let mut outer = Vec::new();
    let mut prev = None;
    while let Some((byte, ch)) = chars.next() {
        let next = chars.peek().map(|(_, next)| *next);
        // cmd groups commands with `(`, but it is an ordinary character in an
        // argument: `cd C:\foo(1)`.
        let subshell = flavor != ShellFlavor::Cmd
            || (ch == '(' && line[start..byte].chars().all(char::is_whitespace));
        let end = byte + ch.len_utf8();
        let (escaped, nesting) = scanner.step(ch, prev, next, subshell);
        match nesting {
            Nesting::Opened(frame) => {
                outer.push(start);
                if matches!(frame, Frame::Group(_)) {
                    start = end;
                }
            }
            Nesting::Closed(_) => start = outer.pop().unwrap_or(0),
            Nesting::Unchanged if !escaped && scanner.in_code() => {
                let separates = match ch {
                    ';' => true,
                    // `>|` writes over a file that noclobber protects.
                    '|' => prev != Some('>'),
                    '&' => ampersand_separates(prev, next, flavor),
                    _ => false,
                };
                if separates {
                    start = end;
                }
            }
            Nesting::Unchanged => {}
        }
        prev = (!escaped).then_some(ch);
    }
    start
}

/// `a & b` and `a && b` separate commands; `2>&1` and `&>file` redirect (#180).
fn ampersand_separates(prev: Option<char>, next: Option<char>, flavor: ShellFlavor) -> bool {
    if matches!(prev, Some('>' | '<')) || next == Some('>') {
        return false;
    }
    // fish keeps `a&b` as one word.
    flavor != ShellFlavor::Fish
        || prev == Some('&')
        || next.is_none_or(|c| c.is_whitespace() || matches!(c, '&' | '|' | ';'))
}

/// One character of a segment, as the tokenizer needs it.
struct LexChar {
    byte: usize,
    ch: char,
    escaped: bool,
    /// Inside quotes or a substitution, delimiters included.
    nested: bool,
    /// Closes the outermost quotes or substitution.
    closes: bool,
    /// Not part of the word's value: a quote, or an escape before a space or
    /// quote.
    syntax: bool,
}

fn lex_chars(command: &str, flavor: ShellFlavor) -> Vec<LexChar> {
    let mut scanner = Scanner::new(flavor);
    let mut out: Vec<LexChar> = Vec::with_capacity(command.len());
    let mut chars = command.char_indices().peekable();
    let mut prev = None;
    while let Some((byte, ch)) = chars.next() {
        let next = chars.peek().map(|(_, next)| *next);
        let outer = scanner.stack.first().copied();
        let depth = scanner.stack.len();
        let doubled = scanner.doubled;
        let (escaped, nesting) = scanner.step(ch, prev, next, flavor != ShellFlavor::Cmd);
        let quote = match outer {
            Some(Frame::Quote(quote)) if depth == 1 => Some(quote),
            _ => None,
        };
        // Escapes are only undone where the shell would, and not inside a
        // substitution, whose text is left alone.
        if escaped
            && !doubled
            && (quote == Some(ch) || (depth == 0 && (ch == ' ' || flavor.is_quote(ch))))
            && let Some(escape) = out.last_mut()
        {
            escape.syntax = true;
        }
        let syntax = doubled
            || match nesting {
                Nesting::Opened(Frame::Quote(_)) => depth == 0,
                Nesting::Closed(Frame::Quote(_)) => depth == 1,
                _ => false,
            };
        out.push(LexChar {
            byte,
            ch,
            escaped,
            nested: depth > 0 || !scanner.stack.is_empty(),
            closes: depth > 0 && scanner.stack.is_empty(),
            syntax,
        });
        prev = (!escaped).then_some(ch);
    }
    out
}

/// A redirection operator starting at `at`: its length, and whether a file name
/// follows it (a here-document delimiter or descriptor otherwise).
fn redirect_at(chars: &[LexChar], at: usize, flavor: ShellFlavor) -> Option<(usize, bool)> {
    let plain = |i: usize| {
        chars
            .get(i)
            .filter(|c| !c.nested && !c.escaped)
            .map(|c| c.ch)
    };
    let mut i = at;
    match plain(i)? {
        '&' if plain(i + 1) == Some('>') => i += 1,
        '*' if flavor == ShellFlavor::PowerShell && plain(i + 1) == Some('>') => i += 1,
        _ => {
            while plain(i).is_some_and(|c| c.is_ascii_digit()) {
                i += 1;
            }
        }
    }
    let direction = plain(i).filter(|c| matches!(c, '<' | '>'))?;
    i += 1;
    // `<(cmd)` and `>(cmd)` are words, not redirections.
    if flavor == ShellFlavor::Posix && chars.get(i).is_some_and(|c| c.nested && c.ch == '(') {
        return None;
    }
    let file = match (direction, plain(i)) {
        ('>', Some('>' | '|')) | ('<', Some('>')) => {
            i += 1;
            true
        }
        ('>', Some('?')) if flavor == ShellFlavor::Fish => {
            i += 1;
            true
        }
        (_, Some('&')) => {
            i += 1;
            false
        }
        ('<', Some('<')) => {
            i += 1;
            if matches!(plain(i), Some('<' | '-')) {
                i += 1;
            }
            false
        }
        _ => true,
    };
    Some((i - at, file))
}

/// Tokens of one segment, and the bytes each one spans.
fn lex_with(command: &str, flavor: ShellFlavor) -> (Vec<CommandToken>, Vec<(usize, usize)>) {
    let mut tokens: Vec<CommandToken> = Vec::new();
    let mut spans = Vec::new();
    let chars = lex_chars(command, flavor);
    let len = chars.len();
    let byte = |at: usize| chars.get(at).map_or(command.len(), |c| c.byte);
    let blank = |at: usize| {
        let c = &chars[at];
        !c.nested && !c.escaped && c.ch.is_whitespace()
    };
    // Where the word starting at `from` ends.
    let word_end = |from: usize| {
        (from..len)
            .find(|&at| {
                blank(at)
                    || (matches!(chars[at].ch, '<' | '>' | '&')
                        && redirect_at(&chars, at, flavor).is_some())
            })
            .unwrap_or(len)
    };
    let value = |from: usize, to: usize| -> String {
        chars[from..to]
            .iter()
            .filter(|c| !c.syntax)
            .map(|c| c.ch)
            .collect()
    };

    let mut at = 0;
    // Found once per word: a word splits at every `=`, and looking for its end
    // again each time made a long run of them quadratic.
    let mut end = 0;
    while at < len {
        if blank(at) {
            at += 1;
            continue;
        }

        if let Some((operator, file)) = redirect_at(&chars, at, flavor) {
            at += operator;
            while at < len && blank(at) {
                at += 1;
            }
            end = if at < len { word_end(at) } else { len };
            // A finished redirection says nothing about the command's own
            // arguments (#182).
            if end == len {
                if file {
                    let quoted = at < len && chars[at].nested && flavor.is_quote(chars[at].ch);
                    tokens.push(CommandToken {
                        token: value(at, len),
                        is_quoted: quoted,
                        is_redirect_target: true,
                        token_length: len - at,
                        ..Default::default()
                    });
                    spans.push((byte(at), command.len()));
                }
                break;
            }
            at = end;
            continue;
        }

        if at >= end {
            end = word_end(at);
        }
        let first = &chars[at];
        if first.nested && flavor.is_quote(first.ch) {
            let close = (at + 1..end).find(|&i| chars[i].closes);
            let continued = close.is_some_and(|close| close + 1 < end);
            let token = if continued {
                // `"hello"world` — quotes are only part of the word.
                value(at, end)
            } else {
                let content = &command[byte(at + 1)..byte(close.unwrap_or(end))];
                decode_quoted(content.to_owned(), flavor, first.ch)
            };
            tokens.push(CommandToken {
                token,
                complete: end < len,
                is_quoted: true,
                is_quote_continued: continued,
                token_length: end - at,
                ..Default::default()
            });
            spans.push((byte(at), byte(end)));
            at = end;
            continue;
        }

        let is_option = first.ch == '-';
        // Upstream parser.ts:100 splits on an unguarded `=`, so any word
        // containing one (e.g. `FOO=bar` in `env FOO=bar git ch`) is chopped
        // into a phantom option plus an overlapping duplicate, and completion
        // returns nothing (#53). We deliberately diverge: only a flag splits
        // at `=`, which is the intended `--foo=bar` semantics.
        let equals = (at..end)
            .find(|&i| is_option && chars[i].ch == '=' && !chars[i].nested && !chars[i].escaped);
        let stop = equals.unwrap_or(end);
        tokens.push(CommandToken {
            token: value(at, stop),
            complete: stop < len,
            is_option,
            token_length: stop - at,
            // Only an `=` attaches the value to the option token.
            separated: equals.is_some(),
            ..Default::default()
        });
        spans.push((byte(at), byte(stop)));
        at = stop;
        if equals.is_some() {
            at += 1;
            if at == len {
                tokens.push(CommandToken::default());
                spans.push((command.len(), command.len()));
            }
        }
    }

    (tokens, spans)
}

fn retain_unsplit_words(tokens: &mut [CommandToken], spans: &[(usize, usize)], command: &str) {
    let mut start = 0;
    while start < tokens.len() {
        if !tokens[start].separated {
            start += 1;
            continue;
        }
        let mut end = start;
        let mut word = String::new();
        loop {
            word.push_str(&tokens[end].token);
            if !tokens[end].separated {
                break;
            }
            word.push('=');
            if end + 1 >= tokens.len() || spans[end + 1].0 != spans[end].1 + 1 {
                break;
            }
            end += 1;
        }
        let raw_end = spans[end].1 + usize::from(tokens[end].separated);
        let complete = if tokens[end].separated {
            raw_end < command.len()
        } else {
            tokens[end].complete
        };
        let mut token_length = command[spans[start].0..raw_end].chars().count();
        let word: Arc<str> = word.into();
        let mut offset = 0;
        let group_len = end - start + 1;
        for (part, token) in tokens[start..=end].iter_mut().enumerate() {
            if token.separated {
                token.unsplit = Some(Box::new(UnsplitToken {
                    word: Arc::clone(&word),
                    offset,
                    token_length,
                    complete,
                    parts: group_len - part,
                    token: OnceLock::new(),
                }));
            }
            offset += token.token.len() + usize::from(token.separated);
            token_length =
                token_length.saturating_sub(token.token_length + usize::from(token.separated));
        }
        start = end + 1;
    }
}

fn decode_quoted(token: String, flavor: ShellFlavor, quote: char) -> String {
    if flavor == ShellFlavor::PowerShell && quote == '\'' {
        token.replace("''", "'")
    } else {
        token
    }
}

fn mark_raw_after_dashdash(tokens: &mut [CommandToken]) {
    let mut after = false;
    for t in tokens.iter_mut() {
        if after {
            t.is_raw = true;
            t.is_option = false;
        } else if t.token == "--" && t.complete {
            after = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn toks(line: &str) -> Vec<String> {
        parse_command(line).into_iter().map(|t| t.token).collect()
    }

    #[test]
    fn simple_split() {
        assert_eq!(toks("git status"), vec!["git", "status"]);
    }

    #[test]
    fn long_option_with_equals_splits() {
        // inshellisense behavior: --foo=bar → ["--foo", "bar"]
        let got = toks("cargo build --target=wasm32");
        assert_eq!(got, vec!["cargo", "build", "--target", "wasm32"]);
    }

    #[test]
    fn attached_word_provenance_preserves_spans_without_joining_whitespace() {
        for (line, value, length, parts, complete) in [
            ("cmd --flag=va", "--flag=va", 9, 2, false),
            ("cmd --flag=\"va lue\" ", "--flag=va lue", 15, 2, true),
            ("cmd --flag= value", "--flag=", 7, 1, true),
            ("cmd --outer=--flag=va", "--outer=--flag=va", 17, 3, false),
        ] {
            let tokens = parse_command(line);
            let word = tokens[1].unsplit.as_ref().unwrap();
            assert_eq!(word.token().token, value, "{line}");
            assert_eq!(word.token().token_length, length, "{line}");
            assert_eq!(word.parts(), parts, "{line}");
            assert_eq!(word.token().complete, complete, "{line}");
        }
        let tokens = parse_command("cmd --outer=--flag=va");
        let suffix = tokens[2].unsplit.as_ref().unwrap();
        assert_eq!(suffix.token().token, "--flag=va");
        assert_eq!(suffix.token().token_length, 9);
        assert_eq!(suffix.parts(), 2);
    }

    #[test]
    fn nested_attached_words_share_provenance_storage() {
        let line = format!("cmd {}value", "--flag=".repeat(8_000));
        let tokens = parse_command(&line);
        assert_eq!(tokens.len(), 8_002);
        let first = tokens[1].unsplit.as_ref().unwrap();
        let last = tokens[8_000].unsplit.as_ref().unwrap();
        assert!(Arc::ptr_eq(&first.word, &last.word));
        assert_eq!(last.token().token, "--flag=value");
    }

    /// A `=` inside a plain word must NOT split it into a phantom option plus
    /// an overlapping duplicate (#53): `env FOO=bar git ch` used to tokenize
    /// as [env, FOO(option), FOO=bar, git, ch] and completion died.
    #[test]
    fn equals_in_plain_word_stays_whole() {
        let tokens = parse_command("env FOO=bar git ch ");
        let names: Vec<&str> = tokens.iter().map(|t| t.token.as_str()).collect();
        assert_eq!(names, vec!["env", "FOO=bar", "git", "ch"]);
        assert!(tokens[1].complete && !tokens[1].is_option);
    }

    /// PowerShell escapes whitespace with a backtick, not a backslash (#81).
    #[test]
    fn powershell_backtick_escape() {
        let tokens = parse_command_for("Get-ChildItem my` file", ShellFlavor::PowerShell);
        let last = tokens.last().unwrap();
        assert_eq!(last.token, "my file");
        assert!(!last.complete);
        // …and the backtick is not a quote character in PowerShell.
        let tokens = parse_command_for("echo `x", ShellFlavor::PowerShell);
        assert_eq!(tokens.last().unwrap().token, "`x");
    }

    /// cmd.exe escapes whitespace with a caret (#81).
    #[test]
    fn cmd_caret_escape() {
        let tokens = parse_command_for("dir my^ file", ShellFlavor::Cmd);
        let last = tokens.last().unwrap();
        assert_eq!(last.token, "my file");
        assert!(!last.complete);
        // Single quotes are literal characters in cmd.exe, not quotes.
        let tokens = parse_command_for("dir 'a b'", ShellFlavor::Cmd);
        let names: Vec<&str> = tokens.iter().map(|t| t.token.as_str()).collect();
        assert_eq!(names, vec!["dir", "'a", "b'"]);
    }

    #[test]
    fn single_quoted_escape_char_is_literal() {
        for (line, flavor) in [
            (r"echo 'a\' | git ch", ShellFlavor::Posix),
            (r"echo 'a\' ; git ch", ShellFlavor::Posix),
            ("echo 'a`' | git ch", ShellFlavor::PowerShell),
        ] {
            let tokens = parse_command_for(line, flavor);
            assert_eq!(
                tokens.iter().map(|t| t.token.as_str()).collect::<Vec<_>>(),
                vec!["git", "ch"],
                "{line}"
            );
        }
        assert_eq!(toks(r"echo 'a\' next"), vec!["echo", "a\\", "next"]);
    }

    #[test]
    fn powershell_doubled_single_quotes_keep_literal_apostrophes() {
        for (line, expected) in [
            ("echo 'it''s | still quoted'", "it's | still quoted"),
            ("echo 'it''s'", "it's"),
            ("echo 'it''s", "it's"),
            ("echo 'it''s'continued", "it'scontinued"),
        ] {
            let tokens = parse_command_for(line, ShellFlavor::PowerShell);
            assert_eq!(tokens.len(), 2, "{line}");
            assert_eq!(tokens[1].token, expected, "{line}");
        }
        let tokens = parse_command_for("echo 'it''s | text' | git ch", ShellFlavor::PowerShell);
        assert_eq!(
            tokens.iter().map(|t| t.token.as_str()).collect::<Vec<_>>(),
            vec!["git", "ch"]
        );
    }

    #[test]
    fn fish_keeps_single_quote_escapes_and_literal_backticks() {
        let tokens = parse_command_for(r"echo 'a\'|b' | git ch", ShellFlavor::Fish);
        assert_eq!(
            tokens.iter().map(|t| t.token.as_str()).collect::<Vec<_>>(),
            vec!["git", "ch"]
        );
        let tokens = parse_command_for(r"echo 'a\' | git ch", ShellFlavor::Fish);
        assert_eq!(tokens[0].token, "echo");
        let tokens = parse_command_for("echo `literal | git ch", ShellFlavor::Fish);
        assert_eq!(tokens[0].token, "git");
    }

    #[test]
    fn long_escape_runs_preserve_separator_parity() {
        for (esc, flavor) in [
            ('\\', ShellFlavor::Posix),
            ('`', ShellFlavor::PowerShell),
            ('^', ShellFlavor::Cmd),
        ] {
            let even = format!("echo {}| git ch", esc.to_string().repeat(16_000));
            assert_eq!(parse_command_for(&even, flavor)[0].token, "git");
            let odd = format!("echo {}| git ch", esc.to_string().repeat(16_001));
            assert_eq!(parse_command_for(&odd, flavor)[0].token, "echo");
        }
    }

    #[test]
    fn combined_shorts_stay_joined() {
        assert_eq!(toks("tar -xzf a.tar.gz"), vec!["tar", "-xzf", "a.tar.gz"]);
    }

    #[test]
    fn unclosed_quote_is_incomplete() {
        let got = parse_command("git commit -m \"hello");
        assert_eq!(got.last().unwrap().token, "hello");
        assert!(!got.last().unwrap().complete);
    }

    #[test]
    fn trailing_space_emits_no_tail_token() {
        let ts = parse_command("git ");
        assert_eq!(ts.len(), 1);
        assert!(ts[0].complete);
    }

    #[test]
    fn partial_word_incomplete() {
        let ts = parse_command("git ch");
        assert_eq!(ts.len(), 2);
        assert!(!ts[1].complete);
    }

    #[test]
    fn pipe_takes_last_segment() {
        assert_eq!(toks("ls -la | grep foo"), vec!["grep", "foo"]);
    }

    /// #100: separators inside quotes are literal text, not delimiters.
    #[test]
    fn quoted_separator_does_not_split_segment() {
        assert_eq!(
            toks("git commit -m \"a;b\" --am"),
            vec!["git", "commit", "-m", "a;b", "--am"]
        );
        assert_eq!(toks("echo \"a|b\" x"), vec!["echo", "a|b", "x"]);
        // A real top-level separator still splits.
        assert_eq!(toks("echo \"a;b\" | grep foo"), vec!["grep", "foo"]);
    }

    /// #101: `"a\\"` closes — the backslash before the quote is itself
    /// escaped, so the following token is a new token, not string content.
    #[test]
    fn escaped_backslash_lets_quote_close() {
        assert_eq!(
            toks(r#"git commit -m "a\\" --am"#),
            vec!["git", "commit", "-m", "a\\\\", "--am"]
        );
        // An odd run still escapes the quote: the string is unterminated.
        let ts = parse_command(r#"git commit -m "a\" --am"#);
        assert!(!ts.last().unwrap().complete);
    }

    #[test]
    fn double_dash_marks_raw() {
        let ts = parse_command("git log -- file1 file2");
        assert!(ts.iter().find(|t| t.token == "file1").unwrap().is_raw);
        assert!(ts.iter().find(|t| t.token == "file2").unwrap().is_raw);
    }

    #[test]
    fn quoted_string() {
        let ts = parse_command("git commit -m \"hello world\"");
        let msg = ts.last().unwrap();
        assert_eq!(msg.token, "hello world");
        assert!(msg.is_quoted);
    }

    // ── Upstream parser.test.ts parity (63 cases) ──────────────

    #[test]
    fn flag_with_value() {
        assert_eq!(toks("cmd --flag value"), vec!["cmd", "--flag", "value"]);
    }

    #[test]
    fn flag_equals_value() {
        assert_eq!(toks("cmd --flag=value"), vec!["cmd", "--flag", "value"]);
    }

    #[test]
    fn flag_equals_single_quoted() {
        assert_eq!(toks("cmd --flag='value' "), vec!["cmd", "--flag", "value"]);
    }

    #[test]
    fn flag_equals_double_quoted() {
        assert_eq!(
            toks("cmd --flag=\"value\" "),
            vec!["cmd", "--flag", "value"]
        );
    }

    #[test]
    fn single_quoted_arg() {
        assert_eq!(toks("cmd 'value' "), vec!["cmd", "value"]);
    }

    #[test]
    fn bare_value_arg() {
        assert_eq!(toks("cmd value "), vec!["cmd", "value"]);
    }

    #[test]
    fn short_flag_alone() {
        let ts = parse_command("cmd -f");
        assert_eq!(ts.len(), 2);
        assert!(ts[1].is_option);
    }

    #[test]
    fn short_flag_equals_value() {
        assert_eq!(toks("cmd -f=value "), vec!["cmd", "-f", "value"]);
    }

    #[test]
    fn short_flag_space_value() {
        assert_eq!(toks("cmd -f value "), vec!["cmd", "-f", "value"]);
    }

    #[test]
    fn short_flag_space_single_quoted() {
        assert_eq!(toks("cmd -f 'value' "), vec!["cmd", "-f", "value"]);
    }

    #[test]
    fn short_flag_equals_double_quoted() {
        assert_eq!(toks("cmd -f=\"value\" "), vec!["cmd", "-f", "value"]);
    }

    #[test]
    fn short_flag_equals_incomplete_quote() {
        let ts = parse_command("cmd -f='val");
        assert_eq!(ts.last().unwrap().token, "val");
        assert!(!ts.last().unwrap().complete);
    }

    #[test]
    fn short_flag_trailing_space() {
        let ts = parse_command("cmd -f ");
        assert_eq!(ts.len(), 2);
        assert!(ts[1].complete);
    }

    #[test]
    fn single_command() {
        let ts = parse_command("cmd");
        assert_eq!(ts.len(), 1);
        assert!(!ts[0].complete);
    }

    #[test]
    fn single_command_trailing_space() {
        let ts = parse_command("cmd ");
        assert_eq!(ts.len(), 1);
        assert!(ts[0].complete);
    }

    #[test]
    fn mixed_quotes_double_then_single() {
        let ts = parse_command("cmd \"value' ");
        // Unclosed double quote containing a single quote
        assert!(!ts.last().unwrap().complete);
    }

    #[test]
    fn double_quoted_value() {
        assert_eq!(toks("cmd \"value\" "), vec!["cmd", "value"]);
    }

    #[test]
    fn pipe_two_commands() {
        assert_eq!(toks("cmd1 | cmd2 "), vec!["cmd2"]);
    }

    #[test]
    fn command_with_dash() {
        let ts = parse_command("cmd1 -");
        assert_eq!(ts.last().unwrap().token, "-");
        assert!(ts.last().unwrap().is_option);
    }

    #[test]
    fn quote_continued_no_space() {
        // "item1"item2 — quote-continued token
        let ts = parse_command("cmd1 \"item1\"item2");
        assert!(ts.len() >= 2);
    }

    #[test]
    fn quote_continued_with_following_arg() {
        let ts = parse_command("cmd1 \"item1\"item2 item3");
        assert!(ts.len() >= 3);
    }

    #[test]
    fn emoji_input() {
        let ts = parse_command("\u{1f601}");
        assert_eq!(ts.len(), 1);
        assert_eq!(ts[0].token, "\u{1f601}");
    }

    #[test]
    fn empty_input() {
        let ts = parse_command("");
        assert!(ts.is_empty());
    }

    #[test]
    fn whitespace_only() {
        let ts = parse_command("   ");
        assert!(ts.is_empty());
    }

    #[test]
    fn command_trailing_spaces() {
        let ts = parse_command("cmd   ");
        assert_eq!(ts.len(), 1);
        assert!(ts[0].complete);
    }

    #[test]
    fn multi_operator_chain() {
        // cmd1 | cmd2 && cmd3 ; cmd4 → last segment is cmd4
        assert_eq!(toks("cmd1 | cmd2 && cmd3 ; cmd4"), vec!["cmd4"]);
    }

    #[test]
    fn or_then_pipe() {
        // cmd1 || cmd2 | cmd3 → last segment is cmd3
        assert_eq!(toks("cmd1 || cmd2 | cmd3"), vec!["cmd3"]);
    }

    #[test]
    fn tab_in_command() {
        let ts = parse_command("cmd\targ");
        assert!(ts.len() >= 2);
    }

    #[test]
    fn empty_single_quotes() {
        assert_eq!(toks("cmd '' "), vec!["cmd", ""]);
    }

    #[test]
    fn empty_double_quotes() {
        assert_eq!(toks("cmd \"\" "), vec!["cmd", ""]);
    }

    #[test]
    fn incomplete_single_quote() {
        let ts = parse_command("cmd 'incomplete");
        assert!(!ts.last().unwrap().complete);
    }

    #[test]
    fn incomplete_double_quote() {
        let ts = parse_command("cmd \"incomplete");
        assert!(!ts.last().unwrap().complete);
    }

    #[test]
    fn flag_equals_no_value() {
        let ts = parse_command("cmd --flag=");
        assert_eq!(ts.len(), 3);
        assert_eq!(ts[1].token, "--flag");
        assert!(ts[1].is_option);
        assert_eq!(ts[2].token, "");
        assert!(!ts[2].complete);
    }

    #[test]
    fn flag_equals_empty_single_quotes() {
        assert_eq!(toks("cmd --flag=''"), vec!["cmd", "--flag", ""]);
    }

    #[test]
    fn flag_equals_empty_double_quotes() {
        assert_eq!(toks("cmd --flag=\"\""), vec!["cmd", "--flag", ""]);
    }

    #[test]
    fn short_flag_equals_empty() {
        let ts = parse_command("cmd -f=");
        assert_eq!(ts[0].token, "cmd");
        assert_eq!(ts[1].token, "-f");
        assert_eq!(ts[2].token, "");
        assert!(!ts[2].complete);
    }

    #[test]
    fn two_quoted_args() {
        assert_eq!(
            toks("cmd 'hello' \"world\" "),
            vec!["cmd", "hello", "world"]
        );
    }

    #[test]
    fn its_quote() {
        // "it's" — double-quoted string containing single quote
        assert_eq!(toks("cmd \"it's\" "), vec!["cmd", "it's"]);
    }

    #[test]
    fn quote_continued_multi() {
        // "a"b "c"d — two quote-continued tokens
        let ts = parse_command("cmd \"a\"b \"c\"d");
        assert!(ts.len() >= 3);
    }

    /// #244: quotes protect spaces anywhere in a word.
    #[test]
    fn quotes_inside_a_word_belong_to_it() {
        for (line, flavor, expected, length) in [
            (
                r#"x $PWD/"my dir":/app"#,
                ShellFlavor::Posix,
                "$PWD/my dir:/app",
                18,
            ),
            (r#"x a'b c'"d e"f"#, ShellFlavor::Posix, "ab cd ef", 12),
            (r#"x a"b\"c d"e"#, ShellFlavor::Posix, r#"ab"c de"#, 10),
            (r"x don\'t", ShellFlavor::Posix, "don't", 6),
            (
                r#"x C:\"Program Files"\a"#,
                ShellFlavor::Cmd,
                r"C:\Program Files\a",
                20,
            ),
            (
                r"x C:\'it''s a'\b",
                ShellFlavor::PowerShell,
                r"C:\it's a\b",
                14,
            ),
            (r#"x -m"two words""#, ShellFlavor::Posix, "-mtwo words", 13),
        ] {
            let tokens = parse_command_for(line, flavor);
            assert_eq!(tokens.len(), 2, "{line}: {tokens:?}");
            assert_eq!(tokens[1].token, expected, "{line}");
            assert_eq!(tokens[1].token_length, length, "{line}");
        }
        // Still open: the space is part of the word being typed.
        let tokens = parse_command(r#"ls a/"b c"#);
        assert_eq!(tokens[1].token, "a/b c");
        assert!(!tokens[1].complete);
    }

    /// #180: a lone `&` ends a command, one that redirects does not.
    #[test]
    fn ampersand_separates_unless_it_redirects() {
        for (line, flavor, first) in [
            ("sleep 1 & git ch", ShellFlavor::Posix, "git"),
            ("sleep 1& git ch", ShellFlavor::Fish, "git"),
            ("a |& git ch", ShellFlavor::Posix, "git"),
            ("dir & git ch", ShellFlavor::Cmd, "git"),
            ("& git ch", ShellFlavor::PowerShell, "git"),
            ("make 2>&1 fo", ShellFlavor::Posix, "make"),
            ("make &>log fo", ShellFlavor::Posix, "make"),
            ("make >|log fo", ShellFlavor::Posix, "make"),
            ("curl a&b fo", ShellFlavor::Fish, "curl"),
            (r"echo a\&b fo", ShellFlavor::Posix, "echo"),
            ("echo 'a & b' fo", ShellFlavor::Posix, "echo"),
        ] {
            assert_eq!(parse_command_for(line, flavor)[0].token, first, "{line}");
        }
    }

    /// #181: an open substitution is a command line of its own; a finished one
    /// is part of a word.
    #[test]
    fn open_substitutions_start_a_segment() {
        use ShellFlavor::{Cmd, Fish, Posix, PowerShell};
        for (line, flavor, expected) in [
            ("echo $(git ch", Posix, vec!["git", "ch"]),
            ("(git ch", Posix, vec!["git", "ch"]),
            ("echo `git ch", Posix, vec!["git", "ch"]),
            ("diff <(git ch", Posix, vec!["git", "ch"]),
            (r#"echo "at $(git ch"#, Posix, vec!["git", "ch"]),
            (r#"echo "at `git ch"#, Posix, vec!["git", "ch"]),
            ("echo $(ls $(git ch", Posix, vec!["git", "ch"]),
            ("echo (git ch", Fish, vec!["git", "ch"]),
            ("echo $(git ch", PowerShell, vec!["git", "ch"]),
            ("(git ch", Cmd, vec!["git", "ch"]),
            (
                "echo $(git a; ls) fo",
                Posix,
                vec!["echo", "$(git a; ls)", "fo"],
            ),
            ("diff <(git a) fo", Posix, vec!["diff", "<(git a)", "fo"]),
            ("echo $(a) | git ch", Posix, vec!["git", "ch"]),
            (
                r#"echo "$(a "b c")" fo"#,
                Posix,
                vec!["echo", r#"$(a "b c")"#, "fo"],
            ),
            // Not a substitution: quoted, escaped, or not special there.
            ("echo '$(git ch", Posix, vec!["echo", "$(git ch"]),
            (r"echo \(git ch", Posix, vec!["echo", r"\(git", "ch"]),
            (r#"echo "(git ch"#, Posix, vec!["echo", "(git ch"]),
            (r"cd a(1)", Cmd, vec!["cd", "a(1)"]),
        ] {
            let got: Vec<String> = parse_command_for(line, flavor)
                .into_iter()
                .map(|t| t.token)
                .collect();
            assert_eq!(got, expected, "{line}");
        }
    }

    /// #182: a finished redirection is no argument; the file of an unfinished
    /// one is marked.
    #[test]
    fn redirections_are_not_arguments() {
        for line in [
            "git log >out fo",
            "git log > out fo",
            "git log>out fo",
            "git >out log fo",
            ">out git log fo",
            "git log 2>/dev/null fo",
            "git log 2>&1 fo",
            "git log &>>out fo",
            "git log <in >>out fo",
            "git log <<<'a b' fo",
            "git log > >(tee x) fo",
        ] {
            assert_eq!(toks(line), ["git", "log", "fo"], "{line}");
        }
        for (line, target, length) in [
            ("ls >READ", "READ", 4),
            ("ls 2>READ", "READ", 4),
            ("ls &>READ", "READ", 4),
            ("ls <READ", "READ", 4),
            ("ls > ", "", 0),
            ("ls >", "", 0),
            (r#"ls >"my f"#, "my f", 5),
        ] {
            let last = parse_command(line).pop().unwrap();
            assert!(last.is_redirect_target && !last.complete, "{line}");
            assert_eq!(last.token, target, "{line}");
            assert_eq!(last.token_length, length, "{line}");
        }
        // A descriptor or here-document delimiter is not a file.
        for line in ["ls 2>&", "ls 2>&1", "cat <<EO", "cat <<<wo"] {
            assert_eq!(toks(line).len(), 1, "{line}");
        }
        assert_eq!(toks("echo 2 3"), ["echo", "2", "3"]);
        assert_eq!(toks("echo '>' x"), ["echo", ">", "x"]);
    }

    /// #152: assignments in front of a command are not the command.
    #[test]
    fn command_word_follows_assignments_and_redirections() {
        for (line, flavor, word) in [
            ("FOO=bar git ch", ShellFlavor::Posix, Some("git")),
            (
                r#"A="x y" B[1]=2 C+=3 git ch"#,
                ShellFlavor::Posix,
                Some("git"),
            ),
            ("ls; FOO=1 >out git ch", ShellFlavor::Posix, Some("git")),
            ("FOO=ba", ShellFlavor::Posix, None),
            ("1A=2 git", ShellFlavor::Posix, Some("1A=2")),
            ("'A=2' git", ShellFlavor::Posix, Some("'A=2'")),
            ("A=2 git", ShellFlavor::PowerShell, Some("A=2")),
        ] {
            let got = command_word(line, flavor).map(|range| &line[range]);
            assert_eq!(got, word, "{line}");
        }
    }

    /// Long pastes stay linear: every character is looked at a fixed number of
    /// times, whatever it is.
    #[test]
    fn long_lines_are_tokenized_in_linear_time() {
        let started = std::time::Instant::now();
        for piece in [
            "--a=", "$(", "a\"b\" ", "> x ", "1", "((", "a&", "`", "\\", "<",
        ] {
            let line = format!("cmd {}", piece.repeat(60_000 / piece.len()));
            for flavor in [
                ShellFlavor::Posix,
                ShellFlavor::Fish,
                ShellFlavor::PowerShell,
                ShellFlavor::Cmd,
            ] {
                parse_command_for(&line, flavor);
            }
        }
        // Quadratic work on 60,000 characters takes minutes in a debug build.
        assert!(started.elapsed() < std::time::Duration::from_secs(20));
    }
}
