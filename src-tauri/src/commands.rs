use serde_json::json;
use tauri::{AppHandle, Manager, State};
use tauri_plugin_autostart::ManagerExt;

use crate::history::{HistoryLog, RawSample, Sample};
use crate::poller::RefreshSignal;
use crate::state::{AppState, BetaFeatures, Layout, Mascot, Provider, Size, Theme, TrayStyle};

#[tauri::command]
pub fn get_state(state: State<'_, AppState>) -> serde_json::Value {
    let s = state.0.lock().unwrap();
    json!({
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
        "lastUsage": s.last_usage,
    })
}

#[tauri::command]
pub fn refresh_now(signal: State<'_, RefreshSignal>) {
    signal.0.notify_one();
}

#[tauri::command]
pub fn set_provider(app: AppHandle, provider: Provider) {
    let changed = {
        let state = app.state::<AppState>();
        let mut s = state.0.lock().unwrap();
        s.available_providers.allows(provider) && s.switch_provider(provider)
    };
    if !changed {
        return;
    }
    crate::state::save(&app);
    crate::tray::emit_state(&app);
    crate::tray::refresh(&app);
    app.state::<RefreshSignal>().0.notify_one();
}

#[tauri::command]
pub fn set_pin(app: AppHandle, pinned: bool) {
    apply_pin(&app, pinned);
}

#[tauri::command]
pub fn set_mascot(app: AppHandle, mascot: String) {
    if let Some(mascot) = Mascot::from_id(&mascot) {
        apply_mascot(&app, mascot);
    }
}

#[tauri::command]
pub fn set_layout(app: AppHandle, layout: String) {
    if let Some(layout) = Layout::from_id(&layout) {
        apply_layout(&app, layout);
    }
}

#[tauri::command]
pub fn set_size(app: AppHandle, size: String) {
    if let Some(size) = Size::from_id(&size) {
        apply_size(&app, size);
    }
}

#[tauri::command]
pub fn set_tray_style(app: AppHandle, style: String) {
    if let Some(style) = TrayStyle::from_id(&style) {
        apply_tray_style(&app, style);
    }
}

#[tauri::command]
pub fn set_control_sides(
    app: AppHandle,
    controls: crate::chrome::Side,
    providers: crate::chrome::Side,
) {
    let (layout, scale) = {
        let state = app.state::<AppState>();
        let mut s = state.0.lock().unwrap();
        s.controls_side = controls;
        s.providers_side = providers;
        (s.layout, s.effective_scale())
    };
    resize_main(&app, layout, scale);
    crate::state::save(&app);
    crate::tray::emit_state(&app);
}

#[tauri::command]
pub fn set_theme(app: AppHandle, theme: String) {
    let Some(theme) = Theme::from_id(&theme) else {
        return;
    };
    app.state::<AppState>().0.lock().unwrap().theme = theme;
    if let Some(win) = app.get_webview_window("settings") {
        let _ = win.set_theme(Some(theme.window_theme()));
        let _ = win.set_background_color(Some(theme.background_color()));
    }
    crate::state::save(&app);
    crate::tray::emit_state(&app);
}

#[tauri::command]
pub fn set_work_days(app: AppHandle, days: Vec<bool>) {
    let Ok(days) = <[bool; 7]>::try_from(days) else {
        return;
    };
    app.state::<AppState>().0.lock().unwrap().work_days = days;
    crate::state::save(&app);
    crate::tray::emit_state(&app);
}

#[tauri::command]
pub fn set_hidden_limits(app: AppHandle, ids: Vec<String>) {
    app.state::<AppState>().0.lock().unwrap().hidden_limits = ids;
    crate::state::save(&app);
    crate::tray::emit_state(&app);
}

#[tauri::command]
pub fn set_probe_fallback(app: AppHandle, enabled: bool) {
    app.state::<AppState>().0.lock().unwrap().probe_fallback = enabled;
    crate::state::save(&app);
    crate::tray::emit_state(&app);
}

#[tauri::command]
pub fn set_background_checks(app: AppHandle, enabled: bool, skipped: Vec<Provider>) {
    {
        let state = app.state::<AppState>();
        let mut s = state.0.lock().unwrap();
        s.background_checks = enabled;
        s.background_skipped = skipped;
    }
    crate::state::save(&app);
    crate::tray::emit_state(&app);
}

#[tauri::command]
pub fn set_beta(app: AppHandle, beta: BetaFeatures) {
    app.state::<AppState>().0.lock().unwrap().beta = beta;
    crate::state::save(&app);
    crate::tray::emit_state(&app);
}

#[tauri::command]
pub fn toggle_visibility(app: AppHandle) {
    crate::tray::toggle_visibility(&app);
}

#[tauri::command]
pub fn open_settings(app: AppHandle) {
    show_settings(&app);
}

#[tauri::command]
pub fn get_history(log: State<'_, HistoryLog>, scope: Option<String>) -> Vec<Sample> {
    let scope = scope.unwrap_or_else(crate::usage::default_scope);
    log.0
        .lock()
        .unwrap()
        .iter()
        .filter(|s| s.scope == scope)
        .cloned()
        .collect()
}

/// One-time migration of the pre-backend localStorage history (see
/// `history::import` for the merge rules). Takes raw samples, so a payload
/// written in the old fixed-window shape still imports.
#[tauri::command]
pub fn import_history(app: AppHandle, samples: Vec<RawSample>) {
    let samples: Vec<Sample> = samples.into_iter().map(RawSample::normalize).collect();
    {
        let log = app.state::<HistoryLog>();
        let mut log = log.0.lock().unwrap();
        crate::history::import(&mut log, samples, crate::usage::now_ms());
    }
    crate::history::save(&app);
}

/// Dev/screenshot aid: mirror a mock snapshot in the tray (or clear it with
/// `None`). The override wins over live polls until cleared, so the tray tracks
/// the previewed widget. Release builds never invoke this (the mock UI is
/// dev-only), so the override stays `None`.
#[tauri::command]
pub fn set_tray_override(app: AppHandle, snapshot: Option<crate::usage::UsageSnapshot>) {
    *app.state::<crate::tray::DevOverride>().0.lock().unwrap() = snapshot;
    crate::tray::refresh(&app);
}

#[tauri::command]
pub fn get_update_phase(app: AppHandle) -> crate::update::UpdatePhase {
    crate::update::phase(&app)
}

#[tauri::command]
pub fn check_for_updates(app: AppHandle) {
    crate::update::spawn_check(app);
}

#[tauri::command]
pub fn install_update(app: AppHandle) {
    crate::update::spawn_install(app);
}

/// Hide the update-available dots for the offered release; the release stays
/// installable from the tray item and settings.
#[tauri::command]
pub fn dismiss_update(app: AppHandle) {
    crate::update::dismiss(&app);
}

/// Dev/screenshot aid: offer a mock release (or withdraw it) so the update
/// UI can be previewed. No-op in release builds.
#[tauri::command]
pub fn set_update_override(app: AppHandle, available: bool) {
    crate::update::set_override(&app, available);
}

#[tauri::command]
pub fn get_autostart(app: AppHandle) -> bool {
    app.autolaunch().is_enabled().unwrap_or(false)
}

#[tauri::command]
pub fn set_autostart(app: AppHandle, enabled: bool) -> bool {
    let autolaunch = app.autolaunch();
    let _ = if enabled {
        autolaunch.enable()
    } else {
        autolaunch.disable()
    };
    autolaunch.is_enabled().unwrap_or(false)
}

/// Show the settings window, creating it on first use. Also the tray's
/// "Settings…" entry point.
pub fn show_settings(app: &AppHandle) {
    if let Some(win) = app.get_webview_window("settings") {
        let _ = win.show();
        let _ = win.set_focus();
        return;
    }
    // Build from a worker task, never the caller's thread: commands and tray
    // menu events run on the main thread, and creating a WebView2 there
    // deadlocks Windows (wry#583) because creation needs the event loop the
    // caller is blocking. From a worker, tauri dispatches creation through
    // the event loop safely on every platform.
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let theme = app.state::<AppState>().0.lock().unwrap().theme;
        let _ = tauri::WebviewWindowBuilder::new(
            &app,
            "settings",
            tauri::WebviewUrl::App("settings.html".into()),
        )
        .title("Tokometer Settings")
        .inner_size(420.0, 620.0)
        .resizable(false)
        .maximizable(false)
        .minimizable(false)
        // Born hidden, with the theme underneath: the page shows itself once its
        // first render has landed (settings.ts), but the webview can still
        // surface before its first paint — a native background in the page's
        // colour keeps that moment invisible instead of a white flash.
        .visible(false)
        .theme(Some(theme.window_theme()))
        .background_color(theme.background_color())
        .build();
    });
}

pub(crate) fn resize_main(app: &AppHandle, layout: Layout, scale: f64) -> crate::chrome::Geometry {
    let geometry = {
        let state = app.state::<AppState>();
        let s = state.0.lock().unwrap();
        crate::chrome::Geometry::with_providers(layout, scale, s.controls_side, s.providers_side, s.available_providers.both())
    };
    if let Some(win) = app.get_webview_window("main") {
        let _ = win.set_size(tauri::LogicalSize::new(geometry.width, geometry.height));
    }
    geometry
}

/// Single mutation path for "pin on top" — used by the UI command and settings.
pub fn apply_pin(app: &AppHandle, pinned: bool) {
    if let Some(win) = app.get_webview_window("main") {
        let _ = win.set_always_on_top(pinned);
    }
    app.state::<AppState>().0.lock().unwrap().pin = pinned;
    crate::state::save(app);
    crate::tray::emit_state(app);
}

/// Single mutation path for the widget layout — resizes the window and persists.
pub fn apply_layout(app: &AppHandle, layout: Layout) {
    let scale = {
        let state = app.state::<AppState>();
        let mut s = state.0.lock().unwrap();
        s.layout = layout;
        s.effective_scale()
    };
    resize_main(app, layout, scale);
    crate::state::save(app);
    crate::tray::emit_state(app);
}

/// Single mutation path for a size preset — clears any free-resize scale,
/// resizes the window for the current layout, and persists.
pub fn apply_size(app: &AppHandle, size: Size) {
    let (layout, scale) = {
        let state = app.state::<AppState>();
        let mut s = state.0.lock().unwrap();
        s.size = size;
        s.custom_scale = None;
        (s.layout, s.effective_scale())
    };
    resize_main(app, layout, scale);
    crate::state::save(app);
    crate::tray::emit_state(app);
}

/// Single mutation path for the mascot — persists; the splash swaps artwork
/// on the state change event.
pub fn apply_mascot(app: &AppHandle, mascot: Mascot) {
    app.state::<AppState>().0.lock().unwrap().mascot = mascot;
    crate::state::save(app);
    crate::tray::emit_state(app);
}

/// Single mutation path for the tray icon style — persists and re-renders the
/// icon from the last poll result.
pub fn apply_tray_style(app: &AppHandle, style: TrayStyle) {
    app.state::<AppState>().0.lock().unwrap().tray_style = style;
    crate::state::save(app);
    crate::tray::emit_state(app);
    crate::tray::refresh(app);
}

/// One step of the corner-grip drag (see main.ts): size the window for the
/// requested logical width with the height locked to the layout's aspect
/// ratio, so no drag can distort the widget. `commit` (the drag ending)
/// persists the resulting free-resize scale.
#[tauri::command]
pub fn resize_widget(app: AppHandle, width: f64, commit: bool) -> Option<crate::chrome::Geometry> {
    if !width.is_finite() {
        return None;
    }
    let layout = app.state::<AppState>().0.lock().unwrap().layout;
    let scale = layout.scale_for_width(width);
    let geometry = resize_main(&app, layout, scale);
    if commit {
        app.state::<AppState>().0.lock().unwrap().custom_scale = Some(scale);
        crate::state::save(&app);
        crate::tray::emit_state(&app);
    }
    Some(geometry)
}
