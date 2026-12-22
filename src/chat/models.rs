//! Read, select and persist the active harness's model settings.
use super::output::{print_colored, LIGHT_GRAY};
use crate::acp::{Client, ConfigKind, ConfigValue};
use crate::config::ModelSettings;
use anyhow::Result;
use inquire::{InquireError, Select};
use std::path::Path;

pub(super) fn current_settings(client: &Client) -> ModelSettings {
    ModelSettings {
        model: client
            .select_config_option(ConfigKind::Model)
            .map(|o| o.current_value.clone()),
        thinking: client
            .select_config_option(ConfigKind::Thinking)
            .map(|o| o.current_value.clone()),
        model_config: client.model_config_values(),
    }
}

fn save_model(client: &Client, root: &Path, harness: &str) -> Result<()> {
    crate::config::update(root, |config| {
        let config = if config["harness"] == harness {
            config
        } else {
            if !config["harness_settings"].is_object() {
                config["harness_settings"] = serde_json::json!({});
            }
            if !config["harness_settings"][harness].is_object() {
                config["harness_settings"][harness] = serde_json::json!({});
            }
            &mut config["harness_settings"][harness]
        };
        let settings = current_settings(client);
        config["model"] = settings.model.into();
        config["thinking"] = settings.thinking.into();
        let model_config = settings.model_config;
        if model_config.is_empty() {
            if let Some(config) = config.as_object_mut() {
                config.remove("model_config");
            }
        } else {
            config["model_config"] = serde_json::to_value(model_config)?;
        }
        Ok(())
    })
}

pub(super) async fn change_model(client: &mut Client, root: &Path, harness: &str) -> Result<()> {
    if !change_setting(client, ConfigKind::Model).await? {
        return Ok(());
    }
    save_model(client, root, harness)?;
    if change_setting(client, ConfigKind::Thinking).await? {
        save_model(client, root, harness)?;
        // Each answer can change the options, so ask from the latest list.
        let mut asked = Vec::new();
        while let Some(option) = client
            .model_config_options()
            .into_iter()
            .find(|option| !asked.iter().any(|id| id == option.id()))
            .cloned()
        {
            asked.push(option.id().to_owned());
            let Some(value) = crate::prompts::choose_model_config(&option)? else {
                break;
            };
            if value != option.value() {
                client.set_config_option(option.id(), value).await?;
            }
            save_model(client, root, harness)?;
        }
    }
    let mut summary = format!(
        "Model: {} · Reasoning: {}",
        client
            .current_config_label(ConfigKind::Model)
            .unwrap_or("default"),
        client
            .current_config_label(ConfigKind::Thinking)
            .unwrap_or("default"),
    );
    for option in client.model_config_options() {
        summary.push_str(&format!(" · {}: {}", option.name(), option.current_label()));
    }
    print_colored(true, LIGHT_GRAY, &format!("{summary}\n"));
    Ok(())
}

async fn change_setting(client: &mut Client, kind: ConfigKind) -> Result<bool> {
    let label = match kind {
        ConfigKind::Model => "Select model",
        ConfigKind::Thinking => "Select reasoning level",
    };
    let Some(option) = client.select_config_option(kind) else {
        print_colored(
            true,
            LIGHT_GRAY,
            "The harness does not offer this setting.\n",
        );
        return Ok(true);
    };
    let id = option.id.clone();
    let current = option.current_value.clone();
    let cursor = option.cursor();
    let choices = option.choices.clone();
    let selected =
        match crate::prompts::select(Select::new(label, choices).with_starting_cursor(cursor)) {
            Ok(selected) => selected,
            Err(InquireError::OperationCanceled | InquireError::OperationInterrupted) => {
                return Ok(false)
            }
            Err(error) => return Err(error.into()),
        };
    if selected.value != current {
        client
            .set_config_option(&id, ConfigValue::Select(selected.value))
            .await?;
    }
    Ok(true)
}

pub(super) async fn restore(
    client: &mut Client,
    harness: &dyn crate::harness::Harness,
    config: &crate::config::AgentConfig,
    saved: Option<&ModelSettings>,
    resuming: bool,
) -> Result<()> {
    // Older logs have no model snapshot, so use the harness defaults.
    if !resuming || harness.resets_model_on_resume() {
        let (model, thinking, extra) = match saved {
            Some(s) => (s.model.as_deref(), s.thinking.as_deref(), &s.model_config),
            None => (
                config.model.as_deref(),
                config.thinking.as_deref(),
                &config.model_config,
            ),
        };
        apply_selection(client, ConfigKind::Model, model).await?;
        if let (true, Some(model)) = (resuming, model) {
            anyhow::ensure!(
                client.select_config_option(ConfigKind::Model).is_some_and(|o| o.current_value == model),
                "{} could not restore model {model:?}. Start a new chat and choose an available model with /model.", harness.display_name()
            );
        }
        apply_selection(client, ConfigKind::Thinking, thinking).await?;
        apply_model_config(client, extra).await?;
    }
    Ok(())
}

async fn apply_selection(
    client: &mut Client,
    kind: ConfigKind,
    selection: Option<&str>,
) -> Result<()> {
    if let Some(selection) = selection {
        if !client.set_config(kind, selection).await? {
            let name = match kind {
                ConfigKind::Model => "model",
                ConfigKind::Thinking => "reasoning level",
            };
            eprintln!("warning: saved {name} {selection:?} is unavailable; using the default");
        }
    }
    Ok(())
}

async fn apply_model_config(
    client: &mut Client,
    values: &std::collections::BTreeMap<String, ConfigValue>,
) -> Result<()> {
    for (id, value) in values {
        if !client.set_model_config(id, value).await? {
            eprintln!(
                "warning: saved model setting {id:?} {value} is unavailable; using the default"
            );
        }
    }
    Ok(())
}
