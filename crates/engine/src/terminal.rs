//! A text screen for a guest's serial port: the lines a serial console shows, with a cursor on the
//! last one, backed by `craft-vt100`. The desktop's serial terminal and `serial-send` both read
//! guest output through it.

/// Lines kept for scrolling back. Older ones are dropped.
pub const SCROLLBACK: usize = craft_vt100::DEFAULT_SCROLLBACK;

pub use craft_vt100::{Screen, join_history, plain_lines};

#[cfg(test)]
const WIDTH: usize = craft_vt100::DEFAULT_LINE_WIDTH;

#[test]
fn a_line_editor_and_colours_leave_the_text_a_reader_sees() {
    let mut screen = Screen::default();
    // A prompt in colour, a typo rubbed out with backspace and an erase, then the answer.
    screen.feed(b"\x1b[1;32mkest>\x1b[0m lz\x08 \x08s\r\nhello\r\n");
    assert_eq!(screen.text(), "kest> ls\nhello\n");
    // A line redrawn from its start, cut where the cursor is.
    screen.feed(b"progress 10%\rprogress 100%\r\n\x1b]0;title\x07done\x1b[K");
    assert!(screen.text().ends_with("progress 100%\ndone"));
    assert_eq!(plain_lines(b"one\r\ntwo  \r\n"), ["one", "two"]);
}

#[test]
fn erasing_up_to_the_cursor_keeps_what_follows_it() {
    let mut screen = Screen::default();
    screen.feed(b"first\r\none two\x08\x08\x08\x08\x1b[1J");
    assert_eq!(screen.text(), "first\n    two", "the line above stays for scrolling back");
}

#[test]
fn text_typed_inside_a_line_moves_the_rest_along() {
    // What a shell sends when a letter is added in the middle of the line: make room, then print it.
    let mut screen = Screen::default();
    screen.feed(b"kest> ct\x08\x1b[@a");
    assert_eq!(screen.text(), "kest> cat");
    screen.feed(b"\x08\x08\x1b[2@ro");
    assert_eq!(screen.text(), "kest> rocat");
    // Erasing characters blanks them and leaves the rest where it is.
    screen.feed(b"\r\x1b[4X");
    assert_eq!(screen.text(), "    > rocat");
    // With a space before the end it is another sequence, which scrolls the screen sideways.
    screen.feed(b"\x1b[2 @");
    assert_eq!(screen.text(), "    > rocat");
    // One too long to be real is dropped whole, not read without its end.
    screen.feed(&[b"\x1b[".as_slice(), &[b'0'; 32], b" @"].concat());
    assert_eq!(screen.text(), "    > rocat");
    // A count the guest chooses never makes the line longer than a line may be.
    screen.feed(b"\x1b[18446744073709551615@\x1b[18446744073709551615X");
    assert!(screen.text().chars().count() <= WIDTH);
}

#[test]
fn a_character_split_between_reads_and_invalid_bytes_are_kept_apart() {
    let mut screen = Screen::default();
    let word = "caf\u{e9}".as_bytes();
    screen.feed(&word[..4]);
    screen.feed(&word[4..]);
    screen.feed(b" \xff!");
    assert_eq!(screen.text(), "caf\u{e9} \u{fffd}!");
}

#[test]
fn control_strings_are_dropped_whole_and_an_unfinished_one_does_not_hide_what_follows() {
    let shown = |bytes: &[u8]| {
        let mut screen = Screen::default();
        screen.feed(bytes);
        screen.text()
    };
    // Device control, privacy, application and start-of-string payloads are not text.
    for introducer in ["P", "X", "^", "_", "]"] {
        assert_eq!(shown(format!("a\x1b{introducer}payload\x1b\\b").as_bytes()), "ab", "ESC {introducer}");
    }
    // An escape sequence with an intermediate byte takes one more.
    assert_eq!(shown(b"a\x1b Fb"), "ab");
    assert_eq!(shown(b"a\x1b$(Bb"), "ab");
    // BEL ends a title. In the other strings it is content.
    assert_eq!(shown(b"a\x1b]0;title\x07b"), "ab");
    assert_eq!(shown(b"a\x1bPx\x07y\x1b\\b"), "ab");
    // A title cut off by a reset ends at the next sequence, and a cancelled one at the cancel.
    assert_eq!(shown(b"a\x1b]0;tit\x1b[0mb"), "ab");
    assert_eq!(shown(b"a\x1b]0;tit\x18b"), "ab");
    // So does a colour cut off half way. A line break inside a sequence still breaks the line.
    assert_eq!(shown(b"a\x1b[1;3\x1b[0mb"), "ab");
    assert_eq!(shown(b"a\x1b[1;3\r\n1mb"), "a\nb");
}

#[test]
fn the_cursor_is_drawn_where_the_next_character_goes() {
    let mut screen = Screen::default();
    screen.feed(b"kest> ");
    assert_eq!(screen.text_with_cursor('_'), "kest> _");
    screen.feed(b"ab\x1b[2D");
    assert_eq!(screen.text_with_cursor('_'), "kest> _b");
    assert_eq!(screen.text(), "kest> ab");
}

#[test]
fn scrollback_and_line_length_stay_bounded_under_a_flood() {
    let mut screen = Screen::default();
    screen.feed(&vec![b'x'; WIDTH * 3]);
    assert!(screen.text().len() <= WIDTH);
    for _ in 0..SCROLLBACK * 2 {
        screen.feed(b"line\n");
    }
    assert!(screen.lines() <= SCROLLBACK);
    // An overlong sequence is dropped whole, and the text after it shows.
    let mut long = vec![0x1b, b'['];
    long.extend(vec![b'1'; 100]);
    long.extend_from_slice(b"Avisible");
    screen.feed(&long);
    assert!(screen.text().ends_with("line\nvisible"));
}

#[test]
fn counts_the_guest_chooses_stay_inside_the_line() {
    // The largest count a 64-bit parameter holds, after two characters and a backspace.
    let mut screen = Screen::default();
    screen.feed(b"ab\x08\x1b[18446744073709551615P\x1b[18446744073709551615Cz\x1b[18446744073709551615G!");
    assert!(screen.text().starts_with('a') && screen.text().chars().count() <= WIDTH);
}

#[test]
fn output_seen_in_the_log_and_on_the_socket_is_shown_once() {
    assert_eq!(join_history(b"boot\r\nkest> ".to_vec(), b"kest> "), b"boot\r\nkest> ");
    assert_eq!(join_history(b"boot\r\nkes".to_vec(), b"kest> "), b"boot\r\nkest> ");
    assert_eq!(join_history(b"boot\r\n".to_vec(), b"kest> "), b"boot\r\nkest> ");
    assert_eq!(join_history(Vec::new(), b"x"), b"x");
}

/// A connection to a running guest's serial socket. QEMU serves no other client until it is dropped.
pub struct SerialTerminal {
    #[cfg(qemu_host)]
    pub(crate) port: boxcraft_host::managed::serial::Terminal,
    #[cfg(not(qemu_host))]
    pub(crate) port: std::convert::Infallible,
    /// The end of what the guest wrote before the connection, from the serial log, to show first.
    pub earlier: Vec<u8>,
}

impl SerialTerminal {
    /// Send bytes to the guest as typed.
    pub fn send(&mut self, bytes: &[u8]) -> Result<(), String> {
        #[cfg(qemu_host)]
        return self.port.send(bytes);
        #[cfg(not(qemu_host))]
        {
            let _ = bytes;
            match self.port {}
        }
    }
    /// What the guest wrote since the last call, and whether the connection has ended.
    pub fn take(&mut self) -> (Vec<u8>, bool) {
        #[cfg(qemu_host)]
        return self.port.take();
        #[cfg(not(qemu_host))]
        match self.port {}
    }
}
