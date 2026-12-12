//! Isolated SpiderMonkey FFI bindings for the UIAI shared-memory bridge.
//!
//! This is the only module that deliberately enters the mozjs unsafe boundary.
//! The uiai_engine core remains safe Rust. The Window owns a boxed script host;
//! native functions store its stable address in a SpiderMonkey reserved slot.
//! Each external ArrayBuffer keeps the shared backing alive until finalization.

use std::cell::UnsafeCell;
use std::ffi::{c_void, CString};
use std::sync::Arc;

use js::context::JSContext;
use js::jsapi::{
    BufferContentsFreeFunc, CallArgs, DefineFunctionWithReserved,
    JSContext as RawJSContext, JS_DefineProperty, JS_DefineProperty3,
    JS_NewFloat32ArrayWithBuffer, JS_NewPlainObject, JS_NewStringCopyZ, JS_NewUint32ArrayWithBuffer,
    JS_NewUint8ArrayWithBuffer, JSObject, NewExternalArrayBuffer, Value, JSPROP_ENUMERATE,
};
use js::jsapi::js::{GetFunctionNativeReserved, SetFunctionNativeReserved};
use js::jsval::{Int32Value, PrivateValue, StringValue};
use js::rust::HandleObject;

use uiai_engine::{
    absolute_layout_boxes, build_legacy_handles, compute_layout_hybrid, flush_cmd_ring,
    Constraints, DirtyFlag, HandleInterner, HybridScene, LegacyIdMap, ResolvedDocument,
    SharedBridge,
};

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
    node_info: Vec<(u32, String, String, String, String)>,
    in_native_call: std::cell::Cell<bool>,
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

        let (interner, legacy_ids) = build_legacy_handles(&document);
        let class_bindings = document
            .class_state_map
            .entries()
            .iter()
            .filter_map(|binding| {
                let node_index = legacy_ids.by_stable_id(binding.stable_node_id)?;
                Some((node_index, binding.class_name.clone(), binding.signal_index))
            })
            .collect::<Vec<_>>();
        let node_info = document
            .nodes
            .iter()
            .enumerate()
            .map(|(index, node)| {
                let read = |key: &str| match node.property(key) {
                    Some(uiai_engine::PropertyValue::String(value)) => value.clone(),
                    _ => String::new(),
                };
                (
                    index as u32,
                    read("tag"),
                    read("class"),
                    read("text"),
                    read("attr.value"),
                )
            })
            .collect::<Vec<_>>();

        let bytes = document
            .write_sgbin()
            .map_err(|error| UiAiScriptHostError::Sgbin(error.to_string()))?;
        let view = uiai_engine::SceneGraphView::parse_owned(bytes)
            .map_err(|error| UiAiScriptHostError::InvalidSgbin(error.to_string()))?;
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
        }))
    }

    fn flush(&self, write_head: u32) -> DirtyFlag {
        if self.in_native_call.replace(true) {
            // SAFETY: JS runs synchronously on this Window's script thread. This
            // branch is reached only during an invalid nested native flush.
            unsafe {
                (&mut *self.shared.get()).request_deopt(0x3001);
            }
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
    unsafe {
        NewExternalArrayBuffer(
            cx,
            byte_length,
            contents,
            Some(release_shared_bridge) as BufferContentsFreeFunc,
            owner,
        )
    }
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

    for (node_index, tag, classes, text, value) in &host.node_info {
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
    use std::mem::size_of;

    use uiai_engine::{MutationCmd, SharedLayoutBox};

    #[test]
    fn shared_ffi_abi_matches_the_runtime_layout() {
        assert_eq!(size_of::<SharedLayoutBox>(), 16);
        assert_eq!(size_of::<MutationCmd>(), 16);
    }
}
