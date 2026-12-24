//! `[opencode.providers.<id>]` in a machine file: the OpenAI-compatible endpoints an opencode
//! consultation may reach, which its home of its own cannot find by itself.
//!
//! The driver hands opencode the one provider a consultation's model selects, generated from these
//! fields alone, so nothing else of the user's opencode configuration reaches it (ADR 0039).

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::{ConfigError, check_env_name};
use crate::delegate::{Billing, Delegate, DelegateError, Effort, Vendor};

/// `[opencode]` in a machine file.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpencodeConfig {
    /// Whether a consultation loads the user's opencode configuration when its caller names
    /// nothing.
    #[serde(default)]
    pub defaults: OpencodeDefaults,
    /// Whether a caller may ask for the user's opencode configuration.
    #[serde(default)]
    pub limits: OpencodeLimits,
    /// The providers by id, the `provider` of a model named `provider/id`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub providers: BTreeMap<String, OpencodeProvider>,
}

/// `[opencode.defaults]`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpencodeDefaults {
    /// Whether to skip the user's opencode configuration; `true` when unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ignore_user_config: Option<bool>,
}

/// `[opencode.limits]`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpencodeLimits {
    /// Whether a delegate may load the user's opencode configuration; `true` when unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_user_config: Option<bool>,
}

/// `[opencode.providers.<id>]`: one OpenAI-compatible endpoint.
///
/// A provider bills when it reaches a host other than `127.0.0.1` or `[::1]`, or reads a key, and
/// then must set `billing = "api"`; a keyless one on loopback must not.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpencodeProvider {
    /// The endpoint: `https://`, or `http://` on `127.0.0.1` or `[::1]`, without credentials.
    pub base_url: String,
    /// The machine environment variable holding the key, when the endpoint needs one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
    /// Which pricing a consultation on this provider runs on; `subscription` when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub billing: Option<Billing>,
    /// The models opencode is told of, by the id the endpoint serves each under.
    #[serde(default)]
    pub models: BTreeMap<String, OpencodeModel>,
}

/// `[opencode.providers.<id>.models.<id>]`: how much one model takes and gives, in tokens, and
/// the reasoning efforts it accepts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpencodeModel {
    /// The context window.
    pub context: u64,
    /// The longest answer, or opencode's default when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<u64>,
    /// The efforts the endpoint's `reasoning_effort` accepts, each of which a consultation may
    /// then ask for; opencode offers `low`, `medium` and `high` when none are listed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub efforts: Vec<Effort>,
}

/// One provider under its id: the one an opencode consultation's model selects, which its first
/// turn pins for every follow-up.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NamedProvider {
    /// The id, which opencode lists the provider's models under.
    pub id: String,
    /// The definition, which holds no secret: a key is named, never written.
    pub provider: OpencodeProvider,
}

impl OpencodeProvider {
    /// The key the provider `id` reads from the machine's environment, `host_env`, when it needs
    /// one.
    ///
    /// # Errors
    ///
    /// Returns [`DelegateError::Environment`] when the variable is not set, or holds a key agentmux
    /// could not keep out of its records.
    pub(crate) fn key<'env>(
        &self,
        id: &str,
        host_env: &'env BTreeMap<String, String>,
    ) -> Result<Option<&'env str>, DelegateError> {
        let Some(name) = &self.api_key_env else {
            return Ok(None);
        };
        let key = host_env.get(name).ok_or_else(|| {
            DelegateError::Environment(format!(
                "the opencode provider `{id}` reads its key from ${name}, which is not set in \
                 the environment agentmux was launched with."
            ))
        })?;
        // The driver redacts the key by finding it in what opencode sends, which these
        // characters, none of which a JSON serializer escapes, and this length make reliable.
        let findable = key.len() >= 16
            && key
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"._~-".contains(&byte));
        if !findable {
            return Err(DelegateError::Environment(format!(
                "the opencode provider `{id}` reads its key from ${name}, which holds no key \
                 agentmux can keep out of its records: it needs at least 16 characters, each \
                 a letter, a digit or one of `._~-`."
            )));
        }
        Ok(Some(key))
    }
}

impl OpencodeConfig {
    /// The provider `delegate`'s model selects, when it is an opencode delegate whose model names
    /// a configured provider.
    ///
    /// Any other model is left to opencode's own catalog, such as the local Ollama it discovers.
    ///
    /// # Errors
    ///
    /// Returns [`DelegateError::Environment`] when the provider does not declare the model:
    /// opencode would otherwise offer one its bundled catalog lists under the same provider id.
    pub fn selected_by(&self, delegate: &Delegate) -> Result<Option<NamedProvider>, DelegateError> {
        let selected = (delegate.vendor() == Vendor::Opencode)
            .then(|| delegate.model.as_str().split_once('/'))
            .flatten()
            .and_then(|(id, model)| Some((id, model, self.providers.get(id)?)));
        let Some((id, model, provider)) = selected else {
            return Ok(None);
        };
        if !provider.models.contains_key(model) {
            let declared: Vec<&str> = provider.models.keys().map(String::as_str).collect();
            return Err(DelegateError::Environment(format!(
                "the opencode provider `{id}` in the machine's agentmux.toml declares no model \
                 `{model}`; it declares: {}",
                declared.join(", ")
            )));
        }
        Ok(Some(NamedProvider {
            id: id.to_owned(),
            provider: provider.clone(),
        }))
    }

    pub(super) fn canonicalise_env_names(&mut self) {
        for provider in self.providers.values_mut() {
            if let Some(name) = provider.api_key_env.as_mut() {
                *name = super::canonical_env_name(name);
            }
        }
    }

    /// Refuse a provider that could leak a key, bill without saying so, or have opencode
    /// substitute something into its configuration.
    pub(super) fn validate(&self, path: &Path) -> Result<(), ConfigError> {
        let invalid = |what, value: &str, reason| ConfigError::InvalidName {
            path: path.to_path_buf(),
            what,
            value: value.to_owned(),
            reason,
        };
        for (id, provider) in &self.providers {
            // Each refusal names the provider rather than quoting a value, because the URL may
            // carry a password.
            let mut values = [id, &provider.base_url]
                .into_iter()
                .chain(&provider.api_key_env)
                .chain(provider.models.keys());
            // opencode reads `{env:…}` and `{file:…}` in the configuration it is handed.
            if values.any(|value| value.contains('{')) {
                return Err(invalid(
                    "the opencode provider",
                    id,
                    "has a value containing `{`, which opencode would read as a reference to a \
                     variable or a file",
                ));
            }
            let loopback = endpoint(&provider.base_url)
                .map_err(|reason| invalid("the opencode provider", id, reason))?;
            if let Some(name) = &provider.api_key_env {
                check_env_name(name).map_err(|reason| invalid("the variable", name, reason))?;
                if name.to_ascii_uppercase().starts_with("OPENCODE_") {
                    return Err(invalid(
                        "the variable",
                        name,
                        "is an `OPENCODE_` name, which every opencode launch removes",
                    ));
                }
            }
            let bills = !loopback || provider.api_key_env.is_some();
            match (bills, provider.billing == Some(Billing::Api)) {
                (true, false) => {
                    return Err(invalid(
                        "the opencode provider",
                        id,
                        "reaches a host other than 127.0.0.1 or [::1], or reads a key, so it \
                         must set `billing = \"api\"`",
                    ));
                }
                (false, true) => {
                    return Err(invalid(
                        "the opencode provider",
                        id,
                        "is keyless on 127.0.0.1 or [::1], which bills nothing, so it must not \
                         set `billing = \"api\"`",
                    ));
                }
                _ => {}
            }
        }
        Ok(())
    }
}

/// Whether `url`, a provider's endpoint, is on loopback, or why opencode must not be pointed at it.
///
/// Only the numeric loopback hosts count, because a name such as `localhost` resolves however the
/// machine says.
fn endpoint(url: &str) -> Result<bool, &'static str> {
    // opencode appends its routes to the URL as text, which a query or a fragment would swallow.
    if url.contains(['?', '#']) {
        return Err("has a `base_url` with a query or a fragment, which opencode cannot extend");
    }
    let uri: ureq::http::Uri = url.parse().map_err(|_| "has a `base_url` that is no URL")?;
    let authority = uri
        .authority()
        .ok_or("has a `base_url` that is no absolute URL")?;
    if authority.as_str().contains('@') {
        return Err("has a `base_url` carrying credentials, which belong in `api_key_env`");
    }
    let loopback = matches!(authority.host(), "127.0.0.1" | "[::1]");
    match uri.scheme_str() {
        Some("https") => Ok(loopback),
        Some("http") if loopback => Ok(true),
        Some("http") => {
            Err("has a plain HTTP `base_url` to a host other than 127.0.0.1 or [::1]; use https://")
        }
        _ => Err("has a `base_url` that is neither https:// nor http://"),
    }
}
