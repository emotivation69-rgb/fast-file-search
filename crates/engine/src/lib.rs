//! Search engine for fast-file-search. Knows nothing about the UI: the app
//! talks to it through [`Engine`] and receives [`Event`]s.

pub mod cancel;
pub mod config;
pub mod content;
pub mod engine;
pub mod extract;
pub mod fsys;
pub mod legacy;
pub mod office;
pub mod persist;
pub mod query;
pub mod renamer;
pub mod replace;
pub mod scan;
pub mod search;
pub mod segment;
pub mod textcache;
pub mod watch;
pub mod wildcard;

pub use content::ContentHit;
pub use engine::{Engine, Event, Row, Status, TargetState, TargetStatus};
pub use query::Options;
pub use search::SortKey;
