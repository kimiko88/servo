//! End-to-end legacy conversion and SGBIN/UIAI integration samples.

use uiai_engine::sgbin::SceneGraphView;
use uiai_engine::{
    compute_layout, convert_html_document, Constraints, NodeKind, PropertyValue, StylesheetIndex,
};

struct Sample {
    name: &'static str,
    html: &'static str,
    stylesheet: &'static str,
    expected_text: &'static str,
    expected_alt: &'static str,
}

fn samples() -> Vec<Sample> {
    vec![
        Sample {
            name: "Wikipedia-style article",
            html: r#"<!doctype html>
<html><head><style>
.article { display:block; max-width: 760px; margin: 0 auto; }
.article h1 { font-size: 32px; }
.article p { margin: 8px; line-height: 1.5; }
</style></head><body>
<main><article class="article">
<h1>Archive article: A History of Computing</h1>
<p>The first paragraph describes <a href="/history">early computing machines</a> and their influence.</p>
<img src="/archive.jpg" alt="A historical computer in a museum">
</article></main>
</body></html>"#,
            stylesheet: "",
            expected_text: "Archive article: A History of Computing",
            expected_alt: "A historical computer in a museum",
        },
        Sample {
            name: "responsive flex and grid landing",
            html: r#"<!doctype html>
<html><head><style>
.hero { display:flex; flex-direction:row; gap:24px; }
.cards { display:grid; grid-template-columns:repeat(3, 1fr); gap:16px; }
@media (min-width: 768px) { .hero { justify-content:space-between; } }
</style></head><body>
<section class="hero"><div><h1>Responsive landing</h1><p>Flexible hero content</p></div><img src="/hero.jpg" alt="Mountain landscape"></section>
<section class="cards"><article>Plan one</article><article>Plan two</article><article>Plan three</article></section>
</body></html>"#,
            stylesheet: "",
            expected_text: "Responsive landing",
            expected_alt: "Mountain landscape",
        },
        Sample {
            name: "login form with invalid controls",
            html: r#"<!doctype html>
<html><head><style>
input:invalid { border:2px solid #cc0000; }
input:valid { border:1px solid #00aa00; }
form { display:flex; flex-direction:column; gap:12px; }
</style></head><body>
<main><h1>Login account</h1>
<form action="/login" method="post">
<label for="email">Email address</label><input id="email" name="email" type="email" required placeholder="you@example.test">
<label for="password">Password</label><input id="password" name="password" type="password" required>
<button type="submit">Sign in</button>
</form>
<img src="/lock.png" alt="Secure account login">
</main></body></html>"#,
            stylesheet: "",
            expected_text: "Login account",
            expected_alt: "Secure account login",
        },
        Sample {
            name: "fixed navbar and stateful drawer",
            html: r#"<!doctype html>
<html><head><style>
.navbar { position:fixed; top:0; left:0; right:0; z-index:20; display:flex; }
.drawer { display:block; transform:translateX(-100%); }
.drawer.open { transform:translateX(0); opacity:1; }
</style></head><body>
<nav class="navbar"><img src="/logo.svg" alt="Site logo"><a href="/">Home</a><button>Menu</button></nav>
<aside class="drawer open" aria-label="Main menu"><h2>Navigation drawer</h2><a href="/account">Account settings</a></aside>
<main>Drawer content remains accessible</main>
</body></html>"#,
            stylesheet: "",
            expected_text: "Navigation drawer",
            expected_alt: "Site logo",
        },
        Sample {
            name: "dashboard with svg shadow and float",
            html: r#"<!doctype html>
<html><head><style>
.dashboard { display:grid; grid-template-columns: 2fr 1fr; gap:20px; }
.panel { box-shadow:0 2px 8px #00000033; padding:16px; }
.legacy-chart { float:left; width:40%; }
</style></head><body>
<main class="dashboard"><section class="panel">
<h1>Dashboard overview</h1>
<svg viewBox="0 0 100 40" role="img" aria-label="Revenue trend chart"><path d="M0 30 L30 12 L60 20 L100 2" /></svg>
<img src="/sales.png" alt="Monthly sales chart">
</section><aside class="panel legacy-chart">Legacy floated summary</aside></main>
</body></html>"#,
            stylesheet: "",
            expected_text: "Dashboard overview",
            expected_alt: "Monthly sales chart",
        },
    ]
}

#[test]
fn converter_integration_all_five_realistic_page_shapes_round_trip_and_layout() {
    for sample in samples() {
        let mut stylesheets = StylesheetIndex::default();
        if !sample.stylesheet.is_empty() {
            stylesheets.insert("/sample.css", sample.stylesheet);
        }
        let converted = convert_html_document(sample.html, &stylesheets)
            .unwrap_or_else(|error| panic!("{} conversion failed: {error}", sample.name));

        converted.document.check()
            .unwrap_or_else(|error| panic!("{} document validation failed: {error}", sample.name));
        assert!(
            converted.document.canonical_source.starts_with("media-type: text/uiai"),
            "{} missing canonical text/uiai source",
            sample.name
        );
        assert!(
            converted.document.text_content().contains(sample.expected_text),
            "{} lost visible text: {}",
            sample.name,
            sample.expected_text
        );
        assert!(
            converted.document.image_alternatives().contains(&sample.expected_alt),
            "{} lost img.alt: {}",
            sample.name,
            sample.expected_alt
        );

        let bytes = converted.document.write_sgbin()
            .unwrap_or_else(|error| panic!("{} SGBIN writer failed: {error}", sample.name));
        let view = SceneGraphView::parse_zero_copy(&bytes)
            .unwrap_or_else(|error| panic!("{} SGBIN zero-copy parse failed: {error}", sample.name));
        assert_eq!(view.node_count(), converted.document.nodes.len(), "{}", sample.name);

        let layout = compute_layout(&converted.document, Constraints::new(1280.0, 900.0));
        assert_eq!(layout.error, None, "{} layout failed: {:?}", sample.name, layout.error);
        assert_eq!(layout.boxes.len(), layout.nodes_visited, "{}", sample.name);
        assert_eq!(layout.constraints_pass_nodes, layout.nodes_visited, "{}", sample.name);
        assert_eq!(layout.sizes_pass_nodes, layout.nodes_visited, "{}", sample.name);
    }
}

#[test]
fn native_controls_positioning_and_gpu_wrappers_are_lowered_explicitly() {
    let html = r#"<nav style="position:fixed;top:0;z-index:5"><button>Menu</button></nav>
<form><input required><button type="submit">Send</button></form>
<div style="transform:translateX(4px);opacity:.8;overflow:hidden">Panel</div>
<svg viewBox="0 0 10 10"><path d="M0 0 L10 10"/></svg>"#;
    let result = convert_html_document(html, &StylesheetIndex::default()).expect("conversion");
    let kinds: Vec<NodeKind> = result.document.nodes.iter().map(|node| node.kind).collect();
    for kind in [NodeKind::Layer, NodeKind::Pin, NodeKind::Form, NodeKind::Input,
        NodeKind::Button, NodeKind::Transform, NodeKind::Effect, NodeKind::Clip, NodeKind::Svg] {
        assert!(kinds.contains(&kind), "missing native/layer node kind {kind:?}");
    }
    assert!(result.document.nodes.iter().any(|node| node.property("anchor").is_some()));
}

#[test]
fn class_state_compilation_is_linked_to_serialized_signal_references() {
    let result = convert_html_document(
        r#"<aside class="drawer open">Drawer</aside><button class="tab active">Tab</button>"#,
        &StylesheetIndex::default(),
    ).expect("conversion");
    assert_eq!(result.document.class_state_map.entries().len(), 2);
    assert_eq!(result.document.signals.len(), 2);
    for state in result.document.class_state_map.entries() {
        let node = result.document.nodes.iter().find(|node| node.stable_id == state.stable_node_id).unwrap();
        assert_eq!(
            node.property(&format!("state.{}", state.class_name)),
            Some(&PropertyValue::SignalRef(state.signal_index))
        );
    }
    let bytes = result.document.write_sgbin().expect("state signals serialize");
    SceneGraphView::parse_zero_copy(&bytes).expect("state signal references validate");
}

#[test]
fn at_03_text_and_image_alt_semantics_are_preserved() {
    // AT-03 acceptance oracle: no visible text node or non-empty image alternative
    // may disappear between HTML parsing, scene lowering, SGBIN serialization,
    // and the validated zero-copy reader.
    for sample in samples() {
        let result = convert_html_document(sample.html, &StylesheetIndex::default())
            .unwrap_or_else(|error| panic!("{} conversion failed: {error}", sample.name));
        assert!(result.document.text_content().contains(sample.expected_text));
        assert!(result.document.image_alternatives().contains(&sample.expected_alt));
        let bytes = result.document.write_sgbin().expect("write SGBIN");
        let view = SceneGraphView::parse_zero_copy(&bytes).expect("parse SGBIN");
        assert_eq!(view.node_count(), result.document.nodes.len());
    }
}

#[test]
fn float_dashboard_records_force_deopt_without_corrupting_document() {
    let result = convert_html_document(
        r#"<style>.legacy { float:left }</style><div class="legacy">Legacy content</div>"#,
        &StylesheetIndex::default(),
    ).expect("conversion report is produced even on deopt");
    assert!(result.document.check().is_ok());
    assert!(result.report.requires_deopt());
    assert!(result.report.entries.iter().any(|entry| entry.code == "CSS_FLOAT"));
}
