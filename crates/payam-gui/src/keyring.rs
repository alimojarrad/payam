//! Passwords of hosts, kept by the desktop's keyring service.

use std::collections::HashMap;

use oo7::{Keyring, Result};
use payam_core::Password;

use crate::APP_ID;

fn attributes(host: &str) -> HashMap<&'static str, String> {
    HashMap::from([
        ("application", APP_ID.to_owned()),
        ("host", host.to_owned()),
    ])
}

/// The password saved for a host, if any. Only if there is one, the desktop
/// may ask to unlock the keyring.
pub async fn load(host: &str) -> Result<Option<Password>> {
    let items = Keyring::new()
        .await?
        .search_items(&attributes(host))
        .await?;
    let Some(item) = items.first() else {
        return Ok(None);
    };
    if item.is_locked().await? {
        item.unlock().await?;
    }
    let secret = item.secret().await?;
    let text = String::from_utf8_lossy(secret.as_bytes()).into_owned();
    Ok(Some(Password::new(text)))
}

/// Replaces the password saved for a host. An empty one is removed.
pub async fn save(host: &str, password: &Password) -> Result<()> {
    let keyring = Keyring::new().await?;
    let attributes = attributes(host);
    if password.is_empty() {
        for item in keyring.search_items(&attributes).await? {
            if item.is_locked().await? {
                item.unlock().await?;
            }
            item.delete().await?;
        }
        return Ok(());
    }
    keyring.unlock().await?;
    let label = format!("Payam: password for {host}");
    let secret = password.reveal();
    keyring.create_item(&label, &attributes, secret, true).await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Needs a keyring service, and should not touch the user's own.
    #[tokio::test]
    #[ignore = "changes the keyring"]
    async fn passwords_are_saved_replaced_and_removed() {
        let host = "payam-test-host";
        for text in ["first", "sécond # \"x\""] {
            save(host, &Password::new(text.into())).await.unwrap();
            let loaded = load(host).await.unwrap().unwrap();
            assert_eq!(loaded.reveal(), text);
        }
        assert!(load("payam-other-host").await.unwrap().is_none());
        save(host, &Password::default()).await.unwrap();
        assert!(load(host).await.unwrap().is_none());
    }
}
