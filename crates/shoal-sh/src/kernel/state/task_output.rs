//! Bounded live view of a running task's external-command output.

use crate::exec::incomplete_utf8_tail;
use crate::kernel::wire::strip_ansi;
use std::collections::VecDeque;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

/// Bytes retained per task; older bytes are dropped and reported as a gap.
pub(crate) const TASK_OUTPUT_RETAINED: usize = 64 * 1024;
/// Largest page one `task.output` call returns.
pub(crate) const TASK_OUTPUT_PAGE: usize = 8 * 1024;

#[derive(Default)]
struct Ring {
    bytes: VecDeque<u8>,
    /// Stream offset of `bytes[0]`.
    start: u64,
    /// When subscribers were last told, and how long to wait before the next.
    notified: Option<(Instant, Duration)>,
    /// Bytes arrived since the last announcement.
    unannounced: bool,
    /// A trailing announcement is already waiting out the gap.
    scheduled: bool,
    /// The task has finished; late chunks are ignored so `eof` stays true.
    closed: bool,
}

impl Ring {
    fn announce(&mut self, now: Instant) -> Announce {
        let gap = match self.notified {
            None => FIRST_NOTIFY_GAP,
            Some((at, gap)) => {
                let waited = now.saturating_duration_since(at);
                if waited < gap {
                    if std::mem::replace(&mut self.scheduled, true) {
                        return Announce::Nothing;
                    }
                    return Announce::After(gap - waited);
                }
                (gap * 2).min(MAX_NOTIFY_GAP)
            }
        };
        self.notified = Some((now, gap));
        self.unannounced = false;
        Announce::Now
    }
}

/// What the holder of a [`TaskOutput`] should do about subscribers.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Announce {
    Nothing,
    Now,
    /// Call [`TaskOutput::flush`] after this long.
    After(Duration),
}

#[derive(Default)]
pub(crate) struct TaskOutput(Mutex<Ring>);

/// The gap between announcements starts here and doubles each time, up to
/// [`MAX_NOTIFY_GAP`]. Reads do not reset it, so neither a chatty child nor a
/// fast poller can flood the bounded event ring.
const FIRST_NOTIFY_GAP: Duration = Duration::from_secs(1);
const MAX_NOTIFY_GAP: Duration = Duration::from_secs(30);

pub(crate) struct OutputPage {
    pub(crate) offset: u64,
    pub(crate) next_offset: u64,
    pub(crate) end: u64,
    pub(crate) text: String,
}

impl TaskOutput {
    /// Append a chunk and say what to do about announcing it: the first time
    /// at once, then at growing intervals while output keeps arriving.
    pub(crate) fn push(&self, chunk: &[u8]) -> Announce {
        self.push_at(chunk, Instant::now())
    }

    fn push_at(&self, chunk: &[u8], now: Instant) -> Announce {
        let mut ring = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if ring.closed {
            return Announce::Nothing;
        }
        ring.bytes.extend(chunk);
        let excess = ring.bytes.len().saturating_sub(TASK_OUTPUT_RETAINED);
        ring.bytes.drain(..excess);
        ring.start += excess as u64;
        ring.unannounced = true;
        ring.announce(now)
    }

    /// The trailing announcement an [`Announce::After`] asked for, so a last
    /// burst before a child goes quiet is still reported.
    pub(crate) fn flush(&self) -> Announce {
        self.flush_at(Instant::now())
    }

    fn flush_at(&self, now: Instant) -> Announce {
        let mut ring = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        ring.scheduled = false;
        if ring.closed || !ring.unannounced {
            return Announce::Nothing;
        }
        ring.announce(now)
    }

    pub(crate) fn close(&self) {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).closed = true;
    }

    /// Read from `offset` (clamped into the retained window). `finished` says
    /// no more bytes can arrive, so a trailing partial character is emitted.
    pub(crate) fn page(&self, offset: u64, finished: bool, strip: bool) -> OutputPage {
        let ring = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let end = ring.start + ring.bytes.len() as u64;
        let evicted = offset < ring.start;
        let mut offset = offset.clamp(ring.start, end);
        // Dropping old bytes can leave the window starting inside a character.
        if evicted {
            offset += ring
                .bytes
                .iter()
                .take(3)
                .take_while(|&&b| b & 0xC0 == 0x80)
                .count() as u64;
        }
        let skip = (offset - ring.start) as usize;
        let mut page: Vec<u8> = ring
            .bytes
            .iter()
            .skip(skip)
            .take(TASK_OUTPUT_PAGE)
            .copied()
            .collect();
        let more = offset + (page.len() as u64) < end;
        if more || !finished {
            page.truncate(page.len() - incomplete_utf8_tail(&page));
            if strip {
                page.truncate(page.len() - incomplete_escape_tail(&page));
            }
        }
        let text = String::from_utf8_lossy(&page);
        OutputPage {
            offset,
            next_offset: offset + page.len() as u64,
            end,
            text: if strip {
                strip_ansi(&text)
            } else {
                text.into_owned()
            },
        }
    }
}

/// Length of an unfinished terminal escape sequence at the end of `bytes`, held
/// back so the next page can strip it whole. Only a short tail is considered,
/// so a page always makes progress.
fn incomplete_escape_tail(bytes: &[u8]) -> usize {
    let tail = &bytes[bytes.len().saturating_sub(64)..];
    let Some(at) = tail.iter().rposition(|&b| b == 0x1b) else {
        return 0;
    };
    let sequence = &tail[at..];
    let done = match sequence.get(1) {
        None => false,
        Some(b'[') => sequence[2..].iter().any(|b| (0x40..=0x7e).contains(b)),
        Some(b']') => sequence.contains(&0x07),
        Some(_) => true,
    };
    if done { 0 } else { sequence.len() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pages_hold_back_split_characters_until_complete() {
        let out = TaskOutput::default();
        let e = "é".as_bytes();
        out.push(b"a");
        out.push(&e[..1]);
        let first = out.page(0, false, false);
        assert_eq!((first.text.as_str(), first.next_offset), ("a", 1));
        out.push(&e[1..]);
        assert_eq!(out.page(first.next_offset, false, false).text, "é");
    }

    #[test]
    fn retention_is_bounded_and_the_gap_is_visible_in_offset() {
        let out = TaskOutput::default();
        out.push(&vec![b'x'; TASK_OUTPUT_RETAINED + 10]);
        let page = out.page(0, true, false);
        assert_eq!(page.offset, 10);
        assert_eq!(page.text.len(), TASK_OUTPUT_PAGE);
        assert_eq!(page.end, (TASK_OUTPUT_RETAINED + 10) as u64);
    }

    #[test]
    fn a_window_starting_inside_a_character_skips_to_the_next_one() {
        let out = TaskOutput::default();
        out.push("é".as_bytes());
        out.push(&vec![b'x'; TASK_OUTPUT_RETAINED - 1]);
        let page = out.page(0, true, false);
        assert_eq!(page.offset, 2);
        assert!(page.text.starts_with('x'));
    }

    #[test]
    fn announcements_back_off_however_often_the_reader_polls() {
        let out = TaskOutput::default();
        let t = Instant::now();
        let sent = (0..600)
            .filter(|&second| {
                out.page(0, false, false);
                out.push_at(b"x", t + Duration::from_secs(second)) == Announce::Now
            })
            .count();
        // Ten minutes of continuous output and polling.
        assert!((20..=25).contains(&sent), "{sent} announcements");
    }

    #[test]
    fn a_burst_inside_the_gap_gets_one_trailing_announcement() {
        let out = TaskOutput::default();
        let t = Instant::now();
        assert_eq!(out.push_at(b"a", t), Announce::Now);
        let half = FIRST_NOTIFY_GAP / 2;
        assert_eq!(out.push_at(b"b", t + half), Announce::After(half));
        assert_eq!(out.push_at(b"c", t + half), Announce::Nothing);
        assert_eq!(out.flush_at(t + FIRST_NOTIFY_GAP), Announce::Now);
        assert_eq!(out.flush_at(t + FIRST_NOTIFY_GAP), Announce::Nothing);
    }

    #[test]
    fn stripping_never_splits_an_escape_sequence_between_pages() {
        let out = TaskOutput::default();
        out.push(b"a\x1b[3");
        let first = out.page(0, false, true);
        assert_eq!((first.text.as_str(), first.next_offset), ("a", 1));
        out.push(b"2mb\x1b[0m");
        assert_eq!(out.page(first.next_offset, false, true).text, "b");
    }
}
