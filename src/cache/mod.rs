mod batch;

pub use batch::{run_batch, BatchConfig, BatchInput, BatchReport, MAX_IN_FLIGHT};

use anyhow::Result as AnyResult;
use async_trait::async_trait;
use indexmap::IndexMap;
use metaboss_lib::data::Priority;
use once_cell::sync::Lazy;
use regex::Regex;
use serde::{Deserialize, Serialize};
use solana_client::rpc_client::RpcClient;
use solana_sdk::signature::Keypair;

use std::{
    collections::HashMap,
    io::Write,
    ops::{Deref, DerefMut},
    sync::Arc,
};

use crate::{errors::ActionError, utils::find_tm_error};

#[derive(Debug, Deserialize, Serialize)]
pub struct Cache(pub IndexMap<String, CacheItem>);

impl Default for Cache {
    fn default() -> Self {
        Self::new()
    }
}

impl Deref for Cache {
    type Target = IndexMap<String, CacheItem>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DerefMut for Cache {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl Cache {
    pub fn new() -> Self {
        Cache(IndexMap::new())
    }

    pub fn write<W: Write>(&mut self, writer: W) -> AnyResult<()> {
        self.sort_unstable_keys();
        serde_json::to_writer_pretty(writer, &self)?;
        Ok(())
    }

    /// Replace the cache contents with `errors`, one entry per failed mint.
    pub fn update_errors(&mut self, errors: Vec<ActionError>) {
        // Clear out old errors.
        self.clear();

        //Regex to find hex codes in error
        static RE: Lazy<Regex> =
            Lazy::new(|| Regex::new(r" 0x[0-9a-fA-F]+").expect("Failed to create regex"));

        for error in errors {
            match &error {
                ActionError::ActionFailed(mint_address, _) => {
                    // Find hex codes in error message.
                    let error_message = if let Some(mat) = RE.find(&error.to_string()) {
                        find_tm_error(&mat.as_str().trim_start().replace("0x", ""))
                            .unwrap_or_else(|| error.to_string())
                    } else {
                        error.to_string()
                    };

                    let item = CacheItem {
                        error: Some(error_message),
                    };

                    self.insert(mint_address.to_string(), item);
                }
            }
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct CacheItem {
    pub error: Option<String>,
}

pub type MintValues = HashMap<String, String>;

pub enum NewValue {
    None,
    Single(String),
    List(MintValues),
}

impl NewValue {
    /// The new value to apply to `mint`. `None` only for a `List` that has no entry
    /// for `mint`; [`NewValue::check_covers`] rules that out before a run starts.
    pub fn value_for(&self, mint: &str) -> Option<&str> {
        match self {
            NewValue::None => Some(""),
            NewValue::Single(value) => Some(value),
            NewValue::List(values) => values.get(mint).map(String::as_str),
        }
    }

    /// Check that there is a value for every mint, before any action is sent.
    pub fn check_covers(&self, mints: &[String]) -> Result<(), ActionError> {
        let NewValue::List(values) = self else {
            return Ok(());
        };

        let missing: Vec<&String> = mints.iter().filter(|m| !values.contains_key(*m)).collect();
        match missing.first() {
            None => Ok(()),
            Some(first) => Err(ActionError::ActionFailed(
                first.to_string(),
                format!(
                    "mint found in cache but missing from input list ({} mint(s) missing in total)",
                    missing.len()
                ),
            )),
        }
    }
}

pub struct BatchActionArgs {
    pub client: RpcClient,
    pub keypair: Keypair,
    pub payer: Option<Keypair>,
    pub mint_list: Option<Vec<String>>,
    pub cache_file: Option<String>,
    pub new_value: NewValue,
    pub should_append: bool,
    pub rate_limit: usize,
    pub retries: u8,
    pub priority: Priority,
}

pub struct RunActionArgs {
    pub client: Arc<RpcClient>,
    pub keypair: Arc<Keypair>,
    pub payer: Arc<Option<Keypair>>,
    pub mint_account: String,
    pub new_value: String,
    pub should_append: bool,
    pub priority: Priority,
}

/// A per-mint action that can be run over a whole mint list with [`Action::run`].
#[async_trait]
pub trait Action: 'static {
    async fn action(args: RunActionArgs) -> Result<(), ActionError>;

    fn name() -> &'static str;

    async fn run(args: BatchActionArgs) -> AnyResult<()> {
        let input = BatchInput::from_options(args.mint_list, args.cache_file)?;
        // Fail before anything is sent, so nothing is half-applied and the cache
        // file stays as it is.
        args.new_value.check_covers(input.mints())?;

        let config = BatchConfig {
            name: Self::name().to_string(),
            rate_limit: args.rate_limit,
            retries: args.retries,
            output_file: None,
        };

        let client = Arc::new(args.client);
        let keypair = Arc::new(args.keypair);
        let payer = Arc::new(args.payer);
        let new_value = args.new_value;
        let should_append = args.should_append;
        let priority = args.priority;

        run_batch(input, config, move |mint| {
            let new_value = new_value
                .value_for(&mint)
                .expect("check_covers ensures every mint has a value")
                .to_string();
            Self::action(RunActionArgs {
                client: Arc::clone(&client),
                keypair: Arc::clone(&keypair),
                payer: Arc::clone(&payer),
                mint_account: mint,
                new_value,
                should_append,
                priority: priority.clone(),
            })
        })
        .await?;

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::errors::ActionError;

    #[test]
    fn test_cache_new_is_empty() {
        // Act
        let cache = Cache::new();

        // Assert
        assert!(cache.is_empty());
        assert_eq!(cache.len(), 0);
    }

    #[test]
    fn test_cache_default_is_empty() {
        // Act
        let cache = Cache::default();

        // Assert
        assert!(cache.is_empty());
    }

    #[test]
    fn test_cache_write_produces_valid_json() {
        // Arrange
        let mut cache = Cache::new();
        cache.insert(
            "mint123".to_string(),
            CacheItem {
                error: Some("test error".to_string()),
            },
        );

        // Act
        let mut buf = Vec::new();
        cache.write(&mut buf).unwrap();
        let output = String::from_utf8(buf).unwrap();

        // Assert
        let parsed: serde_json::Value = serde_json::from_str(&output).unwrap();
        assert!(parsed.is_object());
        assert!(parsed.get("mint123").is_some());
    }

    #[test]
    fn test_cache_update_errors_extracts_mint_addresses() {
        // Arrange
        let mut cache = Cache::new();
        let errors: Vec<ActionError> = vec![
            ActionError::ActionFailed("mintAAA".to_string(), "some error".to_string()),
            ActionError::ActionFailed("mintBBB".to_string(), "another error".to_string()),
        ];

        // Act
        cache.update_errors(errors);

        // Assert
        assert_eq!(cache.len(), 2);
        assert!(cache.contains_key("mintAAA"));
        assert!(cache.contains_key("mintBBB"));
    }

    #[test]
    fn test_cache_update_errors_clears_old_errors() {
        // Arrange
        let mut cache = Cache::new();
        cache.insert(
            "old_mint".to_string(),
            CacheItem {
                error: Some("old error".to_string()),
            },
        );

        let errors: Vec<ActionError> = vec![ActionError::ActionFailed(
            "new_mint".to_string(),
            "new error".to_string(),
        )];

        // Act
        cache.update_errors(errors);

        // Assert
        assert_eq!(cache.len(), 1);
        assert!(!cache.contains_key("old_mint"));
        assert!(cache.contains_key("new_mint"));
    }

    #[test]
    fn test_cache_update_errors_hex_code_in_message() {
        // Arrange
        let mut cache = Cache::new();
        let errors: Vec<ActionError> = vec![ActionError::ActionFailed(
            "mintHEX".to_string(),
            "Transaction failed with 0x1771".to_string(),
        )];

        // Act
        cache.update_errors(errors);

        // Assert
        assert_eq!(cache.len(), 1);
        let item = cache.get("mintHEX").unwrap();
        // The error message should have been processed (hex code extracted).
        // Whether it resolves to a known error or falls back to the original,
        // it should have a non-empty error string.
        assert!(item.error.is_some());
        assert!(!item.error.as_ref().unwrap().is_empty());
    }

    #[test]
    fn test_cache_update_errors_no_hex_code() {
        // Arrange
        let mut cache = Cache::new();
        let errors: Vec<ActionError> = vec![ActionError::ActionFailed(
            "mintNOHEX".to_string(),
            "Simple error without hex".to_string(),
        )];

        // Act
        cache.update_errors(errors);

        // Assert
        let item = cache.get("mintNOHEX").unwrap();
        // Without a hex code, the error message should be the full ActionError display string.
        assert!(item
            .error
            .as_ref()
            .unwrap()
            .contains("Simple error without hex"));
    }
}

#[cfg(test)]
mod new_value_tests {
    use super::*;

    #[test]
    fn check_covers_accepts_single_and_none() {
        let mints = vec!["a".to_string()];
        assert!(NewValue::None.check_covers(&mints).is_ok());
        assert!(NewValue::Single("x".into()).check_covers(&mints).is_ok());
    }

    #[test]
    fn check_covers_reports_mints_missing_from_list() {
        let values = MintValues::from([("a".to_string(), "x".to_string())]);
        let mints = vec!["a".to_string(), "b".to_string(), "c".to_string()];

        let err = NewValue::List(values).check_covers(&mints).unwrap_err();

        let msg = err.to_string();
        assert!(msg.contains("mint found in cache but missing from input list"));
        assert!(msg.contains("2 mint(s) missing"));
    }

    #[test]
    fn value_for_looks_up_list_values() {
        let values = MintValues::from([("a".to_string(), "x".to_string())]);
        let new_value = NewValue::List(values);
        assert_eq!(new_value.value_for("a"), Some("x"));
        assert_eq!(new_value.value_for("b"), None);
    }
}
