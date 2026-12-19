use crate::exec::{Exit, Spawn, Stream};
use crate::{
    AptSource, Ban, CgroupStats, Direction, DiskUsage, FirewallRule, IpVersion, JournalLine,
    KeyFingerprint, MemInfo, Platform, PlatformError, ProcStat, RuleAction, RuleLog, RunSpec,
    ServiceAction, Sshd, exec,
};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

pub const NGINX_CONF_DIR: &str = "/etc/nginx/conf.d";
pub const NGINX_UNIT: &str = "nginx";
pub const KEYRING_DIR: &str = "/etc/apt/keyrings";
pub const SOURCES_DIR: &str = "/etc/apt/sources.list.d";
pub const FERRUM_APT_REPOS: [&str; 3] = ["nginx", "pgdg", "redis"];
const FERRUM_APT_URIS: [&str; 3] = [
    "https://nginx.org/packages/ubuntu",
    "https://apt.postgresql.org/pub/repos/apt",
    "https://packages.redis.io/deb",
];
pub const SYSCTL_FILE: &str = "/etc/sysctl.d/99-ferrum.conf";
pub const FSTAB: &str = "/etc/fstab";
pub const SYSTEMD_UNIT_DIR: &str = "/etc/systemd/system";
pub const NGINX_CUSTOM_DIR: &str = "/etc/nginx/ferrum-custom";
pub const SYSTEM_PATH: &str = "/usr/local/bin:/usr/bin:/bin";
pub const SH: &str = "/bin/sh";
pub const PG_CONF_DIR: &str = "/etc/postgresql";
pub const PG_PORT: u16 = 5432;
pub const PGDG_KEY_URL: &str = "https://www.postgresql.org/media/keys/ACCC4CF8.asc";
pub const REDIS_SERVER: &str = "/usr/bin/redis-server";
pub const REDIS_DISTRO_UNIT: &str = "redis-server";
pub const REDIS_KEY_URL: &str = "https://packages.redis.io/keys/deb";
pub const GIT: &str = "/usr/bin/git";
pub const PG_USER: &str = "postgres";
pub const NGINX_LOG_DIR: &str = "/var/log/nginx";
pub const FAIL2BAN_UNIT: &str = "fail2ban";
pub const FAIL2BAN_JAIL_LOCAL: &str = "/etc/fail2ban/jail.d/ferrum.local";
pub const FAIL2BAN_PURGE_LOCAL: &str = "/etc/fail2ban/fail2ban.d/ferrum.local";
pub const SSH_UNIT: &str = "ssh";
/// Sorts before cloud-init's `50-cloud-init.conf`; sshd keeps the first value it reads.
pub const SSHD_DROPIN: &str = "/etc/ssh/sshd_config.d/10-ferrum.conf";
/// Socket-activated sshd removes its runtime directory between sessions, and `sshd -T` needs it.
pub const RUN_SSHD: &str = "/run/sshd";
pub const APT_AUTO_UPGRADES: &str = "/etc/apt/apt.conf.d/20auto-upgrades";
/// What `netfilter-persistent` restores at boot on images that ship it, Oracle's among them.
pub const RULES_V4: &str = "/etc/iptables/rules.v4";
pub const RULES_V6: &str = "/etc/iptables/rules.v6";
pub const NETFILTER_PERSISTENT_UNIT: &str = "netfilter-persistent";
pub const UFW_CONF: &str = "/etc/ufw/ufw.conf";
pub const UFW_BEFORE_RULES: &str = "/etc/ufw/before.rules";
pub const UFW_BEFORE6_RULES: &str = "/etc/ufw/before6.rules";
pub const NGINX_USER: &str = "nginx";
pub const NGINX_LOG_GROUP: &str = "adm";
pub const PG_HOST: &str = "127.0.0.1";
pub const PG_APPLICATION_NAME: &str = "ferrum";
pub const ROOT_AUTHORIZED_KEYS: &str = "/root/.ssh/authorized_keys";
const HOME_DIR: &str = "/home";
const AUTHORIZED_KEYS: &str = ".ssh/authorized_keys";
const UFW_INACTIVE: &str = "Status: inactive";
const UFW_ANYWHERE: &str = "Anywhere";
/// ufw exits 0 when a delete matches nothing, saying only this.
const UFW_NOT_DELETED: &str = "Could not delete non-existent rule";
const KEYS_FILE_MARK: &str = "==> ";
const DEFAULT_SSH_PORT: u16 = 22;
const GIT_ENV: [(&str, &str); 1] = [("GIT_TERMINAL_PROMPT", "0")];
pub const FERRUM_BIN: &str = "/usr/local/bin/ferrum";
const SELF_CHECK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
const NOLOGIN: &str = "/usr/sbin/nologin";
const CPUINFO: &str = "/proc/cpuinfo";
pub const OS_RELEASE: &str = "/etc/os-release";
const CGROUP_SYSTEM_SLICE: &str = "/sys/fs/cgroup/system.slice";
const PROC_STAT: &str = "/proc/stat";
const PROC_MEMINFO: &str = "/proc/meminfo";
const PROC_UPTIME: &str = "/proc/uptime";
const PROC_NET_DEV: &str = "/proc/net/dev";
const JOURNAL_FIELDS: &str = "MESSAGE,PRIORITY,__REALTIME_TIMESTAMP";
const DEFAULT_PRIORITY: u8 = 6;
const TAIL_BLOCK: usize = 64 * 1024;

const ICU_FALLBACK: &str = "libicu-dev";

const USERDEL_MISSING: i32 = 6;
const PKILL_NONE: i32 = 1;
const PKILL_NO_USER: i32 = 2;

const APT_ENV: [(&str, &str); 2] = [
    ("DEBIAN_FRONTEND", "noninteractive"),
    ("NEEDRESTART_MODE", "a"),
];

pub struct Ubuntu;

pub fn keyring_path(name: &str) -> PathBuf {
    Path::new(KEYRING_DIR).join(format!("{name}.asc"))
}

pub fn apt_list_path(name: &str) -> PathBuf {
    Path::new(SOURCES_DIR).join(format!("{name}.list"))
}

pub fn apt_sources_path(name: &str) -> PathBuf {
    Path::new(SOURCES_DIR).join(format!("{name}.sources"))
}

pub fn find_keyring(platform: &dyn Platform, name: &str) -> PathBuf {
    let preferred = keyring_path(name);
    if platform.file_exists(&preferred) {
        return preferred;
    }
    let prefix = format!("{name}.");
    if let Ok(entries) = platform.list_dir(Path::new(KEYRING_DIR))
        && let Some(found) = entries.into_iter().find(|e| e.starts_with(&prefix))
    {
        return Path::new(KEYRING_DIR).join(found);
    }
    preferred
}

pub fn pg_conf_path(major: u32) -> PathBuf {
    Path::new(PG_CONF_DIR).join(format!("{major}/main/conf.d/ferrum.conf"))
}

/// Debian's `postgresql.service` is an umbrella that does not forward `reload`; the cluster
/// instance does.
pub fn pg_cluster_unit(major: u32) -> String {
    format!("postgresql@{major}-main")
}

pub fn nginx_repo_line(codename: &str) -> String {
    format!("https://nginx.org/packages/ubuntu {codename} nginx")
}

pub fn pgdg_repo_line(codename: &str) -> String {
    format!("https://apt.postgresql.org/pub/repos/apt {codename}-pgdg main")
}

pub fn redis_repo_line(codename: &str) -> String {
    format!("https://packages.redis.io/deb {codename} main")
}

struct ListLine<'a> {
    uri: &'a str,
    suite: Option<&'a str>,
    signed_by: Option<&'a str>,
}

fn parse_list_line(line: &str) -> Option<ListLine<'_>> {
    let code = line.split('#').next().unwrap_or("").trim();
    let rest = code
        .strip_prefix("deb-src")
        .or_else(|| code.strip_prefix("deb"))?;
    if !rest.starts_with(char::is_whitespace) {
        return None;
    }
    let mut rest = rest.trim_start();
    let mut signed_by = None;
    if let Some(after_open) = rest.strip_prefix('[') {
        let (opts, after_close) = after_open.split_once(']')?;
        for opt in opts.split_whitespace() {
            if let Some((k, v)) = opt.split_once('=')
                && k.eq_ignore_ascii_case("signed-by")
                && !v.is_empty()
            {
                signed_by = Some(v);
            }
        }
        rest = after_close.trim_start();
    }
    let tokens: Vec<&str> = rest.split_whitespace().collect();
    let uri = *tokens.first()?;
    let suite = match tokens.len() {
        0 | 1 => None,
        2 if tokens[1].ends_with('/') => Some(tokens[1]),
        2 => None,
        _ => Some(tokens[1]),
    };
    Some(ListLine {
        uri,
        suite,
        signed_by,
    })
}

pub fn is_empty_codename_line(line: &str) -> bool {
    let Some(parsed) = parse_list_line(line) else {
        return false;
    };
    let uri = parsed.uri.trim_end_matches('/');
    FERRUM_APT_URIS.contains(&uri)
        && (parsed.suite.is_none() || parsed.suite.is_some_and(|s| s.starts_with('-')))
}

pub fn parse_apt_list(name: &str, path: PathBuf, text: &str) -> AptSource {
    let active: Vec<ListLine<'_>> = text.lines().filter_map(parse_list_line).collect();
    if !active.is_empty() {
        let chosen = active
            .iter()
            .find(|l| l.suite.is_none() || l.suite.is_some_and(|s| s.starts_with('-')))
            .unwrap_or(&active[0]);
        return AptSource {
            name: name.to_string(),
            path,
            enabled: true,
            suite: chosen.suite.map(str::to_string),
            signed_by: chosen.signed_by.map(str::to_string),
        };
    }
    let commented = text.lines().find_map(|raw| {
        let trimmed = raw.trim_start();
        let uncommented = trimmed
            .strip_prefix('#')?
            .trim_start_matches('#')
            .trim_start();
        parse_list_line(uncommented)
    });
    AptSource {
        name: name.to_string(),
        path,
        enabled: false,
        suite: commented.as_ref().and_then(|l| l.suite.map(str::to_string)),
        signed_by: commented
            .as_ref()
            .and_then(|l| l.signed_by.map(str::to_string)),
    }
}

#[derive(Default)]
struct SourcesStanza {
    has_fields: bool,
    enabled: bool,
    suite: Option<String>,
    signed_by: Option<String>,
}

fn deb822_disabled(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "no" | "false" | "0" | "off" | "disable" | "without"
    )
}

fn first_or_broken_suite(value: &str) -> Option<String> {
    let mut tokens = value.split_whitespace();
    let first = tokens.next()?;
    if first.starts_with('-') {
        return Some(first.to_string());
    }
    if let Some(broken) = tokens.find(|t| t.starts_with('-')) {
        return Some(broken.to_string());
    }
    Some(first.to_string())
}

pub fn parse_apt_sources_file(name: &str, path: PathBuf, text: &str) -> AptSource {
    let mut stanzas: Vec<SourcesStanza> = Vec::new();
    let mut current = SourcesStanza {
        enabled: true,
        ..SourcesStanza::default()
    };
    let mut last_key: Option<String> = None;

    for raw in text.lines() {
        if raw.trim().is_empty() {
            if current.has_fields {
                stanzas.push(current);
                current = SourcesStanza {
                    enabled: true,
                    ..SourcesStanza::default()
                };
            }
            last_key = None;
            continue;
        }
        if raw.starts_with('#') {
            continue;
        }
        if raw.starts_with([' ', '\t']) {
            let val = raw.trim();
            if !val.is_empty() {
                match last_key.as_deref() {
                    Some("suites") if current.suite.is_none() => {
                        current.suite = first_or_broken_suite(val);
                    }
                    Some("signed-by") if current.signed_by.is_none() => {
                        current.signed_by = Some(val.to_string());
                    }
                    _ => {}
                }
            }
            continue;
        }
        let Some((key, value)) = raw.split_once(':') else {
            continue;
        };
        let key = key.trim().to_ascii_lowercase();
        let value = value.trim();
        current.has_fields = true;
        match key.as_str() {
            "enabled" => current.enabled = !deb822_disabled(value),
            "suites" => {
                if let Some(suite) = first_or_broken_suite(value) {
                    current.suite = Some(suite);
                }
            }
            "signed-by" if !value.is_empty() => {
                current.signed_by = Some(value.to_string());
            }
            _ => {}
        }
        last_key = Some(key);
    }
    if current.has_fields {
        stanzas.push(current);
    }

    if stanzas.is_empty() {
        return AptSource {
            name: name.to_string(),
            path,
            enabled: false,
            suite: None,
            signed_by: None,
        };
    }

    let enabled = stanzas.iter().all(|s| s.enabled);
    let suite = stanzas
        .iter()
        .find(|s| s.suite.is_none() || s.suite.as_deref().is_some_and(|v| v.starts_with('-')))
        .map(|s| s.suite.clone())
        .unwrap_or_else(|| stanzas[0].suite.clone());
    let signed_by = if stanzas.iter().all(|s| s.signed_by.is_some()) {
        stanzas[0].signed_by.clone()
    } else {
        None
    };
    AptSource {
        name: name.to_string(),
        path,
        enabled,
        suite,
        signed_by,
    }
}

pub fn read_apt_sources(platform: &dyn Platform) -> Result<Vec<AptSource>, PlatformError> {
    let mut out = Vec::new();
    for name in FERRUM_APT_REPOS {
        for path in [apt_list_path(name), apt_sources_path(name)] {
            if let Some(text) = platform.read_file(&path)? {
                let parsed = if path.extension().and_then(|e| e.to_str()) == Some("sources") {
                    parse_apt_sources_file(name, path, &text)
                } else {
                    parse_apt_list(name, path, &text)
                };
                out.push(parsed);
            }
        }
    }
    Ok(out)
}

pub fn installed_pg_majors(
    entries: impl Iterator<Item = String>,
    has_main: impl Fn(u32) -> bool,
) -> Option<u32> {
    entries
        .filter_map(|name| name.parse::<u32>().ok())
        .filter(|major| has_main(*major))
        .max()
}

pub fn parse_meminfo_kb(text: &str, field: &str) -> Option<u64> {
    text.lines()
        .find_map(|l| l.strip_prefix(field)?.strip_prefix(':'))
        .and_then(|rest| rest.split_whitespace().next()?.parse().ok())
}

pub fn upsert_conf_line(existing: &str, key: &str, value: &str) -> String {
    let mut out: Vec<String> = existing
        .lines()
        .filter(|l| !l.split('=').next().unwrap_or("").trim().eq(key))
        .map(str::to_string)
        .collect();
    out.push(format!("{key} = {value}"));
    let mut text = out.join("\n");
    text.push('\n');
    text
}

/// Ubuntu names the ICU runtime by its major version, and .NET dies on start without it.
pub fn icu_package(codename: &str) -> &'static str {
    crate::known_release(codename)
        .map(|r| r.icu)
        .unwrap_or(ICU_FALLBACK)
}

pub fn cpu_flags_have(cpuinfo: &str, flag: &str) -> bool {
    cpuinfo
        .lines()
        .filter(|l| l.starts_with("flags"))
        .any(|l| l.split_whitespace().any(|f| f == flag))
}

/// The scope accounts the build in its own cgroup, so `MemoryMax=` kills the build and nothing else.
pub fn scope_argv(spec: &RunSpec) -> Vec<String> {
    vec![
        "systemd-run".into(),
        "--scope".into(),
        "--quiet".into(),
        "--collect".into(),
        format!("--unit={}", spec.unit),
        format!("--uid={}", spec.user),
        format!("--gid={}", spec.user),
        format!("--working-directory={}", spec.cwd.display()),
        "-p".into(),
        format!("MemoryMax={}M", spec.memory_max_mb),
        "-p".into(),
        format!("CPUWeight={}", spec.cpu_weight),
        "-p".into(),
        "SocketBindDeny=any".into(),
        "-p".into(),
        format!("IOWeight={}", spec.io_weight),
        "--".into(),
        SH.into(),
        "-c".into(),
        spec.command.clone(),
    ]
}

pub fn nginx_group_argv(dir: &Path) -> Vec<String> {
    vec![
        "chown".into(),
        "-h".into(),
        format!(":{NGINX_USER}"),
        dir.to_string_lossy().into_owned(),
    ]
}

pub fn scope_unit(unit: &str) -> String {
    format!("{unit}.scope")
}

/// `df --output=avail -B1 <path>` prints a header line and then the number.
pub fn parse_df_avail(output: &str) -> Option<u64> {
    output.lines().nth(1)?.trim().parse().ok()
}

pub fn parse_df_used_size(output: &str) -> Option<DiskUsage> {
    let mut fields = output.lines().nth(1)?.split_whitespace();
    Some(DiskUsage {
        used_bytes: fields.next()?.parse().ok()?,
        total_bytes: fields.next()?.parse().ok()?,
    })
}

pub fn journal_argv(unit: &str, lines: &str, follow: bool) -> Vec<String> {
    let mut argv = vec![
        "journalctl".to_string(),
        "-u".into(),
        unit.into(),
        "-o".into(),
        "json".into(),
        "-n".into(),
        lines.into(),
        "-q".into(),
        "--no-pager".into(),
        "--all".into(),
        format!("--output-fields={JOURNAL_FIELDS}"),
    ];
    if follow {
        argv.push("--follow".into());
    }
    argv
}

/// `MESSAGE` is a JSON string, or an array of bytes when the line was not UTF-8.
pub fn parse_journal_line(line: &str) -> Option<JournalLine> {
    let value: serde_json::Value = serde_json::from_str(line).ok()?;
    let at_usec = value
        .get("__REALTIME_TIMESTAMP")
        .and_then(|v| v.as_str())
        .and_then(|s| s.parse().ok())?;
    let priority = value
        .get("PRIORITY")
        .and_then(|v| v.as_str())
        .and_then(|s| s.parse().ok())
        .unwrap_or(DEFAULT_PRIORITY);
    let message = match value.get("MESSAGE") {
        Some(serde_json::Value::String(s)) => s.clone(),
        Some(serde_json::Value::Array(bytes)) => {
            let raw: Vec<u8> = bytes
                .iter()
                .filter_map(|b| b.as_u64())
                .map(|b| b as u8)
                .collect();
            String::from_utf8_lossy(&raw).into_owned()
        }
        _ => String::new(),
    };
    Some(JournalLine {
        at_usec,
        priority,
        message,
    })
}

/// The first line of `/proc/stat`: `cpu user nice system idle iowait irq softirq steal …`.
pub fn parse_proc_stat(text: &str) -> Option<ProcStat> {
    let line = text.lines().find(|l| l.starts_with("cpu "))?;
    let ticks: Vec<u64> = line
        .split_whitespace()
        .skip(1)
        .filter_map(|f| f.parse().ok())
        .collect();
    if ticks.len() < 5 {
        return None;
    }
    let total: u64 = ticks.iter().sum();
    let idle = ticks[3] + ticks[4];
    Some(ProcStat {
        busy_ticks: total - idle,
        total_ticks: total,
    })
}

pub fn parse_cpu_stat_usec(text: &str) -> Option<u64> {
    text.lines()
        .find_map(|l| l.strip_prefix("usage_usec "))
        .and_then(|v| v.trim().parse().ok())
}

pub fn parse_uptime_secs(text: &str) -> Option<u64> {
    let first = text.split_whitespace().next()?;
    Some(first.parse::<f64>().ok()? as u64)
}

/// Sums every interface but `lo`; `/proc/net/dev` puts received bytes first and sent bytes ninth.
pub fn parse_net_dev(text: &str) -> (u64, u64) {
    text.lines()
        .filter_map(|l| l.split_once(':'))
        .filter(|(name, _)| name.trim() != "lo")
        .fold((0, 0), |(rx, tx), (_, rest)| {
            let fields: Vec<u64> = rest
                .split_whitespace()
                .filter_map(|f| f.parse().ok())
                .collect();
            match (fields.first(), fields.get(8)) {
                (Some(r), Some(t)) => (rx + r, tx + t),
                _ => (rx, tx),
            }
        })
}

/// Reads backwards in blocks, so the tail of a large log costs the tail and not the file.
pub fn tail_lines<R: Read + Seek>(mut file: R, lines: usize) -> Result<Vec<String>, PlatformError> {
    if lines == 0 {
        return Ok(Vec::new());
    }
    let mut end = file.seek(SeekFrom::End(0))?;
    let mut collected: Vec<u8> = Vec::new();
    while end > 0 {
        let size = (end as usize).min(TAIL_BLOCK);
        end -= size as u64;
        file.seek(SeekFrom::Start(end))?;
        let mut block = vec![0u8; size];
        file.read_exact(&mut block)?;
        block.extend_from_slice(&collected);
        collected = block;
        let newlines = collected.iter().filter(|&&b| b == b'\n').count();
        let trailing = usize::from(collected.last() == Some(&b'\n'));
        if newlines - trailing >= lines {
            break;
        }
    }
    let text = String::from_utf8_lossy(&collected);
    let mut out: Vec<String> = text.lines().map(str::to_string).collect();
    if out.len() > lines {
        out.drain(..out.len() - lines);
    }
    Ok(out)
}

/// Cells are split at the action word, never by width: a long address overruns its column.
pub fn parse_ufw_status(text: &str) -> Option<Vec<FirewallRule>> {
    if text.lines().any(|l| l.trim() == UFW_INACTIVE) {
        return None;
    }
    let mut rules: Vec<FirewallRule> = Vec::new();
    for half in text.lines().filter_map(parse_ufw_row) {
        let twin = rules
            .iter_mut()
            .find(|r| r.ip != IpVersion::Both && r.ip != half.ip && r.same_rule(&half));
        match twin {
            Some(rule) => {
                rule.ip = IpVersion::Both;
                rule.note = rule.note.take().or(half.note);
            }
            None => rules.push(half),
        }
    }
    Some(rules)
}

fn ufw_action_word(action: RuleAction) -> &'static str {
    match action {
        RuleAction::Allow => "allow",
        RuleAction::Deny => "deny",
        RuleAction::Reject => "reject",
        RuleAction::Limit => "limit",
    }
}

fn ufw_direction_word(direction: Direction) -> &'static str {
    match direction {
        Direction::In => "in",
        Direction::Out => "out",
    }
}

fn ufw_add_argv(rule: &FirewallRule) -> Vec<&str> {
    let from = if rule.from == UFW_ANYWHERE {
        "any"
    } else {
        &rule.from
    };
    let mut argv = vec![
        "ufw",
        ufw_action_word(rule.action),
        ufw_direction_word(rule.direction),
    ];
    if let Some(protocol) = &rule.protocol {
        argv.extend(["proto", protocol]);
    }
    argv.extend([
        "from",
        from,
        "to",
        rule.destination.as_deref().unwrap_or("any"),
        "port",
        &rule.port,
    ]);
    if let Some(note) = &rule.note {
        argv.extend(["comment", note]);
    }
    argv
}

/// The rule as ufw holds it, without its comment: ufw matches a delete naming no comment whatever
/// the rule's comment is. `any` reaches both families; one family's Anywhere is its zero network.
fn ufw_delete_argv(rule: &FirewallRule) -> Vec<String> {
    let anywhere = match rule.ip {
        IpVersion::Both => "any",
        IpVersion::V4 => "0.0.0.0/0",
        IpVersion::V6 => "::/0",
    };
    let source = UfwTarget::parse(&rule.from);
    let (to, to_interface) = match rule.destination.as_deref() {
        None => (None, None),
        Some(cell) => match cell.strip_prefix("on ") {
            Some(iface) => (None, Some(iface)),
            None => match cell.rsplit_once(" on ") {
                Some((address, iface)) => (Some(address), Some(iface)),
                None => (Some(cell), None),
            },
        },
    };
    let profile = |port: &str| port != UFW_ANYWHERE && !is_port_spec(port);
    let mut argv = vec![
        "ufw",
        "delete",
        ufw_action_word(rule.action),
        ufw_direction_word(rule.direction),
    ];
    if let Some(iface) = to_interface.or(source.interface.as_deref()) {
        argv.extend(["on", iface]);
    }
    match rule.log {
        Some(RuleLog::Log) => argv.push("log"),
        Some(RuleLog::LogAll) => argv.push("log-all"),
        None => {}
    }
    if let Some(protocol) = rule.protocol.as_deref().or(source.protocol.as_deref())
        && !profile(&rule.port)
        && !profile(&source.port)
    {
        argv.extend(["proto", protocol]);
    }
    for (side, address, port) in [
        ("from", source.address.as_deref(), source.port.as_str()),
        ("to", to, rule.port.as_str()),
    ] {
        argv.extend([side, address.unwrap_or(anywhere)]);
        if profile(port) {
            argv.extend(["app", port]);
        } else if port != UFW_ANYWHERE {
            argv.extend(["port", port]);
        }
    }
    argv.into_iter().map(str::to_string).collect()
}

/// The indented lines under `Port:` or `Ports:` in `ufw app info`.
fn parse_ufw_app_ports(text: &str) -> Vec<String> {
    text.lines()
        .skip_while(|l| !matches!(l.trim(), "Port:" | "Ports:"))
        .skip(1)
        .take_while(|l| l.starts_with(' ') && !l.trim().is_empty())
        .map(|l| l.trim().to_string())
        .collect()
}

fn ufw_action(word: &str) -> Option<RuleAction> {
    match word {
        "ALLOW" => Some(RuleAction::Allow),
        "DENY" => Some(RuleAction::Deny),
        "REJECT" => Some(RuleAction::Reject),
        "LIMIT" => Some(RuleAction::Limit),
        _ => None,
    }
}

fn parse_ufw_row(line: &str) -> Option<FirewallRule> {
    let (cells, note) = match line.split_once(" # ") {
        Some((cells, note)) => (cells, Some(note.trim()).filter(|n| !n.is_empty())),
        None => (line, None),
    };
    let words: Vec<&str> = cells.split_whitespace().collect();
    let at = words
        .windows(2)
        .position(|w| ufw_action(w[0]).is_some() && matches!(w[1], "IN" | "OUT"))?;
    let action = ufw_action(words[at])?;
    let direction = if words[at + 1] == "OUT" {
        Direction::Out
    } else {
        Direction::In
    };
    let mut source = &words[at + 2..];
    let log = match source.last() {
        Some(&"(log)") => Some(RuleLog::Log),
        Some(&"(log-all)") => Some(RuleLog::LogAll),
        _ => None,
    };
    if source.last().is_some_and(|w| w.starts_with("(log")) {
        source = &source[..source.len() - 1];
    }
    if at == 0 || source.is_empty() {
        return None;
    }
    let to = UfwTarget::parse(&words[..at].join(" "));
    let source = source.join(" ");
    let mut from = source.replace(" (v6)", "");
    let mut from_protocol = None;
    if !from.contains(' ') && !is_port_spec(&from) {
        let (address, protocol) = split_protocol(&from);
        from_protocol = protocol.map(str::to_string);
        from = address.to_string();
    }
    let v6 = to.v6
        || source.contains("(v6)")
        || to.address.as_deref().is_some_and(is_ipv6)
        || from.split(' ').next().is_some_and(is_ipv6);
    let destination = to.destination();
    Some(FirewallRule {
        port: to.port,
        protocol: to.protocol.or(from_protocol),
        destination,
        from,
        action,
        direction,
        ip: if v6 { IpVersion::V6 } else { IpVersion::V4 },
        note: note.map(str::to_string),
        log,
    })
}

/// The To cell: `[address] [port[/proto]] [(Profile[ (v6)])][ (v6)][ on iface]`.
struct UfwTarget {
    port: String,
    protocol: Option<String>,
    address: Option<String>,
    interface: Option<String>,
    v6: bool,
}

impl UfwTarget {
    fn parse(cell: &str) -> UfwTarget {
        let (cell, interface) = match cell.rsplit_once(" on ") {
            Some((rest, iface)) if !iface.contains(' ') && !iface.ends_with(')') => {
                (rest, Some(iface.to_string()))
            }
            _ => (cell, None),
        };
        let (cell, mut v6) = match cell.strip_suffix(" (v6)") {
            Some(rest) => (rest, true),
            None => (cell, false),
        };
        let (cell, profile) = match cell.split_once(" (") {
            Some((rest, profile)) if profile.ends_with(')') => {
                let profile = &profile[..profile.len() - 1];
                let profile = match profile.strip_suffix(" (v6)") {
                    Some(name) => {
                        v6 = true;
                        name
                    }
                    None => profile,
                };
                (rest, Some(profile.to_string()))
            }
            _ => (cell, None),
        };
        let (address, port) = match cell.split_once(' ') {
            Some((address, port)) => (Some(address), Some(port)),
            None if is_port_spec(cell) => (None, Some(cell)),
            None => (Some(cell), None),
        };
        let (address, port, protocol) = match (address, port) {
            (address, Some(port)) => {
                let (port, protocol) = split_protocol(port);
                (address, Some(port), protocol)
            }
            (Some(address), None) => {
                let (address, protocol) = split_protocol(address);
                (Some(address), None, protocol)
            }
            (None, None) => (None, None, None),
        };
        let (port, protocol) = match profile {
            Some(name) => (name, None),
            None => (
                port.unwrap_or(UFW_ANYWHERE).to_string(),
                protocol.map(str::to_string),
            ),
        };
        UfwTarget {
            port,
            protocol,
            address: address.filter(|a| *a != UFW_ANYWHERE).map(str::to_string),
            interface,
            v6,
        }
    }

    fn destination(&self) -> Option<String> {
        match (&self.address, &self.interface) {
            (Some(address), Some(iface)) => Some(format!("{address} on {iface}")),
            (Some(address), None) => Some(address.clone()),
            (None, Some(iface)) => Some(format!("on {iface}")),
            (None, None) => None,
        }
    }
}

fn split_protocol(cell: &str) -> (&str, Option<&str>) {
    match cell.rsplit_once('/') {
        Some((head, proto))
            if !proto.is_empty() && proto.bytes().all(|b| b.is_ascii_alphabetic()) =>
        {
            (head, Some(proto))
        }
        _ => (cell, None),
    }
}

/// `22`, `49160:49200`, `80,443`, each optionally `/proto`; an IPv6 address never matches.
fn is_port_spec(cell: &str) -> bool {
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    split_protocol(cell)
        .0
        .split(',')
        .all(|part| match part.split_once(':') {
            Some((low, high)) => digits(low) && digits(high),
            None => digits(part),
        })
}

fn is_ipv6(address: &str) -> bool {
    let host = address.split('/').next().unwrap_or(address);
    host.parse::<std::net::Ipv6Addr>().is_ok()
}

pub fn parse_fail2ban_jails(text: &str) -> Vec<String> {
    text.lines()
        .find_map(|l| l.split_once("Jail list:"))
        .map(|(_, list)| {
            list.split(',')
                .map(str::trim)
                .filter(|j| !j.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// `get <jail> banip --with-time` lines: `IP \tYYYY-MM-DD HH:MM:SS + secs = YYYY-MM-DD HH:MM:SS`.
pub fn parse_fail2ban_banip(text: &str, jail: &str) -> Vec<Ban> {
    text.lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let ip = fields.next()?;
            let banned_at = match (fields.next(), fields.next()) {
                (Some(date), Some(time)) if date.len() == 10 => Some(format!("{date}T{time}Z")),
                _ => None,
            };
            Some(Ban {
                ip: ip.to_string(),
                jail: jail.to_string(),
                banned_at,
            })
        })
        .collect()
}

/// `sshd -T` prints effective values in lowercase; the first `port` wins, as it does for sshd.
pub fn parse_sshd_t(text: &str) -> Sshd {
    let value = |key: &str| {
        text.lines()
            .find_map(|l| l.strip_prefix(key)?.strip_prefix(' '))
            .map(str::trim)
    };
    Sshd {
        port: value("port")
            .and_then(|p| p.parse().ok())
            .unwrap_or(DEFAULT_SSH_PORT),
        password_auth: value("passwordauthentication") != Some("no"),
    }
}

/// `ssh-keygen -lf` lines: `256 SHA256:… comment (ED25519)`.
pub fn parse_key_fingerprints(text: &str) -> Vec<KeyFingerprint> {
    text.lines()
        .filter_map(|line| {
            let (bits, rest) = line.trim().split_once(' ')?;
            let (fingerprint, rest) = rest.split_once(' ')?;
            let (comment, kind) = rest.rsplit_once(" (")?;
            Some(KeyFingerprint {
                bits: bits.parse().ok()?,
                fingerprint: fingerprint.to_string(),
                comment: comment.to_string(),
                kind: kind.trim_end_matches(')').to_string(),
                accounts: Vec::new(),
            })
        })
        .collect()
}

/// Each file's `ssh-keygen -lf` lines follow a `==> <path>` line naming it.
pub fn parse_authorized_keys(text: &str, root_keys: &str) -> Vec<KeyFingerprint> {
    let mut keys: Vec<KeyFingerprint> = Vec::new();
    let mut account: Option<String> = None;
    for line in text.lines() {
        if let Some(path) = line.strip_prefix(KEYS_FILE_MARK) {
            account = Some(account_of(path, root_keys));
            continue;
        }
        let Some(account) = &account else { continue };
        for key in parse_key_fingerprints(line) {
            match keys.iter_mut().find(|k| k.fingerprint == key.fingerprint) {
                Some(known) if known.accounts.contains(account) => {}
                Some(known) => known.accounts.push(account.clone()),
                None => keys.push(KeyFingerprint {
                    accounts: vec![account.clone()],
                    ..key
                }),
            }
        }
    }
    for key in &mut keys {
        key.accounts.sort_by_key(|a| a != "root");
    }
    keys
}

fn account_of(path: &str, root_keys: &str) -> String {
    if path == root_keys {
        return "root".into();
    }
    path.strip_suffix(AUTHORIZED_KEYS)
        .map(|home| home.trim_end_matches('/'))
        .and_then(|home| home.rsplit('/').next())
        .unwrap_or(path)
        .to_string()
}

pub fn redact_url(text: &str, url: &str) -> String {
    match url.split_once('@') {
        Some((credentials, _)) if credentials.contains("://") => {
            let scheme_end = credentials.find("://").map(|i| i + 3).unwrap_or(0);
            let public = format!(
                "{}{}",
                &credentials[..scheme_end],
                &url[credentials.len() + 1..]
            );
            text.replace(url, &public)
        }
        _ => text.to_string(),
    }
}

/// The credential rides in git's environment, never in the URL or on the command line.
fn git_env(token: Option<&str>) -> Vec<(&'static str, String)> {
    use base64::Engine;
    let mut env: Vec<(&str, String)> = GIT_ENV.iter().map(|(k, v)| (*k, v.to_string())).collect();
    if let Some(token) = token {
        let basic =
            base64::engine::general_purpose::STANDARD.encode(format!("x-access-token:{token}"));
        env.push(("GIT_CONFIG_COUNT", "1".into()));
        env.push(("GIT_CONFIG_KEY_0", "http.extraHeader".into()));
        env.push((
            "GIT_CONFIG_VALUE_0",
            format!("Authorization: Basic {basic}"),
        ));
    }
    env
}

/// `apt-cache policy` prints nothing for an unknown name and `Candidate: (none)` for one that
/// is known but not installable.
pub fn package_has_candidate(policy: &str, name: &str) -> bool {
    let mut lines = policy.lines().map(str::trim);
    lines.next() == Some(&format!("{name}:"))
        && lines
            .find_map(|l| l.strip_prefix("Candidate:"))
            .is_some_and(|c| c.trim() != "(none)")
}

fn redacted(result: Result<String, PlatformError>, url: &str) -> Result<(), PlatformError> {
    match result {
        Ok(_) => Ok(()),
        Err(PlatformError::Command { cmd, code, stderr }) => Err(PlatformError::Command {
            cmd: redact_url(&cmd, url),
            code,
            stderr: redact_url(&stderr, url),
        }),
        Err(other) => Err(other),
    }
}

fn tolerate(result: Result<String, PlatformError>, exit: i32) -> Result<(), PlatformError> {
    match result {
        Ok(_) => Ok(()),
        Err(PlatformError::Command { code, .. }) if code == exit => Ok(()),
        Err(e) => Err(e),
    }
}

fn absent_tool(result: Result<String, PlatformError>) -> Result<Option<String>, PlatformError> {
    match result {
        Ok(out) => Ok(Some(out)),
        Err(PlatformError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn authorized_keys_script(root_keys: &str, homes: &str) -> String {
    format!(
        "for f in '{root_keys}' '{homes}'/*/{AUTHORIZED_KEYS}; do [ -f \"$f\" ] && echo \"{KEYS_FILE_MARK}$f\" && ssh-keygen -lf \"$f\"; done; exit 0"
    )
}

fn ignore_missing(result: std::io::Result<()>) -> Result<(), PlatformError> {
    match result {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        other => Ok(other?),
    }
}

fn fetch_apt_key_argv<'a>(key_url: &'a str, out: &'a str) -> Vec<&'a str> {
    vec![
        "curl",
        "-fsSL",
        "--proto",
        "=https",
        "--proto-redir",
        "=https",
        "--connect-timeout",
        "15",
        "--max-time",
        "30",
        key_url,
        "-o",
        out,
    ]
}

fn atomic_write(path: &Path, contents: &str, mode: u32) -> Result<(), PlatformError> {
    let dir = path.parent().unwrap_or(Path::new("/"));
    std::fs::create_dir_all(dir)?;
    let tmp = dir.join(format!(
        ".{}.ferrum-tmp",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("file")
    ));
    ignore_missing(std::fs::remove_file(&tmp))?;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(&tmp)?;
    file.set_permissions(std::fs::Permissions::from_mode(mode))?;
    file.write_all(contents.as_bytes())?;
    drop(file);
    std::fs::rename(&tmp, path)?;
    Ok(())
}

impl Platform for Ubuntu {
    fn resolve_package(&self, name: &str) -> Vec<String> {
        if name == "libicu" {
            let codename = std::fs::read_to_string(OS_RELEASE)
                .ok()
                .and_then(|text| crate::parse_os_release(&text))
                .map(|os| os.codename)
                .unwrap_or_default();
            return vec![icu_package(&codename).to_string()];
        }
        vec![name.to_string()]
    }

    fn install_packages(&self, names: &[&str]) -> Result<(), PlatformError> {
        let mut argv = vec![
            "apt-get",
            "install",
            "-y",
            "-o",
            "DPkg::Lock::Timeout=120",
            "--no-install-recommends",
        ];
        argv.extend_from_slice(names);
        exec::run_env(&argv, &APT_ENV).map(|_| ())
    }

    fn upgrade_packages(&self, names: &[&str]) -> Result<(), PlatformError> {
        if names.is_empty() {
            return Ok(());
        }
        let mut argv = vec![
            "apt-get",
            "install",
            "-y",
            "--only-upgrade",
            "-o",
            "DPkg::Lock::Timeout=120",
            "-o",
            "Dpkg::Options::=--force-confdef",
            "-o",
            "Dpkg::Options::=--force-confold",
            "--no-install-recommends",
        ];
        argv.extend_from_slice(names);
        exec::run_env(&argv, &APT_ENV).map(|_| ())
    }

    fn installed_packages(&self, names: &[&str]) -> Result<Vec<String>, PlatformError> {
        let listing = exec::run(&["dpkg-query", "-W", "-f", "${Package} ${db:Status-Status}\n"])?;
        Ok(listing
            .lines()
            .filter_map(|line| line.split_once(' '))
            .filter(|(name, status)| *status == "installed" && names.contains(name))
            .map(|(name, _)| name.to_string())
            .collect())
    }

    fn remove_packages(&self, names: &[&str]) -> Result<(), PlatformError> {
        let mut argv = vec![
            "apt-get",
            "remove",
            "-y",
            "-o",
            "DPkg::Lock::Timeout=120",
            "--auto-remove",
        ];
        argv.extend_from_slice(names);
        exec::run_env(&argv, &APT_ENV).map(|_| ())
    }

    fn add_apt_repo(&self, name: &str, key_url: &str, repo: &str) -> Result<(), PlatformError> {
        self.fetch_apt_key(name, key_url)?;
        self.write_apt_source(name, repo)?;
        self.apt_update()
    }

    fn apt_sources(&self) -> Result<Vec<AptSource>, PlatformError> {
        read_apt_sources(self)
    }

    fn write_apt_source(&self, name: &str, line: &str) -> Result<(), PlatformError> {
        let keyring = find_keyring(self, name);
        let list = apt_list_path(name);
        let contents = format!("deb [signed-by={}] {line}\n", keyring.display());
        atomic_write(&list, &contents, 0o644)
    }

    fn fetch_apt_key(&self, name: &str, key_url: &str) -> Result<(), PlatformError> {
        let keyring = keyring_path(name);
        std::fs::create_dir_all(KEYRING_DIR)?;
        let tmp = Path::new(KEYRING_DIR).join(format!(".{name}.asc.ferrum-tmp"));
        ignore_missing(std::fs::remove_file(&tmp))?;
        let tmp_str = tmp.to_string_lossy();
        let argv = fetch_apt_key_argv(key_url, &tmp_str);
        if let Err(e) = exec::run(&argv) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
        if let Err(e) = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o644)) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e.into());
        }
        std::fs::rename(&tmp, &keyring)?;
        Ok(())
    }

    fn apt_update(&self) -> Result<(), PlatformError> {
        exec::run_env(
            &["apt-get", "update", "-o", "DPkg::Lock::Timeout=120"],
            &APT_ENV,
        )
        .map(|_| ())
    }

    fn service(&self, action: ServiceAction, unit: &str) -> Result<(), PlatformError> {
        let argv = match action {
            ServiceAction::DaemonReload => vec!["systemctl", "daemon-reload"],
            ServiceAction::EnableNow => vec!["systemctl", "enable", "--now", unit],
            ServiceAction::DisableNow => vec!["systemctl", "disable", "--now", unit],
            ServiceAction::ResetFailed => vec!["systemctl", "reset-failed", unit],
            other => vec!["systemctl", other.as_str(), unit],
        };
        exec::run(&argv).map(|_| ())
    }

    fn service_is_active(&self, unit: &str) -> bool {
        exec::status(&["systemctl", "is-active", "--quiet", unit])
    }

    fn port_in_use(&self, port: u16) -> bool {
        std::net::TcpListener::bind(("127.0.0.1", port)).is_err()
    }

    fn write_file(&self, path: &Path, contents: &str, mode: u32) -> Result<(), PlatformError> {
        atomic_write(path, contents, mode)
    }

    fn read_file(&self, path: &Path) -> Result<Option<String>, PlatformError> {
        match std::fs::read_to_string(path) {
            Ok(text) => Ok(Some(text)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    fn file_exists(&self, path: &Path) -> bool {
        path.exists()
    }

    fn remove_file(&self, path: &Path) -> Result<(), PlatformError> {
        ignore_missing(std::fs::remove_file(path))
    }

    fn make_dirs(&self, path: &Path, mode: u32) -> Result<(), PlatformError> {
        std::fs::create_dir_all(path)?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
        Ok(())
    }

    fn remove_tree(&self, path: &Path) -> Result<(), PlatformError> {
        ignore_missing(std::fs::remove_dir_all(path))
    }

    fn chown_tree(&self, path: &Path, user: &str) -> Result<(), PlatformError> {
        let owner = format!("{user}:{user}");
        exec::run(&["chown", "-R", &owner, &path.to_string_lossy()]).map(|_| ())
    }

    fn chown(&self, path: &Path, user: &str) -> Result<(), PlatformError> {
        let owner = format!("{user}:{user}");
        exec::run(&["chown", "-h", &owner, &path.to_string_lossy()]).map(|_| ())
    }

    fn chmod(&self, path: &Path, mode: u32) -> Result<(), PlatformError> {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
        Ok(())
    }

    fn secure_dir(&self, path: &Path, mode: u32, owner: &str) -> Result<(), PlatformError> {
        std::fs::create_dir_all(path)?;
        if std::fs::symlink_metadata(path)?.file_type().is_symlink() {
            return Err(std::io::Error::other(format!(
                "{} is a link, not a directory",
                path.display()
            ))
            .into());
        }
        self.chown(path, owner)?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
        Ok(())
    }

    fn secure_release(&self, dir: &Path, user: &str) -> Result<(), PlatformError> {
        self.chown_tree(dir, user)?;
        self.group_to_nginx(dir)?;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o750))?;
        Ok(())
    }

    fn group_to_nginx(&self, dir: &Path) -> Result<(), PlatformError> {
        let argv = nginx_group_argv(dir);
        let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
        exec::run(&argv).map(|_| ())
    }

    fn ensure_log_file(&self, path: &Path) -> Result<(), PlatformError> {
        std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .mode(0o640)
            .open(path)?;
        let owner = format!("root:{NGINX_LOG_GROUP}");
        exec::run(&["chown", &owner, &path.to_string_lossy()])?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o640))?;
        let (Some(dir), Some(name)) = (path.parent(), path.file_name().and_then(|n| n.to_str()))
        else {
            return Ok(());
        };
        let rotated = format!("{name}.");
        for entry in std::fs::read_dir(dir)?.flatten() {
            if entry
                .file_name()
                .to_str()
                .is_some_and(|n| n.starts_with(&rotated))
            {
                std::fs::set_permissions(entry.path(), std::fs::Permissions::from_mode(0o640))?;
            }
        }
        Ok(())
    }

    fn package_exists(&self, name: &str) -> Result<bool, PlatformError> {
        let out = exec::run_env(&["apt-cache", "policy", "--", name], &APT_ENV)?;
        Ok(package_has_candidate(&out, name))
    }

    fn kill_user_processes(&self, user: &str) -> Result<(), PlatformError> {
        match exec::run(&["pkill", "-KILL", "-u", user]) {
            Ok(_) => Ok(()),
            Err(PlatformError::Command { code, .. })
                if code == PKILL_NONE || code == PKILL_NO_USER =>
            {
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    fn make_dirs_as(&self, user: &str, path: &Path, mode: u32) -> Result<(), PlatformError> {
        let mode = format!("{mode:o}");
        exec::run(&[
            "runuser",
            "-u",
            user,
            "--",
            "mkdir",
            "-p",
            "-m",
            &mode,
            &path.to_string_lossy(),
        ])
        .map(|_| ())
    }

    fn symlink_as(&self, user: &str, target: &Path, link: &Path) -> Result<(), PlatformError> {
        exec::run(&[
            "runuser",
            "-u",
            user,
            "--",
            "ln",
            "-sfn",
            &target.to_string_lossy(),
            &link.to_string_lossy(),
        ])
        .map(|_| ())
    }

    fn user_exists(&self, name: &str) -> bool {
        exec::status(&["getent", "passwd", name])
    }

    fn create_system_user(&self, name: &str, home: &Path) -> Result<(), PlatformError> {
        let home = home.to_string_lossy();
        exec::run(&[
            "useradd",
            "--system",
            "--home-dir",
            &home,
            "--no-create-home",
            "--shell",
            NOLOGIN,
            "--user-group",
            name,
        ])
        .map(|_| ())
    }

    fn remove_system_user(&self, name: &str) -> Result<(), PlatformError> {
        tolerate(exec::run(&["userdel", name]), USERDEL_MISSING)
    }

    fn extract_tar_gz(
        &self,
        archive: &[u8],
        dest: &Path,
        strip_components: u32,
    ) -> Result<(), PlatformError> {
        Ok(crate::archive::extract_tar_gz(
            archive,
            dest,
            strip_components,
        )?)
    }

    fn extract_zip(
        &self,
        archive: &[u8],
        dest: &Path,
        strip_components: u32,
    ) -> Result<(), PlatformError> {
        Ok(crate::archive::extract_zip(
            archive,
            dest,
            strip_components,
        )?)
    }

    fn run_installer(
        &self,
        script: &Path,
        args: &[&str],
        env: &[(&str, &str)],
    ) -> Result<String, PlatformError> {
        let script = script.to_string_lossy();
        let mut argv = vec!["bash", &script];
        argv.extend_from_slice(args);
        exec::run_env(&argv, env)
    }

    fn cpu_has(&self, flag: &str) -> bool {
        std::fs::read_to_string(CPUINFO)
            .map(|text| cpu_flags_have(&text, flag))
            .unwrap_or(false)
    }

    fn postgres_sql(&self, database: &str, sql: &str) -> Result<String, PlatformError> {
        exec::run_with_stdin(
            &[
                "runuser",
                "-u",
                PG_USER,
                "--",
                "psql",
                "-X",
                "-q",
                "-A",
                "-t",
                "-v",
                "ON_ERROR_STOP=1",
                "-d",
                database,
            ],
            sql,
        )
    }

    fn postgres_major_installed(&self) -> Option<u32> {
        let entries = std::fs::read_dir(PG_CONF_DIR).ok()?;
        installed_pg_majors(
            entries
                .flatten()
                .filter_map(|e| e.file_name().to_str().map(str::to_string)),
            |major| {
                Path::new(PG_CONF_DIR)
                    .join(format!("{major}/main"))
                    .is_dir()
            },
        )
    }

    fn postgres_dump(&self, database: &str, to: &Path) -> Result<(), PlatformError> {
        let to = to.to_string_lossy();
        exec::run(&[
            "runuser", "-u", PG_USER, "--", "pg_dump", "-Fc", "-f", &to, database,
        ])
        .map(|_| ())
    }

    fn postgres_restore_list(&self, from: &Path) -> Result<String, PlatformError> {
        let from = from.to_string_lossy();
        exec::run(&["runuser", "-u", PG_USER, "--", "pg_restore", "-l", &from])
    }

    fn postgres_restore_as(
        &self,
        database: &str,
        role: &str,
        password: &str,
        from: &Path,
        list: Option<&Path>,
        keep_privileges: bool,
    ) -> Result<(), PlatformError> {
        let from = from.to_string_lossy();
        let port = PG_PORT.to_string();
        let list = list.map(|l| l.to_string_lossy().to_string());
        let mut argv = vec![
            "pg_restore",
            "--single-transaction",
            "--exit-on-error",
            "--no-owner",
        ];
        if !keep_privileges {
            argv.push("--no-privileges");
        }
        if let Some(list) = &list {
            argv.extend(["-L", list]);
        }
        argv.extend([
            "-h", PG_HOST, "-p", &port, "-U", role, "-d", database, &from,
        ]);
        exec::run_env(
            &argv,
            &[("PGPASSWORD", password), ("PGAPPNAME", PG_APPLICATION_NAME)],
        )
        .map(|_| ())
    }

    fn postgres_restore_sql_as(
        &self,
        database: &str,
        role: &str,
        password: &str,
        from: &Path,
    ) -> Result<(), PlatformError> {
        let from = from.to_string_lossy();
        let port = PG_PORT.to_string();
        exec::run_env(
            &[
                "psql",
                "-X",
                "-q",
                "-1",
                "-v",
                "ON_ERROR_STOP=1",
                "-h",
                PG_HOST,
                "-p",
                &port,
                "-U",
                role,
                "-d",
                database,
                "-f",
                &from,
            ],
            &[("PGPASSWORD", password), ("PGAPPNAME", PG_APPLICATION_NAME)],
        )
        .map(|_| ())
    }

    fn git_clone(
        &self,
        url: &str,
        git_ref: Option<&str>,
        dest: &Path,
        depth: u32,
        token: Option<&str>,
    ) -> Result<(), PlatformError> {
        if url.starts_with('-') || git_ref.is_some_and(|r| r.starts_with('-')) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "refused an option-like git argument",
            )
            .into());
        }
        let depth = depth.to_string();
        let dest = dest.to_string_lossy();
        let mut argv = vec![
            "git",
            "clone",
            "--quiet",
            "--depth",
            &depth,
            "--single-branch",
        ];
        if let Some(git_ref) = git_ref {
            argv.extend(["--branch", git_ref]);
        }
        argv.extend(["--", url, &dest]);
        let env = git_env(token);
        let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
        redacted(exec::run_env(&argv, &env), url)
    }

    fn git_checkout(
        &self,
        dir: &Path,
        commit_sha: &str,
        token: Option<&str>,
    ) -> Result<(), PlatformError> {
        if commit_sha.starts_with('-') {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "refused an option-like git argument",
            )
            .into());
        }
        let dir = dir.to_string_lossy();
        let env = git_env(token);
        let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
        exec::run_env(
            &[
                "git", "-C", &dir, "fetch", "--quiet", "--depth", "1", "--", "origin", commit_sha,
            ],
            &env,
        )?;
        exec::run_env(
            &[
                "git", "-C", &dir, "checkout", "--quiet", "--detach", commit_sha, "--",
            ],
            &GIT_ENV,
        )
        .map(|_| ())
    }

    fn git_head(&self, dir: &Path) -> Result<String, PlatformError> {
        let dir = dir.to_string_lossy();
        exec::run_env(&["git", "-C", &dir, "rev-parse", "HEAD"], &GIT_ENV)
            .map(|out| out.trim().to_string())
    }

    fn run_scoped(
        &self,
        spec: &RunSpec,
        on_line: &mut dyn FnMut(Stream, &str),
    ) -> Result<Exit, PlatformError> {
        let argv = scope_argv(spec);
        let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
        let env: Vec<(&str, &str)> = spec
            .env
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let scope = scope_unit(&spec.unit);
        let kill = ["systemctl", "kill", "--signal=KILL", &scope];
        let exit = exec::run_streaming(
            &Spawn {
                argv: &argv,
                env: &env,
                clear_env: true,
                cwd: Some(&spec.cwd),
                timeout: Some(spec.timeout),
                on_timeout: Some(&kill),
                stop: None,
            },
            on_line,
        );
        let _ = exec::run(&["systemctl", "stop", &scope]);
        exit
    }

    fn journal_tail(&self, unit: &str, lines: u32) -> Result<Vec<JournalLine>, PlatformError> {
        let lines = lines.to_string();
        let argv = journal_argv(unit, &lines, false);
        let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
        let out = exec::run(&argv)?;
        Ok(out.lines().filter_map(parse_journal_line).collect())
    }

    fn journal_follow(
        &self,
        unit: &str,
        lines: u32,
        on_line: &mut dyn FnMut(JournalLine),
        stopped: &dyn Fn() -> bool,
    ) -> Result<(), PlatformError> {
        let lines = lines.to_string();
        let argv = journal_argv(unit, &lines, true);
        let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
        exec::run_streaming(
            &Spawn {
                argv: &argv,
                env: &[],
                clear_env: false,
                cwd: None,
                timeout: None,
                on_timeout: None,
                stop: Some(stopped),
            },
            &mut |stream, line| {
                if stream == Stream::Stdout
                    && let Some(parsed) = parse_journal_line(line)
                {
                    on_line(parsed);
                }
            },
        )?;
        Ok(())
    }

    fn cgroup_stats(&self, unit: &str) -> Result<Option<CgroupStats>, PlatformError> {
        let dir = Path::new(CGROUP_SYSTEM_SLICE).join(format!("{unit}.service"));
        let current = match std::fs::read_to_string(dir.join("memory.current")) {
            Ok(text) => text.trim().parse().unwrap_or(0),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let peak = std::fs::read_to_string(dir.join("memory.peak"))
            .ok()
            .and_then(|text| text.trim().parse().ok())
            .unwrap_or(current);
        let cpu = std::fs::read_to_string(dir.join("cpu.stat"))
            .ok()
            .and_then(|text| parse_cpu_stat_usec(&text))
            .unwrap_or(0);
        Ok(Some(CgroupStats {
            memory_current: current,
            memory_peak: peak,
            cpu_usage_usec: cpu,
        }))
    }

    fn proc_stat(&self) -> Result<ProcStat, PlatformError> {
        let text = std::fs::read_to_string(PROC_STAT)?;
        Ok(parse_proc_stat(&text).unwrap_or(ProcStat {
            busy_ticks: 0,
            total_ticks: 0,
        }))
    }

    fn proc_meminfo(&self) -> Result<MemInfo, PlatformError> {
        let text = std::fs::read_to_string(PROC_MEMINFO)?;
        let field = |name| parse_meminfo_kb(&text, name).unwrap_or(0);
        Ok(MemInfo {
            total_kb: field("MemTotal"),
            available_kb: field("MemAvailable"),
            swap_total_kb: field("SwapTotal"),
            swap_free_kb: field("SwapFree"),
        })
    }

    fn uptime_secs(&self) -> Result<u64, PlatformError> {
        let text = std::fs::read_to_string(PROC_UPTIME)?;
        Ok(parse_uptime_secs(&text).unwrap_or(0))
    }

    fn cpu_count(&self) -> usize {
        std::thread::available_parallelism()
            .map(usize::from)
            .unwrap_or(1)
    }

    fn net_bytes(&self) -> Result<(u64, u64), PlatformError> {
        let text = std::fs::read_to_string(PROC_NET_DEV)?;
        Ok(parse_net_dev(&text))
    }

    fn disk_usage(&self, path: &Path) -> Result<DiskUsage, PlatformError> {
        let out = exec::run(&["df", "--output=used,size", "-B1", &path.to_string_lossy()])?;
        Ok(parse_df_used_size(&out).unwrap_or(DiskUsage {
            used_bytes: 0,
            total_bytes: 0,
        }))
    }

    fn tail_file(&self, path: &Path, lines: u32) -> Result<Vec<String>, PlatformError> {
        let file = match std::fs::File::open(path) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e.into()),
        };
        tail_lines(file, lines as usize)
    }

    fn symlink_swap(&self, target: &Path, link: &Path) -> Result<(), PlatformError> {
        let tmp = link.with_extension("tmp");
        ignore_missing(std::fs::remove_file(&tmp))?;
        std::os::unix::fs::symlink(target, &tmp)?;
        std::fs::rename(&tmp, link)?;
        Ok(())
    }

    fn read_link(&self, link: &Path) -> Result<Option<PathBuf>, PlatformError> {
        match std::fs::read_link(link) {
            Ok(target) => Ok(Some(target)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    fn list_dir(&self, dir: &Path) -> Result<Vec<String>, PlatformError> {
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e.into()),
        };
        let mut names: Vec<String> = entries
            .flatten()
            .filter_map(|e| e.file_name().to_str().map(str::to_string))
            .collect();
        names.sort();
        Ok(names)
    }

    fn disk_free_bytes(&self, path: &Path) -> Result<u64, PlatformError> {
        let out = exec::run(&["df", "--output=avail", "-B1", &path.to_string_lossy()])?;
        Ok(parse_df_avail(&out).unwrap_or(0))
    }

    fn nginx_test(&self) -> Result<(), PlatformError> {
        exec::run(&["nginx", "-t"]).map(|_| ())
    }

    fn total_memory_kb(&self) -> Result<u64, PlatformError> {
        let text = std::fs::read_to_string("/proc/meminfo")?;
        Ok(parse_meminfo_kb(&text, "MemTotal").unwrap_or(0))
    }

    fn swap_total_kb(&self) -> Result<u64, PlatformError> {
        let text = std::fs::read_to_string("/proc/meminfo")?;
        Ok(parse_meminfo_kb(&text, "SwapTotal").unwrap_or(0))
    }

    fn create_swapfile(&self, path: &Path, size_mb: u64) -> Result<(), PlatformError> {
        let p = path.to_string_lossy().to_string();
        if exec::run(&["fallocate", "-l", &format!("{size_mb}M"), &p]).is_err() {
            exec::run(&[
                "dd",
                "if=/dev/zero",
                &format!("of={p}"),
                "bs=1M",
                &format!("count={size_mb}"),
            ])?;
        }
        exec::run(&["chmod", "600", &p])?;
        exec::run(&["mkswap", &p])?;
        exec::run(&["swapon", &p])?;

        let fstab = std::fs::read_to_string(FSTAB).unwrap_or_default();
        if !fstab
            .lines()
            .any(|l| l.split_whitespace().next() == Some(&p))
        {
            let mut updated = fstab;
            if !updated.is_empty() && !updated.ends_with('\n') {
                updated.push('\n');
            }
            updated.push_str(&format!("{p} none swap sw 0 0\n"));
            atomic_write(Path::new(FSTAB), &updated, 0o644)?;
        }
        Ok(())
    }

    fn set_sysctl(&self, key: &str, value: &str) -> Result<(), PlatformError> {
        exec::run(&["sysctl", "-w", &format!("{key}={value}")])?;
        let existing = std::fs::read_to_string(SYSCTL_FILE).unwrap_or_default();
        atomic_write(
            Path::new(SYSCTL_FILE),
            &upsert_conf_line(&existing, key, value),
            0o644,
        )
    }

    fn ufw_status(&self) -> Result<Option<Vec<FirewallRule>>, PlatformError> {
        Ok(absent_tool(exec::run(&["ufw", "status", "verbose"]))?
            .and_then(|out| parse_ufw_status(&out)))
    }

    fn ufw_apply(&self, allow: &[&str]) -> Result<(), PlatformError> {
        exec::run(&["ufw", "default", "deny", "incoming"])?;
        exec::run(&["ufw", "default", "allow", "outgoing"])?;
        for rule in allow {
            exec::run(&["ufw", "allow", rule])?;
        }
        Ok(())
    }

    fn ufw_add(&self, rule: &FirewallRule) -> Result<(), PlatformError> {
        exec::run(&ufw_add_argv(rule)).map(|_| ())
    }

    fn ufw_delete(&self, rule: &FirewallRule) -> Result<(), PlatformError> {
        let argv = ufw_delete_argv(rule);
        let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
        if exec::run(&argv)?.contains(UFW_NOT_DELETED) {
            return Err(PlatformError::Command {
                cmd: argv.join(" "),
                code: 0,
                stderr: UFW_NOT_DELETED.into(),
            });
        }
        Ok(())
    }

    fn ufw_app_ports(&self, profile: &str) -> Result<Vec<String>, PlatformError> {
        exec::run(&["ufw", "app", "info", profile]).map(|out| parse_ufw_app_ports(&out))
    }

    fn ufw_enable(&self) -> Result<(), PlatformError> {
        exec::run(&["ufw", "--force", "enable"]).map(|_| ())
    }

    fn iptables_restore(&self, rules: &str) -> Result<(), PlatformError> {
        exec::run_with_stdin(&["iptables-restore"], rules).map(|_| ())
    }

    fn iptables_flush(&self) -> Result<(), PlatformError> {
        exec::run(&["iptables", "-F"])?;
        exec::run(&["iptables", "-X"]).map(|_| ())
    }

    fn ip6tables_restore(&self, rules: &str) -> Result<(), PlatformError> {
        exec::run_with_stdin(&["ip6tables-restore"], rules).map(|_| ())
    }

    fn ip6tables_flush(&self) -> Result<(), PlatformError> {
        exec::run(&["ip6tables", "-F"])?;
        exec::run(&["ip6tables", "-X"]).map(|_| ())
    }

    fn fail2ban_jails(&self) -> Result<Vec<String>, PlatformError> {
        let out = exec::run(&["fail2ban-client", "status"])?;
        Ok(parse_fail2ban_jails(&out))
    }

    fn fail2ban_bans(&self, jail: &str) -> Result<Vec<Ban>, PlatformError> {
        let out = exec::run(&["fail2ban-client", "get", jail, "banip", "--with-time"])?;
        Ok(parse_fail2ban_banip(&out, jail))
    }

    fn fail2ban_unban(&self, jail: &str, ip: &str) -> Result<(), PlatformError> {
        exec::run(&["fail2ban-client", "set", jail, "unbanip", ip]).map(|_| ())
    }

    fn fail2ban_check(&self) -> Result<(), PlatformError> {
        exec::run(&["fail2ban-client", "-t"]).map(|_| ())
    }

    fn sshd_effective(&self) -> Result<Sshd, PlatformError> {
        let _ = self.make_dirs(Path::new(RUN_SSHD), 0o755);
        let out = exec::run(&["sshd", "-T"])?;
        Ok(parse_sshd_t(&out))
    }

    fn sshd_test(&self) -> Result<(), PlatformError> {
        exec::run(&["sshd", "-t"]).map(|_| ())
    }

    /// Read through a transient unit: the daemon's own `ProtectHome` hides these files from it.
    fn authorized_keys(&self) -> Result<Vec<KeyFingerprint>, PlatformError> {
        let script = authorized_keys_script(ROOT_AUTHORIZED_KEYS, HOME_DIR);
        let out = exec::run(&[
            "systemd-run",
            "--pipe",
            "--wait",
            "--quiet",
            "--collect",
            SH,
            "-c",
            &script,
        ])?;
        Ok(parse_authorized_keys(&out, ROOT_AUTHORIZED_KEYS))
    }

    fn self_check(&self, binary: &Path) -> Result<String, PlatformError> {
        let binary = binary.to_string_lossy();
        let argv = [binary.as_ref(), "--self-check"];
        let mut out = String::new();
        let mut err = String::new();
        let exit = exec::run_streaming(
            &Spawn {
                argv: &argv,
                env: &[],
                clear_env: false,
                cwd: None,
                timeout: Some(SELF_CHECK_TIMEOUT),
                on_timeout: None,
                stop: None,
            },
            &mut |stream, line| {
                let sink = match stream {
                    Stream::Stdout => &mut out,
                    Stream::Stderr => &mut err,
                };
                sink.push_str(line);
                sink.push('\n');
            },
        )?;
        match exit {
            Exit::Code(0) => Ok(out.trim().to_string()),
            Exit::Code(code) => Err(PlatformError::Command {
                cmd: argv.join(" "),
                code,
                stderr: err.trim().to_string(),
            }),
            Exit::Killed { signal } => Err(PlatformError::Command {
                cmd: argv.join(" "),
                code: -1,
                stderr: format!("killed by signal {signal}"),
            }),
            Exit::TimedOut => Err(PlatformError::Command {
                cmd: argv.join(" "),
                code: -1,
                stderr: format!("no answer within {} seconds", SELF_CHECK_TIMEOUT.as_secs()),
            }),
        }
    }

    fn install_binary(&self, from: &Path, to: &Path) -> Result<(), PlatformError> {
        let new = to.with_extension("new");
        let prev = to.with_extension("prev");
        std::fs::copy(from, &new)?;
        std::fs::set_permissions(&new, std::fs::Permissions::from_mode(0o755))?;
        ignore_missing(std::fs::rename(to, &prev))?;
        if let Err(e) = std::fs::rename(&new, to) {
            let _ = std::fs::rename(&prev, to);
            let _ = std::fs::remove_file(&new);
            return Err(e.into());
        }
        Ok(())
    }

    fn restart_later(&self, unit: &str) -> Result<(), PlatformError> {
        exec::run(&[
            "systemd-run",
            "--on-active=1s",
            &format!("--unit={unit}-restart"),
            "--collect",
            "systemctl",
            "restart",
            unit,
        ])
        .map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn executable(dir: &Path, name: &str, script: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[test]
    fn a_write_never_follows_a_link_planted_at_its_temporary_name() {
        let dir = tempfile::tempdir().unwrap();
        let victim = dir.path().join("victim");
        std::fs::write(&victim, "untouched").unwrap();
        std::os::unix::fs::symlink(&victim, dir.path().join("..env.ferrum-tmp")).unwrap();
        let env = dir.path().join(".env");
        std::os::unix::fs::symlink(&victim, &env).unwrap();

        atomic_write(&env, "SECRET=x\n", 0o600).unwrap();

        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "untouched");
        let meta = std::fs::symlink_metadata(&env).unwrap();
        assert!(meta.file_type().is_file());
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::read_to_string(&env).unwrap(), "SECRET=x\n");
    }

    #[test]
    fn a_secured_directory_that_is_a_link_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let elsewhere = dir.path().join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        std::fs::set_permissions(&elsewhere, std::fs::Permissions::from_mode(0o700)).unwrap();
        let shared = dir.path().join("shared");
        std::os::unix::fs::symlink(&elsewhere, &shared).unwrap();

        let e = Ubuntu.secure_dir(&shared, 0o750, "nobody").unwrap_err();

        assert!(e.to_string().contains("is a link"), "{e}");
        let mode = std::fs::metadata(&elsewhere).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
    }

    #[test]
    fn a_self_check_returns_what_the_binary_printed_or_why_it_failed() {
        let dir = tempfile::tempdir().unwrap();
        let good = executable(
            dir.path(),
            "good",
            "#!/bin/sh\n[ \"$1\" = --self-check ] || exit 9\necho 'ferrum 9.9.9 (build x, commit y)'\n",
        );
        assert_eq!(
            Ubuntu.self_check(&good).unwrap(),
            "ferrum 9.9.9 (build x, commit y)"
        );

        let bad = executable(
            dir.path(),
            "bad",
            "#!/bin/sh\necho 'no such data dir' >&2\nexit 3\n",
        );
        match Ubuntu.self_check(&bad).unwrap_err() {
            PlatformError::Command { code, stderr, .. } => {
                assert_eq!(code, 3);
                assert_eq!(stderr, "no such data dir");
            }
            other => panic!("{other}"),
        }
    }

    #[test]
    fn installing_a_binary_keeps_the_previous_one_and_replaces_it_next_time() {
        let dir = tempfile::tempdir().unwrap();
        let to = dir.path().join("ferrum");
        std::fs::write(&to, b"first").unwrap();
        let staged = dir.path().join("update").join("ferrum");
        std::fs::create_dir_all(staged.parent().unwrap()).unwrap();
        std::fs::write(&staged, b"second").unwrap();

        Ubuntu.install_binary(&staged, &to).unwrap();
        assert_eq!(std::fs::read(&to).unwrap(), b"second");
        assert_eq!(std::fs::read(to.with_extension("prev")).unwrap(), b"first");
        assert_eq!(
            std::fs::metadata(&to).unwrap().permissions().mode() & 0o777,
            0o755
        );
        assert!(!to.with_extension("new").exists());
        assert!(staged.exists(), "the staged copy is the caller's to remove");

        std::fs::write(&staged, b"third").unwrap();
        Ubuntu.install_binary(&staged, &to).unwrap();
        assert_eq!(std::fs::read(&to).unwrap(), b"third");
        assert_eq!(std::fs::read(to.with_extension("prev")).unwrap(), b"second");
    }

    #[test]
    fn a_first_install_has_no_previous_binary_to_keep() {
        let dir = tempfile::tempdir().unwrap();
        let to = dir.path().join("ferrum");
        let staged = dir.path().join("staged");
        std::fs::write(&staged, b"only").unwrap();
        Ubuntu.install_binary(&staged, &to).unwrap();
        assert_eq!(std::fs::read(&to).unwrap(), b"only");
        assert!(!to.with_extension("prev").exists());
    }

    const MEMINFO: &str = "MemTotal:        2035440 kB\nMemFree:          123456 kB\nSwapTotal:             0 kB\nSwapFree:              0 kB\n";

    #[test]
    fn reads_memory_and_swap_totals() {
        assert_eq!(parse_meminfo_kb(MEMINFO, "MemTotal"), Some(2_035_440));
        assert_eq!(parse_meminfo_kb(MEMINFO, "SwapTotal"), Some(0));
        assert_eq!(parse_meminfo_kb(MEMINFO, "Nope"), None);
    }

    #[test]
    fn memfree_is_not_mistaken_for_memtotal() {
        assert_eq!(parse_meminfo_kb(MEMINFO, "MemFree"), Some(123_456));
    }

    #[test]
    fn sysctl_upsert_replaces_rather_than_appends() {
        let first = upsert_conf_line("", "vm.swappiness", "10");
        let second = upsert_conf_line(&first, "vm.swappiness", "20");
        assert_eq!(second, "vm.swappiness = 20\n");
    }

    #[test]
    fn icu_follows_the_release_and_falls_back_to_the_dev_package() {
        assert_eq!(icu_package("resolute"), "libicu78");
        assert_eq!(icu_package("noble"), "libicu74");
        assert_eq!(icu_package("jammy"), "libicu70");
        assert_eq!(icu_package("plucky"), "libicu-dev");
    }

    #[test]
    fn cpu_flags_are_matched_whole() {
        let info = "processor\t: 0\nflags\t\t: fpu sse4_2 avx avx2 sha_ni\n";
        assert!(cpu_flags_have(info, "avx2"));
        assert!(!cpu_flags_have(info, "avx512f"));
        assert!(!cpu_flags_have(info, "av"));
    }

    #[test]
    fn a_missing_user_on_userdel_is_not_an_error_but_other_failures_are() {
        let missing = Err(PlatformError::Command {
            cmd: "userdel".into(),
            code: USERDEL_MISSING,
            stderr: "does not exist".into(),
        });
        assert!(tolerate(missing, USERDEL_MISSING).is_ok());
        let syntax = Err(PlatformError::Command {
            cmd: "userdel".into(),
            code: 2,
            stderr: "invalid".into(),
        });
        assert!(tolerate(syntax, USERDEL_MISSING).is_err());
    }

    #[test]
    fn a_user_that_no_longer_exists_has_no_processes_to_kill() {
        Ubuntu
            .kill_user_processes("ferrum-nobody-was-ever-called-this")
            .unwrap();
    }

    #[test]
    fn removing_what_is_already_gone_succeeds() {
        let dir = tempfile::tempdir().unwrap();
        assert!(Ubuntu.remove_file(&dir.path().join("nope")).is_ok());
        assert!(Ubuntu.remove_tree(&dir.path().join("nope")).is_ok());
    }

    #[test]
    fn repository_lines_and_cluster_paths_follow_the_codename_and_the_major() {
        assert_eq!(
            pgdg_repo_line("noble"),
            "https://apt.postgresql.org/pub/repos/apt noble-pgdg main"
        );
        assert_eq!(
            redis_repo_line("jammy"),
            "https://packages.redis.io/deb jammy main"
        );
        assert_eq!(
            pg_conf_path(18),
            Path::new("/etc/postgresql/18/main/conf.d/ferrum.conf")
        );
        assert_eq!(pg_cluster_unit(18), "postgresql@18-main");
    }

    #[test]
    fn the_newest_cluster_with_a_main_instance_is_the_installed_major() {
        let entries = ["16", "18", "lost+found", "19"].map(String::from);
        assert_eq!(
            installed_pg_majors(entries.clone().into_iter(), |m| m != 19),
            Some(18)
        );
        assert_eq!(installed_pg_majors(entries.into_iter(), |_| false), None);
    }

    fn spec(command: &str) -> RunSpec {
        RunSpec {
            unit: "ferrum-build-ledger-1".into(),
            user: "ferrum-ledger".into(),
            cwd: PathBuf::from("/var/lib/ferrum/apps/ledger/releases/r1"),
            command: command.into(),
            env: vec![("PATH".into(), "/bin".into())],
            memory_max_mb: 1200,
            cpu_weight: 50,
            io_weight: 50,
            timeout: std::time::Duration::from_secs(60),
        }
    }

    #[test]
    fn a_release_is_grouped_to_the_user_nginx_runs_as() {
        assert_eq!(
            nginx_group_argv(Path::new("/var/lib/ferrum/apps/ledger/releases/r1")),
            [
                "chown",
                "-h",
                ":nginx",
                "/var/lib/ferrum/apps/ledger/releases/r1"
            ]
        );
    }

    #[test]
    fn the_scope_argv_carries_the_limits_and_never_the_command_as_more_than_one_element() {
        let argv = scope_argv(&spec("bun run build && echo 100%"));
        assert_eq!(argv[0], "systemd-run");
        assert!(argv.contains(&"--scope".to_string()));
        assert!(argv.contains(&"--uid=ferrum-ledger".to_string()));
        assert!(argv.contains(&"--unit=ferrum-build-ledger-1".to_string()));
        assert!(argv.windows(2).any(|w| w == ["-p", "MemoryMax=1200M"]));
        assert!(argv.windows(2).any(|w| w == ["-p", "CPUWeight=50"]));
        assert!(argv.windows(2).any(|w| w == ["-p", "SocketBindDeny=any"]));
        let sh = argv.iter().position(|a| a == "/bin/sh").unwrap();
        assert_eq!(argv[sh + 1], "-c");
        assert_eq!(argv[sh + 2], "bun run build && echo 100%");
        assert_eq!(argv.len(), sh + 3);
        assert!(
            !argv.iter().any(|a| a.contains("PATH")),
            "the environment travels on the process, not the command line"
        );
        assert_eq!(
            scope_unit("ferrum-build-ledger-1"),
            "ferrum-build-ledger-1.scope"
        );
    }

    #[test]
    fn df_output_is_read_past_its_header() {
        assert_eq!(
            parse_df_avail("      Avail\n41552420864\n"),
            Some(41_552_420_864)
        );
        assert_eq!(parse_df_avail(""), None);
    }

    #[test]
    fn credentials_are_stripped_from_an_error_that_echoes_the_url() {
        let url = "https://x-access-token:ghs_abc@github.com/irixsoft/ledger.git";
        let text = format!("git clone {url} failed for {url}");
        let clean = redact_url(&text, url);
        assert!(!clean.contains("ghs_abc"), "{clean}");
        assert!(clean.contains("https://github.com/irixsoft/ledger.git"));
        assert_eq!(redact_url("plain", "https://github.com/x.git"), "plain");
    }

    #[test]
    fn git_authenticates_through_its_environment_and_never_the_command_line() {
        let env = git_env(Some("ghs_abc"));
        let joined: Vec<String> = env.iter().map(|(k, v)| format!("{k}={v}")).collect();
        assert!(joined.contains(&"GIT_CONFIG_KEY_0=http.extraHeader".to_string()));
        assert!(
            joined
                .iter()
                .any(|e| e
                    == "GIT_CONFIG_VALUE_0=Authorization: Basic eC1hY2Nlc3MtdG9rZW46Z2hzX2FiYw=="),
            "{joined:?}"
        );
        assert!(!joined.join(" ").contains("ghs_abc"));
        assert_eq!(git_env(None).len(), GIT_ENV.len());
    }

    #[test]
    fn a_package_exists_only_with_an_installable_candidate_under_its_exact_name() {
        let ffmpeg =
            "ffmpeg:\n  Installed: (none)\n  Candidate: 7:6.1.1-3ubuntu5\n  Version table:\n";
        assert!(package_has_candidate(ffmpeg, "ffmpeg"));
        assert!(
            !package_has_candidate(ffmpeg, "ff.*"),
            "a pattern apt expanded is not the package it named"
        );
        assert!(!package_has_candidate(
            "nothing:\n  Installed: (none)\n  Candidate: (none)\n",
            "nothing"
        ));
        assert!(!package_has_candidate("", "nothing"));
    }

    #[test]
    fn a_symlink_swap_is_a_rename_and_listings_are_sorted() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("current");
        std::fs::create_dir(dir.path().join("b")).unwrap();
        std::fs::create_dir(dir.path().join("a")).unwrap();
        Ubuntu.symlink_swap(&dir.path().join("a"), &link).unwrap();
        Ubuntu.symlink_swap(&dir.path().join("b"), &link).unwrap();
        assert_eq!(Ubuntu.read_link(&link).unwrap(), Some(dir.path().join("b")));
        assert_eq!(Ubuntu.read_link(&dir.path().join("nope")).unwrap(), None);
        assert!(!dir.path().join("current.tmp").exists());
        assert_eq!(
            Ubuntu.list_dir(dir.path()).unwrap(),
            vec!["a", "b", "current"]
        );
        assert!(
            Ubuntu
                .list_dir(&dir.path().join("nope"))
                .unwrap()
                .is_empty()
        );
    }

    const JOURNAL: &str = r#"{"PRIORITY":"6","__REALTIME_TIMESTAMP":"1788348289288518","__CURSOR":"s=34b3;i=1c3a8","_BOOT_ID":"ec6f","MESSAGE":"<info>  [1788348289.2882] device (wlp3s0): Activation: successful, device activated.","__SEQNUM":"115624"}"#;

    #[test]
    fn a_journal_line_is_read_with_its_priority_and_microsecond_stamp() {
        let line = parse_journal_line(JOURNAL).unwrap();
        assert_eq!(line.at_usec, 1_788_348_289_288_518);
        assert_eq!(line.priority, 6);
        assert!(line.message.starts_with("<info>  [1788348289.2882] device"));
    }

    #[test]
    fn a_non_utf8_message_arrives_lossy_and_a_missing_priority_is_info() {
        let raw = r#"{"__REALTIME_TIMESTAMP":"1788348290015095","MESSAGE":[104,105,255,33]}"#;
        let line = parse_journal_line(raw).unwrap();
        assert_eq!(line.message, "hi\u{fffd}!");
        assert_eq!(line.priority, 6);
        assert!(parse_journal_line("-- No entries --").is_none());
        assert!(parse_journal_line(r#"{"MESSAGE":"no stamp"}"#).is_none());
    }

    #[test]
    fn the_journal_argv_names_the_unit_the_fields_and_follows_on_request() {
        let argv = journal_argv("ferrum-app-ledger", "200", true);
        assert_eq!(argv[0], "journalctl");
        assert!(argv.windows(2).any(|w| w == ["-u", "ferrum-app-ledger"]));
        assert!(argv.windows(2).any(|w| w == ["-o", "json"]));
        assert!(argv.windows(2).any(|w| w == ["-n", "200"]));
        assert!(argv.contains(&"--no-pager".to_string()));
        assert!(
            argv.contains(&"--all".to_string()),
            "without it a line over 4 KiB arrives as null"
        );
        assert!(
            argv.contains(&"--output-fields=MESSAGE,PRIORITY,__REALTIME_TIMESTAMP".to_string())
        );
        assert_eq!(argv.last().unwrap(), "--follow");
        assert!(!journal_argv("x", "10", false).contains(&"--follow".to_string()));
    }

    #[test]
    fn proc_stat_counts_busy_as_everything_but_idle_and_iowait() {
        let stat = parse_proc_stat(
            "cpu  1373644 872 299553 7623781 58382 81792 24374 0 0 0\ncpu0 1 2 3 4 5 6 7 0 0 0\n",
        )
        .unwrap();
        assert_eq!(stat.total_ticks, 9_462_398);
        assert_eq!(stat.busy_ticks, 9_462_398 - 7_623_781 - 58_382);
        assert!(parse_proc_stat("intr 1 2 3\n").is_none());
    }

    #[test]
    fn cgroup_uptime_and_net_readings_are_parsed_from_what_the_kernel_prints() {
        assert_eq!(
            parse_cpu_stat_usec("usage_usec 283900\nuser_usec 135230\nsystem_usec 148669\n"),
            Some(283_900)
        );
        assert_eq!(parse_uptime_secs("64914.25 76237.82\n"), Some(64_914));
        let dev = "Inter-|   Receive |  Transmit\n face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed\n    lo: 2860571   30270    0    0    0     0          0         0  2860571   30270    0    0    0     0       0          0\nwlp3s0: 11560694   64357    0    0    0     0          0       109 73429128   79395    0    0    0     0       0          0\n";
        assert_eq!(parse_net_dev(dev), (11_560_694, 73_429_128));
        assert_eq!(
            parse_df_used_size("        Used    1B-blocks\n120622612480 248833376256\n"),
            Some(DiskUsage {
                used_bytes: 120_622_612_480,
                total_bytes: 248_833_376_256
            })
        );
    }

    #[test]
    fn a_tail_reads_only_the_end_of_a_large_file() {
        let mut text = String::new();
        for i in 0..50_000 {
            text.push_str(&format!("line {i} with some padding to make it longer\n"));
        }
        let file = std::io::Cursor::new(text.into_bytes());
        let tail = tail_lines(file, 3).unwrap();
        assert_eq!(
            tail,
            vec![
                "line 49997 with some padding to make it longer",
                "line 49998 with some padding to make it longer",
                "line 49999 with some padding to make it longer"
            ]
        );
        let short = tail_lines(std::io::Cursor::new(b"only\ntwo".to_vec()), 5).unwrap();
        assert_eq!(short, vec!["only", "two"]);
        assert!(
            tail_lines(std::io::Cursor::new(Vec::new()), 5)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn the_real_readers_answer_on_this_machine() {
        let stat = Ubuntu.proc_stat().unwrap();
        assert!(stat.total_ticks > stat.busy_ticks);
        let mem = Ubuntu.proc_meminfo().unwrap();
        assert!(mem.total_kb > mem.available_kb);
        assert!(Ubuntu.uptime_secs().unwrap() > 0);
        assert!(Ubuntu.cpu_count() >= 1);
        let disk = Ubuntu.disk_usage(Path::new("/")).unwrap();
        assert!(disk.total_bytes > disk.used_bytes);
        assert_eq!(
            Ubuntu.cgroup_stats("ferrum-app-no-such-unit").unwrap(),
            None
        );
        if exec::status(&["journalctl", "--version"]) {
            assert!(
                Ubuntu
                    .journal_tail("ferrum-app-no-such-unit", 5)
                    .unwrap()
                    .is_empty()
            );
        }
    }

    const UFW_VERBOSE_IRIXCLOUD: &str = "\
Status: active
Logging: on (low)
Default: deny (incoming), allow (outgoing), disabled (routed)
New profiles: skip

To                         Action      From
--                         ------      ----
22/tcp                     ALLOW IN    Anywhere
80/tcp                     ALLOW IN    Anywhere
443/tcp                    ALLOW IN    Anywhere
3478/udp                   ALLOW IN    Anywhere
3478/tcp                   ALLOW IN    Anywhere
49160:49200/udp            ALLOW IN    Anywhere
22/tcp (v6)                ALLOW IN    Anywhere (v6)
80/tcp (v6)                ALLOW IN    Anywhere (v6)
443/tcp (v6)               ALLOW IN    Anywhere (v6)
3478/udp (v6)              ALLOW IN    Anywhere (v6)
3478/tcp (v6)              ALLOW IN    Anywhere (v6)
49160:49200/udp (v6)       ALLOW IN    Anywhere (v6)
";

    const UFW_VERBOSE_MIXED: &str = "\
Status: active
Logging: on (low)
Default: deny (incoming), allow (outgoing), disabled (routed)
New profiles: skip

To                         Action      From
--                         ------      ----
22/tcp (OpenSSH)           ALLOW IN    Anywhere                   # admin
80,443/tcp (Nginx Full)    ALLOW IN    Anywhere
3478/udp                   ALLOW IN    Anywhere                   # coturn
3478/tcp                   ALLOW IN    Anywhere
2222/tcp                   LIMIT IN    Anywhere                   (log)
23                         REJECT IN   Anywhere
8080/tcp                   ALLOW IN    203.0.113.0/24
Anywhere                   DENY IN     198.51.100.7
10.0.0.5 5432/tcp          ALLOW IN    10.0.0.0/8
22/tcp (OpenSSH (v6))      ALLOW IN    Anywhere (v6)              # admin
80,443/tcp (Nginx Full (v6)) ALLOW IN    Anywhere (v6)
3478/udp (v6)              ALLOW IN    Anywhere (v6)              # coturn
3478/tcp (v6)              ALLOW IN    Anywhere (v6)
2222/tcp (v6)              LIMIT IN    Anywhere (v6)              (log)
8080/tcp                   ALLOW IN    2001:db8::/32
2001:db8:85a3::8a2e:370:7334 443/tcp ALLOW IN    2001:0db8:85a3:0000:0000:8a2e:0370:7334

25/tcp                     DENY OUT    Anywhere
25/tcp (v6)                DENY OUT    Anywhere (v6)
";

    fn rule(port: &str, protocol: Option<&str>, from: &str) -> FirewallRule {
        FirewallRule {
            port: port.into(),
            protocol: protocol.map(str::to_string),
            destination: None,
            from: from.into(),
            action: RuleAction::Allow,
            direction: Direction::In,
            ip: IpVersion::Both,
            note: None,
            log: None,
        }
    }

    fn find<'a>(rules: &'a [FirewallRule], port: &str, from: &str) -> &'a FirewallRule {
        rules
            .iter()
            .find(|r| r.port == port && r.from == from)
            .unwrap_or_else(|| panic!("no {port} from {from} in {rules:#?}"))
    }

    #[test]
    fn the_twelve_ufw_rows_of_a_live_host_are_six_rules_from_anywhere() {
        let rules = parse_ufw_status(UFW_VERBOSE_IRIXCLOUD).unwrap();
        assert_eq!(
            rules,
            vec![
                rule("22", Some("tcp"), "Anywhere"),
                rule("80", Some("tcp"), "Anywhere"),
                rule("443", Some("tcp"), "Anywhere"),
                rule("3478", Some("udp"), "Anywhere"),
                rule("3478", Some("tcp"), "Anywhere"),
                rule("49160:49200", Some("udp"), "Anywhere"),
            ]
        );
        assert_eq!(parse_ufw_status("Status: inactive\n"), None);
        assert_eq!(parse_ufw_status("Status: active\n\n"), Some(Vec::new()));
    }

    #[test]
    fn deny_reject_limit_outbound_and_single_family_rules_keep_their_action_direction_and_version()
    {
        let rules = parse_ufw_status(UFW_VERBOSE_MIXED).unwrap();
        let outbound = find(&rules, "25", "Anywhere");
        assert_eq!(
            (outbound.action, outbound.direction, outbound.ip),
            (RuleAction::Deny, Direction::Out, IpVersion::Both)
        );
        let limited = find(&rules, "2222", "Anywhere");
        assert_eq!(
            (limited.action, limited.direction, limited.ip),
            (RuleAction::Limit, Direction::In, IpVersion::Both)
        );
        let rejected = find(&rules, "23", "Anywhere");
        assert_eq!(
            (rejected.action, rejected.protocol.as_deref(), rejected.ip),
            (RuleAction::Reject, None, IpVersion::V4)
        );
        let denied = find(&rules, "Anywhere", "198.51.100.7");
        assert_eq!(
            (denied.action, denied.protocol.as_deref(), denied.ip),
            (RuleAction::Deny, None, IpVersion::V4)
        );
        let v6_only = find(&rules, "8080", "2001:db8::/32");
        assert_eq!(
            (v6_only.action, v6_only.direction, v6_only.ip),
            (RuleAction::Allow, Direction::In, IpVersion::V6)
        );
        let local = find(&rules, "5432", "10.0.0.0/8");
        assert_eq!(local.destination.as_deref(), Some("10.0.0.5"));
        assert_eq!(local.ip, IpVersion::V4);
        assert_eq!(rules.len(), 12, "{rules:#?}");
    }

    #[test]
    fn a_long_ipv6_address_and_a_profile_name_are_read_whole() {
        let rules = parse_ufw_status(UFW_VERBOSE_MIXED).unwrap();
        let long = find(&rules, "443", "2001:0db8:85a3:0000:0000:8a2e:0370:7334");
        assert_eq!(
            long.destination.as_deref(),
            Some("2001:db8:85a3::8a2e:370:7334")
        );
        assert_eq!(long.protocol.as_deref(), Some("tcp"));
        assert_eq!(long.ip, IpVersion::V6);
        let ssh = find(&rules, "OpenSSH", "Anywhere");
        assert_eq!((ssh.protocol.as_deref(), ssh.ip), (None, IpVersion::Both));
        let web = find(&rules, "Nginx Full", "Anywhere");
        assert_eq!((web.protocol.as_deref(), web.ip), (None, IpVersion::Both));
    }

    #[test]
    fn a_ufw_comment_is_the_rule_note_and_no_comment_is_no_note() {
        let rules = parse_ufw_status(UFW_VERBOSE_MIXED).unwrap();
        let coturn = rules
            .iter()
            .find(|r| r.port == "3478" && r.protocol.as_deref() == Some("udp"))
            .unwrap();
        assert_eq!(coturn.note.as_deref(), Some("coturn"));
        assert_eq!(
            find(&rules, "OpenSSH", "Anywhere").note.as_deref(),
            Some("admin")
        );
        assert_eq!(find(&rules, "Nginx Full", "Anywhere").note, None);
        assert_eq!(find(&rules, "2222", "Anywhere").note, None);
    }

    #[test]
    fn two_rules_on_one_port_stay_two_and_halves_from_different_sources_do_not_merge() {
        let rules = parse_ufw_status(UFW_VERBOSE_MIXED).unwrap();
        let turn: Vec<_> = rules.iter().filter(|r| r.port == "3478").collect();
        assert_eq!(turn.len(), 2);
        assert_eq!(turn[0].protocol.as_deref(), Some("udp"));
        assert_eq!(turn[1].protocol.as_deref(), Some("tcp"));
        assert!(turn.iter().all(|r| r.ip == IpVersion::Both));
        let alt: Vec<_> = rules.iter().filter(|r| r.port == "8080").collect();
        assert_eq!(alt.len(), 2);
        assert_eq!(
            (alt[0].from.as_str(), alt[0].ip),
            ("203.0.113.0/24", IpVersion::V4)
        );
        assert_eq!(
            (alt[1].from.as_str(), alt[1].ip),
            ("2001:db8::/32", IpVersion::V6)
        );
    }

    #[test]
    fn a_portless_rule_keeps_the_protocol_ufw_prints_beside_its_source() {
        let text = "\
Status: active

To                         Action      From
--                         ------      ----
Anywhere                   ALLOW IN    10.0.0.0/8/tcp
Anywhere                   ALLOW IN    10.0.0.0/8/udp
";
        let rules = parse_ufw_status(text).unwrap();
        assert_eq!(rules.len(), 2, "{rules:#?}");
        assert_eq!(
            (rules[0].from.as_str(), rules[0].protocol.as_deref()),
            ("10.0.0.0/8", Some("tcp"))
        );
        assert_eq!(rules[1].protocol.as_deref(), Some("udp"));
        assert_eq!(rules[0].port, "Anywhere");
    }

    #[test]
    fn a_rule_is_added_in_ufws_full_syntax_from_any_or_its_source_with_its_note() {
        let rule = FirewallRule {
            port: "3478".into(),
            protocol: Some("udp".into()),
            destination: None,
            from: "Anywhere".into(),
            action: RuleAction::Allow,
            direction: Direction::In,
            ip: IpVersion::Both,
            note: Some("coturn".into()),
            log: None,
        };
        assert_eq!(
            ufw_add_argv(&rule),
            [
                "ufw", "allow", "in", "proto", "udp", "from", "any", "to", "any", "port", "3478",
                "comment", "coturn"
            ]
        );
        let scoped = FirewallRule {
            port: "49160:49200".into(),
            from: "203.0.113.0/24".into(),
            ip: IpVersion::V4,
            note: None,
            ..rule
        };
        assert_eq!(
            ufw_add_argv(&scoped),
            [
                "ufw",
                "allow",
                "in",
                "proto",
                "udp",
                "from",
                "203.0.113.0/24",
                "to",
                "any",
                "port",
                "49160:49200"
            ]
        );
    }

    #[test]
    fn every_rule_ufw_prints_is_deleted_by_its_spec_both_halves_at_once() {
        let rules = parse_ufw_status(UFW_VERBOSE_MIXED).unwrap();
        let deleted: Vec<String> = rules.iter().map(|r| ufw_delete_argv(r).join(" ")).collect();
        assert_eq!(
            deleted,
            [
                "ufw delete allow in from any to any app OpenSSH",
                "ufw delete allow in from any to any app Nginx Full",
                "ufw delete allow in proto udp from any to any port 3478",
                "ufw delete allow in proto tcp from any to any port 3478",
                "ufw delete limit in log proto tcp from any to any port 2222",
                "ufw delete reject in from 0.0.0.0/0 to 0.0.0.0/0 port 23",
                "ufw delete allow in proto tcp from 203.0.113.0/24 to 0.0.0.0/0 port 8080",
                "ufw delete deny in from 198.51.100.7 to 0.0.0.0/0",
                "ufw delete allow in proto tcp from 10.0.0.0/8 to 10.0.0.5 port 5432",
                "ufw delete allow in proto tcp from 2001:db8::/32 to ::/0 port 8080",
                "ufw delete allow in proto tcp from 2001:0db8:85a3:0000:0000:8a2e:0370:7334 to 2001:db8:85a3::8a2e:370:7334 port 443",
                "ufw delete deny out proto tcp from any to any port 25",
            ]
        );
        let on = parse_ufw_status(
            "Status: active\n\nTo Action From\n-- ------ ----\n\
             10.0.0.5 3478/udp on eth0  ALLOW IN    Anywhere                   # coturn\n\
             25/tcp                     DENY OUT    Anywhere on eth1           (log-all)\n",
        )
        .unwrap();
        assert_eq!(
            ufw_delete_argv(&on[0]).join(" "),
            "ufw delete allow in on eth0 proto udp from 0.0.0.0/0 to 10.0.0.5 port 3478"
        );
        assert_eq!(
            ufw_delete_argv(&on[1]).join(" "),
            "ufw delete deny out on eth1 log-all proto tcp from 0.0.0.0/0 to 0.0.0.0/0 port 25"
        );
    }

    #[test]
    fn a_profiles_ports_are_the_lines_under_its_port_heading() {
        let openssh = "Profile: OpenSSH\nTitle: Secure shell server, an rshd replacement\n\
                       Description: OpenSSH is a free implementation of the Secure Shell protocol.\n\n\
                       Port:\n  22/tcp\n";
        assert_eq!(parse_ufw_app_ports(openssh), ["22/tcp"]);
        let nginx = "Profile: Nginx Full\nTitle: Web Server (Nginx, HTTP + HTTPS)\n\
                     Description: Small, but very powerful and efficient web server\n\n\
                     Ports:\n  80,443/tcp\n";
        assert_eq!(parse_ufw_app_ports(nginx), ["80,443/tcp"]);
    }

    #[test]
    fn a_key_in_three_accounts_is_one_key_listing_all_three_root_first() {
        let text = "\
==> /home/deploy/.ssh/authorized_keys
2048 SHA256:VEAxLekSlb9Fr2WW6ePQhWWTXGXdCj5RsYgdBxDvFM4 irixcloud (RSA)
==> /root/.ssh/authorized_keys
2048 SHA256:VEAxLekSlb9Fr2WW6ePQhWWTXGXdCj5RsYgdBxDvFM4 irixcloud (RSA)
256 SHA256:puaulzlf91d/plw7qIdlrGgINNs66sk8c0vTfL1DAIs saeed@laptop (ED25519)
==> /home/ubuntu/.ssh/authorized_keys
2048 SHA256:VEAxLekSlb9Fr2WW6ePQhWWTXGXdCj5RsYgdBxDvFM4 irixcloud (RSA)
";
        let keys = parse_authorized_keys(text, ROOT_AUTHORIZED_KEYS);
        assert_eq!(keys.len(), 2, "{keys:#?}");
        assert_eq!(keys[0].comment, "irixcloud");
        assert_eq!((keys[0].kind.as_str(), keys[0].bits), ("RSA", 2048));
        assert_eq!(keys[0].accounts, vec!["root", "deploy", "ubuntu"]);
        assert_eq!(keys[1].accounts, vec!["root"]);
    }

    const F2B_STATUS: &str =
        "Status\n|- Number of jail:\t2\n`- Jail list:\tnginx-botsearch, sshd\n";
    const F2B_BANIP: &str = "45.148.10.87 \t2026-09-02 10:12:33 + 3600 = 2026-09-02 11:12:33\n104.244.76.13 \t2026-09-02 10:40:01 + 3600 = 2026-09-02 11:40:01\n";

    #[test]
    fn fail2ban_output_yields_jails_and_timed_bans() {
        assert_eq!(
            parse_fail2ban_jails(F2B_STATUS),
            vec!["nginx-botsearch", "sshd"]
        );
        assert!(
            parse_fail2ban_jails("Status\n|- Number of jail:\t0\n`- Jail list:\t\n").is_empty()
        );
        let bans = parse_fail2ban_banip(F2B_BANIP, "sshd");
        assert_eq!(bans.len(), 2);
        assert_eq!(bans[0].ip, "45.148.10.87");
        assert_eq!(bans[0].jail, "sshd");
        assert_eq!(bans[0].banned_at.as_deref(), Some("2026-09-02T10:12:33Z"));
        assert!(parse_fail2ban_banip("\n", "sshd").is_empty());
        let bare = parse_fail2ban_banip("1.2.3.4\n", "sshd");
        assert_eq!(bare[0].banned_at, None);
    }

    #[test]
    fn sshd_t_gives_the_effective_port_and_password_setting() {
        let text = "port 2222\naddressfamily any\nlistenaddress [::]:2222\npasswordauthentication no\nkbdinteractiveauthentication no\n";
        assert_eq!(
            parse_sshd_t(text),
            Sshd {
                port: 2222,
                password_auth: false
            }
        );
        assert_eq!(
            parse_sshd_t("port 22\npasswordauthentication yes\n"),
            Sshd {
                port: 22,
                password_auth: true
            }
        );
        assert_eq!(parse_sshd_t("").port, 22);
        assert!(parse_sshd_t("").password_auth);
    }

    #[test]
    fn key_fingerprints_keep_a_spaced_comment_and_the_kind() {
        let text = "256 SHA256:puaulzlf91d/plw7qIdlrGgINNs66sk8c0vTfL1DAIs saeed@laptop (ED25519)\n2048 SHA256:W/u0nQg4RAkyIUjkJK1QdDUgARlzETA3K5m1OCIWuts no comment (RSA)\n";
        let keys = parse_key_fingerprints(text);
        assert_eq!(keys.len(), 2);
        assert_eq!(keys[0].bits, 256);
        assert_eq!(keys[0].kind, "ED25519");
        assert_eq!(keys[0].comment, "saeed@laptop");
        assert!(keys[0].fingerprint.starts_with("SHA256:"));
        assert_eq!(keys[1].comment, "no comment");
        assert_eq!(keys[1].kind, "RSA");
        assert!(parse_key_fingerprints("nope: No such file or directory\n").is_empty());
    }

    #[test]
    fn the_key_and_sshd_tools_answer_on_this_machine() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("k");
        let made = exec::run(&[
            "ssh-keygen",
            "-q",
            "-t",
            "ed25519",
            "-N",
            "",
            "-C",
            "ferrum test",
            "-f",
            &file.to_string_lossy(),
        ]);
        if made.is_err() {
            return;
        }
        let out = exec::run(&[
            "ssh-keygen",
            "-lf",
            &file.with_extension("pub").to_string_lossy(),
        ])
        .unwrap();
        let keys = parse_key_fingerprints(&out);
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0].comment, "ferrum test");
        assert_eq!(keys[0].kind, "ED25519");
        assert!(matches!(Ubuntu.ufw_status(), Ok(None) | Err(_)));

        let root = dir.path().join("root/.ssh");
        let alice = dir.path().join("home/alice/.ssh");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&alice).unwrap();
        std::fs::create_dir_all(dir.path().join("home/bob")).unwrap();
        let public = std::fs::read(file.with_extension("pub")).unwrap();
        std::fs::write(root.join("authorized_keys"), &public).unwrap();
        std::fs::write(alice.join("authorized_keys"), &public).unwrap();
        let root_keys = root.join("authorized_keys").to_string_lossy().to_string();
        let script = authorized_keys_script(&root_keys, &dir.path().join("home").to_string_lossy());
        let out = exec::run(&[SH, "-c", &script]).unwrap();
        let keys = parse_authorized_keys(&out, &root_keys);
        assert_eq!(keys.len(), 1, "{out}");
        assert_eq!(keys[0].accounts, vec!["root", "alice"], "{out}");
    }

    #[test]
    fn sysctl_upsert_keeps_unrelated_keys() {
        let text = upsert_conf_line("vm.overcommit_memory = 1\n", "vm.swappiness", "10");
        assert!(text.contains("vm.overcommit_memory = 1"));
        assert!(text.contains("vm.swappiness = 10"));
    }

    #[test]
    fn apt_source_parsers_handle_list_deb822_broken_lines_and_keyrings() {
        let list = parse_apt_list(
            "nginx",
            apt_list_path("nginx"),
            "deb [signed-by=/etc/apt/keyrings/nginx.asc] https://nginx.org/packages/ubuntu noble nginx\n",
        );
        assert!(list.enabled);
        assert_eq!(list.suite.as_deref(), Some("noble"));
        assert_eq!(
            list.signed_by.as_deref(),
            Some("/etc/apt/keyrings/nginx.asc")
        );

        let commented = parse_apt_list(
            "nginx",
            apt_list_path("nginx"),
            "# deb [signed-by=/etc/apt/keyrings/nginx.asc] https://nginx.org/packages/ubuntu noble nginx # disabled on upgrade\n",
        );
        assert!(!commented.enabled);
        assert_eq!(commented.suite.as_deref(), Some("noble"));

        let deb822 = parse_apt_sources_file(
            "pgdg",
            apt_sources_path("pgdg"),
            "# disabled on upgrade to resolute\nTypes: deb\nURIs: https://apt.postgresql.org/pub/repos/apt\nSuites: noble-pgdg\nComponents: main\nEnabled: no\n",
        );
        assert!(!deb822.enabled);
        assert_eq!(deb822.suite.as_deref(), Some("noble-pgdg"));
        assert_eq!(deb822.signed_by, None);

        let embedded = parse_apt_sources_file(
            "redis",
            apt_sources_path("redis"),
            "Types: deb\nURIs: https://packages.redis.io/deb\nSuites: resolute\nComponents: main\nSigned-By:\n -----BEGIN PGP PUBLIC KEY BLOCK-----\n",
        );
        assert!(embedded.enabled);
        assert_eq!(embedded.suite.as_deref(), Some("resolute"));
        assert!(embedded.signed_by.is_some());

        assert!(is_empty_codename_line(
            "deb [signed-by=/etc/apt/keyrings/redis.asc] https://packages.redis.io/deb  main"
        ));
        assert!(is_empty_codename_line(
            "deb [signed-by=/etc/apt/keyrings/pgdg.asc] https://apt.postgresql.org/pub/repos/apt -pgdg main"
        ));
        assert!(!is_empty_codename_line(
            "deb [signed-by=/etc/apt/keyrings/redis.asc] https://packages.redis.io/deb resolute main"
        ));

        let fake = crate::FakePlatform::new();
        fake.write_file(Path::new("/etc/apt/keyrings/nginx.gpg"), "k", 0o644)
            .unwrap();
        assert_eq!(
            find_keyring(&fake, "nginx"),
            Path::new("/etc/apt/keyrings/nginx.gpg")
        );
        fake.write_file(Path::new("/etc/apt/keyrings/nginx.asc"), "k", 0o644)
            .unwrap();
        assert_eq!(
            find_keyring(&fake, "nginx"),
            Path::new("/etc/apt/keyrings/nginx.asc")
        );
    }

    #[test]
    fn fetch_apt_key_restricts_curl_and_redirects_to_https() {
        let argv = fetch_apt_key_argv("https://example.com/key.asc", "/tmp/k.asc");
        assert!(
            argv.windows(2).any(|w| w == ["--proto", "=https"]),
            "{argv:?}"
        );
        assert!(
            argv.windows(2).any(|w| w == ["--proto-redir", "=https"]),
            "{argv:?}"
        );
    }

    #[test]
    fn git_clone_and_checkout_refuse_option_like_arguments_without_executing_them() {
        let dir = tempfile::tempdir().unwrap();
        let origin = dir.path().join("origin");
        let work = dir.path().join("work");
        let sentinel = dir.path().join("ran");
        let origin_s = origin.to_string_lossy().to_string();
        let work_s = work.to_string_lossy().to_string();
        exec::run(&["git", "init", "--quiet", &origin_s]).unwrap();
        exec::run(&[
            "git",
            "-C",
            &origin_s,
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "--quiet",
            "--allow-empty",
            "-m",
            "init",
        ])
        .unwrap();
        exec::run(&["git", "clone", "--quiet", &origin_s, &work_s]).unwrap();

        let payload = format!("--upload-pack=touch {}", sentinel.display());
        assert!(Ubuntu.git_checkout(&work, &payload, None).is_err());
        assert!(
            !sentinel.exists(),
            "git_checkout executed an injected option"
        );

        let dest = dir.path().join("clone-url");
        assert!(Ubuntu.git_clone(&payload, None, &dest, 1, None).is_err());
        assert!(!sentinel.exists(), "git_clone executed an injected url");

        let dest_ref = dir.path().join("clone-ref");
        assert!(
            Ubuntu
                .git_clone(&origin_s, Some(&payload), &dest_ref, 1, None)
                .is_err()
        );
        assert!(!sentinel.exists(), "git_clone executed an injected ref");
    }
}
