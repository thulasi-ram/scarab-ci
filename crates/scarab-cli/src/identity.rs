//! `scarab identity`: cloud identities (ADR-0090).
//!
//! `export` prints what a cloud is given once to trust this install's cloud
//! identity credentials: the token issuer, the JWKS and the CA bundle. How
//! each cloud takes them is that cloud's business (and its plugin's); this
//! prints the material and nothing cloud-specific.

use clap::{Args, Subcommand};

use crate::security::{Api, Conn};

#[derive(Debug, Subcommand)]
pub enum IdentityCommand {
    /// Print the install's cloud identity trust material
    /// (`GET /v1/cloud-identities/trust`): the token issuer, the JWKS and
    /// the CA bundle, as JSON. A cloud that takes tokens is given the
    /// issuer and the JWKS; one that takes certificates, the CA bundle.
    /// Nothing is fetched from Scarab afterwards.
    Export(ExportArgs),
}

#[derive(Debug, Args)]
pub struct ExportArgs {
    /// Print only the JWKS document, for a file a cloud is given.
    #[arg(long, conflicts_with = "ca")]
    pub jwks: bool,
    /// Print only the CA bundle (PEM), for a file a cloud is given.
    #[arg(long)]
    pub ca: bool,
    #[command(flatten)]
    pub conn: Conn,
}

pub async fn run(cmd: IdentityCommand) -> i32 {
    match cmd {
        IdentityCommand::Export(args) => export(args).await,
    }
}

async fn export(args: ExportArgs) -> i32 {
    let api = Api::new(&args.conn.server, &args.conn.token);
    let trust = match api.get_json("/v1/cloud-identities/trust").await {
        Ok(v) => v,
        Err(code) => return code,
    };
    let out = if args.jwks {
        serde_json::to_string_pretty(&trust["jwks"]).unwrap_or_default()
    } else if args.ca {
        match trust["ca_bundle_pem"].as_str() {
            Some(pem) => pem.trim_end().to_string(),
            None => {
                eprintln!("error: the server's answer has no `ca_bundle_pem`");
                return 1;
            }
        }
    } else {
        serde_json::to_string_pretty(&trust).unwrap_or_default()
    };
    println!("{out}");
    0
}
