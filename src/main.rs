mod anim;
mod config;
mod crop;
mod draw;
mod fonts;
mod gesture;
mod gpu;
mod i18n;
mod info;
mod layout;
mod loader;
mod menu;
mod modal;
mod nav;
mod prefetch;
mod print;
mod theme;
mod ui;
mod view;
mod wallpaper;
mod wayland_gestures;

use std::{
    borrow::Cow,
    f32::consts::{FRAC_PI_2, TAU},
    path::PathBuf,
    rc::Rc,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use fontdue::{Font, FontSettings};
use image::{ImageFormat, RgbaImage, imageops};
use winit::{
    application::ApplicationHandler,
    dpi::LogicalSize,
    event::{MouseButton, MouseScrollDelta, TouchPhase, WindowEvent},
    event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy},
    keyboard::{KeyCode, PhysicalKey},
    window::{CursorIcon, Fullscreen, Icon, ResizeDirection, Window, WindowId},
};

use anim::Anim;
use config::{Config, DeleteMode};
use crop::{
    Crop, Drag, Handle, PRESETS, Preset, drag_rect, draw_crop, draw_ratios, handle_icon,
    lock_ratio, ratio_rect,
};
use draw::{Canvas, ellipsize, text_width};
use fonts::Fonts;
use gesture::{
    ClickTracker, PinchTracker, ScrollAction, ScrollTracker, SwipeTracker, TouchAction,
    TouchTracker,
};
use gpu::Gpu;
use i18n::tr;
use info::Info;
use layout::{EDGE, Hit, LOGO_S, Layout, START_H, START_W};
use menu::{Action, Menu};
use modal::{BarAction, CropBar, CropField, Dialog, DialogAction};
use nav::first_image;
use prefetch::{Cached, Prefetcher, Preview};
use theme::ThemeMode;
use ui::{draw_header, draw_sidebar, draw_start};
use view::{View, fill_scale, fit_scale};
use wayland_gestures::{GestureEvent, WaylandGestures};

const APP_ID: &str = "io.github.pzwt4cc.mithril-viewer";
const RELOAD_THRESHOLD_BYTES: usize = 128 * 1024 * 1024;

static ICON_PNG: &[u8] =
    include_bytes!("../data/icons/hicolor/256x256/apps/io.github.pzwt4cc.mithril-viewer.png");

fn window_icon() -> Option<Icon> {
    let img = image::load_from_memory_with_format(ICON_PNG, ImageFormat::Png)
        .ok()?
        .into_rgba8();
    let (w, h) = img.dimensions();
    Icon::from_rgba(img.into_raw(), w, h).ok()
}

const R_WINDOW: f32 = 14.0;
pub const R_PILL: f32 = 9.0;
pub const R_PANEL: f32 = 10.0;
const R_MENU: f32 = 9.0;
pub const R_ITEM: f32 = 6.0;
pub const R_BTN: f32 = 6.0;

const ZOOM_STEP: f32 = 1.4;

const SHADOW_PAD: f32 = 10.0;
const SHADOW_BLUR: f32 = 8.0;

const NAV_REPEAT: Duration = Duration::from_millis(60);

pub fn surface(cv: &mut Canvas, x: f32, y: f32, w: f32, h: f32, r: f32, s: f32) {
    let t = theme::current();
    let shadow_alpha = if t.is_light { 0.12 } else { 0.22 };
    cv.shadow(x, y + 2.0 * s, w, h, r, SHADOW_BLUR * s, shadow_alpha);
    cv.round_rect_grad(x, y, w, h, r, t.edge_top, t.edge_bot);
    cv.round_rect_grad(
        x + 1.0,
        y + 1.0,
        w - 2.0,
        h - 2.0,
        r - 1.0,
        t.surf_top,
        t.surf_bot,
    );
}

#[derive(Clone, Copy)]
pub struct Fade {
    pub v: f32,
    pub to: f32,
}

impl Fade {
    pub fn new(v: f32) -> Self {
        Self { v, to: v }
    }

    pub fn step(&mut self, dt: f32, speed: f32) -> bool {
        let d = self.to - self.v;
        if d == 0.0 {
            return false;
        }
        if d.abs() < 0.003 {
            self.v = self.to;
            return true;
        }
        self.v += d * (1.0 - (-dt * speed).exp());
        true
    }
}

struct Toast {
    text: String,
    until: Instant,
    appear: Fade,
    dirty: bool,
}

enum UserEvent {
    Printed(Result<bool, String>),
    Copied(CopyDone),
    WorkDone(u64, Box<WorkResult>),
    Picked(Option<PathBuf>),
    PickedFolder(Option<PathBuf>),
    Prefetched(u64, PathBuf, Box<Cached>),
    Opened(u64, Result<Box<PreparedLoad>, String>),
    Wallpaper(Result<bool, String>),
    WaylandGesture(GestureEvent),
}

enum After {
    Exit,
    Navigate(isize),
    Open(PathBuf),
}

#[derive(Clone, Copy)]
struct Source {
    dims: (u32, u32),
    format: Option<ImageFormat>,
    has_alpha: bool,
}

struct CropBackup {
    image: RgbaImage,
    src: Option<Source>,
    info: Option<Info>,
    modified: bool,
    rotation: u8,
    flipped: bool,
    cropped: bool,
}

#[allow(clippy::manual_checked_ops)]
fn logo_pixels(size: u32) -> Vec<u32> {
    let Ok(img) = image::load_from_memory_with_format(ICON_PNG, ImageFormat::Png) else {
        return Vec::new();
    };
    let mut rgba = img.into_rgba8();
    for p in rgba.pixels_mut() {
        let a = p[3] as u32;
        for c in 0..3 {
            p[c] = ((p[c] as u32 * a + 127) / 255) as u8;
        }
    }
    let mut out = imageops::resize(&rgba, size, size, imageops::FilterType::Lanczos3);
    for p in out.pixels_mut() {
        let a = p[3] as u32;
        if a > 0 {
            for c in 0..3 {
                p[c] = ((p[c] as u32 * 255 + a / 2) / a).min(255) as u8;
            }
        }
    }
    out.pixels()
        .map(|p| ((p[3] as u32) << 24) | ((p[0] as u32) << 16) | ((p[1] as u32) << 8) | p[2] as u32)
        .collect()
}

fn is_nav_key(k: PhysicalKey) -> bool {
    matches!(
        k,
        PhysicalKey::Code(
            KeyCode::ArrowLeft | KeyCode::ArrowRight | KeyCode::PageUp | KeyCode::PageDown
        )
    )
}

fn is_repeat_key(k: PhysicalKey) -> bool {
    is_nav_key(k)
        || matches!(
            k,
            PhysicalKey::Code(
                KeyCode::Equal | KeyCode::NumpadAdd | KeyCode::Minus | KeyCode::NumpadSubtract
            )
        )
}

fn edge_dir(p: (f64, f64), win: (u32, u32), b: f64) -> Option<ResizeDirection> {
    use ResizeDirection::*;
    let (l, r) = (p.0 < b, p.0 >= win.0 as f64 - b);
    let (t, bt) = (p.1 < b, p.1 >= win.1 as f64 - b);
    match (l, r, t, bt) {
        (true, _, true, _) => Some(NorthWest),
        (_, true, true, _) => Some(NorthEast),
        (true, _, _, true) => Some(SouthWest),
        (_, true, _, true) => Some(SouthEast),
        (true, ..) => Some(West),
        (_, true, ..) => Some(East),
        (_, _, true, _) => Some(North),
        (_, _, _, true) => Some(South),
        _ => None,
    }
}

fn dir_icon(d: ResizeDirection) -> CursorIcon {
    match d {
        ResizeDirection::East => CursorIcon::EResize,
        ResizeDirection::North => CursorIcon::NResize,
        ResizeDirection::NorthEast => CursorIcon::NeResize,
        ResizeDirection::NorthWest => CursorIcon::NwResize,
        ResizeDirection::South => CursorIcon::SResize,
        ResizeDirection::SouthEast => CursorIcon::SeResize,
        ResizeDirection::SouthWest => CursorIcon::SwResize,
        ResizeDirection::West => CursorIcon::WResize,
    }
}

struct App {
    font: Fonts,
    config: Config,
    window: Option<Rc<Window>>,
    gpu: Option<Gpu>,
    path: Option<PathBuf>,
    siblings: Vec<PathBuf>,
    index: usize,
    src: Option<Source>,
    info: Option<Info>,
    image: Option<RgbaImage>,
    anim: Option<Anim>,
    view: View,
    cursor: (f64, f64),
    dragging: bool,
    shift: bool,
    ctrl: bool,
    side: Fade,
    header_hide: Fade,
    sidebar_hide: Fade,
    drag_hide: Fade,
    header_hidden: bool,
    alt_pending: bool,
    hover: Option<Hit>,
    fades: [Fade; 8],
    appear: Fade,
    angle: Fade,
    cursor_icon: CursorIcon,
    menu: Option<Menu>,
    settings_open: bool,
    toast: Option<Toast>,
    crop: Option<Crop>,
    crop_backup: Option<CropBackup>,
    rotation: u8,
    flipped: bool,
    cropped: bool,
    dialog: Option<Dialog>,
    dialog_dirty: bool,
    modified: bool,
    proxy: EventLoopProxy<UserEvent>,
    clipboard: Option<arboard::Clipboard>,
    exit_requested: bool,
    picking: bool,
    printing: bool,
    logo: Option<(u32, Vec<u32>)>,
    ratio_hover: Option<usize>,
    ratio_dirty: bool,
    empty_dirty: bool,
    last_nav: Option<Instant>,
    header_dirty: bool,
    sidebar_dirty: bool,
    sidebar_scroll: f32,
    sidebar_scroll_target: f32,
    menu_dirty: bool,
    last_frame: Instant,
    last_vp: (u32, u32),
    after: After,
    sidebar_ready: bool,
    anim_active: bool,
    prefetcher: Prefetcher,
    nav_dir: isize,
    scroll_tracker: ScrollTracker,
    pinch_tracker: PinchTracker,
    swipe_tracker: SwipeTracker,
    touch_tracker: TouchTracker,
    click_tracker: ClickTracker,
    gesture_rotation: f32,
    wayland_gestures: Option<WaylandGestures>,
    pending_load: Option<PendingLoad>,
    preview_active: bool,
    pending_work: Option<PendingWork>,
    copying: Option<Instant>,
    work_seq: u64,
    load_seq: Arc<AtomicU64>,
    load_lock: Arc<Mutex<()>>,
    spinner_phase: f32,
    startup_load: Option<std::thread::JoinHandle<StartupLoad>>,
    start_fullscreen: bool,
}

struct StartupLoad {
    loaded: Result<(loader::Loaded, Info), String>,
    siblings: (Vec<PathBuf>, usize),
}

struct PreparedLoad {
    loaded: loader::Loaded,
    texture: Option<RgbaImage>,
    info: Info,
    siblings: Option<(Vec<PathBuf>, usize)>,
}

#[derive(Clone, Copy)]
enum LoadMode {
    Startup,
    Open {
        rescan: bool,
    },
    Navigate {
        target_index: usize,
        delta: isize,
        remaining: usize,
    },
    AfterDelete,
}

const SPINNER_DELAY: Duration = Duration::from_millis(150);

struct PendingLoad {
    gen_id: u64,
    path: PathBuf,
    mode: LoadMode,
    started_at: Instant,
}

struct PendingWork {
    id: u64,
    kind: WorkKind,
    started_at: Instant,
}

struct CopyDone {
    clipboard: Option<arboard::Clipboard>,
    result: Result<String, String>,
}

enum WorkKind {
    Crop,
    SaveCopy(SaveCopyGoal),
    Overwrite,
}

#[derive(Clone, Copy)]
enum SaveCopyGoal {
    FinishAfter,
    CropCopy,
}

enum WorkResult {
    Crop(Result<Box<CropOutcome>, String>),
    SaveCopy(SaveCopyDone),
    Overwrite(OverwriteDone),
}

struct CropJob {
    path: PathBuf,
    rect: [f32; 4],
    rotation: u8,
    flipped: bool,
    image: Option<RgbaImage>,
    src: Option<Source>,
    info: Option<Info>,
    modified: bool,
    cropped: bool,
    max_tex: u32,
}

enum CropOutcome {
    Full {
        image: RgbaImage,
        texture: Option<RgbaImage>,
        backup: CropBackup,
        rotated_or_flipped: bool,
    },
    Cropped {
        image: RgbaImage,
        texture: Option<RgbaImage>,
        backup: CropBackup,
    },
}

struct SaveCopyJob {
    src_path: PathBuf,
    out_path: PathBuf,
    fmt: ImageFormat,
    direct: bool,
    rotation: u8,
    flipped: bool,
    image: Option<RgbaImage>,
}

struct SaveCopyDone {
    result: Result<PathBuf, String>,
    image: Option<RgbaImage>,
}

struct OverwriteJob {
    path: PathBuf,
    fmt: ImageFormat,
    rotation: u8,
    flipped: bool,
    image: Option<RgbaImage>,
    max_tex: u32,
}

struct OverwriteDone {
    result: Result<(), String>,
    image: Option<RgbaImage>,
    transformed: bool,
    texture: Option<RgbaImage>,
}

fn prepare_texture(img: &RgbaImage, max_tex: u32) -> Option<RgbaImage> {
    let (w, h) = img.dimensions();
    if w.max(h) <= max_tex {
        return None;
    }
    let k = max_tex as f32 / w.max(h) as f32;
    Some(gpu::downsample_rgba(
        img,
        ((w as f32 * k) as u32).max(1),
        ((h as f32 * k) as u32).max(1),
    ))
}

fn prepare_load(
    path: &std::path::Path,
    max_tex: u32,
    seq: &AtomicU64,
    gen_id: u64,
) -> Option<Result<PreparedLoad, String>> {
    let loaded = match loader::load(path) {
        Ok(l) => l,
        Err(e) => return Some(Err(e.to_string())),
    };
    if seq.load(Ordering::Relaxed) != gen_id {
        return None;
    }
    let dims = loaded.image.dimensions();
    let info = Info::gather(path, dims, loaded.format, loaded.has_alpha);
    let texture = if loaded.anim.is_none() {
        prepare_texture(&loaded.image, max_tex)
    } else {
        None
    };
    Some(Ok(PreparedLoad {
        loaded,
        texture,
        info,
        siblings: None,
    }))
}

impl App {
    fn new(font: Fonts, config: Config, proxy: EventLoopProxy<UserEvent>) -> Self {
        let fit = config.fit_to_window;
        Self {
            font,
            config,
            window: None,
            gpu: None,
            path: None,
            siblings: Vec::new(),
            index: 0,
            src: None,
            info: None,
            image: None,
            anim: None,
            view: View::new(fit),
            cursor: (0.0, 0.0),
            dragging: false,
            shift: false,
            ctrl: false,
            side: Fade::new(0.0),
            header_hide: Fade::new(0.0),
            sidebar_hide: Fade::new(0.0),
            drag_hide: Fade::new(0.0),
            header_hidden: false,
            alt_pending: false,
            hover: None,
            fades: [Fade::new(0.0); 8],
            appear: Fade { v: 0.0, to: 1.0 },
            angle: Fade::new(0.0),
            cursor_icon: CursorIcon::Default,
            menu: None,
            settings_open: false,
            toast: None,
            crop: None,
            crop_backup: None,
            rotation: 0,
            flipped: false,
            cropped: false,
            dialog: None,
            dialog_dirty: false,
            modified: false,
            proxy: proxy.clone(),
            prefetcher: Prefetcher::new(proxy),
            nav_dir: 1,
            scroll_tracker: ScrollTracker::new(),
            pinch_tracker: PinchTracker::new(),
            swipe_tracker: SwipeTracker::new(),
            touch_tracker: TouchTracker::new(),
            click_tracker: ClickTracker::new(),
            gesture_rotation: 0.0,
            wayland_gestures: None,
            pending_load: None,
            preview_active: false,
            pending_work: None,
            copying: None,
            work_seq: 0,
            load_seq: Arc::new(AtomicU64::new(0)),
            load_lock: Arc::new(Mutex::new(())),
            spinner_phase: 0.0,
            startup_load: None,
            start_fullscreen: false,
            clipboard: None,
            exit_requested: false,
            picking: false,
            printing: false,
            logo: None,
            ratio_hover: None,
            ratio_dirty: true,
            empty_dirty: true,
            last_nav: None,
            header_dirty: true,
            sidebar_dirty: true,
            sidebar_scroll: 0.0,
            sidebar_scroll_target: 0.0,
            menu_dirty: false,
            last_frame: Instant::now(),
            last_vp: (0, 0),
            after: After::Exit,
            sidebar_ready: false,
            anim_active: false,
        }
    }

    fn redraw(&self) {
        if let Some(window) = &self.window {
            window.request_redraw();
        }
    }

    fn sidebar_open(&self) -> bool {
        self.side.to > 0.5
    }

    fn toggle_sidebar(&mut self) {
        self.side.to = if self.sidebar_open() { 0.0 } else { 1.0 };
        self.header_dirty = true;
        self.sidebar_dirty = true;
        self.redraw();
    }

    fn toggle_header(&mut self) {
        self.header_hidden = !self.header_hidden;
        if self.header_hidden && self.settings_open {
            self.close_menu();
        }
        self.update_pointer();
        self.redraw();
    }

    fn toggle_fullscreen(&mut self) {
        let Some(win) = &self.window else { return };
        if win.fullscreen().is_some() {
            win.set_fullscreen(None);
        } else {
            win.set_fullscreen(Some(Fullscreen::Borderless(None)));
        }
        self.header_dirty = true;
        self.sidebar_dirty = true;
        self.redraw();
    }

    fn toggle_fit_to_window(&mut self) {
        self.config.fit_to_window = !self.config.fit_to_window;
        config::save(&self.config);
        self.view.fit_to_window = self.config.fit_to_window;
        self.view.reset();
        self.redraw();
    }

    fn layout(&self) -> Option<Layout> {
        let w = self.window.as_ref()?;
        let size = w.inner_size();
        let mut lay = Layout::new(
            (size.width, size.height),
            w.scale_factor() as f32,
            self.side.v,
        );
        lay.sidebar_scroll = self.sidebar_scroll;
        lay.empty = !self.has_image();
        lay.header_visible = !self.header_hidden && !self.crop_active();
        Some(lay)
    }

    fn refresh_info(&mut self) {
        if let (Some(path), Some(src)) = (&self.path, self.src) {
            self.info = Some(Info::gather(path, src.dims, src.format, src.has_alpha));
        }
    }

    fn raw_image_dims(&self) -> Option<(u32, u32)> {
        self.image
            .as_ref()
            .map(RgbaImage::dimensions)
            .or_else(|| self.src.map(|s| s.dims))
    }

    fn image_dims(&self) -> Option<(u32, u32)> {
        let (w, h) = self.raw_image_dims()?;
        if self.anim.is_none() && self.rotation % 2 == 1 {
            Some((h, w))
        } else {
            Some((w, h))
        }
    }

    fn has_image(&self) -> bool {
        self.image.is_some() || self.src.is_some()
    }

    fn maybe_release_image(&mut self) {
        if !self.modified
            && !self.cropped
            && self.rotation == 0
            && !self.flipped
            && self.anim.is_none()
            && self.crop.is_none()
            && self.crop_backup.is_none()
            && self
                .image
                .as_ref()
                .is_some_and(|i| i.as_raw().len() > RELOAD_THRESHOLD_BYTES)
        {
            self.image = None;
        }
    }

    fn begin_pending(&mut self, kind: WorkKind) -> u64 {
        self.alt_pending = false;
        self.work_seq += 1;
        let id = self.work_seq;
        self.pending_work = Some(PendingWork {
            id,
            kind,
            started_at: Instant::now(),
        });
        id
    }

    fn rescan(&mut self) {
        let Some(path) = self.path.clone() else {
            return;
        };
        let (list, index) = loader::siblings(&path);
        self.siblings = list;
        self.index = index;
        self.prefetch_neighbors();
    }

    fn prefetch_neighbors(&mut self) {
        // Defer neighbor decode until the active preview is replaced by the full image.
        if self.preview_active {
            return;
        }
        let n = self.siblings.len();
        if n < 2 {
            self.prefetcher.clear();
            return;
        }
        let next = (self.index + 1) % n;
        let prev = (self.index + n - 1) % n;
        let mut targets = Vec::with_capacity(2);
        if self.nav_dir < 0 {
            targets.push(self.siblings[prev].clone());
            if next != prev {
                targets.push(self.siblings[next].clone());
            }
        } else {
            targets.push(self.siblings[next].clone());
            if prev != next {
                targets.push(self.siblings[prev].clone());
            }
        }
        self.prefetcher.request(targets);
    }

    fn install_loaded(
        &mut self,
        path: PathBuf,
        loaded: loader::Loaded,
        info: Info,
        texture: Option<RgbaImage>,
        mode: LoadMode,
        siblings: Option<(Vec<PathBuf>, usize)>,
    ) {
        let from_preview = self.preview_active && self.path.as_deref() == Some(path.as_path());
        let dims = loaded.image.dimensions();
        if let Some(gpu) = &mut self.gpu {
            if loaded.anim.is_some() {
                gpu.set_anim_frame(&loaded.image);
            } else {
                gpu.set_image_prepared(&loaded.image, texture.as_ref());
            }
        }
        self.src = Some(Source {
            dims,
            format: loaded.format,
            has_alpha: loaded.has_alpha,
        });
        self.info = Some(info);
        let title = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "Mithril".into());
        if let Some(window) = &self.window {
            window.set_title(&title);
        }
        self.image = Some(loaded.image);
        self.anim = loaded.anim;
        self.path = Some(path);
        self.preview_active = false;
        self.modified = false;
        self.rotation = 0;
        self.flipped = false;
        self.cropped = false;
        if self.gpu.is_some() {
            self.maybe_release_image();
        }
        self.drag_hide = Fade::new(0.0);
        self.dragging = false;
        self.click_tracker.clear();
        if from_preview {
            self.prefetch_neighbors();
        } else {
            self.view = View::new(self.config.fit_to_window);
            self.angle = Fade::new(0.0);
            self.appear = Fade { v: 0.0, to: 1.0 };
            self.apply_load_mode(mode, siblings);
        }
        self.header_dirty = true;
        self.sidebar_dirty = true;
        self.redraw();
    }

    fn install_preview(&mut self, path: PathBuf, preview: Preview, mode: LoadMode) {
        let Preview {
            image,
            dims,
            format,
            has_alpha,
        } = preview;
        let info = Info::gather(&path, dims, format, has_alpha);
        if let Some(gpu) = &mut self.gpu {
            gpu.set_image_prepared(&image, None);
        }
        drop(image);
        self.src = Some(Source {
            dims,
            format,
            has_alpha,
        });
        self.info = Some(info);
        let title = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "Mithril".into());
        if let Some(window) = &self.window {
            window.set_title(&title);
        }
        self.image = None;
        self.anim = None;
        self.path = Some(path);
        self.preview_active = true;
        self.modified = false;
        self.rotation = 0;
        self.flipped = false;
        self.cropped = false;
        self.drag_hide = Fade::new(0.0);
        self.dragging = false;
        self.click_tracker.clear();
        self.view = View::new(self.config.fit_to_window);
        self.angle = Fade::new(0.0);
        self.appear = Fade { v: 0.0, to: 1.0 };
        self.header_dirty = true;
        self.sidebar_dirty = true;
        self.apply_load_mode(mode, None);
        self.redraw();
    }

    fn apply_load_mode(&mut self, mode: LoadMode, siblings: Option<(Vec<PathBuf>, usize)>) {
        match mode {
            LoadMode::Startup => {
                if let Some((list, index)) = siblings {
                    self.siblings = list;
                    self.index = index;
                    self.prefetch_neighbors();
                } else {
                    self.rescan();
                }
            }
            LoadMode::Open { rescan: true } => self.rescan(),
            LoadMode::Open { rescan: false } => {}
            LoadMode::Navigate {
                target_index,
                delta,
                ..
            } => {
                self.index = target_index;
                self.nav_dir = delta;
                self.last_nav = Some(Instant::now());
                self.prefetch_neighbors();
            }
            LoadMode::AfterDelete => self.prefetch_neighbors(),
        }
    }

    fn start_load(&mut self, path: PathBuf, mode: LoadMode) {
        if self.pending_work.is_some() {
            return;
        }
        let gen_id = self.load_seq.fetch_add(1, Ordering::Relaxed) + 1;
        self.pending_load = None;
        match self.prefetcher.take(&path) {
            Some(Cached::Full(loaded)) => {
                let dims = loaded.image.dimensions();
                let info = Info::gather(&path, dims, loaded.format, loaded.has_alpha);
                let max_tex = self.gpu.as_ref().map_or(16_384, Gpu::max_texture_size);
                let texture = if loaded.anim.is_none() {
                    prepare_texture(&loaded.image, max_tex)
                } else {
                    None
                };
                self.install_loaded(path, loaded, info, texture, mode, None);
            }
            Some(Cached::Preview(preview)) => {
                self.spawn_full_load(path.clone(), mode, gen_id);
                self.install_preview(path, preview, mode);
            }
            None => self.spawn_full_load(path, mode, gen_id),
        }
    }

    fn spawn_full_load(&mut self, path: PathBuf, mode: LoadMode, gen_id: u64) {
        self.pending_load = Some(PendingLoad {
            gen_id,
            path: path.clone(),
            mode,
            started_at: Instant::now(),
        });
        let max_tex = self.gpu.as_ref().map_or(16_384, Gpu::max_texture_size);
        let proxy = self.proxy.clone();
        let seq = Arc::clone(&self.load_seq);
        let lock = Arc::clone(&self.load_lock);
        std::thread::spawn(move || {
            let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            if seq.load(Ordering::Relaxed) != gen_id {
                return;
            }
            let Some(result) = prepare_load(&path, max_tex, &seq, gen_id) else {
                return;
            };
            if seq.load(Ordering::Relaxed) != gen_id {
                return;
            }
            let _ = proxy.send_event(UserEvent::Opened(gen_id, result.map(Box::new)));
        });
        self.redraw();
    }

    /// Take over the decode thread started in `main()` before the event loop, so the initial
    /// load keeps overlapping with font/EGL init while the UI stays responsive with a spinner.
    fn adopt_startup_load(&mut self, handle: std::thread::JoinHandle<StartupLoad>) {
        let gen_id = self.load_seq.fetch_add(1, Ordering::Relaxed) + 1;
        self.pending_load = Some(PendingLoad {
            gen_id,
            path: self.path.clone().unwrap_or_default(),
            mode: LoadMode::Startup,
            started_at: Instant::now(),
        });
        let max_tex = self.gpu.as_ref().map_or(16_384, Gpu::max_texture_size);
        let proxy = self.proxy.clone();
        let seq = Arc::clone(&self.load_seq);
        let lock = Arc::clone(&self.load_lock);
        std::thread::spawn(move || {
            let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            let Ok(res) = handle.join() else {
                if seq.load(Ordering::Relaxed) == gen_id {
                    let _ = proxy.send_event(UserEvent::Opened(
                        gen_id,
                        Err("startup load thread panicked".into()),
                    ));
                }
                return;
            };
            if seq.load(Ordering::Relaxed) != gen_id {
                return;
            }
            let result = match res.loaded {
                Ok((loaded, info)) => {
                    let texture = if loaded.anim.is_none() {
                        prepare_texture(&loaded.image, max_tex)
                    } else {
                        None
                    };
                    Ok(Box::new(PreparedLoad {
                        loaded,
                        texture,
                        info,
                        siblings: Some(res.siblings),
                    }))
                }
                Err(e) => Err(e),
            };
            if seq.load(Ordering::Relaxed) != gen_id {
                return;
            }
            let _ = proxy.send_event(UserEvent::Opened(gen_id, result));
        });
        self.redraw();
    }

    fn spinner_started(&self) -> Option<Instant> {
        let load = self.pending_load.as_ref().map(|p| p.started_at);
        let work = self.pending_work.as_ref().map(|w| w.started_at);
        [load, work, self.copying].into_iter().flatten().min()
    }

    fn spinner_visible(&self, now: Instant) -> bool {
        self.spinner_started()
            .is_some_and(|started| now.duration_since(started) >= SPINNER_DELAY)
    }

    fn handle_load_result(&mut self, gen_id: u64, result: Result<Box<PreparedLoad>, String>) {
        if self
            .pending_load
            .as_ref()
            .is_none_or(|p| p.gen_id != gen_id)
        {
            return;
        }
        let Some(pending) = self.pending_load.take() else {
            return;
        };
        match result {
            Ok(prep) => {
                let PreparedLoad {
                    loaded,
                    texture,
                    info,
                    siblings,
                } = *prep;
                self.install_loaded(pending.path, loaded, info, texture, pending.mode, siblings);
            }
            Err(e) => self.load_failed(pending, e),
        }
        self.redraw();
    }

    fn load_failed(&mut self, pending: PendingLoad, err: String) {
        eprintln!("mithril: {}: {err}", pending.path.display());
        self.show_toast(format!("{}: {err}", tr("toast.open_failed")));
        match pending.mode {
            LoadMode::Startup => {
                self.path = None;
                if let Some(window) = &self.window {
                    window.set_title("Mithril");
                }
            }
            LoadMode::Open { .. } => {}
            LoadMode::Navigate {
                target_index,
                delta,
                remaining,
            } => {
                if remaining > 1 && self.siblings.len() > 1 {
                    let n = self.siblings.len() as isize;
                    let next = (target_index as isize + delta).rem_euclid(n) as usize;
                    let path = self.siblings[next].clone();
                    self.start_load(
                        path,
                        LoadMode::Navigate {
                            target_index: next,
                            delta,
                            remaining: remaining - 1,
                        },
                    );
                }
            }
            LoadMode::AfterDelete => {
                if let Some(pos) = self.siblings.iter().position(|p| p == &pending.path) {
                    self.siblings.remove(pos);
                    self.index = pos.min(self.siblings.len().saturating_sub(1));
                }
                self.after_delete_try();
            }
        }
    }

    fn pick_file(&mut self) {
        if self.picking || self.dialog.is_some() || self.crop_active() {
            return;
        }
        self.close_menu();
        self.picking = true;
        let proxy = self.proxy.clone();
        let start = self
            .path
            .as_ref()
            .and_then(|p| p.parent())
            .map(|d| d.to_path_buf());
        std::thread::spawn(move || {
            let mut dlg = rfd::FileDialog::new()
                .add_filter(
                    "Images",
                    &[
                        "png", "apng", "jpg", "jpeg", "gif", "webp", "bmp", "svg", "svgz", "avif",
                        "ico", "tiff", "tif", "qoi",
                    ],
                )
                .add_filter("All Files", &["*"]);
            if let Some(dir) = start {
                dlg = dlg.set_directory(dir);
            }
            let _ = proxy.send_event(UserEvent::Picked(dlg.pick_file()));
        });
    }

    fn pick_folder(&mut self) {
        if self.picking || self.dialog.is_some() || self.crop_active() {
            return;
        }
        self.close_menu();
        self.picking = true;
        let proxy = self.proxy.clone();
        let start = self
            .path
            .as_ref()
            .and_then(|p| p.parent())
            .map(|d| d.parent().unwrap_or(d).to_path_buf());
        std::thread::spawn(move || {
            let mut dlg = rfd::FileDialog::new();
            if let Some(dir) = start {
                dlg = dlg.set_directory(dir);
            }
            let _ = proxy.send_event(UserEvent::PickedFolder(dlg.pick_folder()));
        });
    }

    fn open_dir(&mut self, dir: PathBuf) {
        if self.dialog.is_some() || self.crop_active() || self.pending_work.is_some() {
            return;
        }
        let Some(first) = first_image(&dir) else {
            self.show_toast(tr("toast.no_images").to_string());
            return;
        };
        if self.modified {
            self.open_external(first);
            return;
        }
        self.close_menu();
        self.start_load(first, LoadMode::Open { rescan: true });
    }

    fn open_external(&mut self, path: PathBuf) {
        if self.dialog.is_some() || self.crop_active() || self.pending_work.is_some() {
            return;
        }
        if self.modified {
            self.after = After::Open(path);
            self.open_dialog();
            return;
        }
        self.close_menu();
        self.start_load(path, LoadMode::Open { rescan: true });
    }

    fn navigate(&mut self, delta: isize) {
        if self.crop_active() || self.dialog.is_some() || self.siblings.len() < 2 {
            return;
        }
        if self.modified {
            self.after = After::Navigate(delta);
            self.open_dialog();
            return;
        }
        self.close_menu();
        self.nav_dir = delta;
        let n = self.siblings.len();
        let base_index = match self.pending_load.as_ref().map(|p| p.mode) {
            Some(LoadMode::Navigate { target_index, .. }) => target_index,
            _ => self.index,
        };
        let target = ((base_index as isize + delta).rem_euclid(n as isize)) as usize;
        let path = self.siblings[target].clone();
        self.start_load(
            path,
            LoadMode::Navigate {
                target_index: target,
                delta,
                remaining: n - 1,
            },
        );
    }

    fn nav_key(&mut self, delta: isize, repeat: bool) {
        if repeat && self.last_nav.is_some_and(|t| t.elapsed() < NAV_REPEAT) {
            return;
        }
        self.navigate(delta);
        if repeat {
            self.appear = Fade { v: 1.0, to: 1.0 };
        }
    }

    fn after_delete(&mut self) {
        self.modified = false;
        if self.index < self.siblings.len() {
            let removed = self.siblings.remove(self.index);
            self.prefetcher.invalidate(&removed);
        }
        self.after_delete_try();
    }

    fn after_delete_try(&mut self) {
        if self.siblings.is_empty() {
            self.prefetcher.clear();
            self.exit_requested = true;
            return;
        }
        let i = self.index.min(self.siblings.len() - 1);
        self.index = i;
        let path = self.siblings[i].clone();
        self.start_load(path, LoadMode::AfterDelete);
    }

    fn open_folder(&self) {
        let Some(info) = &self.info else { return };
        if let Ok(mut child) = std::process::Command::new("xdg-open")
            .arg(&info.folder_path)
            .spawn()
        {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        }
    }

    fn show_toast(&mut self, text: String) {
        self.toast = Some(Toast {
            text,
            until: Instant::now() + Duration::from_millis(1800),
            appear: Fade { v: 0.0, to: 1.0 },
            dirty: true,
        });
        self.redraw();
    }

    fn open_menu(&mut self) {
        let Some(lay) = self.layout() else { return };
        if self.settings_open {
            self.settings_open = false;
            self.header_dirty = true;
        }
        let entries = menu::context_entries(self.config.delete_mode, self.config.fit_to_window);
        let anchor = (self.cursor.0 as i32, self.cursor.1 as i32);
        let mut menu = Menu::new(entries, anchor, lay.win, lay.scale, false);
        menu.update_cursor(self.cursor, &self.font);
        self.menu = Some(menu);
        self.menu_dirty = true;
        self.redraw();
    }

    fn open_settings(&mut self) {
        let Some(lay) = self.layout() else { return };
        let entries = menu::settings_entries(
            self.config.theme,
            self.config.language.as_deref(),
            self.config.delete_mode,
            self.config.opacity,
        );
        let (cx, cy, cw, ch) = lay.capsule();
        let anchor = ((cx + cw) as i32, (cy + ch + 6.0 * lay.scale) as i32);
        let mut menu = Menu::new(entries, anchor, lay.win, lay.scale, true);
        menu.update_cursor(self.cursor, &self.font);
        self.menu = Some(menu);
        self.settings_open = true;
        self.menu_dirty = true;
        self.header_dirty = true;
        self.redraw();
    }

    fn close_menu(&mut self) {
        if self.menu.take().is_some() {
            if self.settings_open {
                self.settings_open = false;
                self.header_dirty = true;
            }
            self.redraw();
        }
    }

    fn set_theme(&mut self, mode: theme::ThemeMode) {
        self.config.theme = mode;
        config::save(&self.config);
        theme::set(mode);
        if let Some(gpu) = &mut self.gpu {
            gpu.set_overlay(gpu::BG, &theme::bg_texture(), 1, 1);
        }
        self.header_dirty = true;
        self.sidebar_dirty = true;
        self.menu_dirty = true;
        self.dialog_dirty = true;
        self.empty_dirty = true;
        self.ratio_dirty = true;
        if let Some(c) = &mut self.crop {
            c.bar_dirty = true;
        }
        self.redraw();
    }

    fn set_language(&mut self, code: &'static str) {
        self.config.language = if code == "auto" {
            None
        } else {
            Some(code.to_string())
        };
        i18n::init(self.config.language.as_deref());
        config::save(&self.config);
        self.refresh_info();
        self.header_dirty = true;
        self.sidebar_dirty = true;
        self.redraw();
    }

    fn apply(&mut self, action: Action) {
        match action {
            Action::ResetZoom => {
                self.view.reset();
                self.redraw();
            }
            Action::RotateLeft => self.rotate(false),
            Action::RotateRight => self.rotate(true),
            Action::FlipHorizontal => self.flip(true),
            Action::FlipVertical => self.flip(false),
            Action::Crop => self.start_crop(),
            Action::Fullscreen => self.toggle_fullscreen(),
            Action::ToggleFitToWindow => self.toggle_fit_to_window(),
            Action::Print => self.print(),
            Action::SetWallpaper => self.set_wallpaper(),
            Action::Copy => self.copy_image(),
            Action::Delete => self.request_delete(),
            Action::SetTheme(mode) => self.set_theme(mode),
            Action::SetLanguage(code) => self.set_language(code),
            Action::SetOpacity(p) => {
                self.config.opacity = p;
                config::save(&self.config);
                self.redraw();
            }
            Action::SetDeleteMode(mode) => {
                self.config.delete_mode = mode;
                config::save(&self.config);
            }
        }
    }

    fn rotate(&mut self, clockwise: bool) {
        if self.crop_active() || self.dialog.is_some() || !self.has_image() || self.preview_active {
            return;
        }
        self.rotation = if clockwise ^ self.flipped {
            (self.rotation + 1) % 4
        } else {
            (self.rotation + 3) % 4
        };
        if let Some(anim) = &mut self.anim {
            if let Some(img) = self.image.take() {
                let rotated = if clockwise {
                    imageops::rotate90(&img)
                } else {
                    imageops::rotate270(&img)
                };
                anim.rotate(clockwise);
                self.image = Some(rotated);
            }
        } else {
            self.modified = self.cropped || self.rotation != 0 || self.flipped;
        }
        self.view.reset();
        self.angle = Fade {
            v: if clockwise { -FRAC_PI_2 } else { FRAC_PI_2 },
            to: 0.0,
        };
        self.redraw();
    }

    fn flip(&mut self, horizontal: bool) {
        if self.crop_active() || self.dialog.is_some() || !self.has_image() || self.preview_active {
            return;
        }
        if horizontal {
            self.flipped = !self.flipped;
        } else {
            self.flipped = !self.flipped;
            self.rotation = (self.rotation + 2) % 4;
        }
        if let Some(anim) = &mut self.anim {
            if let Some(mut img) = self.image.take() {
                if horizontal {
                    imageops::flip_horizontal_in_place(&mut img);
                } else {
                    imageops::flip_vertical_in_place(&mut img);
                }
                anim.flip(horizontal);
                self.image = Some(img);
            }
        } else {
            self.modified = self.cropped || self.rotation != 0 || self.flipped;
        }
        self.redraw();
    }

    fn set_wallpaper(&mut self) {
        if self.preview_active {
            return;
        }
        let Some(path) = self.path.clone() else {
            return;
        };
        let modified = self.modified;
        let snapshot = if modified && self.anim.is_none() {
            self.image.clone()
        } else {
            None
        };
        let anim_frame = if modified {
            self.anim.as_ref().map(|a| a.current().clone())
        } else {
            None
        };
        let rotation = self.rotation;
        let flipped = self.flipped;
        let format = self.src.and_then(|s| s.format);
        let proxy = self.proxy.clone();
        std::thread::spawn(move || {
            let res = (|| -> Result<bool, String> {
                let img = if !modified {
                    None
                } else if let Some(frame) = anim_frame {
                    Some(frame)
                } else {
                    let base = match snapshot {
                        Some(img) => img,
                        None => loader::load(&path).map_err(|e| e.to_string())?.image,
                    };
                    Some(materialize_transform(base, rotation, flipped))
                };
                wallpaper::set(&path, img.as_ref(), format, modified)
            })();
            let _ = proxy.send_event(UserEvent::Wallpaper(res));
        });
    }

    fn copy_image(&mut self) {
        if self.copying.is_some()
            || self.pending_work.is_some()
            || self.pending_load.is_some()
            || self.preview_active
        {
            return;
        }
        let snapshot = self
            .anim
            .as_ref()
            .map(|a| a.current().clone())
            .or_else(|| self.image.clone());
        let path = self.path.clone();
        if snapshot.is_none() && path.is_none() {
            self.show_toast(tr("toast.copy_failed").to_string());
            return;
        }
        let (rotation, flipped) = if self.anim.is_none() {
            (self.rotation, self.flipped)
        } else {
            (0, false)
        };
        let clipboard = self.clipboard.take();
        self.copying = Some(Instant::now());
        let proxy = self.proxy.clone();
        std::thread::spawn(move || {
            let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let mut clipboard = clipboard;
                let result = (|| -> Result<String, String> {
                    let base = match snapshot {
                        Some(img) => img,
                        None => {
                            loader::load(path.as_ref().ok_or("no path")?)
                                .map_err(|e| e.to_string())?
                                .image
                        }
                    };
                    let img = if rotation != 0 || flipped {
                        materialize_transform(base, rotation, flipped)
                    } else {
                        base
                    };
                    Ok(put_clipboard(&mut clipboard, &img))
                })();
                CopyDone { clipboard, result }
            }))
            .unwrap_or_else(|_| CopyDone {
                clipboard: None,
                result: Err("copy thread panicked".into()),
            });
            let _ = proxy.send_event(UserEvent::Copied(done));
        });
        self.redraw();
    }

    fn request_delete(&mut self) {
        if self.preview_active {
            return;
        }
        let Some(path) = self.path.clone() else {
            return;
        };
        let result = match self.config.delete_mode {
            DeleteMode::Trash => trash::delete(&path).map_err(|e| e.to_string()),
            DeleteMode::Permanent => std::fs::remove_file(&path).map_err(|e| e.to_string()),
        };
        match result {
            Ok(()) => self.after_delete(),
            Err(e) => {
                self.show_toast(format!("{}: {e}", tr("toast.delete_failed")));
            }
        }
    }

    fn zoom_at_point(&mut self, pos: (f64, f64), steps: f32, snap: bool) {
        let Some(lay) = self.layout() else { return };
        let Some(imgd) = self.image_dims() else {
            return;
        };
        let (vx, vy, vw, vh) = lay.viewport();
        let (px, py) = pos;
        if px < vx as f64
            || px >= (vx + vw as i32) as f64
            || py < vy as f64
            || py >= (vy + vh as i32) as f64
        {
            return;
        }
        let vp = (vw, vh);
        let old = self.view.scale(imgd, vp);
        let min = if self.view.fit_to_window {
            fill_scale(imgd, vp)
        } else {
            fit_scale(imgd, vp)
        };
        let new = (old * ZOOM_STEP.powf(steps)).clamp(min, 32.0);
        if (new - old).abs() <= old * 1e-5 && (self.view.zoom.is_none() || steps >= 0.0) {
            return;
        }

        let cx = px as f32 - (vx as f32 + vw as f32 / 2.0);
        let cy = py as f32 - (vy as f32 + vh as f32 / 2.0);
        let rx = (cx - self.view.pan.0) / old;
        let ry = (cy - self.view.pan.1) / old;

        self.view.pan = (cx - rx * new, cy - ry * new);
        self.view.zoom = if (steps <= 0.0 && new <= min * 1.002) || new <= min {
            None
        } else {
            Some(new)
        };
        self.view.clamp_pan(imgd, vp);
        if snap {
            self.view.cur_scale = self.view.scale(imgd, vp);
            self.view.cur_pan = self.view.pan;
        }
        self.redraw();
    }

    fn zoom_at_center(&mut self, steps: f32) {
        let Some(lay) = self.layout() else { return };
        let (vx, vy, vw, vh) = lay.viewport();
        let center = (vx as f64 + vw as f64 * 0.5, vy as f64 + vh as f64 * 0.5);
        self.zoom_at_point(center, steps, false);
    }

    fn toggle_zoom_at(&mut self, pos: (f64, f64)) {
        let Some(lay) = self.layout() else { return };
        let Some(imgd) = self.image_dims() else {
            return;
        };
        if self.view.is_zoomed() {
            self.view.reset();
            self.redraw();
            return;
        }
        let (_, _, vw, vh) = lay.viewport();
        let old = self.view.scale(imgd, (vw, vh));
        let target = (old * 2.2).clamp(1.0, 8.0);
        if target <= old * 1.05 {
            return;
        }
        let steps = (target / old).ln() / ZOOM_STEP.ln();
        self.zoom_at_point(pos, steps, false);
    }

    fn pan_by(&mut self, dx: f32, dy: f32, immediate: bool) {
        let Some(lay) = self.layout() else { return };
        let Some(imgd) = self.image_dims() else {
            return;
        };
        let (_, _, vw, vh) = lay.viewport();
        self.view.pan_by(dx, dy, imgd, (vw, vh), immediate);
        self.redraw();
    }

    fn update_pointer(&mut self) {
        let Some(window) = self.window.clone() else {
            return;
        };
        let Some(lay) = self.layout() else { return };

        let hover = if self.dialog.is_some() {
            None
        } else {
            lay.hit(self.cursor)
        };
        if hover != self.hover {
            self.hover = hover;
            for (i, f) in self.fades.iter_mut().enumerate() {
                f.to = if hover.map(|h| h.index()) == Some(i) {
                    1.0
                } else {
                    0.0
                };
            }
            window.request_redraw();
        }

        let rh = if self.crop_active() && self.dialog.is_none() {
            lay.ratio_at(self.cursor)
        } else {
            None
        };
        if rh != self.ratio_hover {
            self.ratio_hover = rh;
            self.ratio_dirty = true;
            window.request_redraw();
        }

        let mut icon =
            if window.is_maximized() || window.fullscreen().is_some() || self.dialog.is_some() {
                CursorIcon::Default
            } else {
                edge_dir(self.cursor, lay.win, (EDGE * lay.scale) as f64)
                    .map(dir_icon)
                    .unwrap_or(CursorIcon::Default)
            };
        if icon == CursorIcon::Default && self.dialog.is_none() {
            let dragging = self.crop.as_ref().and_then(|c| c.drag.map(|d| d.handle));
            let h = dragging.or_else(|| self.crop_hit(&lay, self.cursor));
            if let Some(h) = h {
                icon = handle_icon(h);
            }
        }
        if icon != self.cursor_icon {
            self.cursor_icon = icon;
            window.set_cursor(icon);
        }
    }

    fn crop_screen(&self, lay: &Layout, rect: [f32; 4]) -> Option<([f32; 4], [f32; 4])> {
        let (iw, ih) = self.image_dims()?;
        let k = self.view.cur_scale;
        let (vx, vy, vw, vh) = lay.viewport();
        let cx = vx as f32 + vw as f32 / 2.0 + self.view.cur_pan.0;
        let cy = vy as f32 + vh as f32 / 2.0 + self.view.cur_pan.1;
        let (half_w, half_h) = (iw as f32 / 2.0, ih as f32 / 2.0);
        let m = |x: f32, y: f32| (cx + (x - half_w) * k, cy + (y - half_h) * k);
        let (a, b) = (m(rect[0], rect[1]), m(rect[2], rect[3]));
        let (i0, i1) = (m(0.0, 0.0), m(iw as f32, ih as f32));
        Some(([a.0, a.1, b.0, b.1], [i0.0, i0.1, i1.0, i1.1]))
    }

    fn crop_hit(&self, lay: &Layout, p: (f64, f64)) -> Option<Handle> {
        let c = self.crop.as_ref()?;
        if lay.on_ratio_panel(p) {
            return None;
        }
        let ([x0, y0, x1, y1], _) = self.crop_screen(lay, c.rect)?;
        let t = (10.0 * lay.scale) as f64;
        let (x0, y0, x1, y1) = (x0 as f64, y0 as f64, x1 as f64, y1 as f64);
        let near = |a: f64, b: f64| (a - b).abs() <= t;
        let in_x = p.0 >= x0 - t && p.0 <= x1 + t;
        let in_y = p.1 >= y0 - t && p.1 <= y1 + t;
        let (l, r) = (near(p.0, x0) && in_y, near(p.0, x1) && in_y);
        let (tp, b) = (near(p.1, y0) && in_x, near(p.1, y1) && in_x);
        match (l, r, tp, b) {
            (true, _, true, _) => Some(Handle::NW),
            (_, true, true, _) => Some(Handle::NE),
            (true, _, _, true) => Some(Handle::SW),
            (_, true, _, true) => Some(Handle::SE),
            (true, ..) => Some(Handle::W),
            (_, true, ..) => Some(Handle::E),
            (_, _, true, _) => Some(Handle::N),
            (_, _, _, true) => Some(Handle::S),
            _ if p.0 > x0 && p.0 < x1 && p.1 > y0 && p.1 < y1 => Some(Handle::Move),
            _ => None,
        }
    }

    fn start_crop(&mut self) {
        if self.crop_active() || self.dialog.is_some() || self.preview_active {
            return;
        }
        if self.anim.is_some() {
            self.show_toast(tr("toast.crop_gif").to_string());
            return;
        }
        let Some((iw, ih)) = self.image_dims() else {
            return;
        };
        let Some(lay) = self.layout() else { return };
        self.close_menu();
        self.view.reset();
        let (mx, my) = (iw as f32 * 0.08, ih as f32 * 0.08);
        self.crop = Some(Crop {
            rect: [mx, my, iw as f32 - mx, ih as f32 - my],
            drag: None,
            preset: 0,
            flip: false,
            bar: CropBar::new(&self.font, lay.scale),
            bar_dirty: true,
            appear: Fade { v: 0.0, to: 1.0 },
            canceling: false,
        });
        self.ratio_hover = None;
        self.ratio_dirty = true;
        self.redraw();
    }

    fn crop_ratio(&self) -> Option<f32> {
        let c = self.crop.as_ref()?;
        let (iw, ih) = self.image_dims()?;
        let r = match PRESETS[c.preset] {
            Preset::Free => return None,
            Preset::Original => iw as f32 / ih as f32,
            Preset::Fixed(a, b) => a as f32 / b as f32,
        };
        Some(if c.flip { 1.0 / r } else { r })
    }

    fn set_crop_preset(&mut self, i: usize) {
        let Some((iw, ih)) = self.image_dims() else {
            return;
        };
        let center = {
            let Some(c) = &mut self.crop else { return };
            if c.preset == i {
                if matches!(
                    PRESETS[i],
                    Preset::Free | Preset::Original | Preset::Fixed(1, 1)
                ) {
                    return;
                }
                c.flip = !c.flip;
            } else {
                c.preset = i;
                c.flip = false;
            }
            c.drag = None;
            ((c.rect[0] + c.rect[2]) / 2.0, (c.rect[1] + c.rect[3]) / 2.0)
        };
        if let Some(r) = self.crop_ratio()
            && let Some(c) = &mut self.crop
        {
            c.rect = ratio_rect(r, center, iw as f32, ih as f32);
        }
        self.ratio_dirty = true;
        self.redraw();
    }

    fn crop_active(&self) -> bool {
        self.crop.as_ref().is_some_and(|c| !c.canceling)
    }

    fn cancel_crop(&mut self) {
        self.crop_backup = None;
        if let Some(c) = &mut self.crop {
            c.canceling = true;
            c.appear.to = 0.0;
            self.redraw();
        }
    }

    fn commit_crop_field(&mut self) {
        let Some((iw, ih)) = self.image_dims() else {
            return;
        };
        let Some(c) = &mut self.crop else { return };
        let cur_w = (c.rect[2] - c.rect[0]).round().max(1.0) as u32;
        let cur_h = (c.rect[3] - c.rect[1]).round().max(1.0) as u32;
        let new_w = c.bar.buf_w.parse::<u32>().unwrap_or(cur_w).clamp(1, iw);
        let new_h = c.bar.buf_h.parse::<u32>().unwrap_or(cur_h).clamp(1, ih);
        let cx = (c.rect[0] + c.rect[2]) / 2.0;
        let cy = (c.rect[1] + c.rect[3]) / 2.0;
        let x0 = (cx - new_w as f32 / 2.0).clamp(0.0, (iw - new_w) as f32);
        let y0 = (cy - new_h as f32 / 2.0).clamp(0.0, (ih - new_h) as f32);
        c.rect = [x0, y0, x0 + new_w as f32, y0 + new_h as f32];
        c.preset = 0;
        c.bar.editing = None;
        c.bar_dirty = true;
        self.redraw();
    }

    fn apply_crop(&mut self) {
        if self.pending_work.is_some() || self.pending_load.is_some() || self.preview_active {
            return;
        }
        let Some(c) = self.crop.take() else {
            return;
        };
        self.close_menu();
        let Some(path) = self.path.clone() else {
            self.redraw();
            return;
        };
        let max_tex = self.gpu.as_ref().map_or(16_384, Gpu::max_texture_size);
        let job = CropJob {
            path,
            rect: c.rect,
            rotation: self.rotation,
            flipped: self.flipped,
            image: self.image.take(),
            src: self.src,
            info: self.info.clone(),
            modified: self.modified,
            cropped: self.cropped,
            max_tex,
        };
        let id = self.begin_pending(WorkKind::Crop);
        let proxy = self.proxy.clone();
        std::thread::spawn(move || {
            let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                run_crop_job(job).map(Box::new)
            }))
            .unwrap_or_else(|_| Err("crop thread panicked".into()));
            let _ = proxy.send_event(UserEvent::WorkDone(id, Box::new(WorkResult::Crop(res))));
        });
        self.redraw();
    }

    fn finish_crop_job(&mut self, res: Result<Box<CropOutcome>, String>) {
        match res {
            Ok(outcome) => match *outcome {
                CropOutcome::Full {
                    image,
                    texture,
                    backup,
                    rotated_or_flipped,
                } => {
                    self.crop_backup = Some(backup);
                    if rotated_or_flipped {
                        if let Some(gpu) = &mut self.gpu {
                            gpu.set_image_prepared(&image, texture.as_ref());
                        }
                        self.rotation = 0;
                        self.flipped = false;
                    }
                    self.image = Some(image);
                }
                CropOutcome::Cropped {
                    image,
                    texture,
                    backup,
                } => {
                    self.crop_backup = Some(backup);
                    if let Some(gpu) = &mut self.gpu {
                        gpu.set_image_prepared(&image, texture.as_ref());
                    }
                    if let Some(src) = &mut self.src {
                        src.dims = image.dimensions();
                    }
                    self.image = Some(image);
                    self.refresh_info();
                    self.sidebar_dirty = true;
                    self.view.reset();
                    self.modified = true;
                    self.cropped = true;
                    self.rotation = 0;
                    self.flipped = false;
                    self.open_crop_dialog();
                }
            },
            Err(e) => {
                self.show_toast(format!("{}: {e}", tr("toast.open_failed")));
            }
        }
    }

    fn open_crop_dialog(&mut self) {
        let Some(lay) = self.layout() else { return };
        self.dialog = Some(Dialog::crop(&self.font, lay.scale));
        self.dialog_dirty = true;
        self.update_modal_hover();
        self.redraw();
    }

    fn crop_press(&mut self, lay: &Layout) -> bool {
        let Some(handle) = self.crop_hit(lay, self.cursor) else {
            return false;
        };
        let cursor = self.cursor;
        if let Some(c) = &mut self.crop {
            c.drag = Some(Drag {
                handle,
                start: cursor,
                rect: c.rect,
            });
        }
        true
    }

    fn update_crop_drag(&mut self) {
        let Some((iw, ih)) = self.image_dims() else {
            return;
        };
        let k = self.view.cur_scale.max(1e-6);
        let cursor = self.cursor;
        let ratio = self.crop_ratio();
        let Some(c) = &mut self.crop else { return };
        let Some(d) = c.drag else { return };
        let dx = (cursor.0 - d.start.0) as f32 / k;
        let dy = (cursor.1 - d.start.1) as f32 / k;
        let free = drag_rect(d.handle, d.rect, dx, dy, iw as f32, ih as f32);
        c.rect = match ratio {
            Some(r) => lock_ratio(d.handle, d.rect, free, r, iw as f32, ih as f32),
            None => free,
        };
        self.redraw();
    }

    fn open_dialog(&mut self) {
        let Some(lay) = self.layout() else { return };
        self.close_menu();
        self.dialog = Some(Dialog::unsaved(&self.font, lay.scale));
        self.dialog_dirty = true;
        self.update_modal_hover();
        self.redraw();
    }

    fn close_dialog(&mut self) {
        if self.dialog.take().is_some() {
            self.after = After::Exit;
            self.redraw();
        }
    }

    fn request_exit(&mut self, el: &ActiveEventLoop) {
        self.crop = None;
        if !self.modified {
            el.exit();
        } else if self.dialog.is_none() {
            self.open_dialog();
        }
    }

    fn dialog_action(&mut self, a: DialogAction, el: &ActiveEventLoop) {
        match a {
            DialogAction::Cancel => {
                self.close_dialog();
                if let Some(b) = self.crop_backup.take() {
                    if let Some(gpu) = &mut self.gpu {
                        gpu.set_image(&b.image);
                    }
                    self.image = Some(b.image);
                    self.src = b.src;
                    self.info = b.info;
                    self.modified = b.modified;
                    self.rotation = b.rotation;
                    self.flipped = b.flipped;
                    self.cropped = b.cropped;
                    self.maybe_release_image();
                    self.sidebar_dirty = true;
                    self.header_dirty = true;
                    self.view.reset();
                    self.redraw();
                }
            }
            DialogAction::Discard => {
                self.crop_backup = None;
                self.finish_dialog(el);
            }
            DialogAction::Save => {
                if self.pending_work.is_some() || self.pending_load.is_some() || self.preview_active
                {
                    return;
                }
                match self.start_save_copy(SaveCopyGoal::FinishAfter) {
                    Ok(()) => {
                        self.dialog = None;
                        self.redraw();
                    }
                    Err(e) => {
                        self.close_dialog();
                        self.show_toast(format!("{}: {e}", tr("toast.save_failed")));
                    }
                }
            }
            DialogAction::CropReplace => {
                if self.pending_work.is_some() || self.pending_load.is_some() || self.preview_active
                {
                    return;
                }
                self.crop_backup = None;
                self.close_dialog();
                if let Err(e) = self.start_overwrite() {
                    self.show_toast(format!("{}: {e}", tr("toast.save_failed")));
                }
            }
            DialogAction::CropCopy => {
                if self.pending_work.is_some() || self.pending_load.is_some() || self.preview_active
                {
                    return;
                }
                self.crop_backup = None;
                self.close_dialog();
                if let Err(e) = self.start_save_copy(SaveCopyGoal::CropCopy) {
                    self.show_toast(format!("{}: {e}", tr("toast.save_failed")));
                }
            }
        }
    }

    fn finish_dialog(&mut self, el: &ActiveEventLoop) {
        match std::mem::replace(&mut self.after, After::Exit) {
            After::Exit => el.exit(),
            After::Navigate(delta) => {
                self.close_dialog();
                self.modified = false;
                self.navigate(delta);
            }
            After::Open(path) => {
                self.close_dialog();
                self.modified = false;
                self.start_load(path, LoadMode::Open { rescan: true });
            }
        }
    }

    fn dialog_local(&self, lay: &Layout) -> Option<(f32, f32)> {
        let d = self.dialog.as_ref()?;
        let o = d.origin(lay.win);
        Some((
            self.cursor.0 as f32 - o.0 as f32,
            self.cursor.1 as f32 - o.1 as f32,
        ))
    }

    fn bar_local(&self, lay: &Layout) -> Option<(f32, f32)> {
        let c = self.crop.as_ref()?;
        let o = c.bar.origin(lay.viewport());
        Some((
            self.cursor.0 as f32 - o.0 as f32,
            self.cursor.1 as f32 - o.1 as f32,
        ))
    }

    fn update_modal_hover(&mut self) {
        let Some(lay) = self.layout() else { return };
        if let Some(p) = self.dialog_local(&lay) {
            let changed = self.dialog.as_mut().is_some_and(|d| d.set_hover(p));
            if changed {
                self.dialog_dirty = true;
                self.redraw();
            }
        }
        if let Some(p) = self.bar_local(&lay) {
            let changed = self.crop.as_mut().is_some_and(|c| c.bar.set_hover(p));
            if changed {
                if let Some(c) = &mut self.crop {
                    c.bar_dirty = true;
                }
                self.redraw();
            }
        }
    }

    fn start_save_copy(&mut self, goal: SaveCopyGoal) -> Result<(), String> {
        if self.preview_active {
            return Err("image is still loading".into());
        }
        let path = self.path.clone().ok_or("no path")?;
        let orig_ext = path
            .extension()
            .map(|e| e.to_string_lossy().into_owned())
            .unwrap_or_default();
        let same_fmt = matches!(
            self.src.and_then(|s| s.format),
            Some(
                ImageFormat::Png
                    | ImageFormat::Jpeg
                    | ImageFormat::Gif
                    | ImageFormat::WebP
                    | ImageFormat::Bmp
            )
        ) && !orig_ext.is_empty();
        let (fmt, ext) = match self.src.and_then(|s| s.format) {
            Some(
                f @ (ImageFormat::Png
                | ImageFormat::Jpeg
                | ImageFormat::Gif
                | ImageFormat::WebP
                | ImageFormat::Bmp),
            ) if !orig_ext.is_empty() => (f, orig_ext),
            _ => (ImageFormat::Png, "png".to_string()),
        };

        let dir = match path.parent() {
            Some(d) if !d.as_os_str().is_empty() => d.to_path_buf(),
            _ => PathBuf::from("."),
        };
        let stem = path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "image".into());
        let suffix = tr("save.suffix");
        let mut out = dir.join(format!("{stem} ({suffix}).{ext}"));
        let mut n = 2;
        while out.exists() {
            out = dir.join(format!("{stem} ({suffix} {n}).{ext}"));
            n += 1;
        }

        let direct =
            !self.modified && !self.cropped && self.rotation == 0 && !self.flipped && same_fmt;
        let (rotation, flipped) = if self.anim.is_none() {
            (self.rotation, self.flipped)
        } else {
            (0, false)
        };
        let image = if direct { None } else { self.image.take() };
        let job = SaveCopyJob {
            src_path: path,
            out_path: out,
            fmt,
            direct,
            rotation,
            flipped,
            image,
        };
        let id = self.begin_pending(WorkKind::SaveCopy(goal));
        let proxy = self.proxy.clone();
        std::thread::spawn(move || {
            let done =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run_save_copy_job(job)))
                    .unwrap_or_else(|_| SaveCopyDone {
                        result: Err("save thread panicked".into()),
                        image: None,
                    });
            let _ = proxy.send_event(UserEvent::WorkDone(
                id,
                Box::new(WorkResult::SaveCopy(done)),
            ));
        });
        Ok(())
    }

    fn finish_save_copy_job(
        &mut self,
        goal: SaveCopyGoal,
        done: SaveCopyDone,
        el: &ActiveEventLoop,
    ) {
        if let Some(img) = done.image {
            self.image = Some(img);
        }
        match done.result {
            Ok(_) => {
                self.maybe_release_image();
                match goal {
                    SaveCopyGoal::FinishAfter => {
                        self.crop_backup = None;
                        self.finish_dialog(el);
                    }
                    SaveCopyGoal::CropCopy => {
                        self.modified = false;
                        self.rescan();
                    }
                }
            }
            Err(e) => {
                if matches!(goal, SaveCopyGoal::FinishAfter) {
                    self.after = After::Exit;
                }
                self.show_toast(format!("{}: {e}", tr("toast.save_failed")));
            }
        }
    }

    fn start_overwrite(&mut self) -> Result<(), String> {
        if self.preview_active {
            return Err("image is still loading".into());
        }
        let path = self.path.clone().ok_or("no path")?;
        let orig_ext = path
            .extension()
            .map(|e| e.to_string_lossy().into_owned())
            .unwrap_or_default();
        let fmt = match self.src.and_then(|s| s.format) {
            Some(f) if !orig_ext.is_empty() => f,
            _ => ImageFormat::Png,
        };
        let max_tex = self.gpu.as_ref().map_or(16_384, Gpu::max_texture_size);
        let (rotation, flipped) = if self.anim.is_none() {
            (self.rotation, self.flipped)
        } else {
            (0, false)
        };
        let job = OverwriteJob {
            path,
            fmt,
            rotation,
            flipped,
            image: self.image.take(),
            max_tex,
        };
        let id = self.begin_pending(WorkKind::Overwrite);
        let proxy = self.proxy.clone();
        std::thread::spawn(move || {
            let done =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run_overwrite_job(job)))
                    .unwrap_or_else(|_| OverwriteDone {
                        result: Err("overwrite thread panicked".into()),
                        image: None,
                        transformed: false,
                        texture: None,
                    });
            let _ = proxy.send_event(UserEvent::WorkDone(
                id,
                Box::new(WorkResult::Overwrite(done)),
            ));
        });
        Ok(())
    }

    fn finish_overwrite_job(&mut self, done: OverwriteDone) {
        if let Some(img) = done.image {
            if done.transformed
                && let Some(gpu) = &mut self.gpu
            {
                gpu.set_image_prepared(&img, done.texture.as_ref());
            }
            self.image = Some(img);
        }
        match done.result {
            Ok(()) => {
                if let Some(path) = &self.path {
                    self.prefetcher.invalidate(path);
                }
                self.modified = false;
                self.rotation = 0;
                self.flipped = false;
                self.cropped = false;
                self.maybe_release_image();
                self.refresh_info();
                self.sidebar_dirty = true;
                self.header_dirty = true;
            }
            Err(e) => {
                if done.transformed {
                    self.rotation = 0;
                    self.flipped = false;
                }
                self.show_toast(format!("{}: {e}", tr("toast.save_failed")));
            }
        }
    }

    fn print(&mut self) {
        if self.printing || self.pending_work.is_some() || self.preview_active {
            return;
        }
        let anim_frame = self.anim.as_ref().map(|a| a.current().clone());
        let snapshot = if self.anim.is_none() {
            self.image.clone()
        } else {
            None
        };
        let path = self.path.clone();
        if anim_frame.is_none() && snapshot.is_none() && path.is_none() {
            return;
        }
        let (rotation, flipped) = if self.anim.is_none() {
            (self.rotation, self.flipped)
        } else {
            (0, false)
        };
        self.close_menu();
        self.printing = true;
        let proxy = self.proxy.clone();
        let title = self
            .path
            .as_ref()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .unwrap_or("Mithril")
            .to_string();
        std::thread::spawn(move || {
            let res = (|| -> Result<bool, String> {
                let base = if let Some(frame) = anim_frame {
                    frame
                } else if let Some(img) = snapshot {
                    img
                } else if let Some(p) = path {
                    loader::load(&p).map_err(|e| e.to_string())?.image
                } else {
                    return Err("no image".into());
                };
                let img = if rotation != 0 || flipped {
                    materialize_transform(base, rotation, flipped)
                } else {
                    base
                };
                print::print_image(&img, &title)
            })();
            let _ = proxy.send_event(UserEvent::Printed(res));
        });
    }

    fn handle_wayland_gesture(&mut self, ev: GestureEvent) {
        if self.pending_work.is_some() {
            return;
        }
        match ev {
            GestureEvent::PinchBegin => {
                self.pinch_tracker.begin();
            }
            GestureEvent::PinchEnd => {
                self.pinch_tracker.end();
            }
            GestureEvent::PinchUpdate {
                dx,
                dy,
                scale,
                rotation,
            } => {
                if self.dialog.is_some() || self.menu.is_some() {
                    return;
                }
                let Some(lay) = self.layout() else { return };
                let out = self.pinch_tracker.update(
                    dx,
                    dy,
                    scale,
                    rotation,
                    ZOOM_STEP,
                    lay.scale,
                    self.view.is_zoomed(),
                    !self.crop_active(),
                );
                if let Some(cw) = out.rotate {
                    self.rotate(cw);
                    return;
                }
                if out.pan.0 != 0.0 || out.pan.1 != 0.0 {
                    self.pan_by(out.pan.0, out.pan.1, true);
                }
                if out.zoom_steps != 0.0 {
                    let (vx, vy, vw, vh) = lay.viewport();
                    let (px, py) = self.cursor;
                    let inside = px >= vx as f64
                        && px < (vx + vw as i32) as f64
                        && py >= vy as f64
                        && py < (vy + vh as i32) as f64;
                    let target = if inside {
                        self.cursor
                    } else {
                        (vx as f64 + vw as f64 * 0.5, vy as f64 + vh as f64 * 0.5)
                    };
                    self.zoom_at_point(target, out.zoom_steps, true);
                }
            }
            GestureEvent::SwipeBegin { fingers } => {
                self.swipe_tracker.begin(fingers);
            }
            GestureEvent::SwipeEnd => {
                self.swipe_tracker.end();
            }
            GestureEvent::SwipeUpdate { dx, dy } => {
                if self.dialog.is_some()
                    || self.menu.is_some()
                    || self.crop_active()
                    || self.view.is_zoomed()
                {
                    return;
                }
                if let Some(dir) = self.swipe_tracker.update(dx, dy, true) {
                    self.navigate(dir);
                }
            }
        }
    }

    fn draw_ratios(&self, cv: &mut Canvas, lay: &Layout) {
        let Some(c) = &self.crop else { return };
        let (x, y, w, h, _) = lay.ratio_panel();
        let rows = (0..PRESETS.len()).map(|i| (i, lay.ratio_row(i)));
        draw_ratios(
            cv,
            &self.font,
            c,
            (x, y, w, h),
            rows,
            self.ratio_hover,
            lay.scale,
        );
    }

    fn render(&mut self) {
        let now = Instant::now();
        let dt = if self.anim_active {
            now.duration_since(self.last_frame).as_secs_f32().min(0.05)
        } else {
            1.0 / 60.0
        };
        self.last_frame = now;
        let mut busy = false;
        let show_spinner = self.spinner_visible(now);
        if show_spinner {
            self.spinner_phase = (self.spinner_phase + dt * 4.2) % TAU;
            busy = true;
        }

        if self.side.step(dt, 16.0) {
            busy = true;
            self.header_dirty = true;
        }
        self.header_hide.to = if self.crop_active() || self.header_hidden {
            1.0
        } else {
            0.0
        };
        if self.header_hide.step(dt, 20.0) {
            busy = true;
        }
        self.sidebar_hide.to = if self.crop_active() { 1.0 } else { 0.0 };
        if self.sidebar_hide.step(dt, 20.0) {
            busy = true;
        }
        let is_crop_dragging = self.crop.as_ref().is_some_and(|c| c.drag.is_some());
        self.drag_hide.to = if is_crop_dragging { 1.0 } else { 0.0 };
        if self.drag_hide.step(dt, 24.0) {
            busy = true;
        }
        for (i, f) in self.fades.iter_mut().enumerate() {
            if f.step(dt, 20.0) {
                busy = true;
                if i == Hit::OpenFolder.index() {
                    self.sidebar_dirty = true;
                } else if i != Hit::Start.index() && i != Hit::StartFolder.index() {
                    self.header_dirty = true;
                }
            }
        }
        let mut image_moving = false;
        if self.appear.step(dt, 12.0) {
            image_moving = true;
        }
        if self.angle.step(dt, 14.0) {
            image_moving = true;
        }
        if let Some(c) = &mut self.crop
            && c.appear.step(dt, 20.0)
        {
            busy = true;
        }
        if self
            .crop
            .as_ref()
            .is_some_and(|c| c.canceling && c.appear.v <= 0.003)
        {
            self.crop = None;
            busy = true;
        }
        if let Some(menu) = &mut self.menu
            && menu.step(dt)
        {
            busy = true;
            self.menu_dirty = true;
        }
        if let Some(t) = &mut self.toast {
            if now >= t.until {
                t.appear.to = 0.0;
            }
            t.appear.step(dt, 16.0);
            busy = true;
        }
        if self
            .toast
            .as_ref()
            .is_some_and(|t| t.appear.to == 0.0 && t.appear.v == 0.0)
        {
            self.toast = None;
        }

        let Some(mut lay) = self.layout() else { return };
        let max_side_scroll = lay.sidebar_max_scroll();
        self.sidebar_scroll_target = self.sidebar_scroll_target.clamp(0.0, max_side_scroll);
        if (self.sidebar_scroll_target - self.sidebar_scroll).abs() > 0.1 {
            let factor = 1.0 - (-24.0 * dt).exp();
            self.sidebar_scroll += (self.sidebar_scroll_target - self.sidebar_scroll) * factor;
            self.sidebar_dirty = true;
            busy = true;
        } else if self.sidebar_scroll != self.sidebar_scroll_target {
            self.sidebar_scroll = self.sidebar_scroll_target;
            self.sidebar_dirty = true;
        }
        lay.sidebar_scroll = self.sidebar_scroll;
        let (w, h) = lay.win;
        if w == 0 || h == 0 {
            return;
        }
        let hh = lay.top_h as u32;
        let (vx, vy, vw, vh) = lay.viewport();

        let snap = (vw, vh) != self.last_vp;
        self.last_vp = (vw, vh);
        if let Some(dims) = self.image_dims() {
            self.view.clamp_pan(dims, (vw, vh));
            if self.view.step(dims, (vw, vh), dt, snap) {
                image_moving = true;
            }
        }
        if image_moving {
            busy = true;
        }

        let mut header = None;
        let mut sidebar = None;
        if self.header_dirty {
            self.header_dirty = false;
            let mut hb = vec![0u32; (w * hh) as usize];
            let is_fullscreen = self
                .window
                .as_ref()
                .is_some_and(|w| w.fullscreen().is_some());
            draw_header(
                &mut Canvas {
                    px: &mut hb,
                    w,
                    h: hh,
                    ox: 0,
                    oy: 0,
                    clip: None,
                },
                &self.font,
                &lay,
                self.info.as_ref(),
                self.siblings.len(),
                self.index,
                &self.fades,
                self.side.v,
                self.settings_open,
                is_fullscreen,
            );
            header = Some(hb);
        }
        if self.sidebar_dirty {
            self.sidebar_dirty = false;
            if lay.sidebar_w > 0 || self.sidebar_open() || !self.sidebar_ready {
                self.sidebar_ready = true;
                let sw = lay.sidebar_full as u32;
                let sh = (h as i32 - lay.side_oy()).max(1) as u32;
                let mut sb = vec![0u32; (sw * sh) as usize];
                draw_sidebar(
                    &mut Canvas {
                        px: &mut sb,
                        w: sw,
                        h: sh,
                        ox: w as i32 - lay.sidebar_full,
                        oy: lay.side_oy(),
                        clip: None,
                    },
                    &self.font,
                    &lay,
                    self.info.as_ref(),
                    &self.fades,
                );
                sidebar = Some((sb, sw, sh));
            }
        }

        let mut menu_buf = None;
        if self.menu_dirty {
            self.menu_dirty = false;
            if let Some(menu) = &self.menu {
                let (bx, by, bw, bh) = menu.bounds();
                let (mw, mh) = (bw as u32, bh as u32);
                let mut mb = vec![0u32; (mw * mh) as usize];
                menu.draw(
                    &mut Canvas {
                        px: &mut mb,
                        w: mw,
                        h: mh,
                        ox: bx,
                        oy: by,
                        clip: None,
                    },
                    &self.font,
                );
                menu_buf = Some((mb, mw, mh));
            }
        }

        let mut toast_buf = None;
        if let Some(t) = &mut self.toast
            && t.dirty
        {
            t.dirty = false;
            let s = lay.scale;
            let px = 14.0 * s;
            let max_w = (vw as f32 - 80.0 * s).max(40.0 * s);
            let text = ellipsize(&self.font, &t.text, px, max_w);
            let tw = text_width(&self.font, &text, px);
            let pad = (SHADOW_PAD * s).round();
            let (bw, bh) = (
                (tw + 36.0 * s + 2.0 * pad).ceil() as u32,
                (38.0 * s + 2.0 * pad).ceil() as u32,
            );
            let mut tb = vec![0u32; (bw * bh) as usize];
            {
                let mut cv = Canvas {
                    px: &mut tb,
                    w: bw,
                    h: bh,
                    ox: 0,
                    oy: 0,
                    clip: None,
                };
                let (fw, fh) = (bw as f32 - 2.0 * pad, bh as f32 - 2.0 * pad);
                surface(&mut cv, pad, pad, fw, fh, R_PILL * s, s);
                if let Some(lm) = self.font.horizontal_line_metrics(px) {
                    let baseline = pad + fh / 2.0 + (lm.ascent + lm.descent) / 2.0;
                    cv.text(
                        &self.font,
                        &text,
                        pad + (fw - tw) / 2.0,
                        baseline,
                        px,
                        theme::current().text,
                    );
                }
            }
            toast_buf = Some((tb, bw, bh));
        }

        let crop_scr = match &self.crop {
            Some(c) => self.crop_screen(&lay, c.rect),
            None => None,
        };
        if let Some(c) = &mut self.crop {
            let rw = (c.rect[2] - c.rect[0]).round().max(1.0) as u32;
            let rh = (c.rect[3] - c.rect[1]).round().max(1.0) as u32;
            let label = format!("{rw} × {rh}");
            if c.bar.label != label {
                c.bar.label = label;
                c.bar_dirty = true;
            }
            if c.bar.editing.is_none() {
                c.bar.buf_w = rw.to_string();
                c.bar.buf_h = rh.to_string();
            }
        }

        let mut bar_buf = None;
        if let Some(c) = &mut self.crop
            && c.bar_dirty
        {
            c.bar_dirty = false;
            let pad = c.bar.pad();
            let (bw, bh) = ((c.bar.w + 2 * pad) as u32, (c.bar.h + 2 * pad) as u32);
            let mut bb = vec![0u32; (bw * bh) as usize];
            c.bar.draw(
                &mut Canvas {
                    px: &mut bb,
                    w: bw,
                    h: bh,
                    ox: -pad,
                    oy: -pad,
                    clip: None,
                },
                &self.font,
            );
            bar_buf = Some((bb, bw, bh));
        }

        let mut dialog_buf = None;
        if self.dialog_dirty {
            self.dialog_dirty = false;
            if let Some(d) = &self.dialog {
                let pad = d.pad();
                let (dw, dh) = ((d.w + 2 * pad) as u32, (d.h + 2 * pad) as u32);
                let mut db = vec![0u32; (dw * dh) as usize];
                d.draw(
                    &mut Canvas {
                        px: &mut db,
                        w: dw,
                        h: dh,
                        ox: -pad,
                        oy: -pad,
                        clip: None,
                    },
                    &self.font,
                );
                dialog_buf = Some((db, dw, dh));
            }
        }

        let mut ratio_upload = None;
        let mut ratio_rect = None;
        if self.crop.is_some() {
            let (px, py, pw, ph, _) = lay.ratio_panel();
            let pad = ((SHADOW_PAD + 2.0) * lay.scale).ceil();
            let (rw, rh) = (
                (pw + 2.0 * pad).ceil() as u32,
                (ph + 2.0 * pad).ceil() as u32,
            );
            let (rx, ry) = ((px - pad).floor() as i32, (py - pad).floor() as i32);
            ratio_rect = Some((rw, rh, rx, ry));
            if self.ratio_dirty {
                self.ratio_dirty = false;
                let mut rb = vec![0u32; (rw * rh) as usize];
                self.draw_ratios(
                    &mut Canvas {
                        px: &mut rb,
                        w: rw,
                        h: rh,
                        ox: rx,
                        oy: ry,
                        clip: None,
                    },
                    &lay,
                );
                ratio_upload = Some((rb, rw, rh));
            }
        }

        let mut empty_upload = None;
        let mut empty_pos = None;
        if !self.has_image() && self.pending_load.is_none() {
            let sc = lay.scale;
            let (cx, y0) = lay.start_origin();
            let (ew, eh) = ((START_W * sc).round() as u32, (START_H * sc).round() as u32);
            let (ex, ey) = ((cx - ew as f32 / 2.0).round() as i32, y0.round() as i32);
            empty_pos = Some((ex, ey));
            if self.empty_dirty {
                self.empty_dirty = false;
                let lp = (LOGO_S * sc).round().max(1.0) as u32;
                if self.logo.as_ref().map(|l| l.0) != Some(lp) {
                    self.logo = Some((lp, logo_pixels(lp)));
                }
                let mut eb = vec![0u32; (ew * eh) as usize];
                if let Some((_, px)) = &self.logo {
                    let n = lp.min(ew) as usize;
                    let lx = (ew.saturating_sub(lp) / 2) as usize;
                    for row in 0..lp.min(eh) as usize {
                        let src = row * lp as usize;
                        let dst = row * ew as usize + lx;
                        if px.len() >= src + n {
                            eb[dst..dst + n].copy_from_slice(&px[src..src + n]);
                        }
                    }
                }
                draw_start(
                    &mut Canvas {
                        px: &mut eb,
                        w: ew,
                        h: eh,
                        ox: ex,
                        oy: ey,
                        clip: None,
                    },
                    &self.font,
                    &lay,
                    self.fades[Hit::Start.index()].v,
                    self.fades[Hit::StartFolder.index()].v,
                );
                empty_upload = Some((eb, ew, eh));
            }
        }

        let mut loading_buf = None;
        if show_spinner {
            let s = lay.scale;
            let d = (38.0 * s).round().max(22.0);
            let pad = 1.0;
            let (bw, bh) = ((d + 2.0 * pad) as u32, (d + 2.0 * pad) as u32);
            let mut lb = vec![0u32; (bw * bh) as usize];
            {
                let mut cv = Canvas {
                    px: &mut lb,
                    w: bw,
                    h: bh,
                    ox: 0,
                    oy: 0,
                    clip: None,
                };
                let t = theme::current();
                let rr = d / 2.0;
                cv.round_rect_grad(pad, pad, d, d, rr, t.edge_top, t.edge_bot);
                cv.round_rect_grad(
                    pad + 1.0,
                    pad + 1.0,
                    d - 2.0,
                    d - 2.0,
                    rr - 1.0,
                    t.surf_top,
                    t.surf_bot,
                );
                let (cx, cy) = (pad + rr, pad + rr);
                let r = d * 0.27;
                let th = (2.2 * s).max(1.5);
                cv.ring_alpha(cx, cy, r, th, t.dim, 0.18);
                cv.arc(cx, cy, r, th, self.spinner_phase, 1.9, t.accent, 1.0);
            }
            loading_buf = Some((lb, bw, bh));
        }

        let draw_dims = self.raw_image_dims();
        let base_rot = if self.anim.is_none() {
            self.rotation as f32 * FRAC_PI_2
        } else {
            0.0
        };
        let draw_flip = self.anim.is_none() && self.flipped;
        let Some(gpu) = self.gpu.as_mut() else { return };
        if let Some(anim) = &mut self.anim
            && let Some(frame) = anim.take_dirty()
        {
            gpu.set_anim_frame(frame);
        }
        if let Some(hb) = &header {
            gpu.set_overlay(gpu::HEADER, hb, w, hh);
        }
        if let Some((sb, sw, sh)) = &sidebar {
            gpu.set_overlay(gpu::SIDEBAR, sb, *sw, *sh);
        }
        if let Some((mb, mw, mh)) = &menu_buf {
            gpu.set_overlay(gpu::MENU, mb, *mw, *mh);
        }
        if let Some((tb, bw, bh)) = &toast_buf {
            gpu.set_overlay(gpu::TOAST, tb, *bw, *bh);
        }
        if let Some((bb, bw, bh)) = &bar_buf {
            gpu.set_overlay(gpu::BAR, bb, *bw, *bh);
        }
        if let Some((db, dw, dh)) = &dialog_buf {
            gpu.set_overlay(gpu::DIALOG, db, *dw, *dh);
        }
        if let Some((eb, ew, eh)) = &empty_upload {
            gpu.set_overlay(gpu::EMPTY, eb, *ew, *eh);
        }
        if let Some((lb, bw, bh)) = &loading_buf {
            gpu.set_overlay(gpu::LOADING, lb, *bw, *bh);
        }
        if let Some((rb, rw, rh)) = &ratio_upload {
            gpu.set_overlay(gpu::RATIOS, rb, *rw, *rh);
        }

        let square = self
            .window
            .as_ref()
            .is_none_or(|win| win.is_maximized() || win.fullscreen().is_some());
        gpu.begin(w, h, if square { 0.0 } else { R_WINDOW * lay.scale });
        let bg_alpha = if gpu.is_transparent() {
            self.config.opacity as f32 / 100.0
        } else {
            1.0
        };
        gpu.draw_overlay_scaled(gpu::BG, (0.0, 0.0, w as f32, h as f32), bg_alpha);

        if let Some(dims) = draw_dims {
            let k = self.view.cur_scale * (0.96 + 0.04 * self.appear.v);
            let (dw, dh) = (dims.0 as f32 * k, dims.1 as f32 * k);
            let cx = vx as f32 + vw as f32 / 2.0 + self.view.cur_pan.0;
            let cy = vy as f32 + vh as f32 / 2.0 + self.view.cur_pan.1;
            let (mut rx, mut ry, mut rw, mut rh) = (cx - dw / 2.0, cy - dh / 2.0, dw, dh);
            if !image_moving {
                rx = rx.round();
                ry = ry.round();
                rw = rw.round();
                rh = rh.round();
            }
            gpu.draw_image(
                (rx, ry, rw, rh),
                (vx, vy, vw, vh),
                self.appear.v,
                self.angle.v,
                base_rot,
                draw_flip,
                self.src.map(|s| s.has_alpha).unwrap_or(false),
                theme::current().is_light,
            );
        }
        if let Some((c, im)) = crop_scr {
            let crop_alpha = self.crop.as_ref().map(|cr| cr.appear.v).unwrap_or(1.0);
            draw_crop(gpu, lay.scale, c, im, (vx, vy, vw, vh), crop_alpha);
        }

        if let Some((ex, ey)) = empty_pos {
            gpu.draw_overlay(gpu::EMPTY, ex, ey, 1.0);
        }
        let s_alpha = 1.0 - self.sidebar_hide.v;
        if lay.sidebar_w > 0 && s_alpha > 0.001 {
            let s_shift = (self.sidebar_hide.v * lay.sidebar_w as f32).round() as i32;
            gpu.draw_overlay(
                gpu::SIDEBAR,
                w as i32 - lay.sidebar_w + s_shift,
                lay.side_oy(),
                s_alpha,
            );
        }
        let h_alpha = 1.0 - self.header_hide.v;
        if h_alpha > 0.001 {
            let h_lift = -((self.header_hide.v * lay.top_h as f32).round() as i32);
            gpu.draw_overlay(gpu::HEADER, 0, h_lift, h_alpha);
        }
        let drag_alpha = 1.0 - self.drag_hide.v;
        if let (Some((rw, _, rx, ry)), Some(c)) = (ratio_rect, &self.crop) {
            let t = 1.0 - c.appear.v;
            let travel = (vx + vw as i32 - rx) as f32;
            let shift = (t * travel.max(rw as f32) + self.drag_hide.v * travel.max(rw as f32))
                .round() as i32;
            let a = c.appear.v * drag_alpha;
            if a > 0.001 {
                gpu.draw_overlay(gpu::RATIOS, rx + shift, ry, a);
            }
        }
        if let Some(c) = &self.crop {
            let (bx, by) = c.bar.origin((vx, vy, vw, vh));
            let pad = c.bar.pad();
            let lift =
                (((1.0 - c.appear.v) * 18.0 + self.drag_hide.v * 36.0) * lay.scale).round() as i32;
            let a = c.appear.v * drag_alpha;
            if a > 0.001 {
                gpu.draw_overlay(gpu::BAR, bx - pad, by - pad + lift, a);
            }
        }
        if let Some(menu) = &self.menu {
            let (bx, by, ..) = menu.bounds();
            let lift = ((1.0 - menu.appear.v) * 6.0 * lay.scale) as i32;
            gpu.draw_overlay(gpu::MENU, bx, by + lift, menu.appear.v);
        }
        if let Some(t) = &self.toast
            && let Some((bw, bh)) = gpu.overlay_size(gpu::TOAST)
        {
            let x = vx + (vw as i32 - bw) / 2;
            let lift = if self.crop.as_ref().is_some_and(|c| !c.canceling) {
                (56.0 * lay.scale) as i32
            } else {
                0
            };
            let y = vy + vh as i32 - bh - (28.0 * lay.scale) as i32 - lift
                + lay.pad()
                + ((1.0 - t.appear.v) * 8.0 * lay.scale) as i32;
            gpu.draw_overlay(gpu::TOAST, x, y, t.appear.v);
        }
        if show_spinner && let Some((bw, bh)) = gpu.overlay_size(gpu::LOADING) {
            let x = vx + (vw as i32 - bw) / 2;
            let y = vy + (vh as i32 - bh) / 2;
            gpu.draw_overlay(gpu::LOADING, x, y, 1.0);
        }
        if let Some(d) = &self.dialog {
            gpu.draw_overlay_scaled(gpu::BLACK, (0.0, 0.0, w as f32, h as f32), 0.5);
            let (dx, dy) = d.origin(lay.win);
            let pad = d.pad();
            gpu.draw_overlay(gpu::DIALOG, dx - pad, dy - pad, 1.0);
        }
        gpu.present();

        self.anim_active = busy;
        if now.elapsed() > Duration::from_millis(30) {
            self.last_frame = Instant::now() - Duration::from_millis(16);
        }
        if busy {
            self.redraw();
        }
    }
}

impl ApplicationHandler<UserEvent> for App {
    fn resumed(&mut self, el: &ActiveEventLoop) {
        if self.gpu.is_some() {
            return;
        }
        let title = self
            .path
            .as_ref()
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "Mithril".into());

        let attrs = Window::default_attributes()
            .with_title(title)
            .with_decorations(false)
            .with_transparent(true)
            .with_inner_size(LogicalSize::new(1000.0, 720.0))
            .with_min_inner_size(LogicalSize::new(420.0, 280.0))
            .with_window_icon(window_icon());
        #[cfg(target_os = "linux")]
        let attrs = {
            use winit::platform::{
                wayland::WindowAttributesExtWayland, x11::WindowAttributesExtX11,
            };
            let attrs = WindowAttributesExtWayland::with_name(attrs, APP_ID, APP_ID);
            WindowAttributesExtX11::with_name(attrs, APP_ID, APP_ID)
        };

        match Gpu::new(el, attrs) {
            Ok((window, mut gpu)) => {
                gpu.set_overlay(gpu::BG, &theme::bg_texture(), 1, 1);
                gpu.set_overlay(gpu::BLACK, &[0xff00_0000], 1, 1);
                gpu.set_overlay(gpu::WHITE, &[0xffff_ffff], 1, 1);
                self.wayland_gestures =
                    wayland_gestures::start(&window, self.proxy.clone(), UserEvent::WaylandGesture);
                if self.start_fullscreen {
                    self.start_fullscreen = false;
                    window.set_fullscreen(Some(Fullscreen::Borderless(None)));
                }
                window.request_redraw();
                self.window = Some(window);
                self.gpu = Some(gpu);
                if let Some(handle) = self.startup_load.take() {
                    self.adopt_startup_load(handle);
                }
            }
            Err(e) => {
                eprintln!("mithril: failed to launch OpenGL: {e}");
                el.exit();
            }
        }
    }

    fn user_event(&mut self, el: &ActiveEventLoop, event: UserEvent) {
        match event {
            UserEvent::Copied(done) => {
                self.copying = None;
                self.clipboard = done.clipboard;
                match done.result {
                    Ok(msg) => self.show_toast(msg),
                    Err(e) => {
                        self.show_toast(format!("{}: {e}", tr("toast.copy_failed")));
                    }
                }
                self.redraw();
            }
            UserEvent::WorkDone(id, result) => {
                if self.pending_work.as_ref().is_none_or(|w| w.id != id) {
                    return;
                }
                let pending = self.pending_work.take().unwrap();
                match (pending.kind, *result) {
                    (WorkKind::Crop, WorkResult::Crop(res)) => self.finish_crop_job(res),
                    (WorkKind::SaveCopy(goal), WorkResult::SaveCopy(done)) => {
                        self.finish_save_copy_job(goal, done, el)
                    }
                    (WorkKind::Overwrite, WorkResult::Overwrite(done)) => {
                        self.finish_overwrite_job(done)
                    }
                    _ => {}
                }
                self.redraw();
            }
            UserEvent::Picked(path) => {
                self.picking = false;
                if let Some(path) = path {
                    self.open_external(path);
                }
            }
            UserEvent::PickedFolder(dir) => {
                self.picking = false;
                if let Some(dir) = dir {
                    self.open_dir(dir);
                }
            }
            UserEvent::Printed(res) => {
                self.printing = false;
                match res {
                    Ok(true) => self.show_toast(tr("toast.print_sent").to_string()),
                    Ok(false) => {}
                    Err(e) => {
                        let short: String =
                            e.lines().next().unwrap_or("").chars().take(60).collect();
                        let msg = if short.is_empty() {
                            tr("toast.print_failed").to_string()
                        } else {
                            format!("{}: {short}", tr("toast.print_failed"))
                        };
                        self.show_toast(msg);
                    }
                }
            }
            UserEvent::Prefetched(job_gen, path, cached) => {
                self.prefetcher.insert(job_gen, path, *cached);
            }
            UserEvent::Opened(gen_id, result) => self.handle_load_result(gen_id, result),
            UserEvent::Wallpaper(res) => match res {
                Ok(true) => self.show_toast(tr("toast.wallpaper_set").to_string()),
                Ok(false) => {}
                Err(e) => {
                    let msg = format!("{}: {e}", tr("toast.wallpaper_failed"));
                    self.show_toast(msg);
                }
            },
            UserEvent::WaylandGesture(ev) => self.handle_wayland_gesture(ev),
        }
    }

    fn exiting(&mut self, _el: &ActiveEventLoop) {
        self.wayland_gestures = None;
        self.prefetcher.shutdown();
        self.gpu = None;
        self.window = None;
    }

    fn about_to_wait(&mut self, el: &ActiveEventLoop) {
        if self.exit_requested {
            el.exit();
            return;
        }
        let now = Instant::now();
        let mut next = None;
        if let Some(anim) = self.anim.as_mut() {
            let changed = anim.tick(now);
            next = Some(anim.next_at());
            if changed {
                self.redraw();
            }
        }
        if let Some(started) = self.spinner_started() {
            let show_at = started + SPINNER_DELAY;
            let spin_next = if now >= show_at {
                self.redraw();
                now + Duration::from_millis(16)
            } else {
                show_at
            };
            next = Some(next.map_or(spin_next, |n| n.min(spin_next)));
        }
        match next {
            Some(t) => el.set_control_flow(ControlFlow::WaitUntil(t)),
            None => el.set_control_flow(ControlFlow::Wait),
        }
    }

    fn window_event(&mut self, el: &ActiveEventLoop, _: WindowId, event: WindowEvent) {
        if self.pending_work.is_some() {
            match &event {
                WindowEvent::RedrawRequested
                | WindowEvent::Resized(_)
                | WindowEvent::ScaleFactorChanged { .. }
                | WindowEvent::ModifiersChanged(_) => {}
                _ => return,
            }
        }
        match event {
            WindowEvent::CloseRequested => self.request_exit(el),
            WindowEvent::ModifiersChanged(m) => {
                self.shift = m.state().shift_key();
                self.ctrl = m.state().control_key();
            }
            WindowEvent::KeyboardInput { event, .. } => {
                let is_alt = matches!(
                    event.physical_key,
                    PhysicalKey::Code(KeyCode::AltLeft | KeyCode::AltRight)
                );
                if !event.state.is_pressed() {
                    if is_alt && self.alt_pending {
                        self.alt_pending = false;
                        if self.dialog.is_none() && !self.crop_active() {
                            self.close_menu();
                            self.toggle_header();
                        }
                    }
                    return;
                }
                if is_alt {
                    if !event.repeat {
                        self.alt_pending = true;
                    }
                    return;
                }
                self.alt_pending = false;
                if let Some(c) = &mut self.crop
                    && let Some(field) = c.bar.editing
                    && let Some(txt) = event.text.as_ref()
                {
                    let digits: String = txt.chars().filter(|ch| ch.is_ascii_digit()).collect();
                    if !digits.is_empty() {
                        let buf = match field {
                            CropField::W => &mut c.bar.buf_w,
                            CropField::H => &mut c.bar.buf_h,
                        };
                        if buf.len() < 5 {
                            buf.push_str(&digits);
                            c.bar_dirty = true;
                            self.redraw();
                            return;
                        }
                    }
                }
                if event.repeat && !is_repeat_key(event.physical_key) {
                    return;
                }
                if self.dialog.is_some() {
                    match event.physical_key {
                        PhysicalKey::Code(KeyCode::Escape) => self.close_dialog(),
                        PhysicalKey::Code(KeyCode::Enter | KeyCode::NumpadEnter) => {
                            self.dialog_action(DialogAction::Save, el)
                        }
                        _ => {}
                    }
                    return;
                }
                match event.physical_key {
                    PhysicalKey::Code(KeyCode::Escape) => {
                        if let Some(c) = &mut self.crop
                            && c.bar.editing.is_some()
                        {
                            c.bar.editing = None;
                            c.bar_dirty = true;
                            self.redraw();
                            return;
                        }
                        if self.crop_active() {
                            self.cancel_crop();
                        } else if self.menu.is_some() {
                            self.close_menu();
                        } else if self
                            .window
                            .as_ref()
                            .is_some_and(|w| w.fullscreen().is_some())
                        {
                            self.toggle_fullscreen();
                        } else {
                            self.request_exit(el);
                        }
                    }
                    PhysicalKey::Code(KeyCode::Enter | KeyCode::NumpadEnter) => {
                        if let Some(c) = &mut self.crop
                            && c.bar.editing.is_some()
                        {
                            self.commit_crop_field();
                            return;
                        }
                        if self.crop_active() {
                            self.apply_crop();
                        } else if !self.has_image() {
                            self.pick_file();
                        }
                    }
                    PhysicalKey::Code(KeyCode::Tab) => {
                        if let Some(c) = &mut self.crop
                            && let Some(field) = c.bar.editing
                        {
                            self.commit_crop_field();
                            if let Some(c) = &mut self.crop {
                                c.bar.editing = Some(match field {
                                    CropField::W => CropField::H,
                                    CropField::H => CropField::W,
                                });
                                c.bar_dirty = true;
                                self.redraw();
                            }
                        }
                    }
                    PhysicalKey::Code(KeyCode::Backspace) => {
                        if let Some(c) = &mut self.crop {
                            let buf = match c.bar.editing {
                                Some(CropField::W) => &mut c.bar.buf_w,
                                Some(CropField::H) => &mut c.bar.buf_h,
                                None => &mut String::new(),
                            };
                            if !buf.is_empty() {
                                buf.pop();
                                c.bar_dirty = true;
                                self.redraw();
                            }
                        }
                    }
                    PhysicalKey::Code(KeyCode::Digit0) | PhysicalKey::Code(KeyCode::Numpad0) => {
                        self.close_menu();
                        self.apply(Action::ResetZoom);
                    }
                    PhysicalKey::Code(KeyCode::Equal | KeyCode::NumpadAdd)
                        if self.crop.as_ref().is_none_or(|c| c.bar.editing.is_none()) =>
                    {
                        self.close_menu();
                        self.zoom_at_center(0.65);
                    }
                    PhysicalKey::Code(KeyCode::Minus | KeyCode::NumpadSubtract)
                        if self.crop.as_ref().is_none_or(|c| c.bar.editing.is_none()) =>
                    {
                        self.close_menu();
                        self.zoom_at_center(-0.65);
                    }
                    PhysicalKey::Code(KeyCode::KeyO) if self.ctrl && self.shift => {
                        self.pick_folder()
                    }
                    PhysicalKey::Code(KeyCode::KeyO) if self.ctrl => self.pick_file(),
                    PhysicalKey::Code(KeyCode::KeyR) if self.ctrl => {
                        self.close_menu();
                        self.flip(!self.shift);
                    }
                    PhysicalKey::Code(KeyCode::KeyR) if !self.ctrl => {
                        self.close_menu();
                        self.rotate(!self.shift);
                    }
                    PhysicalKey::Code(KeyCode::KeyC) if self.ctrl => {
                        self.close_menu();
                        self.copy_image();
                    }
                    PhysicalKey::Code(KeyCode::KeyC) => {
                        self.close_menu();
                        self.start_crop();
                    }
                    PhysicalKey::Code(KeyCode::KeyP) if self.ctrl => {
                        self.close_menu();
                        self.print();
                    }
                    PhysicalKey::Code(KeyCode::Delete) => {
                        self.close_menu();
                        self.request_delete();
                    }
                    PhysicalKey::Code(KeyCode::ArrowRight | KeyCode::PageDown) => {
                        self.nav_key(1, event.repeat);
                    }
                    PhysicalKey::Code(KeyCode::ArrowLeft | KeyCode::PageUp) => {
                        self.nav_key(-1, event.repeat);
                    }
                    PhysicalKey::Code(KeyCode::KeyI) => self.toggle_sidebar(),
                    PhysicalKey::Code(KeyCode::F11) => {
                        self.close_menu();
                        self.toggle_fullscreen();
                    }
                    _ => {}
                }
            }
            WindowEvent::Resized(size) => {
                if let Some(gpu) = &mut self.gpu {
                    gpu.resize(size.width, size.height);
                }
                if self.settings_open {
                    self.open_settings();
                } else {
                    self.close_menu();
                }
                self.header_dirty = true;
                self.sidebar_dirty = true;
                self.redraw();
            }
            WindowEvent::ScaleFactorChanged { .. } => {
                if let Some(lay) = self.layout() {
                    if self.dialog.is_some() {
                        self.dialog = Some(Dialog::unsaved(&self.font, lay.scale));
                        self.dialog_dirty = true;
                    }
                    if let Some(c) = &mut self.crop {
                        c.bar = CropBar::new(&self.font, lay.scale);
                        c.bar_dirty = true;
                    }
                }
                self.header_dirty = true;
                self.sidebar_dirty = true;
                self.redraw();
            }
            WindowEvent::MouseWheel { delta, phase, .. } => {
                if self.dialog.is_some() {
                    return;
                }
                let scale = self.layout().map(|l| l.scale).unwrap_or(1.0).max(0.25);
                if let Some(menu) = &mut self.menu {
                    let steps = match delta {
                        MouseScrollDelta::LineDelta(_, y) => y,
                        MouseScrollDelta::PixelDelta(p) => p.y as f32 / (36.0 * scale),
                    };
                    if menu.scroll(steps) {
                        menu.update_cursor(self.cursor, &self.font);
                        self.menu_dirty = true;
                        self.redraw();
                        return;
                    }
                    if menu.contains(self.cursor) {
                        return;
                    }
                    self.close_menu();
                    return;
                }
                if self.sidebar_open()
                    && !self.crop_active()
                    && let Some(lay) = self.layout()
                    && lay.on_sidebar(self.cursor)
                {
                    let max_scroll = lay.sidebar_max_scroll();
                    if max_scroll > 0.0 {
                        let steps = match delta {
                            MouseScrollDelta::LineDelta(_, y) => y,
                            MouseScrollDelta::PixelDelta(p) => p.y as f32 / (36.0 * scale),
                        };
                        let old = self.sidebar_scroll_target;
                        self.sidebar_scroll_target = (self.sidebar_scroll_target
                            - steps * 36.0 * scale)
                            .clamp(0.0, max_scroll);
                        if (old - self.sidebar_scroll_target).abs() > 0.1 {
                            self.update_pointer();
                            self.redraw();
                        }
                    }
                    return;
                }
                let (can_pan_x, can_pan_y) = self
                    .layout()
                    .and_then(|lay| {
                        let (_, _, vw, vh) = lay.viewport();
                        self.image_dims()
                            .map(|dims| self.view.can_pan(dims, (vw, vh)))
                    })
                    .unwrap_or((false, false));
                let allow_nav = !self.crop_active() && self.dialog.is_none() && self.menu.is_none();
                match self.scroll_tracker.handle(
                    delta,
                    phase,
                    scale,
                    self.ctrl,
                    self.shift,
                    self.view.is_zoomed(),
                    can_pan_x,
                    can_pan_y,
                    allow_nav,
                    Instant::now(),
                ) {
                    ScrollAction::Zoom(steps) => self.zoom_at_point(self.cursor, steps, false),
                    ScrollAction::Pan(dx, dy) => self.pan_by(dx, dy, true),
                    ScrollAction::Navigate(dir) => self.navigate(dir),
                    ScrollAction::None => {}
                }
            }
            WindowEvent::PinchGesture { delta, .. } => {
                if self.dialog.is_some() || self.menu.is_some() {
                    return;
                }
                if delta.is_finite() && delta != 0.0 {
                    let factor = (1.0 + delta as f32).clamp(0.1, 10.0);
                    let steps = factor.ln() / ZOOM_STEP.ln();
                    if let Some(lay) = self.layout() {
                        let (vx, vy, vw, vh) = lay.viewport();
                        let (px, py) = self.cursor;
                        let inside = px >= vx as f64
                            && px < (vx + vw as i32) as f64
                            && py >= vy as f64
                            && py < (vy + vh as i32) as f64;
                        let target = if inside {
                            self.cursor
                        } else {
                            (vx as f64 + vw as f64 * 0.5, vy as f64 + vh as f64 * 0.5)
                        };
                        self.zoom_at_point(target, steps, false);
                    }
                }
            }
            WindowEvent::Touch(touch) => {
                if self.dialog.is_some() || self.menu.is_some() {
                    self.touch_tracker.reset();
                    return;
                }
                let pos = (touch.location.x, touch.location.y);
                if touch.phase == winit::event::TouchPhase::Started {
                    self.cursor = pos;
                }
                let scale = self.layout().map(|l| l.scale).unwrap_or(1.0).max(0.25);
                match self.touch_tracker.handle(
                    touch.id,
                    touch.phase,
                    pos,
                    scale,
                    ZOOM_STEP,
                    self.view.is_zoomed(),
                    !self.crop_active(),
                ) {
                    TouchAction::Pan(dx, dy) => self.pan_by(dx, dy, true),
                    TouchAction::PinchZoom { center, steps, pan } => {
                        if pan.0 != 0.0 || pan.1 != 0.0 {
                            self.pan_by(pan.0, pan.1, true);
                        }
                        if steps != 0.0 {
                            self.zoom_at_point(center, steps, true);
                        }
                    }
                    TouchAction::Navigate(dir) => self.navigate(dir),
                    TouchAction::Rotate(cw) => self.rotate(cw),
                    TouchAction::None => {}
                }
            }
            WindowEvent::RotationGesture { delta, phase, .. } => {
                if self.dialog.is_some() || self.crop_active() {
                    return;
                }
                if phase == TouchPhase::Started {
                    self.gesture_rotation = 0.0;
                }
                self.gesture_rotation += delta;
                if self.gesture_rotation >= 35.0 {
                    self.gesture_rotation = 0.0;
                    self.rotate(true);
                } else if self.gesture_rotation <= -35.0 {
                    self.gesture_rotation = 0.0;
                    self.rotate(false);
                }
                if matches!(phase, TouchPhase::Ended | TouchPhase::Cancelled) {
                    self.gesture_rotation = 0.0;
                }
            }
            WindowEvent::MouseInput {
                state,
                button: MouseButton::Back,
                ..
            } if state.is_pressed() => {
                if self.dialog.is_none() && self.menu.is_none() {
                    self.navigate(-1);
                }
            }
            WindowEvent::MouseInput {
                state,
                button: MouseButton::Forward,
                ..
            } if state.is_pressed() => {
                if self.dialog.is_none() && self.menu.is_none() {
                    self.navigate(1);
                }
            }
            WindowEvent::MouseInput {
                state,
                button: MouseButton::Right,
                ..
            } if state.is_pressed() => {
                if self.dialog.is_some() || self.crop_active() {
                    return;
                }
                let Some(lay) = self.layout() else { return };
                let (vx, vy, vw, vh) = lay.viewport();
                let (px, py) = self.cursor;
                let inside = px >= vx as f64
                    && px < (vx + vw as i32) as f64
                    && py >= vy as f64
                    && py < (vy + vh as i32) as f64;
                if inside && self.has_image() {
                    self.open_menu();
                } else {
                    self.close_menu();
                }
            }
            WindowEvent::MouseInput {
                state,
                button: MouseButton::Left,
                ..
            } => {
                if state.is_pressed() {
                    self.alt_pending = false;
                }
                if !state.is_pressed() {
                    if self.dragging {
                        self.click_tracker.on_release(self.cursor, Instant::now());
                    }
                    self.dragging = false;
                    if let Some(c) = &mut self.crop
                        && c.drag.is_some()
                    {
                        c.drag = None;
                        self.redraw();
                    }
                    return;
                }
                if self.dialog.is_some() {
                    self.click_tracker.clear();
                    let action = self
                        .layout()
                        .and_then(|lay| self.dialog_local(&lay))
                        .and_then(|p| self.dialog.as_ref().and_then(|d| d.action_at(p)));
                    if let Some(a) = action {
                        self.dialog_action(a, el);
                    }
                    return;
                }
                if let Some(menu) = &mut self.menu {
                    self.click_tracker.clear();
                    if let Some(a) = menu.action_under(self.cursor) {
                        self.close_menu();
                        self.apply(a);
                        return;
                    }
                    if menu.handle_click(self.cursor, &self.font) {
                        self.menu_dirty = true;
                        self.redraw();
                        return;
                    }
                    if menu.contains(self.cursor) {
                        return;
                    }
                    self.close_menu();
                    return;
                }
                let (Some(window), Some(lay)) = (self.window.clone(), self.layout()) else {
                    return;
                };
                if !window.is_maximized()
                    && window.fullscreen().is_none()
                    && let Some(dir) = edge_dir(self.cursor, lay.win, (EDGE * lay.scale) as f64)
                {
                    self.click_tracker.clear();
                    let _ = window.drag_resize_window(dir);
                    return;
                }
                if let Some(p) = self.bar_local(&lay) {
                    let action = self.crop.as_ref().and_then(|c| c.bar.action_at(p));
                    match action {
                        Some(BarAction::Cancel) => {
                            self.cancel_crop();
                            return;
                        }
                        Some(BarAction::Apply) => {
                            self.commit_crop_field();
                            self.apply_crop();
                            return;
                        }
                        Some(BarAction::EditW) => {
                            if let Some(c) = &mut self.crop {
                                let cur_w = (c.rect[2] - c.rect[0]).round() as u32;
                                c.bar.buf_w = cur_w.to_string();
                                let cur_h = (c.rect[3] - c.rect[1]).round() as u32;
                                c.bar.buf_h = cur_h.to_string();
                                c.bar.editing = Some(CropField::W);
                                c.bar_dirty = true;
                                self.redraw();
                            }
                            return;
                        }
                        Some(BarAction::EditH) => {
                            if let Some(c) = &mut self.crop {
                                let cur_w = (c.rect[2] - c.rect[0]).round() as u32;
                                c.bar.buf_w = cur_w.to_string();
                                let cur_h = (c.rect[3] - c.rect[1]).round() as u32;
                                c.bar.buf_h = cur_h.to_string();
                                c.bar.editing = Some(CropField::H);
                                c.bar_dirty = true;
                                self.redraw();
                            }
                            return;
                        }
                        None => {
                            if let Some(c) = &mut self.crop
                                && c.bar.editing.is_some()
                            {
                                self.commit_crop_field();
                            }
                        }
                    }
                    let on_bar = self.crop.as_ref().is_some_and(|c| {
                        p.0 >= 0.0 && p.1 >= 0.0 && p.0 < c.bar.w as f32 && p.1 < c.bar.h as f32
                    });
                    if on_bar {
                        return;
                    }
                }
                if self.crop_active() {
                    if let Some(i) = lay.ratio_at(self.cursor) {
                        self.set_crop_preset(i);
                        return;
                    }
                    if lay.on_ratio_panel(self.cursor) {
                        return;
                    }
                }
                if self.crop_active() && lay.hit(self.cursor).is_none() && self.crop_press(&lay) {
                    return;
                }
                match lay.hit(self.cursor) {
                    Some(Hit::Close) => {
                        self.click_tracker.clear();
                        self.request_exit(el);
                    }
                    Some(Hit::Fullscreen) => {
                        self.click_tracker.clear();
                        self.toggle_fullscreen();
                    }
                    Some(Hit::Info) => {
                        self.click_tracker.clear();
                        self.toggle_sidebar();
                    }
                    Some(Hit::More) => {
                        self.click_tracker.clear();
                        self.open_settings();
                    }
                    Some(Hit::OpenFolder) => {
                        self.click_tracker.clear();
                        self.open_folder();
                    }
                    Some(Hit::Open | Hit::StartFolder) => {
                        self.click_tracker.clear();
                        self.pick_folder();
                    }
                    Some(Hit::Start) => {
                        self.click_tracker.clear();
                        self.pick_file();
                    }
                    None if (lay.header_visible || !self.view.is_zoomed())
                        && self.cursor.1 < lay.top_h as f64
                        && self
                            .window
                            .as_ref()
                            .is_some_and(|w| w.fullscreen().is_none()) =>
                    {
                        self.click_tracker.clear();
                        let _ = window.drag_window();
                    }
                    None if self.cursor.0 < (lay.win.0 as i32 - lay.sidebar_w) as f64 => {
                        if self.has_image()
                            && !self.crop_active()
                            && self
                                .click_tracker
                                .on_press(self.cursor, lay.scale, Instant::now())
                        {
                            self.toggle_zoom_at(self.cursor);
                        } else {
                            self.dragging = true;
                        }
                    }
                    None => {
                        self.click_tracker.clear();
                    }
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                let new = (position.x, position.y);
                if self.dragging && self.has_image() {
                    let scale = self.layout().map(|l| l.scale).unwrap_or(1.0);
                    self.click_tracker.on_move(new, scale);
                    let dx = (new.0 - self.cursor.0) as f32;
                    let dy = (new.1 - self.cursor.1) as f32;
                    self.pan_by(dx, dy, true);
                }
                self.cursor = new;
                self.update_crop_drag();
                self.update_modal_hover();

                if let Some(menu) = &mut self.menu
                    && menu.update_cursor(new, &self.font)
                {
                    self.menu_dirty = true;
                    self.redraw();
                }

                self.update_pointer();
            }
            WindowEvent::CursorLeft { .. } => {
                self.dragging = false;
                self.click_tracker.clear();
                if let Some(c) = &mut self.crop
                    && c.drag.is_some()
                {
                    c.drag = None;
                    self.redraw();
                }
            }
            WindowEvent::Focused(false) => {
                self.alt_pending = false;
                self.dragging = false;
                self.click_tracker.clear();
                self.scroll_tracker.reset_all();
                self.pinch_tracker.end();
                self.swipe_tracker.end();
                self.touch_tracker.reset();
                self.gesture_rotation = 0.0;
                if let Some(c) = &mut self.crop
                    && c.drag.is_some()
                {
                    c.drag = None;
                    self.redraw();
                }
            }
            WindowEvent::DroppedFile(path) => self.open_external(path),
            WindowEvent::RedrawRequested => self.render(),
            _ => {}
        }
    }
}

fn materialize_transform(mut img: RgbaImage, rotation: u8, flipped: bool) -> RgbaImage {
    img = match rotation % 4 {
        1 => imageops::rotate90(&img),
        2 => imageops::rotate180(&img),
        3 => imageops::rotate270(&img),
        _ => img,
    };
    if flipped {
        imageops::flip_horizontal_in_place(&mut img);
    }
    img
}

fn write_image(
    img: &RgbaImage,
    w: &mut std::io::BufWriter<std::fs::File>,
    fmt: ImageFormat,
) -> Result<(), String> {
    if fmt == ImageFormat::Jpeg {
        let raw = img.as_raw();
        let mut rgb = Vec::with_capacity((img.width() * img.height()) as usize * 3);
        for px in raw.as_chunks::<4>().0 {
            rgb.extend_from_slice(&px[..3]);
        }
        let enc = image::codecs::jpeg::JpegEncoder::new_with_quality(w, 92);
        image::ImageEncoder::write_image(
            enc,
            &rgb,
            img.width(),
            img.height(),
            image::ExtendedColorType::Rgb8,
        )
        .map_err(|e| e.to_string())
    } else {
        img.write_to(w, fmt).map_err(|e| e.to_string())
    }
}

fn put_clipboard(clipboard: &mut Option<arboard::Clipboard>, img: &RgbaImage) -> String {
    let data = arboard::ImageData {
        width: img.width() as usize,
        height: img.height() as usize,
        bytes: Cow::Borrowed(img.as_raw()),
    };
    if clipboard.is_none() {
        *clipboard = arboard::Clipboard::new().ok();
    }
    match clipboard.as_mut() {
        Some(cb) => match cb.set_image(data) {
            Ok(()) => tr("toast.copied").to_string(),
            Err(e) => format!("{}: {e}", tr("toast.copy_failed")),
        },
        None => tr("toast.copy_failed").to_string(),
    }
}

fn run_crop_job(job: CropJob) -> Result<CropOutcome, String> {
    let raw = match job.image {
        Some(img) => img,
        None => loader::load(&job.path).map_err(|e| e.to_string())?.image,
    };
    let rotated_or_flipped = job.rotation != 0 || job.flipped;
    let mat = if rotated_or_flipped {
        materialize_transform(raw, job.rotation, job.flipped)
    } else {
        raw
    };
    let (iw, ih) = mat.dimensions();
    let x = (job.rect[0].round().max(0.0) as u32).min(iw.saturating_sub(1));
    let y = (job.rect[1].round().max(0.0) as u32).min(ih.saturating_sub(1));
    let w = ((job.rect[2] - job.rect[0]).round().max(1.0) as u32).min(iw - x);
    let h = ((job.rect[3] - job.rect[1]).round().max(1.0) as u32).min(ih - y);
    let backup = CropBackup {
        image: mat.clone(),
        src: job.src,
        info: job.info,
        modified: job.modified,
        rotation: 0,
        flipped: false,
        cropped: job.cropped,
    };
    if (x, y, w, h) == (0, 0, iw, ih) {
        let texture = if rotated_or_flipped {
            prepare_texture(&mat, job.max_tex)
        } else {
            None
        };
        Ok(CropOutcome::Full {
            image: mat,
            texture,
            backup,
            rotated_or_flipped,
        })
    } else {
        let cropped = imageops::crop_imm(&mat, x, y, w, h).to_image();
        let texture = prepare_texture(&cropped, job.max_tex);
        Ok(CropOutcome::Cropped {
            image: cropped,
            texture,
            backup,
        })
    }
}

static TEMP_SAVE_SEQ: AtomicU64 = AtomicU64::new(0);

fn write_image_atomic(
    target: &std::path::Path,
    img: &RgbaImage,
    fmt: ImageFormat,
) -> Result<(), String> {
    use std::io::Write;

    let parent = match target.parent() {
        Some(d) if !d.as_os_str().is_empty() => d,
        _ => std::path::Path::new("."),
    };
    let stem = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("image");
    let existing_perms = std::fs::metadata(target).ok().map(|m| m.permissions());
    let pid = std::process::id();
    let (tmp_path, file) = {
        let mut opened = None;
        for _ in 0..16 {
            let seq = TEMP_SAVE_SEQ.fetch_add(1, Ordering::Relaxed);
            let candidate = parent.join(format!(".{stem}.mithril-tmp-{pid}-{seq}"));
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&candidate)
            {
                Ok(f) => {
                    opened = Some((candidate, f));
                    break;
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e.to_string()),
            }
        }
        opened.ok_or_else(|| "failed to create temporary save file".to_string())?
    };

    let res = (|| -> Result<(), String> {
        let mut w = std::io::BufWriter::new(file);
        write_image(img, &mut w, fmt)?;
        w.flush().map_err(|e| e.to_string())?;
        let file = w.into_inner().map_err(|e| e.to_string())?;
        if let Some(perms) = existing_perms {
            let _ = file.set_permissions(perms);
        }
        file.sync_all().map_err(|e| e.to_string())?;
        drop(file);
        std::fs::rename(&tmp_path, target).map_err(|e| e.to_string())?;
        Ok(())
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp_path);
    }
    res
}

fn run_save_copy_job(job: SaveCopyJob) -> SaveCopyDone {
    if job.direct {
        let result = std::fs::copy(&job.src_path, &job.out_path)
            .map(|_| job.out_path.clone())
            .map_err(|e| e.to_string());
        return SaveCopyDone {
            result,
            image: None,
        };
    }
    let had_image = job.image.is_some();
    let raw = match job.image {
        Some(img) => img,
        None => match loader::load(&job.src_path) {
            Ok(l) => l.image,
            Err(e) => {
                return SaveCopyDone {
                    result: Err(e.to_string()),
                    image: None,
                };
            }
        },
    };
    let xformed;
    let img: &RgbaImage = if job.rotation != 0 || job.flipped {
        xformed = materialize_transform(raw.clone(), job.rotation, job.flipped);
        &xformed
    } else {
        &raw
    };
    let result = write_image_atomic(&job.out_path, img, job.fmt).map(|()| job.out_path.clone());
    SaveCopyDone {
        result,
        image: had_image.then_some(raw),
    }
}

fn run_overwrite_job(job: OverwriteJob) -> OverwriteDone {
    let had_image = job.image.is_some();
    let raw = match job.image {
        Some(img) => img,
        None => match loader::load(&job.path) {
            Ok(l) => l.image,
            Err(e) => {
                return OverwriteDone {
                    result: Err(e.to_string()),
                    image: None,
                    transformed: false,
                    texture: None,
                };
            }
        },
    };
    let transformed = job.rotation != 0 || job.flipped;
    let img = if transformed {
        materialize_transform(raw, job.rotation, job.flipped)
    } else {
        raw
    };
    let texture = if transformed {
        prepare_texture(&img, job.max_tex)
    } else {
        None
    };
    let result = write_image_atomic(&job.path, &img, job.fmt);
    OverwriteDone {
        result,
        image: (transformed || had_image).then_some(img),
        transformed,
        texture,
    }
}

const CLI_HELP: &str = "\
Mithril Viewer - fast, minimal GPU-accelerated image viewer

Usage:
  mithril-viewer [OPTIONS] [PATH]

Arguments:
  [PATH]  Image file or directory to open

Options:
  -f, --fullscreen   Start in fullscreen mode
  -F, --fit          Fit image to window for this session
  -t, --theme MODE   Override theme (system, neutral, dark, light)
  -l, --lang CODE    Override language (auto, en, ru, uk, de, fr, es, zh)
  -h, --help         Print this help and exit
  -V, --version      Print version and exit
      --             Treat remaining arguments as paths
";

#[derive(Default, Debug, PartialEq, Eq)]
struct CliOptions {
    path: Option<PathBuf>,
    fullscreen: bool,
    fit: bool,
    theme: Option<ThemeMode>,
    lang: Option<Option<String>>,
    help: bool,
    version: bool,
}

fn parse_theme_flag(val: &str) -> Result<ThemeMode, String> {
    match val.trim().to_ascii_lowercase().as_str() {
        "system" => Ok(ThemeMode::System),
        "neutral" => Ok(ThemeMode::Neutral),
        "dark" => Ok(ThemeMode::Dark),
        "light" => Ok(ThemeMode::Light),
        other => Err(format!(
            "invalid theme '{other}' (expected system, neutral, dark, light)"
        )),
    }
}

fn parse_lang_flag(val: &str) -> Result<Option<String>, String> {
    let code = val.trim().to_ascii_lowercase();
    if code == "auto" {
        return Ok(None);
    }
    if i18n::is_supported(&code) {
        return Ok(Some(code));
    }
    Err(format!(
        "invalid language '{code}' (expected auto, en, ru, uk, de, fr, es, zh)"
    ))
}

fn parse_cli<I: IntoIterator<Item = std::ffi::OsString>>(args: I) -> Result<CliOptions, String> {
    let mut opts = CliOptions::default();
    let mut iter = args.into_iter();
    let mut positional_only = false;

    while let Some(arg) = iter.next() {
        if !positional_only && arg == "--" {
            positional_only = true;
            continue;
        }
        if !positional_only && let Some(s) = arg.to_str() {
            match s {
                "-h" | "--help" => {
                    opts.help = true;
                    return Ok(opts);
                }
                "-V" | "--version" => {
                    opts.version = true;
                    return Ok(opts);
                }
                "-f" | "--fullscreen" => {
                    opts.fullscreen = true;
                    continue;
                }
                "-F" | "--fit" => {
                    opts.fit = true;
                    continue;
                }
                "-t" | "--theme" => {
                    let val = iter
                        .next()
                        .ok_or_else(|| format!("missing value for {s}"))?;
                    let val = val
                        .to_str()
                        .ok_or_else(|| format!("invalid UTF-8 value for {s}"))?;
                    opts.theme = Some(parse_theme_flag(val)?);
                    continue;
                }
                "-l" | "--lang" => {
                    let val = iter
                        .next()
                        .ok_or_else(|| format!("missing value for {s}"))?;
                    let val = val
                        .to_str()
                        .ok_or_else(|| format!("invalid UTF-8 value for {s}"))?;
                    opts.lang = Some(parse_lang_flag(val)?);
                    continue;
                }
                _ if let Some(val) = s.strip_prefix("--theme=") => {
                    opts.theme = Some(parse_theme_flag(val)?);
                    continue;
                }
                _ if let Some(val) = s.strip_prefix("--lang=") => {
                    opts.lang = Some(parse_lang_flag(val)?);
                    continue;
                }
                _ if s.starts_with('-') && s != "-" => {
                    return Err(format!("unknown option: {s}"));
                }
                _ => {}
            }
        }
        if opts.path.is_some() {
            return Err(format!("unexpected argument: {}", arg.to_string_lossy()));
        }
        opts.path = Some(PathBuf::from(arg));
    }
    Ok(opts)
}

fn main() {
    let cli = match parse_cli(std::env::args_os().skip(1)) {
        Ok(opts) => opts,
        Err(e) => {
            eprintln!("mithril-viewer: {e}\nTry 'mithril-viewer --help' for more information.");
            std::process::exit(2);
        }
    };
    if cli.help {
        print!("{CLI_HELP}");
        return;
    }
    if cli.version {
        println!("mithril-viewer {}", env!("CARGO_PKG_VERSION"));
        return;
    }

    let mut config = config::load();
    if let Some(t) = cli.theme {
        config.theme = t;
    }
    if let Some(lang) = cli.lang {
        config.language = lang;
    }
    if cli.fit {
        config.fit_to_window = true;
    }
    theme::init(config.theme);
    i18n::init(config.language.as_deref());

    let initial_path = match cli.path {
        Some(p) if p.is_dir() => match first_image(&p) {
            Some(first) => Some(first),
            None => {
                eprintln!(
                    "mithril-viewer: no supported images found in {}",
                    p.display()
                );
                std::process::exit(1);
            }
        },
        other => other,
    };

    // Decode the initial image and scan its folder while fonts, event loop, and EGL initialize.
    let startup_load = initial_path.clone().map(|path| {
        std::thread::spawn(move || {
            let loaded = loader::load(&path)
                .map(|l| {
                    let info = Info::gather(&path, l.image.dimensions(), l.format, l.has_alpha);
                    (l, info)
                })
                .map_err(|e| e.to_string());
            let siblings = if loaded.is_ok() {
                loader::siblings(&path)
            } else {
                (Vec::new(), 0)
            };
            StartupLoad { loaded, siblings }
        })
    });

    let font = Fonts::new(
        Font::from_bytes(
            &include_bytes!("../assets/fonts/InterVariable.ttf")[..],
            FontSettings::default(),
        )
        .expect("failed to load font"),
    );

    let event_loop = EventLoop::<UserEvent>::with_user_event().build().unwrap();
    let mut app = App::new(font, config, event_loop.create_proxy());
    app.path = initial_path;
    app.startup_load = startup_load;
    app.start_fullscreen = cli.fullscreen;

    event_loop.run_app(&mut app).unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_write_image_png_and_jpeg() {
        let dir = std::env::temp_dir().join(format!("mithril_write_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let img = RgbaImage::from_pixel(8, 8, image::Rgba([20, 140, 220, 255]));
        for (name, fmt) in [("a.png", ImageFormat::Png), ("b.jpg", ImageFormat::Jpeg)] {
            let path = dir.join(name);
            let file = std::fs::File::create(&path).unwrap();
            let mut w = std::io::BufWriter::new(file);
            write_image(&img, &mut w, fmt).unwrap();
            drop(w);
            let loaded = loader::load(&path).unwrap();
            assert_eq!(loaded.image.dimensions(), (8, 8));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_prepare_texture_downscales_to_max_tex() {
        let small = RgbaImage::new(64, 32);
        assert!(prepare_texture(&small, 64).is_none());
        let big = RgbaImage::new(200, 100);
        let tex = prepare_texture(&big, 128).expect("downscaled");
        assert_eq!(tex.dimensions(), (128, 64));
    }

    #[test]
    fn test_materialize_transform_dihedral() {
        let mut src = RgbaImage::new(2, 3);
        for y in 0..3 {
            for x in 0..2 {
                src.put_pixel(x, y, image::Rgba([(x * 80) as u8, (y * 60) as u8, 10, 255]));
            }
        }
        // R^4 == id
        let mut r = src.clone();
        for _ in 0..4 {
            r = materialize_transform(r, 1, false);
        }
        assert_eq!(r, src);
        // M * R == materialize(src, 1, true)
        let mr = imageops::flip_horizontal(&imageops::rotate90(&src));
        assert_eq!(materialize_transform(src.clone(), 1, true), mr);
        // V == M * R^2
        let v = imageops::flip_vertical(&src);
        assert_eq!(materialize_transform(src, 2, true), v);
    }

    #[test]
    fn test_crop_job_partial_and_rotated_full() {
        let img = RgbaImage::from_fn(4, 2, |x, y| {
            image::Rgba([(x * 50) as u8, (y * 80) as u8, 7, 255])
        });
        let partial = run_crop_job(CropJob {
            path: PathBuf::from("unused.png"),
            rect: [1.0, 0.0, 3.0, 2.0],
            rotation: 0,
            flipped: false,
            image: Some(img.clone()),
            src: None,
            info: None,
            modified: false,
            cropped: false,
            max_tex: 16_384,
        })
        .unwrap();
        match partial {
            CropOutcome::Cropped {
                image,
                texture,
                backup,
            } => {
                assert_eq!(image.dimensions(), (2, 2));
                assert_eq!(image.get_pixel(0, 0), img.get_pixel(1, 0));
                assert_eq!(backup.image.dimensions(), (4, 2));
                assert!(texture.is_none());
            }
            CropOutcome::Full { .. } => panic!("expected partial crop"),
        }

        let full = run_crop_job(CropJob {
            path: PathBuf::from("unused.png"),
            rect: [0.0, 0.0, 2.0, 4.0],
            rotation: 1,
            flipped: false,
            image: Some(img),
            src: None,
            info: None,
            modified: true,
            cropped: false,
            max_tex: 16_384,
        })
        .unwrap();
        match full {
            CropOutcome::Full {
                image,
                texture,
                backup,
                rotated_or_flipped,
            } => {
                assert!(rotated_or_flipped);
                assert_eq!(image.dimensions(), (2, 4));
                assert_eq!(backup.image.dimensions(), (2, 4));
                assert!(texture.is_none());
            }
            CropOutcome::Cropped { .. } => panic!("expected full crop"),
        }
    }

    #[test]
    fn test_save_copy_job_writes_transformed_copy_and_restores_image() {
        let dir =
            std::env::temp_dir().join(format!("mithril_save_copy_job_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("src.png");
        let img = RgbaImage::from_fn(4, 2, |x, y| {
            image::Rgba([(x * 40) as u8, (y * 100) as u8, 8, 255])
        });
        let file = std::fs::File::create(&src).unwrap();
        let mut w = std::io::BufWriter::new(file);
        write_image(&img, &mut w, ImageFormat::Png).unwrap();
        drop(w);

        let out = dir.join("out.png");
        let done = run_save_copy_job(SaveCopyJob {
            src_path: src.clone(),
            out_path: out.clone(),
            fmt: ImageFormat::Png,
            direct: false,
            rotation: 1,
            flipped: false,
            image: Some(img.clone()),
        });
        assert!(done.result.is_ok());
        assert_eq!(done.image.as_ref().unwrap(), &img);
        assert_eq!(loader::load(&out).unwrap().image.dimensions(), (2, 4));

        let direct_out = dir.join("direct.png");
        let done = run_save_copy_job(SaveCopyJob {
            src_path: src,
            out_path: direct_out.clone(),
            fmt: ImageFormat::Png,
            direct: true,
            rotation: 0,
            flipped: false,
            image: None,
        });
        assert_eq!(done.result.unwrap(), direct_out.clone());
        assert_eq!(loader::load(&direct_out).unwrap().image, img);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_overwrite_job_installs_transformed_and_restores_untransformed() {
        let dir =
            std::env::temp_dir().join(format!("mithril_overwrite_job_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("target.png");
        let img = RgbaImage::from_fn(3, 2, |x, y| {
            image::Rgba([(x * 30) as u8, (y * 90) as u8, 9, 255])
        });
        let file = std::fs::File::create(&path).unwrap();
        let mut w = std::io::BufWriter::new(file);
        write_image(&img, &mut w, ImageFormat::Png).unwrap();
        drop(w);

        let done = run_overwrite_job(OverwriteJob {
            path: path.clone(),
            fmt: ImageFormat::Png,
            rotation: 1,
            flipped: false,
            image: Some(img.clone()),
            max_tex: 16_384,
        });
        assert!(done.result.is_ok());
        assert!(done.transformed);
        assert_eq!(done.image.as_ref().unwrap().dimensions(), (2, 3));
        assert_eq!(loader::load(&path).unwrap().image.dimensions(), (2, 3));

        let done = run_overwrite_job(OverwriteJob {
            path: path.clone(),
            fmt: ImageFormat::Png,
            rotation: 0,
            flipped: false,
            image: Some(img.clone()),
            max_tex: 16_384,
        });
        assert!(done.result.is_ok());
        assert!(!done.transformed);
        assert_eq!(done.image.unwrap(), img);
        assert_eq!(loader::load(&path).unwrap().image.dimensions(), (3, 2));

        let done = run_overwrite_job(OverwriteJob {
            path,
            fmt: ImageFormat::Png,
            rotation: 0,
            flipped: false,
            image: None,
            max_tex: 16_384,
        });
        assert!(done.result.is_ok());
        assert!(done.image.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_write_image_atomic_preserves_original_on_error() {
        let dir = std::env::temp_dir().join(format!("mithril_atomic_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("orig.png");
        let original = b"keep-me-intact";
        std::fs::write(&target, original).unwrap();

        let oversized_ico = RgbaImage::from_pixel(257, 257, image::Rgba([10, 20, 30, 255]));
        assert!(write_image_atomic(&target, &oversized_ico, ImageFormat::Ico).is_err());
        assert_eq!(std::fs::read(&target).unwrap(), original);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);

        let img = RgbaImage::from_pixel(2, 2, image::Rgba([10, 20, 30, 255]));
        write_image_atomic(&target, &img, ImageFormat::Png).unwrap();
        assert_eq!(loader::load(&target).unwrap().image, img);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_parse_cli_flags_and_errors() {
        let os = |xs: &[&str]| {
            xs.iter()
                .map(|s| std::ffi::OsString::from(*s))
                .collect::<Vec<_>>()
        };

        assert!(parse_cli(os(&["-h"])).unwrap().help);
        assert!(parse_cli(os(&["--help"])).unwrap().help);
        assert!(parse_cli(os(&["-V"])).unwrap().version);
        assert!(parse_cli(os(&["--version"])).unwrap().version);

        let parsed = parse_cli(os(&[
            "-f",
            "-F",
            "-t",
            "dark",
            "--lang=ru",
            "--",
            "-odd.png",
        ]))
        .unwrap();
        assert!(parsed.fullscreen);
        assert!(parsed.fit);
        assert_eq!(parsed.theme, Some(ThemeMode::Dark));
        assert_eq!(parsed.lang, Some(Some("ru".into())));
        assert_eq!(parsed.path, Some(PathBuf::from("-odd.png")));

        let parsed = parse_cli(os(&["--theme=light", "-l", "auto"])).unwrap();
        assert_eq!(parsed.theme, Some(ThemeMode::Light));
        assert_eq!(parsed.lang, Some(None));

        assert!(parse_cli(os(&["--nope"])).is_err());
        assert!(parse_cli(os(&["--theme"])).is_err());
        assert!(parse_cli(os(&["--theme=pink"])).is_err());
        assert!(parse_cli(os(&["--lang=xx"])).is_err());
        assert!(parse_cli(os(&["a.png", "b.png"])).is_err());
    }
}
