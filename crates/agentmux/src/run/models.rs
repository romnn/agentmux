//! Asking which models a delegate can run.

use std::collections::BTreeMap;
use std::path::Path;

use crate::config::Config;
use crate::delegate::{AccountAlias, Delegate, ModelId, PermissionOptions, Vendor};
use crate::models::{ListedModel, ModelCatalog, Query};

use super::RunStore;
use super::error::RunError;
use super::spawn::{Admission, Pinned};

impl RunStore {
    /// Which models a consultation with `vendor` in `cwd` can name, on `account` or on the one it
    /// would get by naming none.
    ///
    /// The vendor's CLI is asked each time, in the environment a consultation would launch it in,
    /// and without a model turn.
    /// Each name it lists, and each the machine file defines, is put to the checks
    /// [`RunStore::start`] makes of a model, so the list says of every name what a consultation
    /// naming it would launch, or the refusal it would get.
    ///
    /// # Errors
    ///
    /// Returns [`RunError`] for what [`RunStore::start`] would refuse whatever the model: a
    /// denied vendor, a configuration that cannot be read, an unknown account, or agentmux running
    /// inside a delegate.
    /// A CLI that cannot be asked is not an error but a catalog that is
    /// [incomplete](ModelCatalog::incomplete).
    pub fn models(
        &self,
        vendor: Vendor,
        account: Option<&AccountAlias>,
        cwd: &Path,
    ) -> Result<ModelCatalog, RunError> {
        self.refuse_to_spawn(vendor)?;
        let config = Config::load(&self.host_env, cwd)?;
        let account = account.or_else(|| Some(config.default_account(vendor)?.alias));
        let asking = Delegate::from_parts(
            vendor,
            // The query reads no model, and each listed name takes this one's place below.
            "any",
            None,
            account.map(AccountAlias::as_str),
            PermissionOptions::default(),
        )?;
        let admitted = asking.clone().with_default_permissions(&config).admitted(
            &BTreeMap::new(),
            None,
            None,
            &self.host_env,
            &config,
        )?;
        let query = Query {
            admitted,
            config: &config,
            cwd,
            store_root: &self.root,
        };
        let (known, incomplete) = query.known();
        let aliases = config.model_rules(vendor).aliases();
        let mut names: Vec<String> = Vec::new();
        for name in aliases
            .map(|(alias, _)| alias.to_string())
            // A CLI takes the full identifier it gives for a name as well as the name.
            .chain(known.iter().flat_map(|model| {
                [Some(&model.id), model.resolved.as_ref()]
                    .into_iter()
                    .flatten()
                    .cloned()
            }))
        {
            if !names.contains(&name) {
                names.push(name);
            }
        }
        let models = names
            .into_iter()
            .map(|name| {
                let launched = self.launched(&asking, &name, &config);
                ListedModel::new(
                    name,
                    launched.map_err(|refusal| refusal.to_string()),
                    &known,
                )
            })
            .collect();
        Ok(ModelCatalog {
            vendor,
            account: account.cloned(),
            models,
            incomplete,
        })
    }

    /// The model a consultation that asks `asking` for `model` would launch, by the steps
    /// [`RunStore::start`] takes before it launches one.
    fn launched(
        &self,
        asking: &Delegate,
        model: &str,
        config: &Config,
    ) -> Result<String, RunError> {
        let asked = Delegate {
            model: ModelId::parse(model)?,
            ..asking.clone()
        };
        let Pinned {
            delegate,
            opencode_provider,
            billing,
            ..
        } = self.pin_defaults(&asked, None, config, Admission::New(None))?;
        // The step every launch goes through, which reads the key of an opencode provider.
        let admitted = delegate.admitted(
            &BTreeMap::new(),
            Some(billing),
            opencode_provider.as_ref(),
            &self.host_env,
            config,
        )?;
        Ok(admitted.delegate.model.to_string())
    }
}
