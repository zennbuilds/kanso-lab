use anyhow::{bail, Result};
use serde::Deserialize;

use crate::cli::MouseButton;
use crate::util::shell_quote;

/// Well-known Kanso OS GUI applications that agents can launch directly by short name.
#[derive(Debug, Clone)]
pub struct AppLaunchSpec {
    pub id: &'static str,
    pub log_name: &'static str,
    pub window_hint: &'static str,
    pub argv: Vec<String>,
}

/// Resolve a short Kanso OS app alias (`settings`, `store`, `welcome`, `apps`, `commands`,
/// `themes`, `power`, `clipboard`, `wallpaper`) into its packaged command line and window hint.
pub fn resolve_kanso_app(
    app: &str,
    page: Option<&str>,
    extra_args: &[String],
) -> Result<AppLaunchSpec> {
    let lower = app.trim().to_ascii_lowercase();
    let mut spec = match lower.as_str() {
        "settings" => {
            let mut argv = vec![
                "python3".into(),
                "/usr/lib/kanso/scripts/settings_app.py".into(),
            ];
            if let Some(p) = page {
                argv.push("--page".into());
                argv.push(p.to_string());
            }
            AppLaunchSpec {
                id: "settings",
                log_name: "settings",
                window_hint: "Settings",
                argv,
            }
        }
        "store" => AppLaunchSpec {
            id: "store",
            log_name: "store",
            window_hint: "Store",
            argv: vec![
                "python3".into(),
                "/usr/lib/kanso/scripts/kanso_store.py".into(),
            ],
        },
        "welcome" => AppLaunchSpec {
            id: "welcome",
            log_name: "welcome",
            window_hint: "Welcome",
            argv: vec![
                "python3".into(),
                "/usr/lib/kanso/scripts/kanso_welcome.py".into(),
            ],
        },
        "apps" | "launcher" | "applications" => AppLaunchSpec {
            id: "apps",
            log_name: "apps",
            window_hint: "Applications",
            argv: vec![
                "python3".into(),
                "/usr/lib/kanso/scripts/gtk_menu.py".into(),
                "applications".into(),
                "--theme".into(),
                "$HOME/.local/state/kanso/gtk-apps-theme.json".into(),
                "--state-dir".into(),
                "$HOME/.local/state/kanso".into(),
                "--terminal".into(),
                "kitty".into(),
            ],
        },
        "commands" | "palette" => AppLaunchSpec {
            id: "commands",
            log_name: "commands",
            window_hint: "Commands",
            argv: vec![
                "python3".into(),
                "/usr/lib/kanso/scripts/gtk_menu.py".into(),
                "commands".into(),
                "--theme".into(),
                "$HOME/.local/state/kanso/gtk-apps-theme.json".into(),
                "--state-dir".into(),
                "$HOME/.local/state/kanso".into(),
            ],
        },
        "themes" | "theme-picker" => AppLaunchSpec {
            id: "themes",
            log_name: "themes",
            window_hint: "Themes",
            argv: vec![
                "python3".into(),
                "/usr/lib/kanso/scripts/gtk_menu.py".into(),
                "themes".into(),
                "--theme".into(),
                "$HOME/.local/state/kanso/gtk-apps-theme.json".into(),
                "--state-dir".into(),
                "$HOME/.local/state/kanso".into(),
                "--themes-dir".into(),
                "/usr/share/kanso/themes".into(),
                "--switcher".into(),
                "/usr/lib/kanso/scripts/switch_theme.sh".into(),
                "--scheduler".into(),
                "/usr/lib/kanso/scripts/appearance_scheduler.py".into(),
            ],
        },
        "power" | "power-menu" => AppLaunchSpec {
            id: "power",
            log_name: "power",
            window_hint: "Power",
            argv: vec![
                "python3".into(),
                "/usr/lib/kanso/scripts/gtk_menu.py".into(),
                "power".into(),
                "--theme".into(),
                "$HOME/.local/state/kanso/gtk-apps-theme.json".into(),
                "--state-dir".into(),
                "$HOME/.local/state/kanso".into(),
            ],
        },
        "clipboard" => AppLaunchSpec {
            id: "clipboard",
            log_name: "clipboard",
            window_hint: "Clipboard",
            argv: vec![
                "python3".into(),
                "/usr/lib/kanso/scripts/clipboard_picker.py".into(),
                "--theme".into(),
                "$HOME/.local/state/kanso/gtk-apps-theme.json".into(),
                "--state-dir".into(),
                "$HOME/.local/state/kanso".into(),
            ],
        },
        "wallpaper" | "wallpapers" => AppLaunchSpec {
            id: "wallpaper",
            log_name: "wallpaper",
            window_hint: "Wallpaper",
            argv: vec![
                "python3".into(),
                "/usr/lib/kanso/scripts/wallpaper_picker.py".into(),
                "--theme".into(),
                "$HOME/.local/state/kanso/gtk-apps-theme.json".into(),
                "--cache-dir".into(),
                "$HOME/.cache/kanso/wallpaper-thumbnails".into(),
                "--switcher".into(),
                "/usr/lib/kanso/scripts/switch_wallpaper.sh".into(),
                "--directory".into(),
                "/usr/share/kanso/wallpapers".into(),
            ],
        },
        other => bail!(
            "unknown Kanso OS app {:?}. Valid apps: settings, store, welcome, apps, commands, themes, power, clipboard, wallpaper",
            other
        ),
    };

    spec.argv.extend(extra_args.iter().cloned());
    Ok(spec)
}

/// Format an app's argv into a bash command, expanding `$HOME` only where intentionally used.
pub fn format_app_cmd(argv: &[String]) -> String {
    argv.iter()
        .map(|arg| {
            if let Some(rest) = arg.strip_prefix("$HOME/") {
                format!("\"$HOME\"/{}", shell_quote(rest))
            } else {
                shell_quote(arg)
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Declarative multi-step batch actions shared by `sandbox batch` and `vm batch`.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "action", rename_all = "kebab-case")]
pub enum BatchStep {
    Click {
        x: Option<u32>,
        y: Option<u32>,
        text: Option<String>,
        role: Option<String>,
        #[serde(default = "default_button")]
        button: String,
        #[serde(default)]
        double: bool,
    },
    Move {
        x: u32,
        y: u32,
    },
    Drag {
        x1: u32,
        y1: u32,
        x2: u32,
        y2: u32,
        #[serde(default = "default_button")]
        button: String,
        #[serde(default = "default_drag_steps")]
        steps: u32,
    },
    Scroll {
        x: u32,
        y: u32,
        delta: f64,
        #[serde(default)]
        horizontal: f64,
    },
    Key {
        combo: String,
    },
    Type {
        text: String,
    },
    Wait {
        window: Option<String>,
        text: Option<String>,
        #[serde(default)]
        stable: bool,
        #[serde(default)]
        ms: u64,
        #[serde(default = "default_wait_timeout")]
        timeout: u64,
    },
    Screenshot {
        out: Option<String>,
        #[serde(default)]
        grid: bool,
        crop: Option<String>,
        window: Option<String>,
        diff: Option<String>,
    },
    UiTree {
        query: Option<String>,
        role: Option<String>,
    },
    State,
    Theme {
        theme: String,
        mode: Option<String>,
    },
    Exec {
        cmd: Vec<String>,
    },
}

fn default_button() -> String {
    "left".to_string()
}

fn default_drag_steps() -> u32 {
    12
}

fn default_wait_timeout() -> u64 {
    15
}

pub fn parse_mouse_button(s: &str) -> Result<MouseButton> {
    match s.trim().to_ascii_lowercase().as_str() {
        "left" => Ok(MouseButton::Left),
        "right" => Ok(MouseButton::Right),
        "middle" => Ok(MouseButton::Middle),
        other => bail!("invalid mouse button {other:?} (expected left, right, or middle)"),
    }
}

pub fn parse_batch_steps(raw_json: &str) -> Result<Vec<BatchStep>> {
    let trimmed = raw_json.trim();
    if trimmed.starts_with('[') {
        Ok(serde_json::from_str(trimmed)?)
    } else {
        #[derive(Deserialize)]
        struct Wrapper {
            steps: Vec<BatchStep>,
        }
        let w: Wrapper = serde_json::from_str(trimmed)?;
        Ok(w.steps)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_known_kanso_apps_and_rejects_unknown() {
        let s = resolve_kanso_app("settings", Some("appearance"), &[]).unwrap();
        assert_eq!(s.id, "settings");
        assert!(s.argv.contains(&"--page".to_string()));
        assert!(s.argv.contains(&"appearance".to_string()));

        assert!(resolve_kanso_app("store", None, &[]).is_ok());
        assert!(resolve_kanso_app("welcome", None, &[]).is_ok());
        assert!(resolve_kanso_app("themes", None, &[]).is_ok());
        assert!(resolve_kanso_app("clipboard", None, &[]).is_ok());
        assert!(resolve_kanso_app("wallpaper", None, &[]).is_ok());
        assert!(resolve_kanso_app("nonexistent-app", None, &[]).is_err());
    }

    #[test]
    fn parses_batch_steps_array_or_object() {
        let arr = r#"[
            {"action": "click", "text": "Appearance"},
            {"action": "wait", "ms": 200},
            {"action": "key", "combo": "Escape"},
            {"action": "screenshot", "out": "/tmp/a.png", "grid": true}
        ]"#;
        let steps = parse_batch_steps(arr).unwrap();
        assert_eq!(steps.len(), 4);

        let wrapped =
            r#"{"steps": [{"action": "state"}, {"action": "ui-tree", "query": "Theme"}]}"#;
        assert_eq!(parse_batch_steps(wrapped).unwrap().len(), 2);
    }
}
