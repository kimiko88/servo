/* UIAI native runtime. Loaded only for explicitly selected, validated SGBIN documents. */
(function installUiAiRuntime(global) {
    "use strict";

    const mem = global.__uiai_mem;
    if (!mem) {
        throw new Error("UIAI runtime requires the native __uiai_mem bridge");
    }

    const layoutF32 = mem.layoutF32;
    const mutationsU32 = mem.mutationsU32;
    const flagsU32 = mem.flagsU32;
    const signalsF32 = mem.signalsF32;
    const utf8U8 = mem.utf8U8;
    const ringCapacity = mutationsU32.length >>> 2;
    const bytesPerCommand = Math.floor(utf8U8.length / ringCapacity);
    const encoder = typeof TextEncoder === "function" ? new TextEncoder() : null;
    const floatBitsBuffer = new ArrayBuffer(4);
    const floatBitsView = new DataView(floatBitsBuffer);
    function f32Bits(value) {
        floatBitsView.setFloat32(0, Number(value), true);
        return floatBitsView.getUint32(0, true);
    }

    // Opcode and dirty-bit values are part of shared_bridge.rs.
    const OP = Object.freeze({
        SET_SIGNAL: 1,
        SET_CLASS_STATE: 2,
        SET_WIDTH: 3,
        SET_HEIGHT: 4,
        SET_GAP: 5,
        SET_OPACITY: 6,
        SET_TRANSFORM: 7,
        SET_VISIBILITY: 8,
        SET_TEXT: 9,
        SET_INPUT_VALUE: 10
    });
    const MUTATION_LAYOUT = 1;
    const MUTATION_COMPOSITOR = 2;

    let writeHead = 0;
    let flushedHead = 0;
    let flushQueued = false;
    let flushCalls = 0;
    let cleanGeometryReads = 0;
    const pendingSignalChanges = new Set();
    const signalSubscribers = new Map();
    const eventListeners = new Map();

    function emit(type, payload) {
        const listeners = eventListeners.get(type);
        if (!listeners) return;
        for (const listener of Array.from(listeners)) {
            try {
                listener(payload);
            } catch (error) {
                global.reportError?.(error);
            }
        }
    }

    function requestDeopt(reasonCode, detail) {
        flagsU32[2] = 1;
        flagsU32[3] = reasonCode >>> 0;
        emit("deopt", Object.freeze({ reasonCode: reasonCode >>> 0, detail: String(detail || "") }));
    }

    function writeUtf8(value, sequence) {
        if (!encoder) {
            requestDeopt(0x4101, "TextEncoder is unavailable for a legacy string mutation");
            return null;
        }
        const text = String(value);
        const offset = (sequence % ringCapacity) * bytesPerCommand;
        const target = utf8U8.subarray(offset, offset + bytesPerCommand);
        const result = encoder.encodeInto(text, target);
        if (result.read !== text.length) {
            requestDeopt(0x4102, "A text mutation exceeded the reserved UTF-8 scratch slot");
            return null;
        }
        return { offset, length: result.written };
    }

    function scheduleFlush() {
        if (flushQueued) return;
        flushQueued = true;
        queueMicrotask(() => {
            flushQueued = false;
            if ((writeHead >>> 0) !== (flushedHead >>> 0)) {
                flushBatch();
            }
        });
    }

    function writeCommand(opcode, flags, target, arg0, arg1) {
        const sequence = writeHead >>> 0;
        const pending = (sequence - (flushedHead >>> 0)) >>> 0;
        if (pending >= ringCapacity) {
            requestDeopt(0x1001, "The JavaScript mutation producer reached the end of the shared ring");
            return false;
        }
        const slot = (sequence % ringCapacity) * 4;
        mutationsU32[slot] = ((opcode & 0xffff) | ((flags & 0xffff) << 16)) >>> 0;
        mutationsU32[slot + 1] = target >>> 0;
        mutationsU32[slot + 2] = arg0 >>> 0;
        mutationsU32[slot + 3] = arg1 >>> 0;
        writeHead = (sequence + 1) >>> 0;

        if ((flags & MUTATION_LAYOUT) !== 0 || opcode === OP.SET_CLASS_STATE ||
            opcode === OP.SET_WIDTH || opcode === OP.SET_HEIGHT || opcode === OP.SET_GAP ||
            opcode === OP.SET_VISIBILITY || opcode === OP.SET_TEXT || opcode === OP.SET_INPUT_VALUE) {
            flagsU32[0] = 1;
        }
        if ((flags & MUTATION_COMPOSITOR) !== 0 || opcode === OP.SET_OPACITY || opcode === OP.SET_TRANSFORM) {
            flagsU32[1] = 1;
        }
        scheduleFlush();
        return true;
    }

    function writeStringCommand(opcode, mutationFlags, nodeIndex, value) {
        const sequence = writeHead >>> 0;
        const encoded = writeUtf8(value, sequence);
        if (!encoded) return false;
        return writeCommand(opcode, mutationFlags, nodeIndex, encoded.offset, encoded.length);
    }

    function flushBatch() {
        const head = writeHead >>> 0;
        // A compositor_dirty bit may remain set after the native renderer
        // consumed the previous batch. It is not a new JS command batch and
        // must not cause a second FFI call from an already queued microtask.
        if (head === (flushedHead >>> 0) && flagsU32[0] === 0) {
            return 0;
        }
        if (typeof global.__uiai_sync_flush_fast !== "function") {
            requestDeopt(0x4103, "The native UIAI synchronous flush function is unavailable");
            return 3;
        }
        const result = global.__uiai_sync_flush_fast(head | 0);
        flushCalls++;
        flushedHead = head;
        if (flagsU32[2] !== 0 || result === 3) {
            emit("deopt", Object.freeze({ reasonCode: flagsU32[3] >>> 0 }));
        }
        for (const index of pendingSignalChanges) {
            const listeners = signalSubscribers.get(index);
            if (!listeners) continue;
            const value = signalsF32[index];
            for (const listener of Array.from(listeners)) {
                try {
                    listener(value);
                } catch (error) {
                    global.reportError?.(error);
                }
            }
        }
        pendingSignalChanges.clear();
        emit("flush", Object.freeze({ writeHead: head, result }));
        return result;
    }

    function ensureLayoutCurrent() {
        if (flagsU32[0] !== 0) {
            // A synchronous geometry read flushes the entire pending batch. The
            // already queued microtask observes the same write head and is a no-op.
            flushQueued = false;
            flushBatch();
        }
    }

    const signals = Object.freeze({
        get(index) {
            const value = signalsF32[index >>> 0];
            if (value === undefined) throw new RangeError("Unknown UIAI signal index");
            return value;
        },
        set(index, value, options) {
            index >>>= 0;
            value = Number(value);
            if (!Number.isFinite(value) || index >= signalsF32.length) {
                throw new RangeError("Invalid UIAI signal write");
            }
            signalsF32[index] = value;
            pendingSignalChanges.add(index);
            const layout = !options || options.layout !== false;
            const flags = layout ? MUTATION_LAYOUT : MUTATION_COMPOSITOR;
            return writeCommand(OP.SET_SIGNAL, flags, index, f32Bits(value), 0);
        },
        subscribe(index, callback) {
            index >>>= 0;
            if (typeof callback !== "function") throw new TypeError("Signal subscriber must be a function");
            let listeners = signalSubscribers.get(index);
            if (!listeners) signalSubscribers.set(index, listeners = new Set());
            listeners.add(callback);
            return () => listeners.delete(callback);
        }
    });

    const layout = Object.freeze({
        getBox(index) {
            index >>>= 0;
            ensureLayoutCurrent();
            const offset = index * 4;
            if (offset + 3 >= layoutF32.length) throw new RangeError("Unknown UIAI layout node");
            if (flagsU32[0] === 0) cleanGeometryReads++;
            const x = layoutF32[offset];
            const y = layoutF32[offset + 1];
            const width = layoutF32[offset + 2];
            const height = layoutF32[offset + 3];
            return Object.freeze({
                x, y, width, height,
                top: y,
                right: x + width,
                bottom: y + height,
                left: x
            });
        }
    });

    function classSignal(nodeIndex, className) {
        const value = mem.classBindings[String(nodeIndex) + "." + className];
        return value === undefined ? -1 : value >>> 0;
    }

    const api = Object.freeze({
        signals,
        layout,
        on(type, callback) {
            if (typeof callback !== "function") throw new TypeError("UIAI event listener must be a function");
            let listeners = eventListeners.get(type);
            if (!listeners) eventListeners.set(type, listeners = new Set());
            listeners.add(callback);
            return () => listeners.delete(callback);
        },
        flush() {
            flushQueued = false;
            return flushBatch();
        },
        _queueClassState(nodeIndex, className, enabled) {
            const signalIndex = classSignal(nodeIndex, className);
            if (signalIndex < 0) return false;
            return writeCommand(OP.SET_CLASS_STATE, MUTATION_LAYOUT, nodeIndex, signalIndex, enabled ? 1 : 0);
        },
        _setWidth(nodeIndex, value) {
            return writeCommand(OP.SET_WIDTH, MUTATION_LAYOUT, nodeIndex, f32Bits(value), 0);
        },
        _setHeight(nodeIndex, value) {
            return writeCommand(OP.SET_HEIGHT, MUTATION_LAYOUT, nodeIndex, f32Bits(value), 0);
        },
        _setGap(nodeIndex, value) {
            return writeCommand(OP.SET_GAP, MUTATION_LAYOUT, nodeIndex, f32Bits(value), 0);
        },
        _setOpacity(nodeIndex, value) {
            return writeCommand(OP.SET_OPACITY, MUTATION_COMPOSITOR, nodeIndex, f32Bits(value), 0);
        },
        _setTransform(nodeIndex, value) {
            return writeStringCommand(OP.SET_TRANSFORM, MUTATION_COMPOSITOR, nodeIndex, value);
        },
        _setVisibility(nodeIndex, visible) {
            return writeCommand(OP.SET_VISIBILITY, MUTATION_LAYOUT, nodeIndex, visible ? 1 : 0, 0);
        },
        _setText(nodeIndex, value) {
            return writeStringCommand(OP.SET_TEXT, MUTATION_LAYOUT, nodeIndex, value);
        },
        _setInputValue(nodeIndex, value) {
            return writeStringCommand(OP.SET_INPUT_VALUE, MUTATION_LAYOUT, nodeIndex, value);
        },
        _dispatch(type, event) {
            emit(type, event);
        },
        _stats() {
            return Object.freeze({
                flushCalls,
                cleanGeometryReads,
                writeHead: writeHead >>> 0,
                flushedHead: flushedHead >>> 0
            });
        }
    });

    Object.defineProperty(global, "uiai", {
        value: api,
        configurable: false,
        enumerable: false,
        writable: false
    });
    global.__uiai_runtime_ready = true;
})(globalThis);
