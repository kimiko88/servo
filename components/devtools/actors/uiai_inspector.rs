/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

// Remote DevTools inspection of the UIAI SGBIN fast-path snapshot.
// The actor reads immutable preorder snapshots published by the UIAI host.
// It never asks servo-script for a DOM or servo-layout for a fragment tree.
// Highlight operations are queued for the compositor owner to consume.

use std::collections::BTreeMap;
use std::sync::OnceLock;

use malloc_size_of_derive::MallocSizeOf;
use parking_lot::RwLock;
use serde::Serialize;
use serde_json::{Map, Value, json};

use uiai_engine::{
    DirtyFlag, HybridLayoutResult, NodeKind, PaintOp, PaintOpcode, PropertyValue,
    absolute_layout_boxes,
};

use crate::StreamId;
use crate::actor::{Actor, ActorError, ActorRegistry, ActorScope, MemoryCategory, new_actor_name};
use crate::protocol::{ActorDescription, ClientRequest, Method};

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UiAiInspectorNode {
    pub index: usize,
    pub stable_node_id: u32,
    pub kind: String,
    pub parent_stable_node_id: Option<u32>,
    pub children: Vec<u32>,
    pub visible: bool,
    pub bounds: [f32; 4],
    pub properties: BTreeMap<String, Value>,
}

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UiAiInspectorSnapshot {
    pub generation: u64,
    pub root_stable_node_id: Option<u32>,
    pub nodes: Vec<UiAiInspectorNode>,
    pub signal_values: Vec<f32>,
    pub dirty_flag: String,
}

#[derive(Default)]
struct InspectorState {
    snapshot: UiAiInspectorSnapshot,
    pending_highlight_ops: Vec<PaintOp>,
}

static INSPECTOR_STATE: OnceLock<RwLock<InspectorState>> = OnceLock::new();

fn inspector_state() -> &'static RwLock<InspectorState> {
    INSPECTOR_STATE.get_or_init(|| RwLock::new(InspectorState::default()))
}

/// Publish the most recent validated fast-path layout for DevTools inspection.
/// Call this after computing a layout and updating the shared signal samples.
pub fn publish_uiai_inspector_snapshot(
    layout: &HybridLayoutResult,
    signal_values: &[f32],
    dirty_flag: DirtyFlag,
) {
    let count = layout.stable_node_ids.len()
        .min(layout.kinds.len())
        .min(layout.parent_indices.len())
        .min(layout.visible.len())
        .min(layout.boxes.len())
        .min(layout.properties.len());
    let absolute = absolute_layout_boxes(layout);
    let mut children = vec![Vec::new(); count];
    let mut effective_visible = vec![false; count];

    for index in 0..count {
        let parent_visible = layout.parent_indices[index]
            .map(|parent| effective_visible.get(parent).copied().unwrap_or(false))
            .unwrap_or(true);
        effective_visible[index] = parent_visible && layout.visible[index];
    }

    for child in 0..count {
        if let Some(parent) = layout.parent_indices[child] {
            if parent < count {
                children[parent].push(layout.stable_node_ids[child]);
            }
        }
    }

    let nodes = (0..count)
        .map(|index| {
            let is_password_input = layout.kinds[index] == NodeKind::Input
                && layout.properties[index].iter().any(|property| {
                    matches!(property.key.as_str(), "input.type" | "attr.type" | "type")
                        && matches!(&property.value, PropertyValue::String(value) if value.eq_ignore_ascii_case("password"))
                });
            // DevTools gets the effective property snapshot, but never a clear-text
            // password value. The value is not part of computed style in any case.
            let properties = layout.properties[index]
                .iter()
                .filter(|property| {
                    !(is_password_input
                        && matches!(property.key.as_str(), "attr.value" | "input.value" | "value"))
                })
                .map(|property| (property.key.clone(), property_value_json(&property.value)))
                .collect();
            let bounds = absolute.get(index).copied().unwrap_or_default();
            let parent_stable_node_id = layout.parent_indices[index]
                .and_then(|parent| layout.stable_node_ids.get(parent).copied());
            UiAiInspectorNode {
                index,
                stable_node_id: layout.stable_node_ids[index],
                kind: format!("{:?}", layout.kinds[index]),
                parent_stable_node_id,
                children: children[index].clone(),
                visible: effective_visible[index],
                bounds: [bounds.x, bounds.y, bounds.w, bounds.h],
                properties,
            }
        })
        .collect();

    let mut state = inspector_state().write();
    let generation = state.snapshot.generation.wrapping_add(1);
    state.snapshot = UiAiInspectorSnapshot {
        generation,
        root_stable_node_id: layout.stable_node_ids.first().copied(),
        nodes,
        signal_values: signal_values.iter().copied().filter(|value| value.is_finite()).collect(),
        dirty_flag: format!("{dirty_flag:?}"),
    };
}

/// Take pending highlight paint operations. The SGBIN/WebRender owner must
/// append them to its compositor stream; the DevTools socket thread never
/// submits GPU work or triggers a layout.
pub fn take_pending_uiai_highlight_ops() -> Vec<PaintOp> {
    std::mem::take(&mut inspector_state().write().pending_highlight_ops)
}

fn property_value_json(value: &PropertyValue) -> Value {
    match value {
        PropertyValue::Bool(value) => json!(value),
        PropertyValue::I64(value) => json!(value),
        PropertyValue::F32(value)
        | PropertyValue::LengthU(value)
        | PropertyValue::PercentF32(value)
        | PropertyValue::AngleRadF32(value)
        | PropertyValue::GridTrackFrF32(value) => {
            if value.is_finite() { json!(value) } else { Value::Null }
        },
        PropertyValue::String(value) => json!(value),
        PropertyValue::NodeRef(value) | PropertyValue::SignalRef(value) => json!(value),
        PropertyValue::Null => Value::Null,
        PropertyValue::ColorRGBA8(value) => json!(value),
        PropertyValue::DurationMs(value) => json!(value),
    }
}

#[derive(MallocSizeOf)]
pub(crate) struct UiAiInspectorActor {
    name: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ConnectReply {
    from: String,
    traits: InspectorTraits,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct InspectorTraits {
    get_document: bool,
    children: bool,
    get_box_model: bool,
    get_computed_style: bool,
    highlight: bool,
    get_ui_ai_signals: bool,
}

impl Actor for UiAiInspectorActor {
    fn name(&self) -> &str {
        &self.name
    }

    fn scope(&self) -> ActorScope {
        ActorScope::Server
    }

    fn memory_category(&self) -> MemoryCategory {
        MemoryCategory::Inspector
    }

    fn handle_message(
        &self,
        request: ClientRequest,
        _registry: &ActorRegistry,
        msg_type: &str,
        msg: &Map<String, Value>,
        _stream_id: StreamId,
    ) -> Result<(), ActorError> {
        if msg_type == "connect" {
            return request.reply_final(&ConnectReply {
                from: self.name().to_owned(),
                traits: InspectorTraits {
                    get_document: true,
                    children: true,
                    get_box_model: true,
                    get_computed_style: true,
                    highlight: true,
                    get_ui_ai_signals: true,
                },
            });
        }

        let reply = {
            let mut state = inspector_state().write();
            dispatch_inspector_command(&self.name, msg_type, msg, &mut state)?
        };
        request.reply_final(&reply)
    }
}

impl UiAiInspectorActor {
    pub fn register(registry: &ActorRegistry) -> std::sync::Arc<Self> {
        let actor = Self { name: new_actor_name::<Self>() };
        registry.register::<Self>(actor)
    }

    pub fn description() -> ActorDescription {
        let empty = Value::Object(Map::new());
        ActorDescription {
            category: "actor",
            type_name: "uiaiInspector",
            methods: vec![
                Method { name: "getDocument", request: empty.clone(), response: empty.clone() },
                Method { name: "children", request: json!({"nodeId": "number"}), response: empty.clone() },
                Method { name: "getBoxModel", request: json!({"nodeId": "number"}), response: empty.clone() },
                Method { name: "getComputedStyle", request: json!({"nodeId": "number"}), response: empty.clone() },
                Method { name: "highlight", request: json!({"nodeId": "number"}), response: empty.clone() },
                Method { name: "getUiAiSignals", request: empty.clone(), response: empty },
            ],
        }
    }
}

fn dispatch_inspector_command(
    actor_name: &str,
    command: &str,
    message: &Map<String, Value>,
    state: &mut InspectorState,
) -> Result<Value, ActorError> {
    let from = || json!(actor_name);
    match command {
        "getDocument" => Ok(json!({
            "from": from(),
            "generation": state.snapshot.generation,
            "rootNodeId": state.snapshot.root_stable_node_id,
            "nodes": state.snapshot.nodes,
        })),
        "children" => {
            let node = required_node(message, &state.snapshot)?;
            Ok(json!({
                "from": from(),
                "nodeId": node.stable_node_id,
                "children": node.children,
            }))
        },
        "getBoxModel" => {
            let node = required_node(message, &state.snapshot)?;
            Ok(json!({
                "from": from(),
                "nodeId": node.stable_node_id,
                "x": node.bounds[0],
                "y": node.bounds[1],
                "width": node.bounds[2],
                "height": node.bounds[3],
                "bounds": node.bounds,
            }))
        },
        "getComputedStyle" => {
            let node = required_node(message, &state.snapshot)?;
            Ok(json!({
                "from": from(),
                "nodeId": node.stable_node_id,
                "computedStyle": node.properties,
            }))
        },
        "highlight" => {
            let node = required_node(message, &state.snapshot)?;
            let mut paint = PaintOp::new(
                PaintOpcode::DrawRect,
                0,
                u32::try_from(node.index).unwrap_or(u32::MAX),
                0,
                node.bounds,
            );
            paint.set_color_rgba8([255, 170, 0, 144]);
            state.pending_highlight_ops.push(paint);
            Ok(json!({
                "from": from(),
                "nodeId": node.stable_node_id,
                "queued": true,
                "generation": state.snapshot.generation,
            }))
        },
        "getUiAiSignals" => Ok(json!({
            "from": from(),
            "generation": state.snapshot.generation,
            "signals": state.snapshot.signal_values,
            "dirtyFlag": state.snapshot.dirty_flag,
        })),
        _ => Err(ActorError::UnrecognizedPacketType),
    }
}

fn required_node<'a>(
    message: &Map<String, Value>,
    snapshot: &'a UiAiInspectorSnapshot,
) -> Result<&'a UiAiInspectorNode, ActorError> {
    let stable_id = message.get("nodeId")
        .and_then(Value::as_u64)
        .or_else(|| message.get("stableNodeId").and_then(Value::as_u64));
    let index = message.get("nodeIndex").and_then(Value::as_u64).map(|value| value as usize);

    if let Some(stable_id) = stable_id {
        return snapshot.nodes.iter()
            .find(|node| u64::from(node.stable_node_id) == stable_id)
            .ok_or(ActorError::MissingParameter);
    }
    if let Some(index) = index {
        return snapshot.nodes.get(index).ok_or(ActorError::MissingParameter);
    }
    Err(ActorError::MissingParameter)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample_state() -> InspectorState {
        InspectorState {
            snapshot: UiAiInspectorSnapshot {
                generation: 7,
                root_stable_node_id: Some(11),
                nodes: vec![
                    UiAiInspectorNode {
                        index: 0,
                        stable_node_id: 11,
                        kind: "Root".to_owned(),
                        parent_stable_node_id: None,
                        children: vec![12],
                        visible: true,
                        bounds: [0.0, 0.0, 800.0, 600.0],
                        properties: BTreeMap::from([("tag".to_owned(), json!("main"))]),
                    },
                    UiAiInspectorNode {
                        index: 1,
                        stable_node_id: 12,
                        kind: "Text".to_owned(),
                        parent_stable_node_id: Some(11),
                        children: vec![],
                        visible: true,
                        bounds: [10.0, 20.0, 100.0, 24.0],
                        properties: BTreeMap::from([("color".to_owned(), json!("black"))]),
                    },
                ],
                signal_values: vec![0.25, 1.0],
                dirty_flag: "CompositorOnly".to_owned(),
            },
            pending_highlight_ops: Vec::new(),
        }
    }

    fn message(value: Value) -> Map<String, Value> {
        value.as_object().cloned().unwrap_or_default()
    }

    #[test]
    fn get_document_returns_tree_snapshot() {
        let mut state = sample_state();
        let reply = dispatch_inspector_command("actor", "getDocument", &Map::new(), &mut state).unwrap();
        assert_eq!(reply["rootNodeId"], json!(11));
        assert_eq!(reply["nodes"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn children_returns_stable_child_ids() {
        let mut state = sample_state();
        let reply = dispatch_inspector_command("actor", "children", &message(json!({"nodeId": 11})), &mut state).unwrap();
        assert_eq!(reply["children"], json!([12]));
    }

    #[test]
    fn box_model_returns_layout_geometry() {
        let mut state = sample_state();
        let reply = dispatch_inspector_command("actor", "getBoxModel", &message(json!({"nodeId": 12})), &mut state).unwrap();
        assert_eq!(reply["x"], json!(10.0));
        assert_eq!(reply["height"], json!(24.0));
    }

    #[test]
    fn at15_box_model_reads_absolute_layout_box_not_dom_geometry() {
        use uiai_engine::{HybridLayoutResult, LayoutBox, NodeKind, Property, PropertyValue};

        let layout = HybridLayoutResult {
            boxes: vec![LayoutBox {
                x: 17.0,
                y: 29.0,
                width: 240.0,
                height: 96.0,
            }],
            stable_node_ids: vec![77],
            parent_indices: vec![None],
            z_values: vec![0],
            clip_flags: vec![false],
            visible: vec![true],
            kinds: vec![NodeKind::Root],
            properties: vec![vec![Property::new(
                "tag",
                PropertyValue::String("main".to_owned()),
            )]],
            ..HybridLayoutResult::default()
        };

        publish_uiai_inspector_snapshot(&layout, &[0.5], DirtyFlag::CompositorOnly);

        let mut state = inspector_state().write();
        let reply = dispatch_inspector_command(
            "actor",
            "getBoxModel",
            &message(json!({"nodeId": 77})),
            &mut state,
        ).unwrap();

        assert_eq!(reply["x"], json!(17.0));
        assert_eq!(reply["y"], json!(29.0));
        assert_eq!(reply["width"], json!(240.0));
        assert_eq!(reply["height"], json!(96.0));
        assert!(state.snapshot.generation > 0);
        assert_eq!(state.snapshot.nodes[0].bounds, [17.0, 29.0, 240.0, 96.0]);
    }

    #[test]
    fn computed_style_returns_property_snapshot() {
        let mut state = sample_state();
        let reply = dispatch_inspector_command("actor", "getComputedStyle", &message(json!({"nodeId": 12})), &mut state).unwrap();
        assert_eq!(reply["computedStyle"]["color"], json!("black"));
    }

    #[test]
    fn highlight_queues_a_paint_operation() {
        let mut state = sample_state();
        let reply = dispatch_inspector_command("actor", "highlight", &message(json!({"nodeId": 12})), &mut state).unwrap();
        assert_eq!(reply["queued"], json!(true));
        assert_eq!(state.pending_highlight_ops.len(), 1);
        assert_eq!(state.pending_highlight_ops[0].kind().ok(), Some(PaintOpcode::DrawRect));
    }

    #[test]
    fn get_ui_ai_signals_returns_samples_and_dirty_state() {
        let mut state = sample_state();
        let reply = dispatch_inspector_command("actor", "getUiAiSignals", &Map::new(), &mut state).unwrap();
        assert_eq!(reply["signals"], json!([0.25, 1.0]));
        assert_eq!(reply["dirtyFlag"], json!("CompositorOnly"));
    }

    #[test]
    fn unknown_commands_are_rejected() {
        let mut state = sample_state();
        assert!(dispatch_inspector_command("actor", "unknown", &Map::new(), &mut state).is_err());
    }
}
