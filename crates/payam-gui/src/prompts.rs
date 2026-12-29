//! Dialogs, mainly for the questions `ssh` asks during a login.

use std::cell::Cell;

use adw::prelude::*;
use payam_core::{Prompt, PromptKind};
use tokio::sync::{mpsc::UnboundedReceiver, oneshot};

const CANCEL: &str = "cancel";
const ACCEPT: &str = "accept";

/// Shows the questions of one login, one after another.
pub async fn show_all(
    parent: impl IsA<gtk::Widget>,
    host: String,
    mut prompts: UnboundedReceiver<Prompt>,
) {
    let mut last_secret = None;
    while let Some(prompt) = prompts.recv().await {
        // ssh repeats the question if the answer was wrong.
        let repeated = last_secret.as_ref() == Some(&prompt.text);
        if prompt.kind == PromptKind::Secret {
            last_secret = Some(prompt.text.clone());
        }
        show(&parent, &host, prompt, repeated).await;
    }
}

async fn show(parent: &impl IsA<gtk::Widget>, host: &str, mut prompt: Prompt, repeated: bool) {
    let heading = match prompt.kind {
        PromptKind::Secret if prompt.saved_was_wrong && !repeated => {
            "The Saved Password Did Not Work".to_owned()
        }
        PromptKind::Secret if repeated => "That Did Not Work, Try Again".to_owned(),
        PromptKind::Secret => format!("Log In to {host}"),
        PromptKind::HostKey => "Unknown Server".to_owned(),
        PromptKind::Confirm => "Allow This?".to_owned(),
        PromptKind::Notice => "Waiting for You".to_owned(),
    };
    let accept = match prompt.kind {
        PromptKind::Secret => Some("Log In"),
        PromptKind::HostKey => Some("Trust and Connect"),
        PromptKind::Confirm => Some("Allow"),
        PromptKind::Notice => None,
    };
    let text = match prompt.kind {
        // The buttons replace the question at the end.
        PromptKind::HostKey => match prompt.text.rfind("Are you sure") {
            Some(end) => format!(
                "{}\n\nIf you did not expect this, check the fingerprint with \
                 the server's administrator.",
                prompt.text[..end].trim_end()
            ),
            None => prompt.text.clone(),
        },
        _ => prompt.text.trim_end().to_owned(),
    };

    let dialog = adw::AlertDialog::new(Some(&heading), Some(&text));
    dialog.add_response(CANCEL, "Cancel");
    dialog.set_close_response(CANCEL);
    if let Some(label) = accept {
        dialog.add_response(ACCEPT, label);
    }
    let entry = gtk::PasswordEntry::builder()
        .show_peek_icon(true)
        .activates_default(true)
        .build();
    match prompt.kind {
        PromptKind::Secret => {
            entry.update_property(&[gtk::accessible::Property::Label(&text)]);
            dialog.set_extra_child(Some(&entry));
            dialog.set_focus(Some(&entry));
            dialog.set_response_appearance(ACCEPT, adw::ResponseAppearance::Suggested);
            dialog.set_default_response(Some(ACCEPT));
        }
        // Trusting a server should be a choice, not a reflex.
        _ => dialog.set_default_response(Some(CANCEL)),
    }

    // Also closes the dialog if the login ends while it is open.
    let accepted = tokio::select! {
        response = choose(dialog, parent) => response == ACCEPT,
        () = prompt.closed() => return,
    };
    if accepted {
        match prompt.kind {
            PromptKind::Secret => prompt.answer(entry.text().into()),
            _ => prompt.accept(),
        }
    }
    // Otherwise dropping the prompt cancels the login.
}

/// Shows a dialog and waits for the response. Dropping the future closes it.
pub async fn choose(dialog: adw::AlertDialog, parent: &impl IsA<gtk::Widget>) -> String {
    // The library's own `choose_future` crashes if it is dropped early.
    let (sender, receiver) = oneshot::channel();
    let sender = Cell::new(Some(sender));
    dialog.connect_response(None, move |_, response| {
        if let Some(sender) = sender.take() {
            let _ = sender.send(response.to_owned());
        }
    });
    dialog.present(Some(parent));

    let close_response = dialog.close_response();
    let mut open = CloseOnDrop(Some(dialog));
    let response = receiver.await;
    open.0 = None;
    response.unwrap_or_else(|_| close_response.into())
}

struct CloseOnDrop(Option<adw::AlertDialog>);

impl Drop for CloseOnDrop {
    fn drop(&mut self) {
        if let Some(dialog) = self.0.take() {
            dialog.force_close();
        }
    }
}
