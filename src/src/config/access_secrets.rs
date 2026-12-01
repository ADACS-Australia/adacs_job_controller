use serde::Deserialize;
use std::collections::HashSet;
use std::path::Path;

/// JWT access configuration for an application or group of applications.
///
/// Loaded from `access_secrets.json` and used to validate HTTP `Authorization` tokens
/// (HS256) and to enforce cluster and application permissions.
#[derive(Debug, Clone, Deserialize)]
pub struct AccessSecret {
    /// Primary application identifier; also included in the authorized applications list.
    pub name: String,
    /// Shared secret for HS256 JWT validation.
    pub secret: String,
    /// Additional application names that may use this JWT secret.
    pub applications: Vec<String>,
    /// Cluster names this secret is permitted to access.
    pub clusters: Vec<String>,
}

/// Load access secret configurations from a JSON file.
///
/// # Errors
///
/// Returns an error if:
/// - The file cannot be read
/// - The JSON is invalid
/// - Two or more secrets share the same name
/// - Two or more secrets share the same value
pub fn load_access_secrets(path: &Path) -> anyhow::Result<Vec<AccessSecret>> {
    const MAX_NAME_LEN: usize = 255;

    let secrets: Vec<AccessSecret> = super::load_json_file!(
        path,
        "access secrets",
        "Access secrets file read ({} bytes)"
    );
    let mut seen = HashSet::with_capacity(secrets.len());
    let mut seen_secrets = HashSet::with_capacity(secrets.len());
    for (i, secret) in secrets.iter().enumerate() {
        if !seen.insert(secret.name.as_str()) {
            anyhow::bail!(
                "duplicate secret name '{}' in access secrets (entry #{})",
                secret.name,
                i + 1
            );
        }
        if secret.secret.is_empty() {
            anyhow::bail!(
                "empty secret for access secret '{}' (entry #{})",
                secret.name,
                i + 1
            );
        }
        if secret.name.is_empty() {
            anyhow::bail!("empty name in access secrets (entry #{})", i + 1);
        }
        if secret.name.len() > MAX_NAME_LEN {
            anyhow::bail!(
                "name too long for access secret '{}' ({} > {} bytes, entry #{})",
                secret.name,
                secret.name.len(),
                MAX_NAME_LEN,
                i + 1
            );
        }
        if !seen_secrets.insert(secret.secret.as_str()) {
            anyhow::bail!(
                "duplicate secret value for access secret '{}' (entry #{})",
                secret.name,
                i + 1
            );
        }
        tracing::trace!(
            "Secret #{}: name='{}', clusters={:?}, applications={:?}",
            i + 1,
            secret.name,
            secret.clusters,
            secret.applications
        );
    }
    Ok(secrets)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_deserialize_access_secret() {
        let json = r#"[{
            "name": "gwcloud",
            "secret": "super_secret_key_123",
            "applications": ["compas", "bilby"],
            "clusters": ["ozstar", "nci"]
        }]"#;

        let secrets: Vec<AccessSecret> = serde_json::from_str(json).unwrap();
        assert_eq!(secrets.len(), 1);
        assert_eq!(secrets[0].name, "gwcloud");
        assert_eq!(secrets[0].secret, "super_secret_key_123");
        assert_eq!(secrets[0].applications, vec!["compas", "bilby"]);
        assert_eq!(secrets[0].clusters, vec!["ozstar", "nci"]);
    }

    #[test]
    fn test_deserialize_multiple_secrets() {
        let json = r#"[
            {"name": "app1", "secret": "s1", "applications": ["a"], "clusters": ["c1"]},
            {"name": "app2", "secret": "s2", "applications": ["b", "c"], "clusters": ["c2", "c3"]}
        ]"#;

        let secrets: Vec<AccessSecret> = serde_json::from_str(json).unwrap();
        assert_eq!(secrets.len(), 2);
        assert_eq!(secrets[1].applications.len(), 2);
        assert_eq!(secrets[1].clusters.len(), 2);
    }

    #[test]
    fn test_deserialize_empty_arrays() {
        let json = r#"[{
            "name": "test",
            "secret": "key",
            "applications": [],
            "clusters": []
        }]"#;

        let secrets: Vec<AccessSecret> = serde_json::from_str(json).unwrap();
        assert!(secrets[0].applications.is_empty());
        assert!(secrets[0].clusters.is_empty());
    }

    #[test]
    fn test_load_access_secrets_missing_file() {
        let result = load_access_secrets(Path::new("/nonexistent/path.json"));
        assert!(result.is_err());
    }

    #[test]
    fn test_load_access_secrets_duplicate_name() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config_path = tmp.path().join("access_secrets.json");
        std::fs::write(
            &config_path,
            r#"[
                {"name": "app1", "secret": "s1", "applications": ["a"], "clusters": ["c1"]},
                {"name": "app1", "secret": "s2", "applications": ["b"], "clusters": ["c2"]}
            ]"#,
        )
        .unwrap();

        let err = load_access_secrets(&config_path).unwrap_err();
        assert!(
            err.to_string().contains("duplicate secret name 'app1'"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn test_load_access_secrets_duplicate_secret_value() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config_path = tmp.path().join("access_secrets.json");
        std::fs::write(
            &config_path,
            r#"[
                {"name": "app1", "secret": "shared", "applications": ["a"], "clusters": ["c1"]},
                {"name": "app2", "secret": "shared", "applications": ["b"], "clusters": ["c2"]}
            ]"#,
        )
        .unwrap();

        let err = load_access_secrets(&config_path).unwrap_err();
        assert!(
            err.to_string()
                .contains("duplicate secret value for access secret 'app2'"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn test_load_access_secrets_empty_secret() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config_path = tmp.path().join("access_secrets.json");
        std::fs::write(
            &config_path,
            r#"[
                {"name": "app1", "secret": "", "applications": ["a"], "clusters": ["c1"]}
            ]"#,
        )
        .unwrap();

        let err = load_access_secrets(&config_path).unwrap_err();
        assert!(
            err.to_string()
                .contains("empty secret for access secret 'app1'"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn test_load_access_secrets_empty_name() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config_path = tmp.path().join("access_secrets.json");
        std::fs::write(
            &config_path,
            r#"[
                {"name": "", "secret": "s1", "applications": ["a"], "clusters": ["c1"]}
            ]"#,
        )
        .unwrap();

        let err = load_access_secrets(&config_path).unwrap_err();
        assert!(
            err.to_string().contains("empty name in access secrets"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn test_load_access_secrets_name_length() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config_path = tmp.path().join("access_secrets.json");

        let at_limit = "a".repeat(255);
        std::fs::write(
            &config_path,
            format!(
                r#"[{{"name": "{at_limit}", "secret": "s1", "applications": ["a"], "clusters": ["c1"]}}]"#
            ),
        )
        .unwrap();
        let secrets = load_access_secrets(&config_path).unwrap();
        assert_eq!(secrets[0].name.len(), 255);

        let over_limit = "a".repeat(256);
        std::fs::write(
            &config_path,
            format!(
                r#"[{{"name": "{over_limit}", "secret": "s1", "applications": ["a"], "clusters": ["c1"]}}]"#
            ),
        )
        .unwrap();
        let err = load_access_secrets(&config_path).unwrap_err();
        assert!(
            err.to_string().contains("name too long for access secret"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn test_load_access_secrets_success() {
        let tmp_dir = tempfile::TempDir::new().unwrap();
        let path = tmp_dir.path().join("access_secrets.json");
        std::fs::write(
            &path,
            r#"[{
                "name": "gwcloud",
                "secret": "super_secret_key_123",
                "applications": ["compas", "bilby"],
                "clusters": ["ozstar", "nci"]
            }]"#,
        )
        .unwrap();

        let secrets = load_access_secrets(&path).unwrap();
        assert_eq!(secrets.len(), 1);
        assert_eq!(secrets[0].name, "gwcloud");
        assert_eq!(secrets[0].secret, "super_secret_key_123");
        assert_eq!(secrets[0].applications, vec!["compas", "bilby"]);
        assert_eq!(secrets[0].clusters, vec!["ozstar", "nci"]);
    }
}
