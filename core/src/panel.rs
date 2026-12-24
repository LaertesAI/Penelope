//! The settings of the side panel: whether it is open, on which side, how wide, which sections show, which are
//! collapsed and in which order. They live in `config.json` under `panel`, so the terminal UI and Penelope Desktop read
//! and change the same values (`api::panel_json`, `api::panel_save`).
//!
//! `{"panel": {"open": true, "side": "right", "width": 34, "sections": {"subagents": true},
//!             "collapsed": ["plan"], "order": ["subagents", "clusters"]}}`

use serde_json::{json, Value};

/// The sections of the panel, in their default order.
pub const SECTIONS: &[&str] = &["context", "tokens", "plan", "subagents", "clusters", "sessions", "memory", "routed", "plugins"];

/// The sections a config shows when it does not name them; the others stay one `/panel show ID` away.
pub const DEFAULT_SHOWN: &[&str] = &["context", "tokens", "plan"];

pub const MIN_WIDTH: u64 = 24;
pub const MAX_WIDTH: u64 = 60;
pub const DEFAULT_WIDTH: u64 = 34;

/// The value of `panel` in the default config.
pub fn default_json() -> Value {
    json!({
        "open": true, "side": "right", "width": DEFAULT_WIDTH,
        "sections": SECTIONS.iter().map(|s| (s.to_string(), json!(DEFAULT_SHOWN.contains(s)))).collect::<serde_json::Map<String, Value>>(),
        "collapsed": [], "order": SECTIONS,
    })
}

/// The panel settings with every default filled in. A wrong value in the file falls back to its default.
#[derive(Clone, Debug, PartialEq)]
pub struct Panel {
    pub open: bool,
    pub left: bool,
    pub width: u16,
    /// Every section id with its visibility.
    pub sections: Vec<(String, bool)>,
    pub collapsed: Vec<String>,
    /// Every section id, in the shown order.
    pub order: Vec<String>,
}

impl Default for Panel {
    fn default() -> Panel {
        read(&Value::Null)
    }
}

fn known(id: &str) -> bool {
    SECTIONS.contains(&id)
}

fn ids(value: &Value) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for id in value.as_array().map(|a| a.as_slice()).unwrap_or(&[]).iter().filter_map(Value::as_str) {
        if known(id) && !out.iter().any(|o| o == id) {
            out.push(id.to_string());
        }
    }
    out
}

/// Reads `cfg["panel"]`.
pub fn read(cfg: &Value) -> Panel {
    let p = &cfg["panel"];
    let mut order = ids(&p["order"]);
    for id in SECTIONS {
        if !order.iter().any(|o| o == id) {
            order.push(id.to_string());
        }
    }
    Panel {
        open: p["open"].as_bool().unwrap_or(true),
        left: p["side"].as_str() == Some("left"),
        width: p["width"].as_u64().filter(|w| (MIN_WIDTH..=MAX_WIDTH).contains(w)).unwrap_or(DEFAULT_WIDTH) as u16,
        sections: SECTIONS.iter().map(|s| (s.to_string(), p["sections"][*s].as_bool().unwrap_or(DEFAULT_SHOWN.contains(s)))).collect(),
        collapsed: ids(&p["collapsed"]),
        order,
    }
}

impl Panel {
    pub fn shown(&self, id: &str) -> bool {
        self.sections.iter().find(|(s, _)| s == id).map(|(_, on)| *on).unwrap_or(false)
    }

    pub fn is_collapsed(&self, id: &str) -> bool {
        self.collapsed.iter().any(|c| c == id)
    }

    pub fn to_json(&self) -> Value {
        json!({
            "open": self.open,
            "side": if self.left { "left" } else { "right" },
            "width": self.width,
            "sections": self.sections.iter().map(|(k, v)| (k.clone(), json!(v))).collect::<serde_json::Map<String, Value>>(),
            "collapsed": self.collapsed,
            "order": self.order,
            "ids": SECTIONS,
            "min_width": MIN_WIDTH,
            "max_width": MAX_WIDTH,
        })
    }
}

fn check_id(id: &str) -> Result<(), String> {
    if known(id) { Ok(()) } else { Err(format!("\"{}\" is not a panel section. The sections are {}", id, SECTIONS.join(", "))) }
}

/// Applies a patch to `cfg["panel"]`. Fields it does not name stay. Nothing is changed when one field is wrong.
pub fn apply_patch(cfg: &mut Value, patch: &Value) -> Result<(), String> {
    let obj = patch.as_object().ok_or("the panel patch must be an object")?;
    let mut panel = read(cfg);
    for (key, value) in obj {
        match key.as_str() {
            "open" => panel.open = value.as_bool().ok_or("panel.open must be true or false")?,
            "side" => match value.as_str() {
                Some("left") => panel.left = true,
                Some("right") => panel.left = false,
                _ => return Err("panel.side must be left or right".to_string()),
            },
            "width" => {
                let n = value.as_u64().filter(|n| (MIN_WIDTH..=MAX_WIDTH).contains(n))
                    .ok_or_else(|| format!("panel.width must be a number from {} to {}", MIN_WIDTH, MAX_WIDTH))?;
                panel.width = n as u16;
            }
            "sections" => {
                let map = value.as_object().ok_or("panel.sections must be an object from section id to true or false")?;
                for (id, on) in map {
                    check_id(id)?;
                    let on = on.as_bool().ok_or_else(|| format!("panel.sections.{} must be true or false", id))?;
                    if let Some(slot) = panel.sections.iter_mut().find(|(s, _)| s == id) {
                        slot.1 = on;
                    }
                }
            }
            "collapsed" => {
                let list = value.as_array().ok_or("panel.collapsed must be a list of section ids")?;
                let mut out: Vec<String> = Vec::new();
                for item in list {
                    let id = item.as_str().ok_or("panel.collapsed must hold only text")?;
                    check_id(id)?;
                    if !out.iter().any(|o| o == id) {
                        out.push(id.to_string());
                    }
                }
                panel.collapsed = out;
            }
            "order" => {
                let list = value.as_array().ok_or("panel.order must be a list of section ids")?;
                let mut out: Vec<String> = Vec::new();
                for item in list {
                    let id = item.as_str().ok_or("panel.order must hold only text")?;
                    check_id(id)?;
                    if !out.iter().any(|o| o == id) {
                        out.push(id.to_string());
                    }
                }
                for id in SECTIONS {
                    if !out.iter().any(|o| o == id) {
                        out.push(id.to_string());
                    }
                }
                panel.order = out;
            }
            other => return Err(format!("panel.{} is not a setting. The settings are open, side, width, sections, collapsed, order", other)),
        }
    }
    cfg["panel"] = json!({
        "open": panel.open, "side": if panel.left { "left" } else { "right" }, "width": panel.width,
        "sections": panel.sections.iter().map(|(k, v)| (k.clone(), json!(v))).collect::<serde_json::Map<String, Value>>(),
        "collapsed": panel.collapsed, "order": panel.order,
    });
    Ok(())
}

/// The context window of the main model in tokens: the `context_limit` of the model entry when the config names one,
/// 200,000 for a Claude model, else the routing limit `route_context_limit`.
pub fn context_limit(cfg: &Value) -> u64 {
    if let Some(n) = cfg["main"]["context_limit"].as_u64().filter(|n| *n > 0) {
        return n;
    }
    let model = cfg["main"]["model"].as_str().unwrap_or("").to_ascii_lowercase();
    if ["claude", "sonnet", "opus", "haiku", "fable"].iter().any(|m| model.contains(m)) {
        return 200_000;
    }
    cfg["route_context_limit"].as_u64().filter(|n| *n > 0).unwrap_or(crate::autoroute::DEFAULT_LIMIT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_config_has_a_full_panel_block() {
        let cfg = crate::config::default_config();
        let p = read(&cfg);
        assert_eq!((p.open, p.left, p.width), (true, false, 34));
        assert_eq!(p.order.len(), SECTIONS.len());
        let shown: Vec<&str> = p.sections.iter().filter(|(_, on)| *on).map(|(s, _)| s.as_str()).collect();
        assert_eq!(shown, DEFAULT_SHOWN);
        assert!(p.collapsed.is_empty());
    }

    #[test]
    fn a_wrong_value_falls_back_and_a_patch_checks_every_field() {
        let cfg = json!({"panel": {"open": "yes", "side": "up", "width": 5, "sections": {"plan": false}, "collapsed": ["tokens", "nope"], "order": ["tokens", "tokens", "sessions"]}});
        let p = read(&cfg);
        assert_eq!((p.open, p.left, p.width), (true, false, 34));
        assert!(!p.shown("plan") && p.shown("tokens"));
        assert_eq!(p.collapsed, vec!["tokens".to_string()]);
        assert_eq!(&p.order[..2], &["tokens".to_string(), "sessions".to_string()]);
        assert_eq!(p.order.len(), SECTIONS.len());

        let mut cfg = crate::config::default_config();
        assert!(apply_patch(&mut cfg, &json!({"width": 99})).unwrap_err().contains("24 to 60"));
        assert!(apply_patch(&mut cfg, &json!({"side": "top"})).is_err());
        assert!(apply_patch(&mut cfg, &json!({"sections": {"x": true}})).unwrap_err().contains("subagents"));
        assert!(apply_patch(&mut cfg, &json!({"color": 1})).is_err());
        assert_eq!(read(&cfg), Panel::default());
        apply_patch(&mut cfg, &json!({"side": "left", "width": 40, "collapsed": ["plan"], "sections": {"memory": false}, "order": ["context"]})).unwrap();
        let p = read(&cfg);
        assert!(p.left && p.width == 40 && p.is_collapsed("plan") && !p.shown("memory"));
        assert_eq!(p.order[0], "context");
    }

    #[test]
    fn the_context_limit_follows_the_main_model() {
        let mut cfg = crate::config::default_config();
        assert_eq!(context_limit(&cfg), 200_000);
        cfg["main"] = json!({"kind": "openai", "model": "qwen3-coder"});
        assert_eq!(context_limit(&cfg), 100_000);
        cfg["main"]["context_limit"] = json!(32768);
        assert_eq!(context_limit(&cfg), 32768);
    }
}
