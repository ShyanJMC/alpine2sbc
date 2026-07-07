// SPDX-License-Identifier: AGPL-3.0-or-later

use std::collections::HashMap;

/// Render a `{{VAR}}` template by substituting all known variables.
/// Unknown placeholders are left as-is.
pub fn render(template: &str, vars: &HashMap<&str, &str>) -> String {
    let mut result = template.to_string();
    for (key, value) in vars {
        result = result.replace(&format!("{{{{{}}}}}", key), value);
    }
    result
}

/// Builder for template variable maps.
pub struct TemplateVars {
    vars: HashMap<String, String>,
}

impl TemplateVars {
    pub fn new() -> Self {
        TemplateVars { vars: HashMap::new() }
    }

    pub fn set(mut self, key: &str, value: impl Into<String>) -> Self {
        self.vars.insert(key.to_string(), value.into());
        self
    }

    pub fn render(&self, template: &str) -> String {
        let borrowed: HashMap<&str, &str> = self
            .vars
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        render(template, &borrowed)
    }
}

impl Default for TemplateVars {
    fn default() -> Self { Self::new() }
}
