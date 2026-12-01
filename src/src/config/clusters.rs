use serde::Deserialize;
use std::collections::HashSet;
use std::path::Path;

/// Connection type for SSH-key-authenticated clusters.
pub const CONNECTION_TYPE_SSH: &str = "ssh";
/// Connection type for Kerberos-authenticated clusters.
pub const CONNECTION_TYPE_KERBEROS: &str = "kerberos";
/// Connection type for manually-connected clusters.
pub const CONNECTION_TYPE_MANUAL: &str = "manual";

/// Connection settings for a single HPC cluster, loaded from `clusters.json`.
#[derive(Debug, Clone, Deserialize)]
pub struct ClusterConfig {
    /// Short identifier used in API routes and logs (e.g. `"ozstar"`).
    pub name: String,
    /// Hostname or IP address of the cluster gateway.
    pub host: String,
    /// SSH or Kerberos username for remote connections.
    pub username: String,
    /// Remote path to the job-controller client binary directory.
    pub path: String,
    /// Path to the SSH private key file (empty when using Kerberos or LTK auth).
    #[serde(default)]
    pub key: String,
    /// Connection mode: `"ssh"`, `"kerberos"`, `"manual"`, or `"ltk"`.
    #[serde(default = "default_connection_type")]
    pub connection_type: String,
    /// Kerberos keytab path (used when `connection_type` is `"kerberos"`).
    #[serde(default)]
    pub keytab: String,
    /// Kerberos principal (used when `connection_type` is `"kerberos"`).
    #[serde(default)]
    pub kerberos_principal: String,
    /// Long-term key for LTK-authenticated manual connections.
    #[serde(default)]
    pub ltk: Option<String>,
}

fn default_connection_type() -> String {
    CONNECTION_TYPE_SSH.to_string()
}

/// Load cluster configurations from a JSON file.
///
/// # Errors
///
/// Returns an error if:
/// - The file cannot be read
/// - The JSON is invalid
/// - A cluster has an empty `name`
/// - Two or more clusters share the same name
/// - A cluster has an empty `ltk`
/// - Two or more clusters share the same non-empty `ltk`
/// - An SSH/Kerberos cluster has an empty `host` or `path`
/// - An SSH cluster, or a Kerberos cluster without `kerberos_principal`, has an empty `username`
pub fn load_cluster_configs(path: &Path) -> anyhow::Result<Vec<ClusterConfig>> {
    let configs: Vec<ClusterConfig> = super::load_json_file!(
        path,
        "cluster configurations",
        "Cluster config file read ({} bytes)"
    );
    let mut seen = HashSet::with_capacity(configs.len());
    let mut seen_ltks = HashSet::with_capacity(configs.len());
    for (i, config) in configs.iter().enumerate() {
        if config.name.is_empty() {
            anyhow::bail!("cluster config entry #{} has empty 'name'", i + 1);
        }
        if !seen.insert(config.name.as_str()) {
            anyhow::bail!(
                "duplicate cluster name '{}' in cluster config (entry #{})",
                config.name,
                i + 1
            );
        }
        if let Some(ltk) = config.ltk.as_deref()
            && ltk.is_empty()
        {
            anyhow::bail!("cluster config entry #{} has empty 'ltk'", i + 1);
        }
        if let Some(ltk) = config.ltk.as_deref()
            && !ltk.is_empty()
            && !seen_ltks.insert(ltk)
        {
            anyhow::bail!(
                "duplicate ltk for cluster '{}' in cluster config (entry #{})",
                config.name,
                i + 1
            );
        }
        let connects_autonomously =
            config.connection_type == CONNECTION_TYPE_MANUAL || config.ltk.is_some();
        if !connects_autonomously {
            if config.host.is_empty() {
                anyhow::bail!(
                    "cluster config entry #{} ('{}') has empty 'host'",
                    i + 1,
                    config.name
                );
            }
            if config.path.is_empty() {
                anyhow::bail!(
                    "cluster config entry #{} ('{}') has empty 'path'",
                    i + 1,
                    config.name
                );
            }
            let username_required = config.connection_type == CONNECTION_TYPE_SSH
                || (config.connection_type == CONNECTION_TYPE_KERBEROS
                    && config.kerberos_principal.is_empty());
            if username_required && config.username.is_empty() {
                anyhow::bail!(
                    "cluster config entry #{} ('{}') has empty 'username'",
                    i + 1,
                    config.name
                );
            }
        }
        tracing::trace!(
            "Cluster #{}: name='{}', host='{}@{}', type={}",
            i + 1,
            config.name,
            config.username,
            config.host,
            config.connection_type
        );
    }
    Ok(configs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_deserialize_minimal_cluster() {
        let json = r#"[{
            "name": "ozstar",
            "host": "ozstar.swin.edu.au",
            "username": "admin",
            "path": "/home/admin/jobcontroller"
        }]"#;

        let configs: Vec<ClusterConfig> = serde_json::from_str(json).unwrap();
        assert_eq!(configs.len(), 1);
        assert_eq!(configs[0].name, "ozstar");
        assert_eq!(configs[0].host, "ozstar.swin.edu.au");
        assert_eq!(configs[0].username, "admin");
        assert_eq!(configs[0].path, "/home/admin/jobcontroller");
        assert_eq!(configs[0].connection_type, "ssh");
        assert!(configs[0].key.is_empty());
        assert!(configs[0].keytab.is_empty());
        assert!(configs[0].kerberos_principal.is_empty());
    }

    #[test]
    fn test_deserialize_full_cluster() {
        let json = r#"[{
            "name": "nci",
            "host": "gadi.nci.org.au",
            "username": "nciuser",
            "path": "/scratch/jobcontroller",
            "key": "/home/user/.ssh/id_rsa",
            "connection_type": "kerberos",
            "keytab": "/etc/krb5.keytab",
            "kerberos_principal": "user@NCI.ORG.AU"
        }]"#;

        let configs: Vec<ClusterConfig> = serde_json::from_str(json).unwrap();
        assert_eq!(configs.len(), 1);
        assert_eq!(configs[0].connection_type, "kerberos");
        assert_eq!(configs[0].keytab, "/etc/krb5.keytab");
        assert_eq!(configs[0].kerberos_principal, "user@NCI.ORG.AU");
        assert_eq!(configs[0].key, "/home/user/.ssh/id_rsa");
    }

    #[test]
    fn test_deserialize_multiple_clusters() {
        let json = r#"[
            {"name": "cluster1", "host": "host1", "username": "user1", "path": "/p1"},
            {"name": "cluster2", "host": "host2", "username": "user2", "path": "/p2"}
        ]"#;

        let configs: Vec<ClusterConfig> = serde_json::from_str(json).unwrap();
        assert_eq!(configs.len(), 2);
        assert_eq!(configs[0].name, "cluster1");
        assert_eq!(configs[1].name, "cluster2");
    }

    #[test]
    fn test_load_cluster_configs_missing_file() {
        let result = load_cluster_configs(Path::new("/nonexistent/path.json"));
        assert!(result.is_err());
    }

    #[test]
    fn test_load_cluster_configs_duplicate_name() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config_path = tmp.path().join("clusters.json");
        std::fs::write(
            &config_path,
            r#"[
                {"name": "ozstar", "host": "h1", "username": "u1", "path": "/p1"},
                {"name": "ozstar", "host": "h2", "username": "u2", "path": "/p2"}
            ]"#,
        )
        .unwrap();

        let err = load_cluster_configs(&config_path).unwrap_err();
        assert!(
            err.to_string().contains("duplicate cluster name 'ozstar'"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn test_load_cluster_configs_rejects_empty_name() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config_path = tmp.path().join("clusters.json");
        std::fs::write(
            &config_path,
            r#"[{
                "name": "",
                "host": "cluster.example.com",
                "username": "jobclient",
                "path": "/path/to/client"
            }]"#,
        )
        .unwrap();

        let err = load_cluster_configs(&config_path).unwrap_err();
        assert!(
            err.to_string().contains("empty 'name'"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn test_load_cluster_configs_rejects_empty_ltk() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config_path = tmp.path().join("clusters.json");
        std::fs::write(
            &config_path,
            r#"[{
                "name": "ltk-cluster",
                "host": "cluster.example.com",
                "username": "jobclient",
                "path": "/path/to/client",
                "ltk": ""
            }]"#,
        )
        .unwrap();

        let err = load_cluster_configs(&config_path).unwrap_err();
        assert!(
            err.to_string().contains("empty 'ltk'"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn test_load_cluster_configs_rejects_duplicate_ltk() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config_path = tmp.path().join("clusters.json");
        std::fs::write(
            &config_path,
            r#"[
                {
                    "name": "cluster-a",
                    "host": "a.example.com",
                    "username": "jobclient",
                    "path": "/path/a",
                    "ltk": "shared-ltk"
                },
                {
                    "name": "cluster-b",
                    "host": "b.example.com",
                    "username": "jobclient",
                    "path": "/path/b",
                    "ltk": "shared-ltk"
                }
            ]"#,
        )
        .unwrap();

        let err = load_cluster_configs(&config_path).unwrap_err();
        assert!(
            err.to_string().contains("duplicate ltk"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn test_load_cluster_configs_rejects_empty_host() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config_path = tmp.path().join("clusters.json");
        std::fs::write(
            &config_path,
            r#"[{
                "name": "ssh-cluster",
                "host": "",
                "username": "jobclient",
                "path": "/path/to/client"
            }]"#,
        )
        .unwrap();

        let err = load_cluster_configs(&config_path).unwrap_err();
        assert!(
            err.to_string().contains("empty 'host'"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn test_load_cluster_configs_rejects_empty_path() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config_path = tmp.path().join("clusters.json");
        std::fs::write(
            &config_path,
            r#"[{
                "name": "ssh-cluster",
                "host": "cluster.example.com",
                "username": "jobclient",
                "path": ""
            }]"#,
        )
        .unwrap();

        let err = load_cluster_configs(&config_path).unwrap_err();
        assert!(
            err.to_string().contains("empty 'path'"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn test_load_cluster_configs_rejects_empty_username_for_ssh() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config_path = tmp.path().join("clusters.json");
        std::fs::write(
            &config_path,
            r#"[{
                "name": "ssh-cluster",
                "host": "cluster.example.com",
                "username": "",
                "path": "/path/to/client"
            }]"#,
        )
        .unwrap();

        let err = load_cluster_configs(&config_path).unwrap_err();
        assert!(
            err.to_string().contains("empty 'username'"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn test_load_cluster_configs_rejects_empty_username_for_kerberos_without_principal() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config_path = tmp.path().join("clusters.json");
        std::fs::write(
            &config_path,
            r#"[{
                "name": "kerberos-cluster",
                "host": "cluster.example.com",
                "username": "",
                "path": "/path/to/client",
                "connection_type": "kerberos",
                "keytab": "/etc/krb5.keytab"
            }]"#,
        )
        .unwrap();

        let err = load_cluster_configs(&config_path).unwrap_err();
        assert!(
            err.to_string().contains("empty 'username'"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn test_load_cluster_configs_allows_empty_username_for_kerberos_with_principal() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config_path = tmp.path().join("clusters.json");
        std::fs::write(
            &config_path,
            r#"[{
                "name": "kerberos-cluster",
                "host": "cluster.example.com",
                "username": "",
                "path": "/path/to/client",
                "connection_type": "kerberos",
                "keytab": "/etc/krb5.keytab",
                "kerberos_principal": "user@EXAMPLE.COM"
            }]"#,
        )
        .unwrap();

        let configs = load_cluster_configs(&config_path).unwrap();
        assert_eq!(configs.len(), 1);
    }

    #[test]
    fn test_load_cluster_configs_allows_empty_username_for_autonomous_clusters() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config_path = tmp.path().join("clusters.json");
        std::fs::write(
            &config_path,
            r#"[
                {
                    "name": "manual-cluster",
                    "host": "cluster.example.com",
                    "username": "",
                    "path": "/path/to/client",
                    "connection_type": "manual"
                },
                {
                    "name": "ltk-cluster",
                    "host": "cluster.example.com",
                    "username": "",
                    "path": "/path/to/client",
                    "ltk": "ltk-secret-123"
                }
            ]"#,
        )
        .unwrap();

        let configs = load_cluster_configs(&config_path).unwrap();
        assert_eq!(configs.len(), 2);
    }

    #[test]
    fn test_load_cluster_configs_allows_empty_host_path_for_autonomous_clusters() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config_path = tmp.path().join("clusters.json");
        std::fs::write(
            &config_path,
            r#"[
                {
                    "name": "manual-cluster",
                    "host": "",
                    "username": "jobclient",
                    "path": "",
                    "connection_type": "manual"
                },
                {
                    "name": "ltk-cluster",
                    "host": "",
                    "username": "jobclient",
                    "path": "",
                    "ltk": "ltk-secret-123"
                }
            ]"#,
        )
        .unwrap();

        let configs = load_cluster_configs(&config_path).unwrap();
        assert_eq!(configs.len(), 2);
    }

    #[test]
    fn test_load_cluster_configs_success() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config_path = tmp.path().join("clusters.json");
        std::fs::write(
            &config_path,
            r#"[{
                "name": "ozstar",
                "host": "ozstar.swin.edu.au",
                "username": "admin",
                "path": "/home/admin/jobcontroller"
            }]"#,
        )
        .unwrap();

        let configs = load_cluster_configs(&config_path).unwrap();
        assert_eq!(configs.len(), 1);
        assert_eq!(configs[0].name, "ozstar");
        assert_eq!(configs[0].connection_type, "ssh");
    }

    #[test]
    fn test_deserialize_cluster_with_ltk() {
        let json = r#"[{
            "name": "ltk-cluster",
            "host": "cluster.example.com",
            "username": "jobclient",
            "path": "/path/to/client",
            "ltk": "super-secret-random-string"
        }]"#;

        let configs: Vec<ClusterConfig> = serde_json::from_str(json).unwrap();
        assert_eq!(configs.len(), 1);
        assert_eq!(configs[0].name, "ltk-cluster");
        assert_eq!(
            configs[0].ltk,
            Some("super-secret-random-string".to_string())
        );
    }

    #[test]
    fn test_deserialize_cluster_without_ltk() {
        let json = r#"[{
            "name": "ssh-cluster",
            "host": "cluster.example.com",
            "username": "jobclient",
            "path": "/path/to/client"
        }]"#;

        let configs: Vec<ClusterConfig> = serde_json::from_str(json).unwrap();
        assert_eq!(configs.len(), 1);
        assert_eq!(configs[0].name, "ssh-cluster");
        assert_eq!(configs[0].ltk, None);
    }

    #[test]
    fn test_deserialize_mixed_ltk_ssh_clusters() {
        let json = r#"[
            {
                "name": "ltk-cluster",
                "host": "ltk.example.com",
                "username": "jobclient",
                "path": "/path/ltk",
                "ltk": "ltk-secret-123"
            },
            {
                "name": "ssh-cluster",
                "host": "ssh.example.com",
                "username": "jobclient",
                "path": "/path/ssh",
                "key": "/home/user/.ssh/id_rsa"
            }
        ]"#;

        let configs: Vec<ClusterConfig> = serde_json::from_str(json).unwrap();
        assert_eq!(configs.len(), 2);
        assert_eq!(configs[0].name, "ltk-cluster");
        assert_eq!(configs[0].ltk, Some("ltk-secret-123".to_string()));
        assert_eq!(configs[1].name, "ssh-cluster");
        assert_eq!(configs[1].ltk, None);
    }
}
