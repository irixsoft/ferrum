use clap::{CommandFactory, Parser};
use ferrum::cli;
use mimalloc::MiMalloc;

#[global_allocator]
static GLOBAL: MiMalloc = MiMalloc;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("FERRUM_LOG")
                .unwrap_or_else(|_| "info".into())
                .add_directive("rmcp::service=warn".parse()?),
        )
        .init();

    let cli = cli::Cli::parse();
    let Some(command) = cli.command else {
        if cli.self_check {
            println!("{}", cli::version_line());
            return Ok(());
        }
        cli::Cli::command().print_help()?;
        std::process::exit(2);
    };

    match command {
        cli::Command::Version => {
            println!("{}", cli::version_line());
            Ok(())
        }
        cli::Command::Doctor => match ferrum_platform::read_host() {
            Ok(info) => {
                println!("host    {} ({})", info.pretty_name, info.arch.as_str());
                println!("release {}", doctor_release_line(&info, cli::VERSION));
                println!("ferrum  {}", cli::version_line());
                if ferrum_platform::check_supported(&info).is_err() {
                    std::process::exit(1);
                }
                Ok(())
            }
            Err(e) => {
                eprintln!("{e}");
                std::process::exit(1);
            }
        },
        cli::Command::Serve { data_dir } => {
            ferrum::server::serve(std::path::Path::new(&data_dir)).await
        }
        cli::Command::Setup {
            data_dir,
            non_interactive,
            hostname,
            email,
            create_swap,
            staging,
        } => {
            let opts = ferrum::setup::SetupOpts {
                data_dir: data_dir.into(),
                non_interactive,
                hostname,
                email,
                create_swap,
                staging,
            };
            if let Err(e) = ferrum::setup::run(opts).await {
                eprintln!("\n  {e:#}\n");
                std::process::exit(1);
            }
            Ok(())
        }
        cli::Command::Passkey {
            command: cli::PasskeyCommand::Enroll { data_dir, user },
        } => {
            let url = report(
                ferrum::admin::enrollment_link(std::path::Path::new(&data_dir), user.as_deref())
                    .await,
            );
            println!("\n  Create a passkey:\n");
            println!("      {url}\n");
            println!(
                "  This link is single-use and expires in {} minutes.\n",
                ferrum_core::enrollment::TTL_MINUTES
            );
            Ok(())
        }
        cli::Command::Token {
            command:
                cli::TokenCommand::Create {
                    data_dir,
                    name,
                    read_only,
                },
        } => {
            let secret = report(
                ferrum::admin::mint_token(std::path::Path::new(&data_dir), &name, read_only).await,
            );
            let access = if read_only { "read-only" } else { "read-write" };
            println!("\n  API token \"{name}\" ({access}):\n");
            println!("      {secret}\n");
            println!("  This is the only time it is shown.\n");
            Ok(())
        }
        cli::Command::Deploy { slug, git_ref } => {
            let token = need_token();
            let code = report(ferrum::client::deploy(&slug, git_ref.as_deref(), &token).await);
            std::process::exit(code);
        }
        cli::Command::Status => {
            let token = need_token();
            report(ferrum::client::status(&token).await);
            Ok(())
        }
        cli::Command::Logs {
            slug,
            source,
            follow,
            lines,
        } => {
            let token = need_token();
            report(ferrum::client::logs(&slug, &source, follow, lines, &token).await);
            Ok(())
        }
        cli::Command::Restart { slug } => {
            let token = need_token();
            report(ferrum::client::restart(&slug, &token).await);
            Ok(())
        }
        cli::Command::Rollback { slug, to, restore } => {
            let token = need_token();
            let code =
                report(ferrum::client::rollback(&slug, to.as_deref(), restore, &token).await);
            std::process::exit(code);
        }
        cli::Command::Update { check } => {
            let token = need_token();
            let code = report(ferrum::client::update(check, &token).await);
            std::process::exit(code);
        }
    }
}

fn need_token() -> String {
    match cli::token_from() {
        Some(token) => token,
        None => {
            eprintln!("\n  Set FERRUM_TOKEN; mint one with `ferrum token create`.\n");
            std::process::exit(2);
        }
    }
}

fn doctor_release_line(info: &ferrum_platform::HostInfo, ferrum_version: &str) -> String {
    if info.distro_id == "ubuntu" {
        if let Some(release) =
            ferrum_platform::known_release(&info.codename).filter(|r| r.version == info.version_id)
        {
            return format!(
                "Ubuntu {} LTS ({}) — supported",
                release.version, release.codename
            );
        }
        return if info.codename.is_empty() {
            format!(
                "Ubuntu {} — not supported by Ferrum {ferrum_version}",
                info.version_id
            )
        } else {
            format!(
                "Ubuntu {} ({}) — not supported by Ferrum {ferrum_version}",
                info.version_id, info.codename
            )
        };
    }
    format!(
        "{} — not supported by Ferrum {ferrum_version}",
        info.pretty_name
    )
}

fn report<T>(result: anyhow::Result<T>) -> T {
    match result {
        Ok(value) => value,
        Err(e) => {
            eprintln!("\n  {e:#}\n");
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ferrum_platform::{Arch, HostInfo};

    #[test]
    fn doctor_release_line_names_supported_and_unknown_releases() {
        let supported = HostInfo {
            distro_id: "ubuntu".into(),
            version_id: "26.04".into(),
            codename: "resolute".into(),
            arch: Arch::X86_64,
            pretty_name: "Ubuntu 26.04 LTS".into(),
        };
        assert_eq!(
            doctor_release_line(&supported, "0.2.6"),
            "Ubuntu 26.04 LTS (resolute) — supported"
        );

        let unknown = HostInfo {
            distro_id: "ubuntu".into(),
            version_id: "25.10".into(),
            codename: "questing".into(),
            arch: Arch::X86_64,
            pretty_name: "Ubuntu 25.10".into(),
        };
        assert_eq!(
            doctor_release_line(&unknown, "0.2.6"),
            "Ubuntu 25.10 (questing) — not supported by Ferrum 0.2.6"
        );
    }
}
