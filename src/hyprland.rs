use serde::Deserialize;
use std::collections::HashSet;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

pub type Address = String;

#[derive(Clone)]
pub struct WindowRect {
    pub address: Address,
    pub x: f32,
    pub y: f32,
    pub width: f32,
}

#[derive(Clone, Debug)]
pub struct MonitorRect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    pub has_fullscreen: bool,
}

#[derive(Debug, Clone)]
pub enum HyprlandEvent {
    WindowsChanged,
}

#[derive(Debug, Deserialize, Default)]
struct WorkspaceRef {
    #[serde(default)]
    id: Option<i64>,
    #[serde(default)]
    name: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct HyprMonitor {
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    #[serde(default = "default_scale")]
    scale: f32,
    #[serde(default)]
    disabled: bool,
    #[serde(default)]
    active_workspace: WorkspaceRef,
    #[serde(default)]
    special_workspace: Option<WorkspaceRef>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct HyprWorkspace {
    #[serde(default)]
    id: Option<i64>,
    #[serde(default)]
    name: String,
    #[serde(default)]
    hasfullscreen: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct HyprClient {
    address: String,
    #[serde(default = "default_true")]
    mapped: bool,
    #[serde(default)]
    hidden: bool,
    #[serde(default)]
    visible: Option<bool>,
    at: [f32; 2],
    size: [f32; 2],
    #[serde(default)]
    workspace: WorkspaceRef,
    #[serde(default)]
    floating: bool,
    #[serde(default)]
    #[serde(rename = "focusHistoryID")]
    focus_history_id: i32,
}

fn default_true() -> bool {
    true
}

fn default_scale() -> f32 {
    1.0
}

fn hyprland_socket_dir() -> Option<PathBuf> {
    let signature = std::env::var("HYPRLAND_INSTANCE_SIGNATURE").ok()?;
    if signature.is_empty() {
        return None;
    }

    if let Ok(runtime_dir) = std::env::var("XDG_RUNTIME_DIR") {
        let dir = PathBuf::from(runtime_dir).join("hypr").join(&signature);
        if dir.exists() {
            return Some(dir);
        }
    }

    let tmp_dir = PathBuf::from("/tmp/hypr").join(&signature);
    if tmp_dir.exists() {
        return Some(tmp_dir);
    }

    None
}

fn query_ipc<T: for<'de> Deserialize<'de>>(command: &str) -> Option<T> {
    let socket_path = hyprland_socket_dir()?.join(".socket.sock");
    let mut stream = UnixStream::connect(socket_path).ok()?;
    stream.write_all(command.as_bytes()).ok()?;

    let mut response = String::new();
    stream.read_to_string(&mut response).ok()?;
    serde_json::from_str(&response).ok()
}

pub fn get_total_screen_bounds() -> (f32, f32, f32, f32) {
    let Some(monitors) = query_ipc::<Vec<HyprMonitor>>("j/monitors") else {
        return (0.0, 0.0, 1920.0, 1080.0);
    };

    let mut min_x = f32::MAX;
    let mut min_y = f32::MAX;
    let mut max_x = f32::MIN;
    let mut max_y = f32::MIN;

    for m in monitors.iter().filter(|m| !m.disabled) {
        let scale = if m.scale > 0.0 { m.scale } else { 1.0 };
        let x = m.x as f32;
        let y = m.y as f32;
        let w = m.width as f32 / scale;
        let h = m.height as f32 / scale;

        min_x = min_x.min(x);
        min_y = min_y.min(y);
        max_x = max_x.max(x + w);
        max_y = max_y.max(y + h);
    }

    if min_x == f32::MAX {
        return (0.0, 0.0, 1920.0, 1080.0);
    }

    (min_x, min_y, max_x, max_y)
}

fn filter_visible_windows(
    clients: Vec<HyprClient>,
    monitors: &[HyprMonitor],
    offset_x: f32,
    offset_y: f32,
) -> Vec<WindowRect> {
    let active_ws_ids: HashSet<i64> = monitors
        .iter()
        .filter(|m| !m.disabled)
        .filter_map(|m| m.active_workspace.id)
        .collect();

    let active_ws_names: HashSet<&str> = monitors
        .iter()
        .filter(|m| !m.disabled)
        .flat_map(|m| {
            let active = (!m.active_workspace.name.is_empty())
                .then_some(m.active_workspace.name.as_str());
            let special = m
                .special_workspace
                .as_ref()
                .filter(|sw| !sw.name.is_empty())
                .map(|sw| sw.name.as_str());
            [active, special]
        })
        .flatten()
        .collect();

    let mut visible: Vec<HyprClient> = clients
        .into_iter()
        .filter(|c| {
            if !c.mapped || c.hidden || c.visible == Some(false) {
                return false;
            }
            let matches_id = c.workspace.id.is_some_and(|id| active_ws_ids.contains(&id));
            let matches_name =
                !c.workspace.name.is_empty() && active_ws_names.contains(c.workspace.name.as_str());
            matches_id || matches_name
        })
        .collect();

    // Floating and more recently focused windows take precedence when windows overlap.
    visible.sort_by_key(|c| (!c.floating, c.focus_history_id));

    visible
        .into_iter()
        .map(|c| WindowRect {
            address: c.address,
            x: c.at[0] - offset_x,
            y: c.at[1] - offset_y,
            width: c.size[0],
        })
        .collect()
}

pub fn get_hyprland_windows() -> Vec<WindowRect> {
    let Some(monitors) = query_ipc::<Vec<HyprMonitor>>("j/monitors") else {
        return Vec::new();
    };
    let Some(clients) = query_ipc::<Vec<HyprClient>>("j/clients") else {
        return Vec::new();
    };

    let mut min_x = f32::MAX;
    let mut min_y = f32::MAX;
    for m in monitors.iter().filter(|m| !m.disabled) {
        min_x = min_x.min(m.x as f32);
        min_y = min_y.min(m.y as f32);
    }
    if min_x == f32::MAX {
        min_x = 0.0;
        min_y = 0.0;
    }

    filter_visible_windows(clients, &monitors, min_x, min_y)
}

pub fn get_monitors_with_fullscreen_state() -> Vec<MonitorRect> {
    let Some(monitors) = query_ipc::<Vec<HyprMonitor>>("j/monitors") else {
        return Vec::new();
    };
    let workspaces = query_ipc::<Vec<HyprWorkspace>>("j/workspaces").unwrap_or_default();

    monitors
        .iter()
        .filter(|m| !m.disabled)
        .map(|monitor| {
            let scale = if monitor.scale > 0.0 {
                monitor.scale
            } else {
                1.0
            };
            let has_fullscreen = workspaces.iter().any(|w| {
                w.hasfullscreen
                    && ((w.id.is_some() && w.id == monitor.active_workspace.id)
                        || (!w.name.is_empty() && w.name == monitor.active_workspace.name))
            });

            MonitorRect {
                x: monitor.x as f32,
                y: monitor.y as f32,
                width: monitor.width as f32 / scale,
                height: monitor.height as f32 / scale,
                has_fullscreen,
            }
        })
        .collect()
}

fn is_relevant_event(line: &str) -> bool {
    let Some((event, _)) = line.split_once(">>") else {
        return false;
    };

    matches!(
        event,
        "openwindow"
            | "closewindow"
            | "movewindow"
            | "movewindowv2"
            | "activewindow"
            | "activewindowv2"
            | "workspace"
            | "workspacev2"
            | "focusedmon"
            | "focusedmonv2"
            | "activespecial"
            | "activespecialv2"
            | "fullscreen"
            | "changefloatingmode"
            | "pin"
            | "minimized"
            | "monitoradded"
            | "monitoraddedv2"
            | "monitorremoved"
            | "monitorremovedv2"
    )
}

pub fn spawn_event_listener() -> mpsc::Receiver<HyprlandEvent> {
    let (tx, rx) = mpsc::channel();

    thread::spawn(move || loop {
        let Some(socket_dir) = hyprland_socket_dir() else {
            thread::sleep(Duration::from_secs(1));
            continue;
        };

        let socket_path = socket_dir.join(".socket2.sock");
        let Ok(stream) = UnixStream::connect(&socket_path) else {
            thread::sleep(Duration::from_secs(1));
            continue;
        };

        let reader = BufReader::new(stream);
        for line in reader.lines() {
            let Ok(line) = line else {
                break;
            };
            if is_relevant_event(&line) && tx.send(HyprlandEvent::WindowsChanged).is_err() {
                return;
            }
        }

        thread::sleep(Duration::from_millis(250));
    });

    rx
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_hyprland_057_special_workspace_without_id() {
        let monitors_json = r#"[{
            "id": 0,
            "name": "eDP-1",
            "width": 1920,
            "height": 1080,
            "x": 0,
            "y": 0,
            "scale": 1,
            "disabled": false,
            "activeWorkspace": {"address": "2", "id": 2, "type": "normal", "name": "2"},
            "specialWorkspace": {"address": "", "type": "", "name": ""}
        }]"#;

        let clients_json = r#"[
            {
                "address": "0x56170a4ec9a0",
                "mapped": true,
                "hidden": false,
                "visible": true,
                "at": [973, 49],
                "size": [926, 1010],
                "workspace": {"address": "special:magic", "type": "special", "name": "special:magic"},
                "floating": false,
                "focusHistoryID": 5
            },
            {
                "address": "0x56170a63fe60",
                "mapped": true,
                "hidden": false,
                "visible": true,
                "at": [21, 49],
                "size": [1878, 1010],
                "workspace": {"address": "2", "id": 2, "type": "normal", "name": "2"},
                "floating": false,
                "focusHistoryID": 3
            },
            {
                "address": "0xhidden",
                "mapped": true,
                "hidden": true,
                "visible": false,
                "at": [21, 49],
                "size": [500, 500],
                "workspace": {"address": "2", "id": 2, "type": "normal", "name": "2"},
                "floating": true,
                "focusHistoryID": 0
            }
        ]"#;

        let workspaces_json = r#"[
            {"address": "special:magic", "type": "special", "name": "special:magic", "hasfullscreen": false},
            {"address": "2", "id": 2, "type": "normal", "name": "2", "hasfullscreen": true}
        ]"#;

        let monitors: Vec<HyprMonitor> = serde_json::from_str(monitors_json).unwrap();
        let clients: Vec<HyprClient> = serde_json::from_str(clients_json).unwrap();
        let workspaces: Vec<HyprWorkspace> = serde_json::from_str(workspaces_json).unwrap();

        let windows = filter_visible_windows(clients, &monitors, 0.0, 0.0);
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].address, "0x56170a63fe60");
        assert_eq!(windows[0].x, 21.0);
        assert_eq!(windows[0].y, 49.0);
        assert_eq!(windows[0].width, 1878.0);
        assert!(workspaces.iter().any(|w| w.hasfullscreen && w.id == Some(2)));
    }
}
