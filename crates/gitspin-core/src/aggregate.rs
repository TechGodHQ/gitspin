//! Cross-provider aggregation over provider-agnostic contributor summaries.
//!
//! This module is pure: no I/O, no clock reads, and no provider names are
//! hardcoded. Callers supply each provider's identifier alongside that
//! provider's contributor rows.

use crate::types::{ContributorSummary, ProviderContributorTotal};
use std::collections::BTreeMap;

/// Errors raised while aggregating contributor counts.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AggregationError {
    /// Summing two commit counts overflowed `u64`.
    #[error("commit count overflow for provider '{provider}' contributor '{login}'")]
    Overflow {
        /// Provider identifier whose rows overflowed.
        provider: String,
        /// Contributor login whose rows overflowed.
        login: String,
    },
}

/// Sum per-provider contributor rows into provider-attributed totals.
///
/// Rows are keyed by `(provider, login)`, so an identical login on two
/// providers stays two distinct rows. Counts for the same provider and login
/// are summed with checked `u64` arithmetic; an overflow returns
/// [`AggregationError::Overflow`] rather than wrapping or saturating.
///
/// Output is ordered deterministically by provider identifier, then login, so
/// repeated runs over the same input are byte-stable.
///
/// # Errors
/// Returns [`AggregationError::Overflow`] when a per-contributor total exceeds
/// `u64::MAX`.
pub fn aggregate_contributors(
    per_provider: &[(String, Vec<ContributorSummary>)],
) -> Result<Vec<ProviderContributorTotal>, AggregationError> {
    let mut totals: BTreeMap<(String, String), u64> = BTreeMap::new();
    for (provider, contributors) in per_provider {
        for contributor in contributors {
            let key = (provider.clone(), contributor.login.clone());
            let total = totals.entry(key).or_insert(0);
            *total = total.checked_add(contributor.commit_count).ok_or_else(|| {
                AggregationError::Overflow {
                    provider: provider.clone(),
                    login: contributor.login.clone(),
                }
            })?;
        }
    }
    Ok(totals
        .into_iter()
        .map(
            |((provider, login), commit_count)| ProviderContributorTotal {
                provider,
                login,
                commit_count,
            },
        )
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn contributors(rows: &[(&str, u64)]) -> Vec<ContributorSummary> {
        rows.iter()
            .map(|(login, commit_count)| ContributorSummary {
                login: (*login).to_string(),
                commit_count: *commit_count,
            })
            .collect()
    }

    #[test]
    fn same_login_on_two_providers_is_two_rows() {
        let aggregated = aggregate_contributors(&[
            ("github".to_string(), contributors(&[("shiv", 3)])),
            ("forgejo".to_string(), contributors(&[("shiv", 5)])),
        ])
        .expect("aggregate");
        assert_eq!(aggregated.len(), 2);
        assert_eq!(aggregated[0].provider, "forgejo");
        assert_eq!(aggregated[0].login, "shiv");
        assert_eq!(aggregated[0].commit_count, 5);
        assert_eq!(aggregated[1].provider, "github");
        assert_eq!(aggregated[1].login, "shiv");
        assert_eq!(aggregated[1].commit_count, 3);
    }

    #[test]
    fn ordering_is_provider_then_login() {
        let aggregated = aggregate_contributors(&[
            (
                "forgejo".to_string(),
                contributors(&[("bob", 1), ("alice", 2)]),
            ),
            (
                "github".to_string(),
                contributors(&[("zed", 3), ("alice", 1)]),
            ),
        ])
        .expect("aggregate");
        let keys: Vec<(&str, &str)> = aggregated
            .iter()
            .map(|row| (row.provider.as_str(), row.login.as_str()))
            .collect();
        assert_eq!(
            keys,
            vec![
                ("forgejo", "alice"),
                ("forgejo", "bob"),
                ("github", "alice"),
                ("github", "zed"),
            ]
        );
    }

    #[test]
    fn checked_summation_sums_within_provider_and_login() {
        let aggregated = aggregate_contributors(&[(
            "github".to_string(),
            contributors(&[("shiv", 2), ("shiv", 3)]),
        )])
        .expect("aggregate");
        assert_eq!(aggregated.len(), 1);
        assert_eq!(aggregated[0].commit_count, 5);
    }

    #[test]
    fn overflow_is_a_typed_error() {
        let error = aggregate_contributors(&[(
            "github".to_string(),
            contributors(&[("shiv", u64::MAX), ("shiv", 1)]),
        )])
        .expect_err("overflow must not wrap or saturate");
        assert_eq!(
            error,
            AggregationError::Overflow {
                provider: "github".to_string(),
                login: "shiv".to_string(),
            }
        );
    }

    #[test]
    fn empty_input_yields_empty_output() {
        assert_eq!(aggregate_contributors(&[]).expect("aggregate"), Vec::new());
    }
}
