use crate::mask::Mask;
use moya_core::{LayerSettings, Params};
use moya_project::{Project, ProjectLayer, SourceRef};
use std::ops::{Index, IndexMut};

pub struct Layer {
    pub settings: LayerSettings,
    pub mask: Mask,
}

impl Layer {
    pub fn new(id: u64, name: impl Into<String>) -> Self {
        Self { settings: LayerSettings { id, name: name.into(), ..LayerSettings::default() }, mask: Mask::default() }
    }

    pub fn duplicate(&self, id: u64) -> Self {
        let mut settings = self.settings.clone();
        settings.id = id;
        settings.name = format!("{} copy", settings.name);
        Self { settings, mask: self.mask.duplicate() }
    }
}

/// Non-empty layer stack with an always-valid selected layer ID and unique layer IDs.
/// Eliminates empty-stack panics and dangling `selected` IDs across the UI, renderer, and history.
pub struct LayerStack {
    layers: Vec<Layer>,
    selected: u64,
}

impl LayerStack {
    /// New sources inherit the selected look, never the previous document's stack or masks.
    pub fn new_document(params: Params) -> Self {
        let layer = Layer {
            settings: LayerSettings { params, ..LayerSettings::default() },
            mask: Mask::default(),
        };
        let selected = layer.settings.id;
        Self { layers: vec![layer], selected }
    }

    pub fn from_layers(layers: Vec<Layer>, selected: Option<u64>) -> anyhow::Result<Self> {
        anyhow::ensure!(!layers.is_empty(), "project has no layers");
        let mut ids = std::collections::HashSet::with_capacity(layers.len());
        for layer in &layers {
            anyhow::ensure!(ids.insert(layer.settings.id), "duplicate layer id");
        }
        let selected = selected.filter(|id| ids.contains(id)).unwrap_or(layers[0].settings.id);
        Ok(Self { layers, selected })
    }

    /// Project masks retain their own resolution on disk; source imports resize once here.
    pub fn from_project(project: &Project, width: u32, height: u32) -> anyhow::Result<Self> {
        let mut layers = Vec::with_capacity(project.layers.len());
        for layer in &project.layers {
            let mask = match &layer.mask {
                Some(mask) => Mask::import(mask, width, height)?,
                None => { let mut mask = Mask::default(); mask.reset(width, height); mask },
            };
            layers.push(Layer { settings: layer.settings.clone(), mask });
        }
        Self::from_layers(layers, project.selected)
    }

    pub fn to_project(&self, source: SourceRef) -> Project {
        Project {
            version: 1,
            source,
            layers: self.layers.iter().map(|layer| ProjectLayer {
                settings: layer.settings.clone(),
                mask: layer.mask.export(),
            }).collect(),
            selected: Some(self.selected),
        }
    }

    pub fn len(&self) -> usize {
        self.layers.len()
    }

    pub fn can_delete(&self) -> bool {
        self.layers.len() > 1
    }

    pub fn as_slice(&self) -> &[Layer] {
        &self.layers
    }

    pub fn iter(&self) -> std::slice::Iter<'_, Layer> {
        self.layers.iter()
    }

    pub(crate) fn iter_mut(&mut self) -> std::slice::IterMut<'_, Layer> {
        self.layers.iter_mut()
    }

    pub fn selected_id(&self) -> u64 {
        self.selected
    }

    pub fn selected_index(&self) -> usize {
        self.layers
            .iter()
            .position(|layer| layer.settings.id == self.selected)
            .expect("LayerStack invariant: selected layer id exists in stack")
    }

    pub fn selected(&self) -> &Layer {
        &self.layers[self.selected_index()]
    }

    pub fn selected_mut(&mut self) -> &mut Layer {
        let index = self.selected_index();
        &mut self.layers[index]
    }

    pub fn select(&mut self, id: u64) -> bool {
        if self.layers.iter().any(|layer| layer.settings.id == id) {
            self.selected = id;
            true
        } else {
            false
        }
    }

    pub fn get(&self, id: u64) -> Option<&Layer> {
        self.layers.iter().find(|layer| layer.settings.id == id)
    }

    pub(crate) fn get_mut(&mut self, id: u64) -> Option<&mut Layer> {
        self.layers.iter_mut().find(|layer| layer.settings.id == id)
    }

    pub fn insert_after(&mut self, index: usize, layer: Layer) {
        let id = layer.settings.id;
        debug_assert!(self.layers.iter().all(|existing| existing.settings.id != id), "duplicate layer id");
        let pos = (index + 1).min(self.layers.len());
        self.layers.insert(pos, layer);
        self.selected = id;
    }

    #[cfg(test)]
    pub fn push_and_select(&mut self, layer: Layer) {
        let last = self.layers.len() - 1;
        self.insert_after(last, layer);
    }

    /// `to` is the destination row's final stack index, not an insertion gap.
    pub fn reorder(&mut self, from: usize, to: usize) {
        if from != to && from < self.layers.len() && to < self.layers.len() {
            let layer = self.layers.remove(from);
            self.layers.insert(to, layer);
        }
    }

    pub(crate) fn remove_if_not_last(&mut self, id: u64) -> Option<Layer> {
        if self.layers.len() <= 1 {
            return None;
        }
        let index = self.layers.iter().position(|layer| layer.settings.id == id)?;
        let removed = self.layers.remove(index);
        if self.selected == id {
            self.selected = self.layers[index.min(self.layers.len() - 1)].settings.id;
        }
        Some(removed)
    }

    pub(crate) fn rebuild_with(&mut self, selected: u64, build: impl FnOnce(Vec<Layer>) -> Vec<Layer>) {
        let old = std::mem::take(&mut self.layers);
        let next = build(old);
        assert!(!next.is_empty(), "LayerStack invariant: rebuilt stack must be non-empty");
        self.selected = if next.iter().any(|layer| layer.settings.id == selected) {
            selected
        } else {
            next[0].settings.id
        };
        self.layers = next;
    }
}

impl Index<usize> for LayerStack {
    type Output = Layer;
    fn index(&self, index: usize) -> &Self::Output {
        &self.layers[index]
    }
}

impl IndexMut<usize> for LayerStack {
    fn index_mut(&mut self, index: usize) -> &mut Self::Output {
        &mut self.layers[index]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use moya_project::MaskData;

    #[test]
    fn new_document_has_one_default_layer_and_only_inherits_params() {
        let mut params = Params::default();
        params.exposure = 3.0;
        let stack = LayerStack::new_document(params.clone());
        assert_eq!(stack.len(), 1);
        assert!(!stack.can_delete());
        assert_eq!(stack.selected_id(), stack[0].settings.id);
        assert_eq!(stack[0].settings, LayerSettings { params, ..LayerSettings::default() });
        assert!(stack[0].mask.is_empty());
        assert!(!stack[0].mask.enabled);
        assert!(stack[0].mask.export().is_none());
    }

    #[test]
    fn stack_rejects_empty_or_duplicate_ids_and_preserves_selection_invariant() {
        assert!(LayerStack::from_layers(Vec::new(), None).is_err());
        assert!(LayerStack::from_layers(vec![Layer::new(1, "A"), Layer::new(1, "B")], None).is_err());
        let mut stack = LayerStack::from_layers(vec![Layer::new(7, "A"), Layer::new(9, "B")], Some(999)).unwrap();
        assert_eq!(stack.selected_id(), 7);
        assert!(!stack.select(42));
        assert_eq!(stack.selected_id(), 7);
        assert!(stack.select(9));
        assert_eq!(stack.selected_id(), 9);
        assert!(stack.remove_if_not_last(9).is_some());
        assert_eq!(stack.selected_id(), 7);
        assert!(stack.remove_if_not_last(7).is_none());
        assert_eq!(stack.len(), 1);
    }

    #[test]
    fn project_roundtrip_preserves_independent_disabled_masks_and_resizes_import() {
        let mask = MaskData { width: 2, height: 1, enabled: false, data: vec![0, 65535] };
        let mut first = Layer::new(7, "Painted");
        first.mask = Mask::import(&mask, 2, 1).unwrap();
        let mut second = first.duplicate(9);
        second.mask.enabled = true;
        second.settings.opacity = 0.25;
        let stack = LayerStack::from_layers(vec![first, second], Some(9)).unwrap();
        let project = stack.to_project(SourceRef::Path("image.png".into()));
        let bytes = moya_project::to_bytes(&project).unwrap();
        let decoded = moya_project::from_bytes(&bytes).unwrap();
        let restored = LayerStack::from_project(&decoded, 2, 1).unwrap();
        assert_eq!(restored.selected_id(), 9);
        assert_eq!(restored.to_project(project.source.clone()), project);
        assert!(!restored[0].mask.enabled);
        assert!(restored[1].mask.enabled);
        let resized = LayerStack::from_project(&project, 4, 2).unwrap();
        let data = resized[0].mask.export().unwrap();
        assert_eq!((data.width, data.height, data.enabled), (4, 2, false));
        assert_eq!(data.data[0], 0);
        assert_eq!(data.data[3], 65535);
    }
}
