use super::input::ChatInput;
use super::output::{print_colored, LIGHT_GRAY};
use super::{models, switching, ChatState};
use crate::acp::{Client, ConfigKind};
use crate::config::{paths, AgentConfig};
use crate::session::SessionLog;
use crate::terminal::interactive;
use anyhow::{bail, Result};
use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Command {
    Model,
    New,
    Sessions,
    Harness,
    Status,
    Quit,
}

pub struct CommandSpec {
    pub command: Command,
    pub name: &'static str,
    pub description: &'static str,
}

pub const COMMANDS: [CommandSpec; 6] = [
    CommandSpec {
        command: Command::Model,
        name: "/model",
        description: "select model and reasoning level",
    },
    CommandSpec {
        command: Command::New,
        name: "/new",
        description: "start new conversation",
    },
    CommandSpec {
        command: Command::Status,
        name: "/status",
        description: "show session status",
    },
    CommandSpec {
        command: Command::Quit,
        name: "/quit",
        description: "exit",
    },
    CommandSpec {
        command: Command::Sessions,
        name: "/sessions",
        description: "search and switch conversations",
    },
    CommandSpec {
        command: Command::Harness,
        name: "/harness",
        description: "continue with another harness, or use --fresh",
    },
];

impl Command {
    fn takes_input(self) -> bool {
        matches!(self, Self::Sessions | Self::Harness)
    }

    pub fn parse(text: &str) -> Option<Self> {
        if text == "/exit" {
            return Some(Self::Quit);
        }
        COMMANDS
            .iter()
            .find(|entry| {
                entry.name == text
                    || (entry.command.takes_input()
                        && text.split_whitespace().next() == Some(entry.name))
            })
            .map(|entry| entry.command)
    }
}

impl CommandSpec {
    pub fn completion(&self) -> String {
        if self.command.takes_input() {
            format!("{} ", self.name)
        } else {
            self.name.to_owned()
        }
    }
}

pub(super) async fn run(
    command: Command,
    arg: &str,
    client: &mut Client,
    root: &Path,
    config: &mut AgentConfig,
    state: &mut ChatState,
    input: &ChatInput,
) -> Result<()> {
    match command {
        Command::Quit => unreachable!(),
        Command::Status => print_status(client, root, &config.harness, state)?,
        Command::New | Command::Sessions | Command::Harness => {
            return switching::switch(command, arg, client, root, config, state, input).await;
        }
        Command::Model => {
            if !interactive() {
                bail!("/model needs an interactive terminal");
            }
            if let Err(error) = models::change_model(client, root, &config.harness).await {
                if error.downcast_ref::<crate::acp::ProtocolError>().is_none() {
                    return Err(error);
                }
                print_colored(true, "31", &format!("{}\n", client.friendly_error(&error)));
            }
        }
    }
    Ok(())
}

fn print_status(client: &Client, root: &Path, harness: &str, state: &ChatState) -> Result<()> {
    let config = AgentConfig::load(root)?;
    let mut text = format!(
        "native session: {}\nharness: {harness}\nmodel: {}\nreasoning: {}\npermissions: {}\n",
        client.session_id(),
        client
            .current_config_label(ConfigKind::Model)
            .unwrap_or("default"),
        client
            .current_config_label(ConfigKind::Thinking)
            .unwrap_or("default"),
        config.permission_mode
    );
    text.push_str(&format!("conversation: {}\n", state.conversation.id));
    if let Some(plan) = &state.pending {
        text.push_str(&format!(
            "pending history: {} {}\n",
            plan.turns,
            if plan.turns == 1 { "turn" } else { "turns" }
        ));
    }
    text.push_str(&format!("ACP: v{}\n", client.version()));
    if let Some(title) = SessionLog::title(&paths(root).sessions, &state.conversation.id) {
        text.push_str(&format!("name: {}\n", crate::markdown::sanitize(&title)));
    }
    for option in client.model_config_options() {
        text.push_str(&format!(
            "{}: {}\n",
            option.name().to_lowercase(),
            option.current_label()
        ));
    }
    if let Some((package, version)) = client.adapter() {
        text.push_str(&format!("adapter: {package} {version}\n"));
    }
    if let Some(usage) = client.context_usage() {
        text.push_str(&format!(
            "context: {} / {} tokens\n",
            usage.used, usage.size
        ));
        if let Some(cost) = &usage.cost {
            text.push_str(&format!("cost: {:.4} {}\n", cost.amount, cost.currency));
        }
    }
    if let Some(usage) = client.usage() {
        for (count, label) in [
            (usage.input_tokens, "input tokens"),
            (usage.output_tokens, "output tokens"),
            (usage.total_tokens, "total tokens"),
        ] {
            if let Some(count) = count {
                text.push_str(&format!("{label}: {count}\n"));
            }
        }
    }
    if client.usage().is_none() && client.context_usage().is_none() {
        text.push_str("usage: not reported by harness\n");
    }
    print_colored(interactive(), LIGHT_GRAY, &text);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn completions_match_local_commands() {
        for spec in COMMANDS {
            assert_eq!(Command::parse(spec.name), Some(spec.command));
            assert_eq!(Command::parse(spec.completion().trim()), Some(spec.command));
        }
        assert_eq!(Command::parse("/exit"), Some(Command::Quit));
        assert_eq!(Command::parse("/rename"), None);
        assert_eq!(Command::parse("/rename my session"), None);
        assert_eq!(Command::parse("/model extra"), None);
        assert_eq!(Command::parse("/plugin"), None);
        assert_eq!(Command::parse("/permissions"), None);
        assert_eq!(Command::parse("/resume"), None);
        assert_eq!(Command::parse("/resume Original"), None);
    }
}
