//! Servo-host integration acceptance tests for routing, PaintOps, animation and snapshots.

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use uiai_engine::{
    absolute_layout_boxes, compute_layout_hybrid, emit_paint_stream, snapshot_hydrated_scene,
    ClassStateBinding, Constraints, DocumentRepresentation, HydratedSnapshotCache,
    HydrationStability, HybridScene, NodeKind, PaintOpcode, PipelineSelectionInput,
    Property, PropertyValue, ResolvedDocument, SceneGraphView, SceneNode, Signal, SitePolicy,
    SitePolicyCache, SitePolicyKey, SnapshotKey, UiAiMode, UiAiModeStateMachine,
};
use uiai_engine::servo_host::POST_HYDRATION_STABILITY;

fn simple_document() -> ResolvedDocument {
    let mut document = ResolvedDocument::new();
    let mut panel = SceneNode::new(2, NodeKind::Box);
    panel.set_property(Property::new("width", PropertyValue::LengthU(120.0)));
    panel.set_property(Property::new("height", PropertyValue::LengthU(64.0)));
    panel.set_property(
        Property::new("background-color", PropertyValue::ColorRGBA8([0x22, 0x66, 0xaa, 0xff])),
    );
    panel.set_property(Property::new("text", PropertyValue::String("UIAI native".into())));
    panel.set_property(Property::new("font-size", PropertyValue::LengthU(16.0)));
    document.nodes[0].children.push(1);
    document.nodes.push(panel);
    document
}

/// AT-01: an explicitly declared text/uiai document builds native layout and
/// emits PaintOps whose geometry matches the hybrid layout within one CSS px.
#[test]
fn at_01_text_uiai_emits_native_paint_geometry() {
    let document = simple_document();
    document.check().expect("valid UIAI document");
    let bytes = document.write_sgbin().expect("serialize SGBIN");
    let view = SceneGraphView::parse_owned(bytes).expect("validate declared text/uiai SGBIN");
    let scene = HybridScene::new(view);
    let layout = compute_layout_hybrid(&scene, Constraints::new(640.0, 480.0));
    assert_eq!(layout.error, None);

    let paint = emit_paint_stream(&document, &layout).expect("paint emitter");
    paint.validate().expect("balanced paint stream");
    assert!(paint.ops.iter().any(|op| op.kind() == Ok(PaintOpcode::DrawRect)));
    assert!(paint.ops.iter().any(|op| op.kind() == Ok(PaintOpcode::DrawTextRun)));

    let absolute = absolute_layout_boxes(&layout);
    let background = paint.ops.iter().find(|op| op.kind() == Ok(PaintOpcode::DrawRect)).unwrap();
    let expected = absolute[1];
    let actual = background.bounds;
    assert!((actual[0] - expected.x).abs() <= 1.0);
    assert!((actual[1] - expected.y).abs() <= 1.0);
    assert!((actual[2] - expected.w).abs() <= 1.0);
    assert!((actual[3] - expected.h).abs() <= 1.0);
    assert_eq!(background.color_rgba8(), [0x22, 0x66, 0xaa, 0xff]);
}

/// AT-13: a legacy attachShadow deopt is propagated to the mode machine and
/// recorded as an explicit UIAI-general transition, not an HTML reinterpretation.
#[test]
fn at_13_attach_shadow_deopts_to_general_uiai_and_site_policy() {
    let mut machine = UiAiModeStateMachine::default();
    let input = PipelineSelectionInput {
        representation: DocumentRepresentation::ExplicitSgbin,
        engine_enabled: false,
        explicit_html_opt_in: false,
        sgbin_validated: true,
        conversion_requires_deopt: false,
        ui_ai_general_available: true,
        explicit_web_fallback_available: false,
    };
    assert_eq!(machine.select(input, None, None), UiAiMode::SgbinFastPath);
    assert_eq!(
        machine.request_deopt("attachShadow", true, false),
        UiAiMode::UiAiGeneral { reason: "attachShadow".to_owned() }
    );

    let now = Instant::now();
    let mut site_cache = SitePolicyCache::default();
    site_cache.insert(
        SitePolicyKey::new("https://example.test", "/spa"),
        SitePolicy::PreferUiAiGeneral,
        now,
    );
    assert_eq!(
        site_cache.get("https://example.test", "/spa/account", now),
        Some(SitePolicy::PreferUiAiGeneral)
    );
}

/// AT-14: snapshots include overlay/patch values and are not written until the
/// structural tree has remained stable for the full 150ms interval.
#[test]
fn at_14_post_hydration_snapshot_contains_the_effective_scene() {
    let mut document = simple_document();
    document.signals.push(Signal::constant(1.0));
    document.nodes[1].set_property(Property::new("state.hydrated", PropertyValue::SignalRef(0)));
    document.class_state_map.insert(ClassStateBinding {
        stable_node_id: 2,
        class_name: "hydrated".into(),
        signal_index: 0,
        enabled: true,
    });
    let bytes = document.write_sgbin().expect("SGBIN");
    let view = SceneGraphView::parse_owned(bytes).expect("base scene");
    let mut scene = HybridScene::new(view);
    scene.set_property(
        2,
        Property::new("text", PropertyValue::String("hydrated shell".into())),
    ).expect("apply hydration patch");

    let unique = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
    let root = std::env::temp_dir().join(format!("servo-uiai-at14-{unique}"));
    let cache = HydratedSnapshotCache::new(&root).expect("snapshot cache");
    let key = SnapshotKey::new("partition-default", "/dashboard");
    let now = Instant::now();
    let stability = HydrationStability::new(now);

    assert!(snapshot_hydrated_scene(
        &scene, &[1.0], &document.class_state_map, &stability,
        &cache, &key, now + Duration::from_millis(149),
    ).expect("unstable").is_none());

    let path = snapshot_hydrated_scene(
        &scene, &[1.0], &document.class_state_map, &stability,
        &cache, &key, now + POST_HYDRATION_STABILITY,
    ).expect("stable").expect("snapshot path");
    assert!(path.exists());
    let bytes = cache.load_bytes(&key).expect("read snapshot").expect("cache hit");
    let snapshot = SceneGraphView::parse_zero_copy(&bytes).expect("validate snapshot");
    assert_eq!(snapshot.property_str(1, "text").unwrap(), Some("hydrated shell"));
    std::fs::remove_dir_all(root).expect("cleanup");
}
