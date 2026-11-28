#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod clipboard;
mod style;
mod tray;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use futures_util::stream;
use iced::widget::{
    button, checkbox, column, container, horizontal_rule, horizontal_space, progress_bar, row,
    scrollable, stack, text, text_editor, text_input, Space,
};
use iced::window;
use iced::{Alignment, Element, Length, Subscription, Task, Theme};
use rustydm_core::probe::filename_hint_from_url;
use rustydm_core::{
    detect_installed_browsers, download_ffmpeg, download_yt_dlp, find_extension_dir,
    integrate_browsers, is_autostart_enabled, list_available_drives, resolve_native_host_binary,
    set_autostart, BrowserKind, ChecksumSpec, DetectedBrowser, DownloadCategory, DownloadEngine,
    DownloadId, DownloadRecord, DownloadRequest, DownloadStatus, DriveInfo, EngineConfig,
    ExternalTools, ProgressEvent, SegmentProgress,
};
use rustydm_ipc::{default_endpoint, AddParams, IpcServer};
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, mpsc, watch, Mutex};
use tracing::debug;
use tracing_subscriber::EnvFilter;

fn main() -> iced::Result {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn")),
        )
        .init();

    iced::application(App::title, App::update, App::view)
        .subscription(App::subscription)
        .theme(App::theme)
        .window(window::Settings {
            size: iced::Size::new(1080.0, 680.0),
            icon: tray::build_window_icon(),
            exit_on_close_request: false,
            ..Default::default()
        })
        .run_with(App::new)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CategoryFilter {
    All,
    Active,
    Completed,
    Queued,
    VideoMedia,
}

impl CategoryFilter {
    const ALL: [Self; 5] = [
        Self::All,
        Self::Active,
        Self::Completed,
        Self::Queued,
        Self::VideoMedia,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::All => "All Downloads",
            Self::Active => "Active",
            Self::Completed => "Completed",
            Self::Queued => "Queued / Paused",
            Self::VideoMedia => "Video / Media",
        }
    }

    fn matches(self, item: &DownloadItem) -> bool {
        match self {
            Self::All => true,
            Self::Active => item.record.status.is_active(),
            Self::Completed => matches!(item.record.status, DownloadStatus::Completed),
            Self::Queued => matches!(
                item.record.status,
                DownloadStatus::Queued | DownloadStatus::Paused
            ),
            Self::VideoMedia => item.record.category == DownloadCategory::VideoMedia,
        }
    }
}

#[derive(Debug, Clone)]
struct DownloadItem {
    record: DownloadRecord,
    speed_bps: u64,
    eta_seconds: Option<u64>,
    segments: Vec<SegmentProgress>,
}

impl From<DownloadRecord> for DownloadItem {
    fn from(record: DownloadRecord) -> Self {
        let segments = record.segments.iter().map(SegmentProgress::from).collect();
        Self {
            record,
            speed_bps: 0,
            eta_seconds: None,
            segments,
        }
    }
}

struct AddModalState {
    url: String,
    filename: String,
    save_dir: String,
    drives: Vec<DriveInfo>,
    connections: String,
    headers: text_editor::Content,
    checksum: String,
    is_media: bool,
    error: Option<String>,
}

impl AddModalState {
    fn new(default_dir: &str, default_conns: u8) -> Self {
        Self {
            url: String::new(),
            filename: String::new(),
            save_dir: default_dir.to_string(),
            drives: list_available_drives(),
            connections: default_conns.to_string(),
            headers: text_editor::Content::new(),
            checksum: String::new(),
            is_media: false,
            error: None,
        }
    }

    fn from_params(params: AddParams, default_dir: &str, default_conns: u8) -> Self {
        let headers_text = params
            .headers
            .iter()
            .map(|(k, v)| format!("{k}: {v}"))
            .collect::<Vec<_>>()
            .join("\n");
        let save_dir = if params.output_dir.as_os_str().is_empty() {
            default_dir.to_string()
        } else {
            params.output_dir.to_string_lossy().into_owned()
        };
        let filename = params
            .filename
            .filter(|s| !s.trim().is_empty())
            .or_else(|| filename_hint_from_url(&params.url))
            .unwrap_or_default();
        Self {
            url: params.url,
            filename,
            save_dir,
            drives: list_available_drives(),
            connections: params.connections.unwrap_or(default_conns).to_string(),
            headers: text_editor::Content::with_text(&headers_text),
            checksum: params.checksum.unwrap_or_default(),
            is_media: params.category == DownloadCategory::VideoMedia,
            error: None,
        }
    }
}

struct DeleteModalState {
    id: DownloadId,
    filename: String,
    output_path: PathBuf,
    is_unfinished: bool,
    delete_from_storage: bool,
}

struct SettingsModalState {
    default_dir: String,
    default_connections: String,
    global_limit: String,
    minimize_to_tray: bool,
    watch_clipboard: bool,
    start_with_windows: bool,
    detected_browsers: Vec<DetectedBrowser>,
    selected_browsers: HashSet<BrowserKind>,
    chrome_ext_id: String,
    extension_dir: Option<PathBuf>,
    tools: ExternalTools,
    tool_busy: bool,
    info_message: Option<String>,
    error: Option<String>,
}

type ClipboardRx = Arc<Mutex<mpsc::Receiver<(String, DownloadCategory)>>>;
type PromptRx = Arc<Mutex<mpsc::Receiver<AddParams>>>;

struct App {
    engine: Option<Arc<DownloadEngine>>,
    ipc_shutdown: Option<watch::Sender<bool>>,
    tray_handle: Option<tray::TrayHandle>,
    tray_rx: Option<Arc<Mutex<mpsc::Receiver<tray::TrayAction>>>>,
    clipboard_rx: Option<ClipboardRx>,
    prompt_rx: Option<PromptRx>,
    clipboard_enabled: Arc<AtomicBool>,
    minimize_to_tray: bool,
    items: Vec<DownloadItem>,
    selected: Option<DownloadId>,
    category: CategoryFilter,
    speed_limit_input: String,
    default_save_dir: String,
    default_connections: u8,
    add_modal: Option<AddModalState>,
    delete_modal: Option<DeleteModalState>,
    settings_modal: Option<SettingsModalState>,
    status_banner: Option<String>,
}

#[derive(Debug, Clone)]
enum Message {
    EngineReady(Result<EngineInitBundle, String>),
    ProgressBatch(Vec<ProgressEvent>),
    Refreshed(Result<Vec<DownloadRecord>, String>),
    WindowCloseRequested(window::Id),
    TrayEvent(tray::TrayAction),
    ClipboardUrlDetected(String, DownloadCategory),
    IncomingPromptAdd(AddParams),
    SelectCategory(CategoryFilter),
    SelectDownload(DownloadId),
    ToolbarPause,
    ToolbarResume,
    ToolbarDelete,
    DeleteToggleStorage(bool),
    ConfirmDeleteModal,
    CancelDeleteModal,
    SpeedLimitChanged(String),
    ApplySpeedLimit,
    OpenAddModal,
    CloseAddModal,
    AddUrlChanged(String),
    AddFilenameChanged(String),
    AddSaveDirChanged(String),
    AddSelectDrive(PathBuf),
    BrowseAddDir,
    AddDirPicked(Option<PathBuf>),
    AddConnectionsChanged(String),
    AddHeadersAction(text_editor::Action),
    AddChecksumChanged(String),
    AddMediaToggled(bool),
    SubmitAddModal,
    OpenSettingsModal,
    CloseSettingsModal,
    SettingsDirChanged(String),
    SettingsConnectionsChanged(String),
    SettingsLimitChanged(String),
    SettingsMinimizeTrayToggled(bool),
    SettingsWatchClipboardToggled(bool),
    SettingsStartWithWindowsToggled(bool),
    SettingsToggleBrowser(BrowserKind, bool),
    SettingsChromeExtIdChanged(String),
    IntegrateBrowsers,
    BrowsersIntegrated(Result<(Vec<DetectedBrowser>, String), String>),
    OpenExtensionFolder,
    DownloadYtDlp,
    DownloadFfmpeg,
    ToolDownloadFinished(Result<(ExternalTools, String), String>),
    SaveSettings,
    ExitReady,
}

#[derive(Clone)]
struct EngineInitBundle {
    engine: Arc<DownloadEngine>,
    records: Vec<DownloadRecord>,
    ipc_shutdown: watch::Sender<bool>,
    prompt_rx: PromptRx,
}

impl std::fmt::Debug for EngineInitBundle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EngineInitBundle")
            .field("record_count", &self.records.len())
            .finish()
    }
}

impl App {
    fn new() -> (Self, Task<Message>) {
        let loaded = load_gui_settings();

        let (tray_handle, tray_rx) = match tray::TrayHandle::init() {
            Some((handle, rx)) => (Some(handle), Some(Arc::new(Mutex::new(rx)))),
            None => (None, None),
        };

        let clipboard_enabled = Arc::new(AtomicBool::new(loaded.watch_clipboard));
        let clipboard_rx = Arc::new(Mutex::new(clipboard::start_clipboard_watcher(Arc::clone(
            &clipboard_enabled,
        ))));

        let init_conns = loaded.default_connections;
        let init_limit = parse_optional_rate(&loaded.speed_limit_input)
            .ok()
            .flatten();

        let state = Self {
            engine: None,
            ipc_shutdown: None,
            tray_handle,
            tray_rx,
            clipboard_rx: Some(clipboard_rx),
            prompt_rx: None,
            clipboard_enabled,
            minimize_to_tray: loaded.minimize_to_tray,
            items: Vec::new(),
            selected: None,
            category: CategoryFilter::All,
            speed_limit_input: loaded.speed_limit_input,
            default_save_dir: loaded.default_save_dir,
            default_connections: init_conns,
            add_modal: None,
            delete_modal: None,
            settings_modal: None,
            status_banner: Some("Initializing download engine...".to_string()),
        };

        let start_minimized = std::env::args().any(|a| a == "--minimized" || a == "--tray");
        let init_task = Task::perform(init_engine(init_conns, init_limit), Message::EngineReady);
        let startup_task = if start_minimized && state.tray_handle.is_some() {
            let hide_task = window::get_latest().then(|maybe_id| {
                if let Some(id) = maybe_id {
                    window::change_mode(id, window::Mode::Hidden)
                } else {
                    Task::none()
                }
            });
            Task::batch([init_task, hide_task])
        } else {
            init_task
        };

        (state, startup_task)
    }

    fn title(&self) -> String {
        "RustyDM — Download Manager".to_string()
    }

    fn theme(&self) -> Theme {
        Theme::Dark
    }

    fn subscription(&self) -> Subscription<Message> {
        let mut subs = vec![window::close_requests().map(Message::WindowCloseRequested)];

        if let Some(engine) = &self.engine {
            subs.push(Subscription::run_with_id(
                1u64,
                throttled_progress_stream(Arc::clone(engine)),
            ));
        }
        if let Some(tray_rx) = &self.tray_rx {
            subs.push(Subscription::run_with_id(
                2u64,
                tray_event_stream(Arc::clone(tray_rx)),
            ));
        }
        if let Some(clipboard_rx) = &self.clipboard_rx {
            subs.push(Subscription::run_with_id(
                3u64,
                clipboard_event_stream(Arc::clone(clipboard_rx)),
            ));
        }
        if let Some(prompt_rx) = &self.prompt_rx {
            subs.push(Subscription::run_with_id(
                4u64,
                prompt_add_stream(Arc::clone(prompt_rx)),
            ));
        }

        Subscription::batch(subs)
    }

    fn update(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::EngineReady(Ok(bundle)) => {
                self.engine = Some(bundle.engine);
                self.ipc_shutdown = Some(bundle.ipc_shutdown);
                self.prompt_rx = Some(bundle.prompt_rx);
                self.items = bundle.records.into_iter().map(DownloadItem::from).collect();
                self.status_banner = None;
                Task::none()
            }
            Message::EngineReady(Err(err)) => {
                self.status_banner = Some(format!("Engine initialization failed: {err}"));
                Task::none()
            }
            Message::ProgressBatch(events) => {
                let mut needs_refresh = false;
                for ev in events {
                    if let Some(item) = self.items.iter_mut().find(|i| i.record.id == ev.id) {
                        let status_changed = item.record.status != ev.status;
                        item.record.status = ev.status;
                        item.record.downloaded_bytes = ev.downloaded_bytes;
                        if ev.total_size.is_some() {
                            item.record.total_size = ev.total_size;
                        }
                        item.speed_bps = ev.speed_bps;
                        item.eta_seconds = ev.eta_seconds;
                        item.segments = ev.segments;
                        if status_changed {
                            needs_refresh = true;
                        }
                    } else {
                        needs_refresh = true;
                    }
                }
                if needs_refresh {
                    return self.refresh_task();
                }
                Task::none()
            }
            Message::Refreshed(Ok(records)) => {
                self.sync_records(records);
                Task::none()
            }
            Message::Refreshed(Err(err)) => {
                self.status_banner = Some(err);
                Task::none()
            }
            Message::WindowCloseRequested(id) => {
                if self.minimize_to_tray && self.tray_handle.is_some() {
                    window::change_mode(id, window::Mode::Hidden)
                } else {
                    self.shutdown_and_exit()
                }
            }
            Message::TrayEvent(action) => match action {
                tray::TrayAction::Show => restore_and_focus_window(),
                tray::TrayAction::AddUrl => {
                    self.settings_modal = None;
                    self.add_modal = Some(AddModalState::new(
                        &self.default_save_dir,
                        self.default_connections,
                    ));
                    restore_and_focus_window()
                }
                tray::TrayAction::Quit => self.shutdown_and_exit(),
            },
            Message::ClipboardUrlDetected(url, category) => {
                self.settings_modal = None;
                self.delete_modal = None;
                let mut modal =
                    AddModalState::new(&self.default_save_dir, self.default_connections);
                modal.url = url;
                modal.is_media = category == DownloadCategory::VideoMedia;
                self.add_modal = Some(modal);
                restore_and_focus_window()
            }
            Message::IncomingPromptAdd(params) => {
                self.settings_modal = None;
                self.delete_modal = None;
                self.add_modal = Some(AddModalState::from_params(
                    params,
                    &self.default_save_dir,
                    self.default_connections,
                ));
                restore_and_focus_window()
            }
            Message::ExitReady => iced::exit(),
            Message::SelectCategory(cat) => {
                self.category = cat;
                Task::none()
            }
            Message::SelectDownload(id) => {
                self.selected = Some(id);
                Task::none()
            }
            Message::ToolbarPause => {
                let Some(id) = self.selected else {
                    return Task::none();
                };
                let Some(engine) = self.engine.clone() else {
                    return Task::none();
                };
                Task::perform(
                    async move {
                        engine
                            .pause(id)
                            .await
                            .map_err(|e| format!("Pause failed: {e}"))?;
                        engine.list().map_err(|e| format!("Refresh failed: {e}"))
                    },
                    Message::Refreshed,
                )
            }
            Message::ToolbarResume => {
                let Some(id) = self.selected else {
                    return Task::none();
                };
                let Some(engine) = self.engine.clone() else {
                    return Task::none();
                };
                Task::perform(
                    async move {
                        engine
                            .resume(id)
                            .await
                            .map_err(|e| format!("Resume failed: {e}"))?;
                        engine.list().map_err(|e| format!("Refresh failed: {e}"))
                    },
                    Message::Refreshed,
                )
            }
            Message::ToolbarDelete => {
                let Some(id) = self.selected else {
                    return Task::none();
                };
                if let Some(item) = self.items.iter().find(|i| i.record.id == id) {
                    let is_unfinished = !matches!(item.record.status, DownloadStatus::Completed);
                    self.add_modal = None;
                    self.settings_modal = None;
                    self.delete_modal = Some(DeleteModalState {
                        id,
                        filename: item.record.filename.clone(),
                        output_path: item.record.output_path.clone(),
                        is_unfinished,
                        delete_from_storage: is_unfinished,
                    });
                }
                Task::none()
            }
            Message::DeleteToggleStorage(checked) => {
                if let Some(d) = &mut self.delete_modal {
                    d.delete_from_storage = checked;
                }
                Task::none()
            }
            Message::CancelDeleteModal => {
                self.delete_modal = None;
                Task::none()
            }
            Message::ConfirmDeleteModal => {
                let Some(modal) = self.delete_modal.take() else {
                    return Task::none();
                };
                let Some(engine) = self.engine.clone() else {
                    return Task::none();
                };
                if self.selected == Some(modal.id) {
                    self.selected = None;
                }
                Task::perform(
                    async move {
                        engine
                            .delete(modal.id, modal.delete_from_storage)
                            .await
                            .map_err(|e| format!("Delete failed: {e}"))?;
                        engine.list().map_err(|e| format!("Refresh failed: {e}"))
                    },
                    Message::Refreshed,
                )
            }
            Message::SpeedLimitChanged(val) => {
                self.speed_limit_input = val;
                Task::none()
            }
            Message::ApplySpeedLimit => {
                let Some(engine) = self.engine.clone() else {
                    return Task::none();
                };
                let parsed = match parse_optional_rate(&self.speed_limit_input) {
                    Ok(v) => v,
                    Err(e) => {
                        self.status_banner = Some(e);
                        return Task::none();
                    }
                };
                self.status_banner = Some(match parsed {
                    Some(bps) => format!("Global limit set to {}/s", format_bytes(bps)),
                    None => "Global speed limit removed".to_string(),
                });
                save_gui_settings(&GuiSettings {
                    default_save_dir: self.default_save_dir.clone(),
                    default_connections: self.default_connections,
                    speed_limit_input: self.speed_limit_input.trim().to_string(),
                    minimize_to_tray: self.minimize_to_tray,
                    watch_clipboard: self.clipboard_enabled.load(Ordering::Relaxed),
                });
                Task::perform(
                    async move {
                        engine.set_global_limit(parsed).await;
                        engine.list().map_err(|e| format!("Refresh failed: {e}"))
                    },
                    Message::Refreshed,
                )
            }
            Message::OpenAddModal => {
                self.settings_modal = None;
                self.add_modal = Some(AddModalState::new(
                    &self.default_save_dir,
                    self.default_connections,
                ));
                Task::none()
            }
            Message::CloseAddModal => {
                self.add_modal = None;
                Task::none()
            }
            Message::AddUrlChanged(v) => {
                if let Some(m) = &mut self.add_modal {
                    m.url = v;
                    m.error = None;
                }
                Task::none()
            }
            Message::AddFilenameChanged(v) => {
                if let Some(m) = &mut self.add_modal {
                    m.filename = v;
                }
                Task::none()
            }
            Message::AddSaveDirChanged(v) => {
                if let Some(m) = &mut self.add_modal {
                    m.save_dir = v;
                }
                Task::none()
            }
            Message::AddSelectDrive(dir) => {
                if let Some(m) = &mut self.add_modal {
                    m.save_dir = dir.to_string_lossy().into_owned();
                }
                Task::none()
            }
            Message::BrowseAddDir => {
                let initial = self
                    .add_modal
                    .as_ref()
                    .map(|m| PathBuf::from(&m.save_dir))
                    .unwrap_or_else(|| PathBuf::from(&self.default_save_dir));
                Task::perform(pick_folder_dialog(initial), Message::AddDirPicked)
            }
            Message::AddDirPicked(picked) => {
                if let (Some(dir), Some(m)) = (picked, &mut self.add_modal) {
                    m.save_dir = dir.to_string_lossy().into_owned();
                }
                Task::none()
            }
            Message::AddConnectionsChanged(v) => {
                if let Some(m) = &mut self.add_modal {
                    m.connections = v;
                }
                Task::none()
            }
            Message::AddHeadersAction(action) => {
                if let Some(m) = &mut self.add_modal {
                    m.headers.perform(action);
                }
                Task::none()
            }
            Message::AddChecksumChanged(v) => {
                if let Some(m) = &mut self.add_modal {
                    m.checksum = v;
                    m.error = None;
                }
                Task::none()
            }
            Message::AddMediaToggled(v) => {
                if let Some(m) = &mut self.add_modal {
                    m.is_media = v;
                }
                Task::none()
            }
            Message::SubmitAddModal => {
                let Some(engine) = self.engine.clone() else {
                    return Task::none();
                };
                let Some(modal) = &mut self.add_modal else {
                    return Task::none();
                };

                match build_request_from_modal(modal, self.default_connections) {
                    Ok(req) => {
                        self.add_modal = None;
                        self.status_banner = None;
                        Task::perform(
                            async move {
                                engine
                                    .add(req)
                                    .await
                                    .map_err(|e| format!("Add failed: {e}"))?;
                                engine.list().map_err(|e| format!("Refresh failed: {e}"))
                            },
                            Message::Refreshed,
                        )
                    }
                    Err(err) => {
                        modal.error = Some(err);
                        Task::none()
                    }
                }
            }
            Message::OpenSettingsModal => {
                self.add_modal = None;
                let detected_browsers = detect_installed_browsers();
                let selected_browsers: HashSet<BrowserKind> =
                    detected_browsers.iter().map(|b| b.kind).collect();
                self.settings_modal = Some(SettingsModalState {
                    default_dir: self.default_save_dir.clone(),
                    default_connections: self.default_connections.to_string(),
                    global_limit: self.speed_limit_input.clone(),
                    minimize_to_tray: self.minimize_to_tray,
                    watch_clipboard: self.clipboard_enabled.load(Ordering::Relaxed),
                    start_with_windows: is_autostart_enabled(),
                    detected_browsers,
                    selected_browsers,
                    chrome_ext_id: String::new(),
                    extension_dir: find_extension_dir(),
                    tools: ExternalTools::detect(),
                    tool_busy: false,
                    info_message: None,
                    error: None,
                });
                Task::none()
            }
            Message::CloseSettingsModal => {
                self.settings_modal = None;
                Task::none()
            }
            Message::SettingsDirChanged(v) => {
                if let Some(s) = &mut self.settings_modal {
                    s.default_dir = v;
                }
                Task::none()
            }
            Message::SettingsConnectionsChanged(v) => {
                if let Some(s) = &mut self.settings_modal {
                    s.default_connections = v;
                    s.error = None;
                }
                Task::none()
            }
            Message::SettingsLimitChanged(v) => {
                if let Some(s) = &mut self.settings_modal {
                    s.global_limit = v;
                    s.error = None;
                }
                Task::none()
            }
            Message::SettingsMinimizeTrayToggled(v) => {
                if let Some(s) = &mut self.settings_modal {
                    s.minimize_to_tray = v;
                }
                Task::none()
            }
            Message::SettingsWatchClipboardToggled(v) => {
                if let Some(s) = &mut self.settings_modal {
                    s.watch_clipboard = v;
                }
                Task::none()
            }
            Message::SettingsStartWithWindowsToggled(v) => {
                if let Some(s) = &mut self.settings_modal {
                    s.start_with_windows = v;
                    s.error = None;
                }
                Task::none()
            }
            Message::SettingsToggleBrowser(kind, checked) => {
                if let Some(s) = &mut self.settings_modal {
                    if checked {
                        s.selected_browsers.insert(kind);
                    } else {
                        s.selected_browsers.remove(&kind);
                    }
                    s.error = None;
                }
                Task::none()
            }
            Message::SettingsChromeExtIdChanged(v) => {
                if let Some(s) = &mut self.settings_modal {
                    s.chrome_ext_id = v;
                    s.error = None;
                }
                Task::none()
            }
            Message::IntegrateBrowsers => {
                let Some(s) = &mut self.settings_modal else {
                    return Task::none();
                };
                if s.selected_browsers.is_empty() {
                    s.error = Some("Select at least one detected browser to integrate".to_string());
                    return Task::none();
                }
                let selected: Vec<BrowserKind> = s.selected_browsers.iter().copied().collect();
                let chrome_ids: Vec<String> = if s.chrome_ext_id.trim().is_empty() {
                    Vec::new()
                } else {
                    vec![s.chrome_ext_id.trim().to_string()]
                };
                s.tool_busy = true;
                s.error = None;
                s.info_message = Some("Registering Native Messaging host...".to_string());

                Task::perform(
                    async move {
                        let host_path =
                            resolve_native_host_binary(None).map_err(|e| e.to_string())?;
                        let report = integrate_browsers(&selected, &host_path, &chrome_ids, &[])
                            .map_err(|e| e.to_string())?;
                        let refreshed = detect_installed_browsers();
                        let note = if report.used_placeholder_chrome_id {
                            format!(
                                "Registered {} target(s). Load the extension folder in Chrome/Edge and paste its ID to finalize.",
                                report.registered_targets.len()
                            )
                        } else {
                            format!(
                                "Integrated {} browser target(s) successfully.",
                                report.registered_targets.len()
                            )
                        };
                        Ok((refreshed, note))
                    },
                    Message::BrowsersIntegrated,
                )
            }
            Message::BrowsersIntegrated(Ok((refreshed, note))) => {
                if let Some(s) = &mut self.settings_modal {
                    s.detected_browsers = refreshed;
                    s.tool_busy = false;
                    s.error = None;
                    s.info_message = Some(note);
                }
                Task::none()
            }
            Message::BrowsersIntegrated(Err(err)) => {
                if let Some(s) = &mut self.settings_modal {
                    s.tool_busy = false;
                    s.info_message = None;
                    s.error = Some(err);
                }
                Task::none()
            }
            Message::OpenExtensionFolder => {
                if let Some(s) = &mut self.settings_modal {
                    if let Some(dir) = &s.extension_dir {
                        open_folder_in_shell(dir);
                        s.info_message = Some(format!("Opened {}", dir.display()));
                    } else {
                        s.error = Some("Browser extension directory not found".to_string());
                    }
                }
                Task::none()
            }
            Message::DownloadYtDlp => {
                let Some(s) = &mut self.settings_modal else {
                    return Task::none();
                };
                if s.tool_busy {
                    return Task::none();
                }
                s.tool_busy = true;
                s.error = None;
                s.info_message = Some("Downloading latest yt-dlp binary...".to_string());
                Task::perform(
                    async move {
                        let path = download_yt_dlp(None).await.map_err(|e| e.to_string())?;
                        let tools = ExternalTools::detect();
                        Ok((tools, format!("Installed yt-dlp at {}", path.display())))
                    },
                    Message::ToolDownloadFinished,
                )
            }
            Message::DownloadFfmpeg => {
                let Some(s) = &mut self.settings_modal else {
                    return Task::none();
                };
                if s.tool_busy {
                    return Task::none();
                }
                s.tool_busy = true;
                s.error = None;
                s.info_message =
                    Some("Downloading & extracting ffmpeg (this may take a moment)...".to_string());
                Task::perform(
                    async move {
                        let path = download_ffmpeg(None).await.map_err(|e| e.to_string())?;
                        let tools = ExternalTools::detect();
                        Ok((tools, format!("Installed ffmpeg at {}", path.display())))
                    },
                    Message::ToolDownloadFinished,
                )
            }
            Message::ToolDownloadFinished(Ok((tools, msg))) => {
                if let Some(s) = &mut self.settings_modal {
                    s.tools = tools;
                    s.tool_busy = false;
                    s.error = None;
                    s.info_message = Some(msg);
                }
                Task::none()
            }
            Message::ToolDownloadFinished(Err(err)) => {
                if let Some(s) = &mut self.settings_modal {
                    s.tool_busy = false;
                    s.info_message = None;
                    s.error = Some(err);
                }
                Task::none()
            }
            Message::SaveSettings => {
                let Some(s) = &mut self.settings_modal else {
                    return Task::none();
                };
                let conns: u8 = match s.default_connections.trim().parse::<u8>() {
                    Ok(n) if (1..=32).contains(&n) => n,
                    _ => {
                        s.error = Some("Connections must be between 1 and 32".to_string());
                        return Task::none();
                    }
                };
                let limit = match parse_optional_rate(&s.global_limit) {
                    Ok(v) => v,
                    Err(e) => {
                        s.error = Some(e);
                        return Task::none();
                    }
                };
                if let Err(err) = set_autostart(s.start_with_windows, None) {
                    s.error = Some(err.to_string());
                    return Task::none();
                }
                self.default_save_dir = s.default_dir.trim().to_string();
                self.default_connections = conns;
                self.speed_limit_input = s.global_limit.trim().to_string();
                self.minimize_to_tray = s.minimize_to_tray;
                let watch_clipboard = s.watch_clipboard;
                self.clipboard_enabled
                    .store(watch_clipboard, Ordering::Relaxed);
                self.settings_modal = None;
                self.status_banner = Some("Settings updated".to_string());
                save_gui_settings(&GuiSettings {
                    default_save_dir: self.default_save_dir.clone(),
                    default_connections: self.default_connections,
                    speed_limit_input: self.speed_limit_input.clone(),
                    minimize_to_tray: self.minimize_to_tray,
                    watch_clipboard,
                });

                if let Some(engine) = self.engine.clone() {
                    return Task::perform(
                        async move {
                            engine.set_global_limit(limit).await;
                            engine.list().map_err(|e| format!("Refresh failed: {e}"))
                        },
                        Message::Refreshed,
                    );
                }
                Task::none()
            }
        }
    }

    fn shutdown_and_exit(&self) -> Task<Message> {
        if let Some(tx) = &self.ipc_shutdown {
            let _ = tx.send(true);
        }
        if let Some(engine) = self.engine.clone() {
            Task::perform(
                async move {
                    engine.shutdown().await;
                },
                |()| Message::ExitReady,
            )
        } else {
            iced::exit()
        }
    }

    fn refresh_task(&self) -> Task<Message> {
        let Some(engine) = self.engine.clone() else {
            return Task::none();
        };
        Task::perform(
            async move { engine.list().map_err(|e| format!("Refresh failed: {e}")) },
            Message::Refreshed,
        )
    }

    fn sync_records(&mut self, records: Vec<DownloadRecord>) {
        let mut prev_speeds: HashMap<DownloadId, (u64, Option<u64>)> = HashMap::new();
        for item in &self.items {
            prev_speeds.insert(item.record.id, (item.speed_bps, item.eta_seconds));
        }
        self.items = records
            .into_iter()
            .map(|rec| {
                let (spd, eta) = if rec.status.is_active() {
                    prev_speeds.get(&rec.id).copied().unwrap_or((0, None))
                } else {
                    (0, None)
                };
                let segs = rec.segments.iter().map(SegmentProgress::from).collect();
                DownloadItem {
                    record: rec,
                    speed_bps: spd,
                    eta_seconds: eta,
                    segments: segs,
                }
            })
            .collect();
    }

    fn view(&self) -> Element<'_, Message> {
        let toolbar = self.view_toolbar();
        let sidebar = self.view_sidebar();
        let list_area = self.view_download_list();

        let body = row![sidebar, list_area]
            .height(Length::Fill)
            .width(Length::Fill);

        let base = container(
            column![toolbar, body]
                .width(Length::Fill)
                .height(Length::Fill),
        )
        .width(Length::Fill)
        .height(Length::Fill)
        .style(|_| iced::widget::container::Style {
            background: Some(iced::Background::Color(style::BG_ROOT)),
            ..Default::default()
        });

        if let Some(modal) = &self.add_modal {
            stack![base, self.view_add_modal(modal)].into()
        } else if let Some(del) = &self.delete_modal {
            stack![base, self.view_delete_modal(del)].into()
        } else if let Some(settings) = &self.settings_modal {
            stack![base, self.view_settings_modal(settings)].into()
        } else {
            base.into()
        }
    }

    fn view_toolbar(&self) -> Element<'_, Message> {
        let selected_item = self
            .selected
            .and_then(|id| self.items.iter().find(|i| i.record.id == id));

        let can_pause = selected_item
            .map(|i| i.record.status.is_active())
            .unwrap_or(false);
        let can_resume = selected_item
            .map(|i| {
                matches!(
                    i.record.status,
                    DownloadStatus::Paused | DownloadStatus::Failed(_) | DownloadStatus::Queued
                )
            })
            .unwrap_or(false);
        let has_selection = selected_item.is_some();

        let add_btn = button(text("+ Add URL").size(14))
            .padding([8, 14])
            .style(button::primary)
            .on_press(Message::OpenAddModal);

        let mut resume_btn = button(text("Resume").size(14)).padding([8, 12]);
        if can_resume {
            resume_btn = resume_btn.on_press(Message::ToolbarResume);
        }

        let mut pause_btn = button(text("Pause").size(14)).padding([8, 12]);
        if can_pause {
            pause_btn = pause_btn.on_press(Message::ToolbarPause);
        }

        let mut delete_btn = button(text("Delete").size(14))
            .padding([8, 12])
            .style(button::danger);
        if has_selection {
            delete_btn = delete_btn.on_press(Message::ToolbarDelete);
        }

        let limit_input = text_input("Speed limit (e.g. 5M)", &self.speed_limit_input)
            .on_input(Message::SpeedLimitChanged)
            .on_submit(Message::ApplySpeedLimit)
            .width(Length::Fixed(165.0))
            .padding([6, 10])
            .size(13);

        let limit_apply = button(text("Limit").size(13))
            .padding([7, 11])
            .style(button::secondary)
            .on_press(Message::ApplySpeedLimit);

        let settings_btn = button(text("Settings").size(14))
            .padding([8, 12])
            .style(button::secondary)
            .on_press(Message::OpenSettingsModal);

        let mut items_row = row![
            add_btn,
            resume_btn,
            pause_btn,
            delete_btn,
            horizontal_space(),
            limit_input,
            limit_apply,
            settings_btn
        ]
        .spacing(8)
        .align_y(Alignment::Center);

        if let Some(banner) = &self.status_banner {
            items_row = items_row.push(text(banner).size(12).color(style::TEXT_MUTED));
        }

        container(items_row)
            .padding([10, 14])
            .width(Length::Fill)
            .style(style::toolbar_container)
            .into()
    }

    fn view_sidebar(&self) -> Element<'_, Message> {
        let mut col = column![text("CATEGORIES").size(11).color(style::TEXT_MUTED)].spacing(6);

        for cat in CategoryFilter::ALL {
            let count = self.items.iter().filter(|i| cat.matches(i)).count();
            let active = self.category == cat;
            let btn = button(
                row![
                    text(cat.label()).size(13),
                    horizontal_space(),
                    text(count.to_string()).size(12).color(style::TEXT_MUTED)
                ]
                .align_y(Alignment::Center),
            )
            .width(Length::Fill)
            .padding([9, 10])
            .style(style::sidebar_button(active))
            .on_press(Message::SelectCategory(cat));

            col = col.push(btn);
        }

        let total_speed: u64 = self
            .items
            .iter()
            .filter(|i| i.record.status.is_active())
            .map(|i| i.speed_bps)
            .sum();

        col = col.push(Space::with_height(Length::Fill));
        col = col.push(horizontal_rule(1));
        col = col.push(
            column![
                text("TOTAL SPEED").size(10).color(style::TEXT_MUTED),
                text(format!("{}/s", format_bytes(total_speed)))
                    .size(16)
                    .color(style::TEXT_PRIMARY),
            ]
            .spacing(2),
        );

        container(col)
            .width(Length::Fixed(210.0))
            .height(Length::Fill)
            .padding(14)
            .style(style::sidebar_container)
            .into()
    }

    fn view_download_list(&self) -> Element<'_, Message> {
        let filtered: Vec<&DownloadItem> = self
            .items
            .iter()
            .filter(|i| self.category.matches(i))
            .collect();

        if filtered.is_empty() {
            return container(
                column![
                    text("No downloads in this view")
                        .size(18)
                        .color(style::TEXT_PRIMARY),
                    text("Click '+ Add URL' to start a high-speed multi-segment download.")
                        .size(13)
                        .color(style::TEXT_MUTED),
                ]
                .spacing(6)
                .align_x(Alignment::Center),
            )
            .width(Length::Fill)
            .height(Length::Fill)
            .center_x(Length::Fill)
            .center_y(Length::Fill)
            .into();
        }

        let mut list_col = column![].spacing(10).padding(14);
        for item in filtered {
            list_col = list_col.push(self.view_download_card(item));
        }

        scrollable(list_col)
            .width(Length::Fill)
            .height(Length::Fill)
            .into()
    }

    fn view_download_card<'a>(&self, item: &'a DownloadItem) -> Element<'a, Message> {
        let is_selected = self.selected == Some(item.record.id);
        let pct = match item.record.total_size {
            Some(total) if total > 0 => {
                (item.record.downloaded_bytes as f32 / total as f32).clamp(0.0, 1.0)
            }
            _ if matches!(item.record.status, DownloadStatus::Completed) => 1.0,
            _ => 0.0,
        };

        let status_color = match &item.record.status {
            DownloadStatus::Completed => style::SUCCESS,
            DownloadStatus::Downloading | DownloadStatus::Probing | DownloadStatus::Verifying => {
                style::ACCENT
            }
            DownloadStatus::Paused | DownloadStatus::Queued => style::WARNING,
            DownloadStatus::Failed(_) | DownloadStatus::Cancelled => style::DANGER,
        };

        let status_badge = container(
            text(item.record.status.label())
                .size(11)
                .color(status_color),
        )
        .padding([3, 8])
        .style(style::badge_container(status_color));

        let header_row = row![
            column![
                text(&item.record.filename)
                    .size(15)
                    .color(style::TEXT_PRIMARY),
                text(&item.record.url).size(11).color(style::TEXT_MUTED),
            ]
            .spacing(2)
            .width(Length::Fill),
            status_badge,
        ]
        .spacing(10)
        .align_y(Alignment::Center);

        let bar = progress_bar(0.0..=1.0, pct).height(Length::Fixed(7.0));

        let segment_strip = view_segment_strip(&item.segments, &item.record.status);

        let size_text = match item.record.total_size {
            Some(total) => format!(
                "{} / {} ({:.1}%)",
                format_bytes(item.record.downloaded_bytes),
                format_bytes(total),
                pct * 100.0
            ),
            None => format_bytes(item.record.downloaded_bytes),
        };

        let speed_text = if item.record.status.is_active() {
            format!("{}/s", format_bytes(item.speed_bps))
        } else {
            "—".to_string()
        };

        let eta_text = item
            .eta_seconds
            .filter(|_| item.record.status.is_active())
            .map(format_eta)
            .unwrap_or_else(|| "—".to_string());

        let meta_row = row![
            text(size_text).size(12).color(style::TEXT_MUTED),
            horizontal_space(),
            text(format!("{} conns", item.record.connections))
                .size(12)
                .color(style::TEXT_MUTED),
            text("•").size(12).color(style::TEXT_MUTED),
            text(speed_text).size(12).color(style::TEXT_PRIMARY),
            text("•").size(12).color(style::TEXT_MUTED),
            text(format!("ETA {eta_text}"))
                .size(12)
                .color(style::TEXT_MUTED),
        ]
        .spacing(8)
        .align_y(Alignment::Center);

        let card_content = column![header_row, bar, segment_strip, meta_row].spacing(8);

        button(container(card_content).width(Length::Fill).padding(12))
            .width(Length::Fill)
            .padding(0)
            .style(style::row_button(is_selected))
            .on_press(Message::SelectDownload(item.record.id))
            .into()
    }

    fn view_add_modal<'a>(&self, modal: &'a AddModalState) -> Element<'a, Message> {
        let mut drive_row = row![].spacing(6).align_y(Alignment::Center);
        let save_upper = modal.save_dir.to_ascii_uppercase();
        for drive in &modal.drives {
            let root_upper = drive.root.to_ascii_uppercase();
            let active = save_upper.starts_with(&root_upper);
            let label = if drive.free_bytes > 0 {
                format!(
                    "{} ({} free)",
                    drive.root.trim_end_matches('\\'),
                    format_bytes(drive.free_bytes)
                )
            } else {
                drive.root.clone()
            };
            let target_dir = drive.default_download_dir.clone();
            let btn = button(text(label).size(12))
                .padding([5, 10])
                .style(if active {
                    button::primary
                } else {
                    button::secondary
                })
                .on_press(Message::AddSelectDrive(target_dir));
            drive_row = drive_row.push(btn);
        }

        let mut form = column![
            text("Add New Download").size(18).color(style::TEXT_PRIMARY),
            column![
                text("URL").size(12).color(style::TEXT_MUTED),
                text_input("https://example.com/file.iso", &modal.url)
                    .on_input(Message::AddUrlChanged)
                    .padding(8)
                    .size(13),
            ]
            .spacing(4),
            column![
                text("Filename (optional — auto-detected from URL/headers)")
                    .size(12)
                    .color(style::TEXT_MUTED),
                text_input("Auto-detect", &modal.filename)
                    .on_input(Message::AddFilenameChanged)
                    .padding(8)
                    .size(13),
            ]
            .spacing(4),
            column![
                text("Select Drive").size(12).color(style::TEXT_MUTED),
                drive_row,
            ]
            .spacing(4),
            row![
                column![
                    text("Save Directory").size(12).color(style::TEXT_MUTED),
                    row![
                        text_input("Downloads folder", &modal.save_dir)
                            .on_input(Message::AddSaveDirChanged)
                            .padding(8)
                            .size(13),
                        button(text("Browse...").size(12))
                            .padding([8, 10])
                            .style(button::secondary)
                            .on_press(Message::BrowseAddDir),
                    ]
                    .spacing(6)
                    .align_y(Alignment::Center),
                ]
                .spacing(4)
                .width(Length::FillPortion(3)),
                column![
                    text("Connections (1-32)").size(12).color(style::TEXT_MUTED),
                    text_input("8", &modal.connections)
                        .on_input(Message::AddConnectionsChanged)
                        .padding(8)
                        .size(13),
                ]
                .spacing(4)
                .width(Length::FillPortion(1)),
            ]
            .spacing(10),
            column![
                text("Expected Checksum (optional: sha256:... / blake3:...)")
                    .size(12)
                    .color(style::TEXT_MUTED),
                text_input("sha256:...", &modal.checksum)
                    .on_input(Message::AddChecksumChanged)
                    .padding(8)
                    .size(13),
            ]
            .spacing(4),
            column![
                text("Custom Headers (one 'Key: Value' per line)")
                    .size(12)
                    .color(style::TEXT_MUTED),
                text_editor(&modal.headers)
                    .on_action(Message::AddHeadersAction)
                    .height(Length::Fixed(86.0)),
            ]
            .spacing(4),
            checkbox("Video / Media stream (yt-dlp hook)", modal.is_media)
                .on_toggle(Message::AddMediaToggled)
                .size(16)
                .text_size(13),
        ]
        .spacing(12);

        if let Some(err) = &modal.error {
            form = form.push(text(err).size(12).color(style::DANGER));
        }

        form = form.push(
            row![
                horizontal_space(),
                button(text("Cancel").size(13))
                    .padding([8, 14])
                    .style(button::secondary)
                    .on_press(Message::CloseAddModal),
                button(text("Start Download").size(13))
                    .padding([8, 16])
                    .style(button::primary)
                    .on_press(Message::SubmitAddModal),
            ]
            .spacing(10),
        );

        let panel = container(scrollable(form))
            .width(Length::Fixed(580.0))
            .max_height(640.0)
            .padding(20)
            .style(style::modal_panel);

        container(panel)
            .width(Length::Fill)
            .height(Length::Fill)
            .center_x(Length::Fill)
            .center_y(Length::Fill)
            .style(style::modal_backdrop)
            .into()
    }

    fn view_delete_modal<'a>(&self, del: &'a DeleteModalState) -> Element<'a, Message> {
        let prompt_title = if del.is_unfinished {
            "Remove Unfinished Download?"
        } else {
            "Remove Download?"
        };
        let storage_label = if del.is_unfinished {
            "Also delete unfinished file from storage"
        } else {
            "Also delete downloaded file from storage"
        };

        let form = column![
            text(prompt_title).size(18).color(style::TEXT_PRIMARY),
            text(&del.filename).size(14).color(style::TEXT_PRIMARY),
            text(del.output_path.display().to_string())
                .size(11)
                .color(style::TEXT_MUTED),
            checkbox(storage_label, del.delete_from_storage)
                .on_toggle(Message::DeleteToggleStorage)
                .size(16)
                .text_size(13),
            row![
                horizontal_space(),
                button(text("Cancel").size(13))
                    .padding([8, 14])
                    .style(button::secondary)
                    .on_press(Message::CancelDeleteModal),
                button(text("Delete").size(13))
                    .padding([8, 16])
                    .style(button::danger)
                    .on_press(Message::ConfirmDeleteModal),
            ]
            .spacing(10),
        ]
        .spacing(12);

        let panel = container(form)
            .width(Length::Fixed(480.0))
            .padding(20)
            .style(style::modal_panel);

        container(panel)
            .width(Length::Fill)
            .height(Length::Fill)
            .center_x(Length::Fill)
            .center_y(Length::Fill)
            .style(style::modal_backdrop)
            .into()
    }

    fn view_settings_modal<'a>(&self, settings: &'a SettingsModalState) -> Element<'a, Message> {
        let mut form = column![
            text("Settings").size(18).color(style::TEXT_PRIMARY),
            column![
                text("Default Save Directory")
                    .size(12)
                    .color(style::TEXT_MUTED),
                text_input("Downloads folder", &settings.default_dir)
                    .on_input(Message::SettingsDirChanged)
                    .padding(8)
                    .size(13),
            ]
            .spacing(4),
            row![
                column![
                    text("Default Connections (1-32)")
                        .size(12)
                        .color(style::TEXT_MUTED),
                    text_input("8", &settings.default_connections)
                        .on_input(Message::SettingsConnectionsChanged)
                        .padding(8)
                        .size(13),
                ]
                .spacing(4)
                .width(Length::Fill),
                column![
                    text("Global Speed Limit (e.g. 10M, blank = unlimited)")
                        .size(12)
                        .color(style::TEXT_MUTED),
                    text_input("Unlimited", &settings.global_limit)
                        .on_input(Message::SettingsLimitChanged)
                        .padding(8)
                        .size(13),
                ]
                .spacing(4)
                .width(Length::Fill),
            ]
            .spacing(10),
            checkbox(
                "Minimize to system tray on close",
                settings.minimize_to_tray
            )
            .on_toggle(Message::SettingsMinimizeTrayToggled)
            .size(16)
            .text_size(13),
            checkbox(
                "Watch clipboard for download & video links",
                settings.watch_clipboard
            )
            .on_toggle(Message::SettingsWatchClipboardToggled)
            .size(16)
            .text_size(13),
            checkbox(
                "Start RustyDM with Windows (minimized to tray)",
                settings.start_with_windows
            )
            .on_toggle(Message::SettingsStartWithWindowsToggled)
            .size(16)
            .text_size(13),
            horizontal_rule(1),
            text("Browser Extension Integration")
                .size(14)
                .color(style::TEXT_PRIMARY),
        ]
        .spacing(10);

        if settings.detected_browsers.is_empty() {
            form = form.push(
                text("No supported browsers detected on standard install paths.")
                    .size(12)
                    .color(style::TEXT_MUTED),
            );
        } else {
            let mut browser_col = column![].spacing(6);
            for b in &settings.detected_browsers {
                let checked = settings.selected_browsers.contains(&b.kind);
                let label = format!(
                    "{} ({})",
                    b.name,
                    if b.integrated {
                        "Integrated"
                    } else {
                        "Not integrated"
                    }
                );
                let kind = b.kind;
                browser_col = browser_col.push(
                    checkbox(label, checked)
                        .on_toggle(move |v| Message::SettingsToggleBrowser(kind, v))
                        .size(15)
                        .text_size(13),
                );
            }
            form = form.push(browser_col);
        }

        form = form.push(
            column![
                text("Chrome / Edge Extension ID (optional — paste after loading unpacked)")
                    .size(11)
                    .color(style::TEXT_MUTED),
                text_input(
                    "e.g. abcdefghijklmnopqrstuvwxyzabcdef",
                    &settings.chrome_ext_id
                )
                .on_input(Message::SettingsChromeExtIdChanged)
                .padding(7)
                .size(12),
            ]
            .spacing(4),
        );

        let mut integrate_btn = button(text("Integrate Selected Browsers").size(12))
            .padding([7, 12])
            .style(button::primary);
        if !settings.tool_busy && !settings.detected_browsers.is_empty() {
            integrate_btn = integrate_btn.on_press(Message::IntegrateBrowsers);
        }

        let mut ext_folder_btn = button(text("Open Extension Folder").size(12))
            .padding([7, 12])
            .style(button::secondary);
        if settings.extension_dir.is_some() {
            ext_folder_btn = ext_folder_btn.on_press(Message::OpenExtensionFolder);
        }

        form = form.push(row![integrate_btn, ext_folder_btn].spacing(8));
        form = form.push(horizontal_rule(1));
        form = form.push(
            text("External Media Tools (yt-dlp & ffmpeg)")
                .size(14)
                .color(style::TEXT_PRIMARY),
        );

        let yt_status = if settings.tools.yt_dlp.is_some() {
            "Detected"
        } else {
            "Not found"
        };
        let ff_status = if settings.tools.ffmpeg.is_some() {
            "Detected"
        } else {
            "Not found"
        };

        let mut dl_yt_btn = button(
            text(if settings.tools.yt_dlp.is_some() {
                "Update yt-dlp"
            } else {
                "Download yt-dlp"
            })
            .size(12),
        )
        .padding([7, 12])
        .style(button::secondary);
        if !settings.tool_busy {
            dl_yt_btn = dl_yt_btn.on_press(Message::DownloadYtDlp);
        }

        let mut dl_ff_btn = button(
            text(if settings.tools.ffmpeg.is_some() {
                "Re-download ffmpeg"
            } else {
                "Download ffmpeg"
            })
            .size(12),
        )
        .padding([7, 12])
        .style(button::secondary);
        if !settings.tool_busy {
            dl_ff_btn = dl_ff_btn.on_press(Message::DownloadFfmpeg);
        }

        form = form.push(
            row![
                text(format!("yt-dlp: {yt_status}  •  ffmpeg: {ff_status}"))
                    .size(12)
                    .color(style::TEXT_MUTED),
                horizontal_space(),
                dl_yt_btn,
                dl_ff_btn,
            ]
            .spacing(8)
            .align_y(Alignment::Center),
        );

        if let Some(info) = &settings.info_message {
            form = form.push(text(info).size(12).color(style::SUCCESS));
        }
        if let Some(err) = &settings.error {
            form = form.push(text(err).size(12).color(style::DANGER));
        }

        form = form.push(
            row![
                horizontal_space(),
                button(text("Cancel").size(13))
                    .padding([8, 14])
                    .style(button::secondary)
                    .on_press(Message::CloseSettingsModal),
                button(text("Save").size(13))
                    .padding([8, 16])
                    .style(button::primary)
                    .on_press(Message::SaveSettings),
            ]
            .spacing(10),
        );

        let panel = container(scrollable(form))
            .width(Length::Fixed(560.0))
            .max_height(620.0)
            .padding(20)
            .style(style::modal_panel);

        container(panel)
            .width(Length::Fill)
            .height(Length::Fill)
            .center_x(Length::Fill)
            .center_y(Length::Fill)
            .style(style::modal_backdrop)
            .into()
    }
}

fn view_segment_strip<'a>(
    segments: &[SegmentProgress],
    status: &DownloadStatus,
) -> Element<'a, Message> {
    if segments.is_empty() {
        return Space::with_height(Length::Fixed(0.0)).into();
    }

    let mut strip = row![]
        .spacing(3)
        .width(Length::Fill)
        .height(Length::Fixed(5.0));
    for seg in segments.iter().take(16) {
        let len = seg.end.saturating_sub(seg.start);
        let done_bytes = seg.current.saturating_sub(seg.start).min(len);
        let frac = if len > 0 {
            ((done_bytes as f64 / len as f64) * 100.0).round() as u16
        } else if seg.done {
            100
        } else {
            0
        };
        let fill_portion = frac.max(1);
        let empty_portion = 100u16.saturating_sub(fill_portion);

        let fill_color = if seg.done || matches!(status, DownloadStatus::Completed) {
            style::SUCCESS
        } else if status.is_active() {
            style::ACCENT
        } else {
            style::WARNING
        };

        let seg_bar = if empty_portion == 0 {
            container(Space::with_width(Length::Fill))
                .width(Length::Fill)
                .height(Length::Fill)
                .style(style::segment_fill(fill_color))
        } else {
            container(
                row![
                    container(Space::with_width(Length::Fill))
                        .width(Length::FillPortion(fill_portion))
                        .height(Length::Fill)
                        .style(style::segment_fill(fill_color)),
                    Space::with_width(Length::FillPortion(empty_portion)),
                ]
                .width(Length::Fill)
                .height(Length::Fill),
            )
            .width(Length::Fill)
            .height(Length::Fill)
            .style(style::segment_track)
        };

        strip = strip.push(container(seg_bar).width(Length::Fill).height(Length::Fill));
    }

    strip.into()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct GuiSettings {
    default_save_dir: String,
    default_connections: u8,
    speed_limit_input: String,
    minimize_to_tray: bool,
    watch_clipboard: bool,
}

impl Default for GuiSettings {
    fn default() -> Self {
        let default_dir = dirs::download_dir()
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
            .to_string_lossy()
            .into_owned();
        Self {
            default_save_dir: default_dir,
            default_connections: 8,
            speed_limit_input: String::new(),
            minimize_to_tray: true,
            watch_clipboard: true,
        }
    }
}

fn gui_settings_path() -> PathBuf {
    dirs::data_local_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("rustydm")
        .join("gui-settings.json")
}

fn load_gui_settings() -> GuiSettings {
    let path = gui_settings_path();
    let Ok(bytes) = std::fs::read(&path) else {
        return GuiSettings::default();
    };
    let mut parsed = serde_json::from_slice::<GuiSettings>(&bytes).unwrap_or_default();
    parsed.default_connections = parsed.default_connections.clamp(1, 32);
    if parsed.default_save_dir.trim().is_empty() {
        parsed.default_save_dir = GuiSettings::default().default_save_dir;
    }
    parsed
}

fn save_gui_settings(settings: &GuiSettings) {
    let path = gui_settings_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(json) = serde_json::to_vec_pretty(settings) {
        let _ = std::fs::write(path, json);
    }
}

async fn init_engine(
    default_connections: u8,
    global_speed_limit_bps: Option<u64>,
) -> Result<EngineInitBundle, String> {
    let db_dir = dirs::data_local_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("rustydm");
    let db_path = db_dir.join("rustydm.redb");

    let engine = Arc::new(
        DownloadEngine::new(EngineConfig {
            db_path,
            default_connections: default_connections.clamp(1, 32),
            global_speed_limit_bps,
            ..EngineConfig::default()
        })
        .await
        .map_err(|e| e.to_string())?,
    );
    let records = engine.list().map_err(|e| e.to_string())?;

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let (prompt_tx, prompt_rx) = mpsc::channel(16);
    let ipc_engine = Arc::clone(&engine);
    tokio::spawn(async move {
        let endpoint = default_endpoint();
        if let Err(err) =
            IpcServer::serve_with_prompt(endpoint, ipc_engine, Some(prompt_tx), shutdown_rx).await
        {
            debug!(error = %err, "GUI embedded IPC listener inactive");
        }
    });

    Ok(EngineInitBundle {
        engine,
        records,
        ipc_shutdown: shutdown_tx,
        prompt_rx: Arc::new(Mutex::new(prompt_rx)),
    })
}

/// Event-driven progress stream: sleeps at 0% CPU when idle, and coalesces bursts
/// into ~55 ms (~18 FPS) batches while downloads are active.
fn throttled_progress_stream(
    engine: Arc<DownloadEngine>,
) -> impl futures_util::Stream<Item = Message> {
    enum StreamState {
        Init(Arc<DownloadEngine>),
        Listening(broadcast::Receiver<ProgressEvent>),
    }

    stream::unfold(Some(StreamState::Init(engine)), |state| async move {
        let mut rx = match state? {
            StreamState::Init(eng) => eng.subscribe(),
            StreamState::Listening(rx) => rx,
        };
        let first = loop {
            match rx.recv().await {
                Ok(ev) => break ev,
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => return None,
            }
        };

        let mut batch: HashMap<DownloadId, ProgressEvent> = HashMap::new();
        batch.insert(first.id, first);

        let deadline = tokio::time::Instant::now() + Duration::from_millis(55);
        loop {
            tokio::select! {
                res = rx.recv() => {
                    match res {
                        Ok(ev) => {
                            batch.insert(ev.id, ev);
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
                _ = tokio::time::sleep_until(deadline) => {
                    break;
                }
            }
        }

        let events: Vec<ProgressEvent> = batch.into_values().collect();
        Some((
            Message::ProgressBatch(events),
            Some(StreamState::Listening(rx)),
        ))
    })
}

fn restore_and_focus_window() -> Task<Message> {
    window::get_latest().then(|maybe_id| {
        if let Some(id) = maybe_id {
            Task::batch([
                window::change_mode(id, window::Mode::Windowed),
                window::gain_focus(id),
            ])
        } else {
            Task::none()
        }
    })
}

fn tray_event_stream(
    rx: Arc<Mutex<mpsc::Receiver<tray::TrayAction>>>,
) -> impl futures_util::Stream<Item = Message> {
    stream::unfold(Some(rx), |state| async move {
        let rx_arc = state?;
        let action = {
            let mut guard = rx_arc.lock().await;
            guard.recv().await
        };
        action.map(|act| (Message::TrayEvent(act), Some(rx_arc)))
    })
}

fn clipboard_event_stream(rx: ClipboardRx) -> impl futures_util::Stream<Item = Message> {
    stream::unfold(Some(rx), |state| async move {
        let rx_arc = state?;
        let item = {
            let mut guard = rx_arc.lock().await;
            guard.recv().await
        };
        item.map(|(url, cat)| (Message::ClipboardUrlDetected(url, cat), Some(rx_arc)))
    })
}

fn prompt_add_stream(rx: PromptRx) -> impl futures_util::Stream<Item = Message> {
    stream::unfold(Some(rx), |state| async move {
        let rx_arc = state?;
        let item = {
            let mut guard = rx_arc.lock().await;
            guard.recv().await
        };
        item.map(|params| (Message::IncomingPromptAdd(params), Some(rx_arc)))
    })
}

async fn pick_folder_dialog(initial: PathBuf) -> Option<PathBuf> {
    #[cfg(windows)]
    {
        tokio::task::spawn_blocking(move || {
            let escaped = initial.display().to_string().replace('\'', "''");
            let ps_script = format!(
                "Add-Type -AssemblyName System.Windows.Forms; \
                 $d = New-Object System.Windows.Forms.FolderBrowserDialog; \
                 $d.SelectedPath = '{escaped}'; \
                 if ($d.ShowDialog() -eq [System.Windows.Forms.DialogResult]::OK) {{ Write-Output $d.SelectedPath }}"
            );
            let out = std::process::Command::new("powershell.exe")
                .args(["-NoProfile", "-STA", "-Command", &ps_script])
                .output()
                .ok()?;
            if !out.status.success() {
                return None;
            }
            let selected = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if selected.is_empty() {
                None
            } else {
                Some(PathBuf::from(selected))
            }
        })
        .await
        .ok()
        .flatten()
    }

    #[cfg(not(windows))]
    {
        let _ = initial;
        None
    }
}

fn open_folder_in_shell(dir: &std::path::Path) {
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("explorer.exe").arg(dir).spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(dir).spawn();
    }
    #[cfg(all(not(windows), not(target_os = "macos")))]
    {
        let _ = std::process::Command::new("xdg-open").arg(dir).spawn();
    }
}

fn build_request_from_modal(
    modal: &AddModalState,
    default_conns: u8,
) -> Result<DownloadRequest, String> {
    let url = modal.url.trim().to_string();
    if url.is_empty() {
        return Err("URL cannot be empty".to_string());
    }
    let save_dir = if modal.save_dir.trim().is_empty() {
        return Err("Save directory cannot be empty".to_string());
    } else {
        PathBuf::from(modal.save_dir.trim())
    };
    let connections = if modal.connections.trim().is_empty() {
        default_conns
    } else {
        modal
            .connections
            .trim()
            .parse::<u8>()
            .ok()
            .filter(|&n| (1..=32).contains(&n))
            .ok_or_else(|| "Connections must be between 1 and 32".to_string())?
    };

    let checksum = if modal.checksum.trim().is_empty() {
        None
    } else {
        Some(ChecksumSpec::parse(&modal.checksum).map_err(|e| e.to_string())?)
    };

    let headers = parse_multiline_headers(&modal.headers.text())?;

    let mut req = DownloadRequest::new(url, save_dir);
    let fname = modal.filename.trim();
    if !fname.is_empty() {
        req.filename = Some(fname.to_string());
    }
    req.connections = Some(connections);
    req.headers = headers;
    req.checksum = checksum;
    req.category = if modal.is_media {
        DownloadCategory::VideoMedia
    } else {
        DownloadCategory::General
    };
    Ok(req)
}

fn parse_multiline_headers(raw: &str) -> Result<Vec<(String, String)>, String> {
    let mut out = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let (k, v) = trimmed
            .split_once(':')
            .ok_or_else(|| format!("Invalid header '{trimmed}', expected 'Key: Value'"))?;
        out.push((k.trim().to_string(), v.trim().to_string()));
    }
    Ok(out)
}

fn parse_optional_rate(input: &str) -> Result<Option<u64>, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }

    let split_idx = trimmed
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(trimmed.len());
    let num_part = &trimmed[..split_idx];
    let unit_part = trimmed[split_idx..].trim().to_ascii_lowercase();

    let value: u64 = num_part
        .parse()
        .map_err(|_| format!("Invalid speed limit '{input}'"))?;

    let mult: u64 = match unit_part.as_str() {
        "" | "b" | "bps" => 1,
        "k" | "kb" | "kib" => 1024,
        "m" | "mb" | "mib" => 1024 * 1024,
        "g" | "gb" | "gib" => 1024 * 1024 * 1024,
        _ => return Err(format!("Unsupported unit '{unit_part}'")),
    };

    value
        .checked_mul(mult)
        .map(|v| if v == 0 { None } else { Some(v) })
        .ok_or_else(|| "Speed limit overflow".to_string())
}

fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    const TB: f64 = GB * 1024.0;
    let b = bytes as f64;
    if b >= TB {
        format!("{:.2} TiB", b / TB)
    } else if b >= GB {
        format!("{:.2} GiB", b / GB)
    } else if b >= MB {
        format!("{:.2} MiB", b / MB)
    } else if b >= KB {
        format!("{:.1} KiB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

fn format_eta(seconds: u64) -> String {
    let h = seconds / 3600;
    let m = (seconds % 3600) / 60;
    let s = seconds % 60;
    if h > 0 {
        format!("{h:02}:{m:02}:{s:02}")
    } else {
        format!("{m:02}:{s:02}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_multiline_headers_cleanly() {
        let headers = parse_multiline_headers("Cookie: a=1\n\nReferer: https://ex.com").unwrap();
        assert_eq!(headers.len(), 2);
        assert_eq!(headers[0], ("Cookie".to_string(), "a=1".to_string()));
        assert!(parse_multiline_headers("InvalidLine").is_err());
    }

    #[test]
    fn parses_optional_rate_values() {
        assert_eq!(parse_optional_rate("").unwrap(), None);
        assert_eq!(parse_optional_rate("10M").unwrap(), Some(10 * 1024 * 1024));
        assert_eq!(parse_optional_rate("512K").unwrap(), Some(512 * 1024));
        assert!(parse_optional_rate("xyz").is_err());
    }

    #[test]
    fn formats_eta_strings() {
        assert_eq!(format_eta(65), "01:05");
        assert_eq!(format_eta(3661), "01:01:01");
    }

    #[test]
    fn gui_settings_json_roundtrip() {
        let s = GuiSettings {
            default_save_dir: r"D:\Downloads".to_string(),
            default_connections: 16,
            speed_limit_input: "25M".to_string(),
            minimize_to_tray: false,
            watch_clipboard: true,
        };
        let encoded = serde_json::to_vec(&s).unwrap();
        let decoded: GuiSettings = serde_json::from_slice(&encoded).unwrap();
        assert_eq!(decoded, s);
    }
}
