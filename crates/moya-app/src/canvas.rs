use crate::{App, Preview, layers::LayerStack, mask::{BrushSettings, GradientKind, MaskView, Tool}};
use eframe::egui::{self, Color32, Pos2, Rect, Vec2};
use moya_gpu::wgpu;
use moya_gpu::{Depth, Filter, Image, ViewMap};
use moya_io::SampleDepth;
use moya_pipeline::{LayerInputs, RefineState, RegionQuality, ViewRegion};
use std::time::{Duration, Instant};

struct Viewport {
    result: Preview,
    source: Option<Preview>,
    quality: RegionQuality,
}

/// Typed interaction parameters for magnified viewport invalidation (replacing raw slice indices into `[u32; 13]`).
#[derive(Clone, Copy, PartialEq, Eq)]
struct InteractionKey {
    region: (u32, u32, u32, u32),
    zoom_bits: u32,
    export_depth: SampleDepth,
    glow_only: bool,
    rect_min_bits: [u32; 2],
    show_source: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct ViewportKey {
    interaction: InteractionKey,
    out_size: [u32; 2],
    refine_ready: bool,
}

/// Magnified viewport & background refine state; impossible to retain viewport GPU textures or
/// non-`Idle` refine state when unmagnified.
#[derive(Default)]
enum MagnificationState {
    #[default]
    Unmagnified,
    Magnified {
        viewport: Option<Viewport>,
        key: Option<ViewportKey>,
        refine: RefineState,
    },
}

/// Mutually exclusive pointer gestures on the canvas; replaces `App.set_center`,
/// `stroke_active`, `stroke_layer`, and `gradient_drag`.
#[derive(Clone, Copy, Default, PartialEq)]
pub(crate) enum CanvasGesture {
    #[default]
    Idle,
    PickRaysCenter,
    BrushStroke { layer_id: u64 },
    GradientDrag { layer_id: u64, start: [f32; 2], end: [f32; 2] },
}

pub(super) struct CanvasState {
    pub(super) zoom: f32,
    pan: Vec2,
    fit: bool,
    split: bool,
    divider: f32,
    source: Option<Preview>,
    source_dirty: bool,
    pub(crate) gesture: CanvasGesture,
    magnification: MagnificationState,
    last_interaction: Instant,
}

impl Default for CanvasState {
    fn default() -> Self {
        Self {
            zoom: 1.0,
            pan: Vec2::ZERO,
            fit: true,
            split: false,
            divider: 0.5,
            source: None,
            source_dirty: true,
            gesture: CanvasGesture::Idle,
            magnification: MagnificationState::Unmagnified,
            last_interaction: Instant::now(),
        }
    }
}

impl CanvasState {
    pub(super) fn reset_source(&mut self) {
        self.fit = true;
        self.pan = Vec2::ZERO;
        self.source_dirty = true;
        self.gesture = CanvasGesture::Idle;
        self.invalidate();
    }

    pub(super) fn invalidate(&mut self) {
        if let MagnificationState::Magnified { key, .. } = &mut self.magnification {
            *key = None;
        }
        self.last_interaction = Instant::now();
    }

    pub(crate) fn end_active_stroke(&mut self, stack: &mut LayerStack) {
        if let CanvasGesture::BrushStroke { layer_id } = self.gesture {
            if let Some(layer) = stack.get_mut(layer_id) {
                layer.mask.end_stroke();
            }
            self.gesture = CanvasGesture::Idle;
        }
    }

    fn zoom_at(&mut self, factor: f32, cursor: Pos2, center: Pos2) {
        let old = self.zoom;
        self.zoom = (old * factor).clamp(0.01, 32.0);
        let offset = cursor - center;
        self.pan = (self.pan - offset) * (self.zoom / old) + offset;
        self.fit = false;
    }
}

impl App {
    fn viewport_texture(&self, image: &Image, label: &str, old: Option<Preview>) -> Preview {
        let size = [image.width(), image.height()];
        if let Some(old) = old {
            if old.size == size {
                self.gpu.write_display_rgba8(image, &old.texture);
                return old;
            }
            self.render_state.renderer.write().free_texture(&old.id);
        }
        let texture = self.gpu.device().create_texture(&wgpu::TextureDescriptor {
            label: Some(label),
            size: wgpu::Extent3d { width: size[0], height: size[1], depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::STORAGE_BINDING,
            view_formats: &[],
        });
        let view = texture.create_view(&Default::default());
        let id = self.render_state.renderer.write().register_native_texture(
            self.gpu.device(), &view, wgpu::FilterMode::Nearest,
        );
        self.gpu.write_display_rgba8(image, &texture);
        Preview { texture, id, size }
    }

    fn free_viewport_textures(&self, viewport: Viewport) {
        let mut renderer = self.render_state.renderer.write();
        renderer.free_texture(&viewport.result.id);
        if let Some(source) = viewport.source { renderer.free_texture(&source.id); }
    }

    /// Only the visible original-pixel bounds are composited; the full source stays on the GPU.
    fn canvas_viewport(&mut self, ui: &egui::Ui, rect: Rect, area: Rect, show_source: bool) -> Option<Rect> {
        let doc = self.doc.as_ref()?;
        let (width, height, host_depth) = (doc.meta.width, doc.meta.height, doc.meta.depth);
        let magnified = self.canvas.zoom > doc.source_preview.width() as f32 / width as f32;
        if !magnified {
            self.refiner.cancel();
            if let MagnificationState::Magnified { viewport, .. } =
                std::mem::replace(&mut self.canvas.magnification, MagnificationState::Unmagnified)
            {
                if let Some(viewport) = viewport { self.free_viewport_textures(viewport); }
                if let Some(doc) = self.doc.as_mut() { doc.renderer.drop_refine(); }
                self.trim_idle();
            }
            return None;
        }
        if matches!(self.canvas.magnification, MagnificationState::Unmagnified) {
            self.canvas.last_interaction = Instant::now();
            self.canvas.magnification = MagnificationState::Magnified {
                viewport: None,
                key: None,
                refine: RefineState::Idle,
            };
        }
        let clipped = rect.intersect(area);
        if !clipped.is_positive() { return None; }
        let region = visible_region(rect, clipped, width, height);
        let native = self.canvas.zoom >= 1.0;
        let interaction = InteractionKey {
            region: (region.x, region.y, region.w, region.h),
            zoom_bits: self.canvas.zoom.to_bits(),
            export_depth: self.export_depth,
            glow_only: self.glow_only,
            rect_min_bits: [rect.min.x.to_bits(), rect.min.y.to_bits()],
            show_source,
        };
        let previous_key = match &self.canvas.magnification {
            MagnificationState::Magnified { key, .. } => *key,
            MagnificationState::Unmagnified => None,
        };
        if previous_key.is_some_and(|prev| prev.interaction != interaction)
            || self.render_need.is_dirty()
            || ui.input(|i| i.pointer.any_down())
        {
            self.canvas.last_interaction = Instant::now();
        }
        let flags = self.flags();
        let selected_id = self.layers.selected_id();
        let mut request = crate::preview_request(flags, selected_id, self.solo_layer);
        if self.glow_only {
            request.want_composite = false;
            request.want_glow_composite = true;
        }
        let hover = self.hover_params.as_ref().map(|params| {
            let mut settings = self.layers.selected().settings.clone();
            settings.params = params.clone();
            settings
        });
        let inputs: Vec<_> = self.layers.iter().map(|layer| LayerInputs {
            settings: hover.as_ref().filter(|settings| settings.id == layer.settings.id).unwrap_or(&layer.settings),
            mask: layer.mask.gpu_image(), mask_generation: layer.mask.generation(),
        }).collect();
        let document = &mut self.doc.as_mut()?.renderer;
        if let Some(glow) = self.refiner.poll() {
            document.accept_refine(glow, &inputs, &flags);
        }
        if self.refiner.ticket().is_some_and(|ticket| !document.refine_current(ticket, &inputs, &flags)) {
            self.refiner.cancel();
        }
        let refine_state = document.refine_state(&inputs, &flags);
        let elapsed = self.canvas.last_interaction.elapsed();
        if !self.render_need.is_dirty() && !self.busy && self.hover_params.is_none()
            && elapsed >= Duration::from_millis(500)
            && !matches!(refine_state, RefineState::Ready)
        {
            if let Some(slot) = self.refiner.idle_slot()
                && let Some(job) = document.refine_job(&inputs, &flags)
            {
                slot.start(job);
            }
        } else if elapsed < Duration::from_millis(500) {
            ui.ctx().request_repaint_after(Duration::from_millis(500) - elapsed);
        }
        let refine_ready = matches!(refine_state, RefineState::Ready);
        let exact = native && refine_ready && !flags.xray;
        let out_w = if exact { region.w } else { (region.w as f32 * self.canvas.zoom).ceil() as u32 }.max(1);
        let out_h = if exact { region.h } else { (region.h as f32 * self.canvas.zoom).ceil() as u32 }.max(1);
        let key = ViewportKey { interaction, out_size: [out_w, out_h], refine_ready };
        if previous_key != Some(key) {
            let depth = crate::sample_to_gpu_depth(self.export_depth);
            let (image, quality) = document.render_region(&inputs, &request, region, out_w, out_h, depth);
            let display = if matches!(quality, RegionQuality::Exact) && depth != Depth::Eight {
                self.gpu.convert_depth(&image, depth, Depth::Eight)
            } else { image };
            let original = show_source.then(|| {
                let original = self.gpu.sample_view(document.source(), ViewMap {
                    origin_x: region.x as f64, origin_y: region.y as f64,
                    src_per_dst: region.w as f64 / out_w as f64,
                }, out_w, out_h, if exact { Filter::Nearest } else { Filter::Bilinear });
                let from = crate::sample_to_gpu_depth(host_depth);
                if from != Depth::Eight {
                    self.gpu.convert_depth(&original, from, Depth::Eight)
                } else { original }
            });
            let old_viewport = match &mut self.canvas.magnification {
                MagnificationState::Magnified { viewport, .. } => viewport.take(),
                MagnificationState::Unmagnified => None,
            };
            let (old_result, old_source) = old_viewport
                .map(|viewport| (Some(viewport.result), viewport.source)).unwrap_or_default();
            let result = self.viewport_texture(&display, "Moya viewport result", old_result);
            let source = match original {
                Some(image) => Some(self.viewport_texture(&image, "Moya viewport original", old_source)),
                None => old_source,
            };
            self.gpu.flush();
            self.canvas.magnification = MagnificationState::Magnified {
                viewport: Some(Viewport {
                    result,
                    source,
                    quality: if exact { quality } else { RegionQuality::Preview },
                }),
                key: Some(key),
                refine: refine_state,
            };
        } else if let MagnificationState::Magnified { refine, .. } = &mut self.canvas.magnification {
            *refine = refine_state;
        }
        Some(Rect::from_min_size(
            rect.min + egui::vec2(region.x as f32 / width as f32 * rect.width(),
                region.y as f32 / height as f32 * rect.height()),
            egui::vec2(region.w as f32 / width as f32 * rect.width(),
                region.h as f32 / height as f32 * rect.height()),
        ))
    }

    fn canvas_source(&mut self) {
        if !self.canvas.source_dirty {
            return;
        }
        let Some(doc) = self.doc.as_ref() else { return };
        let image = &doc.source_preview;
        let size = [image.width(), image.height()];
        if self.canvas.source.as_ref().is_none_or(|p| p.size != size) {
            if let Some(old) = self.canvas.source.take() {
                self.render_state.renderer.write().free_texture(&old.id);
            }
            let texture = self.gpu.device().create_texture(&wgpu::TextureDescriptor {
                label: Some("Moya original preview"),
                size: wgpu::Extent3d { width: size[0], height: size[1], depth_or_array_layers: 1 },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8Unorm,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::STORAGE_BINDING,
                view_formats: &[],
            });
            let view = texture.create_view(&Default::default());
            let id = self.render_state.renderer.write().register_native_texture(
                self.gpu.device(), &view, wgpu::FilterMode::Linear,
            );
            self.canvas.source = Some(Preview { texture, id, size });
        }
        self.gpu.write_display_rgba8(image, &self.canvas.source.as_ref().unwrap().texture);
        self.gpu.flush();
        self.canvas.source_dirty = false;
    }

    pub(super) fn canvas_ui(&mut self, ui: &mut egui::Ui) {
        let selected_id = self.layers.selected_id();
        let index = self.layers.selected_index();
        if let CanvasGesture::BrushStroke { layer_id } = self.canvas.gesture
            && layer_id != selected_id
        {
            if let Some(layer) = self.layers.get_mut(layer_id) {
                layer.mask.end_stroke();
            }
            self.canvas.gesture = CanvasGesture::Idle;
        }
        let (area, response) = ui.allocate_exact_size(ui.available_size(), egui::Sense::click_and_drag());
        let painter = ui.painter().with_clip_rect(area);
        painter.rect_filled(area, 0.0, Color32::from_gray(22));
        if self.preview.is_none() || self.doc.is_none() {
            let hovered = ui.input(|i| !i.raw.hovered_files.is_empty());
            let zone = area.shrink(36.0);
            painter.rect_filled(zone, 12.0, Color32::from_gray(if hovered { 42 } else { 26 }));
            painter.rect_stroke(zone, 12.0, egui::Stroke::new(1.5,
                if hovered { Color32::from_rgb(105, 220, 140) } else { Color32::from_gray(65) }),
                egui::StrokeKind::Inside);
            let logo = Rect::from_center_size(area.center() - egui::vec2(0.0, 66.0), egui::vec2(96.0, 96.0));
            painter.image(self.logo.id(), logo,
                Rect::from_min_max(Pos2::ZERO, egui::pos2(1.0, 1.0)),
                Color32::from_white_alpha(45));
            painter.text(area.center() + egui::vec2(0.0, 16.0), egui::Align2::CENTER_CENTER,
                if cfg!(target_os = "macos") { "Drop an image or press Cmd+O" }
                else { "Drop an image or press Ctrl+O" },
                egui::FontId::proportional(22.0), Color32::LIGHT_GRAY);
            return;
        }
        self.canvas_source();
        let meta = &self.doc.as_ref().unwrap().meta;
        let pixels = Vec2::new(meta.width as f32, meta.height as f32);
        let native = pixels / ui.ctx().pixels_per_point();
        let fit = (area.width() / native.x).min(area.height() / native.y);
        let keyboard = !ui.ctx().egui_wants_keyboard_input();
        if keyboard {
            if ui.input(|i| i.key_pressed(egui::Key::Escape)) { self.layers[index].mask.tool = Tool::None; }
            if ui.input(|i| !i.modifiers.command && !i.modifiers.ctrl) {
                if ui.input(|i| i.key_pressed(egui::Key::X)) && matches!(self.layers[index].mask.tool, Tool::Brush | Tool::Eraser) {
                    self.layers[index].mask.tool = if self.layers[index].mask.tool == Tool::Brush { Tool::Eraser } else { Tool::Brush };
                }
                if matches!(self.layers[index].mask.tool, Tool::Brush | Tool::Eraser) {
                    for (key, shifted, increase) in [
                        (egui::Key::OpenBracket, egui::Key::OpenCurlyBracket, false),
                        (egui::Key::CloseBracket, egui::Key::CloseCurlyBracket, true),
                    ] {
                        if ui.input(|i| i.key_pressed(key) || i.key_pressed(shifted)) {
                            adjust_brush(&mut self.layers[index].mask.brush, increase, ui.input(|i| i.modifiers.shift));
                        }
                    }
                }
            }
        }
        let painting = self.layers[index].mask.tool != Tool::None;
        let picking_center = matches!(self.canvas.gesture, CanvasGesture::PickRaysCenter);
        let original = keyboard && ui.input(|i| i.key_down(egui::Key::Space));
        if keyboard && ui.input(|i| i.key_pressed(egui::Key::F))
            || response.double_clicked() && !painting && !picking_center
        {
            self.canvas.fit = true;
            self.canvas.pan = Vec2::ZERO;
        }
        if keyboard && ui.input(|i| i.key_pressed(egui::Key::Num1)) {
            self.canvas.fit = false;
            self.canvas.zoom = 1.0;
            self.canvas.pan = Vec2::ZERO;
        }
        if self.canvas.fit { self.canvas.zoom = fit; }
        if response.hovered() {
            let (scroll, zoom, source, modifiers, cursor) = ui.input(|i|
                (i.smooth_scroll_delta, i.zoom_delta(), i.scroll_source(), i.modifiers, i.pointer.hover_pos()));
            if let Some(cursor) = cursor {
                let trackpad = source == Some(egui::MouseWheelSource::Trackpad);
                let factor = if zoom != 1.0 { zoom }
                    else if !trackpad { (scroll.y * 0.002).exp() } else { 1.0 };
                if factor != 1.0 { self.canvas.zoom_at(factor, cursor, area.center()); }
                if trackpad && !modifiers.command && !modifiers.ctrl {
                    self.canvas.pan += scroll;
                }
            }
        }
        let mut rect = Rect::from_center_size(area.center() + self.canvas.pan, native * self.canvas.zoom);
        let divider_x = rect.left() + rect.width() * self.canvas.divider;
        let divider_rect = Rect::from_min_max(
            Pos2::new(divider_x - 7.0, rect.top().max(area.top())),
            Pos2::new(divider_x + 7.0, rect.bottom().min(area.bottom())),
        ).intersect(area);
        let divider = (self.canvas.split && !painting).then(|| ui.interact(divider_rect,
            ui.scope_id().with("split divider"), egui::Sense::drag()));
        if let Some(handle) = &divider {
            handle.clone().on_hover_cursor(egui::CursorIcon::ResizeHorizontal);
            if handle.dragged() {
                if let Some(pos) = handle.interact_pointer_pos() {
                    self.canvas.divider = ((pos.x - rect.left()) / rect.width()).clamp(0.0, 1.0);
                }
            }
        }
        let center = rect.min + rect.size() * Vec2::from(self.layers[index].settings.params.rays_center);
        let rays = (!painting && (self.layers[index].settings.params.rays_on || picking_center)).then(|| ui.interact(
            Rect::from_center_size(center, Vec2::splat(26.0)).intersect(area),
            ui.scope_id().with("rays center"), egui::Sense::drag()));
        if let Some(handle) = &rays {
            handle.clone().on_hover_cursor(egui::CursorIcon::Grab).on_hover_text("Drag the rays center");
            if handle.dragged() {
                if let Some(pos) = handle.interact_pointer_pos() {
                    self.layers[index].settings.params.rays_center = normalized_position(rect, pos);
                    self.mark_render_dirty();
                }
            }
        }
        let dragging_handle = divider.as_ref().is_some_and(|r| r.dragged() || r.is_pointer_button_down_on())
            || rays.as_ref().is_some_and(|r| r.dragged() || r.is_pointer_button_down_on());
        if !dragging_handle && (response.dragged_by(egui::PointerButton::Middle)
            || response.dragged_by(egui::PointerButton::Primary) && !painting && !picking_center)
        {
            self.canvas.pan += response.drag_delta();
            rect = Rect::from_center_size(area.center() + self.canvas.pan, native * self.canvas.zoom);
        }
        let clipped = rect.intersect(area);
        let needs_checker = self.doc.as_ref().is_some_and(|d| d.meta.has_alpha)
            || self.solo
            || self.glow_only
            || self.xray;
        if needs_checker && clipped.is_positive() {
            // Single 4-vertex repeating quad (2×2 texels = 32×32 pt period = 16×16 pt cells).
            let checker_uv = Rect::from_min_max(Pos2::ZERO, egui::pos2(clipped.width() / 32.0, clipped.height() / 32.0));
            painter.image(self.checker.id(), clipped, checker_uv, Color32::WHITE);
        }
        let uv = Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0));
        let viewport_rect = self.canvas_viewport(ui, rect, area, original || self.canvas.split);
        let active_viewport = match &self.canvas.magnification {
            MagnificationState::Magnified { viewport, .. } => viewport.as_ref(),
            MagnificationState::Unmagnified => None,
        };
        let (result_id, source_id, image_rect) = if let Some((viewport, draw_rect)) =
            active_viewport.zip(viewport_rect) {
            (viewport.result.id, viewport.source.as_ref().map_or(viewport.result.id, |source| source.id), draw_rect)
        } else {
            (self.preview.as_ref().unwrap().id,
                self.canvas.source.as_ref().map(|p| p.id).unwrap_or(self.preview.as_ref().unwrap().id), rect)
        };
        painter.image(if original { source_id } else { result_id }, image_rect, uv, Color32::WHITE);
        if self.canvas.split && !original {
            let x = rect.left() + rect.width() * self.canvas.divider;
            painter.with_clip_rect(area.intersect(Rect::from_min_max(area.min, Pos2::new(x, area.bottom()))))
                .image(source_id, image_rect, uv, Color32::WHITE);
            painter.line_segment([Pos2::new(x, clipped.top()), Pos2::new(x, clipped.bottom())],
                egui::Stroke::new(2.0, Color32::WHITE));
            painter.circle_filled(Pos2::new(x, clipped.center().y), 5.0, Color32::WHITE);
            for (label, pos, align) in [("Original", clipped.left_top() + Vec2::splat(12.0), egui::Align2::LEFT_TOP),
                ("Result", clipped.right_top() + Vec2::new(-12.0, 12.0), egui::Align2::RIGHT_TOP)] {
                painter.text(pos, align, label, egui::FontId::proportional(13.0), Color32::WHITE);
            }
        }
        if (painting || self.panels.mask_tab_open()) && self.layers[index].mask.view != MaskView::Off && !original {
            if let Some(texture) = self.layers[index].mask.overlay_texture() { painter.image(texture.id(), rect, uv, Color32::WHITE); }
        }
        let position = response.interact_pointer_pos().filter(|p| rect.contains(*p));
        if !painting && picking_center && response.clicked() {
            if let Some(pos) = position {
                self.layers[index].settings.params.rays_center = normalized_position(rect, pos);
                self.canvas.gesture = CanvasGesture::Idle;
                self.mark_render_dirty();
            }
        }
        if !painting && (self.layers[index].settings.params.rays_on || matches!(self.canvas.gesture, CanvasGesture::PickRaysCenter)) {
            let p = rect.min + rect.size() * Vec2::from(self.layers[index].settings.params.rays_center);
            let stroke = egui::Stroke::new(1.5, Color32::YELLOW);
            painter.circle_stroke(p, 7.0, stroke);
            for axis in [Vec2::new(12.0, 0.0), Vec2::new(0.0, 12.0)] {
                painter.line_segment([p - axis, p + axis], stroke);
            }
        }
        let primary_down = ui.input(|i| i.pointer.primary_down());
        let gradient = self.layers[index].mask.tool == Tool::Gradient;
        if let CanvasGesture::GradientDrag { layer_id, .. } = self.canvas.gesture
            && (layer_id != selected_id || !gradient)
        {
            self.canvas.gesture = CanvasGesture::Idle;
        }
        if gradient && !dragging_handle {
            let pointer = ui.input(|i| i.pointer.interact_pos());
            if let Some(pos) = pointer {
                let xy = [(pos.x - rect.left()) / rect.width() * pixels.x,
                    (pos.y - rect.top()) / rect.height() * pixels.y];
                if primary_down && response.is_pointer_button_down_on() && rect.contains(pos)
                    && !matches!(self.canvas.gesture, CanvasGesture::GradientDrag { .. })
                {
                    self.canvas.gesture = CanvasGesture::GradientDrag { layer_id: selected_id, start: xy, end: xy };
                }
                if let CanvasGesture::GradientDrag { end, .. } = &mut self.canvas.gesture { *end = xy; }
            }
            if let CanvasGesture::GradientDrag { start, end, .. } = self.canvas.gesture {
                let screen = |p: [f32; 2]| rect.min + egui::vec2(p[0] / pixels.x * rect.width(), p[1] / pixels.y * rect.height());
                let a = screen(start);
                let b = screen(end);
                for (width, color) in [(3.0, Color32::BLACK), (1.0, Color32::WHITE)] {
                    let stroke = egui::Stroke::new(width, color);
                    painter.line_segment([a, b], stroke);
                    if self.layers[index].mask.gradient == GradientKind::Radial {
                        painter.circle_stroke(a, a.distance(b), stroke);
                    }
                    painter.circle_stroke(a, 5.0, stroke);
                    painter.circle_stroke(b, 5.0, stroke);
                }
                if !primary_down {
                    self.layers[index].mask.apply_gradient(start, end);
                    self.canvas.gesture = CanvasGesture::Idle;
                }
            }
            response.clone().on_hover_cursor(egui::CursorIcon::Crosshair);
        }
        let erase = self.layers[index].mask.tool == Tool::Eraser || ui.input(|i| i.modifiers.alt);
        if painting && !gradient && !dragging_handle {
            let pointer = ui.input(|i| i.pointer.interact_pos());
            let stroke_active = matches!(self.canvas.gesture, CanvasGesture::BrushStroke { .. });
            let start = !stroke_active && response.is_pointer_button_down_on()
                && primary_down && pointer.is_some_and(|p| rect.contains(p));
            if start || stroke_active {
                self.layers[index].mask.begin_stroke(erase);
                self.canvas.gesture = CanvasGesture::BrushStroke { layer_id: selected_id };
                if let Some(pos) = pointer {
                    self.layers[index].mask.stroke_to([
                        (pos.x - rect.left()) / rect.width() * pixels.x,
                        (pos.y - rect.top()) / rect.height() * pixels.y,
                    ]);
                }
            } else if !stroke_active && response.clicked() {
                if let Some(pos) = position {
                    self.layers[index].mask.begin_stroke(erase);
                    let uv = normalized_position(rect, pos);
                    self.layers[index].mask.stroke_to([uv[0] * pixels.x, uv[1] * pixels.y]);
                    self.layers[index].mask.end_stroke();
                }
            }
        }
        if let CanvasGesture::BrushStroke { layer_id } = self.canvas.gesture
            && (!primary_down || !painting || gradient)
        {
            if let Some(layer) = self.layers.get_mut(layer_id) {
                layer.mask.end_stroke();
            }
            self.canvas.gesture = CanvasGesture::Idle;
        }
        if painting && !gradient {
            if let Some(pos) = ui.input(|i| i.pointer.hover_pos()).filter(|p| area.contains(*p)) {
                ui.ctx().set_cursor_icon(egui::CursorIcon::None);
                let radius = self.layers[index].mask.brush.size * rect.width() / pixels.x;
                let color = if erase { Color32::from_rgb(100, 220, 255) } else { Color32::from_rgb(255, 100, 215) };
                painter.circle_stroke(pos, radius + 1.0, egui::Stroke::new(2.0, Color32::from_black_alpha(190)));
                painter.circle_stroke(pos, radius, egui::Stroke::new(1.0, color));
                painter.circle_stroke(pos, radius * self.layers[index].mask.brush.hardness,
                    egui::Stroke::new(1.0, color.gamma_multiply(0.45)));
                painter.circle_filled(pos, 1.5, color);
            }
        }
        let overlay = Rect::from_center_size(area.center_bottom() + Vec2::new(0.0, -30.0), Vec2::new(area.width().min(520.0), 40.0));
        ui.scope_builder(egui::UiBuilder::new().max_rect(overlay).layout(egui::Layout::top_down(egui::Align::Center)), |ui| {
            let stroke = ui.visuals().widgets.inactive.bg_stroke;
            egui::Frame::new().fill(ui.visuals().panel_fill).stroke(stroke).corner_radius(16.0).inner_margin(egui::Margin::symmetric(10, 4)).show(ui, |ui| {
                // Plain text items; only active toggles get the accent tint.
                let widgets = &mut ui.visuals_mut().widgets;
                for widget in [&mut widgets.inactive, &mut widgets.hovered] {
                    widget.weak_bg_fill = Color32::TRANSPARENT;
                    widget.bg_stroke = egui::Stroke::NONE;
                }
                ui.horizontal(|ui| {
                    if ui.button("Fit").on_hover_text("Fit image (F)").clicked() {
                        self.canvas.fit = true;
                        self.canvas.pan = Vec2::ZERO;
                    }
                    if ui.button("100%").on_hover_text("Original pixel size (1)").clicked() {
                        self.canvas.fit = false;
                        self.canvas.zoom = 1.0;
                        self.canvas.pan = Vec2::ZERO;
                    }
                    ui.weak(format!("{:.0}%", self.canvas.zoom * 100.0));
                    ui.separator();
                    ui.toggle_value(&mut self.canvas.split, "Split").on_hover_text("Compare original and result; hold Space for original");
                    ui.toggle_value(&mut self.xray, "X-Ray").on_hover_text("Inspect thresholded light input");
                    ui.toggle_value(&mut self.solo, "Hide source").on_hover_text("Show glow without the source image");
                });
            });
        });
        let chip = Rect::from_min_size(area.right_top() + Vec2::new(-150.0, 12.0), Vec2::new(138.0, 28.0));
        ui.scope_builder(egui::UiBuilder::new().max_rect(chip).layout(egui::Layout::right_to_left(egui::Align::Center)), |ui| {
            // (label, tooltip, colour): grey Preview, amber Refining, green Exact.
            let preview = Color32::from_gray(150);
            let (label, explanation, color) = match &self.canvas.magnification {
                MagnificationState::Magnified { viewport, refine, .. } => {
                    let refining = match *refine {
                        RefineState::Pending { done, total } => Some((done, total)),
                        RefineState::Idle if self.refiner.busy() =>
                            Some((0, self.layers.iter().filter(|layer| layer.settings.visible).count())),
                        _ => None,
                    }.filter(|_| self.canvas.last_interaction.elapsed() >= Duration::from_millis(500));
                    match refining {
                        Some((done, total)) =>
                            (format!("Refining {done}/{total}"), "Computing export-quality glows in the background, one layer at a time. Editing cancels the layer in progress.", Color32::from_rgb(232, 166, 74)),
                        _ if viewport.as_ref().is_some_and(|v| matches!(v.quality, RegionQuality::Exact)) =>
                            ("Exact".into(), "Native image pixels, export-quality glows and the selected export depth: identical to the export. Nearest-neighbour display.", Color32::from_rgb(92, 196, 137)),
                        _ => ("Preview".into(), "Full-resolution source with Draft glows. After a short pause, glows refine to export quality; 100% or above shows exact export pixels.", preview),
                    }
                }
                MagnificationState::Unmagnified =>
                    ("Preview".into(), "Draft preview at fit scale. Zoom in for full-resolution source detail and automatic glow refinement.", preview),
            };
            let text = egui::RichText::new(label).size(11.0).color(color);
            egui::Frame::new().stroke(egui::Stroke::new(1.0, color.gamma_multiply(0.7))).corner_radius(8.0)
                .inner_margin(egui::Margin::symmetric(7, 1))
                .show(ui, |ui| { ui.label(text); })
                .response.on_hover_text(explanation);
        });
    }
}

fn visible_region(rect: Rect, clipped: Rect, width: u32, height: u32) -> ViewRegion {
    let x = (((clipped.left() - rect.left()) / rect.width() * width as f32).floor() as u32).min(width - 1);
    let y = (((clipped.top() - rect.top()) / rect.height() * height as f32).floor() as u32).min(height - 1);
    let right = (((clipped.right() - rect.left()) / rect.width() * width as f32).ceil() as u32).clamp(x + 1, width);
    let bottom = (((clipped.bottom() - rect.top()) / rect.height() * height as f32).ceil() as u32).clamp(y + 1, height);
    ViewRegion { x, y, w: right - x, h: bottom - y }
}

fn adjust_brush(brush: &mut BrushSettings, increase: bool, hardness: bool) {
    if hardness {
        brush.hardness = (brush.hardness + if increase { 0.1 } else { -0.1 }).clamp(0.0, 1.0);
    } else {
        brush.size = (brush.size * if increase { 1.25 } else { 0.8 }).clamp(1.0, 500.0);
    }
}

fn normalized_position(rect: Rect, pos: Pos2) -> [f32; 2] {
    [((pos.x - rect.left()) / rect.width()).clamp(0.0, 1.0),
     ((pos.y - rect.top()) / rect.height()).clamp(0.0, 1.0)]
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn visible_bounds_cover_partial_pixels_and_clamp_image_edges() {
        let rect = Rect::from_min_size(egui::pos2(-10.5, -20.25), egui::vec2(100.0, 50.0));
        let clipped = rect.intersect(Rect::from_min_max(Pos2::ZERO, egui::pos2(70.0, 60.0)));
        let region = visible_region(rect, clipped, 1000, 500);
        assert_eq!((region.x, region.y, region.w, region.h), (105, 202, 700, 298));
        let full = visible_region(rect, rect, 1000, 500);
        assert_eq!((full.x, full.y, full.w, full.h), (0, 0, 1000, 500));
    }

    #[test]
    fn brush_shortcuts_scale_size_and_clamp_hardness() {
        let mut brush = BrushSettings { size: 40.0, hardness: 0.95, opacity: 0.4 };
        adjust_brush(&mut brush, true, false);
        assert_eq!(brush.size, 50.0);
        adjust_brush(&mut brush, false, false);
        assert_eq!(brush.size, 40.0);
        adjust_brush(&mut brush, true, true);
        assert_eq!(brush.hardness, 1.0);
        brush.hardness = 0.05;
        adjust_brush(&mut brush, false, true);
        assert_eq!(brush.hardness, 0.0);
        brush.size = 1.0;
        adjust_brush(&mut brush, false, false);
        assert_eq!(brush.size, 1.0);
        brush.size = 500.0;
        adjust_brush(&mut brush, true, false);
        assert_eq!(brush.size, 500.0);
        assert_eq!(brush.opacity, 0.4);
    }

    #[test]
    fn zoom_keeps_cursor_pixel_stationary_and_center_clamps() {
        let mut canvas = CanvasState::default();
        canvas.pan = Vec2::new(15.0, -20.0);
        let center = Pos2::new(300.0, 200.0);
        let cursor = Pos2::new(400.0, 350.0);
        let before = (cursor - center - canvas.pan) / canvas.zoom;
        canvas.zoom_at(2.0, cursor, center);
        assert!(((cursor - center - canvas.pan) / canvas.zoom - before).length() < 0.001);
        let rect = Rect::from_min_size(Pos2::new(10.0, 20.0), Vec2::new(100.0, 50.0));
        assert_eq!(normalized_position(rect, Pos2::new(60.0, 45.0)), [0.5, 0.5]);
        assert_eq!(normalized_position(rect, Pos2::new(-1.0, 90.0)), [0.0, 1.0]);
    }
}
