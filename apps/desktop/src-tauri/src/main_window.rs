use crate::update_check::{UpdateState, Updates};
use std::sync::Mutex;
use tauri::{
    ipc::Channel, AppHandle, Manager, RunEvent, WebviewWindow, WebviewWindowBuilder, WindowEvent,
};
use tauri_plugin_log::log::error;

#[derive(Default, PartialEq, Debug)]
enum Phase {
    #[default]
    Starting,
    Absent,
    Loading,
    Ready,
    Confirming,
    Destroying,
    Exiting,
}

pub(crate) type Controller = Mutex<Lifecycle>;

#[derive(Default)]
pub(crate) struct Lifecycle {
    phase: Phase,
    generation: u32,
    request: u32,
    pending: bool,
    tab: Option<&'static str>,
    channel: Option<Channel<Action>>,
    last_closed: bool,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum Action {
    Navigate(&'static str),
    Close(u32),
    Update(UpdateState),
}

enum Open {
    Create(u32),
    Focus(Option<&'static str>),
}

impl Lifecycle {
    fn start(&mut self, autostart: bool) -> Option<Open> {
        if self.phase != Phase::Starting {
            return None;
        }
        self.phase = Phase::Absent;
        self.pending |= !autostart;
        self.take_pending()
    }

    /// 合并加载、确认或销毁期间的打开请求，普通聚焦不覆盖菜单目标。
    fn queue(&mut self, tab: Option<&'static str>) -> Option<Open> {
        if self.phase == Phase::Exiting {
            return None;
        }
        self.pending = true;
        self.tab = tab.or(self.tab);
        self.take_pending()
    }

    /// 构建之前占用唯一的 main 标签，锁外执行窗口操作。
    fn take_pending(&mut self) -> Option<Open> {
        if !self.pending {
            return None;
        }
        match self.phase {
            Phase::Absent => {
                self.generation += 1;
                self.phase = Phase::Loading;
                Some(Open::Create(self.generation))
            }
            Phase::Ready => {
                self.pending = false;
                Some(Open::Focus(self.tab.take()))
            }
            _ => None,
        }
    }

    /// 仅释放本次失败的创建请求。
    fn failed(&mut self, generation: u32) {
        if self.generation == generation && self.phase == Phase::Loading {
            self.phase = Phase::Absent;
            self.pending = false;
            self.tab = None;
        }
    }

    /// 同一时刻只允许一次关闭确认。
    fn request_close(&mut self) -> Option<u32> {
        if self.phase != Phase::Ready {
            return None;
        }
        self.phase = Phase::Confirming;
        self.request += 1;
        Some(self.request)
    }

    /// 校验窗口代次与确认编号，忽略过期回调。
    fn resolve(&mut self, generation: u32, request: u32, close: bool) -> Result<(), &'static str> {
        if self.phase != Phase::Confirming
            || generation != self.generation
            || request != self.request
        {
            return Err("stale close request");
        }
        self.phase = if close {
            Phase::Destroying
        } else {
            Phase::Ready
        };
        Ok(())
    }

    /// 仅保留关闭最后一个主窗口引发的隐式退出。
    fn keep_running(&mut self, code: Option<i32>) -> bool {
        self.phase != Phase::Exiting && code.is_none() && std::mem::take(&mut self.last_closed)
    }
}

/// 后台就绪后显示主窗口，开机自启时只响应已排队的打开请求。
pub(crate) fn started(app: &AppHandle, autostart: bool) {
    let action = app.state::<Controller>().lock().unwrap().start(autostart);
    perform(app, action);
}

/// 显式退出和重启禁止再创建窗口。
pub(crate) fn exiting(app: &AppHandle) {
    app.state::<Controller>().lock().unwrap().phase = Phase::Exiting;
}

/// 托盘与系统唤起共用的打开入口。
pub(crate) fn open(app: &AppHandle, tab: Option<&'static str>) {
    let action = app.state::<Controller>().lock().unwrap().queue(tab);
    perform(app, action);
}

/// 就绪、取消或销毁后处理排队的请求。
fn flush(app: &AppHandle) {
    let action = app.state::<Controller>().lock().unwrap().take_pending();
    perform(app, action);
}

/// 避免在 Windows 事件回调中同步构建 WebView。
fn perform(app: &AppHandle, action: Option<Open>) {
    match action {
        Some(Open::Create(generation)) => {
            let app = app.clone();
            tauri::async_runtime::spawn_blocking(move || {
                {
                    let state = app.state::<Controller>();
                    let state = state.lock().unwrap();
                    if state.phase != Phase::Loading || state.generation != generation {
                        return;
                    }
                }
                if let Err(err) = build(&app, generation) {
                    app.state::<Controller>().lock().unwrap().failed(generation);
                    error!("cannot create main window: {err}");
                }
            });
        }
        Some(Open::Focus(tab)) => {
            if let Some(window) = app.get_webview_window("main") {
                if let Some(tab) = tab {
                    let channel = app.state::<Controller>().lock().unwrap().channel.clone();
                    if let Some(Err(err)) = channel.map(|c| c.send(Action::Navigate(tab))) {
                        error!("cannot navigate main window: {err}");
                    }
                }
                #[cfg(target_os = "macos")]
                let _ = app.set_dock_visibility(true);
                if let Err(err) = window.unminimize() {
                    error!("cannot restore main window: {err}");
                }
                if let Err(err) = window.show().and_then(|_| window.set_focus()) {
                    error!("cannot focus main window: {err}");
                }
            }
        }
        None => {}
    }
}

/// 复用配置中的尺寸和隐藏属性，页面应用偏好后再显示。
fn build(app: &AppHandle, generation: u32) -> Result<(), Box<dyn std::error::Error>> {
    let config = app
        .config()
        .app
        .windows
        .iter()
        .find(|w| w.label == "main")
        .ok_or("missing main config")?;
    let port = app
        .state::<print_bridge_runtime::AgentHandle>()
        .listen_addr()
        .port();
    let os = sysinfo::System::long_os_version().unwrap_or_else(|_| std::env::consts::OS.to_owned());
    let webview = tauri::webview_version().ok().map(|version| {
        let engine = match std::env::consts::OS {
            "windows" => "WebView2",
            "macos" => "WebKit",
            "linux" => "WebKitGTK",
            _ => "WebView",
        };
        format!("{engine} {version}")
    });
    WebviewWindowBuilder::from_config(app, config)?
        .initialization_script(format!(
            "window.__PB_GENERATION__={generation};window.__PB_PORT__={port};\
             window.__PB_WEBVIEW__={};window.__PB_OS__={}",
            serde_json::json!(webview),
            serde_json::json!(os)
        ))
        .build()?;
    Ok(())
}

/// 已打开的窗口直接接收新状态，重建窗口时由 main_ready 读取最新状态。
pub(crate) fn set_update(app: &AppHandle, update: UpdateState) {
    let channel = app.state::<Controller>().lock().unwrap().channel.clone();
    if let Some(channel) = channel {
        if let Err(err) = channel.send(Action::Update(update)) {
            error!("cannot refresh main window update: {err}");
        }
    }
}

/// 仅接受当前主页面建立的单向事件通道。
#[tauri::command]
pub(crate) async fn main_ready(
    window: WebviewWindow,
    generation: u32,
    channel: Channel<Action>,
) -> Result<(), &'static str> {
    let controller = window.state::<Controller>();
    let previous = {
        let mut state = controller.lock().unwrap();
        if window.label() != "main"
            || generation != state.generation
            || !matches!(
                state.phase,
                Phase::Loading | Phase::Ready | Phase::Confirming
            )
        {
            return Err("unexpected main window");
        }
        let update = window.state::<Updates>().current();
        if !matches!(update, UpdateState::Idle) {
            if let Err(err) = channel.send(Action::Update(update)) {
                error!("cannot restore main window update: {err}");
            }
        }
        state.phase = Phase::Ready;
        state.channel.replace(channel)
    };
    drop(previous);
    flush(window.app_handle());
    Ok(())
}

/// 关闭决定只适用于发起请求的主窗口；destroy 不再触发 CloseRequested。
#[tauri::command]
pub(crate) async fn resolve_main_close(
    window: WebviewWindow,
    generation: u32,
    request: u32,
    close: bool,
) -> Result<(), &'static str> {
    if window.label() != "main" {
        return Err("unexpected window");
    }
    let controller = window.state::<Controller>();
    controller
        .lock()
        .unwrap()
        .resolve(generation, request, close)?;
    if close {
        if let Err(err) = window.destroy() {
            error!("cannot destroy main window: {err}");
            let mut state = controller.lock().unwrap();
            if state.generation == generation && state.phase == Phase::Destroying {
                state.phase = Phase::Ready;
            }
            drop(state);
            flush(window.app_handle());
            return Err("cannot destroy main window");
        }
    } else {
        flush(window.app_handle());
    }
    Ok(())
}

/// RunEvent::Destroyed 到达时 Tauri 已从管理器注销旧窗口和 WebView。
pub(crate) fn handle_event(app: &AppHandle, event: &RunEvent) {
    let controller = app.state::<Controller>();
    match event {
        RunEvent::WindowEvent {
            label,
            event: WindowEvent::CloseRequested { api, .. },
            ..
        } if label == "main" => {
            let mut state = controller.lock().unwrap();
            if state.phase == Phase::Exiting {
                return;
            }
            api.prevent_close();
            if let Some(request) = state.request_close() {
                let channel = state.channel.clone().unwrap();
                let generation = state.generation;
                drop(state);
                if let Err(err) = channel.send(Action::Close(request)) {
                    error!("cannot request main close: {err}");
                    let _ = controller
                        .lock()
                        .unwrap()
                        .resolve(generation, request, false);
                    flush(app);
                }
            }
        }
        RunEvent::WindowEvent {
            label,
            event: WindowEvent::Destroyed,
            ..
        } if label == "main" => {
            let last = app.webview_windows().is_empty();
            let mut state = controller.lock().unwrap();
            if state.phase == Phase::Exiting {
                return;
            }
            state.last_closed = last;
            state.phase = Phase::Absent;
            let channel = state.channel.take();
            drop(state);
            drop(channel);
            #[cfg(target_os = "macos")]
            let _ = app.set_dock_visibility(false);
            flush(app);
        }
        RunEvent::ExitRequested { code, api, .. } => {
            if controller.lock().unwrap().keep_running(*code) {
                api.prevent_exit();
            } else {
                exiting(app);
            }
        }
        // Tauri 在 Exit 回调返回后才清理或重启，关闭最后一个窗口不会走到这里。
        RunEvent::Exit => {
            if let Some(handle) = app.try_state::<print_bridge_runtime::AgentHandle>() {
                if let Err(err) = tauri::async_runtime::block_on(handle.shutdown()) {
                    error!("failed to shut down Agent: {err}");
                }
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manual_start_opens_once_and_focuses_after_ready() {
        let mut state = Lifecycle::default();
        assert!(matches!(state.start(false), Some(Open::Create(1))));
        assert!(state.start(false).is_none());
        state.phase = Phase::Ready;
        assert!(matches!(state.take_pending(), Some(Open::Focus(None))));
        assert!(state.take_pending().is_none());
    }

    #[test]
    fn autostart_stays_in_tray_unless_open_was_requested() {
        let mut state = Lifecycle::default();
        assert!(state.start(true).is_none());
        assert!(matches!(state.queue(None), Some(Open::Create(1))));

        let mut state = Lifecycle::default();
        assert!(state.queue(Some("logs")).is_none());
        assert!(matches!(state.start(true), Some(Open::Create(1))));
        state.phase = Phase::Ready;
        assert!(matches!(
            state.take_pending(),
            Some(Open::Focus(Some("logs")))
        ));
    }

    #[test]
    fn opens_coalesce_across_startup_build_failure_and_retry() {
        let mut state = Lifecycle::default();
        assert!(state.queue(Some("settings")).is_none());
        assert!(matches!(state.start(false), Some(Open::Create(1))));
        assert!(state.queue(None).is_none());
        state.failed(1);
        assert!(matches!(state.queue(None), Some(Open::Create(2))));
        state.failed(1);
        assert!(state.queue(Some("logs")).is_none());
        assert!(state.queue(None).is_none());
        state.phase = Phase::Ready;
        assert!(matches!(
            state.take_pending(),
            Some(Open::Focus(Some("logs")))
        ));
        assert!(state.take_pending().is_none());
    }

    #[test]
    fn concurrent_opens_create_once() {
        let controller = Controller::default();
        controller.lock().unwrap().phase = Phase::Absent;
        std::thread::scope(|scope| {
            for _ in 0..20 {
                scope.spawn(|| {
                    controller.lock().unwrap().queue(None);
                });
            }
        });
        assert_eq!(controller.lock().unwrap().generation, 1);
    }

    #[test]
    fn cancel_reuses_but_destroy_waits_for_unregister() {
        let mut state = Lifecycle {
            phase: Phase::Ready,
            generation: 1,
            ..Default::default()
        };
        let first = state.request_close().unwrap();
        assert!(state.request_close().is_none());
        assert!(state.queue(Some("logs")).is_none());
        state.resolve(1, first, false).unwrap();
        assert!(matches!(
            state.take_pending(),
            Some(Open::Focus(Some("logs")))
        ));
        let second = state.request_close().unwrap();
        assert!(state.resolve(1, first, true).is_err());
        state.resolve(1, second, true).unwrap();
        assert!(state.queue(Some("settings")).is_none());
        assert!(state.queue(None).is_none());
        state.phase = Phase::Absent;
        assert!(matches!(state.take_pending(), Some(Open::Create(2))));
        state.phase = Phase::Ready;
        let third = state.request_close().unwrap();
        assert!(state.resolve(1, third, true).is_err());
    }

    #[test]
    fn only_implicit_exit_after_last_main_is_prevented() {
        let mut state = Lifecycle {
            phase: Phase::Absent,
            last_closed: true,
            ..Default::default()
        };
        assert!(!state.keep_running(Some(0)));
        assert!(!state.keep_running(Some(tauri::RESTART_EXIT_CODE)));
        assert!(state.keep_running(None));
        assert!(!state.keep_running(None));
        state.phase = Phase::Exiting;
        state.last_closed = true;
        assert!(!state.keep_running(None));
        assert!(state.queue(None).is_none());
    }
}
