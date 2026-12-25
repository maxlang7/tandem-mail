//! Browser sign-in that replaces an expired Google refresh token in place.

use std::io::{Read, Write};
use std::net::Ipv4Addr;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use reqwest::{Client, Url};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

use crate::{
    gmail::{self, Credentials},
    model::Account,
};

const CONSENT_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
const REQUIRED_SCOPES: [&str; 2] = [
    "https://www.googleapis.com/auth/gmail.modify",
    "https://www.googleapis.com/auth/gmail.settings.basic",
];
const PATIENCE: Duration = Duration::from_secs(600);

/// A sign-in waiting for the browser to come back to a loopback port.
pub struct SignIn {
    pub url: Url,
    account: Account,
    credentials: Credentials,
    listener: std::net::TcpListener,
    redirect: String,
    state: String,
    verifier: String,
}

#[derive(Deserialize)]
struct Grant {
    access_token: String,
    refresh_token: Option<String>,
    #[serde(default)]
    scope: String,
}

impl SignIn {
    pub fn begin(account: Account) -> Result<Self> {
        let credentials = gmail::read_credentials(&account.credentials)?;
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .context("Could not listen for the Google sign-in")?;
        listener.set_nonblocking(true)?;
        let redirect = format!("http://127.0.0.1:{}", listener.local_addr()?.port());
        let state = random()?;
        let verifier = random()?;
        // Other tools can share this credentials file, so ask for everything it already had.
        let mut scopes = credentials.scopes.clone();
        for scope in REQUIRED_SCOPES {
            if !scopes.iter().any(|known| known == scope) {
                scopes.push(scope.into());
            }
        }
        let url = Url::parse_with_params(
            CONSENT_URL,
            [
                ("client_id", credentials.client_id.as_str()),
                ("redirect_uri", &redirect),
                ("response_type", "code"),
                ("scope", &scopes.join(" ")),
                ("access_type", "offline"),
                ("prompt", "consent"),
                ("login_hint", &account.email),
                ("state", &state),
                (
                    "code_challenge",
                    &URL_SAFE_NO_PAD.encode(Sha256::digest(&verifier)),
                ),
                ("code_challenge_method", "S256"),
            ],
        )?;
        Ok(Self {
            url,
            account,
            credentials,
            listener,
            redirect,
            state,
            verifier,
        })
    }

    pub async fn finish(self) -> Result<()> {
        self.finish_with(gmail::TOKEN_URL, gmail::BASE).await
    }

    async fn finish_with(self, token_url: &str, gmail_url: &str) -> Result<()> {
        let listener = TcpListener::from_std(self.listener.try_clone()?)?;
        let (mut browser, answer) = tokio::time::timeout(PATIENCE, self.redirected(&listener))
            .await
            .context("The Google sign-in timed out")??;
        let result = match answer {
            Ok(code) => self.accept(&code, token_url, gmail_url).await,
            Err(error) => Err(error),
        };
        let text = if result.is_ok() {
            "You're signed in. You can close this tab and return to Tandem Mail."
        } else {
            "The sign-in didn't finish. Return to Tandem Mail for details."
        };
        // The outcome stands even if the tab has already closed.
        let _ = respond(&mut browser, "200 OK", text).await;
        result
    }

    /// Wait for Google's redirect, ignoring favicon requests and anything without our state.
    async fn redirected(&self, listener: &TcpListener) -> Result<(TcpStream, Result<String>)> {
        loop {
            let (mut stream, _) = listener.accept().await?;
            let target = match tokio::time::timeout(
                Duration::from_secs(1),
                read_target(&mut stream),
            )
            .await
            {
                Ok(Ok(target)) => target,
                _ => continue,
            };
            let Ok(url) = Url::parse(&self.redirect).and_then(|base| base.join(&target)) else {
                continue;
            };
            let value = |name: &str| {
                url.query_pairs()
                    .find(|(key, _)| key == name)
                    .map(|(_, value)| value.into_owned())
            };
            if value("state").as_deref() != Some(self.state.as_str()) {
                let _ = tokio::time::timeout(
                    Duration::from_secs(1),
                    respond(&mut stream, "404 Not Found", "Not found"),
                )
                .await;
                continue;
            }
            let answer = match (value("code"), value("error").as_deref()) {
                (Some(code), None) => Ok(code),
                (_, Some("access_denied")) => {
                    Err(anyhow::anyhow!("Access was declined on the Google page"))
                }
                (_, Some(error)) => Err(anyhow::anyhow!("Google reported {error}")),
                (None, None) => Err(anyhow::anyhow!("Google did not return a sign-in code")),
            };
            return Ok((stream, answer));
        }
    }

    async fn accept(&self, code: &str, token_url: &str, gmail_url: &str) -> Result<()> {
        let client = Client::builder()
            .timeout(Duration::from_secs(50))
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        let response = client
            .post(token_url)
            .form(&[
                ("grant_type", "authorization_code"),
                ("client_id", self.credentials.client_id.as_str()),
                ("client_secret", self.credentials.client_secret.as_str()),
                ("code", code),
                ("code_verifier", self.verifier.as_str()),
                ("redirect_uri", self.redirect.as_str()),
            ])
            .send()
            .await?;
        if !response.status().is_success() {
            let status = response.status().as_u16();
            let body: Value = response.json().await.unwrap_or_default();
            bail!(
                "Google refused the sign-in ({status} {})",
                body["error"].as_str().unwrap_or("unknown error")
            );
        }
        let grant: Grant = response.json().await?;
        let granted: Vec<&str> = grant.scope.split_whitespace().collect();
        ensure!(
            REQUIRED_SCOPES.iter().all(|scope| granted.contains(scope)),
            "Gmail access was left unchecked. Try again and allow every Gmail permission"
        );
        let refresh = grant
            .refresh_token
            .context("Google did not return a lasting sign-in")?;
        gmail::verify_email(&client, gmail_url, &grant.access_token, &self.account.email).await?;
        save(&self.account.credentials, &refresh, &granted)
    }
}

/// Replace the refresh token atomically and keep every other field in the file.
fn save(path: &Path, refresh: &str, scopes: &[&str]) -> Result<()> {
    let path = path.canonicalize()?;
    let mut file: Value = serde_json::from_slice(&std::fs::read(&path)?)?;
    let fields = file
        .as_object_mut()
        .context("The credentials file is not a JSON object")?;
    fields.insert("refresh_token".into(), json!(refresh));
    if fields.contains_key("scopes") {
        fields.insert("scopes".into(), json!(scopes));
    }
    // tempfile creates owner-only files.
    let mut temporary = tempfile::NamedTempFile::new_in(
        path.parent()
            .context("The credentials file has no folder")?,
    )?;
    temporary.write_all(&serde_json::to_vec_pretty(&file)?)?;
    temporary.as_file().sync_all()?;
    temporary
        .persist(&path)
        .context("Could not save the Google sign-in")?;
    Ok(())
}

fn random() -> Result<String> {
    let mut bytes = [0; 32];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

async fn read_target(stream: &mut TcpStream) -> Result<String> {
    let mut request = Vec::new();
    while !request.windows(4).any(|end| end == b"\r\n\r\n") {
        ensure!(request.len() < 16_384, "Request is too long");
        ensure!(
            stream.read_buf(&mut request).await? > 0,
            "Request ended early"
        );
    }
    let request = String::from_utf8(request)?;
    let mut line = request.lines().next().unwrap_or_default().split(' ');
    ensure!(line.next() == Some("GET"), "Unexpected request");
    Ok(line.next().context("Missing request path")?.to_owned())
}

async fn respond(stream: &mut TcpStream, status: &str, text: &str) -> Result<()> {
    let body = format!(
        "<!doctype html><meta charset=utf-8><title>Tandem Mail</title>\
         <body style=\"background:#1d2021;color:#ebdbb2;font:18px sans-serif;\
         text-align:center;padding-top:30vh\">{text}"
    );
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\n\
         Content-Length: {}\r\nReferrer-Policy: no-referrer\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(format!("{head}{body}").as_bytes()).await?;
    stream.shutdown().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    const GMAIL_SCOPES: &str = "https://www.googleapis.com/auth/gmail.modify https://www.googleapis.com/auth/gmail.settings.basic";

    fn account(directory: &Path) -> Result<Account> {
        let credentials = directory.join("credentials.json");
        std::fs::write(
            &credentials,
            json!({
                "client_id": "client", "client_secret": "secret",
                "refresh_token": "old", "token": "stale", "universe": "kept",
                "scopes": ["https://www.googleapis.com/auth/drive"],
            })
            .to_string(),
        )?;
        Ok(Account {
            id: "home".into(),
            name: "Personal".into(),
            email: "reader@example.com".into(),
            credentials,
        })
    }

    /// Answers the token exchange, then the profile lookup. Returns the token request.
    async fn google(listener: TcpListener, email: &str, scope: &str) -> Result<String> {
        let mut exchange = String::new();
        for body in [
            json!({"access_token": "access", "refresh_token": "new", "scope": scope}),
            json!({"emailAddress": email, "historyId": "1", "messagesTotal": 1}),
        ] {
            let (mut stream, _) = listener.accept().await?;
            let mut request = Vec::new();
            loop {
                stream.read_buf(&mut request).await?;
                let text = String::from_utf8_lossy(&request).to_lowercase();
                if let Some((head, sent)) = text.split_once("\r\n\r\n") {
                    let length = head
                        .lines()
                        .find_map(|line| line.strip_prefix("content-length: "))
                        .map_or(0, |length| length.parse().unwrap());
                    if sent.len() >= length {
                        break;
                    }
                }
            }
            if exchange.is_empty() {
                exchange = String::from_utf8(request)?;
            }
            let body = body.to_string();
            stream
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                )
                .await?;
        }
        Ok(exchange)
    }

    async fn sign_in(email: &str, scope: &str) -> Result<(Result<()>, String, Value)> {
        let directory = tempfile::tempdir()?;
        let account = account(directory.path())?;
        let path = account.credentials.clone();
        let sign_in = SignIn::begin(account)?;
        let query: std::collections::HashMap<_, _> =
            sign_in.url.query_pairs().into_owned().collect();
        assert_eq!(query["login_hint"], "reader@example.com");
        assert!(query["scope"].contains("auth/drive "));
        assert!(query["scope"].ends_with(GMAIL_SCOPES));
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(&sign_in.verifier));
        assert_eq!(query["code_challenge"], challenge);

        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let base = format!("http://{}", listener.local_addr()?);
        let (email, scope) = (email.to_owned(), scope.to_owned());
        let server = tokio::spawn(async move { google(listener, &email, &scope).await });
        let redirect = query["redirect_uri"].clone();
        let finish = tokio::spawn(async move { sign_in.finish_with(&base, &base).await });

        let forged = reqwest::get(format!("{redirect}/?state=forged&code=evil")).await?;
        assert_eq!(forged.status(), 404);
        let page = reqwest::get(format!("{redirect}/?state={}&code=good", query["state"]))
            .await?
            .text()
            .await?;
        let result = finish.await?;
        assert_eq!(page.contains("You're signed in"), result.is_ok());
        let exchange = if result.is_ok() {
            server.await??
        } else {
            server.abort();
            String::new()
        };
        if result.is_ok() {
            assert_eq!(
                std::fs::metadata(&path)?.permissions().mode() & 0o777,
                0o600
            );
        }
        Ok((
            result,
            exchange,
            serde_json::from_slice(&std::fs::read(path)?)?,
        ))
    }

    #[tokio::test]
    async fn browser_sign_in_replaces_only_the_grant() -> Result<()> {
        let (result, exchange, file) = sign_in("Reader@example.com", GMAIL_SCOPES).await?;
        result?;
        assert!(exchange.contains("code=good"));
        assert!(exchange.contains("code_verifier="));
        assert_eq!(file["refresh_token"], "new");
        assert_eq!(file["universe"], "kept");
        assert_eq!(file["client_secret"], "secret");
        assert_eq!(file["scopes"].as_array().unwrap().len(), 2);
        Ok(())
    }

    #[tokio::test]
    async fn wrong_account_or_missing_access_keeps_the_old_file() -> Result<()> {
        for (email, scope, expected) in [
            ("other@example.com", GMAIL_SCOPES, "different account"),
            ("reader@example.com", "openid", "unchecked"),
        ] {
            let (result, _, file) = sign_in(email, scope).await?;
            assert!(result.unwrap_err().to_string().contains(expected));
            assert_eq!(file["refresh_token"], "old");
        }
        Ok(())
    }
}
