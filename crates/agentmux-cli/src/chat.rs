use std::collections::BTreeMap;

use agentmux::run::{Retention, RunStore, StartRequest};
use agentmux_chat::Session;
use color_eyre::eyre::{Result, WrapErr as _, bail};

use crate::cli::{ChatArgs, DelegateArgs, PermissionArgs};

pub(super) async fn run(store: RunStore, args: ChatArgs, json: bool) -> Result<()> {
    if json {
        bail!("chat uses an interactive terminal and cannot be combined with --json");
    }

    let session = if let Some(resume) = args.resume {
        Session::Existing(resume.id().clone())
    } else {
        let (Some(delegate), Some(model)) = (args.delegate, args.model) else {
            bail!(
                "supply --delegate and --model for a new chat, or --resume to open a consultation"
            );
        };
        let cwd = match args.cwd {
            Some(cwd) => std::path::absolute(cwd).wrap_err("resolving --cwd")?,
            None => std::env::current_dir().wrap_err("determining the working directory")?,
        };
        if !cwd.is_dir() {
            bail!("--cwd {} is not a directory", cwd.display());
        }
        let delegate = DelegateArgs {
            delegate,
            model,
            effort: None,
            account: args.account,
            permissions: PermissionArgs::default(),
            billing: None,
        };
        Session::New(Box::new(StartRequest {
            delegate: delegate.build()?,
            question: String::new(),
            attachments: Vec::new(),
            mcp_servers: Vec::new(),
            cwd,
            retention: Retention::Ttl,
            env: BTreeMap::new(),
            billing: None,
            force_codex_exec: false,
            label: None,
        }))
    };
    if let Some(id) = agentmux_chat::run(store, session).await? {
        eprintln!("Consultation {id} · reopen with agentmux chat --resume {id}");
    }
    Ok(())
}
