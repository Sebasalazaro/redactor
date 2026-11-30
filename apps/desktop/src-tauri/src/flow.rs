//! The hotkey flow (clipboard → redact → review → clipboard) and window
//! lifecycle.
//!
//! Windows are created on demand. With `unload_windows` on, closing one
//! destroys it, which ends its WebKit process and frees its memory.

use std::sync::Mutex;

use tauri::{AppHandle, Emitter, Manager, WebviewUrl, WebviewWindow, WebviewWindowBuilder};
use tauri_plugin_global_shortcut::{GlobalShortcutExt, Shortcut};

use crate::clipboard;
use crate::dto::ShortenedDto;
use crate::state::{AppState, LastRedaction};
use crate::vault::Pair;

pub const REVIEW: &str = "review";
pub const DASHBOARD: &str = "dashboard";

/// `redact_clipboard` for callers on the main thread, which a large clipboard
/// would otherwise freeze.
pub fn redact_clipboard_in_background(app: &AppHandle) {
    let app = app.clone();
    std::thread::spawn(move || redact_clipboard(&app));
}

/// Redacts the clipboard. In review mode the result waits in the popup;
/// otherwise it replaces the clipboard right away.
pub fn redact_clipboard(app: &AppHandle) {
    let state = app.state::<AppState>();
    let text = clipboard::read(app);
    let shortened = if state.settings().shorten_lists {
        redactor_core::shorten::shorten_lists(&text)
    } else {
        None
    };
    let redaction = state.redactor().redact(
        shortened
            .as_ref()
            .map_or(text.as_str(), |s| s.text.as_str()),
    );

    if state.settings().review {
        match shortened {
            Some(s) => {
                let info = ShortenedDto {
                    lists: s.lists,
                    removed: s.removed,
                };
                state.set_pending_shortened(redaction, text, info);
            }
            None => {
                drop(text);
                state.set_pending(Some(redaction));
            }
        }
        show(app, REVIEW);
        let _ = app.emit_to(REVIEW, "review-ready", ());
    } else {
        let engagement = state.settings().active_engagement;
        let last = LastRedaction::new(redaction.output.clone(), &redaction, engagement);
        let pairs = redaction
            .findings
            .iter()
            .map(|f| Pair {
                replacement: f.replacement.clone(),
                original: redaction.original(f).to_string(),
            })
            .collect();
        if clipboard::write(app, redaction.output).is_ok() {
            state.record(last);
            remember(app, pairs);
            let _ = app.emit_to(DASHBOARD, "overview-changed", ());
        }
    }
}

/// Copies the reviewed text and closes the popup. `pairs` are the values
/// that stayed masked (revealed ones are not included), for the vault.
pub fn finish_review(app: &AppHandle, text: String, pairs: Vec<Pair>) -> Result<(), String> {
    clipboard::write(app, text.clone())?;
    app.state::<AppState>().complete_review(&text);
    remember(app, pairs);
    close_review(app);
    let _ = app.emit_to(DASHBOARD, "overview-changed", ());
    Ok(())
}

/// Adds what was just copied to the active profile's vault, off the calling
/// thread: the first access may wait on a keychain prompt.
pub fn remember(app: &AppHandle, pairs: Vec<Pair>) {
    if pairs.is_empty() || !app.state::<AppState>().settings().remember {
        return;
    }
    let app = app.clone();
    std::thread::spawn(move || {
        let state = app.state::<AppState>();
        let profile = state.profile();
        if let Err(e) = state.vaults.remember(&state.store, &profile, &pairs) {
            crate::log::info(format_args!("cannot update the vault: {e}"));
        }
    });
}

/// Puts the real values back into the LLM answer on the clipboard.
pub fn restore_clipboard(app: &AppHandle) -> Result<(usize, usize), String> {
    let state = app.state::<AppState>();
    let text = clipboard::read(app);
    let restoration = state
        .vaults
        .restore(&state.store, &state.profile(), &text)?;
    clipboard::write(app, restoration.text())?;
    Ok((restoration.restored(), restoration.ambiguous()))
}

/// Closes the popup without copying. The clipboard still holds the
/// unredacted text unless `clear_clipboard_on_cancel` is on.
pub fn cancel_review(app: &AppHandle) {
    if app.state::<AppState>().settings().clear_clipboard_on_cancel {
        let _ = clipboard::write(app, String::new());
    }
    close_review(app);
}

fn close_review(app: &AppHandle) {
    let state = app.state::<AppState>();
    state.set_pending(None);
    if let Some(window) = app.get_webview_window(REVIEW) {
        if state.settings().unload_windows {
            let _ = window.destroy();
        } else {
            let _ = window.hide();
        }
    }
}

/// Asks the dashboard to save pending edits before it is destroyed. It calls
/// `close_window` when done; if it does not answer, it is closed anyway.
/// Quits for good: windows first, so their web view processes end with them.
pub fn quit(app: &AppHandle) {
    crate::log::info("quit");
    for window in app.webview_windows().into_values() {
        let _ = window.destroy();
    }
    app.exit(0);
}

pub fn request_dashboard_close(app: &AppHandle) {
    let _ = app.emit_to(DASHBOARD, "close-requested", ());
    let app = app.clone();
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(1500));
        if let Some(window) = app.get_webview_window(DASHBOARD) {
            let _ = window.destroy();
        }
    });
}

/// Shows a window, creating it if needed. This always happens on its own
/// thread: on Windows, creating a web view from the main thread (menu events,
/// synchronous commands) deadlocks the app, hotkey included.
pub fn show(app: &AppHandle, label: &str) {
    static BUILDING: Mutex<()> = Mutex::new(());

    let app = app.clone();
    let label = label.to_string();
    std::thread::spawn(move || {
        let _building = BUILDING.lock().unwrap_or_else(|p| p.into_inner());
        let window = match app.get_webview_window(&label) {
            Some(window) => Ok(window),
            None => build(&app, &label),
        };
        match window {
            Ok(window) => {
                crate::log::info(format_args!("showing {label}"));
                let _ = window.unminimize();
                let _ = window.show();
                let _ = window.set_focus();
            }
            Err(e) => crate::log::info(format_args!("cannot open {label}: {e}")),
        }
    });
}

fn build(app: &AppHandle, label: &str) -> tauri::Result<WebviewWindow> {
    let review = label == REVIEW;
    let page = if review {
        "review.html"
    } else {
        "dashboard.html"
    };
    let (wanted, min) = if review {
        ((880.0, 600.0), (560.0, 360.0))
    } else {
        ((1120.0, 760.0), (860.0, 560.0))
    };
    let builder = WebviewWindowBuilder::new(app, label, WebviewUrl::App(page.into()))
        .inner_size(wanted.0, wanted.1)
        .min_inner_size(min.0, min.1);
    let builder = if review {
        builder
            .title("redactor · Review")
            .always_on_top(true)
            .skip_taskbar(true)
    } else {
        builder.title("redactor")
    };
    let window = builder.center().visible(false).build()?;
    fit_to_screen(app, &window, wanted, min);
    Ok(window)
}

/// Sizes a new window to the usable area of the screen the pointer is on
/// (the taskbar left out) and centers it there. With display scaling, the
/// dashboard's 760 points can be taller than that area, which hid its bottom
/// behind the taskbar.
fn fit_to_screen(app: &AppHandle, window: &WebviewWindow, wanted: (f64, f64), min: (f64, f64)) {
    let monitor = app
        .cursor_position()
        .ok()
        .and_then(|p| app.monitor_from_point(p.x, p.y).ok().flatten())
        .or_else(|| app.primary_monitor().ok().flatten());
    let Some(monitor) = monitor else { return };
    let area = monitor.work_area();
    let scale = monitor.scale_factor();
    let available = (
        f64::from(area.size.width) / scale,
        f64::from(area.size.height) / scale - TITLE_BAR,
    );
    let (size, min) = fitted_size(available, wanted, min);
    let _ = window.set_min_size(Some(tauri::LogicalSize::new(min.0, min.1)));
    let _ = window.set_size(tauri::LogicalSize::new(size.0, size.1));
    let Ok(outer) = window.outer_size() else {
        return;
    };
    let x =
        area.position.x + (i64::from(area.size.width) - i64::from(outer.width)).max(0) as i32 / 2;
    let y =
        area.position.y + (i64::from(area.size.height) - i64::from(outer.height)).max(0) as i32 / 2;
    let _ = window.set_position(tauri::PhysicalPosition::new(x, y));
}

/// Room the title bar and borders take, in points.
const TITLE_BAR: f64 = 40.0;

/// The window's size and minimum size inside `available` points: the wanted
/// size when it fits with some margin, otherwise 90% of the width and 88% of
/// the height, never below the minimum unless the screen itself is smaller.
fn fitted_size(
    available: (f64, f64),
    wanted: (f64, f64),
    min: (f64, f64),
) -> ((f64, f64), (f64, f64)) {
    let width = wanted.0.min(available.0 * 0.9);
    let height = wanted.1.min(available.1 * 0.88);
    let min = (min.0.min(available.0), min.1.min(available.1));
    ((width.max(min.0).floor(), height.max(min.1).floor()), min)
}

/// Replaces the registered shortcut. The old one is kept if the new one is
/// invalid or already taken by another app.
pub fn register_hotkey(
    app: &AppHandle,
    previous: Option<&str>,
    hotkey: &str,
) -> Result<(), String> {
    let shortcut: Shortcut = hotkey
        .parse()
        .map_err(|e| format!("invalid shortcut {hotkey:?}: {e}"))?;
    let shortcuts = app.global_shortcut();
    if let Some(previous) = previous.and_then(|p| p.parse::<Shortcut>().ok()) {
        if previous == shortcut {
            return Ok(());
        }
        let _ = shortcuts.unregister(previous);
    }
    shortcuts.register(shortcut).map_err(|e| {
        if let Some(previous) = previous.and_then(|p| p.parse::<Shortcut>().ok()) {
            let _ = shortcuts.register(previous);
        }
        if e.to_string().contains("already registered") {
            format!(
                "{} is taken by another app, so the hotkey will not work. Choose another one in Settings.",
                pretty_hotkey(hotkey)
            )
        } else {
            format!("cannot register {hotkey:?}: {e}")
        }
    })
}

/// `CommandOrControl+Alt+R` → `⌥⌘R` on macOS, `Ctrl+Alt+R` elsewhere.
pub fn pretty_hotkey(hotkey: &str) -> String {
    let parts: Vec<&str> = hotkey.split('+').collect();
    if cfg!(target_os = "macos") {
        let mut mods = String::new();
        let mut key = "";
        for (symbol, names) in [
            ("⌃", &["control", "ctrl"][..]),
            ("⌥", &["alt", "option"][..]),
            ("⇧", &["shift"][..]),
            (
                "⌘",
                &[
                    "commandorcontrol",
                    "cmdorctrl",
                    "command",
                    "cmd",
                    "super",
                    "meta",
                ][..],
            ),
        ] {
            if parts
                .iter()
                .any(|p| names.contains(&p.to_ascii_lowercase().as_str()))
            {
                mods.push_str(symbol);
            }
        }
        if let Some(last) = parts.last() {
            key = last;
        }
        format!("{mods}{}", key.trim_start_matches("Key").to_uppercase())
    } else {
        hotkey
            .replace("CommandOrControl", "Ctrl")
            .replace("CmdOrCtrl", "Ctrl")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_fit_the_usable_screen() {
        let dashboard = ((1120.0, 760.0), (860.0, 560.0));
        // 1920x1200 at 150%: 1280x800 points, minus the taskbar and title bar.
        let ((w, h), _) = fitted_size((1280.0, 728.0), dashboard.0, dashboard.1);
        assert_eq!((w, h), (1120.0, 640.0));
        // A large screen keeps the wanted size.
        assert_eq!(
            fitted_size((2560.0, 1360.0), dashboard.0, dashboard.1).0,
            (1120.0, 760.0)
        );
        // A tiny screen lowers the minimum instead of overflowing.
        let ((w, h), min) = fitted_size((800.0, 500.0), dashboard.0, dashboard.1);
        assert!(
            w <= 800.0 && h <= 500.0 && min.1 <= 500.0,
            "{w}x{h} {min:?}"
        );
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn pretty_prints_hotkeys() {
        assert_eq!(pretty_hotkey("CommandOrControl+Alt+R"), "⌥⌘R");
        assert_eq!(pretty_hotkey("Shift+Control+KeyK"), "⌃⇧K");
    }

    #[test]
    #[cfg(not(target_os = "macos"))]
    fn pretty_prints_hotkeys() {
        assert_eq!(pretty_hotkey("CommandOrControl+Alt+R"), "Ctrl+Alt+R");
        assert_eq!(pretty_hotkey("CmdOrCtrl+Shift+K"), "Ctrl+Shift+K");
    }
}
