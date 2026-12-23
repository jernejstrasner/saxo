use crate::{Env, callback::Callback, http};
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, Utc};
use clap::Args;
use console::Term;
use reqwest::blocking::{Client, RequestBuilder};
use security_framework::passwords::{
    delete_generic_password, get_generic_password, set_generic_password,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{fs::File, path::PathBuf, process::Command};
use url::Url;

const SERVICE: &str = "saxo-cli.openapi";
const NOT_FOUND: i32 = -25300;
const DEFAULT_REDIRECT: &str = "http://localhost:8080/";

#[derive(Args)]
pub struct Login {
    /// Enter new credentials instead of reusing the saved app
    #[arg(long)]
    setup: bool,
    /// Use a PKCE app without an app secret
    #[arg(long)]
    pkce: bool,
    /// Registered callback, including scheme and exact path (new app default http://localhost:8080/)
    #[arg(long)]
    redirect: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct App {
    key: String,
    secret: Option<String>,
    redirect: String,
}

#[derive(Serialize, Deserialize)]
struct Session {
    app: App,
    verifier: Option<String>,
    access: String,
    expires: i64,
    refresh: Option<String>,
    refresh_expires: Option<i64>,
}

#[derive(Deserialize)]
struct Tokens {
    access_token: String,
    expires_in: u32,
    refresh_token: Option<String>,
    refresh_token_expires_in: Option<u32>,
}

// Refresh tokens rotate. Two processes must never redeem the same one.
fn lock(env: Env) -> Result<File> {
    let dir = PathBuf::from(std::env::var_os("HOME").context("HOME is unset")?)
        .join("Library/Caches/saxo-cli");
    std::fs::create_dir_all(&dir)?;
    let guard = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join(env.name()))?;
    guard
        .try_lock()
        .context("Another Saxo sign-in or refresh is in progress. Try again shortly")?;
    Ok(guard)
}

fn load(env: Env) -> Result<Option<Session>> {
    match get_generic_password(SERVICE, env.name()) {
        Ok(data) => Ok(Some(serde_json::from_slice(&data).map_err(|_| {
            anyhow::anyhow!("Invalid Saxo Keychain entry. Run '{} --setup'", env.login())
        })?)),
        Err(err) if err.code() == NOT_FOUND => Ok(None),
        Err(err) => Err(err).context("Could not read the Saxo Keychain entry"),
    }
}

fn save(env: Env, session: &Session) -> Result<()> {
    set_generic_password(SERVICE, env.name(), &serde_json::to_vec(session)?)
        .context("Could not save credentials to macOS Keychain")
}

pub fn logout(env: Env) -> Result<()> {
    let _guard = lock(env)?;
    match delete_generic_password(SERVICE, env.name()) {
        Ok(()) => println!("Removed local {} app credentials and tokens.", env.name()),
        Err(err) if err.code() == NOT_FOUND => println!("No saved {} session.", env.name()),
        Err(err) => return Err(err).context("Could not remove the Saxo Keychain entry"),
    }
    Ok(())
}

pub fn status(env: Env) -> Result<Value> {
    let Some(s) = load(env)? else {
        return Ok(json!({"environment":env.name(),"session":"not configured","next":env.login()}));
    };
    let now = Utc::now().timestamp();
    let state = if s.expires > now {
        "access token cached"
    } else if s.can_refresh(now) {
        "refresh on next request"
    } else {
        "login required"
    };
    Ok(
        json!({"environment":env.name(),"session":state,"redirect":s.app.redirect,
        "flow":if s.app.secret.is_some() {"Authorization Code"} else {"PKCE"},
        "access_expires":DateTime::<Utc>::from_timestamp(s.expires,0),
        "refresh_expires":s.refresh_expires.and_then(|t|DateTime::<Utc>::from_timestamp(t,0))}),
    )
}

fn prompt(label: &str) -> Result<String> {
    let term = Term::stderr();
    ensure!(
        term.is_term(),
        "Run login in an interactive terminal to enter app credentials"
    );
    term.write_str(label)?;
    let value = term.read_secure_line()?.trim().to_owned();
    ensure!(!value.is_empty(), "A value is required");
    Ok(value)
}

fn nonce() -> Result<String> {
    let mut bytes = [0; 32];
    getrandom::fill(&mut bytes)
        .map_err(|_| anyhow::anyhow!("Could not generate OAuth randomness"))?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

impl App {
    fn authorize(
        &self,
        env: Env,
        redirect: &str,
        state: &str,
        verifier: Option<&str>,
    ) -> Result<Url> {
        let mut url = Url::parse(&format!("{}/authorize", env.auth_url()))?;
        url.query_pairs_mut().extend_pairs([
            ("response_type", "code"),
            ("client_id", self.key.as_str()),
            ("state", state),
            ("redirect_uri", redirect),
        ]);
        if let Some(verifier) = verifier {
            url.query_pairs_mut()
                .append_pair("code_challenge_method", "S256")
                .append_pair(
                    "code_challenge",
                    &URL_SAFE_NO_PAD.encode(Sha256::digest(verifier)),
                );
        }
        Ok(url)
    }

    fn token_request(
        &self,
        client: &Client,
        env: Env,
        grant: Grant<'_>,
        verifier: Option<&str>,
    ) -> RequestBuilder {
        let mut request = client.post(format!("{}/token", env.auth_url()));
        let mut form = match grant {
            Grant::Login(code, redirect) => vec![
                ("grant_type", "authorization_code"),
                ("code", code),
                ("redirect_uri", redirect),
            ],
            Grant::Refresh(token) => {
                vec![("grant_type", "refresh_token"), ("refresh_token", token)]
            }
        };
        if let Some(secret) = &self.secret {
            request = request.basic_auth(&self.key, Some(secret));
            if matches!(grant, Grant::Refresh(_)) {
                form.push(("redirect_uri", &self.redirect));
            }
        } else {
            if matches!(grant, Grant::Login(..)) {
                form.push(("client_id", &self.key));
            }
            if let Some(verifier) = verifier {
                form.push(("code_verifier", verifier));
            }
        }
        request.form(&form)
    }
}

enum Grant<'a> {
    Login(&'a str, &'a str),
    Refresh(&'a str),
}

fn exchange(request: RequestBuilder, env: Env) -> Result<Tokens> {
    let res = request
        .send()
        .context("Could not reach Saxo's token service")?;
    ensure!(
        res.status().is_success(),
        "{} token exchange failed ({}). Check the app key, secret, grant type and exact redirect, then run '{}'",
        env.name(),
        res.status(),
        env.login()
    );
    let tokens: Tokens = res
        .json()
        .map_err(|_| anyhow::anyhow!("Invalid OAuth response from Saxo"))?;
    ensure!(
        !tokens.access_token.is_empty() && tokens.expires_in > 0,
        "Saxo returned an unusable token"
    );
    Ok(tokens)
}

impl Session {
    fn new(app: App, verifier: Option<String>, tokens: Tokens, now: i64) -> Self {
        Self {
            app,
            verifier,
            access: tokens.access_token,
            expires: now + i64::from(tokens.expires_in),
            refresh: tokens.refresh_token,
            refresh_expires: tokens.refresh_token_expires_in.map(|t| now + i64::from(t)),
        }
    }

    fn can_refresh(&self, now: i64) -> bool {
        self.refresh.is_some() && self.refresh_expires.is_none_or(|expires| expires > now)
    }

    fn rotate(&mut self, tokens: Tokens, now: i64) {
        self.access = tokens.access_token;
        self.expires = now + i64::from(tokens.expires_in);
        if tokens.refresh_token.is_some() {
            self.refresh = tokens.refresh_token;
            self.refresh_expires = tokens.refresh_token_expires_in.map(|t| now + i64::from(t));
        }
    }
}

pub fn login(env: Env, options: Login) -> Result<()> {
    let _guard = lock(env)?;
    let saved = if options.setup {
        None
    } else {
        load(env)?.map(|s| s.app)
    };
    eprintln!("{} · Saxo OpenAPI", env.name());
    let mut app = match saved {
        Some(app) if !options.pkce || app.secret.is_none() => app,
        _ => App {
            key: prompt("App key (hidden): ")?,
            secret: if options.pkce {
                None
            } else {
                Some(prompt("App secret (hidden): ")?)
            },
            redirect: DEFAULT_REDIRECT.into(),
        },
    };
    if let Some(url) = options.redirect {
        app.redirect = url;
    }
    let pkce = app.secret.is_none();
    let callback = Callback::bind(&app.redirect, pkce)?;
    let state = nonce()?;
    let verifier = pkce.then(nonce).transpose()?;
    let url = app.authorize(env, &callback.redirect, &state, verifier.as_deref())?;
    eprintln!(
        "Complete sign-in in your browser. Listening on {} for 5 minutes.",
        callback.redirect
    );
    ensure!(
        Command::new("/usr/bin/open")
            .arg(url.as_str())
            .status()?
            .success(),
        "Could not open your browser"
    );
    let redirect = callback.redirect.clone();
    let code = callback.wait(&state)?;
    let request = app.token_request(
        &http()?,
        env,
        Grant::Login(&code, &redirect),
        verifier.as_deref(),
    );
    let tokens = exchange(request, env)?;
    let session = Session::new(app, verifier, tokens, Utc::now().timestamp());
    save(env, &session)?;
    println!(
        "Signed in to {}. Credentials saved in macOS Keychain.",
        env.name()
    );
    Ok(())
}

pub fn access(client: &Client, env: Env, rejected: Option<&str>) -> Result<String> {
    let _guard = lock(env)?;
    let mut s = load(env)?
        .with_context(|| format!("Run '{}' to connect your {} app", env.login(), env.name()))?;
    let now = Utc::now().timestamp();
    let retry = rejected == Some(s.access.as_str());
    if !retry && (s.expires > now + 60 || (s.expires > now && !s.can_refresh(now))) {
        return Ok(s.access);
    }
    if !s.can_refresh(now) {
        bail!("Session expired. Run '{}'", env.login());
    }
    let refresh = s.refresh.as_deref().context("Missing refresh token")?;
    let request = s
        .app
        .token_request(client, env, Grant::Refresh(refresh), s.verifier.as_deref());
    s.rotate(exchange(request, env)?, now);
    save(env, &s)?;
    Ok(s.access)
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::header::AUTHORIZATION;

    fn app() -> App {
        App {
            key: "key".into(),
            secret: Some("secret".into()),
            redirect: DEFAULT_REDIRECT.into(),
        }
    }

    fn tokens() -> Tokens {
        Tokens {
            access_token: "access".into(),
            expires_in: 1200,
            refresh_token: Some("first".into()),
            refresh_token_expires_in: Some(2400),
        }
    }

    #[test]
    fn auth_code_preserves_exact_redirect_and_uses_basic_auth() {
        let client = http().unwrap();
        assert_eq!(DEFAULT_REDIRECT, "http://localhost:8080/");
        for redirect in [
            DEFAULT_REDIRECT,
            "http://localhost:8080",
            "http://localhost:8080/callback",
        ] {
            let app = App {
                redirect: redirect.into(),
                ..app()
            };
            let url = app.authorize(Env::Sim, redirect, "random", None).unwrap();
            assert_eq!(url.host_str(), Some("sim.logonvalidation.net"));
            assert!(!url.as_str().contains("secret"));
            assert!(
                url.query_pairs()
                    .any(|(k, v)| k == "redirect_uri" && v == redirect)
            );
            for grant in [Grant::Login("a+b", redirect), Grant::Refresh("a+b")] {
                let req = app
                    .token_request(&client, Env::Sim, grant, None)
                    .build()
                    .unwrap();
                assert_eq!(req.url().as_str(), "https://sim.logonvalidation.net/token");
                assert_eq!(req.headers()[AUTHORIZATION], "Basic a2V5OnNlY3JldA==");
                let body = req.body().unwrap().as_bytes().unwrap();
                assert!(
                    url::form_urlencoded::parse(body)
                        .any(|(k, v)| k == "redirect_uri" && v == redirect)
                );
                assert!(std::str::from_utf8(body).unwrap().contains("a%2Bb"));
                assert!(!std::str::from_utf8(body).unwrap().contains("secret"));
            }
        }
    }

    #[test]
    fn pkce_uses_original_verifier_for_refresh() {
        let app = App {
            secret: None,
            ..app()
        };
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        let url = app
            .authorize(Env::Live, DEFAULT_REDIRECT, "random", Some(verifier))
            .unwrap();
        assert_eq!(url.host_str(), Some("live.logonvalidation.net"));
        assert!(
            url.as_str()
                .contains("code_challenge=E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM")
        );
        let req = app
            .token_request(
                &http().unwrap(),
                Env::Live,
                Grant::Refresh("old"),
                Some(verifier),
            )
            .build()
            .unwrap();
        assert!(req.headers().get(AUTHORIZATION).is_none());
        let body = std::str::from_utf8(req.body().unwrap().as_bytes().unwrap()).unwrap();
        assert!(body.ends_with(verifier));
    }

    #[test]
    fn rotates_and_expires() {
        let mut session = Session::new(app(), None, tokens(), 0);
        assert!(session.can_refresh(2399));
        assert!(!session.can_refresh(2400));
        session.rotate(
            Tokens {
                refresh_token: Some("new".into()),
                ..tokens()
            },
            1200,
        );
        assert_eq!(session.refresh.as_deref(), Some("new"));
        assert!(session.can_refresh(2400));
        assert_eq!(session.expires, 2400);
    }

    #[test]
    #[ignore = "Uses a disposable, randomly named macOS Keychain entry"]
    fn keychain_round_trip() {
        let service = format!("saxo-cli.test.{}", nonce().unwrap());
        let session = Session::new(app(), None, tokens(), 0);
        let data = serde_json::to_vec(&session).unwrap();
        set_generic_password(&service, "test", &data).unwrap();
        let read = get_generic_password(&service, "test");
        delete_generic_password(&service, "test").unwrap();
        assert_eq!(read.unwrap(), data);
        assert_eq!(
            get_generic_password(&service, "test").unwrap_err().code(),
            NOT_FOUND
        );
    }
}
