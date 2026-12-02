//! Configuration, read from `/etc/inspection-report-server/config.yaml`,
//! `./config.yaml` and `APP_` environment variables (`__` nests, such as
//! `APP_NEXUS__URL`), each overriding the one before.

use std::{path::PathBuf, time::Duration};

use figment::{
    Figment,
    providers::{Env, Format, Serialized, Yaml},
};
use serde::{Deserialize, Serialize};

use crate::{
    engine::Limits,
    error::{Error, Result},
};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub server: ServerConfig,
    pub nexus: NexusConfig,
    pub templates: TemplatesConfig,
    pub render: RenderConfig,
    pub cache: CacheConfig,
    pub fonts: FontsConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerConfig {
    pub host: String,
    pub port: u16,
    /// Path under which the API is served. Nexus forwards the original
    /// `/kapis/{group}/{version}/...` path of an `APIService` unchanged, so
    /// this matches the registered group and version.
    pub base_path: String,
}

/// Group and version the server registers with Nexus as an `APIService`.
pub const DEFAULT_BASE_PATH: &str = "/kapis/inspection-report.nexus.kubesphere.io/v1alpha1";

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            host: "0.0.0.0".into(),
            port: 8080,
            base_path: DEFAULT_BASE_PATH.into(),
        }
    }
}

impl ServerConfig {
    /// `base_path` without a trailing slash; it must start with `/` and
    /// contain at least one segment.
    pub fn base_path(&self) -> Result<&str> {
        let path = self.base_path.trim_end_matches('/');
        if !path.starts_with('/') || path.is_empty() {
            return Err(Error::internal(format!(
                "server.base_path must start with '/' and not be the root: {:?}",
                self.base_path
            )));
        }
        Ok(path)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct NexusConfig {
    /// Address of the API server that serves the Nexus inspection API.
    pub url: String,
    pub timeout_seconds: u64,
}

impl Default for NexusConfig {
    fn default() -> Self {
        Self {
            url: "http://ks-apiserver.kubesphere-system.svc".into(),
            timeout_seconds: 30,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct TemplatesConfig {
    /// Watch labeled ConfigMaps for custom templates.
    pub watch: bool,
    /// Namespace of the ConfigMaps; the client's default namespace when unset.
    pub namespace: Option<String>,
    /// For local development: read custom templates once from `*.yaml`
    /// files here, named by file stem, instead of watching ConfigMaps.
    pub dir: Option<PathBuf>,
    pub max_bytes: usize,
}

impl Default for TemplatesConfig {
    fn default() -> Self {
        Self {
            watch: true,
            namespace: None,
            dir: None,
            max_bytes: 1024 * 1024,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct RenderConfig {
    pub timeout_seconds: u64,
    pub fuel: u64,
    pub max_blocks: usize,
    pub max_rows: usize,
    pub max_logo_bytes: usize,
}

impl Default for RenderConfig {
    fn default() -> Self {
        let limits = Limits::default();
        Self {
            timeout_seconds: limits.timeout.as_secs(),
            fuel: limits.fuel,
            max_blocks: limits.max_blocks,
            max_rows: limits.max_rows,
            max_logo_bytes: limits.max_logo_bytes,
        }
    }
}

impl RenderConfig {
    pub fn limits(&self) -> Limits {
        Limits {
            fuel: self.fuel,
            timeout: Duration::from_secs(self.timeout_seconds),
            max_blocks: self.max_blocks,
            max_rows: self.max_rows,
            max_logo_bytes: self.max_logo_bytes,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct CacheConfig {
    /// Rendered reports of finished records kept in memory.
    pub capacity: usize,
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self { capacity: 256 }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct FontsConfig {
    /// Directories searched for fonts besides the embedded ones, such as
    /// the CJK fonts of the image.
    pub dirs: Vec<PathBuf>,
}

impl Default for FontsConfig {
    fn default() -> Self {
        Self {
            dirs: vec!["/usr/share/fonts".into()],
        }
    }
}

impl Config {
    pub fn load() -> Result<Self> {
        Figment::from(Serialized::defaults(Config::default()))
            .merge(Yaml::file("/etc/inspection-report-server/config.yaml"))
            .merge(Yaml::file("config.yaml"))
            .merge(Env::prefixed("APP_").split("__"))
            .extract()
            .map_err(|source| Error::Config {
                source: Box::new(source),
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server(base_path: &str) -> ServerConfig {
        ServerConfig {
            base_path: base_path.into(),
            ..ServerConfig::default()
        }
    }

    #[test]
    fn base_path_drops_the_trailing_slash() {
        assert_eq!(server("/kapis/a/v1/").base_path().unwrap(), "/kapis/a/v1");
        assert_eq!(
            ServerConfig::default().base_path().unwrap(),
            DEFAULT_BASE_PATH
        );
    }

    #[test]
    fn base_path_rejects_root_and_relative_paths() {
        for path in ["", "/", "//", "kapis/a/v1"] {
            assert!(server(path).base_path().is_err(), "{path:?}");
        }
    }
}
