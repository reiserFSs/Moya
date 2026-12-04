#![cfg_attr(all(target_os = "windows", not(debug_assertions)), windows_subsystem = "windows")]

/// Height of the top toolbar, which also serves as the macOS title bar (traffic lights are
/// centered in it).
const TOOLBAR_HEIGHT: f32 = 44.0;

mod bridge;
mod canvas;
mod data;
mod history;
mod mask;
mod panels;
mod workers;
mod layers;
mod projects;
mod refine;
mod bridge_session;
mod platform_paths;
mod update;
mod theme;
mod thumbs;
#[cfg(target_os = "macos")]
mod macos_open;
#[cfg(target_os = "macos")]
mod macos_color;
#[cfg(target_os = "macos")]
mod macos_titlebar;

use eframe::{
    egui,
    egui_wgpu,
};
use moya_core::*;
use moya_gpu::{Depth, Gpu, Image, wgpu};
use moya_io::{Picture, SampleDepth};
use moya_pipeline::{Document, LayerInputs, RenderRequest, ViewFlags};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Instant,
};
#[cfg(target_os = "macos")]
use std::sync::mpsc;

fn main() -> eframe::Result {
    install_crash_log();
    #[cfg(target_os = "macos")]
    let (open_handler, open_documents) = macos_open::install();
    let path = std::env::args_os().skip(1)
        .find(|arg| {
            let arg = arg.to_string_lossy();
            !arg.starts_with("--") && !arg.starts_with("-psn_")
        })
        .map(PathBuf::from);
    let mut wgpu_options = egui_wgpu::WgpuConfiguration::default()
        .with_surface_config(egui_wgpu::SurfaceConfig::LOW_LATENCY);
    if let egui_wgpu::WgpuSetup::CreateNew(setup) = &mut wgpu_options.wgpu_setup {
        setup.device_descriptor = Arc::new(|adapter| wgpu::DeviceDescriptor {
            label: Some("Moya device"),
            required_limits: moya_gpu::device_limits(adapter),
            required_features: moya_gpu::device_features(adapter),
            ..Default::default()
        });
    }
    eframe::run_native(
        "Moya",
        eframe::NativeOptions {
            renderer: eframe::Renderer::Wgpu,
            viewport: egui::ViewportBuilder::default()
                .with_inner_size([1280.0, 850.0])
                .with_app_id("Moya")
                // macOS: draw the toolbar in the title bar area (traffic lights over our content).
                .with_fullsize_content_view(true)
                .with_titlebar_shown(false)
                .with_title_shown(false)
                .with_icon(eframe::icon_data::from_png_bytes(include_bytes!("../assets/window-icon-256.png"))
                    .expect("embedded Moya window icon")),
            wgpu_options,
            persist_window: true,
            ..Default::default()
        },
        Box::new(move |cc| {
            #[cfg(target_os = "macos")]
            open_handler.set_context(cc.egui_ctx.clone());
            let app = App::new(cc, path);
            #[cfg(target_os = "macos")]
            let app = {
                let mut app = app;
                app.open_documents = Some(open_documents);
                app.open_handler = Some(open_handler);
                app
            };
            Ok(Box::new(app))
        }),
    )
}

struct Preview {
    texture: wgpu::Texture,
    id: egui::TextureId,
    size: [u32; 2],
}

/// Source image metadata retained after CPU `rgba` pixels are uploaded to the GPU and freed.
/// Eliminates retaining a hollowed-out `Picture { rgba: Vec::new(), .. }` on `App`.
pub(crate) struct SourceMeta {
    pub width: u32,
    pub height: u32,
    pub depth: SampleDepth,
    pub has_alpha: bool,
    pub icc_profile: Option<Vec<u8>>,
}

/// Cohesive loaded document state; replaces 4 independent `Option` fields (`renderer`, `picture`,
/// `source_preview`, `path`) that could never validly differ in `Some`/`None` presence.
pub(crate) struct LoadedDocument {
    pub renderer: Document,
    pub meta: SourceMeta,
    pub source_preview: Image,
    pub path: PathBuf,
}

#[derive(Clone, Copy)]
enum LoadPurpose {
    OpenImage,
    OpenProject,
    LayerMask { layer_id: u64 },
}

struct ActiveLoad {
    ticket: workers::LoadTicket,
    purpose: LoadPurpose,
}

/// Monotonic render invalidation lattice (`Clean < Dirty < Forced`), replacing `dirty: bool` + `force: bool`.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum RenderNeed {
    #[default]
    Clean,
    Dirty,
    Forced,
}

impl RenderNeed {
    pub(crate) fn is_dirty(self) -> bool {
        !matches!(self, Self::Clean)
    }

    pub(crate) fn should_render(self, auto_update: bool) -> bool {
        match self {
            Self::Clean => false,
            Self::Dirty => auto_update,
            Self::Forced => true,
        }
    }
}

/// Idle GPU pool trim timer; replaces `last_rendered: Instant` + `idle_trimmed: bool`.
enum IdleTrimState {
    Trimmed,
    Armed { since: Instant },
}

/// Localhost bridge listener state; replaces `bridge: Option<Bridge>` + `bridge_error: Option<String>`.
pub(crate) enum BridgeEndpoint {
    Running(bridge::Bridge),
    Failed(String),
}

impl BridgeEndpoint {
    pub(crate) fn running(&self) -> Option<&bridge::Bridge> {
        match self {
            Self::Running(bridge) => Some(bridge),
            Self::Failed(_) => None,
        }
    }

    pub(crate) fn error(&self) -> Option<&str> {
        match self {
            Self::Running(_) => None,
            Self::Failed(error) => Some(error),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ToolbarIcon {
    Undo,
    Redo,
    Settings,
}

pub(crate) fn sample_to_gpu_depth(depth: SampleDepth) -> Depth {
    match depth {
        SampleDepth::U8 => Depth::Eight,
        SampleDepth::U16 => Depth::Sixteen,
        SampleDepth::F32 => Depth::Float,
    }
}

fn preview_request(view: ViewFlags, selected: u64, solo_layer: Option<u64>) -> RenderRequest {
    RenderRequest { mode: RenderMode::Draft, view, selected: Some(selected), solo_layer,
        want_layer_glows: false, want_xray: view.xray,
        want_composite: true, want_glow_composite: false }
}

struct App {
    gpu: Arc<Gpu>,
    render_state: egui_wgpu::RenderState,
    layers: layers::LayerStack,
    prev_settings: Vec<LayerSettings>,
    solo_layer: Option<u64>,
    project: projects::State,
    /// Last window title sent: egui requests a repaint for every viewport command,
    /// so resending it each frame kept the app redrawing nonstop.
    window_title: String,
    hover_params: Option<Params>,
    last_render_ms: Option<f32>,
    idle_trim: IdleTrimState,
    busy: bool,
    history: history::History,
    last_folder: Option<PathBuf>,
    doc: Option<LoadedDocument>,
    refiner: refine::Refiner,
    preview: Option<Preview>,
    auto_update: bool,
    xray: bool,
    solo: bool,
    render_need: RenderNeed,
    status: String,
    updates: update::Updates,
    panels: panels::PanelState,
    canvas: canvas::CanvasState,
    thumbs: thumbs::Thumbs,
    logo: egui::TextureHandle,
    checker: egui::TextureHandle,
    glow_only: bool,
    export_depth: SampleDepth,
    egui_ctx: egui::Context,
    loader: workers::Loader,
    loading: Option<ActiveLoad>,
    export_job: Option<workers::InFlightExport>,
    /// If the bridge listener fails to bind, the error stays permanently visible in the status bar.
    bridge: BridgeEndpoint,
    session: bridge_session::BridgeSession,
    bridge_test_auto_send: bool,
    #[cfg(target_os = "macos")]
    open_documents: Option<mpsc::Receiver<PathBuf>>,
    #[cfg(target_os = "macos")]
    open_handler: Option<macos_open::OpenDocuments>,
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>, path: Option<PathBuf>) -> Self {
        theme::install(&cc.egui_ctx);
        let render_state = cc.wgpu_render_state.clone().expect("wgpu backend required");
        let gpu = Arc::new(Gpu::from_device(
            render_state.device.clone(),
            render_state.queue.clone(),
        ));
        let logo = image::load_from_memory(include_bytes!("../assets/header-logo-128.png"))
            .expect("embedded Moya logo").into_rgba8();
        let logo = cc.egui_ctx.load_texture("Moya logo",
            egui::ColorImage::from_rgba_unmultiplied(
                [logo.width() as usize, logo.height() as usize], logo.as_raw()),
            egui::TextureOptions::LINEAR);
        let checker = cc.egui_ctx.load_texture(
            "Moya transparency checker",
            egui::ColorImage {
                size: [2, 2],
                source_size: egui::vec2(2.0, 2.0),
                pixels: [50u8, 65, 65, 50].map(egui::Color32::from_gray).to_vec(),
            },
            egui::TextureOptions {
                magnification: egui::TextureFilter::Nearest,
                minification: egui::TextureFilter::Nearest,
                wrap_mode: egui::TextureWrapMode::Repeat,
                mipmap_mode: None,
            },
        );
        let loaded = data::load_presets();
        let status = loaded
            .as_ref()
            .err()
            .map(ToString::to_string)
            .unwrap_or_default();
        let mut params: Params = cc.storage
            .and_then(|s| s.get_string("moya.params"))
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        params.sanitize();
        let layers = layers::LayerStack::new_document(params);
        let last_folder = cc.storage
            .and_then(|s| s.get_string("moya.last_folder"))
            .map(PathBuf::from);
        let refiner = refine::Refiner::new(gpu.clone(), cc.egui_ctx.clone());
        let bridge = match bridge::Bridge::start(cc.egui_ctx.clone()) {
            Ok(bridge) => BridgeEndpoint::Running(bridge),
            Err(error) => BridgeEndpoint::Failed(format!("{error:#}")),
        };
        let mut app = Self {
            gpu,
            render_state,
            history: history::History::new(&layers),
            layers,
            prev_settings: Vec::new(),
            solo_layer: None,
            project: projects::State::default(),
            window_title: String::new(),
            last_folder,
            hover_params: None,
            last_render_ms: None,
            idle_trim: IdleTrimState::Armed { since: Instant::now() },
            busy: false,
            doc: None,
            refiner,
            preview: None,
            auto_update: true,
            xray: false,
            solo: false,
            render_need: RenderNeed::Clean,
            status,
            updates: update::Updates::new(cc.storage, cc.egui_ctx.clone()),
            panels: panels::PanelState::new(loaded),
            canvas: canvas::CanvasState::default(),
            thumbs: thumbs::Thumbs::default(),
            logo,
            checker,
            glow_only: false,
            export_depth: SampleDepth::U16,
            egui_ctx: cc.egui_ctx.clone(),
            loader: workers::Loader::new(cc.egui_ctx.clone()),
            loading: None,
            export_job: None,
            bridge,
            session: bridge_session::BridgeSession::Idle,
            bridge_test_auto_send: std::env::args().any(|arg| arg == "--bridge-test-auto-send"),
            #[cfg(target_os = "macos")]
            open_documents: None,
            #[cfg(target_os = "macos")]
            open_handler: None,
        };
        // A crash log from the previous run: mention it once, then keep it as crash-previous.log.
        if let Ok(log) = platform_paths::crash_log_path() && log.exists() {
            let previous = log.with_file_name("crash-previous.log");
            if std::fs::rename(&log, &previous).is_ok() {
                app.status = format!("Moya closed unexpectedly last time; details are in {}", previous.display());
            }
        }
        if let Some(path) = path {
            app.open(&path);
        }
        app
    }

    pub(crate) fn mark_render_dirty(&mut self) {
        if matches!(self.render_need, RenderNeed::Clean) {
            self.render_need = RenderNeed::Dirty;
        }
    }

    pub(crate) fn mark_render_forced(&mut self) {
        self.render_need = RenderNeed::Forced;
    }

    /// Decodes on a worker thread so large files don't freeze the window.
    fn open_dialog(&mut self) {
        self.status.clear();
        let mut dialog = rfd::FileDialog::new()
            .add_filter("Images and Moya projects", &["moya", "png", "jpg", "jpeg", "tif", "tiff", "exr", "psd", "psb"]);
        if let Some(folder) = &self.last_folder {
            dialog = dialog.set_directory(folder);
        }
        if let Some(path) = dialog.pick_file() { self.open(&path); }
    }

    fn restore_history(&mut self, dir: history::StepDirection) {
        for layer in self.layers.iter_mut() { layer.mask.end_stroke(); }
        self.history.observe(&mut self.layers, false);
        if self.history.step(&mut self.layers, dir) {
            self.hover_params = None;
            self.mark_render_forced();
            self.status.clear();
        }
    }

    fn open(&mut self, path: &Path) {
        self.guard_discard(projects::Pending::Open(path.to_owned()));
    }

    fn open_now(&mut self, path: &Path) {
        self.cancel_session();
        if projects::is_project(path) {
            self.request_project_load(path, None);
            return;
        }
        self.request_document_load(path);
    }

    pub(crate) fn request_document_load(&mut self, path: &Path) {
        self.start_load(path, workers::LoadRequest::Image(path.to_owned()), LoadPurpose::OpenImage);
    }

    pub(crate) fn request_project_load(&mut self, path: &Path, replacement_source: Option<&Path>) {
        let req = workers::LoadRequest::Project {
            path: path.to_owned(),
            replacement_source: replacement_source.map(Path::to_owned),
        };
        self.start_load(path, req, LoadPurpose::OpenProject);
    }

    pub(crate) fn request_mask_load(&mut self, path: &Path, layer_id: u64) {
        self.start_load(path, workers::LoadRequest::Image(path.to_owned()), LoadPurpose::LayerMask { layer_id });
    }

    fn start_load(&mut self, display_path: &Path, req: workers::LoadRequest, purpose: LoadPurpose) {
        let ticket = self.loader.request(req);
        self.loading = Some(ActiveLoad { ticket, purpose });
        self.busy = true;
        self.status = format!("Loading {}…", display_path.file_name().unwrap_or_default().to_string_lossy());
    }

    fn poll_loading(&mut self) {
        let Some(job) = self.loader.poll() else { return; };
        let Some(active) = self.loading.as_ref() else { return; };
        if job.ticket != active.ticket { return; }
        let purpose = active.purpose;
        self.loading = None;
        self.busy = false;
        match purpose {
            LoadPurpose::LayerMask { layer_id } => match job.result {
                Ok(workers::LoadedPayload::Image { picture, .. }) => {
                    if let Some(layer) = self.layers.get_mut(layer_id) {
                        layer.mask.load_image(&picture);
                    }
                    self.status.clear();
                }
                Ok(workers::LoadedPayload::Project(_)) => unreachable!("mask load always requests Image"),
                Err(e) => self.status = crate::failure("Mask load", &e),
            },
            LoadPurpose::OpenImage | LoadPurpose::OpenProject => {
                let action_label = match purpose {
                    LoadPurpose::OpenProject => "Project open",
                    _ => "Open",
                };
                let validated = job.result.and_then(|payload| {
                    if let bridge_session::BridgeSession::Opening(edit) = &self.session {
                        let pic = match &payload {
                            workers::LoadedPayload::Image { picture, .. } => picture,
                            workers::LoadedPayload::Project(loaded) => &loaded.picture,
                        };
                        anyhow::ensure!(
                            pic.width == edit.document.width.get()
                                && pic.height == edit.document.height.get()
                                && bridge::BitDepth::from(pic.depth) == edit.document.depth,
                            "Source TIFF dimensions/depth do not match the Photoshop document"
                        );
                    }
                    Ok(payload)
                });
                match validated {
                    Ok(payload) => {
                        let opened = match payload {
                            workers::LoadedPayload::Image { path, picture } => self.finish_open(&path, picture),
                            workers::LoadedPayload::Project(loaded) => self.finish_project_open(loaded),
                        };
                        if matches!(self.session, bridge_session::BridgeSession::Opening(_)) {
                            let bridge_session::BridgeSession::Opening(edit) = std::mem::take(&mut self.session) else {
                                unreachable!()
                            };
                            if opened {
                                let id = edit.id.clone();
                                self.session = bridge_session::BridgeSession::Ready(edit);
                                self.bridge_reply(bridge::OutboundMessage::Opened { id });
                                if self.bridge_test_auto_send { self.queue_send(); }
                            } else {
                                self.bridge_reply(bridge::OutboundMessage::Error {
                                    id: edit.id,
                                    message: self.status.clone(),
                                });
                            }
                        }
                    }
                    Err(e) => {
                        self.status = crate::failure(action_label, &e);
                        if matches!(self.session, bridge_session::BridgeSession::Opening(_)) {
                            let bridge_session::BridgeSession::Opening(edit) = std::mem::take(&mut self.session) else {
                                unreachable!()
                            };
                            self.bridge_reply(bridge::OutboundMessage::Error {
                                id: edit.id,
                                message: self.status.clone(),
                            });
                        }
                    }
                }
            }
        }
    }

    fn finish_open(&mut self, path: &Path, pic: Picture) -> bool {
        let limit = self.gpu.max_image_dimension();
        if pic.width > limit || pic.height > limit {
            self.status = format!(
                "Open failed: {}×{} exceeds this GPU's {limit} px texture limit",
                pic.width, pic.height
            );
            return false;
        }
        let Picture { width, height, depth: sample_depth, rgba, icc_profile } = pic;
        let params = self.layers.selected().settings.params.clone();
        self.layers = layers::LayerStack::new_document(params);
        self.solo_layer = None;
        let depth = sample_to_gpu_depth(sample_depth);
        let has_alpha = rgba.chunks_exact(4).any(|p| p[3] < 1.0);
        let image = self.gpu.upload_rgba32f(width, height, &rgba);
        drop(rgba);
        let (w, h) = moya_core::DocGeometry { orig_w: width, orig_h: height }.working_size(RenderMode::Draft);
        let draft = self.gpu.resize_bicubic(&image, w, h);
        let source_preview = self.gpu.convert_depth(&draft, depth, Depth::Eight);
        self.refiner.cancel();
        let renderer = Document::new(self.gpu.clone(), image, depth);
        for layer in self.layers.iter_mut() {
            layer.settings.params.hdr32 = depth == Depth::Float;
            if depth == Depth::Float { layer.settings.params.gamma = 1.0; }
            layer.mask.reset(width, height);
        }
        self.doc = Some(LoadedDocument {
            renderer,
            meta: SourceMeta { width, height, depth: sample_depth, has_alpha, icc_profile },
            source_preview,
            path: path.to_owned(),
        });
        self.last_folder = path.parent().map(Path::to_owned);
        self.hover_params = None;
        self.last_render_ms = None;
        self.history.clear(&self.layers);
        self.mark_render_forced();
        self.canvas.reset_source();
        self.reset_project();
        self.status = "Image ready".into();
        true
    }

    fn flags(&self) -> ViewFlags {
        ViewFlags {
            xray: self.xray,
            solo: self.solo,
            host_is_float: self
                .doc
                .as_ref()
                .is_some_and(|d| d.meta.depth == SampleDepth::F32),
        }
    }

    fn display(&mut self, image: &Image) {
        let size = [image.width(), image.height()];
        if self.preview.as_ref().is_none_or(|p| p.size != size) {
            if let Some(p) = self.preview.take() {
                self.render_state.renderer.write().free_texture(&p.id);
            }
            let texture = self.gpu.device().create_texture(&wgpu::TextureDescriptor {
                label: Some("Moya GPU preview"),
                size: wgpu::Extent3d {
                    width: size[0],
                    height: size[1],
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8Unorm,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::STORAGE_BINDING,
                view_formats: &[],
            });
            let view = texture.create_view(&Default::default());
            let id = self.render_state.renderer.write().register_native_texture(
                self.gpu.device(),
                &view,
                wgpu::FilterMode::Linear,
            );
            self.preview = Some(Preview { texture, id, size });
        }
        self.gpu
            .write_display_rgba8(image, &self.preview.as_ref().unwrap().texture);
        self.gpu.flush();
    }

    fn render(&mut self) {
        if self.doc.is_none() {
            self.render_need = RenderNeed::Clean;
            return;
        }
        let started = Instant::now();
        self.busy = true;
        self.render_preview();
        self.last_render_ms = Some(started.elapsed().as_secs_f32() * 1000.0);
        self.idle_trim = IdleTrimState::Armed { since: Instant::now() };
        self.busy = self.loading.is_some();
    }

    fn render_preview(&mut self) {
        let flags = self.flags();
        let index = self.layers.selected_index();
        let selected_id = self.layers.selected_id();
        let original = self.hover_params.as_ref().map(|params| {
            std::mem::replace(&mut self.layers[index].settings.params, params.clone())
        });
        let inputs: Vec<_> = self.layers.iter().map(|layer| LayerInputs {
            settings: &layer.settings, mask: layer.mask.gpu_image(), mask_generation: layer.mask.generation(),
        }).collect();
        let mut request = preview_request(flags, selected_id, self.solo_layer);
        if self.glow_only {
            request.want_composite = false;
            request.want_glow_composite = true;
        }
        let output = self.doc.as_mut().unwrap().renderer.render(&inputs, &request);
        if let Some(params) = original { self.layers[index].settings.params = params; }
        self.display(output.xray.as_ref().or(output.composite.as_ref()).or(output.glow_composite.as_ref()).expect("requested preview"));
        self.canvas.invalidate();
        self.render_need = RenderNeed::Clean;
    }

    fn export(&mut self) {
        if self.export_job.is_some() || self.doc.is_none() { return; }
        self.status.clear();
        let mut dialog = rfd::FileDialog::new()
            .add_filter("PNG / TIFF / OpenEXR", &["png", "tif", "tiff", "exr"])
            .set_file_name("Moya.png");
        if let Some(folder) = &self.last_folder {
            dialog = dialog.set_directory(folder);
        }
        let Some(path) = dialog.save_file() else { return; };
        let depth = if path
            .extension()
            .is_some_and(|x| x.eq_ignore_ascii_case("exr"))
        {
            SampleDepth::F32
        } else {
            self.export_depth
        };
        let ctx = self.egui_ctx.clone();
        self.sync_mask(&ctx);
        let Some(doc) = &self.doc else { return; };
        let raw_inputs: Vec<_> = self.layers.iter().map(|layer| LayerInputs {
            settings: &layer.settings,
            mask: layer.mask.gpu_image(),
            mask_generation: layer.mask.generation(),
        }).collect();
        let detached = doc.renderer.detach_hq(&raw_inputs);
        let spec = workers::ExportJobSpec {
            detached,
            selected_id: self.layers.selected_id(),
            total_layers: self.layers.iter().filter(|l| l.settings.visible).count(),
            glow_only: self.glow_only,
            host_is_float: doc.meta.depth == SampleDepth::F32,
            depth,
            icc_profile: doc.meta.icc_profile.clone(),
            path,
        };
        let job = workers::InFlightExport::spawn(ctx, self.gpu.clone(), spec);
        self.status = job.status_label();
        self.export_job = Some(job);
        self.busy = true;
    }

    /// After an uncaptured GPU error, cached images may refer to failed allocations; rebuild them.
    pub(crate) fn drop_render_caches(&mut self) {
        if let Some(doc) = self.doc.as_mut() { doc.renderer.clear_caches(); }
        self.canvas.invalidate();
    }

    fn trim_idle(&self) {
        let budget = self.doc.as_ref()
            .map_or(0, |doc| doc.source_preview.width() as u64 * doc.source_preview.height() as u64 * 16 * 3);
        self.gpu.trim_idle(budget);
    }

    fn sync_mask(&mut self, ctx: &egui::Context) {
        self.history.observe(&mut self.layers, ctx.input(|i| i.pointer.any_down()));
        let mut mask_changed = false;
        for layer in self.layers.iter_mut() {
            // Rays, glare and CA make each mid-stroke preview slow enough to stall the brush:
            // for those layers the glow updates when the brush rests and on release.
            let p = &layer.settings.params;
            let live = !(p.rays_on || p.glare_on || p.ca_on);
            if !matches!(layer.mask.sync(ctx, &self.gpu, live), mask::MaskSync::Unchanged) {
                mask_changed = true;
            }
        }
        if mask_changed {
            self.mark_render_forced();
        }
    }
}

impl eframe::App for App {
    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        self.updates.save(storage);
        let params = &self.layers.selected().settings.params;
        if let Ok(json) = serde_json::to_string(params) {
            storage.set_string("moya.params", json);
        }
        if let Some(folder) = &self.last_folder {
            storage.set_string("moya.last_folder", folder.to_string_lossy().into_owned());
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        // Color-manage the window like other Mac apps (see macos_color).
        #[cfg(target_os = "macos")]
        macos_color::tag_srgb(frame);
        #[cfg(target_os = "macos")]
        macos_titlebar::place_traffic_lights(frame, TOOLBAR_HEIGHT);
        #[cfg(not(target_os = "macos"))]
        let _ = frame;
        #[cfg(target_os = "macos")]
        while let Some(path) = self.open_documents.as_ref().and_then(|receiver| receiver.try_recv().ok()) {
            self.open(&path);
        }
        self.poll_bridge();
        self.poll_loading();
        self.poll_project_save();
        // A GPU error outside Send/Export (e.g. out of video memory while previewing) must not
        // close the app: report it and drop images that may be invalid. No automatic re-render,
        // which would retry every frame while memory stays exhausted; the next edit renders.
        if let Some(message) = self.gpu.take_uncaptured_error() {
            self.drop_render_caches();
            self.status = message;
        }
        if let Some(job) = &self.export_job {
            self.status = job.status_label();
            if let Some(outcome) = job.poll() {
                self.export_job = None;
                self.trim_idle();
                self.status = match outcome {
                    workers::ExportOutcome::Saved(path) => format!("Saved {}", path.display()),
                    workers::ExportOutcome::Cancelled => "Export cancelled".into(),
                    workers::ExportOutcome::Failed(e) => crate::failure("Save", &e),
                };
            }
        }
        snapshot_layer_settings(&self.layers, &mut self.prev_settings);
        let old_hover = self.hover_params.clone();
        let old_view = (self.xray, self.solo, self.solo_layer, self.layers.selected_id(), self.glow_only, self.export_depth);
        let ctx = ui.ctx().clone();
        self.handle_project_close(&ctx);
        if ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::Enter)) {
            self.queue_send();
        }
        if !ctx.egui_wants_keyboard_input() {
            if ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::O)) {
                self.open_dialog();
            }
            if ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND | egui::Modifiers::SHIFT, egui::Key::S)) {
                self.save_project(true);
            } else if ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::S)) {
                self.save_project(false);
            }
            if ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::E)) {
                self.export();
            }
            if ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND | egui::Modifiers::SHIFT, egui::Key::Z)) {
                self.restore_history(history::StepDirection::Redo);
            } else if ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::Z)) {
                self.restore_history(history::StepDirection::Undo);
            }
        }
        if let Some(path) = ctx.input(|i| i.raw.dropped_files.first().map(|f| f.path().to_owned())) {
            self.open(&path);
        }
        self.busy = self.session.blocks_busy_spinner()
            || self.export_job.is_some()
            || self.project.is_saving()
            || self.loading.is_some()
            || (self.doc.is_some() && self.render_need.should_render(self.auto_update));
        egui::Panel::top("toolbar")
            .exact_size(TOOLBAR_HEIGHT)
            .frame(egui::Frame::side_top_panel(ui.style()).inner_margin(egui::Margin { left: 12, right: 12, top: 0, bottom: 0 }))
            .show(ui, |ui| {
            // The toolbar is the window's title bar: its empty space moves the window and a
            // double-click zooms it, as on a native title bar. Widgets added later sit on top.
            let bar = ui.interact(ui.max_rect(), ui.scope_id().with("title bar"), egui::Sense::click_and_drag());
            if bar.drag_started_by(egui::PointerButton::Primary) { ui.ctx().send_viewport_cmd(egui::ViewportCommand::StartDrag); }
            if bar.double_clicked() {
                let maximized = ui.ctx().input(|i| i.viewport().maximized.unwrap_or(false));
                ui.ctx().send_viewport_cmd(egui::ViewportCommand::Maximized(!maximized));
            }
            let window_center = ui.max_rect().center().x;
            ui.horizontal_centered(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                // Room for the macOS traffic-light buttons (hidden in full screen), plus a gap.
                #[cfg(target_os = "macos")]
                if !ui.ctx().input(|i| i.viewport().fullscreen.unwrap_or(false)) { ui.add_space(macos_titlebar::BUTTONS_END + 10.0); }
                ui.add(egui::Image::new(&self.logo).fit_to_exact_size(egui::vec2(22.0, 22.0)));
                ui.heading("MOYA");
                ui.add_space(8.0);
                if ui.button("Open…").on_hover_text("Open image or .moya project (Cmd/Ctrl+O)").clicked() {
                    self.open_dialog();
                }
                self.project_controls(ui);
                ui.add_space(4.0);
                ui.separator();
                ui.add_space(4.0);
                let undo = ui.add_enabled(self.history.can_undo(), egui::Button::new(" ").min_size(egui::vec2(30.0, 26.0)));
                paint_toolbar_icon(ui, &undo, ToolbarIcon::Undo);
                theme::name_button(&undo, "Undo");
                if undo.on_hover_text("Undo (Cmd/Ctrl+Z)").clicked() {
                    self.restore_history(history::StepDirection::Undo);
                }
                let redo = ui.add_enabled(self.history.can_redo(), egui::Button::new(" ").min_size(egui::vec2(30.0, 26.0)));
                paint_toolbar_icon(ui, &redo, ToolbarIcon::Redo);
                theme::name_button(&redo, "Redo");
                if redo.on_hover_text("Redo (Cmd/Ctrl+Shift+Z)").clicked() {
                    self.restore_history(history::StepDirection::Redo);
                }
                let title = self.document_title();
                let left_end = ui.cursor().left();
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let settings = ui.menu_button("   ", |ui| {
                    ui.checkbox(&mut self.updates.enabled, "Check for updates")
                        .on_hover_text("On launch, contact GitHub at most once per day. Changes apply to the next launch.");
                }).response.on_hover_text("Settings");
                paint_toolbar_icon(ui, &settings, ToolbarIcon::Settings);
                theme::name_button(&settings, "Settings");
                let export = ui.add(egui::Button::new(egui::RichText::new("Export  ▾").strong().color(ui.visuals().panel_fill))
                    .fill(theme::ACCENT).min_size(egui::vec2(86.0, 24.0)))
                    .on_hover_text("Export HQ image (Cmd/Ctrl+E)");
                egui::Popup::menu(&export).show(|ui| {
                    ui.small(egui::RichText::new("BIT DEPTH").color(ui.visuals().weak_text_color()));
                    theme::segmented(ui, &mut self.export_depth, &[
                        (SampleDepth::U8, "8 bit"),
                        (SampleDepth::U16, "16 bit"),
                        (SampleDepth::F32, "32 bit"),
                    ]);
                    ui.add_space(4.0);
                    ui.small(egui::RichText::new("OUTPUT").color(ui.visuals().weak_text_color()));
                    theme::segmented(ui, &mut self.glow_only, &[(false, "Composite"), (true, "Glow only")]);
                    ui.separator();
                    if ui.add_enabled(self.doc.is_some() && self.export_job.is_none(), egui::Button::new("Export…"))
                        .on_hover_text("Export HQ image (Cmd/Ctrl+E)").clicked() {
                        self.export();
                        ui.close();
                    }
                });
                // Right-to-left: the session controls end up left of Export as Send, Cancel, spinner.
                if let Some(send_hint) = self.session.edit().map(|session|
                    format!("Send HQ result to {} (document {}; Cmd+Enter)", session.document.name, session.document.id)) {
                    if self.session.is_sending() { ui.spinner(); }
                    let cancel = ui.small_button("Cancel").on_hover_text("Cancel Photoshop session").clicked();
                    if ui.add_enabled(self.session.can_send(),
                        egui::Button::new(egui::RichText::new("Send to Photoshop").color(theme::ACCENT))
                            .stroke(egui::Stroke::new(1.0, theme::ACCENT)))
                        .on_hover_text(send_hint).clicked() {
                        self.queue_send();
                    }
                    if cancel {
                        self.cancel_session();
                        self.status = "Photoshop session cancelled".into();
                    }
                }
                // Document title: centered on the window like a native title, or within the free
                // space between the two groups when that is too narrow.
                let free = egui::Rect::from_x_y_ranges(left_end + 8.0..=ui.cursor().right() - 8.0, ui.max_rect().y_range());
                let galley = ui.painter().layout_no_wrap(title, egui::TextStyle::Body.resolve(ui.style()), ui.visuals().weak_text_color());
                let half = galley.size().x / 2.0;
                let x = if window_center - half >= free.left() && window_center + half <= free.right() { window_center } else { free.center().x };
                let pos = egui::pos2(x - half, free.center().y - galley.size().y / 2.0);
                ui.painter().with_clip_rect(free).galley(pos, galley, ui.visuals().weak_text_color());
                });
            });
        });
        egui::Panel::bottom("status").show(ui, |ui| {
            ui.horizontal(|ui| {
                if self.busy { ui.spinner(); }
                if let Some(doc) = &self.doc {
                    ui.label(doc.path.file_name().unwrap_or_default().to_string_lossy());
                    ui.separator();
                    let depth = match doc.meta.depth {
                        SampleDepth::U8 => "8 bit",
                        SampleDepth::U16 => "16 bit",
                        SampleDepth::F32 => "32 bit float",
                    };
                    ui.label(format!("{}×{} · {depth}", doc.meta.width, doc.meta.height));
                }
                if let Some(ms) = self.last_render_ms {
                    ui.separator();
                    ui.label(format!("{ms:.1} ms"));
                }
                if !self.status.is_empty() {
                    ui.separator();
                    ui.label(&self.status);
                }
                if self.export_job.is_some()
                    && ui.small_button("Cancel").on_hover_text("Cancel HQ export").clicked()
                {
                    self.export_job = None;
                    self.status = "Export cancelled".into();
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    self.updates.note(ui);
                    if !self.auto_update && self.render_need.is_dirty() && ui.button("Update").clicked() {
                        self.mark_render_forced();
                    }
                    theme::switch(ui, &mut self.auto_update, "Live preview").on_hover_text("Render draft preview whenever parameters change");
                    ui.label("Live");
                    if let Some(error) = self.bridge.error() {
                        ui.separator();
                        ui.colored_label(ui.visuals().warn_fg_color, "Photoshop connection off")
                            .on_hover_text(format!("Photoshop can't connect to Moya: {error}\nQuit other Moya windows or free the port, then restart Moya."));
                    }
                });
            });
        });
        let collapsed_id = egui::Id::unique("moya.layers_collapsed");
        let collapsed = ctx.data_mut(|data| *data.get_persisted_mut_or_default::<bool>(collapsed_id));
        let toggle = if collapsed {
            egui::Panel::right("layers_strip").exact_size(52.0).resizable(false)
                .show(ui, |ui| self.layer_strip(ui)).inner
        } else {
            egui::Panel::right("layers").default_size(240.0).size_range(200.0..=360.0)
                .frame(egui::Frame::side_top_panel(ui.style()).inner_margin(egui::Margin::symmetric(12, 8)))
                .show(ui, |ui| self.layer_controls(ui)).inner
        };
        if toggle { ctx.data_mut(|data| data.insert_persisted(collapsed_id, !collapsed)); }
        egui::Panel::left("controls")
            .frame(egui::Frame::side_top_panel(ui.style()).inner_margin(egui::Margin::symmetric(14, 8)))
            .default_size(350.0)
            .size_range(310.0..=500.0)
            .show(ui, |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| self.controls(ui));
            });
        self.confirm_dialogs(&ctx);
        self.unsaved_dialog(&ctx);
        for layer in self.layers.iter_mut() { layer.settings.sanitize(); }
        if old_hover != self.hover_params {
            self.mark_render_forced();
            self.canvas.invalidate();
        }
        if !self.layers.iter().map(|layer| &layer.settings).eq(self.prev_settings.iter()) {
            self.mark_render_dirty();
            self.canvas.invalidate();
            self.status.clear();
        }
        // The canvas view bar toggles X-Ray and Hide source, so compare view flags after it runs.
        egui::CentralPanel::default().show(ui, |ui| self.canvas_ui(ui));
        if old_view != (self.xray, self.solo, self.solo_layer, self.layers.selected_id(), self.glow_only, self.export_depth) {
            self.mark_render_forced();
            self.canvas.invalidate();
        }
        self.sync_mask(&ctx);
        // Thumbnails follow finished glows; skip while dragging so strokes and slider drags
        // never pay for them (they catch up on release).
        if !ctx.input(|i| i.pointer.any_down()) {
            let ids: Vec<u64> = self.layers.iter().map(|layer| layer.settings.id).collect();
            self.thumbs.sync(&self.gpu, &self.render_state, self.doc.as_ref().map(|d| &d.renderer), &ids);
        }
        let title = self.project_title();
        if title != self.window_title {
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title.clone()));
            self.window_title = title;
        }
        if self.render_need.should_render(self.auto_update) {
            self.render();
            ctx.request_repaint();
        }
        if self.render_need.is_dirty() && self.auto_update {
            ui.ctx().request_repaint();
        }
        if !self.busy
            && let IdleTrimState::Armed { since } = self.idle_trim
        {
            let elapsed = since.elapsed();
            if elapsed >= std::time::Duration::from_secs(5) {
                self.trim_idle();
                self.idle_trim = IdleTrimState::Trimmed;
            } else {
                ctx.request_repaint_after(std::time::Duration::from_secs(5) - elapsed);
            }
        }
    }
}

fn snapshot_layer_settings(stack: &layers::LayerStack, buf: &mut Vec<LayerSettings>) {
    let len = stack.len();
    buf.truncate(len);
    for (dst, layer) in buf.iter_mut().zip(stack.iter()) {
        dst.id = layer.settings.id;
        dst.name.clone_from(&layer.settings.name);
        dst.visible = layer.settings.visible;
        dst.blend = layer.settings.blend;
        dst.opacity = layer.settings.opacity;
        dst.input = layer.settings.input;
        dst.params = layer.settings.params.clone();
    }
    for layer in stack.as_slice().iter().skip(buf.len()) {
        buf.push(layer.settings.clone());
    }
}

/// Records panics in `crash.log` (overwritten per crash) before the default hook runs. Windows
/// release builds have no console, so without this a crash just closes the window.
fn install_crash_log() {
    let Ok(path) = platform_paths::crash_log_path() else { return };
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current();
        let report = format!("Moya {} crashed on thread '{}'\n{info}\n\nBacktrace:\n{}\n",
            env!("CARGO_PKG_VERSION"), thread.name().unwrap_or("unnamed"), std::backtrace::Backtrace::force_capture());
        if let Some(directory) = path.parent() { let _ = std::fs::create_dir_all(directory); }
        let _ = std::fs::write(&path, report);
        default(info);
    }));
}

/// Status-bar text for a failed action: what failed, why, and (for common file-system
/// causes) what to do about it.
pub(crate) fn failure(action: &str, error: &anyhow::Error) -> String {
    use std::io::ErrorKind;
    let hint = error.chain().find_map(|cause| cause.downcast_ref::<std::io::Error>()).and_then(|io| match io.kind() {
        ErrorKind::PermissionDenied => Some("Moya isn't allowed to access that location: check its permissions, or choose another folder."),
        ErrorKind::NotFound => Some("The file or folder no longer exists: choose it again."),
        ErrorKind::StorageFull => Some("The disk is full: free up space and try again."),
        ErrorKind::ReadOnlyFilesystem => Some("That disk is read-only: choose another folder."),
        _ => None,
    });
    match hint {
        Some(hint) => format!("{action} failed: {error:#}. {hint}"),
        None => format!("{action} failed: {error:#}"),
    }
}

fn paint_toolbar_icon(ui: &egui::Ui, response: &egui::Response, kind: ToolbarIcon) {
    let center = response.rect.center();
    let color = if response.enabled() { ui.visuals().text_color() } else { ui.visuals().weak_text_color().gamma_multiply(0.45) };
    let stroke = egui::Stroke::new(1.5, color);
    match kind {
        ToolbarIcon::Settings => {
            ui.painter().circle_stroke(center, 5.0, stroke);
            ui.painter().circle_stroke(center, 1.5, stroke);
            for i in 0..8 {
                let direction = egui::Vec2::angled(i as f32 * std::f32::consts::TAU / 8.0);
                ui.painter().line_segment([center + direction * 5.0, center + direction * 8.0], stroke);
            }
        }
        ToolbarIcon::Undo | ToolbarIcon::Redo => {
            let direction = if kind == ToolbarIcon::Undo { 1.0 } else { -1.0 };
            let point = |x: f32, y: f32| center + egui::vec2(x * direction, y);
            ui.painter().line_segment([point(-7.0, -3.0), point(2.0, -3.0)], stroke);
            ui.painter().line_segment([point(2.0, -3.0), point(6.0, 1.0)], stroke);
            ui.painter().line_segment([point(6.0, 1.0), point(6.0, 6.0)], stroke);
            ui.painter().line_segment([point(-7.0, -3.0), point(-2.0, -8.0)], stroke);
            ui.painter().line_segment([point(-7.0, -3.0), point(-2.0, 2.0)], stroke);
        }
    }
}

#[cfg(test)]
mod preview_tests {
    use super::*;

    #[test]
    fn failure_names_io_cause_through_context_and_stays_plain_otherwise() {
        let denied = anyhow::Error::from(std::io::Error::from(std::io::ErrorKind::PermissionDenied)).context("saving /x.moya");
        let message = failure("Project save", &denied);
        assert!(message.starts_with("Project save failed: saving /x.moya"), "{message}");
        assert!(message.contains("isn't allowed to access"), "{message}");
        assert_eq!(failure("Open", &anyhow::anyhow!("unsupported format")), "Open failed: unsupported format");
    }

    #[test]
    fn render_need_never_downgrades_forced_to_dirty() {
        let mut need = RenderNeed::Clean;
        assert!(!need.should_render(true));
        need = RenderNeed::Forced;
        assert!(need.should_render(false));
        assert!(need.is_dirty());
    }

    #[test]
    fn hidden_selected_layer_keeps_composite_fallback_in_xray() {
        let gpu = Arc::new(Gpu::new_blocking().expect("GPU is mandatory for preview tests"));
        let image = gpu.upload_rgba32f(1, 1, &[0.25, 0.5, 0.75, 1.0]);
        let mut document = Document::new(gpu, image, Depth::Eight);
        let mut stack = layers::LayerStack::new_document(Params::default());
        stack[0].settings.visible = false;
        let inputs = [LayerInputs { settings: &stack[0].settings, mask: None, mask_generation: 0 }];
        let request = preview_request(ViewFlags { xray: true, solo: false, host_is_float: false }, stack.selected_id(), None);
        let output = document.render(&inputs, &request);
        assert!(output.xray.is_none());
        assert!(output.composite.is_some());
    }
}
