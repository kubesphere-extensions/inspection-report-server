//! Configuration, read from `/etc/report-pdf/config.yaml`, `./config.yaml`
//! and `APP_` environment variables (`__` nests, such as
//! `APP_SERVER__PORT`), each overriding the one before.

use std::path::PathBuf;

use figment::{
    Figment,
    providers::{Env, Format, Serialized, Yaml},
};
use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub server: ServerConfig,
    pub render: RenderConfig,
    pub fonts: FontsConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerConfig {
    pub host: String,
    pub port: u16,
    /// Largest request body, a report document with its logo; larger
    /// requests fail with 413.
    pub max_body_bytes: usize,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            host: "0.0.0.0".into(),
            port: 8080,
            max_body_bytes: 16 * 1024 * 1024,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct RenderConfig {
    /// PDFs compiled at once; further requests wait. Typst compiles on a
    /// blocking thread and cannot be stopped midway, so this bounds the
    /// CPU and memory the renderer takes. 0 means one per CPU.
    pub max_concurrent: usize,
    /// Size of a decoded logo, as the template service bounds it.
    pub max_logo_bytes: usize,
}

impl Default for RenderConfig {
    fn default() -> Self {
        Self {
            max_concurrent: 0,
            max_logo_bytes: 512 * 1024,
        }
    }
}

impl RenderConfig {
    pub fn concurrency(&self) -> usize {
        if self.max_concurrent > 0 {
            return self.max_concurrent;
        }
        std::thread::available_parallelism().map_or(1, usize::from)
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
            .merge(Yaml::file("/etc/report-pdf/config.yaml"))
            .merge(Yaml::file("config.yaml"))
            .merge(Env::prefixed("APP_").split("__"))
            .extract()
            .map_err(|error| Error::Internal {
                message: format!("cannot read the configuration: {error}"),
            })
    }
}
