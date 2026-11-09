// SPDX-License-Identifier: MPL-2.0

use ostd::const_assert;

use super::termio::{CCtrlCharId, CTermios, CTermios2, CTermiosSpeeds, CWinSize};
use crate::{
    device::tty::termio::{CInputFlags, CLocalFlags},
    prelude::*,
    process::signal::{
        constants::{SIGINT, SIGQUIT},
        sig_num::SigNum,
    },
    util::ring_buffer::RingBuffer,
};

// This implementation references the implementation of Linux:
// <https://elixir.bootlin.com/linux/latest/source/include/linux/tty_ldisc.h>

const LINE_CAPACITY: usize = 4095;
const BUFFER_CAPACITY: usize = 8192;

// `LINE_CAPACITY` must be less than `BUFFER_CAPACITY`. Otherwise, `write()` can be blocked
// indefinitely if both the current line and the buffer are full, so even the line terminator won't
// be accepted.
const_assert!(LINE_CAPACITY < BUFFER_CAPACITY);

pub struct LineDiscipline {
    /// Current line
    current_line: CurrentLine,
    /// Read buffer
    read_buffer: RingBuffer<u8>,
    /// Termios
    termios: CTermios2,
    /// Window size
    winsize: CWinSize,
}

struct CurrentLine {
    buffer: Box<[u8]>,
    len: usize,
}

impl Default for CurrentLine {
    fn default() -> Self {
        Self {
            buffer: vec![0; LINE_CAPACITY].into_boxed_slice(),
            len: 0,
        }
    }
}

impl CurrentLine {
    /// Pushes a character to the current line.
    fn push_char(&mut self, ch: u8) {
        // If the line is full, the character will be ignored, but other actions such as echoing
        // and signaling will work as normal. This will never block the caller, even if the input
        // comes from the pseduoterminal master.
        if self.len == self.buffer.len() {
            return;
        }

        self.buffer[self.len] = ch;
        self.len += 1;
    }

    /// Clears the current line and returns the bytes in it.
    fn drain(&mut self) -> &[u8] {
        let chs = &self.buffer[..self.len];
        self.len = 0;
        chs
    }

    /// Removes the last character, if it is present.
    fn backspace(&mut self) {
        self.len = self.len.saturating_sub(1);
    }

    /// Returns the number of characters in the current line.
    fn len(&self) -> usize {
        self.len
    }

    /// Returns the number of characters that `word_backspace` would erase.
    fn word_backspace_len(&self) -> usize {
        let mut pos = self.len;
        // Skip trailing whitespace
        while pos > 0 && self.buffer[pos - 1].is_ascii_whitespace() {
            pos -= 1;
        }
        // Skip the word
        while pos > 0 && !self.buffer[pos - 1].is_ascii_whitespace() {
            pos -= 1;
        }
        self.len - pos
    }

    /// Removes the last word (for WERASE).
    fn word_backspace(&mut self) {
        let count = self.word_backspace_len();
        self.len = self.len.saturating_sub(count);
    }
}

impl LineDiscipline {
    /// Creates a new line discipline.
    pub fn new() -> Self {
        Self {
            current_line: CurrentLine::default(),
            read_buffer: RingBuffer::new(BUFFER_CAPACITY),
            termios: CTermios2::default(),
            winsize: CWinSize::default(),
        }
    }

    /// Pushes a character to the line discipline.
    pub fn push_char<F1: FnMut(SigNum), F2: FnMut(&[u8])>(
        &mut self,
        ch: u8,
        mut signal_callback: F1,
        echo_callback: F2,
    ) -> Result<()> {
        let ch = if self.termios.input_flags().contains(CInputFlags::ICRNL) && ch == b'\r' {
            b'\n'
        } else {
            ch
        };

        if let Some(signum) = char_to_signal(ch, &self.termios) {
            if !self.termios.local_flags().contains(CLocalFlags::NOFLSH) {
                self.drain_input();
            }
            if self.termios.local_flags().contains(CLocalFlags::ECHO) {
                self.output_char(ch, echo_callback);
            }
            signal_callback(signum);
            return Ok(());
        }

        // Typically, a TTY in raw mode does not echo. But the TTY can also be in a CBREAK mode,
        // with ICANON closed and ECHO opened.
        if self.termios.local_flags().contains(CLocalFlags::ECHO) {
            self.output_char(ch, echo_callback);
        }

        if self.is_full() {
            // If the buffer is full, we should not push the character into the buffer. The caller
            // can silently ignore the error (if the input comes from the keyboard) or block the
            // user space (if the input comes from the pseduoterminal master).
            return_errno_with_message!(Errno::EAGAIN, "the buffer is full");
        }

        // Raw mode
        if !self.termios.is_canonical_mode() {
            // Note that `unwrap()` below won't fail because we checked `is_full()` above.
            self.read_buffer.push(ch).unwrap();
            return Ok(());
        }

        // Canonical mode

        let mut interpreted = false;

        if ch == self.termios.special_char(CCtrlCharId::VKILL) {
            // Erase current line
            self.current_line.drain();
            interpreted = true;
        }

        if ch == self.termios.special_char(CCtrlCharId::VERASE) {
            // Type backspace
            self.current_line.backspace();
            interpreted = true;
        }

        if ch == self.termios.special_char(CCtrlCharId::VWERASE)
            && self.termios.local_flags().contains(CLocalFlags::IEXTEN)
        {
            // Erase the last word (WERASE; only meaningful when IEXTEN is set).
            self.current_line.word_backspace();
            interpreted = true;
        }

        if is_line_terminator(ch, &self.termios) {
            // A new line is met. Move all bytes in `current_line` to `read_buffer`.
            // Note that `unwrap()` below won't fail because we checked `is_full()` above.
            self.flush_line().unwrap();
            self.read_buffer.push(ch).unwrap();
            interpreted = true;
        }

        if !interpreted {
            // Everything else is data, including TAB and the control bytes
            // that have no canonical-mode meaning. Linux's n_tty stores them
            // verbatim; filtering out "non-printable" bytes silently dropped
            // every tab (and control byte) typed into a canonical terminal.
            self.current_line.push_char(ch);
        }

        Ok(())
    }

    // TODO: respect output flags
    fn output_char<F: FnMut(&[u8])>(&self, ch: u8, mut echo_callback: F) {
        let local_flags = self.termios.local_flags();
        let canonical = self.termios.is_canonical_mode();
        match ch {
            b'\n' => echo_callback(b"\n"),
            b'\r' => echo_callback(b"\r\n"),
            // Linux echoes a tab as a tab even when ECHOCTL is set; only the
            // other control characters are shown as ^X.
            b'\t' => echo_callback(b"\t"),
            ch if canonical && ch == self.termios.special_char(CCtrlCharId::VERASE) => {
                if local_flags.contains(CLocalFlags::ECHOE) {
                    echo_callback(b"\x08 \x08");
                } else {
                    echo_callback(b"\x08");
                }
            }
            ch if canonical
                && local_flags.contains(CLocalFlags::IEXTEN)
                && ch == self.termios.special_char(CCtrlCharId::VWERASE) =>
            {
                // WERASE erases the last word; echo BS-SP-BS for each erased
                // character when ECHOE is set, else a single BS.
                if local_flags.contains(CLocalFlags::ECHOE) {
                    let count = self.current_line.word_backspace_len();
                    for _ in 0..count {
                        echo_callback(b"\x08 \x08");
                    }
                } else {
                    echo_callback(b"\x08");
                }
            }
            ch if canonical && ch == self.termios.special_char(CCtrlCharId::VKILL) => {
                if local_flags.contains(CLocalFlags::ECHOKE) {
                    // Erase each character on screen with BS-SP-BS
                    for _ in 0..self.current_line.len() {
                        echo_callback(b"\x08 \x08");
                    }
                }
                if local_flags.contains(CLocalFlags::ECHOK) {
                    echo_callback(b"\n");
                }
            }
            ch if is_printable_char(ch) => echo_callback(&[ch]),
            ch if is_ctrl_char(ch) && local_flags.contains(CLocalFlags::ECHOCTL) => {
                echo_callback(&[b'^', ctrl_char_to_printable(ch)]);
            }
            _ => {}
        }
    }

    /// Reads bytes from `self` to `dst`, returning the actual bytes read.
    ///
    /// # Errors
    ///
    /// If no bytes are available or the available bytes are fewer than `min(dst.len(), vmin)`,
    /// this method returns [`Errno::EAGAIN`].
    pub fn try_read(&mut self, dst: &mut [u8]) -> Result<usize> {
        let vmin = self.termios.special_char(CCtrlCharId::VMIN);
        let vtime = self.termios.special_char(CCtrlCharId::VTIME);

        if vtime != 0 {
            warn!("non-zero VTIME is not supported");
        }

        // If `vmin` is zero or `dst` is empty, the following condition will always be false. This
        // is correct, as the expected behavior is to never block or return `EAGAIN`.
        if self.buffer_len() < dst.len().min(vmin as _) {
            return_errno_with_message!(
                Errno::EAGAIN,
                "the characters in the buffer are not enough"
            );
        }

        for (i, dst_i) in dst.iter_mut().enumerate() {
            let Some(ch) = self.read_buffer.pop() else {
                // No more characters
                return Ok(i);
            };

            if self.termios.is_canonical_mode() && is_eof(ch, &self.termios) {
                // This allows the userspace program to see `Ok(0)`
                return Ok(i);
            }

            *dst_i = ch;

            if self.termios.is_canonical_mode() && is_line_terminator(ch, &self.termios) {
                // Read until line terminators in canonical mode
                return Ok(i + 1);
            }
        }

        Ok(dst.len())
    }

    pub fn drain_input(&mut self) {
        self.current_line.drain();
        self.read_buffer.clear();
    }

    pub fn buffer_len(&self) -> usize {
        self.read_buffer.len()
    }

    pub fn is_full(&self) -> bool {
        self.read_buffer.len() + self.current_line.len() >= self.read_buffer.capacity()
    }

    pub fn termios(&self) -> &CTermios2 {
        &self.termios
    }

    pub fn set_termios(&mut self, termios: CTermios) {
        let termios2 = CTermios2::new(
            termios,
            CTermiosSpeeds::from_termios(&termios, *self.termios.speeds()),
        );
        self.set_termios2(termios2);
    }

    pub fn set_termios2(&mut self, termios2: CTermios2) {
        self.termios = termios2;

        // When switching to raw mode, any pending input bytes should become immediately available.
        // Note that `unwrap()` below won't fail because we checked `is_full()` in `push_char`.
        // TODO: Define the correct behavior for pending bytes when switching back to canonical mode.
        if !self.termios.is_canonical_mode() {
            self.flush_line().unwrap();
        }
    }

    /// Flushes the bytes in the current line into the read buffer.
    fn flush_line(&mut self) -> Option<()> {
        let bytes = self.current_line.drain();
        self.read_buffer.push_slice(bytes)
    }

    pub fn window_size(&self) -> CWinSize {
        self.winsize
    }

    pub fn set_window_size(&mut self, winsize: CWinSize) {
        self.winsize = winsize;
    }
}

fn is_line_terminator(ch: u8, termios: &CTermios) -> bool {
    if ch == b'\n'
        || ch == termios.special_char(CCtrlCharId::VEOF)
        || ch == termios.special_char(CCtrlCharId::VEOL)
    {
        return true;
    }

    if termios.local_flags().contains(CLocalFlags::IEXTEN)
        && ch == termios.special_char(CCtrlCharId::VEOL2)
    {
        return true;
    }

    false
}

fn is_eof(ch: u8, termios: &CTermios) -> bool {
    ch == termios.special_char(CCtrlCharId::VEOF)
}

fn is_printable_char(ch: u8) -> bool {
    // Bytes above 0x7f carry UTF-8 text (a Chinese character is three of
    // them), and there is no character set here to ask: Linux stores and
    // echoes them verbatim instead of treating them as control characters.
    // Filtering them out here silently dropped every non-ASCII byte typed
    // into a canonical-mode terminal.
    (0x20..0x7f).contains(&ch) || ch >= 0x80
}

fn is_ctrl_char(ch: u8) -> bool {
    if ch == b'\r' || ch == b'\n' {
        return false;
    }

    (0..0x20).contains(&ch)
}

fn char_to_signal(ch: u8, termios: &CTermios) -> Option<SigNum> {
    if !termios.local_flags().contains(CLocalFlags::ISIG) {
        return None;
    }

    match ch {
        ch if ch == termios.special_char(CCtrlCharId::VINTR) => Some(SIGINT),
        ch if ch == termios.special_char(CCtrlCharId::VQUIT) => Some(SIGQUIT),
        _ => None,
    }
}

fn ctrl_char_to_printable(ch: u8) -> u8 {
    debug_assert!(is_ctrl_char(ch));
    ch + b'A' - 1
}

#[cfg(ktest)]
mod tests {
    use ostd::prelude::ktest;

    use super::*;

    #[ktest]
    fn isig_generates_signals_outside_canonical_mode() {
        let mut line_discipline = LineDiscipline::new();
        let mut termios = CTermios::default();
        termios.local_flags_mut().remove(CLocalFlags::ICANON);
        line_discipline.set_termios(termios);
        let mut received_signal = None;

        line_discipline.push_char(b'x', |_| {}, |_| {}).unwrap();
        line_discipline
            .push_char(
                CCtrlCharId::VINTR.default_char(),
                |signal| received_signal = Some(signal),
                |_| {},
            )
            .unwrap();

        assert_eq!(received_signal, Some(SIGINT));
        assert_eq!(line_discipline.buffer_len(), 0);
    }

    #[ktest]
    fn canonical_mode_keeps_utf8_bytes() {
        let mut line_discipline = LineDiscipline::new();
        let mut echoed = [0u8; 8];
        let mut echoed_len = 0;

        for &ch in "你好\n".as_bytes() {
            let mut echo = |bytes: &[u8]| {
                echoed[echoed_len..echoed_len + bytes.len()].copy_from_slice(bytes);
                echoed_len += bytes.len();
            };
            line_discipline.push_char(ch, |_| {}, &mut echo).unwrap();
        }

        assert_eq!(&echoed[..echoed_len], "你好\n".as_bytes());

        let mut dst = [0u8; 16];
        let read = line_discipline.try_read(&mut dst).unwrap();
        assert_eq!(&dst[..read], "你好\n".as_bytes());
    }

    #[ktest]
    fn canonical_mode_keeps_tab_and_control_bytes() {
        let mut line_discipline = LineDiscipline::new();
        let mut echoed = Vec::new();

        for &ch in b"a\tb\x01c\n" {
            let mut echo = |bytes: &[u8]| echoed.extend_from_slice(bytes);
            line_discipline.push_char(ch, |_| {}, &mut echo).unwrap();
        }

        // TAB is echoed as itself; the other control byte is shown as ^A.
        assert_eq!(echoed, b"a\tb^Ac\n");

        let mut dst = [0u8; 16];
        let read = line_discipline.try_read(&mut dst).unwrap();
        assert_eq!(&dst[..read], b"a\tb\x01c\n");
    }
}
