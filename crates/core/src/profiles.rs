use crate::{
    printing::{ColorMode, Duplex},
    protocol::{EffectivePaper, ErrorCode},
};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Orientation {
    #[default]
    Auto,
    Portrait,
    Landscape,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Scale {
    Actual,
    #[default]
    Fit,
    Shrink,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Compatibility {
    #[default]
    Default,
    Hdc,
    Bitmap,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PrintProfile {
    pub id: String,
    pub name: String,
    pub printer_name: String,
    pub paper: EffectivePaper,
    #[serde(default)]
    pub orientation: Orientation,
    #[serde(default)]
    pub scale: Scale,
    #[serde(default)]
    pub color_mode: ColorMode,
    #[serde(default)]
    pub duplex: Duplex,
    #[serde(default)]
    pub compatibility: Compatibility,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProfileInfo {
    pub id: String,
    pub name: String,
    pub available: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<ErrorCode>,
}

/// 业务标识仅接受 ASCII，匹配和判重均忽略大小写。
pub fn valid_id(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
}

impl PrintProfile {
    /// 配置和导入都允许保留本机暂时缺失的设备。
    pub fn validate(&self) -> Result<(), &'static str> {
        if !valid_id(&self.id) {
            return Err("Invalid profile ID");
        }
        if self.name.trim().is_empty() {
            return Err("Profile name is required");
        }
        if self.printer_name.trim().is_empty() || self.printer_name.contains('\0') {
            return Err("Profile printer is required");
        }
        if !self.paper.width_mm.is_finite()
            || !self.paper.height_mm.is_finite()
            || self.paper.validate().is_err()
        {
            return Err("Invalid profile paper");
        }
        Ok(())
    }

    /// 按内容方向选择纸张的有效宽高，物理纸张仍按原始尺寸保存。
    pub fn effective_paper(&self) -> EffectivePaper {
        let mut paper = self.paper.clone();
        if matches!(self.orientation, Orientation::Landscape) && paper.width_mm < paper.height_mm
            || matches!(self.orientation, Orientation::Portrait) && paper.width_mm > paper.height_mm
        {
            std::mem::swap(&mut paper.width_mm, &mut paper.height_mm);
        }
        paper
    }
}

/// 检查同一台设备上的方案标识和名称。
pub fn validate_profiles(profiles: &[PrintProfile]) -> std::io::Result<()> {
    use std::io::{Error, ErrorKind::InvalidInput};
    let mut ids = HashSet::new();
    let mut names = HashSet::new();
    for p in profiles {
        p.validate().map_err(|e| Error::new(InvalidInput, e))?;
        if !ids.insert(p.id.to_ascii_lowercase()) || !names.insert(p.name.trim()) {
            return Err(Error::new(InvalidInput, "Duplicate profile ID or name"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn identifiers_and_local_uniqueness() {
        for id in ["", " ", "a.b", "中文", &"a".repeat(65)] {
            assert!(!valid_id(id));
        }
        assert!(valid_id(&"Z".repeat(64)));
        let p:PrintProfile=serde_json::from_str(r#"{"id":"a-B_2","name":"标签","printer_name":"A","paper":{"width_mm":60,"height_mm":40}}"#).unwrap();
        assert_eq!(p.scale, Scale::Fit);
        let mut q = p.clone();
        q.id = "A-b_2".into();
        q.name = "Test".into();
        assert!(validate_profiles(&[p.clone(), q.clone()]).is_err());
        q.id = "other".into();
        q.name = " 标签 ".into();
        assert!(validate_profiles(&[p, q.clone()]).is_err());
        q.orientation = Orientation::Portrait;
        assert_eq!(q.effective_paper().width_mm, 40.);
        assert_eq!(q.paper.width_mm, 60.);
    }
}
