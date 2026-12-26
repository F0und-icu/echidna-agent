//! One local workbench terminal. The pipe owner supplies input and owns the
//! lifetime. No Agent handle, Session, tool registry or persisted transcript.
use std::io::{self, BufRead, Read, Write};
use std::sync::mpsc::{self, RecvTimeoutError, TrySendError};
use std::time::{Duration, Instant};

use base64::{Engine, engine::general_purpose::STANDARD};
use portable_pty::{CommandBuilder, PtySize, native_pty_system};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::Project;

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Input {
    Write { text: String },
    Resize { cols: u16, rows: u16 },
}

enum Event {
    Input(io::Result<String>),
    Closed,
    Output(Vec<u8>),
    End(io::Result<()>),
}

fn emit(value: Value) -> io::Result<()> {
    let mut stdout = io::stdout().lock();
    writeln!(stdout, "{value}")?;
    stdout.flush()
}

fn size(cols: u16, rows: u16) -> PtySize {
    PtySize {
        cols,
        rows,
        pixel_width: 0,
        pixel_height: 0,
    }
}

pub(super) fn run(project: &Project) -> io::Result<()> {
    let pair = native_pty_system()
        .openpty(size(92, 26))
        .map_err(io::Error::other)?;
    let mut reader = pair.master.try_clone_reader().map_err(io::Error::other)?;
    let mut writer = pair.master.take_writer().map_err(io::Error::other)?;
    #[cfg(target_os = "macos")]
    let shell = "/bin/zsh";
    #[cfg(not(target_os = "macos"))]
    let shell = "/bin/sh";
    let mut command = CommandBuilder::new(shell);
    #[cfg(target_os = "macos")]
    command.arg("-f");
    command.arg("-i");
    command.cwd(project.root());
    command.env_clear();
    for name in [
        "HOME", "USER", "LOGNAME", "PATH", "LANG", "LC_CTYPE", "LC_ALL", "TMPDIR",
    ] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    command.env("SHELL", shell);
    command.env("TERM", "xterm-256color");
    command.env("HISTFILE", "/dev/null");
    let mut child = pair
        .slave
        .spawn_command(command)
        .map_err(io::Error::other)?;
    drop(pair.slave);
    let (tx, rx) = mpsc::sync_channel(32);
    // A foreground application in raw mode can fill the PTY input buffer.
    // One ordered writer can block there without blocking shell observation,
    // output draining or the owner's EOF. Keep it alive until the shell exits.
    let (writes, pending) = mpsc::sync_channel::<String>(32);
    let failures = tx.clone();
    std::thread::spawn(move || {
        for text in pending {
            if let Err(error) = writer
                .write_all(text.as_bytes())
                .and_then(|()| writer.flush())
            {
                let _ = failures.send(Event::Input(Err(error)));
                return;
            }
        }
    });
    let input = tx.clone();
    std::thread::spawn(move || {
        for line in io::stdin().lock().lines() {
            if input.send(Event::Input(line)).is_err() {
                return;
            }
        }
        let _ = input.send(Event::Closed);
    });
    std::thread::spawn(move || {
        let mut buffer = [0; 8192];
        let result = loop {
            match reader.read(&mut buffer) {
                Ok(0) => break Ok(()),
                Ok(n) => {
                    if tx.send(Event::Output(buffer[..n].to_vec())).is_err() {
                        return;
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => break Err(error),
            }
        };
        let _ = tx.send(Event::End(result));
    });

    let mut serve = || -> io::Result<()> {
        emit(
            json!({"event":"opened","scope_ref":project.project_id(),"shell":shell,"pid":child.process_id()}),
        )?;
        let mut confirmed = Instant::now();
        let mut eof = false;
        loop {
            if let Some(status) = child.try_wait()? {
                // A descendant may hold the slave open. Bound the drain and
                // report that gap without attributing the shell exit to it.
                let until = Instant::now() + Duration::from_millis(100);
                while !eof && Instant::now() < until {
                    match rx.recv_timeout(until.saturating_duration_since(Instant::now())) {
                        Ok(Event::Output(bytes)) => {
                            emit(json!({"event":"output","data":STANDARD.encode(bytes)}))?
                        }
                        Ok(Event::End(result)) => {
                            result?;
                            eof = true;
                        }
                        Err(_) => break,
                        _ => {}
                    }
                }
                return emit(
                    json!({"event":"exited","exit_code":status.signal().is_none().then(||status.exit_code()),
                    "signal":status.signal(),"complete":eof}),
                );
            }
            if confirmed.elapsed() >= Duration::from_secs(2) {
                emit(json!({"event":"observed"}))?;
                confirmed = Instant::now();
            }
            match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(Event::Input(line)) => match serde_json::from_str::<Input>(&line?)? {
                    Input::Write { text } => {
                        // Keep EOF observable even when both the PTY and the
                        // ordered input queue are full. Acknowledge admission
                        // only, never execution by the foreground application.
                        let accepted = match writes.try_send(text) {
                            Ok(()) => true,
                            Err(TrySendError::Full(_)) => false,
                            Err(TrySendError::Disconnected(_)) => {
                                return Err(io::Error::new(
                                    io::ErrorKind::BrokenPipe,
                                    "terminal input closed",
                                ));
                            }
                        };
                        emit(json!({"event":"input","accepted":accepted}))?;
                    }
                    Input::Resize { rows, cols } => {
                        pair.master
                            .resize(size(cols, rows))
                            .map_err(io::Error::other)?;
                    }
                },
                Ok(Event::Closed) | Err(RecvTimeoutError::Disconnected) => child.kill()?,
                Ok(Event::Output(bytes)) => {
                    emit(json!({"event":"output","data":STANDARD.encode(bytes)}))?
                }
                Ok(Event::End(result)) => {
                    result?;
                    eof = true;
                }
                Err(RecvTimeoutError::Timeout) => {}
            }
        }
    };
    let result = serve();
    if result.is_err() && child.try_wait()?.is_none() {
        child.kill()?;
        child.wait()?;
    }
    result
}
