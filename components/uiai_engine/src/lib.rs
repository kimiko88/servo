//! Safe UIAI document model and the legacy HTML/CSS conversion boundary.
//!
//! The crate deliberately does not alter Servo's HTML/CSS pipeline. Callers must
//! explicitly opt into conversion and must inspect the conversion report before
//! selecting the SGBIN fast path.

#![forbid(unsafe_code)]

pub mod html_css_converter;
pub mod hybrid_scene;
pub mod incremental_disk_cache;
pub mod js_bridge;
pub mod paint_emitter;
pub mod projections;
pub mod pdf;
pub mod sgbin;
pub mod shared_bridge;
pub mod servo_host;

pub use html_css_converter::{
    convert_html_document, convert_html_fragment, ConversionContext, ConversionError,
    ConversionResult, StylesheetIndex,
};
pub use incremental_disk_cache::{
    digest_vary_headers, parse_cache_control, rebuild_legacy_id_map, scan_semantic_chunks,
    splice_fragments_to_sgbin, splice_with_shell, CacheArtifacts, CacheControlDirectives,
    CacheError, CacheHit, CacheLookupResult, CacheRecordKind, CacheStoreOptions,
    CacheStoreResult, EffectiveTtl, IncrementalCommitStats, IncrementalDiskCache,
    PartitionedCacheKey, PartitionKeyInput, SemanticChunk, StylesheetCache,
    SubtreeFragment, TtlPolicy, CONVERTER_VERSION,
};
pub use hybrid_scene::{
    compute_layout,
    compute_layout_hybrid, Constraints, HybridLayoutResult, HybridScene, LayoutBox, LayoutError,
    NodePatch, OverlayId, OverlayNode, SlotMap,
};
pub use js_bridge::{
    absolute_layout_boxes, dispatch_input_event, dispatch_pointer_event, dispatch_submit,
    flush_cmd_ring, hit_test, DirtyFlag, EventDispatch, HitTestResult, InputEventKind,
};
pub use sgbin::{ChildIter, NodeView, PropIter, SceneGraphView, SgbinError, SgbinValueRef};
pub use shared_bridge::{
    build_legacy_handles, flag_index, HandleInterner, LegacyIdMap, MutationCmd, MutationOpcode,
    RingError, SharedBridge, SharedLayoutBox, SharedMemoryArena,
};
pub use paint_emitter::{
    emit_paint_stream, verify_paint_stream_balance, ImageResource, LinearGradientResource,
    PaintGradientStop, PaintOp, PaintOpcode, PaintResources, PaintStream, PaintStreamBuilder,
    PaintStreamError, PathCommand, PathResource, TextRunResource, ANIMATED_LAYER,
};
pub use projections::{
    apply_autofill_values, autofill_event_dispatch, build_accesskit_tree_update,
    extract_form_data, build_accesskit_subtree_update, AutofillField, AutofillForm, AutofillFormProjection, AutofillValue,
    FlatTextIndex, ProjectionError, SearchMatch, TextBounds, TextNodeSpan,
    TextPropertyPatch, TranslatableUnit, TranslationPatch, UiEvent, UiEventKind,
};
pub use pdf::{
    emit_paint_stream_pdf, emit_paginated_pdf_pages, PdfError, A4_HEIGHT_PT, A4_WIDTH_PT,
};
pub use servo_host::{
    classify_content_type, snapshot_hydrated_scene, DocumentRepresentation, HydratedSnapshotCache,
    HydrationStability, PipelineSelectionInput, SitePolicy, SitePolicyCache, SitePolicyKey,
    SnapshotError, SnapshotKey, UiAiMode, UiAiModeStateMachine, POST_HYDRATION_STABILITY,
    SITE_POLICY_TTL,
};


use std::collections::HashSet;

/// Stable node kinds registered by SGBIN v1.1.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
#[repr(u16)]
pub enum NodeKind {
    /// Document or fragment root.
    Root = 0,
    /// Vertical stack.
    Col = 1,
    /// Horizontal stack.
    Row = 2,
    /// Grid container.
    Grid = 3,
    /// Generic box.
    Box = 4,
    /// Flexible empty space.
    Spacer = 5,
    /// Rich text container.
    Rich = 6,
    /// Text run.
    Run = 7,
    /// Link.
    Link = 8,
    /// Form container.
    Form = 9,
    /// Input control.
    Input = 10,
    /// Button control.
    Button = 11,
    /// Image.
    Image = 12,
    /// SVG graphic.
    Svg = 13,
    /// Stacking layer.
    Layer = 14,
    /// Anchor/pinning primitive.
    Pin = 15,
    /// GPU transform wrapper.
    Transform = 16,
    /// GPU clipping wrapper.
    Clip = 17,
    /// GPU effect wrapper.
    Effect = 18,
    /// Plain text.
    Text = 19,
    /// Generic semantic element.
    Generic = 20,
}

impl TryFrom<u16> for NodeKind {
    type Error = SgbinError;

    fn try_from(value: u16) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(Self::Root),
            1 => Ok(Self::Col),
            2 => Ok(Self::Row),
            3 => Ok(Self::Grid),
            4 => Ok(Self::Box),
            5 => Ok(Self::Spacer),
            6 => Ok(Self::Rich),
            7 => Ok(Self::Run),
            8 => Ok(Self::Link),
            9 => Ok(Self::Form),
            10 => Ok(Self::Input),
            11 => Ok(Self::Button),
            12 => Ok(Self::Image),
            13 => Ok(Self::Svg),
            14 => Ok(Self::Layer),
            15 => Ok(Self::Pin),
            16 => Ok(Self::Transform),
            17 => Ok(Self::Clip),
            18 => Ok(Self::Effect),
            19 => Ok(Self::Text),
            20 => Ok(Self::Generic),
            _ => Err(SgbinError::UnknownNodeKind(value)),
        }
    }
}

/// A typed property value supported by SGBIN v1.1.
#[derive(Clone, Debug, PartialEq)]
pub enum PropertyValue {
    /// Boolean.
    Bool(bool),
    /// Signed 64-bit integer.
    I64(i64),
    /// Finite IEEE-754 single precision value.
    F32(f32),
    /// UTF-8 string.
    String(String),
    /// Reference to a node index.
    NodeRef(u32),
    /// Null value.
    Null,
    /// RGBA color bytes.
    ColorRGBA8([u8; 4]),
    /// Logical length in UIAI units.
    LengthU(f32),
    /// Normalized percentage where 1.0 equals 100%.
    PercentF32(f32),
    /// Duration in milliseconds.
    DurationMs(u32),
    /// Angle in radians.
    AngleRadF32(f32),
    /// Non-negative Grid fractional track.
    GridTrackFrF32(f32),
    /// Signal table reference.
    SignalRef(u32),
}

/// One property attached to a scene node.
#[derive(Clone, Debug, PartialEq)]
pub struct Property {
    /// Property key.
    pub key: String,
    /// Typed value.
    pub value: PropertyValue,
}

impl Property {
    /// Construct a property.
    pub fn new(key: impl Into<String>, value: PropertyValue) -> Self {
        Self {
            key: key.into(),
            value,
        }
    }
}

/// A node in depth-first pre-order. Child indices must form contiguous subtrees.
#[derive(Clone, Debug, PartialEq)]
pub struct SceneNode {
    /// Stable, non-zero identity independent of the physical record index.
    pub stable_id: u32,
    /// Registered node kind.
    pub kind: NodeKind,
    /// Properties in deterministic key order.
    pub properties: Vec<Property>,
    /// Ordered child node indices.
    pub children: Vec<usize>,
}

impl SceneNode {
    /// Construct an empty node.
    pub fn new(stable_id: u32, kind: NodeKind) -> Self {
        Self {
            stable_id,
            kind,
            properties: Vec::new(),
            children: Vec::new(),
        }
    }

    /// Set or replace a property while keeping keys in lexical order.
    pub fn set_property(&mut self, property: Property) {
        match self
            .properties
            .binary_search_by(|existing| existing.key.cmp(&property.key))
        {
            Ok(index) => self.properties[index] = property,
            Err(index) => self.properties.insert(index, property),
        }
    }

    /// Read a property by key.
    pub fn property(&self, key: &str) -> Option<&PropertyValue> {
        self.properties
            .binary_search_by(|existing| existing.key.as_str().cmp(key))
            .ok()
            .map(|index| &self.properties[index].value)
    }
}

/// A constant or tween signal record. Runtime sampling is separate from the immutable blob.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Signal {
    /// Signal kind: 0 is constant, 1 is tween.
    pub kind: u16,
    /// Easing function identifier.
    pub ease_fn: u16,
    /// Optional source signal index, or u32::MAX.
    pub source_signal: u32,
    /// Start value or tween offset.
    pub param_a: f32,
    /// End value.
    pub param_b: f32,
    /// Duration in seconds.
    pub param_c: f32,
    /// Initial sampled value.
    pub current_value: f32,
}

impl Signal {
    /// Construct a constant signal.
    pub fn constant(value: f32) -> Self {
        Self {
            kind: 0,
            ease_fn: 0,
            source_signal: u32::MAX,
            param_a: 0.0,
            param_b: 0.0,
            param_c: 0.0,
            current_value: value,
        }
    }
}

/// A compiled class-state binding attached to a stable node identity.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ClassStateBinding {
    /// Stable scene node identity.
    pub stable_node_id: u32,
    /// Stateful class name, e.g. open or active.
    pub class_name: String,
    /// Index in the document signal table.
    pub signal_index: u32,
    /// Whether the source element currently has this class.
    pub enabled: bool,
}

/// Precompiled mapping from class states to SGBIN boolean-valued signals.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ClassStateMap {
    entries: Vec<ClassStateBinding>,
}

impl ClassStateMap {
    /// Register a class state in deterministic insertion order.
    pub fn insert(&mut self, binding: ClassStateBinding) {
        self.entries.push(binding);
        self.entries.sort_by(|left, right| {
            (left.stable_node_id, left.class_name.as_str())
                .cmp(&(right.stable_node_id, right.class_name.as_str()))
        });
    }

    /// Return all state bindings.
    pub fn entries(&self) -> &[ClassStateBinding] {
        &self.entries
    }

    /// Find a binding for a node and class.
    pub fn get(&self, stable_node_id: u32, class_name: &str) -> Option<&ClassStateBinding> {
        self.entries.iter().find(|entry| {
            entry.stable_node_id == stable_node_id && entry.class_name == class_name
        })
    }

    /// Whether the map has no stateful classes.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// Severity of a conversion diagnostic.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ConversionSeverity {
    /// Information that does not alter semantics.
    Info,
    /// Approximation is explicit and recorded.
    Approx,
    /// The construct cannot be represented losslessly by this converter.
    ForceDeopt,
}

/// One observable conversion diagnostic.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ConversionEntry {
    /// Severity.
    pub severity: ConversionSeverity,
    /// Stable diagnostic code.
    pub code: &'static str,
    /// Human-readable explanation.
    pub message: String,
    /// Optional source byte offset.
    pub source_offset: Option<usize>,
}

/// Complete conversion report. No unsupported construct may be silently dropped.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ConversionReport {
    /// Ordered diagnostics.
    pub entries: Vec<ConversionEntry>,
}

impl ConversionReport {
    /// Add a diagnostic.
    pub fn push(
        &mut self,
        severity: ConversionSeverity,
        code: &'static str,
        message: impl Into<String>,
        source_offset: Option<usize>,
    ) {
        self.entries.push(ConversionEntry {
            severity,
            code,
            message: message.into(),
            source_offset,
        });
    }

    /// Add an informational diagnostic.
    pub fn info(&mut self, code: &'static str, message: impl Into<String>) {
        self.push(ConversionSeverity::Info, code, message, None);
    }

    /// Add an approximation diagnostic.
    pub fn approx(&mut self, code: &'static str, message: impl Into<String>) {
        self.push(ConversionSeverity::Approx, code, message, None);
    }

    /// Add a mandatory deoptimization diagnostic.
    pub fn force_deopt(&mut self, code: &'static str, message: impl Into<String>) {
        self.push(ConversionSeverity::ForceDeopt, code, message, None);
    }

    /// Whether any conversion construct requires deoptimization.
    pub fn requires_deopt(&self) -> bool {
        self.entries
            .iter()
            .any(|entry| entry.severity == ConversionSeverity::ForceDeopt)
    }
}

/// One fully resolved document. Nodes are in depth-first pre-order.
#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedDocument {
    /// Scene graph nodes.
    pub nodes: Vec<SceneNode>,
    /// SGBIN signal records.
    pub signals: Vec<Signal>,
    /// Precompiled stateful class bindings.
    pub class_state_map: ClassStateMap,
    /// Canonical source representation with media type text/uiai.
    pub canonical_source: String,
    /// Loss and deoptimization diagnostics.
    pub report: ConversionReport,
}

impl ResolvedDocument {
    /// Create a document with a single root node.
    pub fn new() -> Self {
        Self {
            nodes: vec![SceneNode::new(1, NodeKind::Root)],
            signals: Vec::new(),
            class_state_map: ClassStateMap::default(),
            canonical_source: String::new(),
            report: ConversionReport::default(),
        }
    }

    /// Validate identities, child ownership, pre-order contiguity and property values.
    pub fn check(&self) -> Result<(), DocumentError> {
        if self.nodes.is_empty() || self.nodes[0].kind != NodeKind::Root {
            return Err(DocumentError::MissingRoot);
        }

        let mut ids = HashSet::with_capacity(self.nodes.len());
        let mut parents = vec![0_u8; self.nodes.len()];
        let mut subtree_sizes = vec![0_usize; self.nodes.len()];

        for (index, node) in self.nodes.iter().enumerate() {
            if node.stable_id == 0 || !ids.insert(node.stable_id) {
                return Err(DocumentError::InvalidStableId(node.stable_id));
            }
            let mut keys = HashSet::with_capacity(node.properties.len());
            for property in &node.properties {
                if property.key.is_empty() || !keys.insert(property.key.as_str()) {
                    return Err(DocumentError::DuplicateProperty {
                        node: node.stable_id,
                        key: property.key.clone(),
                    });
                }
                let numeric_value = match &property.value {
                    PropertyValue::F32(value)
                    | PropertyValue::LengthU(value)
                    | PropertyValue::PercentF32(value)
                    | PropertyValue::AngleRadF32(value)
                    | PropertyValue::GridTrackFrF32(value) => Some(*value),
                    _ => None,
                };
                if let Some(value) = numeric_value {
                    if !value.is_finite() {
                        return Err(DocumentError::NonFiniteProperty {
                            node: node.stable_id,
                            key: property.key.clone(),
                        });
                    }
                    if matches!(&property.value, PropertyValue::GridTrackFrF32(_))
                        && value < 0.0
                    {
                        return Err(DocumentError::InvalidPropertyDomain(property.key.clone()));
                    }
                }
            }
            if index != 0 && node.kind == NodeKind::Root {
                return Err(DocumentError::MultipleRoots);
            }
        }

        // Calculate each subtree once, bottom-up. This makes the subsequent
        // pre-order validation linear rather than repeatedly walking descendants.
        for index in (0..self.nodes.len()).rev() {
            let mut size = 1_usize;
            for child in &self.nodes[index].children {
                if *child >= self.nodes.len() || *child <= index {
                    return Err(DocumentError::InvalidChildIndex {
                        parent: index,
                        child: *child,
                    });
                }
                size = size
                    .checked_add(subtree_sizes[*child])
                    .ok_or(DocumentError::SizeOverflow)?;
            }
            subtree_sizes[index] = size;
        }

        for (parent_index, node) in self.nodes.iter().enumerate() {
            let mut expected_child = parent_index + 1;
            for child in &node.children {
                if *child != expected_child || *child >= self.nodes.len() {
                    return Err(DocumentError::NonContiguousPreorder {
                        parent: parent_index,
                        expected: expected_child,
                        actual: *child,
                    });
                }
                if parents[*child] != 0 {
                    return Err(DocumentError::MultipleParents(*child));
                }
                parents[*child] = 1;
                expected_child = child
                    .checked_add(subtree_sizes[*child])
                    .ok_or(DocumentError::SizeOverflow)?;
            }
        }

        if parents[0] != 0 || parents.iter().skip(1).any(|count| *count != 1) {
            return Err(DocumentError::UnreachableNode);
        }
        if subtree_sizes[0] != self.nodes.len() {
            return Err(DocumentError::UnreachableNode);
        }

        for (index, node) in self.nodes.iter().enumerate() {
            for property in &node.properties {
                match &property.value {
                    PropertyValue::NodeRef(target) if *target as usize >= self.nodes.len() => {
                        return Err(DocumentError::InvalidPropertyDomain(property.key.clone()));
                    },
                    PropertyValue::SignalRef(target) if *target as usize >= self.signals.len() => {
                        return Err(DocumentError::InvalidPropertyDomain(property.key.clone()));
                    },
                    _ => {},
                }
            }
            let expected = subtree_sizes[index]
                .checked_mul(sgbin::NODE_RECORD_BYTES)
                .ok_or(DocumentError::SizeOverflow)?;
            if expected > u32::MAX as usize {
                return Err(DocumentError::SizeOverflow);
            }
        }

        for (index, signal) in self.signals.iter().enumerate() {
            if !signal.param_a.is_finite()
                || !signal.param_b.is_finite()
                || !signal.param_c.is_finite()
                || !signal.current_value.is_finite()
            {
                return Err(DocumentError::InvalidSignal(index));
            }
            if signal.kind > 1 || signal.ease_fn > 5 {
                return Err(DocumentError::InvalidSignal(index));
            }
            if signal.kind == 0
                && (signal.param_a != 0.0
                    || signal.param_b != 0.0
                    || signal.param_c != 0.0
                    || signal.source_signal != u32::MAX
                    || signal.ease_fn != 0)
            {
                return Err(DocumentError::InvalidSignal(index));
            }
            if signal.kind == 1
                && (signal.param_c <= 0.0
                    || (signal.source_signal != u32::MAX
                        && signal.source_signal as usize >= self.signals.len()))
            {
                return Err(DocumentError::InvalidSignal(index));
            }
        }

        // Acyclic signal source graph: each signal has at most one outgoing edge.
        let mut signal_colors = vec![0_u8; self.signals.len()];
        for start in 0..self.signals.len() {
            if signal_colors[start] != 0 {
                continue;
            }
            let mut path = Vec::new();
            let mut cursor = start;
            loop {
                match signal_colors[cursor] {
                    1 => return Err(DocumentError::InvalidSignal(cursor)),
                    2 => break,
                    _ => {},
                }
                signal_colors[cursor] = 1;
                path.push(cursor);
                let signal = self.signals[cursor];
                if signal.kind == 0 || signal.source_signal == u32::MAX {
                    break;
                }
                cursor = signal.source_signal as usize;
            }
            for index in path {
                signal_colors[index] = 2;
            }
        }

        Ok(())
    }

    /// Encode the canonical SGBIN v1.1 byte buffer.
    pub fn write_sgbin(&self) -> Result<Vec<u8>, SgbinError> {
        sgbin::write_sgbin(self)
    }

    /// Return all text runs in document order.
    pub fn text_content(&self) -> String {
        let mut output = String::new();
        for node in &self.nodes {
            if let Some(PropertyValue::String(value)) = node.property("text") {
                output.push_str(value);
            }
        }
        output
    }

    /// Return all image alt strings in document order.
    pub fn image_alternatives(&self) -> Vec<&str> {
        self.nodes
            .iter()
            .filter(|node| node.kind == NodeKind::Image)
            .filter_map(|node| match node.property("alt") {
                Some(PropertyValue::String(value)) => Some(value.as_str()),
                _ => None,
            })
            .collect()
    }
}

impl Default for ResolvedDocument {
    fn default() -> Self {
        Self::new()
    }
}

/// Error returned by the in-memory resolved document validator.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DocumentError {
    /// No root node exists.
    MissingRoot,
    /// More than one root kind exists.
    MultipleRoots,
    /// Stable identity was zero or duplicated.
    InvalidStableId(u32),
    /// A property key is empty or duplicated.
    DuplicateProperty { node: u32, key: String },
    /// A floating property was not finite.
    NonFiniteProperty { node: u32, key: String },
    /// A property value is outside its defined domain.
    InvalidPropertyDomain(String),
    /// Child index is invalid.
    InvalidChildIndex { parent: usize, child: usize },
    /// A child is owned by multiple parents.
    MultipleParents(usize),
    /// Pre-order child records are not contiguous.
    NonContiguousPreorder {
        parent: usize,
        expected: usize,
        actual: usize,
    },
    /// A node cannot be reached from the root.
    UnreachableNode,
    /// A size or offset overflowed.
    SizeOverflow,
    /// A signal record is invalid.
    InvalidSignal(usize),
}

impl std::fmt::Display for DocumentError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{self:?}")
    }
}

impl std::error::Error for DocumentError {}
