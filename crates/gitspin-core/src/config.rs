//! Configuration model: which provider, which repos.

use crate::types::RepoRef;
use serde::{Deserialize, Serialize};

/// Provider selection. GitHub and Forgejo are implemented; GitLab is deferred.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum ProviderConfig {
    /// GitHub adapter (implemented, read-only REST).
    GitHub {
        /// Personal access token; when absent, unauthenticated requests only.
        #[serde(default)]
        token: Option<String>,
    },
    /// GitLab adapter — deferred.
    GitLab,
    /// Forgejo adapter (implemented, read-only REST).
    Forgejo {
        /// Base URL of the Forgejo/Gitea REST API v1 root, including the
        /// `/api/v1` prefix (for example `https://git.example.org/api/v1`).
        base_url: String,
        /// Access token supplied by the caller; when absent, unauthenticated
        /// requests only. No default credential source is consulted.
        #[serde(default)]
        token: Option<String>,
    },
}

impl Default for ProviderConfig {
    fn default() -> Self {
        Self::GitHub { token: None }
    }
}

impl ProviderConfig {
    /// Stable identifier matching [`crate::provider::ContributionProvider::name`].
    #[must_use]
    pub fn name(&self) -> &'static str {
        match self {
            Self::GitHub { .. } => "github",
            Self::GitLab => "gitlab",
            Self::Forgejo { .. } => "forgejo",
        }
    }
}

/// One configured provider and the repositories it serves.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderEntry {
    /// Which forge this entry queries.
    pub provider: ProviderConfig,
    /// Repositories to aggregate over for this provider.
    #[serde(default)]
    pub repos: Vec<RepoRef>,
}

/// Top-level gitspin configuration.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitspinConfig {
    /// Which forge to query. Used when `providers` is empty.
    #[serde(default)]
    pub provider: ProviderConfig,
    /// Repositories to aggregate over. Used when `providers` is empty.
    #[serde(default)]
    pub repos: Vec<RepoRef>,
    /// Explicit multi-provider configuration. When empty, `provider` and
    /// `repos` above define exactly one provider entry.
    #[serde(default)]
    pub providers: Vec<ProviderEntry>,
}

impl GitspinConfig {
    /// The effective provider entries: the explicit `providers` list when
    /// present, otherwise one legacy entry built from `provider` + `repos`.
    #[must_use]
    pub fn entries(&self) -> Vec<ProviderEntry> {
        if self.providers.is_empty() {
            vec![ProviderEntry {
                provider: self.provider.clone(),
                repos: self.repos.clone(),
            }]
        } else {
            self.providers.clone()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_is_github_without_token() {
        let cfg = GitspinConfig::default();
        assert_eq!(cfg.provider.name(), "github");
        assert!(cfg.repos.is_empty());
        assert!(cfg.providers.is_empty());
        let entries = cfg.entries();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].provider.name(), "github");
        assert!(entries[0].repos.is_empty());
    }

    #[test]
    fn config_yaml_roundtrip() {
        let cfg = GitspinConfig {
            provider: ProviderConfig::GitHub { token: None },
            repos: vec![RepoRef::new("TechGodHQ", "gitspin")],
            providers: Vec::new(),
        };
        let yaml = serde_yaml::to_string(&cfg).expect("serialize");
        let back: GitspinConfig = serde_yaml::from_str(&yaml).expect("deserialize");
        assert_eq!(back, cfg);
    }

    #[test]
    fn legacy_single_provider_yaml_yields_one_entry() {
        let yaml =
            "provider:\n  type: github\n  token: null\nrepos:\n  - owner: acme\n    name: widget\n";
        let cfg: GitspinConfig = serde_yaml::from_str(yaml).expect("parse legacy config");
        let entries = cfg.entries();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].provider.name(), "github");
        assert_eq!(entries[0].repos, vec![RepoRef::new("acme", "widget")]);
    }

    #[test]
    fn two_entry_document_yields_two_entries_with_own_repos() {
        let yaml = "providers:\n  - provider:\n      type: github\n      token: null\n    repos:\n      - owner: acme\n        name: widget\n  - provider:\n      type: forgejo\n      base_url: https://git.example.org/api/v1\n      token: null\n    repos:\n      - owner: acme\n        name: gadget\n";
        let cfg: GitspinConfig = serde_yaml::from_str(yaml).expect("parse multi-provider config");
        let entries = cfg.entries();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].provider.name(), "github");
        assert_eq!(entries[0].repos, vec![RepoRef::new("acme", "widget")]);
        assert_eq!(entries[1].provider.name(), "forgejo");
        assert_eq!(entries[1].repos, vec![RepoRef::new("acme", "gadget")]);
    }

    #[test]
    fn providers_are_named() {
        assert_eq!(ProviderConfig::GitLab.name(), "gitlab");
        assert_eq!(
            ProviderConfig::Forgejo {
                base_url: "https://git.example.org/api/v1".into(),
                token: None,
            }
            .name(),
            "forgejo"
        );
    }

    #[test]
    fn forgejo_config_roundtrip() {
        let cfg = GitspinConfig {
            provider: ProviderConfig::Forgejo {
                base_url: "https://git.example.org/api/v1".into(),
                token: Some("test-token".into()),
            },
            repos: vec![RepoRef::new("acme", "widget")],
            providers: Vec::new(),
        };
        let yaml = serde_yaml::to_string(&cfg).expect("serialize");
        let back: GitspinConfig = serde_yaml::from_str(&yaml).expect("deserialize");
        assert_eq!(back, cfg);
        assert_eq!(back.provider.name(), "forgejo");
    }
}
