use super::{Firewall, RuleView, SecurityError, persisted, sshd_or_default};
use ferrum_platform::ubuntu::{
    NETFILTER_PERSISTENT_UNIT, RULES_V4, RULES_V6, UFW_BEFORE_RULES, UFW_BEFORE6_RULES,
};
use ferrum_platform::{
    Direction, FirewallRule, IpVersion, Platform, PlatformError, RuleAction, ServiceAction, Sshd,
};
use serde::Deserialize;
use std::net::{IpAddr, Ipv4Addr};
use std::path::Path;
use std::sync::{Mutex, PoisonError};

const ANYWHERE: &str = "Anywhere";
const NOTE_MAX: usize = 40;

/// Every firewall write holds this, so each one reads the rules the previous one left.
pub static WRITES: Mutex<()> = Mutex::new(());

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Protocol {
    Tcp,
    Udp,
    Both,
}

#[derive(Debug, Clone, Deserialize)]
pub struct NewRule {
    pub port: String,
    pub protocol: Protocol,
    #[serde(default)]
    pub from: String,
    #[serde(default)]
    pub note: String,
}

pub fn rules_for(ssh_port: u16) -> [String; 3] {
    [format!("{ssh_port}/tcp"), "80/tcp".into(), "443/tcp".into()]
}

pub fn status(platform: &dyn Platform, sshd: Sshd) -> anyhow::Result<Firewall> {
    let rules = platform.ufw_status()?;
    Ok(Firewall {
        enabled: rules.is_some(),
        ssh_port: sshd.port,
        persisted: rules.is_none() && platform.file_exists(Path::new(RULES_V4)),
        rules: rules
            .unwrap_or_default()
            .into_iter()
            .map(|rule| RuleView {
                protected: protected(platform, &rule, sshd.port),
                rule,
            })
            .collect(),
    })
}

/// An inbound allow from Anywhere that keeps SSH, 80 or 443 open, by port or by ufw profile.
fn protected(platform: &dyn Platform, rule: &FirewallRule, ssh_port: u16) -> bool {
    if rule.action != RuleAction::Allow || rule.direction != Direction::In || rule.from != ANYWHERE
    {
        return false;
    }
    let kept = [ssh_port, 80, 443];
    let opens = |ports: &str, protocol: Option<&str>| {
        matches!(protocol, None | Some("tcp"))
            && ports
                .split(',')
                .any(|p| p.parse::<u16>().is_ok_and(|n| kept.contains(&n)))
    };
    if rule.port == ANYWHERE || rule.port.starts_with(|c: char| c.is_ascii_digit()) {
        return opens(&rule.port, rule.protocol.as_deref());
    }
    platform
        .ufw_app_ports(&rule.port)
        .unwrap_or_default()
        .iter()
        .any(|entry| match entry.split_once('/') {
            Some((ports, protocol)) => opens(ports, Some(protocol)),
            None => opens(entry, None),
        })
}

/// The SSH port is read from the running sshd first, every time; enabling with it closed
/// locks the owner out.
pub fn enable(platform: &dyn Platform) -> anyhow::Result<()> {
    let _write = WRITES.lock().unwrap_or_else(PoisonError::into_inner);
    if platform.ufw_status()?.is_some() {
        return Err(SecurityError::AlreadyEnabled.into());
    }
    let sshd = platform.sshd_effective()?;
    let persisted = persisted::ensure_open(platform, &[sshd.port, 80, 443])?;
    platform.install_packages(&["ufw"])?;
    if persisted.any() {
        carry_into_ufw(platform, RULES_V4, UFW_BEFORE_RULES)?;
        carry_into_ufw(platform, RULES_V6, UFW_BEFORE6_RULES)?;
    }
    let rules = rules_for(sshd.port);
    let allow: Vec<&str> = rules.iter().map(String::as_str).collect();
    platform.ufw_apply(&allow)?;
    if persisted.any() {
        platform.iptables_flush()?;
        platform.ip6tables_flush()?;
    }
    platform.ufw_enable()?;
    if persisted.any()
        && !platform
            .installed_packages(&[NETFILTER_PERSISTENT_UNIT])?
            .is_empty()
    {
        platform.service(ServiceAction::DisableNow, NETFILTER_PERSISTENT_UNIT)?;
    }
    Ok(())
}

/// Removes the rule as ufw holds it, both halves together. A rule already gone counts as removed.
pub fn remove(platform: &dyn Platform, rule: &FirewallRule) -> anyhow::Result<Firewall> {
    let _write = WRITES.lock().unwrap_or_else(PoisonError::into_inner);
    let held = platform.ufw_status()?.ok_or(SecurityError::FirewallOff)?;
    let sshd = platform.sshd_effective()?;
    if let Some(held) = held.iter().find(|h| h.same_rule(rule)) {
        if protected(platform, held, sshd.port) {
            return Err(SecurityError::Protected.into());
        }
        if let Err(e) = platform.ufw_delete(held) {
            let still = platform.ufw_status()?.unwrap_or_default();
            if still.iter().any(|h| h.same_rule(rule)) {
                return Err(refused(e).into());
            }
        }
    }
    status(platform, sshd)
}

/// Adds the inbound allow rules ufw does not already hold, and answers with the list re-read.
pub fn add(platform: &dyn Platform, input: &NewRule) -> anyhow::Result<Firewall> {
    let wanted = wanted(input)?;
    let _write = WRITES.lock().unwrap_or_else(PoisonError::into_inner);
    let held = platform.ufw_status()?.ok_or(SecurityError::FirewallOff)?;
    let missing: Vec<FirewallRule> = wanted
        .into_iter()
        .filter(|w| {
            !held
                .iter()
                .any(|h| h.same_rule(w) && (h.ip == w.ip || h.ip == IpVersion::Both))
        })
        .collect();
    if missing.is_empty() {
        return Err(SecurityError::RuleExists.into());
    }
    for rule in &missing {
        platform.ufw_add(rule).map_err(refused)?;
    }
    status(platform, sshd_or_default(platform))
}

fn wanted(input: &NewRule) -> Result<Vec<FirewallRule>, SecurityError> {
    let port = port(input.port.trim()).ok_or(SecurityError::BadPort)?;
    let (from, ip) = source(input.from.trim()).ok_or(SecurityError::BadSource)?;
    let note = note(input.note.trim())?;
    let protocols: &[&str] = match input.protocol {
        Protocol::Tcp => &["tcp"],
        Protocol::Udp => &["udp"],
        Protocol::Both => &["tcp", "udp"],
    };
    Ok(protocols
        .iter()
        .map(|protocol| FirewallRule {
            port: port.clone(),
            protocol: Some(protocol.to_string()),
            destination: None,
            from: from.clone(),
            action: RuleAction::Allow,
            direction: Direction::In,
            ip,
            note: note.clone(),
            log: None,
        })
        .collect())
}

fn port(text: &str) -> Option<String> {
    let number = |s: &str| {
        if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        s.parse::<u16>().ok().filter(|&n| n >= 1)
    };
    match text.split_once(':') {
        None => number(text).map(|n| n.to_string()),
        Some((low, high)) => {
            let (low, high) = (number(low)?, number(high)?);
            (low < high).then(|| format!("{low}:{high}"))
        }
    }
}

/// The source as ufw stores and prints it: v4 host bits cleared, a single-host prefix dropped.
fn source(text: &str) -> Option<(String, IpVersion)> {
    if text.is_empty() || text.eq_ignore_ascii_case(ANYWHERE) {
        return Some((ANYWHERE.into(), IpVersion::Both));
    }
    let (address, prefix) = match text.split_once('/') {
        Some((address, prefix)) => (address, Some(prefix)),
        None => (text, None),
    };
    let address: IpAddr = address.parse().ok()?;
    let (max, ip) = match address {
        IpAddr::V4(_) => (32, IpVersion::V4),
        IpAddr::V6(_) => (128, IpVersion::V6),
    };
    let prefix = match prefix {
        None => max,
        Some(p) if !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) => {
            p.parse::<u32>().ok().filter(|&n| n <= max)?
        }
        Some(_) => return None,
    };
    if prefix == max {
        return Some((address.to_string(), ip));
    }
    let network = match address {
        IpAddr::V4(v4) => {
            let mask = u32::MAX.checked_shl(32 - prefix).unwrap_or(0);
            IpAddr::V4(Ipv4Addr::from_bits(v4.to_bits() & mask))
        }
        v6 => v6,
    };
    Some((format!("{network}/{prefix}"), ip))
}

fn note(text: &str) -> Result<Option<String>, SecurityError> {
    if text.chars().count() > NOTE_MAX
        || text
            .chars()
            .any(|c| c == '"' || c == '\'' || c.is_control())
    {
        return Err(SecurityError::BadNote);
    }
    Ok(Some(text.to_string()).filter(|n| !n.is_empty()))
}

fn refused(e: PlatformError) -> SecurityError {
    let said = match &e {
        PlatformError::Command { stderr, .. } => stderr.trim().trim_start_matches("ERROR: "),
        PlatformError::Io(_) => "",
    };
    SecurityError::Host(if said.is_empty() {
        e.to_string()
    } else {
        said.to_string()
    })
}

fn carry_into_ufw(platform: &dyn Platform, saved: &str, before: &str) -> anyhow::Result<()> {
    let Some(rules) = platform.read_file(Path::new(saved))? else {
        return Ok(());
    };
    let Some(carry) = persisted::carry(&rules) else {
        return Ok(());
    };
    let Some(stock) = platform.read_file(Path::new(before))? else {
        return Ok(());
    };
    let carried = persisted::into_ufw(&stock, &carry);
    if carried != stock {
        platform.write_file(Path::new(before), &carried, 0o640)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::security::persisted::tests::{BEFORE_RULES, BEFORE6_RULES, ORACLE};
    use ferrum_platform::FakePlatform;

    fn position(calls: &[String], needle: &str) -> usize {
        calls
            .iter()
            .rposition(|c| c.starts_with(needle))
            .unwrap_or_else(|| panic!("{needle} not in {calls:#?}"))
    }

    #[test]
    fn the_ssh_port_is_read_first_and_allowed_before_the_firewall_goes_up() {
        let p = FakePlatform::new();
        p.set_sshd(Sshd {
            port: 2222,
            password_auth: true,
        });
        assert!(!status(&p, p.sshd_effective().unwrap()).unwrap().enabled);
        enable(&p).unwrap();
        let calls = p.calls();
        let read = position(&calls, "sshd_effective");
        let install = position(&calls, "install_packages ufw");
        let apply = position(&calls, "ufw_apply 2222/tcp 80/tcp 443/tcp");
        let up = position(&calls, "ufw_enable");
        assert!(
            read < install && install < apply && apply < up,
            "{calls:#?}"
        );
        assert!(
            !calls
                .iter()
                .any(|c| c.contains("22/tcp ") && !c.contains("2222/tcp"))
        );
        assert!(p.calls_matching("iptables_").is_empty(), "{calls:#?}");
        assert!(p.calls_matching("ip6tables_").is_empty(), "{calls:#?}");
        assert!(p.calls_matching("service disable").is_empty(), "{calls:#?}");

        let after = status(&p, p.sshd_effective().unwrap()).unwrap();
        assert!(after.enabled);
        assert!(!after.persisted);
        assert_eq!(after.ssh_port, 2222);
        assert_eq!(after.rules.len(), 3);
        assert_eq!(
            (
                after.rules[0].rule.port.as_str(),
                after.rules[0].rule.protocol.as_deref()
            ),
            ("2222", Some("tcp"))
        );
        let again = enable(&p).unwrap_err();
        assert!(matches!(
            again.downcast_ref::<SecurityError>(),
            Some(SecurityError::AlreadyEnabled)
        ));
        assert_eq!(p.calls_matching("ufw_apply").len(), 1);
    }

    #[test]
    fn a_host_with_its_own_rules_gets_them_opened_and_flushed_before_ufw_takes_over() {
        let p = FakePlatform::new();
        let own = "*filter\n-A INPUT -p tcp --dport 22 -j ACCEPT\n-A INPUT -j REJECT\nCOMMIT\n";
        p.write_file(Path::new(RULES_V4), own, 0o644).unwrap();
        p.write_file(Path::new(RULES_V6), own, 0o644).unwrap();
        p.answer_installed(&[NETFILTER_PERSISTENT_UNIT]);
        p.write_file(Path::new(UFW_BEFORE_RULES), BEFORE_RULES, 0o640)
            .unwrap();
        p.write_file(Path::new(UFW_BEFORE6_RULES), BEFORE6_RULES, 0o640)
            .unwrap();
        assert!(status(&p, p.sshd_effective().unwrap()).unwrap().persisted);
        enable(&p).unwrap();
        let calls = p.calls();
        let read = position(&calls, "sshd_effective");
        let wrote = position(&calls, &format!("write_file {RULES_V4}"));
        let restored = position(&calls, "iptables_restore");
        let restored6 = position(&calls, "ip6tables_restore");
        let install = position(&calls, "install_packages ufw");
        let apply = position(&calls, "ufw_apply 22/tcp 80/tcp 443/tcp");
        let flush = position(&calls, "iptables_flush");
        let flush6 = position(&calls, "ip6tables_flush");
        let up = position(&calls, "ufw_enable");
        let off = position(&calls, "service disable-now netfilter-persistent");
        assert!(
            read < wrote && wrote < restored && restored < restored6 && restored6 < install,
            "{calls:#?}"
        );
        assert!(
            install < apply && apply < flush && flush < flush6,
            "{calls:#?}"
        );
        assert!(flush6 < up && up < off, "{calls:#?}");
        for path in [RULES_V4, RULES_V6] {
            assert!(
                p.written(path)
                    .unwrap()
                    .contains("--dports 80,443 -j ACCEPT\n-A INPUT -j REJECT")
            );
        }
        assert_eq!(p.written(UFW_BEFORE_RULES).unwrap(), BEFORE_RULES);
        assert_eq!(p.written(UFW_BEFORE6_RULES).unwrap(), BEFORE6_RULES);
        assert_eq!(p.calls_matching("write_file /etc/ufw").len(), 2);
    }

    #[test]
    fn oracles_instance_services_move_into_ufw_before_the_flush() {
        let p = FakePlatform::new();
        p.write_file(Path::new(RULES_V4), ORACLE, 0o644).unwrap();
        p.write_file(Path::new(UFW_BEFORE_RULES), BEFORE_RULES, 0o640)
            .unwrap();
        p.write_file(Path::new(UFW_BEFORE6_RULES), BEFORE6_RULES, 0o640)
            .unwrap();
        enable(&p).unwrap();
        let calls = p.calls();
        let install = position(&calls, "install_packages ufw");
        let carried = position(&calls, &format!("write_file {UFW_BEFORE_RULES} 640"));
        let flush = position(&calls, "iptables_flush");
        let up = position(&calls, "ufw_enable");
        assert!(
            install < carried && carried < flush && flush < up,
            "{calls:#?}"
        );
        let before = p.written(UFW_BEFORE_RULES).unwrap();
        assert!(
            before.contains(
                ":ufw-not-local - [0:0]\n:InstanceServices - [0:0]\n-A InstanceServices -d 169.254.0.2/32 -p tcp -m owner --uid-owner 0 -m tcp --dport 3260 "
            ),
            "{before}"
        );
        assert!(before.contains(
            "-A ufw-before-output -d 169.254.0.0/16 -j InstanceServices\n# End required lines\n"
        ));
        assert_eq!(p.written(UFW_BEFORE6_RULES).unwrap(), BEFORE6_RULES);
        assert_eq!(p.calls_matching("write_file /etc/ufw").len(), 3);
    }

    #[test]
    fn a_v6_only_ruleset_still_hands_boot_to_ufw() {
        let p = FakePlatform::new();
        p.write_file(
            Path::new(RULES_V6),
            "*filter\n-A INPUT -p tcp --dport 22 -j ACCEPT\n-A INPUT -j REJECT\nCOMMIT\n",
            0o644,
        )
        .unwrap();
        p.answer_installed(&[NETFILTER_PERSISTENT_UNIT]);
        enable(&p).unwrap();
        assert!(p.calls_matching("iptables_restore").is_empty());
        assert_eq!(p.calls_matching("ip6tables_restore").len(), 1);
        assert_eq!(p.calls_matching("iptables_flush").len(), 1);
        assert_eq!(
            p.calls_matching("service disable-now netfilter-persistent")
                .len(),
            1
        );
    }

    #[test]
    fn the_rule_restore_note_applies_while_the_firewall_is_off_and_not_once_it_is_on() {
        let p = FakePlatform::new();
        p.write_file(Path::new(RULES_V4), "*filter\nCOMMIT\n", 0o644)
            .unwrap();
        let sshd = p.sshd_effective().unwrap();
        assert!(status(&p, sshd).unwrap().persisted);
        p.set_ufw(Some(Vec::new()));
        let on = status(&p, sshd).unwrap();
        assert!(on.enabled);
        assert!(!on.persisted);
    }

    fn input(port: &str, protocol: Protocol, from: &str, note: &str) -> NewRule {
        NewRule {
            port: port.into(),
            protocol,
            from: from.into(),
            note: note.into(),
        }
    }

    fn refusal(e: anyhow::Error) -> String {
        e.downcast::<SecurityError>().unwrap().to_string()
    }

    fn turned_on() -> FakePlatform {
        let p = FakePlatform::new();
        p.set_ufw(Some(Vec::new()));
        p
    }

    fn shown(firewall: &Firewall) -> Vec<String> {
        firewall
            .rules
            .iter()
            .map(|RuleView { rule: r, .. }| {
                format!(
                    "{}/{} from {} {:?} {}",
                    r.port,
                    r.protocol.as_deref().unwrap_or("-"),
                    r.from,
                    r.ip,
                    r.note.as_deref().unwrap_or("-")
                )
            })
            .collect()
    }

    const PORT: &str = "Port must be a number from 1 to 65535, or a range such as 49160:49200.";
    const FROM: &str = "From must be an IP address or a range such as 203.0.113.0/24.";
    const NOTE: &str = "A note can be up to 40 characters, without quotes.";

    #[test]
    fn a_port_is_one_number_from_1_to_65535_and_a_range_runs_low_to_high() {
        for ok in ["1", "65535", "49160:49200"] {
            assert!(wanted(&input(ok, Protocol::Tcp, "", "")).is_ok(), "{ok}");
        }
        for bad in ["0", "65536", "200:100", "100:100", "", "22/tcp", "ssh"] {
            let refused = wanted(&input(bad, Protocol::Tcp, "", "")).unwrap_err();
            assert_eq!(refused.to_string(), PORT, "{bad}");
        }
    }

    #[test]
    fn a_note_is_up_to_40_characters_without_quotes() {
        let forty = "n".repeat(40);
        assert!(wanted(&input("3478", Protocol::Udp, "", &forty)).is_ok());
        for bad in ["n".repeat(41), "say \"hi\"".into(), "it's".into()] {
            let refused = wanted(&input("3478", Protocol::Udp, "", &bad)).unwrap_err();
            assert_eq!(refused.to_string(), NOTE, "{bad}");
        }
    }

    #[test]
    fn from_is_anywhere_an_address_or_a_range() {
        for ok in ["203.0.113.0/24", "2001:db8::1", "Anywhere", ""] {
            assert!(
                wanted(&input("3478", Protocol::Udp, ok, "")).is_ok(),
                "{ok}"
            );
        }
        for bad in [
            "203.0.113.0/33",
            "example.com",
            "203.0.113.0/",
            "2001:db8::/129",
        ] {
            let refused = wanted(&input("3478", Protocol::Udp, bad, "")).unwrap_err();
            assert_eq!(refused.to_string(), FROM, "{bad}");
        }
    }

    #[test]
    fn both_adds_one_tcp_and_one_udp_rule() {
        let p = turned_on();
        let firewall = add(&p, &input("3478", Protocol::Both, "", "coturn")).unwrap();
        assert_eq!(
            p.calls_matching("ufw_add"),
            [
                "ufw_add 3478/tcp from Anywhere",
                "ufw_add 3478/udp from Anywhere"
            ]
        );
        assert_eq!(
            shown(&firewall),
            [
                "3478/tcp from Anywhere Both coturn",
                "3478/udp from Anywhere Both coturn"
            ]
        );
    }

    #[test]
    fn both_adds_only_the_udp_rule_when_the_tcp_one_is_there() {
        let p = turned_on();
        add(&p, &input("3478", Protocol::Tcp, "", "")).unwrap();
        let firewall = add(&p, &input("3478", Protocol::Both, "", "")).unwrap();
        assert_eq!(
            p.calls_matching("ufw_add"),
            [
                "ufw_add 3478/tcp from Anywhere",
                "ufw_add 3478/udp from Anywhere"
            ]
        );
        assert_eq!(firewall.rules.len(), 2);
    }

    #[test]
    fn both_is_refused_untouched_when_both_rules_are_there() {
        let p = turned_on();
        add(&p, &input("3478", Protocol::Both, "", "")).unwrap();
        let again = add(&p, &input("3478", Protocol::Both, "Anywhere", "")).unwrap_err();
        assert_eq!(refusal(again), "That rule is already there.");
        assert_eq!(p.calls_matching("ufw_add").len(), 2);
    }

    #[test]
    fn a_rule_from_a_range_is_added_for_its_family_and_from_anywhere_for_both() {
        let p = turned_on();
        add(&p, &input("3478", Protocol::Udp, "203.0.113.0/24", "")).unwrap();
        let firewall = add(&p, &input("443", Protocol::Udp, "Anywhere", "")).unwrap();
        assert_eq!(
            shown(&firewall),
            [
                "3478/udp from 203.0.113.0/24 V4 -",
                "443/udp from Anywhere Both -"
            ]
        );
        let firewall = add(&p, &input("3478", Protocol::Udp, "2001:DB8::/32", "")).unwrap();
        assert_eq!(shown(&firewall)[2], "3478/udp from 2001:db8::/32 V6 -");
    }

    #[test]
    fn a_source_is_written_as_ufw_stores_it_so_a_repeat_is_seen() {
        let p = turned_on();
        add(&p, &input("3478", Protocol::Udp, "203.0.113.7/24", "")).unwrap();
        add(&p, &input("22", Protocol::Tcp, "198.51.100.4/32", "")).unwrap();
        assert_eq!(
            p.calls_matching("ufw_add"),
            [
                "ufw_add 3478/udp from 203.0.113.0/24",
                "ufw_add 22/tcp from 198.51.100.4"
            ]
        );
        let again = add(&p, &input("3478", Protocol::Udp, "203.0.113.0/24", "")).unwrap_err();
        assert_eq!(refusal(again), "That rule is already there.");
    }

    #[test]
    fn a_rule_added_over_ssh_between_two_adds_is_seen_by_the_second() {
        let p = turned_on();
        add(&p, &input("3478", Protocol::Udp, "", "")).unwrap();
        let mut rules = p.ufw_status().unwrap().unwrap();
        let mut by_hand = rules[0].clone();
        by_hand.protocol = Some("tcp".into());
        rules.push(by_hand);
        p.set_ufw(Some(rules));
        let again = add(&p, &input("3478", Protocol::Both, "", "")).unwrap_err();
        assert_eq!(refusal(again), "That rule is already there.");
        assert_eq!(p.calls_matching("ufw_add").len(), 1);
    }

    #[test]
    fn an_add_while_the_firewall_is_off_is_refused() {
        let p = FakePlatform::new();
        let off = add(&p, &input("3478", Protocol::Udp, "", "")).unwrap_err();
        assert_eq!(refusal(off), "The firewall is off; turn it on first.");
        assert!(p.calls_matching("ufw_add").is_empty());
    }

    #[test]
    fn a_refused_add_says_what_ufw_said_and_adds_nothing_after_it() {
        let p = turned_on();
        p.fail_next("ufw_add 3478/tcp");
        let refused = add(&p, &input("3478", Protocol::Both, "", "")).unwrap_err();
        assert_eq!(refusal(refused), "The host refused: scripted failure");
        assert_eq!(
            p.calls_matching("ufw_add"),
            ["ufw_add 3478/tcp from Anywhere"]
        );
        assert_eq!(p.ufw_status().unwrap(), Some(Vec::new()));
    }

    fn held(port: &str, protocol: Option<&str>, from: &str) -> FirewallRule {
        FirewallRule {
            port: port.into(),
            protocol: protocol.map(str::to_string),
            destination: None,
            from: from.into(),
            action: RuleAction::Allow,
            direction: Direction::In,
            ip: if from == ANYWHERE {
                IpVersion::Both
            } else {
                IpVersion::V4
            },
            note: None,
            log: None,
        }
    }

    fn holding(rules: Vec<FirewallRule>) -> FakePlatform {
        let p = FakePlatform::new();
        p.set_ufw(Some(rules));
        p
    }

    fn protection(p: &FakePlatform) -> Vec<(String, bool)> {
        status(p, p.sshd_effective().unwrap())
            .unwrap()
            .rules
            .iter()
            .map(|r| (shown_rule(&r.rule), r.protected))
            .collect()
    }

    fn shown_rule(r: &FirewallRule) -> String {
        let port = match &r.protocol {
            Some(protocol) => format!("{}/{protocol}", r.port),
            None => r.port.clone(),
        };
        format!("{:?} {:?} {port} from {}", r.action, r.direction, r.from)
    }

    #[test]
    fn ssh_80_443_and_the_openssh_profile_from_anywhere_are_protected() {
        let p = holding(vec![
            held("22", Some("tcp"), ANYWHERE),
            held("80", Some("tcp"), ANYWHERE),
            held("443", None, ANYWHERE),
            held("OpenSSH", None, ANYWHERE),
            held("Nginx Full", None, ANYWHERE),
            held("3478", Some("udp"), ANYWHERE),
        ]);
        assert_eq!(
            protection(&p),
            [
                ("Allow In 22/tcp from Anywhere".into(), true),
                ("Allow In 80/tcp from Anywhere".into(), true),
                ("Allow In 443 from Anywhere".into(), true),
                ("Allow In OpenSSH from Anywhere".into(), true),
                ("Allow In Nginx Full from Anywhere".into(), true),
                ("Allow In 3478/udp from Anywhere".into(), false),
            ]
        );
    }

    #[test]
    fn a_udp_rule_a_scoped_source_a_deny_and_an_outbound_rule_on_the_ssh_port_are_not_protected() {
        let deny = FirewallRule {
            action: RuleAction::Deny,
            ..held("22", Some("tcp"), ANYWHERE)
        };
        let out = FirewallRule {
            direction: Direction::Out,
            ..held("22", Some("tcp"), ANYWHERE)
        };
        let p = holding(vec![
            held("22", Some("udp"), ANYWHERE),
            held("22", Some("tcp"), "203.0.113.0/24"),
            deny,
            out,
        ]);
        assert!(
            protection(&p).iter().all(|(_, kept)| !kept),
            "{:?}",
            protection(&p)
        );
    }

    #[test]
    fn protection_follows_the_port_sshd_reports() {
        let p = holding(vec![
            held("2222", Some("tcp"), ANYWHERE),
            held("22", Some("tcp"), ANYWHERE),
        ]);
        p.set_sshd(Sshd {
            port: 2222,
            password_auth: true,
        });
        assert_eq!(
            protection(&p),
            [
                ("Allow In 2222/tcp from Anywhere".into(), true),
                ("Allow In 22/tcp from Anywhere".into(), false),
            ]
        );
    }

    #[test]
    fn removing_a_rule_held_for_both_families_takes_both_halves_and_leaves_its_sibling() {
        let p = holding(vec![
            held("3478", Some("udp"), ANYWHERE),
            held("3478", Some("tcp"), ANYWHERE),
        ]);
        let firewall = remove(&p, &held("3478", Some("udp"), ANYWHERE)).unwrap();
        assert_eq!(
            p.calls_matching("ufw_delete"),
            ["ufw_delete 3478/udp from Anywhere"]
        );
        assert_eq!(shown(&firewall), ["3478/tcp from Anywhere Both -"]);
    }

    #[test]
    fn removing_a_rule_that_is_already_gone_succeeds_with_the_list() {
        let p = holding(vec![held("3478", Some("tcp"), ANYWHERE)]);
        let firewall = remove(&p, &held("3478", Some("udp"), ANYWHERE)).unwrap();
        assert_eq!(shown(&firewall), ["3478/tcp from Anywhere Both -"]);
        assert!(p.calls_matching("ufw_delete").is_empty());
    }

    #[test]
    fn a_protected_rule_is_refused_removal_and_ufw_is_not_called() {
        let p = holding(vec![held("22", Some("tcp"), ANYWHERE)]);
        let kept = remove(&p, &held("22", Some("tcp"), ANYWHERE)).unwrap_err();
        assert_eq!(
            refusal(kept),
            "That rule is Protected and cannot be removed."
        );
        assert!(p.calls_matching("ufw_delete").is_empty());
        assert_eq!(p.ufw_status().unwrap().unwrap().len(), 1);
    }

    #[test]
    fn a_hand_added_deny_from_one_address_is_removed() {
        let deny = FirewallRule {
            port: ANYWHERE.into(),
            action: RuleAction::Deny,
            ..held("", None, "198.51.100.7")
        };
        let p = holding(vec![held("22", Some("tcp"), ANYWHERE), deny.clone()]);
        let firewall = remove(&p, &deny).unwrap();
        assert_eq!(
            p.calls_matching("ufw_delete"),
            ["ufw_delete Anywhere from 198.51.100.7"]
        );
        assert_eq!(shown(&firewall), ["22/tcp from Anywhere Both -"]);
    }

    #[test]
    fn a_removal_while_the_firewall_is_off_is_refused() {
        let p = FakePlatform::new();
        let off = remove(&p, &held("3478", Some("udp"), ANYWHERE)).unwrap_err();
        assert_eq!(refusal(off), "The firewall is off; turn it on first.");
        assert!(p.calls_matching("ufw_delete").is_empty());
    }

    #[test]
    fn a_refused_removal_says_what_ufw_said_and_reads_the_rules_again() {
        let p = holding(vec![held("3478", Some("udp"), ANYWHERE)]);
        p.fail_next("ufw_delete 3478/udp");
        let refused = remove(&p, &held("3478", Some("udp"), ANYWHERE)).unwrap_err();
        assert_eq!(refusal(refused), "The host refused: scripted failure");
        let calls = p.calls();
        assert!(
            position(&calls, "ufw_delete") < position(&calls, "ufw_status"),
            "{calls:#?}"
        );
    }

    #[test]
    fn the_firewall_turns_on_where_installing_ufw_removed_netfilter_persistent() {
        let p = FakePlatform::new();
        p.write_file(Path::new(RULES_V4), "*filter\nCOMMIT\n", 0o644)
            .unwrap();
        p.fail_next("service disable-now netfilter-persistent");
        enable(&p).unwrap();
        assert_eq!(p.calls_matching("ufw_enable").len(), 1);
        assert!(p.calls_matching("service disable-now").is_empty());
        assert!(status(&p, p.sshd_effective().unwrap()).unwrap().enabled);
    }

    #[test]
    fn a_failing_sshd_read_stops_everything() {
        let p = FakePlatform::new();
        p.fail_next("sshd_effective");
        assert!(enable(&p).is_err());
        assert!(p.calls_matching("ufw_apply").is_empty());
        assert!(p.calls_matching("install_packages").is_empty());
    }
}
