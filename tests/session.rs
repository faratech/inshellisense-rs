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

static NEXT_HOME: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// What a session starts with.
#[derive(Default)]
struct Setup<'a> {
    shell: &'a str,
    rc: &'a str,
    history: &'a str,
    files: &'a [&'a str],
    config: &'a str,
    size: (u16, u16),
}

/// `None` when this machine lacks the shell.
fn start(setup: Setup) -> Option<Session> {
    let Setup {
        shell,
        rc,
        history,
        files,
        config,
        size: (rows, cols),
    } = setup;
    if find_on_path(shell).is_none() {
        eprintln!("skipped: no {shell} on this machine");
        return None;
    }
    let home = std::env::temp_dir().join(format!(
        "is-session-{}-{}",
        std::process::id(),
        NEXT_HOME.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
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
    if !config.is_empty() {
        write(".config/inshellisense-rs/rc.toml", config.into());
    }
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

/// What stands for `is` on the PATH.
enum Program {
    Ours,
    /// Runs, but knows neither `start` nor what it is asked, as Microsoft's.
    Foreign,
    /// Ours, in a home where it cannot start.
    Failing,
    /// Ours, but the shell it starts ends before its first prompt.
    NoPrompt,
}

/// An ordinary interactive shell, set up by `is init`.
fn outer_shell(shell: &str, program: Program, args: &[&str], rc: &str) -> Option<Session> {
    let shell_path = match find_on_path(shell) {
        Some(path) => path,
        None => {
            eprintln!("skipped: no {shell} on this machine");
            return None;
        }
    };
    let home = std::env::temp_dir().join(format!(
        "is-outer-{shell}-{}-{}",
        std::process::id(),
        NEXT_HOME.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let bin = home.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let is = env!("CARGO_BIN_EXE_is");
    let run = |args: &[&str]| {
        let output = std::process::Command::new(is)
            .args(args)
            .env("HOME", &home)
            .env_remove("XDG_CONFIG_HOME")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap()
    };
    run(&["reinit"]);
    let snippet = run(&["init", shell]);
    let (rc_file, prompt) = match shell {
        "zsh" => (".zshrc", "PROMPT='$ '\n"),
        "fish" => (
            ".config/fish/config.fish",
            "function fish_prompt; printf '$ '; end\nset -g fish_greeting\n",
        ),
        "pwsh" => (
            ".config/powershell/profile.ps1",
            "function prompt { '$ ' }\n",
        ),
        "nu" => (
            ".config/nushell/config.nu",
            "$env.config.show_banner = false\n",
        ),
        "xonsh" => (".xonshrc", "$PROMPT = '$ '\n"),
        _ => (".bashrc", "PS1='$ '\n"),
    };
    let rc_file = home.join(rc_file);
    std::fs::create_dir_all(rc_file.parent().unwrap()).unwrap();
    let broken = match program {
        Program::NoPrompt => "[ -n \"$ISTERM\" ] && exit 3\n",
        _ => "",
    };
    std::fs::write(rc_file, format!("{broken}{prompt}{rc}\n{snippet}")).unwrap();
    std::fs::write(home.join(".zshenv"), "skip_global_compinit=1\n").unwrap();
    std::fs::write(home.join(".bash_profile"), ". ~/.bashrc\n").unwrap();
    match program {
        Program::Ours | Program::NoPrompt => {
            std::os::unix::fs::symlink(is, bin.join("is")).unwrap()
        }
        Program::Foreign => {
            use std::os::unix::fs::PermissionsExt;
            let path = bin.join("is");
            std::fs::write(&path, "#!/bin/sh\necho unknown command >&2\nexit 1\n").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        Program::Failing => {
            std::os::unix::fs::symlink(is, bin.join("is")).unwrap();
            // It cannot put its own files in place.
            let script = home.join(".inshellisense/shell/shellIntegration.fish");
            std::fs::remove_file(&script).unwrap();
            std::fs::create_dir_all(script.join("in the way")).unwrap();
        }
    }
    let script = format!(
        "cd {home:?} && exec env -i HOME={home:?} PATH={path:?} SHELL=/bin/sh LANG=C.UTF-8 \
         TERM=xterm-256color INSH_RS_NO_COREUTILS=1 POWERSHELL_TELEMETRY_OPTOUT=1 \
         POWERSHELL_UPDATECHECK=Off DOTNET_SYSTEM_GLOBALIZATION_INVARIANT=1 {shell_path:?} {args}",
        path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()),
        args = args
            .iter()
            .map(|arg| format!("'{}'", arg.replace('\'', r"'\''")))
            .collect::<Vec<_>>()
            .join(" "),
    );
    let sh = find_on_path("sh").unwrap();
    let pty = UnixPty::spawn(&sh, &[sh.clone(), "-c".into(), script], &[], 24, 100).unwrap();
    Some(Session {
        pty,
        screen: vt100::Parser::new(24, 100, 1000),
        home,
        answers: true,
        cut: Vec::new(),
        reads: 0,
    })
}

/// Prints the session markers in this shell's environment.
fn markers_command(shell: &str) -> &'static str {
    match shell {
        "nu" => "print $\"at=($env.ISTERM? | default no)-($env.ISTERM_LOGIN? | default no)=\"",
        "pwsh" => {
            "\"at=$(if($env:ISTERM){$env:ISTERM}else{'no'})-$(if($env:ISTERM_LOGIN){$env:ISTERM_LOGIN}else{'no'})=\""
        }
        "fish" => {
            "echo at=(set -q ISTERM; and echo $ISTERM; or echo no)-(set -q ISTERM_LOGIN; and echo $ISTERM_LOGIN; or echo no)="
        }
        "xonsh" => {
            "print('at=' + ${...}.get('ISTERM', 'no') + '-' + ${...}.get('ISTERM_LOGIN', 'no') + '=')"
        }
        _ => "echo at=${ISTERM:-no}-${ISTERM_LOGIN:-no}=",
    }
}

impl Session {
    /// Wait for the session markers to be as `expected`.
    fn expect_markers(&mut self, shell: &str, expected: &str) {
        let command = markers_command(shell);
        self.keys(command);
        self.settle();
        self.keys("\r");
        let expected = format!("at={expected}=");
        self.wait(&format!("{shell} to say {expected}"), |s| {
            s.shows(&expected)
        });
        self.settle();
    }
}

const OUTER_SHELLS: [&str; 6] = ["bash", "zsh", "fish", "pwsh", "nu", "xonsh"];

/// One thread per shell: starting one takes PowerShell and xonsh a while.
fn in_each_shell(check: impl Fn(&str) + Sync) {
    std::thread::scope(|scope| {
        for shell in OUTER_SHELLS {
            let check = &check;
            scope.spawn(move || check(shell));
        }
    });
}

/// `pwsh -Login` goes through `/bin/sh -l`, and so through an `/etc/profile`
/// that need not work in that shell.
fn login_shells_work(shell: &str) -> bool {
    let sh = |arg: &str| {
        let status = std::process::Command::new("/bin/sh")
            .args([arg, "-c", "exit 0"])
            .status();
        status.is_ok_and(|status| status.success())
    };
    shell != "pwsh" || sh("-l")
}

/// What `is init` prints gives a session with completions.
#[test]
fn completions_work_after_is_init() {
    in_each_shell(|shell| {
        let Some(mut s) = outer_shell(shell, Program::Ours, &[], "") else {
            return;
        };
        s.wait("a prompt", |s| s.cursor().1 >= 2);
        s.settle();
        s.keys("git chec");
        s.wait("a suggestion", |s| s.shows("checkout"));
        assert!(!s.shows("6973"), "{shell} shows our markers");
    });
}

/// #281, #285: one `exit` ends the session and the shell that started it, with
/// the status given, and a login shell is wrapped as one.
#[test]
fn exit_closes_the_terminal_after_a_session() {
    in_each_shell(|shell| {
        for login in [false, true] {
            let args: &[&str] = match (login, shell) {
                (false, _) => &[],
                (true, "pwsh") => &["-Login"],
                (true, _) => &["--login"],
            };
            if login && !login_shells_work(shell) {
                eprintln!("skipped: /bin/sh -l fails on this machine");
                continue;
            }
            let Some(mut s) = outer_shell(shell, Program::Ours, args, "") else {
                return;
            };
            s.wait("a prompt", |s| s.cursor().1 >= 2);
            s.settle();
            s.expect_markers(shell, if login { "1-1" } else { "1-no" });
            s.keys("exit 7\r");
            let deadline = Instant::now() + Duration::from_secs(40);
            let status = loop {
                if let Some(status) = s.pty.try_wait() {
                    break status;
                }
                let screen = s.screen.screen().contents();
                assert!(
                    Instant::now() < deadline,
                    "{shell} is still there:\n{screen}"
                );
                s.pump();
            };
            assert_eq!(status, 7, "{shell}, login: {login}");
        }
    });
}

/// #281: without a session the shell must stay, or every new terminal closes at
/// once with no way to repair it.
#[test]
fn a_failed_start_leaves_a_usable_shell() {
    in_each_shell(|shell| {
        let Some(mut s) = outer_shell(shell, Program::Failing, &[], "") else {
            return;
        };
        s.wait("the message", |s| s.shows("continuing without suggestions"));
        s.settle();
        s.expect_markers(shell, "no-no");
    });
}

/// The same when the shell inside never gets to a prompt.
#[test]
fn a_shell_without_a_prompt_was_no_session() {
    let Some(mut s) = outer_shell("bash", Program::NoPrompt, &[], "") else {
        return;
    };
    s.wait("the message", |s| {
        s.shows("exited with status 3") && s.shows("continuing without suggestions")
    });
    s.settle();
    s.expect_markers("bash", "no-no");
}

#[test]
fn a_foreign_program_named_is_is_not_run() {
    in_each_shell(|shell| {
        let Some(mut s) = outer_shell(shell, Program::Foreign, &[], "") else {
            return;
        };
        s.wait("a prompt", |s| s.cursor().1 >= 2);
        s.settle();
        s.expect_markers(shell, "no-no");
        assert!(!s.shows("unknown command"), "{shell}");
    });
}

/// #286: what is wrong with the config is said where it can be read: above the
/// first prompt, after the screen was cleared, and once.
#[test]
fn config_warnings_are_visible_and_leave_completions_alone() {
    let Some(mut s) = start(Setup {
        config: "max_suggestions = 300\nuse_aliases = true\n",
        ..bash()
    }) else {
        return;
    };
    let text = s.screen.screen().contents();
    let warnings = text.matches("invalid value for `max_suggestions`").count();
    assert_eq!(warnings, 1, "{text}");
    assert!(s.cursor().0 >= 1, "{text}");
    s.keys("echo ok\r");
    s.wait("the command's output", |s| s.shows("\nok"));
}

/// #279: a shell that was asked to run one command runs that command.
#[test]
fn a_shell_that_runs_one_command_is_not_wrapped() {
    in_each_shell(|shell| {
        let command = markers_command(shell);
        // PowerShell reads its profile without -i, and has no such option.
        let args = ["-i", "-c", command];
        let args = &args[usize::from(shell == "pwsh")..];
        let Some(mut s) = outer_shell(shell, Program::Ours, args, "") else {
            return;
        };
        s.wait("the command's output", |s| s.shows("at=no-no="));
    });
}

/// #290: nu shows a prompt indicator of its own for each vi mode.
#[test]
fn completions_work_in_nu_vi_mode() {
    let rc = "$env.config.edit_mode = 'vi'";
    if let Some(mut s) = outer_shell("nu", Program::Ours, &[], rc) {
        s.wait("a prompt", |s| s.cursor().1 >= 2);
        s.settle();
        s.keys("git chec");
        s.wait("a suggestion", |s| s.shows("checkout"));
    }
}

/// #284
#[test]
fn completions_work_in_powershell_strict_mode() {
    let rc = "Set-StrictMode -Version Latest";
    if let Some(mut s) = outer_shell("pwsh", Program::Ours, &[], rc) {
        s.wait("a prompt", |s| s.cursor().1 >= 2);
        s.settle();
        s.keys("git chec");
        s.wait("a suggestion", |s| s.shows("checkout"));
    }
}
