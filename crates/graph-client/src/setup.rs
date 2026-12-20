//! First-run Azure CLI registration with an interactive portal fallback.

use anyhow::{bail, Context, Result};
use std::{future::Future, io::Write, path::Path, process::Command, time::Duration};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, BufReader};

/// Microsoft Graph app ID (constant across all tenants).
const GRAPH_APP_ID: &str = "00000003-0000-0000-c000-000000000000";

/// `Files.ReadWrite.All` delegated permission GUID on Microsoft Graph.
const FILES_RW_ALL: &str = "863451e7-0667-486c-a5d6-d135439485f0";

const PORTAL: &str =
    "https://portal.azure.com/#view/Microsoft_AAD_RegisteredApps/CreateApplicationBlade";
const NATIVE_REDIRECT: &str = "https://login.microsoftonline.com/common/oauth2/nativeclient";
const TENANT_GUIDANCE: &str =
    "For a new profile with a registration supporting both account types,\n\
    use tenant_id = \"common\" to allow either personal or work or school sign-in.\n\
    Use a specific tenant ID to restrict sign-in to that directory.\n\
    Never switch accounts in an existing profile.";

pub struct AdminSetup;

impl AdminSetup {
    /// Runs the first-run setup and returns the created/entered client_id.
    pub async fn run(config_path: &Path) -> Result<String> {
        println!("\n===== OneDrive for Linux — First-Run Setup =====\n");
        setup(
            config_path,
            || try_az_cli_setup(az, Duration::from_secs(15)),
            async {
                let _ = Command::new("xdg-open").arg(PORTAL).spawn();
                read_registration(BufReader::new(tokio::io::stdin())).await
            },
        )
        .await
    }
}

async fn setup(
    config_path: &Path,
    automatic: impl FnOnce() -> Result<(String, String)>,
    manual: impl Future<Output = Result<(String, String)>>,
) -> Result<String> {
    if config_path.try_exists().context("check config.toml")? {
        bail!("config.toml already exists. Restart to use it.");
    }
    let (client_id, tenant_id) = match automatic() {
        Ok(registration) => {
            println!("✓ App registration created via Azure CLI");
            println!("The generated config uses the Azure CLI tenant ID.");
            println!("{TENANT_GUIDANCE}");
            println!("To change it, cancel sign-in and edit config.toml before restarting.");
            registration
        }
        Err(err) => {
            eprintln!("Automatic setup failed: {err:#}");
            println!("{}", manual_guidance());
            manual.await?
        }
    };

    write_config(config_path, &client_id, &tenant_id)?;
    println!("\n✓ Config written to config.toml\n");
    Ok(client_id)
}

fn try_az_cli_setup(
    mut az: impl FnMut(&[&str]) -> Result<String>,
    propagation_delay: Duration,
) -> Result<(String, String)> {
    let tenant = az(&["account", "show", "--query", "tenantId", "-o", "tsv"])
        .context("cannot read the Azure CLI tenant. Check az login")?;
    let tenant_id = tenant.trim();
    if tenant_id.is_empty() {
        bail!("Azure CLI returned no tenant ID. Check az login");
    }

    // Azure CLI's create_application patches an exact display-name match.
    // Give each new registration its own name so existing apps keep their redirects.
    let name = format!("OneDrive for Linux ({:.16})", crate::pkce::random_token()?);
    println!("Creating app registration {name}…");
    let app_id = az(&[
        "ad",
        "app",
        "create",
        "--display-name",
        &name,
        "--sign-in-audience",
        "AzureADandPersonalMicrosoftAccount",
        "--requested-access-token-version",
        "2",
        "--is-fallback-public-client",
        "true",
        "--public-client-redirect-uris",
        NATIVE_REDIRECT,
        crate::auth::BROWSER_REDIRECT,
        "--query",
        "appId",
        "-o",
        "tsv",
    ])
    .context("could not create the app registration. Check the portal before retrying")?;
    let client_id = app_id.trim();
    if client_id.is_empty() {
        bail!("Azure CLI returned no app ID. Check the portal before retrying");
    }

    println!("Adding Files.ReadWrite.All permission…");
    az(&[
        "ad",
        "app",
        "permission",
        "add",
        "--id",
        client_id,
        "--api",
        GRAPH_APP_ID,
        "--api-permissions",
        &format!("{FILES_RW_ALL}=Scope"),
    ])
    .context("app created but adding Files.ReadWrite.All failed. Finish that app in the portal")?;

    // Wait for Azure AD to propagate the new app registration before consenting.
    println!("Waiting for Azure AD to propagate app registration…");
    std::thread::sleep(propagation_delay);

    println!("Granting admin consent…");
    if az(&[
        "ad",
        "app",
        "permission",
        "admin-consent",
        "--id",
        client_id,
    ])
    .is_err()
    {
        eprintln!("Admin consent failed. Sign-in may prompt for consent or require a tenant administrator.");
    }

    Ok((client_id.to_owned(), tenant_id.to_owned()))
}

fn az(args: &[&str]) -> Result<String> {
    let out = Command::new("az")
        .args(args)
        .output()
        .context("could not run Azure CLI")?;

    // CLI diagnostics can include authentication details.
    if !out.status.success() {
        bail!("Azure CLI exited with {}", out.status);
    }

    String::from_utf8(out.stdout).context("invalid Azure CLI output")
}

fn manual_guidance() -> String {
    format!(
        "Review any partially created app before registering another one.\n\
         Open {PORTAL}\n\
         1. For a new app, use the name OneDrive for Linux.\n\
         2. For both personal Microsoft accounts and Microsoft 365 work or school accounts,\n   \
         select Accounts in any organizational directory and personal Microsoft accounts.\n\
         3. Under Authentication → Mobile and desktop applications, add\n   \
         {browser} for browser sign-in and {NATIVE_REDIRECT}.\n\
         4. Enable public-client flows for device-code sign-in if tenant policy permits.\n\
         5. Add delegated Microsoft Graph permissions Files.ReadWrite.All and User.Read.\n\
         6. Copy the Application (client) ID from Overview.\n\n{TENANT_GUIDANCE}\n",
        browser = crate::auth::BROWSER_REDIRECT,
    )
}

async fn read_registration(mut input: impl AsyncBufRead + Unpin) -> Result<(String, String)> {
    let client_id = prompt(&mut input, "Paste your client_id here: ").await?;
    if client_id.is_empty() {
        bail!("No client_id entered");
    }

    let tenant = prompt(&mut input, "Tenant ID (press Enter for 'common'): ").await?;
    let tenant_id = if tenant.is_empty() {
        "common".to_owned()
    } else {
        tenant
    };
    Ok((client_id, tenant_id))
}

async fn prompt(input: &mut (impl AsyncBufRead + Unpin), msg: &str) -> Result<String> {
    print!("{msg}");
    std::io::stdout().flush().context("show setup prompt")?;
    let mut line = String::new();
    if input.read_line(&mut line).await.context("read stdin")? == 0 {
        bail!("Setup cancelled before input was complete");
    }
    Ok(line.trim().to_owned())
}

fn write_config(config_path: &Path, client_id: &str, tenant_id: &str) -> Result<()> {
    if let Some(parent) = config_path.parent() {
        std::fs::create_dir_all(parent).context("create config directory")?;
    }

    let sync_dir = dirs::home_dir()
        .unwrap_or_else(|| std::path::PathBuf::from("/root"))
        .join("OneDrive");

    let content = format!(
        "# OneDrive for Linux — auto-generated by first-run setup\n\
         # Edit this file to change sync settings.\n\
         \n\
         client_id = {client_id:?}\n\
         tenant_id = {tenant_id:?}\n\
         sync_dir  = {sync_dir:?}\n",
        client_id = client_id,
        tenant_id = tenant_id,
        sync_dir = sync_dir.to_string_lossy(),
    );

    // Another process may have supplied a config while setup was interactive.
    std::fs::File::create_new(config_path)
        .context("create config.toml without replacing an existing file")?
        .write_all(content.as_bytes())
        .context("write config.toml")?;
    Ok(())
}

#[cfg(test)]
mod tests;
