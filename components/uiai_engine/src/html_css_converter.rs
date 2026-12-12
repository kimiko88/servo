//! Explicit legacy HTML/CSS lowering into a canonical UIAI scene.
//!
//! The converter is an opt-in import API and does not change Servo's HTML,
//! DOM, CSS, Stylo, or JavaScript processing. It uses a bounded integrated
//! tokenizer and a deterministic subset of CSS selector/cascade processing.
//! Constructs outside that subset are reported and may force deoptimization.

use std::collections::BTreeMap;

use crate::{
    ClassStateBinding, ConversionReport, ConversionSeverity, NodeKind, Property, PropertyValue,
    ResolvedDocument, SceneNode, Signal,
};

/// Index of externally fetched stylesheets, keyed by their document href.
/// Fetching and origin/CSP checks remain the caller's responsibility.
#[derive(Clone, Debug, Default)]
pub struct StylesheetIndex {
    sheets: BTreeMap<String, String>,
}

impl StylesheetIndex {
    /// Register CSS text for a stylesheet URL.
    pub fn insert(&mut self, href: impl Into<String>, css: impl Into<String>) {
        self.sheets.insert(href.into(), css.into());
    }

    /// Find a previously registered stylesheet.
    pub fn get(&self, href: &str) -> Option<&str> {
        self.sheets.get(href).map(String::as_str)
    }

    /// Number of registered stylesheets.
    pub fn len(&self) -> usize {
        self.sheets.len()
    }

    /// Whether there are no external stylesheets.
    pub fn is_empty(&self) -> bool {
        self.sheets.is_empty()
    }
}

/// Theme, traits, and containing element inherited by a fragment.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ConversionContext {
    /// Inherited theme or color scheme.
    pub theme: Option<String>,
    /// Explicit inherited UIAI traits.
    pub traits: Vec<String>,
    /// Containing element tag, where known.
    pub parent_tag: Option<String>,
}

/// The lowered document and its diagnostic report.
#[derive(Clone, Debug)]
pub struct ConversionResult {
    /// Resolved UIAI graph.
    pub document: ResolvedDocument,
    /// Ordered diagnostics emitted while lowering.
    pub report: ConversionReport,
}

/// A fatal conversion error.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ConversionError {
    /// Input exceeds the configured parser limit.
    InputTooLarge,
    /// A tag could not be tokenized.
    MalformedTag { offset: usize },
    /// The graph exceeds the supported stable identity domain.
    TooManyNodes,
    /// The generated graph failed structural validation.
    InvalidDocument(String),
}

impl std::fmt::Display for ConversionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for ConversionError {}

#[derive(Clone, Debug)]
struct DomNode {
    tag: String,
    attrs: BTreeMap<String, String>,
    text: Option<String>,
    children: Vec<usize>,
    parent: Option<usize>,
}

impl DomNode {
    fn element(tag: impl Into<String>, attrs: BTreeMap<String, String>, parent: Option<usize>) -> Self {
        Self { tag: tag.into(), attrs, text: None, children: Vec::new(), parent }
    }

    fn text(value: String, parent: usize) -> Self {
        Self {
            tag: "#text".to_owned(),
            attrs: BTreeMap::new(),
            text: Some(value),
            children: Vec::new(),
            parent: Some(parent),
        }
    }

    fn attr(&self, name: &str) -> Option<&str> {
        self.attrs.get(name).map(String::as_str)
    }

    fn has_class(&self, name: &str) -> bool {
        self.attr("class").unwrap_or_default().split_ascii_whitespace().any(|v| v == name)
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct Specificity {
    inline: u16,
    id: u16,
    class_attr_pseudo: u16,
    tag: u16,
    order: u32,
}

impl Specificity {
    fn selector(selector: &str, order: u32) -> Self {
        let mut result = Self { inline: 0, id: 0, class_attr_pseudo: 0, tag: 0, order };
        let chars: Vec<char> = selector.chars().collect();
        let mut index = 0;
        while index < chars.len() {
            match chars[index] {
                '#' => result.id = result.id.saturating_add(1),
                '.' | '[' => result.class_attr_pseudo = result.class_attr_pseudo.saturating_add(1),
                ':' => {
                    if chars.get(index + 1) == Some(&':') {
                        result.tag = result.tag.saturating_add(1);
                        index += 1;
                    } else {
                        result.class_attr_pseudo = result.class_attr_pseudo.saturating_add(1);
                    }
                },
                '*' | '>' | '+' | '~' | ' ' | ',' => {},
                value if value.is_ascii_alphabetic()
                    && (index == 0 || matches!(chars[index - 1], ' ' | '>' | '+' | '~' | ',')) =>
                {
                    result.tag = result.tag.saturating_add(1);
                },
                _ => {},
            }
            index += 1;
        }
        result
    }
}

#[derive(Clone, Debug)]
struct Declaration {
    name: String,
    value: String,
    important: bool,
}

#[derive(Clone, Debug)]
struct CssRule {
    selector: String,
    specificity: Specificity,
    declarations: Vec<Declaration>,
}

#[derive(Clone, Debug)]
struct Winner {
    specificity: Specificity,
    important: bool,
    value: String,
}

type ComputedStyle = BTreeMap<String, String>;

/// Convert a complete HTML document. This API is never selected by content
/// sniffing; the embedding layer must explicitly choose the import pipeline.
pub fn convert_html_document(
    html: &str,
    stylesheet_index: &StylesheetIndex,
) -> Result<ConversionResult, ConversionError> {
    convert_html_fragment(html, &ConversionContext::default(), stylesheet_index)
}

/// Convert an HTML fragment with inherited context and external stylesheet index.
pub fn convert_html_fragment(
    fragment_html: &str,
    inherited_ctx: &ConversionContext,
    stylesheet_index: &StylesheetIndex,
) -> Result<ConversionResult, ConversionError> {
    if fragment_html.len() > 16 * 1024 * 1024 {
        return Err(ConversionError::InputTooLarge);
    }

    let (dom, mut report) = parse_html(fragment_html)?;
    let mut css_texts = Vec::new();
    for node in &dom {
        match node.tag.as_str() {
            "style" => {
                let text = node.children.iter().filter_map(|index| dom[*index].text.as_deref()).collect::<String>();
                css_texts.push(text);
            },
            "link" if node.attr("rel").unwrap_or_default()
                .split_ascii_whitespace().any(|rel| rel.eq_ignore_ascii_case("stylesheet")) =>
            {
                if let Some(href) = node.attr("href") {
                    if let Some(css) = stylesheet_index.get(href) {
                        css_texts.push(css.to_owned());
                    } else {
                        report.approx(
                            "CSS_EXTERNAL_NOT_INDEXED",
                            format!("Stylesheet {href} was not provided to StylesheetIndex; its rules were not evaluated."),
                        );
                    }
                }
            },
            "script" => {
                let script = node.children.iter().filter_map(|index| dom[*index].text.as_deref()).collect::<String>();
                if script.to_ascii_lowercase().contains("document.write") {
                    report.force_deopt(
                        "DOCUMENT_WRITE",
                        "document.write requires the dynamic Servo document-writing algorithm.",
                    );
                }
                report.info(
                    "SCRIPT_NOT_EXECUTED",
                    "Static conversion does not execute scripts; Servo's script pipeline remains authoritative.",
                );
            },
            "template" if node.attrs.contains_key("shadowrootmode") => report.force_deopt(
                "DECLARATIVE_SHADOW_ROOT",
                "Declarative shadow roots require the native DOM and shadow-tree lifecycle.",
            ),
            _ => {},
        }
    }

    let mut rules = Vec::new();
    let mut rule_order = 0_u32;
    for css in &css_texts {
        parse_stylesheet(css, &mut rules, &mut rule_order, &mut report);
    }

    let mut styles = vec![ComputedStyle::new(); dom.len()];
    for (index, node) in dom.iter().enumerate() {
        if node.tag != "#text" {
            styles[index] = compute_style_for_element(index, &dom, &rules);
        }
    }

    // Precompile both sides of each recognized class-state selector. Each
    // element receives only state classes whose rules affect its computed style,
    // plus state classes already present in its source class attribute.
    let candidate_states = stateful_classes_in_rules(&rules);
    let mut state_classes = vec![Vec::<(String, bool)>::new(); dom.len()];
    let mut state_variants = vec![BTreeMap::<String, PropertyValue>::new(); dom.len()];
    for index in 0..dom.len() {
        if dom[index].tag == "#text" {
            continue;
        }
        let current_classes: std::collections::HashSet<&str> =
            dom[index].attr("class").unwrap_or_default().split_ascii_whitespace().collect();
        let mut candidates = candidate_states.clone();
        for class_name in &current_classes {
            if stateful_class(class_name) && !candidates.iter().any(|entry| entry == class_name) {
                candidates.push((*class_name).to_owned());
            }
        }
        candidates.sort();
        candidates.dedup();

        for class_name in candidates {
            let enabled = current_classes.contains(class_name.as_str());
            let mut dom_on = dom.clone();
            let mut on_classes: Vec<String> = dom_on[index]
                .attr("class")
                .unwrap_or_default()
                .split_ascii_whitespace()
                .map(str::to_owned)
                .collect();
            if !on_classes.iter().any(|value| value == &class_name) {
                on_classes.push(class_name.clone());
            }
            dom_on[index].attrs.insert("class".to_owned(), on_classes.join(" "));
            let on_style = compute_style_for_element(index, &dom_on, &rules);

            let mut dom_off = dom.clone();
            let off_classes: Vec<String> = dom_off[index]
                .attr("class")
                .unwrap_or_default()
                .split_ascii_whitespace()
                .filter(|value| *value != class_name.as_str())
                .map(str::to_owned)
                .collect();
            dom_off[index].attrs.insert("class".to_owned(), off_classes.join(" "));
            let off_style = compute_style_for_element(index, &dom_off, &rules);

            let mut state_changed = false;
            for property in state_variant_properties() {
                let on_value = on_style.get(*property);
                let off_value = off_style.get(*property);
                if on_value == off_value {
                    continue;
                }
                let Some(on_value) = on_value else { continue };
                let Some(off_value) = off_value else { continue };
                let target_property = state_variant_target_property(property);
                state_variants[index].insert(
                    format!("state.{class_name}.{target_property}.on"),
                    state_variant_value(property, on_value),
                );
                state_variants[index].insert(
                    format!("state.{class_name}.{target_property}.off"),
                    state_variant_value(property, off_value),
                );
                state_changed = true;
            }
            if enabled || state_changed {
                state_classes[index].push((class_name, enabled));
            }
        }
    }

    normalize_sibling_margins(&dom, &mut styles, &mut report);

    let mut context = inherited_ctx.clone();
    if context.theme.is_none() {
        context.theme = dom.iter().find_map(|node| {
            node.attr("data-theme").or_else(|| node.attr("data-color-scheme")).map(str::to_owned)
        });
    }
    for node in &dom {
        if let Some(value) = node.attr("data-trait") {
            context.traits.extend(value.split_ascii_whitespace().map(str::to_owned));
        }
    }
    context.traits.sort();
    context.traits.dedup();

    let mut document = ResolvedDocument::new();
    if let Some(theme) = context.theme {
        document.nodes[0].set_property(Property::new("theme", PropertyValue::String(theme)));
    }
    if !context.traits.is_empty() {
        document.nodes[0].set_property(Property::new("trait", PropertyValue::String(context.traits.join(" "))));
    }
    if let Some(parent_tag) = &context.parent_tag {
        document.nodes[0].set_property(Property::new("parent-tag", PropertyValue::String(parent_tag.clone())));
    }

    let mut next_id = 2_u32;
    let mut state_bindings = Vec::new();
    let mut root_children = Vec::new();
    for child in &dom[0].children {
        if let Some(node) = lower_node(
            *child, &dom, &styles, &state_classes, &state_variants, &mut next_id, &mut document.signals,
            &mut state_bindings, &mut report,
        )? {
            root_children.push(node);
        }
    }

    let mut flat_nodes = vec![SceneNode::new(1, NodeKind::Root)];
    flat_nodes[0].properties = document.nodes[0].properties.clone();
    append_preorder(&root_children, &mut flat_nodes)?;
    assign_children_preorder(&mut flat_nodes, &root_children)?;
    document.nodes = flat_nodes;
    for binding in state_bindings {
        document.class_state_map.insert(binding);
    }
    document.report = report.clone();
    document.canonical_source = canonical_uiai_source(&document);
    document.check().map_err(|error| ConversionError::InvalidDocument(error.to_string()))?;
    Ok(ConversionResult { document, report })
}

#[derive(Clone, Debug)]
struct UiNode {
    stable_id: u32,
    kind: NodeKind,
    properties: BTreeMap<String, PropertyValue>,
    children: Vec<UiNode>,
}

impl UiNode {
    fn new(stable_id: u32, kind: NodeKind) -> Self {
        Self { stable_id, kind, properties: BTreeMap::new(), children: Vec::new() }
    }

    fn set(&mut self, key: impl Into<String>, value: PropertyValue) {
        self.properties.insert(key.into(), value);
    }
}

fn lower_node(
    dom_index: usize,
    dom: &[DomNode],
    styles: &[ComputedStyle],
    state_classes: &[Vec<(String, bool)>],
    state_variants: &[BTreeMap<String, PropertyValue>],
    next_id: &mut u32,
    signals: &mut Vec<Signal>,
    states: &mut Vec<ClassStateBinding>,
    report: &mut ConversionReport,
) -> Result<Option<UiNode>, ConversionError> {
    let element = &dom[dom_index];
    if element.tag == "#text" {
        let text = element.text.as_deref().unwrap_or_default();
        if text.is_empty() {
            return Ok(None);
        }
        let mut node = UiNode::new(alloc_id(next_id)?, NodeKind::Text);
        node.set("text", PropertyValue::String(text.to_owned()));
        return Ok(Some(node));
    }
    if matches!(element.tag.as_str(), "head" | "style" | "script" | "link" | "meta" | "title" | "base" | "noscript" | "template") {
        return Ok(None);
    }

    let style = &styles[dom_index];
    let mut kind = native_kind(&element.tag);
    if kind == NodeKind::Generic {
        kind = match style.get("display").map(String::as_str) {
            Some("flex" | "inline-flex") if style.get("flex-direction").is_some_and(|v| v.starts_with("column")) => NodeKind::Col,
            Some("flex" | "inline-flex") => NodeKind::Row,
            Some("grid" | "inline-grid") => NodeKind::Grid,
            Some("inline") => NodeKind::Rich,
            _ => NodeKind::Col,
        };
    }

    let mut node = UiNode::new(alloc_id(next_id)?, kind);
    node.set("tag", PropertyValue::String(element.tag.clone()));

    if let Some(role) = element.attr("role").or_else(|| semantic_role(&element.tag)) {
        node.set("as", PropertyValue::String(role.to_owned()));
    }
    for (name, value) in &element.attrs {
        let meaningful = name == "id" || name == "class" || name == "title" || name == "role"
            || name == "aria-label" || name.starts_with("aria-") || name.starts_with("data-")
            || matches!(name.as_str(), "href" | "src" | "alt" | "type" | "name" | "value"
                | "placeholder" | "required" | "disabled" | "checked" | "for" | "min" | "max"
                | "step" | "autocomplete" | "method" | "action");
        if meaningful && name != "data-theme" && name != "data-trait" {
            node.set(format!("attr.{name}"), PropertyValue::String(value.clone()));
        } else if name != "style" && name != "rel" {
            report.info("HTML_ATTRIBUTE_RETAINED", format!("Unmapped attribute {name} is preserved as opaque metadata."));
            node.set(format!("attr.{name}"), PropertyValue::String(value.clone()));
        }
    }

    for (name, value) in style {
        if name.starts_with("margin") || name == "uiai-margin-pad" {
            continue;
        }
        match name.as_str() {
            "display" => {
                node.set("display", PropertyValue::String(value.clone()));
                if value == "none" {
                    node.set("visible", PropertyValue::Bool(false));
                    report.force_deopt("CSS_DISPLAY_NONE", "display:none requires subtree suppression in the compatibility layout pipeline.");
                }
            },
            "flex-direction" | "position" => {},
            "z-index" => node.set("z", css_value(value)),
            "gap" | "row-gap" | "column-gap" | "width" | "height" | "min-width" | "min-height"
            | "max-width" | "max-height" | "padding" | "padding-top" | "padding-right"
            | "padding-bottom" | "padding-left" => node.set(name.clone(), css_value(value)),
            "align-items" => node.set("align", PropertyValue::String(value.clone())),
            "justify-content" => node.set("pack", PropertyValue::String(map_justify(value).to_owned())),
            "transform" => node.set("transform", PropertyValue::String(value.clone())),
            "opacity" => {
                let opacity = css_value(value);
                node.set("opacity", opacity.clone());
                node.set("effect.opacity", opacity);
            },
            "backdrop-filter" => node.set("effect.backdrop-filter", css_value(value)),
            "visibility" => node.set("visibility", PropertyValue::String(value.clone())),
            "overflow" if value == "hidden" || value == "clip" => node.set("clip.overflow", PropertyValue::String(value.clone())),
            "float" => report.force_deopt("CSS_FLOAT", "CSS float requires the Servo legacy layout path."),
            "color-scheme" => node.set("theme", PropertyValue::String(value.clone())),
            "content" => {
                node.set("css.content", PropertyValue::String(value.clone()));
                if value != "none" && value != "normal" {
                    report.force_deopt("CSS_GENERATED_CONTENT", "Generated CSS content cannot be lowered losslessly.");
                }
            },
            _ => {
                // Unknown declarations are not lost: they survive as opaque canonical metadata.
                node.set(format!("css.{name}"), PropertyValue::String(value.clone()));
                report.info("CSS_DECLARATION_RETAINED", format!("CSS declaration {name} is retained as opaque metadata."));
            },
        }
    }

    if let Some(classes) = element.attr("class") {
        node.set("class", PropertyValue::String(classes.to_owned()));
    }
    for (class_name, enabled) in state_classes.get(dom_index).into_iter().flatten() {
        let signal_index = u32::try_from(signals.len()).map_err(|_| ConversionError::TooManyNodes)?;
        signals.push(Signal::constant(if *enabled { 1.0 } else { 0.0 }));
        node.set(
            format!("state.{class_name}"),
            PropertyValue::SignalRef(signal_index),
        );
        if let Some(variants) = state_variants.get(dom_index) {
            for (key, value) in variants.iter().filter(|(key, _)| {
                key.starts_with(&format!("state.{class_name}."))
            }) {
                node.set(key.clone(), value.clone());
            }
        }
        states.push(ClassStateBinding {
            stable_node_id: node.stable_id,
            class_name: class_name.clone(),
            signal_index,
            enabled: *enabled,
        });
    }

    if element.tag == "img" {
        node.set("alt", PropertyValue::String(element.attr("alt").unwrap_or_default().to_owned()));
        if let Some(src) = element.attr("src") {
            node.set("src", PropertyValue::String(src.to_owned()));
        }
    }
    if element.tag == "input" {
        node.set("input.type", PropertyValue::String(element.attr("type").unwrap_or("text").to_owned()));
        node.set("input.required", PropertyValue::Bool(element.attrs.contains_key("required")));
    }
    if element.tag == "form" {
        node.set("form.method", PropertyValue::String(element.attr("method").unwrap_or("get").to_owned()));
    }
    if node.kind == NodeKind::Col && !style.contains_key("align-items") {
        node.set("align", PropertyValue::String("stretch".to_owned()));
    }

    for child in &element.children {
        if let Some(lowered) = lower_node(*child, dom, styles, state_classes, state_variants, next_id, signals, states, report)? {
            node.children.push(lowered);
        }
    }
    let has_text = node.children.iter().any(|child| {
        child.kind == NodeKind::Text
            && matches!(child.properties.get("text"), Some(PropertyValue::String(value)) if !value.trim().is_empty())
    });
    let has_elements = node.children.iter().any(|child| child.kind != NodeKind::Text);
    if has_text && has_elements {
        node.kind = NodeKind::Rich;
        report.info("MIXED_CONTENT_RICH", "Mixed text and element content became an ordered rich node with run children.");
    }
    for child in &mut node.children {
        if child.kind == NodeKind::Text {
            child.kind = NodeKind::Run;
        }
    }

    // Layout-affecting positioning is explicit: Layer > Pin > content.
    if matches!(style.get("position").map(String::as_str), Some("fixed" | "sticky" | "absolute")) {
        let mut pin = UiNode::new(alloc_id(next_id)?, NodeKind::Pin);
        let mut anchors = Vec::new();
        for side in ["top", "right", "bottom", "left"] {
            if let Some(value) = style.get(side) {
                anchors.push(format!("{side}:{value}"));
            }
        }
        pin.set("anchor", PropertyValue::String(if anchors.is_empty() { "top:left".to_owned() } else { anchors.join(",") }));
        pin.set("position", PropertyValue::String(style["position"].clone()));
        pin.children.push(node);
        let mut layer = UiNode::new(alloc_id(next_id)?, NodeKind::Layer);
        layer.set("z", css_value(style.get("z-index").map(String::as_str).unwrap_or("0")));
        layer.children.push(pin);
        node = layer;
    }
    if let Some(transform) = style.get("transform") {
        let mut wrapper = UiNode::new(alloc_id(next_id)?, NodeKind::Transform);
        wrapper.set("transform", PropertyValue::String(transform.clone()));
        wrapper.children.push(node);
        node = wrapper;
    }
    if style.contains_key("opacity") || style.contains_key("backdrop-filter") {
        let mut wrapper = UiNode::new(alloc_id(next_id)?, NodeKind::Effect);
        for property in ["opacity", "backdrop-filter"] {
            if let Some(value) = style.get(property) {
                wrapper.set(property, css_value(value));
            }
        }
        wrapper.children.push(node);
        node = wrapper;
    }
    if style.get("overflow").is_some_and(|value| value == "hidden" || value == "clip") {
        let mut wrapper = UiNode::new(alloc_id(next_id)?, NodeKind::Clip);
        wrapper.set("overflow", PropertyValue::String(style["overflow"].clone()));
        wrapper.children.push(node);
        node = wrapper;
    }
    if let Some(margin_pad) = style.get("uiai-margin-pad") {
        let mut wrapper = UiNode::new(alloc_id(next_id)?, NodeKind::Box);
        wrapper.set("pad", PropertyValue::String(margin_pad.clone()));
        wrapper.children.push(node);
        node = wrapper;
    }
    if let Some(margin) = style.get("margin") {
        let values: Vec<&str> = margin.split_ascii_whitespace().collect();
        if values.iter().any(|part| *part == "auto") {
            node.set("pack", PropertyValue::String("center".to_owned()));
        }
    }
    Ok(Some(node))
}

fn native_kind(tag: &str) -> NodeKind {
    match tag {
        "form" => NodeKind::Form,
        "input" | "select" | "textarea" => NodeKind::Input,
        "button" => NodeKind::Button,
        "img" => NodeKind::Image,
        "svg" => NodeKind::Svg,
        "a" => NodeKind::Link,
        _ => NodeKind::Generic,
    }
}

fn semantic_role(tag: &str) -> Option<&'static str> {
    match tag {
        "main" => Some("main"),
        "nav" => Some("navigation"),
        "article" => Some("article"),
        "section" => Some("region"),
        "aside" => Some("complementary"),
        "header" => Some("banner"),
        "footer" => Some("contentinfo"),
        "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => Some("heading"),
        "p" => Some("paragraph"),
        "ul" | "ol" => Some("list"),
        "li" => Some("listitem"),
        _ => None,
    }
}

fn stateful_class(name: &str) -> bool {
    matches!(name, "open" | "active" | "selected" | "expanded" | "collapsed" | "visible" | "hidden")
}

fn alloc_id(next: &mut u32) -> Result<u32, ConversionError> {
    let id = *next;
    *next = next.checked_add(1).ok_or(ConversionError::TooManyNodes)?;
    Ok(id)
}

fn append_preorder(children: &[UiNode], output: &mut Vec<SceneNode>) -> Result<(), ConversionError> {
    for child in children {
        let mut node = SceneNode::new(child.stable_id, child.kind);
        for (key, value) in &child.properties {
            node.set_property(Property::new(key.clone(), value.clone()));
        }
        output.push(node);
        append_preorder(&child.children, output)?;
    }
    Ok(())
}

fn assign_children_preorder(output: &mut [SceneNode], roots: &[UiNode]) -> Result<(), ConversionError> {
    let mut next_index = 1_usize;
    let mut stack: Vec<(usize, &UiNode)> = roots.iter().rev().map(|node| (0, node)).collect();
    while let Some((parent, node)) = stack.pop() {
        let index = next_index;
        next_index = next_index.checked_add(1).ok_or(ConversionError::TooManyNodes)?;
        output[parent].children.push(index);
        for child in node.children.iter().rev() {
            stack.push((index, child));
        }
    }
    Ok(())
}

fn canonical_uiai_source(document: &ResolvedDocument) -> String {
    let mut result = String::from("media-type: text/uiai\nuiai 1.0 {\n");
    for (index, node) in document.nodes.iter().enumerate() {
        result.push_str(&format!("  node {index} kind={} id={} children={:?} {{", node.kind as u16, node.stable_id, node.children));
        for property in &node.properties {
            result.push_str(&format!(" {}={};", property.key, canonical_value(&property.value)));
        }
        result.push_str(" }\n");
    }
    result.push_str("}\n");
    result
}

fn canonical_value(value: &PropertyValue) -> String {
    match value {
        PropertyValue::Bool(value) => value.to_string(),
        PropertyValue::I64(value) => value.to_string(),
        PropertyValue::F32(value) | PropertyValue::LengthU(value) | PropertyValue::PercentF32(value)
        | PropertyValue::AngleRadF32(value) | PropertyValue::GridTrackFrF32(value) => value.to_string(),
        PropertyValue::String(value) => format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\"")),
        PropertyValue::NodeRef(value) | PropertyValue::SignalRef(value) => value.to_string(),
        PropertyValue::Null => "null".to_owned(),
        PropertyValue::ColorRGBA8([r, g, b, a]) => format!("#{r:02x}{g:02x}{b:02x}{a:02x}"),
        PropertyValue::DurationMs(value) => format!("{value}ms"),
    }
}

fn normalize_sibling_margins(dom: &[DomNode], styles: &mut [ComputedStyle], report: &mut ConversionReport) {
    for (parent, element) in dom.iter().enumerate() {
        let children: Vec<usize> = element.children.iter().copied()
            .filter(|child| dom[*child].tag != "#text").collect();
        if children.is_empty() { continue; }
        let margins: Vec<[String; 4]> = children.iter().map(|child| expanded_margin(&styles[*child])).collect();
        let first = &margins[0];
        let uniform = children.len() > 1
            && first[0] == first[2]
            && first[1] == first[3]
            && margins.iter().all(|margin| margin == first);
        if uniform && first.iter().any(|value| value != "0" && value != "auto") {
            if first[0] != "0" && first[0] != "auto" {
                styles[parent].insert("row-gap".to_owned(), first[0].clone());
            }
            if first[1] != "0" && first[1] != "auto" {
                styles[parent].insert("column-gap".to_owned(), first[1].clone());
            }
            if first[0] == first[1] {
                styles[parent].insert("gap".to_owned(), first[0].clone());
            }
            for child in children { remove_margins(&mut styles[child]); }
            report.approx("MARGIN_TO_GAP", "Uniform sibling margins were normalized to explicit parent row-gap/column-gap values.");
            continue;
        }
        for (child, margin) in children.into_iter().zip(margins) {
            let has_auto = margin.iter().any(|value| value == "auto");
            let has_spacing = margin.iter().any(|value| value != "0" && value != "auto");
            if has_spacing {
                styles[child].insert("uiai-margin-pad".to_owned(), margin.join(" "));
                report.approx("MARGIN_TO_PAD_WRAPPER", "Residual margin was preserved by an explicit Box pad wrapper.");
            }
            if has_auto {
                styles[child].insert("margin".to_owned(), margin.join(" "));
            } else {
                remove_margins(&mut styles[child]);
            }
        }
    }
}

fn expanded_margin(style: &ComputedStyle) -> [String; 4] {
    if let Some(value) = style.get("margin") {
        let values: Vec<&str> = value.split_ascii_whitespace().collect();
        return match values.as_slice() {
            [all] => [(*all).into(), (*all).into(), (*all).into(), (*all).into()],
            [vertical, horizontal] => [(*vertical).into(), (*horizontal).into(), (*vertical).into(), (*horizontal).into()],
            [top, horizontal, bottom] => [(*top).into(), (*horizontal).into(), (*bottom).into(), (*horizontal).into()],
            [top, right, bottom, left, ..] => [(*top).into(), (*right).into(), (*bottom).into(), (*left).into()],
            _ => ["0".into(), "0".into(), "0".into(), "0".into()],
        };
    }
    [
        style.get("margin-top").cloned().unwrap_or_else(|| "0".into()),
        style.get("margin-right").cloned().unwrap_or_else(|| "0".into()),
        style.get("margin-bottom").cloned().unwrap_or_else(|| "0".into()),
        style.get("margin-left").cloned().unwrap_or_else(|| "0".into()),
    ]
}

fn remove_margins(style: &mut ComputedStyle) {
    for key in ["margin", "margin-top", "margin-right", "margin-bottom", "margin-left"] {
        style.remove(key);
    }
}

fn css_value(value: &str) -> PropertyValue {
    let value = value.trim();
    if let Some(hex) = value.strip_prefix('#') {
        if hex.len() == 6 || hex.len() == 8 {
            let parse = |range: std::ops::Range<usize>| u8::from_str_radix(&hex[range], 16).ok();
            if let (Some(r), Some(g), Some(b)) = (parse(0..2), parse(2..4), parse(4..6)) {
                let a = if hex.len() == 8 { parse(6..8).unwrap_or(255) } else { 255 };
                return PropertyValue::ColorRGBA8([r, g, b, a]);
            }
        }
    }
    for (suffix, kind) in [("px", 0), ("%", 1), ("fr", 2), ("ms", 3)] {
        if let Some(number) = value.strip_suffix(suffix).and_then(|v| v.parse::<f32>().ok()).filter(|v| v.is_finite()) {
            return match kind {
                0 => PropertyValue::LengthU(number),
                1 => PropertyValue::PercentF32(number / 100.0),
                2 => PropertyValue::GridTrackFrF32(number.max(0.0)),
                _ if number >= 0.0 && number <= u32::MAX as f32 => PropertyValue::DurationMs(number.round() as u32),
                _ => PropertyValue::String(value.to_owned()),
            };
        }
    }
    if let Ok(number) = value.parse::<f32>() {
        if number.is_finite() { return PropertyValue::F32(number); }
    }
    PropertyValue::String(value.to_owned())
}

fn map_justify(value: &str) -> &str {
    match value {
        "center" => "center",
        "space-between" => "between",
        "space-around" | "space-evenly" => "around",
        "end" | "flex-end" => "end",
        _ => "start",
    }
}

fn compute_style_for_element(
    index: usize,
    dom: &[DomNode],
    rules: &[CssRule],
) -> ComputedStyle {
    let node = &dom[index];
    let mut winners = BTreeMap::<String, Winner>::new();
    for rule in rules {
        if selector_matches(&rule.selector, index, dom) {
            for declaration in &rule.declarations {
                choose_declaration(
                    &mut winners,
                    &declaration.name,
                    &declaration.value,
                    rule.specificity,
                    declaration.important,
                );
            }
        }
    }
    if let Some(inline) = node.attr("style") {
        for declaration in parse_declarations(inline) {
            choose_declaration(
                &mut winners,
                &declaration.name,
                &declaration.value,
                Specificity {
                    inline: 1,
                    id: 0,
                    class_attr_pseudo: 0,
                    tag: 0,
                    order: u32::MAX,
                },
                declaration.important,
            );
        }
    }
    winners
        .into_iter()
        .map(|(name, winner)| (name, winner.value))
        .collect()
}

fn stateful_classes_in_rules(rules: &[CssRule]) -> Vec<String> {
    let mut classes = Vec::new();
    for rule in rules {
        let chars: Vec<char> = rule.selector.chars().collect();
        let mut index = 0;
        while index < chars.len() {
            if chars[index] != '.' {
                index += 1;
                continue;
            }
            index += 1;
            let start = index;
            while index < chars.len()
                && (chars[index].is_ascii_alphanumeric() || matches!(chars[index], '-' | '_'))
            {
                index += 1;
            }
            if start != index {
                let class_name: String = chars[start..index].iter().collect();
                if stateful_class(&class_name) {
                    classes.push(class_name);
                }
            }
        }
    }
    classes.sort();
    classes.dedup();
    classes
}

fn state_variant_target_property<'a>(property: &'a str) -> &'a str {
    match property {
        "align-items" => "align",
        "justify-content" => "pack",
        "z-index" => "z",
        "overflow" => "clip.overflow",
        _ => property,
    }
}

fn state_variant_value(property: &str, value: &str) -> PropertyValue {
    match property {
        "justify-content" => PropertyValue::String(map_justify(value).to_owned()),
        "align-items" | "transform" => {
            PropertyValue::String(value.to_owned())
        },
        "visibility" | "display" | "overflow" => PropertyValue::String(value.to_owned()),
        "z-index" => css_value(value),
        _ => css_value(value),
    }
}

fn state_variant_properties() -> &'static [&'static str] {
    &[
        "width", "height", "min-width", "min-height", "max-width", "max-height",
        "gap", "row-gap", "column-gap", "padding", "padding-top", "padding-right",
        "padding-bottom", "padding-left", "opacity", "transform", "display",
        "visibility", "z-index", "position", "top", "right", "bottom", "left",
        "align-items", "justify-content", "overflow",
    ]
}

fn choose_declaration(
    winners: &mut BTreeMap<String, Winner>,
    name: &str,
    value: &str,
    specificity: Specificity,
    important: bool,
) {
    let name = name.trim().to_ascii_lowercase();
    let replace = winners.get(&name).is_none_or(|winner| {
        important > winner.important || (important == winner.important && specificity >= winner.specificity)
    });
    if replace {
        winners.insert(name, Winner { specificity, important, value: value.trim().to_owned() });
    }
}

fn parse_stylesheet(css: &str, rules: &mut Vec<CssRule>, order: &mut u32, report: &mut ConversionReport) {
    let cleaned_css = strip_css_comments(css);
    let css = cleaned_css.as_str();
    let mut cursor = 0_usize;
    while cursor < css.len() {
        let Some(open_rel) = css[cursor..].find('{') else { break };
        let open = cursor + open_rel;
        let selector = css[cursor..open].trim();
        let Some(close) = matching_brace(css, open) else {
            report.approx("CSS_UNTERMINATED_BLOCK", "An unterminated stylesheet block was not evaluated.");
            break;
        };
        let body = &css[open + 1..close];
        if selector.starts_with("@container") {
            report.force_deopt("CSS_CONTAINER_QUERY", "CSS @container requires full container-query evaluation.");
        } else if selector.starts_with("@media") || selector.starts_with("@supports") {
            report.approx(
                "CSS_CONDITIONAL_RULE_BASELINE",
                format!("Conditional rule {selector} was evaluated as a baseline rule because no viewport/environment snapshot was supplied."),
            );
            parse_stylesheet(body, rules, order, report);
        } else if selector.starts_with('@') {
            report.info("CSS_AT_RULE", format!("At-rule {selector} was not evaluated."));
        } else {
            let declarations = parse_declarations(body);
            if declarations.iter().any(|d| d.name == "float") {
                report.force_deopt("CSS_FLOAT", "CSS float requires Servo's compatibility layout path.");
            }
            if (selector.contains("::before") || selector.contains("::after"))
                && declarations.iter().any(|d| d.name == "content" && d.value != "none" && d.value != "normal") {
                report.force_deopt("CSS_GENERATED_CONTENT", "Generated pseudo-element content cannot be lowered losslessly.");
            }
            for item in split_top_level(selector, ',') {
                if item.is_empty() { continue; }
                if let Some(reason) = unsupported_selector_reason(item) {
                    let code = if item.contains(":has(") { "CSS_HAS_SELECTOR" } else { "CSS_UNSUPPORTED_SELECTOR" };
                    report.force_deopt(code, reason);
                    continue;
                }
                let this_order = *order;
                *order = order.saturating_add(1);
                rules.push(CssRule { selector: item.to_owned(), specificity: Specificity::selector(item, this_order), declarations: declarations.clone() });
            }
        }
        cursor = close + 1;
    }
}

fn strip_css_comments(css: &str) -> String {
    let mut output = String::with_capacity(css.len());
    let mut cursor = 0_usize;
    let mut quote = None;
    let bytes = css.as_bytes();
    while cursor < bytes.len() {
        if let Some(active_quote) = quote {
            let ch = css[cursor..].chars().next().unwrap_or('\0');
            output.push(ch);
            cursor += ch.len_utf8();
            if ch == active_quote {
                quote = None;
            } else if ch == '\\' && cursor < bytes.len() {
                let escaped = css[cursor..].chars().next().unwrap_or('\0');
                output.push(escaped);
                cursor += escaped.len_utf8();
            }
            continue;
        }
        if bytes[cursor] == b'"' || bytes[cursor] == b'\'' {
            quote = Some(bytes[cursor] as char);
            output.push(bytes[cursor] as char);
            cursor += 1;
            continue;
        }
        if cursor + 1 < bytes.len() && bytes[cursor] == b'/' && bytes[cursor + 1] == b'*' {
            cursor += 2;
            while cursor + 1 < bytes.len() && !(bytes[cursor] == b'*' && bytes[cursor + 1] == b'/') {
                if bytes[cursor] == b'\n' {
                    output.push('\n');
                } else {
                    output.push(' ');
                }
                cursor += 1;
            }
            cursor = (cursor + 2).min(bytes.len());
            continue;
        }
        let ch = css[cursor..].chars().next().unwrap_or('\0');
        output.push(ch);
        cursor += ch.len_utf8();
    }
    output
}

fn matching_brace(css: &str, open: usize) -> Option<usize> {
    let mut depth = 0_i32;
    let mut quote = None;
    let mut escaped = false;
    for (offset, ch) in css[open..].char_indices() {
        if escaped { escaped = false; continue; }
        if ch == '\\' { escaped = true; continue; }
        if let Some(q) = quote { if ch == q { quote = None; } continue; }
        if ch == '"' || ch == '\'' { quote = Some(ch); continue; }
        if ch == '{' { depth += 1; }
        if ch == '}' {
            depth -= 1;
            if depth == 0 { return Some(open + offset); }
        }
    }
    None
}

fn parse_declarations(input: &str) -> Vec<Declaration> {
    split_top_level(input, ';').into_iter().filter_map(|part| {
        let colon = top_level_colon(part)?;
        let name = part[..colon].trim().to_ascii_lowercase();
        let raw_value = part[colon + 1..].trim();
        let important = raw_value.to_ascii_lowercase().ends_with("!important");
        let value = if important {
            raw_value[..raw_value.len().saturating_sub("!important".len())].trim()
        } else {
            raw_value
        }.to_owned();
        if name.is_empty() { None } else { Some(Declaration { name, value, important }) }
    }).collect()
}

fn top_level_colon(input: &str) -> Option<usize> {
    let mut depth = 0_i32;
    let mut quote = None;
    for (index, ch) in input.char_indices() {
        if let Some(q) = quote { if ch == q { quote = None; } continue; }
        if ch == '"' || ch == '\'' { quote = Some(ch); }
        else if ch == '(' || ch == '[' { depth += 1; }
        else if ch == ')' || ch == ']' { depth -= 1; }
        else if ch == ':' && depth == 0 { return Some(index); }
    }
    None
}

fn split_top_level(input: &str, separator: char) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut depth = 0_i32;
    let mut quote = None;
    let mut escaped = false;
    for (index, ch) in input.char_indices() {
        if escaped { escaped = false; continue; }
        if ch == '\\' { escaped = true; continue; }
        if let Some(q) = quote { if ch == q { quote = None; } continue; }
        if ch == '"' || ch == '\'' { quote = Some(ch); }
        else if ch == '(' || ch == '[' { depth += 1; }
        else if ch == ')' || ch == ']' { depth -= 1; }
        else if ch == separator && depth == 0 {
            parts.push(input[start..index].trim());
            start = index + ch.len_utf8();
        }
    }
    parts.push(input[start..].trim());
    parts
}

fn selector_matches(selector: &str, target: usize, dom: &[DomNode]) -> bool {
    if selector.contains(":has(") {
        return false;
    }
    let tokens: Vec<&str> = selector.split_ascii_whitespace().collect();
    if tokens.is_empty() {
        return false;
    }
    let mut position = tokens.len();
    let mut ancestor = dom[target].parent;
    let last = tokens[position - 1];
    if !compound_matches(last, target, dom) {
        return false;
    }
    position -= 1;

    while position > 0 {
        let direct_parent = if tokens[position - 1] == ">" {
            position -= 1;
            true
        } else {
            false
        };
        if position == 0 {
            return false;
        }
        let wanted = tokens[position - 1];
        position -= 1;

        if direct_parent {
            let Some(parent) = ancestor else {
                return false;
            };
            if !compound_matches(wanted, parent, dom) {
                return false;
            }
            ancestor = dom[parent].parent;
        } else {
            let mut candidate = ancestor;
            let mut matched = None;
            while let Some(index) = candidate {
                if compound_matches(wanted, index, dom) {
                    matched = Some(index);
                    break;
                }
                candidate = dom[index].parent;
            }
            let Some(index) = matched else {
                return false;
            };
            ancestor = dom[index].parent;
        }
    }
    true
}

fn unsupported_selector_reason(selector: &str) -> Option<&'static str> {
    if selector.contains(":has(") {
        return Some("The relational :has() selector requires full DOM selector evaluation and invalidation.");
    }
    if selector.contains('+') || selector.contains('~') {
        return Some("Adjacent and general sibling selector combinators are outside the static matcher subset.");
    }
    if ["^=", "$=", "*=", "~=", "|="].iter().any(|operator| selector.contains(operator)) {
        return Some("Non-equality attribute selector operators are outside the static matcher subset.");
    }
    let supported = [
        "first-child", "last-child", "invalid", "valid", "disabled",
        "checked", "root", "before", "after",
    ];
    let chars: Vec<char> = selector.chars().collect();
    let mut index = 0;
    while index < chars.len() {
        if chars[index] != ':' {
            index += 1;
            continue;
        }
        index += 1;
        if chars.get(index) == Some(&':') {
            index += 1;
        }
        let start = index;
        while index < chars.len() && (chars[index].is_ascii_alphanumeric() || chars[index] == '-') {
            index += 1;
        }
        if start == index {
            continue;
        }
        let name: String = chars[start..index].iter().collect();
        if !supported.contains(&name.as_str()) {
            return Some("The selector uses a pseudo-class or pseudo-element not implemented by the static matcher.");
        }
    }
    None
}
fn compound_matches(selector: &str, index: usize, dom: &[DomNode]) -> bool {
    let node = &dom[index];
    if node.tag == "#text" { return false; }
    if selector == "*" || selector.is_empty() { return true; }
    let chars: Vec<char> = selector.chars().collect();
    let mut cursor = 0;
    let mut tag = String::new();
    while cursor < chars.len() && !matches!(chars[cursor], '#' | '.' | '[' | ':') {
        tag.push(chars[cursor]);
        cursor += 1;
    }
    if !tag.is_empty() && tag != "*" && !node.tag.eq_ignore_ascii_case(&tag) { return false; }
    while cursor < chars.len() {
        match chars[cursor] {
            '#' | '.' => {
                let marker = chars[cursor]; cursor += 1; let start = cursor;
                while cursor < chars.len() && (chars[cursor].is_ascii_alphanumeric() || matches!(chars[cursor], '-' | '_')) { cursor += 1; }
                let name: String = chars[start..cursor].iter().collect();
                if marker == '#' && node.attr("id") != Some(name.as_str()) { return false; }
                if marker == '.' && !node.has_class(&name) { return false; }
            },
            '[' => {
                cursor += 1; let start = cursor;
                while cursor < chars.len() && chars[cursor] != ']' { cursor += 1; }
                if cursor == chars.len() { return false; }
                let attr: String = chars[start..cursor].iter().collect(); cursor += 1;
                let mut split = attr.splitn(2, '=');
                let name = split.next().unwrap_or("").trim();
                if let Some(value) = split.next() {
                    let expected = value.trim().trim_matches('"').trim_matches('\'');
                    if node.attr(name) != Some(expected) { return false; }
                } else if !node.attrs.contains_key(name) { return false; }
            },
            ':' => {
                cursor += 1;
                let double = chars.get(cursor) == Some(&':');
                if double { cursor += 1; }
                let start = cursor;
                while cursor < chars.len() && (chars[cursor].is_ascii_alphanumeric() || chars[cursor] == '-') { cursor += 1; }
                let pseudo: String = chars[start..cursor].iter().collect();
                if double { return false; }
                let matches = match pseudo.as_str() {
                    "first-child" => node.parent.is_some_and(|p| dom[p].children.iter().find(|c| dom[**c].tag != "#text") == Some(&index)),
                    "last-child" => node.parent.is_some_and(|p| dom[p].children.iter().rev().find(|c| dom[**c].tag != "#text") == Some(&index)),
                    "invalid" => node.tag == "input" && node.attrs.contains_key("required") && node.attr("value").unwrap_or("").is_empty(),
                    "valid" => node.tag == "input" && (!node.attrs.contains_key("required") || !node.attr("value").unwrap_or("").is_empty()),
                    "disabled" => node.attrs.contains_key("disabled"),
                    "checked" => node.attrs.contains_key("checked"),
                    "root" => node.parent == Some(0),
                    "hover" | "focus" | "focus-visible" | "active" => node.has_class(&pseudo),
                    _ => false,
                };
                if !matches { return false; }
                if chars.get(cursor) == Some(&'(') {
                    while cursor < chars.len() && chars[cursor] != ')' { cursor += 1; }
                    cursor = cursor.saturating_add(1);
                }
            },
            _ => return false,
        }
    }
    true
}

fn parse_html(html: &str) -> Result<(Vec<DomNode>, ConversionReport), ConversionError> {
    let mut nodes = vec![DomNode::element("#document", BTreeMap::new(), None)];
    let mut stack = vec![0_usize];
    let report = ConversionReport::default();
    let mut cursor = 0;
    while cursor < html.len() {
        let Some(relative) = html[cursor..].find('<') else {
            append_text(html, cursor, html.len(), *stack.last().unwrap_or(&0), &mut nodes);
            break;
        };
        let lt = cursor + relative;
        if lt > cursor { append_text(html, cursor, lt, *stack.last().unwrap_or(&0), &mut nodes); }
        if html[lt..].starts_with("<!--") {
            let Some(end) = html[lt + 4..].find("-->") else { break };
            cursor = lt + 4 + end + 3; continue;
        }
        if html[lt..].starts_with("<!") || html[lt..].starts_with("<?") {
            cursor = find_tag_end(html, lt).unwrap_or(html.len()); continue;
        }
        let end = find_tag_end(html, lt).ok_or(ConversionError::MalformedTag { offset: lt })?;
        let token = html[lt + 1..end - 1].trim();
        if let Some(closing) = token.strip_prefix('/') {
            let name = closing.split_ascii_whitespace().next().unwrap_or("").to_ascii_lowercase();
            if let Some(position) = stack.iter().rposition(|index| nodes[*index].tag == name) {
                stack.truncate(position);
                if stack.is_empty() { stack.push(0); }
            }
            cursor = end; continue;
        }
        let (tag, attrs, self_closing) = parse_start_tag(token).ok_or(ConversionError::MalformedTag { offset: lt })?;
        let parent = *stack.last().unwrap_or(&0);
        let index = nodes.len();
        nodes.push(DomNode::element(tag.clone(), attrs, Some(parent)));
        nodes[parent].children.push(index);
        cursor = end;

        if tag == "style" || tag == "script" {
            let close_tag = format!("</{tag}");
            let lower = html[cursor..].to_ascii_lowercase();
            if let Some(relative_close) = lower.find(&close_tag) {
                let close = cursor + relative_close;
                append_text(html, cursor, close, index, &mut nodes);
                cursor = close;
            } else {
                append_text(html, cursor, html.len(), index, &mut nodes);
                cursor = html.len();
            }
            continue;
        }
        if !self_closing && !is_void(&tag) { stack.push(index); }
    }
    Ok((nodes, report))
}

fn append_text(html: &str, start: usize, end: usize, parent: usize, nodes: &mut Vec<DomNode>) {
    if start >= end { return; }
    let value = decode_entities(&html[start..end]);
    let index = nodes.len();
    nodes.push(DomNode::text(value, parent));
    nodes[parent].children.push(index);
}

fn find_tag_end(html: &str, start: usize) -> Option<usize> {
    let mut quote = None;
    for (offset, ch) in html[start..].char_indices() {
        if let Some(q) = quote {
            if ch == q { quote = None; }
        } else if ch == '"' || ch == '\'' { quote = Some(ch); }
        else if ch == '>' { return Some(start + offset + 1); }
    }
    None
}

fn parse_start_tag(token: &str) -> Option<(String, BTreeMap<String, String>, bool)> {
    let self_closing = token.trim_end().ends_with('/');
    let token = token.trim().trim_end_matches('/').trim();
    let mut cursor = 0;
    while cursor < token.len() && !token.as_bytes()[cursor].is_ascii_whitespace() { cursor += 1; }
    let tag = token[..cursor].to_ascii_lowercase();
    if tag.is_empty() { return None; }
    let mut attrs = BTreeMap::new();
    while cursor < token.len() {
        while cursor < token.len() && token.as_bytes()[cursor].is_ascii_whitespace() { cursor += 1; }
        if cursor >= token.len() { break; }
        let start = cursor;
        while cursor < token.len() && !token.as_bytes()[cursor].is_ascii_whitespace() && token.as_bytes()[cursor] != b'=' { cursor += 1; }
        if start == cursor { break; }
        let name = token[start..cursor].to_ascii_lowercase();
        while cursor < token.len() && token.as_bytes()[cursor].is_ascii_whitespace() { cursor += 1; }
        let value = if cursor < token.len() && token.as_bytes()[cursor] == b'=' {
            cursor += 1;
            while cursor < token.len() && token.as_bytes()[cursor].is_ascii_whitespace() { cursor += 1; }
            if cursor < token.len() && matches!(token.as_bytes()[cursor], b'"' | b'\'') {
                let quote = token.as_bytes()[cursor] as char; cursor += 1; let value_start = cursor;
                while cursor < token.len() && token.as_bytes()[cursor] as char != quote { cursor += 1; }
                let value = decode_entities(&token[value_start..cursor]);
                cursor = (cursor + 1).min(token.len()); value
            } else {
                let value_start = cursor;
                while cursor < token.len() && !token.as_bytes()[cursor].is_ascii_whitespace() { cursor += 1; }
                decode_entities(&token[value_start..cursor])
            }
        } else { String::new() };
        attrs.entry(name).or_insert(value);
    }
    Some((tag, attrs, self_closing))
}

fn is_void(tag: &str) -> bool {
    matches!(tag, "area" | "base" | "br" | "col" | "embed" | "hr" | "img" | "input" | "link" | "meta" | "param" | "source" | "track" | "wbr")
}

fn decode_entities(value: &str) -> String {
    let mut result = String::with_capacity(value.len());
    let mut cursor = 0;
    while let Some(relative) = value[cursor..].find('&') {
        let start = cursor + relative;
        result.push_str(&value[cursor..start]);
        let Some(end_relative) = value[start..].find(';') else { result.push_str(&value[start..]); return result };
        let end = start + end_relative;
        let entity = &value[start + 1..end];
        let decoded = match entity {
            "amp" => Some('&'), "lt" => Some('<'), "gt" => Some('>'), "quot" => Some('"'),
            "apos" => Some('\''), "nbsp" => Some('\u{00a0}'),
            _ if entity.starts_with("#x") || entity.starts_with("#X") => u32::from_str_radix(&entity[2..], 16).ok().and_then(char::from_u32),
            _ if entity.starts_with('#') => entity[1..].parse::<u32>().ok().and_then(char::from_u32),
            _ => None,
        };
        if let Some(ch) = decoded { result.push(ch); } else { result.push_str(&value[start..=end]); }
        cursor = end + 1;
    }
    result.push_str(&value[cursor..]);
    result
}

#[cfg(test)]
mod tests {
    use super::{convert_html_document, ConversionSeverity, StylesheetIndex};
    use crate::PropertyValue;

    #[test]
    fn cascade_specificity_prefers_id_over_class_and_type() {
        let html = r#"<style>p { color:red } .item { color:blue } #target { color:green }</style><p id="target" class="item">text</p>"#;
        let result = convert_html_document(html, &StylesheetIndex::default()).expect("conversion");
        let p = result.document.nodes.iter().find(|node| node.property("tag") == Some(&PropertyValue::String("p".into()))).unwrap();
        assert_eq!(p.property("css.color"), Some(&PropertyValue::String("green".into())));
    }

    #[test]
    fn uniform_sibling_margins_become_gap() {
        let html = r#"<style>.item { margin:8px }</style><div><p class="item">A</p><p class="item">B</p></div>"#;
        let result = convert_html_document(html, &StylesheetIndex::default()).expect("conversion");
        assert!(result.document.nodes.iter().any(|node| node.property("gap") == Some(&PropertyValue::LengthU(8.0))));
        assert!(result.report.entries.iter().any(|entry| entry.code == "MARGIN_TO_GAP"));
    }

    #[test]
    fn auto_margin_centers_and_asymmetric_margin_uses_box_pad() {
        let html = r#"<div style="margin:0 auto">Centered</div><div style="margin:1px 2px 3px 4px">Padded</div>"#;
        let result = convert_html_document(html, &StylesheetIndex::default()).expect("conversion");
        assert!(result.document.nodes.iter().any(|node| node.property("pack") == Some(&PropertyValue::String("center".into()))));
        assert!(result.document.nodes.iter().any(|node| node.kind == crate::NodeKind::Box && node.property("pad").is_some()));
        assert!(result.report.entries.iter().any(|entry| entry.code == "MARGIN_TO_PAD_WRAPPER"));
    }

    #[test]
    fn stateful_class_is_bound_to_a_signal() {
        let result = convert_html_document(r#"<button class="drawer open">Open</button>"#, &StylesheetIndex::default()).expect("conversion");
        assert_eq!(result.document.signals.len(), 1);
        assert!(result.document.class_state_map.entries().iter().any(|entry| entry.class_name == "open" && entry.signal_index == 0));
    }

    #[test]
    fn stateful_class_precompiles_both_css_property_variants() {
        let html = r#"<style>
.drawer { width:280px; }
.drawer.open { width:0px; }
</style><aside id="drawer" class="drawer open">Menu</aside>"#;
        let result = convert_html_document(html, &StylesheetIndex::default()).expect("conversion");
        let drawer = result.document.nodes.iter().find(|node| {
            node.property("attr.id") == Some(&PropertyValue::String("drawer".into()))
        }).expect("drawer node");
        assert_eq!(
            drawer.property("state.open"),
            Some(&PropertyValue::SignalRef(0))
        );
        assert_eq!(
            drawer.property("state.open.width.on"),
            Some(&PropertyValue::LengthU(0.0))
        );
        assert_eq!(
            drawer.property("state.open.width.off"),
            Some(&PropertyValue::LengthU(280.0))
        );
        assert_eq!(result.document.class_state_map.entries().len(), 1);
    }

    #[test]
    fn stateful_class_precompiles_on_and_off_css_values() {
        let html = r#"<style>.drawer { width:280px } .drawer.open { width:0px }</style>
            <aside id="drawer" class="drawer open">Menu</aside>"#;
        let result = convert_html_document(html, &StylesheetIndex::default()).expect("conversion");
        let drawer = result.document.nodes.iter().find(|node| {
            node.property("attr.id") == Some(&PropertyValue::String("drawer".into()))
        }).expect("drawer");
        assert_eq!(drawer.property("state.open"), Some(&PropertyValue::SignalRef(0)));
        assert_eq!(drawer.property("state.open.width.on"), Some(&PropertyValue::LengthU(0.0)));
        assert_eq!(drawer.property("state.open.width.off"), Some(&PropertyValue::LengthU(280.0)));
        assert_eq!(result.document.signals[0].current_value, 1.0);
    }

    #[test]
    fn has_container_float_and_generated_content_force_deopt() {
        let html = r#"<style>.card:has(img) { color:red } @container panel (min-width:20px) { .card { display:block } } .item { float:left } .x::before { content:"x" }</style><div class="card item x">A</div>"#;
        let result = convert_html_document(html, &StylesheetIndex::default()).expect("conversion");
        assert!(result.report.entries.iter().any(|entry| entry.severity == ConversionSeverity::ForceDeopt));
        for code in ["CSS_HAS_SELECTOR", "CSS_CONTAINER_QUERY", "CSS_FLOAT", "CSS_GENERATED_CONTENT"] {
            assert!(result.report.entries.iter().any(|entry| entry.code == code), "missing {code}");
        }
    }

    #[test]
    fn external_css_and_img_alt_survive() {
        let mut stylesheets = StylesheetIndex::default();
        stylesheets.insert("/site.css", ".hero { display:flex }");
        let result = convert_html_document(r#"<link rel="stylesheet" href="/site.css"><img src="/image.png" alt="hero image">"#, &stylesheets).expect("conversion");
        assert!(result.document.image_alternatives().contains(&"hero image"));
        assert!(result.document.nodes.iter().any(|node| node.kind == crate::NodeKind::Image));
    }
}
