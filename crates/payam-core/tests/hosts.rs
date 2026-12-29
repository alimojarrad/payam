use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use payam_core::{HostSettings, configured_hosts, read_host, remove_host, save_host};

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

fn named(name: &str) -> HostSettings {
    HostSettings {
        name: name.to_owned(),
        ..HostSettings::default()
    }
}

#[tokio::test]
async fn hosts_can_be_added_changed_and_removed() {
    let dir = tempfile::tempdir().unwrap();
    // The file and its folder do not exist yet.
    let config = dir.path().join("ssh/config");
    let file = || Some(config.clone());
    let mut web = named("web");
    web.address = "10.0.0.1".to_owned();
    save_host(file(), None, web.clone()).await.unwrap();
    let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&config), 0o600);
    assert_eq!(mode(config.parent().unwrap()), 0o700);
    assert!(save_host(file(), None, named("web")).await.is_err());

    let (read, _) = read_host(file(), "web".to_owned()).await.unwrap();
    assert_eq!(read, web);
    web.name = "site".to_owned();
    save_host(file(), Some("web".to_owned()), web)
        .await
        .unwrap();
    assert_eq!(hosts(&config).await, ["site"]);
    remove_host(file(), "site".to_owned()).await.unwrap();
    assert_eq!(fs::read_to_string(&config).unwrap(), "");
}

#[tokio::test]
async fn a_change_that_ssh_refuses_is_not_saved() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config");
    let text = "Host web\n  Port 22\n";
    fs::write(&config, text).unwrap();
    let save = |settings| save_host(Some(config.clone()), Some("web".to_owned()), settings);

    let mut bad = named("web");
    bad.port = "many".to_owned();
    let error = save(bad).await.unwrap_err().to_string();
    assert!(
        error.contains("port") && error.contains("config line"),
        "{error}"
    );
    let mut bad = named("web");
    bad.user = "me\nProxyCommand evil".to_owned();
    assert!(save(bad).await.is_err());
    for name in ["", "a b", "*", "-x", "a#b"] {
        assert!(save(named(name)).await.is_err(), "{name}");
    }
    assert_eq!(fs::read_to_string(&config).unwrap(), text);
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[tokio::test]
async fn linked_and_included_files_are_changed_in_place() {
    let dir = tempfile::tempdir().unwrap();
    let path = |name: &str| dir.path().join(name);
    let include = format!("Include {}\nHost web\n  Port 1\n", path("more").display());
    fs::write(path("real"), &include).unwrap();
    fs::set_permissions(path("real"), fs::Permissions::from_mode(0o644)).unwrap();
    std::os::unix::fs::symlink("real", path("config")).unwrap();
    fs::write(path("more"), "Host web\n  User me\n").unwrap();
    let file = || Some(path("config"));

    let (mut web, found) = read_host(file(), "web".to_owned()).await.unwrap();
    assert_eq!((web.user.as_str(), found), ("me", path("more")));
    web.name = "site".to_owned();
    web.user = "you".to_owned();
    save_host(file(), Some("web".to_owned()), web)
        .await
        .unwrap();
    assert_eq!(hosts(&path("config")).await, ["site"]);
    let more = fs::read_to_string(path("more")).unwrap();
    assert_eq!(more, "Host site\n  User you\n");
    let real = fs::read_to_string(path("real")).unwrap();
    assert_eq!(real, include.replace("Host web", "Host site"));
    assert!(path("config").is_symlink());
    let mode = fs::metadata(path("real")).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o644);

    remove_host(file(), "site".to_owned()).await.unwrap();
    assert!(hosts(&path("config")).await.is_empty());
}
