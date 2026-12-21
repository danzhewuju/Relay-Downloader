use super::*;

fn settings() -> Config {
    Config {
        server: "https://original.example.org".into(),
        username: "original".into(),
        ..Config::default()
    }
}

#[test]
fn temporary_overrides_never_replace_the_saved_identity() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let original = settings();
    original.save(&path).unwrap();
    for (server, username) in [(true, false), (false, true), (true, true)] {
        let globals = Globals {
            config: Some(path.clone()),
            server: server.then(|| "https://temporary.example.org/".into()),
            username: username.then(|| "temporary".into()),
            proxy: None,
            proxy_username: None,
            proxy_password: None,
        };
        let (mut draft, _) = load_config(&globals).unwrap();
        assert_eq!(draft.server != original.server, server);
        assert_eq!(draft.username != original.username, username);
        draft.jobs -= 1;
        draft.download_dir = dir.path().join("downloads");
        save_config(&globals, &draft, &path).unwrap();
        let saved = Config::load(&path).unwrap();
        assert_eq!(saved.server, original.server);
        assert_eq!(saved.username, original.username);
        assert_eq!(saved.download_dir, draft.download_dir);
        assert_eq!(saved.jobs, draft.jobs);
    }
}

#[tokio::test]
async fn switch_requires_both_verification_and_a_successful_save() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let original = settings();
    original.save(&path).unwrap();
    let mut session = Session {
        api: ApiClient::new(&original.server, Some("old-test-token".into()), 1).unwrap(),
        config: original.clone(),
        path: path.clone(),
        persisted: false,
    };
    let globals = Globals::default();
    let draft = Config {
        server: "https://new.example.org".into(),
        username: "new".into(),
        jobs: 2,
        ..original.clone()
    };
    let rejected = async { bail!("test login failed") };
    let verified = || async {
        Ok((
            ApiClient::new(&draft.server, Some("new-test-token".into()), 2)?,
            true,
        ))
    };
    assert!(apply_settings(
        &globals,
        &path,
        &original,
        &draft,
        Some(&mut session),
        rejected
    )
    .await
    .is_err());
    let invalid_path = path.join("child.toml");
    assert!(apply_settings(
        &globals,
        &invalid_path,
        &original,
        &draft,
        Some(&mut session),
        verified()
    )
    .await
    .is_err());
    assert_eq!(Config::load(&path).unwrap().username, original.username);
    assert_eq!(session.api.server(), original.server);
    assert_eq!(session.config.username, original.username);
    assert_eq!(session.config.jobs, original.jobs);
    assert!(!session.persisted);
    apply_settings(
        &globals,
        &path,
        &original,
        &draft,
        Some(&mut session),
        verified(),
    )
    .await
    .unwrap();
    assert_eq!(session.api.server(), draft.server);
    assert_eq!(session.config.username, draft.username);
    assert_eq!(session.config.jobs, draft.jobs);
    assert!(session.persisted);
    let saved = Config::load(&path).unwrap();
    assert_eq!(saved.server, draft.server);
    assert_eq!(saved.username, draft.username);
}

#[tokio::test]
async fn download_only_changes_do_not_request_login() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let current = settings();
    let draft = Config {
        jobs: 2,
        ..current.clone()
    };
    apply_settings(&Globals::default(), &path, &current, &draft, None, async {
        panic!("download settings must work offline")
    })
    .await
    .unwrap();
    assert_eq!(Config::load(&path).unwrap().jobs, 2);
}

#[test]
fn temporary_proxy_overrides_do_not_replace_saved_proxy_settings() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let mut original = settings();
    original.proxy = Some("http://saved-proxy.example.org:8080".into());
    original.proxy_username = Some("saved-user".into());
    original.proxy_password = Some("saved-password".into());
    original.save(&path).unwrap();

    let globals = Globals {
        config: Some(path.clone()),
        proxy: Some("socks5://temporary-proxy.example.org:1080".into()),
        proxy_username: Some("temporary-user".into()),
        proxy_password: Some("temporary-password".into()),
        ..Globals::default()
    };
    let (draft, _) = load_config(&globals).unwrap();
    assert_eq!(
        draft.proxy.as_deref(),
        Some("socks5://temporary-proxy.example.org:1080")
    );
    assert_eq!(draft.proxy_username.as_deref(), Some("temporary-user"));

    save_config(&globals, &draft, &path).unwrap();
    let saved = Config::load(&path).unwrap();
    assert_eq!(saved.proxy, original.proxy);
    assert_eq!(saved.proxy_username, original.proxy_username);
    assert_eq!(saved.proxy_password, original.proxy_password);
}
