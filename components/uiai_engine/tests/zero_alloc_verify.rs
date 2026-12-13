//! AT-08 zero-heap-allocation certification for the validated SGBIN fast path.
//!
//! Run serially: cargo test -p uiai_engine --test zero_alloc_verify -- --test-threads=1

use std::alloc::{GlobalAlloc, Layout, System};
use std::hint::black_box;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use uiai_engine::sgbin::SgbinValueRef;
use uiai_engine::{
    NodeKind, Property, PropertyValue, ResolvedDocument, SceneGraphView, SceneNode,
    SharedMemoryArena, Signal,
};

struct CountingAllocator;

static COUNTING_ENABLED: AtomicBool = AtomicBool::new(false);
static ALLOC_COUNT: AtomicUsize = AtomicUsize::new(0);
static ALLOC_BYTES: AtomicUsize = AtomicUsize::new(0);

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

#[allow(unsafe_code)]
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if COUNTING_ENABLED.load(Ordering::Relaxed) {
            ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
            ALLOC_BYTES.fetch_add(layout.size(), Ordering::Relaxed);
        }
        // SAFETY: this allocator delegates the unchanged layout to System.
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        if COUNTING_ENABLED.load(Ordering::Relaxed) {
            ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
            ALLOC_BYTES.fetch_add(layout.size(), Ordering::Relaxed);
        }
        // SAFETY: this allocator delegates the unchanged layout to System.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if COUNTING_ENABLED.load(Ordering::Relaxed) {
            ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
            ALLOC_BYTES.fetch_add(new_size, Ordering::Relaxed);
        }
        // SAFETY: pointer was allocated by System and layout is forwarded unchanged.
        unsafe { System.realloc(pointer, layout, new_size) }
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        // SAFETY: pointer was allocated by System and layout is forwarded unchanged.
        unsafe { System.dealloc(pointer, layout) }
    }
}

fn fixture() -> (Vec<u8>, usize) {
    let mut document = ResolvedDocument::new();
    document.nodes[0].set_property(Property::new(
        "title",
        PropertyValue::String("zero-copy allocation gate".to_owned()),
    ));
    for index in 0..64_u32 {
        let mut text = SceneNode::new(2 + index, NodeKind::Text);
        text.set_property(Property::new(
            "text",
            PropertyValue::String(format!("payload-{index}-caffè")),
        ));
        text.set_property(Property::new("width", PropertyValue::LengthU(120.0)));
        document.nodes[0].children.push(document.nodes.len());
        document.nodes.push(text);
    }
    document.signals.push(Signal::constant(0.75));
    document.check().expect("fixture is a valid resolved document");
    let bytes = document.write_sgbin().expect("fixture serializes to SGBIN");
    let prop_offset = u32::from_le_bytes(bytes[0x20..0x24].try_into().unwrap()) as usize;
    let first_key_offset = u32::from_le_bytes(
        bytes[prop_offset..prop_offset + 4].try_into().unwrap(),
    ) as usize;
    (bytes, first_key_offset)
}

#[test]
fn at_08_parse_traverse_and_shared_arena_io_allocate_no_heap_memory() {
    // All fixture construction, SGBIN writing and bridge allocation happen
    // outside the measured window. The gate then measures parse itself and
    // every borrowed accessor/iterator used by the zero-copy hot path.
    let (bytes, first_key_offset) = fixture();
    let mut arena = SharedMemoryArena::new(65, 1, 2048, 256);

    ALLOC_COUNT.store(0, Ordering::SeqCst);
    ALLOC_BYTES.store(0, Ordering::SeqCst);
    COUNTING_ENABLED.store(true, Ordering::SeqCst);

    let view = SceneGraphView::parse_zero_copy(black_box(&bytes))
        .expect("valid SGBIN parses without allocating");
    let mut visited = 0usize;

    for node_index in 0..view.node_count() {
        let node = view.node_view(node_index).expect("validated node view");
        black_box(node.record().expect("validated node record"));

        for property in node.properties().expect("property iterator") {
            let (key, value) = property.expect("validated borrowed property");
            black_box(key);
            match value {
                SgbinValueRef::String(payload) => {
                    black_box(payload.as_bytes());
                },
                scalar => {
                    black_box(scalar);
                },
            }
        }

        for child in node.children().expect("child iterator") {
            black_box(child.expect("validated child index"));
        }
        visited += 1;
    }

    black_box(view.payload_str(first_key_offset as u32).expect("borrowed string payload"));
    black_box(view.read_signal_current_f32(0).expect("signal sample"));

    for index in 0..1024 {
        let value = index as f32 / 1024.0;
        arena.set_signal_value(0, value).expect("fixed-capacity signal write");
        black_box(arena.signal_values[0]);

        arena.set_layout_box(
            index % arena.layout_boxes.len(),
            uiai_engine::SharedLayoutBox {
                x: value,
                y: value * 2.0,
                w: 120.0,
                h: 32.0,
            },
        );
        black_box(arena.layout_box(index % arena.layout_boxes.len()).expect("layout read"));
    }

    black_box(visited);
    COUNTING_ENABLED.store(false, Ordering::SeqCst);

    let allocations = ALLOC_COUNT.load(Ordering::SeqCst);
    let bytes_allocated = ALLOC_BYTES.load(Ordering::SeqCst);
    assert_eq!(allocations, 0, "zero-copy path performed {allocations} heap allocations");
    assert_eq!(bytes_allocated, 0, "zero-copy path allocated {bytes_allocated} heap bytes");
    assert_eq!(visited, 65);
}
