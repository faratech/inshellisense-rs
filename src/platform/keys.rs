//! Console key decoding — pure logic, shared by the Windows console reader.
//!
//! Kept platform-neutral (no `windows-sys` types) so it can be unit-tested on
//! any host. The Windows input path had no test coverage at all, which is how
//! dropped auto-repeats, discarded surrogate pairs, and ignored modifier keys
//! all shipped.

#![cfg_attr(not(windows), allow(dead_code))]

// Virtual-key constants (defined locally to avoid pulling in
// Win32_UI_Input_KeyboardAndMouse just for these).
pub const VK_BACK: u16 = 0x08;
pub const VK_TAB: u16 = 0x09;
pub const VK_RETURN: u16 = 0x0D;
pub const VK_SPACE: u16 = 0x20;
pub const VK_ESCAPE: u16 = 0x1B;
pub const VK_MENU: u16 = 0x12; // Alt
pub const VK_PRIOR: u16 = 0x21; // Page Up
pub const VK_NEXT: u16 = 0x22; // Page Down
pub const VK_END: u16 = 0x23;
pub const VK_HOME: u16 = 0x24;
pub const VK_LEFT: u16 = 0x25;
pub const VK_UP: u16 = 0x26;
pub const VK_RIGHT: u16 = 0x27;
pub const VK_DOWN: u16 = 0x28;
pub const VK_INSERT: u16 = 0x2D;
pub const VK_DELETE: u16 = 0x2E;
pub const VK_F1: u16 = 0x70;
pub const VK_F2: u16 = 0x71;
pub const VK_F3: u16 = 0x72;
pub const VK_F4: u16 = 0x73;
pub const VK_F5: u16 = 0x74;
pub const VK_F6: u16 = 0x75;
pub const VK_F7: u16 = 0x76;
pub const VK_F8: u16 = 0x77;
pub const VK_F9: u16 = 0x78;
pub const VK_F10: u16 = 0x79;
pub const VK_F11: u16 = 0x7A;
pub const VK_F12: u16 = 0x7B;

/// Modifier keys reported in `KEY_EVENT_RECORD.dwControlKeyState`.
///
/// The vkey table used to emit plain sequences unconditionally, so a
/// configured Shift-Tab or Ctrl-Arrow binding could never match on Windows —
/// the modified sequence `config::matches_modified` looks for was never
/// produced.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct Modifiers {
    shift: bool,
    ctrl: bool,
    alt: bool,
}

impl Modifiers {
    pub fn from_control_key_state(state: u32) -> Self {
        const SHIFT_PRESSED: u32 = 0x0010;
        const RIGHT_ALT_PRESSED: u32 = 0x0001;
        const LEFT_ALT_PRESSED: u32 = 0x0002;
        const RIGHT_CTRL_PRESSED: u32 = 0x0004;
        const LEFT_CTRL_PRESSED: u32 = 0x0008;
        Self {
            shift: state & SHIFT_PRESSED != 0,
            ctrl: state & (LEFT_CTRL_PRESSED | RIGHT_CTRL_PRESSED) != 0,
            alt: state & (LEFT_ALT_PRESSED | RIGHT_ALT_PRESSED) != 0,
        }
    }

    pub fn any(self) -> bool {
        self.shift || self.ctrl || self.alt
    }

    /// xterm's modifier parameter: 1 + shift(1) + alt(2) + ctrl(4).
    pub fn xterm_param(self) -> u8 {
        1 + u8::from(self.shift) + 2 * u8::from(self.alt) + 4 * u8::from(self.ctrl)
    }
}

/// `CSI 1;<mod><final>` — the xterm encoding for a modified cursor key.
fn write_csi_modified(scratch: &mut [u8], param: u8, final_byte: u8) -> usize {
    let digits = param.to_string();
    let mut n = 0;
    for b in b"\x1b[1;" {
        scratch[n] = *b;
        n += 1;
    }
    for b in digits.as_bytes() {
        scratch[n] = *b;
        n += 1;
    }
    scratch[n] = final_byte;
    n + 1
}

/// `CSI <code>~` or `CSI <code>;<mod>~` — the VT encoding for editing keys.
fn write_csi_tilde(scratch: &mut [u8], code: u8, param: Option<u8>) -> usize {
    let mut n = 0;
    for b in b"\x1b[" {
        scratch[n] = *b;
        n += 1;
    }
    for b in code.to_string().as_bytes() {
        scratch[n] = *b;
        n += 1;
    }
    if let Some(param) = param {
        scratch[n] = b';';
        n += 1;
        for b in param.to_string().as_bytes() {
            scratch[n] = *b;
            n += 1;
        }
    }
    scratch[n] = b'~';
    n + 1
}

/// Bytes for a virtual key, honoring modifiers.
///
/// Every arm writes into `scratch` and returns a subslice of it, so callers
/// can re-encode or extend the result uniformly.
pub fn vkey_sequence(vk: u16, mods: Modifiers, scratch: &mut [u8]) -> Option<&[u8]> {
    match vk {
        // Ctrl+Backspace is ^H, which line editors tell apart from Backspace
        // and bind to deleting a word (#274).
        VK_BACK => {
            scratch[0] = if mods.ctrl && !mods.alt { 0x08 } else { 0x7f };
            Some(&scratch[..1])
        }
        // Shift+Tab is backtab; Ctrl+Tab has no standard sequence.
        VK_TAB => {
            let n = if mods.shift && !mods.ctrl {
                scratch[..3].copy_from_slice(b"\x1b[Z");
                3
            } else {
                scratch[0] = b'\t';
                1
            };
            Some(&scratch[..n])
        }
        VK_RETURN => {
            scratch[0] = b'\r';
            Some(&scratch[..1])
        }
        VK_ESCAPE => {
            scratch[0] = 0x1b;
            Some(&scratch[..1])
        }
        VK_UP | VK_DOWN | VK_RIGHT | VK_LEFT | VK_HOME | VK_END => {
            let final_byte = match vk {
                VK_UP => b'A',
                VK_DOWN => b'B',
                VK_RIGHT => b'C',
                VK_LEFT => b'D',
                VK_HOME => b'H',
                _ => b'F',
            };
            if mods.any() {
                let n = write_csi_modified(scratch, mods.xterm_param(), final_byte);
                Some(&scratch[..n])
            } else {
                scratch[0] = 0x1b;
                scratch[1] = b'[';
                scratch[2] = final_byte;
                Some(&scratch[..3])
            }
        }
        VK_INSERT | VK_DELETE | VK_PRIOR | VK_NEXT => {
            let code = match vk {
                VK_INSERT => 2u8,
                VK_DELETE => 3,
                VK_PRIOR => 5,
                _ => 6,
            };
            let param = mods.any().then(|| mods.xterm_param());
            let n = write_csi_tilde(scratch, code, param);
            Some(&scratch[..n])
        }
        VK_F1 => {
            scratch[..3].copy_from_slice(b"\x1bOP");
            Some(&scratch[..3])
        }
        VK_F2 => {
            scratch[..3].copy_from_slice(b"\x1bOQ");
            Some(&scratch[..3])
        }
        VK_F3 => {
            scratch[..3].copy_from_slice(b"\x1bOR");
            Some(&scratch[..3])
        }
        VK_F4 => {
            scratch[..3].copy_from_slice(b"\x1bOS");
            Some(&scratch[..3])
        }
        VK_F5..=VK_F12 => {
            // `CSI <code> ~`, with xterm's gaps at 16 and 22. These arms used
            // to copy a 5-byte literal into a 6-byte slice, which panics: any
            // of F5–F12 killed the session (#192).
            let code = match vk {
                VK_F5 => 15u8,
                VK_F6 => 17,
                VK_F7 => 18,
                VK_F8 => 19,
                VK_F9 => 20,
                VK_F10 => 21,
                VK_F11 => 23,
                _ => 24,
            };
            let param = mods.any().then(|| mods.xterm_param());
            let n = write_csi_tilde(scratch, code, param);
            Some(&scratch[..n])
        }
        _ => None,
    }
}

/// Reassemble a UTF-16 surrogate pair. Windows delivers a non-BMP character
/// (an emoji, say) as two `KEY_EVENT`s, one per code unit. Passing each unit
/// to `char::from_u32` yielded `None` for both halves, so the character was
/// silently dropped and could never be typed or pasted.
pub fn decode_utf16_unit(pending: &std::cell::Cell<u16>, unit: u16) -> Option<char> {
    let held = pending.get();
    if (0xD800..0xDC00).contains(&unit) {
        pending.set(unit);
        return None; // wait for the low half
    }
    pending.set(0);
    if (0xDC00..0xE000).contains(&unit) {
        if held == 0 {
            return None; // stray low surrogate
        }
        let cp = 0x1_0000u32 + ((held as u32 - 0xD800) << 10) + (unit as u32 - 0xDC00);
        return char::from_u32(cp);
    }
    char::from_u32(unit as u32)
}

/// Plain-field mirror of Win32's `KEY_EVENT_RECORD`, so the decoding below
/// stays unit-testable off-Windows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct KeyEvent {
    /// `bKeyDown` — non-zero on the down stroke.
    pub key_down: i32,
    /// `wRepeatCount`.
    pub repeat_count: u16,
    /// `wVirtualKeyCode`.
    pub virtual_key_code: u16,
    /// `dwControlKeyState`.
    pub control_key_state: u32,
    /// `uChar.UnicodeChar`.
    pub unicode_char: u16,
}

/// Decode one console `KEY_EVENT` into the VT bytes to forward.
///
/// Returns `None` when the record produces no input. Bytes are written into
/// `scratch` and returned as a subslice of it.
///
/// The rules this encodes:
/// - Only key-down strokes produce bytes; key-up records mirror them and
///   forwarding both doubled every keystroke. The one exception is releasing
///   Alt after typing a character's number on the keypad: that record alone
///   carries the character (#273).
/// - A record carrying neither a virtual key nor a character is synthetic
///   terminal noise (the `ENABLE_VIRTUAL_TERMINAL_INPUT` case) and is
///   dropped (#24).
/// - Any record that DOES carry a character emits it, including vk=0 ones:
///   conhost synthesizes vk=0 records precisely for characters with no
///   mapping on the active keyboard layout — pastes, IME commits, emoji —
///   so filtering on vk==0 alone silently discarded real user text (#51).
/// - Named keys (Backspace/Tab/Return/Escape) resolve by virtual key even
///   when they carry a character, because they need their exact VT byte.
/// - An Alt-held chord is prefixed with ESC — xterm's Meta encoding — whether
///   it arrives as a character record or as a bare virtual-key record
///   (win32-input-mode), so readline bindings like Alt+B / Alt+F work (#62).
pub fn decode_key_event<'a>(
    pending_surrogate: &std::cell::Cell<u16>,
    ev: KeyEvent,
    scratch: &'a mut [u8; 8],
) -> Option<&'a [u8]> {
    if ev.key_down == 0 {
        if ev.virtual_key_code != VK_MENU || ev.unicode_char == 0 {
            return None;
        }
        let scalar = decode_utf16_unit(pending_surrogate, ev.unicode_char)?;
        let len = scalar.encode_utf8(&mut scratch[..]).len();
        return Some(&scratch[..len]);
    }
    let mods = Modifiers::from_control_key_state(ev.control_key_state);

    // Synthetic VT-input records carry neither key nor character.
    if ev.virtual_key_code == 0 && ev.unicode_char == 0 {
        return None;
    }

    let named = matches!(
        ev.virtual_key_code,
        VK_BACK | VK_TAB | VK_RETURN | VK_ESCAPE
    );
    let len = if ev.unicode_char != 0 && !named {
        if mods.ctrl && !mods.alt && !mods.shift && ev.unicode_char == u16::from(b' ') {
            // Ctrl+Space arrives as a plain space with only LEFT_CTRL set;
            // readline expects NUL.
            scratch[1] = 0;
            1
        } else {
            // scratch[0] stays reserved for the ESC Meta prefix below.
            let scalar = decode_utf16_unit(pending_surrogate, ev.unicode_char)?;
            scalar.encode_utf8(&mut scratch[1..]).len()
        }
    } else if let Some(seq) = vkey_sequence(ev.virtual_key_code, mods, &mut scratch[1..]) {
        // Only the length is kept: the bytes were already written into
        // `scratch`, which frees it for the ESC prefix below.
        seq.len()
    } else {
        // No VT sequence for this virtual key (a letter or digit) and no
        // character either — win32-input-mode key-downs look exactly like
        // this. Recover the key's character so the chord still types (#62).
        let ch = vkey_char(ev.virtual_key_code, mods.shift)?;
        ch.encode_utf8(&mut scratch[1..]).len()
    };

    // Alt is Meta: xterm sends ESC before the key's bytes. Sequences that
    // already begin with ESC (modified arrows/editing keys) carry their own
    // modifier parameter and must not be doubled.
    //
    // AltGr reaches us as Ctrl+Alt together with the printable character it
    // produced — `@ { } [ ] \ | ~` on many European layouts. That character
    // is the input, not a Meta chord (#221). A real Ctrl+Alt chord carries a
    // control character or none.
    let altgr = mods.alt
        && mods.ctrl
        && !named
        && char::from_u32(u32::from(ev.unicode_char)).is_some_and(|c| !c.is_control());
    if mods.alt && !altgr && scratch[1] != 0x1b {
        scratch[0] = 0x1b;
        Some(&scratch[..1 + len])
    } else {
        Some(&scratch[1..1 + len])
    }
}

/// Character for layout-stable virtual keys.
///
/// Only keys whose mapping does not depend on the active keyboard layout are
/// covered: letters (shift-aware), digits and space. Shifted punctuation and
/// everything OEM varies per layout, so those yield None — dropping the
/// record beats inventing the wrong character.
pub fn vkey_char(vk: u16, shift: bool) -> Option<char> {
    match vk {
        VK_SPACE => Some(' '),
        0x30..=0x39 => Some((b'0' + (vk as u8 - 0x30)) as char),
        0x41..=0x5A => {
            let letter = (b'a' + (vk as u8 - 0x41)) as char;
            Some(if shift {
                letter.to_ascii_uppercase()
            } else {
                letter
            })
        }
        _ => None,
    }
}

// GetFileType results (mirrored locally like the VK_* constants above so the
// classification below stays testable off-Windows).
pub const FILE_TYPE_UNKNOWN: u32 = 0x0000;
pub const FILE_TYPE_DISK: u32 = 0x0001;
pub const FILE_TYPE_CHAR: u32 = 0x0002;
pub const FILE_TYPE_PIPE: u32 = 0x0003;

/// What kind of handle stdin is, which decides how it may be read.
///
/// `ReadConsoleInputW` only works on a real console input buffer. When `is`
/// is launched from mintty/Git Bash (native children get pipe stdio), from a
/// CI job, or with `< file`, every keystroke read through the console API
/// failed silently — output kept rendering while all typing vanished, or a
/// permanently-signaled file handle spun the event loop. Those handles take a
/// plain byte relay instead (#50).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum StdinKind {
    /// Console input buffer: `ReadConsoleInputW` decodes KEY_EVENTs.
    Console,
    /// Pipe: `PeekNamedPipe` gates the `ReadFile` relay so the reader never
    /// blocks on keystrokes that have not arrived yet.
    Pipe,
    /// Disk file or non-console character device: `ReadFile` returns
    /// immediately, and EOF ends its usefulness.
    Stream,
    /// No usable stdin handle (NULL / INVALID_HANDLE_VALUE).
    None,
}

impl StdinKind {
    /// Classify from probe results; pure so the decision table runs in tests.
    ///
    /// `is_console` is the `GetConsoleMode` probe (a console input buffer is
    /// the only handle kind it succeeds on), `handle_valid` rejects NULL and
    /// INVALID_HANDLE_VALUE, and `file_type` is the `GetFileType` result.
    pub fn from_parts(is_console: bool, handle_valid: bool, file_type: u32) -> Self {
        if is_console {
            return Self::Console;
        }
        if !handle_valid {
            return Self::None;
        }
        match file_type {
            FILE_TYPE_PIPE => Self::Pipe,
            _ => Self::Stream,
        }
    }

    /// Whether poll() should wait on stdin at all. A spent stream must leave
    /// the wait set: file and device handles stay signaled forever, so keeping
    /// them in reported readiness nothing could consume, ~100% CPU (#50). A
    /// missing handle makes WaitForMultipleObjects fail outright, which starved
    /// PTY reads until the screen froze.
    pub fn pollable(self, eof: bool) -> bool {
        match self {
            Self::None => false,
            Self::Stream => !eof,
            Self::Console | Self::Pipe => true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    const SHIFT: u32 = 0x0010;
    const LEFT_CTRL: u32 = 0x0008;
    const LEFT_ALT: u32 = 0x0002;

    fn seq(vk: u16, state: u32) -> Vec<u8> {
        let mods = Modifiers::from_control_key_state(state);
        let mut scratch = [0u8; 8];
        vkey_sequence(vk, mods, &mut scratch).unwrap().to_vec()
    }

    /// Unmodified keys keep their plain sequences.
    #[test]
    fn plain_keys_are_unchanged() {
        assert_eq!(seq(VK_UP, 0), b"\x1b[A");
        assert_eq!(seq(VK_DOWN, 0), b"\x1b[B");
        assert_eq!(seq(VK_TAB, 0), b"\t");
        assert_eq!(seq(VK_BACK, 0), b"\x7f");
        assert_eq!(seq(VK_DELETE, 0), b"\x1b[3~");
    }

    /// The vkey table used to emit plain sequences regardless of modifiers, so
    /// `config::matches_modified` could never match on Windows.
    #[test]
    fn modified_arrows_use_the_xterm_encoding() {
        // 1 + ctrl(4) = 5
        assert_eq!(seq(VK_UP, LEFT_CTRL), b"\x1b[1;5A");
        // 1 + shift(1) = 2
        assert_eq!(seq(VK_DOWN, SHIFT), b"\x1b[1;2B");
        // 1 + shift(1) + alt(2) + ctrl(4) = 8
        assert_eq!(seq(VK_LEFT, SHIFT | LEFT_ALT | LEFT_CTRL), b"\x1b[1;8D");
    }

    /// Shift+Tab is backtab; Ctrl+Tab has no standard sequence and stays Tab.
    #[test]
    fn shift_tab_is_backtab() {
        assert_eq!(seq(VK_TAB, SHIFT), b"\x1b[Z");
        assert_eq!(seq(VK_TAB, LEFT_CTRL), b"\t");
        assert_eq!(seq(VK_TAB, SHIFT | LEFT_CTRL), b"\t");
    }

    #[test]
    fn modified_editing_keys_carry_the_parameter() {
        assert_eq!(seq(VK_DELETE, LEFT_CTRL), b"\x1b[3;5~");
        assert_eq!(seq(VK_PRIOR, SHIFT), b"\x1b[5;2~");
    }

    #[test]
    fn xterm_parameter_matches_the_config_encoding() {
        let ctrl = Modifiers::from_control_key_state(LEFT_CTRL);
        assert_eq!(ctrl.xterm_param(), 5);
        let shift = Modifiers::from_control_key_state(SHIFT);
        assert_eq!(shift.xterm_param(), 2);
        assert!(!Modifiers::default().any());
    }

    /// A non-BMP character arrives as two records, one per UTF-16 unit.
    /// Decoding each unit alone yielded `None` for both, dropping the input.
    #[test]
    fn surrogate_pairs_are_reassembled() {
        let pending = Cell::new(0u16);
        // U+1F600 GRINNING FACE = D83D DE00
        assert_eq!(decode_utf16_unit(&pending, 0xD83D), None);
        assert_eq!(decode_utf16_unit(&pending, 0xDE00), Some('😀'));
        assert_eq!(pending.get(), 0);
    }

    #[test]
    fn bmp_characters_decode_directly() {
        let pending = Cell::new(0u16);
        assert_eq!(decode_utf16_unit(&pending, 'a' as u16), Some('a'));
        assert_eq!(decode_utf16_unit(&pending, 0x00E9), Some('é'));
        // Ctrl-A arrives as the C0 control byte.
        assert_eq!(decode_utf16_unit(&pending, 0x0001), Some('\u{1}'));
    }

    /// A stray low surrogate must not panic or emit garbage.
    #[test]
    fn stray_surrogates_are_dropped() {
        let pending = Cell::new(0u16);
        assert_eq!(decode_utf16_unit(&pending, 0xDE00), None);
        // A high surrogate followed by a normal character abandons the pair.
        assert_eq!(decode_utf16_unit(&pending, 0xD83D), None);
        assert_eq!(decode_utf16_unit(&pending, 'x' as u16), Some('x'));
        assert_eq!(pending.get(), 0);
    }

    /// The sequences this module emits must be exactly the ones
    /// `config::KeyBinding::matches` looks for — otherwise a configured
    /// Ctrl-Down or Shift-Tab binding still never fires on Windows.
    #[test]
    fn emitted_sequences_satisfy_the_configured_bindings() {
        use crate::config::KeyBinding;

        let ctrl_down = KeyBinding {
            key: "down".into(),
            shift: false,
            control: true,
        };
        assert!(ctrl_down.matches(&seq(VK_DOWN, LEFT_CTRL)));

        let shift_up = KeyBinding {
            key: "up".into(),
            shift: true,
            control: false,
        };
        assert!(shift_up.matches(&seq(VK_UP, SHIFT)));

        let shift_tab = KeyBinding {
            key: "tab".into(),
            shift: true,
            control: false,
        };
        assert!(shift_tab.matches(&seq(VK_TAB, SHIFT)));

        // And a plain binding is still satisfied by the plain sequence.
        let plain_down = KeyBinding::new("down");
        assert!(plain_down.matches(&seq(VK_DOWN, 0)));
        // ...but not by the modified one.
        assert!(!plain_down.matches(&seq(VK_DOWN, LEFT_CTRL)));
    }

    fn decode(ev: KeyEvent) -> Option<Vec<u8>> {
        let pending = Cell::new(0u16);
        let mut scratch = [0u8; 8];
        decode_key_event(&pending, ev, &mut scratch).map(<[u8]>::to_vec)
    }

    fn key(vk: u16, ch: u16, state: u32) -> KeyEvent {
        KeyEvent {
            key_down: 1,
            virtual_key_code: vk,
            control_key_state: state,
            unicode_char: ch,
            ..KeyEvent::default()
        }
    }

    /// Characters with no mapping on the active keyboard layout — pastes,
    /// IME commits, CJK text — arrive from conhost as vk=0 records carrying
    /// the character. The old unconditional vk==0 filter dropped them, so a
    /// pasted `修复bug` reached the shell as `bug` (#51).
    #[test]
    fn vk0_records_carrying_text_are_emitted() {
        // U+4FEE 修 = e4 bf ae
        assert_eq!(decode(key(0, 0x4FEE, 0)), Some(vec![0xE4, 0xBF, 0xAE]));
        // ASCII paste survives too (it also rides vk=0 synthesis).
        assert_eq!(decode(key(0, b'a' as u16, 0)), Some(b"a".to_vec()));
    }

    /// A record with neither a virtual key nor a character is the synthetic
    /// ENABLE_VIRTUAL_TERMINAL_INPUT noise the #24 fix was written for.
    #[test]
    fn synthetic_records_without_character_are_dropped() {
        assert_eq!(decode(key(0, 0, 0)), None);
    }

    /// Non-BMP paste arrives as two vk=0 records; both must survive.
    #[test]
    fn vk0_surrogate_pairs_are_emitted() {
        let pending = Cell::new(0u16);
        let mut scratch = [0u8; 8];
        assert_eq!(
            decode_key_event(&pending, key(0, 0xD83D, 0), &mut scratch),
            None
        );
        assert_eq!(
            decode_key_event(&pending, key(0, 0xDE00, 0), &mut scratch),
            Some("😀".as_bytes())
        );
    }

    /// Key-up strokes and unmapped virtual keys still produce nothing.
    #[test]
    fn silent_records_stay_silent() {
        let mut up = key(VK_RETURN, b'\r' as u16, 0);
        up.key_down = 0;
        assert_eq!(decode(up), None);
        // A virtual key this layer has no sequence for (numpad digits) and no
        // character is not inventable input.
        const VK_NUMPAD0: u16 = 0x60;
        assert_eq!(decode(key(VK_NUMPAD0, 0, 0)), None);
    }

    /// Printable keys keep emitting their character, and named keys resolve by
    /// virtual key rather than by their console character.
    #[test]
    fn char_and_named_key_paths_are_preserved() {
        assert_eq!(
            decode(key(b'B' as u16, b'b' as u16, 0)),
            Some(b"b".to_vec())
        );
        // Backspace carries 0x08 but readline needs DEL.
        assert_eq!(decode(key(VK_BACK, 0x08, 0)), Some(vec![0x7f]));
        assert_eq!(
            decode(key(VK_RETURN, b'\r' as u16, 0)),
            Some(b"\r".to_vec())
        );
        assert_eq!(decode(key(VK_UP, 0, 0)), Some(b"\x1b[A".to_vec()));
    }

    const RIGHT_ALT: u32 = 0x0001;

    /// Alt chords must reach readline as Meta (`ESC <key>`), not vanish or
    /// arrive bare. Under win32-input-mode Alt+B arrives as a bare virtual
    /// key with no character; without it, as a character record with the ALT
    /// bit set. Both encodings now produce `\x1bb` (#62).
    #[test]
    fn alt_chords_get_the_esc_prefix() {
        // win32-input-mode shape: vk only.
        assert_eq!(
            decode(key(b'B' as u16, 0, LEFT_ALT)),
            Some(b"\x1bb".to_vec())
        );
        // character-record shape: char plus ALT.
        assert_eq!(
            decode(key(b'B' as u16, b'b' as u16, LEFT_ALT)),
            Some(b"\x1bb".to_vec())
        );
        assert_eq!(
            decode(key(b'1' as u16, 0, LEFT_ALT)),
            Some(b"\x1b1".to_vec())
        );
        assert_eq!(
            decode(key(0, b'x' as u16, RIGHT_ALT)),
            Some(b"\x1bx".to_vec())
        );
    }

    /// Alt over keys that already have VT sequences prefixes those bytes
    /// instead of dropping the modifier.
    #[test]
    fn alt_over_named_keys_is_prefixed() {
        assert_eq!(
            decode(key(VK_BACK, 0x08, LEFT_ALT)),
            Some(b"\x1b\x7f".to_vec())
        );
        assert_eq!(
            decode(key(VK_RETURN, b'\r' as u16, LEFT_ALT)),
            Some(b"\x1b\r".to_vec())
        );
        assert_eq!(decode(key(VK_TAB, 0, LEFT_ALT)), Some(b"\x1b\t".to_vec()));
    }

    /// Modified cursor keys already encode Alt in their CSI parameter; they
    /// must not gain a second ESC.
    #[test]
    fn alt_cursor_keys_keep_their_parameter() {
        assert_eq!(
            decode(key(VK_LEFT, 0, LEFT_ALT)),
            Some(b"\x1b[1;3D".to_vec())
        );
        assert_eq!(
            decode(key(VK_RIGHT, 0, LEFT_ALT | SHIFT)),
            Some(b"\x1b[1;4C".to_vec())
        );
    }

    /// #192: every function key decodes — F5–F12 used to panic — and
    /// carries modifiers the way the editing keys do.
    #[test]
    fn function_keys_decode_with_and_without_modifiers() {
        let expected: [(u16, &[u8]); 12] = [
            (VK_F1, b"\x1bOP"),
            (VK_F2, b"\x1bOQ"),
            (VK_F3, b"\x1bOR"),
            (VK_F4, b"\x1bOS"),
            (VK_F5, b"\x1b[15~"),
            (VK_F6, b"\x1b[17~"),
            (VK_F7, b"\x1b[18~"),
            (VK_F8, b"\x1b[19~"),
            (VK_F9, b"\x1b[20~"),
            (VK_F10, b"\x1b[21~"),
            (VK_F11, b"\x1b[23~"),
            (VK_F12, b"\x1b[24~"),
        ];
        for (vk, bytes) in expected {
            assert_eq!(decode(key(vk, 0, 0)), Some(bytes.to_vec()), "vk {vk:#x}");
        }
        assert_eq!(decode(key(VK_F5, 0, SHIFT)), Some(b"\x1b[15;2~".to_vec()));
        assert_eq!(
            decode(key(VK_F12, 0, LEFT_CTRL | LEFT_ALT | SHIFT)),
            Some(b"\x1b[24;8~".to_vec())
        );
    }

    /// #221: AltGr (Ctrl+Alt plus the printable character it produced) types
    /// that character. A Ctrl+Alt chord without a printable character is
    /// still a Meta chord.
    #[test]
    fn altgr_characters_are_typed_not_meta_prefixed() {
        for (vk, ch) in [
            (b'Q' as u16, '@'),
            (b'7' as u16, '{'),
            (0xDB, '\\'),
            (0xDD, '~'),
        ] {
            assert_eq!(
                decode(key(vk, ch as u16, RIGHT_ALT | LEFT_CTRL)),
                Some(ch.to_string().into_bytes()),
                "{ch}"
            );
        }
        assert_eq!(
            decode(key(0, 'ł' as u16, RIGHT_ALT | LEFT_CTRL)),
            Some("ł".as_bytes().to_vec())
        );
        // Ctrl+Alt+A: the character is ^A, so it stays ESC ^A.
        assert_eq!(
            decode(key(b'A' as u16, 0x01, LEFT_CTRL | LEFT_ALT)),
            Some(b"\x1b\x01".to_vec())
        );
        // Plain Alt chords are unchanged.
        assert_eq!(
            decode(key(b'B' as u16, b'b' as u16, LEFT_ALT)),
            Some(b"\x1bb".to_vec())
        );
    }

    /// Ctrl+Space is NUL in readline, not a literal space; plain space and
    /// shifted letters are untouched.
    #[test]
    fn ctrl_space_collapses_to_nul() {
        assert_eq!(decode(key(VK_SPACE, 0x20, LEFT_CTRL)), Some(vec![0]));
        assert_eq!(decode(key(VK_SPACE, 0x20, 0)), Some(b" ".to_vec()));
        assert_eq!(decode(key(b'B' as u16, 0, SHIFT)), Some(b"B".to_vec()));
    }

    /// stdin classification (#50): a console buffer keeps the event reader;
    /// pipes and files take the byte relay; a missing handle is unusable.
    #[test]
    fn stdin_kinds_follow_the_probe_results() {
        use StdinKind as K;
        // A console input buffer is whatever GetConsoleMode accepts.
        assert_eq!(K::from_parts(true, true, FILE_TYPE_CHAR), K::Console);
        // mintty / Git Bash / CI: a pipe.
        assert_eq!(K::from_parts(false, true, FILE_TYPE_PIPE), K::Pipe);
        // `is start < file` or NUL.
        assert_eq!(K::from_parts(false, true, FILE_TYPE_DISK), K::Stream);
        assert_eq!(K::from_parts(false, true, FILE_TYPE_CHAR), K::Stream);
        // No stdin at all.
        assert_eq!(K::from_parts(false, false, FILE_TYPE_UNKNOWN), K::None);
    }

    /// A spent stream must leave the poll set — it stays signaled forever,
    /// which is what spun one core at 100% — while consoles and pipes stay in.
    #[test]
    fn only_spent_streams_leave_the_poll_set() {
        use StdinKind as K;
        assert!(K::Console.pollable(false));
        assert!(K::Console.pollable(true)); // events are consumed, never EOF
        assert!(K::Pipe.pollable(false));
        assert!(!K::Stream.pollable(true));
        assert!(K::Stream.pollable(false));
        assert!(!K::None.pollable(false));
    }

    /// #273: a character typed as Alt and its number on the keypad arrives
    /// when Alt is released, and nowhere else.
    #[test]
    fn releasing_alt_delivers_the_character_typed_on_the_keypad() {
        let release = |vk: u16, ch: u16| KeyEvent {
            key_down: 0,
            ..key(vk, ch, 0)
        };
        assert_eq!(decode(release(VK_MENU, 0xe9)), Some("é".into()));
        assert_eq!(decode(release(VK_MENU, 0x20ac)), Some("€".into()));
        // Any other key-up only mirrors its key-down.
        assert_eq!(decode(release(VK_MENU, 0)), None);
        assert_eq!(decode(release(0x41, u16::from(b'a'))), None);
        assert_eq!(decode(release(VK_BACK, 0x08)), None);
    }

    /// #274: Windows shells bind Ctrl+Backspace to deleting a word.
    #[test]
    fn ctrl_backspace_is_not_backspace() {
        const LEFT_CTRL: u32 = 0x0008;
        assert_eq!(decode(key(VK_BACK, 0x7f, LEFT_CTRL)), Some(vec![0x08]));
        assert_eq!(decode(key(VK_BACK, 0x08, 0)), Some(vec![0x7f]));
    }
}
