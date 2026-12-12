//! Mutable overlays over immutable, validated SGBIN snapshots.
//!
//! The base scene is lifetime-bound to its backing byte slice or mmap. Runtime
//! edits live in a safe generational slot map and a separate stable-ID patch
//! table; the immutable snapshot is never modified.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::marker::PhantomData;

use crate::sgbin::{SceneGraphView, SgbinError, SgbinValueRef};
use crate::{ClassStateMap, NodeKind, Property, PropertyValue, ResolvedDocument, SceneNode};

/// A generational identifier for an overlay slot.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct OverlayId {
    index: u32,
    generation: u32,
}

impl OverlayId {
    /// Slot index.
    pub fn index(self) -> u32 {
        self.index
    }

    /// Generation counter.
    pub fn generation(self) -> u32 {
        self.generation
    }
}

struct Slot<V> {
    generation: u32,
    value: Option<V>,
}

/// Safe generational slot map used by runtime scene overlays.
pub struct SlotMap<K, V> {
    slots: Vec<Slot<V>>,
    free: Vec<u32>,
    length: usize,
    marker: PhantomData<fn() -> K>,
}

impl<V> Default for SlotMap<OverlayId, V> {
    fn default() -> Self {
        Self {
            slots: Vec::new(),
            free: Vec::new(),
            length: 0,
            marker: PhantomData,
        }
    }
}

impl<V> SlotMap<OverlayId, V> {
    /// Insert a value and return a generation-bound key.
    pub fn insert(&mut self, value: V) -> OverlayId {
        self.length += 1;
        if let Some(index) = self.free.pop() {
            let slot = &mut self.slots[index as usize];
            slot.value = Some(value);
            OverlayId {
                index,
                generation: slot.generation,
            }
        } else {
            let index = u32::try_from(self.slots.len()).expect("slot map index domain exhausted");
            self.slots.push(Slot {
                generation: 1,
                value: Some(value),
            });
            OverlayId {
                index,
                generation: 1,
            }
        }
    }

    /// Get a value only when both slot index and generation match.
    pub fn get(&self, id: OverlayId) -> Option<&V> {
        let slot = self.slots.get(id.index as usize)?;
        (slot.generation == id.generation).then_some(slot.value.as_ref()).flatten()
    }

    /// Get a mutable value only when both slot index and generation match.
    pub fn get_mut(&mut self, id: OverlayId) -> Option<&mut V> {
        let slot = self.slots.get_mut(id.index as usize)?;
        (slot.generation == id.generation)
            .then_some(slot.value.as_mut())
            .flatten()
    }

    /// Remove a value and invalidate the old generation.
    pub fn remove(&mut self, id: OverlayId) -> Option<V> {
        let slot = self.slots.get_mut(id.index as usize)?;
        if slot.generation != id.generation {
            return None;
        }
        let value = slot.value.take()?;
        self.length -= 1;
        if let Some(next_generation) = slot.generation.checked_add(1) {
            slot.generation = next_generation;
            self.free.push(id.index);
        }
        Some(value)
    }

    /// Number of occupied slots.
    pub fn len(&self) -> usize {
        self.length
    }

    /// Whether no slot is occupied.
    pub fn is_empty(&self) -> bool {
        self.length == 0
    }

    /// Whether the key identifies a current value.
    pub fn contains_key(&self, id: OverlayId) -> bool {
        self.get(id).is_some()
    }
}

/// A mutable node stored outside the immutable SGBIN base.
#[derive(Clone, Debug)]
pub struct OverlayNode {
    /// Stable identity. A replacement must retain the replaced base identity.
    pub stable_id: u32,
    /// Node kind.
    pub kind: NodeKind,
    /// Typed properties.
    pub properties: Vec<Property>,
    /// Ordered overlay children.
    pub children: Vec<OverlayId>,
}

impl OverlayNode {
    /// Construct an overlay node.
    pub fn new(stable_id: u32, kind: NodeKind) -> Self {
        Self {
            stable_id,
            kind,
            properties: Vec::new(),
            children: Vec::new(),
        }
    }

    /// Add or replace a property.
    pub fn set_property(&mut self, property: Property) {
        if let Some(existing) = self.properties.iter_mut().find(|entry| entry.key == property.key) {
            *existing = property;
        } else {
            self.properties.push(property);
            self.properties.sort_by(|left, right| left.key.cmp(&right.key));
        }
    }
}

/// A localized scene patch. Targets are stable node identities in the base
/// snapshot; child references are validated overlay handles.
#[derive(Clone, Debug, PartialEq)]
pub enum NodePatch {
    /// Replace the target node and its base subtree with an overlay node.
    Replace {
        /// Stable identity of the base node.
        target_stable_id: u32,
        /// Overlay replacement handle.
        replacement: OverlayId,
    },
    /// Hide the target node and its complete subtree.
    Hide {
        /// Stable identity of the base node.
        target_stable_id: u32,
    },
    /// Append overlay children after the target's existing base children.
    InsertChildren {
        /// Stable identity of the base parent.
        parent_stable_id: u32,
        /// Overlay child handles.
        children: Vec<OverlayId>,
    },
    /// Set or replace one typed property on a base node without mutating SGBIN.
    SetProperty {
        /// Stable identity of the base node.
        target_stable_id: u32,
        /// Typed property value.
        property: Property,
    },
}

#[derive(Clone, Debug, Default)]
struct PatchState {
    hidden: bool,
    replacement: Option<OverlayId>,
    inserted_children: Vec<OverlayId>,
    properties: BTreeMap<String, Property>,
}

/// A hybrid scene: immutable validated base plus mutable, generation-safe overlays.
pub struct HybridScene<'a> {
    base: SceneGraphView<'a>,
    overlays: SlotMap<OverlayId, OverlayNode>,
    patches: HashMap<u32, PatchState>,
}

impl<'a> HybridScene<'a> {
    /// Create a new mutable view over an immutable SGBIN base.
    pub fn new(base: SceneGraphView<'a>) -> Self {
        Self {
            base,
            overlays: SlotMap::default(),
            patches: HashMap::new(),
        }
    }

    /// Access the validated immutable base.
    pub fn base(&self) -> &SceneGraphView<'a> {
        &self.base
    }

    /// Access overlay slots.
    pub fn overlays(&self) -> &SlotMap<OverlayId, OverlayNode> {
        &self.overlays
    }

    /// Insert a new overlay node.
    pub fn insert_overlay(&mut self, node: OverlayNode) -> OverlayId {
        self.overlays.insert(node)
    }

    /// Remove an overlay node. References held by patches become invalid and
    /// are surfaced as a layout error rather than dereferenced.
    pub fn remove_overlay(&mut self, id: OverlayId) -> Option<OverlayNode> {
        self.overlays.remove(id)
    }

    /// Apply a single patch after validating all referenced IDs.
    pub fn apply_patch(&mut self, patch: NodePatch) -> Result<(), LayoutError> {
        match patch {
            NodePatch::Replace {
                target_stable_id,
                replacement,
            } => {
                self.require_base_node(target_stable_id)?;
                let overlay = self
                    .overlays
                    .get(replacement)
                    .ok_or(LayoutError::StaleOverlayId(replacement))?;
                if overlay.stable_id != target_stable_id {
                    return Err(LayoutError::ReplacementIdentityMismatch {
                        expected: target_stable_id,
                        actual: overlay.stable_id,
                    });
                }
                let state = self.patches.entry(target_stable_id).or_default();
                state.hidden = false;
                state.replacement = Some(replacement);
            },
            NodePatch::Hide { target_stable_id } => {
                self.require_base_node(target_stable_id)?;
                self.patches.entry(target_stable_id).or_default().hidden = true;
            },
            NodePatch::InsertChildren {
                parent_stable_id,
                children,
            } => {
                self.require_base_node(parent_stable_id)?;
                for child in &children {
                    if !self.overlays.contains_key(*child) {
                        return Err(LayoutError::StaleOverlayId(*child));
                    }
                }
                self.patches
                    .entry(parent_stable_id)
                    .or_default()
                    .inserted_children
                    .extend(children);
            },
            NodePatch::SetProperty {
                target_stable_id,
                property,
            } => {
                self.require_base_node(target_stable_id)?;
                if property.key.is_empty() {
                    return Err(LayoutError::InvalidTree);
                }
                self.patches
                    .entry(target_stable_id)
                    .or_default()
                    .properties
                    .insert(property.key.clone(), property);
            },
        }
        Ok(())
    }

    /// Convenience helper for Replace.
    pub fn replace(
        &mut self,
        target_stable_id: u32,
        replacement: OverlayId,
    ) -> Result<(), LayoutError> {
        self.apply_patch(NodePatch::Replace {
            target_stable_id,
            replacement,
        })
    }

    /// Convenience helper for Hide.
    pub fn hide(&mut self, target_stable_id: u32) -> Result<(), LayoutError> {
        self.apply_patch(NodePatch::Hide { target_stable_id })
    }

    /// Convenience helper for InsertChildren.
    pub fn insert_children(
        &mut self,
        parent_stable_id: u32,
        children: Vec<OverlayId>,
    ) -> Result<(), LayoutError> {
        self.apply_patch(NodePatch::InsertChildren {
            parent_stable_id,
            children,
        })
    }

    /// Set or replace a property on an immutable base node through its overlay patch.
    pub fn set_property(
        &mut self,
        target_stable_id: u32,
        property: Property,
    ) -> Result<(), LayoutError> {
        self.apply_patch(NodePatch::SetProperty {
            target_stable_id,
            property,
        })
    }

    /// Materialize a clean, validated document snapshot of the effective
    /// base-plus-overlay scene. The caller supplies the live shared signal
    /// samples and the precompiled class-state identities retained by the host.
    pub fn snapshot_document(
        &self,
        signal_values: &[f32],
        class_state_map: &ClassStateMap,
    ) -> Result<ResolvedDocument, LayoutError> {
        let flat = flatten_effective_scene(self)?;
        if flat.is_empty() {
            return Err(LayoutError::InvalidTree);
        }

        let mut document = ResolvedDocument::new();
        document.nodes.clear();
        document.nodes.reserve(flat.len());
        for node in &flat {
            document.nodes.push(SceneNode {
                stable_id: node.stable_id,
                kind: node.kind,
                properties: node.snapshot_properties.clone(),
                children: node.children.clone(),
            });
        }

        for index in 0..self.base.signal_count() {
            let mut signal = self.base.signal(index)?;
            if let Some(value) = signal_values.get(index) {
                if !value.is_finite() {
                    return Err(LayoutError::InvalidTree);
                }
                signal.current_value = *value;
            }
            document.signals.push(signal);
        }

        let stable_ids: HashSet<u32> = document.nodes.iter().map(|node| node.stable_id).collect();
        for binding in class_state_map.entries() {
            if !stable_ids.contains(&binding.stable_node_id) {
                continue;
            }
            if binding.signal_index as usize >= document.signals.len() {
                return Err(LayoutError::InvalidTree);
            }
            let mut snapshot_binding = binding.clone();
            snapshot_binding.enabled =
                document.signals[binding.signal_index as usize].current_value >= 0.5;
            document.class_state_map.insert(snapshot_binding);
        }

        document.check().map_err(|_| LayoutError::InvalidTree)?;
        Ok(document)
    }

    /// Read one effective property by dense immutable-base node index.
    ///
    /// The base record is O(1); the overlay patch is an expected O(1) hash lookup.
    /// This is used by the compositor bridge to sample only nodes which have
    /// registered dynamic properties, without flattening or relaying out the scene.
    pub fn base_node_property(
        &self,
        node_index: usize,
        key: &str,
    ) -> Result<Option<PropertyValue>, LayoutError> {
        let record = self.base.node(node_index)?;
        if let Some(patch) = self.patches.get(&record.stable_node_id) {
            if let Some(property) = patch.properties.get(key) {
                return Ok(Some(property.value.clone()));
            }
            if patch.hidden {
                return Ok(None);
            }
            if let Some(replacement_id) = patch.replacement {
                let overlay = self
                    .overlays
                    .get(replacement_id)
                    .ok_or(LayoutError::StaleOverlayId(replacement_id))?;
                return Ok(overlay
                    .properties
                    .iter()
                    .find(|property| property.key == key)
                    .map(|property| property.value.clone()));
            }
        }
        Ok(self.base.property(node_index, key)?.map(property_value_from_sgbin))
    }

    fn require_base_node(&self, stable_id: u32) -> Result<(), LayoutError> {
        for index in 0..self.base.node_count() {
            if self.base.node(index)?.stable_node_id == stable_id {
                return Ok(());
            }
        }
        Err(LayoutError::UnknownBaseNode(stable_id))
    }
}

/// Layout constraints propagated from parent to child.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Constraints {
    /// Minimum width in logical units.
    pub min_width: f32,
    /// Maximum width in logical units.
    pub max_width: f32,
    /// Minimum height in logical units.
    pub min_height: f32,
    /// Maximum height in logical units.
    pub max_height: f32,
}

impl Constraints {
    /// Create viewport constraints.
    pub fn new(max_width: f32, max_height: f32) -> Self {
        Self {
            min_width: 0.0,
            max_width,
            min_height: 0.0,
            max_height,
        }
    }

    /// Create unconstrained finite layout bounds.
    pub fn unbounded() -> Self {
        Self {
            min_width: 0.0,
            max_width: f32::MAX,
            min_height: 0.0,
            max_height: f32::MAX,
        }
    }
}

impl Default for Constraints {
    fn default() -> Self {
        Self::new(1024.0, 768.0)
    }
}

/// A layout rectangle. Child x/y coordinates are relative to their parent.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct LayoutBox {
    /// Local x coordinate.
    pub x: f32,
    /// Local y coordinate.
    pub y: f32,
    /// Resolved width.
    pub width: f32,
    /// Resolved height.
    pub height: f32,
}

/// A layout error that must not be hidden by fallback geometry.
#[derive(Clone, Debug, PartialEq)]
pub enum LayoutError {
    /// A base SGBIN validation or accessor failure.
    Sgbin(String),
    /// A stable base node identity was not found.
    UnknownBaseNode(u32),
    /// Overlay handle is stale or already removed.
    StaleOverlayId(OverlayId),
    /// Replacement identity does not match the base identity.
    ReplacementIdentityMismatch { expected: u32, actual: u32 },
    /// Overlay tree contains a cycle or reused handle.
    OverlayCycle(OverlayId),
    /// Two effective nodes have the same stable identity.
    DuplicateStableNodeId(u32),
    /// Child relation is malformed.
    InvalidTree,
}

impl From<SgbinError> for LayoutError {
    fn from(error: SgbinError) -> Self {
        Self::Sgbin(error.to_string())
    }
}

/// Result of the two-pass hybrid layout. Boxes and stable IDs are aligned by index.
#[derive(Clone, Debug, Default)]
pub struct HybridLayoutResult {
    /// Local layout boxes, in effective preorder.
    pub boxes: Vec<LayoutBox>,
    /// Stable node identities parallel to boxes.
    pub stable_node_ids: Vec<u32>,
    /// Parent index for each node in effective preorder.
    pub parent_indices: Vec<Option<usize>>,
    /// Stacking z value parallel to each node.
    pub z_values: Vec<i32>,
    /// Whether each node clips descendant hit testing.
    pub clip_flags: Vec<bool>,
    /// Whether each node participates in layout and hit testing.
    pub visible: Vec<bool>,
    /// Node kinds parallel to the layout boxes.
    pub kinds: Vec<NodeKind>,
    /// Effective property snapshots parallel to the layout boxes.
    /// These are decoded from validated SGBIN plus scene overlays in preorder.
    pub properties: Vec<Vec<Property>>,
    /// Number of effective nodes visited.
    pub nodes_visited: usize,
    /// Nodes processed in constraints-down pass.
    pub constraints_pass_nodes: usize,
    /// Nodes processed in sizes-up pass.
    pub sizes_pass_nodes: usize,
    /// Error, if the effective scene or constraints were invalid.
    pub error: Option<LayoutError>,
}

#[derive(Clone, Debug)]
enum LayoutValue {
    Number(f32),
    Percent(f32),
    Text(String),
    Bool(bool),
}

#[derive(Clone, Debug)]
struct FlatNode {
    stable_id: u32,
    kind: NodeKind,
    properties: BTreeMap<String, LayoutValue>,
    parent: Option<usize>,
    children: Vec<usize>,
    constraints: Constraints,
    rect: LayoutBox,
    subtree_size: usize,
    snapshot_properties: Vec<Property>,
}

impl FlatNode {
    fn new(
        stable_id: u32,
        kind: NodeKind,
        properties: BTreeMap<String, LayoutValue>,
        parent: Option<usize>,
    ) -> Self {
        Self {
            stable_id,
            kind,
            properties,
            parent,
            children: Vec::new(),
            constraints: Constraints::unbounded(),
            rect: LayoutBox::default(),
            subtree_size: 1,
            snapshot_properties: Vec::new(),
        }
    }

    fn number(&self, name: &str) -> Option<f32> {
        match self.properties.get(name) {
            Some(LayoutValue::Number(value)) => Some(*value),
            Some(LayoutValue::Text(value)) => parse_css_number(value),
            _ => None,
        }
    }

    fn dimension(&self, name: &str, percent_base: f32) -> Option<f32> {
        match self.properties.get(name) {
            Some(LayoutValue::Number(value)) => Some(*value),
            Some(LayoutValue::Percent(value)) => Some(percent_base * *value),
            Some(LayoutValue::Text(value)) => parse_css_number(value),
            _ => None,
        }
    }

    fn text(&self, name: &str) -> Option<&str> {
        match self.properties.get(name) {
            Some(LayoutValue::Text(value)) => Some(value),
            _ => None,
        }
    }

    fn bool(&self, name: &str) -> Option<bool> {
        match self.properties.get(name) {
            Some(LayoutValue::Bool(value)) => Some(*value),
            Some(LayoutValue::Text(value)) if name == "display" => Some(value != "none"),
            Some(LayoutValue::Text(value)) if name == "visibility" => Some(value != "hidden"),
            _ => None,
        }
    }
}

#[derive(Clone, Copy)]
enum Task {
    Base { index: usize, parent: Option<usize> },
    Overlay { id: OverlayId, parent: Option<usize> },
    Finalize { index: usize },
}

/// Compute layout over the effective immutable-base-plus-overlay tree.
///
/// The first pass propagates constraints and records each node's precomputed
/// subtree size. The reverse preorder second pass measures content and places
/// each node's children in parent-relative coordinates. The complexity is
/// O(N + E) in effective nodes and edges; text measurement is O(C).
pub fn compute_layout_hybrid(
    scene: &HybridScene<'_>,
    constraints: Constraints,
) -> HybridLayoutResult {
    let mut result = HybridLayoutResult::default();
    let mut flat = match flatten_effective_scene(scene) {
        Ok(nodes) => nodes,
        Err(error) => {
            result.error = Some(error);
            return result;
        },
    };
    if flat.is_empty() {
        result.error = Some(LayoutError::InvalidTree);
        return result;
    }

    // Pass 1: preorder constraints propagation; subtree_size is computed once
    // while the preorder parent/child relation is already in hand.
    flat[0].constraints = constraints;
    for index in 0..flat.len() {
        let parent_constraints = flat[index].constraints;
        let explicit_width = flat[index].dimension("width", parent_constraints.max_width);
        let explicit_height = flat[index].dimension("height", parent_constraints.max_height);
        let child_constraints = Constraints {
            min_width: 0.0,
            max_width: explicit_width
                .filter(|value| *value >= 0.0)
                .unwrap_or(parent_constraints.max_width)
                .min(parent_constraints.max_width),
            min_height: 0.0,
            max_height: explicit_height
                .filter(|value| *value >= 0.0)
                .unwrap_or(parent_constraints.max_height)
                .min(parent_constraints.max_height),
        };
        let children = flat[index].children.clone();
        for child in children {
            flat[child].constraints = child_constraints;
        }
        if flat[index].subtree_size == 0 {
            result.error = Some(LayoutError::InvalidTree);
            return result;
        }
        result.constraints_pass_nodes += 1;
    }

    // Pass 2: reverse preorder guarantees children have been measured before
    // their parent. A parent lays out its immediate children once.
    for index in (0..flat.len()).rev() {
        let child_indices = flat[index].children.clone();
        let kind = flat[index].kind;
        let gap = flat[index].number("gap").unwrap_or(0.0).max(0.0);
        let row_gap = flat[index].number("row-gap").unwrap_or(gap).max(0.0);
        let column_gap = flat[index].number("column-gap").unwrap_or(gap).max(0.0);
        let columns = flat[index]
            .text("grid-template-columns")
            .or_else(|| flat[index].text("css.grid-template-columns"))
            .map(|value| value.split_ascii_whitespace().count().max(1))
            .or_else(|| flat[index].number("columns").map(|value| value.max(1.0) as usize))
            .unwrap_or(2);

        let child_sizes: Vec<(f32, f32)> = child_indices
            .iter()
            .map(|child| (flat[*child].rect.width, flat[*child].rect.height))
            .collect();

        let (measured_width, measured_height) = measure_node(
            &flat[index],
            &child_sizes,
            row_gap,
            column_gap,
            columns,
        );
        let width = clamp_dimension(
            flat[index].dimension("width", flat[index].constraints.max_width).unwrap_or(measured_width),
            flat[index].constraints.min_width,
            flat[index].constraints.max_width,
        );
        let height = clamp_dimension(
            flat[index].dimension("height", flat[index].constraints.max_height).unwrap_or(measured_height),
            flat[index].constraints.min_height,
            flat[index].constraints.max_height,
        );
        flat[index].rect.width = width;
        flat[index].rect.height = height;

        let mut cursor_x = 0.0_f32;
        let mut cursor_y = 0.0_f32;
        if kind == NodeKind::Grid {
            let row_count = child_indices.len().div_ceil(columns.max(1));
            let mut row_heights = vec![0.0_f32; row_count];
            for (position, (_, child_height)) in child_sizes.iter().enumerate() {
                let row = position / columns.max(1);
                row_heights[row] = row_heights[row].max(*child_height);
            }
            let mut row_offsets = vec![0.0_f32; row_count];
            for row in 1..row_count {
                row_offsets[row] = row_offsets[row - 1] + row_heights[row - 1] + row_gap;
            }
            let cell_width = (width - column_gap * columns.saturating_sub(1) as f32)
                / columns.max(1) as f32;
            for (position, child) in child_indices.iter().enumerate() {
                let column = position % columns.max(1);
                let row = position / columns.max(1);
                flat[*child].rect.x = column as f32 * (cell_width + column_gap);
                flat[*child].rect.y = row_offsets[row];
                flat[*child].rect.width = flat[*child].rect.width.min(cell_width);
            }
        } else {
            for child in &child_indices {
                match kind {
                    NodeKind::Row => {
                        flat[*child].rect.x = cursor_x;
                        flat[*child].rect.y = 0.0;
                        cursor_x += flat[*child].rect.width + gap;
                    },
                    _ => {
                        flat[*child].rect.x = 0.0;
                        flat[*child].rect.y = cursor_y;
                        cursor_y += flat[*child].rect.height + gap;
                    },
                }
            }
        }
        result.sizes_pass_nodes += 1;
    }

    result.nodes_visited = flat.len();
    result.stable_node_ids = flat.iter().map(|node| node.stable_id).collect();
    result.parent_indices = flat.iter().map(|node| node.parent).collect();
    result.z_values = flat
        .iter()
        .map(|node| node.number("z").unwrap_or(0.0).clamp(i32::MIN as f32, i32::MAX as f32) as i32)
        .collect();
    result.clip_flags = flat.iter().map(|node| node.properties.contains_key("clip.overflow")).collect();
    result.visible = flat
        .iter()
        .map(|node| {
            node.bool("visible") != Some(false)
                && node.bool("display") != Some(false)
                && node.bool("visibility") != Some(false)
        })
        .collect();
    result.kinds = flat.iter().map(|node| node.kind).collect();
    result.properties = flat.iter().map(|node| node.snapshot_properties.clone()).collect();
    result.boxes = flat.iter().map(|node| node.rect).collect();
    result
}

/// Convenience API for a resolved document which serializes and validates a
/// temporary immutable SGBIN snapshot before computing its layout.
pub fn compute_layout(
    document: &ResolvedDocument,
    constraints: Constraints,
) -> HybridLayoutResult {
    let bytes = match document.write_sgbin() {
        Ok(bytes) => bytes,
        Err(error) => {
            return HybridLayoutResult {
                error: Some(LayoutError::Sgbin(error.to_string())),
                ..HybridLayoutResult::default()
            };
        },
    };
    let view = match SceneGraphView::parse_zero_copy(&bytes) {
        Ok(view) => view,
        Err(error) => {
            return HybridLayoutResult {
                error: Some(LayoutError::Sgbin(error.to_string())),
                ..HybridLayoutResult::default()
            };
        },
    };
    let scene = HybridScene::new(view);
    compute_layout_hybrid(&scene, constraints)
}

fn flatten_effective_scene(scene: &HybridScene<'_>) -> Result<Vec<FlatNode>, LayoutError> {
    let mut flat: Vec<FlatNode> = Vec::new();
    let mut stack = vec![Task::Base { index: 0, parent: None }];
    let mut stable_ids = HashSet::new();
    let mut overlay_ids = HashSet::new();

    while let Some(task) = stack.pop() {
        match task {
            Task::Base { index, parent } => {
                let record = scene.base.node(index)?;
                let patch = scene.patches.get(&record.stable_node_id);
                if patch.is_some_and(|patch| patch.hidden) {
                    continue;
                }
                if let Some(replacement) = patch.and_then(|patch| patch.replacement) {
                    stack.push(Task::Overlay { id: replacement, parent });
                    continue;
                }

                if !stable_ids.insert(record.stable_node_id) {
                    return Err(LayoutError::DuplicateStableNodeId(record.stable_node_id));
                }
                let node_index = flat.len();
                let mut properties = read_base_properties(&scene.base, index)?;
                let mut snapshot_properties = scene.base.properties(index)?;
                if let Some(patch) = patch {
                    for (key, property) in &patch.properties {
                        properties.insert(key.clone(), layout_value(&property.value));
                        set_snapshot_property(&mut snapshot_properties, property.clone());
                    }
                }
                let mut node = FlatNode::new(
                    record.stable_node_id,
                    record.kind,
                    properties,
                    parent,
                );
                node.snapshot_properties = snapshot_properties;
                if let Some(parent) = parent {
                    flat[parent].children.push(node_index);
                }
                flat.push(node);

                let mut tasks = Vec::new();
                for child in scene.base.children(index)? {
                    tasks.push(Task::Base {
                        index: child as usize,
                        parent: Some(node_index),
                    });
                }
                if let Some(patch) = patch {
                    for child in &patch.inserted_children {
                        tasks.push(Task::Overlay {
                            id: *child,
                            parent: Some(node_index),
                        });
                    }
                }
                // Finalize executes after all children and descendants. It
                // precomputes the subtree cardinality once for this node.
                stack.push(Task::Finalize { index: node_index });
                for child in tasks.into_iter().rev() {
                    stack.push(child);
                }
            },
            Task::Overlay { id, parent } => {
                if !overlay_ids.insert(id) {
                    return Err(LayoutError::OverlayCycle(id));
                }
                let overlay = scene
                    .overlays
                    .get(id)
                    .ok_or(LayoutError::StaleOverlayId(id))?;
                if overlay.stable_id == 0 || !stable_ids.insert(overlay.stable_id) {
                    return Err(LayoutError::DuplicateStableNodeId(overlay.stable_id));
                }
                let node_index = flat.len();
                let properties = overlay
                    .properties
                    .iter()
                    .map(|property| (property.key.clone(), layout_value(&property.value)))
                    .collect();
                let children = overlay.children.clone();
                let mut node = FlatNode::new(overlay.stable_id, overlay.kind, properties, parent);
                node.snapshot_properties = overlay.properties.clone();
                flat.push(node);
                if let Some(parent) = parent {
                    flat[parent].children.push(node_index);
                }
                stack.push(Task::Finalize { index: node_index });
                for child in children.into_iter().rev() {
                    stack.push(Task::Overlay {
                        id: child,
                        parent: Some(node_index),
                    });
                }
            },
            Task::Finalize { index } => {
                let children = flat[index].children.clone();
                let mut subtree_size = 1_usize;
                for child in children {
                    subtree_size = subtree_size
                        .checked_add(flat[child].subtree_size)
                        .ok_or(LayoutError::InvalidTree)?;
                }
                flat[index].subtree_size = subtree_size;
            },
        }
    }

    if flat.is_empty() || flat[0].kind != NodeKind::Root {
        return Err(LayoutError::InvalidTree);
    }
    Ok(flat)
}

fn property_value_from_sgbin(value: SgbinValueRef<'_>) -> PropertyValue {
    match value {
        SgbinValueRef::Bool(value) => PropertyValue::Bool(value),
        SgbinValueRef::I64(value) => PropertyValue::I64(value),
        SgbinValueRef::F32(value) => PropertyValue::F32(value),
        SgbinValueRef::String(value) => PropertyValue::String(value.to_owned()),
        SgbinValueRef::NodeRef(value) => PropertyValue::NodeRef(value),
        SgbinValueRef::Null => PropertyValue::Null,
        SgbinValueRef::ColorRGBA8(value) => PropertyValue::ColorRGBA8(value),
        SgbinValueRef::LengthU(value) => PropertyValue::LengthU(value),
        SgbinValueRef::PercentF32(value) => PropertyValue::PercentF32(value),
        SgbinValueRef::DurationMs(value) => PropertyValue::DurationMs(value),
        SgbinValueRef::AngleRadF32(value) => PropertyValue::AngleRadF32(value),
        SgbinValueRef::GridTrackFrF32(value) => PropertyValue::GridTrackFrF32(value),
        SgbinValueRef::SignalRef(value) => PropertyValue::SignalRef(value),
    }
}

fn set_snapshot_property(properties: &mut Vec<Property>, property: Property) {
    match properties.binary_search_by(|existing| existing.key.cmp(&property.key)) {
        Ok(index) => properties[index] = property,
        Err(index) => properties.insert(index, property),
    }
}

fn read_base_properties(
    view: &SceneGraphView<'_>,
    index: usize,
) -> Result<BTreeMap<String, LayoutValue>, LayoutError> {
    let mut properties = BTreeMap::new();
    for key in [
        "width", "height", "min-width", "min-height", "max-width", "max-height",
        "gap", "row-gap", "column-gap", "columns", "grid-template-columns",
        "text", "font-size", "css.font-size", "class", "align", "pack", "display",
        "css.grid-template-columns", "css.grid-template-rows",
        "z", "clip.overflow", "visible", "visibility", "transform", "opacity",
    ] {
        if let Some(value) = view.property(index, key)? {
            properties.insert(key.to_owned(), value_to_layout(value));
        }
    }
    Ok(properties)
}

fn value_to_layout(value: SgbinValueRef<'_>) -> LayoutValue {
    match value {
        SgbinValueRef::F32(value)
        | SgbinValueRef::LengthU(value)
        | SgbinValueRef::AngleRadF32(value)
        | SgbinValueRef::GridTrackFrF32(value) => LayoutValue::Number(value),
        SgbinValueRef::PercentF32(value) => LayoutValue::Percent(value),
        SgbinValueRef::I64(value) => LayoutValue::Number(value as f32),
        SgbinValueRef::DurationMs(value) => LayoutValue::Number(value as f32),
        SgbinValueRef::String(value) => LayoutValue::Text(value.to_owned()),
        SgbinValueRef::Bool(value) => LayoutValue::Bool(value),
        SgbinValueRef::NodeRef(value) | SgbinValueRef::SignalRef(value) => {
            LayoutValue::Number(value as f32)
        },
        SgbinValueRef::ColorRGBA8(_) | SgbinValueRef::Null => LayoutValue::Text(String::new()),
    }
}

fn layout_value(value: &PropertyValue) -> LayoutValue {
    match value {
        PropertyValue::Bool(value) => LayoutValue::Bool(*value),
        PropertyValue::I64(value) => LayoutValue::Number(*value as f32),
        PropertyValue::F32(value)
        | PropertyValue::LengthU(value)
        | PropertyValue::AngleRadF32(value)
        | PropertyValue::GridTrackFrF32(value) => LayoutValue::Number(*value),
        PropertyValue::PercentF32(value) => LayoutValue::Percent(*value),
        PropertyValue::String(value) => LayoutValue::Text(value.clone()),
        PropertyValue::DurationMs(value) => LayoutValue::Number(*value as f32),
        PropertyValue::ColorRGBA8(_) | PropertyValue::NodeRef(_) | PropertyValue::SignalRef(_) | PropertyValue::Null => {
            LayoutValue::Text(String::new())
        },
    }
}

fn measure_node(
    node: &FlatNode,
    children: &[(f32, f32)],
    row_gap: f32,
    column_gap: f32,
    columns: usize,
) -> (f32, f32) {
    if node.bool("visible") == Some(false) {
        return (0.0, 0.0);
    }
    if node.kind == NodeKind::Text || node.kind == NodeKind::Run {
        let text = node.text("text").unwrap_or("");
        let font_size = node.number("font-size").unwrap_or(16.0).max(1.0);
        return ((text.chars().count() as f32 * font_size * 0.5).max(1.0), font_size * 1.25);
    }
    if node.kind == NodeKind::Image || node.kind == NodeKind::Svg {
        return (node.number("width").unwrap_or(64.0), node.number("height").unwrap_or(48.0));
    }
    if node.kind == NodeKind::Input {
        return (node.number("width").unwrap_or(180.0), node.number("height").unwrap_or(36.0));
    }
    if node.kind == NodeKind::Button {
        let text = node.text("text").unwrap_or("");
        return (node.number("width").unwrap_or((text.chars().count() as f32 * 8.0 + 32.0).max(72.0)), node.number("height").unwrap_or(36.0));
    }
    match node.kind {
        NodeKind::Row => (
            children.iter().map(|entry| entry.0).sum::<f32>()
                + row_gap * children.len().saturating_sub(1) as f32,
            children.iter().map(|entry| entry.1).fold(0.0, f32::max),
        ),
        NodeKind::Grid => {
            let rows = children.len().div_ceil(columns.max(1));
            let cell_width = children.iter().map(|entry| entry.0).fold(0.0, f32::max);
            let cell_height = children.iter().map(|entry| entry.1).fold(0.0, f32::max);
            (
                cell_width * columns as f32 + column_gap * columns.saturating_sub(1) as f32,
                cell_height * rows as f32 + row_gap * rows.saturating_sub(1) as f32,
            )
        },
        _ => (
            children.iter().map(|entry| entry.0).fold(0.0, f32::max),
            children.iter().map(|entry| entry.1).sum::<f32>()
                + row_gap * children.len().saturating_sub(1) as f32,
        ),
    }
}

fn parse_css_number(value: &str) -> Option<f32> {
    let trimmed = value.trim().trim_end_matches("px").trim_end_matches('%');
    trimmed.parse::<f32>().ok().filter(|value| value.is_finite())
}

fn clamp_dimension(value: f32, minimum: f32, maximum: f32) -> f32 {
    if !value.is_finite() {
        return 0.0;
    }
    value.max(minimum.max(0.0)).min(maximum.max(minimum).max(0.0))
}

#[cfg(test)]
mod tests {
    use crate::{NodeKind, Property, PropertyValue, ResolvedDocument, SceneNode};

    use super::{
        compute_layout_hybrid, Constraints, HybridScene, LayoutError, NodePatch, OverlayNode,
        SceneGraphView, SlotMap,
    };

    fn base_bytes() -> Vec<u8> {
        let mut document = ResolvedDocument::new();
        let mut first = SceneNode::new(2, NodeKind::Col);
        first.set_property(Property::new("height", PropertyValue::LengthU(40.0)));
        let mut text = SceneNode::new(3, NodeKind::Text);
        text.set_property(Property::new("text", PropertyValue::String("base".into())));
        first.children.push(2);
        document.nodes[0].children.push(1);
        document.nodes.push(first);
        document.nodes.push(text);
        document.write_sgbin().expect("valid base scene")
    }

    #[test]
    fn slot_map_rejects_stale_generations_after_reuse() {
        let mut slots = SlotMap::<super::OverlayId, String>::default();
        let old = slots.insert("old".into());
        assert_eq!(slots.remove(old).as_deref(), Some("old"));
        let new = slots.insert("new".into());
        assert_eq!(old.index(), new.index());
        assert_ne!(old.generation(), new.generation());
        assert!(slots.get(old).is_none());
        assert_eq!(slots.get(new).map(String::as_str), Some("new"));
    }

    #[test]
    fn hybrid_scene_insert_hide_and_replace_are_effective() {
        let bytes = base_bytes();
        let view = SceneGraphView::parse_zero_copy(&bytes).expect("validated bytes");
        let mut scene = HybridScene::new(view);
        let mut extra = OverlayNode::new(10, NodeKind::Button);
        extra.set_property(Property::new("width", PropertyValue::LengthU(80.0)));
        let extra_id = scene.insert_overlay(extra);
        scene.insert_children(1, vec![extra_id]).expect("insert child");
        let layout = compute_layout_hybrid(&scene, Constraints::new(640.0, 480.0));
        assert_eq!(layout.error, None);
        assert!(layout.stable_node_ids.contains(&10));

        scene.hide(2).expect("hide base row");
        let hidden = compute_layout_hybrid(&scene, Constraints::new(640.0, 480.0));
        assert!(!hidden.stable_node_ids.contains(&2));
        assert!(!hidden.stable_node_ids.contains(&3));

        let mut replacement = OverlayNode::new(2, NodeKind::Row);
        replacement.set_property(Property::new("width", PropertyValue::LengthU(120.0)));
        let replacement_id = scene.insert_overlay(replacement);
        scene.replace(2, replacement_id).expect("replace base row");
        let replaced = compute_layout_hybrid(&scene, Constraints::new(640.0, 480.0));
        assert!(replaced.stable_node_ids.contains(&2));
        assert!(!replaced.stable_node_ids.contains(&3));
    }

    #[test]
    fn replacement_identity_and_overlay_generation_are_enforced() {
        let bytes = base_bytes();
        let view = SceneGraphView::parse_zero_copy(&bytes).expect("validated bytes");
        let mut scene = HybridScene::new(view);
        let wrong = scene.insert_overlay(OverlayNode::new(999, NodeKind::Col));
        assert!(matches!(
            scene.apply_patch(NodePatch::Replace { target_stable_id: 2, replacement: wrong }),
            Err(LayoutError::ReplacementIdentityMismatch { .. })
        ));
        assert!(scene.remove_overlay(wrong).is_some());
        assert!(matches!(
            scene.insert_children(1, vec![wrong]),
            Err(LayoutError::StaleOverlayId(_))
        ));
    }

    #[test]
    fn layout_runs_exactly_two_node_passes() {
        let bytes = base_bytes();
        let view = SceneGraphView::parse_zero_copy(&bytes).expect("validated bytes");
        let scene = HybridScene::new(view);
        let result = compute_layout_hybrid(&scene, Constraints::new(600.0, 400.0));
        assert_eq!(result.error, None);
        assert_eq!(result.constraints_pass_nodes, result.nodes_visited);
        assert_eq!(result.sizes_pass_nodes, result.nodes_visited);
        assert_eq!(result.boxes.len(), result.nodes_visited);
    }
}
