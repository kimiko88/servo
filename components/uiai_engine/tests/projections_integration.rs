use accesskit::{NodeId, Role};
use accesskit_consumer::Tree;
use uiai_engine::{
    apply_autofill_values, autofill_event_dispatch, build_accesskit_tree_update, compute_layout_hybrid,
    extract_form_data, Constraints, FlatTextIndex, HybridScene, InputEventKind, NodeKind, Property,
    PropertyValue, ResolvedDocument, SceneGraphView, SceneNode, TranslationPatch,
    AutofillValue,
};

fn property(key: &str, value: PropertyValue) -> Property {
    Property::new(key, value)
}

fn node(
    stable_id: u32,
    kind: NodeKind,
    tag: &str,
    properties: &[(&str, PropertyValue)],
    children: &[usize],
) -> SceneNode {
    let mut result = SceneNode::new(stable_id, kind);
    result.set_property(property("tag", PropertyValue::String(tag.to_owned())));
    for (key, value) in properties {
        result.set_property(property(key, value.clone()));
    }
    result.children = children.to_vec();
    result
}

fn full_page() -> ResolvedDocument {
    use NodeKind::*;

    let mut document = ResolvedDocument::new();
    document.nodes = vec![
        node(1, Root, "main", &[
            ("width", PropertyValue::LengthU(1024.0)),
            ("height", PropertyValue::LengthU(768.0)),
        ], &[1, 3, 6, 11]),
        node(2, Generic, "nav", &[
            ("width", PropertyValue::LengthU(1024.0)),
            ("height", PropertyValue::LengthU(48.0)),
        ], &[2]),
        node(3, Text, "span", &[
            ("text", PropertyValue::String("Home".to_owned())),
        ], &[]),
        node(4, Row, "header", &[
            ("width", PropertyValue::LengthU(1024.0)),
            ("height", PropertyValue::LengthU(120.0)),
            ("margin", PropertyValue::String("0 auto".to_owned())),
            ("margin.left", PropertyValue::String("auto".to_owned())),
            ("margin.right", PropertyValue::String("auto".to_owned())),
        ], &[4, 5]),
        node(5, Spacer, "spacer", &[], &[]),
        node(6, Text, "span", &[
            ("text", PropertyValue::String("UIAI Servo".to_owned())),
        ], &[]),
        node(7, Rich, "article", &[
            ("width", PropertyValue::LengthU(1024.0)),
            ("height", PropertyValue::LengthU(300.0)),
        ], &[7, 8, 10]),
        node(8, Run, "run", &[
            ("text", PropertyValue::String("Caffè ".to_owned())),
        ], &[]),
        node(9, Link, "a", &[
            ("attr.href", PropertyValue::String("https://example.test/".to_owned())),
        ], &[9]),
        node(10, Run, "run", &[
            ("text", PropertyValue::String("online".to_owned())),
        ], &[]),
        node(11, Image, "img", &[
            ("alt", PropertyValue::String("Diagramma UIAI".to_owned())),
            ("width", PropertyValue::LengthU(160.0)),
            ("height", PropertyValue::LengthU(90.0)),
        ], &[]),
        node(12, Form, "form", &[
            ("width", PropertyValue::LengthU(420.0)),
            ("height", PropertyValue::LengthU(180.0)),
        ], &[12, 13]),
        node(13, Input, "input", &[
            ("attr.type", PropertyValue::String("email".to_owned())),
            ("attr.name", PropertyValue::String("username".to_owned())),
            ("attr.placeholder", PropertyValue::String("Email".to_owned())),
            ("attr.required", PropertyValue::Bool(true)),
            ("attr.value", PropertyValue::String(String::new())),
        ], &[]),
        node(14, Input, "input", &[
            ("attr.type", PropertyValue::String("password".to_owned())),
            ("attr.name", PropertyValue::String("password".to_owned())),
            ("attr.placeholder", PropertyValue::String("Password".to_owned())),
            ("attr.value", PropertyValue::String(String::new())),
        ], &[]),
    ];
    document
}

fn scene_and_layout() -> (Vec<u8>, HybridScene<'static>, uiai_engine::HybridLayoutResult) {
    // The test intentionally uses the exact writer and validating zero-copy
    // reader used by the SGBIN fast path.
    let bytes = full_page().write_sgbin().expect("valid page serializes");
    let owned = bytes.clone();
    let view = SceneGraphView::parse_owned(owned).expect("SGBIN validates");
    let scene = HybridScene::new(view);
    let layout = compute_layout_hybrid(&scene, Constraints::new(1024.0, 768.0));
    assert!(layout.error.is_none(), "hybrid layout must resolve: {:?}", layout.error);
    (bytes, scene, layout)
}

#[test]
fn full_page_accessibility_tree_is_accepted_by_accesskit_consumer() {
    let (_bytes, scene, layout) = scene_and_layout();
    let update = build_accesskit_tree_update(&scene, &layout, Some(13))
        .expect("native accessibility projection");
    let role = |stable_id: u64| {
        update.nodes.iter()
            .find(|(id, _)| *id == NodeId::from(stable_id))
            .map(|(_, node)| node.role())
            .expect("accessible node exists")
    };
    assert_eq!(role(1), Role::Main);
    assert_eq!(role(2), Role::Navigation);
    assert_eq!(role(4), Role::Banner);
    assert_eq!(role(7), Role::Article);
    assert_eq!(role(11), Role::Image);
    assert_eq!(role(13), Role::TextInput);
    assert!(!update.nodes.iter().any(|(id, _)| *id == NodeId::from(5u64)));
    assert_eq!(update.focus, NodeId::from(13u64));
    // Tree::new validates parent/child consistency and rejects invalid topology.
    let tree = Tree::new(update, true);
    let _ = tree;
}

#[test]
fn autofill_projection_and_writeback_round_trip() {
    let (_bytes, mut scene, layout) = scene_and_layout();
    let forms = extract_form_data(&layout);
    assert_eq!(forms.forms.len(), 1);
    assert_eq!(forms.forms[0].fields.len(), 2);
    assert_eq!(forms.forms[0].fields[0].name, "username");
    assert_eq!(forms.forms[0].fields[0].kind, "email");
    assert!(forms.forms[0].fields[0].required);

    let username_id = forms.forms[0].fields[0].stable_node_id;
    let events = apply_autofill_values(
        &mut scene,
        &layout,
        &[AutofillValue {
            stable_node_id: username_id,
            value: "teacher@example.test".to_owned(),
        }],
    ).expect("autofill should update existing input");
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].value, "teacher@example.test");
    assert_eq!(autofill_event_dispatch(&events[0]).kind, InputEventKind::Input);

    let refreshed = compute_layout_hybrid(&scene, Constraints::new(1024.0, 768.0));
    assert_eq!(
        refreshed.properties[events[0].target_node_index].iter()
            .find(|property| property.key == "attr.value")
            .and_then(|property| match &property.value {
                PropertyValue::String(value) => Some(value.as_str()),
                _ => None,
            }),
        Some("teacher@example.test")
    );
}

#[test]
fn autofill_rejects_all_targets_before_any_write() {
    let (_bytes, mut scene, layout) = scene_and_layout();
    let username_id = extract_form_data(&layout).forms[0].fields[0].stable_node_id;
    let result = apply_autofill_values(
        &mut scene,
        &layout,
        &[
            AutofillValue {
                stable_node_id: username_id,
                value: "should-not-be-written@example.test".to_owned(),
            },
            AutofillValue {
                stable_node_id: u32::MAX,
                value: "unknown".to_owned(),
            },
        ],
    );
    assert!(result.is_err());

    let refreshed = compute_layout_hybrid(&scene, Constraints::new(1024.0, 768.0));
    let username_index = layout.stable_node_ids.iter().position(|id| *id == username_id).unwrap();
    let current_value = refreshed.properties[username_index].iter()
        .find(|property| property.key == "attr.value")
        .and_then(|property| match &property.value {
            PropertyValue::String(value) => Some(value.as_str()),
            _ => None,
        });
    assert_eq!(current_value, Some(""));
}

#[test]
fn ctrl_f_cross_node_text_and_at15_box_model_use_the_same_snapshot() {
    let (_bytes, mut scene, layout) = scene_and_layout();
    let mut text = FlatTextIndex::from_layout(&layout);
    assert_eq!(text.full_text, "Home\nUIAI Servo\nCaffè online");
    let matches = text.find_matches("è on", true);
    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0].node_indices.len(), 2);
    let highlight = text.highlight_paint_ops(&matches);
    assert_eq!(highlight.len(), 2);

    let article_index = layout.kinds.iter().enumerate().position(|(index, kind)| {
        *kind == NodeKind::Rich && layout.properties.get(index).is_some_and(|properties|
            properties.iter().any(|property| property.key == "tag"
                && property.value == PropertyValue::String("article".to_owned())))
    }).expect("article node exists");
    let article_box = layout.boxes[article_index];
    assert!(article_box.width >= 0.0 && article_box.height >= 0.0);

    let update = build_accesskit_tree_update(&scene, &layout, None)
        .expect("AccessKit update remains valid alongside find overlay");
    let _tree = Tree::new(update, true);

    // Translation is a text-property patch over the same stable nodes.
    let stable_ids_before = layout.stable_node_ids.clone();
    let patches = text.apply_translations_to_scene(&mut scene, &[
        TranslationPatch { node_idx: matches[0].node_indices[0], translated_text: "Coffee ".to_owned() },
        TranslationPatch { node_idx: matches[0].node_indices[1], translated_text: "online".to_owned() },
    ]).expect("translation round trip updates existing scene properties");
    assert_eq!(patches.len(), 2);
    let translated = compute_layout_hybrid(&scene, Constraints::new(1024.0, 768.0));
    assert_eq!(translated.stable_node_ids, stable_ids_before);
    assert_eq!(FlatTextIndex::from_layout(&translated).full_text, "Home\nUIAI Servo\nCoffee online");
}
