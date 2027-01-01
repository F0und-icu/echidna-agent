//! Built-in Tool output policies and captured byte-offset views.

use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use crate::domain::tools::{OutputStream, PendingOutputCapture};
use serde::Serialize;

pub(super) const OUTPUT_DRAIN_GRACE: Duration = Duration::from_millis(100);
const PTY_WINDOW: usize = 32 * 1024;

#[derive(Default)]
struct PtyWindow {
    prefix_end: usize,
    bytes: Vec<u8>,
}

#[derive(Serialize)]
pub(super) struct OutputSlice {
    offset: u64,
    next_offset: u64,
    pub data: String,
    truncated: bool,
    pub read_error: Option<String>,
}

pub(super) struct BoundedText {
    pub text: String,
    pub original_bytes: usize,
    pub truncated: bool,
}

pub(super) fn bounded_text(bytes: &[u8], max_bytes: usize) -> BoundedText {
    let original_bytes = bytes.len();
    let mut text = String::from_utf8_lossy(bytes).into_owned();
    let truncated = text.len() > max_bytes;
    if truncated {
        let mut end = max_bytes.min(text.len());
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
    }
    BoundedText {
        text,
        original_bytes,
        truncated,
    }
}

/// ToolResult is charged after JSON encoding. Return the unescaped UTF-8
/// length that fits, from the front or back of a valid string.
fn json_text_len(chars: impl Iterator<Item = char>, remaining: &mut usize) -> usize {
    let mut len = 0;
    for ch in chars {
        let width = match ch {
            '"' | '\\' | '\n' | '\r' | '\t' | '\x08' | '\x0c' => 2,
            '\0'..='\x1f' => 6,
            _ => ch.len_utf8(),
        };
        if width > *remaining {
            break;
        }
        *remaining -= width;
        len += ch.len_utf8();
    }
    len
}

/// Cursor offsets count source bytes. Each invalid sequence renders as one
/// replacement character, which may cost more bytes than its source.
pub(super) fn json_prefix_bytes(bytes: &[u8], mut budget: usize) -> usize {
    let mut consumed = 0;
    for chunk in bytes.utf8_chunks() {
        let valid = chunk.valid();
        let len = json_text_len(valid.chars(), &mut budget);
        consumed += len;
        if len < valid.len() || chunk.invalid().is_empty() {
            break;
        }
        let Some(left) = budget.checked_sub(char::REPLACEMENT_CHARACTER.len_utf8()) else {
            break;
        };
        budget = left;
        consumed += chunk.invalid().len();
    }
    consumed
}

/// Bounded process output with one explicit caller-offset interpretation.
/// Jobs and PTY sessions share this byte-first owner so UTF-8 and arbitrary
/// binary streams cannot diverge in their incremental poll behavior.
pub(super) struct CapturedOutput {
    bytes: Vec<u8>,
    // A long-running terminal must still answer after the immutable capture
    // prefix fills. Only PTYs have a volatile overflow window.
    pty_tail: Option<PtyWindow>,
    limit: usize,
    truncated: bool,
    read_error: Option<String>,
    sealed: bool,
    observed_bytes: u64,
    eof: bool,
}

impl CapturedOutput {
    pub(super) fn new(limit: usize) -> Self {
        Self {
            bytes: Vec::new(),
            pty_tail: None,
            limit,
            truncated: false,
            read_error: None,
            sealed: false,
            observed_bytes: 0,
            eof: false,
        }
    }

    pub(super) fn pty() -> Self {
        Self {
            pty_tail: Some(PtyWindow::default()),
            ..Self::new(crate::domain::tools::MAX_CAPTURE_STREAM_BYTES)
        }
    }

    pub(super) fn append(&mut self, bytes: &[u8]) {
        if self.sealed {
            return;
        }
        self.observed_bytes = self.observed_bytes.saturating_add(bytes.len() as u64);
        let available = self.limit.saturating_sub(self.bytes.len());
        let captured = available.min(bytes.len());
        self.bytes.extend_from_slice(&bytes[..captured]);
        if captured < bytes.len()
            && let Some(tail) = &mut self.pty_tail
        {
            if !self.truncated {
                // Carry a code point split by the immutable capture ceiling.
                tail.prefix_end = valid_utf8_prefix(&self.bytes).map_or(self.bytes.len(), str::len);
                tail.bytes.extend_from_slice(&self.bytes[tail.prefix_end..]);
            }
            tail.bytes.extend_from_slice(&bytes[captured..]);
            if tail.bytes.len() > PTY_WINDOW {
                let mut skip = tail.bytes.len() - PTY_WINDOW;
                // Retain up to three extra bytes when the window splits a UTF-8 character.
                let earliest = skip.saturating_sub(3);
                while skip > earliest && tail.bytes[skip] & 0xc0 == 0x80 {
                    skip -= 1;
                }
                tail.bytes.drain(..skip);
            }
        }
        self.truncated |= captured < bytes.len();
    }

    pub(super) fn observation(&self) -> (u64, Option<&str>) {
        (self.observed_bytes, self.read_error.as_deref())
    }

    pub(super) fn pty_cursor(&self) -> u64 {
        // A reader can be between two bytes of one UTF-8 character at write time.
        let tail = &self.pty_tail.as_ref().expect("PTY capture").bytes;
        let bytes = if tail.is_empty() { &self.bytes } else { tail };
        self.observed_bytes
            - valid_utf8_prefix(bytes).map_or(0, |text| (bytes.len() - text.len()) as u64)
    }

    pub(super) fn pty_preview(&self) -> Vec<u8> {
        let tail = &self.pty_tail.as_ref().expect("PTY capture").bytes;
        if tail.len() >= PTY_WINDOW {
            return tail[tail.len() - PTY_WINDOW..].to_vec();
        }
        let end = (self.observed_bytes - tail.len() as u64).min(self.bytes.len() as u64) as usize;
        let mut preview = self.bytes[end.saturating_sub(PTY_WINDOW - tail.len())..end].to_vec();
        preview.extend_from_slice(tail);
        preview
    }

    pub(super) fn set_read_error(&mut self, error: impl Into<String>) {
        if !self.sealed {
            self.read_error = Some(error.into());
        }
    }

    /// Freezes the terminal byte view. A detached reader may still own an OS
    /// handle, but it can no longer mutate output after terminal publication.
    pub(super) fn seal(&mut self) {
        self.sealed = true;
        self.eof = self.read_error.is_none();
    }

    pub(super) fn capture(
        &self,
        stream: OutputStream,
        child_index: Option<u8>,
    ) -> PendingOutputCapture {
        PendingOutputCapture {
            stream,
            child_index,
            bytes: self.bytes.clone(),
            observed_bytes: self.observed_bytes,
            eof: self.eof,
            read_error: self.read_error.clone(),
        }
    }

    /// The tail is from the retained prefix, never from beyond the raw ceiling.
    pub(super) fn preview(&self, limit: usize) -> BoundedText {
        let text = String::from_utf8_lossy(&self.bytes);
        let mut budget = limit;
        let end = json_text_len(text.chars(), &mut budget);
        let truncated = end < text.len();
        let text = if truncated && limit >= 64 {
            let marker = "\n[...retained prefix...]\n";
            // Both marker newlines take an extra byte in JSON.
            let mut head = (limit - marker.len() - 2) / 2;
            let mut tail = head;
            let start = json_text_len(text.chars(), &mut head);
            let last = text.len() - json_text_len(text.chars().rev(), &mut tail);
            format!("{}{}{}", &text[..start], marker, &text[last..])
        } else {
            text[..end].to_owned()
        };
        BoundedText {
            text,
            original_bytes: usize::try_from(self.observed_bytes).unwrap_or(usize::MAX),
            truncated: truncated || self.truncated,
        }
    }

    /// Makes a bounded capture failure visible to callers. The underlying
    /// reader has already been stopped or detached before this is recorded.
    pub(super) fn mark_incomplete(&mut self, reason: impl Into<String>) {
        if !self.sealed {
            self.truncated = true;
            self.read_error = Some(reason.into());
            self.sealed = true;
        }
    }

    pub(super) fn slice_after_offset(
        &self,
        offset: u64,
        max_bytes: usize,
    ) -> Result<OutputSlice, OffsetError> {
        let (bytes, base) = match &self.pty_tail {
            Some(tail) if !tail.bytes.is_empty() && offset >= tail.prefix_end as u64 => {
                (&tail.bytes, self.observed_bytes - tail.bytes.len() as u64)
            }
            _ => (&self.bytes, 0),
        };
        let utf8_prefix = valid_utf8_prefix(bytes);
        let available = utf8_prefix.map_or(bytes.len(), str::len);
        let requested = offset;
        let offset = usize::try_from(requested.saturating_sub(base)).unwrap_or(usize::MAX);
        if offset > available {
            return Err(OffsetError {
                requested,
                available: base + available as u64,
                reason: "offset_out_of_range",
            });
        }
        if utf8_prefix.is_some_and(|text| !text.is_char_boundary(offset)) {
            return Err(OffsetError {
                requested,
                available: base + available as u64,
                reason: "offset_not_utf8_boundary",
            });
        }
        let end = offset + json_prefix_bytes(&bytes[offset..available], max_bytes);
        Ok(OutputSlice {
            offset: base + offset as u64,
            next_offset: base + end as u64,
            data: String::from_utf8_lossy(&bytes[offset..end]).into_owned(),
            truncated: self.truncated || end < available,
            read_error: self.read_error.clone(),
        })
    }
}

fn valid_utf8_prefix(bytes: &[u8]) -> Option<&str> {
    match std::str::from_utf8(bytes) {
        Ok(text) => Some(text),
        Err(error) if error.error_len().is_none() => Some(
            std::str::from_utf8(&bytes[..error.valid_up_to()]).expect("validated UTF-8 prefix"),
        ),
        Err(_) => None,
    }
}
pub(super) struct OffsetError {
    pub(super) requested: u64,
    pub(super) available: u64,
    pub(super) reason: &'static str,
}

pub(super) fn lock_captured_output(
    output: &Arc<Mutex<CapturedOutput>>,
) -> MutexGuard<'_, CapturedOutput> {
    output.lock().unwrap_or_else(|error| error.into_inner())
}

pub(super) fn stream_schema() -> serde_json::Value {
    serde_json::json!({
        "type": "object",
        "properties": {
            "offset": {"type": "integer", "minimum": 0},
            "next_offset": {"type": "integer", "minimum": 0},
            "data": {"type": "string"},
            "truncated": {"type": "boolean"},
            "read_error": {"type": ["string", "null"]}
        },
        "required": ["offset", "next_offset", "data", "truncated", "read_error"],
        "additionalProperties": false
    })
}
