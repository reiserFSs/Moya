use std::{path::{Path, PathBuf}, sync::{Arc, mpsc}};
use anyhow::{Context, Result};
use eframe::egui;
use moya_core::LayerSettings;
use moya_io::Picture;
use moya_project::{Project, ProjectLayer, SourceRef};
use crate::{App, bridge, layers, workers};

/// Encodes where the project's source pixels live on disk or in memory.
/// `EmbeddedOnly` has no `embed: bool` toggle, making it impossible to un-embed an archive-only source.
#[derive(Clone, PartialEq, Eq)]
enum SourceOrigin {
    OpenDocument { embed: bool },
    ExternalPath { path: PathBuf, embed: bool },
    EmbeddedOnly { file_name: String, bytes: Arc<[u8]> },
}

impl Default for SourceOrigin {
    fn default() -> Self {
        Self::OpenDocument { embed: false }
    }
}

impl SourceOrigin {
    fn from_source_ref(source: SourceRef) -> Self {
        match source {
            SourceRef::Path(path) => Self::ExternalPath { path, embed: false },
            SourceRef::Embedded { file_name, bytes } => Self::EmbeddedOnly {
                file_name,
                bytes: Arc::from(bytes),
            },
        }
    }

    fn effective_embed(&self) -> bool {
        match self {
            Self::OpenDocument { embed } | Self::ExternalPath { embed, .. } => *embed,
            Self::EmbeddedOnly { .. } => true,
        }
    }
}

/// Detached source descriptor resolved on the background project-save worker thread
/// so `std::fs::read` on embedded external images never stalls the UI thread.
enum SaveSourceSpec {
    Embedded { file_name: String, bytes: Arc<[u8]> },
    DiskPath { path: PathBuf, embed: bool },
}

impl SaveSourceSpec {
    fn resolve(self) -> Result<SourceRef> {
        match self {
            Self::Embedded { file_name, bytes } => Ok(SourceRef::Embedded {
                file_name,
                bytes: bytes.to_vec(),
            }),
            Self::DiskPath { path, embed } => {
                let path = std::path::absolute(path)?;
                if embed {
                    Ok(SourceRef::Embedded {
                        file_name: path.file_name().context("Source has no filename")?.to_string_lossy().into_owned(),
                        bytes: std::fs::read(&path).with_context(|| format!("reading source {}", path.display()))?,
                    })
                } else {
                    Ok(SourceRef::Path(path))
                }
            }
        }
    }
}

struct InFlightProjectSave {
    path: PathBuf,
    saved_layers: Vec<(LayerSettings, (u32, u32, bool, u64))>,
    saved_embed: bool,
    rx: mpsc::Receiver<Result<()>>,
}

/// Window/document close and unsaved-prompt lifecycle, including asynchronous save-before-close/open.
#[derive(Default)]
enum LifecycleState {
    #[default]
    Editing,
    PromptingUnsaved(Pending),
    SavingBeforePending(Pending),
    ConfirmedClose,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum UnsavedDecision {
    Save,
    Discard,
    Cancel,
}

#[derive(Default)]
pub struct State {
    path: Option<PathBuf>,
    origin: SourceOrigin,
    saved_embed: bool,
    saved: Vec<(LayerSettings, (u32, u32, bool, u64))>,
    saving: Option<InFlightProjectSave>,
    lifecycle: LifecycleState,
}

impl State {
    pub(crate) fn is_saving(&self) -> bool {
        self.saving.is_some()
    }
}

/// Actions that replace the current document and therefore need the unsaved-changes check.
pub(crate) enum Pending { Open(PathBuf), Edit(bridge::Edit), Close }

pub fn is_project(path: &Path) -> bool {
    path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("moya"))
}

/// Hide exactly one project extension, but retain source-image extensions and dirty state.
fn title_for_path(path: Option<&Path>, dirty: bool) -> String {
    let name = path.and_then(|path| if is_project(path) { path.file_stem() } else { path.file_name() });
    match name {
        Some(name) => format!("{}{} — Moya", name.to_string_lossy(), if dirty { " *" } else { "" }),
        None => "Moya".into(),
    }
}

/// Decode embedded originals directly from memory (`moya_io::load_bytes`) with zero `/tmp` disk I/O.
fn load_source(source: &SourceRef) -> Result<(PathBuf, Picture)> {
    match source {
        SourceRef::Path(path) => Ok((path.clone(), moya_io::load(path)?)),
        SourceRef::Embedded { file_name, bytes } => {
            Ok((PathBuf::from(file_name), moya_io::load_bytes(file_name, bytes)?))
        }
    }
}

/// Loads a project and its source image; when `replacement` is given (Photoshop re-edit),
/// decompresses the project archive (including PNG masks) concurrently with decoding the source.
fn load_project_and_source(path: &Path, replacement: Option<&Path>) -> Result<(Project, PathBuf, Picture)> {
    if let Some(source) = replacement {
        let archive = std::fs::read(path)?;
        let source_path = std::path::absolute(source)?;
        let (project, picture) = std::thread::scope(|scope| {
            let decode_project = scope.spawn(|| moya_project::from_bytes(&archive));
            let picture = moya_io::load(&source_path);
            (decode_project.join().expect("project decoder panicked"), picture)
        });
        let mut project = project?;
        project.source = SourceRef::Path(source_path.clone());
        Ok((project, source_path, picture?))
    } else {
        let project = moya_project::load(path)?;
        let (source_path, picture) = load_source(&project.source)?;
        Ok((project, source_path, picture))
    }
}

/// Full background decode of a `.moya` archive, its source image, and all resampled 16-bit masks.
pub(crate) fn decode_project_job(path: &Path, replacement: Option<&Path>) -> Result<workers::LoadedProject> {
    let (project, source_path, picture) = load_project_and_source(path, replacement)?;
    let stack = layers::LayerStack::from_project(&project, picture.width, picture.height)?;
    Ok(workers::LoadedProject {
        project_path: path.to_owned(),
        source: project.source,
        source_path,
        picture,
        stack,
    })
}

impl App {
    fn mark_project_saved(&mut self) {
        self.project.saved = self.layers.iter()
            .map(|layer| (layer.settings.clone(), layer.mask.fingerprint())).collect();
        self.project.saved_embed = self.project.origin.effective_embed();
    }

    /// Called only after a new image has been installed, not on ordinary edits.
    pub(crate) fn reset_project(&mut self) {
        self.project = State::default();
        self.mark_project_saved();
    }

    pub(crate) fn project_is_dirty(&self) -> bool {
        self.doc.is_some() && (self.project.origin.effective_embed() != self.project.saved_embed
            || self.project.saved.len() != self.layers.len()
            || self.layers.iter().zip(&self.project.saved).any(|(layer, (settings, mask))|
                &layer.settings != settings || layer.mask.fingerprint() != *mask))
    }

    fn current_display_path(&self) -> Option<&Path> {
        self.project.path.as_deref().or_else(|| self.doc.as_ref().map(|d| d.path.as_path()))
    }

    pub(crate) fn project_title(&self) -> String {
        title_for_path(self.current_display_path(), self.project_is_dirty())
    }

    pub(crate) fn document_title(&self) -> String {
        let title = self.current_display_path()
            .and_then(|path| path.file_name()).map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "Untitled".into());
        if self.project_is_dirty() { format!("{title} · edited") } else { title }
    }

    /// Snapshots project state and starts an asynchronous atomic `.moya` write + `fsync` on a worker thread.
    pub(crate) fn save_project(&mut self, save_as: bool) -> bool {
        if self.doc.is_none() || self.project.is_saving() { return false; }
        for layer in self.layers.iter_mut() { layer.mask.end_stroke(); }
        self.history.observe(&mut self.layers, false);
        let path = match (&self.project.path, save_as) {
            (Some(existing), false) => existing.clone(),
            _ => {
                let mut dialog = rfd::FileDialog::new().add_filter("Moya project", &["moya"]);
                if let Some(path) = self.current_display_path() {
                    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
                        dialog = dialog.set_directory(parent);
                    }
                    // The native dialog supplies the filtered extension; suggest only the basename.
                    if let Some(name) = path.file_stem() { dialog = dialog.set_file_name(name.to_string_lossy()); }
                }
                let Some(mut path) = dialog.save_file() else { return false; };
                if !is_project(&path) { path.set_extension("moya"); }
                path
            }
        };
        let source_spec = match &self.project.origin {
            SourceOrigin::EmbeddedOnly { file_name, bytes } => SaveSourceSpec::Embedded {
                file_name: file_name.clone(),
                bytes: bytes.clone(),
            },
            SourceOrigin::ExternalPath { path, embed } => SaveSourceSpec::DiskPath {
                path: path.clone(),
                embed: *embed,
            },
            SourceOrigin::OpenDocument { embed } => {
                let Some(doc) = &self.doc else { return false; };
                SaveSourceSpec::DiskPath { path: doc.path.clone(), embed: *embed }
            }
        };
        let layers: Vec<ProjectLayer> = self.layers.iter().map(|layer| ProjectLayer {
            settings: layer.settings.clone(),
            mask: layer.mask.export(),
        }).collect();
        let selected = Some(self.layers.selected_id());
        let saved_layers = self.layers.iter()
            .map(|layer| (layer.settings.clone(), layer.mask.fingerprint())).collect();
        let saved_embed = self.project.origin.effective_embed();
        let (tx, rx) = mpsc::channel();
        let write_path = path.clone();
        let ctx = self.egui_ctx.clone();
        std::thread::Builder::new().name("moya-project-save".into()).spawn(move || {
            let result = (|| -> Result<()> {
                let source = source_spec.resolve()?;
                let project = Project { version: moya_project::VERSION, source, layers, selected };
                moya_project::save(&write_path, &project)
            })();
            let _ = tx.send(result);
            ctx.request_repaint();
        }).expect("spawn project save worker");
        self.status = format!("Saving project {}…", path.file_name().unwrap_or_default().to_string_lossy());
        self.project.saving = Some(InFlightProjectSave { path, saved_layers, saved_embed, rx });
        true
    }

    pub(crate) fn poll_project_save(&mut self) {
        let outcome = match &self.project.saving {
            Some(save) => match save.rx.try_recv() {
                Ok(result) => Some(result),
                Err(mpsc::TryRecvError::Empty) => None,
                Err(mpsc::TryRecvError::Disconnected) => Some(Err(anyhow::anyhow!("project writer stopped"))),
            },
            None => return,
        };
        let Some(result) = outcome else { return; };
        let save = self.project.saving.take().expect("just matched Some");
        match result {
            Ok(()) => {
                self.project.path = Some(save.path.clone());
                self.last_folder = save.path.parent().map(Path::to_owned);
                self.project.saved = save.saved_layers;
                self.project.saved_embed = save.saved_embed;
                self.status = format!("Saved project {}", save.path.display());
                if matches!(self.project.lifecycle, LifecycleState::SavingBeforePending(_)) {
                    let LifecycleState::SavingBeforePending(action) =
                        std::mem::replace(&mut self.project.lifecycle, LifecycleState::Editing)
                    else {
                        unreachable!()
                    };
                    self.run_pending(action);
                }
            }
            Err(error) => {
                self.status = crate::failure("Project save", &error);
                // If this save was guarding a Close/Open/Edit transition, re-open the unsaved prompt
                // rather than losing work on disk failure.
                if matches!(self.project.lifecycle, LifecycleState::SavingBeforePending(_)) {
                    let LifecycleState::SavingBeforePending(action) =
                        std::mem::replace(&mut self.project.lifecycle, LifecycleState::Editing)
                    else {
                        unreachable!()
                    };
                    self.project.lifecycle = LifecycleState::PromptingUnsaved(action);
                }
            }
        }
    }

    pub(crate) fn finish_project_open(&mut self, loaded: workers::LoadedProject) -> bool {
        if !self.finish_open(&loaded.source_path, loaded.picture) { return false; }
        self.layers = loaded.stack;
        self.solo_layer = None;
        self.history.clear(&self.layers);
        self.project.path = Some(loaded.project_path.clone());
        self.project.origin = SourceOrigin::from_source_ref(loaded.source);
        self.mark_project_saved();
        self.last_folder = loaded.project_path.parent().map(Path::to_owned);
        self.mark_render_forced();
        self.status = format!("Opened project {}", loaded.project_path.display());
        true
    }

    /// Runs `action` now when nothing is unsaved; otherwise shows the in-app dialog and runs it on Save/Discard.
    pub(crate) fn guard_discard(&mut self, action: Pending) {
        for layer in self.layers.iter_mut() { layer.mask.end_stroke(); }
        self.history.observe(&mut self.layers, false);
        if !self.project_is_dirty() && !self.project.is_saving() {
            self.run_pending(action);
            return;
        }
        let previous = std::mem::replace(&mut self.project.lifecycle, LifecycleState::PromptingUnsaved(action));
        if let LifecycleState::PromptingUnsaved(Pending::Edit(old))
        | LifecycleState::SavingBeforePending(Pending::Edit(old)) = previous
        {
            self.bridge_reply(bridge::OutboundMessage::Cancelled { id: old.id });
        }
    }

    fn run_pending(&mut self, action: Pending) {
        match action {
            Pending::Open(path) => self.open_now(&path),
            Pending::Edit(edit) => self.start_edit(edit),
            Pending::Close => {
                self.project.lifecycle = LifecycleState::ConfirmedClose;
                self.egui_ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }
    }

    /// Save / Discard / Cancel, drawn by egui so the event loop keeps running. Enter saves, Esc cancels.
    pub(crate) fn unsaved_dialog(&mut self, ctx: &egui::Context) {
        if !matches!(self.project.lifecycle, LifecycleState::PromptingUnsaved(_)) { return; }
        let mut decision = None;
        let saving = self.project.is_saving();
        let modal = egui::Modal::new(egui::Id::unique("moya.unsaved")).show(ctx, |ui| {
            ui.set_width(320.0);
            ui.heading("Unsaved Moya project");
            ui.add_space(4.0);
            ui.label("Save your project before continuing? Unsaved changes will be lost.");
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                if ui.add_enabled(!saving, egui::Button::new("Save")).clicked()
                    || (!saving && ui.input(|i| i.key_pressed(egui::Key::Enter)))
                {
                    decision = Some(UnsavedDecision::Save);
                }
                if ui.button("Discard").clicked() {
                    decision = Some(UnsavedDecision::Discard);
                }
                if ui.button("Cancel").clicked() {
                    decision = Some(UnsavedDecision::Cancel);
                }
            });
        });
        if modal.should_close() && decision.is_none() { decision = Some(UnsavedDecision::Cancel); }
        let Some(choice) = decision else { return; };
        match choice {
            UnsavedDecision::Save => {
                // Cancelled Save-As dialog keeps the prompt open.
                if !self.save_project(false) { return; }
                let LifecycleState::PromptingUnsaved(action) =
                    std::mem::replace(&mut self.project.lifecycle, LifecycleState::Editing)
                else {
                    return;
                };
                self.project.lifecycle = LifecycleState::SavingBeforePending(action);
            }
            UnsavedDecision::Discard => {
                let LifecycleState::PromptingUnsaved(action) =
                    std::mem::replace(&mut self.project.lifecycle, LifecycleState::Editing)
                else {
                    return;
                };
                self.run_pending(action);
            }
            UnsavedDecision::Cancel => {
                let LifecycleState::PromptingUnsaved(action) =
                    std::mem::replace(&mut self.project.lifecycle, LifecycleState::Editing)
                else {
                    return;
                };
                if let Pending::Edit(edit) = action {
                    self.bridge_reply(bridge::OutboundMessage::Cancelled { id: edit.id });
                }
            }
        }
    }

    pub(crate) fn handle_project_close(&mut self, ctx: &egui::Context) {
        if matches!(self.project.lifecycle, LifecycleState::ConfirmedClose)
            || !ctx.input(|input| input.viewport().close_requested())
        {
            return;
        }
        ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
        if !matches!(self.project.lifecycle, LifecycleState::SavingBeforePending(_)) {
            self.guard_discard(Pending::Close);
        }
    }

    pub(crate) fn project_controls(&mut self, ui: &mut egui::Ui) {
        let enabled = self.doc.is_some() && self.loading.is_none() && !self.project.is_saving();
        // Split button: Save plus a full-height options arrow sitting flush against it.
        let spacing = ui.spacing().item_spacing.x;
        ui.spacing_mut().item_spacing.x = 1.0;
        if ui.add_enabled(enabled, egui::Button::new("Save").min_size(egui::vec2(0.0, 24.0))).on_hover_text("Save project (Cmd+S); Save As (Cmd+Shift+S)").clicked() {
            self.save_project(false);
        }
        let arrow = ui.add(egui::Button::new("▾").min_size(egui::vec2(24.0, 24.0))).on_hover_text("Save as…, Embed source");
        ui.spacing_mut().item_spacing.x = spacing;
        crate::theme::name_button(&arrow, "Save options");
        egui::Popup::menu(&arrow).show(|ui| {
            if ui.add_enabled(enabled, egui::Button::new("Save as…")).clicked() {
                self.save_project(true);
                ui.close();
            }
            match &mut self.project.origin {
                SourceOrigin::OpenDocument { embed } | SourceOrigin::ExternalPath { embed, .. } => {
                    ui.add_enabled_ui(enabled, |ui| {
                        ui.checkbox(embed, "Embed source")
                            .on_hover_text("Store the original image inside the .moya file so it can move with the project");
                    });
                }
                SourceOrigin::EmbeddedOnly { .. } => {
                    let mut locked = true;
                    ui.add_enabled_ui(false, |ui| {
                        ui.checkbox(&mut locked, "Embed source");
                    }).response.on_disabled_hover_text("This project's source is stored only inside the project");
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use moya_io::SampleDepth;

    #[test]
    fn project_titles_strip_only_one_project_extension() {
        assert_eq!(title_for_path(Some(Path::new("/projects/image.moya")), false), "image — Moya");
        assert_eq!(title_for_path(Some(Path::new("/projects/image.moya.moya")), false), "image.moya — Moya");
        assert_eq!(title_for_path(Some(Path::new("image.MOYA")), true), "image * — Moya");
        assert_eq!(title_for_path(Some(Path::new("image.tiff")), false), "image.tiff — Moya");
        assert_eq!(title_for_path(None, false), "Moya");
    }

    #[test]
    fn embedded_source_decodes_in_memory_and_locks_embed_state() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let source = directory.path().join("source.tiff");
        let picture = Picture { width: 1, height: 1, depth: SampleDepth::F32,
            rgba: vec![2.0, 0.25, -0.5, 0.75], icc_profile: Some(b"opaque ICC".to_vec()) };
        moya_io::save(&source, &picture, picture.depth)?;
        let embedded = SourceRef::Embedded {
            file_name: "source.tiff".into(), bytes: std::fs::read(&source)?,
        };
        let (_, loaded) = load_source(&embedded)?;
        assert_eq!(loaded.depth, picture.depth);
        assert_eq!(loaded.rgba, picture.rgba);
        assert_eq!(loaded.icc_profile, picture.icc_profile);
        assert!(SourceOrigin::from_source_ref(embedded).effective_embed());
        assert!(!SourceOrigin::default().effective_embed());
        assert!(is_project(Path::new("image.MOYA")));
        Ok(())
    }

    #[test]
    fn replacement_source_loads_concurrently_without_old_path() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let source = directory.path().join("replacement.tiff");
        let picture = Picture { width: 2, height: 1, depth: SampleDepth::F32,
            rgba: vec![0.25, 0.5, 0.75, 1.0, 1.0, 0.0, 0.5, 1.0], icc_profile: None };
        moya_io::save(&source, &picture, picture.depth)?;
        let project_path = directory.path().join("reedit.moya");
        let saved = Project {
            version: moya_project::VERSION,
            source: SourceRef::Path(directory.path().join("deleted-original.tiff")),
            layers: vec![moya_project::ProjectLayer {
                settings: LayerSettings::default(),
                mask: Some(moya_project::MaskData { width: 2, height: 1, data: vec![0, 65535], enabled: true }),
            }],
            selected: Some(1),
        };
        moya_project::save(&project_path, &saved)?;
        let decoded = decode_project_job(&project_path, Some(&source))?;
        assert_eq!(decoded.source_path, std::path::absolute(&source)?);
        assert_eq!(decoded.source, SourceRef::Path(decoded.source_path.clone()));
        assert_eq!(decoded.stack.len(), 1);
        assert_eq!(decoded.picture.rgba, picture.rgba);
        assert!(decode_project_job(&directory.path().join("missing.moya"), Some(&source)).is_err());
        Ok(())
    }
}
