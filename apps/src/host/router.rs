//! Task router: follows the window manager's event log so every Android task lands in its own
//! Windows window, even when Android opens it somewhere else (notification taps, links into
//! other apps, share targets), and closes windows whose app exited.

use std::time::Duration;

use crate::adb::Adb;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WmEvent {
    /// (task, root task, display)
    TaskCreated { task: i32, root: i32, display: i32 },
    /// An activity was started (created, or re-delivered an intent) in `task`. These are the
    /// only events that reflect an intent to show something, so only they trigger routing.
    Activity { task: i32, package: String },
    ToFront { task: i32, display: i32 },
    Moved { task: i32, root: i32, display: i32 },
    Removed { task: i32, display: i32 },
}

fn fields(msg: &str) -> Vec<&str> {
    msg.trim().trim_start_matches('[').trim_end_matches(']').split(',').map(str::trim).collect()
}

/// Parses one `logcat -b events -v tag` line.
pub fn parse(line: &str) -> Option<WmEvent> {
    let rest = line.trim().strip_prefix("I/")?;
    let (tag, msg) = rest.split_once(':')?;
    let tag = tag.split('(').next()?.trim();
    let f = fields(msg);
    let n = |i: usize| f.get(i).and_then(|s| s.parse::<i32>().ok());
    Some(match tag {
        "wm_create_task" => WmEvent::TaskCreated { task: n(1)?, root: n(2)?, display: n(3)? },
        "wm_create_activity" | "wm_new_intent" => {
            let comp = f.get(3)?;
            WmEvent::Activity { task: n(2)?, package: comp.split('/').next()?.to_string() }
        }
        "wm_task_to_front" => WmEvent::ToFront { task: n(1)?, display: n(2)? },
        "wm_task_moved" => WmEvent::Moved { task: n(0)?, root: n(1)?, display: n(2)? },
        "wm_task_removed" => WmEvent::Removed { task: n(0)?, display: n(2)? },
        _ => return None,
    })
}

/// Parses `am stack list` into (task, root task, display, package) rows.
pub fn parse_stack_list(out: &str) -> Vec<(i32, i32, i32, String)> {
    let mut rows = Vec::new();
    let (mut root, mut display) = (-1, -1);
    for line in out.lines() {
        let l = line.trim();
        if let Some(r) = l.strip_prefix("RootTask id=") {
            root = r.split_whitespace().next().and_then(|s| s.parse().ok()).unwrap_or(-1);
            display = l
                .split_whitespace()
                .find_map(|t| t.strip_prefix("displayId="))
                .and_then(|s| s.parse().ok())
                .unwrap_or(-1);
        } else if let Some(t) = l.strip_prefix("taskId=") {
            let (id, rest) = t.split_once(':').unwrap_or((t, ""));
            let pkg = rest.split_whitespace().next().and_then(|c| c.split('/').next()).unwrap_or("");
            if let Ok(id) = id.trim().parse::<i32>() {
                if !pkg.is_empty() && pkg != "unknown" {
                    rows.push((id, root, display, pkg.to_string()));
                }
            }
        }
    }
    rows
}

/// Packages whose tasks are system chrome or transient dialogs; they stay where Android puts them.
pub fn is_system_overlay(pkg: &str) -> bool {
    matches!(
        pkg,
        "android"
            | "com.android.systemui"
            | "com.android.intentresolver"
            | "com.android.permissioncontroller"
            | "com.google.android.permissioncontroller"
            | "com.google.android.apps.nexuslauncher"
            | "com.android.launcher3"
            | "com.google.android.gms"
            | "com.android.emulator.multidisplay"
            | "com.android.settings.intelligence"
    )
}

/// Streams WM events forever (reconnects on error) and forwards them to `sink`.
pub async fn run(adb: Adb, sink: tokio::sync::mpsc::UnboundedSender<WmEvent>) {
    const CMD: &str = "shell,raw:logcat -b events -v tag -T 1 -s wm_create_task:I wm_create_activity:I wm_new_intent:I wm_task_to_front:I wm_task_moved:I wm_task_removed:I";
    loop {
        if !adb.is_alive() {
            return;
        }
        match adb.open(CMD).await {
            Ok(mut s) => {
                let mut buf = String::new();
                while let Some(chunk) = s.read().await {
                    buf.push_str(&String::from_utf8_lossy(&chunk));
                    while let Some(i) = buf.find('\n') {
                        let line: String = buf.drain(..=i).collect();
                        if let Some(ev) = parse(&line) {
                            if sink.send(ev).is_err() {
                                return;
                            }
                        }
                    }
                }
            }
            Err(e) => crate::warn!("router: {e:#}"),
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_wm_events() {
        assert_eq!(parse("I/wm_create_task: [0,13,13,2]"), Some(WmEvent::TaskCreated { task: 13, root: 13, display: 2 }));
        assert_eq!(
            parse("I/wm_create_activity: [0,134128264,13,com.google.android.deskclock/com.android.deskclock.DeskClock,NULL,NULL,NULL,268435456]"),
            Some(WmEvent::Activity { task: 13, package: "com.google.android.deskclock".into() })
        );
        assert_eq!(parse("I/wm_task_to_front: [0,12,2]"), Some(WmEvent::ToFront { task: 12, display: 2 }));
        assert_eq!(
            parse("I/wm_new_intent: [0,5814509,16,com.example/.Main,android.intent.action.VIEW,NULL,NULL,0]"),
            Some(WmEvent::Activity { task: 16, package: "com.example".into() })
        );
        assert_eq!(parse("I/wm_task_moved: [12,12,0,1,3]"), Some(WmEvent::Moved { task: 12, root: 12, display: 0 }));
        assert_eq!(
            parse("I/wm_task_removed: [13,13,2,removeChild, last child = ActivityRecord{x u0 a/b t-1 f}} in Task{y #13}]"),
            Some(WmEvent::Removed { task: 13, display: 2 })
        );
        assert_eq!(parse("I/wm_on_resume_called: [1,a.B,RESUME_ACTIVITY,13]"), None);
    }

    #[test]
    fn parses_stack_list() {
        let out = "RootTask id=12 bounds=[0,0][1280,800] displayId=2 userId=0\n configuration={...}\n  taskId=12: com.android.settings/com.android.settings.Settings bounds=[0,0][1280,800]\n\nRootTask id=2 bounds=[0,0][1080,1920] displayId=0 userId=0\n  taskId=3: unknown bounds=[0,0][1080,1920]";
        assert_eq!(parse_stack_list(out), vec![(12, 12, 2, "com.android.settings".to_string())]);
    }
}
