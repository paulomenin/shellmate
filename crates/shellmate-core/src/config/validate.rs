//! The static checks of a parsed config (no secrets read, nothing built).

use super::*;

impl Config {
    /// Checks that need no plugin registry.
    pub(super) fn check_static(&self) -> Result<()> {
        self.check_version_and_runtime()?;
        self.check_context()?;
        self.check_shortcuts()?;
        self.check_conversation()?;
        self.check_secrets()?;
        self.check_history()?;
        self.check_actions()?;
        self.check_validator()?;
        self.check_chains()?;
        self.check_models()?;
        self.check_plugin_ids()?;
        self.check_providers()
    }

    fn check_version_and_runtime(&self) -> Result<()> {
        if self.version != 1 {
            return Err(Error::new(
                "config.invalid",
                format!("unsupported config version {}", self.version),
            )
            .with_hint("this build understands `version = 1`"));
        }
        if self.runtime.mode != "oneshot" {
            return Err(Error::new(
                "config.unsupported",
                format!(
                    "runtime.mode = \"{}\" is not supported yet",
                    self.runtime.mode
                ),
            )
            .with_hint("use \"oneshot\""));
        }
        Ok(())
    }

    fn check_context(&self) -> Result<()> {
        if self.context.git_log_lines > 20 {
            return Err(Error::new(
                "config.invalid",
                "context.git_log_lines must be 0..=20",
            ));
        }
        if self.context.default_level > 4 {
            return Err(Error::new(
                "config.invalid",
                "context.default_level must be 0..=4",
            ));
        }
        Ok(())
    }

    fn check_shortcuts(&self) -> Result<()> {
        for (key, action) in &self.input.shortcuts {
            Shortcut::parse(key).map_err(|e| in_field("input.shortcuts", e))?;
            if !KNOWN_ACTIONS.contains(&action.as_str()) {
                return Err(Error::new(
                    "config.invalid",
                    format!("input.shortcuts: `{key}` maps to unknown action `{action}`"),
                )
                .with_hint(format!("known actions: {}", KNOWN_ACTIONS.join(", "))));
            }
        }
        Ok(())
    }

    fn check_conversation(&self) -> Result<()> {
        if self.conversation.max_turns == 0 {
            return Err(Error::new(
                "config.invalid",
                "conversation.max_turns must be at least 1",
            )
            .with_hint("it is the number of turns kept per conversation; use store = \"none\" to turn follow-ups off"));
        }
        if self.conversation.store != "none" {
            builtin_id(&self.conversation.store).map_err(|e| in_field("conversation.store", e))?;
        }
        duration_in("audit.retention", &self.audit.retention)?;
        duration_in("conversation.idle_timeout", &self.conversation.idle_timeout)?;
        Ok(())
    }

    fn check_secrets(&self) -> Result<()> {
        let cmd_timeout = duration_in("secrets.cmd_timeout", &self.secrets.cmd_timeout)?;
        if cmd_timeout.is_zero() || cmd_timeout > std::time::Duration::from_secs(120) {
            return Err(Error::new(
                "config.invalid",
                "secrets.cmd_timeout must be between 1s and 120s",
            ));
        }
        if let Some(name) = self.secrets.pass_env.iter().find(|n| !is_env_name(n)) {
            return Err(Error::new(
                "config.invalid",
                format!("secrets.pass_env: `{name}` is not an environment variable name"),
            ));
        }
        Ok(())
    }

    fn check_history(&self) -> Result<()> {
        if self.conversation.history.strategy != "window" {
            return Err(Error::new(
                "config.unsupported",
                format!(
                    "conversation.history.strategy = \"{}\" is not supported yet",
                    self.conversation.history.strategy
                ),
            )
            .with_hint("use \"window\""));
        }
        Ok(())
    }

    fn check_actions(&self) -> Result<()> {
        for (name, a) in &self.actions {
            if !LLM_ACTIONS.contains(&name.as_str()) {
                return Err(Error::new(
                    "config.invalid",
                    format!("actions.{name}: unknown action"),
                )
                .with_hint(format!("actions with settings: {}", LLM_ACTIONS.join(", "))));
            }
            if let Some(t) = &a.idle_timeout {
                duration_in(&format!("actions.{name}.idle_timeout"), t)?;
            }
        }
        Ok(())
    }

    fn check_validator(&self) -> Result<()> {
        duration_in("validator.timeout", &self.validator.timeout)?;
        if !(0.5..=1.0).contains(&self.validator.min_confidence) {
            return Err(Error::new(
                "config.invalid",
                "validator.min_confidence must be between 0.5 and 1",
            ));
        }
        Ok(())
    }

    /// Every model a chain names is defined.
    fn check_chains(&self) -> Result<()> {
        for (list, names) in [
            ("llm.chain", &self.llm.chain),
            ("validator.chain", &self.validator.chain),
        ] {
            if let Some(name) = names.iter().find(|n| !self.models.contains_key(*n)) {
                return Err(Error::new(
                    "config.invalid",
                    format!("{list} refers to unknown model `{name}`"),
                )
                .with_hint(defined_hint(
                    "models",
                    "models.<name>",
                    self.models.keys(),
                )));
            }
        }
        Ok(())
    }

    /// Each model names a known plugin and provider, and sets no key its provider sets too.
    fn check_models(&self) -> Result<()> {
        for (name, m) in &self.models {
            builtin_id(&m.plugin).map_err(|e| in_field(&format!("models.{name}"), e))?;
            let p = self.providers.get(&m.provider).ok_or_else(|| {
                Error::new(
                    "config.invalid",
                    format!("models.{name} refers to unknown provider `{}`", m.provider),
                )
                .with_hint(defined_hint(
                    "providers",
                    "providers.<name>",
                    self.providers.keys(),
                ))
            })?;
            if let Some(key) = m.settings.keys().find(|k| p.settings.contains_key(*k)) {
                return Err(Error::new(
                    "config.invalid",
                    format!(
                        "`{key}` is set in models.{name} and in providers.{}",
                        m.provider
                    ),
                )
                .with_hint(
                    "set it in one place: the provider for the connection, the model for the model",
                ));
            }
        }
        Ok(())
    }

    fn check_plugin_ids(&self) -> Result<()> {
        for id in self
            .pipeline
            .llm
            .iter()
            .filter(|i| i.as_str() != "...")
            .chain(self.plugins.keys())
        {
            builtin_id(id)?;
        }
        Ok(())
    }

    fn check_providers(&self) -> Result<()> {
        for (name, p) in &self.providers {
            if p.max_context_level.is_some_and(|l| l > 4) {
                return Err(Error::new(
                    "config.invalid",
                    format!("providers.{name}.max_context_level must be 0..=4"),
                ));
            }
        }
        Ok(())
    }
}

/// Puts the config field in front of an error about its value.
fn in_field(field: &str, e: Error) -> Error {
    Error::new(e.code, format!("{field}: {}", e.message))
}

fn duration_in(field: &str, value: &str) -> Result<std::time::Duration> {
    parse_duration(value).map_err(|e| in_field(field, e))
}

fn is_env_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with(|c: char| c.is_ascii_digit())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// The hint for a reference to something that is not defined: what is, or how to define one.
fn defined_hint<'a>(what: &str, table: &str, keys: impl Iterator<Item = &'a String>) -> String {
    let known: Vec<_> = keys.map(String::as_str).collect();
    if known.is_empty() {
        format!("no {what} are defined (add a [{table}] table)")
    } else {
        format!("defined {what}: {}", known.join(", "))
    }
}
