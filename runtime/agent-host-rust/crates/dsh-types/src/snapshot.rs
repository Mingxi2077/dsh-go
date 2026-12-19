use crate::tokens::{DEFAULT_WINDOW, SIDEBAR_DEFAULT, SIDEBAR_MAX, SIDEBAR_MIN};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Default, Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DesktopSection {
    #[default]
    Chat,
    Hive,
    Devices,
    Agents,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WindowState {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    pub maximized: bool,
}
impl Default for WindowState {
    fn default() -> Self {
        Self {
            x: 0.,
            y: 0.,
            width: DEFAULT_WINDOW.0,
            height: DEFAULT_WINDOW.1,
            maximized: false,
        }
    }
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Route {
    pub path: String,
    pub scroll_offset: f64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Workspaces {
    pub chat: Vec<Route>,
    pub hive: Vec<Route>,
    pub devices: Vec<Route>,
    pub agents: Vec<Route>,
}
impl Workspaces {
    pub fn stack_mut(&mut self, section: DesktopSection) -> &mut Vec<Route> {
        match section {
            DesktopSection::Chat => &mut self.chat,
            DesktopSection::Hive => &mut self.hive,
            DesktopSection::Devices => &mut self.devices,
            DesktopSection::Agents => &mut self.agents,
        }
    }
}

/// Directional selection in UTF-16 code units, not UTF-8 byte offsets.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Draft {
    pub text: String,
    pub anchor: usize,
    pub focus: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "f64")]
pub struct SidebarWidth(f64);
impl TryFrom<f64> for SidebarWidth {
    type Error = &'static str;
    fn try_from(w: f64) -> Result<Self, Self::Error> {
        if (SIDEBAR_MIN..=SIDEBAR_MAX).contains(&w) {
            Ok(Self(w))
        } else {
            Err("sidebar width outside 232..=400")
        }
    }
}
impl SidebarWidth {
    pub fn get(self) -> f64 {
        self.0
    }
}
impl Default for SidebarWidth {
    fn default() -> Self {
        Self(SIDEBAR_DEFAULT)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UiSessionSnapshot {
    pub window: WindowState,
    pub active_section: DesktopSection,
    pub workspaces: Workspaces,
    pub sidebar_width: SidebarWidth,
    pub folded: bool,
    pub detail_enabled: bool,
    pub drafts: BTreeMap<String, Draft>,
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn independent_routes_offsets_and_reversed_selection() {
        let mut s = UiSessionSnapshot {
            active_section: DesktopSection::Devices,
            folded: true,
            detail_enabled: true,
            ..Default::default()
        };
        s.window.x = -1500.;
        s.window.maximized = true;
        for (i, section) in [
            DesktopSection::Chat,
            DesktopSection::Hive,
            DesktopSection::Devices,
            DesktopSection::Agents,
        ]
        .into_iter()
        .enumerate()
        {
            let stack = s.workspaces.stack_mut(section);
            for j in 0..=i {
                stack.push(Route {
                    path: format!("/{i}/{j}"),
                    scroll_offset: 13.5 * j as f64,
                });
            }
        }
        s.drafts.insert(
            "one".into(),
            Draft {
                text: "👩‍💻!".into(),
                anchor: 6,
                focus: 5,
            },
        );
        s.drafts.insert(
            "two".into(),
            Draft {
                text: "中".into(),
                anchor: 1,
                focus: 1,
            },
        );
        let bytes = serde_json::to_vec(&s).unwrap();
        assert_eq!(
            serde_json::from_slice::<UiSessionSnapshot>(&bytes).unwrap(),
            s
        );
        assert_eq!(s.workspaces.hive.len(), 2);
        assert_eq!(s.workspaces.agents.len(), 4);
    }
    #[test]
    fn sidebar_domain_is_preserved_on_restore() {
        assert_eq!(UiSessionSnapshot::default().sidebar_width.get(), 284.);
        for w in [232., 400.] {
            assert_eq!(
                serde_json::from_value::<SidebarWidth>(w.into())
                    .unwrap()
                    .get(),
                w
            );
        }
        for w in [231.99, 400.01] {
            assert!(serde_json::from_value::<SidebarWidth>(w.into()).is_err());
        }
    }
}
