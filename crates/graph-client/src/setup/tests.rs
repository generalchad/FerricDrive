use super::*;
use std::fs;
use tempfile::tempdir;

#[test]
fn missing_tenant_or_app_id_stops_before_the_next_mutation() {
    for (tenant, expected_calls, error) in
        [("  \n", 1, "no tenant ID"), ("test-tenant", 2, "no app ID")]
    {
        let mut calls = 0;
        let result = try_az_cli_setup(
            |args| {
                calls += 1;
                match args {
                    ["account", "show", ..] => Ok(tenant.into()),
                    ["ad", "app", "create", ..] => Ok("\n".into()),
                    _ => panic!("unexpected permission request"),
                }
            },
            Duration::ZERO,
        );
        assert!(result.unwrap_err().to_string().contains(error));
        assert_eq!(calls, expected_calls);
    }
}

fn flag<'a>(args: &'a [String], name: &str) -> &'a str {
    let i = args
        .iter()
        .position(|a| a == name)
        .unwrap_or_else(|| panic!("missing {name}"));
    &args[i + 1]
}

fn assert_config(path: &Path, client: &str, tenant: &str) {
    let text = fs::read_to_string(path).unwrap();
    let want = [
        format!("client_id = \"{client}\""),
        format!("tenant_id = \"{tenant}\""),
    ];
    for line in want {
        assert!(text.lines().any(|l| l == line.as_str()), "missing {line:?}");
    }
}

fn mock_az<'a>(
    calls: &'a mut Vec<Vec<String>>,
    fail: &'static str,
) -> impl FnMut(&[&str]) -> Result<String> + 'a {
    move |args| {
        calls.push(args.iter().map(|s| s.to_string()).collect());
        let cmd = args.join(" ");
        if cmd.starts_with(fail) {
            bail!("simulated az failure");
        }
        if cmd.starts_with("account show") {
            Ok("tenant-42\n".into())
        } else if cmd.starts_with("ad app create") {
            Ok("client-7\n".into())
        } else {
            Ok(String::new())
        }
    }
}

#[test]
fn az_setup_creates_public_client_and_targets_it_for_scope() {
    let mut calls = Vec::new();
    // Consent failure is nonfatal.
    let (client, tenant) = try_az_cli_setup(
        mock_az(&mut calls, "ad app permission admin-consent"),
        Duration::ZERO,
    )
    .unwrap();
    assert_eq!(
        (client.as_str(), tenant.as_str()),
        ("client-7", "tenant-42")
    );
    assert_eq!(calls.len(), 4);
    assert_eq!(calls[0].join(" "), "account show --query tenantId -o tsv");

    let create = &calls[1];
    assert_eq!(create[..3].join(" "), "ad app create");
    assert!(create.join(" ").ends_with("--query appId -o tsv"));
    let name = flag(create, "--display-name");
    assert!(
        name.starts_with("OneDrive for Linux (")
            && name.ends_with(')')
            && name != "OneDrive for Linux ()"
    );
    assert_eq!(
        flag(create, "--sign-in-audience"),
        "AzureADandPersonalMicrosoftAccount"
    );
    assert_eq!(flag(create, "--requested-access-token-version"), "2");
    assert_eq!(flag(create, "--is-fallback-public-client"), "true");
    let i = create
        .iter()
        .position(|a| a == "--public-client-redirect-uris")
        .unwrap();
    assert_eq!(
        create[i + 1..i + 3],
        [
            "https://login.microsoftonline.com/common/oauth2/nativeclient",
            "http://localhost"
        ]
    );

    assert_eq!(calls[2][..4].join(" "), "ad app permission add");
    assert_eq!(flag(&calls[2], "--id"), "client-7");
    assert_eq!(flag(&calls[2], "--api"), GRAPH_APP_ID);
    assert_eq!(
        flag(&calls[2], "--api-permissions"),
        format!("{FILES_RW_ALL}=Scope")
    );
    assert_eq!(calls[3][..4].join(" "), "ad app permission admin-consent");
    assert_eq!(flag(&calls[3], "--id"), "client-7");
}

#[tokio::test]
async fn automatic_setup_retains_tenant_without_manual() {
    let dir = tempdir().unwrap();
    let config = dir.path().join("config.toml");
    setup(
        &config,
        || Ok(("auto-client".into(), "auto-tenant".into())),
        async { panic!("unexpected manual setup") },
    )
    .await
    .unwrap();
    assert_config(&config, "auto-client", "auto-tenant");
}

#[tokio::test]
async fn cli_failures_fall_back_to_manual_with_explicit_or_default_tenant() {
    for (fail, input, tenant, expected_calls) in [
        (
            "ad app create",
            "manual-client\n explicit-tenant \n",
            "explicit-tenant",
            2,
        ),
        ("ad app permission add", "manual-client\n\n", "common", 3),
    ] {
        let dir = tempdir().unwrap();
        let config = dir.path().join("config.toml");
        let mut calls = Vec::new();
        setup(
            &config,
            || try_az_cli_setup(mock_az(&mut calls, fail), Duration::ZERO),
            read_registration(BufReader::new(input.as_bytes())),
        )
        .await
        .unwrap();
        assert_config(&config, "manual-client", tenant);
        assert_eq!(calls.len(), expected_calls);
    }
}

#[tokio::test]
async fn incomplete_fallback_leaves_profile_available_for_retry() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let tokens = dir.path().join("tokens.json");
    fs::write(&tokens, "untouched").unwrap();
    for input in ["", "  \n", "client\n"] {
        let result = setup(
            &path,
            || bail!("missing CLI"),
            read_registration(input.as_bytes()),
        )
        .await;
        assert!(result.is_err());
        assert!(!path.exists());
        assert_eq!(fs::read_to_string(&tokens).unwrap(), "untouched");
    }
}

#[tokio::test]
async fn existing_config_prevents_registration_and_cannot_be_replaced_during_setup() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let manual = async {
        fs::write(&path, "concurrent config").unwrap();
        Ok(("manual".into(), "common".into()))
    };
    assert!(setup(&path, || bail!("missing CLI"), manual).await.is_err());
    assert!(setup(&path, || panic!("unexpected registration"), async {
        panic!("unexpected fallback")
    })
    .await
    .is_err());
    assert_eq!(fs::read_to_string(path).unwrap(), "concurrent config");
}

#[test]
fn manual_setup_explains_both_account_types_flows_and_tenant_choices() {
    let guide = manual_guidance();
    for term in [
        "personal Microsoft accounts",
        "work or school accounts",
        "Mobile and desktop applications",
        "http://localhost for browser sign-in",
        "public-client flows for device-code sign-in",
        "tenant_id = \"common\"",
        "specific tenant ID",
    ] {
        assert!(guide.contains(term), "missing {term}");
    }
}
