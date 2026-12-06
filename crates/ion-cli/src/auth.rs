mod selector;

use std::{
    collections::BTreeSet,
    env,
    future::pending,
    io::{self, IsTerminal, Write},
    process::Stdio,
    time::Duration,
};

use ion_coding::{
    auth::{
        AuthError, AuthStatus, AuthStore, AuthorizationCode, CODEX_PROVIDER_ID, Callback,
        DEFAULT_CALLBACK_PORT, OAuthEndpoints, Pkce, callback_redirect_uri, parse_callback_url,
        valid_provider_id,
    },
    config::{ConfigError, Credential, IonHome, PROVIDERS, Provider},
};
use ion_tui::PickerRow;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};

use crate::{
    Result,
    args::{LoginArgs, LogoutArgs},
    local::credential_label,
    setup::input,
};

type ProviderItem = PickerRow<String>;

pub const NO_STORED: &str =
    "No stored credentials in auth.json (environment variables are unchanged)";

pub fn login_providers(home: &IonHome) -> Vec<ProviderItem> {
    let store = AuthStore::new(home.clone());
    let codex = match store.status() {
        AuthStatus::SignedOut => "signed out".into(),
        status => status.label(),
    };
    let mut rows = vec![item(CODEX_PROVIDER_ID, "subscription", &codex)];
    for p in PROVIDERS.iter().filter(|p| !p.is_subscription()) {
        rows.push(item(
            p.id,
            "API key",
            &login_label(home.provider_credential(p)),
        ));
    }
    if let Ok(cfg) = home.load() {
        let mut seen = BTreeSet::new();
        for r in cfg.active.iter().chain(&cfg.routes) {
            let id = r.provider.as_str();
            if valid_provider_id(id) && Provider::find(id).is_none() && seen.insert(id) {
                rows.push(item(id, "API key", &login_label(home.route_credential(r))));
            }
        }
    }
    rows
}

fn login_label(status: std::result::Result<Option<Credential>, ConfigError>) -> String {
    match status {
        Ok(Some(c)) if c.ready() => credential_label(&c),
        Ok(_) => "not configured".into(),
        Err(err) => err.to_string(),
    }
}

pub fn logout_providers(home: &IonHome) -> Result<Vec<ProviderItem>> {
    let store = AuthStore::new(home.clone());
    let mut rows = Vec::new();
    if store.has_codex_record()? {
        rows.push(item(
            CODEX_PROVIDER_ID,
            "subscription",
            "saved in auth.json",
        ));
    }
    rows.extend(
        store
            .saved_api_keys()?
            .iter()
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
            None if selector::interactive() => {
                selector::choose("Sign in to a provider:", &login_providers(&home)).await?
            }
            None => {
                return Err(input(
                    "specify a provider: ion login <openai-codex|openai|anthropic|google>",
                )
                .into());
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
                    return Err(input("specify a provider: ion logout <provider>").into());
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
    tokio::select! {
        res = run => res.map(|()| 0),
        code = async { match stop.await { Some(code) => code, None => pending().await } } => Ok(code),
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
    if no_browser || device_auth {
        return Err(input("--no-browser and --device-auth only apply to openai-codex").into());
    }
    home.validate_api_key_login(provider)?;
    let key = read_key(provider).await?;
    AuthStore::new(home.clone())
        .save_api_key(provider, key)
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

async fn read_key(provider: &str) -> Result<String> {
    const LIMIT: usize = 8 * 1024;
    let tty = io::stdin().is_terminal();
    #[cfg(unix)]
    let echo = tty
        .then(NoEcho::new)
        .transpose()
        .map_err(|_| input("Cannot hide terminal input"))?;
    #[cfg(windows)]
    if tty {
        let key =
            windows_secret(&format!("API key for {provider} (input hidden): "), LIMIT).await?;
        println!();
        return Ok(key);
    }
    #[cfg(not(any(unix, windows)))]
    if tty {
        return Err(input("Cannot hide terminal input; pipe the key to ion login instead").into());
    }
    if tty {
        print!("API key for {provider} (input hidden): ");
        io::stdout().flush()?;
    }
    let mut buf = Vec::new();
    BufReader::new(ion_proto::stdio::stdin()?)
        .take((LIMIT + 2) as u64)
        .read_until(b'\n', &mut buf)
        .await?;
    #[cfg(unix)]
    drop(echo);
    if tty {
        println!();
    }
    let buf = if let Some(line) = buf.strip_suffix(b"\n") {
        line.strip_suffix(b"\r").unwrap_or(line)
    } else {
        &buf
    };
    if buf.len() > LIMIT {
        return Err(input("API key exceeds 8 KiB").into());
    }
    Ok(std::str::from_utf8(buf)
        .map_err(|_| input("API key must be valid UTF-8"))?
        .into())
}

#[cfg(windows)]
async fn windows_secret(prompt: &str, limit: usize) -> Result<String> {
    use ion_tui::{ConsoleInput, Key};

    let tty = ConsoleInput::open().map_err(|_| input("Cannot hide terminal input"))?;
    print!("{prompt}");
    io::stdout().flush()?;
    let mut key = String::new();
    let mut overflow = false;
    loop {
        match tty.key().await? {
            Key::Enter if overflow => return Err(input("Input exceeds 8 KiB").into()),
            Key::Enter => return Ok(key),
            Key::Escape | Key::Ctrl('c') => return Err(input("Login canceled").into()),
            Key::Char(c) if key.len() + c.len_utf8() <= limit && !overflow => key.push(c),
            Key::Char(_) => overflow = true,
            Key::Backspace if !overflow => {
                key.pop();
            }
            _ => {}
        }
    }
}

async fn sign_in(home: &IonHome, no_browser: bool, device_auth: bool) -> Result<()> {
    let oauth = OAuthEndpoints::from_env()?;
    let tok = if device_auth {
        let code = oauth.request_device_code().await?;
        println!(
            "Open {} and enter code {}",
            oauth.device_verification_url(),
            code.user_code()
        );
        io::stdout().flush()?;
        oauth.finish_device(code).await?
    } else {
        let cb = if env::var_os("ION_OAUTH_ISSUER").is_some()
            && let Some(port) = env::var_os("ION_OAUTH_CALLBACK_PORT")
        {
            let port = port
                .to_str()
                .and_then(|s| s.parse().ok())
                .ok_or_else(|| input("invalid ION_OAUTH_CALLBACK_PORT"))?;
            Some(Callback::bind_port(port).await?)
        } else {
            match Callback::bind_port(DEFAULT_CALLBACK_PORT).await {
                Ok(cb) => Some(cb),
                Err(_) => {
                    eprintln!(
                        "Local callback port {DEFAULT_CALLBACK_PORT} is busy or unavailable. Paste the full callback URL after signing in, or use --device-auth."
                    );
                    None
                }
            }
        };
        let port = cb.as_ref().map_or(DEFAULT_CALLBACK_PORT, Callback::port);
        let pkce = Pkce::generate();
        let redirect = callback_redirect_uri(port);
        let url = pkce.authorize_url(&oauth, &redirect);
        let tty = io::stdin().is_terminal();
        #[cfg(unix)]
        let echo = if tty {
            match NoEcho::new() {
                Ok(guard) => Some(guard),
                Err(_) => {
                    eprintln!(
                        "Cannot hide terminal input; use the browser callback or --device-auth."
                    );
                    None
                }
            }
        } else {
            None
        };
        #[cfg(unix)]
        let manual = echo.is_some();
        #[cfg(windows)]
        let manual = tty;
        #[cfg(not(any(unix, windows)))]
        let manual = false;
        if cb.is_none() && tty && !manual {
            return Err(input("Cannot hide callback input; use --device-auth").into());
        }
        println!("Open this URL to sign in:\n{url}");
        if manual {
            println!(
                "If the browser cannot connect back to Ion, paste its full callback URL here."
            );
        }
        io::stdout().flush()?;
        if !no_browser {
            open_browser(url.as_str());
        }
        let code = tokio::time::timeout(Duration::from_secs(15 * 60), async {
            tokio::select! {
                res = async {
                    match &cb {
                        Some(cb) => cb.wait(pkce.state()).await.map_err(Into::into),
                        None => pending().await,
                    }
                } => res,
                res = paste(port, &pkce, tty), if manual || (!tty && (no_browser || cb.is_none())) => res,
            }
        })
        .await
        .map_err(|_| AuthError::Timeout)??;
        #[cfg(unix)]
        drop(echo);
        oauth.exchange(code, &pkce, &redirect).await?
    };
    Ok(AuthStore::new(home.clone()).save_login(tok).await?)
}

async fn paste(port: u16, pkce: &Pkce, tty: bool) -> Result<AuthorizationCode> {
    #[cfg(windows)]
    if tty {
        let line = windows_secret("Callback URL (input hidden): ", 8192).await?;
        println!();
        return Ok(parse_callback_url(&line, port, pkce.state())?);
    }
    let mut stdin = BufReader::new(ion_proto::stdio::stdin()?);
    loop {
        let mut line = String::new();
        if (&mut stdin).take(8193).read_line(&mut line).await? == 0 {
            return pending().await;
        }
        match parse_callback_url(&line, port, pkce.state()) {
            Err(AuthError::Callback) if tty => {
                eprintln!("Invalid callback; paste the full URL for this login.")
            }
            res => return Ok(res?),
        }
    }
}

#[cfg(unix)]
struct NoEcho(nix::sys::termios::Termios);

#[cfg(unix)]
impl NoEcho {
    fn new() -> nix::Result<Self> {
        use nix::sys::termios::{LocalFlags, SetArg, tcgetattr, tcsetattr};

        let stdin = io::stdin();
        let saved = tcgetattr(&stdin)?;
        let mut mode = saved.clone();
        mode.local_flags
            .remove(LocalFlags::ECHO | LocalFlags::ECHONL);
        tcsetattr(&stdin, SetArg::TCSANOW, &mode)?;
        Ok(Self(saved))
    }
}

#[cfg(unix)]
impl Drop for NoEcho {
    fn drop(&mut self) {
        use nix::sys::termios::{SetArg, tcsetattr};

        let _ = tcsetattr(io::stdin(), SetArg::TCSANOW, &self.0);
    }
}

fn open_browser(url: &str) {
    let app = match std::env::consts::OS {
        "macos" => "open",
        "linux" => "xdg-open",
        _ => return,
    };
    let _ = tokio::process::Command::new(app)
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}
