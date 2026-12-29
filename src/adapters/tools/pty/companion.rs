//! One launch request from an opted-in script. No input, attach, or list
//! operation is available over this socket. The Agent keeps both masters.
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::unix::{fs::DirBuilderExt, net::UnixStream};
use std::path::PathBuf;

use portable_pty::CommandBuilder;
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixListener;
use tokio::sync::watch;

const GRANT: &str = "ECHIDNA_TERMINAL_GRANT";
const MAX_REQUEST: u64 = 64 * 1024;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    grant: String,
    argv: Vec<String>,
}

fn address(grant: &str) -> PathBuf {
    // A short socket path also fits macOS. Listing the directory cannot
    // reveal the one-use value inherited by the original script.
    let id = blake3::hash(grant.as_bytes()).to_hex();
    PathBuf::from(format!("/tmp/echidna-pty-{}/launch.sock", &id[..32]))
}

pub(crate) fn open_script_terminal(argv: Vec<String>) -> io::Result<Value> {
    let grant = std::env::var(GRANT)
        .map_err(|_| io::Error::other("start the script with start_pty script_terminal=true"))?;
    let request = serde_json::to_vec(&Request {
        grant: grant.clone(),
        argv,
    })?;
    if request.len() as u64 > MAX_REQUEST {
        return Err(io::Error::other("terminal request exceeds 64 KiB"));
    }
    let mut stream = UnixStream::connect(address(&grant))?;
    stream.write_all(&request)?;
    stream.shutdown(Shutdown::Write)?;
    let reply: Result<Value, String> = serde_json::from_reader(Read::take(stream, MAX_REQUEST))?;
    reply.map_err(io::Error::other)
}

pub(super) struct Endpoint {
    grant: String,
    listener: UnixListener,
    binary: PathBuf,
}

impl Endpoint {
    pub(super) fn new() -> io::Result<Self> {
        let mut bytes = [0; 32];
        SystemRandom::new()
            .fill(&mut bytes)
            .map_err(|_| io::Error::other("terminal grant unavailable"))?;
        let grant = blake3::Hash::from(bytes).to_hex().to_string();
        let binary = std::env::current_exe()?;
        let socket = address(&grant);
        let directory = socket.parent().expect("socket directory");
        std::fs::DirBuilder::new().mode(0o700).create(directory)?;
        let listener = UnixListener::bind(&socket).inspect_err(|_| remove_directory(directory))?;
        Ok(Self {
            grant,
            listener,
            binary,
        })
    }

    pub(super) fn configure(&self, command: &mut CommandBuilder) {
        command.env(GRANT, &self.grant);
        command.env("ECHIDNA_BIN", &self.binary);
    }

    pub(super) async fn serve(
        self,
        mut ended: watch::Receiver<()>,
        launch: impl AsyncFnOnce(Vec<String>) -> Result<Value, String>,
    ) -> io::Result<()> {
        let mut stream = tokio::select! {
            _ = ended.changed() => return Ok(()),
            connection = self.listener.accept() => connection?.0,
        };
        let mut data = Vec::new();
        let mut request = (&mut stream).take(MAX_REQUEST + 1);
        tokio::select! {
            _ = ended.changed() => return Ok(()),
            result = request.read_to_end(&mut data) => result?,
        };
        let reply = match serde_json::from_slice::<Request>(&data) {
            Ok(request) if data.len() as u64 <= MAX_REQUEST && request.grant == self.grant => {
                launch(request.argv).await
            }
            _ => Err("Invalid script terminal request".to_owned()),
        };
        stream.write_all(&serde_json::to_vec(&reply)?).await
    }
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        let socket = address(&self.grant);
        if let Err(error) = std::fs::remove_file(&socket) {
            eprintln!("Failed to remove script terminal socket: {error}");
        }
        remove_directory(socket.parent().expect("socket directory"));
    }
}

fn remove_directory(directory: &std::path::Path) {
    if let Err(error) = std::fs::remove_dir(directory) {
        eprintln!("Failed to remove script terminal directory: {error}");
    }
}
