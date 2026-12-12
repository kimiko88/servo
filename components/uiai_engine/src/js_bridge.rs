//! Mutation-ring flushing, dirty classification, layout snapshots, and hit testing.

use crate::hybrid_scene::{
    compute_layout_hybrid, Constraints, HybridLayoutResult, HybridScene, LayoutBox,
};
use crate::shared_bridge::{
    flag_index, MutationCmd, MutationOpcode, RingError, SharedBridge, SharedLayoutBox,
};
use crate::sgbin::SgbinValueRef;
use crate::{Property, PropertyValue};

/// Stable dirty result returned to the caller after one mutation batch.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DirtyFlag {
    /// No commands and no dirty bits were present.
    Clean,
    /// Paint/compositor state changed but geometry did not.
    CompositorOnly,
    /// At least one command changed constraints or geometry; layout was recomputed.
    LayoutRequired,
    /// The batch could not be applied safely and explicit deoptimization is required.
    DeoptRequested,
}

/// Command flag indicating that a SetSignal mutation participates in layout.
pub const MUTATION_FLAG_LAYOUT: u16 = 1;
/// Command flag indicating that a SetSignal mutation participates in compositing.
pub const MUTATION_FLAG_COMPOSITOR: u16 = 2;

/// Stable deopt reason codes emitted by this bridge.
pub mod deopt_reason {
    /// Invalid or unsupported mutation opcode.
    pub const UNSUPPORTED_MUTATION: u32 = 0x2001;
    /// A mutation referenced a node or signal outside its table.
    pub const INVALID_MUTATION_TARGET: u32 = 0x2002;
    /// Layout failed after a validated mutation batch.
    pub const LAYOUT_FAILED: u32 = 0x2003;
    /// The shared layout array cannot contain the effective scene.
    pub const LAYOUT_CAPACITY: u32 = 0x2004;
    /// The UTF-8 transfer slice was invalid.
    pub const INVALID_UTF8: u32 = 0x2005;
}

/// One absolute, viewport-relative geometry box.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct AbsoluteBox {
    /// Absolute X coordinate.
    pub x: f32,
    /// Absolute Y coordinate.
    pub y: f32,
    /// Width.
    pub w: f32,
    /// Height.
    pub h: f32,
}

impl From<LayoutBox> for AbsoluteBox {
    fn from(value: LayoutBox) -> Self {
        Self {
            x: value.x,
            y: value.y,
            w: value.width,
            h: value.height,
        }
    }
}

/// Convert the local preorder rectangles into absolute viewport coordinates.
pub fn absolute_layout_boxes(layout: &HybridLayoutResult) -> Vec<AbsoluteBox> {
    let mut result: Vec<AbsoluteBox> = Vec::with_capacity(layout.boxes.len());
    for (index, local) in layout.boxes.iter().copied().enumerate() {
        let mut absolute = AbsoluteBox::from(local);
        if let Some(Some(parent)) = layout.parent_indices.get(index) {
            if let Some(parent_box) = result.get(*parent).copied() {
                absolute.x += parent_box.x;
                absolute.y += parent_box.y;
            }
        }
        result.push(absolute);
    }
    result
}

#[derive(Clone, Debug)]
enum PendingMutation {
    Signal { signal_index: usize, value: f32 },
    ClassState {
        signal_index: usize,
        value: f32,
        stable_node_id: u32,
        properties: Vec<Property>,
    },
    Property {
        stable_node_id: u32,
        property: Property,
        dirty: DirtyFlag,
    },
}

/// Drain one JS batch, validate it before applying, and update geometry only
/// when at least one command requires layout.
///
/// The ring read is O(M). Layout is not entered for compositor-only mutations.
pub fn flush_cmd_ring(
    shared: &mut SharedBridge,
    write_head: u32,
    scene: &mut HybridScene<'_>,
    viewport: Constraints,
) -> DirtyFlag {
    if shared.deopt_requested() {
        return DirtyFlag::DeoptRequested;
    }

    let commands = match shared.drain_commands(write_head) {
        Ok(commands) => commands,
        Err(RingError::Overflow { .. }) => return DirtyFlag::DeoptRequested,
        Err(_) => {
            shared.request_deopt(deopt_reason::UNSUPPORTED_MUTATION);
            return DirtyFlag::DeoptRequested;
        },
    };

    let mut pending = Vec::with_capacity(commands.len());
    let mut layout_required = shared.layout_is_dirty();
    let mut compositor_dirty = shared.compositor_is_dirty();

    // Validate the entire batch before changing either the signal table or scene.
    for command in commands {
        match decode_command(shared, scene, command) {
            Ok(Some(mutation)) => {
                match &mutation {
                    PendingMutation::Signal { .. } => {
                        if command.flags & MUTATION_FLAG_LAYOUT != 0 {
                            layout_required = true;
                        } else if command.flags & MUTATION_FLAG_COMPOSITOR != 0 {
                            compositor_dirty = true;
                        }
                    },
                    PendingMutation::ClassState { .. } => layout_required = true,
                    PendingMutation::Property { dirty, .. } => match dirty {
                        DirtyFlag::LayoutRequired => layout_required = true,
                        DirtyFlag::CompositorOnly => compositor_dirty = true,
                        DirtyFlag::Clean | DirtyFlag::DeoptRequested => {},
                    },
                }
                pending.push(mutation);
            },
            Ok(None) => {},
            Err(reason) => {
                shared.request_deopt(reason);
                return DirtyFlag::DeoptRequested;
            },
        }
    }

    // Only after every target and payload has been validated do we mutate state.
    for mutation in pending {
        match mutation {
            PendingMutation::Signal { signal_index, value } => {
                if shared.set_signal_value(signal_index, value).is_err() {
                    shared.request_deopt(deopt_reason::INVALID_MUTATION_TARGET);
                    return DirtyFlag::DeoptRequested;
                }
            },
            PendingMutation::ClassState {
                signal_index,
                value,
                stable_node_id,
                properties,
            } => {
                if shared.set_signal_value(signal_index, value).is_err() {
                    shared.request_deopt(deopt_reason::INVALID_MUTATION_TARGET);
                    return DirtyFlag::DeoptRequested;
                }
                for property in properties {
                    if scene.set_property(stable_node_id, property).is_err() {
                        shared.request_deopt(deopt_reason::INVALID_MUTATION_TARGET);
                        return DirtyFlag::DeoptRequested;
                    }
                }
            },
            PendingMutation::Property {
                stable_node_id,
                property,
                ..
            } => {
                if scene.set_property(stable_node_id, property).is_err() {
                    shared.request_deopt(deopt_reason::INVALID_MUTATION_TARGET);
                    return DirtyFlag::DeoptRequested;
                }
            },
        }
    }

    if layout_required {
        shared.mark_layout_dirty();
        let layout = compute_layout_hybrid(scene, viewport);
        if layout.error.is_some() {
            shared.request_deopt(deopt_reason::LAYOUT_FAILED);
            return DirtyFlag::DeoptRequested;
        }
        if layout.boxes.len() > shared.layout_boxes.len() {
            shared.request_deopt(deopt_reason::LAYOUT_CAPACITY);
            return DirtyFlag::DeoptRequested;
        }

        let absolute = absolute_layout_boxes(&layout);
        for (index, box_) in absolute.into_iter().enumerate() {
            shared.set_layout_box(
                index,
                SharedLayoutBox {
                    x: box_.x,
                    y: box_.y,
                    w: box_.w,
                    h: box_.h,
                },
            );
        }
        // Layout success clears only the layout bit. The compositor bit remains
        // set until the renderer consumes the updated geometry/visual state.
        shared.shared_flags[flag_index::LAYOUT_DIRTY] = 0;
        shared.shared_flags[flag_index::COMPOSITOR_DIRTY] = 1;
        return DirtyFlag::LayoutRequired;
    }

    if compositor_dirty {
        shared.mark_compositor_dirty();
        return DirtyFlag::CompositorOnly;
    }

    DirtyFlag::Clean
}

fn decode_command(
    shared: &SharedBridge,
    scene: &HybridScene<'_>,
    command: MutationCmd,
) -> Result<Option<PendingMutation>, u32> {
    let opcode = match command.opcode {
        value if value == MutationOpcode::SetSignal as u16 => MutationOpcode::SetSignal,
        value if value == MutationOpcode::SetClassState as u16 => MutationOpcode::SetClassState,
        value if value == MutationOpcode::SetWidth as u16 => MutationOpcode::SetWidth,
        value if value == MutationOpcode::SetHeight as u16 => MutationOpcode::SetHeight,
        value if value == MutationOpcode::SetGap as u16 => MutationOpcode::SetGap,
        value if value == MutationOpcode::SetOpacity as u16 => MutationOpcode::SetOpacity,
        value if value == MutationOpcode::SetTransformToken as u16 => MutationOpcode::SetTransformToken,
        value if value == MutationOpcode::SetVisibility as u16 => MutationOpcode::SetVisibility,
        value if value == MutationOpcode::SetText as u16 => MutationOpcode::SetText,
        value if value == MutationOpcode::SetInputValue as u16 => MutationOpcode::SetInputValue,
        _ => return Err(deopt_reason::UNSUPPORTED_MUTATION),
    };

    match opcode {
        MutationOpcode::SetSignal => {
            let index = command.target_idx as usize;
            if index >= shared.signal_values.len() {
                return Err(deopt_reason::INVALID_MUTATION_TARGET);
            }
            let value = f32::from_bits(command.arg0);
            if !value.is_finite() {
                return Err(deopt_reason::INVALID_MUTATION_TARGET);
            }
            Ok(Some(PendingMutation::Signal {
                signal_index: index,
                value,
            }))
        },
        MutationOpcode::SetClassState => {
            let record = scene
                .base()
                .node(command.target_idx as usize)
                .map_err(|_| deopt_reason::INVALID_MUTATION_TARGET)?;
            let signal_index = command.arg0 as usize;
            if signal_index >= shared.signal_values.len() {
                return Err(deopt_reason::INVALID_MUTATION_TARGET);
            }
            let enabled = command.arg1 != 0;
            let value = if enabled { 1.0 } else { 0.0 };
            let mut selected_class = None;
            for class_name in ["open", "active", "selected", "expanded", "collapsed", "visible", "hidden"] {
                let key = format!("state.{class_name}");
                if matches!(
                    scene.base().property(command.target_idx as usize, &key),
                    Ok(Some(SgbinValueRef::SignalRef(index))) if index as usize == signal_index
                ) {
                    selected_class = Some(class_name);
                    break;
                }
            }
            let class_name = selected_class.ok_or(deopt_reason::INVALID_MUTATION_TARGET)?;
            let mut properties = vec![Property::new(
                format!("state.{class_name}"),
                PropertyValue::Bool(enabled),
            )];
            for property_name in [
                "width", "height", "min-width", "min-height", "max-width", "max-height",
                "gap", "row-gap", "column-gap", "padding", "padding-top", "padding-right",
                "padding-bottom", "padding-left", "opacity", "transform", "display",
                "visibility", "z", "position", "top", "right", "bottom", "left",
                "align", "pack", "clip.overflow",
            ] {
                let variant_key = format!(
                    "state.{class_name}.{property_name}.{}",
                    if enabled { "on" } else { "off" }
                );
                let value = scene
                    .base()
                    .property(command.target_idx as usize, &variant_key)
                    .map_err(|_| deopt_reason::INVALID_MUTATION_TARGET)?;
                if let Some(value) = value {
                    properties.push(Property::new(property_name, property_value_from_sgbin(value)));
                }
            }
            Ok(Some(PendingMutation::ClassState {
                signal_index,
                value,
                stable_node_id: record.stable_node_id,
                properties,
            }))
        },
        MutationOpcode::SetWidth | MutationOpcode::SetHeight | MutationOpcode::SetGap => {
            let record = scene
                .base()
                .node(command.target_idx as usize)
                .map_err(|_| deopt_reason::INVALID_MUTATION_TARGET)?;
            let value = f32::from_bits(command.arg0);
            if !value.is_finite() || value < 0.0 {
                return Err(deopt_reason::INVALID_MUTATION_TARGET);
            }
            let key = match opcode {
                MutationOpcode::SetWidth => "width",
                MutationOpcode::SetHeight => "height",
                _ => "gap",
            };
            Ok(Some(PendingMutation::Property {
                stable_node_id: record.stable_node_id,
                property: Property::new(key, PropertyValue::LengthU(value)),
                dirty: DirtyFlag::LayoutRequired,
            }))
        },
        MutationOpcode::SetOpacity => {
            let record = scene
                .base()
                .node(command.target_idx as usize)
                .map_err(|_| deopt_reason::INVALID_MUTATION_TARGET)?;
            let opacity = f32::from_bits(command.arg0);
            if !opacity.is_finite() || !(0.0..=1.0).contains(&opacity) {
                return Err(deopt_reason::INVALID_MUTATION_TARGET);
            }
            Ok(Some(PendingMutation::Property {
                stable_node_id: record.stable_node_id,
                property: Property::new("opacity", PropertyValue::F32(opacity)),
                dirty: DirtyFlag::CompositorOnly,
            }))
        },
        MutationOpcode::SetTransformToken => {
            let record = scene
                .base()
                .node(command.target_idx as usize)
                .map_err(|_| deopt_reason::INVALID_MUTATION_TARGET)?;
            let token = shared
                .utf8_slice(command.arg0, command.arg1)
                .map_err(|_| deopt_reason::INVALID_UTF8)?;
            Ok(Some(PendingMutation::Property {
                stable_node_id: record.stable_node_id,
                property: Property::new("transform", PropertyValue::String(token.to_owned())),
                dirty: DirtyFlag::CompositorOnly,
            }))
        },
        MutationOpcode::SetVisibility => {
            let record = scene
                .base()
                .node(command.target_idx as usize)
                .map_err(|_| deopt_reason::INVALID_MUTATION_TARGET)?;
            Ok(Some(PendingMutation::Property {
                stable_node_id: record.stable_node_id,
                property: Property::new("visible", PropertyValue::Bool(command.arg0 != 0)),
                dirty: DirtyFlag::LayoutRequired,
            }))
        },
        MutationOpcode::SetText | MutationOpcode::SetInputValue => {
            let record = scene
                .base()
                .node(command.target_idx as usize)
                .map_err(|_| deopt_reason::INVALID_MUTATION_TARGET)?;
            let value = shared
                .utf8_slice(command.arg0, command.arg1)
                .map_err(|_| deopt_reason::INVALID_UTF8)?;
            let key = if opcode == MutationOpcode::SetText { "text" } else { "attr.value" };
            Ok(Some(PendingMutation::Property {
                stable_node_id: record.stable_node_id,
                property: Property::new(key, PropertyValue::String(value.to_owned())),
                dirty: DirtyFlag::LayoutRequired,
            }))
        },
    }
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

/// Result of hit testing against the current layout/compositor metadata.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HitTestResult {
    /// Dense effective node index.
    pub node_index: usize,
    /// Stable scene node identity.
    pub stable_node_id: u32,
    /// Effective stacking order.
    pub z_index: i32,
}

/// Hit-test in viewport coordinates, respecting ancestor clips and layer z order.
pub fn hit_test(layout: &HybridLayoutResult, x: f32, y: f32) -> Option<HitTestResult> {
    if !x.is_finite() || !y.is_finite() {
        return None;
    }
    let absolute = absolute_layout_boxes(layout);
    let count = absolute.len().min(layout.stable_node_ids.len());
    let mut best: Option<(i32, usize)> = None;

    for index in 0..count {
        if layout.visible.get(index) == Some(&false) {
            continue;
        }
        let bounds = absolute[index];
        if bounds.w <= 0.0 || bounds.h <= 0.0
            || x < bounds.x || y < bounds.y
            || x >= bounds.x + bounds.w || y >= bounds.y + bounds.h
        {
            continue;
        }

        let mut parent = layout.parent_indices.get(index).copied().flatten();
        let mut clips_contain_point = true;
        let mut effective_z = layout.z_values.get(index).copied().unwrap_or(0);
        while let Some(parent_index) = parent {
            if layout.visible.get(parent_index) == Some(&false) {
                clips_contain_point = false;
                break;
            }
            effective_z = effective_z.max(layout.z_values.get(parent_index).copied().unwrap_or(0));
            if layout.clip_flags.get(parent_index) == Some(&true) {
                let clip = absolute.get(parent_index).copied().unwrap_or_default();
                if x < clip.x || y < clip.y || x >= clip.x + clip.w || y >= clip.y + clip.h {
                    clips_contain_point = false;
                    break;
                }
            }
            parent = layout.parent_indices.get(parent_index).copied().flatten();
        }
        if !clips_contain_point {
            continue;
        }

        if best.is_none_or(|(best_z, best_index)| (effective_z, index) > (best_z, best_index)) {
            best = Some((effective_z, index));
        }
    }

    best.map(|(z_index, node_index)| HitTestResult {
        node_index,
        stable_node_id: layout.stable_node_ids[node_index],
        z_index,
    })
}

/// Supported event kinds returned to the Servo event-delivery boundary.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InputEventKind {
    /// Pointer down.
    PointerDown,
    /// Pointer up.
    PointerUp,
    /// Click.
    Click,
    /// Keyboard input.
    KeyDown,
    /// Input value changed.
    Input,
    /// Form submission.
    Submit,
}

/// Event delivery target resolved without DOM string lookup.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EventDispatch {
    /// Hit-tested stable node identity.
    pub target_stable_id: u32,
    /// Hit-tested dense node index.
    pub target_node_index: usize,
    /// Event kind.
    pub kind: InputEventKind,
}

/// Resolve a pointer event target. Actual DOM dispatch remains in components/script.
pub fn dispatch_pointer_event(
    layout: &HybridLayoutResult,
    x: f32,
    y: f32,
    kind: InputEventKind,
) -> Option<EventDispatch> {
    let target = hit_test(layout, x, y)?;
    Some(EventDispatch {
        target_stable_id: target.stable_node_id,
        target_node_index: target.node_index,
        kind,
    })
}

/// Resolve a direct input event target by its dense legacy id mapping.
pub fn dispatch_input_event(
    layout: &HybridLayoutResult,
    target_node_index: usize,
    kind: InputEventKind,
) -> Option<EventDispatch> {
    let stable_node_id = *layout.stable_node_ids.get(target_node_index)?;
    if !layout.visible.get(target_node_index).copied().unwrap_or(false) {
        return None;
    }
    Some(EventDispatch {
        target_stable_id: stable_node_id,
        target_node_index,
        kind,
    })
}

/// Resolve the nearest form ancestor for a submit action.
pub fn dispatch_submit(
    layout: &HybridLayoutResult,
    target_node_index: usize,
) -> Option<EventDispatch> {
    let mut index = Some(target_node_index);
    while let Some(candidate) = index {
        if layout.kinds.get(candidate) == Some(&crate::NodeKind::Form) {
            return Some(EventDispatch {
                target_stable_id: *layout.stable_node_ids.get(candidate)?,
                target_node_index: candidate,
                kind: InputEventKind::Submit,
            });
        }
        index = layout.parent_indices.get(candidate).copied().flatten();
    }
    None
}

#[cfg(test)]
mod tests {
    use super::{
        dispatch_pointer_event, dispatch_submit, flush_cmd_ring, hit_test,
        DirtyFlag, InputEventKind, MUTATION_FLAG_LAYOUT,
    };
    use crate::hybrid_scene::{Constraints, HybridScene, HybridLayoutResult, LayoutBox};
    use crate::shared_bridge::{MutationCmd, MutationOpcode, SharedBridge};
    use crate::{NodeKind, Property, PropertyValue, ResolvedDocument, SceneNode};

    fn base_scene() -> (Vec<u8>, usize) {
        let mut document = ResolvedDocument::new();
        let mut panel = SceneNode::new(2, NodeKind::Col);
        panel.set_property(Property::new("width", PropertyValue::LengthU(100.0)));
        panel.set_property(Property::new("height", PropertyValue::LengthU(80.0)));
        let mut child = SceneNode::new(3, NodeKind::Button);
        child.set_property(Property::new("width", PropertyValue::LengthU(20.0)));
        child.set_property(Property::new("height", PropertyValue::LengthU(20.0)));
        panel.children.push(2);
        document.nodes[0].children.push(1);
        document.nodes.push(panel);
        document.nodes.push(child);
        (document.write_sgbin().expect("valid base"), document.nodes.len())
    }

    #[test]
    fn layout_mutation_flushes_once_and_clears_layout_dirty() {
        let (bytes, count) = base_scene();
        let view = crate::SceneGraphView::parse_zero_copy(&bytes).expect("SGBIN");
        let mut scene = HybridScene::new(view);
        let mut shared = SharedBridge::new(count, 0, 8, 64);
        shared.write_command(0, MutationCmd {
            opcode: MutationOpcode::SetWidth as u16,
            flags: MUTATION_FLAG_LAYOUT,
            target_idx: 1,
            arg0: 160.0_f32.to_bits(),
            arg1: 0,
        });
        assert_eq!(
            flush_cmd_ring(&mut shared, 1, &mut scene, Constraints::new(500.0, 400.0)),
            DirtyFlag::LayoutRequired
        );
        assert_eq!(shared.shared_flags[0], 0);
        assert_eq!(shared.shared_flags[1], 1);
        assert_eq!(shared.layout_box(1).expect("panel box").w, 160.0);
    }

    #[test]
    fn compositor_only_flush_skips_layout_and_keeps_layout_clean() {
        let (bytes, count) = base_scene();
        let view = crate::SceneGraphView::parse_zero_copy(&bytes).expect("SGBIN");
        let mut scene = HybridScene::new(view);
        let mut shared = SharedBridge::new(count, 0, 8, 64);
        shared.write_command(0, MutationCmd {
            opcode: MutationOpcode::SetOpacity as u16,
            flags: 0,
            target_idx: 1,
            arg0: 0.5_f32.to_bits(),
            arg1: 0,
        });
        assert_eq!(
            flush_cmd_ring(&mut shared, 1, &mut scene, Constraints::new(500.0, 400.0)),
            DirtyFlag::CompositorOnly
        );
        assert_eq!(shared.shared_flags[0], 0);
        assert_eq!(shared.shared_flags[1], 1);
        assert_eq!(shared.layout_box(1), Some(crate::SharedLayoutBox::default()));
    }

    #[test]
    fn hit_test_respects_layer_z_and_ancestor_clip() {
        let layout = HybridLayoutResult {
            boxes: vec![
                LayoutBox { x: 0.0, y: 0.0, width: 100.0, height: 100.0 },
                LayoutBox { x: 0.0, y: 0.0, width: 100.0, height: 100.0 },
                LayoutBox { x: 0.0, y: 0.0, width: 100.0, height: 100.0 },
                LayoutBox { x: 0.0, y: 0.0, width: 100.0, height: 100.0 },
            ],
            stable_node_ids: vec![1, 2, 3, 4],
            parent_indices: vec![None, Some(0), Some(1), Some(0)],
            z_values: vec![0, 10, 0, 5],
            clip_flags: vec![false, true, false, false],
            visible: vec![true; 4],
            kinds: vec![NodeKind::Root, NodeKind::Layer, NodeKind::Button, NodeKind::Button],
            properties: vec![Vec::new(); 4],
            nodes_visited: 4,
            constraints_pass_nodes: 4,
            sizes_pass_nodes: 4,
            error: None,
        };
        // Topmost z=10 parent is a clip. Its child wins within the clip.
        assert_eq!(hit_test(&layout, 20.0, 20.0).unwrap().stable_node_id, 3);
        // The clipped branch is excluded outside the clip rectangle, so z=5 wins.
        let mut clipped = layout.clone();
        clipped.boxes[1].width = 30.0;
        clipped.boxes[1].height = 30.0;
        assert_eq!(hit_test(&clipped, 60.0, 60.0).unwrap().stable_node_id, 4);
    }

    #[test]
    fn pointer_and_submit_dispatch_resolve_stable_targets() {
        let layout = HybridLayoutResult {
            boxes: vec![
                LayoutBox { x: 0.0, y: 0.0, width: 100.0, height: 100.0 },
                LayoutBox { x: 0.0, y: 0.0, width: 80.0, height: 80.0 },
                LayoutBox { x: 0.0, y: 0.0, width: 20.0, height: 20.0 },
            ],
            stable_node_ids: vec![1, 2, 3],
            parent_indices: vec![None, Some(0), Some(1)],
            z_values: vec![0; 3],
            clip_flags: vec![false; 3],
            visible: vec![true; 3],
            kinds: vec![NodeKind::Root, NodeKind::Form, NodeKind::Input],
            properties: vec![Vec::new(); 3],
            nodes_visited: 3,
            constraints_pass_nodes: 3,
            sizes_pass_nodes: 3,
            error: None,
        };
        let click = dispatch_pointer_event(&layout, 0.0, 0.0, InputEventKind::Click);
        assert!(click.is_some());
        assert_eq!(dispatch_submit(&layout, 2).unwrap().target_stable_id, 2);
    }

    #[test]
    fn invalid_command_propagates_deopt_request() {
        let (bytes, count) = base_scene();
        let view = crate::SceneGraphView::parse_zero_copy(&bytes).expect("SGBIN");
        let mut scene = HybridScene::new(view);
        let mut shared = SharedBridge::new(count, 0, 4, 16);
        shared.write_command(0, MutationCmd {
            opcode: 0xffff,
            flags: 0,
            target_idx: 0,
            arg0: 0,
            arg1: 0,
        });
        assert_eq!(
            flush_cmd_ring(&mut shared, 1, &mut scene, Constraints::default()),
            DirtyFlag::DeoptRequested
        );
        assert_eq!(shared.shared_flags[2], 1);
    }
}
