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

  const removedOcr = "OCR was removed. Use screenshot or zoom instead.";

  function guardedGet(target, prop, label, onMiss) {
    if (typeof prop === "string" && BLOCKED.has(prop)) {
      throw new TypeError("Blocked access to " + label + "." + prop + " on code mode helper.");
    }
    if (prop === "then" || prop === "toJSON" || typeof prop === "symbol") return undefined;
    if (typeof prop === "string" && hasOwn.call(target, prop)) return target[prop];
    return onMiss ? onMiss(prop) : undefined;
  }

  function readonlyTraps(label) {
    const deny = () => {
      throw new TypeError(label + " is a frozen read-only code mode helper.");
    };
    return {
      set: deny,
      defineProperty: deny,
      deleteProperty: deny,
      setPrototypeOf: deny,
      getPrototypeOf: () => null,
      isExtensible: () => false,
      preventExtensions: () => true,
    };
  }

  function freezeFn(fn, label) {
    Object.setPrototypeOf(fn, null);
    Object.freeze(fn);
    return new Proxy(fn, {
      get: (target, prop) => guardedGet(target, prop, label),
      ...readonlyTraps(label),
    });
  }

  function freezeNamespace(entries, label) {
    const backing = Object.create(null);
    const names = Object.keys(entries);
    for (const key of names) {
      const val = entries[key];
      backing[key] = typeof val === "function" ? freezeFn(val, label + "." + key) : val;
    }
    Object.freeze(backing);
    return new Proxy(backing, {
      get: (target, prop) =>
        guardedGet(target, prop, label, (missing) => {
          if (missing === "ocr") throw new TypeError(removedOcr);
          throw new TypeError(label + "." + String(missing) + " does not exist. Available: " + names.join(", ") + ".");
        }),
      has: (target, prop) => typeof prop === "string" && !BLOCKED.has(prop) && hasOwn.call(target, prop),
      ownKeys: (target) => Object.keys(target),
      getOwnPropertyDescriptor(target, prop) {
        if (typeof prop !== "string" || BLOCKED.has(prop) || !hasOwn.call(target, prop)) return undefined;
        return { value: target[prop], writable: false, enumerable: true, configurable: false };
      },
      ...readonlyTraps(label),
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

  function callComputer(args) {
    if (!("computer" in __tools)) {
      throw new TypeError('Tool "computer" is not available in this session.');
    }
    return Promise.resolve(__tools.computer(args === undefined ? {} : args)).catch(rethrowCoded);
  }

  const isObj = (v) => Boolean(v && typeof v === "object");
  const isPlainObj = (v) => isObj(v) && !Array.isArray(v);
  const nonEmptyStr = (v) => typeof v === "string" && v.trim() !== "";
  const isComputerRef = (v) => typeof v === "string" && /^(?:@[A-Za-z0-9_-]+:)?e\d+$/.test(v);
  const isAppName = (v) => typeof v === "string" && !isComputerRef(v);
  const isPointLike = (v) => isObj(v) && typeof v.x === "number" && typeof v.y === "number";
  const isNodeObj = (v) =>
    isPlainObj(v) && typeof v.ref === "string" && ("role" in v || "depth" in v || "verbs" in v);
  const isDirectTarget = (v) =>
    typeof v === "string" || isNodeObj(v) || Array.isArray(v) || isPointLike(v);

  const mergeOpts = (base, extra) => ({ ...(isObj(extra) ? extra : null), ...base });
  const scoped = (appId, base) => (appId ? { ...base, app: appId } : base);

  const MAX_U64_STR = "18446744073709551615";
  const UNBOUND_ACTIONS = new Set([
    "displays", "create_display", "remove_display", "apps", "open", "windows", "end_foreground", "stop",
  ]);
  function validateWindowId(value) {
    if (typeof value === "number" && Number.isSafeInteger(value) && value > 0) return value;
    if (typeof value === "string" && /^[1-9][0-9]{0,19}$/.test(value) && (value.length < 20 || value <= MAX_U64_STR)) {
      return value;
    }
    throw new TypeError("computer.getApp() windowId must be a positive safe integer or exact u64 decimal string.");
  }
  function parseAppHandleOpts(opts) {
    if (opts === undefined) return undefined;
    if (!isPlainObj(opts)) {
      throw new TypeError("computer.getApp(app, opts) expects an options object with optional windowId.");
    }
    for (const key of Object.keys(opts)) {
      if (key !== "windowId") {
        throw new TypeError("Unknown computer.getApp() option: " + key + ". Only { windowId } is supported.");
      }
    }
    return hasOwn.call(opts, "windowId") ? validateWindowId(opts.windowId) : undefined;
  }
  const boundIfUnset = (boundWindowId, ...opts) =>
    opts.some((opt) => opt?.windowId !== undefined) ? undefined : boundWindowId;
  function bindWindow(args, boundWindowId) {
    if (boundWindowId === undefined || !isObj(args)) return args;
    if (Array.isArray(args)) return args.map((step) => bindWindow(step, boundWindowId));
    if (args.windowId !== undefined || UNBOUND_ACTIONS.has(args.action)) return args;
    return { ...args, windowId: boundWindowId };
  }

  let lastAppId = null;
  function rememberApp(appId) {
    if (nonEmptyStr(appId)) lastAppId = appId.trim();
  }

  function parseNodes(text) {
    if (typeof text !== "string" || !text) return [];
    const out = [];
    const lineRe = /^(\s*)(?:[-+~]\s*)?\[(@[0-9a-f]+:e\d+)\](\s*)([^\s="]*)(?:\s*(?:“([^”]*)”|("(?:[^"\\]|\\.)*")))?(.*)$/;
    for (const line of text.split("\n")) {
      const m = lineRe.exec(line);
      if (!m) continue;
      let rest = m[7] || "";
      let label = m[5] ?? "";
      if (m[6]) {
        try { label = JSON.parse(m[6]); } catch { label = m[6].slice(1, -1); }
      }
      let value;
      let secure = false;
      let flags;
      let shortcut;
      const scMatch = /\s+\[([^\]]+)\]\s*$/.exec(rest);
      if (scMatch) {
        shortcut = scMatch[1];
        rest = rest.slice(0, scMatch.index);
      }
      const flagMatch = /\s+\(([^)]+)\)\s*$/.exec(rest);
      if (flagMatch && flagMatch[1] !== "secret, hidden") {
        flags = flagMatch[1].split(",").map((s) => s.trim()).filter(Boolean);
        rest = rest.slice(0, flagMatch.index);
      }
      if (/\s+\(secret, hidden\)\s*$/.test(rest)) {
        secure = true;
        value = "[redacted]";
        rest = "";
      }
      const valMatch = /^\s*=\s*("(?:[^"\\]|\\.)*")\s*$/.exec(rest);
      if (valMatch) {
        try {
          value = JSON.parse(valMatch[1]);
        } catch {
          value = valMatch[1].slice(1, -1);
        }
      }
      const node = { ref: m[2], role: m[3] ? m[4] : "AX" + (m[4] || "StaticText"), label, depth: Math.floor(m[1].length / (m[3] ? 2 : 1)) };
      if (value !== undefined) node.value = value;
      if (secure) node.secure = true;
      if (flags && flags.length > 0) node.flags = flags;
      if (shortcut) node.shortcut = shortcut;
      out.push(node);
    }
    return out;
  }

  const BOOL_FILTERS = new Set([
    "focused", "selected", "settable", "enabled", "disabled", "checked", "expanded", "scrollable", "busy",
  ]);
  const MATCH_FIELDS = new Set(["role", "label", "value", "ref"]);
  const TEXT_FIELDS = new Set(["title", "name", "text"]);
  const ALLOWED_FILTERS = new Set(["windowId", "surface", ...MATCH_FIELDS, ...TEXT_FIELDS, "flag", "verb"]);
  const PASSIVE_ROLES = new Set([
    "axstatictext", "static_text", "statictext", "label", "text",
    "axgroup", "group", "axgeneric", "panel", "filler", "axheading", "heading",
  ]);

  function matchesField(actual, expected) {
    if (expected === undefined) return true;
    const str = actual == null ? "" : String(actual);
    if (expected instanceof RegExp) {
      return (expected.global || expected.sticky ? new RegExp(expected) : expected).test(str);
    }
    return str.toLowerCase().includes(String(expected).toLowerCase());
  }

  function validateMatcher(matcher) {
    if (!isObj(matcher) || matcher instanceof RegExp) return;
    for (const key of Object.keys(matcher)) {
      if (key === "query") validateMatcher(matcher.query);
      else if (BOOL_FILTERS.has(key)) {
        if (matcher[key] !== undefined && typeof matcher[key] !== "boolean") {
          throw new TypeError(`find() expects a boolean for ${key}`);
        }
      } else if (!ALLOWED_FILTERS.has(key)) {
        throw new TypeError(`Unknown find() filter: ${key}. Use role, label, value, flag, verb or a predicate.`);
      }
    }
  }

  function matchNode(node, matcher) {
    if (matcher == null) return true;
    if (typeof matcher === "function") return Boolean(matcher(node));
    if (typeof matcher === "string" || matcher instanceof RegExp) {
      return [node.label, node.value, node.role, node.ref].some((field) => matchesField(field, matcher));
    }
    if (typeof matcher !== "object") return false;
    const flags = node.flags ?? [];
    return Object.keys(matcher).every((key) => {
      const value = matcher[key];
      if (value === undefined || key === "windowId" || key === "surface") return true;
      if (key === "query") return matchNode(node, value);
      if (MATCH_FIELDS.has(key)) return matchesField(node[key], value);
      if (TEXT_FIELDS.has(key)) return matchesField(node.label, value) || matchesField(node.value, value);
      if (key === "flag") return flags.includes(value);
      if (key === "verb") return node.verbs?.includes(value);
      if (!node.ref) return false;
      if (key === "checked") return flags.includes(value ? "checked" : "unchecked");
      if (key === "expanded") return flags.includes(value ? "expanded" : "collapsed");
      if (key === "enabled") return !flags.includes("disabled") === value;
      return flags.includes(key) === value;
    });
  }

  function matchPriority(node, matcher) {
    const hasVerbs = Array.isArray(node.verbs) && node.verbs.length > 0;
    const interactive = hasVerbs && (!PASSIVE_ROLES.has(String(node.role || "").toLowerCase()) || node.verbs.includes("type"));
    const target =
      typeof matcher === "string" || matcher instanceof RegExp
        ? matcher
        : matcher?.name ?? matcher?.title ?? matcher?.label ?? matcher?.text ?? matcher?.query;
    const exact = typeof target === "string" && node.label?.toLowerCase() === target.toLowerCase();
    const labelRank = exact ? 0 : matchesField(node.label, target) ? 1 : 2;
    return (node.flags?.includes("disabled") ? 6 : 0) + (interactive ? 0 : 3) + labelRank;
  }

  function findMatchingNodes(data, matcher) {
    const matched = data.nodes.filter((n) => matchNode(n, matcher));
    if (matched.length > 1) {
      return matched
        .map((n, idx) => ({ n, idx, prio: matchPriority(n, matcher) }))
        .sort((a, b) => a.prio - b.prio || a.idx - b.idx)
        .map((x) => x.n);
    }
    return matched;
  }

  function buildReadArgs(appId, surfaceOrOpts, extraOpts, matcher, defaultDisableDiffing) {
    const options = typeof surfaceOrOpts === "string" ? { surface: surfaceOrOpts } : surfaceOrOpts;
    const merged = mergeOpts(options, extraOpts);
    for (const key of ["windowId", "surface"]) {
      const targets = [matcher?.[key], options?.[key], extraOpts?.[key]].filter((v) => v !== undefined);
      if (new Set(targets.map(String)).size > 1) throw new TypeError(`Conflicting ${key} values. Specify one target.`);
      if (targets.length) merged[key] = targets[0];
    }
    const args = { ...merged, action: "read", app: appId };
    if (merged.disableDiffing !== undefined) args.disableDiffing = merged.disableDiffing;
    else if (defaultDisableDiffing !== undefined) args.disableDiffing = defaultDisableDiffing;
    return args;
  }

  const NODE_PROTO = Object.freeze(
    Object.create(Object.prototype, {
      name: { get() { return this.label; }, configurable: true },
      title: { get() { return this.label; }, configurable: true },
    }),
  );

  async function readStructured(args) {
    const quietArgs = args?.action === "read" && args.emit === undefined ? { ...args, emit: false } : args;
    const out = typeof __computerStructured === "function"
      ? await __computerStructured(quietArgs)
      : { text: String(await callComputer(quietArgs)) };
    const text = typeof out?.text === "string" ? out.text : "";
    const details = out?.details;
    const result = { text, ...details, nodes: Array.isArray(details?.nodes) ? details.nodes : parseNodes(text) };
    for (const node of result.nodes) {
      if (typeof node?.label === "string") Object.setPrototypeOf(node, NODE_PROTO);
    }
    return Object.defineProperty(result, Symbol.iterator, {
      value() { return this.nodes[Symbol.iterator](); },
      configurable: true,
    });
  }

  function unwrapNodeTarget(value, verb, boundWindowId, ...options) {
    if (Array.isArray(value)) {
      if (value.length !== 1 || !isNodeObj(value[0])) {
        throw new TypeError(verb + "() received an array of " + value.length + " items; identify one intended match before acting.");
      }
      value = value[0];
    }
    const windowId = value?.windowId;
    const explicitConflict =
      windowId !== undefined &&
      options.some((opt) => opt?.windowId !== undefined && String(opt.windowId) !== String(windowId));
    const boundConflict =
      windowId !== undefined &&
      boundWindowId !== undefined &&
      isNodeObj(value) &&
      String(boundWindowId) !== String(windowId);
    if (explicitConflict || boundConflict) {
      throw new TypeError(`${verb}() target belongs to window ${windowId}. Read the intended window again.`);
    }
    return isNodeObj(value) ? value.ref : value;
  }

  const matchHint = "Use const hits = await app.find(matcher); verify hits.length === 1 and the intended control before passing hits[0].";

  function requiredTarget(value, verb, boundWindowId, ...options) {
    if (typeof value?.then === "function") {
      throw new TypeError(`Await the ${verb}() target first: const hits = await app.find(matcher); check for one match.`);
    }
    if (value == null) {
      throw new TypeError(`${verb}() received undefined/null ${verb === "drag" ? "source " : ""}target. ${matchHint}`);
    }
    return unwrapNodeTarget(value, verb, boundWindowId, ...options);
  }

  function liftPointOpts(value) {
    if (!isPlainObj(value) || !isPointLike(value) || value.point !== undefined) return value;
    const { x, y, ...rest } = value;
    return { point: { x, y }, ...rest };
  }

  const MODIFIER_ALIASES = Object.assign(Object.create(null), {
    control: "ctrl", ctl: "ctrl", ctrl: "ctrl",
    meta: "cmd", command: "cmd", super: "cmd", gui: "cmd", win: "cmd", cmd: "cmd",
    option: "alt", opt: "alt", alt: "alt",
    shift: "shift",
  });

  function normalizeArgModifiers(args) {
    if (!isObj(args) || !Array.isArray(args.modifiers)) return args;
    return {
      ...args,
      modifiers: args.modifiers.map((m) => (typeof m === "string" ? MODIFIER_ALIASES[m.trim().toLowerCase()] ?? m : m)),
    };
  }

  function pointerTarget(action, appId, target) {
    if (typeof target === "string") {
      return !appId && !isComputerRef(target) ? { action, app: target } : scoped(appId, { action, ref: target });
    }
    return scoped(appId, { action });
  }

  function buildPointThenActionPair(appId, pointTarget, followStep, extraOpts) {
    const src = isObj(pointTarget.point) ? pointTarget.point : pointTarget;
    const point = { x: src.x, y: src.y };
    const windowId = extraOpts?.windowId ?? pointTarget.windowId;
    const stepOpts = isObj(extraOpts) ? { ...extraOpts } : {};
    delete stepOpts.windowId;
    delete stepOpts.app;
    const base = { ...(appId ? { app: appId } : null), ...(windowId !== undefined ? { windowId } : null) };
    return [
      { action: "click", point, ...base },
      { ...followStep, ...base, ...stepOpts },
    ];
  }

  async function runSteps(stepOrPair) {
    if (Array.isArray(stepOrPair)) {
      await callComputer(stepOrPair[0]);
      return callComputer(stepOrPair[1]);
    }
    return callComputer(stepOrPair);
  }

  function buildInputArgs(action, appId, boundWindowId, a, b, c, d) {
    if (!appId && isAppName(a) && typeof c === "string") {
      return buildInputArgs(action, a, boundWindowId, b, c, d);
    }
    const isPress = action === "press";
    const field = isPress ? "key" : "text";
    const finish = isPress ? normalizeArgModifiers : (x) => x;
    const defaultWindowId = boundIfUnset(boundWindowId, c);
    const target = isPress ? unwrapNodeTarget(a, action, defaultWindowId, c) : requiredTarget(a, action, defaultWindowId, c);
    const base = scoped(appId, { action });

    if (isObj(target)) {
      if (typeof b === "string" && target[field] === undefined) {
        if (isPointLike(target) || isPointLike(target.point)) {
          return buildPointThenActionPair(appId, target, { action, [field]: b }, finish(c));
        }
        return finish(mergeOpts({ ...base, [field]: b }, { ...target, ...(isObj(c) ? c : null) }));
      }
      let obj = target;
      if (isPress && Array.isArray(target.keys) && target.key === undefined) {
        const { keys, ...rest } = target;
        obj = { ...rest, key: keys.map(String).join("+") };
      }
      return finish(mergeOpts(base, obj));
    }
    if (typeof target === "string") {
      if (typeof b === "string") {
        return finish(mergeOpts({ ...pointerTarget(action, appId, target), [field]: b }, c));
      }
      if (isPress || appId) {
        if (b === undefined) return { ...base, [field]: target };
        if (isObj(b)) return finish(mergeOpts({ ...base, [field]: target }, b));
      } else if (isObj(b) && typeof b.app === "string") {
        return mergeOpts({ action, [field]: target }, b);
      }
      return finish(mergeOpts({ action, ref: target, [field]: b }, c));
    }
    return finish(isPress ? mergeOpts({ action, ref: target, key: b }, c) : mergeOpts(base, target));
  }

  function buildPointerArgs(action, appId, boundWindowId, refOrAppOrOpts, opts, maybeOpts) {
    if (!appId && isAppName(refOrAppOrOpts) && isDirectTarget(opts)) {
      return buildPointerArgs(action, refOrAppOrOpts, boundWindowId, opts, maybeOpts);
    }
    const target = requiredTarget(refOrAppOrOpts, action, boundIfUnset(boundWindowId, opts), opts);
    const base = pointerTarget(action, appId, target);
    const extra = typeof target === "string" ? liftPointOpts(opts) : mergeOpts(liftPointOpts(target), opts);
    const out = normalizeArgModifiers(mergeOpts(base, extra));
    if (out.ref === undefined && out.point === undefined && isObj(target) && action === "click") {
      throw new TypeError(`click() needs a node, ref or {x,y}. ${matchHint}`);
    }
    if (out.clickCount !== undefined) {
      if (out.clicks === undefined) out.clicks = out.clickCount;
      delete out.clickCount;
    }
    return out;
  }

  function buildCheckArgs(appId, boundWindowId, target, checkedOrOpts, maybeOpts, fourthOpts) {
    if (!appId && isAppName(target) && checkedOrOpts !== undefined) {
      return buildCheckArgs(target, boundWindowId, checkedOrOpts, maybeOpts, fourthOpts);
    }
    target = requiredTarget(target, "check", boundIfUnset(boundWindowId, checkedOrOpts, maybeOpts), checkedOrOpts, maybeOpts);
    const base = scoped(appId, { action: "check" });
    if (isObj(target) || isObj(checkedOrOpts)) {
      const [head, extra] = isObj(target) ? [base, target] : [{ ...base, ref: target }, checkedOrOpts];
      return mergeOpts(extra.checked === undefined ? { ...head, checked: true } : head, extra);
    }
    return mergeOpts({ ...base, ref: target, checked: checkedOrOpts !== false }, maybeOpts);
  }

  function buildRefArgs({ action, verb = action, field, alwaysPeelApp = false, mergeObjOpts = true }, appId, boundWindowId, ...args) {
    if (!appId && isAppName(args[0]) && (alwaysPeelApp || args[1] !== undefined)) {
      appId = args.shift();
    }
    const val = field ? args[1] : undefined;
    const opts = field ? args[2] : args[1];
    const target = requiredTarget(args[0], verb, boundIfUnset(boundWindowId, opts), opts);
    if (typeof target === "string") {
      const base = field ? { action, ref: target, [field]: val } : { action, ref: target };
      return mergeOpts(scoped(appId, base), opts);
    }
    const merged = mergeOpts(scoped(appId, { action }), target);
    if (field && val !== undefined && merged[field] === undefined) merged[field] = val;
    return mergeObjOpts ? mergeOpts(merged, opts) : merged;
  }

  function normalizeDragDest(dest, boundWindowId, opts) {
    dest = dest !== undefined ? unwrapNodeTarget(dest, "drag", boundWindowId, opts) : dest;
    if (dest == null) return {};
    if (typeof dest === "string") return { toRef: dest };
    if (isPointLike(dest)) {
      const { x, y, ...rest } = dest;
      return { toPoint: { x, y }, ...rest };
    }
    if (!isObj(dest)) return {};
    if (dest.toRef !== undefined || dest.toPoint !== undefined) return dest;
    if (isPointLike(dest.point)) {
      const { point, ...rest } = dest;
      return { toPoint: { x: point.x, y: point.y }, ...rest };
    }
    if (typeof dest.ref === "string") {
      const { ref, ...rest } = dest;
      return { toRef: ref, ...rest };
    }
    if (dest.to !== undefined) {
      const { to, ...rest } = dest;
      return mergeOpts(normalizeDragDest(to, boundWindowId, opts), rest);
    }
    return {};
  }

  const DRAG_OBJ_KEYS = ["from", "fromPoint", "fromRef", "point", "ref"];

  function buildDragArgs(appId, boundWindowId, from, toRefOrPoint, opts, maybeOpts) {
    if (
      !appId &&
      isAppName(from) &&
      toRefOrPoint !== undefined &&
      (isDirectTarget(toRefOrPoint) || (isObj(toRefOrPoint) && DRAG_OBJ_KEYS.some((k) => k in toRefOrPoint)))
    ) {
      return buildDragArgs(from, boundWindowId, toRefOrPoint, opts, maybeOpts);
    }
    if (isPlainObj(from) && !isNodeObj(from) && ("from" in from || "fromPoint" in from || "fromRef" in from || "to" in from)) {
      const { from: fromAlias, fromPoint, fromRef, to: toAlias, ...rest } = from;
      const src =
        fromAlias !== undefined ? fromAlias : fromRef !== undefined ? fromRef : fromPoint !== undefined ? fromPoint : rest;
      const dst = toAlias !== undefined ? toAlias : toRefOrPoint;
      const extraOpts = src === rest ? mergeOpts(opts, maybeOpts) : mergeOpts(rest, toAlias !== undefined ? toRefOrPoint : opts);
      return buildDragArgs(appId, boundWindowId, src, dst, extraOpts);
    }
    const defaultWindowId = boundIfUnset(boundWindowId, opts);
    from = requiredTarget(from, "drag", defaultWindowId, opts, toRefOrPoint);
    toRefOrPoint = unwrapNodeTarget(toRefOrPoint, "drag", defaultWindowId, opts, from);
    const base = pointerTarget("drag", appId, from);
    const source = typeof from === "string" ? (base.ref ? {} : liftPointOpts(toRefOrPoint)) : liftPointOpts(from);
    return mergeOpts({ ...source, ...normalizeDragDest(toRefOrPoint, defaultWindowId, opts), ...base }, opts);
  }

  const DIRECTIONS = new Set(["up", "down", "left", "right"]);

  // Agents also write scroll as a browser wheel event, in pixels. About 100 pixels make one notch.
  function wheelToAmount({ dx, dy, deltaX = dx, deltaY = dy, ...args }) {
    if (!deltaX && !deltaY) return args;
    if (deltaX && deltaY) throw new TypeError("scroll() moves along one axis at a time. Use {direction, amount}.");
    const by = deltaY || deltaX;
    if (typeof by !== "number") throw new TypeError("scroll() needs {direction, amount}, where amount counts wheel notches.");
    const direction = deltaY ? (by > 0 ? "down" : "up") : by > 0 ? "right" : "left";
    return { direction, amount: Math.max(1, Math.round(Math.abs(by) / 100)), ...args };
  }

  function buildScrollArgs(appId, boundWindowId, refOrAppOrOpts, directionOrOpts, amountOrOpts, maybeOpts) {
    const defaultWindowId = boundIfUnset(boundWindowId, directionOrOpts, amountOrOpts, maybeOpts);
    const target = unwrapNodeTarget(refOrAppOrOpts, "scroll", defaultWindowId, directionOrOpts, amountOrOpts, maybeOpts);
    if (
      appId &&
      DIRECTIONS.has(target) &&
      (directionOrOpts === undefined || typeof directionOrOpts === "number" || isObj(directionOrOpts))
    ) {
      return typeof directionOrOpts === "number"
        ? mergeOpts({ action: "scroll", app: appId, direction: target, amount: directionOrOpts }, amountOrOpts)
        : mergeOpts({ action: "scroll", app: appId, direction: target }, directionOrOpts);
    }
    let base = pointerTarget("scroll", appId, target);
    if (isObj(target)) {
      const { x, y, ...targetOpts } = target;
      if (x !== undefined || y !== undefined) base.point = { x, y };
      base = mergeOpts(base, targetOpts);
      if (directionOrOpts === undefined) return base;
    } else if (typeof target !== "string") {
      return base;
    }
    if (isObj(directionOrOpts)) return mergeOpts(base, directionOrOpts);
    if (typeof directionOrOpts === "string") base.direction = DIRECTIONS.has(directionOrOpts) ? directionOrOpts : "down";
    if (isObj(amountOrOpts)) return mergeOpts(base, amountOrOpts);
    if (typeof amountOrOpts === "number") base.amount = amountOrOpts;
    return mergeOpts(base, maybeOpts);
  }

  async function resolveSetFrameCall(appId, boundWindowId, boundsOrApp, boundsOrOpts, maybeOpts) {
    const base = scoped(appId, { action: "set_frame" });
    const args =
      !appId && typeof boundsOrApp === "string"
        ? mergeOpts({ action: "set_frame", app: boundsOrApp, bounds: boundsOrOpts }, maybeOpts)
        : isObj(boundsOrApp) && "width" in boundsOrApp && "height" in boundsOrApp
          ? mergeOpts({ ...base, bounds: boundsOrApp }, boundsOrOpts)
          : mergeOpts(base, boundsOrApp);
    const rawBounds = isObj(args.bounds) ? args.bounds : null;
    const targetDisplayId = rawBounds && rawBounds.displayId !== undefined ? rawBounds.displayId : args.displayId;
    if (targetDisplayId !== undefined) {
      const disp = (await list({ action: "displays" })).find((d) => d && d.id === targetDisplayId);
      if (!disp || !disp.visibleBounds) {
        throw new Error("Display " + String(targetDisplayId) + " not found in listDisplays().");
      }
      const vb = disp.visibleBounds;
      const w = rawBounds && typeof rawBounds.width === "number" ? rawBounds.width : Math.min(1200, Math.round(vb.width * 0.8));
      const h = rawBounds && typeof rawBounds.height === "number" ? rawBounds.height : Math.min(800, Math.round(vb.height * 0.8));
      const rx = rawBounds && typeof rawBounds.x === "number" ? rawBounds.x : Math.max(0, Math.round((vb.width - w) / 2));
      const ry = rawBounds && typeof rawBounds.y === "number" ? rawBounds.y : Math.max(0, Math.round((vb.height - h) / 2));
      const next = {
        ...args,
        bounds: { x: Math.round(vb.x + rx), y: Math.round(vb.y + ry), width: Math.round(w), height: Math.round(h) },
      };
      delete next.displayId;
      return callComputer(bindWindow(next, boundWindowId));
    }
    return callComputer(bindWindow(args, boundWindowId));
  }

  function buildBatchArgs(appId, a, b, c) {
    if (!appId && typeof a === "string") return mergeOpts({ action: "batch", app: a, steps: b }, c);
    const base = scoped(appId, { action: "batch" });
    return Array.isArray(a) ? mergeOpts({ ...base, steps: a.map((s) => (s?.action === "scroll" ? wheelToAmount(s) : s)) }, b) : mergeOpts(base, a);
  }

  function callWait(appId, boundWindowId, value, opts) {
    const base = scoped(appId, { action: "wait" });
    const call = (args) => callComputer(bindWindow(args, boundWindowId));
    if (typeof value === "number") return call(mergeOpts({ ...base, timeoutMs: value }, opts));
    if (typeof value === "string") return call(mergeOpts({ ...base, text: value }, opts));
    const { ms, ...options } = mergeOpts({}, value);
    if (typeof ms === "number" && options.timeoutMs === undefined) options.timeoutMs = ms;
    return call(mergeOpts(base, options));
  }

  function appArgs(action, appId, a, b) {
    if (appId) return mergeOpts({ action, app: appId }, a);
    return isObj(a) ? mergeOpts({ action }, a) : mergeOpts({ action, app: a }, b);
  }

  async function list(args) {
    const items = (await __computerStructured(args))?.details?.[args.action];
    return Array.isArray(items) ? items : [];
  }

  async function textPage(args) {
    const { details } = await __computerStructured(args);
    return details;
  }

  async function readText(args) {
    const page = await textPage(args);
    if (page.truncated && args.length === undefined) {
      throw new RangeError("Text exceeds one page. Use textPage(ref, { from }) and advance by page.length while page.truncated is true.");
    }
    return page.text;
  }

  function buildOpenArgs(appId, a, b, c) {
    if (appId && Array.isArray(a)) return mergeOpts({ action: "open", app: appId, openPaths: a }, b);
    if (!appId && typeof a === "string" && Array.isArray(b)) return mergeOpts({ action: "open", app: a, openPaths: b }, c);
    const args = appArgs("open", appId, a, b);
    if (Array.isArray(args.paths) && args.openPaths === undefined) {
      args.openPaths = args.paths;
      delete args.paths;
    }
    if (Array.isArray(args.open) && args.openPaths === undefined) {
      args.openPaths = args.open;
      delete args.open;
    }
    return args;
  }

  function queryForMatcher(matcher) {
    const raw =
      typeof matcher === "string"
        ? matcher
        : isObj(matcher)
          ? matcher.query ?? matcher.name ?? matcher.title ?? matcher.label ?? matcher.text ?? matcher.value
          : undefined;
    return typeof raw === "string" && raw.trim() ? raw.trim() : undefined;
  }

  async function findForApp(appId, boundWindowId, matcher, surfaceOrOpts, extraOpts) {
    validateMatcher(matcher);
    const readArgs = bindWindow(buildReadArgs(appId, surfaceOrOpts, extraOpts, matcher, true), boundWindowId);
    const data = await readStructured(readArgs);
    if (readArgs.windowId !== undefined && String(data.windowId) !== String(readArgs.windowId)) {
      throw new Error("The requested window changed. Read the current windows before searching again.");
    }
    const hits = findMatchingNodes(data, matcher);
    if (hits.length > 0 || readArgs.query !== undefined) return hits;
    const closedMenu =
      matcher?.role === "AXMenuItem" &&
      readArgs.surface === undefined &&
      readArgs.windowId === undefined &&
      data.nodes.some((node) => node.role === "AXMenuBar") &&
      !data.nodes.some((node) => node.role === "AXMenuItem");
    const query = queryForMatcher(matcher);
    if (!closedMenu && !query) return hits;
    try {
      const qData = await readStructured(
        closedMenu
          ? { ...readArgs, surface: "menubar", windowId: data.windowId }
          : { ...readArgs, query, windowId: data.windowId },
      );
      return String(qData.windowId) === String(data.windowId) ? findMatchingNodes(qData, matcher) : hits;
    } catch {
      return hits;
    }
  }

  function resolveAppOrLast(appId, a, b) {
    if (appId) return [appId, a];
    const optsOnly = isObj(a);
    const target = optsOnly ? a.app || lastAppId : nonEmptyStr(a) ? a : lastAppId;
    rememberApp(target);
    return [target, optsOnly ? a : b];
  }

  const READ_TEXT_SPEC = { action: "read_text", verb: "text", alwaysPeelApp: true, mergeObjOpts: false };

  function createSurface(appId, boundWindowId) {
    const call = (args) => callComputer(bindWindow(args, boundWindowId));
    const run = (stepOrPair) => runSteps(bindWindow(stepOrPair, boundWindowId));
    const readStruct = (args) => readStructured(bindWindow(args, boundWindowId));
    const textArgs = (args) => bindWindow(buildRefArgs(READ_TEXT_SPEC, appId, boundWindowId, ...args), boundWindowId);
    const pointer = (action) => (...args) => call(buildPointerArgs(action, appId, boundWindowId, ...args));
    const input = (action) => (...args) => run(buildInputArgs(action, appId, boundWindowId, ...args));
    const refAction = (spec) => (...args) => call(buildRefArgs(spec, appId, boundWindowId, ...args));
    const trace = (events, opts) => call(mergeOpts(scoped(appId, { action: "input", events }), opts));
    const appScoped = (action) => (a, b) => call(appArgs(action, appId, a, b));
    const readArgs = (a, b, c, defaultDisableDiffing) =>
      !appId && a?.surface === "desktop" ? { ...a, action: "read" } :
      appId ? buildReadArgs(appId, a, b, undefined, defaultDisableDiffing) : buildReadArgs(a, b, c, undefined, defaultDisableDiffing);

    return {
      open: (a, b, c) => call(buildOpenArgs(appId, a, b, c)),
      listWindows: (a, b) => list(appArgs("windows", appId, a, b)),
      read: (a, b, c) => call(readArgs(a, b, c)),
      readNodes: (a, b, c) => readStruct(readArgs(a, b, c, true)),
      text: (...args) => readText(textArgs(args)),
      textPage: (...args) => textPage(textArgs(args)),
      find: async (...args) => {
        if (appId) return findForApp(appId, boundWindowId, ...args);
        rememberApp(args[0]);
        return findForApp(args[0], undefined, ...args.slice(1));
      },
      zoom(a, b, c) {
        const [target, region, opts] = appId
          ? [appId, a, b]
          : nonEmptyStr(a)
            ? [a, b, c]
            : isObj(a) && lastAppId
              ? [lastAppId, a, b]
              : [];
        if (!target) throw new Error("zoom() requires an app and region: call app.zoom({ x, y, width, height }).");
        if (!appId && nonEmptyStr(a)) rememberApp(a);
        return call(mergeOpts({ action: "screenshot", app: target, region }, opts));
      },
      invokeMenu: (path, opts) => call(mergeOpts(scoped(appId, { action: "invoke_menu", path }), opts)),
      click: pointer("click"),
      hover: pointer("hover"),
      type: input("type"),
      paste: input("paste"),
      pasteClipboard: (target, opts) => {
        const ref = requiredTarget(target, "pasteClipboard", boundWindowId, opts);
        if (typeof ref !== "string") throw new TypeError("pasteClipboard requires a field ref.");
        return call(mergeOpts(scoped(appId, { action: "paste_clipboard", ref }), opts));
      },
      select: refAction({ action: "select", field: "value" }),
      secondaryAction: refAction({ action: "secondary_action", field: "actionName" }),
      expand: refAction({ action: "expand" }),
      collapse: refAction({ action: "collapse" }),
      drag: (...args) => call(buildDragArgs(appId, boundWindowId, ...args)),
      input: trace,
      dragPath(points, { button = "left", modifiers = [], ...opts } = {}) {
        if (!Array.isArray(points) || points.length < 2) throw new TypeError("dragPath needs at least two points");
        const [start, ...rest] = points;
        return trace([
          ...modifiers.map(key => ({ op: "keyDown", key })),
          { op: "mouseMove", x: start.x, y: start.y },
          { op: "mouseDown", button },
          ...rest.map(({ x, y, ms = 20, control }) => ({ op: "mouseMove", x, y, ms, control })),
          { op: "mouseUp", button },
          ...modifiers.slice().reverse().map(key => ({ op: "keyUp", key })),
        ], opts);
      },
      gesture({ x, y }, gesture, opts) {
        return trace([{ op: "mouseMove", x, y }, gesture], opts);
      },
      press: input("press"),
      selectText: refAction({ action: "select_text", verb: "selectText", field: "text", alwaysPeelApp: true }),
      minimize: appScoped("minimize"),
      restore: appScoped("restore"),
      hide: appScoped("hide"),
      show: appScoped("show"),
      raise: appScoped("raise"),
      maximize: appScoped("maximize"),
      close: appScoped("close"),
      quit: appScoped("quit"),
      setFrame: (...args) => resolveSetFrameCall(appId, boundWindowId, ...args),
      check: (...args) => call(buildCheckArgs(appId, boundWindowId, ...args)),
      scroll: async (...args) => call(wheelToAmount(buildScrollArgs(appId, boundWindowId, ...args))),
      batch: (a, b, c) => call(buildBatchArgs(appId, a, b, c)),
      wait: (a, b, c) => (appId ? callWait(appId, boundWindowId, a, b) : typeof a === "string" ? callWait(a, undefined, b, c) : callWait(null, undefined, a, b)),
      screenshot(a, b) {
        if (!appId && a?.surface === "desktop") return call({ ...a, action: "screenshot" });
        const [target, opts] = resolveAppOrLast(appId, a, b);
        if (isObj(opts) && hasOwn.call(opts, "ocr")) throw new TypeError(removedOcr);
        if (!target) throw new Error('screenshot() requires an app: call app.screenshot() or computer.screenshot("AppName").');
        return call(mergeOpts({ action: "screenshot", app: target }, opts));
      },
      foreground: appScoped("foreground"),
      endForeground: () => callComputer({ action: "end_foreground" }),
      stop: (a) =>
        callComputer(
          appId ? { action: "stop", app: appId } : typeof a === "string" ? { action: "stop", app: a } : mergeOpts({ action: "stop" }, a),
        ),
    };
  }

  function makeAppHandle(appId, opts) {
    if (!nonEmptyStr(appId)) {
      throw new TypeError("computer.getApp(app) requires a non-empty bundle id or app name.");
    }
    const windowId = parseAppHandleOpts(opts);
    rememberApp(appId);
    const browser = async (action, args) => (await __computerStructured(bindWindow(
      { app: appId, action, emit: false, ...args }, windowId))).details;
    const label = windowId !== undefined ? `computer.app(${appId}, ${windowId})` : "computer.app(" + appId + ")";
    return freezeNamespace(
      {
        id: appId,
        windowId,
        ...createSurface(appId, windowId),
        dialog: (value = "read", text) => browser("dialog", { value, text }),
        upload: (text) => browser("upload", { text }),
        watchDownloads: () => browser("watch_downloads"),
        downloads: () => browser("downloads"),
        waitFor(text, waitOpts) {
          if (!nonEmptyStr(text)) throw new TypeError("waitFor needs non-empty text.");
          return readStructured(bindWindow(mergeOpts({ action: "wait", app: appId, text, readback: "full" }, waitOpts), windowId));
        },
      },
      label,
    );
  }

  const computer = freezeNamespace(
    {
      clipboard: Object.freeze({
        read: async () => (await __computerStructured({ action: "clipboard_read", emit: false })).details.clipboard,
        write: async ({ format, data }) => {
          await __computerStructured({ action: "clipboard_write", format, text: data, emit: false });
        },
      }),
      listDisplays: () => list({ action: "displays" }),
      async createDisplay(opts) {
        const res = await __computerStructured(mergeOpts({ action: "create_display" }, opts));
        return res?.details?.display || null;
      },
      async removeDisplay(displayId) {
        const id = isObj(displayId) ? displayId.id ?? displayId.displayId : displayId;
        const res = await __computerStructured({ action: "remove_display", displayId: id });
        return Boolean(res?.details?.removed);
      },
      listApps: (opts) => list({ action: "apps", installed: opts?.installed === true }),
      getApp: makeAppHandle,
      parseNodes,
      ...createSurface(null),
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
