use serde::Deserialize;

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GitlabMirrorConfig {
    pub rest: RestConfig,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RestConfig {
    pub enabled: bool,
}

impl Default for RestConfig {
    fn default() -> Self {
        Self { enabled: true }
    }
}
