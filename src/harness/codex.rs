use std::collections::BTreeMap;
use std::fs;

use crate::config::paths;
use crate::runtime::any_variable_set;
use anyhow::Result;
use serde_json::{Map, Value};

use super::{
    link_file, owner_directory, AdapterSpec, Authentication, Harness, LaunchContext, LaunchOptions,
};

pub static CODEX: Codex = Codex;

pub struct Codex;

impl Harness for Codex {
    fn id(&self) -> &'static str {
        "codex"
    }

    fn retains_instructions_on_resume(&self) -> bool {
        true
    }

    fn display_name(&self) -> &'static str {
        "Codex"
    }

    fn runtime_command(&self) -> &'static str {
        "codex"
    }

    fn adapter(&self) -> Option<AdapterSpec> {
        Some(AdapterSpec {
            package: "@agentclientprotocol/codex-acp",
            version: "2.16.1",
            min_version: "2.6.0",
            max_exclusive: "3.0.0",
            preview_versions: &["2.16.0", "2.16.1"],
            binary: "codex-acp",
        })
    }

    fn needs_builtin_approval(&self) -> bool {
        true
    }

    fn authentication(&self) -> Option<Authentication> {
        Some(Authentication {
            status_args: &["login", "status"],
            login_args: &["login"],
            has_provider_credentials: || {
                let (provider, _) = provider_settings();
                any_variable_set(&["CODEX_API_KEY", "OPENAI_API_KEY"]) || custom_provider(&provider)
            },
        })
    }

    fn launch_options(&self, context: LaunchContext<'_>) -> Result<LaunchOptions> {
        let agent_paths = paths(context.root);
        let runtime = agent_paths.runtime.join(self.id());
        let private_home = runtime.join("home");
        fs::create_dir_all(&private_home)?;
        let authentication =
            owner_directory("CODEX_HOME", ".codex").map(|home| home.join("auth.json"));
        link_file(authentication, &runtime.join("auth.json"))?;

        let mut options = LaunchOptions::default();
        options
            .env
            .insert("CODEX_HOME".into(), runtime.display().to_string());
        options
            .env
            .insert("HOME".into(), private_home.display().to_string());
        options.env.insert(
            "CODEX_PATH".into(),
            context.runtime_path.display().to_string(),
        );
        let (provider, wrapper) = provider_settings();
        options.env.extend(wrapper);
        if !provider.is_empty() {
            // codex-acp passes these to `codex app-server` and to each new thread.
            options
                .env
                .insert("CODEX_CONFIG".into(), Value::Object(provider).to_string());
        }
        options.system_prompt = Some(context.instruction.to_owned());
        Ok(options)
    }
}

fn custom_provider(config: &Map<String, Value>) -> bool {
    config
        .get("model_provider")
        .and_then(Value::as_str)
        .is_some_and(|id| id != "openai")
}

fn provider_settings() -> (Map<String, Value>, BTreeMap<String, String>) {
    let mut config = owner_provider_config();
    let mut wrapper = crate::runtime::provider_env("codex");
    let exported = ["CODEX_API_KEY", "OPENAI_API_KEY"]
        .into_iter()
        .find(|name| any_variable_set(&[name]));
    let endpoint = std::env::var("OPENAI_BASE_URL")
        .ok()
        .filter(|s| !s.is_empty());
    apply_provider(&mut config, &mut wrapper, exported, endpoint.as_deref());
    (config, wrapper)
}

// codex-acp checks for a login before prompting. Select a Responses provider
// so a wrapper can work without a login or writing a key into auth.json.
fn apply_provider(
    config: &mut Map<String, Value>,
    wrapper: &mut BTreeMap<String, String>,
    exported: Option<&str>,
    endpoint: Option<&str>,
) {
    if custom_provider(config) || config.contains_key("openai_base_url") {
        if wrapper.remove("OPENAI_BASE_URL").is_some() {
            wrapper.remove("OPENAI_API_KEY");
            wrapper.remove("CODEX_API_KEY");
        }
        if custom_provider(config) || exported.is_none() {
            return;
        }
    }
    let key = exported.or_else(|| {
        ["CODEX_API_KEY", "OPENAI_API_KEY"]
            .into_iter()
            .find(|name| wrapper.contains_key(*name))
    });
    let url = config
        .get("openai_base_url")
        .and_then(Value::as_str)
        .or(endpoint)
        .or_else(|| wrapper.get("OPENAI_BASE_URL").map(String::as_str));
    if url.is_none() && key.is_none() {
        return;
    }
    let mut provider = serde_json::json!({
        "name": "Shell",
        "base_url": url.unwrap_or("https://api.openai.com/v1"),
        "wire_api": "responses",
    });
    if let Some(key) = key {
        provider["env_key"] = key.into();
    }
    config.insert("model_provider".into(), "lazyagents_shell".into());
    config
        .entry("model_providers")
        .or_insert_with(|| serde_json::json!({}))["lazyagents_shell"] = provider;
}

fn owner_provider_config() -> Map<String, Value> {
    owner_directory("CODEX_HOME", ".codex")
        .and_then(|home| fs::read_to_string(home.join("config.toml")).ok())
        .map(|contents| provider_config(&contents))
        .unwrap_or_default()
}

/// The effective provider, the provider definitions, and the OpenAI base URL.
/// A key in the active profile replaces the top-level key.
fn provider_config(contents: &str) -> Map<String, Value> {
    let Ok(config) = contents.parse::<toml::Table>() else {
        return Map::new();
    };
    let profile = config
        .get("profile")
        .and_then(toml::Value::as_str)
        .and_then(|name| config.get("profiles")?.get(name));
    let mut carried = Map::new();
    for key in ["model_provider", "openai_base_url"] {
        let value = profile
            .and_then(|profile| profile.get(key))
            .or_else(|| config.get(key));
        if let Some(value) = value.and_then(|value| serde_json::to_value(value).ok()) {
            carried.insert(key.into(), value);
        }
    }
    if let Some(providers) = config
        .get("model_providers")
        .filter(|providers| providers.is_table())
        .and_then(|providers| serde_json::to_value(providers).ok())
    {
        carried.insert("model_providers".into(), providers);
    }
    carried
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn launch_uses_an_isolated_runtime_and_the_standard_system_prompt() {
        let root = tempdir().unwrap();
        let runtime = std::path::Path::new("/runtime/codex");
        let options = CODEX
            .launch_options(LaunchContext {
                root: root.path(),
                runtime_path: runtime,
                instruction: "You are a reviewer.",
            })
            .unwrap();

        assert_eq!(options.env["CODEX_PATH"], runtime.display().to_string());
        assert!(options.env["CODEX_HOME"].contains(".agents/runtime/codex"));
        assert!(options.env["HOME"].contains(".agents/runtime/codex/home"));
        assert_eq!(
            options.system_prompt.as_deref(),
            Some("You are a reviewer.")
        );
        assert!(options.session_meta.is_none());
    }

    #[test]
    fn carries_only_the_provider_of_the_active_profile() {
        let config = provider_config(
            r#"
model = "gpt-5"
model_provider = "openai"
openai_base_url = "https://proxy.example/v1"
profile = "local"

[profiles.local]
model_provider = "gateway"

[model_providers.gateway]
name = "Gateway"
base_url = "http://127.0.0.1:4000/v1"
env_key = "GATEWAY_KEY"

[mcp_servers.tools]
command = "tools"

[plugins.writer]
enabled = true
"#,
        );

        assert_eq!(
            Value::Object(config),
            serde_json::json!({
                "model_provider": "gateway",
                "openai_base_url": "https://proxy.example/v1",
                "model_providers": {
                    "gateway": {
                        "name": "Gateway",
                        "base_url": "http://127.0.0.1:4000/v1",
                        "env_key": "GATEWAY_KEY"
                    }
                }
            })
        );
    }

    #[test]
    fn shell_provider_uses_an_env_reference_and_respects_configured_routes() {
        let wrapper = BTreeMap::from([
            (
                "OPENAI_BASE_URL".to_string(),
                "http://localhost:8080/v1".to_string(),
            ),
            ("OPENAI_API_KEY".to_string(), "sample-secret".to_string()),
        ]);
        let mut config = Map::new();
        apply_provider(&mut config, &mut wrapper.clone(), None, None);
        assert!(custom_provider(&config));
        let route = &config["model_providers"]["lazyagents_shell"];
        assert_eq!(route["env_key"], "OPENAI_API_KEY");
        assert_eq!(route["base_url"], "http://localhost:8080/v1");
        assert!(!serde_json::to_string(&config)
            .unwrap()
            .contains("sample-secret"));

        for document in [
            r#"openai_base_url = "https://example.com""#,
            r#"model_provider = "work""#,
        ] {
            let mut config = provider_config(document);
            let mut vars = wrapper.clone();
            apply_provider(&mut config, &mut vars, None, None);
            assert_eq!(config, provider_config(document));
            assert!(vars.is_empty());
        }
    }

    #[test]
    fn exported_keys_select_a_responses_provider_without_overriding_custom_providers() {
        for key in ["CODEX_API_KEY", "OPENAI_API_KEY"] {
            for (document, url) in [
                ("", "http://local/v1"),
                (
                    r#"openai_base_url = "http://configured/v1""#,
                    "http://configured/v1",
                ),
            ] {
                let mut config = provider_config(document);
                apply_provider(
                    &mut config,
                    &mut BTreeMap::new(),
                    Some(key),
                    Some("http://local/v1"),
                );
                let route = &config["model_providers"]["lazyagents_shell"];
                assert_eq!(route["env_key"], key);
                assert_eq!(route["base_url"], url);
                assert_eq!(route["wire_api"], "responses");
            }
            let mut config = provider_config(r#"model_provider = "custom""#);
            apply_provider(&mut config, &mut BTreeMap::new(), Some(key), None);
            assert_eq!(config["model_provider"], "custom");
        }
    }

    #[test]
    fn malformed_or_unrelated_config_carries_nothing() {
        assert!(provider_config("model_provider = ").is_empty());
        assert!(
            provider_config("model = \"gpt-5\"\n[mcp_servers.tools]\ncommand = \"x\"").is_empty()
        );
    }
}
