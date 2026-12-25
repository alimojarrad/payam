use std::fs;
use std::path::Path;

use payam_core::configured_hosts;

async fn hosts(config: &Path) -> Vec<String> {
    configured_hosts(Some(config.to_owned())).await
}

#[tokio::test]
async fn finds_names_but_not_patterns() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config");
    fs::write(
        &config,
        "HostName ignored\n\
         Host web db\n  HostName 10.0.0.1\n  User me\n\
         # Host commented\n\
         Host *.example.com !secret host? * mail\n\
         Match host matched\n\
         HOST=web \"last\"\r\n",
    )
    .unwrap();
    assert_eq!(hosts(&config).await, ["web", "db", "mail", "last"]);
    assert!(hosts(&dir.path().join("missing")).await.is_empty());
}

#[tokio::test]
async fn follows_includes() {
    let dir = tempfile::tempdir().unwrap();
    let path = |name: &str| dir.path().join(name);
    let root = dir.path().display();
    fs::create_dir(path("conf.d")).unwrap();
    fs::create_dir(path("conf.d/folder")).unwrap();
    fs::write(
        path("config"),
        format!(
            "Host first\n\
             Include {root}/conf.d/* {root}/missing\n\
             Include {root}/%h {root}/${{PAYAM_NOT_SET}}\n\
             Host last\n"
        ),
    )
    .unwrap();
    // Files may include each other.
    fs::write(
        path("conf.d/b"),
        format!("Host b\nInclude {root}/config {root}/conf.d/*\n"),
    )
    .unwrap();
    fs::write(path("conf.d/a"), "Host a first\n").unwrap();
    fs::write(path("conf.d/.hidden"), "Host hidden\n").unwrap();
    assert_eq!(hosts(&path("config")).await, ["first", "a", "b", "last"]);
}
