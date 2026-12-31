use std::sync::Mutex;

use tauri::menu::{CheckMenuItem, IsMenuItem, Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, Wry};

use crate::state::TrayStyle;
use crate::usage::UsageSnapshot;

/// Dev/screenshot aid: a mock snapshot pushed from the frontend (see
/// `set_tray_override`). While set, it overrides the live poll result so the
/// tray matches the previewed widget. Always `None` in release.
pub struct DevOverride(pub Mutex<Option<UsageSnapshot>>);

/// Preferences live in the settings window; the tray keeps only the status
/// line and the actions that make sense without opening anything.
pub struct TrayHandles {
    pub tray: TrayIcon,
    pub status_item: MenuItem<Wry>,
    /// "Check for updates…" until a check finds a release, then "Update to X…"
    /// (relabelled by update.rs).
    pub update_item: MenuItem<Wry>,
    /// "Hide the update dot": in the menu only while a dot is showing
    /// (see `set_dismiss_offered`).
    dismiss_item: MenuItem<Wry>,
    menu: Menu<Wry>,
}

pub fn create(app: &AppHandle) -> tauri::Result<()> {
    let status_item = MenuItem::with_id(app, "status", "Starting…", false, None::<&str>)?;
    let show_hide = MenuItem::with_id(app, "show_hide", "Show / Hide widget", true, None::<&str>)?;
    let settings = MenuItem::with_id(app, "settings", "Settings…", true, None::<&str>)?;
    let refresh = MenuItem::with_id(app, "refresh", "Refresh now", true, None::<&str>)?;
    let update_item = MenuItem::with_id(app, "update", "Check for updates…", true, None::<&str>)?;
    let dismiss_item = MenuItem::with_id(
        app,
        "dismiss_update",
        "Hide the update dot",
        true,
        None::<&str>,
    )?;
    let quit = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
    // Disabled: the version is information, not an action.
    let version = MenuItem::new(
        app,
        format!("Tokometer {}", app.package_info().version),
        false,
        None::<&str>,
    )?;
    // Dev/screenshot aid: hide the dev badge for clean captures. Debug builds
    // only — release builds never draw the badge (see main.ts).
    let hide_devbar = if cfg!(debug_assertions) {
        Some(CheckMenuItem::with_id(
            app,
            "hide_devbar",
            "Hide dev bar",
            true,
            false,
            None::<&str>,
        )?)
    } else {
        None
    };
    let sep_top = PredefinedMenuItem::separator(app)?;
    let sep_bottom = PredefinedMenuItem::separator(app)?;
    let mut items: Vec<&dyn IsMenuItem<Wry>> =
        vec![&status_item, &refresh, &sep_top, &show_hide, &settings];
    if let Some(item) = &hide_devbar {
        items.push(item);
    }
    items.extend([
        &sep_bottom as &dyn IsMenuItem<Wry>,
        &update_item,
        &version,
        &quit,
    ]);
    let menu = Menu::with_items(app, &items)?;

    let tray = TrayIconBuilder::with_id("main")
        .icon(crate::trayicon::unknown())
        .icon_as_template(true)
        .tooltip("Tokometer — starting…")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event({
            let hide_devbar = hide_devbar.clone();
            move |app, event| match event.id().as_ref() {
                "show_hide" => toggle_visibility(app),
                "settings" => crate::commands::show_settings(app),
                "hide_devbar" => {
                    // CheckMenuItem toggles itself before the event fires; read it back.
                    if let Some(item) = &hide_devbar {
                        let _ = app.emit("devbar://hidden", item.is_checked().unwrap_or(false));
                    }
                }
                "refresh" => app.state::<crate::poller::RefreshSignal>().0.notify_one(),
                "update" => crate::update::activate(app),
                "dismiss_update" => crate::update::dismiss(app),
                "quit" => {
                    crate::state::save(app);
                    app.exit(0);
                }
                _ => {}
            }
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                toggle_visibility(tray.app_handle());
            }
        })
        .build(app)?;

    app.manage(TrayHandles {
        tray,
        status_item,
        update_item,
        dismiss_item,
        menu,
    });
    Ok(())
}

/// Put "Hide the update dot" under the update item while a dot is showing,
/// and take it out again once there is nothing to hide.
pub fn set_dismiss_offered(app: &AppHandle, offered: bool) {
    let Some(h) = app.try_state::<TrayHandles>() else {
        return;
    };
    let present = h.menu.get(h.dismiss_item.id()).is_some();
    if offered && !present {
        let after_update = h
            .menu
            .items()
            .ok()
            .and_then(|items| items.iter().position(|i| i.id() == h.update_item.id()))
            .map(|pos| pos + 1);
        if let Some(pos) = after_update {
            let _ = h.menu.insert(&h.dismiss_item, pos);
        }
    } else if !offered && present {
        let _ = h.menu.remove(&h.dismiss_item);
    }
}

pub fn toggle_visibility(app: &AppHandle) {
    let Some(win) = app.get_webview_window("main") else {
        return;
    };
    if win.is_visible().unwrap_or(false) {
        let _ = win.hide();
    } else {
        let _ = win.show();
        let _ = win.set_focus();
    }
    emit_state(app);
}

/// Broadcast the full preference set — the widget and the settings window
/// both re-render from this one event.
pub fn emit_state(app: &AppHandle) {
    let visible = app
        .get_webview_window("main")
        .and_then(|w| w.is_visible().ok())
        .unwrap_or(false);
    let state = app.state::<crate::state::AppState>();
    let payload = {
        let s = state.0.lock().unwrap();
        serde_json::json!({
            "controlsSide": s.controls_side,
            "providersSide": s.providers_side,
            "geometry": s.geometry(),
            "provider": s.provider,
        "availableProviders": s.available_providers,
            "pin": s.pin,
            "layout": s.layout,
            "size": s.size,
            "customScale": s.custom_scale,
            "mascot": s.mascot,
            "trayStyle": s.tray_style,
            "theme": s.theme,
            "workDays": s.work_days,
            "probeFallback": s.probe_fallback,
            "backgroundChecks": s.background_checks,
            "backgroundSkipped": s.background_skipped,
            "hiddenLimits": s.hidden_limits,
            "beta": s.beta,
            "visible": visible,
        })
    };
    let _ = app.emit("state://change", payload);
}

/// Re-render the tray from what it last showed: the dev override, else the
/// last poll. For changes that alter the icon without a new poll (tray style,
/// the update badge).
pub fn refresh(app: &AppHandle) {
    let snapshot = app
        .state::<DevOverride>()
        .0
        .lock()
        .unwrap()
        .clone()
        .or_else(|| {
            app.state::<crate::state::AppState>()
                .0
                .lock()
                .unwrap()
                .last_usage
                .clone()
        });
    let snapshot = snapshot.unwrap_or_else(|| {
        let provider = app
            .state::<crate::state::AppState>()
            .0
            .lock()
            .unwrap()
            .provider;
        let mut s = UsageSnapshot::error(format!("Loading {} usage…", provider.label()));
        s.provider = provider;
        s
    });
    update(app, &snapshot);
}

/// Reflect the latest poll result in the tray: the 5h percentage (or a flat
/// gauge glyph when unknown), tooltip, and status line.
pub fn update(app: &AppHandle, snapshot: &UsageSnapshot) {
    let Some(handles) = app.try_state::<TrayHandles>() else {
        return;
    };

    // A dev override, when set, stands in for the live snapshot (see DevOverride).
    let preview = app
        .try_state::<DevOverride>()
        .and_then(|o| o.0.lock().unwrap().clone());
    let snapshot = preview.as_ref().unwrap_or(snapshot);

    let style = app
        .state::<crate::state::AppState>()
        .0
        .lock()
        .unwrap()
        .tray_style;
    // `template` tints the icon to the macOS menubar (light/dark) — right for the
    // monochrome text and unknown glyphs, but it would strip the ring's colour.
    let (icon, template, line) = if snapshot.status == "ok" {
        // Every window, hidden ones included: the tray is the at-a-glance summary.
        let line = if snapshot.windows.is_empty() {
            "--".to_string()
        } else {
            snapshot
                .windows
                .iter()
                .map(|w| format!("{} {:.0}%", w.label, w.utilization))
                .collect::<Vec<_>>()
                .join(" • ")
        };
        let five = snapshot
            .windows
            .iter()
            .find(|w| w.id == crate::usage::ID_SESSION)
            .map(|w| w.utilization);
        let (icon, template) = match (five, style) {
            (Some(p), TrayStyle::Ring) => (crate::trayicon::gauge(p), false),
            (Some(p), TrayStyle::Text) => (crate::trayicon::text("5h", p), true),
            (None, _) => (crate::trayicon::unknown(), true),
        };
        (icon, template, line)
    } else {
        let err = snapshot.error.clone().unwrap_or_else(|| "error".into());
        (crate::trayicon::unknown(), true, err)
    };

    let icon = if crate::update::badge_wanted(app) {
        crate::trayicon::badge(icon)
    } else {
        icon
    };
    // Re-assert the template flag each time: plain set_icon would clear it.
    let _ = handles.tray.set_icon_with_as_template(Some(icon), template);
    let _ = handles.tray.set_tooltip(Some(format!(
        "Tokometer — {} — {line}",
        snapshot.provider.label()
    )));
    let _ = handles.status_item.set_text(&line);
}
