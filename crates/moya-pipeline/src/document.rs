//! Requested outputs share GPU image storage instead of copying textures.
//! Draft renders retain bounded reusable grids and stages; HQ renders release
//! all document caches, including Below inputs, before returning owned outputs.

use super::*;
mod region;
pub use region::{ViewRegion, RegionQuality, RefineState, RefineJob, RefineTicket, RefinedGlow};

pub struct LayerInputs<'a> {
    pub settings: &'a LayerSettings,
    pub mask: Option<&'a Image>,
    pub mask_generation: u64,
}

/// Owned per-layer input with a working-sized HQ mask snapshot, safe to move onto a worker thread.
pub struct DetachedLayer {
    pub settings: LayerSettings,
    pub mask: Option<Image>,
    pub mask_generation: u64,
}

/// Self-contained HQ render payload (`Send`) detached from the UI thread's [`Document`].
/// Running this on a chunked background `Gpu` lane produces bit-identical HQ outputs without
/// clearing or mutating the UI thread's Draft or Refined caches.
pub struct DetachedHq {
    source: Arc<Image>,
    host_depth: Depth,
    layers: Vec<DetachedLayer>,
}

impl DetachedHq {
    pub fn into_parts(self, lane: Arc<Gpu>) -> (Document, Vec<DetachedLayer>) {
        let geometry = DocGeometry { orig_w: self.source.width(), orig_h: self.source.height() };
        let doc = Document {
            gpu: lane,
            source: self.source,
            host_depth: self.host_depth,
            geometry,
            layers: HashMap::new(),
            grids: Vec::new(),
            generation: 0,
            budget: CACHE_BYTES,
            refined: HashMap::new(),
            id: 0,
        };
        (doc, self.layers)
    }
}

pub struct RenderRequest {
    pub mode: RenderMode,
    pub view: ViewFlags,
    pub selected: Option<u64>,
    pub solo_layer: Option<u64>,
    pub want_composite: bool,
    pub want_glow_composite: bool,
    pub want_layer_glows: bool,
    pub want_xray: bool,
}

pub struct DocumentOutput {
    pub composite: Option<Image>,
    pub glow_composite: Option<Image>,
    pub layer_glows: Vec<(u64, Image)>,
    pub xray: Option<Image>,
}

#[derive(Clone, Debug, PartialEq)]
struct Stamp { id: u64, generation: u64, opacity: u32, blend: LayerBlend }

/// Source identity of a prepared working grid: either the document's original image or a specific
/// `Below` composite generation (guaranteed nonzero, never colliding with `Original`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GridSource {
    Original,
    Below(std::num::NonZeroU64),
}

/// Encodes what input a cached layer stage chain is bound to, eliminating coupled `Option`s and
/// magic `0` sentinels (`Original` never has a generation; `Below` always has `mode` + `NonZeroU64`).
#[derive(Debug, PartialEq)]
enum LayerInputBinding {
    Unbound,
    Original,
    Below { stamps: Vec<Stamp>, mode: RenderMode, generation: std::num::NonZeroU64 },
}

impl LayerInputBinding {
    fn grid_source(&self) -> GridSource {
        match self {
            Self::Unbound | Self::Original => GridSource::Original,
            Self::Below { generation, .. } => GridSource::Below(*generation),
        }
    }

    fn matches(&self, input: LayerInput, stamps: &[Stamp], mode: RenderMode) -> bool {
        match (self, input) {
            (Self::Original, LayerInput::Original) => true,
            (Self::Below { stamps: prev, mode: prev_mode, .. }, LayerInput::Below) => {
                prev.as_slice() == stamps && *prev_mode == mode
            }
            _ => false,
        }
    }
}

/// Everything that determines a Draft layer's finished glow. Blend and opacity are composite-time only.
#[derive(Clone, PartialEq)]
struct FinishedKey { params: Params, input: GridSource, mask_generation: u64, has_mask: bool, working: WorkingKey, solo: bool, host_is_float: bool }
/// The images the stack loop consumes, kept so an unchanged layer never touches its stage chain.
struct Finished { key: FinishedKey, glow: Image, working_glow: Image, generation: u64 }
struct LayerCache {
    stages: LayerStages,
    finished: Option<Finished>,
    input: LayerInputBinding,
    has_mask: bool,
}
struct Grid { input: GridSource, working: Arc<Working> }

/// One source and one bounded stage-cache budget for the entire bottom-to-top stack.
pub struct Document {
    gpu: Arc<Gpu>,
    source: Arc<Image>,
    host_depth: Depth,
    geometry: DocGeometry,
    layers: HashMap<u64, LayerCache>,
    grids: Vec<Grid>,
    generation: u64,
    budget: u64,
    refined: HashMap<u64, region::RefinedLayer>,
    id: u64,
}

impl Document {
    pub fn new(gpu: Arc<Gpu>, source: Image, host_depth: Depth) -> Self {
        static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let geometry = DocGeometry { orig_w: source.width(), orig_h: source.height() };
        let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Self { gpu, source: Arc::new(source), host_depth, geometry, layers: HashMap::new(), grids: Vec::new(), generation: 0, budget: CACHE_BYTES, refined: HashMap::new(), id }
    }

    /// Process-unique identity, so per-document derived data (e.g. UI thumbnails keyed by
    /// generation) is never reused across documents whose generation counters restart.
    pub fn id(&self) -> u64 { self.id }

    pub fn source(&self) -> &Image { &self.source }

    /// Snapshot the source reference and working-sized HQ masks (<0.5 ms on GPU) and flush the
    /// owning lane so an HQ render can execute off-thread on a dedicated chunked `Gpu` lane.
    pub fn detach_hq(&self, layers: &[LayerInputs<'_>]) -> DetachedHq {
        let snapshots = LayerStages::shared(self.gpu.clone(), self.source.clone(), self.host_depth);
        let captured = layers.iter().map(|input| DetachedLayer {
            settings: input.settings.clone(),
            mask: input.mask.map(|mask| snapshots.snapshot_mask(mask, RenderMode::Hq)),
            mask_generation: input.mask_generation,
        }).collect();
        self.gpu.flush();
        DetachedHq {
            source: self.source.clone(),
            host_depth: self.host_depth,
            layers: captured,
        }
    }

    /// A layer's retained Draft glow (8-bit, working size) and its generation, if cached.
    /// The generation changes whenever the glow's content may have changed.
    pub fn layer_glow(&self, id: u64) -> Option<(&Image, u64)> {
        self.layers.get(&id)?.finished.as_ref().map(|f| (&f.glow, f.generation))
    }

    pub fn clear_caches(&mut self) {
        self.layers.clear();
        self.grids.clear();
        self.refined.clear();
    }

    /// Cold-stage benchmark/reset, retaining the shared prepared document grids.
    pub fn clear_stage_caches(&mut self) {
        for layer in self.layers.values_mut() { layer.stages.clear_stage_cache(); layer.finished=None; }
    }

    pub fn render(&mut self, layers: &[LayerInputs<'_>], request: &RenderRequest) -> DocumentOutput {
        self.render_inner(layers, request, |_, _, _| {}, true, None, None)
    }

    pub fn render_with_progress(
        &mut self,
        layers: &[LayerInputs<'_>],
        request: &RenderRequest,
        mut progress: impl FnMut(usize),
    ) -> DocumentOutput {
        self.render_inner(layers, request, |_, _, _| {}, true, None, Some(&mut progress))
    }

    /// Like `render` with layer glows, but hands each layer's glow (hidden layers included, bottom to
    /// top, as if visible but contributing nothing to the composite or Below inputs) to `sink` and
    /// releases it, so only one full-size glow is produced at a time. `sink` returns false to stop
    /// early. `request.want_layer_glows` is ignored; the output's `layer_glows` stays empty.
    pub fn render_layer_glows(&mut self, layers: &[LayerInputs<'_>], request: &RenderRequest,
        mut sink: impl FnMut(u64, Image) -> bool) -> DocumentOutput {
        self.render_inner(layers, request, |_, _, _| {}, true, Some(&mut sink), None)
    }

    /// Checkpoints retain their historical names on single-layer documents.
    /// Every layer runs its full stage chain so each checkpoint fires; finished results are not reused.
    pub fn render_with_checkpoints(&mut self, layers: &[LayerInputs<'_>], req: &RenderRequest,
        checkpoint: impl FnMut(&str, &Image, Depth)) -> DocumentOutput {
        self.render_inner(layers, req, checkpoint, false, None, None)
    }

    fn next_generation(&mut self) -> std::num::NonZeroU64 {
        self.generation = self.generation.checked_add(1).expect("document generation overflow");
        std::num::NonZeroU64::new(self.generation).expect("nonzero generation")
    }

    fn render_inner(&mut self, layers: &[LayerInputs<'_>], req: &RenderRequest,
        mut checkpoint: impl FnMut(&str, &Image, Depth), cache_finished: bool,
        mut sink: Option<&mut dyn FnMut(u64, Image) -> bool>,
        mut progress: Option<&mut dyn FnMut(usize)>) -> DocumentOutput {
        if req.mode == RenderMode::Hq { self.clear_caches(); }
        if req.mode == RenderMode::Draft { self.invalidate_refine(layers, &req.view); }
        self.layers.retain(|id, _| layers.iter().any(|l| l.settings.id == *id));
        let streaming=sink.is_some();
        let want_glows=req.want_layer_glows || streaming;
        let single=layers.iter().filter(|l|l.settings.visible).count()==1;
        let last_below=layers.iter().rposition(|l|(l.settings.visible||streaming) && l.settings.input==LayerInput::Below);
        let xray_view=req.want_composite && req.view.xray
            && layers.iter().any(|l|l.settings.visible && req.selected==Some(l.settings.id));
        let (w,h) = if req.mode == RenderMode::Hq { (self.geometry.orig_w,self.geometry.orig_h) }
            else { self.geometry.working_size(req.mode) };
        let g = self.gpu.clone();
        let (cw,ch)=self.geometry.working_size(RenderMode::Hq);
        let mut capped_source: Option<Image> = None;
        let ensure_capped = |capped: &mut Option<Image>, g: &Gpu, src: &Image, host_depth: Depth| -> Option<Image> {
            if (cw, ch) == (src.width(), src.height()) { return None; }
            Some(capped.get_or_insert_with(|| {
                let resized = g.resize_bicubic(src, cw, ch);
                if host_depth == Depth::Float { resized } else { g.convert_depth(&resized, host_depth, host_depth) }
            }).clone())
        };
        let source = if (w,h)==(self.source.width(),self.source.height()) { self.source.as_ref().clone() }
            else if let Some(grid)=self.grids.iter().find(|grid|grid.input==GridSource::Original && grid.working.key.mode==req.mode) {
                grid.working.source.clone()
            } else {
                let cap = ensure_capped(&mut capped_source, &g, &self.source, self.host_depth);
                let mut preparer=LayerStages::shared(g.clone(),self.source.clone(),self.host_depth);
                preparer.prepare_with_capped(&Params::default(),req.mode,cap.as_ref());
                let generation = self.next_generation().get();
                Arc::get_mut(preparer.working.as_mut().unwrap()).unwrap().generation=generation;
                let working=preparer.working.take().unwrap();
                let source=working.source.clone();
                if req.mode == RenderMode::Draft { self.grids.push(Grid{input:GridSource::Original,working}); }
                source
            };
        let mut below = source.clone();
        let working_size=self.geometry.working_size(req.mode);
        let mut below_working=if last_below.is_some() && working_size!=(w,h) {
            ensure_capped(&mut capped_source, &g, &self.source, self.host_depth)
        } else {None};
        let xray_base=xray_view.then(|| {
            if req.view.solo { g.fill(w,h,[0.;4]) } else { below.clone() }
        });
        let mut composite = None;
        let mut glow_composite = None;
        let mut layer_glows = Vec::new();
        let mut xray = None;
        let mut stamps = Vec::new();
        let mut completed = 0usize;
        for (index,input) in layers.iter().enumerate() {
            if g.cancelled() { break; }
            let mut settings=input.settings.clone(); settings.sanitize();
            let visible=settings.visible;
            if !visible && !streaming { continue; }
            let id=settings.id;
            let next_below_gen = (!self.layers.get(&id).is_some_and(|e| e.input.matches(settings.input, &stamps, req.mode))
                && settings.input == LayerInput::Below)
                .then(|| self.next_generation());
            let entry=self.layers.entry(id).or_insert_with(|| LayerCache {
                stages:LayerStages::shared(g.clone(),self.source.clone(),self.host_depth),
                finished:None,input:LayerInputBinding::Unbound,has_mask:false,
            });
            if !entry.input.matches(settings.input, &stamps, req.mode) {
                entry.input = match settings.input {
                    LayerInput::Original => LayerInputBinding::Original,
                    LayerInput::Below => LayerInputBinding::Below {
                        stamps: stamps.clone(),
                        mode: req.mode,
                        generation: next_below_gen.expect("allocated generation for Below transition"),
                    },
                };
                entry.stages.source_is_working=settings.input==LayerInput::Below && req.mode==RenderMode::Draft;
                entry.stages.source=if settings.input==LayerInput::Below && below_working.is_none() {Arc::new(below.clone())} else {self.source.clone()};
                entry.stages.working=None;
                entry.stages.clear_stage_cache();
            }
            let grid_input = entry.input.grid_source();
            let has_mask=input.mask.is_some();
            let key=WorkingKey{mode:req.mode,highlights:settings.params.highlights,host_depth:self.host_depth};
            let want_xray=req.selected==Some(id) && (req.want_xray || (req.want_composite && req.view.xray));
            let fast_composite=req.want_composite && single && req.solo_layer.is_none_or(|solo|solo==id)
                && settings.input==LayerInput::Original && settings.blend==LayerBlend::Auto && settings.opacity==1.
                && !xray_view;
            // X-Ray and the fast composite consume stage-chain outputs the finished entry does not keep.
            let cacheable=cache_finished && req.mode==RenderMode::Draft;
            let finished_key=FinishedKey{params:settings.params.clone(),input:grid_input,
                mask_generation:input.mask_generation,has_mask,working:key.clone(),solo:req.view.solo,host_is_float:req.view.host_is_float};
            let hit=entry.finished.as_ref().filter(|f|cacheable && !want_xray && !fast_composite && f.key==finished_key).map(|f|{
                // composite/xray are never read on this path (see the bypass conditions above).
                RenderOutput{glow:f.glow.clone(),xray:f.glow.clone(),composite:f.glow.clone(),working_glow:f.working_glow.clone(),generation:f.generation}
            });
            let output=if let Some(hit)=hit {hit} else {
                if entry.stages.mask_generation!=input.mask_generation || entry.has_mask!=has_mask || !entry.stages.mask_matches(req.mode) {
                    // Brush textures are mutable; cached masks must remain snapshots.
                    entry.stages.mask=input.mask.map(|mask|entry.stages.snapshot_mask(mask,req.mode));
                    entry.stages.mask_generation=input.mask_generation;
                    entry.has_mask=has_mask;
                    entry.stages.clear_stage_cache();
                }
                if let Some(grid)=self.grids.iter().find(|grid|grid.input==grid_input && grid.working.key==key) {
                    entry.stages.working=Some(grid.working.clone());
                } else {
                    entry.stages.working=None;
                    if settings.input==LayerInput::Below {
                        if let Some(below)=&below_working {
                            let mut preparer=LayerStages::shared(g.clone(),Arc::new(below.clone()),self.host_depth);
                            preparer.geometry=DocGeometry{orig_w:self.geometry.orig_w,orig_h:self.geometry.orig_h};
                            preparer.source_is_working=true;
                            preparer.prepare(&settings.params,req.mode);
                            entry.stages.working=preparer.working.take();
                            if last_below == Some(index) {
                                below_working = None;
                            }
                        } else {entry.stages.prepare(&settings.params,req.mode);}
                    } else {
                        let cap = ensure_capped(&mut capped_source, &g, &self.source, self.host_depth);
                        entry.stages.prepare_with_capped(&settings.params,req.mode,cap.as_ref());
                        if req.mode == RenderMode::Hq && !layers[index + 1..].iter().any(|l| (l.settings.visible || streaming) && l.settings.input == LayerInput::Original) {
                            capped_source = None;
                        }
                    }
                    self.generation = self.generation.checked_add(1).expect("document generation overflow");
                    let working_gen = self.generation;
                    let working=Arc::get_mut(entry.stages.working.as_mut().unwrap()).expect("new working grid");
                    working.generation=working_gen;
                    if req.mode == RenderMode::Draft {
                        self.grids.push(Grid{input:grid_input,working:entry.stages.working.as_ref().unwrap().clone()});
                    }
                }
                if req.view.xray && want_xray && !want_glows && !req.want_glow_composite {
                    entry.stages.ensure_extraction(&settings.params,true);
                    let heatmap=entry.stages.output_heatmap(&entry.stages.heatmap_cache.as_ref().unwrap().images[0],&settings.params,req.mode);
                    let composite=xray_base.as_ref().map(|base| {
                        let base=g.convert_depth(base,self.host_depth,Depth::Eight);
                        g.blend(&base,&heatmap,B::Normal,0.8,1.,Depth::Eight)
                    });
                    let xray=req.want_xray.then(||heatmap.as_ref().clone());
                    if req.mode == RenderMode::Hq { self.clear_caches(); } else { self.trim_cache(req.selected); }
                    return DocumentOutput{composite,glow_composite,layer_glows,xray};
                }
                let view=ViewFlags{xray:false,solo:req.view.solo,host_is_float:req.view.host_is_float};
                let mut output=entry.stages.render_selected(&settings.params,req.mode,&view,fast_composite,want_xray,&mut checkpoint);
                if cacheable {
                    // An existing equal entry keeps its generation so Below layers above stay valid.
                    match &entry.finished {
                        Some(f) if f.key==finished_key => output.generation=f.generation,
                        _ => entry.finished=Some(Finished{key:finished_key,glow:output.glow.clone(),working_glow:output.working_glow.clone(),generation:output.generation}),
                    }
                }
                output
            };
            let output_generation=output.generation;
            let included=req.solo_layer.is_none_or(|solo|solo==id);
            let blends_below=visible && last_below.is_some_and(|last|index<last);
            let blends_out=visible && included && (req.want_composite || req.want_glow_composite);
            let blend=match settings.blend {
                LayerBlend::Auto if req.view.host_is_float && !req.view.solo=>B::LinearDodge,
                LayerBlend::Auto|LayerBlend::Screen=>B::Screen,
                LayerBlend::LinearDodge=>B::LinearDodge,
                LayerBlend::Lighten=>B::Lighten,
                LayerBlend::Normal=>B::Normal,
            };
            let depth=if req.view.host_is_float && !req.view.solo {Depth::Float} else {Depth::Eight};
            let linear_glow=((blends_below||blends_out) && depth==Depth::Float).then(||g.convert_depth(&output.glow,Depth::Eight,Depth::Float));
            let glow=linear_glow.as_ref().unwrap_or(&output.glow);
            if blends_below {
                if let Some(base)=below_working.as_mut() {
                    let resized=((output.working_glow.width(),output.working_glow.height())!=(base.width(),base.height()))
                        .then(||g.resize_bicubic(&output.working_glow,base.width(),base.height()));
                    let small=resized.as_ref().unwrap_or(&output.working_glow);
                    let linear=(depth==Depth::Float).then(||g.convert_depth(small,Depth::Eight,Depth::Float));
                    *base=g.blend(base,linear.as_ref().unwrap_or(small),blend,settings.opacity,1.,depth);
                } else {
                    below=g.blend(&below,glow,blend,settings.opacity,1.,depth);
                }
            }
            let mut keep_going=true;
            if visible && included {
                if req.want_composite && !xray_view {
                    composite=Some(if fast_composite { output.composite } else {
                        let base=composite.get_or_insert_with(|| {
                            if req.view.solo {g.fill(w,h,[0.;4])} else {source.clone()}
                        });
                        g.blend(base,glow,blend,settings.opacity,1.,depth)
                    });
                }
                if req.want_glow_composite {
                    let base=glow_composite.get_or_insert_with(||g.fill(w,h,[0.,0.,0.,1.]));
                    glow_composite=Some(g.blend(base,glow,blend,settings.opacity,1.,depth));
                }
            }
            drop(linear_glow);
            if included && want_glows {
                match sink.as_mut() {
                    Some(sink)=>keep_going=sink(id,output.glow),
                    None=>layer_glows.push((id,output.glow)),
                }
            }
            if want_xray {xray=Some(output.xray);}
            if visible {stamps.push(Stamp{id,generation:output_generation,opacity:settings.opacity.to_bits(),blend:settings.blend});}
            // Render one layer at a time and reclaim cached descendants before the next HQ layer.
            if req.mode == RenderMode::Hq { self.layers.remove(&id); } else { self.trim_cache(req.selected); }
            completed += 1;
            if let Some(cb) = progress.as_mut() { cb(completed); }
            if !keep_going { break; }
        }
        if g.cancelled() {
            self.clear_caches();
            return DocumentOutput { composite: None, glow_composite: None, layer_glows: Vec::new(), xray: None };
        }
        if req.want_composite && req.view.xray {
            if let Some(heatmap)=&xray {
                let base=g.convert_depth(xray_base.as_ref().unwrap(),self.host_depth,Depth::Eight);
                composite=Some(g.blend(&base,heatmap,B::Normal,0.8,1.,Depth::Eight));
            }
        }
        if req.want_composite && composite.is_none() {
            composite=Some(if req.view.solo {g.fill(w,h,[0.;4])} else {source});
        }
        if req.want_glow_composite && glow_composite.is_none() {
            glow_composite=Some(g.fill(w,h,[0.,0.,0.,1.]));
        }
        if req.view.host_is_float && !req.view.solo {
            glow_composite=glow_composite.map(|image|g.convert_depth(&image,Depth::Float,Depth::Eight));
        }
        if !req.want_xray { xray=None; }
        if req.mode == RenderMode::Hq { self.clear_caches(); } else { self.trim_cache(req.selected); }
        DocumentOutput{composite,glow_composite,layer_glows,xray}
    }

    fn retained_bytes(&self)->u64 {
        let mut images=std::collections::HashSet::new();
        let mut bytes=0;
        let mut account=|image:&Image| {if images.insert(image.storage_id()) {bytes+=image_bytes(image);}};
        for grid in &self.grids {account(&grid.working.source);account(&grid.working.color);account(&grid.working.luminance);}
        for layer in self.layers.values() {
            let s=&layer.stages;
            if !Arc::ptr_eq(&s.source,&self.source) {account(&s.source);}
            if let Some(w)=&s.working {account(&w.source);account(&w.color);account(&w.luminance);}
            macro_rules! stages {($($field:ident),*)=>{$(if let Some(c)=&s.$field {for image in &c.images {account(image);}})*};}
            stages!(extraction_cache,heatmap_cache,exposure_cache,glow_cache,glare_cache,tone_cache,ca_cache,output_cache);
            if let Some(mask)=&s.mask {account(mask);}
            if let Some(f)=&layer.finished {account(&f.glow);account(&f.working_glow);}
        }
        bytes
    }

    /// Eviction order: stage chains of unchanged (finished-cached) non-focus layers, then
    /// descendants-first across the rest, then finished results. The focus layer is the one being edited.
    fn trim_cache(&mut self, focus: Option<u64>) {
        // Drop unused Below grids as soon as their owning input changes or disappears.
        self.grids.retain(|grid|grid.input==GridSource::Original || self.layers.values().any(|l|l.input.grid_source()==grid.input));
        if self.retained_bytes()<=self.budget {return;}
        for (id,layer) in self.layers.iter_mut() {
            if Some(*id)!=focus && layer.finished.is_some() { layer.stages.clear_stage_cache(); layer.stages.working=None; }
        }
        self.grids.retain(|grid|grid.input==GridSource::Original || Arc::strong_count(&grid.working)>1);
        if self.retained_bytes()<=self.budget {return;}
        // Descendants first, across every layer: never strand a retained output behind evicted predecessors.
        macro_rules! evict {($($field:ident),*)=>{$(for layer in self.layers.values_mut() {layer.stages.$field=None;} if self.retained_bytes()<=self.budget {return;})*};}
        evict!(output_cache,ca_cache,tone_cache,glare_cache,glow_cache,exposure_cache,heatmap_cache,extraction_cache,working);
        for layer in self.layers.values_mut() { layer.finished=None; }
        if self.retained_bytes()<=self.budget {return;}
        self.grids.clear();
        if self.retained_bytes()>self.budget {
            for layer in self.layers.values_mut() {
                layer.stages.mask=None; layer.has_mask=false;
                layer.stages.source=self.source.clone(); layer.stages.source_is_working=false;
                layer.input=LayerInputBinding::Unbound;
            }
        }
    }
}

#[cfg(test)]
mod tests;
