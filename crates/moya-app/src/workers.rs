//! Background decode and cancellable, typestate-owned bridge output.
use eframe::egui;
use moya_gpu::{Chunking, Depth, Gpu, Image};
use moya_io::{Picture, SampleDepth};
use parking_lot::{Condvar, Mutex};
use std::{
    path::{Path, PathBuf},
    sync::{atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering}, mpsc, Arc},
    time::Duration,
};

/// Unforgeable token minted by [`Loader::request`], preventing raw `u64` mixups with layer IDs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LoadTicket(u64);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LoadRequest {
    Image(PathBuf),
    Project {
        path: PathBuf,
        replacement_source: Option<PathBuf>,
    },
}

pub struct LoadedProject {
    pub project_path: PathBuf,
    pub source: moya_project::SourceRef,
    pub source_path: PathBuf,
    pub picture: Picture,
    pub stack: crate::layers::LayerStack,
}

pub enum LoadedPayload {
    Image { path: PathBuf, picture: Picture },
    Project(LoadedProject),
}

pub struct LoadedJob {
    pub ticket: LoadTicket,
    pub result: anyhow::Result<LoadedPayload>,
}

enum WorkerControl {
    Active { pending: Option<(LoadTicket, LoadRequest)> },
    Stopped,
}

struct DecodeState {
    generation: u64,
    control: WorkerControl,
}

impl Default for DecodeState {
    fn default() -> Self {
        Self { generation: 0, control: WorkerControl::Active { pending: None } }
    }
}

struct DecodeQueue {
    state: Mutex<DecodeState>,
    ready: Condvar,
}
impl DecodeQueue {
    fn current(&self, ticket: LoadTicket) -> bool {
        let state = self.state.lock();
        matches!(state.control, WorkerControl::Active { .. }) && state.generation == ticket.0
    }
}

pub struct Loader {
    queue: Arc<DecodeQueue>,
    results: mpsc::Receiver<LoadedJob>,
}
impl Loader {
    pub fn new(ctx: egui::Context) -> Self {
        Self::with_decoder(ctx, |req| match req {
            LoadRequest::Image(path) => {
                let picture = moya_io::load(&path)?;
                Ok(LoadedPayload::Image { path, picture })
            }
            LoadRequest::Project { path, replacement_source } => {
                let loaded = crate::projects::decode_project_job(&path, replacement_source.as_deref())?;
                Ok(LoadedPayload::Project(loaded))
            }
        })
    }
    fn with_decoder<F>(ctx: egui::Context, decode: F) -> Self
    where F: FnMut(LoadRequest) -> anyhow::Result<LoadedPayload> + Send + 'static {
        let queue = Arc::new(DecodeQueue {
            state: Mutex::new(DecodeState::default()), ready: Condvar::new(),
        });
        let (tx, results) = mpsc::channel();
        let worker = queue.clone();
        std::thread::spawn(move || decode_loop(&worker, decode, |result| {
            let _ = tx.send(result);
            ctx.request_repaint();
        }));
        Self { queue, results }
    }
    pub fn request(&self, req: LoadRequest) -> LoadTicket {
        let mut state = self.queue.state.lock();
        state.generation = state.generation.wrapping_add(1);
        let ticket = LoadTicket(state.generation);
        if let WorkerControl::Active { pending } = &mut state.control {
            *pending = Some((ticket, req));
        }
        self.queue.ready.notify_one();
        ticket
    }
    pub fn invalidate(&self) {
        let mut state = self.queue.state.lock();
        state.generation = state.generation.wrapping_add(1);
        if let WorkerControl::Active { pending } = &mut state.control {
            *pending = None;
        }
    }
    pub fn poll(&self) -> Option<LoadedJob> {
        while let Ok(job) = self.results.try_recv() {
            if self.queue.current(job.ticket) { return Some(job); }
        }
        None
    }
}
impl Drop for Loader {
    fn drop(&mut self) {
        let mut state = self.queue.state.lock();
        state.control = WorkerControl::Stopped;
        self.queue.ready.notify_one();
        // Detach: an active codec finishes on its worker, never on the UI thread.
    }
}
fn decode_loop<F, S>(queue: &DecodeQueue, mut decode: F, mut send: S)
where F: FnMut(LoadRequest) -> anyhow::Result<LoadedPayload>, S: FnMut(LoadedJob) {
    loop {
        let job = {
            let mut state = queue.state.lock();
            loop {
                match &mut state.control {
                    WorkerControl::Stopped => return,
                    WorkerControl::Active { pending: Some(_) } => {
                        let WorkerControl::Active { pending } = &mut state.control else { unreachable!() };
                        break pending.take().unwrap();
                    }
                    WorkerControl::Active { pending: None } => queue.ready.wait(&mut state),
                }
            }
        };
        if let Some(result) = decode_job(queue, job, &mut decode) { send(result); }
    }
}
fn decode_job<F>(queue: &DecodeQueue, (ticket, req): (LoadTicket, LoadRequest), decode: &mut F) -> Option<LoadedJob>
where F: FnMut(LoadRequest) -> anyhow::Result<LoadedPayload> {
    if !queue.current(ticket) { return None; }
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| decode(req)))
        .unwrap_or_else(|_| Err(anyhow::anyhow!("image decoder panicked")));
    queue.current(ticket).then_some(LoadedJob { ticket, result })
}

/// GPU-backed export; only the encoder's current band is downloaded to the CPU.
pub struct ExportImage {
    pub image: Image,
    pub depth: SampleDepth,
    pub icc_profile: Option<Vec<u8>>,
    pub opaque: bool,
}
impl ExportImage {
    pub fn save(&self, gpu: &Gpu, path: &Path) -> anyhow::Result<()> {
        self.save_cancellable(gpu, path, None)
    }

    pub fn save_cancellable(
        &self,
        gpu: &Gpu,
        path: &Path,
        cancel: Option<&AtomicBool>,
    ) -> anyhow::Result<()> {
        moya_io::save_streaming(
            path, self.image.width(), self.image.height(), self.depth,
            self.icc_profile.as_deref(),
            |y0, rows, rgba| {
                if let Some(flag) = cancel {
                    anyhow::ensure!(!flag.load(Ordering::Relaxed), "export cancelled");
                }
                gpu.download_row_range(&self.image, y0, rows, rgba)?;
                if self.opaque {
                    for pixel in rgba.chunks_exact_mut(4) {
                        pixel[0] *= pixel[3];
                        pixel[1] *= pixel[3];
                        pixel[2] *= pixel[3];
                        pixel[3] = 1.0;
                    }
                }
                Ok(())
            },
        )
    }
}

/// Chunking parameters for user-initiated HQ Export and Photoshop Send: ~4 ms row-tiled GPU
/// batches keep 120 Hz UI frames and Cancel clicks responsive while using 85% GPU duty.
const HQ_MAX_PIXELS: u64 = 16_000_000;
const HQ_CHUNK_TARGET: Duration = Duration::from_millis(4);
const HQ_DUTY: f32 = 0.85;

pub struct ExportJobSpec {
    pub detached: moya_pipeline::DetachedHq,
    pub selected_id: u64,
    pub total_layers: usize,
    pub glow_only: bool,
    pub host_is_float: bool,
    pub depth: SampleDepth,
    pub icc_profile: Option<Vec<u8>>,
    pub path: PathBuf,
}

pub enum ExportOutcome {
    Saved(PathBuf),
    Cancelled,
    Failed(anyhow::Error),
}

/// Cancellable background HQ render + streaming file encoder for Export.
/// Dropping or calling [`Self::cancel`] aborts at the next ~4 ms GPU tile or 64-row file strip.
pub struct InFlightExport {
    cancel: Arc<AtomicBool>,
    done_layers: Arc<AtomicUsize>,
    total_layers: usize,
    file_name: String,
    rx: mpsc::Receiver<ExportOutcome>,
}

impl InFlightExport {
    pub fn spawn(ctx: egui::Context, gpu: Arc<Gpu>, spec: ExportJobSpec) -> Self {
        let cancel = Arc::new(AtomicBool::new(false));
        let done_layers = Arc::new(AtomicUsize::new(0));
        let total_layers = spec.total_layers;
        let file_name = spec.path.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let (tx, rx) = mpsc::channel();
        let worker_cancel = cancel.clone();
        let worker_done = done_layers.clone();
        std::thread::Builder::new().name("moya-export".into()).spawn(move || {
            let lane = Arc::new(gpu.lane());
            lane.set_chunking(Some(Chunking {
                max_pixels: HQ_MAX_PIXELS,
                target: HQ_CHUNK_TARGET,
                duty: HQ_DUTY,
                cancel: worker_cancel.clone(),
            }));
            let outcome = run_export_job(&ctx, &lane, &worker_cancel, &worker_done, spec);
            if lane.cancelled() { lane.discard_pending(); }
            lane.set_chunking(None);
            lane.trim_idle(0);
            let _ = tx.send(outcome);
            ctx.request_repaint();
        }).expect("spawn export worker");
        Self { cancel, done_layers, total_layers, file_name, rx }
    }

    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    pub fn status_label(&self) -> String {
        let done = self.done_layers.load(Ordering::Relaxed);
        if self.total_layers == 0 || done < self.total_layers {
            if self.total_layers > 1 {
                format!("Rendering HQ ({}/{})…", done.min(self.total_layers), self.total_layers)
            } else {
                "Rendering HQ…".into()
            }
        } else {
            format!("Saving {}…", self.file_name)
        }
    }

    pub fn poll(&self) -> Option<ExportOutcome> {
        match self.rx.try_recv() {
            Ok(outcome) => Some(outcome),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => Some(ExportOutcome::Failed(anyhow::anyhow!("export worker stopped"))),
        }
    }
}

impl Drop for InFlightExport {
    fn drop(&mut self) {
        self.cancel();
    }
}

fn run_export_job(
    ctx: &egui::Context,
    lane: &Arc<Gpu>,
    cancel: &AtomicBool,
    done_layers: &AtomicUsize,
    spec: ExportJobSpec,
) -> ExportOutcome {
    let rendered = lane.capture_errors(|| -> Option<ExportImage> {
        let (mut doc, layers) = spec.detached.into_parts(lane.clone());
        let inputs: Vec<_> = layers.iter().map(|layer| moya_pipeline::LayerInputs {
            settings: &layer.settings,
            mask: layer.mask.as_ref(),
            mask_generation: layer.mask_generation,
        }).collect();
        let flags = moya_pipeline::ViewFlags {
            xray: false,
            solo: false,
            host_is_float: spec.host_is_float,
        };
        let output = doc.render_with_progress(
            &inputs,
            &moya_pipeline::RenderRequest {
                mode: moya_core::RenderMode::Hq,
                view: flags,
                selected: Some(spec.selected_id),
                solo_layer: None,
                want_layer_glows: false,
                want_xray: false,
                want_composite: !spec.glow_only,
                want_glow_composite: spec.glow_only,
            },
            |done| {
                done_layers.store(done, Ordering::Relaxed);
                ctx.request_repaint();
            },
        );
        if cancel.load(Ordering::Relaxed) || lane.cancelled() {
            lane.discard_pending();
            return None;
        }
        let image = if spec.glow_only { output.glow_composite } else { output.composite }?;
        let from = if !spec.glow_only && flags.host_is_float { Depth::Float } else { Depth::Eight };
        let to = crate::sample_to_gpu_depth(spec.depth);
        let image = if from != to { lane.convert_depth(&image, from, to) } else { image };
        if cancel.load(Ordering::Relaxed) || lane.cancelled() {
            lane.discard_pending();
            return None;
        }
        Some(ExportImage {
            image,
            depth: spec.depth,
            opaque: false,
            icc_profile: spec.icc_profile,
        })
    });
    let export_image = match rendered {
        Ok(Some(img)) => img,
        Ok(None) => return ExportOutcome::Cancelled,
        Err(err) => return ExportOutcome::Failed(err),
    };
    done_layers.store(spec.total_layers.max(1), Ordering::Relaxed);
    ctx.request_repaint();
    lane.set_chunking(None);
    match export_image.save_cancellable(lane, &spec.path, Some(cancel)) {
        Ok(()) => ExportOutcome::Saved(spec.path),
        Err(_) if cancel.load(Ordering::Relaxed) => ExportOutcome::Cancelled,
        Err(err) => ExportOutcome::Failed(err),
    }
}

pub enum BridgeSendOutcome {
    Ready(PendingBatch, crate::bridge::ResultMessage),
    Cancelled,
    Failed(anyhow::Error),
}

/// Cancellable off-thread HQ render + streaming writer producer for Photoshop Send.
pub struct InFlightBridgeSend {
    cancel: Arc<AtomicBool>,
    done_layers: Arc<AtomicUsize>,
    total_layers: usize,
    rx: mpsc::Receiver<BridgeSendOutcome>,
}

impl InFlightBridgeSend {
    pub fn spawn<F>(ctx: egui::Context, gpu: Arc<Gpu>, total_layers: usize, work: F) -> Self
    where
        F: FnOnce(Arc<Gpu>, Arc<Gpu>, &AtomicBool, &AtomicUsize, &egui::Context) -> anyhow::Result<Option<(PendingBatch, crate::bridge::ResultMessage)>>
            + Send
            + 'static,
    {
        let cancel = Arc::new(AtomicBool::new(false));
        let done_layers = Arc::new(AtomicUsize::new(0));
        let (tx, rx) = mpsc::channel();
        let worker_cancel = cancel.clone();
        let worker_done = done_layers.clone();
        std::thread::Builder::new().name("moya-bridge-send".into()).spawn(move || {
            let lane = Arc::new(gpu.lane());
            let readback_lane = Arc::new(gpu.lane());
            lane.set_chunking(Some(Chunking {
                max_pixels: HQ_MAX_PIXELS,
                target: HQ_CHUNK_TARGET,
                duty: HQ_DUTY,
                cancel: worker_cancel.clone(),
            }));
            let result = work(lane.clone(), readback_lane, &worker_cancel, &worker_done, &ctx);
            if lane.cancelled() { lane.discard_pending(); }
            lane.set_chunking(None);
            lane.trim_idle(0);
            let outcome = match result {
                Ok(Some((batch, msg))) if !worker_cancel.load(Ordering::Relaxed) => BridgeSendOutcome::Ready(batch, msg),
                Ok(_) => BridgeSendOutcome::Cancelled,
                Err(_) if worker_cancel.load(Ordering::Relaxed) => BridgeSendOutcome::Cancelled,
                Err(err) => BridgeSendOutcome::Failed(err),
            };
            let _ = tx.send(outcome);
            ctx.request_repaint();
        }).expect("spawn bridge send worker");
        Self { cancel, done_layers, total_layers, rx }
    }

    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    pub fn status_label(&self) -> String {
        let done = self.done_layers.load(Ordering::Relaxed);
        if self.total_layers > 1 {
            format!("Rendering HQ for Photoshop ({}/{})…", done.min(self.total_layers), self.total_layers)
        } else {
            "Rendering HQ for Photoshop…".into()
        }
    }

    pub fn poll(&self) -> Option<BridgeSendOutcome> {
        match self.rx.try_recv() {
            Ok(outcome) => Some(outcome),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => Some(BridgeSendOutcome::Failed(anyhow::anyhow!("Photoshop send worker stopped"))),
        }
    }
}

impl Drop for InFlightBridgeSend {
    fn drop(&mut self) {
        self.cancel();
    }
}

/// RAII handle to a published output file: removes the file on drop unless `disarm` transfers it.
struct OwnedFile(PathBuf);
impl OwnedFile {
    fn disarm(self) { std::mem::forget(self); }
}
impl Drop for OwnedFile {
    fn drop(&mut self) { let _ = std::fs::remove_file(&self.0); }
}

/// Mutually exclusive lifecycle of a worker output file (cannot be both `Cancelled` and `Published`).
#[derive(Default)]
enum OutputLifecycle {
    #[default]
    Writing,
    Published(OwnedFile),
    TransferredToHost,
    Cancelled,
}
impl OutputLifecycle {
    fn is_cancelled(&self) -> bool {
        matches!(self, Self::Cancelled)
    }
    fn cancel(&mut self) {
        if !matches!(self, Self::TransferredToHost) {
            // Dropping `Published(OwnedFile)` during replacement deletes the owned output file.
            *self = Self::Cancelled;
        }
    }
    fn transfer_to_host(&mut self) {
        if matches!(self, Self::Published(_)) {
            let Self::Published(file) = std::mem::replace(self, Self::TransferredToHost) else {
                unreachable!()
            };
            file.disarm();
        }
    }
}

struct Staging(PathBuf);
impl Drop for Staging {
    fn drop(&mut self) { let _ = std::fs::remove_file(&self.0); }
}

enum WriterRx {
    Running(mpsc::Receiver<anyhow::Result<()>>),
    Finished,
}

/// Keep this handle until Photoshop accepts the result. Dropping it cancels and
/// removes only this worker's output, including a result already in the channel.
pub struct SendWriter {
    state: Arc<Mutex<OutputLifecycle>>,
    rx: WriterRx,
}
impl SendWriter {
    pub fn new(ctx: egui::Context, gpu: Arc<Gpu>, path: PathBuf, image: ExportImage) -> Self {
        Self::with_writer(ctx, path, move |staging| image.save(&gpu, staging))
    }
    fn with_writer<F>(ctx: egui::Context, path: PathBuf, write: F) -> Self
    where F: FnOnce(&Path) -> anyhow::Result<()> + Send + 'static {
        let state = Arc::new(Mutex::new(OutputLifecycle::Writing));
        let worker = state.clone();
        let (tx, results) = mpsc::channel();
        std::thread::spawn(move || {
            let result = write_output(&worker, &path, write);
            let _ = tx.send(result);
            ctx.request_repaint();
        });
        Self { state, rx: WriterRx::Running(results) }
    }
    pub fn poll(&mut self) -> Option<anyhow::Result<()>> {
        let WriterRx::Running(rx) = &self.rx else { return None; };
        match rx.try_recv() {
            Ok(result) => {
                self.rx = WriterRx::Finished;
                Some(result)
            }
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => {
                self.rx = WriterRx::Finished;
                Some(Err(anyhow::anyhow!("output writer stopped")))
            }
        }
    }
    /// Block until the writer finishes (its image is released by then). `None` if already reported.
    fn wait(&mut self) -> Option<anyhow::Result<()>> {
        let WriterRx::Running(_) = &self.rx else { return None; };
        let WriterRx::Running(rx) = std::mem::replace(&mut self.rx, WriterRx::Finished) else {
            unreachable!()
        };
        Some(rx.recv().unwrap_or_else(|_| Err(anyhow::anyhow!("output writer stopped"))))
    }
    pub fn cancel(&self) {
        self.state.lock().cancel();
    }
    /// Transfer ownership to the host only after it has accepted the output.
    fn keep_output(&self) { self.state.lock().transfer_to_host(); }
}
impl Drop for SendWriter {
    fn drop(&mut self) { self.cancel(); }
}

/// Phase 1 of bridge output: accepts layer/composite TIFFs and transitions to [`PendingBatch`]
/// only when [`Self::finish`] appends the `.moya` project writer. Cannot be polled or kept early.
pub struct SendBatchBuilder {
    ctx: egui::Context,
    gpu: Arc<Gpu>,
    writers: Vec<SendWriter>,
    remaining: usize,
}
impl SendBatchBuilder {
    pub fn new(ctx: egui::Context, gpu: Arc<Gpu>) -> Self {
        Self { ctx, gpu, writers: Vec::new(), remaining: 0 }
    }
    /// Wait for the previous writer, then start writing `image`; an earlier writer's failure is returned.
    pub fn push(&mut self, path: PathBuf, image: ExportImage) -> anyhow::Result<()> {
        if let Some(result) = self.writers.last_mut().and_then(SendWriter::wait) {
            result?;
            self.remaining -= 1;
        }
        self.writers.push(SendWriter::new(self.ctx.clone(), self.gpu.clone(), path, image));
        self.remaining += 1;
        Ok(())
    }
    /// Start the project writer and seal the batch into [`PendingBatch`].
    pub fn finish(mut self, project_path: PathBuf, project: moya_project::Project) -> PendingBatch {
        self.writers.push(SendWriter::with_writer(self.ctx.clone(), project_path, move |staging| {
            moya_project::save(staging, &project)
        }));
        self.remaining += 1;
        PendingBatch { writers: self.writers, remaining: self.remaining }
    }
}

/// Phase 2 of bridge output: writers are running in flight. Consuming [`Self::poll`] transitions
/// to [`PublishedBatch`] on completion or cleans up all writers on failure.
pub struct PendingBatch {
    writers: Vec<SendWriter>,
    remaining: usize,
}

pub enum BatchPoll {
    Pending(PendingBatch),
    Ready(PublishedBatch),
    Failed(anyhow::Error),
}

impl PendingBatch {
    pub fn poll(mut self) -> BatchPoll {
        for writer in &mut self.writers {
            if let Some(result) = writer.poll() {
                if let Err(error) = result {
                    for w in &self.writers { w.cancel(); }
                    return BatchPoll::Failed(error);
                }
                self.remaining -= 1;
            }
        }
        if self.remaining == 0 {
            BatchPoll::Ready(PublishedBatch { writers: self.writers })
        } else {
            BatchPoll::Pending(self)
        }
    }
}

/// Phase 3 of bridge output: every TIFF and `.moya` file is published on disk. Dropping cleans
/// them up unless [`Self::keep_output`] consumes the batch after Photoshop confirms placement.
pub struct PublishedBatch {
    writers: Vec<SendWriter>,
}
impl PublishedBatch {
    pub fn keep_output(self) {
        for writer in &self.writers { writer.keep_output(); }
    }
}

fn write_output<F>(state: &Mutex<OutputLifecycle>, path: &Path, write: F) -> anyhow::Result<()>
where F: FnOnce(&Path) -> anyhow::Result<()> {
    anyhow::ensure!(!state.lock().is_cancelled(), "output cancelled");
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let staging = loop {
        let serial = NEXT.fetch_add(1, Ordering::Relaxed);
        let name = format!(".moya-{}-{serial}.{}", std::process::id(), path.extension().unwrap_or_default().to_string_lossy());
        let candidate = path.with_file_name(name);
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&candidate) {
            Ok(_) => break Staging(candidate),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.into()),
        }
    };
    anyhow::ensure!(!state.lock().is_cancelled(), "output cancelled");
    write(&staging.0)?;
    let mut state = state.lock();
    anyhow::ensure!(!state.is_cancelled(), "output cancelled");
    // Exclusive publication: never overwrite or later delete a pre-existing file.
    std::fs::hard_link(&staging.0, path)?;
    *state = OutputLifecycle::Published(OwnedFile(path.to_owned()));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn queue() -> DecodeQueue {
        DecodeQueue { state: Mutex::new(DecodeState { generation: 2, ..Default::default() }), ready: Condvar::new() }
    }
    #[test]
    fn stale_before_and_after_decode() {
        let queue = queue();
        assert!(decode_job(&queue, (LoadTicket(1), LoadRequest::Image("old".into())), &mut |_| panic!("stale job decoded")).is_none());
        let mut calls = 0;
        let result = decode_job(&queue, (LoadTicket(2), LoadRequest::Image("active".into())), &mut |_| {
            calls += 1;
            queue.state.lock().generation = 3;
            Err(anyhow::anyhow!("obsolete"))
        });
        assert!(result.is_none());
        assert_eq!(calls, 1);
    }
    #[test]
    fn loader_decodes_only_first_and_newest_pending_serially() {
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let active = Arc::new(AtomicU64::new(0));
        let maximum = Arc::new(AtomicU64::new(0));
        let worker_calls = calls.clone();
        let worker_active = active.clone();
        let worker_maximum = maximum.clone();
        let loader = Loader::with_decoder(egui::Context::default(), move |req| {
            let LoadRequest::Image(path) = req else { unreachable!() };
            let in_flight = worker_active.fetch_add(1, Ordering::SeqCst) + 1;
            worker_maximum.fetch_max(in_flight, Ordering::SeqCst);
            worker_calls.lock().push(path.clone());
            started_tx.send(path).unwrap();
            release_rx.recv().unwrap();
            worker_active.fetch_sub(1, Ordering::SeqCst);
            Err(anyhow::anyhow!("injected decode result"))
        });
        let timeout = std::time::Duration::from_secs(5);
        loader.request(LoadRequest::Image("first".into()));
        assert_eq!(started_rx.recv_timeout(timeout).unwrap(), PathBuf::from("first"));
        loader.request(LoadRequest::Image("second".into()));
        let newest = loader.request(LoadRequest::Image("third".into()));
        release_tx.send(()).unwrap();
        assert_eq!(started_rx.recv_timeout(timeout).unwrap(), PathBuf::from("third"));
        release_tx.send(()).unwrap();
        let LoadedJob { ticket, result } = loader.results.recv_timeout(timeout).unwrap();
        assert_eq!(ticket, newest);
        assert!(result.is_err());
        assert!(loader.poll().is_none());
        assert_eq!(*calls.lock(), vec![PathBuf::from("first"), PathBuf::from("third")]);
        assert_eq!(maximum.load(Ordering::SeqCst), 1);
        assert_eq!(active.load(Ordering::SeqCst), 0);
    }
    fn test_path() -> PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        std::env::temp_dir().join(format!("moya-writer-test-{}-{}.tif", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)))
    }
    #[test]
    fn streaming_export_matches_legacy_pixels_and_icc() {
        let gpu = Gpu::new_blocking().expect("GPU is mandatory for numerical tests");
        let pixels = [
            -0.25, 0.5, 2.0, 0.25, 0.75, 0.125, 0.5, 0.0,
            0.5, 0.25, 0.75, 1.0, 2.0, -1.0, 0.5, 0.5,
            0.125, 0.875, 0.25, 0.75, 0.0, 1.0, 0.5, 1.0,
        ];
        let image = gpu.upload_rgba32f(3, 2, &pixels);
        let icc = Some(b"test opaque ICC profile payload".to_vec());
        for depth in [SampleDepth::U8, SampleDepth::U16, SampleDepth::F32] {
            for opaque in [false, true] {
                let streamed = test_path();
                let legacy = test_path();
                let export = ExportImage { image: image.clone(), depth, opaque, icc_profile: icc.clone() };
                export.save(&gpu, &streamed).unwrap();
                let mut rgba = gpu.download_rgba32f(&image);
                if opaque {
                    for pixel in rgba.chunks_exact_mut(4) {
                        pixel[0] *= pixel[3];
                        pixel[1] *= pixel[3];
                        pixel[2] *= pixel[3];
                        pixel[3] = 1.0;
                    }
                }
                let picture = Picture { width: 3, height: 2, depth, rgba, icc_profile: icc.clone() };
                moya_io::save(&legacy, &picture, depth).unwrap();
                assert_eq!(std::fs::read(&streamed).unwrap(), std::fs::read(&legacy).unwrap(), "{depth:?}, opaque={opaque}");
                let actual = moya_io::load(&streamed).unwrap();
                let expected = moya_io::load(&legacy).unwrap();
                assert_eq!((actual.width, actual.height, actual.depth), (3, 2, depth));
                assert_eq!(actual.icc_profile, icc);
                assert_eq!(actual.rgba, expected.rgba, "{depth:?}, opaque={opaque}");
                std::fs::remove_file(streamed).unwrap();
                std::fs::remove_file(legacy).unwrap();
            }
        }
    }
    #[test]
    fn cancelled_before_and_during_write_cleans_only_owned_files() {
        let path = test_path();
        std::fs::write(&path, b"user file").unwrap();
        let state = Mutex::new(OutputLifecycle::Cancelled);
        assert!(write_output(&state, &path, |_| panic!("cancelled write ran")).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"user file");
        *state.lock() = OutputLifecycle::Writing;
        let mut staging_path = None;
        assert!(write_output(&state, &path, |staging| {
            staging_path = Some(staging.to_owned());
            std::fs::write(staging, b"partial")?;
            state.lock().cancel();
            Ok(())
        }).is_err());
        assert!(!staging_path.unwrap().exists());
        assert_eq!(std::fs::read(&path).unwrap(), b"user file");
        std::fs::remove_file(path).unwrap();
    }
    #[test]
    fn cancellation_after_result_sent_removes_output() {
        let path = test_path();
        let state = Arc::new(Mutex::new(OutputLifecycle::Writing));
        let (tx, results) = mpsc::channel();
        tx.send(write_output(&state, &path, |staging| {
            std::fs::write(staging, b"finished")?;
            Ok(())
        })).unwrap();
        let mut writer = SendWriter { state, rx: WriterRx::Running(results) };
        assert!(path.exists());
        writer.cancel();
        assert!(!path.exists());
        assert!(writer.poll().unwrap().is_ok());
        assert!(writer.poll().is_none());
    }
    #[test]
    fn publication_failure_preserves_existing_file() {
        let path = test_path();
        std::fs::write(&path, b"user file").unwrap();
        let state = Mutex::new(OutputLifecycle::Writing);
        assert!(write_output(&state, &path, |staging| {
            std::fs::write(staging, b"new")?;
            Ok(())
        }).is_err());
        drop(state);
        assert_eq!(std::fs::read(&path).unwrap(), b"user file");
        std::fs::remove_file(path).unwrap();
    }
    #[test]
    fn batch_cancellation_cleans_finished_outputs_and_active_writer() {
        let finished = test_path();
        let project = test_path().with_extension("moya");
        let active = test_path();
        let mut writers = Vec::new();
        for path in [&finished, &project] {
            let state = Arc::new(Mutex::new(OutputLifecycle::Writing));
            let (tx, results) = mpsc::channel();
            tx.send(write_output(&state, path, |staging| {
                std::fs::write(staging, b"finished")?;
                Ok(())
            })).unwrap();
            writers.push(SendWriter { state, rx: WriterRx::Running(results) });
        }
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let state = Arc::new(Mutex::new(OutputLifecycle::Writing));
        let worker = state.clone();
        let output = active.clone();
        let (tx, results) = mpsc::channel();
        std::thread::spawn(move || {
            let result = write_output(&worker, &output, |staging| {
                std::fs::write(staging, b"in flight")?;
                started_tx.send(staging.to_owned()).unwrap();
                release_rx.recv().unwrap();
                Ok(())
            });
            let _ = tx.send(result);
            done_tx.send(()).unwrap();
        });
        writers.push(SendWriter { state, rx: WriterRx::Running(results) });
        let batch = PendingBatch { remaining: writers.len(), writers };
        let timeout = std::time::Duration::from_secs(5);
        let staging = started_rx.recv_timeout(timeout).unwrap();
        let BatchPoll::Pending(batch) = batch.poll() else { panic!("expected pending batch"); };
        // Dropping `PendingBatch` cancels all finished and in-flight writers.
        drop(batch);
        assert!(!finished.exists());
        assert!(!project.exists());
        release_tx.send(()).unwrap();
        done_rx.recv_timeout(timeout).unwrap();
        assert!(!active.exists());
        assert!(!staging.exists());
    }
}
