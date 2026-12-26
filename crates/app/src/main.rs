//! EasyTitle V0.1 —— macOS 本地字幕工具:视频/音频 → 本地识别 + 本地翻译 → SRT/VTT/TXT。
//! GUI 采用 GPUI 0.3 原生渲染;转换任务运行在独立线程，进度经 mpsc 回传主线程。

use std::{
    any::Any,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, TryRecvError},
    },
    thread,
    time::Duration,
};

mod browser;
mod queue;
mod queue_view;
use queue::{Item, Queue, Status};

use gpui::{
    Anchor, App, Bounds, ClickEvent, ClipboardItem, Context, Div, ExternalPaths, FontWeight,
    IntoElement, ParentElement, QuitMode, Render, SharedString, Subscription, Task,
    TitlebarOptions, Window, WindowBounds, WindowOptions, anchored, deferred, div, prelude::*, px,
    relative, rgb, rgba, size,
};
use gpui_platform::application;
use tr_core::{AsrChoice, DEFAULT_MT_BYTES, Format, Job, Mode, SOURCES, TARGETS};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
enum ThemeMode {
    #[default]
    System,
    Light,
    Dark,
}

impl ThemeMode {
    fn from_name(name: &str) -> Self {
        match name {
            "light" => Self::Light,
            "dark" => Self::Dark,
            _ => Self::System,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Light => "light",
            Self::Dark => "dark",
        }
    }

    fn appearance(self) -> Option<gpui::WindowAppearance> {
        match self {
            Self::System => None,
            Self::Light => Some(gpui::WindowAppearance::Light),
            Self::Dark => Some(gpui::WindowAppearance::Dark),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Palette {
    bg: u32,
    card: u32,
    border: u32,
    text: u32,
    label: u32,
    text_dim: u32,
    text_faint: u32,
    track: u32,
    teal: u32,
    teal_dark: u32,
    teal_button: u32,
    teal_button_hover: u32,
    teal_soft: u32,
    teal_border: u32,
    teal_tint: u32,
    teal_tint_strong: u32,
    teal_border_hover: u32,
    on_teal: u32,
    red: u32,
    red_soft: u32,
    red_border: u32,
    border_strong: u32,
    drop_border: u32,
    menu_border: u32,
    hover_bg: u32,
    seg_bg: u32,
    seg_hover: u32,
    chip_border: u32,
    disabled_bg: u32,
    disabled_text: u32,
}

// 浅色:暖白底色，湛青点缀。深色:暖炭灰底，明亮青绿点缀。
const LIGHT_PALETTE: Palette = Palette {
    bg: 0xF7F4EF,
    card: 0xFFFFFF,
    border: 0xE4DED2,
    text: 0x2A2620,
    label: 0x6B655B,
    text_dim: 0x736D62,
    text_faint: 0x797164,
    track: 0xEAE5DA,
    teal: 0x0F766E,
    teal_dark: 0x0C5F58,
    teal_button: 0x0F766E,
    teal_button_hover: 0x0C5F58,
    teal_soft: 0xEAF3F0,
    teal_border: 0xC5DBD5,
    teal_tint: 0x0F766E14,
    teal_tint_strong: 0x0F766E1F,
    teal_border_hover: 0x9DB8B2,
    on_teal: 0xFFFFFF,
    red: 0xA33A2B,
    red_soft: 0xF9EDEA,
    red_border: 0xE3C7C0,
    border_strong: 0xC8C0B2,
    drop_border: 0xDAD3C5,
    menu_border: 0xD9D2C4,
    hover_bg: 0xF3F0E9,
    seg_bg: 0xEDE8DF,
    seg_hover: 0xF4F1EA,
    chip_border: 0xDDD6C9,
    disabled_bg: 0xDCD6CA,
    disabled_text: 0x655E54,
};

const DARK_PALETTE: Palette = Palette {
    bg: 0x1A1917,
    card: 0x242320,
    border: 0x3A3732,
    text: 0xECE8E0,
    label: 0xB5AFA3,
    text_dim: 0xA8A296,
    text_faint: 0x8F897D,
    track: 0x35322D,
    teal: 0x2DB5A6,
    teal_dark: 0x4AD6C4,
    teal_button: 0x0F766E,
    teal_button_hover: 0x149184,
    teal_soft: 0x1D3632,
    teal_border: 0x2D5750,
    teal_tint: 0x2DB5A626,
    teal_tint_strong: 0x2DB5A633,
    teal_border_hover: 0x3E7E75,
    on_teal: 0xFFFFFF,
    red: 0xEE7B6B,
    red_soft: 0x3A2421,
    red_border: 0x6B3B34,
    border_strong: 0x5A554C,
    drop_border: 0x4A463F,
    menu_border: 0x45413B,
    hover_bg: 0x302E2A,
    seg_bg: 0x191816,
    seg_hover: 0x2E2C28,
    chip_border: 0x48443D,
    disabled_bg: 0x33302B,
    disabled_text: 0x8A8479,
};

fn palette(mode: ThemeMode, system: gpui::WindowAppearance) -> Palette {
    use gpui::WindowAppearance as W;
    let dark = match mode {
        ThemeMode::Light => false,
        ThemeMode::Dark => true,
        ThemeMode::System => matches!(system, W::Dark | W::VibrantDark),
    };
    if dark { DARK_PALETTE } else { LIGHT_PALETTE }
}

fn load_theme(path: &Path) -> ThemeMode {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .and_then(|value| value.get("theme")?.as_str().map(ThemeMode::from_name))
        .unwrap_or_default()
}

fn save_theme(path: &Path, mode: ThemeMode) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, format!("{{\"theme\":\"{}\"}}\n", mode.name()))
}

const MEDIA_EXTS: &[&str] = &[
    "mp4", "mkv", "mov", "avi", "webm", "m4v", "flv", "ts", "mp3", "wav", "m4a", "flac", "aac",
    "ogg", "opus", "aiff", "aif",
];
const DEFAULT_ASR: &str = "默认 · Cohere Transcribe 2 (2B) · Q8_0";
const NANO_ASR: &str = "默认 · Cohere Transcribe 2 (nano) · Q8_0";
const ASR_CHOICES: [AsrChoice; 2] = [AsrChoice::Cohere2B, AsrChoice::CohereNano];
const DEFAULT_MT: &str = "默认 · Hy-MT3-1.8B · Q8_0";
const DOWNLOAD_HINT: &str =
    "默认模型与 Hugging Face 共享缓存目录，已有模型自动复用，也可选本地 GGUF。";

/// 后台线程 → UI 线程的消息。
enum Msg {
    Progress(usize, String, f32),
    Done(usize, Result<PathBuf, String>),
    BatchFailed(String),
    BatchDone,
    Disconnected,
}

enum ModelMsg {
    Progress(String, f32),
    Done(Result<(), String>),
}

struct Onboarding {
    include_mt: bool,
    downloading: bool,
    cancelling: bool,
    stage: String,
    progress: f32,
    error: Option<String>,
    cancel: Option<Arc<AtomicBool>>,
    setup: Setup,
    copied: bool,
    /// Refreshes `setup`; ends when the onboarding is dropped.
    poll: Option<Task<()>>,
}

/// What the three setup steps show. Read from disk, so never during render.
#[derive(Default, PartialEq)]
struct Setup {
    asr_ready: bool,
    mt_ready: bool,
    chrome_enabled: bool,
    /// The extension version the host last heard from.
    seen: Option<String>,
}

impl Onboarding {
    fn new() -> Self {
        Self {
            include_mt: true,
            downloading: false,
            cancelling: false,
            stage: String::new(),
            progress: 0.0,
            error: None,
            cancel: None,
            setup: Setup::default(),
            copied: false,
            poll: None,
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Menu {
    Closed,
    Source,
    Target,
}

#[derive(Clone, Copy)]
enum Which {
    Source,
    Target,
}

impl Which {
    fn menu(self) -> Menu {
        match self {
            Which::Source => Menu::Source,
            Which::Target => Menu::Target,
        }
    }
}

#[derive(Clone, Copy)]
enum Pick {
    Media,
    Asr,
    Mt,
    OutDir,
}

struct AppView {
    queue: Queue,
    notice: Option<String>,
    source: &'static str,
    target: &'static str,
    mode: Mode,
    format: Format,
    menu: Menu,
    menu_close_guard: bool,
    advanced: bool,
    browser_error: Option<String>,
    extension: browser::Extension,
    asr_choice: AsrChoice,
    asr_model: Option<PathBuf>,
    mt_model: Option<PathBuf>,
    output_dir: Option<PathBuf>,
    asr_concurrency: usize,
    cancel: Option<Arc<AtomicBool>>,
    cancel_requested: bool,
    worker: Option<thread::JoinHandle<()>>,
    job_task: Option<Task<()>>,
    pick_task: Option<Task<()>>,
    onboarding: Option<Onboarding>,
    model_worker: Option<thread::JoinHandle<()>>,
    model_task: Option<Task<()>>,
    drag_hover: bool,
    theme: ThemeMode,
    theme_path: PathBuf,
    _appearance_sub: Subscription,
}

impl Drop for AppView {
    fn drop(&mut self) {
        if let Some(flag) = &self.cancel {
            flag.store(true, Ordering::Relaxed);
        }
        if let Some(ob) = &self.onboarding
            && let Some(flag) = &ob.cancel
        {
            flag.store(true, Ordering::Relaxed);
        }
        // Give the worker time to reap FFmpeg, CrispASR, curl or llama-server before exit.
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        if let Some(worker) = self.model_worker.take() {
            let _ = worker.join();
        }
    }
}

impl AppView {
    fn new(theme: ThemeMode, theme_path: PathBuf, window: &Window, cx: &mut Context<Self>) -> Self {
        let _appearance_sub = window.observe_window_appearance(|window, _| window.refresh());
        let extension = std::env::current_exe()
            .map(|exe| {
                let source = browser::extension_source(&exe);
                browser::install_extension(source.as_deref(), &tr_core::data_dir())
            })
            .unwrap_or_default();
        if let Some(err) = &extension.error {
            eprintln!("{err}");
        }
        let mut view = Self {
            extension,
            theme,
            theme_path,
            _appearance_sub,
            queue: Queue::default(),
            notice: None,
            source: "auto",
            target: "zh",
            mode: Mode::Translated,
            format: Format::Srt,
            menu: Menu::Closed,
            menu_close_guard: false,
            advanced: false,
            browser_error: None,
            asr_choice: initial_asr_choice(),
            asr_model: None,
            mt_model: None,
            output_dir: None,
            asr_concurrency: 0,
            cancel: None,
            cancel_requested: false,
            worker: None,
            job_task: None,
            pick_task: None,
            onboarding: None,
            model_worker: None,
            model_task: None,
            drag_hover: false,
        };
        if tr_core::should_show_onboarding() {
            Self::open_onboarding(&mut view, cx);
        }
        view
    }

    fn palette(&self, cx: &App) -> Palette {
        palette(self.theme, cx.window_appearance())
    }

    fn set_theme(&mut self, mode: ThemeMode, cx: &mut Context<Self>) {
        self.theme = mode;
        cx.set_window_appearance(mode.appearance());
        if let Err(err) = save_theme(&self.theme_path, mode) {
            eprintln!("保存主题设置失败：{err}");
        }
        cx.notify();
    }

    fn enqueue(&mut self, paths: impl IntoIterator<Item = PathBuf>, cx: &mut Context<Self>) {
        let mut skipped = 0;
        for path in paths {
            if !path.is_file() || !self.queue.push(path) {
                skipped += 1;
            }
        }
        self.notice =
            (skipped > 0).then(|| format!("已跳过 {skipped} 项重复文件、文件夹或无效路径。"));
        self.menu = Menu::Closed;
        cx.notify();
    }

    fn pick(&mut self, kind: Pick, cx: &mut Context<Self>) {
        let task = cx.spawn(async move |this, cx| {
            let dialog = match kind {
                Pick::Media => rfd::AsyncFileDialog::new()
                    .set_title("选择视频或音频文件")
                    .add_filter("媒体文件", MEDIA_EXTS)
                    .add_filter("所有文件", &["*"]),
                Pick::Asr | Pick::Mt => rfd::AsyncFileDialog::new()
                    .set_title("选择 GGUF 模型文件")
                    .add_filter("GGUF 模型", &["gguf"])
                    .add_filter("所有文件", &["*"]),
                Pick::OutDir => rfd::AsyncFileDialog::new().set_title("选择输出目录"),
            };
            let picked = cx
                .background_executor()
                .spawn(async move {
                    match kind {
                        Pick::Media => dialog.pick_files().await.unwrap_or_default(),
                        Pick::OutDir => dialog.pick_folder().await.into_iter().collect(),
                        _ => dialog.pick_file().await.into_iter().collect(),
                    }
                })
                .await;
            if !picked.is_empty() {
                this.update(cx, |v, cx| {
                    let mut paths = picked.iter().map(|handle| handle.path().to_path_buf());
                    match kind {
                        Pick::Media => v.enqueue(paths, cx),
                        _ if v.queue.running().is_some() => return,
                        Pick::Asr => v.asr_model = paths.next(),
                        Pick::Mt => v.mt_model = paths.next(),
                        Pick::OutDir => v.output_dir = paths.next(),
                    }
                    cx.notify();
                })
                .ok();
            }
        });
        self.pick_task = Some(task);
    }

    fn start(&mut self, cx: &mut Context<Self>) {
        let Some(mut rx) = self.begin_batch() else {
            return;
        };
        self.notice = None;
        cx.notify();
        self.job_task = Some(cx.spawn(async move |this, cx| {
            loop {
                let msg = match rx.try_recv() {
                    Ok(msg) => msg,
                    Err(TryRecvError::Empty) => {
                        cx.background_executor()
                            .timer(Duration::from_millis(60))
                            .await;
                        continue;
                    }
                    Err(TryRecvError::Disconnected) => Msg::Disconnected,
                };
                match msg {
                    Msg::Progress(id, stage, progress) => {
                        if this
                            .update(cx, |v, cx| {
                                if !v.cancel_requested {
                                    v.queue.update_progress(id, stage, progress);
                                    cx.notify();
                                }
                            })
                            .is_err()
                        {
                            return;
                        }
                    }
                    Msg::Done(id, result) => {
                        if this
                            .update(cx, |v, cx| {
                                let stopped = v.cancel_requested;
                                v.queue.finish(id, result, stopped);
                                cx.notify();
                            })
                            .is_err()
                        {
                            return;
                        }
                    }
                    Msg::BatchFailed(error) => {
                        if this
                            .update(cx, |v, cx| {
                                let stopped = v.cancel_requested;
                                let ids: Vec<usize> =
                                    v.queue.running_items().map(|item| item.id).collect();
                                for id in ids {
                                    v.queue.finish(id, Err(error.clone()), stopped);
                                }
                                cx.notify();
                            })
                            .is_err()
                        {
                            return;
                        }
                    }
                    Msg::Disconnected => {
                        let _ = this.update(cx, |v, cx| {
                            let stopped = v.cancel_requested;
                            let ids: Vec<usize> =
                                v.queue.running_items().map(|item| item.id).collect();
                            for id in ids {
                                v.queue.finish(id, Err("后台任务意外退出".into()), stopped);
                            }
                            v.finish_batch();
                            cx.notify();
                        });
                        return;
                    }
                    Msg::BatchDone => {
                        let next = this.update(cx, |v, cx| {
                            let stopped = v.cancel_requested;
                            v.finish_batch();
                            cx.notify();
                            if stopped { None } else { v.begin_batch() }
                        });
                        match next {
                            Ok(Some(next)) => rx = next,
                            Ok(None) => return,
                            Err(_) => return,
                        }
                    }
                }
            }
        }));
    }

    fn begin_batch(&mut self) -> Option<mpsc::Receiver<Msg>> {
        let count = self.queue.pending();
        if count == 0 {
            return None;
        }
        self.menu = Menu::Closed;
        let mut jobs = Vec::with_capacity(count);
        while let Some((id, input)) = self.queue.start_next(count) {
            let job = tr_core::prepare_job(&Job {
                input,
                source: self.source.to_string(),
                target: self.target.to_string(),
                mode: self.mode,
                format: self.format,
                output_dir: self.output_dir.clone(),
                asr_model: self.asr_model.clone(),
                mt_model: self.mt_model.clone(),
            });
            jobs.push((id, job));
        }
        let concurrency = if self.asr_concurrency == 0 {
            self.auto_asr_concurrency()
        } else {
            self.asr_concurrency
        };
        let asr_choice = self.asr_choice;
        let cancel = Arc::new(AtomicBool::new(false));
        self.cancel = Some(cancel.clone());
        self.cancel_requested = false;

        let (tx, rx) = mpsc::channel::<Msg>();
        self.worker = Some(thread::spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                run_batch(jobs, asr_choice, concurrency, cancel.clone(), tx.clone())
            }));
            match result {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    let _ = tx.send(Msg::BatchFailed(error));
                }
                Err(panicked) => {
                    let _ = tx.send(Msg::BatchFailed(panic_message(&panicked)));
                }
            }
            let _ = tx.send(Msg::BatchDone);
        }));
        Some(rx)
    }

    fn finish_batch(&mut self) {
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        self.cancel = None;
        self.cancel_requested = false;
    }

    fn auto_asr_concurrency(&self) -> usize {
        let bytes = self
            .asr_model
            .as_ref()
            .and_then(|path| path.metadata().ok())
            .map(|metadata| metadata.len())
            .unwrap_or(self.asr_choice.bytes());
        tr_core::sys_mem::recommended_asr_concurrency(bytes, false)
    }

    fn cancel_job(&mut self, cx: &mut Context<Self>) {
        if let Some(flag) = &self.cancel
            && !flag.load(Ordering::Relaxed)
        {
            flag.store(true, Ordering::Relaxed);
            self.cancel_requested = true;
            let ids: Vec<usize> = self.queue.running_items().map(|item| item.id).collect();
            for id in ids {
                let progress = self
                    .queue
                    .items
                    .iter()
                    .find(|item| item.id == id)
                    .map(|item| item.progress)
                    .unwrap_or(0.0);
                self.queue
                    .update_progress(id, "正在取消，等待任务结束…".into(), progress);
            }
            cx.notify();
        }
    }

    fn reveal_item(&self, id: usize) {
        if let Some(Item {
            status: Status::Done(path),
            ..
        }) = self.queue.items.iter().find(|i| i.id == id)
        {
            let _ = Command::new("open").arg("-R").arg(path).spawn();
        }
    }

    fn show_error(&mut self, id: usize, cx: &mut Context<Self>) {
        if let Some(Item {
            input,
            status: Status::Failed(error),
            ..
        }) = self.queue.items.iter().find(|i| i.id == id)
        {
            self.notice = Some(format!("{}\n{error}", input.display()));
            cx.notify();
        }
    }

    fn remove_item(&mut self, id: usize, cx: &mut Context<Self>) {
        self.queue.remove(id);
        self.notice = None;
        cx.notify();
    }

    fn retry_item(&mut self, id: usize, cx: &mut Context<Self>) {
        self.notice = (!self.queue.retry(id)).then(|| "该文件已在队列中。".to_owned());
        cx.notify();
    }

    fn clear_finished(&mut self, cx: &mut Context<Self>) {
        self.queue.clear_finished();
        cx.notify();
    }

    fn clear_queue(&mut self, cx: &mut Context<Self>) {
        self.queue.clear();
        self.notice = None;
        cx.notify();
    }

    fn pick_mode(this: &mut Self, i: usize, _cx: &mut Context<Self>) {
        if let Some(mode) = [Mode::Original, Mode::Translated, Mode::Bilingual].get(i) {
            this.mode = *mode;
        }
    }

    fn pick_format(this: &mut Self, i: usize, _cx: &mut Context<Self>) {
        if let Some(format) = [Format::Srt, Format::Vtt, Format::Txt].get(i) {
            this.format = *format;
        }
    }

    fn pick_asr_concurrency(this: &mut Self, i: usize, _cx: &mut Context<Self>) {
        if i <= 3 {
            this.asr_concurrency = i;
        }
    }

    fn pick_asr_choice(this: &mut Self, i: usize, _cx: &mut Context<Self>) {
        if this.onboarding.as_ref().is_some_and(|ob| ob.downloading) {
            return;
        }
        if let Some(choice) = ASR_CHOICES.get(i) {
            this.asr_choice = *choice;
            this.refresh_setup();
        }
    }

    fn asr_choice_control(&mut self, cx: &mut Context<Self>) -> Div {
        let p = self.palette(cx);
        let selected = ASR_CHOICES
            .iter()
            .position(|c| *c == self.asr_choice)
            .unwrap_or(0);
        Self::control_col(
            p,
            "识别模型档位",
            self.segmented(
                "asr-choice-seg",
                &["2B（默认）· 2.31 GB", "nano（更快更省内存）· 0.50 GB"],
                selected,
                Self::pick_asr_choice,
                cx,
            ),
        )
    }

    fn open_asr(this: &mut Self, cx: &mut Context<Self>) {
        this.pick(Pick::Asr, cx);
    }

    fn open_mt(this: &mut Self, cx: &mut Context<Self>) {
        this.pick(Pick::Mt, cx);
    }

    fn open_out(this: &mut Self, cx: &mut Context<Self>) {
        this.pick(Pick::OutDir, cx);
    }

    fn reset_asr(this: &mut Self, cx: &mut Context<Self>) {
        this.asr_model = None;
        cx.notify();
    }

    fn reset_mt(this: &mut Self, cx: &mut Context<Self>) {
        this.mt_model = None;
        cx.notify();
    }

    fn reset_out(this: &mut Self, cx: &mut Context<Self>) {
        this.output_dir = None;
        cx.notify();
    }

    fn toggle_browser(this: &mut Self, cx: &mut Context<Self>) {
        let result = match (browser::base_dir(), std::env::current_exe()) {
            (Some(base), _) if browser::is_enabled(&base) => browser::disable(&base),
            (Some(base), Ok(exe)) => browser::enable(&base, &exe),
            _ => Err("无法确定用户目录或程序位置。".into()),
        };
        this.browser_error = result.err();
        this.refresh_setup();
        cx.notify();
    }

    fn browser_section(&mut self, cx: &mut Context<Self>) -> Div {
        let p = self.palette(cx);
        let enabled = browser::base_dir().is_some_and(|base| browser::is_enabled(&base));
        div()
            .flex()
            .flex_col()
            .gap_1p5()
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(div().text_sm().text_color(rgb(p.label)).child("浏览器字幕"))
                    .child(
                        div()
                            .flex_grow(1.)
                            .text_sm()
                            .when(enabled, |el| el.text_color(rgb(p.teal_dark)))
                            .when(!enabled, |el| el.text_color(rgb(p.text_dim)))
                            .child(if enabled {
                                "Chrome · 已启用"
                            } else {
                                "Chrome · 未启用"
                            }),
                    )
                    .child(self.chip(
                        "browser-toggle",
                        if enabled { "停用" } else { "启用" },
                        Self::toggle_browser,
                        cx,
                    )),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(p.text_faint))
                            .child("安装或重新加载扩展"),
                    )
                    .child(self.chip("browser-setup", "安装引导", Self::open_onboarding, cx)),
            )
            .when_some(self.browser_error.clone(), |el, msg| {
                el.child(div().text_xs().text_color(rgb(p.red)).child(msg))
            })
    }

    fn set_lang(&mut self, which: Which, code: &'static str, cx: &mut Context<Self>) {
        if self.queue.running().is_some() {
            return;
        }
        match which {
            Which::Source => self.source = code,
            Which::Target => self.target = code,
        }
        cx.notify();
    }

    fn open_onboarding(this: &mut Self, cx: &mut Context<Self>) {
        if this.model_worker.is_some() {
            return;
        }
        let mut ob = Onboarding::new();
        ob.poll = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                let updated = this.update(cx, |v, cx| {
                    if v.refresh_setup() {
                        cx.notify();
                    }
                });
                if updated.is_err() {
                    return;
                }
            }
        }));
        this.onboarding = Some(ob);
        this.menu = Menu::Closed;
        this.refresh_setup();
        cx.notify();
    }

    /// Re-reads the state behind the setup steps; true if it changed.
    fn refresh_setup(&mut self) -> bool {
        let Some(ob) = &mut self.onboarding else {
            return false;
        };
        let setup = Setup {
            asr_ready: tr_core::cached_asr(self.asr_choice).is_some(),
            mt_ready: tr_core::cached_mt().is_some(),
            chrome_enabled: browser::base_dir().is_some_and(|base| browser::is_enabled(&base)),
            seen: tr_core::extension_seen(&tr_core::data_dir()),
        };
        let changed = ob.setup != setup;
        ob.setup = setup;
        changed
    }

    fn reveal_extension(this: &mut Self, cx: &mut Context<Self>) {
        if let Some(dir) = &this.extension.dir {
            cx.reveal_path(dir);
        }
    }

    fn copy_extensions_url(this: &mut Self, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string("chrome://extensions".into()));
        if let Some(ob) = &mut this.onboarding {
            ob.copied = true;
        }
        cx.notify();
    }

    /// Leaves without recording it, so the next start offers the setup again.
    fn postpone_onboarding(&mut self, cx: &mut Context<Self>) {
        if self.onboarding.as_ref().is_some_and(|ob| ob.downloading) {
            return;
        }
        self.onboarding = None;
        cx.notify();
    }

    fn dismiss_onboarding(&mut self, cx: &mut Context<Self>) {
        if self.onboarding.as_ref().is_some_and(|ob| ob.downloading) {
            return;
        }
        if let Err(err) = tr_core::complete_onboarding() {
            self.notice = Some(format!("无法保存引导状态：{err:#}"));
        }
        self.onboarding = None;
        self.menu = Menu::Closed;
        cx.notify();
    }

    fn toggle_onboarding_mt(&mut self, cx: &mut Context<Self>) {
        if let Some(ob) = &mut self.onboarding
            && !ob.downloading
        {
            ob.include_mt = !ob.include_mt;
            cx.notify();
        }
    }

    fn cancel_onboarding_download(&mut self, cx: &mut Context<Self>) {
        if let Some(ob) = &mut self.onboarding
            && ob.downloading
            && !ob.cancelling
        {
            if let Some(flag) = &ob.cancel {
                flag.store(true, Ordering::Relaxed);
            }
            ob.cancelling = true;
            ob.stage = "正在取消下载…".to_owned();
            cx.notify();
        }
    }

    fn finish_model_download(&mut self, result: Result<(), String>, cx: &mut Context<Self>) {
        if let Some(worker) = self.model_worker.take() {
            let _ = worker.join();
        }
        let Some(ob) = &mut self.onboarding else {
            cx.notify();
            return;
        };
        ob.cancel = None;
        ob.downloading = false;
        match result {
            Ok(()) => {
                // Stays open for the browser steps.
                if let Err(err) = tr_core::complete_onboarding() {
                    self.notice = Some(format!("无法保存引导状态：{err:#}"));
                }
                ob.cancelling = false;
                ob.progress = 0.0;
                ob.stage.clear();
                ob.error = None;
                self.refresh_setup();
            }
            Err(err) => {
                let cancelled = ob.cancelling || err.contains("已取消");
                ob.cancelling = false;
                ob.progress = 0.0;
                ob.stage.clear();
                ob.error = if cancelled { None } else { Some(err) };
            }
        }
        cx.notify();
    }

    fn start_onboarding_download(&mut self, cx: &mut Context<Self>) {
        let Some(ob) = &self.onboarding else {
            return;
        };
        if ob.downloading || self.model_worker.is_some() {
            return;
        }
        let need_mt = ob.include_mt;
        let choice = self.asr_choice;
        if tr_core::cached_asr(choice).is_some() && (!need_mt || tr_core::cached_mt().is_some()) {
            let _ = tr_core::complete_onboarding();
            self.refresh_setup();
            cx.notify();
            return;
        }

        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = cancel.clone();
        let (tx, rx) = mpsc::channel::<ModelMsg>();
        self.model_worker = Some(thread::spawn(move || {
            let report = |stage: &str, progress: f32| {
                let _ = tx.send(ModelMsg::Progress(stage.to_string(), progress));
            };
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                ensure_chosen_models(choice, need_mt, &worker_cancel, &report)
            }))
            .map_err(|panic| panic_message(&panic))
            .and_then(|r| r);
            let _ = tx.send(ModelMsg::Done(result));
        }));

        if let Some(ob) = &mut self.onboarding {
            ob.downloading = true;
            ob.cancelling = false;
            ob.error = None;
            ob.progress = 0.0;
            ob.stage = "正在连接下载服务器…".to_owned();
            ob.cancel = Some(cancel);
        }
        cx.notify();

        self.model_task = Some(cx.spawn(async move |this, cx| {
            loop {
                match rx.try_recv() {
                    Ok(ModelMsg::Progress(stage, progress)) => {
                        if this
                            .update(cx, |v, cx| {
                                if let Some(ob) = &mut v.onboarding
                                    && !ob.cancelling
                                {
                                    ob.stage = stage;
                                    ob.progress = progress;
                                }
                                cx.notify();
                            })
                            .is_err()
                        {
                            return;
                        }
                    }
                    Ok(ModelMsg::Done(result)) => {
                        let _ = this.update(cx, |v, cx| v.finish_model_download(result, cx));
                        return;
                    }
                    Err(TryRecvError::Empty) => {
                        cx.background_executor()
                            .timer(Duration::from_millis(100))
                            .await;
                    }
                    Err(TryRecvError::Disconnected) => {
                        let _ = this.update(cx, |v, cx| {
                            v.finish_model_download(Err("下载线程意外退出".into()), cx)
                        });
                        return;
                    }
                }
            }
        }));
    }

    fn onboarding_view(&mut self, cx: &mut Context<Self>) -> Div {
        let p = self.palette(cx);
        let Some(ob) = &self.onboarding else {
            return div();
        };
        let (downloading, cancelling, include_mt, progress, stage, error) = (
            ob.downloading,
            ob.cancelling,
            ob.include_mt,
            ob.progress.clamp(0.0, 1.0),
            ob.stage.clone(),
            ob.error.clone(),
        );
        let (asr_ready, mt_ready) = (ob.setup.asr_ready, ob.setup.mt_ready);
        let chrome_enabled = ob.setup.chrome_enabled;
        let copied = ob.copied;
        let seen = ob.setup.seen.is_some();
        // An older extension than the one shipped here needs a reload.
        let outdated =
            seen && self.extension.version.is_some() && ob.setup.seen != self.extension.version;
        let models_done = asr_ready && mt_ready;
        let all_done = models_done && chrome_enabled && seen && !outdated;
        let need_asr = !asr_ready;
        let need_mt = include_mt && !mt_ready;
        let remaining_bytes = (if need_asr { self.asr_choice.bytes() } else { 0 })
            + (if need_mt { DEFAULT_MT_BYTES } else { 0 });
        let pct = (progress * 100.).round() as u32;
        let go_label = if need_asr && need_mt {
            format!("下载全部模型（{}）", gb_text(remaining_bytes))
        } else if need_asr {
            format!("下载识别模型（{}）", gb_text(remaining_bytes))
        } else {
            format!("下载翻译模型（{}）", gb_text(remaining_bytes))
        };

        let model_row = |title: &'static str, sub: &'static str, ready: bool, pending: bool| {
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_3()
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            div()
                                .text_sm()
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(title),
                        )
                        .child(div().text_xs().text_color(rgb(p.text_dim)).child(sub)),
                )
                .child(
                    div()
                        .px_2p5()
                        .py_1()
                        .rounded_full()
                        .text_xs()
                        .when(ready, |el| {
                            el.bg(rgb(p.teal_soft))
                                .text_color(rgb(p.teal_dark))
                                .child("已就绪")
                        })
                        .when(!ready && pending, |el| {
                            el.bg(rgba(p.teal_tint))
                                .text_color(rgb(p.teal_dark))
                                .child("待下载")
                        })
                        .when(!ready && !pending, |el| {
                            el.text_color(rgb(p.text_faint)).child("暂不下载")
                        }),
                )
        };

        let step = |title: &'static str, done: bool, state: &'static str| {
            div()
                .w_full()
                .flex()
                .flex_col()
                .gap_1p5()
                .px_3()
                .py_2()
                .rounded_xl()
                .bg(rgb(p.card))
                .border_1()
                .border_color(rgb(p.border))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(div().font_weight(FontWeight::BOLD).child(title))
                        .child(
                            div()
                                .px_2p5()
                                .py_0p5()
                                .rounded_full()
                                .text_xs()
                                .when(done, |el| {
                                    el.bg(rgb(p.teal_soft)).text_color(rgb(p.teal_dark))
                                })
                                .when(!done, |el| el.text_color(rgb(p.text_dim)))
                                .child(state),
                        ),
                )
        };

        let mut card = step(
            "1  下载模型",
            models_done,
            if models_done {
                "已完成"
            } else {
                "未完成"
            },
        )
        .child(model_row(
            "语音识别模型",
            match self.asr_choice {
                AsrChoice::Cohere2B => "Cohere Transcribe 2 (2B) · Q8_0 · 识别音频中的人声",
                AsrChoice::CohereNano => "Cohere Transcribe 2 (nano) · Q8_0 · 识别音频中的人声",
            },
            asr_ready,
            need_asr,
        ))
        .child(
            self.segmented(
                "asr-choice-seg",
                &["2B（默认）· 2.31 GB", "nano（更快更省内存）· 0.50 GB"],
                ASR_CHOICES
                    .iter()
                    .position(|c| *c == self.asr_choice)
                    .unwrap_or(0),
                Self::pick_asr_choice,
                cx,
            ),
        );

        if !mt_ready {
            card = card
                .child(div().h(px(1.)).bg(rgb(p.border)))
                .child(model_row(
                    "翻译模型",
                    "Hy-MT3-1.8B · Q8_0 · 译文与双语字幕所需",
                    mt_ready,
                    need_mt,
                ));
            let toggle = div()
                .id("onb-toggle-mt")
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .text_sm()
                .child(
                    div()
                        .size(px(18.))
                        .flex_shrink_0()
                        .rounded_sm()
                        .border_1()
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(12.))
                        .when(include_mt, |el| {
                            el.bg(rgb(p.teal_button))
                                .border_color(rgb(p.teal_button))
                                .text_color(rgb(p.on_teal))
                                .child("✓")
                        })
                        .when(!include_mt, |el| {
                            el.bg(rgb(p.card)).border_color(rgb(p.border_strong))
                        }),
                )
                .child("同时下载翻译模型（推荐）");
            card = card.child(if downloading {
                toggle.opacity(0.6)
            } else {
                toggle
                    .cursor_pointer()
                    .hover(|el| el.text_color(rgb(p.teal_dark)))
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                        this.toggle_onboarding_mt(cx);
                    }))
            });
        }

        if downloading {
            card = card.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .p_3()
                    .rounded_lg()
                    .border_1()
                    .border_color(rgb(p.teal_border))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(div().text_sm().min_w(px(0.)).truncate().child(
                                if stage.is_empty() {
                                    "正在下载…".to_owned()
                                } else {
                                    stage
                                },
                            ))
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(rgb(p.teal))
                                    .child(format!("{pct}%")),
                            ),
                    )
                    .child(
                        div()
                            .w_full()
                            .h(px(6.))
                            .rounded_full()
                            .bg(rgb(p.track))
                            .flex()
                            .items_center()
                            .child(
                                div()
                                    .h_full()
                                    .w(relative(progress))
                                    .rounded_full()
                                    .bg(rgb(p.teal)),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(p.text_faint))
                                    .child("下载中断后可重新点击下载，已完成的模型会自动复用"),
                            )
                            .child(
                                div()
                                    .id("onb-cancel")
                                    .px_3()
                                    .py_1()
                                    .rounded_md()
                                    .border_1()
                                    .border_color(rgb(p.border))
                                    .text_xs()
                                    .when(!cancelling, |el| {
                                        el.cursor_pointer()
                                            .text_color(rgb(p.text_dim))
                                            .hover(|e| {
                                                e.border_color(rgb(p.red)).text_color(rgb(p.red))
                                            })
                                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                                this.cancel_onboarding_download(cx);
                                            }))
                                    })
                                    .when(cancelling, |el| el.text_color(rgb(p.text_faint)))
                                    .child(if cancelling {
                                        "正在取消…"
                                    } else {
                                        "取消下载"
                                    }),
                            ),
                    ),
            );
        } else {
            if let Some(err) = error {
                card = card.child(
                    div()
                        .w_full()
                        .p_3()
                        .rounded_lg()
                        .border_1()
                        .border_color(rgb(p.red_border))
                        .bg(rgb(p.red_soft))
                        .text_sm()
                        .text_color(rgb(p.red))
                        .child(err),
                );
            }
            if remaining_bytes > 0 {
                card = card.child(
                    div()
                        .id("onb-go")
                        .w_full()
                        .h(px(36.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded_lg()
                        .bg(rgb(p.teal_button))
                        .text_color(rgb(p.on_teal))
                        .font_weight(FontWeight::SEMIBOLD)
                        .cursor_pointer()
                        .hover(|el| el.bg(rgb(p.teal_button_hover)))
                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.start_onboarding_download(cx);
                        }))
                        .child(go_label),
                );
            }
        }

        let hint = |text: String| div().text_xs().text_color(rgb(p.text_dim)).child(text);
        let mut chrome = step(
            "2  启用 Chrome 支持",
            chrome_enabled,
            if chrome_enabled {
                "已启用"
            } else {
                "未启用"
            },
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_2()
                .child(hint("让 Chrome 扩展可以调用本机的识别与翻译。".into()))
                .when(!chrome_enabled, |el| {
                    el.child(self.chip("onb-enable", "启用", Self::toggle_browser, cx))
                }),
        );
        if let Some(msg) = self.browser_error.clone() {
            chrome = chrome.child(div().text_xs().text_color(rgb(p.red)).child(msg));
        }

        let mut load = step(
            "3  加载扩展",
            seen && !outdated,
            if seen { "已连接过" } else { "未连接" },
        )
        .child(hint(
            "在 Chrome 打开 chrome://extensions，开启右上角「开发者模式」，把访达中的 extension 文件夹拖进去。"
                .into(),
        ));
        if outdated {
            load = load.child(
                div()
                    .text_xs()
                    .text_color(rgb(p.red))
                    .child("请在 chrome://extensions 点重新加载"),
            );
        }
        if let Some(err) = self.extension.error.clone() {
            load = load.child(div().text_xs().text_color(rgb(p.red)).child(err));
        }
        let mut actions = div().flex().flex_row().gap_2();
        if self.extension.dir.is_some() {
            actions =
                actions.child(self.chip("onb-reveal", "在访达中显示", Self::reveal_extension, cx));
        }
        load = load.child(actions.child(self.chip(
            "onb-copy",
            if copied {
                "已复制 chrome://extensions"
            } else {
                "复制 chrome://extensions"
            },
            Self::copy_extensions_url,
            cx,
        )));

        let exit = |id: &'static str, label: &'static str| {
            div()
                .id(id)
                .flex_1()
                .h(px(36.))
                .flex()
                .items_center()
                .justify_center()
                .rounded_lg()
                .border_1()
                .border_color(rgb(p.border))
                .bg(rgb(p.card))
                .text_sm()
                .text_color(rgb(p.text_dim))
                .cursor_pointer()
                .hover(|el| el.border_color(rgb(p.teal)).text_color(rgb(p.teal_dark)))
                .child(label)
        };

        let mut panel = div()
            .w_full()
            .max_w(px(560.))
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .text_size(px(20.))
                            .font_weight(FontWeight::BOLD)
                            .child("三步开始使用"),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(p.text_dim))
                            .child("识别与翻译均在本机离线运行，不会上传你的音视频。"),
                    ),
            )
            .child(card)
            .child(chrome)
            .child(load);

        if all_done {
            panel = panel
                .child(
                    div()
                        .text_center()
                        .text_color(rgb(p.teal_dark))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child("打开任意视频即可"),
                )
                .child(
                    div()
                        .id("onb-done")
                        .w_full()
                        .h(px(36.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded_lg()
                        .bg(rgb(p.teal_button))
                        .text_color(rgb(p.on_teal))
                        .font_weight(FontWeight::SEMIBOLD)
                        .cursor_pointer()
                        .hover(|el| el.bg(rgb(p.teal_button_hover)))
                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.dismiss_onboarding(cx);
                        }))
                        .child("完成，开始使用"),
                );
        } else if !downloading {
            panel = panel.child(
                div()
                    .flex()
                    .flex_row()
                    .gap_3()
                    .child(exit("onb-later", "稍后再说").on_click(cx.listener(
                        |this, _: &ClickEvent, _, cx| {
                            this.postpone_onboarding(cx);
                        },
                    )))
                    .child(exit("onb-local", "只处理本地文件").on_click(cx.listener(
                        |this, _: &ClickEvent, _, cx| {
                            this.dismiss_onboarding(cx);
                        },
                    ))),
            );
        }

        panel.child(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .text_xs()
                .text_color(rgb(p.text_faint))
                .child(format!(
                    "缓存目录（与 Hugging Face 共享）：{}",
                    tr_core::model_cache_dir().display()
                ))
                .child("已有的 Hugging Face 缓存模型会自动复用；也可在「高级设置」选择本地 GGUF。"),
        )
    }

    fn header(&self, cx: &mut Context<Self>) -> Div {
        let p = self.palette(cx);
        let mut theme_seg = div()
            .flex()
            .flex_row()
            .gap_1()
            .p_1()
            .rounded_md()
            .bg(rgb(p.seg_bg));
        for (idx, (mode, label)) in [
            (ThemeMode::System, "跟随系统"),
            (ThemeMode::Light, "浅色"),
            (ThemeMode::Dark, "深色"),
        ]
        .into_iter()
        .enumerate()
        {
            let selected = self.theme == mode;
            theme_seg = theme_seg.child(
                div()
                    .id(("theme-seg", idx))
                    .px_2p5()
                    .py_1()
                    .rounded_sm()
                    .text_xs()
                    .cursor_pointer()
                    .when(selected, |el| {
                        el.bg(rgb(p.card))
                            .shadow_sm()
                            .text_color(rgb(p.teal))
                            .font_weight(FontWeight::SEMIBOLD)
                    })
                    .when(!selected, |el| {
                        el.text_color(rgb(p.text_dim))
                            .hover(|el| el.bg(rgb(p.seg_hover)))
                    })
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.set_theme(mode, cx);
                    }))
                    .child(label),
            );
        }
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap_3()
            .child(
                div()
                    .size(px(38.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded_lg()
                    .bg(rgb(p.teal_button))
                    .text_size(px(18.))
                    .font_weight(FontWeight::BOLD)
                    .text_color(rgb(p.on_teal))
                    .child("E"),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .text_size(px(19.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("EasyTitle"),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(p.text_faint))
                            .child("本地视频字幕 · 识别与翻译"),
                    ),
            )
            .child(div().flex_grow(1.))
            .child(theme_seg)
    }

    fn drop_card(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = self.palette(cx);
        let hovering = self.drag_hover;
        let empty = self.queue.items.is_empty();
        let inner = if !empty {
            div()
                .text_sm()
                .font_weight(FontWeight::MEDIUM)
                .text_color(rgb(p.teal))
                .child("＋  拖入或点选更多音视频")
        } else {
            div()
                .flex()
                .flex_col()
                .items_center()
                .gap_1p5()
                .child(
                    div()
                        .text_base()
                        .text_color(rgb(p.text))
                        .child("拖入一个或多个视频、音频文件"),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(p.text_dim))
                        .child("支持 mp4、mkv、mov、mp3、wav 等常见格式"),
                )
                .child(
                    div()
                        .mt_1()
                        .px_4()
                        .py_1p5()
                        .rounded_full()
                        .bg(rgba(p.teal_tint_strong))
                        .text_sm()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(rgb(p.teal_dark))
                        .child("浏览文件…"),
                )
        };
        div()
            .id("drop")
            .w_full()
            .min_h(px(if empty { 170. } else { 46. }))
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .rounded_xl()
            .border_2()
            .border_dashed()
            .when(hovering, |el| {
                el.border_color(rgb(p.teal)).bg(rgba(p.teal_tint))
            })
            .when(!hovering, |el| {
                el.border_color(rgb(p.drop_border)).bg(rgb(p.card))
            })
            .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                this.drag_hover = *hovered;
                cx.notify();
            }))
            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                this.pick(Pick::Media, cx);
            }))
            .child(inner)
    }

    fn lang_col(&mut self, which: Which, cx: &mut Context<Self>) -> Div {
        let p = self.palette(cx);
        let label = match which {
            Which::Source => "视频语言",
            Which::Target => "字幕语言",
        };
        div()
            .flex()
            .flex_col()
            .gap_1p5()
            .flex_1()
            .child(div().text_sm().text_color(rgb(p.label)).child(label))
            .child(self.dropdown(which, cx))
    }

    fn dropdown(&mut self, which: Which, cx: &mut Context<Self>) -> impl IntoElement {
        let p = self.palette(cx);
        let (entries, current, id) = match which {
            Which::Source => (SOURCES, self.source, "src"),
            Which::Target => (TARGETS, self.target, "tgt"),
        };
        let label = entries
            .iter()
            .find(|(code, _)| *code == current)
            .map(|(_, name)| *name)
            .unwrap_or(current);
        let open = self.menu == which.menu();
        let mut trigger = div()
            .id(id)
            .w_full()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap_2()
            .px_3()
            .py_2()
            .rounded_md()
            .bg(rgb(p.card))
            .border_1()
            .when(open, |el| el.border_color(rgb(p.teal)))
            .when(!open, |el| {
                el.border_color(rgb(p.border))
                    .hover(|el| el.border_color(rgb(p.teal_border_hover)))
            })
            .text_sm()
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                if this.queue.running().is_some() {
                    return;
                }
                if this.menu_close_guard {
                    this.menu_close_guard = false;
                } else {
                    this.menu = if this.menu == which.menu() {
                        Menu::Closed
                    } else {
                        which.menu()
                    };
                }
                cx.notify();
            }))
            .child(label)
            .child(div().text_xs().text_color(rgb(p.text_dim)).child(if open {
                "⌃"
            } else {
                "⌄"
            }));
        if open {
            trigger = trigger.child(
                deferred(
                    anchored()
                        .anchor(Anchor::TopLeft)
                        .snap_to_window_with_margin(px(8.))
                        .child(
                            div()
                                .id("menu")
                                .occlude()
                                .overflow_y_scroll()
                                .max_h(px(300.))
                                .w(px(240.))
                                .p_1()
                                .bg(rgb(p.card))
                                .border_1()
                                .border_color(rgb(p.menu_border))
                                .rounded_md()
                                .shadow_lg()
                                .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                                    this.menu = Menu::Closed;
                                    this.menu_close_guard = true;
                                    cx.notify();
                                }))
                                .children(entries.iter().enumerate().map(|(i, (code, name))| {
                                    let code = *code;
                                    let selected = code == current;
                                    div()
                                        .id((id, i))
                                        .px_3()
                                        .py_1p5()
                                        .rounded_sm()
                                        .text_sm()
                                        .when(selected, |el| {
                                            el.bg(rgb(p.teal_soft))
                                                .text_color(rgb(p.teal_dark))
                                                .font_weight(FontWeight::SEMIBOLD)
                                        })
                                        .when(!selected, |el| {
                                            el.text_color(rgb(p.text))
                                                .hover(|el| el.bg(rgb(p.hover_bg)))
                                        })
                                        .on_click(cx.listener(
                                            move |this, _: &ClickEvent, _, cx| {
                                                cx.stop_propagation();
                                                this.set_lang(which, code, cx);
                                                this.menu = Menu::Closed;
                                                cx.notify();
                                            },
                                        ))
                                        .child(*name)
                                })),
                        ),
                )
                .priority(10),
            );
        }
        trigger
    }

    fn control_col(p: Palette, label: &'static str, control: impl IntoElement) -> Div {
        div()
            .flex()
            .flex_col()
            .gap_1p5()
            .flex_1()
            .child(div().text_sm().text_color(rgb(p.label)).child(label))
            .child(control)
    }

    fn segmented(
        &mut self,
        id: &'static str,
        labels: &[&'static str],
        selected: usize,
        on_pick: fn(&mut Self, usize, &mut Context<Self>),
        cx: &mut Context<Self>,
    ) -> Div {
        let p = self.palette(cx);
        let mut row = div()
            .flex()
            .flex_row()
            .gap_1()
            .p_1()
            .rounded_md()
            .bg(rgb(p.seg_bg));
        for (i, label) in labels.iter().enumerate() {
            let selected = i == selected;
            let pick = on_pick;
            row = row.child(
                div()
                    .id((id, i))
                    .flex_grow(1.)
                    .text_center()
                    .py_1p5()
                    .rounded_sm()
                    .text_sm()
                    .when(selected, |el| {
                        el.bg(rgb(p.card))
                            .shadow_sm()
                            .text_color(rgb(p.teal))
                            .font_weight(FontWeight::SEMIBOLD)
                    })
                    .when(!selected, |el| {
                        el.text_color(rgb(p.text_dim))
                            .hover(|el| el.bg(rgb(p.seg_hover)))
                    })
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        if this.queue.running().is_some() {
                            return;
                        }
                        pick(this, i, cx);
                        cx.notify();
                    }))
                    .child(*label),
            );
        }
        row
    }

    fn chip(
        &mut self,
        id: &'static str,
        label: &'static str,
        action: fn(&mut Self, &mut Context<Self>),
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let p = self.palette(cx);
        div()
            .id(id)
            .px(px(10.))
            .py_1()
            .rounded_md()
            .bg(rgb(p.card))
            .border_1()
            .border_color(rgb(p.chip_border))
            .text_xs()
            .text_color(rgb(p.teal))
            .hover(|el| el.border_color(rgb(p.teal)))
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                if this.queue.running().is_some() {
                    return;
                }
                action(this, cx);
            }))
            .child(label)
    }

    fn setting_row(
        &mut self,
        (id, reset_id, label): (&'static str, &'static str, &'static str),
        value: String,
        is_custom: bool,
        on_pick: fn(&mut Self, &mut Context<Self>),
        on_reset: fn(&mut Self, &mut Context<Self>),
        cx: &mut Context<Self>,
    ) -> Div {
        let p = self.palette(cx);
        let mut row = div()
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .child(
                div()
                    .w(px(64.))
                    .flex_shrink_0()
                    .text_sm()
                    .text_color(rgb(p.label))
                    .child(label),
            )
            .child(
                div()
                    .flex_grow(1.)
                    .min_w(px(0.))
                    .truncate()
                    .text_sm()
                    .when(is_custom, |el| el.text_color(rgb(p.teal_dark)))
                    .when(!is_custom, |el| el.text_color(rgb(p.text_dim)))
                    .child(value),
            )
            .child(self.chip(id, "选择…", on_pick, cx));
        if is_custom {
            row = row.child(self.chip(reset_id, "恢复默认", on_reset, cx));
        }
        row
    }

    fn advanced(&mut self, cx: &mut Context<Self>) -> Div {
        let p = self.palette(cx);
        let expanded = self.advanced;
        let mut section = div().flex().flex_col().gap_2().child(
            div()
                .id("adv")
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                    this.advanced = !this.advanced;
                    this.menu = Menu::Closed;
                    cx.notify();
                }))
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(rgb(p.teal))
                        .child(if expanded {
                            "收起高级设置"
                        } else {
                            "高级设置"
                        }),
                )
                .child(div().flex_grow(1.).h(px(1.)).bg(rgb(p.border))),
        );
        if expanded {
            let automatic = self.auto_asr_concurrency();
            let concurrency_hint = match tr_core::sys_mem::memory_info() {
                Some(info) => format!(
                    "检测到本机可用内存 {:.1} GB，自动并发：{automatic}",
                    info.avail_bytes as f64 / 1024f64.powi(3)
                ),
                None => format!("未检测到可用内存，自动并发：{automatic}"),
            };
            section = section
                .child(Self::control_col(
                    p,
                    "识别并发",
                    self.segmented(
                        "asr-concurrency-seg",
                        &["自动（推荐）", "1", "2", "3"],
                        self.asr_concurrency,
                        Self::pick_asr_concurrency,
                        cx,
                    ),
                ))
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(p.text_faint))
                        .child(concurrency_hint),
                )
                .child(self.asr_choice_control(cx))
                .child(self.setting_row(
                    ("asr-pick", "asr-reset", "识别模型"),
                    file_label(
                        self.asr_model.as_deref(),
                        match self.asr_choice {
                            AsrChoice::Cohere2B => DEFAULT_ASR,
                            AsrChoice::CohereNano => NANO_ASR,
                        },
                    ),
                    self.asr_model.is_some(),
                    Self::open_asr,
                    Self::reset_asr,
                    cx,
                ))
                .child(self.setting_row(
                    ("mt-pick", "mt-reset", "翻译模型"),
                    file_label(self.mt_model.as_deref(), DEFAULT_MT),
                    self.mt_model.is_some(),
                    Self::open_mt,
                    Self::reset_mt,
                    cx,
                ))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(p.text_faint))
                                .child("需要提前下载默认模型？"),
                        )
                        .child(self.chip(
                            "models-download",
                            "下载默认模型",
                            Self::open_onboarding,
                            cx,
                        )),
                )
                .child(self.setting_row(
                    ("out-pick", "out-reset", "输出目录"),
                    match &self.output_dir {
                        Some(dir) => dir.display().to_string(),
                        None => "与源文件相同".into(),
                    },
                    self.output_dir.is_some(),
                    Self::open_out,
                    Self::reset_out,
                    cx,
                ))
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(p.text_faint))
                        .child(DOWNLOAD_HINT),
                )
                .child(self.browser_section(cx));
        }
        section
    }

    fn action(&mut self, cx: &mut Context<Self>) -> Div {
        let p = self.palette(cx);
        if self.queue.is_running() {
            let running = self.queue.running_count();
            let remaining = self.queue.pending();
            let title = if running == 1 {
                let current = self.queue.running().unwrap();
                format!(
                    "{}  ·  还有 {remaining} 项等待",
                    file_label(Some(&current.input), "")
                )
            } else {
                format!("本批次 {running} 项  ·  还有 {remaining} 项等待")
            };
            return self.progress_panel(title, cx);
        }
        let pending = self.queue.pending();
        let enabled = pending > 0;
        if !enabled && !self.queue.items.is_empty() {
            let done = self
                .queue
                .items
                .iter()
                .filter(|i| matches!(i.status, Status::Done(_)))
                .count();
            let failed = self
                .queue
                .items
                .iter()
                .filter(|i| matches!(i.status, Status::Failed(_)))
                .count();
            let cancelled = self.queue.items.len() - done - failed;
            let mut summary = format!("已完成 {done} 项");
            if failed > 0 {
                summary.push_str(&format!("  ·  失败 {failed} 项"));
            }
            if cancelled > 0 {
                summary.push_str(&format!("  ·  已取消 {cancelled} 项"));
            }
            return div()
                .rounded_lg()
                .py_3()
                .bg(rgb(p.teal_soft))
                .text_color(rgb(p.teal_dark))
                .text_center()
                .child(summary);
        }
        div().child(
            div()
                .id("go")
                .w_full()
                .h(px(46.))
                .flex()
                .items_center()
                .justify_center()
                .rounded_lg()
                .text_size(px(15.))
                .font_weight(FontWeight::SEMIBOLD)
                .when(enabled, |el| {
                    el.bg(rgb(p.teal_button))
                        .text_color(rgb(p.on_teal))
                        .hover(|el| el.bg(rgb(p.teal_button_hover)))
                })
                .when(!enabled, |el| {
                    el.bg(rgb(p.disabled_bg)).text_color(rgb(p.disabled_text))
                })
                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                    this.start(cx);
                }))
                .child(if enabled {
                    format!("开始生成字幕  ·  {pending} 个文件")
                } else {
                    "请先选择文件".to_owned()
                }),
        )
    }

    fn progress_panel(&mut self, title: String, cx: &mut Context<Self>) -> Div {
        let p = self.palette(cx);
        let progress = self.queue.batch_progress();
        let pct = (progress * 100.).round() as u32;
        let cancel_requested = self.cancel_requested;
        let running = self.queue.running_count();
        let stage = if cancel_requested {
            "正在取消，等待本批任务结束…".to_string()
        } else if running == 1 {
            self.queue.running().unwrap().stage.clone()
        } else {
            format!("{running} 个任务的分项进度见上方队列")
        };
        div()
            .flex()
            .flex_col()
            .gap_2()
            .p_4()
            .rounded_lg()
            .bg(rgb(p.card))
            .border_1()
            .border_color(rgb(p.border))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(div().text_sm().min_w(px(0.)).truncate().child(title))
                    .child(
                        div()
                            .text_sm()
                            .text_color(rgb(p.teal))
                            .child(format!("{pct}%")),
                    ),
            )
            .child(
                div()
                    .w_full()
                    .h(px(6.))
                    .rounded_full()
                    .bg(rgb(p.track))
                    .flex()
                    .items_center()
                    .child(
                        div()
                            .h_full()
                            .w(relative(progress))
                            .rounded_full()
                            .bg(rgb(p.teal)),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .text_sm()
                            .text_color(rgb(p.text_dim))
                            .truncate()
                            .child(stage),
                    )
                    .child(
                        div()
                            .id("cancel")
                            .px_4()
                            .py_1p5()
                            .rounded_md()
                            .bg(rgb(p.card))
                            .border_1()
                            .border_color(rgb(p.chip_border))
                            .text_sm()
                            .text_color(rgb(p.text_dim))
                            .hover(|el| el.border_color(rgb(p.red)).text_color(rgb(p.red)))
                            .when(cancel_requested, |el| el.opacity(0.6))
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                this.cancel_job(cx);
                            }))
                            .child(if cancel_requested {
                                "取消中…"
                            } else {
                                "取消当前并停止队列"
                            }),
                    ),
            )
    }

    fn notice_panel(&self, text: String, cx: &mut Context<Self>) -> Div {
        let p = self.palette(cx);
        div()
            .rounded_lg()
            .border_1()
            .border_color(rgb(p.red_border))
            .bg(rgb(p.red_soft))
            .p_3()
            .flex()
            .items_start()
            .gap_2()
            .text_color(rgb(p.red))
            .text_sm()
            .child(div().flex_1().min_w(px(0.)).child(text))
            .child(
                div()
                    .id("dismiss")
                    .cursor_pointer()
                    .child("关闭")
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                        this.notice = None;
                        cx.notify();
                    })),
            )
    }
}

impl Render for AppView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = self.palette(cx);
        let running = self.queue.running().is_some();
        let onb = self.onboarding.is_some();
        let mode_idx = match self.mode {
            Mode::Original => 0,
            Mode::Translated => 1,
            Mode::Bilingual => 2,
        };
        let format_idx = match self.format {
            Format::Srt => 0,
            Format::Vtt => 1,
            Format::Txt => 2,
        };
        let content = if onb {
            // Scrolls so the exits stay reachable in a small window.
            div()
                .id("onb-scroll")
                .overflow_y_scroll()
                .flex_grow(1.)
                .min_h(px(0.))
                .w_full()
                .flex()
                .flex_col()
                .items_center()
                .child(
                    div()
                        .w_full()
                        .max_w(px(640.))
                        .px_8()
                        .py_3()
                        .flex_none()
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap_2()
                        .child(self.header(cx))
                        .child(self.onboarding_view(cx)),
                )
                .into_any_element()
        } else {
            div()
                .id("scroll")
                .overflow_y_scroll()
                .flex_grow(1.)
                .min_h(px(0.))
                .flex()
                .flex_col()
                .items_center()
                .child(
                    div()
                        .w_full()
                        .max_w(px(640.))
                        .px_8()
                        .py_5()
                        .flex_none()
                        .flex()
                        .flex_col()
                        .gap_4()
                        .child(self.header(cx))
                        .child(self.drop_card(cx))
                        .when(!self.queue.items.is_empty(), |el| {
                            el.child(self.queue_panel(cx))
                        })
                        .when_some(self.notice.clone(), |el, msg| {
                            el.child(self.notice_panel(msg, cx))
                        })
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .gap_4()
                                .child(self.lang_col(Which::Source, cx))
                                .child(self.lang_col(Which::Target, cx)),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .gap_5()
                                .child(Self::control_col(
                                    p,
                                    "字幕内容",
                                    self.segmented(
                                        "mode-seg",
                                        &["仅原文", "仅译文", "双语"],
                                        mode_idx,
                                        Self::pick_mode,
                                        cx,
                                    ),
                                ))
                                .child(Self::control_col(
                                    p,
                                    "输出格式",
                                    self.segmented(
                                        "format-seg",
                                        &["SRT", "VTT", "TXT"],
                                        format_idx,
                                        Self::pick_format,
                                        cx,
                                    ),
                                )),
                        )
                        .child(self.advanced(cx))
                        .child(self.action(cx))
                        .child(if running {
                            div()
                        } else {
                            div()
                                .pt_2()
                                .text_center()
                                .text_xs()
                                .text_color(rgb(p.text_faint))
                                .child("EasyTitle v0.1 · 识别与翻译均在本机完成")
                        }),
                )
                .into_any_element()
        };
        div()
            .id("root")
            .on_drop(cx.listener(|this, paths: &ExternalPaths, _, cx| {
                if this.onboarding.is_none() {
                    this.enqueue(paths.paths().iter().cloned(), cx);
                }
            }))
            .font_family("PingFang SC")
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(p.bg))
            .text_color(rgb(p.text))
            .text_size(px(14.))
            .on_click(cx.listener(|this, _: &ClickEvent, _, _| {
                this.menu_close_guard = false;
            }))
            .child(
                div()
                    .id("content")
                    .flex_grow(1.)
                    .min_h(px(0.))
                    .w_full()
                    .flex()
                    .flex_col()
                    .when(onb, |el| el.overflow_y_scroll())
                    .child(content),
            )
    }
}

fn gb_text(bytes: u64) -> String {
    format!("{:.2} GB", bytes as f64 / 1e9)
}

fn file_label(path: Option<&Path>, default: &str) -> String {
    match path {
        Some(path) => path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default(),
        None => default.to_string(),
    }
}

fn panic_message(panic: &Box<dyn Any + Send>) -> String {
    if let Some(msg) = panic.downcast_ref::<&'static str>() {
        format!("内部错误:{msg}")
    } else if let Some(msg) = panic.downcast_ref::<String>() {
        format!("内部错误:{msg}")
    } else {
        "内部错误:任务发生未知崩溃".to_string()
    }
}

/// The choice is not saved: someone who only has nano must not be sent back to
/// downloading 2B after a restart.
fn initial_asr_choice() -> AsrChoice {
    ASR_CHOICES
        .into_iter()
        .find(|choice| tr_core::cached_asr(*choice).is_some())
        .unwrap_or_default()
}

/// Onboarding download: the chosen ASR model, then optionally MT, as one progress bar.
fn ensure_chosen_models(
    choice: AsrChoice,
    need_mt: bool,
    cancel: &AtomicBool,
    report: &tr_core::Report<'_>,
) -> Result<(), String> {
    let asr_end = if need_mt {
        choice.bytes() as f32 / (choice.bytes() + DEFAULT_MT_BYTES) as f32
    } else {
        1.0
    };
    tr_core::ensure_asr(choice, cancel, &|t, p| report(t, p * asr_end))
        .map_err(|err| format!("{err:#}"))?;
    if need_mt {
        tr_core::ensure_mt(cancel, &|t, p| report(t, asr_end + p * (1.0 - asr_end)))
            .map_err(|err| format!("{err:#}"))?;
    }
    Ok(())
}

fn run_batch(
    jobs: Vec<(usize, Job)>,
    asr_choice: AsrChoice,
    asr_concurrency: usize,
    cancel: Arc<AtomicBool>,
    tx: mpsc::Sender<Msg>,
) -> Result<(), String> {
    let mut active = Vec::with_capacity(jobs.len());
    for (id, job) in jobs {
        match tr_core::validate_job(&job) {
            Ok(()) => active.push((id, job)),
            Err(err) => {
                let _ = tx.send(Msg::Done(id, Err(format!("{err:#}"))));
            }
        }
    }
    if active.is_empty() {
        return Ok(());
    }

    let ids: Vec<usize> = active.iter().map(|(id, _)| *id).collect();
    let report_models = |stage: &str, progress: f32| {
        for id in &ids {
            let _ = tx.send(Msg::Progress(*id, stage.to_string(), progress * 0.1));
        }
    };
    // A custom GGUF wins over the choice; 2B stays `None`, the default path in core.
    if asr_choice == AsrChoice::CohereNano && active[0].1.asr_model.is_none() {
        let path = tr_core::ensure_asr(asr_choice, &cancel, &report_models)
            .map_err(|err| format!("模型准备失败：{err:#}"))?;
        for (_, job) in &mut active {
            job.asr_model = Some(path.clone());
        }
    }
    let (asr_model, mt_model) = tr_core::ensure_models(&active[0].1, &cancel, &report_models)
        .map_err(|err| format!("模型准备失败：{err:#}"))?;

    let results: Vec<Mutex<Option<Result<Vec<tr_core::Cue>, String>>>> =
        (0..active.len()).map(|_| Mutex::new(None)).collect();
    let workers = asr_concurrency.clamp(1, 3).min(active.len());
    let (prepared_tx, prepared_rx) =
        mpsc::sync_channel::<(usize, Result<tr_core::recognize::PreparedAudio, String>)>(2);
    let prepared_rx = Mutex::new(prepared_rx);
    thread::scope(|scope| {
        let prefetch_cancel = cancel.clone();
        let prefetch_ui = tx.clone();
        let prefetch_model = asr_model.clone();
        let prefetch_active = &active;
        scope.spawn(move || {
            for (index, (id, job)) in prefetch_active.iter().enumerate() {
                if prefetch_cancel.load(Ordering::Relaxed) {
                    break;
                }
                let report = |stage: &str, progress: f32| {
                    let high = if job.mode == Mode::Original {
                        0.9
                    } else {
                        0.65
                    };
                    let _ = prefetch_ui.send(Msg::Progress(
                        *id,
                        stage.to_string(),
                        0.1 + (high - 0.1) * progress,
                    ));
                };
                let prepared = tr_core::recognize::prepare_audio(
                    job,
                    &prefetch_model,
                    &prefetch_cancel,
                    &report,
                )
                .map_err(|err| format!("音频准备失败：{err:#}"));
                if prepared_tx.send((index, prepared)).is_err() {
                    break;
                }
            }
        });

        for worker in 0..workers {
            if worker > 0 {
                for _ in 0..30 {
                    if cancel.load(Ordering::Relaxed) {
                        break;
                    }
                    thread::sleep(Duration::from_millis(50));
                }
            }
            let worker_rx = &prepared_rx;
            let worker_cancel = &cancel;
            let worker_ui = &tx;
            let worker_active = &active;
            let worker_results = &results;
            let worker_model = &asr_model;
            scope.spawn(move || {
                loop {
                    let Ok((index, prepared)) = worker_rx.lock().unwrap().recv() else {
                        break;
                    };
                    if worker_cancel.load(Ordering::Relaxed) {
                        continue;
                    }
                    let (id, job) = &worker_active[index];
                    let result = prepared.and_then(|prepared| {
                        let report = |stage: &str, progress: f32| {
                            let high = if job.mode == Mode::Original {
                                0.9
                            } else {
                                0.65
                            };
                            let _ = worker_ui.send(Msg::Progress(
                                *id,
                                stage.to_string(),
                                0.1 + (high - 0.1) * progress,
                            ));
                        };
                        tr_core::recognize::recognize_prepared(
                            prepared,
                            job,
                            worker_model,
                            worker_cancel,
                            &report,
                        )
                        .map_err(|err| format!("语音识别失败：{err:#}"))
                        .and_then(|cues| {
                            if cues.is_empty() {
                                Err("未识别到语音，请检查音轨和视频语言".into())
                            } else {
                                Ok(cues)
                            }
                        })
                    });
                    *worker_results[index].lock().unwrap() = Some(result);
                }
            });
        }
    });

    let mut results: Vec<_> = results
        .into_iter()
        .map(|result| result.into_inner().unwrap())
        .collect();
    let mut session = None;
    for index in 0..active.len() {
        let (id, job) = &active[index];
        let Some(result) = results[index].take() else {
            let _ = tx.send(Msg::Done(*id, Err("已取消".into())));
            continue;
        };
        let mut cues = match result {
            Ok(cues) => cues,
            Err(error) => {
                let _ = tx.send(Msg::Done(*id, Err(error)));
                continue;
            }
        };
        if cancel.load(Ordering::Relaxed) {
            let _ = tx.send(Msg::Done(*id, Err("已取消".into())));
            continue;
        }

        if job.mode != Mode::Original {
            if session.is_none() {
                let model = mt_model.as_deref().ok_or("翻译模型不可用")?;
                let report = |stage: &str, progress: f32| {
                    let _ = tx.send(Msg::Progress(
                        *id,
                        stage.to_string(),
                        0.65 + 0.25 * progress,
                    ));
                };
                session = Some(
                    tr_core::translate::TranslatorSession::start(
                        model,
                        tr_core::translate::configured_mt_slots(),
                        &cancel,
                        &report,
                    )
                    .map_err(|err| format!("翻译失败：{err:#}"))?,
                );
            }
            let report = |stage: &str, progress: f32| {
                let _ = tx.send(Msg::Progress(
                    *id,
                    stage.to_string(),
                    0.65 + 0.25 * progress,
                ));
            };
            if let Err(err) =
                session
                    .as_ref()
                    .unwrap()
                    .translate(&mut cues, &job.target, &cancel, &report)
            {
                let _ = tx.send(Msg::Done(*id, Err(format!("翻译失败：{err:#}"))));
                continue;
            }
        } else {
            let _ = tx.send(Msg::Progress(*id, "跳过翻译".into(), 0.9));
        }
        if cancel.load(Ordering::Relaxed) {
            let _ = tx.send(Msg::Done(*id, Err("已取消".into())));
            continue;
        }
        let report = |stage: &str, progress: f32| {
            let _ = tx.send(Msg::Progress(*id, stage.to_string(), 0.9 + 0.1 * progress));
        };
        let result = tr_core::render_and_write(job, &cues, &report)
            .map_err(|err| format!("字幕生成失败：{err:#}"));
        let _ = tx.send(Msg::Done(*id, result));
    }
    Ok(())
}

fn main() {
    if let (Some(base), Ok(exe)) = (browser::base_dir(), std::env::current_exe())
        && let Err(err) = browser::repair(&base, &exe)
    {
        eprintln!("{err}");
    }
    application()
        .with_quit_mode(QuitMode::LastWindowClosed)
        .run(|cx: &mut App| {
            let bounds = Bounds::centered(None, size(px(680.), px(740.)), cx);
            let theme_path = tr_core::data_dir().join("ui-settings.json");
            let theme = load_theme(&theme_path);
            cx.set_window_appearance(theme.appearance());
            cx.open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    titlebar: Some(TitlebarOptions {
                        title: Some(SharedString::from("EasyTitle")),
                        ..Default::default()
                    }),
                    window_min_size: Some(size(px(660.), px(620.))),
                    ..Default::default()
                },
                move |window, cx| {
                    let theme_path = theme_path.clone();
                    cx.new(|cx| AppView::new(theme, theme_path, window, cx))
                },
            )
            .detach_and_log_err(cx);
            cx.activate(true);
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn theme_mode_defaults_to_system_and_persists() {
        let dir = std::env::temp_dir().join(format!("easytitle-theme-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("ui-settings.json");
        assert_eq!(load_theme(&path), ThemeMode::System);
        assert_eq!(load_theme(&path).appearance(), None);

        save_theme(&path, ThemeMode::Dark).unwrap();
        assert_eq!(load_theme(&path), ThemeMode::Dark);
        assert_eq!(
            ThemeMode::Dark.appearance(),
            Some(gpui::WindowAppearance::Dark)
        );

        save_theme(&path, ThemeMode::Light).unwrap();
        assert_eq!(load_theme(&path), ThemeMode::Light);
        assert_eq!(
            ThemeMode::Light.appearance(),
            Some(gpui::WindowAppearance::Light)
        );

        save_theme(&path, ThemeMode::System).unwrap();
        assert_eq!(load_theme(&path), ThemeMode::System);
        assert_eq!(load_theme(&path).appearance(), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn palette_follows_mode_and_system() {
        use gpui::WindowAppearance as W;
        assert_eq!(palette(ThemeMode::System, W::Light), LIGHT_PALETTE);
        assert_eq!(palette(ThemeMode::System, W::VibrantDark), DARK_PALETTE);
        assert_eq!(palette(ThemeMode::Dark, W::Light), DARK_PALETTE);
        assert_eq!(palette(ThemeMode::Light, W::Dark), LIGHT_PALETTE);
        assert_ne!(DARK_PALETTE.bg, LIGHT_PALETTE.bg);
        assert_ne!(DARK_PALETTE.text, LIGHT_PALETTE.text);
    }
}
