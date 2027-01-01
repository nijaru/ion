mod custom;
mod input;
mod selector;

pub use custom::add_provider;

use std::{
    collections::BTreeSet,
    env,
    future::pending,
    io::{self, IsTerminal, Write},
    process::Stdio,
    time::Duration,
};

use ion_harness::{
    auth::{
        AuthError, AuthStatus, AuthStore, AuthorizationCode, CODEX_PROVIDER_ID, Callback,
        DEFAULT_CALLBACK_PORT, OAuthEndpoints, Pkce, callback_redirect_uri, parse_callback_url,
        valid_provider_id,
    },
    config::{Credential, IonHome, PROVIDERS, Provider},
};
use ion_tui::PickerRow;
use tokio::io::BufReader;

use input::{Hidden, Line, line, prompt};

use crate::{
    Result,
    args::{LoginArgs, LogoutArgs},
    local::credential_label,
    setup::input as invalid,
};

type ProviderItem = PickerRow<String>;

pub const NO_STORED: &str =
    "No stored credentials in auth.json (environment variables are unchanged)";

pub fn login_providers(home: &IonHome) -> Vec<ProviderItem> {
    let mut credentials = home.catalog_credentials().map_err(|e| e.to_string());
    let codex = match &credentials {
        Ok(c) if matches!(c.codex, AuthStatus::SignedOut) => "signed out".into(),
        Ok(c) => c.codex.label(),
        Err(err) => err.clone(),
    };
    let mut rows = vec![item(CODEX_PROVIDER_ID, "subscription", &codex)];
    for p in PROVIDERS.iter().filter(|p| !p.is_subscription()) {
        rows.push(item(
            p.id,
            "API key",
            &login_label(
                credentials
                    .as_mut()
                    .map(|c| c.get(p.id, p.api_key_env))
                    .map_err(|e| e.clone()),
            ),
        ));
    }
    if let Ok(cfg) = home.load() {
        let mut seen = BTreeSet::new();
        for r in cfg.routes() {
            let id = r.provider.as_str();
            if valid_provider_id(id) && Provider::find(id).is_none() && seen.insert(id.to_owned()) {
                let status = credentials
                    .as_mut()
                    .map_err(|e| e.clone())
                    .and_then(|c| c.route(&r).map_err(|e| e.to_string()));
                rows.push(item(id, "API key", &login_label(status)));
            }
        }
    }
    rows
}

fn login_label(status: std::result::Result<Option<Credential>, String>) -> String {
    match status {
        Ok(Some(c)) if c.ready() => credential_label(&c),
        Ok(_) => "not configured".into(),
        Err(err) => err,
    }
}

pub fn logout_providers(home: &IonHome) -> Result<Vec<ProviderItem>> {
    let (subscription, keys) = AuthStore::new(home.clone()).saved_logins()?;
    let mut rows = Vec::new();
    if subscription {
        rows.push(item(
            CODEX_PROVIDER_ID,
            "subscription",
            "saved in auth.json",
        ));
    }
    rows.extend(
        keys.iter()
            .map(|id| item(id, "API key", "saved in auth.json")),
    );
    Ok(rows)
}

fn item(id: &str, kind: &str, status: &str) -> ProviderItem {
    PickerRow {
        id: id.into(),
        label: format!("{id}  {kind} · {status}"),
        available: true,
    }
}

pub async fn login(args: LoginArgs) -> Result<u8> {
    with_shutdown(async {
        let home = IonHome::resolve()?;
        let provider = match args.provider {
            Some(id) => Some(id),
            None if args.device_auth || args.no_browser => Some(CODEX_PROVIDER_ID.into()),
            None if selector::interactive() => {
                selector::choose("Sign in to a provider:", &login_providers(&home)).await?
            }
            None => {
                let providers = std::iter::once(CODEX_PROVIDER_ID)
                    .chain(
                        PROVIDERS
                            .iter()
                            .map(|p| p.id)
                            .filter(|id| *id != CODEX_PROVIDER_ID),
                    )
                    .collect::<Vec<_>>()
                    .join("|");
                return Err(invalid(format!("specify a provider: ion login <{providers}>")).into());
            }
        };
        if let Some(id) = provider {
            println!(
                "{}",
                login_provider(&home, &id, args.no_browser, args.device_auth).await?
            );
        }
        Ok(())
    })
    .await
}

pub async fn logout(args: LogoutArgs) -> Result<u8> {
    with_shutdown(async {
        let home = IonHome::resolve()?;
        let provider = match args.provider {
            Some(id) => Some(id),
            None => {
                let rows = logout_providers(&home)?;
                if rows.is_empty() {
                    println!("{NO_STORED}.");
                    return Ok(());
                }
                if !selector::interactive() {
                    return Err(invalid("specify a provider: ion logout <provider>").into());
                }
                selector::choose("Remove stored credentials:", &rows).await?
            }
        };
        if let Some(id) = provider {
            println!("{}", logout_provider(&home, &id).await?);
        }
        Ok(())
    })
    .await
}

async fn with_shutdown(run: impl std::future::Future<Output = Result<()>>) -> Result<u8> {
    let stop = ion_proto::stdio::shutdown_signal()?;
    #[cfg(unix)]
    let mut quit = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::quit())?;
    let quit = async {
        #[cfg(unix)]
        if quit.recv().await.is_some() {
            return 131;
        }
        pending::<u8>().await
    };
    tokio::select! {
        res = run => res.map(|()| 0),
        code = async { match stop.await { Some(code) => code, None => pending().await } } => Ok(code),
        code = quit => Ok(code),
    }
}

pub async fn login_provider(
    home: &IonHome,
    provider: &str,
    no_browser: bool,
    device_auth: bool,
) -> Result<String> {
    if provider == CODEX_PROVIDER_ID {
        sign_in(home, no_browser, device_auth).await?;
        return Ok(format!("Signed in to {CODEX_PROVIDER_ID}"));
    }
    if !valid_provider_id(provider) {
        return Err(AuthError::ProviderId.into());
    }
    if home
        .load()
        .is_ok_and(|cfg| cfg.acp_providers().iter().any(|p| p.id == provider))
    {
        return Err(
            invalid("ACP peers manage their own credentials; sign in with the peer CLI").into(),
        );
    }
    if no_browser || device_auth {
        return Err(invalid("--no-browser and --device-auth only apply to openai-codex").into());
    }
    home.validate_api_key_login(provider)?;
    let hidden = hidden_input()?;
    let key = read_key(provider, hidden.as_ref()).await?;
    let store = AuthStore::new(home.clone());
    save_hidden(hidden.as_ref(), async {
        store.save_api_key(provider, key).await?;
        Ok(())
    })
    .await?;
    Ok(format!("Saved API key for {provider}"))
}

pub async fn logout_provider(home: &IonHome, provider: &str) -> Result<String> {
    let store = AuthStore::new(home.clone());
    Ok(if provider == CODEX_PROVIDER_ID {
        if store.logout().await? {
            format!("Signed out of {CODEX_PROVIDER_ID}")
        } else {
            format!("Already signed out of {CODEX_PROVIDER_ID}")
        }
    } else if store.remove_api_key(provider).await? {
        format!("Removed stored API key for {provider} (environment variables are unchanged)")
    } else {
        format!("No stored API key for {provider}")
    })
}

async fn read_key(provider: &str, hidden: Option<&Hidden>) -> Result<String> {
    if hidden.is_some() {
        prompt(&format!("API key for {provider} (input hidden): "))?;
    }
    let result = read_line(hidden).await;
    if hidden.is_some() {
        println!();
    }
    Ok(match result? {
        Line::Text(buf) => {
            String::from_utf8(buf).map_err(|_| invalid("API key must be valid UTF-8"))?
        }
        Line::End => String::new(),
        Line::Overflow => return Err(invalid("API key exceeds 8 KiB").into()),
    })
}

fn hidden_input() -> Result<Option<Hidden>> {
    io::stdin()
        .is_terminal()
        .then(Hidden::open)
        .transpose()
        .map_err(|_| invalid("Cannot hide terminal input").into())
}

async fn read_line(hidden: Option<&Hidden>) -> Result<Line> {
    #[cfg(windows)]
    if let Some(tty) = hidden {
        return input::console(tty).await;
    }
    Ok(line(BufReader::new(ion_proto::stdio::stdin()?), hidden.is_some()).await?)
}

async fn sign_in(home: &IonHome, no_browser: bool, device_auth: bool) -> Result<()> {
    let oauth = OAuthEndpoints::from_env()?;
    if !device_auth {
        return sign_in_browser(home, &oauth, no_browser).await;
    }
    let code = oauth.request_device_code().await?;
    println!(
        "Open {} and enter code {}",
        oauth.device_verification_url(),
        code.user_code()
    );
    io::stdout().flush()?;
    let tok = oauth.finish_device(code).await?;
    Ok(AuthStore::new(home.clone()).save_login(tok).await?)
}

async fn sign_in_browser(home: &IonHome, oauth: &OAuthEndpoints, no_browser: bool) -> Result<()> {
    let port = if env::var_os("ION_OAUTH_ISSUER").is_some()
        && let Some(port) = env::var_os("ION_OAUTH_CALLBACK_PORT")
    {
        port.to_str()
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| invalid("invalid ION_OAUTH_CALLBACK_PORT"))?
    } else {
        DEFAULT_CALLBACK_PORT
    };
    let cb = match Callback::bind_port(port).await {
        Ok(cb) => Some(cb),
        Err(err) if port == 0 => return Err(err.into()),
        Err(_) => {
            eprintln!(
                "Local callback port {port} is busy or unavailable. Paste the full callback URL after signing in, or use --device-auth."
            );
            None
        }
    };
    let pkce = Pkce::generate();
    let port = cb.as_ref().map_or(port, Callback::port);
    let redirect = callback_redirect_uri(port);
    let url = pkce.authorize_url(oauth, &redirect);
    let tty = io::stdin().is_terminal();
    let hidden = match hidden_input() {
        Ok(hidden) => hidden,
        Err(_) if cb.is_some() => {
            eprintln!("Cannot hide terminal input; use the browser callback or --device-auth.");
            None
        }
        Err(_) => return Err(invalid("Cannot hide callback input; use --device-auth").into()),
    };
    println!("Open this URL to sign in:\n{url}");
    if hidden.is_some() {
        println!("If the browser cannot connect back to Ion, paste its full callback URL here.");
        prompt("Callback URL (input hidden; Ctrl-C to cancel): ")?;
    } else {
        io::stdout().flush()?;
    }
    if !no_browser {
        open_browser(url.as_str()).await;
    }
    let code: Result<_> = tokio::time::timeout(Duration::from_secs(15 * 60), async {
        tokio::select! {
            res = async {
                match &cb {
                    Some(cb) => cb.wait(pkce.state()).await.map_err(Into::into),
                    None => pending().await,
                }
            } => res,
            res = async {
                match paste(port, &pkce, hidden.as_ref()).await? {
                    Some(code) => Ok(code),
                    None if cb.is_some() => pending().await,
                    None => Err(invalid("No callback URL on stdin and the local callback is unavailable; use --device-auth").into()),
                }
            }, if hidden.is_some() || (!tty && (no_browser || cb.is_none())) => res,
        }
    })
    .await
    .map_err(|_| AuthError::Timeout)?;
    if hidden.is_some() {
        println!();
    }
    let code = code?;
    save_hidden(hidden.as_ref(), async {
        let tok = oauth.exchange(code, &pkce, &redirect).await?;
        AuthStore::new(home.clone()).save_login(tok).await?;
        Ok(())
    })
    .await
}

async fn save_hidden(
    _hidden: Option<&Hidden>,
    save: impl Future<Output = Result<()>>,
) -> Result<()> {
    #[cfg(windows)]
    if let Some(tty) = _hidden {
        return tokio::select! {
            res = save => res,
            res = input::cancel(tty) => res,
        };
    }
    save.await
}

async fn paste(
    port: u16,
    pkce: &Pkce,
    hidden: Option<&Hidden>,
) -> Result<Option<AuthorizationCode>> {
    #[cfg(windows)]
    if let Some(tty) = hidden {
        loop {
            let line = input::console(tty).await?;
            match parse_line(line, port, pkce, true)? {
                CallbackInput::End => return Ok(None),
                CallbackInput::Code(code) => return Ok(Some(code)),
                CallbackInput::Retry => {}
            }
        }
    }

    let mut src = BufReader::new(ion_proto::stdio::stdin()?);
    loop {
        let terminal = hidden.is_some();
        let line = line(&mut src, terminal).await?;
        match parse_line(line, port, pkce, terminal)? {
            CallbackInput::End => return Ok(None),
            CallbackInput::Code(code) => return Ok(Some(code)),
            CallbackInput::Retry => {}
        }
    }
}

enum CallbackInput {
    End,
    Retry,
    Code(AuthorizationCode),
}

fn parse_line(line: Line, port: u16, pkce: &Pkce, terminal: bool) -> Result<CallbackInput> {
    let buf = match line {
        Line::Text(buf) => buf,
        Line::End => return Ok(CallbackInput::End),
        Line::Overflow => Vec::new(),
    };
    let code = std::str::from_utf8(&buf)
        .map_err(|_| AuthError::Callback)
        .and_then(|s| parse_callback_url(s, port, pkce.state()));
    match code {
        Ok(code) => Ok(CallbackInput::Code(code)),
        Err(AuthError::Callback) if terminal => {
            println!("\nInvalid callback; paste the full URL for this login.");
            prompt("Callback URL (input hidden; Ctrl-C to cancel): ")?;
            Ok(CallbackInput::Retry)
        }
        Err(err) => Err(err.into()),
    }
}

async fn open_browser(url: &str) {
    let app = match std::env::consts::OS {
        "macos" => "open",
        "linux" => "xdg-open",
        _ => return,
    };
    let _ = ion_agent::process::launch(|_| {
        tokio::process::Command::new(app)
            .arg(url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
    })
    .await;
}
