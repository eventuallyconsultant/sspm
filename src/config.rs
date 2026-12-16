use indexmap::IndexMap;
use serde::Deserialize;
use std::collections::HashMap;

#[derive(Debug, Deserialize)]
pub struct Config {
  #[serde(default)]
  pub profiles: HashMap<String, Vec<String>>,
  #[serde(default)]
  pub processes: IndexMap<String, ProcessDef>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct ProcessDef {
  pub name: Option<String>,
  pub command: String,
}

impl ProcessDef {
  pub fn display_name<'a>(&'a self, key: &'a str) -> &'a str {
    self.name.as_deref().unwrap_or(key)
  }
}

impl Config {
  pub fn load(path: &str) -> anyhow::Result<Self> {
    let content = std::fs::read_to_string(path).map_err(|e| anyhow::anyhow!("Failed to read {}: {}", path, e))?;
    let config: Config = toml::from_str(&content).map_err(|e| anyhow::anyhow!("Failed to parse TOML: {}", e))?;
    Ok(config)
  }

  pub fn profile_processes(&self, profile: &str) -> anyhow::Result<Vec<String>> {
    Ok(self.profiles.get(profile).cloned().unwrap_or_default())
  }

  /// Returns all process keys in declaration order.
  pub fn ordered_keys(&self) -> Vec<String> {
    self.processes.keys().cloned().collect()
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn ordered_keys_preserves_toml_declaration_order() {
    let src = r#"
[processes.zebra]
command = "true"
[processes.alpha]
command = "true"
[processes.mike]
command = "true"
"#;
    let config: Config = toml::from_str(src).unwrap();
    assert_eq!(config.ordered_keys(), vec!["zebra", "alpha", "mike"]);
  }

  /// The order returned for the real sspm.toml must match the order in which
  /// [processes.<key>] headers appear in the raw file.
  #[test]
  fn real_sspm_toml_order_matches_declaration_order() {
    let raw = std::fs::read_to_string("sspm.toml").unwrap();
    let mut declared = Vec::new();
    for line in raw.lines() {
      let line = line.trim();
      if let Some(rest) = line.strip_prefix('[') {
        if let Some(header) = rest.split(']').next() {
          let parts: Vec<&str> = header.split('.').collect();
          if parts.len() == 2 && parts[0].trim() == "processes" {
            declared.push(parts[1].trim().trim_matches('"').to_string());
          }
        }
      }
    }
    assert!(!declared.is_empty());
    let config = Config::load("sspm.toml").unwrap();
    assert_eq!(config.ordered_keys(), declared);
  }
}
