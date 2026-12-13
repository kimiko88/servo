//! Isolated SpiderMonkey FFI bindings for the UIAI shared-memory bridge.
//!
//! This is the only module that deliberately enters the mozjs unsafe boundary.
//! The uiai_engine core remains safe Rust. The Window owns a boxed script host;
//! native functions store its stable address in a SpiderMonkey reserved slot.
//! Each external ArrayBuffer keeps the shared backing alive until finalization.

use std::cell::UnsafeCell;
use std::ffi::{c_void, CString};
use std::fs::File;
use std::path::Path;
use std::sync::Arc;

use memmap2::{Mmap, MmapOptions};

use js::context::JSContext;
use js::jsapi::{
    CallArgs, DefineFunctionWithReserved,
    JSContext as RawJSContext, JS_DefineProperty, JS_DefineProperty3,
    JS_NewFloat32ArrayWithBuffer, JS_NewPlainObject, JS_NewStringCopyZ, JS_NewUint32ArrayWithBuffer,
    JS_NewUint8ArrayWithBuffer, JSObject, NewExternalArrayBuffer, Value, JSPROP_ENUMERATE,
};
use js::jsapi::js::{GetFunctionNativeReserved, SetFunctionNativeReserved};
use js::jsval::{Int32Value, PrivateValue, StringValue};
use js::rust::{evaluate_script, CompileOptionsWrapper, HandleObject};
use js::jsval::UndefinedValue;
use paint_api::{CrossProcessPaintApi, UiAiDynamicUpdate, UiAiDynamicValues};
use servo_base::id::{PipelineId, WebViewId};
use webrender_api::units::LayoutTransform;
use webrender_api::ColorF;

use uiai_engine::{
    absolute_layout_boxes, build_legacy_handles, compute_layout_hybrid, flush_cmd_ring,
    Constraints, DirtyFlag, HandleInterner, HybridScene, LegacyIdMap, ResolvedDocument,
    SharedBridge, SceneGraphView,
};


/// Open a cache snapshot only after checking its content digest and SGBIN structure.
/// The returned view owns the immutable mapping; no borrowed file handle escapes.
pub(crate) fn open_verified_mmap_scene(
    path: &Path,
    expected_checksum: [u8; 32],
) -> Result<Option<SceneGraphView<'static>>, String> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.to_string()),
    };
    let length = file.metadata().map_err(|error| error.to_string())?.len();
    let Ok(length) = usize::try_from(length) else {
        return Ok(None);
    };
    if length < uiai_engine::sgbin::HEADER_BYTES {
        return Ok(None);
    }

    // SAFETY: UIAI cache blobs are immutable, content-addressed files published
    // by atomic rename. The cache writer never modifies a published inode.
    let mapping = match unsafe { MmapOptions::new().len(length).map(&file) } {
        Ok(mapping) => Arc::new(mapping),
        Err(error) if matches!(
            error.kind(),
            std::io::ErrorKind::InvalidInput | std::io::ErrorKind::UnexpectedEof
        ) => return Ok(None),
        Err(error) => return Err(error.to_string()),
    };
    if blake3::hash(&mapping[..]).as_bytes() != &expected_checksum {
        return Ok(None);
    }
    match SceneGraphView::parse_mmap_owned(mapping) {
        Ok(view) => Ok(Some(view)),
        Err(_) => Ok(None),
    }
}

/// Errors raised while preparing an opt-in UIAI script host.
#[derive(Debug)]
pub(crate) enum UiAiScriptHostError {
    /// The resolved document could not be serialized.
    Sgbin(String),
    /// The serialized SGBIN snapshot failed validation.
    InvalidSgbin(String),
    /// Initial geometry could not be computed.
    InitialLayout(String),
    /// The fixed shared layout array cannot hold the initial scene.
    LayoutCapacity,
    /// This Window already owns a UIAI host.
    AlreadyInstalled,
    /// SpiderMonkey rejected a global property or native function definition.
    InstallFailed,
    /// Opening/mapping a persisted SGBIN snapshot failed.
    SnapshotIo(String),
}

impl std::fmt::Display for UiAiScriptHostError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{self:?}")
    }
}

/// Long-lived per-Window bridge state. The base scene owns its validated SGBIN
/// backing through an Arc-backed SceneGraphView, avoiding self-referential borrows.
pub(crate) struct UiAiScriptHost {
    shared: Arc<UnsafeCell<SharedBridge>>,
    scene: UnsafeCell<HybridScene<'static>>,
    viewport: Constraints,
    interner: HandleInterner,
    legacy_ids: LegacyIdMap,
    class_bindings: Vec<(u32, String, u32)>,
    node_info: Vec<(u32, String, String, String, String, u32, String, String, String)>,
    in_native_call: std::cell::Cell<bool>,
    pending_deopt_reason: std::cell::Cell<u32>,
    dynamic_nodes: Vec<u32>,
    paint_target: Option<(WebViewId, PipelineId, Arc<CrossProcessPaintApi>)>,
}

impl UiAiScriptHost {
    /// Create a fixed-capacity host from a document that has already passed
    /// ResolvedDocument::check and explicit UIAI pipeline selection.
    pub(crate) fn new(
        document: ResolvedDocument,
        viewport: Constraints,
        mutation_capacity: usize,
        utf8_bytes_per_command: usize,
    ) -> Result<Box<Self>, UiAiScriptHostError> {
        document
            .check()
            .map_err(|error| UiAiScriptHostError::Sgbin(error.to_string()))?;
        let bytes = document
            .write_sgbin()
            .map_err(|error| UiAiScriptHostError::Sgbin(error.to_string()))?;
        let view = SceneGraphView::parse_owned(bytes)
            .map_err(|error| UiAiScriptHostError::InvalidSgbin(error.to_string()))?;
        Self::from_document_and_view(
            document,
            view,
            viewport,
            mutation_capacity,
            utf8_bytes_per_command,
        )
    }

    /// Open an immutable persisted SGBIN snapshot as a read-only mmap and keep
    /// that mapping alive inside SceneGraphView for the complete HybridScene
    /// lifetime. The caller must pass a path from the existing storage partition.
    pub(crate) fn new_from_mmap(
        path: &Path,
        viewport: Constraints,
        mutation_capacity: usize,
        utf8_bytes_per_command: usize,
    ) -> Result<Box<Self>, UiAiScriptHostError> {
        let file = File::open(path)
            .map_err(|error| UiAiScriptHostError::SnapshotIo(error.to_string()))?;
        // SAFETY: the snapshot cache commits immutable files with an atomic rename.
        // The returned Arc<Mmap> is retained by SceneGraphView; the file can be
        // closed immediately after mapping and the mapped pages stay valid.
        let mmap: Arc<Mmap> = Arc::new(
            unsafe { MmapOptions::new().map(&file) }
                .map_err(|error| UiAiScriptHostError::SnapshotIo(error.to_string()))?,
        );
        let view = SceneGraphView::parse_mmap_owned(mmap)
            .map_err(|error| UiAiScriptHostError::InvalidSgbin(error.to_string()))?;
        let document = view
            .to_resolved_document()
            .map_err(|error| UiAiScriptHostError::InvalidSgbin(error.to_string()))?;
        Self::from_document_and_view(
            document,
            view,
            viewport,
            mutation_capacity,
            utf8_bytes_per_command,
        )
    }

    fn from_document_and_view(
        document: ResolvedDocument,
        view: SceneGraphView<'static>,
        viewport: Constraints,
        mutation_capacity: usize,
        utf8_bytes_per_command: usize,
    ) -> Result<Box<Self>, UiAiScriptHostError> {
        document
            .check()
            .map_err(|error| UiAiScriptHostError::Sgbin(error.to_string()))?;

        let (interner, legacy_ids) = build_legacy_handles(&document);
        let dynamic_nodes = document
            .nodes
            .iter()
            .enumerate()
            .filter_map(|(index, node)| {
                let animated = ["opacity", "transform", "background-color", "animated-color"]
                    .iter()
                    .any(|key| matches!(node.property(key), Some(PropertyValue::SignalRef(_))));
                animated.then_some(index as u32)
            })
            .collect::<Vec<_>>();
        let mut class_bindings = Vec::new();
        for binding in document.class_state_map.entries() {
            if binding.signal_index as usize >= document.signals.len() {
                return Err(UiAiScriptHostError::InvalidSgbin(format!(
                    "ClassStateMap signal {} is outside the SignalTable",
                    binding.signal_index
                )));
            }
            if let Some(node_index) = legacy_ids.by_stable_id(binding.stable_node_id) {
                class_bindings.push((
                    node_index,
                    binding.class_name.clone(),
                    binding.signal_index,
                ));
            }
        }
        let mut subtree_text = vec![String::new(); document.nodes.len()];
        for index in (0..document.nodes.len()).rev() {
            if let Some(uiai_engine::PropertyValue::String(text)) =
                document.nodes[index].property("text")
            {
                subtree_text[index].push_str(text);
            }
            for child in &document.nodes[index].children {
                if let Some(child_text) = subtree_text.get(*child) {
                    let child_text = child_text.clone();
                    subtree_text[index].push_str(&child_text);
                }
            }
        }
        let node_info = document
            .nodes
            .iter()
            .enumerate()
            .map(|(index, node)| {
                let read = |key: &str| match node.property(key) {
                    Some(uiai_engine::PropertyValue::String(value)) => value.clone(),
                    _ => String::new(),
                };
                let read_style = |key: &str| match node.property(key) {
                    Some(uiai_engine::PropertyValue::String(value)) => value.clone(),
                    Some(uiai_engine::PropertyValue::F32(value))
                    | Some(uiai_engine::PropertyValue::LengthU(value))
                    | Some(uiai_engine::PropertyValue::PercentF32(value)) => value.to_string(),
                    _ => String::new(),
                };
                (
                    index as u32,
                    read("tag"),
                    read("class"),
                    subtree_text[index].clone(),
                    read("attr.value"),
                    node.children.len() as u32,
                    read_style("opacity"),
                    read_style("transform"),
                    read_style("display"),
                )
            })
            .collect::<Vec<_>>();

        let scene = HybridScene::new(view);
        let initial_layout = compute_layout_hybrid(&scene, viewport);
        if let Some(error) = initial_layout.error {
            return Err(UiAiScriptHostError::InitialLayout(format!("{error:?}")));
        }

        let capacity = mutation_capacity.max(2).next_power_of_two();
        let mut shared = SharedBridge::new(
            document.nodes.len(),
            document.signals.len(),
            capacity,
            capacity.saturating_mul(utf8_bytes_per_command.max(32)),
        );
        for (index, signal) in document.signals.iter().enumerate() {
            shared
                .set_signal_value(index, signal.current_value)
                .map_err(|error| UiAiScriptHostError::Sgbin(error.to_string()))?;
        }

        let absolute = absolute_layout_boxes(&initial_layout);
        if absolute.len() > shared.layout_boxes.len() {
            return Err(UiAiScriptHostError::LayoutCapacity);
        }
        for (index, rect) in absolute.into_iter().enumerate() {
            shared.set_layout_box(
                index,
                uiai_engine::SharedLayoutBox {
                    x: rect.x,
                    y: rect.y,
                    w: rect.w,
                    h: rect.h,
                },
            );
        }
        shared.clear_dirty_flags();

        Ok(Box::new(Self {
            shared: Arc::new(UnsafeCell::new(shared)),
            scene: UnsafeCell::new(scene),
            viewport,
            interner,
            legacy_ids,
            class_bindings,
            node_info,
            in_native_call: std::cell::Cell::new(false),
            pending_deopt_reason: std::cell::Cell::new(0),
            dynamic_nodes,
            paint_target: None,
        }))
    }

    /// Attach the owning WebRender paint channel after the Window has selected
    /// and installed the UIAI host. The Arc keeps the IPC callback alive for
    /// every subsequent native animation tick.
    pub(crate) fn set_paint_target(
        &mut self,
        webview_id: WebViewId,
        pipeline_id: PipelineId,
        paint_api: Arc<CrossProcessPaintApi>,
    ) {
        self.paint_target = Some((webview_id, pipeline_id, paint_api));
    }

    /// Convert just the nodes which registered signal-backed compositor
    /// properties into one Paint update. This is O(A), where A is the number
    /// of animated nodes, and never flattens or re-lays out the scene.
    fn send_compositor_update(&self) {
        let Some((webview_id, pipeline_id, paint_api)) = self.paint_target.as_ref() else {
            return;
        };
        let shared = self.shared();
        let scene = unsafe { &*self.scene.get() };
        let mut values = UiAiDynamicValues::default();

        for node_index in &self.dynamic_nodes {
            if let Ok(Some(value)) = scene.base_node_property(*node_index as usize, "opacity") {
                if let Some(opacity) = resolve_numeric_property(&value, &shared.signal_values) {
                    values.opacities.push((*node_index, opacity.clamp(0.0, 1.0)));
                }
            }

            if let Ok(Some(value)) = scene.base_node_property(*node_index as usize, "transform") {
                if let Some(transform) = resolve_transform_property(&value, &shared.signal_values) {
                    values.transforms.push((*node_index, transform));
                }
            }

            let color_value = scene
                .base_node_property(*node_index as usize, "animated-color")
                .ok()
                .flatten()
                .or_else(|| {
                    scene
                        .base_node_property(*node_index as usize, "background-color")
                        .ok()
                        .flatten()
                });
            if let Some(PropertyValue::SignalRef(signal_index)) = color_value {
                if let Some(value) = shared.signal_values.get(signal_index as usize).copied() {
                    let channel = value.clamp(0.0, 1.0);
                    values.colors.push((*node_index, ColorF::new(channel, channel, channel, 1.0)));
                }
            }
        }

        if values.transforms.is_empty() && values.opacities.is_empty() && values.colors.is_empty() {
            return;
        }

        paint_api.send_ui_ai_dynamic_update(UiAiDynamicUpdate {
            webview_id: *webview_id,
            pipeline_id: *pipeline_id,
            values,
        });
        // This Window is the only producer of these UIAI flags. Clear them only
        // after the message has been enqueued; if sending is unavailable, the
        // CrossProcessPaintApi logs the error and the next flush re-samples state.
        unsafe {
            (&mut *self.shared.get()).clear_dirty_flags();
        }
    }

    fn flush(&self, write_head: u32) -> DirtyFlag {
        if self.in_native_call.replace(true) {
            // Do not touch SharedBridge here: the outer invocation currently
            // owns its unique mutable borrow. Publish this reason only after
            // that outer native call returns and releases the borrow.
            self.pending_deopt_reason.set(0x3001);
            return DirtyFlag::DeoptRequested;
        }

        struct Reset<'a>(&'a std::cell::Cell<bool>);
        impl Drop for Reset<'_> {
            fn drop(&mut self) {
                self.0.set(false);
            }
        }
        let _reset = Reset(&self.in_native_call);

        // SAFETY: JS execution is suspended while this JSNative runs. No Rust
        // references to either cell are retained between calls. The ring and
        // typed-array allocations are fixed after install(), so only their
        // contents are mutated during this exclusive synchronous flush.
        unsafe {
            flush_cmd_ring(
                &mut *self.shared.get(),
                write_head,
                &mut *self.scene.get(),
                self.viewport,
            )
        }
    }

    fn shared(&self) -> &SharedBridge {
        // SAFETY: immutable access is used only to obtain stable raw addresses.
        unsafe { &*self.shared.get() }
    }

    fn publish_pending_deopt(&self) {
        if self.in_native_call.get() {
            return;
        }
        let reason = self.pending_deopt_reason.replace(0);
        if reason != 0 {
            // SAFETY: this is called by the outermost JSNative after flush()
            // has returned and its exclusive SharedBridge borrow has ended.
            unsafe {
                (&mut *self.shared.get()).request_deopt(reason);
            }
        }
    }


    /// Read the stable reason code that the script/window coordinator must use
    /// when it decides whether to deopt this document back to Servo's native path.
    pub(crate) fn deopt_reason_code(&self) -> Option<u32> {
        let shared = self.shared();
        if shared.deopt_requested() {
            Some(shared.deopt_reason_code())
        } else {
            None
        }
    }
}

/// Release one external ArrayBuffer's keepalive reference. The contents pointer
/// points inside the Arc-owned SharedBridge and must not be freed separately.
unsafe extern "C" fn release_shared_bridge(_contents: *mut c_void, user_data: *mut c_void) {
    if user_data.is_null() {
        return;
    }
    // SAFETY: every external ArrayBuffer receives exactly one pointer created by
    // Arc::into_raw(Arc::clone(...)); SpiderMonkey invokes this callback once.
    unsafe {
        drop(Arc::from_raw(user_data.cast::<UnsafeCell<SharedBridge>>()));
    }
}

fn external_array_buffer(
    cx: &mut JSContext,
    host: &UiAiScriptHost,
    contents: *mut c_void,
    byte_length: usize,
) -> *mut JSObject {
    let owner = Arc::into_raw(Arc::clone(&host.shared)).cast_mut().cast::<c_void>();
    // SAFETY: contents points into a fixed allocation owned by host.shared. The
    // callback retains a strong Arc ref until SpiderMonkey releases this buffer.
    // mozjs's BufferContentsFreeFunc is a nullable C function pointer. The
    // UniquePtr created by NewExternalArrayBuffer owns user_data immediately and
    // invokes the callback on either allocation failure or finalization.
    unsafe {
        NewExternalArrayBuffer(
            cx,
            byte_length,
            contents,
            Some(release_shared_bridge),
            owner,
        )
    }
}

fn resolve_numeric_property(value: &PropertyValue, signals: &[f32]) -> Option<f32> {
    match value {
        PropertyValue::F32(value) | PropertyValue::LengthU(value) => Some(*value),
        PropertyValue::SignalRef(index) => signals.get(*index as usize).copied(),
        _ => None,
    }
}

fn resolve_transform_property(value: &PropertyValue, signals: &[f32]) -> Option<LayoutTransform> {
    let identity = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];
    let matrix = match value {
        PropertyValue::String(text) => {
            if let Some(inner) = text.trim().strip_prefix("matrix(").and_then(|v| v.strip_suffix(')')) {
                let values = inner
                    .split(',')
                    .map(|part| part.trim().parse::<f32>())
                    .collect::<Result<Vec<_>, _>>()
                    .ok()?;
                if values.len() != 6 || values.iter().any(|value| !value.is_finite()) {
                    return None;
                }
                [values[0], values[1], values[2], values[3], values[4], values[5]]
            } else if let Some(inner) = text.trim().strip_prefix("translate(").and_then(|v| v.strip_suffix(')')) {
                let mut values = inner.split(',').map(|part| {
                    let part = part.trim().strip_suffix("px").unwrap_or(part.trim());
                    part.parse::<f32>().ok()
                });
                let x = values.next().flatten()?;
                let y = values.next().flatten().unwrap_or(0.0);
                if !x.is_finite() || !y.is_finite() {
                    return None;
                }
                [1.0, 0.0, 0.0, 1.0, x, y]
            } else {
                return None;
            }
        },
        PropertyValue::SignalRef(index) => {
            let x = *signals.get(*index as usize)?;
            if !x.is_finite() {
                return None;
            }
            [1.0, 0.0, 0.0, 1.0, x, 0.0]
        },
        _ => identity,
    };
    Some(LayoutTransform::new(
        matrix[0], matrix[1], 0.0, 0.0,
        matrix[2], matrix[3], 0.0, 0.0,
        0.0, 0.0, 1.0, 0.0,
        matrix[4], matrix[5], 0.0, 1.0,
    ))
}

fn define_object_property(
    cx: &mut JSContext,
    object: HandleObject,
    name: &[u8],
    value: HandleObject,
) -> bool {
    if name.last() != Some(&0) {
        return false;
    }
    // SAFETY: name is NUL-terminated and both JS objects are rooted for this call.
    unsafe {
        JS_DefineProperty3(cx, object, name.as_ptr().cast(), value, JSPROP_ENUMERATE)
    }
}

fn define_index_property(
    cx: &mut JSContext,
    object: HandleObject,
    name: &CString,
    index: u32,
) -> bool {
    rooted!(&in(cx) let value = Int32Value(index as i32));
    // SAFETY: name and value remain alive for this synchronous JSAPI definition.
    unsafe {
        JS_DefineProperty(
            cx,
            object,
            name.as_ptr(),
            value.handle(),
            JSPROP_ENUMERATE,
        )
    }
}

fn make_legacy_lookup_object(
    cx: &mut JSContext,
    host: &UiAiScriptHost,
    kind: u8,
) -> Option<*mut JSObject> {
    rooted!(&in(cx) let object = JS_NewPlainObject(cx));
    if object.get().is_null() {
        return None;
    }

    match kind {
        0 => {
            for (handle, node_index) in host.legacy_ids.id_entries() {
                let name = CString::new(host.interner.string(handle)?).ok()?;
                if !define_index_property(cx, object.handle(), &name, node_index) {
                    return None;
                }
            }
        },
        1 => {
            for (handle, nodes) in host.legacy_ids.name_entries() {
                if let Some(node_index) = nodes.first() {
                    let name = CString::new(host.interner.string(handle)?).ok()?;
                    if !define_index_property(cx, object.handle(), &name, *node_index) {
                        return None;
                    }
                }
            }
        },
        2 => {
            for (handle, node_index) in host.legacy_ids.data_ref_entries() {
                let name = CString::new(host.interner.string(handle)?).ok()?;
                if !define_index_property(cx, object.handle(), &name, node_index) {
                    return None;
                }
            }
        },
        _ => return None,
    }
    Some(object.get())
}

fn define_string_property(
    cx: &mut JSContext,
    object: HandleObject,
    name: &CString,
    value: &str,
) -> bool {
    let Ok(value) = CString::new(value) else {
        return false;
    };
    rooted!(&in(cx) let js_string = JS_NewStringCopyZ(cx, value.as_ptr()));
    if js_string.get().is_null() {
        return false;
    }
    rooted!(&in(cx) let js_value = StringValue(js_string.get()));
    // SAFETY: the property key and JS string value are rooted for this call.
    unsafe {
        JS_DefineProperty(cx, object, name.as_ptr(), js_value.handle(), JSPROP_ENUMERATE)
    }
}

fn make_node_info_object(cx: &mut JSContext, host: &UiAiScriptHost) -> Option<*mut JSObject> {
    rooted!(&in(cx) let node_info = JS_NewPlainObject(cx));
    if node_info.get().is_null() {
        return None;
    }

    for (node_index, tag, classes, text, value, child_count, opacity, transform, display) in &host.node_info {
        let node_key = CString::new(node_index.to_string()).ok()?;
        rooted!(&in(cx) let record = JS_NewPlainObject(cx));
        if record.get().is_null() {
            return None;
        }
        for (key, value) in [
            ("tag", tag),
            ("className", classes),
            ("textContent", text),
            ("value", value),
            ("opacity", opacity),
            ("transform", transform),
            ("display", display),
        ] {
            if !define_string_property(
                cx,
                record.handle(),
                &CString::new(key).ok()?,
                value,
            ) {
                return None;
            }
        }
        if !define_index_property(
            cx,
            record.handle(),
            &CString::new("childCount").ok()?,
            *child_count,
        ) {
            return None;
        }
        if !define_object_property(
            cx,
            node_info.handle(),
            node_key.as_bytes_with_nul(),
            record.handle(),
        ) {
            return None;
        }
    }
    Some(node_info.get())
}

fn make_class_bindings_object(cx: &mut JSContext, host: &UiAiScriptHost) -> Option<*mut JSObject> {
    rooted!(&in(cx) let bindings = JS_NewPlainObject(cx));
    if bindings.get().is_null() {
        return None;
    }

    // Flat keys avoid replacing earlier class bindings when one element owns
    // several stateful classes (for example drawer + expanded).
    for (node_index, class_name, signal_index) in &host.class_bindings {
        let key = CString::new(format!("{node_index}.{class_name}")).ok()?;
        if !define_index_property(cx, bindings.handle(), &key, *signal_index) {
            return None;
        }
    }
    Some(bindings.get())
}

/// Install the five external TypedArray views, legacy lookup maps, and the
/// native synchronous flush entry point on the Window global.
///
/// This function is called only after explicit UIAI format selection and SGBIN
/// validation by the embedding document pipeline.
pub(crate) fn install(
    cx: &mut JSContext,
    global_object: *mut JSObject,
    host: &mut Box<UiAiScriptHost>,
) -> bool {
    if global_object.is_null() {
        return false;
    }
    let shared = host.shared();
    let (layout_ptr, layout_bytes, ring_ptr, ring_bytes, flags_ptr, flags_bytes,
        signal_ptr, signal_bytes, scratch_ptr, scratch_bytes, layout_len, ring_len,
        signal_len, scratch_len) = (
        shared.layout_boxes_ptr(),
        shared.layout_boxes_byte_len(),
        shared.mutation_ring_ptr(),
        shared.mutation_ring_byte_len(),
        shared.shared_flags_ptr(),
        shared.shared_flags_byte_len(),
        shared.signal_values_ptr(),
        shared.signal_values_byte_len(),
        shared.utf8_scratch_ptr(),
        shared.utf8_scratch_byte_len(),
        shared.layout_boxes.len().saturating_mul(4),
        shared.mutation_ring.len(),
        shared.signal_values.len(),
        shared.utf8_scratch.len(),
    );

    rooted!(&in(cx) let global = global_object);
    rooted!(&in(cx) let memory = JS_NewPlainObject(cx));
    if memory.get().is_null() {
        return false;
    }

    rooted!(&in(cx) let layout_buffer = external_array_buffer(cx, host, layout_ptr, layout_bytes));
    if layout_buffer.get().is_null() { return false; }
    rooted!(&in(cx) let layout_view = JS_NewFloat32ArrayWithBuffer(cx, layout_buffer.handle(), 0, layout_len as i64));
    if layout_view.get().is_null() { return false; }

    rooted!(&in(cx) let ring_buffer = external_array_buffer(cx, host, ring_ptr, ring_bytes));
    if ring_buffer.get().is_null() { return false; }
    rooted!(&in(cx) let ring_view = JS_NewUint32ArrayWithBuffer(cx, ring_buffer.handle(), 0, ring_len as i64));
    if ring_view.get().is_null() { return false; }

    rooted!(&in(cx) let flags_buffer = external_array_buffer(cx, host, flags_ptr, flags_bytes));
    if flags_buffer.get().is_null() { return false; }
    rooted!(&in(cx) let flags_view = JS_NewUint32ArrayWithBuffer(cx, flags_buffer.handle(), 0, 4));
    if flags_view.get().is_null() { return false; }

    rooted!(&in(cx) let signals_buffer = external_array_buffer(cx, host, signal_ptr, signal_bytes));
    if signals_buffer.get().is_null() { return false; }
    rooted!(&in(cx) let signals_view = JS_NewFloat32ArrayWithBuffer(cx, signals_buffer.handle(), 0, signal_len as i64));
    if signals_view.get().is_null() { return false; }

    rooted!(&in(cx) let scratch_buffer = external_array_buffer(cx, host, scratch_ptr, scratch_bytes));
    if scratch_buffer.get().is_null() { return false; }
    rooted!(&in(cx) let scratch_view = JS_NewUint8ArrayWithBuffer(cx, scratch_buffer.handle(), 0, scratch_len as i64));
    if scratch_view.get().is_null() { return false; }

    if !define_object_property(cx, memory.handle(), b"layoutF32\0", layout_view.handle())
        || !define_object_property(cx, memory.handle(), b"mutationsU32\0", ring_view.handle())
        || !define_object_property(cx, memory.handle(), b"flagsU32\0", flags_view.handle())
        || !define_object_property(cx, memory.handle(), b"signalsF32\0", signals_view.handle())
        || !define_object_property(cx, memory.handle(), b"utf8U8\0", scratch_view.handle())
    {
        return false;
    }

    let Some(by_id) = make_legacy_lookup_object(cx, host, 0) else { return false };
    rooted!(&in(cx) let by_id_root = by_id);
    let Some(by_name) = make_legacy_lookup_object(cx, host, 1) else { return false };
    rooted!(&in(cx) let by_name_root = by_name);
    let Some(by_ref) = make_legacy_lookup_object(cx, host, 2) else { return false };
    rooted!(&in(cx) let by_ref_root = by_ref);
    let Some(class_bindings) = make_class_bindings_object(cx, host) else { return false };
    rooted!(&in(cx) let class_bindings_root = class_bindings);
    let Some(node_info) = make_node_info_object(cx, host) else { return false };
    rooted!(&in(cx) let node_info_root = node_info);

    if !define_object_property(cx, memory.handle(), b"legacyById\0", by_id_root.handle())
        || !define_object_property(cx, memory.handle(), b"legacyByName\0", by_name_root.handle())
        || !define_object_property(cx, memory.handle(), b"legacyByRef\0", by_ref_root.handle())
        || !define_object_property(cx, memory.handle(), b"classBindings\0", class_bindings_root.handle())
        || !define_object_property(cx, memory.handle(), b"nodeInfo\0", node_info_root.handle())
        || !define_object_property(cx, global.handle(), b"__uiai_mem\0", memory.handle())
    {
        return false;
    }

    // The Window stores the Box for the full lifetime of the global. The native
    // function's lexical environment is the Window global and therefore retains
    // that host while the function remains reachable.
    let host_pointer = (&mut **host) as *mut UiAiScriptHost;
    let function = DefineFunctionWithReserved(
        cx,
        global.get(),
        b"__uiai_sync_flush_fast\0".as_ptr().cast(),
        Some(sync_flush_fast),
        1,
        JSPROP_ENUMERATE,
    );
    if function.is_null() {
        return false;
    }

    // SAFETY: the pointer addresses a Box allocation installed in Window before
    // JS execution resumes. The Window/global lexical environment retains it.
    unsafe {
        SetFunctionNativeReserved(
            function.cast(),
            0,
            &PrivateValue(host_pointer.cast::<c_void>()),
        );
        (&mut *host.shared.get()).mark_external_views_created();
    }
    true
}

/// Install the native shared-memory views and evaluate both JS runtime
/// resources in the Window's realm. The document/global must already exist.
///
/// Keeping this explicit separates successful SGBIN validation from bridge
/// installation and ensures converted documents load their runtime only after
/// the page pipeline has selected UIAI.
pub(crate) fn install_with_runtime(
    cx: &mut JSContext,
    global_object: *mut JSObject,
    host: &mut Box<UiAiScriptHost>,
) -> bool {
    if !install(cx, global_object, host) {
        return false;
    }
    rooted!(&in(cx) let global = global_object);
    evaluate_runtime_resource(
        cx,
        global.handle(),
        include_str!("../../resources/uiai_runtime.js"),
        "uiai_runtime.js",
    ) && evaluate_runtime_resource(
        cx,
        global.handle(),
        include_str!("../../resources/legacy_dom_shim.js"),
        "legacy_dom_shim.js",
    )
}

fn evaluate_runtime_resource(
    cx: &mut JSContext,
    global: HandleObject,
    source: &str,
    filename: &str,
) -> bool {
    rooted!(&in(cx) let mut rval = UndefinedValue());
    let Ok(filename) = CString::new(filename) else {
        return false;
    };
    let options = CompileOptionsWrapper::new(cx, filename, 1);
    evaluate_script(cx, global, source, rval.handle_mut(), options).is_ok()
}

unsafe extern "C" fn sync_flush_fast(
    _cx: *mut RawJSContext,
    argc: u32,
    vp: *mut Value,
) -> bool {
    // SAFETY: SpiderMonkey invokes JSNative with the standard vp stack layout.
    let args = unsafe { CallArgs::from_vp(argc, vp) };
    if args.length() != 1 {
        return false;
    }
    let write_head_value = args.get(0).get();
    if !write_head_value.is_int32() {
        return false;
    }
    let write_head = write_head_value.to_int32() as u32;

    let callee = args.callee().get();
    // SAFETY: reserved slot 0 was initialized by install() with the stable Box
    // address, and the JS function's Window global retains that Box.
    let reserved = unsafe { GetFunctionNativeReserved(callee, 0) };
    let host_pointer = unsafe { (*reserved).to_private().cast::<UiAiScriptHost>() };
    if host_pointer.is_null() {
        return false;
    }

    // SAFETY: the host is Window-owned and script execution is single-threaded.
    let dirty = unsafe { (&*host_pointer).flush(write_head) };
    if dirty == DirtyFlag::CompositorOnly {
        unsafe { (&*host_pointer).send_compositor_update() };
    }
    unsafe { (&*host_pointer).publish_pending_deopt() };
    let code = match dirty {
        DirtyFlag::Clean => 0,
        DirtyFlag::CompositorOnly => 1,
        DirtyFlag::LayoutRequired => 2,
        DirtyFlag::DeoptRequested => 3,
    };
    args.rval().set(Int32Value(code));
    true
}

#[cfg(test)]
mod tests {
    use std::ffi::CString;
    use std::mem::size_of;
    use js::context::JSContext;
    use std::ptr;

    use js::jsapi::OnNewGlobalHookOption;
    use js::jsapi::JS_NewPlainObject;
    use js::jsval::UndefinedValue;
    use js::realm::AutoRealm;
    use js::rust::wrappers2::{InitRealmStandardClasses, JS_NewGlobalObject};
    use js::rust::{
        evaluate_script, CompileOptionsWrapper, JSEngine, RealmOptions, Runtime,
        SIMPLE_GLOBAL_CLASS,
    };

    use uiai_engine::{
        ClassStateBinding, Constraints, MutationCmd, NodeKind, Property, PropertyValue,
        ResolvedDocument, SceneNode, SharedLayoutBox, Signal,
    };

    use super::{define_object_property, install_with_runtime, UiAiScriptHost};

    #[test]
    fn shared_ffi_abi_matches_the_runtime_layout() {
        assert_eq!(size_of::<SharedLayoutBox>(), 16);
        assert_eq!(size_of::<MutationCmd>(), 16);
    }

    fn evaluate(cx: &mut JSContext, global: js::rust::HandleObject, source: &str) {
        rooted!(&in(cx) let mut rval = UndefinedValue());
        let options = CompileOptionsWrapper::new(
            cx,
            CString::new("uiai-bridge-e2e.js").expect("filename"),
            1,
        );
        assert!(
            evaluate_script(cx, global, source, rval.handle_mut(), options).is_ok(),
            "SpiderMonkey failed to evaluate the UIAI end-to-end test source"
        );
    }

    fn bridge_document() -> ResolvedDocument {
        let mut document = ResolvedDocument::new();

        let mut toggle = SceneNode::new(2, NodeKind::Button);
        toggle.set_property(Property::new("tag", PropertyValue::String("button".into())));
        toggle.set_property(Property::new("attr.id", PropertyValue::String("toggle-menu".into())));
        toggle.set_property(Property::new("attr.data-uiai-ref", PropertyValue::String("menu-toggle".into())));
        toggle.set_property(Property::new("class", PropertyValue::String("menu-toggle".into())));
        toggle.set_property(Property::new("text", PropertyValue::String("Menu".into())));
        toggle.set_property(Property::new("width", PropertyValue::LengthU(72.0)));
        toggle.set_property(Property::new("height", PropertyValue::LengthU(36.0)));
        toggle.set_property(Property::new("opacity", PropertyValue::F32(1.0)));
        toggle.set_property(Property::new("transform", PropertyValue::String("translateX(0px)".into())));
        toggle.set_property(Property::new("display", PropertyValue::String("block".into())));

        let mut drawer = SceneNode::new(3, NodeKind::Col);
        drawer.set_property(Property::new("tag", PropertyValue::String("aside".into())));
        drawer.set_property(Property::new("attr.id", PropertyValue::String("drawer".into())));
        drawer.set_property(Property::new("class", PropertyValue::String("drawer open".into())));
        drawer.set_property(Property::new("width", PropertyValue::LengthU(280.0)));
        drawer.set_property(Property::new("height", PropertyValue::LengthU(300.0)));
        drawer.set_property(Property::new("state.open", PropertyValue::SignalRef(0)));
        drawer.set_property(Property::new("state.open.width.on", PropertyValue::LengthU(280.0)));
        drawer.set_property(Property::new("state.open.width.off", PropertyValue::LengthU(0.0)));

        let mut email = SceneNode::new(4, NodeKind::Input);
        email.set_property(Property::new("tag", PropertyValue::String("input".into())));
        email.set_property(Property::new("attr.id", PropertyValue::String("email".into())));
        email.set_property(Property::new("attr.name", PropertyValue::String("email".into())));
        email.set_property(Property::new("attr.value", PropertyValue::String(String::new())));
        email.set_property(Property::new("width", PropertyValue::LengthU(220.0)));
        email.set_property(Property::new("height", PropertyValue::LengthU(36.0)));

        document.nodes[0].children = vec![1, 2, 3];
        document.nodes.extend([toggle, drawer, email]);
        document.signals.push(Signal::constant(1.0));
        document.class_state_map.insert(ClassStateBinding {
            stable_node_id: 3,
            class_name: "open".into(),
            signal_index: 0,
            enabled: true,
        });
        document
    }

    #[test]
    fn hydrated_snapshot_host_keeps_the_read_only_mmap_backing() {
        let document = bridge_document();
        let bytes = document.write_sgbin().expect("serialize snapshot");
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "servo-ui-ai-mmap-host-{}-{unique}.sgbn",
            std::process::id()
        ));
        std::fs::write(&path, bytes).expect("write snapshot");
        let host = UiAiScriptHost::new_from_mmap(
            &path,
            Constraints::new(640.0, 480.0),
            64,
            64,
        )
        .expect("open validated mmap snapshot");
        assert_eq!(host.shared().layout_boxes.len(), document.nodes.len());
        assert_eq!(host.shared().signal_values[0], 1.0);
        drop(host);
        std::fs::remove_file(path).expect("remove snapshot");
    }

    #[test]
    fn mozjs_external_arraybuffers_execute_runtime_shim_and_native_flush() {
        // Keep the host declared before Runtime so the SpiderMonkey realm and its
        // JSNative function are destroyed before the host's Box is released.
        let mut host = UiAiScriptHost::new(
            bridge_document(),
            Constraints::new(640.0, 480.0),
            2048,
            32,
        )
        .expect("valid bridge host");

        let engine = JSEngine::init().expect("initialize SpiderMonkey");
        let mut runtime = Runtime::new(engine.handle());
        let cx = runtime.cx();
        let realm_options = RealmOptions::default();
        rooted!(&in(cx) let global = unsafe {
            JS_NewGlobalObject(
                cx,
                &SIMPLE_GLOBAL_CLASS,
                ptr::null_mut(),
                OnNewGlobalHookOption::FireOnNewGlobalHook,
                &*realm_options,
            )
        });
        assert!(!global.get().is_null());
        let mut realm = AutoRealm::new_from_handle(cx, global.handle());
        let cx = &mut realm;
        assert!(InitRealmStandardClasses(cx), "initialize SpiderMonkey standard classes");

        rooted!(&in(cx) let document = JS_NewPlainObject(cx));
        assert!(!document.get().is_null());
        assert!(define_object_property(
            cx,
            global.handle(),
            b"document\0",
            document.handle(),
        ));

        let bootstrap = r#"
            globalThis.__uiai_jobs = [];
            globalThis.queueMicrotask = callback => __uiai_jobs.push(callback);
            globalThis.__drainUiAiJobs = () => {
                while (__uiai_jobs.length) __uiai_jobs.shift()();
            };
            globalThis.TextEncoder = class {
                encodeInto(value, destination) {
                    let written = 0;
                    for (; written < value.length; written++) {
                        const code = value.charCodeAt(written);
                        if (code > 0x7f) break;
                        destination[written] = code;
                    }
                    return { read: written, written };
                }
            };
            globalThis.MutationObserver = class {
                constructor(callback) { this.callback = callback; }
                observe() {}
                disconnect() {}
                takeRecords() { return []; }
            };
            globalThis.getComputedStyle = () => ({});
        "#;
        evaluate(cx, global.handle(), bootstrap);

        assert!(
            install_with_runtime(cx, global.get(), &mut host),
            "install the five external TypedArray views and JSNative"
        );

        // Mutations through JS and Rust must see the exact same backing bytes.
        unsafe {
            (&mut *host.shared.get()).layout_boxes[0].x = 19.0;
        }
        let external_buffer_check = r#"
            if (!(__uiai_mem.layoutF32 instanceof Float32Array)) throw new Error("layout is not Float32Array");
            if (!(__uiai_mem.mutationsU32 instanceof Uint32Array)) throw new Error("ring is not Uint32Array");
            if (!(__uiai_mem.flagsU32 instanceof Uint32Array)) throw new Error("flags are not Uint32Array");
            if (!(__uiai_mem.signalsF32 instanceof Float32Array)) throw new Error("signals are not Float32Array");
            if (!(__uiai_mem.utf8U8 instanceof Uint8Array)) throw new Error("scratch is not Uint8Array");
            if (__uiai_mem.layoutF32.buffer.byteLength !== __uiai_mem.layoutF32.length * 4) throw new Error("layout ArrayBuffer length");
            if (__uiai_mem.layoutF32[0] !== 19) throw new Error("Rust-to-JS external bytes are not shared");
            __uiai_mem.layoutF32[0] = 23;
        "#;
        evaluate(cx, global.handle(), external_buffer_check);
        assert_eq!(host.shared().layout_boxes[0].x, 23.0, "JS-to-Rust external bytes are not shared");


        // AT-05: 1,000 writes coalesce into one native batch. Clean box reads do
        // not call JSNative because they read the external Float32Array directly.
        evaluate(
            cx,
            global.handle(),
            r#"(() => {
                if (uiai.signals.get(0) !== 1) throw new Error("signal initial value");
                let signalNotifications = 0;
                let flushNotifications = 0;
                uiai.signals.subscribe(0, value => {
                    signalNotifications++;
                    if (value !== 0.999) throw new Error("signal subscriber value");
                });
                uiai.on("flush", () => flushNotifications++);
                const before = uiai._stats();
                for (let i = 0; i < 1000; i++) uiai.signals.set(0, i / 1000);
                __drainUiAiJobs();
                const afterWrite = uiai._stats();
                if (afterWrite.flushCalls - before.flushCalls !== 1) throw new Error("AT-05 expected exactly one native flush");
                if (uiai.signals.get(0) !== 0.999) throw new Error("signal getter after write");
                if (signalNotifications !== 1 || flushNotifications !== 1) throw new Error("uiai subscribe/on notifications");
                const beforeReads = uiai._stats();
                for (let i = 0; i < 1000; i++) uiai.layout.getBox(2);
                const afterReads = uiai._stats();
                if (afterReads.flushCalls !== beforeReads.flushCalls) throw new Error("AT-05 clean reads entered native code");
                if (afterReads.cleanGeometryReads - beforeReads.cleanGeometryReads !== 1000) throw new Error("AT-05 clean read counter");
            })();"#,
        );

        // AT-06: use a real JS event callback, a stateful CSS class signal, a
        // forced synchronous layout read, and a UTF-8 input value mutation.
        evaluate(
            cx,
            global.handle(),
            r#"(() => {
                const toggle = document.getElementById("toggle-menu");
                const drawer = document.getElementById("drawer");
                const email = document.getElementById("email");
                if (!toggle || !drawer || !email) throw new Error("AT-06 legacy id lookup failed");
                if (document.querySelector('[name="email"]') !== email) throw new Error("querySelector name lookup");
                if (document.querySelector('[data-uiai-ref="menu-toggle"]') !== toggle) throw new Error("querySelector data-uiai-ref lookup");
                if (toggle.textContent !== "Menu") throw new Error("legacy textContent read");
                if (toggle.style.opacity !== "1" || toggle.style.transform !== "translateX(0px)" || toggle.style.display !== "block") {
                    throw new Error("legacy initial style values");
                }
                const initialWidth = drawer.getBoundingClientRect().width;
                toggle.addEventListener("click", () => drawer.classList.toggle("open"));
                const before = uiai._stats().flushCalls;
                toggle.click();
                email.value = "ada@example.test";
                const updatedWidth = drawer.getBoundingClientRect().width;
                if (initialWidth === updatedWidth) throw new Error("AT-06 drawer state did not update layout");
                if (uiai._stats().flushCalls - before !== 1) throw new Error("AT-06 expected one forced synchronous flush");
                __drainUiAiJobs();
                if (email.value !== "ada@example.test") throw new Error("AT-06 input value update");
                toggle.style.opacity = "0.5";
                toggle.style.transform = "translateX(1px)";
                toggle.style.display = "none";
                __drainUiAiJobs();
                if (toggle.style.opacity !== "0.5" || toggle.style.transform !== "translateX(1px)" || toggle.style.display !== "none") {
                    throw new Error("legacy compositor style properties");
                }
                toggle.textContent = "Updated menu";
                __drainUiAiJobs();
                if (toggle.textContent !== "Updated menu") throw new Error("legacy textContent write");
            })();"#,
        );

        // AT-13: the compatibility traps write their exact shared deopt reason.
        evaluate(
            cx,
            global.handle(),
            r#"(() => {
                const drawer = document.getElementById("drawer");
                function expectTrap(run, reason, label) {
                    __uiai_mem.flagsU32[2] = 0;
                    __uiai_mem.flagsU32[3] = 0;
                    run();
                    if (__uiai_mem.flagsU32[2] !== 1 || __uiai_mem.flagsU32[3] !== reason) {
                        throw new Error("AT-13 failed trap: " + label);
                    }
                }
                expectTrap(() => drawer.attachShadow({mode:"open"}), 0x4201, "attachShadow");
                expectTrap(() => document.write("legacy"), 0x4202, "document.write");
                expectTrap(() => {
                    const observer = new MutationObserver(() => {});
                    observer.observe(drawer, {subtree:true, childList:true});
                    observer.disconnect();
                }, 0x4203, "MutationObserver");
                expectTrap(() => { getComputedStyle(drawer).animationName; }, 0x4204, "getComputedStyle");
                expectTrap(() => { drawer.innerHTML = "<script>throw 1</script>"; }, 0x4205, "innerHTML");
            })();"#,
        );
    }
}


#[cfg(test)]
mod cached_scene_mmap_tests {
    use super::open_verified_mmap_scene;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn cached_scene_mapping_checks_digest_and_sgbin_structure() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock should be after Unix epoch")
            .as_nanos();
        let directory = std::env::temp_dir().join(format!(
            "servo-uiai-cache-mmap-{}-{unique}",
            std::process::id()
        ));
        fs::create_dir_all(&directory).expect("create isolated test directory");

        let path = directory.join("snapshot.sgbin");
        let document = uiai_engine::ResolvedDocument::new();
        let bytes = document.write_sgbin().expect("serialize valid fixture");
        fs::write(&path, &bytes).expect("write fixture");
        let checksum = *blake3::hash(&bytes).as_bytes();

        let mapped = open_verified_mmap_scene(&path, checksum)
            .expect("mapping operation")
            .expect("valid content-addressed SGBIN should map");
        assert_eq!(mapped.node_count(), 1);
        drop(mapped);

        assert!(
            open_verified_mmap_scene(&path, [0; 32])
                .expect("checksum mismatch is a cache miss")
                .is_none()
        );

        let malformed = directory.join("malformed.sgbin");
        fs::write(&malformed, b"not-sgbin").expect("write malformed fixture");
        let malformed_checksum = *blake3::hash(b"not-sgbin").as_bytes();
        assert!(
            open_verified_mmap_scene(&malformed, malformed_checksum)
                .expect("invalid SGBIN is a cache miss")
                .is_none()
        );

        let _ = fs::remove_dir_all(directory);
    }
}
