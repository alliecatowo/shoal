//! Bounded live view of a running task's external-command output.

use std::collections::VecDeque;
use std::sync::{Mutex, PoisonError};

/// Bytes retained per task; older bytes are dropped and reported as a gap.
pub(crate) const TASK_OUTPUT_RETAINED: usize = 64 * 1024;
/// Largest page one `task.output` call returns.
pub(crate) const TASK_OUTPUT_PAGE: usize = 8 * 1024;

#[derive(Default)]
struct Ring {
    bytes: VecDeque<u8>,
    /// Stream offset of `bytes[0]`.
    start: u64,
    /// A reader has looked since the last notification.
    notified: bool,
}

#[derive(Default)]
pub(crate) struct TaskOutput(Mutex<Ring>);

pub(crate) struct OutputPage {
    pub(crate) offset: u64,
    pub(crate) next_offset: u64,
    pub(crate) end: u64,
    pub(crate) text: String,
}

impl TaskOutput {
    /// Append a chunk. Returns `true` when subscribers should be notified:
    /// once, then not again until a reader has called [`TaskOutput::page`], so
    /// a chatty child cannot flood the bounded event channel.
    pub(crate) fn push(&self, chunk: &[u8]) -> bool {
        let mut ring = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        ring.bytes.extend(chunk);
        let excess = ring.bytes.len().saturating_sub(TASK_OUTPUT_RETAINED);
        ring.bytes.drain(..excess);
        ring.start += excess as u64;
        !std::mem::replace(&mut ring.notified, true)
    }

    /// Read from `offset` (clamped into the retained window). `finished` says
    /// no more bytes can arrive, so a trailing partial character is emitted.
    pub(crate) fn page(&self, offset: u64, finished: bool) -> OutputPage {
        let mut ring = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        ring.notified = false;
        let end = ring.start + ring.bytes.len() as u64;
        let offset = offset.clamp(ring.start, end);
        let skip = (offset - ring.start) as usize;
        let mut page: Vec<u8> = ring
            .bytes
            .iter()
            .skip(skip)
            .take(TASK_OUTPUT_PAGE)
            .copied()
            .collect();
        let more = offset + (page.len() as u64) < end;
        if (more || !finished)
            && let Some(partial) = incomplete_utf8_tail(&page)
        {
            page.truncate(page.len() - partial);
        }
        OutputPage {
            offset,
            next_offset: offset + page.len() as u64,
            end,
            text: String::from_utf8_lossy(&page).into_owned(),
        }
    }
}

/// Length of an unfinished multi-byte character at the end of `bytes`.
fn incomplete_utf8_tail(bytes: &[u8]) -> Option<usize> {
    (1..=bytes.len().min(3)).find(|&n| {
        std::str::from_utf8(&bytes[bytes.len() - n..])
            .is_err_and(|e| e.valid_up_to() == 0 && e.error_len().is_none())
    })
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
        let first = out.page(0, false);
        assert_eq!((first.text.as_str(), first.next_offset), ("a", 1));
        out.push(&e[1..]);
        assert_eq!(out.page(first.next_offset, false).text, "é");
    }

    #[test]
    fn retention_is_bounded_and_the_gap_is_visible_in_offset() {
        let out = TaskOutput::default();
        out.push(&vec![b'x'; TASK_OUTPUT_RETAINED + 10]);
        let page = out.page(0, true);
        assert_eq!(page.offset, 10);
        assert_eq!(page.text.len(), TASK_OUTPUT_PAGE);
        assert_eq!(page.end, (TASK_OUTPUT_RETAINED + 10) as u64);
    }

    #[test]
    fn notification_rearms_only_after_a_read() {
        let out = TaskOutput::default();
        assert!(out.push(b"1"));
        assert!(!out.push(b"2"));
        out.page(0, false);
        assert!(out.push(b"3"));
    }
}
