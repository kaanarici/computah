const { computer } = (function (__tools) {
  "use strict";
  const BLOCKED = new Set([
    "__proto__",
    "constructor",
    "prototype",
    "__defineGetter__",
    "__defineSetter__",
    "__lookupGetter__",
    "__lookupSetter__",
  ]);
  const hasOwn = Object.prototype.hasOwnProperty;

  function denyBlocked(label, prop) {
    if (typeof prop === "string" && BLOCKED.has(prop)) {
      throw new TypeError("Blocked access to " + label + "." + prop + " on code mode helper.");
    }
  }

  function readonlyTrap(label) {
    return () => {
      throw new TypeError(label + " is a frozen read-only code mode helper.");
    };
  }

  function freezeFn(fn, label) {
    Object.setPrototypeOf(fn, null);
    Object.freeze(fn);
    return new Proxy(fn, {
      get(target, prop) {
        denyBlocked(label, prop);
        if (prop === "then" || prop === "toJSON" || typeof prop === "symbol") return undefined;
        if (typeof prop === "string" && hasOwn.call(target, prop)) return target[prop];
        return undefined;
      },
      set: readonlyTrap(label),
      defineProperty: readonlyTrap(label),
      deleteProperty: readonlyTrap(label),
      setPrototypeOf: readonlyTrap(label),
      getPrototypeOf() {
        return null;
      },
      isExtensible() {
        return false;
      },
      preventExtensions() {
        return true;
      },
    });
  }

  function freezeNamespace(entries, label) {
    const backing = Object.create(null);
    const names = Object.keys(entries);
    for (let i = 0; i < names.length; i++) {
      const key = names[i];
      const val = entries[key];
      backing[key] = typeof val === "function" ? freezeFn(val, label + "." + key) : val;
    }
    Object.freeze(backing);
    return new Proxy(backing, {
      get(target, prop) {
        denyBlocked(label, prop);
        if (prop === "then" || prop === "toJSON" || typeof prop === "symbol") return undefined;
        if (typeof prop === "string" && hasOwn.call(target, prop)) return target[prop];
        throw new TypeError(label + "." + String(prop) + " does not exist. Available: " + names.join(", ") + ".");
      },
      has(target, prop) {
        return typeof prop === "string" && !BLOCKED.has(prop) && hasOwn.call(target, prop);
      },
      ownKeys(target) {
        return Object.keys(target);
      },
      getOwnPropertyDescriptor(target, prop) {
        if (typeof prop !== "string" || BLOCKED.has(prop) || !hasOwn.call(target, prop)) return undefined;
        return { value: target[prop], writable: false, enumerable: true, configurable: false };
      },
      set: readonlyTrap(label),
      defineProperty: readonlyTrap(label),
      deleteProperty: readonlyTrap(label),
      setPrototypeOf: readonlyTrap(label),
      getPrototypeOf() {
        return null;
      },
      isExtensible() {
        return false;
      },
      preventExtensions() {
        return true;
      },
    });
  }

  // Host tool errors cross the bridge as a message only; the host prefixes a JSON header line that is
  // turned back into `err.code` / `err.refusal` so scripts can `catch (e) { e.code }`.
  const CODED_ERROR_PREFIX = "computah-error ";
  function rethrowCoded(err) {
    const message = err && typeof err.message === "string" ? err.message : undefined;
    if (message === undefined || message.indexOf(CODED_ERROR_PREFIX) !== 0) throw err;
    const newline = message.indexOf("\n");
    let tags;
    try {
      tags = JSON.parse(message.slice(CODED_ERROR_PREFIX.length, newline === -1 ? undefined : newline));
    } catch {
      throw err;
    }
    const coded = new Error(newline === -1 ? "" : message.slice(newline + 1));
    if (tags && typeof tags.code === "string") coded.code = tags.code;
    if (tags && typeof tags.refusal === "string") coded.refusal = tags.refusal;
    throw coded;
  }

  const __computerStructured =
    typeof globalThis.__computerStructured === "function"
      ? (args) => Promise.resolve(globalThis.__computerStructured(args)).catch(rethrowCoded)
      : undefined;

  function callTool(name, args) {
    if (!(name in __tools)) {
      throw new TypeError("Tool \"" + name + "\" is not available in this session.");
    }
    return Promise.resolve(__tools[name](args === undefined ? {} : args)).catch(rethrowCoded);
  }

  function mergeOpts(base, extra) {
    return Object.assign({}, extra && typeof extra === "object" ? extra : null, base);
  }

  function parseNodes(text) {
    if (typeof text !== "string" || !text) return [];
    const out = [];
    const lines = text.split("\n");
    const lineRe = /^(\s*)(?:[-+~]\s*)?\[(@[0-9a-f]+:e\d+)\]\s+([^\s]+)\s+(?:\u201c([^\u201d]*)\u201d|"([^"]*)")(.*)$/;
    for (let i = 0; i < lines.length; i++) {
      const m = lineRe.exec(lines[i]);
      if (!m) continue;
      const indent = m[1] ? Math.floor(m[1].length / 2) : 0;
      const ref = m[2];
      const role = m[3];
      const label = m[4] !== undefined ? m[4] : (m[5] !== undefined ? m[5] : "");
      let rest = m[6] || "";
      let value;
      let secure = false;
      let flags;
      let shortcut;
      const scMatch = /\s+\[([^\]]+)\]\s*$/.exec(rest);
      if (scMatch) {
        shortcut = scMatch[1];
        rest = rest.slice(0, scMatch.index);
      }
      if (/\s+\(secret, hidden\)\s*$/.test(rest)) {
        secure = true;
        value = "[redacted]";
        rest = rest.replace(/\s+\(secret, hidden\)\s*$/, "");
      } else {
        const flagMatch = /\s+\(([^)]+)\)\s*$/.exec(rest);
        if (flagMatch) {
          flags = flagMatch[1].split(",").map((s) => s.trim()).filter(Boolean);
          rest = rest.slice(0, flagMatch.index);
        }
      }
      const valMatch = /^\s*=\s*("(?:[^"\\]|\\.)*")\s*$/.exec(rest);
      if (valMatch) {
        try {
          value = JSON.parse(valMatch[1]);
        } catch {
          value = valMatch[1].slice(1, -1);
        }
      }
      const node = { ref, role, label, depth: indent };
      if (value !== undefined) node.value = value;
      if (secure) node.secure = true;
      if (flags && flags.length > 0) node.flags = flags;
      if (shortcut) node.shortcut = shortcut;
      out.push(node);
    }
    return out;
  }

  function matchesField(actual, expected) {
    if (expected === undefined) return true;
    const str = actual === undefined || actual === null ? "" : String(actual);
    if (expected instanceof RegExp) return expected.test(str);
    return str.toLowerCase().includes(String(expected).toLowerCase());
  }

  function matchNode(node, matcher) {
    if (matcher === undefined || matcher === null) return true;
    if (typeof matcher === "function") return Boolean(matcher(node));
    if (matcher instanceof RegExp) {
      return (
        matcher.test(node.label || "") ||
        matcher.test(node.value || "") ||
        matcher.test(node.role || "") ||
        matcher.test(node.ref || "")
      );
    }
    if (typeof matcher === "string") {
      const needle = matcher.toLowerCase();
      return (
        String(node.label || "").toLowerCase().includes(needle) ||
        String(node.value || "").toLowerCase().includes(needle) ||
        String(node.role || "").toLowerCase().includes(needle) ||
        String(node.ref || "").toLowerCase().includes(needle)
      );
    }
    if (typeof matcher === "object") {
      if (matcher.role !== undefined && !matchesField(node.role, matcher.role)) return false;
      if (matcher.label !== undefined && !matchesField(node.label, matcher.label)) return false;
      if (matcher.title !== undefined && !matchesField(node.label, matcher.title) && !matchesField(node.value, matcher.title)) return false;
      if (matcher.name !== undefined && !matchesField(node.label, matcher.name) && !matchesField(node.value, matcher.name)) return false;
      if (matcher.value !== undefined && !matchesField(node.value, matcher.value)) return false;
      if (matcher.ref !== undefined && !matchesField(node.ref, matcher.ref)) return false;
      if (matcher.text !== undefined) {
        if (!matchesField(node.label, matcher.text) && !matchesField(node.value, matcher.text)) return false;
      }
      if (matcher.query !== undefined && !matchNode(node, matcher.query)) {
        return false;
      }
      if (matcher.flag !== undefined) {
        const flags = Array.isArray(node.flags) ? node.flags : [];
        if (!flags.includes(matcher.flag)) return false;
      }
      if (matcher.verb !== undefined) {
        const verbs = Array.isArray(node.verbs) ? node.verbs : [];
        if (!verbs.includes(matcher.verb)) return false;
      }
      return true;
    }
    return false;
  }

  function buildReadArgs(appId, surfaceOrOpts, extraOpts) {
    if (typeof surfaceOrOpts === "string") {
      const base =
        extraOpts && typeof extraOpts === "object" && extraOpts.disableDiffing !== undefined
          ? { action: "read", app: appId, surface: surfaceOrOpts }
          : { action: "read", app: appId, surface: surfaceOrOpts, disableDiffing: true };
      return mergeOpts(base, extraOpts);
    }
    const merged = mergeOpts(surfaceOrOpts, extraOpts);
    const base =
      merged.disableDiffing !== undefined
        ? { action: "read", app: appId }
        : { action: "read", app: appId, disableDiffing: true };
    return mergeOpts(base, merged);
  }

  async function readStructured(args) {
    let result;
    if (typeof __computerStructured === "function") {
      const out = await __computerStructured(args);
      const text = out && typeof out.text === "string" ? out.text : "";
      const details = out && out.details && typeof out.details === "object" ? out.details : null;
      result = details
        ? Object.assign({ text }, details, { nodes: Array.isArray(details.nodes) ? details.nodes : parseNodes(text) })
        : { text, nodes: parseNodes(text) };
    } else {
      const raw = await callTool("computer", args);
      const text = typeof raw === "string" ? raw : String(raw);
      result = { text, nodes: parseNodes(text) };
    }
    if (result && typeof result === "object" && Array.isArray(result.nodes)) {
      for (const n of result.nodes) {
        if (n && typeof n === "object" && typeof n.label === "string") {
          if (!Object.prototype.hasOwnProperty.call(n, "name")) {
            Object.defineProperty(n, "name", {
              get() {
                return this.label;
              },
              enumerable: false,
              configurable: true,
            });
          }
          if (!Object.prototype.hasOwnProperty.call(n, "title")) {
            Object.defineProperty(n, "title", {
              get() {
                return this.label;
              },
              enumerable: false,
              configurable: true,
            });
          }
        }
      }
      Object.defineProperty(result, Symbol.iterator, {
        value() {
          return this.nodes[Symbol.iterator]();
        },
        enumerable: false,
        configurable: true,
      });
    }
    return result;
  }

  function isBareRef(value) {
    return typeof value === "string" && /^e\d+$/.test(value);
  }

  function isComputerRef(value) {
    return typeof value === "string" && /^(?:@[A-Za-z0-9_-]+:)?e\d+$/.test(value);
  }

  function isPassiveRole(role) {
    const r = String(role || "").toLowerCase();
    return (
      r === "axstatictext" ||
      r === "static_text" ||
      r === "statictext" ||
      r === "label" ||
      r === "text" ||
      r === "axgroup" ||
      r === "group" ||
      r === "axgeneric" ||
      r === "panel" ||
      r === "filler" ||
      r === "axheading" ||
      r === "heading"
    );
  }

  function matchPriority(node, matcher) {
    const hasVerbs = Array.isArray(node.verbs) && node.verbs.length > 0;
    const interactive = hasVerbs && !isPassiveRole(node.role);
    let labelMatched = false;
    if (typeof matcher === "string" || matcher instanceof RegExp) {
      labelMatched = matchesField(node.label, matcher);
    } else if (matcher && typeof matcher === "object") {
      const target = matcher.name ?? matcher.title ?? matcher.label ?? matcher.text ?? matcher.query;
      labelMatched = target !== undefined ? matchesField(node.label, target) : true;
    }
    if (interactive && labelMatched) return 0;
    if (interactive) return 1;
    if (labelMatched) return 2;
    return 3;
  }

  function rankFoundNodes(nodes, matcher) {
    if (nodes.length <= 1) return nodes;
    return nodes
      .map((n, idx) => ({ n, idx, prio: matchPriority(n, matcher) }))
      .sort((a, b) => a.prio - b.prio || a.idx - b.idx)
      .map((x) => x.n);
  }

  function isOcrBoxObject(value) {
    return Boolean(
      value &&
        typeof value === "object" &&
        !Array.isArray(value) &&
        typeof value.cx === "number" &&
        typeof value.cy === "number" &&
        typeof value.text === "string" &&
        typeof value.ref !== "string",
    );
  }

  function isPointLike(value) {
    return Boolean(value && typeof value === "object" && typeof value.x === "number" && typeof value.y === "number");
  }

  function isNodeObject(value) {
    return Boolean(
      value &&
        typeof value === "object" &&
        !Array.isArray(value) &&
        typeof value.ref === "string" &&
        ("role" in value || "depth" in value || "verbs" in value),
    );
  }

  function unwrapNodeTarget(value, verb) {
    if (Array.isArray(value)) {
      if (value.length === 1) {
        if (isNodeObject(value[0])) return value[0].ref;
        if (isOcrBoxObject(value[0])) return { x: value[0].cx, y: value[0].cy };
      }
      throw new TypeError(
        verb + "() received an array of " + value.length + " items (for example from find()); pass match[0] or match[0].ref instead.",
      );
    }
    if (isOcrBoxObject(value)) return { x: value.cx, y: value.cy };
    return isNodeObject(value) ? value.ref : value;
  }

  function liftPointOpts(value) {
    if (!value || typeof value !== "object" || Array.isArray(value)) return value;
    if (isOcrBoxObject(value)) {
      return { point: { x: value.cx, y: value.cy } };
    }
    if (isPointLike(value) && value.point === undefined) {
      const { x, y, ...rest } = value;
      return Object.assign({ point: { x, y } }, rest);
    }
    return value;
  }

  let lastAppId = null;
  function rememberApp(appId) {
    if (typeof appId === "string" && appId.trim()) lastAppId = appId.trim();
  }

  function findMatchingNodesOrOcr(data, matcher) {
    const matchedNodes = rankFoundNodes(data.nodes.filter((n) => matchNode(n, matcher)), matcher);
    if (matchedNodes.length > 0) return matchedNodes;
    if (Array.isArray(data.ocr) && data.ocr.length > 0) {
      return data.ocr.filter((box) => matchNode(box, matcher));
    }
    return [];
  }

  function withRefApp(appId, ref, base) {
    return appId && isBareRef(ref) ? Object.assign({ app: appId }, base) : base;
  }

  function normalizeModifierName(mod) {
    if (typeof mod !== "string") return mod;
    const low = mod.trim().toLowerCase();
    if (low === "control" || low === "ctl") return "ctrl";
    if (low === "meta" || low === "command" || low === "super" || low === "gui" || low === "win") return "cmd";
    if (low === "option" || low === "opt") return "alt";
    if (low === "ctrl" || low === "alt" || low === "shift" || low === "cmd") return low;
    return mod;
  }

  function normalizeArgModifiers(args) {
    if (args && typeof args === "object" && Array.isArray(args.modifiers)) {
      return Object.assign({}, args, { modifiers: args.modifiers.map(normalizeModifierName) });
    }
    return args;
  }

  function buildPointThenActionPair(appId, pointTarget, followStep, extraOpts) {
    const point =
      pointTarget.point && typeof pointTarget.point === "object"
        ? { x: pointTarget.point.x, y: pointTarget.point.y }
        : { x: pointTarget.x, y: pointTarget.y };
    const windowId =
      typeof (extraOpts && extraOpts.windowId) === "number"
        ? extraOpts.windowId
        : typeof pointTarget.windowId === "number"
          ? pointTarget.windowId
          : undefined;
    const stepOpts = extraOpts && typeof extraOpts === "object" ? Object.assign({}, extraOpts) : {};
    delete stepOpts.windowId;
    delete stepOpts.app;
    const base = Object.assign({}, appId ? { app: appId } : {}, windowId !== undefined ? { windowId } : {});
    return {
      __pointClick: Object.assign({ action: "click", point }, base),
      __follow: Object.assign({}, followStep, base, stepOpts),
    };
  }

  async function callComputerAction(args) {
    if (args && typeof args === "object" && args.__pointClick && args.__follow) {
      await callTool("computer", args.__pointClick);
      return callTool("computer", args.__follow);
    }
    return callTool("computer", args);
  }

  function normalizePressObj(obj) {
    if (!obj || typeof obj !== "object") return obj;
    if (Array.isArray(obj.keys) && obj.key === undefined) {
      const copy = Object.assign({}, obj, { key: obj.keys.map(String).join("+") });
      delete copy.keys;
      return copy;
    }
    return obj;
  }

  function buildPressArgs(appId, refOrKeyOrOpts, keyOrOpts, maybeOpts, fourthOpts) {
    if (
      !appId &&
      typeof refOrKeyOrOpts === "string" &&
      !isComputerRef(refOrKeyOrOpts) &&
      typeof maybeOpts === "string"
    ) {
      return buildPressArgs(refOrKeyOrOpts, keyOrOpts, maybeOpts, fourthOpts);
    }
    refOrKeyOrOpts = unwrapNodeTarget(refOrKeyOrOpts, "press");
    const appBase = appId ? { action: "press", app: appId } : { action: "press" };
    if (refOrKeyOrOpts && typeof refOrKeyOrOpts === "object") {
      if (typeof keyOrOpts === "string" && refOrKeyOrOpts.key === undefined) {
        if (isPointLike(refOrKeyOrOpts) || isPointLike(refOrKeyOrOpts.point)) {
          return buildPointThenActionPair(
            appId,
            refOrKeyOrOpts,
            normalizeArgModifiers({ action: "press", key: keyOrOpts }),
            normalizeArgModifiers(maybeOpts),
          );
        }
        const merged = mergeOpts(
          Object.assign({}, appBase, { key: keyOrOpts }),
          Object.assign({}, refOrKeyOrOpts, maybeOpts && typeof maybeOpts === "object" ? maybeOpts : null),
        );
        if (typeof merged.ref === "string") {
          return normalizeArgModifiers(withRefApp(appId, merged.ref, merged));
        }
        return normalizeArgModifiers(merged);
      }
      return normalizeArgModifiers(mergeOpts(appBase, normalizePressObj(refOrKeyOrOpts), maybeOpts));
    }
    if (typeof refOrKeyOrOpts === "string") {
      if (keyOrOpts === undefined) {
        return Object.assign({}, appBase, { key: refOrKeyOrOpts });
      }
      if (typeof keyOrOpts === "string") {
        if (!appId && !isComputerRef(refOrKeyOrOpts)) {
          return normalizeArgModifiers(mergeOpts({ action: "press", app: refOrKeyOrOpts, key: keyOrOpts }, maybeOpts));
        }
        return normalizeArgModifiers(mergeOpts(withRefApp(appId, refOrKeyOrOpts, { action: "press", ref: refOrKeyOrOpts, key: keyOrOpts }), maybeOpts));
      }
      if (keyOrOpts && typeof keyOrOpts === "object") {
        return normalizeArgModifiers(mergeOpts(Object.assign({}, appBase, { key: refOrKeyOrOpts }), keyOrOpts));
      }
    }
    return normalizeArgModifiers(mergeOpts({ action: "press", ref: refOrKeyOrOpts, key: keyOrOpts }, maybeOpts));
  }

  function buildTextInputArgs(action, appId, refOrTextOrOpts, textOrOpts, maybeOpts, fourthOpts) {
    if (
      !appId &&
      typeof refOrTextOrOpts === "string" &&
      !isComputerRef(refOrTextOrOpts) &&
      typeof maybeOpts === "string"
    ) {
      return buildTextInputArgs(action, refOrTextOrOpts, textOrOpts, maybeOpts, fourthOpts);
    }
    refOrTextOrOpts = unwrapNodeTarget(refOrTextOrOpts, action);
    const appBase = appId ? { action, app: appId } : { action };
    if (refOrTextOrOpts === undefined || refOrTextOrOpts === null) {
      throw new TypeError(action + "() received undefined/null target (check that find() matched an element).");
    }
    if (refOrTextOrOpts && typeof refOrTextOrOpts === "object") {
      if (typeof textOrOpts === "string" && refOrTextOrOpts.text === undefined) {
        if (isPointLike(refOrTextOrOpts) || isPointLike(refOrTextOrOpts.point)) {
          return buildPointThenActionPair(appId, refOrTextOrOpts, { action, text: textOrOpts }, maybeOpts);
        }
        const merged = mergeOpts(
          Object.assign({}, appBase, { text: textOrOpts }),
          Object.assign({}, refOrTextOrOpts, maybeOpts && typeof maybeOpts === "object" ? maybeOpts : null),
        );
        if (typeof merged.ref === "string") {
          return withRefApp(appId, merged.ref, merged);
        }
        return merged;
      }
      return mergeOpts(appBase, refOrTextOrOpts);
    }
    if (typeof refOrTextOrOpts === "string") {
      if (appId) {
        if (typeof textOrOpts === "string") {
          return mergeOpts(withRefApp(appId, refOrTextOrOpts, { action, ref: refOrTextOrOpts, text: textOrOpts }), maybeOpts);
        }
        if (textOrOpts === undefined) {
          return Object.assign({}, appBase, { text: refOrTextOrOpts });
        }
        if (textOrOpts && typeof textOrOpts === "object") {
          return mergeOpts(Object.assign({}, appBase, { text: refOrTextOrOpts }), textOrOpts);
        }
      } else if (typeof textOrOpts === "string") {
        if (!isComputerRef(refOrTextOrOpts)) {
          return mergeOpts({ action, app: refOrTextOrOpts, text: textOrOpts }, maybeOpts);
        }
        return mergeOpts({ action, ref: refOrTextOrOpts, text: textOrOpts }, maybeOpts);
      } else if (textOrOpts && typeof textOrOpts === "object" && typeof textOrOpts.app === "string") {
        return mergeOpts({ action, text: refOrTextOrOpts }, textOrOpts);
      }
      return mergeOpts({ action, ref: refOrTextOrOpts, text: textOrOpts }, maybeOpts);
    }
    return mergeOpts(appBase, refOrTextOrOpts);
  }

  function buildCheckArgs(base, refOrOpts, checkedOrOpts, maybeOpts, appId, fourthOpts) {
    if (
      !appId &&
      typeof refOrOpts === "string" &&
      !isComputerRef(refOrOpts) &&
      checkedOrOpts !== undefined
    ) {
      return buildCheckArgs(base, checkedOrOpts, maybeOpts, fourthOpts, refOrOpts);
    }
    refOrOpts = unwrapNodeTarget(refOrOpts, "check");
    if (refOrOpts === undefined || refOrOpts === null) {
      throw new TypeError("check() received undefined/null target (check that find() matched an element).");
    }
    if (refOrOpts && typeof refOrOpts === "object") {
      const hasChecked = refOrOpts.checked !== undefined;
      return mergeOpts(hasChecked ? base : Object.assign({}, base, { checked: true }), refOrOpts);
    }
    const refBase = typeof refOrOpts === "string" ? withRefApp(appId, refOrOpts, base) : base;
    if (checkedOrOpts && typeof checkedOrOpts === "object") {
      const hasChecked = checkedOrOpts.checked !== undefined;
      return mergeOpts(
        hasChecked ? Object.assign({}, refBase, { ref: refOrOpts }) : Object.assign({}, refBase, { ref: refOrOpts, checked: true }),
        checkedOrOpts,
      );
    }
    return mergeOpts(Object.assign({}, refBase, { ref: refOrOpts, checked: checkedOrOpts !== false }), maybeOpts);
  }

  function pointerTarget(action, appId, refOrAppOrOpts) {
    if (typeof refOrAppOrOpts === "string") {
      return !appId && !isComputerRef(refOrAppOrOpts)
        ? { action, app: refOrAppOrOpts }
        : withRefApp(appId, refOrAppOrOpts, { action, ref: refOrAppOrOpts });
    }
    return appId ? { action, app: appId } : { action };
  }

  function buildPointerArgs(action, appId, refOrAppOrOpts, opts, maybeOpts) {
    if (
      !appId &&
      typeof refOrAppOrOpts === "string" &&
      !isComputerRef(refOrAppOrOpts) &&
      (typeof opts === "string" || isNodeObject(opts) || Array.isArray(opts) || isPointLike(opts))
    ) {
      return buildPointerArgs(action, refOrAppOrOpts, opts, maybeOpts);
    }
    refOrAppOrOpts = unwrapNodeTarget(refOrAppOrOpts, action);
    if (refOrAppOrOpts === undefined || refOrAppOrOpts === null) {
      throw new TypeError(action + "() received undefined/null target (check that find() matched an element).");
    }
    const base = pointerTarget(action, appId, refOrAppOrOpts);
    const extra =
      typeof refOrAppOrOpts === "string"
        ? liftPointOpts(opts)
        : mergeOpts(liftPointOpts(refOrAppOrOpts), opts);
    if (extra && typeof extra === "object" && typeof extra.ref === "string") {
      return normalizeArgModifiers(mergeOpts(withRefApp(appId, extra.ref, base), extra));
    }
    return normalizeArgModifiers(mergeOpts(base, extra));
  }

  function normalizeDragDest(dest) {
    dest = dest !== undefined ? unwrapNodeTarget(dest, "drag") : dest;
    if (dest === undefined || dest === null) return {};
    if (typeof dest === "string") return { toRef: dest };
    if (isPointLike(dest)) {
      const { x, y, ...rest } = dest;
      return Object.assign({ toPoint: { x, y } }, rest);
    }
    if (typeof dest === "object") {
      if (dest.toRef !== undefined || dest.toPoint !== undefined) return dest;
      if (dest.point && isPointLike(dest.point)) {
        const { point, ...rest } = dest;
        return Object.assign({ toPoint: { x: point.x, y: point.y } }, rest);
      }
      if (typeof dest.ref === "string") {
        const { ref, ...rest } = dest;
        return Object.assign({ toRef: ref }, rest);
      }
      if (dest.to !== undefined) {
        const { to, ...rest } = dest;
        return mergeOpts(normalizeDragDest(to), rest);
      }
    }
    return {};
  }

  function buildDragArgs(appId, from, toRefOrPoint, opts, maybeOpts) {
    if (
      !appId &&
      typeof from === "string" &&
      !isComputerRef(from) &&
      toRefOrPoint !== undefined &&
      (typeof toRefOrPoint === "string" ||
        isNodeObject(toRefOrPoint) ||
        Array.isArray(toRefOrPoint) ||
        isPointLike(toRefOrPoint) ||
        (typeof toRefOrPoint === "object" &&
          toRefOrPoint !== null &&
          ("from" in toRefOrPoint ||
            "fromPoint" in toRefOrPoint ||
            "fromRef" in toRefOrPoint ||
            "point" in toRefOrPoint ||
            "ref" in toRefOrPoint)))
    ) {
      return buildDragArgs(from, toRefOrPoint, opts, maybeOpts);
    }
    if (from && typeof from === "object" && !Array.isArray(from) && !isNodeObject(from)) {
      const hasFromAlias = "from" in from || "fromPoint" in from || "fromRef" in from;
      const hasToAlias = "to" in from;
      if (hasFromAlias || hasToAlias) {
        const { from: fromAlias, fromPoint, fromRef, to: toAlias, ...rest } = from;
        const src =
          fromAlias !== undefined
            ? fromAlias
            : fromRef !== undefined
              ? fromRef
              : fromPoint !== undefined
                ? fromPoint
                : rest;
        const dst = toAlias !== undefined ? toAlias : toRefOrPoint;
        const extraOpts =
          src === rest ? mergeOpts(opts, maybeOpts) : mergeOpts(rest, toAlias !== undefined ? toRefOrPoint : opts);
        return buildDragArgs(appId, src, dst, extraOpts);
      }
    }
    from = unwrapNodeTarget(from, "drag");
    toRefOrPoint = toRefOrPoint !== undefined ? unwrapNodeTarget(toRefOrPoint, "drag") : toRefOrPoint;
    if (from === undefined || from === null) {
      throw new TypeError("drag() received undefined/null source target (check that find() matched an element).");
    }
    const base = pointerTarget("drag", appId, from);
    const dest = normalizeDragDest(toRefOrPoint);
    if (isPointLike(from) && from.point === undefined) {
      const { x, y, ...fromRest } = from;
      return mergeOpts(Object.assign(base, { point: { x, y } }, fromRest, dest), opts);
    }
    if (!("ref" in base)) {
      const lifted = typeof from === "string" ? liftPointOpts(toRefOrPoint) : liftPointOpts(from);
      return mergeOpts(Object.assign(base, lifted, dest), opts);
    }
    return mergeOpts(Object.assign(base, dest), opts);
  }

  function buildScrollArgs(appId, refOrAppOrOpts, directionOrOpts, amountOrOpts, maybeOpts) {
    refOrAppOrOpts = unwrapNodeTarget(refOrAppOrOpts, "scroll");
    const directions = ['up', 'down', 'left', 'right'];
    if (
      appId &&
      directions.includes(refOrAppOrOpts) &&
      (directionOrOpts === undefined ||
        typeof directionOrOpts === 'number' ||
        (directionOrOpts !== null && typeof directionOrOpts === 'object'))
    ) {
      const base = { action: 'scroll', app: appId, direction: refOrAppOrOpts };
      if (typeof directionOrOpts === 'number') {
        base.amount = directionOrOpts;
        return mergeOpts(base, amountOrOpts);
      }
      return mergeOpts(base, directionOrOpts);
    }

    let base = pointerTarget('scroll', appId, refOrAppOrOpts);
    if (refOrAppOrOpts && typeof refOrAppOrOpts === 'object') {
      const { x, y, ...targetOpts } = refOrAppOrOpts;
      if (x !== undefined || y !== undefined) base.point = { x, y };
      base = mergeOpts(base, targetOpts);
      if (directionOrOpts === undefined) return base;
    } else if (typeof refOrAppOrOpts !== 'string') {
      return base;
    }

    if (directionOrOpts && typeof directionOrOpts === 'object') return mergeOpts(base, directionOrOpts);
    if (typeof directionOrOpts === 'string') {
      base.direction = directions.includes(directionOrOpts) ? directionOrOpts : 'down';
    }
    if (amountOrOpts && typeof amountOrOpts === 'object') return mergeOpts(base, amountOrOpts);
    if (typeof amountOrOpts === 'number') base.amount = amountOrOpts;
    return mergeOpts(base, maybeOpts);
  }

  function buildSimpleRefArgs(action, appId, refOrOpts, valueField, value, opts, fourthOpts) {
    if (!appId && typeof refOrOpts === "string" && !isComputerRef(refOrOpts)) {
      if (valueField && value !== undefined) {
        return buildSimpleRefArgs(action, refOrOpts, value, valueField, opts, fourthOpts);
      }
      if (!valueField && opts !== undefined) {
        return buildSimpleRefArgs(action, refOrOpts, opts, null, null, fourthOpts);
      }
    }
    refOrOpts = unwrapNodeTarget(refOrOpts, action);
    if (refOrOpts === undefined || refOrOpts === null) {
      throw new TypeError(action + "() received undefined/null target (check that find() matched an element).");
    }
    if (typeof refOrOpts === "string") {
      const base = { action, ref: refOrOpts };
      if (valueField) base[valueField] = value;
      return mergeOpts(withRefApp(appId, refOrOpts, base), opts);
    }
    const base = appId ? { action, app: appId } : { action };
    const merged = mergeOpts(base, refOrOpts);
    if (valueField && value !== undefined && merged[valueField] === undefined) {
      merged[valueField] = value;
    }
    return mergeOpts(merged, opts);
  }

  async function resolveSetFrameCall(appId, boundsOrApp, boundsOrOpts, maybeOpts) {
    const args = buildSetFrameArgs(appId, boundsOrApp, boundsOrOpts, maybeOpts);
    const rawBounds = args.bounds && typeof args.bounds === "object" ? args.bounds : null;
    const targetDisplayId = rawBounds && rawBounds.displayId !== undefined ? rawBounds.displayId : args.displayId;
    if (targetDisplayId !== undefined) {
      const list = await computer.listDisplays();
      const disp = list.find((d) => d && d.id === targetDisplayId);
      if (!disp || !disp.visibleBounds) {
        throw new Error("Display " + String(targetDisplayId) + " not found in listDisplays().");
      }
      const vb = disp.visibleBounds;
      const w = rawBounds && typeof rawBounds.width === "number" ? rawBounds.width : Math.min(1200, Math.round(vb.width * 0.8));
      const h = rawBounds && typeof rawBounds.height === "number" ? rawBounds.height : Math.min(800, Math.round(vb.height * 0.8));
      const rx = rawBounds && typeof rawBounds.x === "number" ? rawBounds.x : Math.max(0, Math.round((vb.width - w) / 2));
      const ry = rawBounds && typeof rawBounds.y === "number" ? rawBounds.y : Math.max(0, Math.round((vb.height - h) / 2));
      const next = Object.assign({}, args, {
        bounds: { x: Math.round(vb.x + rx), y: Math.round(vb.y + ry), width: Math.round(w), height: Math.round(h) },
      });
      delete next.displayId;
      return callTool("computer", next);
    }
    return callTool("computer", args);
  }

  function buildSetFrameArgs(appId, boundsOrApp, boundsOrOpts, maybeOpts) {
    if (!appId && typeof boundsOrApp === "string") {
      return mergeOpts({ action: "set_frame", app: boundsOrApp, bounds: boundsOrOpts }, maybeOpts);
    }
    const base = appId ? { action: "set_frame", app: appId } : { action: "set_frame" };
    if (boundsOrApp && typeof boundsOrApp === "object" && "width" in boundsOrApp && "height" in boundsOrApp) {
      return mergeOpts({ ...base, bounds: boundsOrApp }, boundsOrOpts);
    }
    return mergeOpts(base, boundsOrApp);
  }

  function buildSelectTextArgs(appId, refOrAppOrOpts, textOrOpts, opts, fourthOpts) {
    if (!appId && typeof refOrAppOrOpts === "string" && !isComputerRef(refOrAppOrOpts)) {
      return buildSelectTextArgs(refOrAppOrOpts, textOrOpts, opts, fourthOpts);
    }
    refOrAppOrOpts = unwrapNodeTarget(refOrAppOrOpts, "selectText");
    if (refOrAppOrOpts === undefined || refOrAppOrOpts === null) {
      throw new TypeError("selectText() received undefined/null target (check that find() matched an element).");
    }
    if (typeof refOrAppOrOpts === "string") {
      return mergeOpts(withRefApp(appId, refOrAppOrOpts, { action: "select_text", ref: refOrAppOrOpts, text: textOrOpts }), opts);
    }
    const base = appId ? { action: "select_text", app: appId } : { action: "select_text" };
    const merged = mergeOpts(base, refOrAppOrOpts);
    if (textOrOpts !== undefined && merged.text === undefined) {
      merged.text = textOrOpts;
    }
    return mergeOpts(merged, opts);
  }

  function buildReadTextArgs(appId, refOrAppOrOpts, optsOrRef, extraOpts) {
    if (!appId && typeof refOrAppOrOpts === "string" && !isComputerRef(refOrAppOrOpts)) {
      return buildReadTextArgs(refOrAppOrOpts, optsOrRef, extraOpts);
    }
    const target = unwrapNodeTarget(refOrAppOrOpts, "text");
    if (target === undefined || target === null) {
      throw new TypeError("text() received undefined/null target (check that find() matched an element).");
    }
    if (typeof target === "string") {
      return mergeOpts(withRefApp(appId, target, { action: "read_text", ref: target }), optsOrRef);
    }
    const base = appId ? { action: "read_text", app: appId } : { action: "read_text" };
    return mergeOpts(base, target);
  }

  async function textPage(args) {
    const { details } = await __computerStructured(args);
    return details;
  }

  async function readText(args) {
    const page = await textPage(args);
    if (page.truncated && args.length === undefined) {
      throw new RangeError('Text exceeds one page. Use textPage(ref, { from }) and advance by page.length while page.truncated is true.');
    }
    return page.text;
  }

  function extractFindQuery(matcher) {
    if (typeof matcher === "string") {
      const q = matcher.trim();
      return q.length > 0 ? q : null;
    }
    if (!matcher || typeof matcher !== "object" || matcher instanceof RegExp) return null;
    for (const key of ["query", "text", "label", "name", "title", "value"]) {
      const v = matcher[key];
      if (typeof v === "string" && v.trim().length > 0) return v.trim();
    }
    return null;
  }

  async function findForApp(appId, matcher, surfaceOrOpts, extraOpts) {
    const readOpts =
      surfaceOrOpts === undefined && extraOpts === undefined && matcher && typeof matcher === "object" && !(matcher instanceof RegExp)
        ? {
            ...(matcher.windowId !== undefined ? { windowId: matcher.windowId } : {}),
            ...(matcher.surface !== undefined ? { surface: matcher.surface } : {}),
          }
        : surfaceOrOpts;
    const readArgs = buildReadArgs(appId, readOpts, extraOpts);
    const data = await readStructured(readArgs);
    const hits = findMatchingNodesOrOcr(data, matcher);
    if (hits.length > 0 || readArgs.query !== undefined) return hits;
    const query = extractFindQuery(matcher);
    if (!query) return hits;
    try {
      const qData = await readStructured({ ...readArgs, query });
      return findMatchingNodesOrOcr(qData, matcher);
    } catch {
      return hits;
    }
  }

  function makeAppHandle(appId) {
    if (typeof appId !== "string" || appId.trim() === "") {
      throw new TypeError("computer.getApp(app) requires a non-empty bundle id or app name.");
    }
    rememberApp(appId);
    return freezeNamespace(
      {
        id: appId,
        open(opts) {
          return callTool("computer", mergeOpts({ action: "open", app: appId }, opts));
        },
        async listWindows(opts) {
          const res = await __computerStructured(mergeOpts({ action: "windows", app: appId }, opts));
          return Array.isArray(res && res.details && res.details.windows) ? res.details.windows : [];
        },
        read(surfaceOrOpts, extraOpts) {
          return callTool("computer", buildReadArgs(appId, surfaceOrOpts, extraOpts));
        },
        readNodes(surfaceOrOpts, extraOpts) {
          return readStructured(buildReadArgs(appId, surfaceOrOpts, extraOpts));
        },
        text(refOrOpts, opts) {
          return readText(buildReadTextArgs(appId, refOrOpts, opts));
        },
        textPage(refOrOpts, opts) {
          return textPage(buildReadTextArgs(appId, refOrOpts, opts));
        },
        async find(matcher, surfaceOrOpts, extraOpts) {
          return findForApp(appId, matcher, surfaceOrOpts, extraOpts);
        },
        async ocr(opts) {
          const res = await __computerStructured(mergeOpts({ action: "ocr", app: appId }, opts));
          const list = Array.isArray(res && res.details && res.details.ocr) ? res.details.ocr.slice() : [];
          Object.defineProperty(list, "text", {
            value: res && typeof res.text === "string" ? res.text : "",
            enumerable: false,
            configurable: true,
          });
          return list;
        },
        zoom(region, opts) {
          return callTool("computer", mergeOpts({ action: "screenshot", app: appId, region, ocr: true }, opts));
        },
        click(refOrAppOrOpts, opts) {
          return callTool("computer", buildPointerArgs("click", appId, refOrAppOrOpts, opts));
        },
        hover(refOrAppOrOpts, opts) {
          return callTool("computer", buildPointerArgs("hover", appId, refOrAppOrOpts, opts));
        },
        drag(from, toRefOrPoint, opts) {
          return callTool("computer", buildDragArgs(appId, from, toRefOrPoint, opts));
        },
        type(refOrTextOrOpts, textOrOpts, opts) {
          return callComputerAction(buildTextInputArgs("type", appId, refOrTextOrOpts, textOrOpts, opts));
        },
        paste(refOrTextOrOpts, textOrOpts, opts) {
          return callComputerAction(buildTextInputArgs("paste", appId, refOrTextOrOpts, textOrOpts, opts));
        },
        press(refOrKeyOrOpts, keyOrOpts, maybeOpts) {
          return callComputerAction(buildPressArgs(appId, refOrKeyOrOpts, keyOrOpts, maybeOpts));
        },
        select(refOrOpts, value, opts) {
          return callTool("computer", buildSimpleRefArgs("select", appId, refOrOpts, "value", value, opts));
        },
        selectText(refOrOpts, text, opts) {
          return callTool("computer", buildSelectTextArgs(appId, refOrOpts, text, opts));
        },
        setFrame(bounds, opts) {
          return resolveSetFrameCall(appId, bounds, opts);
        },
        check(refOrOpts, checkedOrOpts, opts) {
          return callTool("computer", buildCheckArgs({ action: "check" }, refOrOpts, checkedOrOpts, opts, appId));
        },
        scroll(refOrOpts, directionOrOpts, amountOrOpts, opts) {
          return callTool(
            "computer",
            buildScrollArgs(appId, refOrOpts, directionOrOpts, amountOrOpts, opts),
          );
        },
        secondaryAction(refOrOpts, actionName, opts) {
          return callTool("computer", buildSimpleRefArgs("secondary_action", appId, refOrOpts, "actionName", actionName, opts));
        },
        expand(refOrOpts, opts) {
          return callTool("computer", buildSimpleRefArgs("expand", appId, refOrOpts, null, null, opts));
        },
        collapse(refOrOpts, opts) {
          return callTool("computer", buildSimpleRefArgs("collapse", appId, refOrOpts, null, null, opts));
        },
        batch(stepsOrOpts, opts) {
          const args = Array.isArray(stepsOrOpts)
            ? mergeOpts({ action: "batch", app: appId, steps: stepsOrOpts }, opts)
            : mergeOpts({ action: "batch", app: appId }, stepsOrOpts);
          return callTool("computer", args);
        },
        wait(valueOrMs, opts) {
          if (typeof valueOrMs === "number") {
            return callTool("computer", mergeOpts({ action: "wait", app: appId, timeoutMs: valueOrMs }, opts));
          }
          if (typeof valueOrMs === "string") {
            return callTool("computer", mergeOpts({ action: "wait", app: appId, text: valueOrMs }, opts));
          }
          const normalized =
            valueOrMs && typeof valueOrMs === "object" && typeof valueOrMs.ms === "number" && valueOrMs.timeoutMs === undefined
              ? Object.assign({}, valueOrMs, { timeoutMs: valueOrMs.ms })
              : valueOrMs;
          if (normalized && typeof normalized === "object" && "ms" in normalized) {
            const copy = Object.assign({}, normalized);
            delete copy.ms;
            return callTool("computer", mergeOpts({ action: "wait", app: appId }, copy));
          }
          return callTool("computer", mergeOpts({ action: "wait", app: appId }, normalized));
        },
        screenshot(opts) {
          return callTool("computer", mergeOpts({ action: "screenshot", app: appId }, opts));
        },
        foreground(opts) {
          return callTool("computer", mergeOpts({ action: "foreground", app: appId }, opts));
        },
        endForeground() {
          return callTool("computer", { action: "end_foreground" });
        },
        stop() {
          return callTool("computer", { action: "stop", app: appId });
        },
      },
      "computer.app(" + appId + ")",
    );
  }

  const computer = freezeNamespace(
    {
      async listDisplays() {
        const res = await __computerStructured({ action: "displays" });
        return Array.isArray(res && res.details && res.details.displays) ? res.details.displays : [];
      },
      async createDisplay(opts) {
        const res = await __computerStructured(mergeOpts({ action: "create_display" }, opts));
        return res && res.details && res.details.display ? res.details.display : null;
      },
      async removeDisplay(displayId) {
        const id = typeof displayId === "object" && displayId !== null ? displayId.id ?? displayId.displayId : displayId;
        const res = await __computerStructured({ action: "remove_display", displayId: id });
        return Boolean(res && res.details && res.details.removed);
      },
      async listApps(opts) {
        const res = await __computerStructured({ action: "apps", installed: opts?.installed === true });
        return Array.isArray(res && res.details && res.details.apps) ? res.details.apps : [];
      },
      getApp(appId) {
        return makeAppHandle(appId);
      },
      open(appId, opts) {
        if (appId && typeof appId === "object") {
          return callTool("computer", mergeOpts({ action: "open" }, appId));
        }
        return callTool("computer", mergeOpts({ action: "open", app: appId }, opts));
      },
      async listWindows(appId, opts) {
        const args =
          appId && typeof appId === "object"
            ? mergeOpts({ action: "windows" }, appId)
            : mergeOpts({ action: "windows", app: appId }, opts);
        const res = await __computerStructured(args);
        return Array.isArray(res && res.details && res.details.windows) ? res.details.windows : [];
      },
      read(appId, surfaceOrOpts, extraOpts) {
        return callTool("computer", buildReadArgs(appId, surfaceOrOpts, extraOpts));
      },
      readNodes(appId, surfaceOrOpts, extraOpts) {
        return readStructured(buildReadArgs(appId, surfaceOrOpts, extraOpts));
      },
      text(refOrAppOrOpts, optsOrRef, extraOpts) {
        return readText(buildReadTextArgs(null, refOrAppOrOpts, optsOrRef, extraOpts));
      },
      textPage(refOrAppOrOpts, optsOrRef, extraOpts) {
        return textPage(buildReadTextArgs(null, refOrAppOrOpts, optsOrRef, extraOpts));
      },
      async find(appId, matcher, surfaceOrOpts, extraOpts) {
        rememberApp(appId);
        return findForApp(appId, matcher, surfaceOrOpts, extraOpts);
      },
      async ocr(appId, opts) {
        if (appId && typeof appId === "object") {
          const targetApp = appId.app || lastAppId;
          if (!targetApp) throw new Error('ocr() requires an app: call app.ocr() or computer.ocr("AppName").');
          const res = await __computerStructured(mergeOpts({ action: "ocr", app: targetApp }, appId));
          const list = Array.isArray(res && res.details && res.details.ocr) ? res.details.ocr.slice() : [];
          Object.defineProperty(list, "text", {
            value: res && typeof res.text === "string" ? res.text : "",
            enumerable: false,
            configurable: true,
          });
          return list;
        }
        const targetApp = typeof appId === "string" && appId.trim() ? appId : lastAppId;
        if (!targetApp) throw new Error('ocr() requires an app: call app.ocr() or computer.ocr("AppName").');
        rememberApp(targetApp);
        const res = await __computerStructured(mergeOpts({ action: "ocr", app: targetApp }, opts));
        const list = Array.isArray(res && res.details && res.details.ocr) ? res.details.ocr.slice() : [];
        Object.defineProperty(list, "text", {
          value: res && typeof res.text === "string" ? res.text : "",
          enumerable: false,
          configurable: true,
        });
        return list;
      },
      zoom(appId, region, opts) {
        if (typeof appId === "string" && appId.trim()) {
          rememberApp(appId);
          return callTool("computer", mergeOpts({ action: "screenshot", app: appId, region, ocr: true }, opts));
        }
        if (appId && typeof appId === "object" && lastAppId) {
          return callTool("computer", mergeOpts({ action: "screenshot", app: lastAppId, region: appId, ocr: true }, region));
        }
        throw new Error('zoom() requires an app and region: call app.zoom({ x, y, width, height }).');
      },
      parseNodes,
      click(refOrAppOrOpts, opts, maybeOpts) {
        return callTool("computer", buildPointerArgs("click", null, refOrAppOrOpts, opts, maybeOpts));
      },
      hover(refOrAppOrOpts, opts, maybeOpts) {
        return callTool("computer", buildPointerArgs("hover", null, refOrAppOrOpts, opts, maybeOpts));
      },
      drag(from, toRefOrPoint, opts, maybeOpts) {
        return callTool("computer", buildDragArgs(null, from, toRefOrPoint, opts, maybeOpts));
      },
      type(refOrAppOrOpts, text, opts, maybeOpts) {
        return callComputerAction(buildTextInputArgs("type", null, refOrAppOrOpts, text, opts, maybeOpts));
      },
      paste(refOrAppOrOpts, text, opts, maybeOpts) {
        return callComputerAction(buildTextInputArgs("paste", null, refOrAppOrOpts, text, opts, maybeOpts));
      },
      press(refOrKeyOrOpts, keyOrOpts, maybeOpts, fourthOpts) {
        return callComputerAction(buildPressArgs(null, refOrKeyOrOpts, keyOrOpts, maybeOpts, fourthOpts));
      },
      select(refOrOpts, value, opts, maybeOpts) {
        return callTool("computer", buildSimpleRefArgs("select", null, refOrOpts, "value", value, opts, maybeOpts));
      },
      selectText(refOrAppOrOpts, textOrOpts, opts, fourthOpts) {
        return callTool("computer", buildSelectTextArgs(null, refOrAppOrOpts, textOrOpts, opts, fourthOpts));
      },
      setFrame(appOrBounds, boundsOrOpts, opts) {
        return resolveSetFrameCall(null, appOrBounds, boundsOrOpts, opts);
      },
      check(refOrOpts, checkedOrOpts, opts, maybeOpts) {
        return callTool("computer", buildCheckArgs({ action: "check" }, refOrOpts, checkedOrOpts, opts, null, maybeOpts));
      },
      scroll(refOrAppOrOpts, directionOrOpts, amountOrOpts, opts) {
        return callTool("computer", buildScrollArgs(null, refOrAppOrOpts, directionOrOpts, amountOrOpts, opts));
      },
      secondaryAction(refOrOpts, actionName, opts, maybeOpts) {
        return callTool("computer", buildSimpleRefArgs("secondary_action", null, refOrOpts, "actionName", actionName, opts, maybeOpts));
      },
      expand(refOrOpts, opts, maybeOpts) {
        return callTool("computer", buildSimpleRefArgs("expand", null, refOrOpts, null, null, opts, maybeOpts));
      },
      collapse(refOrOpts, opts, maybeOpts) {
        return callTool("computer", buildSimpleRefArgs("collapse", null, refOrOpts, null, null, opts, maybeOpts));
      },
      batch(appOrStepsOrOpts, stepsOrOpts, opts) {
        if (typeof appOrStepsOrOpts === "string") {
          return callTool("computer", mergeOpts({ action: "batch", app: appOrStepsOrOpts, steps: stepsOrOpts }, opts));
        }
        if (Array.isArray(appOrStepsOrOpts)) {
          return callTool("computer", mergeOpts({ action: "batch", steps: appOrStepsOrOpts }, stepsOrOpts));
        }
        return callTool("computer", mergeOpts({ action: "batch" }, appOrStepsOrOpts));
      },
      wait(msOrAppOrOpts, valueOrOpts, maybeOpts) {
        if (typeof msOrAppOrOpts === "number") {
          return callTool("computer", mergeOpts({ action: "wait", timeoutMs: msOrAppOrOpts }, valueOrOpts));
        }
        if (typeof msOrAppOrOpts === "string") {
          if (typeof valueOrOpts === "number") {
            return callTool(
              "computer",
              mergeOpts({ action: "wait", app: msOrAppOrOpts, timeoutMs: valueOrOpts }, maybeOpts),
            );
          }
          if (typeof valueOrOpts === "string") {
            return callTool(
              "computer",
              mergeOpts({ action: "wait", app: msOrAppOrOpts, text: valueOrOpts }, maybeOpts),
            );
          }
          return callTool("computer", mergeOpts({ action: "wait", app: msOrAppOrOpts }, valueOrOpts));
        }
        return callTool("computer", mergeOpts({ action: "wait" }, msOrAppOrOpts));
      },
      screenshot(appId, opts) {
        if (appId && typeof appId === "object") {
          const targetApp = appId.app || lastAppId;
          if (!targetApp) {
            throw new Error('screenshot() requires an app: call app.screenshot() or computer.screenshot("AppName").');
          }
          rememberApp(targetApp);
          return callTool("computer", mergeOpts({ action: "screenshot", app: targetApp }, appId));
        }
        const targetApp = typeof appId === "string" && appId.trim() ? appId : lastAppId;
        if (!targetApp) {
          throw new Error('screenshot() requires an app: call app.screenshot() or computer.screenshot("AppName").');
        }
        rememberApp(targetApp);
        return callTool("computer", mergeOpts({ action: "screenshot", app: targetApp }, opts));
      },
      foreground(appId, opts) {
        if (appId && typeof appId === "object") {
          return callTool("computer", mergeOpts({ action: "foreground" }, appId));
        }
        return callTool("computer", mergeOpts({ action: "foreground", app: appId }, opts));
      },
      endForeground() {
        return callTool("computer", { action: "end_foreground" });
      },
      stop(appIdOrOpts) {
        if (typeof appIdOrOpts === "string") {
          return callTool("computer", { action: "stop", app: appIdOrOpts });
        }
        return callTool("computer", mergeOpts({ action: "stop" }, appIdOrOpts));
      },
    },
    "computer",
  );

  if (typeof globalThis.setTimeout !== "function") {
    globalThis.setTimeout = function setTimeout(fn, ms) {
      const delay = Math.max(50, Math.min(5000, Number(ms) || 50));
      Promise.resolve(computer.wait(delay)).then(() => {
        if (typeof fn === "function") fn();
      });
      return 0;
    };
  }
  if (typeof globalThis.clearTimeout !== "function") {
    globalThis.clearTimeout = function clearTimeout() {};
  }

  return Object.freeze({ computer });
})(tools);
