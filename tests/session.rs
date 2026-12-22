//! Drives `is start` in a pseudo-terminal, as a user's terminal does: types
//! keys, answers the terminal's queries, resizes, and looks at the screen.
#![cfg(unix)]

use inshellisense_rs::platform::{PtyHandle, UnixPty, find_on_path};
use std::path::PathBuf;
use std::time::{Duration, Instant};

const RIGHT: &str = "\x1b[C";

struct Session {
    pty: UnixPty,
    screen: vt100::Parser,
    home: PathBuf,
    /// Reply to `ESC[6n`, as nearly every terminal does.
    answers: bool,
    /// The start of a sequence cut off by the end of a read.
    cut: Vec<u8>,
    /// How many separate updates reached the screen.
    reads: usize,
}

/// What a session starts with.
#[derive(Default)]
struct Setup<'a> {
    shell: &'a str,
    rc: &'a str,
    history: &'a str,
    files: &'a [&'a str],
    size: (u16, u16),
}

/// `None` when this machine lacks the shell.
fn start(setup: Setup) -> Option<Session> {
    let Setup {
        shell,
        rc,
        history,
        files,
        size: (rows, cols),
    } = setup;
    if find_on_path(shell).is_none() {
        eprintln!("skipped: no {shell} on this machine");
        return None;
    }
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let home = std::env::temp_dir().join(format!(
        "is-session-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let (rc_file, history_file, prompt) = match shell {
        "zsh" => (".zshrc", ".zsh_history", "PROMPT='$ '\n"),
        "fish" => (
            ".config/fish/config.fish",
            ".local/share/fish/fish_history",
            "function fish_prompt; printf '$ '; end\nset -g fish_greeting\n",
        ),
        _ => (".bashrc", ".bash_history", "PS1='$ '\n"),
    };
    let write = |name: &str, contents: String| {
        let path = home.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
    };
    write(rc_file, format!("{prompt}{rc}\n"));
    // Ubuntu's global zshrc otherwise stops to ask a question where its
    // completion directories belong to somebody else, as on a CI runner.
    write(".zshenv", "skip_global_compinit=1\n".into());
    if !history.is_empty() {
        write(history_file, history.into());
    }
    for file in files {
        write(file, String::new());
    }

    // A clean environment, and a terminal set to UTF-8 input.
    let script = format!(
        "cd {home:?} && stty iutf8 && exec env -i HOME={home:?} PATH={path:?} SHELL={shell} \
         LANG=C.UTF-8 TERM=xterm-256color INSH_RS_NO_COREUTILS=1 {bin:?} start --shell {shell}",
        path = std::env::var("PATH").unwrap(),
        bin = env!("CARGO_BIN_EXE_is"),
    );
    let sh = find_on_path("sh").unwrap();
    let pty = UnixPty::spawn(&sh, &[sh.clone(), "-c".into(), script], &[], rows, cols).unwrap();
    let mut session = Session {
        pty,
        screen: vt100::Parser::new(rows, cols, 1000),
        home,
        answers: true,
        cut: Vec::new(),
        reads: 0,
    };
    session.wait("the first prompt", |s| {
        s.row(s.cursor().0).starts_with("$ ")
    });
    // Completions need the background load to finish.
    session.keys("git chec");
    session.wait("the first suggestions", |s| s.shows("checkout"));
    session.keys("\x15");
    session.wait("an empty line", |s| {
        s.cursor().1 == 2 && !s.shows("checkout")
    });
    Some(session)
}

impl Session {
    fn keys(&self, keys: &str) {
        self.pty.pty_write(keys.as_bytes());
    }

    /// Handle one read of output. `false` when there was none.
    fn pump(&mut self) -> bool {
        let mut buf = vec![0; 1 << 16];
        let n = self.pty.read_pty(&mut buf);
        if n <= 0 {
            std::thread::sleep(Duration::from_millis(2));
            return false;
        }
        self.reads += 1;
        let mut bytes = std::mem::take(&mut self.cut);
        bytes.extend_from_slice(&buf[..n as usize]);
        if let Some(at) = bytes.iter().rposition(|b| *b == 0x1b)
            && bytes[at..].len() < 4
            && !bytes[at + 1..].iter().any(|b| b.is_ascii_alphanumeric())
        {
            self.cut = bytes.split_off(at);
        }
        // The emulator only knows the older way to save the cursor.
        for i in 2..bytes.len() {
            if bytes[i - 2..i] == *b"\x1b[" && matches!(bytes[i], b's' | b'u') {
                let dec = if bytes[i] == b's' { b'7' } else { b'8' };
                bytes[i - 2..=i].copy_from_slice(&[0, 0x1b, dec]);
            }
        }
        let mut output = &bytes[..];
        // Queries are answered as of where they stand in the output.
        while let Some((at, query)) = [&b"\x1b[6n"[..], b"\x1b[c", b"\x1b[0c"]
            .into_iter()
            .filter_map(|query| {
                let at = output.windows(query.len()).position(|w| w == query)?;
                Some((at, query))
            })
            .min()
        {
            self.screen.process(&output[..at]);
            output = &output[at + query.len()..];
            if query != b"\x1b[6n" {
                self.keys("\x1b[?62;22c");
            } else if self.answers {
                let (row, col) = self.cursor();
                self.keys(&format!("\x1b[{};{}R", row + 1, col + 1));
            }
        }
        self.screen.process(output);
        true
    }

    #[track_caller]
    fn wait(&mut self, what: &str, done: impl Fn(&Self) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(40);
        while !done(self) {
            assert!(
                Instant::now() < deadline,
                "waited for {what}; the screen shows:\n{}",
                self.screen.screen().contents()
            );
            self.pump();
        }
    }

    /// Until nothing has arrived for a while.
    fn settle(&mut self) {
        let mut quiet = Instant::now();
        while quiet.elapsed() < Duration::from_millis(400) {
            if self.pump() {
                quiet = Instant::now();
            }
        }
    }

    fn cursor(&self) -> (u16, u16) {
        self.screen.screen().cursor_position()
    }

    fn rows(&self) -> Vec<String> {
        let cols = self.screen.screen().size().1;
        self.screen.screen().rows(0, cols).collect()
    }

    fn row(&self, row: u16) -> String {
        self.rows()[usize::from(row)].clone()
    }

    fn line(&self) -> String {
        self.row(self.cursor().0)
    }

    fn shows(&self, text: &str) -> bool {
        self.screen.screen().contents().contains(text)
    }

    fn popup(&self) -> bool {
        self.shows("│")
    }

    /// Change the height the way most terminals do: rows leave and enter at
    /// the top, and what is at the bottom stays there.
    fn resize(&mut self, rows: u16, cols: u16) {
        let (old_rows, _) = self.screen.screen().size();
        let (row, col) = self.cursor();
        let mut lines = self.rows();
        let by = i32::from(rows) - i32::from(old_rows);
        if by > 0 {
            self.screen.screen_mut().set_scrollback(by as usize);
            let pulled = self.screen.screen().scrollback();
            let above = self.rows()[..pulled].to_vec();
            lines.splice(0..0, above);
        }
        let shift = lines.len() as i32 - i32::from(old_rows) + by.min(0);
        let first = lines.len().saturating_sub(usize::from(rows));
        self.screen = vt100::Parser::new(rows, cols, 1000);
        self.screen.process(lines[first..].join("\r\n").as_bytes());
        let row = i32::from(row) + shift;
        self.screen
            .process(format!("\x1b[{};{}H", row + 1, col + 1).as_bytes());
        self.pty.resize(rows, cols);
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // Closing the terminal hangs up the session and everything in it.
        self.pty.close();
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

fn bash() -> Setup<'static> {
    Setup {
        shell: "bash",
        size: (24, 80),
        ..Setup::default()
    }
}

/// #259: in hybrid mode a line known only from the history got no ghost, but
/// Right inserted it all the same.
#[test]
fn history_ghost_is_shown_and_accepted() {
    let mut s = start(Setup {
        history: "frobnicate --all\n",
        ..bash()
    })
    .unwrap();
    s.keys("frob");
    s.wait("the ghost", |s| s.line().trim_end() == "$ frobnicate --all");
    assert_eq!(s.cursor().1, 6);
    s.keys(RIGHT);
    s.wait("the accepted text", |s| s.cursor().1 == 18);
    s.keys("X");
    s.wait("the next key", |s| {
        s.line().trim_end() == "$ frobnicate --allX"
    });
}

/// #260: Escape closes the popup and stays out of the shell, where it would
/// turn the next key into Alt-d.
#[test]
fn escape_closes_the_popup_only() {
    let mut s = start(bash()).unwrap();
    s.keys("git chec");
    s.wait("the popup", Session::popup);
    s.keys("\x1b");
    s.wait("the popup to close", |s| !s.popup());
    s.keys("k");
    s.wait("the next key", |s| s.line().starts_with("$ git check"));
    s.wait("the popup for the new text", Session::popup);
    // The ghost goes with it, and Right does not accept what is not there.
    s.keys("\x1b");
    s.wait("the popup to close", |s| !s.popup());
    assert_eq!(s.line().trim_end(), "$ git check");
    s.keys(RIGHT);
    s.keys("X");
    s.wait("the next key", |s| s.line().starts_with("$ git checkX"));
}

/// #267: text typed while a command runs arrives together with the prompt.
#[test]
fn typeahead_gets_suggestions_at_the_next_prompt() {
    let mut s = start(bash()).unwrap();
    s.keys("sleep 0.5\r");
    s.keys("git chec");
    // The terminal echoes it before the prompt as well.
    s.wait("suggestions", |s| {
        s.popup() && s.line().contains("$ git checkout")
    });
}

/// #161: a command continued on another line is completed there too.
#[test]
fn continuation_lines_get_suggestions() {
    for (shell, prompt) in [("bash", "> "), ("zsh", "for> ")] {
        let Some(mut s) = start(Setup { shell, ..bash() }) else {
            continue;
        };
        s.keys("for f in *; do\r");
        s.wait("the continuation prompt", |s| s.line().starts_with(prompt));
        s.keys("git chec");
        s.wait("suggestions", |s| s.popup() && s.shows("checkout"));
        s.keys("\t");
        s.wait("the accepted name", |s| {
            s.line().starts_with(&format!("{prompt}git checkout "))
        });
        // A here-document is text.
        s.keys("\x03");
        s.wait("a new prompt", |s| s.line().trim_end() == "$");
        s.keys("cat <<EOF\r");
        s.wait("the second line", |s| !s.line().starts_with('$'));
        s.keys("git chec");
        s.settle();
        assert!(!s.popup(), "{shell}: {}", s.screen.screen().contents());
    }
}

/// #261: ghost text and popups work next to a right-hand prompt, and leave it
/// alone.
#[test]
fn right_hand_prompt_does_not_stop_suggestions() {
    for (shell, rc) in [
        ("zsh", "RPROMPT='[main]'"),
        ("fish", "function fish_right_prompt; printf '[main]'; end"),
    ] {
        let Some(mut s) = start(Setup {
            shell,
            rc,
            ..bash()
        }) else {
            continue;
        };
        s.wait("the right prompt", |s| s.line().contains("[main]"));
        s.keys("git chec");
        s.wait("the ghost", |s| {
            s.popup() && s.line().starts_with("$ git checkout ") && s.line().contains("[main]")
        });
        s.keys("\x1b");
        s.wait("the popup to close", |s| !s.popup());
        s.settle();
        let line = s.line();
        assert!(line.starts_with("$ git chec "), "{shell}: {line}");
        assert!(line.contains("[main]"), "{shell}: {line}");
    }
}

/// #268: after a resize the popup is either on screen or out of play.
#[test]
fn resize_does_not_leave_an_invisible_popup() {
    // This bash redraws nothing on a resize, and one of the two terminals
    // does not say where its cursor is.
    for answers in [true, false] {
        let mut s = start(Setup {
            rc: "trap '' WINCH",
            ..bash()
        })
        .unwrap();
        s.answers = answers;
        s.keys("git chec");
        s.wait("the popup", Session::popup);
        s.settle();
        s.resize(24, 90);
        s.settle();
        assert_eq!(s.popup(), answers);
        s.keys("\t");
        s.settle();
        let accepted = s.line().starts_with("$ git checkout ");
        assert_eq!(accepted, answers, "{}", s.line());
    }
}

/// #263: a taller terminal pulls rows back out of its scrollback, so the
/// prompt is lower than an emulator that adds rows at the bottom believes.
#[test]
fn popup_finds_its_place_after_a_height_change() {
    for (before, after) in [(12, 22), (22, 12)] {
        let mut s = start(Setup {
            size: (before, 80),
            ..bash()
        })
        .unwrap();
        s.keys("seq 100 160\r");
        s.wait("the output", |s| {
            s.shows("160") && s.line().trim_end() == "$"
        });
        s.resize(after, 80);
        s.settle();
        assert_eq!(s.cursor(), (after - 1, 2));
        let screen = s.rows();
        s.keys("git chec");
        s.wait("the popup", |s| s.popup() && s.line().contains("checkout"));
        assert_eq!(s.cursor(), (after - 1, 10));
        s.keys("\x1b");
        s.wait("the popup to close", |s| !s.popup());
        s.settle();
        // It was drawn above the prompt, and what it covered is back.
        let last = usize::from(after) - 1;
        assert_eq!(s.rows()[..last], screen[..last], "{before} to {after}");
        assert_eq!(s.line().trim_end(), "$ git chec");
    }
}

/// #262: narrowing the window across a wide character ended the session.
#[test]
fn narrowing_across_wide_characters_keeps_the_session() {
    let mut s = start(bash()).unwrap();
    // The last one ends one column before the edge, so that the narrower
    // window cuts through it, on the line the shell then draws again.
    let line = format!("$ echo {}", "你".repeat(36));
    s.keys(&line[2..]);
    s.wait("the line", |s| s.line().trim_end() == line);
    for cols in [78, 41, 40, 13, 80] {
        s.resize(24, cols);
        s.settle();
        s.keys("x\x7f");
        s.settle();
    }
    s.keys("\x15");
    s.keys("echo still $((40 + 2))\r");
    s.wait("an answer", |s| s.shows("still 42"));
}

/// #265, #270: programs in the wrapped shell run as they do outside of it.
#[test]
fn wrapped_shell_has_ordinary_signals_and_terminal_settings() {
    let mut s = start(bash()).unwrap();
    s.keys("yes | head -1; echo \"status ${PIPESTATUS[0]}\"\r");
    s.wait("yes to be killed by SIGPIPE", |s| s.shows("status 141"));
    s.keys("stty -a | grep -o '[- ]iutf8'; echo checked\r");
    s.wait("stty", |s| {
        s.rows().iter().any(|row| row.trim_end() == "checked")
    });
    assert!(
        s.rows().iter().any(|row| row.trim_end() == " iutf8"),
        "{}",
        s.screen.screen().contents()
    );
}

/// #194, #195: accepted text is what the command needs.
#[test]
fn accepted_text_keeps_values_attached_and_files_files() {
    let mut s = start(Setup {
        files: &["-rf.txt"],
        ..bash()
    })
    .unwrap();
    s.keys("wget --exe");
    s.wait("the popup", |s| s.popup() && s.shows("--execute"));
    s.keys("\t");
    s.wait("the option", |s| s.cursor().1 == 17);
    s.keys("X");
    s.wait("its value", |s| s.line().starts_with("$ wget --execute=X"));
    s.keys("\x15");
    s.wait("an empty line", |s| s.line().trim_end() == "$");
    s.keys("cat -r");
    s.wait("the file", |s| s.popup() && s.shows("-rf.txt"));
    s.keys("\t");
    s.wait("its path", |s| s.line().starts_with("$ cat ./-rf.txt "));
}

/// #305: what was typed is erased, and nothing else, before a quoted name is
/// put in its place.
#[test]
fn replacing_a_word_leaves_the_rest_of_the_line() {
    for shell in ["bash", "zsh", "fish"] {
        let Some(mut s) = start(Setup {
            shell,
            files: &["my file.txt"],
            ..bash()
        }) else {
            continue;
        };
        s.keys("cat one my");
        s.wait("the file", |s| s.popup() && s.shows("my file.txt"));
        s.keys("\t");
        s.wait("the quoted name", |s| {
            s.line().starts_with("$ cat one 'my file.txt'")
        });
    }
}

/// #277: while a line is typed the popup is replaced, not taken away and
/// brought back, and each change is one update of the screen.
#[test]
fn popup_does_not_blink_while_typing() {
    let mut s = start(bash()).unwrap();
    s.keys("git ");
    s.wait("the popup", Session::popup);
    s.settle();
    let mut compared = 0;
    for (end, key) in [(7, "c"), (8, "h"), (9, "e"), (10, "c")] {
        let sent = Instant::now();
        s.keys(key);
        // The key has been echoed, and there is new ghost text behind it.
        let done = |s: &Session| s.cursor().1 == end && s.line().trim_end().len() > end.into();
        let mut blinked = false;
        while !done(&s) {
            assert!(sent.elapsed() < Duration::from_secs(40));
            s.pump();
            blinked |= !s.popup();
        }
        // On a machine too busy to answer in time it is taken down instead
        // of being left up for a line that is no longer there.
        if sent.elapsed() < Duration::from_millis(90) {
            assert!(!blinked, "after {key:?}");
            compared += 1;
        }
        s.settle();
        assert!(s.popup());
    }
    eprintln!("{compared} of 4 keys were answered in time to compare");
}

/// #271: with every descriptor of the shell redirected the terminal reports a
/// hang-up for as long as the program runs.
#[cfg(target_os = "linux")]
#[test]
fn hung_up_terminal_does_not_keep_the_session_busy() {
    let mut s = start(bash()).unwrap();
    s.keys("echo pid=$PPID=\r");
    s.wait("the process id", |s| {
        s.rows().iter().any(|row| row.starts_with("pid="))
    });
    let rows = s.rows();
    let pid = rows
        .iter()
        .find_map(|row| row.strip_prefix("pid=")?.split('=').next())
        .unwrap();
    // User and system time, in hundredths of a second.
    let busy = || {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
        let fields: Vec<_> = stat.rsplit(')').next().unwrap().split(' ').collect();
        fields[12].parse::<u32>().unwrap() + fields[13].parse::<u32>().unwrap()
    };
    s.keys("exec sleep 30 </dev/null >/dev/null 2>&1\r");
    s.settle();
    let before = busy();
    std::thread::sleep(Duration::from_secs(2));
    let used = busy() - before;
    assert!(used < 20, "{used} hundredths of a second in two seconds");
}
