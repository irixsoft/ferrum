use crate::{acme, secret};
use reqwest::header::LOCATION;
use reqwest::{StatusCode, Url};
use std::net::SocketAddr;
use std::path::Path;
use std::time::Duration;

const MAX_REDIRECTS: usize = 10;
const TIMEOUT: Duration = Duration::from_secs(10);

/// Where the HTTP check for a name connects: the name's public address, a fixed one, or nowhere.
#[derive(Debug, Clone)]
pub enum Reach {
    Public,
    At(SocketAddr),
    Off,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Miss {
    NotChecked,
    Answered(StatusCode),
    Elsewhere,
    Unreachable(String),
    RedirectedToHttps(String),
}

impl Miss {
    /// The DNS sentence, followed by why the name did not reach here through a proxy either.
    pub fn describe(&self, dns: String, host: &str, has_certificate: bool) -> String {
        match self.explain(host, has_certificate) {
            Some(why) => {
                format!("{dns} It did not reach this server through a proxy either: {why}.")
            }
            None => dns,
        }
    }

    fn explain(&self, host: &str, has_certificate: bool) -> Option<String> {
        let url = format!("http://{host}/.well-known/acme-challenge/");
        Some(match self {
            Miss::NotChecked => return None,
            Miss::Answered(status) => format!("{url} answered {}", status.as_u16()),
            Miss::Elsewhere => format!("{url} was answered by another server"),
            Miss::Unreachable(reason) => format!("{url} could not be reached: {reason}"),
            Miss::RedirectedToHttps(_) if !has_certificate => format!(
                "the proxy redirected it to HTTPS, which this server cannot answer before it has a certificate for {host}. Let /.well-known/acme-challenge/ through over plain HTTP, or prove {host} through a DNS provider"
            ),
            Miss::RedirectedToHttps(reason) => {
                format!("{url} {reason} after a redirect to HTTPS")
            }
        })
    }
}

impl Reach {
    /// Whether `host` serves a file this server just wrote to `webroot`, following redirects the
    /// way Let's Encrypt does, so a name behind a proxy counts as reaching here.
    pub async fn check(&self, host: &str, webroot: &Path) -> Result<(), Miss> {
        if matches!(self, Reach::Off) {
            return Err(Miss::NotChecked);
        }
        let token = secret::generate();
        let path = acme::write_challenge(webroot, &token, &token)
            .map_err(|e| Miss::Unreachable(format!("the check file could not be written: {e}")))?;
        let found = self.fetch(host, &token).await;
        let _ = std::fs::remove_file(path);
        found
    }

    async fn fetch(&self, host: &str, token: &str) -> Result<(), Miss> {
        let client = self.client(host);
        let mut url = Url::parse(&format!("http://{host}/.well-known/acme-challenge/{token}"))
            .map_err(|e| Miss::Unreachable(e.to_string()))?;
        let mut https = false;
        let miss = |https: bool, reason: String| {
            if https {
                Miss::RedirectedToHttps(reason)
            } else {
                Miss::Unreachable(reason)
            }
        };
        for _ in 0..=MAX_REDIRECTS {
            let res = client
                .get(url.clone())
                .send()
                .await
                .map_err(|e| miss(https, failure(&e)))?;
            let status = res.status();
            if status.is_redirection() {
                let next = res
                    .headers()
                    .get(LOCATION)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|l| url.join(l).ok())
                    .filter(followed)
                    .ok_or(Miss::Answered(status))?;
                https |= next.scheme() == "https";
                url = next;
                continue;
            }
            if !status.is_success() {
                return Err(if https {
                    Miss::RedirectedToHttps(format!("answered {}", status.as_u16()))
                } else {
                    Miss::Answered(status)
                });
            }
            let body = res.text().await.map_err(|e| miss(https, failure(&e)))?;
            return if body.trim() == token {
                Ok(())
            } else {
                Err(Miss::Elsewhere)
            };
        }
        Err(Miss::Unreachable(format!(
            "it redirected more than {MAX_REDIRECTS} times"
        )))
    }

    fn client(&self, host: &str) -> reqwest::Client {
        crate::http::ensure_tls();
        let builder = reqwest::Client::builder()
            .user_agent(concat!("ferrum/", env!("CARGO_PKG_VERSION")))
            .redirect(reqwest::redirect::Policy::none())
            .tls_danger_accept_invalid_certs(true)
            .timeout(TIMEOUT);
        let builder = match self {
            Reach::At(addr) => builder.resolve(host, *addr),
            _ => builder,
        };
        builder
            .build()
            .expect("a reqwest client with no custom roots always builds")
    }
}

/// Let's Encrypt only follows redirects to http or https on ports 80 and 443.
fn followed(url: &Url) -> bool {
    matches!(url.scheme(), "http" | "https")
        && matches!(url.port_or_known_default(), Some(80 | 443))
}

fn failure(e: &reqwest::Error) -> String {
    if e.is_timeout() {
        "it timed out".into()
    } else if e.is_connect() {
        "the connection failed".into()
    } else {
        "the request failed".into()
    }
}
