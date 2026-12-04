use anyhow::Result;
use clap::Parser;
use forwarding_relayer::{Allowlist, Backend, Cli, Command, Relayer};

#[tokio::main]
async fn main() -> Result<()> {
    // Initialize tracing
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    // Parse CLI
    let cli = Cli::parse();

    match cli.command {
        Command::Relayer(config) => {
            forwarding_relayer::init_metrics_exporter(config.metrics_port)?;
            // Create and run relayer
            let relayer = Relayer::new(config).await?;
            relayer.run().await
        }
        Command::Backend(config) => {
            forwarding_relayer::init_metrics_exporter(config.metrics_port)?;
            // Create and run backend
            let allowlist = Allowlist::from_config(&config.allowlist)?;
            allowlist.log_effective();
            let backend = Backend::new(
                config.port,
                config.db_path,
                config.metrics_port.is_some(),
                allowlist,
            )?;
            backend.serve().await
        }
        Command::DeriveAddress {
            dest_domain,
            dest_recipient,
            token_id,
            custom_hook_id,
            custom_hook_metadata,
        } => {
            // Derive forwarding address
            let address = forwarding_relayer::derive_forwarding_address(
                dest_domain,
                &dest_recipient,
                &token_id,
                custom_hook_id.as_deref(),
                custom_hook_metadata.as_deref(),
            )?;
            println!("{}", address);
            Ok(())
        }
        Command::DerivePrivateKey { mnemonic } => {
            // Derive private key from mnemonic
            let private_key = forwarding_relayer::derive_private_key_from_mnemonic(&mnemonic)?;
            println!("{}", private_key);
            Ok(())
        }
    }
}
