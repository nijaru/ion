use std::{
    env,
    future::pending,
    io::{self, IsTerminal, Write},
    process::Stdio,
    time::Duration,
};

use ion_coding::{
    auth::{
        AuthError, AuthStore, AuthorizationCode, CODEX_PROVIDER_ID, Callback, OAuthEndpoints, Pkce,
        parse_callback_url,
    },
    config::IonHome,
};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};

use crate::{
    Result,
    args::{LoginArgs, LogoutArgs},
    setup::input,
};

pub async fn login(args: LoginArgs) -> Result<u8> {
    check_provider(args.provider.as_deref())?;
    let stop = ion_proto::stdio::shutdown_signal()?;
    tokio::select! {
        res = sign_in(args) => res.map(|()| 0),
        code = async { match stop.await { Some(code) => code, None => pending().await } } => Ok(code),
    }
}

async fn sign_in(args: LoginArgs) -> Result<()> {
    let home = IonHome::resolve()?;
    let oauth = OAuthEndpoints::from_env()?;
    let tok = if args.device_auth {
        let code = oauth.request_device_code().await?;
        println!(
            "Open {} and enter code {}",
            oauth.device_verification_url(),
            code.user_code()
        );
        io::stdout().flush()?;
        oauth.finish_device(code).await?
    } else {
        let cb = match env::var("ION_OAUTH_CALLBACK_PORT") {
            Ok(s) => {
                Callback::bind_port(
                    s.parse()
                        .map_err(|_| input("invalid ION_OAUTH_CALLBACK_PORT"))?,
                )
                .await?
            }
            Err(env::VarError::NotPresent) => Callback::bind().await?,
            Err(_) => return Err(input("invalid ION_OAUTH_CALLBACK_PORT").into()),
        };
        let pkce = Pkce::generate();
        let redirect = cb.redirect_uri();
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
        #[cfg(not(unix))]
        let manual = false;
        println!("Open this URL to sign in:\n{url}");
        if manual {
            println!(
                "If the browser cannot connect back to Ion, paste its full callback URL here."
            );
        }
        io::stdout().flush()?;
        if !args.no_browser {
            open_browser(url.as_str());
        }
        let code = tokio::time::timeout(Duration::from_secs(15 * 60), async {
            tokio::select! {
                res = cb.wait(pkce.state()) => res.map_err(Into::into),
                res = paste(&cb, &pkce, tty), if manual || (!tty && args.no_browser) => res,
            }
        })
        .await
        .map_err(|_| AuthError::Timeout)??;
        #[cfg(unix)]
        drop(echo);
        oauth.exchange(code, &pkce, &redirect).await?
    };
    AuthStore::new(home).save_login(tok).await?;
    println!("Signed in to {CODEX_PROVIDER_ID}");
    Ok(())
}

pub async fn logout(args: LogoutArgs) -> Result<()> {
    check_provider(args.provider.as_deref())?;
    if AuthStore::new(IonHome::resolve()?).logout().await? {
        println!("Signed out of {CODEX_PROVIDER_ID}");
    } else {
        println!("Already signed out of {CODEX_PROVIDER_ID}");
    }
    Ok(())
}

fn check_provider(provider: Option<&str>) -> Result<()> {
    if provider.is_some_and(|id| id != CODEX_PROVIDER_ID) {
        return Err(input("unknown subscription provider; use openai-codex").into());
    }
    Ok(())
}

async fn paste(cb: &Callback, pkce: &Pkce, tty: bool) -> Result<AuthorizationCode> {
    let mut stdin = BufReader::new(ion_proto::stdio::stdin()?);
    loop {
        let mut line = String::new();
        if (&mut stdin).take(8193).read_line(&mut line).await? == 0 {
            return pending().await;
        }
        match parse_callback_url(&line, cb.port(), pkce.state()) {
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
