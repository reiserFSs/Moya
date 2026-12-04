//! App-side Photoshop session state machine and chunked off-thread HQ rendering.
use crate::{App, bridge, layers, workers};
use eframe::egui;
use moya_core::{LayerBlend, RenderMode};
use moya_gpu::{Depth, Gpu, Image};
use moya_io::SampleDepth;
use moya_pipeline::{DetachedHq, LayerInputs, RenderRequest, ViewFlags};
use std::sync::{Arc, atomic::{AtomicBool, AtomicUsize, Ordering}};

/// Explicit Photoshop bridge session state machine; HQ rendering runs asynchronously on a
/// chunked `Gpu` lane (`Rendering`) before streaming writers seal (`Writing` -> `AwaitingHost`).
#[derive(Default)]
pub(crate) enum BridgeSession {
    #[default]
    Idle,
    Opening(bridge::Edit),
    Ready(bridge::Edit),
    Rendering {
        edit: bridge::Edit,
        job: workers::InFlightBridgeSend,
    },
    Writing {
        edit: bridge::Edit,
        batch: workers::PendingBatch,
        result: bridge::ResultMessage,
    },
    AwaitingHost {
        edit: bridge::Edit,
        batch: workers::PublishedBatch,
    },
}

impl BridgeSession {
    pub(crate) fn edit(&self) -> Option<&bridge::Edit> {
        match self {
            Self::Idle => None,
            Self::Opening(edit)
            | Self::Ready(edit)
            | Self::Rendering { edit, .. }
            | Self::Writing { edit, .. }
            | Self::AwaitingHost { edit, .. } => Some(edit),
        }
    }

    pub(crate) fn can_send(&self) -> bool {
        matches!(self, Self::Ready(_))
    }

    pub(crate) fn is_sending(&self) -> bool {
        matches!(self, Self::Rendering { .. } | Self::Writing { .. } | Self::AwaitingHost { .. })
    }

    pub(crate) fn blocks_busy_spinner(&self) -> bool {
        matches!(self, Self::Rendering { .. } | Self::Writing { .. } | Self::AwaitingHost { .. })
    }
}

impl App {
    pub(super) fn bridge_reply(&self, message: bridge::OutboundMessage) {
        if let Some(bridge) = self.bridge.running() { bridge.send(message); }
    }

    pub(super) fn cancel_session(&mut self) {
        // Taking replaces with `Idle`, dropping any `InFlightBridgeSend`/`PendingBatch`/`PublishedBatch`
        // (cancelling the chunked GPU lane and cleaning up any staged/published files).
        if let Some(edit) = std::mem::take(&mut self.session).edit() {
            self.bridge_reply(bridge::OutboundMessage::Cancelled { id: edit.id.clone() });
        }
        self.trim_idle();
        self.loader.invalidate();
        self.loading = None;
    }

    pub(super) fn queue_send(&mut self) {
        if !matches!(self.session, BridgeSession::Ready(_)) {
            return;
        }
        let ctx = self.egui_ctx.clone();
        self.sync_mask(&ctx);
        let BridgeSession::Ready(edit) = std::mem::take(&mut self.session) else {
            unreachable!()
        };
        match self.spawn_bridge_send(&edit) {
            Ok(job) => {
                self.status = job.status_label();
                self.session = BridgeSession::Rendering { edit, job };
                self.egui_ctx.request_repaint();
            }
            Err(error) => {
                self.status = crate::failure("Send", &error);
                self.bridge_reply(bridge::OutboundMessage::Error {
                    id: edit.id.clone(),
                    message: self.status.clone(),
                });
                self.session = BridgeSession::Ready(edit);
            }
        }
    }

    fn spawn_bridge_send(&mut self, session: &bridge::Edit) -> anyhow::Result<workers::InFlightBridgeSend> {
        let doc = self.doc.as_ref().ok_or_else(|| anyhow::anyhow!("Open an image first"))?;
        let icc = doc.meta.icc_profile.clone();
        let selected_id = self.layers.selected_id();
        let project_path = session.source.with_extension("moya");
        let project = self.layers.to_project(moya_project::SourceRef::Path(session.source.as_path().to_owned()));
        // Photoshop blend layers need premultiplied light over opaque black.
        let settings: Vec<_> = self.layers.as_slice().iter().map(|layer| {
            let mut settings = layer.settings.clone();
            settings.params.unmult = false;
            settings
        }).collect();
        let raw_inputs = bridge_inputs(&settings, self.layers.as_slice());
        // Detach working-sized mask snapshots (<0.5 ms) without clearing `doc.renderer`'s Draft/Refined caches.
        let detached = doc.renderer.detach_hq(&raw_inputs);
        let total_layers = match session.return_mode {
            bridge::ReturnMode::Layers => settings.len(),
            bridge::ReturnMode::Composite => settings.iter().filter(|s| s.visible).count(),
        };
        let session_clone = session.clone();
        let ctx = self.egui_ctx.clone();
        let gpu = self.gpu.clone();
        Ok(workers::InFlightBridgeSend::spawn(
            ctx,
            gpu,
            total_layers,
            move |lane, readback_lane, cancel, done_layers, ui_ctx| {
                execute_detached_bridge_send(
                    lane,
                    readback_lane,
                    cancel,
                    done_layers,
                    ui_ctx,
                    &session_clone,
                    detached,
                    selected_id,
                    icc,
                    project_path,
                    project,
                )
            },
        ))
    }

    /// Opens a Photoshop edit; called once the unsaved-changes check has passed.
    pub(crate) fn start_edit(&mut self, edit: bridge::Edit) {
        self.cancel_session();
        let source = edit.source.as_path().to_owned();
        if let Some(project) = edit.project_path.as_ref().map(|p| p.as_path().to_owned()) {
            self.session = BridgeSession::Opening(edit);
            self.request_project_load(&project, Some(&source));
        } else {
            self.session = BridgeSession::Opening(edit);
            self.request_document_load(&source);
        }
        self.egui_ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
    }

    pub(super) fn poll_bridge(&mut self) {
        loop {
            let event = self.bridge.running().and_then(|bridge| bridge.events.try_recv().ok());
            let Some(event) = event else { break; };
            match event {
                bridge::Event::Edit(edit) => self.guard_discard(crate::projects::Pending::Edit(edit)),
                bridge::Event::Placed(id) => {
                    if self.session.edit().is_some_and(|session| session.id == id) {
                        // The plugin closes its side after placing, so consume the session into `Idle`
                        // and transfer output file ownership only if a `PublishedBatch` was waiting.
                        if let BridgeSession::AwaitingHost { batch, .. } = std::mem::take(&mut self.session) {
                            batch.keep_output();
                        }
                        self.status = "Placed in Photoshop. To change it, select the Moya group and choose Re-edit in Photoshop.".into();
                        self.trim_idle();
                    }
                }
                bridge::Event::Error { id, message } => {
                    if self.session.edit().is_some_and(|session| session.id == id) {
                        if matches!(self.session, BridgeSession::Rendering { .. } | BridgeSession::Writing { .. } | BridgeSession::AwaitingHost { .. }) {
                            // Drop the in-flight/published batch (cancelling render & cleaning files) while keeping the session retryable.
                            let edit = match std::mem::take(&mut self.session) {
                                BridgeSession::Rendering { edit, .. }
                                | BridgeSession::Writing { edit, .. }
                                | BridgeSession::AwaitingHost { edit, .. } => edit,
                                _ => unreachable!(),
                            };
                            self.session = BridgeSession::Ready(edit);
                        }
                        self.trim_idle();
                        self.status = format!("Photoshop: {message}");
                    }
                }
                bridge::Event::Disconnected => {
                    self.cancel_session();
                    self.status = "Photoshop bridge disconnected".into();
                }
            }
        }
        if let BridgeSession::Rendering { job, .. } = &self.session {
            self.status = job.status_label();
        }
        if matches!(self.session, BridgeSession::Rendering { .. }) {
            let polled = match &self.session {
                BridgeSession::Rendering { job, .. } => job.poll(),
                _ => unreachable!(),
            };
            if let Some(outcome) = polled {
                let BridgeSession::Rendering { edit, .. } = std::mem::take(&mut self.session) else {
                    unreachable!()
                };
                match outcome {
                    workers::BridgeSendOutcome::Ready(batch, result) => {
                        self.status = "Sending to Photoshop…".into();
                        self.session = BridgeSession::Writing { edit, batch, result };
                    }
                    workers::BridgeSendOutcome::Cancelled => {}
                    workers::BridgeSendOutcome::Failed(error) => {
                        self.trim_idle();
                        self.status = crate::failure("Send", &error);
                        self.bridge_reply(bridge::OutboundMessage::Error {
                            id: edit.id.clone(),
                            message: self.status.clone(),
                        });
                        self.session = BridgeSession::Ready(edit);
                    }
                }
            }
        }
        if matches!(self.session, BridgeSession::Writing { .. }) {
            let BridgeSession::Writing { edit, batch, result } = std::mem::take(&mut self.session) else {
                unreachable!()
            };
            match batch.poll() {
                workers::BatchPoll::Pending(batch) => {
                    self.session = BridgeSession::Writing { edit, batch, result };
                }
                workers::BatchPoll::Ready(published) => {
                    self.bridge_reply(bridge::OutboundMessage::Result(result));
                    self.session = BridgeSession::AwaitingHost { edit, batch: published };
                    self.status = "Waiting for Photoshop…".into();
                    self.trim_idle();
                }
                workers::BatchPoll::Failed(error) => {
                    self.status = crate::failure("Send", &error);
                    self.bridge_reply(bridge::OutboundMessage::Error {
                        id: edit.id.clone(),
                        message: self.status.clone(),
                    });
                    self.session = BridgeSession::Ready(edit);
                    self.trim_idle();
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn execute_detached_bridge_send(
    lane: Arc<Gpu>,
    readback_lane: Arc<Gpu>,
    cancel: &AtomicBool,
    done_layers: &AtomicUsize,
    ctx: &egui::Context,
    session: &bridge::Edit,
    detached: DetachedHq,
    selected_id: u64,
    icc: Option<Vec<u8>>,
    project_path: bridge::AbsolutePath,
    project: moya_project::Project,
) -> anyhow::Result<Option<(workers::PendingBatch, bridge::ResultMessage)>> {
    let depth: SampleDepth = session.document.depth.into();
    let target: Depth = session.document.depth.into();
    let host_is_float = session.document.depth.is_float();
    let request = RenderRequest {
        mode: RenderMode::Hq,
        view: ViewFlags { xray: false, solo: false, host_is_float },
        selected: Some(selected_id),
        solo_layer: None,
        want_composite: session.return_mode == bridge::ReturnMode::Composite,
        want_glow_composite: false,
        want_layer_glows: false,
        want_xray: false,
    };
    let mut batch = workers::SendBatchBuilder::new(ctx.clone(), readback_lane);
    let stem = session.source.file_stem().unwrap_or_default().to_string_lossy();
    let layer_path = |index: usize| session.source.with_file_name(format!("{stem}.moya-layer-{}.tif", index + 1));
    let rendered = lane.capture_errors(|| -> anyhow::Result<Option<bridge::ResultPayload>> {
        let (mut renderer, layers) = detached.into_parts(lane.clone());
        let inputs: Vec<_> = layers.iter().map(|layer| LayerInputs {
            settings: &layer.settings,
            mask: layer.mask.as_ref(),
            mask_generation: layer.mask_generation,
        }).collect();
        match session.return_mode {
            bridge::ReturnMode::Composite => {
                let output = renderer.render_with_progress(&inputs, &request, |done| {
                    done_layers.store(done, Ordering::Relaxed);
                    ctx.request_repaint();
                });
                if cancel.load(Ordering::Relaxed) || lane.cancelled() {
                    lane.discard_pending();
                    return Ok(None);
                }
                let path = session.source.with_file_name(format!("{stem}.moya.tif"));
                let from = if !layers.iter().any(|layer| layer.settings.visible) { target }
                    else if host_is_float { Depth::Float } else { Depth::Eight };
                let image = output.composite.as_ref().ok_or_else(|| anyhow::anyhow!("Missing rendered composite"))?;
                let export = bridge_image(&lane, image, from, target, depth, false, &icc);
                // Flush producing lane before `SendWriter`'s readback lane copies rows.
                lane.flush();
                batch.push(path.as_path().to_owned(), export)?;
                Ok(Some(bridge::ResultPayload::Composite(path)))
            }
            bridge::ReturnMode::Layers => {
                stream_layer_glows(&lane, &mut renderer, &inputs, &request, target, depth, &icc, |index, image| {
                    if cancel.load(Ordering::Relaxed) || lane.cancelled() {
                        anyhow::bail!("cancelled");
                    }
                    lane.flush();
                    done_layers.fetch_add(1, Ordering::Relaxed);
                    ctx.request_repaint();
                    batch.push(layer_path(index).as_path().to_owned(), image)
                })?;
                if cancel.load(Ordering::Relaxed) || lane.cancelled() {
                    lane.discard_pending();
                    return Ok(None);
                }
                let returned = layers.iter().enumerate().map(|(index, layer)| {
                    bridge::ResultLayer {
                        path: layer_path(index),
                        name: layer.settings.name.clone(),
                        blend: match layer.settings.blend {
                            LayerBlend::Auto if host_is_float => bridge::LayerBlend::LinearDodge,
                            LayerBlend::Auto | LayerBlend::Screen => bridge::LayerBlend::Screen,
                            LayerBlend::LinearDodge => bridge::LayerBlend::LinearDodge,
                            LayerBlend::Lighten => bridge::LayerBlend::Lighten,
                            LayerBlend::Normal => bridge::LayerBlend::Normal,
                        },
                        opacity: bridge::PercentOpacity::from_unit(layer.settings.opacity),
                        visible: layer.settings.visible,
                    }
                }).collect();
                Ok(Some(bridge::ResultPayload::Layers(returned)))
            }
        }
    })??;
    let Some(payload) = rendered else { return Ok(None); };
    let result = bridge::ResultMessage {
        id: session.id.clone(),
        depth: session.document.depth,
        payload,
        project_path: project_path.clone(),
    };
    let pending = batch.finish(project_path.into_path_buf(), project);
    Ok(Some((pending, result)))
}

fn bridge_image(gpu: &Gpu, image: &Image, from: Depth, to: Depth, depth: SampleDepth, opaque: bool, icc: &Option<Vec<u8>>) -> workers::ExportImage {
    let image = if from != to { gpu.convert_depth(image, from, to) } else { image.clone() };
    workers::ExportImage { image, depth, opaque, icc_profile: icc.clone() }
}

fn bridge_inputs<'a>(settings: &'a [moya_core::LayerSettings], layers: &'a [layers::Layer]) -> Vec<LayerInputs<'a>> {
    settings.iter().zip(layers).map(|(settings, layer)| LayerInputs {
        settings, mask: layer.mask.gpu_image(), mask_generation: layer.mask.generation(),
    }).collect()
}

/// Render every layer's HQ glow (hidden ones too) one at a time and hand each converted image to
/// `write(layer_index, image)`; the glow is released as soon as `write` returns, so at most one
/// full-size glow plus whatever `write` retains is alive. Stops at the first `write` error.
#[allow(clippy::too_many_arguments)]
fn stream_layer_glows(
    gpu: &Gpu, renderer: &mut moya_pipeline::Document, inputs: &[LayerInputs], request: &RenderRequest,
    target: Depth, depth: SampleDepth, icc: &Option<Vec<u8>>,
    mut write: impl FnMut(usize, workers::ExportImage) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let mut result = Ok(());
    renderer.render_layer_glows(inputs, request, |id, glow| {
        let index = inputs.iter().position(|input| input.settings.id == id).expect("rendered layer is an input");
        result = write(index, bridge_image(gpu, &glow, Depth::Eight, target, depth, true, icc));
        result.is_ok()
    });
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use moya_core::{LayerInput, LayerSettings};
    use moya_gpu::Chunking;
    use moya_pipeline::Document;
    use std::time::Duration;

    const SIZE: u32 = 128;

    fn settings(count: usize) -> Vec<LayerSettings> {
        (0..count).map(|i| {
            let mut s = LayerSettings { id: i as u64 + 1, name: format!("L{i}"), ..Default::default() };
            s.params.threshold = 0.3 + 0.04 * i as f32;
            s.params.unmult = false;
            (s.visible, s.input) = match i % 4 {
                0 => (true, LayerInput::Original),
                1 => (false, LayerInput::Below),
                2 => (true, LayerInput::Below),
                _ => (true, LayerInput::Original),
            };
            s
        }).collect()
    }

    fn source(gpu: &Gpu) -> Image {
        let pixels: Vec<f32> = (0..SIZE * SIZE).flat_map(|p| {
            let (x, y) = (p % SIZE, p / SIZE);
            let bright = if (x / 9 + y / 7) % 5 == 0 { 1.0 } else { 0.1 + 0.4 * (x as f32 / SIZE as f32) };
            [bright, bright * 0.8, 0.2 + 0.5 * (y as f32 / SIZE as f32), 1.0]
        }).collect();
        gpu.upload_rgba32f(SIZE, SIZE, &pixels)
    }

    fn test_inputs<'a>(settings: &'a [LayerSettings], masks: &'a [Option<Image>]) -> Vec<LayerInputs<'a>> {
        settings.iter().zip(masks).map(|(settings, mask)| LayerInputs { settings, mask: mask.as_ref(), mask_generation: 1 }).collect()
    }

    /// Returns (peak live bytes above the baseline, file contents per layer).
    fn send(gpu: &Arc<Gpu>, count: usize, streaming: bool, depth: SampleDepth) -> (u64, Vec<Vec<u8>>) {
        let target = match depth { SampleDepth::U8 => Depth::Eight, SampleDepth::U16 => Depth::Sixteen, SampleDepth::F32 => Depth::Float };
        let gray: Vec<u16> = (0..SIZE * SIZE).map(|p| (p * 7 % 65535) as u16).collect();
        let masks: Vec<Option<Image>> = (0..count).map(|i| (i % 2 == 0).then(|| gpu.upload_gray_u16(SIZE, SIZE, &gray))).collect();
        let mut document = Document::new(gpu.clone(), source(gpu), if depth == SampleDepth::F32 { Depth::Float } else { Depth::Eight });
        let mut settings = settings(count);
        let float = depth == SampleDepth::F32;
        let request = RenderRequest {
            mode: RenderMode::Hq, view: ViewFlags { xray: false, solo: false, host_is_float: float },
            selected: Some(1), solo_layer: None, want_composite: false, want_glow_composite: false,
            want_layer_glows: !streaming, want_xray: false,
        };
        let dir = tempfile::tempdir().unwrap();
        let path = |index: usize| dir.path().join(format!("layer-{index}.tif"));
        let icc = None;
        gpu.trim_idle(0);
        let baseline = gpu.memory_stats().live_bytes;
        gpu.reset_peak();
        if streaming {
            let layers = test_inputs(&settings, &masks);
            stream_layer_glows(gpu, &mut document, &layers, &request, target, depth, &icc,
                |index, image| image.save(gpu, &path(index))).unwrap();
        } else {
            // The previous implementation: collect visible glows, re-render the whole stack per hidden layer.
            let mut images = Vec::new();
            let output = document.render(&test_inputs(&settings, &masks), &request);
            for index in 0..count {
                let hidden;
                let glow = if settings[index].visible {
                    output.layer_glows.iter().find(|(id, _)| *id == settings[index].id).map(|(_, image)| image)
                } else {
                    settings[index].visible = true;
                    hidden = document.render(&test_inputs(&settings, &masks), &request);
                    settings[index].visible = false;
                    hidden.layer_glows.iter().find(|(id, _)| *id == settings[index].id).map(|(_, image)| image)
                }.unwrap();
                images.push((index, bridge_image(gpu, glow, Depth::Eight, target, depth, true, &icc)));
            }
            drop(output);
            for (index, image) in images { image.save(gpu, &path(index)).unwrap(); }
        }
        let peak = gpu.memory_stats().peak_live_bytes - baseline;
        (peak, (0..count).map(|i| std::fs::read(path(i)).unwrap()).collect())
    }

    #[test]
    fn layer_send_streams_with_constant_peak_and_identical_files() {
        let gpu = Arc::new(Gpu::new_blocking().expect("headless GPU"));
        for depth in [SampleDepth::U8, SampleDepth::F32] {
            let mut peaks = [0; 3];
            for (slot, count) in [(0, 2), (1, 8), (2, 16)] {
                let (peak, files) = send(&gpu, count, true, depth);
                if count <= 8 {
                    let (old_peak, old_files) = send(&gpu, count, false, depth);
                    assert!(old_files.iter().any(|f| f != &old_files[0]), "layers must differ");
                    assert_eq!(files, old_files, "{depth:?} {count} layers: files identical to the collect-all path");
                    eprintln!("{depth:?} {count} layers: streamed peak {peak} B, previous collect-all peak {old_peak} B");
                } else {
                    eprintln!("{depth:?} {count} layers: streamed peak {peak} B");
                }
                peaks[slot] = peak;
            }
            // Peak is a few full-size images regardless of layer count (one extra for a Below composite blend).
            let image = u64::from(SIZE * SIZE) * 16;
            assert!(peaks[1] <= peaks[0] + image + 4096 && peaks[2] <= peaks[1], "{depth:?}: peak grows with layers: {peaks:?}");
        }
    }

    #[test]
    fn detached_chunked_hq_matches_synchronous_render_and_preserves_ui_caches() {
        let gpu = Arc::new(Gpu::new_blocking().expect("headless GPU"));
        let gray: Vec<u16> = (0..SIZE * SIZE).map(|p| (p * 13 % 65535) as u16).collect();
        let masks: Vec<Option<Image>> = (0..4).map(|i| (i % 2 == 0).then(|| gpu.upload_mask_u16(SIZE, SIZE, &gray))).collect();
        let settings = settings(4);
        let mut ui_doc = Document::new(gpu.clone(), source(&gpu), Depth::Float);
        // Prime the UI Draft cache first; detaching HQ must NOT evict it.
        let draft_req = RenderRequest {
            mode: RenderMode::Draft,
            view: ViewFlags { xray: false, solo: false, host_is_float: true },
            selected: Some(1),
            solo_layer: None,
            want_composite: true,
            want_glow_composite: false,
            want_layer_glows: false,
            want_xray: false,
        };
        let _ = ui_doc.render(&test_inputs(&settings, &masks), &draft_req);
        assert!(ui_doc.layer_glow(1).is_some(), "UI Draft cache primed");

        let detached = ui_doc.detach_hq(&test_inputs(&settings, &masks));
        assert!(ui_doc.layer_glow(1).is_some(), "detaching HQ leaves UI Draft cache intact");

        let dir = tempfile::tempdir().unwrap();
        let bg_files: Vec<Vec<u8>> = std::thread::spawn({
            let gpu = gpu.clone();
            let dir = dir.path().to_owned();
            move || {
                let lane = Arc::new(gpu.lane());
                // Force small max_pixels (2048 px = 16 rows at 128w) so every dispatch exercises 16-row tiling.
                lane.set_chunking(Some(Chunking {
                    max_pixels: 2048,
                    target: Duration::from_millis(1),
                    duty: 1.0,
                    cancel: Arc::new(AtomicBool::new(false)),
                }));
                let (mut bg_doc, bg_layers) = detached.into_parts(lane.clone());
                let inputs: Vec<_> = bg_layers.iter().map(|l| LayerInputs {
                    settings: &l.settings,
                    mask: l.mask.as_ref(),
                    mask_generation: l.mask_generation,
                }).collect();
                let req = RenderRequest {
                    mode: RenderMode::Hq,
                    view: ViewFlags { xray: false, solo: false, host_is_float: true },
                    selected: Some(1),
                    solo_layer: None,
                    want_composite: false,
                    want_glow_composite: false,
                    want_layer_glows: false,
                    want_xray: false,
                };
                stream_layer_glows(&lane, &mut bg_doc, &inputs, &req, Depth::Float, SampleDepth::F32, &None, |i, img| {
                    lane.flush();
                    img.save(&lane, &dir.join(format!("bg-{i}.tif")))
                }).unwrap();
                lane.trim_idle(0);
                (0..4).map(|i| std::fs::read(dir.join(format!("bg-{i}.tif"))).unwrap()).collect()
            }
        }).join().unwrap();

        // Compare byte-for-byte against synchronous main-lane HQ stream_layer_glows.
        let mut sync_doc = Document::new(gpu.clone(), source(&gpu), Depth::Float);
        let req = RenderRequest {
            mode: RenderMode::Hq,
            view: ViewFlags { xray: false, solo: false, host_is_float: true },
            selected: Some(1),
            solo_layer: None,
            want_composite: false,
            want_glow_composite: false,
            want_layer_glows: false,
            want_xray: false,
        };
        stream_layer_glows(&gpu, &mut sync_doc, &test_inputs(&settings, &masks), &req, Depth::Float, SampleDepth::F32, &None, |i, img| {
            img.save(&gpu, &dir.path().join(format!("sync-{i}.tif")))
        }).unwrap();
        let sync_files: Vec<Vec<u8>> = (0..4).map(|i| std::fs::read(dir.path().join(format!("sync-{i}.tif"))).unwrap()).collect();
        assert_eq!(bg_files, sync_files, "chunked background HQ TIFFs must be byte-identical to synchronous HQ");
    }
}
