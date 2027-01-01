//! `scarab access`: who has access (ADR-0111 §5). The server writes the file;
//! this prints it.

use clap::{Args, Subcommand, ValueEnum};
use scarab_pipeline::url_path_segment;

use crate::security::{Api, Conn};

#[derive(Debug, Subcommand)]
pub enum AccessCommand {
    /// Print who has access, one row for each role, approver, group member,
    /// API token, connected app and service account.
    ///
    /// With `--org`, for an Admin of the org, also with an API token of role
    /// Admin. Without it, for an install-wide owner with a session: an API
    /// token belongs to one org. The server records each export as a security
    /// event.
    Export(ExportArgs),
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum Format {
    Json,
    Csv,
}

#[derive(Debug, Args)]
pub struct ExportArgs {
    /// Only access to this org.
    #[arg(long)]
    org: Option<String>,
    #[arg(long, value_enum, default_value = "json")]
    format: Format,
    #[command(flatten)]
    conn: Conn,
}

pub async fn run(cmd: AccessCommand) -> i32 {
    let AccessCommand::Export(args) = cmd;
    let format = match args.format {
        Format::Json => "json",
        Format::Csv => "csv",
    };
    let mut path = format!("/v1/access-review?format={format}");
    if let Some(org) = &args.org {
        path.push_str(&format!("&org={}", url_path_segment(org)));
    }
    let api = Api::new(&args.conn.server, &args.conn.token);
    match api.get_file(&path).await {
        Ok(text) if matches!(args.format, Format::Csv) && !is_whole(&text) => {
            eprintln!(
                "error: the access review was cut off before its last row, so it is not whole; \
                 run the command again"
            );
            1
        }
        Ok(text) => {
            print!("{text}");
            0
        }
        Err(code) => code,
    }
}

/// Does the CSV have the row that the server writes last, when it has written
/// all the others? No cell can look like it: a quote in one is doubled.
fn is_whole(csv: &str) -> bool {
    csv.strip_suffix("\r\n")
        .and_then(|rows| rows.rsplit("\r\n").next())
        .is_some_and(|last| last.starts_with("\"end_of_review\","))
}
