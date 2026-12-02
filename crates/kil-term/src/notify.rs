//! Notifications a program posts with OSC 9 (`ESC ] 9 ; body BEL`) or OSC 777
//! (`ESC ] 777 ; notify ; title ; body BEL`), the way iTerm2, `WezTerm`, Ghostty and rxvt take
//! them. alacritty's parser drops OSCs it doesn't know, so these are picked out of the bytes
//! beside it, across reads that split a sequence.

use std::{
    fs::OpenOptions,
    io::{self, Write},
};

/// How many bytes of an unfinished sequence are kept for the next read before it is given
/// up as not a notification.
const MAX_CARRY: usize = 4096;

/// A notification a program posted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Notification {
    /// What the program called it; empty for OSC 9, which has no title.
    pub title: String,
    /// The text to show.
    pub body: String,
}

const MAX_TITLE_BYTES: usize = 128;
const MAX_BODY_BYTES: usize = 1024;

/// Writes a notification to the nearest ancestor's controlling terminal as OSC 777.
///
/// Hook processes normally have no terminal of their own, so their parent chain is searched
/// without starting `ps`. Control characters in the notification are replaced with spaces and
/// long fields are truncated before the sequence is written.
///
/// Returns `Ok(false)` when no process in the bounded ancestor chain has a controlling terminal.
///
/// # Errors
///
/// Returns an error if the terminal device cannot be resolved under `/dev`, opened for writing,
/// or written in full.
pub fn post_to_ancestor_tty(notification: &Notification) -> io::Result<bool> {
    let Some(tty) = crate::proc_info::ancestor_tty() else {
        return Ok(false);
    };
    let path = crate::proc_info::tty_path(tty)?;
    let mut file = OpenOptions::new().write(true).open(path)?;
    file.write_all(osc777(notification).as_bytes())?;
    Ok(true)
}

fn osc777(notification: &Notification) -> String {
    let mut sequence = String::from("\x1b]777;notify;");
    sequence.push_str(&sanitized(&notification.title, MAX_TITLE_BYTES));
    sequence.push(';');
    sequence.push_str(&sanitized(&notification.body, MAX_BODY_BYTES));
    sequence.push('\x07');
    sequence
}

fn sanitized(text: &str, max_bytes: usize) -> String {
    let mut clean = String::with_capacity(text.len().min(max_bytes));
    let mut truncated = false;
    for ch in text.chars() {
        let ch = if ch.is_control() { ' ' } else { ch };
        if clean.len() + ch.len_utf8() > max_bytes {
            truncated = true;
            break;
        }
        clean.push(ch);
    }
    if truncated {
        while clean.len() + '…'.len_utf8() > max_bytes {
            clean.pop();
        }
        clean.push('…');
    }
    clean
}

/// Picks notifications out of a session's output, one read at a time.
#[derive(Debug, Default)]
pub(crate) struct Scanner {
    /// The start of a sequence the last read ended inside.
    carry: Vec<u8>,
}

impl Scanner {
    /// The notifications in `bytes`, with any sequence the previous read left unfinished.
    pub(crate) fn scan(&mut self, bytes: &[u8]) -> Vec<Notification> {
        let mut found = Vec::new();
        let input: Vec<u8>;
        let rest: &[u8] = if self.carry.is_empty() {
            bytes
        } else {
            input = [self.carry.as_slice(), bytes].concat();
            self.carry.clear();
            &input
        };
        let mut from = 0;
        while let Some(start) = find_introducer(rest, from) {
            let after = &rest[start + 2..];
            let Some((payload, used)) = terminated(after) else {
                if rest.len() - start <= MAX_CARRY {
                    self.carry = rest[start..].to_vec();
                }
                return found;
            };
            if let Some(notification) = parse(payload) {
                found.push(notification);
            }
            // `used` stops before a bare ESC ending the payload, so that ESC is examined
            // again as the start of the next introducer, exactly as before.
            from = start + 2 + used;
        }
        if rest.last() == Some(&0x1b) {
            self.carry = vec![0x1b];
        }
        found
    }
}

/// The next `ESC ] 9 ;` or `ESC ] 777 ;` at or after `from` in `rest`.
///
/// The whole read is walked by `memchr` for escapes only; each escape costs a compare against
/// `]` and the introducer, so plain output (the bulk of a session's bytes) costs one vectorized
/// pass instead of a window compare per byte.
fn find_introducer(rest: &[u8], from: usize) -> Option<usize> {
    memchr::memchr_iter(0x1b, &rest[from..])
        .map(|offset| from + offset)
        .find(|&at| is_introducer(&rest[at + 1..]))
}

/// `] 9 ;` or `] 777 ;` after an `ESC`, complete or as much of one as this read got
/// (`]`, `] 9`, `] 777`): a cut-off start is matched so the next read can finish it.
fn is_introducer(after: &[u8]) -> bool {
    let Some(introducer) = after.strip_prefix(b"]") else {
        return false;
    };
    introducer.starts_with(b"9;")
        || introducer.starts_with(b"777;")
        || b"9;".starts_with(introducer)
        || b"777;".starts_with(introducer)
}

/// The payload before the first BEL or `ESC \`, and how many bytes it took with its end.
fn terminated(after: &[u8]) -> Option<(&[u8], usize)> {
    for (i, &byte) in after.iter().enumerate() {
        if byte == 0x07 {
            return Some((&after[..i], i + 1));
        }
        if byte == 0x1b {
            return match after.get(i + 1) {
                Some(b'\\') => Some((&after[..i], i + 2)),
                Some(_) => Some((&after[..i], i)),
                None => None,
            };
        }
    }
    None
}

fn parse(payload: &[u8]) -> Option<Notification> {
    let text = String::from_utf8_lossy(payload);
    if let Some(body) = text.strip_prefix("9;") {
        return Some(Notification {
            title: String::new(),
            body: body.trim().to_string(),
        });
    }
    let rest = text.strip_prefix("777;notify;")?;
    let (title, body) = rest.split_once(';').unwrap_or((rest, ""));
    Some(Notification {
        title: title.trim().to_string(),
        body: body.trim().to_string(),
    })
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;

    fn one(title: &str, body: &str) -> Vec<Notification> {
        vec![Notification {
            title: title.into(),
            body: body.into(),
        }]
    }

    #[test]
    fn an_outgoing_notification_is_a_scannable_osc_777() {
        let notification = Notification {
            title: "Killi".into(),
            body: "Build finished".into(),
        };
        let sequence = osc777(&notification);
        assert_eq!(sequence, "\x1b]777;notify;Killi;Build finished\x07");
        assert_eq!(
            Scanner::default().scan(sequence.as_bytes()),
            vec![notification]
        );
    }

    #[test]
    fn outgoing_text_cannot_inject_terminal_controls() {
        let notification = Notification {
            title: "Killi\x07\n".into(),
            body: "done\x1b]9;fake\x07".into(),
        };
        let sequence = osc777(&notification);
        assert_eq!(sequence, "\x1b]777;notify;Killi  ;done ]9;fake \x07");
        assert_eq!(sequence.matches('\x1b').count(), 1);
        assert_eq!(sequence.matches('\x07').count(), 1);
    }

    #[test]
    fn outgoing_text_is_truncated_on_utf8_boundaries() {
        let notification = Notification {
            title: "t".repeat(MAX_TITLE_BYTES * 2),
            body: "界".repeat(MAX_BODY_BYTES),
        };
        let parsed = Scanner::default()
            .scan(osc777(&notification).as_bytes())
            .remove(0);
        assert_eq!(parsed.title.len(), MAX_TITLE_BYTES);
        assert!(parsed.title.ends_with('…'));
        assert!(parsed.body.len() <= MAX_BODY_BYTES);
        assert!(parsed.body.ends_with('…'));
    }

    /// The scan this replaced: a `windows(2)` walk for `ESC ]` over every byte. Kept as the
    /// oracle the memchr scan must match byte for byte.
    #[derive(Default)]
    struct OldScanner {
        carry: Vec<u8>,
    }

    impl OldScanner {
        fn scan(&mut self, bytes: &[u8]) -> Vec<Notification> {
            let mut found = Vec::new();
            let input: Vec<u8>;
            let mut rest: &[u8] = if self.carry.is_empty() {
                bytes
            } else {
                input = [self.carry.as_slice(), bytes].concat();
                self.carry.clear();
                &input
            };
            while let Some(start) = rest
                .windows(2)
                .position(|window| window == b"\x1b]".as_slice())
            {
                let after = &rest[start + 2..];
                if !(after.starts_with(b"9;")
                    || after.starts_with(b"777;")
                    || b"9;".starts_with(after)
                    || b"777;".starts_with(after))
                {
                    rest = &rest[start + 2..];
                    continue;
                }
                let Some((payload, used)) = terminated(after) else {
                    if rest.len() - start <= MAX_CARRY {
                        self.carry = rest[start..].to_vec();
                    }
                    return found;
                };
                if let Some(notification) = parse(payload) {
                    found.push(notification);
                }
                rest = &after[used..];
            }
            if rest.last() == Some(&0x1b) {
                self.carry = vec![0x1b];
            }
            found
        }
    }

    #[test]
    fn osc_9_and_777_with_either_terminator() {
        let mut scanner = Scanner::default();
        assert_eq!(
            scanner.scan(b"hi\x1b]9;killi: Done\x07there"),
            one("", "killi: Done")
        );
        assert_eq!(
            scanner.scan(b"\x1b]777;notify;killi;Done\x1b\\"),
            one("killi", "Done")
        );
        assert_eq!(
            scanner.scan(b"\x1b]777;notify;no body\x07"),
            one("no body", "")
        );
    }

    #[test]
    fn other_oscs_and_plain_output_are_not_notifications() {
        let mut scanner = Scanner::default();
        assert_eq!(
            scanner.scan(b"\x1b]0;title\x07\x1b]52;c;aGk=\x07\x1b[31mred\x1b[0m\x1b]11;?\x1b\\"),
            Vec::new()
        );
        assert_eq!(scanner.scan(b"\x1b]99;kitty\x07"), Vec::new());
        assert_eq!(scanner.carry, Vec::new());
    }

    #[test]
    fn a_sequence_split_across_reads_is_put_back_together() {
        let mut scanner = Scanner::default();
        assert_eq!(scanner.scan(b"out\x1b]9;Do"), Vec::new());
        assert_eq!(scanner.scan(b"ne\x07more"), one("", "Done"));
        let mut scanner = Scanner::default();
        assert_eq!(scanner.scan(b"x\x1b"), Vec::new());
        assert_eq!(scanner.scan(b"]"), Vec::new());
        assert_eq!(scanner.scan(b"77"), Vec::new());
        assert_eq!(scanner.scan(b"7;notify;a;b\x1b\\"), one("a", "b"));
    }

    #[test]
    fn an_endless_sequence_is_given_up() {
        let mut scanner = Scanner::default();
        assert_eq!(
            scanner.scan(&[b"\x1b]9;".as_slice(), &[b'x'; MAX_CARRY]].concat()),
            Vec::new()
        );
        assert_eq!(scanner.carry, Vec::new());
        assert_eq!(scanner.scan(b"\x07\x1b]9;ok\x07"), one("", "ok"));
    }

    #[test]
    fn a_cut_off_introducer_leads_the_next_read() {
        // The part of an introducer a read ends inside, how to continue it, and what the
        // joined sequence must find.
        let cases: [(&[u8], &[u8], &str, &str); 6] = [
            (b"\x1b]", b"9;front body\x07", "", "front body"),
            (
                b"\x1b]7",
                b"77;notify;t for title;b\x07",
                "t for title",
                "b",
            ),
            (
                b"\x1b]77",
                b"7;notify;t for title;b\x07",
                "t for title",
                "b",
            ),
            (
                b"\x1b]777",
                b";notify;t for title;b\x07",
                "t for title",
                "b",
            ),
            (
                b"\x1b]777;",
                b"notify;t for title;b\x07",
                "t for title",
                "b",
            ),
            (b"\x1b]9", b";front body\x07", "", "front body"),
        ];
        for (partial, completion, title, body) in cases {
            let mut scanner = Scanner::default();
            // Bytes before the cut-off sequence must not ride along in the carry.
            let first_read = [b"plain output".as_slice(), partial].concat();
            assert_eq!(scanner.scan(&first_read), Vec::new(), "{partial:?}");
            assert_eq!(
                scanner.carry,
                partial.to_vec(),
                "carry holds only the cut-off introducer {partial:?}"
            );
            assert_eq!(
                scanner.scan(completion),
                one(title, body),
                "completing {partial:?}"
            );
            assert_eq!(scanner.carry, Vec::new());
        }
    }

    #[test]
    fn an_escape_at_the_end_of_a_read_waits_for_its_next_byte() {
        // A lone ESC might start an OSC; the byte after it decides, and that byte is still
        // unseen when the read ends on the ESC.
        let mut scanner = Scanner::default();
        assert_eq!(scanner.scan(b"idle\x1b"), Vec::new());
        assert_eq!(scanner.carry, b"\x1b".to_vec());
        // `>` is not the OSC introducer `]`: the bytes were never a sequence.
        assert_eq!(scanner.scan(b">"), Vec::new());
        assert_eq!(scanner.carry, Vec::new());

        // When it is `]`, the sequence starts.
        let mut scanner = Scanner::default();
        assert_eq!(scanner.scan(b"idle\x1b"), Vec::new());
        assert_eq!(scanner.scan(b"]9;late\x07"), one("", "late"));

        // A payload ending on ESC waits for the byte that tells `ESC \` from a bare ESC
        // terminator; either way the notification arrives.
        let mut scanner = Scanner::default();
        assert_eq!(scanner.scan(b"\x1b]9;tail\x1b"), Vec::new());
        assert_eq!(scanner.carry, b"\x1b]9;tail\x1b".to_vec());
        assert_eq!(scanner.scan(b">"), one("", "tail"));
        let mut scanner = Scanner::default();
        assert_eq!(scanner.scan(b"\x1b]9;tail\x1b"), Vec::new());
        assert_eq!(scanner.scan(b"\\"), one("", "tail"));
    }

    #[test]
    fn an_escape_ends_the_payload_and_its_follower_stays_text() {
        // A bare ESC terminates the payload; the byte after it is not consumed and is
        // examined as the start of whatever comes next.
        let mut scanner = Scanner::default();
        assert_eq!(
            scanner.scan(b"\x1b]9;ab\x1b>cd\x1b]9;ef\x07"),
            [one("", "ab"), one("", "ef")].concat()
        );
    }

    #[test]
    fn an_introducer_split_at_any_byte_still_finds_its_notification() {
        let bytes = b"pre\x1b]777;notify;split;across\x07post\x1b]9;second\x07";
        for cut in 0..=bytes.len() {
            let mut scanner = Scanner::default();
            let mut found = scanner.scan(&bytes[..cut]);
            found.extend(scanner.scan(&bytes[cut..]));
            assert_eq!(
                found,
                [one("split", "across"), one("", "second")].concat(),
                "cut at {cut}"
            );
        }
    }

    #[test]
    fn the_memchr_scan_matches_the_old_windows_walk() {
        let buffers: [&[u8]; 12] = [
            b"plain output, no escapes",
            b"hi\x1b]9;killi: Done\x07there",
            b"\x1b]777;notify;killi;Done\x1b\\",
            b"\x1b]0;title\x07\x1b]52;c;aGk=\x07\x1b[31mred\x1b[0m\x1b]11;?\x1b\\",
            b"\x1b]99;kitty\x07",
            b"\x1b\x1b]9;adjacent escapes\x07",
            b"\x1b]junk between\x1b]9;then found\x07",
            b"a\x1b\x1b]777;notify;x;y\x07z",
            b"\x1b]9;ab\x1b>cd\x1b]9;ef\x07",
            b"side\x1b]9;unterminated",
            b"ends on an escape\x1b",
            b"\x1b]777;notify;only title",
        ];
        for buffer in buffers {
            let mut old = OldScanner::default();
            let mut new = Scanner::default();
            assert_eq!(new.scan(buffer), old.scan(buffer), "{buffer:?} in one read");
            assert_eq!(new.carry, old.carry, "{buffer:?} carry");

            for cut in 0..=buffer.len() {
                let mut old = OldScanner::default();
                let mut new = Scanner::default();
                let mut old_found = old.scan(&buffer[..cut]);
                old_found.extend(old.scan(&buffer[cut..]));
                let mut new_found = new.scan(&buffer[..cut]);
                new_found.extend(new.scan(&buffer[cut..]));
                assert_eq!(new_found, old_found, "{buffer:?} split at {cut}");
                assert_eq!(new.carry, old.carry, "{buffer:?} split at {cut} carry");
            }

            let mut old = OldScanner::default();
            let mut new = Scanner::default();
            let mut old_found = Vec::new();
            let mut new_found = Vec::new();
            for byte in buffer {
                old_found.extend(old.scan(std::slice::from_ref(byte)));
                new_found.extend(new.scan(std::slice::from_ref(byte)));
            }
            assert_eq!(new_found, old_found, "{buffer:?} byte by byte");
            assert_eq!(new.carry, old.carry, "{buffer:?} byte by byte carry");
        }
    }

    #[test]
    fn a_notification_dense_64_kib_read_scans_in_one_pass() {
        // Realistic output: SGR-heavy text with an OSC 9 every few KiB. Equivalence of the
        // scan is covered elsewhere; the measurements printed here (run with `--nocapture`)
        // are the buffer pair the prefilter was measured on.
        fn time(scan: &mut dyn FnMut(&[u8]), bytes: &[u8]) -> Duration {
            const ROUNDS: u32 = 20;
            let started = Instant::now();
            for _ in 0..ROUNDS {
                scan(bytes);
            }
            started.elapsed() / ROUNDS
        }

        let pattern = b"quick brown fox, \x1b[32mgreen\x1b[0m; ";
        let mut buffer = Vec::with_capacity(64 * 1024);
        let mut expected = Vec::new();
        while buffer.len() + pattern.len() + 65 + 14 <= 64 * 1024 {
            buffer.extend_from_slice(pattern);
            buffer.extend_from_slice(&[b'\n'; 64]);
            buffer.extend_from_slice(b"\x1b]9;benchmark\x07");
            expected.extend(one("", "benchmark"));
        }
        while buffer.len() < 64 * 1024 {
            buffer.push(b'.');
        }
        assert_eq!(Scanner::default().scan(&buffer), expected);

        let mut plain = b"plain shell output, no escapes here; ".repeat(64 * 1024 / 38 + 1);
        plain.truncate(64 * 1024);
        assert_eq!(Scanner::default().scan(&plain), Vec::new());

        let mut old_scan = |bytes: &[u8]| {
            let mut scanner = OldScanner::default();
            scanner.scan(bytes);
        };
        let mut new_scan = |bytes: &[u8]| {
            let mut scanner = Scanner::default();
            scanner.scan(bytes);
        };
        eprintln!(
            "64KiB scan (dense: SGR + OSC every few KiB; plain: no escapes): \
             dense old {:?} new {:?}, plain old {:?} new {:?}",
            time(&mut old_scan, &buffer),
            time(&mut new_scan, &buffer),
            time(&mut old_scan, &plain),
            time(&mut new_scan, &plain),
        );
    }
}
