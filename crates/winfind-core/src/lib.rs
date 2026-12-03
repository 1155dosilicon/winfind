//! Contratos centrais, parser de queries, configuração, fuzzy matching e frecency do `winfind`.

pub mod cancel;
pub mod config;
pub mod error;
pub mod frecency;
pub mod fuzzy;
pub mod model;
pub mod provider;
pub mod query;

pub use cancel::{CancelSource, CancelToken};
pub use config::{
    AppearanceConfig, BackdropMode, Config, HotkeyConfig, SearchConfig, TerminalConfig,
};
pub use error::CoreError;
pub use frecency::FrecencyStore;
pub use fuzzy::{
    FuzzyMatch, fast_subsequence_match, fold_char, fold_str, fuzzy_match, fuzzy_match_terms,
};
pub use model::{Action, BuiltinIcon, IconKey, ItemKind, SearchItem, SystemCommand};
pub use provider::Provider;
pub use query::{ParsedQuery, QueryMode};
