//! Native projections built only from the validated UIAI scene and layout.
#![forbid(unsafe_code)]

use std::collections::{HashMap, HashSet};
use std::ops::Range;

use accesskit::{Invalid, Node as AccessNode, NodeId, Rect as AccessRect, Role, Toggled, TreeId, TreeInfo, TreeUpdate};

use crate::hybrid_scene::{HybridLayoutResult, HybridScene, LayoutBox};
use crate::js_bridge::{absolute_layout_boxes, EventDispatch, InputEventKind};
use crate::paint_emitter::{PaintOp, PaintOpcode};
use crate::{NodeKind, Property, PropertyValue};

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct TextBounds {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl From<LayoutBox> for TextBounds {
    fn from(value: LayoutBox) -> Self {
        Self { x: value.x, y: value.y, width: value.width, height: value.height }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TextNodeSpan {
    pub byte_start: usize,
    pub byte_end: usize,
    pub node_idx: usize,
    pub is_block_boundary: bool,
    pub bounds: TextBounds,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SearchMatch {
    pub byte_start: usize,
    pub byte_end: usize,
    pub node_indices: Vec<usize>,
    pub bounds: Vec<TextBounds>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TranslatableUnit {
    pub node_idx: usize,
    pub stable_node_id: u32,
    pub source_text: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TranslationPatch {
    pub node_idx: usize,
    pub translated_text: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TextPropertyPatch {
    pub node_idx: usize,
    pub stable_node_id: u32,
    pub value: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct FlatTextIndex {
    pub full_text: String,
    pub spans: Vec<TextNodeSpan>,
    selected_range: Option<Range<usize>>,
    stable_node_ids: Vec<u32>,
}

impl FlatTextIndex {
    /// Build in effective preorder. Text offsets are byte offsets into valid UTF-8.
    pub fn from_layout(layout: &HybridLayoutResult) -> Self {
        let absolute = absolute_layout_boxes(layout);
        let count = layout.properties.len()
            .min(layout.stable_node_ids.len())
            .min(layout.kinds.len())
            .min(layout.visible.len())
            .min(layout.parent_indices.len())
            .min(absolute.len());
        let mut result = Self {
            full_text: String::new(),
            spans: Vec::new(),
            selected_range: None,
            stable_node_ids: layout.stable_node_ids.clone(),
        };
        // Because the input is effective preorder, each node's nearest block
        // ancestor is inherited from its already-visited parent. This keeps the
        // index construction linear rather than walking ancestors per text node.
        let mut block_owners = vec![None; count];
        let effective_visible = effective_visibility(layout, count);
        let mut previous_block: Option<usize> = None;

        for node_idx in 0..count {
            let properties = &layout.properties[node_idx];
            let tag = string_property(properties, "tag").unwrap_or_default();
            let parent_block = layout.parent_indices[node_idx]
                .and_then(|parent| block_owners.get(parent).copied().flatten());
            let block_key = if is_block_tag(tag) {
                Some(node_idx)
            } else {
                parent_block
            };
            block_owners[node_idx] = block_key;

            if !effective_visible[node_idx] || layout.kinds[node_idx] == NodeKind::Spacer {
                continue;
            }
            let Some(text) = string_property(properties, "text") else {
                continue;
            };
            if text.is_empty() {
                continue;
            }

            let block_boundary = block_key.is_some() && block_key != previous_block;
            if block_boundary && !result.full_text.is_empty() && !result.full_text.ends_with('\n') {
                result.full_text.push('\n');
            }

            let byte_start = result.full_text.len();
            result.full_text.push_str(text);
            let byte_end = result.full_text.len();
            result.spans.push(TextNodeSpan {
                byte_start,
                byte_end,
                node_idx,
                is_block_boundary: block_boundary,
                bounds: TextBounds {
                    x: absolute[node_idx].x,
                    y: absolute[node_idx].y,
                    width: absolute[node_idx].w,
                    height: absolute[node_idx].h,
                },
            });
            previous_block = block_key;
        }
        result
    }

    /// Find UTF-8-safe matches, including matches spanning adjacent inline nodes.
    pub fn find_matches(&self, query: &str, case_sensitive: bool) -> Vec<SearchMatch> {
        if query.is_empty() || self.full_text.is_empty() {
            return Vec::new();
        }
        let ranges = if case_sensitive {
            find_byte_ranges(&self.full_text, query)
        } else {
            find_casefold_ranges(&self.full_text, query)
        };

        ranges.into_iter().map(|(byte_start, byte_end)| {
            let mut node_indices = Vec::new();
            let mut bounds = Vec::new();
            for span in &self.spans {
                if span.byte_start < byte_end && byte_start < span.byte_end
                    && !node_indices.contains(&span.node_idx)
                {
                    node_indices.push(span.node_idx);
                    bounds.push(span.bounds);
                }
            }
            SearchMatch { byte_start, byte_end, node_indices, bounds }
        }).collect()
    }

    /// Build highlight PaintOps for the host to append to the current WR stream.
    /// This path is compositor-only and does not request layout.
    pub fn highlight_paint_ops(&self, matches: &[SearchMatch]) -> Vec<PaintOp> {
        let mut ops = Vec::new();
        for found in matches {
            for (position, bounds) in found.bounds.iter().enumerate() {
                if bounds.width <= 0.0 || bounds.height <= 0.0 {
                    continue;
                }
                let node_idx = found.node_indices.get(position).copied().unwrap_or_default();
                let mut op = PaintOp::new(
                    PaintOpcode::DrawRect, 0,
                    u32::try_from(node_idx).unwrap_or(u32::MAX),
                    0, [bounds.x, bounds.y, bounds.width, bounds.height],
                );
                op.set_color_rgba8([255, 213, 0, 112]);
                ops.push(op);
            }
        }
        ops
    }

    /// Select between the text nodes at (or nearest to) two viewport positions.
    /// The current layout contract is box-granular; it does not expose glyph-cluster
    /// rectangles, so this method intentionally selects whole text nodes.
    pub fn select_range(&mut self, start_xy: (f32, f32), end_xy: (f32, f32)) -> Option<Range<usize>> {
        let first = self.nearest_span(start_xy)?;
        let last = self.nearest_span(end_xy)?;
        let low = first.min(last);
        let high = first.max(last);
        let range = self.spans[low].byte_start..self.spans[high].byte_end;
        self.selected_range = Some(range.clone());
        Some(range)
    }

    /// Return selected text with line feeds only at block boundaries.
    pub fn copy_selected_text(&self) -> Option<String> {
        self.full_text.get(self.selected_range.clone()?).map(str::to_owned)
    }

    pub fn extract_translatable_units(&self) -> Vec<TranslatableUnit> {
        self.spans.iter().filter_map(|span| {
            Some(TranslatableUnit {
                node_idx: span.node_idx,
                stable_node_id: *self.stable_node_ids.get(span.node_idx)?,
                source_text: self.full_text.get(span.byte_start..span.byte_end)?.to_owned(),
            })
        }).collect()
    }

    /// Apply translated text to the index and return safe scene property patches.
    /// No node is inserted, removed, reparented, or assigned a new stable identity.
    pub fn apply_translations(
        &mut self,
        patches: &[TranslationPatch],
    ) -> Result<Vec<TextPropertyPatch>, ProjectionError> {
        let mut by_node = HashMap::with_capacity(patches.len());
        for patch in patches {
            if by_node.insert(patch.node_idx, patch.translated_text.as_str()).is_some() {
                return Err(ProjectionError::DuplicatePatch(patch.node_idx));
            }
            if !self.spans.iter().any(|span| span.node_idx == patch.node_idx) {
                return Err(ProjectionError::UnknownTextNode(patch.node_idx));
            }
        }

        let mut output = String::new();
        let mut updated_spans = Vec::with_capacity(self.spans.len());
        let mut property_patches = Vec::with_capacity(patches.len());
        for span in &self.spans {
            let source = self.full_text.get(span.byte_start..span.byte_end)
                .ok_or(ProjectionError::InvalidTextRange)?;
            let translated = by_node.get(&span.node_idx).copied().unwrap_or(source);
            if span.is_block_boundary && !output.is_empty() && !output.ends_with('\n') {
                output.push('\n');
            }
            let byte_start = output.len();
            output.push_str(translated);
            let byte_end = output.len();
            updated_spans.push(TextNodeSpan { byte_start, byte_end, ..*span });
            if by_node.contains_key(&span.node_idx) {
                let stable_node_id = *self.stable_node_ids.get(span.node_idx)
                    .ok_or(ProjectionError::UnknownTextNode(span.node_idx))?;
                property_patches.push(TextPropertyPatch {
                    node_idx: span.node_idx,
                    stable_node_id,
                    value: translated.to_owned(),
                });
            }
        }
        self.full_text = output;
        self.spans = updated_spans;
        self.selected_range = None;
        Ok(property_patches)
    }

    /// Apply translations to both the local text index and the scene's safe
    /// overlay property table. This changes only the existing "text" property.
    pub fn apply_translations_to_scene(
        &mut self,
        scene: &mut HybridScene<'_>,
        patches: &[TranslationPatch],
    ) -> Result<Vec<TextPropertyPatch>, ProjectionError> {
        let mut candidate = self.clone();
        let property_patches = candidate.apply_translations(patches)?;

        // Validate every target before mutating any scene property.
        for patch in &property_patches {
            let exists = (0..scene.base().node_count()).any(|index| {
                scene.base().node(index).is_ok_and(|node| node.stable_node_id == patch.stable_node_id)
            });
            if !exists {
                return Err(ProjectionError::ScenePatchFailed(patch.stable_node_id));
            }
        }

        for patch in &property_patches {
            scene.set_property(
                patch.stable_node_id,
                Property::new("text", PropertyValue::String(patch.value.clone())),
            ).map_err(|_| ProjectionError::ScenePatchFailed(patch.stable_node_id))?;
        }

        *self = candidate;
        Ok(property_patches)
    }

    fn nearest_span(&self, point: (f32, f32)) -> Option<usize> {
        if !point.0.is_finite() || !point.1.is_finite() {
            return None;
        }
        self.spans.iter().enumerate().min_by(|(_, a), (_, b)| {
            distance_to_bounds(point, a.bounds).total_cmp(&distance_to_bounds(point, b.bounds))
        }).map(|(index, _)| index)
    }
}

fn find_byte_ranges(haystack: &str, needle: &str) -> Vec<(usize, usize)> {
    let mut result = Vec::new();
    let mut offset = 0;
    while offset <= haystack.len() {
        let Some(relative) = haystack[offset..].find(needle) else { break; };
        let start = offset + relative;
        result.push((start, start + needle.len()));
        offset = haystack[start..].chars().next()
            .map(|character| start + character.len_utf8())
            .unwrap_or(haystack.len());
    }
    result
}

fn find_casefold_ranges(haystack: &str, needle: &str) -> Vec<(usize, usize)> {
    let folded_query = needle.to_lowercase();
    if folded_query.is_empty() { return Vec::new(); }
    let mut folded = String::new();
    let mut map: Vec<(usize, usize, usize, usize)> = Vec::new();
    for (original_start, character) in haystack.char_indices() {
        let original_end = original_start + character.len_utf8();
        for lower in character.to_lowercase() {
            let folded_start = folded.len();
            folded.push(lower);
            map.push((folded_start, folded.len(), original_start, original_end));
        }
    }
    let mut result = Vec::new();
    for (start, end) in find_byte_ranges(&folded, &folded_query) {
        let Some(first) = map.iter().find(|entry| entry.0 <= start && start < entry.1) else { continue; };
        let Some(last) = map.iter().find(|entry| entry.0 < end && end <= entry.1)
            .or_else(|| map.iter().rev().find(|entry| entry.0 < end)) else { continue; };
        result.push((first.2, last.3));
    }
    result.sort_unstable();
    result.dedup();
    result
}

fn distance_to_bounds(point: (f32, f32), bounds: TextBounds) -> f32 {
    let right = bounds.x + bounds.width;
    let bottom = bounds.y + bounds.height;
    let dx = if point.0 < bounds.x { bounds.x - point.0 }
        else if point.0 > right { point.0 - right } else { 0.0 };
    let dy = if point.1 < bounds.y { bounds.y - point.1 }
        else if point.1 > bottom { point.1 - bottom } else { 0.0 };
    dx * dx + dy * dy
}

fn effective_visibility(layout: &HybridLayoutResult, count: usize) -> Vec<bool> {
    let mut result = vec![false; count];
    for index in 0..count {
        let parent_visible = layout.parent_indices[index]
            .map(|parent| result.get(parent).copied().unwrap_or(false))
            .unwrap_or(true);
        result[index] = parent_visible && layout.visible[index];
    }
    result
}

fn is_block_tag(tag: &str) -> bool {
    matches!(tag, "article" | "blockquote" | "div" | "footer" | "form" | "h1" | "h2"
        | "h3" | "h4" | "h5" | "h6" | "header" | "li" | "main" | "nav" | "p" | "pre" | "section")
}

/// Project the effective scene into one native AccessKit tree update.
/// Build a standalone root-tree update. Use this for consumers/tests that own
/// the root AccessKit tree; embedded WebViews must use the subtree variant.
pub fn build_accesskit_tree_update(
    scene: &HybridScene<'_>,
    layout: &HybridLayoutResult,
    focused_stable_node_id: Option<u32>,
) -> Result<TreeUpdate, ProjectionError> {
    build_accesskit_subtree_update(scene, layout, focused_stable_node_id, TreeId::ROOT)
}

/// Build a native AccessKit update for the specified tree identity. Servoshell
/// passes the WebView accesskit tree ID so UIAI replaces only that WebView's
/// grafted subtree, never egui's root window tree.
pub fn build_accesskit_subtree_update(
    scene: &HybridScene<'_>,
    layout: &HybridLayoutResult,
    focused_stable_node_id: Option<u32>,
    tree_id: TreeId,
) -> Result<TreeUpdate, ProjectionError> {
    if scene.base().node(0).is_err() || layout.error.is_some() {
        return Err(ProjectionError::InvalidScene);
    }
    let absolute = absolute_layout_boxes(layout);
    let count = layout.stable_node_ids.len().min(layout.kinds.len())
        .min(layout.parent_indices.len()).min(layout.boxes.len())
        .min(layout.properties.len()).min(layout.visible.len()).min(absolute.len());

    let mut nodes: HashMap<usize, AccessNode> = HashMap::new();
    let mut accessible_ids: HashMap<usize, NodeId> = HashMap::new();
    let mut child_ids: HashMap<usize, Vec<NodeId>> = HashMap::new();
    let effective_visible = effective_visibility(layout, count);

    for index in 0..count {
        if !effective_visible[index] || layout.kinds[index] == NodeKind::Spacer { continue; }
        let props = &layout.properties[index];
        let tag = string_property(props, "tag").unwrap_or_default();
        let mut node = AccessNode::new(accesskit_role(layout.kinds[index], tag, props));

        if let Some(label) = first_string_property(props, &[
            "attr.aria-label", "alt", "attr.title", "attr.name",
        ]) {
            if !label.is_empty() { node.set_label(label.to_owned()); }
        } else if matches!(layout.kinds[index], NodeKind::Link | NodeKind::Button) {
            let label = direct_child_text(index, layout);
            if !label.is_empty() { node.set_label(label); }
        }

        // Do not expose clear-text password values to accessibility clients.
        let is_password_input = layout.kinds[index] == NodeKind::Input
            && first_string_property(props, &["input.type", "attr.type", "type"])
                .is_some_and(|value| value.eq_ignore_ascii_case("password"));
        if !is_password_input {
            if layout.kinds[index] == NodeKind::Input {
                if let Some(value) = string_property(props, "attr.value") {
                    if !value.is_empty() { node.set_value(value.to_owned()); }
                }
            } else if matches!(layout.kinds[index], NodeKind::Text | NodeKind::Run) {
                if let Some(value) = string_property(props, "text") {
                    node.set_value(value.to_owned());
                }
            }
        }

        let bounds = absolute[index];
        node.set_bounds(AccessRect {
            x0: f64::from(bounds.x),
            y0: f64::from(bounds.y),
            x1: f64::from(bounds.x + bounds.w),
            y1: f64::from(bounds.y + bounds.h),
        });

        if property_truthy(props, "disabled") || property_truthy(props, "input.disabled") || property_truthy(props, "attr.disabled") {
            node.set_disabled();
        }
        if property_truthy(props, "required") || property_truthy(props, "input.required")
            || property_truthy(props, "attr.required") {
            node.set_required();
        }
        if accesskit_role(layout.kinds[index], tag, props) == Role::CheckBox {
            node.set_toggled(if property_truthy(props, "checked") || property_truthy(props, "attr.checked") {
                Toggled::True
            } else {
                Toggled::False
            });
        }
        if property_truthy(props, "invalid")
            || string_property(props, "attr.aria-invalid").is_some_and(|value| value == "true") {
            node.set_invalid(Invalid::True);
        }
        if tag.len() == 2 && tag.starts_with('h') {
            if let Some(level) = tag.as_bytes().get(1).and_then(|byte| (*byte as char).to_digit(10)) {
                // AccessKit levels are zero-based, while h1..h4 are one-based.
                if (1..=4).contains(&level) { node.set_level((level - 1) as usize); }
            }
        }
        if let Some(html_id) = string_property(props, "attr.id") {
            if !html_id.is_empty() { node.set_html_id(html_id.to_owned()); }
        }

        let stable_id = layout.stable_node_ids[index];
        if stable_id == 0 { return Err(ProjectionError::InvalidStableNodeId(index)); }
        accessible_ids.insert(index, NodeId::from(u64::from(stable_id)));
        nodes.insert(index, node);
    }

    // Drop spacers and hidden boxes without losing their accessible descendants.
    for index in 0..count {
        let Some(child_id) = accessible_ids.get(&index).copied() else { continue; };
        let mut parent = layout.parent_indices[index];
        while let Some(parent_index) = parent {
            if accessible_ids.contains_key(&parent_index) {
                child_ids.entry(parent_index).or_default().push(child_id);
                break;
            }
            parent = layout.parent_indices.get(parent_index).copied().flatten();
        }
    }
    for (parent_index, children) in child_ids {
        if let Some(parent) = nodes.get_mut(&parent_index) {
            parent.set_children(children);
        }
    }

    let root_index = accessible_ids.keys().copied()
        .find(|index| layout.parent_indices[*index].is_none())
        .ok_or(ProjectionError::MissingAccessibleRoot)?;
    let root_id = *accessible_ids.get(&root_index).ok_or(ProjectionError::MissingAccessibleRoot)?;
    let focus = focused_stable_node_id
        .and_then(|stable_id| layout.stable_node_ids.iter().position(|candidate| *candidate == stable_id))
        .and_then(|index| accessible_ids.get(&index).copied())
        .unwrap_or(root_id);

    // Keep preorder ordering; consumers use the explicit child arrays for structure.
    let mut ordered: Vec<(usize, NodeId, AccessNode)> = nodes.into_iter()
        .filter_map(|(index, node)| accessible_ids.get(&index).copied().map(|id| (index, id, node)))
        .collect();
    ordered.sort_by_key(|(index, _, _)| *index);
    Ok(TreeUpdate {
        nodes: ordered.into_iter().map(|(_, id, node)| (id, node)).collect(),
        tree: Some(TreeInfo::new(root_id)),
        tree_id,
        focus,
    })
}

fn accesskit_role(kind: NodeKind, tag: &str, props: &[Property]) -> Role {
    if let Some(role) = string_property(props, "as") {
        match role {
            "main" => return Role::Main,
            "navigation" => return Role::Navigation,
            "banner" => return Role::Banner,
            "contentinfo" => return Role::ContentInfo,
            "article" => return Role::Article,
            "heading" => return Role::Heading,
            "button" => return Role::Button,
            "link" => return Role::Link,
            _ => {}
        }
    }
    match tag {
        "main" => Role::Main,
        "nav" => Role::Navigation,
        "header" => Role::Banner,
        "footer" => Role::ContentInfo,
        "article" => Role::Article,
        "h1" | "h2" | "h3" | "h4" => Role::Heading,
        "btn" | "button" => Role::Button,
        "link" | "a" => Role::Link,
        "img" => Role::Image,
        "a" => Role::Link,
        _ => match kind {
            NodeKind::Root => Role::RootWebArea,
            NodeKind::Button => Role::Button,
            NodeKind::Input => {
                if first_string_property(props, &["input.type", "attr.type", "type"])
                    .is_some_and(|value| value.eq_ignore_ascii_case("checkbox")) {
                    Role::CheckBox
                } else {
                    Role::TextInput
                }
            },
            NodeKind::Image => Role::Image,
            NodeKind::Link => Role::Link,
            NodeKind::Text | NodeKind::Run => Role::TextRun,
            _ => Role::GenericContainer,
        },
    }
}

fn direct_child_text(index: usize, layout: &HybridLayoutResult) -> String {
    let mut text = String::new();
    for child in 0..layout.parent_indices.len().min(layout.properties.len()) {
        if layout.parent_indices[child] == Some(index) {
            if let Some(value) = string_property(&layout.properties[child], "text") {
                text.push_str(value);
            }
        }
    }
    text
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AutofillFormProjection {
    pub forms: Vec<AutofillForm>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AutofillForm {
    pub node_idx: usize,
    pub stable_node_id: u32,
    pub fields: Vec<AutofillField>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AutofillField {
    pub node_idx: usize,
    pub stable_node_id: u32,
    pub name: String,
    pub kind: String,
    pub placeholder: String,
    pub required: bool,
}

/// Extract forms and input controls from the effective preorder snapshot.
pub fn extract_form_data(layout: &HybridLayoutResult) -> AutofillFormProjection {
    let count = layout.kinds.len().min(layout.parent_indices.len())
        .min(layout.stable_node_ids.len()).min(layout.properties.len())
        .min(layout.visible.len());
    let effective_visible = effective_visibility(layout, count);
    let mut projection = AutofillFormProjection::default();

    for form_idx in 0..count {
        if !effective_visible[form_idx] || layout.kinds[form_idx] != NodeKind::Form { continue; }
        let mut form = AutofillForm {
            node_idx: form_idx,
            stable_node_id: layout.stable_node_ids[form_idx],
            fields: Vec::new(),
        };
        for input_idx in 0..count {
            if !effective_visible[input_idx] || layout.kinds[input_idx] != NodeKind::Input
                || nearest_form_ancestor(input_idx, &layout.parent_indices, &layout.kinds) != Some(form_idx) {
                continue;
            }
            let props = &layout.properties[input_idx];
            form.fields.push(AutofillField {
                node_idx: input_idx,
                stable_node_id: layout.stable_node_ids[input_idx],
                name: first_string_property(props, &["attr.name", "input.name", "name"]).unwrap_or_default().to_owned(),
                kind: first_string_property(props, &["input.type", "attr.type", "type", "kind"]).unwrap_or("text").to_owned(),
                placeholder: first_string_property(props, &["attr.placeholder", "input.placeholder", "placeholder"]).unwrap_or_default().to_owned(),
                required: property_truthy(props, "required") || property_truthy(props, "input.required") || property_truthy(props, "attr.required"),
            });
        }
        projection.forms.push(form);
    }
    projection
}

fn nearest_form_ancestor(index: usize, parents: &[Option<usize>], kinds: &[NodeKind]) -> Option<usize> {
    let mut parent = parents.get(index).copied().flatten();
    while let Some(candidate) = parent {
        if kinds.get(candidate) == Some(&NodeKind::Form) { return Some(candidate); }
        parent = parents.get(candidate).copied().flatten();
    }
    None
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AutofillValue {
    pub stable_node_id: u32,
    pub value: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UiEvent {
    pub target_node_index: usize,
    pub target_stable_node_id: u32,
    pub kind: UiEventKind,
    pub value: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UiEventKind { Input }

/// Update existing input values via HybridScene's validated overlay patch path.
/// The returned events are forwarded by the host through the existing input bridge.
pub fn apply_autofill_values(
    scene: &mut HybridScene<'_>,
    layout: &HybridLayoutResult,
    values: &[AutofillValue],
) -> Result<Vec<UiEvent>, ProjectionError> {
    let count = layout.kinds.len().min(layout.parent_indices.len())
        .min(layout.stable_node_ids.len()).min(layout.visible.len());
    let effective_visible = effective_visibility(layout, count);
    let mut seen = HashSet::new();
    let mut events = Vec::with_capacity(values.len());
    let mut resolved = Vec::with_capacity(values.len());

    // Preflight every target before mutating the scene, so an invalid later
    // field cannot leave earlier form fields partially filled.
    for value in values {
        if !seen.insert(value.stable_node_id) {
            return Err(ProjectionError::DuplicateAutofillTarget(value.stable_node_id));
        }
        let node_idx = layout.stable_node_ids.iter().take(count)
            .position(|id| *id == value.stable_node_id)
            .ok_or(ProjectionError::UnknownAutofillTarget(value.stable_node_id))?;
        if layout.kinds.get(node_idx) != Some(&NodeKind::Input)
            || !effective_visible.get(node_idx).copied().unwrap_or(false) {
            return Err(ProjectionError::NotAnAutofillInput(value.stable_node_id));
        }
        let base_node_exists = (0..scene.base().node_count()).any(|index| {
            scene.base().node(index).is_ok_and(|node| node.stable_node_id == value.stable_node_id)
        });
        if !base_node_exists {
            return Err(ProjectionError::UnknownAutofillTarget(value.stable_node_id));
        }
        let dispatch = crate::js_bridge::dispatch_input_event(
            layout,
            node_idx,
            InputEventKind::Input,
        ).ok_or(ProjectionError::NotAnAutofillInput(value.stable_node_id))?;
        resolved.push((node_idx, dispatch));
    }

    for (value, (_node_idx, dispatch)) in values.iter().zip(resolved) {
        scene.set_property(
            value.stable_node_id,
            Property::new("attr.value", PropertyValue::String(value.value.clone())),
        ).map_err(|_| ProjectionError::ScenePatchFailed(value.stable_node_id))?;
        events.push(UiEvent {
            target_node_index: dispatch.target_node_index,
            target_stable_node_id: dispatch.target_stable_id,
            kind: UiEventKind::Input,
            value: value.value.clone(),
        });
    }
    Ok(events)
}

/// Translate an autofill event to Servo's existing UIAI hit-test/input event shape.
pub fn autofill_event_dispatch(event: &UiEvent) -> EventDispatch {
    EventDispatch {
        target_stable_id: event.target_stable_node_id,
        target_node_index: event.target_node_index,
        kind: InputEventKind::Input,
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ProjectionError {
    InvalidScene,
    MissingAccessibleRoot,
    InvalidStableNodeId(usize),
    InvalidTextRange,
    UnknownTextNode(usize),
    DuplicatePatch(usize),
    DuplicateAutofillTarget(u32),
    UnknownAutofillTarget(u32),
    NotAnAutofillInput(u32),
    ScenePatchFailed(u32),
}

impl std::fmt::Display for ProjectionError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{self:?}")
    }
}
impl std::error::Error for ProjectionError {}

fn string_property<'a>(properties: &'a [Property], name: &str) -> Option<&'a str> {
    properties.iter().find(|property| property.key == name).and_then(|property| {
        if let PropertyValue::String(value) = &property.value { Some(value.as_str()) } else { None }
    })
}
fn first_string_property<'a>(properties: &'a [Property], names: &[&str]) -> Option<&'a str> {
    names.iter().find_map(|name| string_property(properties, name))
}
fn property_truthy(properties: &[Property], name: &str) -> bool {
    properties.iter().find(|property| property.key == name).is_some_and(|property| match &property.value {
        PropertyValue::Bool(value) => *value,
        PropertyValue::I64(value) => *value != 0,
        PropertyValue::String(value) => value.is_empty()
            || matches!(value.as_str(), "true" | "1" | "checked" | "required" | "disabled" | "invalid"),
        _ => false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Property, PropertyValue};

    fn test_layout() -> HybridLayoutResult {
        HybridLayoutResult {
            boxes: vec![
                LayoutBox { x: 0.0, y: 0.0, width: 400.0, height: 300.0 },
                LayoutBox { x: 0.0, y: 0.0, width: 200.0, height: 30.0 },
                LayoutBox { x: 0.0, y: 0.0, width: 100.0, height: 20.0 },
                LayoutBox { x: 100.0, y: 0.0, width: 100.0, height: 20.0 },
                LayoutBox { x: 0.0, y: 40.0, width: 100.0, height: 20.0 },
            ],
            stable_node_ids: vec![1, 2, 3, 4, 5],
            parent_indices: vec![None, Some(0), Some(1), Some(1), Some(0)],
            z_values: vec![0; 5],
            clip_flags: vec![false; 5],
            visible: vec![true; 5],
            kinds: vec![NodeKind::Root, NodeKind::Rich, NodeKind::Run, NodeKind::Link, NodeKind::Spacer],
            properties: vec![
                vec![Property::new("tag", PropertyValue::String("main".into()))],
                vec![Property::new("tag", PropertyValue::String("p".into()))],
                vec![Property::new("text", PropertyValue::String("Caffè".into()))],
                vec![
                    Property::new("tag", PropertyValue::String("a".into())),
                    Property::new("text", PropertyValue::String(" online".into())),
                ],
                vec![Property::new("text", PropertyValue::String("ignore".into()))],
            ],
            ..HybridLayoutResult::default()
        }
    }

    #[test]
    fn search_matches_across_inline_nodes_and_utf8() {
        let index = FlatTextIndex::from_layout(&test_layout());
        assert_eq!(index.full_text, "Caffè online");
        let matches = index.find_matches("è on", true);
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].node_indices, vec![2, 3]);
    }

    #[test]
    fn selection_and_copy_insert_newline_only_for_block_boundaries() {
        let mut layout = test_layout();
        layout.properties.push(vec![
            Property::new("tag", PropertyValue::String("p".into())),
            Property::new("text", PropertyValue::String("Fine".into())),
        ]);
        layout.boxes.push(LayoutBox { x: 0.0, y: 80.0, width: 100.0, height: 20.0 });
        layout.stable_node_ids.push(6);
        layout.parent_indices.push(Some(0));
        layout.kinds.push(NodeKind::Run);
        layout.visible.push(true);
        let mut index = FlatTextIndex::from_layout(&layout);
        assert_eq!(index.full_text, "Caffè online\nFine");
        assert!(index.select_range((1.0, 1.0), (1.0, 81.0)).is_some());
        assert_eq!(index.copy_selected_text().as_deref(), Some("Caffè online\nFine"));
    }

    #[test]
    fn hidden_ancestor_hides_descendant_text_from_search_index() {
        let mut layout = test_layout();
        layout.visible[1] = false;
        let index = FlatTextIndex::from_layout(&layout);
        assert!(index.full_text.is_empty());
        assert!(index.spans.is_empty());
    }

    #[test]
    fn translation_round_trip_preserves_node_topology() {
        let mut index = FlatTextIndex::from_layout(&test_layout());
        let before = index.spans.iter().map(|span| span.node_idx).collect::<Vec<_>>();
        let patches = index.apply_translations(&[
            TranslationPatch { node_idx: 2, translated_text: "Caffè".into() },
            TranslationPatch { node_idx: 3, translated_text: " in rete".into() },
        ]).expect("translation patches");
        assert_eq!(patches.len(), 2);
        assert_eq!(index.full_text, "Caffè in rete");
        assert_eq!(index.spans.iter().map(|span| span.node_idx).collect::<Vec<_>>(), before);
    }

    #[test]
    fn spacer_is_not_in_text_projection() {
        let index = FlatTextIndex::from_layout(&test_layout());
        assert!(!index.full_text.contains("ignore"));
        assert!(!index.spans.iter().any(|span| span.node_idx == 4));
    }

    #[test]
    fn inspector_commands_have_native_backing_data() {
        let layout = test_layout();
        let index = FlatTextIndex::from_layout(&layout);
        let found = index.find_matches("Caffè", true);
        assert_eq!(index.highlight_paint_ops(&found).len(), 1);
        assert_eq!(layout.stable_node_ids.len(), 5);
        assert_eq!(layout.properties[2].len(), 1);
        assert_eq!(index.full_text, "Caffè online");
    }
}
