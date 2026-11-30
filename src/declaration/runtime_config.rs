//! Strict raw DTO for the machine-local runtime configuration.

use std::collections::BTreeSet;

use serde::de::Error as _;
use serde::{Deserialize, Serialize};

use crate::declaration::schema::deserialize_optional_string;
use crate::domain::hashes::DefinitionHash;
use crate::domain::ids::FullyQualifiedResourceId;
use crate::domain::paths::ResolvedPath;

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRuntimeConfig {
    schema_version: u32,
    #[serde(default, deserialize_with = "deserialize_optional_string")]
    config_path: Option<String>,
    #[serde(default, deserialize_with = "deserialize_optional_approvals")]
    task_observe_approvals: Option<Vec<TaskObserveApproval>>,
}

fn deserialize_optional_approvals<'de, D>(
    deserializer: D,
) -> Result<Option<Vec<TaskObserveApproval>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = serde_yaml::Value::deserialize(deserializer)?;
    if value.is_null() {
        return Err(D::Error::custom("task_observe_approvals must be an array"));
    }
    Vec::deserialize(value).map(Some).map_err(D::Error::custom)
}

#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TaskObserveApproval {
    environment_config: String,
    resource_id: String,
    observe_hash: String,
}

/// Machine-local `loadout.yaml` before path binding.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(try_from = "RawRuntimeConfig")]
pub(crate) struct RuntimeConfig {
    config_path: Option<String>,
    task_observe_approvals: Vec<TaskObserveApproval>,
}

impl TryFrom<RawRuntimeConfig> for RuntimeConfig {
    type Error = String;

    fn try_from(raw: RawRuntimeConfig) -> Result<Self, Self::Error> {
        if raw.schema_version != 1 && raw.schema_version != 2 {
            return Err(format!(
                "unsupported runtime schema_version {}; expected 1 or 2",
                raw.schema_version
            ));
        }
        if raw.schema_version == 1 && raw.task_observe_approvals.is_some() {
            return Err("schema-1 runtime configuration cannot contain task approvals".to_owned());
        }
        let approvals = raw.task_observe_approvals.unwrap_or_default();
        let mut seen = BTreeSet::new();
        for approval in &approvals {
            let path = ResolvedPath::new(&approval.environment_config)
                .map_err(|error| format!("invalid approval environment_config: {error}"))?;
            if path.as_path().to_str() != Some(approval.environment_config.as_str()) {
                return Err("approval environment_config is not normalized".to_owned());
            }
            FullyQualifiedResourceId::parse(&approval.resource_id)
                .map_err(|error| format!("invalid approval resource_id: {error}"))?;
            DefinitionHash::parse(&approval.observe_hash)
                .map_err(|error| format!("invalid approval observe_hash: {error}"))?;
            if !seen.insert(approval) {
                return Err("duplicate task observation approval".to_owned());
            }
        }
        Ok(Self {
            config_path: raw.config_path,
            task_observe_approvals: approvals,
        })
    }
}

impl RuntimeConfig {
    pub(crate) fn parse(yaml: &str) -> Result<Self, serde_yaml::Error> {
        serde_yaml::from_str(yaml)
    }

    pub(crate) fn config_path(&self) -> Option<&str> {
        self.config_path.as_deref()
    }

    pub(crate) fn approvals(&self) -> &[TaskObserveApproval] {
        &self.task_observe_approvals
    }

    pub(crate) fn with_approvals(
        path: Option<&str>,
        approvals: &[TaskObserveApproval],
    ) -> Result<String, serde_yaml::Error> {
        #[derive(Serialize)]
        struct Document<'a> {
            schema_version: u8,
            #[serde(skip_serializing_if = "Option::is_none")]
            config_path: Option<&'a str>,
            task_observe_approvals: &'a [TaskObserveApproval],
        }
        serde_yaml::to_string(&Document {
            schema_version: 2,
            config_path: path,
            task_observe_approvals: approvals,
        })
    }

    /// Renders a complete schema-2 selection while retaining saved approvals.
    pub(crate) fn selected_config_with_approvals(
        path: &str,
        approvals: &[TaskObserveApproval],
    ) -> Result<String, serde_yaml::Error> {
        Self::with_approvals(Some(path), approvals)
    }

    pub(crate) fn selected_config(path: &str) -> Result<String, serde_yaml::Error> {
        Self::selected_config_with_approvals(path, &[])
    }
}

impl TaskObserveApproval {
    pub(crate) fn new(
        environment_config: String,
        resource_id: String,
        observe_hash: String,
    ) -> Result<Self, String> {
        let candidate = Self {
            environment_config,
            resource_id,
            observe_hash,
        };
        let path =
            ResolvedPath::new(&candidate.environment_config).map_err(|error| error.to_string())?;
        if path.as_path().to_str() != Some(candidate.environment_config.as_str()) {
            return Err("approval environment_config is not normalized".to_owned());
        }
        FullyQualifiedResourceId::parse(&candidate.resource_id)
            .map_err(|error| error.to_string())?;
        DefinitionHash::parse(&candidate.observe_hash).map_err(|error| error.to_string())?;
        Ok(candidate)
    }

    pub(crate) fn environment_config(&self) -> &str {
        &self.environment_config
    }
    pub(crate) fn resource_id(&self) -> &str {
        &self.resource_id
    }
    pub(crate) fn observe_hash(&self) -> &str {
        &self.observe_hash
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HASH: &str = "sha256:0000000000000000000000000000000000000000000000000000000000000000";

    #[test]
    fn reads_schema_one_without_approvals_and_writes_schema_two_explicitly() {
        let old = RuntimeConfig::parse("schema_version: 1\nconfig_path: config.yaml\n").unwrap();
        assert_eq!(old.config_path(), Some("config.yaml"));
        assert!(old.approvals().is_empty());
        let rendered = RuntimeConfig::selected_config("/selected/config.yaml").unwrap();
        let new = RuntimeConfig::parse(&rendered).unwrap();
        assert_eq!(new.config_path(), Some("/selected/config.yaml"));
        assert!(rendered.contains("schema_version: 2"));
    }

    #[test]
    fn approval_decoder_rejects_invalid_and_duplicate_triples() {
        let configuration = std::env::current_dir().unwrap().join("config.yaml");
        let configuration = configuration.to_str().unwrap();
        let entry = format!(
            "environment_config: {configuration}\n    resource_id: base/item\n    observe_hash: {HASH}"
        );
        let valid = format!("schema_version: 2\ntask_observe_approvals:\n  - {entry}\n");
        assert_eq!(RuntimeConfig::parse(&valid).unwrap().approvals().len(), 1);
        for invalid in [
            "schema_version: 1\ntask_observe_approvals: []\n".to_owned(),
            "schema_version: 2\ntask_observe_approvals: null\n".to_owned(),
            format!("schema_version: 2\ntask_observe_approvals:\n  - {entry}\n  - {entry}\n"),
            valid.replace(configuration, "relative/config.yaml"),
            valid.replace("base/item", "item"),
            valid.replace(HASH, "sha256:BAD"),
            valid.replace("observe_hash:", "extra: value\n    observe_hash:"),
            "schema_version: 3\n".to_owned(),
        ] {
            assert!(RuntimeConfig::parse(&invalid).is_err(), "{invalid}");
        }
    }
}
