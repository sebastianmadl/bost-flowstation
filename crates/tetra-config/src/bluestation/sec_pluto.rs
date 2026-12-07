use std::collections::HashMap;

use serde::Deserialize;
use toml::Value;

/// SSH login of the station's ADALM-Pluto SDRs (`[pluto]`), used to reboot a Pluto from the
/// dashboard's power menu or from the Brew server (Fleet Control `pluto-reboot-v1`). The address
/// comes from the SDR's `device` string (`uri=ip:<host>`); only those addresses are ever used.
/// Without the section the Pluto firmware's factory login applies (`root` / `analog`).
#[derive(Debug, Clone)]
pub struct CfgPluto {
    pub ssh_user: String,
    pub ssh_password: String,
}

/// Factory login of the Pluto firmware.
pub const PLUTO_DEFAULT_USER: &str = "root";
pub const PLUTO_DEFAULT_PASSWORD: &str = "analog";

impl Default for CfgPluto {
    fn default() -> Self {
        Self { ssh_user: PLUTO_DEFAULT_USER.to_string(), ssh_password: PLUTO_DEFAULT_PASSWORD.to_string() }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct CfgPlutoDto {
    #[serde(default)]
    pub ssh_user: Option<String>,
    #[serde(default)]
    pub ssh_password: Option<String>,

    /// Captures any unrecognised key so parsing.rs can reject typos.
    #[serde(flatten)]
    pub extra: HashMap<String, Value>,
}

pub fn apply_pluto_patch(dto: CfgPlutoDto) -> CfgPluto {
    let d = CfgPluto::default();
    let pick = |v: Option<String>, def: String| v.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).unwrap_or(def);
    CfgPluto { ssh_user: pick(dto.ssh_user, d.ssh_user), ssh_password: dto.ssh_password.filter(|s| !s.is_empty()).unwrap_or(d.ssh_password) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn factory_login_unless_set() {
        let d = apply_pluto_patch(toml::from_str("").unwrap());
        assert_eq!((d.ssh_user.as_str(), d.ssh_password.as_str()), ("root", "analog"));
        let dto: CfgPlutoDto = toml::from_str("ssh_user = \"admin\"\nssh_password = \"s3cret\"").unwrap();
        assert!(dto.extra.is_empty());
        let c = apply_pluto_patch(dto);
        assert_eq!((c.ssh_user.as_str(), c.ssh_password.as_str()), ("admin", "s3cret"));
        let c = apply_pluto_patch(toml::from_str("ssh_user = \" \"\nssh_password = \"\"").unwrap());
        assert_eq!((c.ssh_user.as_str(), c.ssh_password.as_str()), ("root", "analog"), "empty = factory login");
        let dto: CfgPlutoDto = toml::from_str("ssh_pasword = \"x\"").unwrap();
        assert_eq!(dto.extra.len(), 1, "a typo is kept for the parser to refuse");
    }
}
