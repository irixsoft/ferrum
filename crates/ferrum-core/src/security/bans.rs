use super::{Bans, SecurityError, read_sshd, sshd_or_default};
use crate::state::State;
use ferrum_platform::ubuntu::{
    FAIL2BAN_JAIL_LOCAL, FAIL2BAN_PURGE_LOCAL, FAIL2BAN_UNIT, NGINX_LOG_DIR,
};
use ferrum_platform::{Ban, Platform, PlatformError, ServiceAction};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::Path;
use std::sync::{Mutex, PoisonError};

pub const JAILS: [&str; 4] = [
    "sshd",
    "nginx-http-auth",
    "nginx-botsearch",
    "nginx-limit-req",
];
pub const SETTINGS_KEY: &str = "security.fail2ban";
const ALWAYS_IGNORED: &str = "127.0.0.1/8 ::1";
const ALLOWLIST_KEY: &str = "security.allowlist";
const PURGE_LOCAL: &str = "[Definition]\ndbpurgeage = 1w\n";

/// Serializes jail-file writes so check-and-restore never races another write.
static WRITES: Mutex<()> = Mutex::new(());
static CHANGING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct Failures(u8);

impl Failures {
    pub const MIN: u8 = 1;
    pub const MAX: u8 = 20;

    pub const fn new(value: u8) -> Option<Self> {
        if value >= Self::MIN && value <= Self::MAX {
            Some(Self(value))
        } else {
            None
        }
    }

    pub const fn get(self) -> u8 {
        self.0
    }
}

impl Default for Failures {
    fn default() -> Self {
        Self(3)
    }
}

impl fmt::Display for Failures {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl<'de> Deserialize<'de> for Failures {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = u8::deserialize(deserializer)?;
        Self::new(value).ok_or_else(|| {
            serde::de::Error::custom(format!(
                "failures must be between {} and {}",
                Self::MIN,
                Self::MAX
            ))
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Window {
    #[serde(rename = "5m")]
    FiveMinutes,
    #[serde(rename = "10m")]
    TenMinutes,
    #[serde(rename = "1h")]
    OneHour,
    #[serde(rename = "1d")]
    OneDay,
}

impl Window {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::FiveMinutes => "5m",
            Self::TenMinutes => "10m",
            Self::OneHour => "1h",
            Self::OneDay => "1d",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FirstBan {
    #[serde(rename = "10m")]
    TenMinutes,
    #[serde(rename = "1h")]
    OneHour,
    #[serde(rename = "1d")]
    OneDay,
    #[serde(rename = "1w")]
    OneWeek,
}

impl FirstBan {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::TenMinutes => "10m",
            Self::OneHour => "1h",
            Self::OneDay => "1d",
            Self::OneWeek => "1w",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Settings {
    pub failures: Failures,
    pub window: Window,
    pub first_ban: FirstBan,
    pub repeat_offenders: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            failures: Failures::default(),
            window: Window::TenMinutes,
            first_ban: FirstBan::OneHour,
            repeat_offenders: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Applied {
    pub changed: bool,
}

pub fn jail_local(settings: &Settings, allowlist: &[String], ssh_port: u16) -> String {
    let mut ignore = ALWAYS_IGNORED.to_string();
    for ip in allowlist {
        ignore.push(' ');
        ignore.push_str(ip);
    }
    let mut out = format!(
        "[DEFAULT]\nignoreip = {ignore}\nbantime = {}\nfindtime = {}\nmaxretry = {}\n",
        settings.first_ban.as_str(),
        settings.window.as_str(),
        settings.failures,
    );
    if settings.repeat_offenders {
        out.push_str("bantime.increment = true\nbantime.factor = 1\nbantime.maxtime = 1w\n");
    }
    out.push_str(&format!(
        "\n[sshd]\nenabled = true\nport = {ssh_port}\nbackend = systemd\n"
    ));
    for jail in &JAILS[1..] {
        out.push_str(&format!(
            "\n[{jail}]\nenabled = true\nbackend = auto\nlogpath = {NGINX_LOG_DIR}/*error.log\n"
        ));
    }
    out
}

pub async fn settings(state: &State) -> anyhow::Result<Settings> {
    match state.get_setting(SETTINGS_KEY).await? {
        Some(raw) => Ok(serde_json::from_str(&raw)?),
        None => Ok(Settings::default()),
    }
}

pub async fn allowlist(state: &State) -> anyhow::Result<Vec<String>> {
    Ok(state
        .get_setting(ALLOWLIST_KEY)
        .await?
        .unwrap_or_default()
        .split_whitespace()
        .map(str::to_string)
        .collect())
}

pub fn apply(
    platform: &dyn Platform,
    settings: &Settings,
    allowlist: &[String],
) -> anyhow::Result<Applied> {
    let sshd = sshd_or_default(platform);
    apply_with_port(platform, settings, allowlist, sshd.port)
}

fn apply_with_port(
    platform: &dyn Platform,
    settings: &Settings,
    allowlist: &[String],
    ssh_port: u16,
) -> anyhow::Result<Applied> {
    let _write = WRITES.lock().unwrap_or_else(PoisonError::into_inner);
    let jail_path = Path::new(FAIL2BAN_JAIL_LOCAL);
    let purge_path = Path::new(FAIL2BAN_PURGE_LOCAL);
    let previous_jail = platform.read_file(jail_path)?;
    let previous_purge = platform.read_file(purge_path)?;
    let jail = jail_local(settings, allowlist, ssh_port);
    let jail_changed = previous_jail.as_deref() != Some(jail.as_str());
    let purge_changed = previous_purge.as_deref() != Some(PURGE_LOCAL);
    let changed = jail_changed || purge_changed;
    platform.write_file(jail_path, &jail, 0o644)?;
    if let Err(e) = platform.write_file(purge_path, PURGE_LOCAL, 0o644) {
        if jail_changed {
            let _ = restore_file(platform, jail_path, previous_jail.as_deref());
        }
        return Err(e.into());
    }
    if let Err(e) = platform.fail2ban_check() {
        if jail_changed {
            restore_file(platform, jail_path, previous_jail.as_deref())?;
        }
        if purge_changed {
            restore_file(platform, purge_path, previous_purge.as_deref())?;
        }
        return Err(refused(e).into());
    }
    if changed && platform.service_is_active(FAIL2BAN_UNIT) {
        platform.service(ServiceAction::Reload, FAIL2BAN_UNIT)?;
    }
    Ok(Applied { changed })
}

fn restore_file(
    platform: &dyn Platform,
    path: &Path,
    previous: Option<&str>,
) -> Result<(), PlatformError> {
    match previous {
        Some(old) => platform.write_file(path, old, 0o644),
        None => platform.remove_file(path),
    }
}

fn refused(e: PlatformError) -> SecurityError {
    let said = match &e {
        PlatformError::Command { stderr, .. } => stderr.trim(),
        PlatformError::Io(_) => "",
    };
    SecurityError::Host(if said.is_empty() {
        e.to_string()
    } else {
        said.to_string()
    })
}

fn sshd_jail_port(text: &str) -> Option<u16> {
    let mut in_sshd = false;
    for raw in text.lines() {
        let line = raw.trim();
        if line.starts_with('[') && line.ends_with(']') {
            in_sshd = line == "[sshd]";
            continue;
        }
        if !in_sshd || line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if let Some((key, value)) = line.split_once('=')
            && key.trim() == "port"
        {
            let value = value.split(['#', ';']).next().unwrap_or("").trim();
            return value.parse().ok();
        }
    }
    None
}

pub async fn start(state: &State, platform: &dyn Platform) -> anyhow::Result<()> {
    if !platform.service_is_active(FAIL2BAN_UNIT) {
        return Ok(());
    }
    {
        let _changing = CHANGING.lock().await;
        let current = settings(state).await?;
        let list = allowlist(state).await?;
        match apply(platform, &current, &list) {
            Ok(applied) => {
                if applied.changed {
                    tracing::info!("fail2ban jail file refreshed");
                }
            }
            Err(e) => {
                tracing::warn!(error = %e, "refreshing the fail2ban jail file");
                return Ok(());
            }
        }
    }
    if let Some(sshd) = read_sshd(platform) {
        sync_ssh_port(state, platform, sshd.port).await?;
    }
    Ok(())
}

pub(super) async fn sync_ssh_port(
    state: &State,
    platform: &dyn Platform,
    ssh_port: u16,
) -> anyhow::Result<()> {
    if !platform.service_is_active(FAIL2BAN_UNIT) {
        return Ok(());
    }
    let _changing = CHANGING.lock().await;
    let Some(text) = platform.read_file(Path::new(FAIL2BAN_JAIL_LOCAL))? else {
        return Ok(());
    };
    if sshd_jail_port(&text) == Some(ssh_port) {
        return Ok(());
    }
    let current = settings(state).await?;
    let list = allowlist(state).await?;
    if let Err(e) = apply_with_port(platform, &current, &list, ssh_port) {
        tracing::warn!(error = %e, "updating the fail2ban sshd port");
    }
    Ok(())
}

pub fn install(platform: &dyn Platform) -> anyhow::Result<()> {
    platform.install_packages(&[FAIL2BAN_UNIT])?;
    Ok(())
}

/// Reads the store only now, so settings and entries changed while apt ran are written too.
pub async fn turn_on(state: &State, platform: &dyn Platform) -> anyhow::Result<()> {
    let _changing = CHANGING.lock().await;
    apply(platform, &settings(state).await?, &allowlist(state).await?)?;
    if !platform.service_is_active(FAIL2BAN_UNIT) {
        platform.service(ServiceAction::EnableNow, FAIL2BAN_UNIT)?;
    }
    Ok(())
}

pub async fn status(state: &State, platform: &dyn Platform) -> anyhow::Result<Bans> {
    let on = platform.service_is_active(FAIL2BAN_UNIT);
    let (jails, banned) = if on {
        let jails = platform.fail2ban_jails()?;
        let mut banned: Vec<Ban> = Vec::new();
        for jail in &jails {
            banned.extend(platform.fail2ban_bans(jail)?);
        }
        (jails, banned)
    } else {
        (Vec::new(), Vec::new())
    };
    Ok(Bans {
        on,
        jails,
        banned,
        allowlist: allowlist(state).await?,
        settings: settings(state).await?,
    })
}

pub async fn save_settings(
    state: &State,
    platform: &dyn Platform,
    new: &Settings,
) -> anyhow::Result<()> {
    let _changing = CHANGING.lock().await;
    if !platform.service_is_active(FAIL2BAN_UNIT) {
        return Err(SecurityError::Fail2banOff.into());
    }
    apply(platform, new, &allowlist(state).await?)?;
    state
        .set_setting(SETTINGS_KEY, &serde_json::to_string(new)?)
        .await
}

pub fn unban(platform: &dyn Platform, ip: &str) -> anyhow::Result<()> {
    if !platform.service_is_active(FAIL2BAN_UNIT) {
        return Err(SecurityError::NotBanned(ip.to_string()).into());
    }
    let mut found = false;
    for jail in platform.fail2ban_jails()? {
        if platform.fail2ban_bans(&jail)?.iter().any(|b| b.ip == ip) {
            platform.fail2ban_unban(&jail, ip)?;
            found = true;
        }
    }
    if found {
        Ok(())
    } else {
        Err(SecurityError::NotBanned(ip.to_string()).into())
    }
}

fn network_form(text: &str) -> Option<String> {
    let (address, prefix) = match text.split_once('/') {
        Some((address, prefix)) => (address, Some(prefix)),
        None => (text, None),
    };
    let address: IpAddr = address.parse().ok()?;
    let max = if address.is_ipv4() { 32 } else { 128 };
    let prefix = match prefix {
        None => max,
        Some(p) if !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) => {
            p.parse::<u32>().ok().filter(|&n| n <= max)?
        }
        Some(_) => return None,
    };
    if prefix == max {
        return Some(address.to_string());
    }
    let network = match address {
        IpAddr::V4(v4) => IpAddr::V4(Ipv4Addr::from_bits(
            v4.to_bits() & u32::MAX.checked_shl(32 - prefix).unwrap_or(0),
        )),
        IpAddr::V6(v6) => IpAddr::V6(Ipv6Addr::from_bits(
            v6.to_bits() & u128::MAX.checked_shl(128 - prefix).unwrap_or(0),
        )),
    };
    Some(format!("{network}/{prefix}"))
}

pub async fn allow(state: &State, platform: &dyn Platform, text: &str) -> anyhow::Result<()> {
    let text = text.trim();
    let entry = network_form(text).ok_or_else(|| SecurityError::BadEntry(text.to_string()))?;
    let _changing = CHANGING.lock().await;
    let mut list = allowlist(state).await?;
    if list.contains(&entry) {
        return Ok(());
    }
    list.push(entry);
    store_allowlist(state, platform, &list).await
}

pub async fn disallow(state: &State, platform: &dyn Platform, text: &str) -> anyhow::Result<()> {
    let text = text.trim();
    let entry = network_form(text).unwrap_or_else(|| text.to_string());
    let _changing = CHANGING.lock().await;
    let mut list = allowlist(state).await?;
    let before = list.len();
    list.retain(|e| *e != entry);
    if list.len() == before {
        return Ok(());
    }
    store_allowlist(state, platform, &list).await
}

/// While fail2ban is off the list is only stored; `turn_on` writes it into the jail file.
async fn store_allowlist(
    state: &State,
    platform: &dyn Platform,
    list: &[String],
) -> anyhow::Result<()> {
    if platform.service_is_active(FAIL2BAN_UNIT) {
        apply(platform, &settings(state).await?, list)?;
    }
    state.set_setting(ALLOWLIST_KEY, &list.join(" ")).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::apps::tests::state;
    use ferrum_platform::{FakePlatform, Sshd};

    #[test]
    fn the_jail_file_names_the_four_jails_the_ssh_port_and_the_journal() {
        let expected = "\
[DEFAULT]
ignoreip = 127.0.0.1/8 ::1 203.0.113.9
bantime = 1h
findtime = 10m
maxretry = 3
bantime.increment = true
bantime.factor = 1
bantime.maxtime = 1w

[sshd]
enabled = true
port = 22
backend = systemd

[nginx-http-auth]
enabled = true
backend = auto
logpath = /var/log/nginx/*error.log

[nginx-botsearch]
enabled = true
backend = auto
logpath = /var/log/nginx/*error.log

[nginx-limit-req]
enabled = true
backend = auto
logpath = /var/log/nginx/*error.log
";
        assert_eq!(
            jail_local(&Settings::default(), &["203.0.113.9".into()], 22),
            expected
        );
        assert!(jail_local(&Settings::default(), &[], 22).contains("ignoreip = 127.0.0.1/8 ::1\n"));
    }

    #[test]
    fn turning_repeat_offenders_off_omits_all_bantime_increment_lines() {
        let text = jail_local(
            &Settings {
                repeat_offenders: false,
                ..Settings::default()
            },
            &[],
            22,
        );
        assert!(!text.contains("bantime.increment"), "{text}");
        assert!(!text.contains("bantime.factor"), "{text}");
        assert!(!text.contains("bantime.maxtime"), "{text}");
        assert!(text.contains("bantime = 1h\n"), "{text}");
    }

    #[test]
    fn custom_settings_write_matching_maxretry_findtime_and_bantime() {
        let text = jail_local(
            &Settings {
                failures: Failures::new(5).unwrap(),
                window: Window::OneHour,
                first_ban: FirstBan::OneDay,
                repeat_offenders: true,
            },
            &[],
            22,
        );
        assert!(text.contains("maxretry = 5\n"), "{text}");
        assert!(text.contains("findtime = 1h\n"), "{text}");
        assert!(text.contains("bantime = 1d\n"), "{text}");
    }

    #[test]
    fn failures_deserializes_within_range_and_refuses_outside_it() {
        assert_eq!(serde_json::from_str::<Failures>("1").unwrap().get(), 1);
        assert_eq!(serde_json::from_str::<Failures>("20").unwrap().get(), 20);
        assert!(serde_json::from_str::<Failures>("0").is_err());
        assert!(serde_json::from_str::<Failures>("21").is_err());
        let json = serde_json::to_string(&Settings::default()).unwrap();
        assert_eq!(
            json,
            r#"{"failures":3,"window":"10m","first_ban":"1h","repeat_offenders":true}"#
        );
        assert_eq!(
            serde_json::from_str::<Settings>(&json).unwrap(),
            Settings::default()
        );
    }

    #[test]
    fn a_failed_check_restores_the_previous_jail_file_and_skips_reload() {
        let p = FakePlatform::new();
        p.set_active(FAIL2BAN_UNIT);
        let previous = "[DEFAULT]\nmaxretry = 5\n";
        p.write_file(Path::new(FAIL2BAN_JAIL_LOCAL), previous, 0o644)
            .unwrap();
        p.fail_next("fail2ban_check");

        let err = apply(&p, &Settings::default(), &[]).unwrap_err();
        assert!(matches!(
            err.downcast_ref::<SecurityError>(),
            Some(SecurityError::Host(_))
        ));
        assert_eq!(err.to_string(), "The host refused: scripted failure");
        assert_eq!(p.written(FAIL2BAN_JAIL_LOCAL).as_deref(), Some(previous));
        assert!(p.written(FAIL2BAN_PURGE_LOCAL).is_none());
        assert!(p.calls_matching("service reload").is_empty());
    }

    #[test]
    fn applying_unchanged_files_skips_reload_and_changing_purge_file_reloads() {
        let p = FakePlatform::new();
        p.set_active(FAIL2BAN_UNIT);

        let first = apply(&p, &Settings::default(), &[]).unwrap();
        assert!(first.changed);
        assert_eq!(
            p.written(FAIL2BAN_PURGE_LOCAL).as_deref(),
            Some(PURGE_LOCAL)
        );
        assert_eq!(p.calls_matching("service reload fail2ban").len(), 1);

        let second = apply(&p, &Settings::default(), &[]).unwrap();
        assert!(!second.changed);
        assert_eq!(p.calls_matching("service reload fail2ban").len(), 1);

        p.write_file(
            Path::new(FAIL2BAN_PURGE_LOCAL),
            "[Definition]\ndbpurgeage = 1d\n",
            0o644,
        )
        .unwrap();
        let third = apply(&p, &Settings::default(), &[]).unwrap();
        assert!(third.changed);
        assert_eq!(
            p.written(FAIL2BAN_PURGE_LOCAL).as_deref(),
            Some(PURGE_LOCAL)
        );
        assert_eq!(p.calls_matching("service reload fail2ban").len(), 2);
    }

    #[tokio::test]
    async fn enabling_installed_but_inactive_fail2ban_writes_and_starts_without_reloading() {
        let (_d, state) = state().await;
        let p = FakePlatform::new();
        p.answer_installed(&[FAIL2BAN_UNIT]);

        install(&p).unwrap();
        turn_on(&state, &p).await.unwrap();

        let calls = p.calls();
        let wrote = calls
            .iter()
            .position(|c| c == "write_file /etc/fail2ban/jail.d/ferrum.local 644")
            .unwrap();
        let checked = calls.iter().position(|c| c == "fail2ban_check").unwrap();
        let started = calls
            .iter()
            .position(|c| c == "service enable-now fail2ban")
            .unwrap();
        assert!(wrote < checked && checked < started, "{calls:#?}");
        assert_eq!(
            p.written(FAIL2BAN_JAIL_LOCAL).as_deref(),
            Some(jail_local(&Settings::default(), &[], 22).as_str())
        );
        assert_eq!(
            p.written(FAIL2BAN_PURGE_LOCAL).as_deref(),
            Some(PURGE_LOCAL)
        );
        assert!(p.service_is_active(FAIL2BAN_UNIT));
        assert!(p.calls_matching("service reload").is_empty());
    }

    #[tokio::test]
    async fn start_rewrites_an_older_jail_file_when_active_and_skips_when_off() {
        let (_d, state) = state().await;
        let off = FakePlatform::new();
        start(&state, &off).await.unwrap();
        assert!(off.written(FAIL2BAN_JAIL_LOCAL).is_none());
        assert!(off.written(FAIL2BAN_PURGE_LOCAL).is_none());
        assert!(off.calls_matching("service").is_empty());

        let on = FakePlatform::new();
        on.set_active(FAIL2BAN_UNIT);
        on.write_file(
            Path::new(FAIL2BAN_JAIL_LOCAL),
            "[DEFAULT]\nignoreip = 127.0.0.1/8 ::1\nbantime = 1h\nfindtime = 10m\nmaxretry = 5\n\n[sshd]\nenabled = true\nport = 22\nbackend = systemd\n",
            0o644,
        )
        .unwrap();
        start(&state, &on).await.unwrap();
        assert_eq!(
            on.written(FAIL2BAN_JAIL_LOCAL).as_deref(),
            Some(jail_local(&Settings::default(), &[], 22).as_str())
        );
        assert_eq!(
            on.written(FAIL2BAN_PURGE_LOCAL).as_deref(),
            Some(PURGE_LOCAL)
        );
        assert_eq!(on.calls_matching("service reload fail2ban").len(), 1);
    }

    #[tokio::test]
    async fn start_keeps_the_previous_jail_file_and_succeeds_when_the_check_fails() {
        let (_d, state) = state().await;
        let p = FakePlatform::new();
        p.set_active(FAIL2BAN_UNIT);
        let older = "[DEFAULT]\nignoreip = 127.0.0.1/8 ::1\nbantime = 1h\nfindtime = 10m\nmaxretry = 5\n\n[sshd]\nenabled = true\nport = 22\nbackend = systemd\n";
        p.write_file(Path::new(FAIL2BAN_JAIL_LOCAL), older, 0o644)
            .unwrap();
        p.fail_next("fail2ban_check");

        start(&state, &p).await.unwrap();
        assert_eq!(p.written(FAIL2BAN_JAIL_LOCAL).as_deref(), Some(older));
        assert!(p.calls_matching("service reload").is_empty());
    }

    #[tokio::test]
    async fn a_security_read_updates_the_sshd_jail_port_when_active_and_skips_when_off() {
        let (_d, state) = state().await;
        let on = FakePlatform::new();
        on.set_active(FAIL2BAN_UNIT);
        apply(&on, &Settings::default(), &[]).unwrap();
        assert_eq!(on.calls_matching("service reload fail2ban").len(), 1);

        on.set_sshd(Sshd {
            port: 2222,
            password_auth: true,
        });
        crate::security::status(&state, &on).await.unwrap();
        assert!(
            on.written(FAIL2BAN_JAIL_LOCAL)
                .unwrap()
                .contains("[sshd]\nenabled = true\nport = 2222\nbackend = systemd\n")
        );
        assert_eq!(on.calls_matching("service reload fail2ban").len(), 2);

        crate::security::status(&state, &on).await.unwrap();
        assert_eq!(on.calls_matching("service reload fail2ban").len(), 2);

        let off = FakePlatform::new();
        off.set_sshd(Sshd {
            port: 2222,
            password_auth: true,
        });
        crate::security::status(&state, &off).await.unwrap();
        assert!(off.written(FAIL2BAN_JAIL_LOCAL).is_none());
        assert!(off.calls_matching("write_file").is_empty());
        assert!(off.calls_matching("service reload").is_empty());
    }

    #[tokio::test]
    async fn enabling_installs_writes_and_starts_or_reloads() {
        let (_d, state) = state().await;
        let p = FakePlatform::new();
        p.set_sshd(Sshd {
            port: 2222,
            password_auth: true,
        });
        assert!(!status(&state, &p).await.unwrap().on);
        install(&p).unwrap();
        turn_on(&state, &p).await.unwrap();
        let calls = p.calls();
        let installed = calls
            .iter()
            .position(|c| c == "install_packages fail2ban")
            .unwrap();
        let wrote = calls
            .iter()
            .position(|c| c == "write_file /etc/fail2ban/jail.d/ferrum.local 644")
            .unwrap();
        let started = calls
            .iter()
            .position(|c| c == "service enable-now fail2ban")
            .unwrap();
        assert!(installed < wrote && wrote < started, "{calls:#?}");
        assert!(
            p.written(FAIL2BAN_JAIL_LOCAL)
                .unwrap()
                .contains("port = 2222")
        );
        p.set_active("fail2ban");
        state
            .set_setting(ALLOWLIST_KEY, "203.0.113.9")
            .await
            .unwrap();
        install(&p).unwrap();
        turn_on(&state, &p).await.unwrap();
        assert!(p.calls().contains(&"service reload fail2ban".to_string()));
    }

    #[tokio::test]
    async fn bans_are_listed_across_jails_and_unbanned_wherever_they_appear() {
        let (_d, state) = state().await;
        let p = FakePlatform::new();
        let absent = unban(&p, "45.148.10.87").unwrap_err();
        assert!(matches!(
            absent.downcast_ref::<SecurityError>(),
            Some(SecurityError::NotBanned(_))
        ));
        assert!(p.calls_matching("fail2ban").is_empty(), "nothing to ask");
        p.set_active("fail2ban");
        p.set_jails(&["sshd", "nginx-botsearch"]);
        p.ban("sshd", "45.148.10.87");
        p.ban("nginx-botsearch", "45.148.10.87");
        p.ban("nginx-botsearch", "185.220.101.4");
        let s = status(&state, &p).await.unwrap();
        assert!(s.on);
        assert_eq!(s.jails, vec!["sshd", "nginx-botsearch"]);
        assert_eq!(s.banned.len(), 3);
        unban(&p, "45.148.10.87").unwrap();
        assert_eq!(p.calls_matching("fail2ban_unban").len(), 2);
        assert_eq!(status(&state, &p).await.unwrap().banned.len(), 1);
        let missing = unban(&p, "45.148.10.87").unwrap_err();
        assert!(matches!(
            missing.downcast_ref::<SecurityError>(),
            Some(SecurityError::NotBanned(_))
        ));
    }

    #[tokio::test]
    async fn an_entry_is_stored_in_its_network_form() {
        let (_d, state) = state().await;
        let p = FakePlatform::new();
        for typed in [
            "203.0.113.7/24",
            " 203.0.113.7/32 ",
            "2001:db8::1/128",
            "2001:db8::5/64",
        ] {
            allow(&state, &p, typed).await.unwrap();
        }
        assert_eq!(
            allowlist(&state).await.unwrap(),
            vec![
                "203.0.113.0/24",
                "203.0.113.7",
                "2001:db8::1",
                "2001:db8::/64"
            ]
        );
    }

    #[tokio::test]
    async fn adding_an_entry_already_present_changes_nothing_and_succeeds() {
        let (_d, state) = state().await;
        let p = FakePlatform::new();
        p.set_active(FAIL2BAN_UNIT);
        allow(&state, &p, "203.0.113.0/24").await.unwrap();
        let calls = p.calls().len();
        allow(&state, &p, "203.0.113.0/24").await.unwrap();
        assert_eq!(allowlist(&state).await.unwrap(), vec!["203.0.113.0/24"]);
        assert_eq!(p.calls().len(), calls, "{:#?}", p.calls());
    }

    #[tokio::test]
    async fn an_entry_that_is_not_an_address_or_range_is_refused() {
        let (_d, state) = state().await;
        let p = FakePlatform::new();
        p.set_active(FAIL2BAN_UNIT);
        for typed in ["example.com", "203.0.113.0/33", "300.1.1.1"] {
            let err = allow(&state, &p, typed).await.unwrap_err();
            assert_eq!(
                err.to_string(),
                format!("{typed} is not an IP address or range.")
            );
        }
        assert!(allowlist(&state).await.unwrap().is_empty());
        assert!(p.calls_matching("write_file").is_empty());
    }

    #[tokio::test]
    async fn saving_settings_while_on_rewrites_the_jail_file_reloads_and_stores_them() {
        let (_d, state) = state().await;
        let p = FakePlatform::new();
        p.set_active(FAIL2BAN_UNIT);
        allow(&state, &p, "203.0.113.9").await.unwrap();
        let reloads = p.calls_matching("service reload fail2ban").len();
        let new = Settings {
            failures: Failures::new(5).unwrap(),
            window: Window::OneHour,
            first_ban: FirstBan::OneDay,
            repeat_offenders: false,
        };

        save_settings(&state, &p, &new).await.unwrap();

        assert_eq!(
            p.written(FAIL2BAN_JAIL_LOCAL).as_deref(),
            Some(jail_local(&new, &["203.0.113.9".into()], 22).as_str())
        );
        assert_eq!(
            p.calls_matching("service reload fail2ban").len(),
            reloads + 1
        );
        assert_eq!(settings(&state).await.unwrap(), new);
    }

    #[tokio::test]
    async fn a_save_whose_check_fails_leaves_the_stored_settings_as_they_were() {
        let (_d, state) = state().await;
        let p = FakePlatform::new();
        p.set_active(FAIL2BAN_UNIT);
        apply(&p, &Settings::default(), &[]).unwrap();
        let before = p.written(FAIL2BAN_JAIL_LOCAL);
        p.fail_next("fail2ban_check");

        let err = save_settings(
            &state,
            &p,
            &Settings {
                failures: Failures::new(5).unwrap(),
                ..Settings::default()
            },
        )
        .await
        .unwrap_err();

        assert_eq!(err.to_string(), "The host refused: scripted failure");
        assert!(state.get_setting(SETTINGS_KEY).await.unwrap().is_none());
        assert_eq!(p.written(FAIL2BAN_JAIL_LOCAL), before);
        assert_eq!(p.calls_matching("service reload fail2ban").len(), 1);
    }

    #[tokio::test]
    async fn entries_added_and_removed_while_off_are_only_stored_until_fail2ban_is_turned_on() {
        let (_d, state) = state().await;
        let p = FakePlatform::new();
        p.answer_installed(&[FAIL2BAN_UNIT]);
        allow(&state, &p, "203.0.113.7/24").await.unwrap();
        allow(&state, &p, "198.51.100.7").await.unwrap();
        disallow(&state, &p, "198.51.100.7").await.unwrap();
        assert_eq!(allowlist(&state).await.unwrap(), vec!["203.0.113.0/24"]);
        assert!(p.calls_matching("write_file").is_empty());
        assert!(p.calls_matching("fail2ban_check").is_empty());

        install(&p).unwrap();
        turn_on(&state, &p).await.unwrap();
        assert!(
            p.written(FAIL2BAN_JAIL_LOCAL)
                .unwrap()
                .contains("ignoreip = 127.0.0.1/8 ::1 203.0.113.0/24\n")
        );
    }

    #[tokio::test]
    async fn an_entry_allowlisted_while_fail2ban_installs_is_in_the_file_it_starts_with() {
        let (_d, state) = state().await;
        let p = FakePlatform::new();
        install(&p).unwrap();
        allow(&state, &p, "203.0.113.7/24").await.unwrap();
        turn_on(&state, &p).await.unwrap();
        assert!(
            p.written(FAIL2BAN_JAIL_LOCAL)
                .unwrap()
                .contains("ignoreip = 127.0.0.1/8 ::1 203.0.113.0/24\n")
        );
        assert!(
            p.calls()
                .contains(&"service enable-now fail2ban".to_string())
        );
    }

    #[tokio::test]
    async fn removing_an_entry_while_on_rewrites_the_file_without_it_and_reloads() {
        let (_d, state) = state().await;
        let p = FakePlatform::new();
        p.set_active(FAIL2BAN_UNIT);
        allow(&state, &p, "203.0.113.0/24").await.unwrap();
        allow(&state, &p, "2001:db8::/64").await.unwrap();
        let reloads = p.calls_matching("service reload fail2ban").len();

        disallow(&state, &p, "203.0.113.0/24").await.unwrap();

        assert!(
            p.written(FAIL2BAN_JAIL_LOCAL)
                .unwrap()
                .contains("ignoreip = 127.0.0.1/8 ::1 2001:db8::/64\n")
        );
        assert_eq!(
            p.calls_matching("service reload fail2ban").len(),
            reloads + 1
        );
        assert_eq!(allowlist(&state).await.unwrap(), vec!["2001:db8::/64"]);
    }
}
