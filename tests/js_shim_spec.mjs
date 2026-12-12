/* SpiderMonkey integration acceptance spec for real external UIAI ArrayBuffers.
 *
 * The Servo script test harness creates a Window, installs a converted document
 * with toggle-menu, drawer.open and email nodes, and evaluates this module in
 * that Window realm. These are not mock TypedArrays: __uiai_mem is installed by
 * components/script/uiai_bindings.rs using mozjs NewExternalArrayBuffer.
 */
import "../resources/uiai_runtime.js";
import "../resources/legacy_dom_shim.js";

function assert(condition, message) {
    if (!condition) throw new Error("UIAI JS shim assertion failed: " + message);
}

function assertEqual(actual, expected, message) {
    assert(Object.is(actual, expected), message + ": expected " + expected + ", got " + actual);
}

async function microtaskTurn() {
    await new Promise(resolve => queueMicrotask(resolve));
}

const mem = globalThis.__uiai_mem;
assert(mem, "native memory views installed");
assert(mem.layoutF32 instanceof Float32Array, "layout view is Float32Array");
assert(mem.mutationsU32 instanceof Uint32Array, "mutation ring view is Uint32Array");
assert(mem.flagsU32 instanceof Uint32Array, "flags view is Uint32Array");
assert(mem.signalsF32 instanceof Float32Array, "signal view is Float32Array");
assert(mem.utf8U8 instanceof Uint8Array, "UTF-8 view is Uint8Array");
assert(mem.layoutF32.buffer.byteLength >= 16, "external layout ArrayBuffer has bytes");
assert(mem.mutationsU32.buffer.byteLength >= 16, "external mutation ArrayBuffer has bytes");
assert(mem.flagsU32.buffer.byteLength === 16, "flags ArrayBuffer is exactly four words");
assert(mem.signalsF32.buffer.byteLength >= 4, "external signal ArrayBuffer has bytes");
assert(mem.utf8U8.buffer.byteLength > 0, "external UTF-8 ArrayBuffer has bytes");

assert(globalThis.uiai && globalThis.uiai.signals && globalThis.uiai.layout, "window.uiai API installed");
assert(globalThis.__uiai_legacy_ready, "legacy DOM shim installed");

// AT-05: 1,000 writes coalesce into exactly one microtask flush.
{
const beforeWrites = uiai._stats();
for (let index = 0; index < 1000; index++) {
    uiai.signals.set(0, index / 1000);
}
await microtaskTurn();
const afterWrites = uiai._stats();
assertEqual(afterWrites.flushCalls - beforeWrites.flushCalls, 1, "AT-05 one flush for 1,000 writes");
}

// The shared geometry view is clean. These 1,000 reads must not enter JSNative.
const beforeReads = uiai._stats();
for (let index = 0; index < 1000; index++) {
    const box = uiai.layout.getBox(1);
    assert(Number.isFinite(box.x) && Number.isFinite(box.width), "AT-05 clean box data is finite");
}
const afterReads = uiai._stats();
assertEqual(afterReads.flushCalls, beforeReads.flushCalls, "AT-05 zero native calls for 1,000 clean reads");
assertEqual(afterReads.cleanGeometryReads - beforeReads.cleanGeometryReads, 1000, "AT-05 clean reads counted");

// AT-06: click #toggle-menu toggles .drawer.open and updates the shared box.
{
const toggle = document.getElementById("toggle-menu");
const drawer = document.getElementById("drawer");
const email = document.getElementById("email");
assert(toggle && drawer && email, "AT-06 legacy id lookups resolve");
assert(drawer.classList.contains("open"), "drawer starts open");
const openBox = drawer.getBoundingClientRect();
toggle.addEventListener("click", () => drawer.classList.toggle("open"));
toggle.click();
await microtaskTurn();
assert(!drawer.classList.contains("open"), "AT-06 click removes drawer.open");
const closedBox = drawer.getBoundingClientRect();
assert(closedBox.width !== openBox.width, "AT-06 class-state patch updates drawer geometry");

email.value = "ada@example.test";
await microtaskTurn();
assertEqual(email.value, "ada@example.test", "AT-06 email input value");
assertEqual(mem.flagsU32[0], 0, "AT-06 layout flush clears dirty flag");
}

// AT-13: every unsupported operation sets both deopt shared words.
{
const drawer = document.getElementById("drawer");
function expectTrap(run, reason, label) {
    mem.flagsU32[2] = 0;
    mem.flagsU32[3] = 0;
    run();
    assertEqual(mem.flagsU32[2], 1, label + " sets deopt_requested");
    assertEqual(mem.flagsU32[3], reason, label + " stores reason code");
}
expectTrap(() => drawer.attachShadow({ mode: "open" }), 0x4201, "attachShadow");
expectTrap(() => document.write("legacy write"), 0x4202, "document.write");
if (typeof MutationObserver === "function") {
    expectTrap(() => {
        const observer = new MutationObserver(() => {});
        observer.observe(drawer, { subtree: true, childList: true });
        observer.disconnect();
    }, 0x4203, "MutationObserver subtree/childList");
}
expectTrap(() => {
    const computed = getComputedStyle(drawer);
    void computed.animationName;
}, 0x4204, "unsupported getComputedStyle property");
expectTrap(() => {
    drawer.innerHTML = "<script>globalThis.__uiai_should_not_run = true</script>";
}, 0x4205, "innerHTML containing script");
assert(!globalThis.__uiai_should_not_run, "script payload was not evaluated");
}

export const result = Object.freeze({
    at05: true,
    at06: true,
    at13: true,
    nativeFlushCalls: uiai._stats().flushCalls,
    cleanGeometryReads: uiai._stats().cleanGeometryReads
});
