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
use std::sync::atomic::{AtomicBool, Ordering};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, oneshot};

const SOCKET_VARIABLE: &str = "PAYAM_ASKPASS_SOCKET";
/// Far more than any real question or password.
const MAX_LEN: u32 = 64 * 1024;

/// A password that is not shown in debug output.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Password(String);

impl Password {
    pub fn new(text: String) -> Self {
        Self(text)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn reveal(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for Password {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Password(…)")
    }
}

/// A saved password, and the login it is for.
pub(crate) struct SavedPassword {
    user: String,
    host: String,
    password: Password,
}

impl SavedPassword {
    /// `settings` is what `ssh -G` printed for the host.
    pub fn new(password: Password, settings: &str) -> Option<Self> {
        let find = |keyword| {
            let mut lines = settings.lines();
            lines.find_map(|line| line.strip_prefix(keyword)?.strip_prefix(' '))
        };
        Some(Self {
            user: find("user")?.to_owned(),
            host: find("hostkeyalias")
                .or_else(|| find("hostname"))?
                .to_owned(),
            password,
        })
    }

    /// Whether `text` asks for this password, and not for that of a jump host,
    /// the passphrase of a key or a one-time code.
    fn is_asked_for(&self, text: &str) -> bool {
        let (user, host) = (&self.user, &self.host);
        // ssh asks the first question itself, and passes on the second one from
        // the server.
        let user_start: String = user.chars().take(30).collect();
        if text.trim_end() == format!("{user_start}@{host}'s password:") {
            return true;
        }
        let question = text.strip_prefix(&format!("({user}@{host}) "));
        question.is_some_and(|question| {
            let question = question.trim().to_lowercase();
            question == "password:" || question.starts_with("password for ")
        })
    }
}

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
    /// This password was saved, but the server did not accept it.
    pub saved_was_wrong: bool,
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
    saved: Option<SavedPassword>,
    /// Trying it again would only use up the attempts the server allows.
    saved_is_used: AtomicBool,
}

impl<'a> PromptServer<'a> {
    /// `dir` must be private, because anyone who can open the socket can ask.
    pub fn start(
        handler: &'a PromptHandler,
        dir: &Path,
        saved: Option<SavedPassword>,
    ) -> io::Result<Self> {
        let socket = dir.join("ask");
        let listener = UnixListener::bind(&socket)?;
        Ok(Self {
            handler,
            socket,
            listener,
            saved,
            saved_is_used: AtomicBool::new(false),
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
        let saved = self.saved.as_ref();
        let saved = saved.filter(|saved| kind == PromptKind::Secret && saved.is_asked_for(&text));
        let saved_was_wrong = saved.is_some() && self.saved_is_used.swap(true, Ordering::Relaxed);
        if let Some(saved) = saved.filter(|_| !saved_was_wrong) {
            send_text(&mut stream, saved.password.reveal()).await?;
            return Ok(Answer::Done);
        }
        let (sender, receiver) = oneshot::channel();
        let prompt = Prompt {
            kind,
            text,
            saved_was_wrong,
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
                send_text(&mut stream, &answer).await?;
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

async fn send_text(stream: &mut UnixStream, text: &str) -> io::Result<()> {
    let len = u32::try_from(text.len()).map_err(io::Error::other)?;
    stream.write_all(&len.to_be_bytes()).await?;
    stream.write_all(text.as_bytes()).await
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_passwords_are_only_for_their_own_login() {
        let saved = |settings| SavedPassword::new(Password::new("x".into()), settings).unwrap();
        let web = saved("host web\nuser me\nhostname 10.0.0.1\nport 22\n");
        for text in [
            "me@10.0.0.1's password: ",
            "(me@10.0.0.1) Password: ",
            "(me@10.0.0.1) Password for me@web:",
        ] {
            assert!(web.is_asked_for(text), "{text}");
        }
        for text in [
            "me@10.0.0.2's password: ",
            "other@10.0.0.1's password: ",
            "(me@10.0.0.2) Password: ",
            "(me@10.0.0.1) Verification code: ",
            "(me@10.0.0.1) New password: ",
            "Enter passphrase for key '/home/me/.ssh/id': ",
            "Password:",
        ] {
            assert!(!web.is_asked_for(text), "{text}");
        }
        let alias = saved("user me\nhostname 10.0.0.1\nhostkeyalias web\n");
        assert!(alias.is_asked_for("me@web's password: "));
        assert_eq!(format!("{:?}", alias.password), "Password(…)");
    }
}
