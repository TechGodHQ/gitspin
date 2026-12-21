//! gitspin-core: the provider-agnostic domain model.
//!
//! Nothing here knows about a specific git forge. Concrete adapters
//! (GitHub and Forgejo; GitLab deferred) implement [`provider::ContributionProvider`].

pub mod aggregate;
pub mod config;
pub mod provider;
pub mod types;

pub use aggregate::{aggregate_contributors, AggregationError};
pub use config::{GitspinConfig, ProviderConfig, ProviderEntry};
pub use provider::{ContributionProvider, ProviderError};
pub use types::{
    CommitSummary, ContributorSummary, LinesChanged, PageLimit, PageLimitError,
    ProviderContributorTotal, RepoRef, ReviewSummary, TimeWindow,
};
