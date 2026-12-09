//! Bounded undo/redo history stack for [`Model`] edits.

use std::collections::VecDeque;

use crate::Model;

/// Default maximum number of snapshots retained in [`UndoStack`].
pub const DEFAULT_MAX_HISTORY: usize = 64;

/// A captured point-in-time snapshot of the project model and selection.
#[derive(Debug, Clone)]
pub struct ModelSnapshot {
    pub label: String,
    pub model: Model,
    pub active_plate: usize,
    pub selected_object: usize,
    pub selected_volume: usize,
}

/// Bounded undo/redo stack covering transforms, object/plate CRUD, splits, cuts,
/// paint strokes, layer-height profiles, and per-object setting overrides.
#[derive(Debug, Clone)]
pub struct UndoStack {
    undo: VecDeque<ModelSnapshot>,
    redo: Vec<ModelSnapshot>,
    max_entries: usize,
}

impl Default for UndoStack {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_HISTORY)
    }
}

impl UndoStack {
    pub fn new(max_entries: usize) -> Self {
        Self {
            undo: VecDeque::new(),
            redo: Vec::new(),
            max_entries: max_entries.max(1),
        }
    }

    /// Record the current state *before* applying a mutating operation `label`.
    pub fn push(
        &mut self,
        label: impl Into<String>,
        model: &Model,
        active_plate: usize,
        selected_object: usize,
        selected_volume: usize,
    ) {
        self.redo.clear();
        while self.undo.len() >= self.max_entries {
            self.undo.pop_front();
        }
        self.undo.push_back(ModelSnapshot {
            label: label.into(),
            model: model.clone(),
            active_plate,
            selected_object,
            selected_volume,
        });
    }

    /// Pop the previous snapshot and push the caller's current state onto redo.
    pub fn undo(
        &mut self,
        current_model: &Model,
        active_plate: usize,
        selected_object: usize,
        selected_volume: usize,
    ) -> Option<ModelSnapshot> {
        let prev = self.undo.pop_back()?;
        self.redo.push(ModelSnapshot {
            label: prev.label.clone(),
            model: current_model.clone(),
            active_plate,
            selected_object,
            selected_volume,
        });
        Some(prev)
    }

    /// Pop the next snapshot from redo and push the caller's current state onto undo.
    pub fn redo(
        &mut self,
        current_model: &Model,
        active_plate: usize,
        selected_object: usize,
        selected_volume: usize,
    ) -> Option<ModelSnapshot> {
        let next = self.redo.pop()?;
        while self.undo.len() >= self.max_entries {
            self.undo.pop_front();
        }
        self.undo.push_back(ModelSnapshot {
            label: next.label.clone(),
            model: current_model.clone(),
            active_plate,
            selected_object,
            selected_volume,
        });
        Some(next)
    }

    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    pub fn undo_len(&self) -> usize {
        self.undo.len()
    }

    pub fn redo_len(&self) -> usize {
        self.redo.len()
    }

    pub fn undo_label(&self) -> Option<&str> {
        self.undo.back().map(|s| s.label.as_str())
    }

    pub fn redo_label(&self) -> Option<&str> {
        self.redo.last().map(|s| s.label.as_str())
    }

    pub fn clear(&mut self) {
        self.undo.clear();
        self.redo.clear();
    }
}
