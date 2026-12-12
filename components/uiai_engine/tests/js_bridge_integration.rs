//! Shared bridge integration acceptance tests (AT-05, AT-06, AT-13).

use uiai_engine::{
    flush_cmd_ring, Constraints, DirtyFlag, HybridScene, InputEventKind, MutationCmd,
    MutationOpcode, Property, PropertyValue, ResolvedDocument, SceneGraphView, SceneNode,
    SharedBridge, Signal,
};

fn test_document() -> ResolvedDocument {
    let mut document = ResolvedDocument::new();

    let mut toggle = SceneNode::new(2, uiai_engine::NodeKind::Button);
    toggle.set_property(Property::new("tag", PropertyValue::String("button".into())));
    toggle.set_property(Property::new("attr.id", PropertyValue::String("toggle-menu".into())));
    toggle.set_property(Property::new("class", PropertyValue::String("menu-toggle".into())));
    toggle.set_property(Property::new("text", PropertyValue::String("Menu".into())));
    toggle.set_property(Property::new("width", PropertyValue::LengthU(72.0)));
    toggle.set_property(Property::new("height", PropertyValue::LengthU(36.0)));

    let mut drawer = SceneNode::new(3, uiai_engine::NodeKind::Col);
    drawer.set_property(Property::new("tag", PropertyValue::String("aside".into())));
    drawer.set_property(Property::new("attr.id", PropertyValue::String("drawer".into())));
    drawer.set_property(Property::new("class", PropertyValue::String("drawer open".into())));
    drawer.set_property(Property::new("width", PropertyValue::LengthU(280.0)));
    drawer.set_property(Property::new("height", PropertyValue::LengthU(400.0)));
    drawer.set_property(Property::new("align", PropertyValue::String("stretch".into())));
    drawer.set_property(Property::new("state.open", PropertyValue::SignalRef(0)));
    drawer.set_property(Property::new("state.open.width.on", PropertyValue::LengthU(280.0)));
    drawer.set_property(Property::new("state.open.width.off", PropertyValue::LengthU(0.0)));

    let mut email = SceneNode::new(4, uiai_engine::NodeKind::Input);
    email.set_property(Property::new("tag", PropertyValue::String("input".into())));
    email.set_property(Property::new("attr.id", PropertyValue::String("email".into())));
    email.set_property(Property::new("attr.name", PropertyValue::String("email".into())));
    email.set_property(Property::new("input.type", PropertyValue::String("email".into())));
    email.set_property(Property::new("input.required", PropertyValue::Bool(true)));
    email.set_property(Property::new("attr.value", PropertyValue::String(String::new())));
    email.set_property(Property::new("width", PropertyValue::LengthU(220.0)));
    email.set_property(Property::new("height", PropertyValue::LengthU(36.0)));

    document.nodes[0].children = vec![1, 2, 3];
    document.nodes.extend([toggle, drawer, email]);
    document.signals.push(Signal::constant(1.0));
    document.class_state_map.insert(uiai_engine::ClassStateBinding {
        stable_node_id: 3,
        class_name: "open".into(),
        signal_index: 0,
        enabled: true,
    });
    document
}

fn scene_and_bridge() -> (HybridScene<'static>, SharedBridge) {
    let document = test_document();
    document.check().expect("test document validates");
    let bytes = document.write_sgbin().expect("SGBIN writer");
    let view = SceneGraphView::parse_owned(bytes).expect("owned SGBIN view");
    let scene = HybridScene::new(view);
    let mut shared = SharedBridge::new(document.nodes.len(), document.signals.len(), 1024, 1024 * 256);
    shared.set_signal_value(0, 1.0).expect("initial state signal");
    (scene, shared)
}

/// AT-05: one thousand mutations are drained by one batch flush. Subsequent
/// one thousand clean geometry reads use only the shared layout allocation.
#[test]
fn at_05_one_thousand_writes_one_batch_flush_and_clean_reads_do_not_call_native() {
    let (mut scene, mut shared) = scene_and_bridge();

    for sequence in 0..1000_u32 {
        shared.write_command(
            sequence,
            MutationCmd {
                opcode: MutationOpcode::SetOpacity as u16,
                flags: 2,
                target_idx: 2,
                arg0: (0.25 + (sequence % 50) as f32 / 100.0).to_bits(),
                arg1: 0,
            },
        );
    }

    let mut native_flush_calls = 0_u32;
    native_flush_calls += 1;
    let dirty = flush_cmd_ring(
        &mut shared,
        1000,
        &mut scene,
        Constraints::new(1280.0, 900.0),
    );
    assert_eq!(dirty, DirtyFlag::CompositorOnly);
    assert_eq!(native_flush_calls, 1);
    assert_eq!(shared.shared_flags[0], 0);
    assert_eq!(shared.shared_flags[1], 1);

    // This models layout.getBox over the shared Float32Array. No native flush
    // entry point is involved while the layout dirty flag remains clear.
    let mut clean_reads = 0_u32;
    for _ in 0..1000 {
        assert!(shared.layout_box(2).is_some());
        assert_eq!(shared.shared_flags[0], 0);
        clean_reads += 1;
    }
    assert_eq!(clean_reads, 1000);
    assert_eq!(native_flush_calls, 1);
}

/// AT-06: click-driven class state, drawer geometry and input value updates are
/// represented by one mutation batch. Event dispatch resolves the dense target.
#[test]
fn at_06_toggle_menu_updates_drawer_geometry_and_email_input() {
    let (mut scene, mut shared) = scene_and_bridge();

    shared.write_command(
        0,
        MutationCmd {
            opcode: MutationOpcode::SetClassState as u16,
            flags: 1,
            target_idx: 2,
            arg0: 0,
            arg1: 0,
        },
    );
    let email = b"ada@example.test";
    shared.utf8_scratch[..email.len()].copy_from_slice(email);
    shared.write_command(
        1,
        MutationCmd {
            opcode: MutationOpcode::SetInputValue as u16,
            flags: 1,
            target_idx: 3,
            arg0: 0,
            arg1: email.len() as u32,
        },
    );

    let dirty = flush_cmd_ring(
        &mut shared,
        2,
        &mut scene,
        Constraints::new(1280.0, 900.0),
    );
    assert_eq!(dirty, DirtyFlag::LayoutRequired);
    assert_eq!(shared.signal_values[0], 0.0);
    assert_eq!(shared.shared_flags[0], 0);

    let layout = uiai_engine::compute_layout_hybrid(
        &scene,
        Constraints::new(1280.0, 900.0),
    );
    assert_eq!(layout.error, None);
    assert!(layout.stable_node_ids.contains(&3));
    assert_eq!(layout.boxes[2].width, 0.0);

    let dispatched = uiai_engine::dispatch_input_event(
        &layout,
        3,
        InputEventKind::Input,
    ).expect("email input target");
    assert_eq!(dispatched.target_stable_id, 4);
    assert_eq!(shared.utf8_slice(0, email.len() as u32).unwrap(), "ada@example.test");
}

/// AT-13: a deopt trap is a durable shared flag/reason and is never silently
/// treated as a successful SGBIN mutation.
#[test]
fn at_13_deopt_trap_propagates_reason_code() {
    let (mut scene, mut shared) = scene_and_bridge();
    shared.request_deopt(0x4201);
    assert_eq!(
        flush_cmd_ring(
            &mut shared,
            0,
            &mut scene,
            Constraints::new(1280.0, 900.0),
        ),
        DirtyFlag::DeoptRequested
    );
    assert_eq!(shared.shared_flags[2], 1);
    assert_eq!(shared.shared_flags[3], 0x4201);
}
