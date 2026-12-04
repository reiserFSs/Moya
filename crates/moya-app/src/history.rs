use crate::layers::{Layer, LayerStack};
use moya_core::LayerSettings;
use std::collections::{HashMap, HashSet, VecDeque};

#[derive(Clone, Debug, PartialEq)]
struct State {
    layers: Vec<(LayerSettings, bool)>,
    selected: u64,
}
impl State {
    fn capture(stack: &LayerStack) -> Self {
        Self {
            layers: stack.iter().map(|l| (l.settings.clone(), l.mask.enabled)).collect(),
            selected: stack.selected_id(),
        }
    }
    fn matches(&self, stack: &LayerStack) -> bool {
        self.selected == stack.selected_id()
            && self.layers.len() == stack.len()
            && self.layers.iter().zip(stack.iter()).all(|((settings, enabled), layer)|
                *settings == layer.settings && *enabled == layer.mask.enabled)
    }
}

enum Edit { Stack(State), Mask(u64) }

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum StepDirection { Undo, Redo }

/// Settings snapshots never clone image buffers. Removed layers retain their mask engines here.
pub(super) struct History {
    past: VecDeque<Edit>,
    future: Vec<Edit>,
    current: State,
    pending: Option<State>,
    removed: HashMap<u64, Layer>,
    next_id: u64,
    mask_limit: usize,
}

impl History {
    pub fn new(stack: &LayerStack) -> Self {
        Self {
            past: VecDeque::new(),
            future: Vec::new(),
            current: State::capture(stack),
            pending: None,
            removed: HashMap::new(),
            next_id: stack.iter().map(|l| l.settings.id).max().unwrap_or(0).saturating_add(1),
            mask_limit: 256 * 1024 * 1024,
        }
    }

    pub fn next_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id = id.checked_add(1).expect("layer IDs exhausted");
        id
    }

    fn branch(&mut self, stack: &mut LayerStack) {
        self.future.clear();
        for layer in stack.iter_mut().chain(self.removed.values_mut()) { layer.mask.clear_redo(); }
    }

    /// Coalesce pointer drags; selection and the complete settings stack share one timeline.
    /// Also drains every active mask engine's new-step and eviction markers.
    pub fn observe(&mut self, stack: &mut LayerStack, pointer_down: bool) {
        let changed = !self.current.matches(stack);
        self.next_id = self.next_id.max(stack.iter().map(|l| l.settings.id).max().unwrap_or(0).saturating_add(1));
        if changed {
            self.pending.get_or_insert_with(|| self.current.clone());
            self.current = State::capture(stack);
            self.branch(stack);
        }
        if !pointer_down { self.commit(); }
        for index in 0..stack.len() {
            let id = stack[index].settings.id;
            let (steps, evicted) = stack[index].mask.take_history_steps();
            let prior_steps = self.past.iter().filter(|e| matches!(e, Edit::Mask(owner) if *owner == id)).count();
            self.drop_oldest_mask(id, evicted);
            if steps > 0 {
                self.commit();
                self.branch(stack);
                for _ in 0..steps.saturating_sub(evicted.saturating_sub(prior_steps)) {
                    self.past.push_back(Edit::Mask(id));
                }
            }
        }
        self.trim(stack);
    }

    fn commit(&mut self) {
        if let Some(before) = self.pending.take() {
            if before != self.current { self.past.push_back(Edit::Stack(before)); }
        }
    }

    pub fn remove_layer(&mut self, stack: &mut LayerStack, id: u64) -> bool {
        if !stack.can_delete() { return false; }
        let Some(layer) = stack.get_mut(id) else { return false; };
        layer.mask.end_stroke();
        self.observe(stack, false);
        let Some(mut layer) = stack.remove_if_not_last(id) else { return false; };
        layer.mask.release_gpu();
        self.removed.insert(id, layer);
        self.observe(stack, false);
        true
    }

    fn drop_oldest_mask(&mut self, id: u64, mut count: usize) {
        self.past.retain(|edit| {
            if count > 0 && matches!(edit, Edit::Mask(layer) if *layer == id) { count -= 1; false } else { true }
        });
    }

    fn trim(&mut self, stack: &mut LayerStack) {
        while self.past.iter().filter(|e| matches!(e, Edit::Stack(_))).count() > 200 {
            let index = self.past.iter().position(|e| matches!(e, Edit::Stack(_))).unwrap();
            self.past.remove(index);
        }
        loop {
            let bytes: usize = stack.iter().chain(self.removed.values()).map(|l| l.mask.history_bytes()).sum();
            let count = self.past.iter().chain(&self.future).filter(|e| matches!(e, Edit::Mask(_))).count();
            if bytes <= self.mask_limit && count <= 200 { break; }
            if let Some(index) = self.past.iter().position(|e| matches!(e, Edit::Mask(_))) {
                let Edit::Mask(id) = self.past.remove(index).unwrap() else { unreachable!() };
                if let Some(layer) = stack.get_mut(id).or_else(|| self.removed.get_mut(&id)) {
                    layer.mask.drop_oldest_history();
                }
            } else if let Some(index) = self.future.iter().position(|e| matches!(e, Edit::Mask(_))) {
                let Edit::Mask(id) = self.future.remove(index) else { unreachable!() };
                if let Some(layer) = stack.get_mut(id).or_else(|| self.removed.get_mut(&id)) {
                    layer.mask.drop_farthest_redo();
                }
            } else { break; }
        }
        self.prune_removed();
        // Deleted masks retain two-byte CPU pixels; retention shares the global diff budget.
        while stack.iter().map(|l| l.mask.history_bytes()).sum::<usize>()
            + self.removed.values().map(|l| l.mask.retained_bytes()).sum::<usize>() > self.mask_limit
        {
            let (edit, dir) = if let Some(edit) = self.past.pop_front() { (edit, StepDirection::Undo) }
                else if !self.future.is_empty() { (self.future.remove(0), StepDirection::Redo) }
                else { break; };
            if let Edit::Mask(id) = edit {
                if let Some(layer) = stack.get_mut(id).or_else(|| self.removed.get_mut(&id)) {
                    match dir {
                        StepDirection::Redo => layer.mask.drop_farthest_redo(),
                        StepDirection::Undo => { layer.mask.drop_oldest_history(); }
                    }
                }
            }
            self.prune_removed();
        }
    }

    fn prune_removed(&mut self) {
        if self.removed.is_empty() { return; }
        let mut retained: HashSet<u64> = self.current.layers.iter().map(|(l, _)| l.id).collect();
        for edit in self.past.iter().chain(&self.future) {
            match edit {
                Edit::Stack(state) => retained.extend(state.layers.iter().map(|(l, _)| l.id)),
                Edit::Mask(id) => { retained.insert(*id); }
            }
        }
        if let Some(state) = &self.pending { retained.extend(state.layers.iter().map(|(l, _)| l.id)); }
        self.removed.retain(|id, _| retained.contains(id));
    }

    pub fn clear(&mut self, stack: &LayerStack) {
        *self = Self::new(stack);
    }
    pub fn can_undo(&self) -> bool { !self.past.is_empty() || self.pending.as_ref().is_some_and(|p| *p != self.current) }
    pub fn can_redo(&self) -> bool { !self.future.is_empty() }

    fn apply(&mut self, edit: Edit, stack: &mut LayerStack, dir: StepDirection) -> Edit {
        match edit {
            Edit::Stack(state) => {
                let previous = std::mem::replace(&mut self.current, state);
                let selected = self.current.selected;
                stack.rebuild_with(selected, |old_layers| {
                    for mut layer in old_layers {
                        if !self.current.layers.iter().any(|(settings, _)| settings.id == layer.settings.id) {
                            layer.mask.release_gpu();
                        }
                        self.removed.insert(layer.settings.id, layer);
                    }
                    self.current.layers.iter().map(|(settings, enabled)| {
                        let mut layer = self.removed.remove(&settings.id).expect("history retains removed layers");
                        layer.settings = settings.clone();
                        layer.mask.enabled = *enabled;
                        layer
                    }).collect()
                });
                Edit::Stack(previous)
            }
            Edit::Mask(id) => {
                let layer = stack.get_mut(id).or_else(|| self.removed.get_mut(&id)).expect("history retains mask owner");
                match dir {
                    StepDirection::Redo => { layer.mask.redo(); }
                    StepDirection::Undo => { layer.mask.undo(); }
                }
                Edit::Mask(id)
            }
        }
    }

    pub fn step(&mut self, stack: &mut LayerStack, dir: StepDirection) -> bool {
        match dir {
            StepDirection::Undo => self.undo(stack),
            StepDirection::Redo => self.redo(stack),
        }
    }

    pub fn undo(&mut self, stack: &mut LayerStack) -> bool {
        for layer in stack.iter_mut() { layer.mask.end_stroke(); }
        self.observe(stack, false);
        let Some(edit) = self.past.pop_back() else { return false; };
        let inverse = self.apply(edit, stack, StepDirection::Undo);
        self.future.push(inverse);
        true
    }
    pub fn redo(&mut self, stack: &mut LayerStack) -> bool {
        self.observe(stack, false);
        let Some(edit) = self.future.pop() else { return false; };
        let inverse = self.apply(edit, stack, StepDirection::Redo);
        self.past.push_back(inverse);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layer_operations_and_selection_undo_as_one_stack() {
        let mut stack = LayerStack::from_layers(vec![Layer::new(1, "First")], Some(1)).unwrap();
        let mut history = History::new(&stack);
        let added = history.next_id();
        stack.push_and_select(Layer::new(added, "Added"));
        history.observe(&mut stack, false);
        let duplicated = history.next_id();
        let dup_layer = stack[1].duplicate(duplicated);
        stack.push_and_select(dup_layer);
        history.observe(&mut stack, false);
        stack.reorder(0, 2);
        stack.reorder(1, 0);
        stack[0].settings.name = "Renamed".into();
        stack[0].settings.opacity = 0.4;
        stack[0].settings.params.exposure = 3.0;
        history.observe(&mut stack, false);
        assert!(history.remove_layer(&mut stack, duplicated));
        assert_eq!(stack.len(), 2);
        assert_ne!(stack.selected_id(), duplicated);
        assert!(history.undo(&mut stack));
        assert_eq!(stack.selected_id(), duplicated);
        assert_eq!(stack[0].settings.name, "Renamed");
        assert_eq!(stack[0].settings.params.exposure, 3.0);
        assert!(history.undo(&mut stack));
        assert_eq!(stack[0].settings.id, 1);
        assert_eq!(stack[2].settings.name, "Added copy");
        assert!(history.undo(&mut stack));
        assert_eq!(stack.selected_id(), added);
        assert_eq!(stack.len(), 2);
        assert!(history.undo(&mut stack));
        assert_eq!(stack.selected_id(), 1);
        assert_eq!(stack.len(), 1);
        for _ in 0..4 { assert!(history.redo(&mut stack)); }
        assert_eq!(stack.len(), 2);
        let mut only = LayerStack::from_layers(vec![Layer::new(1, "Only")], Some(1)).unwrap();
        assert!(!history.remove_layer(&mut only, 1));
    }

    #[test]
    fn mask_timeline_owns_deleted_masks_and_trims_globally() {
        let mut layers = vec![Layer::new(1, "One"), Layer::new(2, "Two")];
        for layer in &mut layers { layer.mask.reset(4, 1); }
        let mut stack = LayerStack::from_layers(layers, Some(1)).unwrap();
        let mut history = History::new(&stack);
        stack[0].mask.invert(); history.observe(&mut stack, false);
        let painted = stack[0].mask.fingerprint();
        stack[1].mask.invert(); history.observe(&mut stack, false);
        assert!(history.remove_layer(&mut stack, 1));
        assert!(history.undo(&mut stack));
        assert_eq!(stack[0].mask.fingerprint(), painted);
        assert!(history.undo(&mut stack));
        assert!(stack[1].mask.is_empty());
        assert!(history.undo(&mut stack));
        assert!(stack[0].mask.is_empty());
        assert!(history.redo(&mut stack));
        assert_eq!(stack[0].mask.fingerprint(), painted);
        history.mask_limit = 0;
        history.observe(&mut stack, false);
        assert_eq!(stack.iter().map(|l| l.mask.history_bytes()).sum::<usize>(), 0);
    }

    #[test]
    fn drag_coalesces_and_branch_discards_mask_redo() {
        let mut one = Layer::new(1, "One");
        one.mask.reset(2, 1);
        let mut stack = LayerStack::from_layers(vec![one], Some(1)).unwrap();
        let mut history = History::new(&stack);
        for value in [2.0, 3.0, 4.0] {
            stack[0].settings.params.exposure = value;
            history.observe(&mut stack, true);
        }
        history.observe(&mut stack, false);
        stack[0].mask.invert(); history.observe(&mut stack, false);
        assert!(history.undo(&mut stack));
        assert!(history.undo(&mut stack));
        assert!(!history.can_undo());
        assert!(history.redo(&mut stack));
        stack[0].settings.name = "New branch".into();
        history.observe(&mut stack, false);
        assert!(!history.can_redo());
        assert!(!stack[0].mask.redo());
    }

    #[test]
    fn deleted_u16_mask_fits_exact_pixel_budget_and_restores_exactly() {
        let saved=moya_project::MaskData { width:4,height:1,enabled:false,data:vec![0,1,32768,65535] };
        let mut layers=vec![Layer::new(1,"Masked"),Layer::new(2,"Other")];
        layers[0].mask=crate::mask::Mask::import(&saved,4,1).unwrap();
        let mut stack=LayerStack::from_layers(layers,Some(1)).unwrap();
        let mut history=History::new(&stack);
        history.mask_limit=8;
        assert!(history.remove_layer(&mut stack,1));
        assert_eq!(history.removed[&1].mask.retained_bytes(),8);
        assert!(history.undo(&mut stack));
        assert_eq!(stack[0].mask.export().unwrap(),saved);
        assert!(stack[0].mask.gpu_image().is_none());
        assert!(history.redo(&mut stack));
        history.mask_limit=7;history.observe(&mut stack,false);
        assert!(history.removed.is_empty());assert!(!history.can_undo());
    }

    #[test]
    fn enabled_toggle_and_deleted_image_retention_are_bounded() {
        let mut layers = vec![Layer::new(1, "One"), Layer::new(2, "Two")];
        layers[0].mask.reset(16, 16);
        let mut stack = LayerStack::from_layers(layers, Some(1)).unwrap();
        let mut history = History::new(&stack);
        stack[0].mask.enabled = true;
        history.observe(&mut stack, false);
        assert!(history.undo(&mut stack));
        assert!(!stack[0].mask.enabled);
        assert!(history.redo(&mut stack));
        assert!(stack[0].mask.enabled);
        history.mask_limit = 1;
        assert!(history.remove_layer(&mut stack, 1));
        assert!(history.removed.is_empty());
        assert!(!history.can_undo());
    }
}
