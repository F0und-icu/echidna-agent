//! Terminal steering uses the same cancellation boundary as Ctrl+C.

use std::future::Future;
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use tokio::io::{AsyncBufReadExt, BufReader, Lines, Stdin};
use tokio::sync::mpsc;

use crate::app::cancellation::AgentCancellation;
use crate::app::input_time::{ReceivedInput, capture_input, queue_input};
use crate::ports::input_clock::{InputClock, InputClockError};
use crate::terminal_console::{Edit, InputMode, Terminal, TerminalEditor};

struct SystemInputClock;

impl InputClock for SystemInputClock {
    fn now(&self) -> Result<crate::domain::session::TaskInputTime, InputClockError> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(InputClockError::new)?;
        let seconds = i64::try_from(now.as_secs()).map_err(InputClockError::new)?;
        Ok(crate::domain::session::TaskInputTime {
            unix_seconds: seconds,
            nanoseconds: now.subsec_nanos(),
            timezone: host_timezone(seconds),
        })
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn host_timezone(seconds: i64) -> crate::domain::session::TimeZoneObservation {
    use crate::domain::session::TimeZoneObservation;
    #[cfg(target_pointer_width = "64")]
    let stamp = seconds as libc::time_t;
    #[cfg(target_pointer_width = "32")]
    let Ok(stamp) = libc::time_t::try_from(seconds) else {
        return TimeZoneObservation::Unknown;
    };
    let mut result = std::mem::MaybeUninit::<libc::tm>::uninit();
    // localtime_r writes into our own tm and observes the host's configured
    // timezone for this exact instant without changing process environment.
    let converted = unsafe { libc::localtime_r(&stamp, result.as_mut_ptr()) };
    if converted.is_null() {
        return TimeZoneObservation::Unknown;
    }
    let result = unsafe { result.assume_init() };
    let Ok(offset_seconds) = i32::try_from(result.tm_gmtoff) else {
        return TimeZoneObservation::Unknown;
    };
    let name = if result.tm_zone.is_null() {
        None
    } else {
        unsafe { std::ffi::CStr::from_ptr(result.tm_zone) }
            .to_str()
            .ok()
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
    };
    TimeZoneObservation::HostSystem {
        offset_seconds,
        name,
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn host_timezone(_seconds: i64) -> crate::domain::session::TimeZoneObservation {
    crate::domain::session::TimeZoneObservation::Unknown
}

pub(super) enum ChatInput {
    Lines(Lines<BufReader<Stdin>>, Arc<dyn InputClock>),
    Terminal {
        // Join the only input reader before the terminal restoration guard.
        reader: TerminalReader,
        terminal: Terminal,
    },
}

impl ChatInput {
    pub(super) fn new() -> io::Result<Self> {
        let clock: Arc<dyn InputClock> = Arc::new(SystemInputClock);
        Self::with_clock(clock)
    }

    fn with_clock(clock: Arc<dyn InputClock>) -> io::Result<Self> {
        if crate::chat_display::JsonLines::current().is_some() {
            return Ok(Self::Lines(
                BufReader::new(tokio::io::stdin()).lines(),
                clock,
            ));
        }
        Ok(match Terminal::start()? {
            Some((terminal, editor)) => Self::Terminal {
                reader: TerminalReader::start(editor, clock)?,
                terminal,
            },
            None => Self::Lines(BufReader::new(tokio::io::stdin()).lines(), clock),
        })
    }

    pub(super) fn prompt(
        &self,
        mode: InputMode,
        recovery: Option<&str>,
        active_processes: bool,
        mcp: Option<&crate::adapters::mcp::McpRuntime>,
    ) -> io::Result<()> {
        if let Some(stream) = crate::chat_display::JsonLines::current() {
            return stream.send(crate::chat_display::Event::Input {
                mode: match mode {
                    InputMode::Task => "task",
                    InputMode::Paste => "paste",
                    InputMode::Processing => "processing",
                },
                recovery,
                active_processes,
                mcp: mcp.map(|runtime| runtime.session().observations()),
            });
        }
        match self {
            Self::Terminal { terminal, .. } => terminal.mode(mode),
            Self::Lines(..) if mode == InputMode::Processing => Ok(()),
            Self::Lines(..) => {
                use std::io::Write;
                write!(io::stdout(), "{}", mode.prompt())?;
                io::stdout().flush()
            }
        }
    }

    pub(super) fn processing(&self, follow_up: bool) -> io::Result<()> {
        self.prompt(InputMode::Processing, None, false, None)?;
        if follow_up && matches!(self, Self::Terminal { .. }) {
            use std::io::Write;
            writeln!(
                crate::terminal_console::stderr(),
                "[Follow-up accepted; starting processing]"
            )?;
        }
        Ok(())
    }

    pub(super) async fn next_line(&mut self) -> io::Result<Option<ReceivedInput>> {
        let Self::Terminal { terminal, reader } = self else {
            let Self::Lines(lines, clock) = self else {
                unreachable!()
            };
            return lines
                .next_line()
                .await?
                .map(|line| capture_input(line, clock.as_ref()))
                .transpose();
        };
        loop {
            let line = reader.received.recv().await.ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "terminal input reader stopped",
                )
            })??;
            if line
                .as_ref()
                .is_some_and(|line| line.text.trim().is_empty())
                && terminal.input_mode()? != InputMode::Paste
            {
                continue;
            }
            return Ok(line);
        }
    }

    pub(super) fn end_paste(&self) -> io::Result<()> {
        if let Self::Terminal { terminal, .. } = self {
            terminal.mode(InputMode::Task)?;
        }
        Ok(())
    }
}

pub(super) struct TerminalReader {
    received: mpsc::Receiver<io::Result<Option<ReceivedInput>>>,
    stopping: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl TerminalReader {
    fn start(editor: TerminalEditor, clock: Arc<dyn InputClock>) -> io::Result<Self> {
        let (sender, received) = mpsc::channel(1);
        let stopping = Arc::new(AtomicBool::new(false));
        let worker_stopping = Arc::clone(&stopping);
        let worker = thread::Builder::new()
            .name("echidna-terminal-input".to_owned())
            .spawn(move || {
                if let Err(error) = Self::read(editor, &sender, &worker_stopping, clock.as_ref()) {
                    // The receiver is closed only when the Chat itself exits.
                    let _ = sender.blocking_send(Err(error));
                }
            })?;
        Ok(Self {
            received,
            stopping,
            worker: Some(worker),
        })
    }

    fn read(
        editor: TerminalEditor,
        sender: &mpsc::Sender<io::Result<Option<ReceivedInput>>>,
        stopping: &AtomicBool,
        clock: &dyn InputClock,
    ) -> io::Result<()> {
        while !stopping.load(Ordering::Acquire) {
            editor.drain_previews()?;
            if !event::poll(Duration::from_millis(20))? {
                continue;
            }
            let message = match Self::apply(&editor, event::read()?)? {
                ReaderEvent::Edited => continue,
                ReaderEvent::Line(line) => capture_input(line, clock).map(Some),
                ReaderEvent::Rejected(error) => Err(error),
                ReaderEvent::Eof => {
                    let _ = sender.blocking_send(Ok(None));
                    return Ok(());
                }
            };
            if sender.blocking_send(message).is_err() {
                return Ok(());
            }
        }
        Ok(())
    }

    fn apply(terminal: &TerminalEditor, event: Event) -> io::Result<ReaderEvent> {
        let edit = match event {
            Event::Key(key) if key.kind != KeyEventKind::Release => match key.code {
                KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    terminal.edit(Edit::Clear)?;
                    return Ok(ReaderEvent::Rejected(io::Error::new(
                        io::ErrorKind::Interrupted,
                        "Ctrl-C",
                    )));
                }
                KeyCode::Char('d') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    if terminal.empty()? {
                        return Ok(ReaderEvent::Eof);
                    }
                    Edit::Delete
                }
                KeyCode::Char('a') if key.modifiers == KeyModifiers::CONTROL => Edit::Home,
                KeyCode::Char('e') if key.modifiers == KeyModifiers::CONTROL => Edit::End,
                KeyCode::Char('u') if key.modifiers == KeyModifiers::CONTROL => Edit::EraseBefore,
                KeyCode::Char('k') if key.modifiers == KeyModifiers::CONTROL => Edit::EraseAfter,
                KeyCode::Char('w') if key.modifiers == KeyModifiers::CONTROL => Edit::EraseWord,
                KeyCode::Char('b') if key.modifiers == KeyModifiers::ALT => Edit::WordLeft,
                KeyCode::Char('f') if key.modifiers == KeyModifiers::ALT => Edit::WordRight,
                KeyCode::Left if key.modifiers == KeyModifiers::CONTROL => Edit::WordLeft,
                KeyCode::Right if key.modifiers == KeyModifiers::CONTROL => Edit::WordRight,
                KeyCode::Char(text)
                    if !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                        && !text.is_control() =>
                {
                    Edit::Insert(text.to_string())
                }
                KeyCode::Enter => Edit::Submit,
                KeyCode::Char('j' | 'm') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    Edit::Submit
                }
                KeyCode::Left => Edit::Left,
                KeyCode::Right => Edit::Right,
                KeyCode::Home => Edit::Home,
                KeyCode::End => Edit::End,
                KeyCode::Backspace => Edit::Backspace,
                KeyCode::Delete => Edit::Delete,
                _ => return Ok(ReaderEvent::Edited),
            },
            Event::Paste(text) => {
                // crossterm uses lossy UTF-8 for bracketed paste. Reject
                // its ambiguous replacement marker rather than send guessed bytes.
                if text.contains('\u{fffd}') {
                    terminal.edit(Edit::Clear)?;
                    return Ok(ReaderEvent::Rejected(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "paste contains an ambiguous UTF-8 replacement character",
                    )));
                }
                if text
                    .chars()
                    .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
                {
                    terminal.edit(Edit::Clear)?;
                    return Ok(ReaderEvent::Rejected(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "paste contains terminal control characters",
                    )));
                }
                Edit::Paste(text)
            }
            Event::Resize(columns, _) => Edit::Resize(columns),
            _ => return Ok(ReaderEvent::Edited),
        };
        Ok(match terminal.edit(edit)? {
            Some(line) => ReaderEvent::Line(line),
            None => ReaderEvent::Edited,
        })
    }
}

impl Drop for TerminalReader {
    fn drop(&mut self) {
        self.received.close();
        self.stopping.store(true, Ordering::Release);
        self.worker
            .take()
            .expect("terminal input reader joins once")
            .join()
            .expect("terminal input reader panicked");
    }
}

enum ReaderEvent {
    Edited,
    Line(String),
    Rejected(io::Error),
    Eof,
}

/// Pipes keep their sequential input contract. Only actual terminal lines
/// interrupt a running Turn; a queued line is processed by the normal CLI
/// boundary after cancellation settles, never inside the sampling plan.
pub(super) async fn interruptible<F>(
    operation: F,
    cancellation: &AgentCancellation,
    lines: &mut ChatInput,
    terminal: bool,
    closed: &mut bool,
    pending: &mut Option<ReceivedInput>,
) -> io::Result<F::Output>
where
    F: Future,
{
    tokio::pin!(operation);
    let mut read_terminal = terminal && !*closed;
    loop {
        tokio::select! {
            // A ready terminal correction takes precedence over a ready next
            // model/tool poll. No already-started effect is claimed undone.
            biased;
            signal = tokio::signal::ctrl_c() => {
                signal?;
                cancellation.cancel();
                return Ok(operation.await);
            }
            line = lines.next_line(), if read_terminal => {
                match line {
                    Ok(Some(line)) if line.text.trim().is_empty() => continue,
                    Ok(Some(line)) => {
                        queue_input(pending, line);
                        console_eprintln!("\n[interrupt requested] Waiting for the current operation to settle; no rollback or background-process stop is implied.");
                        cancellation.cancel();
                        return Ok(operation.await);
                    }
                    Ok(None) => {
                        *closed = true;
                        read_terminal = false;
                    }
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {
                        cancellation.cancel();
                        return Ok(operation.await);
                    }
                    Err(error) => {
                        console_eprintln!("[input rejected] {error}; cancelling the current Turn. Re-enter your instruction after the stop.");
                        cancellation.cancel();
                        // Preserve an App/durability error from cancellation;
                        // a malformed terminal line must not mask its outcome.
                        return Ok(operation.await);
                    }
                }
            }
            result = &mut operation => return Ok(result),
        }
    }
}

pub(super) fn reject_pending(pending: &mut Option<ReceivedInput>) {
    if pending.take().is_some() {
        console_eprintln!(
            "[queued input not submitted or saved] Resolve the stop, then re-enter your instruction explicitly. No automatic retry."
        );
    }
}
