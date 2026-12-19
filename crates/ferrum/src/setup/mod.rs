pub mod prompt;

use anyhow::{Context, bail};
use ferrum_core::acme::{self, Directory, Issuer};
use ferrum_core::dns::{self, Verdict};
use ferrum_core::reach::Reach;
use ferrum_core::setup::{self, Stage};
use ferrum_core::state::State;
use ferrum_core::{ACME_WEBROOT, FERRUM_UNIT, enrollment, nginx, security, swap, users};
use ferrum_platform::{KnownRelease, Platform, ServiceAction, Ubuntu};
use std::net::IpAddr;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const POLL_INTERVAL: Duration = Duration::from_secs(10);
const DNS_TIMEOUT_INTERACTIVE: Duration = Duration::from_secs(60 * 60);
const DNS_TIMEOUT_UNATTENDED: Duration = Duration::from_secs(30 * 60);
const HEALTH_TIMEOUT: Duration = Duration::from_secs(60);

pub struct SetupOpts {
    pub data_dir: PathBuf,
    pub non_interactive: bool,
    pub hostname: Option<String>,
    pub email: Option<String>,
    pub create_swap: Option<bool>,
    pub staging: bool,
}

pub async fn run(opts: SetupOpts) -> anyhow::Result<()> {
    let host_info = ferrum_platform::detect().map_err(|e| anyhow::anyhow!("{e}"))?;
    let release = ferrum_platform::known_release(&host_info.codename)
        .expect("detect only accepts known releases");
    require_root()?;

    let platform = Ubuntu;
    let state = State::open(&opts.data_dir).await?;
    let stage = setup::stage(&state).await?;

    println!("\n  Ferrum setup — {}\n", host_info.pretty_name);

    let hostname = resolve_hostname(&state, &opts).await?;
    let email = resolve_email(&state, &opts).await?;
    remember_tunnel_user(&state).await?;
    let swap_mb = decide_swap(&platform, &opts)?;
    setup::advance(&state, Stage::HostnameSet).await?;

    let public_ip = dns::public_ip()
        .await
        .context("determining this server's public IP address")?;

    println!("\n  Add this DNS record:\n");
    println!("      {hostname}    A    {public_ip}\n");
    println!("  Ferrum will install the platform while you do.\n");

    let already_installed = stage >= Stage::PlatformInstalled;
    let install = tokio::task::spawn_blocking(move || {
        install_platform(&Ubuntu, release, swap_mb, already_installed)
    });

    let timeout = if opts.non_interactive {
        DNS_TIMEOUT_UNATTENDED
    } else {
        DNS_TIMEOUT_INTERACTIVE
    };

    let (installed, resolved) = tokio::join!(install, wait_for_dns(&hostname, public_ip, timeout));

    installed.context("the platform install task failed")??;
    if !already_installed {
        setup::advance(&state, Stage::PlatformInstalled).await?;
        println!("  Platform installed.");
    }
    resolved?;

    let cert_dir = acme::cert_dir(&hostname);
    if stage < Stage::CertIssued || !cert_dir.join("fullchain.pem").exists() {
        println!("  Requesting a certificate for {hostname}…");
        let directory = if opts.staging {
            Directory::Staging
        } else {
            Directory::LetsEncrypt
        };
        acme::set_directory(&state, opts.staging).await?;
        let cert = async {
            let issuer = Issuer::new(&state, directory, &email).await?;
            issuer.issue(&hostname, &cert_dir).await
        }
        .await
        .with_context(|| format!("requesting a certificate for {hostname}"))?;
        setup::advance(&state, Stage::CertIssued).await?;
        println!(
            "  Certificate issued, valid until {}.",
            cert.not_after.date()
        );
    } else {
        println!("  Certificate already issued; keeping it.");
    }

    let vhost = nginx::render_panel_vhost(&hostname, &cert_dir);
    nginx::write_and_reload(&platform, &nginx::panel_conf_path(), &vhost)?;

    platform.service(ServiceAction::EnableNow, FERRUM_UNIT)?;
    wait_for_health().await?;
    setup::advance(&state, Stage::Complete).await?;

    println!("\n  Ferrum is running at https://{hostname}\n");

    if users::count(&state).await? == 0 {
        let user = users::create(&state, &email).await?;
        let token = enrollment::issue(&state, &user.id).await?;
        println!("  Create your passkey:\n");
        println!("      {}\n", enrollment::url(&hostname, &token));
        println!(
            "  This link is single-use and expires in {} minutes.",
            enrollment::TTL_MINUTES
        );
        println!("  Run `ferrum passkey enroll` for a new one.\n");
    }

    Ok(())
}

/// A host that persists its own iptables rules keeps 80 and 443 shut, and HTTP-01 needs them.
fn install_platform(
    platform: &dyn Platform,
    release: &'static KnownRelease,
    swap_mb: Option<u64>,
    already_installed: bool,
) -> anyhow::Result<()> {
    if let Some(mb) = swap_mb {
        swap::create(platform, mb)?;
    }
    if !already_installed {
        nginx::install(platform, release)?;
    }
    let opened = security::persisted::ensure_open(platform, &[80, 443])?;
    match (opened.v4, opened.v6) {
        (true, true) => {
            println!("  Opened 80 and 443 in this host's own iptables rules, IPv4 and IPv6.")
        }
        (true, false) => println!("  Opened 80 and 443 in this host's own iptables rules."),
        (false, true) => println!("  Opened 80 and 443 in this host's own ip6tables rules."),
        (false, false) => {}
    }
    Ok(())
}

fn require_root() -> anyhow::Result<()> {
    let uid = std::fs::metadata("/proc/self")
        .context("reading /proc/self to determine the current user")?
        .uid();
    if uid != 0 {
        bail!(
            "Setup configures nginx, systemd and swap, so it must run as root. Try: sudo ferrum setup"
        );
    }
    Ok(())
}

async fn resolve_hostname(state: &State, opts: &SetupOpts) -> anyhow::Result<String> {
    if let Some(existing) = setup::hostname(state).await? {
        println!("  Panel hostname: {existing}");
        return Ok(existing);
    }
    let supplied = opts
        .hostname
        .clone()
        .or_else(|| std::env::var("FERRUM_HOSTNAME").ok());

    let hostname = match supplied {
        Some(v) => prompt::validate_hostname(&v).map_err(|e| anyhow::anyhow!("{e}"))?,
        None if opts.non_interactive => {
            bail!("--non-interactive requires --hostname (or FERRUM_HOSTNAME)")
        }
        None => {
            prompt::require_terminal()?;
            prompt::ask(
                "Panel hostname?",
                "e.g. panel.example.com",
                prompt::validate_hostname,
            )?
        }
    };
    setup::set_hostname(state, &hostname).await?;
    Ok(hostname)
}

async fn remember_tunnel_user(state: &State) -> anyhow::Result<()> {
    if setup::tunnel_user(state).await?.is_some() {
        return Ok(());
    }
    match std::env::var("SUDO_USER") {
        Ok(user) if setup::valid_tunnel_user(&user) => setup::set_tunnel_user(state, &user).await,
        _ => Ok(()),
    }
}

async fn resolve_email(state: &State, opts: &SetupOpts) -> anyhow::Result<String> {
    if let Some(existing) = setup::email(state).await? {
        return Ok(existing);
    }
    let supplied = opts
        .email
        .clone()
        .or_else(|| std::env::var("FERRUM_ACME_EMAIL").ok());

    let email = match supplied {
        Some(v) => prompt::validate_email(&v).map_err(|e| anyhow::anyhow!("{e}"))?,
        None if opts.non_interactive => {
            bail!("--non-interactive requires --email (or FERRUM_ACME_EMAIL)")
        }
        None => {
            prompt::require_terminal()?;
            prompt::ask(
                "Email for certificate notices?",
                "e.g. you@example.com",
                prompt::validate_email,
            )?
        }
    };
    setup::set_email(state, &email).await?;
    Ok(email)
}

fn decide_swap(platform: &dyn Platform, opts: &SetupOpts) -> anyhow::Result<Option<u64>> {
    if !swap::needs_swap(platform)? {
        return Ok(None);
    }
    let size = swap::recommended_mb(platform.total_memory_kb()?);

    let wanted = match opts.create_swap.or_else(env_flag) {
        Some(v) => v,
        None if opts.non_interactive => true,
        None => {
            println!(
                "\n  This server has no swap. Builds routinely peak above available RAM, and\n  without swap the kernel kills them outright."
            );
            prompt::require_terminal()?;
            prompt::confirm(&format!("Create a {size} MB swapfile?"), true)?
        }
    };
    Ok(wanted.then_some(size))
}

fn env_flag() -> Option<bool> {
    match std::env::var("FERRUM_CREATE_SWAP")
        .ok()?
        .to_lowercase()
        .as_str()
    {
        "1" | "true" | "yes" => Some(true),
        "0" | "false" | "no" => Some(false),
        _ => None,
    }
}

async fn wait_for_dns(host: &str, expected: IpAddr, timeout: Duration) -> anyhow::Result<()> {
    let deadline = Instant::now() + timeout;
    let mut last = String::new();

    loop {
        match dns::verify(host, expected).await {
            Ok(Verdict::Match) => {
                println!("  {host} now points at {expected}.");
                return Ok(());
            }
            Ok(verdict @ Verdict::Mismatch { .. }) => {
                let message = match Reach::Public.check(host, Path::new(ACME_WEBROOT)).await {
                    Ok(()) => {
                        println!("  {host} reaches this server through a proxy.");
                        return Ok(());
                    }
                    Err(miss) => miss.describe(dns::describe(&verdict, host), host, false),
                };
                if message != last {
                    println!("  {message}");
                    last = message;
                }
            }
            Ok(verdict) => {
                let message = dns::describe(&verdict, host);
                if message != last {
                    println!("  {message}");
                    last = message;
                }
            }
            Err(e) => {
                let message = e.to_string();
                if message != last {
                    println!("  {message}");
                    last = message;
                }
            }
        }
        if Instant::now() >= deadline {
            bail!("{host} did not point at {expected} in time. {last}");
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

async fn wait_for_health() -> anyhow::Result<()> {
    let client = ferrum_core::http::daemon_client();
    let deadline = Instant::now() + HEALTH_TIMEOUT;

    loop {
        if let Ok(res) = client
            .get("http://ferrum/api/health")
            .timeout(Duration::from_secs(2))
            .send()
            .await
            && res.status().is_success()
        {
            return Ok(());
        }
        if Instant::now() >= deadline {
            bail!("The Ferrum service did not become healthy. Check: journalctl -u {FERRUM_UNIT}");
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ferrum_platform::FakePlatform;
    use ferrum_platform::ubuntu::{RULES_V4, RULES_V6};
    use std::path::Path;

    #[test]
    fn the_install_opens_a_persisted_ruleset_after_nginx_and_only_when_there_is_one() {
        let p = FakePlatform::new();
        let noble = ferrum_platform::known_release("noble").unwrap();
        install_platform(&p, noble, None, false).unwrap();
        assert!(p.calls_matching("install_packages nginx").len() == 1);
        assert!(p.calls_matching("iptables_").is_empty());
        assert!(p.calls_matching("ip6tables_").is_empty());

        let own = "*filter\n-A INPUT -p tcp --dport 22 -j ACCEPT\n-A INPUT -j REJECT\nCOMMIT\n";
        p.write_file(Path::new(RULES_V4), own, 0o644).unwrap();
        p.write_file(Path::new(RULES_V6), own, 0o644).unwrap();
        install_platform(&p, noble, None, true).unwrap();
        let calls = p.calls();
        assert_eq!(
            calls
                .iter()
                .filter(|c| c.starts_with("install_packages nginx"))
                .count(),
            1
        );
        assert_eq!(p.calls_matching("iptables_restore").len(), 1);
        assert_eq!(p.calls_matching("ip6tables_restore").len(), 1);
        for path in [RULES_V4, RULES_V6] {
            assert!(
                p.written(path)
                    .unwrap()
                    .contains("--dports 80,443 -j ACCEPT\n-A INPUT -j REJECT")
            );
        }
        assert!(
            p.calls_matching("service disable").is_empty(),
            "setup leaves the unit alone"
        );
    }
}
