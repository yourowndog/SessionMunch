//! `sessionmunch capture-host`: native-messaging host for user-enrolled web
//! chat observation (MUNCH-022 prototype). See `docs/web-capture-host.md`.
//!
//! `serve` speaks the Chrome native-messaging framing on stdin/stdout, so it
//! never prints anything else to stdout. Nothing it stores is imported until
//! an operator runs `import chats --format observed` on the canonical lane.
use anyhow::{Context as _, Result};
use sessionmunch_core::Sanitizer;
use sessionmunch_workstream::{
    CaptureHost, HostedChatProvider, enroll_from_start, enroll_with_provisional,
    read_hosted_chat_export, read_provisional, reconcile,
};

use crate::cli::{CaptureHostCommand, CaptureHostProvider, ChatExportProvider};
use crate::config::Config;

fn root(config: &Config) -> std::path::PathBuf {
    config.data_dir.join("capture-host")
}

/// Run a `capture-host` subcommand.
///
/// # Errors
/// Propagates storage, enrollment and parse errors.
pub fn run(config: &Config, command: CaptureHostCommand) -> Result<()> {
    let sanitizer = Sanitizer::new(&config.sanitize).context("building canonical sanitizer")?;
    match command {
        CaptureHostCommand::Serve(args) => {
            let cap = args.lane_cap_mib.saturating_mul(1024 * 1024);
            let mut host = CaptureHost::open(&root(config), sanitizer, cap)?;
            let stdin = std::io::stdin();
            let stdout = std::io::stdout();
            host.serve(&mut stdin.lock(), &mut stdout.lock())
        }
        CaptureHostCommand::Enroll(args) => {
            let provider = provider_name(args.provider);
            if args.from_start {
                enroll_from_start(&root(config), provider, &args.conversation)?;
            }
            enroll_with_provisional(
                &root(config),
                provider,
                &args.conversation,
                args.provisional,
            )?;
            println!("enrolled");
            Ok(())
        }
        CaptureHostCommand::Reconcile(args) => {
            let provider = match args.provider {
                ChatExportProvider::ChatGpt => HostedChatProvider::ChatGpt,
                ChatExportProvider::Claude => HostedChatProvider::Claude,
                ChatExportProvider::Gemini => HostedChatProvider::Gemini,
            };
            let provisional = read_provisional(&args.provisional)?;
            let export =
                read_hosted_chat_export(&args.export, provider, &args.account, &sanitizer)?;
            let report = reconcile(&provisional, &export);
            println!("{}", serde_json::to_string_pretty(&report)?);
            Ok(())
        }
    }
}

const fn provider_name(p: CaptureHostProvider) -> &'static str {
    match p {
        CaptureHostProvider::ChatGpt => "chatgpt",
        CaptureHostProvider::Claude => "claude",
        CaptureHostProvider::Gemini => "gemini",
    }
}
