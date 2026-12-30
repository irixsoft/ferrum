#![allow(dead_code)]

pub mod downloads;
pub mod github_stub;

pub use downloads::StubDownloads;
pub use github_stub::StubGithub;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ferrum::server::Deps;
use ferrum_core::acme::Directory;
use ferrum_core::dns::Lookup;
use ferrum_core::github::Api;
use ferrum_core::release::{Gate, HostRelease};
use ferrum_core::runtime::toolchain::Store;
use ferrum_core::runtime::{Mirrors, RuntimeKind};
use ferrum_core::state::State;
use ferrum_core::{enrollment, setup, users};
use ferrum_platform::FakePlatform;
use serde_json::Value;
use std::sync::{Arc, LazyLock};
use tower::ServiceExt;
use webauthn_authenticator_rs::AuthenticatorBackend;
use webauthn_authenticator_rs::softpasskey::SoftPasskey;
use webauthn_rs::prelude::Url;
use webauthn_rs_proto::{
    AllowCredentials, PublicKeyCredential, PublicKeyCredentialCreationOptions,
    PublicKeyCredentialRequestOptions, RegisterPublicKeyCredential,
};

pub const HOSTNAME: &str = "panel.example.com";
pub const USER_AGENT: &str = "ferrum-tests";
pub const PUBLIC_IP: &str = "203.0.113.9";
const TIMEOUT_MS: u32 = 60_000;

pub struct Harness {
    pub app: Router,
    pub db: State,
    /// The very instance the routes use, so a test sees the same token cache they do.
    pub github_api: Api,
    pub platform: Arc<FakePlatform>,
    pub toolchains: Store,
    dir: tempfile::TempDir,
}

pub struct Res {
    pub status: StatusCode,
    pub json: Value,
    pub text: String,
    pub headers: axum::http::HeaderMap,
    pub set_cookie: Vec<String>,
}

impl Res {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(|v| v.to_str().ok())
    }

    pub fn session_cookie(&self) -> Option<String> {
        self.set_cookie
            .iter()
            .find_map(|c| c.strip_prefix("ferrum_session="))
            .map(|rest| rest.split(';').next().unwrap_or_default().to_string())
            .filter(|v| !v.is_empty())
    }
}

/// Nothing listens here, so a test that reaches for github.com fails at once instead of
/// silently making a real request.
pub const NO_GITHUB: &str = "http://127.0.0.1:1";

pub async fn harness() -> Harness {
    harness_with_github(NO_GITHUB).await
}

pub async fn harness_with_github(base: &str) -> Harness {
    let h = harness_without_hostname(base).await;
    setup::set_hostname(&h.db, HOSTNAME).await.unwrap();
    h
}

pub async fn harness_without_hostname(base: &str) -> Harness {
    harness_with_deps(base, NO_GITHUB).await
}

pub fn noble_gate() -> Gate {
    Gate::new(HostRelease::from_known(
        ferrum_platform::known_release("noble").expect("noble is in the known table"),
    ))
}

/// `downloads` stands in for nodejs.org: the release index and the tarballs both come from it.
/// DNS answers are pinned and the ACME directory is unreachable, so no test leaves the machine.
pub async fn harness_with_deps(github_base: &str, downloads: &str) -> Harness {
    harness_with_gate(github_base, downloads, noble_gate()).await
}

pub async fn harness_with_gate(github_base: &str, downloads: &str, gate: Gate) -> Harness {
    let dir = tempfile::tempdir().unwrap();
    let db = State::open(dir.path()).await.unwrap();
    let github_api = Api::at(github_base);
    let platform = Arc::new(FakePlatform::new());
    let toolchains = Store::at(dir.path().join("runtimes"));
    let deps = Deps {
        github: github_api.clone(),
        platform: platform.clone(),
        toolchains: toolchains.clone(),
        mirrors: Mirrors {
            node_dist: downloads.to_string(),
            bun_releases: downloads.to_string(),
            dotnet_script: format!("{downloads}/dotnet-install.sh"),
            corepack: format!("{downloads}/corepack.tgz"),
        },
        gate,
        directory: Directory::Custom {
            url: format!("{NO_GITHUB}/acme"),
            root_pem: None,
        },
        lookup: Lookup::Fixed(vec![(
            "resolved.example.com".into(),
            vec![PUBLIC_IP.parse().unwrap()],
        )]),
        public_ip: Some(PUBLIC_IP.parse().unwrap()),
        hostname: Some(HOSTNAME.into()),
        update_key: RELEASE_KEY.verifying_key(),
        binary: dir.path().join("bin").join("ferrum"),
    };
    Harness {
        app: ferrum::server::app_with(db.clone(), deps),
        db,
        github_api,
        platform,
        toolchains,
        dir,
    }
}

/// Signs the stub releases; generated once per test binary so no private key is committed.
pub static RELEASE_KEY: LazyLock<ed25519_dalek::SigningKey> = LazyLock::new(|| {
    let mut seed = [0u8; 32];
    rand::fill(&mut seed);
    ed25519_dalek::SigningKey::from_bytes(&seed)
});

pub async fn signed_in_with_downloads() -> (Harness, String, StubDownloads) {
    let downloads = StubDownloads::start().await;
    let h = harness_with_deps(NO_GITHUB, &downloads.base).await;
    setup::set_hostname(&h.db, HOSTNAME).await.unwrap();
    let link = h.enrollment("Saeed").await;
    let mut key = soft_passkey();
    let cookie = h.register(&mut key, &link).await.session_cookie().unwrap();
    (h, cookie, downloads)
}

pub fn new_app_json(slug: &str) -> String {
    serde_json::json!({
        "slug": slug,
        "name": slug,
        "repository": "irixsoft/ledger",
        "git_ref": "main",
        "runtime": "node",
        "toolchain": "node",
        "runtime_version": "22.11.0",
        "commands": { "install": "bun install --frozen-lockfile", "build": "bun run build" },
        "processes": [{ "name": "web", "start": "bun run start" }],
        "routes": [{ "path": "/", "process": "web" }],
        "domains": [format!("{slug}.example.com")],
    })
    .to_string()
}

/// A folder app needs no unit and no health check, so its deploy ends at the swap.
pub fn static_app_json(slug: &str) -> String {
    serde_json::json!({
        "slug": slug,
        "name": slug,
        "repository": "irixsoft/ledger",
        "git_ref": "main",
        "runtime": "node",
        "toolchain": "node",
        "runtime_version": "22.11.0",
        "commands": { "install": "bun install --frozen-lockfile", "build": "bun run build" },
        "processes": [{ "name": "web", "static_dir": "dist", "port": false }],
        "routes": [{ "path": "/", "process": "web" }],
        "domains": [format!("{slug}.example.com")],
    })
    .to_string()
}

pub fn soft_passkey() -> SoftPasskey {
    SoftPasskey::new(true)
}

/// A real listener inside the allocator's range answering one status on every path.
pub struct StubHealth {
    pub port: u16,
    hits: Arc<std::sync::atomic::AtomicUsize>,
}

impl StubHealth {
    pub async fn start(status: u16) -> Self {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = loop {
            let port = 20000 + (rand_port() % 9999);
            if let Ok(l) = tokio::net::TcpListener::bind(("127.0.0.1", port)).await {
                break l;
            }
        };
        let port = listener.local_addr().unwrap().port();
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = hits.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let mut buf = [0u8; 1024];
                let _ = socket.read(&mut buf).await;
                let reply = format!(
                    "HTTP/1.1 {status} X\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = socket.write_all(reply.as_bytes()).await;
            }
        });
        Self { port, hits }
    }

    pub fn hits(&self) -> usize {
        self.hits.load(std::sync::atomic::Ordering::SeqCst)
    }
}

fn rand_port() -> u16 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .subsec_nanos();
    (nanos % 10_000) as u16
}

pub async fn signed_in() -> (Harness, String) {
    let h = harness().await;
    let link = h.enrollment("Saeed").await;
    let mut key = soft_passkey();
    let cookie = h.register(&mut key, &link).await.session_cookie().unwrap();
    (h, cookie)
}

pub const WEBHOOK_SECRET: &str = "whsec_test";
pub const ORG_WEBHOOK_SECRET: &str = "whsec_acme";

#[derive(sqlx::FromRow, Debug)]
pub struct Delivery {
    pub id: String,
    pub event: String,
    pub repository: String,
    pub git_ref: Option<String>,
    pub commit_sha: Option<String>,
}

pub fn push_payload(repository: &str, git_ref: &str, commit_sha: &str) -> Vec<u8> {
    let id = github_stub::repo_id(repository);
    push_payload_from(id, repository, git_ref, commit_sha)
}

pub fn push_payload_from(id: i64, repository: &str, git_ref: &str, commit_sha: &str) -> Vec<u8> {
    serde_json::json!({
        "ref": git_ref,
        "after": commit_sha,
        "repository": { "id": id, "full_name": repository },
    })
    .to_string()
    .into_bytes()
}

pub fn release_payload(repository: &str, tag: &str) -> Vec<u8> {
    serde_json::json!({
        "release": { "tag_name": tag },
        "repository": { "full_name": repository },
    })
    .to_string()
    .into_bytes()
}

pub async fn connected_to_stub() -> (Harness, StubGithub) {
    let github = StubGithub::start().await;
    let h = harness_with_github(&github.base).await;
    h.connect_github().await;
    (h, github)
}

pub async fn signed_in_and_connected() -> (Harness, String, StubGithub) {
    let github = StubGithub::start().await;
    let h = harness_with_github(&github.base).await;
    let link = h.enrollment("Saeed").await;
    let mut key = soft_passkey();
    let cookie = h.register(&mut key, &link).await.session_cookie().unwrap();
    h.connect_github().await;
    (h, cookie, github)
}

/// `SoftPasskey` refuses `requireResidentKey`, and never returns a `userHandle`, so it cannot
/// act as a discoverable authenticator. These two adjustments stand in for the platform
/// authenticator a real user has. Everything the server does — the challenge it sends, the
/// signature it verifies, the identity it derives from the handle — is exercised unchanged.
/// That the server *asks* for a discoverable credential is asserted separately, in the unit
/// tests for `auth::webauthn`.
fn relax_for_soft_authenticator(options: &mut PublicKeyCredentialCreationOptions) {
    if let Some(selection) = options.authenticator_selection.as_mut() {
        selection.require_resident_key = false;
        selection.resident_key = None;
    }
}

impl Harness {
    pub fn origin(&self) -> Url {
        Url::parse(&format!("https://{HOSTNAME}")).unwrap()
    }

    pub async fn enrollment(&self, name: &str) -> String {
        let user = users::create(&self.db, name).await.unwrap();
        enrollment::issue(&self.db, &user.id).await.unwrap()
    }

    pub async fn send(&self, mut req: Request<Body>) -> Res {
        req.headers_mut()
            .entry(header::USER_AGENT)
            .or_insert(USER_AGENT.parse().unwrap());
        req.headers_mut()
            .entry(header::ORIGIN)
            .or_insert(format!("https://{HOSTNAME}").parse().unwrap());
        let res = self.app.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let headers = res.headers().clone();
        let set_cookie = headers
            .get_all(header::SET_COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .map(str::to_string)
            .collect();

        let bytes = axum::body::to_bytes(res.into_body(), 4 * 1024 * 1024)
            .await
            .unwrap();
        let json = serde_json::from_slice(&bytes).unwrap_or(Value::Null);

        Res {
            status,
            json,
            text: String::from_utf8_lossy(&bytes).into_owned(),
            headers,
            set_cookie,
        }
    }

    pub async fn get(&self, uri: &str) -> Res {
        self.send(Request::builder().uri(uri).body(Body::empty()).unwrap())
            .await
    }

    pub async fn get_with_cookie(&self, uri: &str, cookie: &str) -> Res {
        self.send(
            Request::builder()
                .uri(uri)
                .header(header::COOKIE, format!("ferrum_session={cookie}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
    }

    /// Records a toolchain as installed and puts its binary where `ensure` looks, so app
    /// creation can proceed without a download.
    pub async fn pretend_toolchain(&self, kind: RuntimeKind, version: &str) {
        let dir = self.toolchains.dir(kind, version);
        let binary = match kind {
            RuntimeKind::Node => "bin/node",
            RuntimeKind::Bun => "bun",
            RuntimeKind::Dotnet => "dotnet",
        };
        std::fs::create_dir_all(dir.join(binary).parent().unwrap()).unwrap();
        std::fs::write(dir.join(binary), "#!").unwrap();
        if kind == RuntimeKind::Bun {
            let _ = std::os::unix::fs::symlink("bun", dir.join("node"));
            let _ = std::os::unix::fs::symlink("bun", dir.join("bunx"));
        }
        sqlx::query("INSERT OR IGNORE INTO toolchains (kind, version, path, size_bytes) VALUES (?, ?, ?, 2)")
            .bind(kind.as_str())
            .bind(version)
            .bind(dir.to_string_lossy().to_string())
            .execute(&self.db.pool)
            .await
            .unwrap();
    }

    /// A signed-in harness with a Node toolchain and a provisioned app called `slug`.
    pub async fn create_app(&self, slug: &str, cookie: &str) {
        self.create_app_from(&new_app_json(slug), cookie).await;
    }

    pub async fn create_app_from(&self, json: &str, cookie: &str) -> Value {
        self.pretend_toolchain(RuntimeKind::Node, "22.11.0").await;
        let res = self.post_with_cookie("/api/apps", json, cookie).await;
        assert_eq!(res.status, StatusCode::CREATED, "{}", res.json);
        res.json
    }

    /// The allocator hands out 20000 first, which is never where a test's listener is.
    pub async fn force_port(&self, slug: &str, port: u16) {
        sqlx::query(
            "UPDATE app_ports SET port = ? WHERE name = 'web' AND app_id = (SELECT id FROM apps WHERE slug = ?)",
        )
        .bind(port as i64)
        .bind(slug)
        .execute(&self.db.pool)
        .await
        .unwrap();
    }

    pub fn data_dir(&self) -> &std::path::Path {
        self.dir.path()
    }

    pub fn env_file(&self, slug: &str) -> String {
        self.platform
            .written(&format!("/var/lib/ferrum/apps/{slug}/env"))
            .expect("the env file was written")
    }

    /// Polls a deploy until it has an outcome.
    pub async fn wait_for_deploy(&self, id: &str, cookie: &str) -> Value {
        for _ in 0..600 {
            let res = self
                .get_with_cookie(&format!("/api/deploys/{id}"), cookie)
                .await;
            assert_eq!(res.status, StatusCode::OK, "{}", res.json);
            if !res.json["outcome"].is_null() {
                return res.json;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        panic!("deploy {id} never finished");
    }

    /// The SSE body as text, read to its end.
    pub async fn stream_with_cookie(&self, uri: &str, cookie: &str) -> Res {
        self.send(
            Request::builder()
                .uri(uri)
                .header(header::ACCEPT, "text/event-stream")
                .header(header::COOKIE, format!("ferrum_session={cookie}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
    }

    pub async fn machine_token(&self, read_only: bool) -> String {
        ferrum_core::tokens::mint(&self.db, "agent", read_only)
            .await
            .unwrap()
            .secret
    }

    pub async fn connect_github(&self) -> ferrum_core::github::Connection {
        ferrum_core::github::save(
            &self.db,
            ferrum_core::github::NewConnection {
                app_id: 12345,
                app_slug: "ferrum-panel-example".into(),
                app_name: "ferrum-panel-example".into(),
                account: "irixsoft".into(),
                account_type: ferrum_core::github::AccountType::User,
                private_key: github_stub::TEST_KEY.clone(),
                webhook_secret: WEBHOOK_SECRET.into(),
                client_id: "Iv1.abc".into(),
                client_secret: "cs_abc".into(),
            },
        )
        .await
        .unwrap()
    }

    /// A second, organisation-owned App next to the personal one.
    pub async fn connect_org_github(&self) -> ferrum_core::github::Connection {
        ferrum_core::github::save(
            &self.db,
            ferrum_core::github::NewConnection {
                app_id: github_stub::ORG_APP_ID,
                app_slug: "ferrum-acme-panel-example".into(),
                app_name: "ferrum-acme-panel-example".into(),
                account: "acme".into(),
                account_type: ferrum_core::github::AccountType::Organization,
                private_key: github_stub::TEST_KEY.clone(),
                webhook_secret: ORG_WEBHOOK_SECRET.into(),
                client_id: "Iv1.def".into(),
                client_secret: "cs_def".into(),
            },
        )
        .await
        .unwrap()
    }

    pub async fn connect_state(&self, cookie: &str) -> String {
        self.post_with_cookie("/api/github/connect", "", cookie)
            .await
            .json["state"]
            .as_str()
            .expect("connect returns a state")
            .to_string()
    }

    pub async fn webhook(&self, event: &str, delivery: &str, signature: &str, body: &[u8]) -> Res {
        let mut req = Request::builder()
            .method("POST")
            .uri("/api/github/webhook")
            .header(header::CONTENT_TYPE, "application/json")
            .header("x-github-event", event)
            .header("x-github-delivery", delivery);
        if !signature.is_empty() {
            req = req.header("x-hub-signature-256", signature);
        }
        self.send(req.body(Body::from(body.to_vec())).unwrap())
            .await
    }

    pub async fn deliveries(&self) -> Vec<Delivery> {
        sqlx::query_as(
            "SELECT id, event, repository, git_ref, commit_sha FROM github_deliveries
             ORDER BY received_at, id",
        )
        .fetch_all(&self.db.pool)
        .await
        .unwrap()
    }

    pub async fn post_with_bearer(&self, uri: &str, body: &str, token: &str) -> Res {
        self.send(
            Request::builder()
                .method("POST")
                .uri(uri)
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
    }

    pub async fn post_bytes_with_cookie(&self, uri: &str, body: &[u8], cookie: &str) -> Res {
        self.send(
            Request::builder()
                .method("POST")
                .uri(uri)
                .header(header::CONTENT_TYPE, "application/octet-stream")
                .header(header::COOKIE, format!("ferrum_session={cookie}"))
                .body(Body::from(body.to_vec()))
                .unwrap(),
        )
        .await
    }

    pub async fn delete_with_bearer(&self, uri: &str, token: &str) -> Res {
        self.send(
            Request::builder()
                .method("DELETE")
                .uri(uri)
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
    }

    pub async fn get_with_bearer(&self, uri: &str, token: &str) -> Res {
        self.send(
            Request::builder()
                .uri(uri)
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
    }

    pub async fn post(&self, uri: &str, body: &str) -> Res {
        self.send(
            Request::builder()
                .method("POST")
                .uri(uri)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
    }

    pub async fn post_with_cookie(&self, uri: &str, body: &str, cookie: &str) -> Res {
        self.send(
            Request::builder()
                .method("POST")
                .uri(uri)
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::COOKIE, format!("ferrum_session={cookie}"))
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
    }

    pub async fn put_with_cookie(&self, uri: &str, body: &str, cookie: &str) -> Res {
        self.json_with_cookie("PUT", uri, body, cookie).await
    }

    pub async fn patch_with_cookie(&self, uri: &str, body: &str, cookie: &str) -> Res {
        self.json_with_cookie("PATCH", uri, body, cookie).await
    }

    pub async fn delete_json_with_cookie(&self, uri: &str, body: &str, cookie: &str) -> Res {
        self.json_with_cookie("DELETE", uri, body, cookie).await
    }

    async fn json_with_cookie(&self, method: &str, uri: &str, body: &str, cookie: &str) -> Res {
        self.send(
            Request::builder()
                .method(method)
                .uri(uri)
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::COOKIE, format!("ferrum_session={cookie}"))
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
    }

    pub async fn delete_with_cookie(&self, uri: &str, cookie: &str) -> Res {
        self.send(
            Request::builder()
                .method("DELETE")
                .uri(uri)
                .header(header::COOKIE, format!("ferrum_session={cookie}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
    }

    pub async fn try_register_begin(
        &self,
        link: &str,
    ) -> Result<Begun<PublicKeyCredentialCreationOptions>, Box<Res>> {
        let res = self
            .post(
                "/api/auth/register/begin",
                &format!(r#"{{"enrollment":"{link}"}}"#),
            )
            .await;
        if res.status != StatusCode::OK {
            return Err(Box::new(res));
        }

        let mut options: PublicKeyCredentialCreationOptions =
            serde_json::from_value(res.json["publicKey"].clone()).unwrap();
        relax_for_soft_authenticator(&mut options);

        Ok(Begun {
            id: res.json["id"].as_str().unwrap().to_string(),
            options,
        })
    }

    pub async fn register_begin(&self, link: &str) -> Begun<PublicKeyCredentialCreationOptions> {
        self.try_register_begin(link)
            .await
            .unwrap_or_else(|res| panic!("register/begin refused: {} {}", res.status, res.json))
    }

    pub async fn register(&self, key: &mut SoftPasskey, link: &str) -> Res {
        let begun = match self.try_register_begin(link).await {
            Ok(begun) => begun,
            Err(res) => return *res,
        };
        let credential = key
            .register(&self.origin(), &begun)
            .expect("the soft passkey creates a credential");
        let body = serde_json::json!({
            "id": begun.id,
            "enrollment": link,
            "credential": credential,
        });
        self.post("/api/auth/register/finish", &body.to_string())
            .await
    }

    /// Stands in for the browser: the server sends an empty `allowCredentials`, and a real
    /// platform authenticator answers it from its own resident credentials, returning the
    /// `userHandle`. Neither soft authenticator in `webauthn-authenticator-rs` is discoverable,
    /// so the discovery step is performed here while the assertion itself is really signed.
    pub async fn assertion(&self, key: &mut SoftPasskey) -> Assertion {
        let res = self.post("/api/auth/login/begin", "{}").await;
        assert_eq!(res.status, StatusCode::OK, "{}", res.json);

        let mut options: PublicKeyCredentialRequestOptions =
            serde_json::from_value(res.json["publicKey"].clone()).unwrap();
        assert!(
            options.allow_credentials.is_empty(),
            "the server must not name the credential it expects"
        );

        let (user, stored) = self.only_credential().await;
        options.allow_credentials = vec![AllowCredentials {
            type_: "public-key".to_string(),
            id: URL_SAFE_NO_PAD.decode(&stored).unwrap(),
            transports: None,
        }];

        let begun = Begun {
            id: res.json["id"].as_str().unwrap().to_string(),
            options,
        };
        let mut credential = key.authenticate(&self.origin(), &begun);
        credential.response.user_handle = Some(handle_bytes(&user));

        Assertion {
            id: begun.id,
            credential,
        }
    }

    pub async fn login_with(&self, assertion: Assertion) -> Res {
        let body = serde_json::json!({
            "id": assertion.id,
            "credential": assertion.credential,
        });
        self.post("/api/auth/login/finish", &body.to_string()).await
    }

    pub async fn login(&self, key: &mut SoftPasskey) -> Res {
        let assertion = self.assertion(key).await;
        self.login_with(assertion).await
    }

    async fn only_credential(&self) -> (String, String) {
        let rows: Vec<(String, String)> =
            sqlx::query_as("SELECT users.handle, credentials.id FROM credentials JOIN users ON users.id = credentials.user_id")
                .fetch_all(&self.db.pool)
                .await
                .unwrap();
        assert_eq!(
            rows.len(),
            1,
            "this helper assumes a single enrolled passkey"
        );
        rows.into_iter().next().unwrap()
    }
}

pub struct Assertion {
    pub id: String,
    pub credential: PublicKeyCredential,
}

pub fn handle_bytes(handle: &str) -> Vec<u8> {
    uuid::Uuid::parse_str(handle).unwrap().as_bytes().to_vec()
}

pub struct Begun<T> {
    pub id: String,
    pub options: T,
}

pub trait Ceremony {
    fn register(
        &mut self,
        origin: &Url,
        begun: &Begun<PublicKeyCredentialCreationOptions>,
    ) -> Result<RegisterPublicKeyCredential, String>;

    fn authenticate(
        &mut self,
        origin: &Url,
        begun: &Begun<PublicKeyCredentialRequestOptions>,
    ) -> PublicKeyCredential;
}

impl Ceremony for SoftPasskey {
    fn register(
        &mut self,
        origin: &Url,
        begun: &Begun<PublicKeyCredentialCreationOptions>,
    ) -> Result<RegisterPublicKeyCredential, String> {
        self.perform_register(origin.clone(), begun.options.clone(), TIMEOUT_MS)
            .map_err(|e| format!("{e:?}"))
    }

    fn authenticate(
        &mut self,
        origin: &Url,
        begun: &Begun<PublicKeyCredentialRequestOptions>,
    ) -> PublicKeyCredential {
        self.perform_auth(origin.clone(), begun.options.clone(), TIMEOUT_MS)
            .expect("the soft passkey signs the assertion")
    }
}
