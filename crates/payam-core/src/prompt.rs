//! Lets an app without a terminal answer the questions `ssh` asks.
//!
//! `ssh` can start a helper program for each question (see `SSH_ASKPASS` in
//! ssh(1)). The app itself is that helper: started a second time, it only
//! passes the question to the running app over a private socket.

use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixStream as StdUnixStream;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, oneshot};

const SOCKET_VARIABLE: &str = "PAYAM_ASKPASS_SOCKET";
/// Far more than any real question or password.
const MAX_LEN: u32 = 64 * 1024;

/// Sends the questions `ssh` asks to the app instead of the terminal.
#[derive(Debug, Clone)]
pub struct PromptHandler {
    /// A program that calls [`run_prompt_helper`] first thing. Normally the
    /// app itself.
    pub helper: PathBuf,
    pub prompts: mpsc::UnboundedSender<Prompt>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptKind {
    /// A password, passphrase, PIN or one-time code.
    Secret,
    /// Whether to trust a server that is not in `known_hosts`.
    HostKey,
    /// Any other yes or no question.
    Confirm,
    /// Not a question, but a request such as touching a security key. It is
    /// over when [`Prompt::closed`] returns.
    Notice,
}

/// A question from `ssh`. Dropping it cancels the login.
#[derive(Debug)]
pub struct Prompt {
    pub kind: PromptKind,
    /// The question in the words of `ssh`, or of the server.
    pub text: String,
    answer: oneshot::Sender<String>,
}

impl Prompt {
    /// Answers with a secret.
    pub fn answer(self, secret: String) {
        let _ = self.answer.send(secret);
    }

    /// Agrees to a [`HostKey`](PromptKind::HostKey) or
    /// [`Confirm`](PromptKind::Confirm) question.
    pub fn accept(self) {
        self.answer("yes".to_owned());
    }

    /// Waits until `ssh` no longer needs an answer.
    pub async fn closed(&mut self) {
        self.answer.closed().await;
    }
}

/// Call this at the very start of `main`. If it returns an exit code, `ssh`
/// started the program to ask a question, and it must exit with that code.
pub fn run_prompt_helper() -> Option<ExitCode> {
    let socket = std::env::var_os(SOCKET_VARIABLE)?;
    let text = std::env::args_os().nth(1).unwrap_or_default();
    Some(match ask(Path::new(&socket), text) {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::FAILURE,
    })
}

fn ask(socket: &Path, text: OsString) -> io::Result<()> {
    let hint = std::env::var_os("SSH_ASKPASS_PROMPT").unwrap_or_default();
    let mut stream = StdUnixStream::connect(socket)?;
    for part in [hint, text] {
        let len = u32::try_from(part.len()).map_err(io::Error::other)?;
        stream.write_all(&len.to_be_bytes())?;
        stream.write_all(part.as_bytes())?;
    }
    let mut len = [0; 4];
    stream.read_exact(&mut len)?;
    let mut answer = vec![0; u32::from_be_bytes(len) as usize];
    stream.read_exact(&mut answer)?;
    answer.push(b'\n');
    io::stdout().write_all(&answer)
}

/// The app's side of the socket, for the duration of one login.
pub(crate) struct PromptServer<'a> {
    handler: &'a PromptHandler,
    socket: PathBuf,
    listener: UnixListener,
}

impl<'a> PromptServer<'a> {
    /// `dir` must be private, because anyone who can open the socket can ask.
    pub fn start(handler: &'a PromptHandler, dir: &Path) -> io::Result<Self> {
        let socket = dir.join("ask");
        let listener = UnixListener::bind(&socket)?;
        Ok(Self {
            handler,
            socket,
            listener,
        })
    }

    pub fn environment(&self) -> [(&'static str, OsString); 3] {
        [
            ("SSH_ASKPASS", self.handler.helper.clone().into()),
            ("SSH_ASKPASS_REQUIRE", "force".into()),
            (SOCKET_VARIABLE, self.socket.clone().into()),
        ]
    }

    /// Passes on questions until the user cancels one.
    pub async fn run(&self) {
        loop {
            let Ok((stream, _)) = self.listener.accept().await else {
                return;
            };
            if let Ok(Answer::Cancelled) = self.pass_on(stream).await {
                return;
            }
        }
    }

    async fn pass_on(&self, mut stream: UnixStream) -> io::Result<Answer> {
        let hint = read_text(&mut stream).await?;
        let text = read_text(&mut stream).await?;
        let kind = match hint.as_str() {
            "none" => PromptKind::Notice,
            "confirm" => PromptKind::Confirm,
            // ssh does not label this one.
            _ if text.contains("(yes/no") => PromptKind::HostKey,
            _ => PromptKind::Secret,
        };
        let (sender, receiver) = oneshot::channel();
        let prompt = Prompt {
            kind,
            text,
            answer: sender,
        };
        if self.handler.prompts.send(prompt).is_err() {
            return Ok(Answer::Cancelled);
        }
        tokio::select! {
            answer = receiver => {
                let Ok(answer) = answer else {
                    return Ok(Answer::Cancelled);
                };
                let len = u32::try_from(answer.len()).map_err(io::Error::other)?;
                stream.write_all(&len.to_be_bytes()).await?;
                stream.write_all(answer.as_bytes()).await?;
            }
            // The helper sends nothing more, so this means that ssh stopped it.
            _ = stream.read_u8() => {}
        }
        Ok(Answer::Done)
    }
}

enum Answer {
    Done,
    Cancelled,
}

async fn read_text(stream: &mut UnixStream) -> io::Result<String> {
    let len = stream.read_u32().await?;
    if len > MAX_LEN {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut bytes = vec![0; len as usize];
    stream.read_exact(&mut bytes).await?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}
