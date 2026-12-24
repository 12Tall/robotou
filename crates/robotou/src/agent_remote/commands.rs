//! Command approval uses the server's working directory, never the editor's SSH cache.
use super::{command_on_server, command_timeout, str_arg, App, CommandPlace, Value};
use robotou_core::{pane::AgentFileReview as Review, t};
use sha2::{Digest, Sha256};

pub(super) fn changed() -> String {
    t!("Command or workspace changed. Request a fresh review.")
}

struct Proposal {
    place: CommandPlace,
    generation: u64,
    review: Review,
    scope: [u8; 32],
    target: String,
}

impl App {
    pub(crate) fn agent_command_place(&self) -> Result<CommandPlace, String> {
        if self.remote.workspace.is_none() || self.agent_commands.workspace {
            return self.command_place().ok_or_else(|| {
                t!("Command server unavailable. Reconnect and request a fresh review.")
            });
        }
        let folder = self
            .agent_commands
            .folder
            .as_ref()
            .filter(|p| p.is_dir() && p.canonicalize().as_ref().ok() == Some(*p))
            .ok_or_else(|| t!("Choose a local folder with agent local, or use agent workspace."))?;
        Ok(CommandPlace {
            link: self
                .local_link
                .clone()
                .ok_or_else(|| t!("Local command server unavailable."))?,
            root: robotou_remote::server_files::plain_drive_path(&folder.to_string_lossy())
                .to_string(),
            windows: cfg!(windows),
            local: true,
        })
    }
    fn command_proposal(&self, input: &Value) -> Result<Proposal, String> {
        let command = str_arg(input, "command")?;
        if command.trim().is_empty() || command.contains('\0') {
            return Err(t!("Invalid shell command"));
        }
        let unavailable =
            || t!("Command server unavailable. Reconnect and request a fresh review.");
        let place = self.agent_command_place()?;
        let host = self
            .remote
            .workspace
            .as_ref()
            .filter(|_| !place.local)
            .map(|ws| ws.destination.as_str());
        let generation = if place.local {
            place.link.generation()
        } else {
            place.link.pin_connected().ok_or_else(unavailable)?.1
        };
        let target = host.map_or_else(|| t!("Local"), |host| format!("SSH · {host}"));
        // Only the digest is kept on the pending call. It is never serialized.
        let bytes = serde_json::to_vec(&(
            self.workspace_generation,
            self.agent_commands.revision,
            host,
            &place.root,
            place.windows,
            place.link.instance_id(),
            (!place.local).then_some(generation),
        ))
        .map_err(|_| changed())?;
        let scope = Sha256::digest(bytes).into();
        let bytes = serde_json::to_vec(&(scope, generation, input)).map_err(|_| changed())?;
        Ok(Proposal {
            scope,
            place,
            generation,
            review: Review::Command(Sha256::digest(bytes).into()),
            target,
        })
    }

    pub(crate) fn shell_scope(&self) -> Result<([u8; 32], String, String), String> {
        let p = self.command_proposal(&serde_json::json!({"command":"scope"}))?;
        Ok((p.scope, p.target, p.place.root))
    }

    pub(crate) fn command_review(&self, input: &Value) -> (Vec<String>, Option<Review>) {
        let Proposal {
            place,
            target,
            review,
            ..
        } = match self.command_proposal(input) {
            Ok(proposal) => proposal,
            Err(e) => return (vec![e.clone()], Some(Review::Unavailable(e))),
        };
        let shell = if place.windows {
            "cmd /c"
        } else if place.local {
            "$SHELL -c"
        } else {
            "$SHELL -lc"
        };
        let secs = command_timeout(input).as_secs();
        let cwd = robotou_remote::server_files::host_root(&place.root);
        let mut lines = vec![
            format!("{target} · {shell}"),
            t!("Directory · {cwd}", cwd),
            t!("Timeout · {secs}s", secs),
        ];
        // Keep even empty and trailing lines. Card wrapping must not hide a second command.
        for (i, line) in input["command"]
            .as_str()
            .unwrap_or_default()
            .split('\n')
            .enumerate()
        {
            lines.push(format!("{} {line}", if i == 0 { "$" } else { "│" }));
        }
        (lines, Some(review))
    }

    pub(crate) fn run_reviewed_command(
        &mut self,
        chat_id: u64,
        call_id: String,
        input: &Value,
        expected: Option<Review>,
    ) {
        let Ok(proposal) = self.command_proposal(input) else {
            return self.answer_agent(chat_id, call_id, false, changed());
        };
        if expected.as_ref() != Some(&proposal.review) {
            return self.answer_agent(chat_id, call_id, false, changed());
        }
        let command = input["command"].as_str().unwrap_or_default().to_owned();
        let timeout = command_timeout(input);
        self.spawn_job(chat_id, call_id, move || {
            command_on_server(
                &proposal.place,
                &command,
                "agent",
                timeout,
                Some(proposal.generation),
            )
        });
    }
}
