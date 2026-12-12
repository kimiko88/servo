/* Minimal legacy DOM facade for documents already lowered to UIAI. */
(function installLegacyDomShim(global) {
    "use strict";

    const mem = global.__uiai_mem;
    const uiai = global.uiai;
    if (!mem || !uiai || !global.__uiai_runtime_ready) {
        throw new Error("legacy_dom_shim.js must be loaded after uiai_runtime.js");
    }

    const REASON = Object.freeze({
        ATTACH_SHADOW: 0x4201,
        DOCUMENT_WRITE: 0x4202,
        MUTATION_OBSERVER: 0x4203,
        COMPUTED_STYLE: 0x4204,
        INNER_HTML_SCRIPT: 0x4205,
        UNSUPPORTED_SELECTOR: 0x4206,
        TEXT_CONTENT_REPLACEMENT: 0x4207
    });

    function deopt(reason, detail) {
        mem.flagsU32[2] = 1;
        mem.flagsU32[3] = reason >>> 0;
        uiai._dispatch("deopt", Object.freeze({ reasonCode: reason >>> 0, detail: String(detail || "") }));
    }

    const instances = new Map();

    function makeStyle(element) {
        const values = Object.create(null);
        return new Proxy(values, {
            get(_target, property) {
                if (property === "opacity" || property === "transform" || property === "display") {
                    return element._style[property] || "";
                }
                if (property === "setProperty") {
                    return (name, value) => { styleSet(element, name, value); };
                }
                if (property === "getPropertyValue") {
                    return name => element._style[name] || "";
                }
                if (typeof property === "string" && property.startsWith("--")) {
                    deopt(REASON.COMPUTED_STYLE, "Custom CSS properties are not exposed by the legacy shim");
                    return "";
                }
                return undefined;
            },
            set(_target, property, value) {
                styleSet(element, String(property), value);
                return true;
            }
        });
    }

    function styleSet(element, property, value) {
        value = String(value);
        switch (property) {
            case "opacity": {
                const opacity = Number(value);
                if (!Number.isFinite(opacity) || opacity < 0 || opacity > 1) {
                    deopt(REASON.COMPUTED_STYLE, "Unsupported opacity value");
                    return;
                }
                element._style.opacity = value;
                uiai._setOpacity(element._nodeIndex, opacity);
                return;
            }
            case "transform":
                element._style.transform = value;
                uiai._setTransform(element._nodeIndex, value);
                return;
            case "display":
                element._style.display = value;
                uiai._setVisibility(element._nodeIndex, value !== "none");
                return;
            default:
                deopt(REASON.COMPUTED_STYLE, "Unsupported style property: " + property);
        }
    }

    class LegacyElement {
        constructor(nodeIndex, lookupKey) {
            const info = mem.nodeInfo[String(nodeIndex)] || {};
            this._nodeIndex = nodeIndex >>> 0;
            this.tagName = String(info.tag || "div").toUpperCase();
            this.id = lookupKey && lookupKey.kind === "id" ? lookupKey.value : "";
            this.name = lookupKey && lookupKey.kind === "name" ? lookupKey.value : "";
            this._text = String(info.textContent || "");
            this._value = String(info.value || "");
            this._childCount = Number(info.childCount || 0);
            this._style = Object.create(null);
            this._style.opacity = String(info.opacity || "");
            this._style.transform = String(info.transform || "");
            this._style.display = String(info.display || "");
            this._listeners = new Map();
            this._classes = new Set(String(info.className || "").split(/\s+/).filter(Boolean));
            this.style = makeStyle(this);
            this.classList = Object.freeze({
                add: (...names) => names.forEach(name => this._setClass(String(name), true)),
                remove: (...names) => names.forEach(name => this._setClass(String(name), false)),
                contains: name => this._classes.has(String(name)),
                toggle: (name, force) => {
                    name = String(name);
                    const enabled = force === undefined ? !this._classes.has(name) : !!force;
                    this._setClass(name, enabled);
                    return enabled;
                },
                get value() { return Array.from(element._classes).join(" "); }
            });
        }

        _setClass(name, enabled) {
            if (!name || /\s/.test(name)) return;
            if (enabled) this._classes.add(name);
            else this._classes.delete(name);
            if (!uiai._queueClassState(this._nodeIndex, name, enabled)) {
                deopt(REASON.MUTATION_OBSERVER, "Class state was not precompiled: " + name);
            }
        }

        get className() {
            return Array.from(this._classes).join(" ");
        }

        set className(value) {
            const next = new Set(String(value).split(/\s+/).filter(Boolean));
            for (const name of this._classes) {
                if (!next.has(name)) this._setClass(name, false);
            }
            for (const name of next) {
                if (!this._classes.has(name)) this._setClass(name, true);
            }
        }

        get textContent() {
            return this._text;
        }

        set textContent(value) {
            // Setting textContent on an element with descendants replaces its
            // entire child list. That mutation cannot be faithfully represented
            // as a leaf text patch, so force the native DOM pipeline.
            if (this._childCount !== 0) {
                deopt(REASON.TEXT_CONTENT_REPLACEMENT, "textContent replacement would remove legacy child nodes");
                return;
            }
            this._text = String(value);
            uiai._setText(this._nodeIndex, this._text);
        }

        get innerHTML() {
            return this._text;
        }

        set innerHTML(value) {
            value = String(value);
            if (/<\s*script\b/i.test(value)) {
                deopt(REASON.INNER_HTML_SCRIPT, "innerHTML containing a script requires the native DOM parser and script execution path");
                return;
            }
            // Static child-tree mutation is outside this facade. Text-only HTML
            // remains an explicit text update; markup requests deopt transparently.
            if (/<\s*[a-z][^>]*>/i.test(value)) {
                deopt(REASON.MUTATION_OBSERVER, "innerHTML child tree mutation requires the native DOM tree");
                return;
            }
            this.textContent = value;
        }

        get value() {
            return this._value;
        }

        set value(value) {
            this._value = String(value);
            uiai._setInputValue(this._nodeIndex, this._value);
        }

        getBoundingClientRect() {
            // Clean geometry reads remain in JS over the shared Float32Array.
            return uiai.layout.getBox(this._nodeIndex);
        }

        addEventListener(type, callback, options) {
            if (typeof callback !== "function" && !(callback && typeof callback.handleEvent === "function")) return;
            const key = String(type);
            let listeners = this._listeners.get(key);
            if (!listeners) this._listeners.set(key, listeners = new Set());
            listeners.add(callback);
            if (options && options.once) {
                const wrapped = event => {
                    listeners.delete(callback);
                    invoke(callback, event);
                };
                listeners.add(wrapped);
            }
        }

        removeEventListener(type, callback) {
            this._listeners.get(String(type))?.delete(callback);
        }

        dispatchEvent(event) {
            if (!event || !event.type) throw new TypeError("dispatchEvent expects an Event-like object");
            const listeners = this._listeners.get(String(event.type));
            if (listeners) {
                for (const callback of Array.from(listeners)) invoke(callback, event);
            }
            uiai._dispatch(String(event.type), Object.freeze({
                target: this,
                nodeIndex: this._nodeIndex,
                originalEvent: event
            }));
            return !event.defaultPrevented;
        }

        click() {
            return this.dispatchEvent({ type: "click", target: this, defaultPrevented: false });
        }

        submit() {
            return this.dispatchEvent({ type: "submit", target: this, defaultPrevented: false });
        }

        attachShadow() {
            deopt(REASON.ATTACH_SHADOW, "attachShadow requires native ShadowRoot and style scoping");
            return null;
        }

        getAttribute(name) {
            name = String(name);
            if (name === "id") return this.id || null;
            if (name === "name") return this.name || null;
            if (name === "class") return this.className;
            if (name === "value") return this.value;
            return null;
        }

        setAttribute(name, value) {
            name = String(name);
            if (name === "class") this.className = value;
            else if (name === "value") this.value = value;
            else deopt(REASON.MUTATION_OBSERVER, "setAttribute is outside the static legacy shim: " + name);
        }
    }

    function invoke(callback, event) {
        if (typeof callback === "function") callback.call(event.target || null, event);
        else if (callback && typeof callback.handleEvent === "function") callback.handleEvent(event);
    }

    function getElement(nodeIndex, lookupKey) {
        nodeIndex = Number(nodeIndex);
        if (!Number.isInteger(nodeIndex) || nodeIndex < 0) return null;
        let element = instances.get(nodeIndex);
        if (!element) {
            element = new LegacyElement(nodeIndex, lookupKey);
            instances.set(nodeIndex, element);
        } else if (lookupKey && lookupKey.kind === "id" && !element.id) {
            element.id = lookupKey.value;
        } else if (lookupKey && lookupKey.kind === "name" && !element.name) {
            element.name = lookupKey.value;
        }
        return element;
    }

    function findSimpleSelector(selector) {
        selector = String(selector).trim();
        if (selector.startsWith("#")) {
            const id = selector.slice(1);
            const index = mem.legacyById[id];
            return index === undefined ? null : getElement(index, { kind: "id", value: id });
        }
        let match = selector.match(/^\[\s*name\s*=\s*["']?([^"'\]]+)["']?\s*\]$/i);
        if (match) {
            const name = match[1].trim();
            const index = mem.legacyByName[name];
            return index === undefined ? null : getElement(index, { kind: "name", value: name });
        }
        match = selector.match(/^\[\s*data-uiai-ref\s*=\s*["']?([^"'\]]+)["']?\s*\]$/i);
        if (match) {
            const ref = match[1].trim();
            const index = mem.legacyByRef[ref];
            return index === undefined ? null : getElement(index, { kind: "ref", value: ref });
        }
        deopt(REASON.UNSUPPORTED_SELECTOR, "Only #id, [name=...] and [data-uiai-ref=...] are supported by this converted-document shim");
        return null;
    }

    function installDocumentMethods(document) {
        const originalAdd = document.addEventListener?.bind(document);
        document.getElementById = id => {
            id = String(id);
            const index = mem.legacyById[id];
            return index === undefined ? null : getElement(index, { kind: "id", value: id });
        };
        document.querySelector = selector => findSimpleSelector(selector);
        document.addEventListener = (type, callback, options) => {
            uiai.on(String(type), callback);
            if (originalAdd && type === "DOMContentLoaded") {
                originalAdd(type, callback, options);
            }
        };
        document.write = function () {
            deopt(REASON.DOCUMENT_WRITE, "document.write changes the parser insertion point and requires the native HTML parser");
        };
    }

    function installDeoptTraps() {
        const ElementPrototype = global.Element && global.Element.prototype;
        if (ElementPrototype && typeof ElementPrototype.attachShadow === "function") {
            const nativeAttachShadow = ElementPrototype.attachShadow;
            ElementPrototype.attachShadow = function (...args) {
                deopt(REASON.ATTACH_SHADOW, "attachShadow requires native shadow tree construction");
                return nativeAttachShadow.apply(this, args);
            };
        }

        const NativeMutationObserver = global.MutationObserver;
        if (typeof NativeMutationObserver === "function") {
            global.MutationObserver = class UiAiMutationObserver {
                constructor(callback) {
                    this._native = new NativeMutationObserver(callback);
                }
                observe(target, options) {
                    if (options && (options.subtree || options.childList)) {
                        deopt(REASON.MUTATION_OBSERVER, "MutationObserver subtree/childList observation requires the native DOM mutation pipeline");
                    }
                    return this._native.observe(target, options);
                }
                disconnect() {
                    return this._native.disconnect();
                }
                takeRecords() {
                    return this._native.takeRecords();
                }
            };
        }

        const nativeGetComputedStyle = typeof global.getComputedStyle === "function"
            ? global.getComputedStyle.bind(global)
            : null;
        if (nativeGetComputedStyle) {
            global.getComputedStyle = function (element, pseudo) {
                if (element instanceof LegacyElement) {
                    const supported = new Set(["opacity", "transform", "display", "width", "height", "visibility"]);
                    return new Proxy(Object.create(null), {
                        get(_target, property) {
                            const name = String(property);
                            if (!supported.has(name)) {
                                deopt(REASON.COMPUTED_STYLE, "Unsupported computed style property: " + name);
                                return "";
                            }
                            if (name === "opacity" || name === "transform" || name === "display") {
                                return element.style[name] || "";
                            }
                            const box = element.getBoundingClientRect();
                            return name === "width" ? box.width + "px" : name === "height" ? box.height + "px" : "visible";
                        }
                    });
                }
                return nativeGetComputedStyle(element, pseudo);
            };
        }
    }

    function installLegacyDomShim(document) {
        installDocumentMethods(document);
        installDeoptTraps();
        Object.defineProperty(global, "__uiai_legacy", {
            value: Object.freeze({
                getElementByIndex: getElement,
                findSimpleSelector,
                LegacyElement,
                deopt
            }),
            configurable: false
        });
        return global.__uiai_legacy;
    }

    const api = installLegacyDomShim(global.document);
    Object.defineProperty(global, "__uiai_legacy_ready", {
        value: true,
        configurable: false
    });
    return api;
})(globalThis);
