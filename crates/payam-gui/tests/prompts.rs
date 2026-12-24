//! Logs in to a server that asks questions, with the app as `ssh`'s helper.

#[path = "../../payam-core/tests/common/mod.rs"]
mod common;

use std::time::Duration;

use common::{PASSPHRASE, TestServer};
use payam_core::{ConnectOptions, Connection, Error, Prompt, PromptHandler, PromptKind};
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

fn options(server: &TestServer) -> (ConnectOptions, UnboundedReceiver<Prompt>) {
    let (sender, receiver) = unbounded_channel();
    let options = ConnectOptions {
        prompt_handler: Some(PromptHandler {
            helper: env!("CARGO_BIN_EXE_payam-gui").into(),
            prompts: sender,
        }),
        ..server.options()
    };
    (options, receiver)
}

#[tokio::test]
async fn questions_reach_the_app_and_answers_reach_ssh() {
    let server = TestServer::start();
    let (options, mut prompts) = options(&server);
    let login = Connection::open("asks-everything", options);
    let answers = async {
        let prompt = prompts.recv().await.unwrap();
        assert_eq!(prompt.kind, PromptKind::HostKey);
        assert!(prompt.text.contains("SHA256:"), "{}", prompt.text);
        prompt.accept();

        let prompt = prompts.recv().await.unwrap();
        assert_eq!(prompt.kind, PromptKind::Secret);
        let first_question = prompt.text.clone();
        prompt.answer("wrong".to_owned());

        let prompt = prompts.recv().await.unwrap();
        assert_eq!(prompt.text, first_question, "ssh asks again");
        prompt.answer(PASSPHRASE.to_owned());
    };
    let (connection, ()) = tokio::join!(login, answers);
    connection.unwrap().sftp().await.unwrap();
}

#[tokio::test]
async fn not_answering_cancels_the_login() {
    let server = TestServer::start();
    let (options, mut prompts) = options(&server);
    let login = Connection::open("asks-everything", options);
    let (result, prompt) = tokio::join!(login, async {
        drop(prompts.recv().await.unwrap());
        // There must be no second attempt.
        tokio::time::timeout(Duration::from_millis(500), prompts.recv()).await
    });
    assert!(matches!(result, Err(Error::Cancelled)), "{result:?}");
    assert!(!matches!(prompt, Ok(Some(_))));
}

#[tokio::test]
async fn cancelling_the_login_closes_the_question() {
    let server = TestServer::start();
    let (options, mut prompts) = options(&server);
    let login = Connection::open("asks-everything", options);
    let mut prompt = tokio::select! {
        result = login => panic!("logged in without an answer: {result:?}"),
        prompt = prompts.recv() => prompt.unwrap(),
    };
    let closed = tokio::time::timeout(Duration::from_secs(5), prompt.closed()).await;
    closed.expect("the app is told to close its dialog");
}
