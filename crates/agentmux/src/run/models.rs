//! Asking which models a delegate can run.

use std::collections::BTreeMap;
use std::path::Path;

use crate::config::Config;
use crate::delegate::{AccountAlias, Delegate, PermissionOptions, Vendor};
use crate::models::{Listing, ModelCatalog, Query, listed};

use super::RunStore;
use super::error::RunError;

impl RunStore {
    /// Which models a consultation with `vendor` in `cwd` can name, on `account` or on the one it
    /// would get by naming none.
    ///
    /// The vendor's CLI is asked each time, in the environment a consultation would launch it in,
    /// and without a model turn.
    ///
    /// # Errors
    ///
    /// Returns [`RunError`] for what [`RunStore::start`] would refuse whatever the model: a
    /// denied vendor, a configuration that cannot be read, an unknown account, or agentmux running
    /// inside a delegate.
    /// A CLI that cannot be asked is not an error but [`Listing::Unavailable`].
    pub fn models(
        &self,
        vendor: Vendor,
        account: Option<&AccountAlias>,
        cwd: &Path,
    ) -> Result<ModelCatalog, RunError> {
        self.refuse_to_spawn(vendor)?;
        let config = Config::load(&self.host_env, cwd)?;
        let account = account.or_else(|| Some(config.default_account(vendor)?.alias));
        let admitted = Delegate::from_parts(
            vendor,
            // Nothing below reads the model: no turn is launched.
            "any",
            None,
            account.map(AccountAlias::as_str),
            PermissionOptions::default(),
        )?
        .with_default_permissions(&config)
        .admitted(&BTreeMap::new(), None, None, &self.host_env, &config)?;
        let query = Query {
            admitted,
            cwd,
            store_root: &self.root,
        };
        let native = query.ask().map(|native| match vendor {
            Vendor::Opencode => config.opencode.with_declared(native),
            _ => native,
        });
        Ok(ModelCatalog {
            vendor,
            account: account.cloned(),
            listing: native.map_or_else(
                |reason| Listing::Unavailable { reason },
                |native| Listing::Listed {
                    models: listed(&native, config.model_rules(vendor)),
                },
            ),
        })
    }
}
