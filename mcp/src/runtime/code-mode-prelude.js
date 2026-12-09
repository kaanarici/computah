const { browser, web, machine, computer } = (function (__tools) {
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
      throw new TypeError("Blocked access to " + label + "." + prop + " on Lumen code mode helper.");
    }
  }

  function readonlyTrap(label) {
    return () => {
      throw new TypeError(label + " is a frozen read-only Lumen code mode helper.");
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

  function callTool(name, args) {
    if (!(name in __tools)) {
      throw new TypeError("Lumen tool \"" + name + "\" is not available in this chat.");
    }
    return __tools[name](args === undefined ? {} : args);
  }

  function mergeOpts(base, extra) {
    return Object.assign({}, extra && typeof extra === "object" ? extra : null, base);
  }

  function isRef(v) {
    return typeof v === "number" || typeof v === "string";
  }

  function webFetch(urlOrOpts, opts) {
    const args = typeof urlOrOpts === "string" ? mergeOpts({ url: urlOrOpts }, opts) : mergeOpts({}, urlOrOpts);
    return callTool("web", args);
  }

  const web = freezeNamespace(
    {
      'fetch': webFetch,
      search(queryOrOpts) {
        const args = typeof queryOrOpts === "string" ? { query: queryOrOpts } : mergeOpts({}, queryOrOpts);
        return callTool("web", args);
      },
    },
    "web",
  );

  const browser = freezeNamespace(
    {
      open(urlOrOpts, opts) {
        const args =
          typeof urlOrOpts === "string"
            ? mergeOpts({ action: "open", url: urlOrOpts }, opts)
            : mergeOpts({ action: "open" }, urlOrOpts);
        return callTool("browser", args);
      },
      snapshot(opts) {
        return callTool("browser", mergeOpts({ action: "read" }, opts));
      },
      click(refOrOpts, opts) {
        const args = isRef(refOrOpts)
          ? mergeOpts({ action: "click", ref: refOrOpts }, opts)
          : mergeOpts({ action: "click" }, refOrOpts);
        return callTool("browser", args);
      },
      doubleClick(refOrOpts, opts) {
        const args = isRef(refOrOpts)
          ? mergeOpts({ action: "double-click", ref: refOrOpts }, opts)
          : mergeOpts({ action: "double-click" }, refOrOpts);
        return callTool("browser", args);
      },
      rightClick(refOrOpts, opts) {
        const args = isRef(refOrOpts)
          ? mergeOpts({ action: "right-click", ref: refOrOpts }, opts)
          : mergeOpts({ action: "right-click" }, refOrOpts);
        return callTool("browser", args);
      },
      hover(refOrOpts, opts) {
        const args = isRef(refOrOpts)
          ? mergeOpts({ action: "hover", ref: refOrOpts }, opts)
          : mergeOpts({ action: "hover" }, refOrOpts);
        return callTool("browser", args);
      },
      fill(refOrOpts, value, opts) {
        const args = isRef(refOrOpts)
          ? mergeOpts({ action: "type", ref: refOrOpts, text: value }, opts)
          : mergeOpts({ action: "type" }, refOrOpts);
        return callTool("browser", args);
      },
      type(refOrOpts, value, opts) {
        const args = isRef(refOrOpts)
          ? mergeOpts({ action: "type", ref: refOrOpts, text: value }, opts)
          : mergeOpts({ action: "type" }, refOrOpts);
        return callTool("browser", args);
      },
      press(refOrOpts, key, opts) {
        const args = isRef(refOrOpts)
          ? mergeOpts({ action: "press", ref: refOrOpts, key }, opts)
          : mergeOpts({ action: "press" }, refOrOpts);
        return callTool("browser", args);
      },
      select(refOrOpts, value, opts) {
        const args = isRef(refOrOpts)
          ? mergeOpts({ action: "select", ref: refOrOpts, value }, opts)
          : mergeOpts({ action: "select" }, refOrOpts);
        return callTool("browser", args);
      },
      scroll(refOrOpts, deltaY, opts) {
        const args = isRef(refOrOpts)
          ? mergeOpts({ action: "scroll", ref: refOrOpts, deltaY }, opts)
          : mergeOpts({ action: "scroll" }, refOrOpts);
        return callTool("browser", args);
      },
      drag(refOrOpts, to, opts) {
        const args = isRef(refOrOpts)
          ? mergeOpts({ action: "drag", ref: refOrOpts, to }, opts)
          : mergeOpts({ action: "drag" }, refOrOpts);
        return callTool("browser", args);
      },
      screenshot(opts) {
        return callTool("browser", mergeOpts({ action: "screenshot" }, opts));
      },
      'fetch': function (urlOrOpts, opts) {
        return callTool("browser", typeof urlOrOpts === "string"
          ? mergeOpts({ action: "fetch", url: urlOrOpts }, opts)
          : mergeOpts({ action: "fetch" }, urlOrOpts));
      },
      download(urlOrOpts, saveTo, opts) {
        const args =
          typeof urlOrOpts === "string"
            ? mergeOpts({ action: "download", url: urlOrOpts, saveTo }, opts)
            : mergeOpts({ action: "download" }, urlOrOpts);
        return callTool("browser", args);
      },
      navigate(actionOrOpts, opts) {
        const args =
          typeof actionOrOpts === "string"
            ? mergeOpts({ action: actionOrOpts }, opts)
            : mergeOpts({}, actionOrOpts);
        return callTool("browser", args);
      },
      wait(textOrOpts, opts) {
        const args =
          typeof textOrOpts === "string"
            ? mergeOpts({ action: "wait", text: textOrOpts }, opts)
            : mergeOpts({ action: "wait" }, textOrOpts);
        return callTool("browser", args);
      },
      tabs() {
        return callTool("browser", { action: "list" });
      },
    },
    "browser",
  );

  const machine = freezeNamespace(
    {
      start(opts) {
        return callTool("machine", mergeOpts({ action: "start" }, opts));
      },
      run(machineOrOpts, command, opts) {
        const args =
          typeof machineOrOpts === "string"
            ? mergeOpts({ action: "run", machine: machineOrOpts, command }, opts)
            : mergeOpts({ action: "run" }, machineOrOpts);
        return callTool("machine", args);
      },
    },
    "machine",
  );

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
      if (matcher.value !== undefined && !matchesField(node.value, matcher.value)) return false;
      if (matcher.ref !== undefined && !matchesField(node.ref, matcher.ref)) return false;
      if (matcher.text !== undefined) {
        if (!matchesField(node.label, matcher.text) && !matchesField(node.value, matcher.text)) return false;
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
    const base =
      surfaceOrOpts && typeof surfaceOrOpts === "object" && surfaceOrOpts.disableDiffing !== undefined
        ? { action: "read", app: appId }
        : { action: "read", app: appId, disableDiffing: true };
    return mergeOpts(base, surfaceOrOpts);
  }

  async function readStructured(args) {
    if (typeof __computerStructured === "function") {
      const out = await __computerStructured(args);
      const text = out && typeof out.text === "string" ? out.text : "";
      const details = out && out.details && typeof out.details === "object" ? out.details : null;
      return details
        ? Object.assign({ text }, details, { nodes: Array.isArray(details.nodes) ? details.nodes : parseNodes(text) })
        : { text, nodes: parseNodes(text) };
    }
    const raw = await callTool("computer", args);
    const text = typeof raw === "string" ? raw : String(raw);
    return { text, nodes: parseNodes(text) };
  }

  function isBareRef(value) {
    return typeof value === "string" && /^e\d+$/.test(value);
  }

  function isComputerRef(value) {
    return typeof value === "string" && /^(?:@[A-Za-z0-9_-]+:)?e\d+$/.test(value);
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
      if (value.length === 1 && isNodeObject(value[0])) {
        return value[0].ref;
      }
      throw new TypeError(
        verb + "() received an array of " + value.length + " items (for example from find()); pass match[0] or match[0].ref instead.",
      );
    }
    return isNodeObject(value) ? value.ref : value;
  }

  function liftPointOpts(value) {
    if (!value || typeof value !== "object" || Array.isArray(value)) return value;
    if (isPointLike(value) && value.point === undefined) {
      const { x, y, ...rest } = value;
      return Object.assign({ point: { x, y } }, rest);
    }
    return value;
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
      return normalizeArgModifiers(mergeOpts(appBase, refOrKeyOrOpts));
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

  function buildDragArgs(appId, from, toRefOrPoint, opts) {
    from = unwrapNodeTarget(from, "drag");
    toRefOrPoint = toRefOrPoint !== undefined ? unwrapNodeTarget(toRefOrPoint, "drag") : toRefOrPoint;
    if (from === undefined || from === null) {
      throw new TypeError("drag() received undefined/null source target (check that find() matched an element).");
    }
    const base = pointerTarget("drag", appId, from);
    if (isPointLike(from) && from.point === undefined) {
      const { x, y, ...fromRest } = from;
      const dest =
        typeof toRefOrPoint === "string"
          ? { toRef: toRefOrPoint }
          : isPointLike(toRefOrPoint)
            ? { toPoint: { x: toRefOrPoint.x, y: toRefOrPoint.y } }
            : toRefOrPoint && typeof toRefOrPoint === "object" && toRefOrPoint.point
              ? { toPoint: toRefOrPoint.point }
              : {};
      return mergeOpts(Object.assign(base, { point: { x, y } }, fromRest, dest), opts);
    }
    if (!("ref" in base)) {
      return mergeOpts(base, typeof from === "string" ? liftPointOpts(toRefOrPoint) : liftPointOpts(from));
    }
    const dest =
      typeof toRefOrPoint === "string"
        ? { toRef: toRefOrPoint }
        : toRefOrPoint && typeof toRefOrPoint === "object"
          ? { toPoint: toRefOrPoint.point ?? toRefOrPoint }
          : {};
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
    return mergeOpts(base, refOrOpts);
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
    return mergeOpts(base, refOrAppOrOpts);
  }

  function makeAppHandle(appId) {
    if (typeof appId !== "string" || appId.trim() === "") {
      throw new TypeError("computer.getApp(app) requires a non-empty bundle id or app name.");
    }
    return freezeNamespace(
      {
        id: appId,
        open(opts) {
          return callTool("computer", mergeOpts({ action: "open", app: appId }, opts));
        },
        listWindows(opts) {
          return callTool("computer", mergeOpts({ action: "windows", app: appId }, opts));
        },
        read(surfaceOrOpts, extraOpts) {
          return callTool("computer", buildReadArgs(appId, surfaceOrOpts, extraOpts));
        },
        readNodes(surfaceOrOpts, extraOpts) {
          return readStructured(buildReadArgs(appId, surfaceOrOpts, extraOpts));
        },
        async find(matcher, surfaceOrOpts, extraOpts) {
          const data = await readStructured(buildReadArgs(appId, surfaceOrOpts, extraOpts));
          return data.nodes.filter((n) => matchNode(n, matcher));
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
          return callTool("computer", buildTextInputArgs("type", appId, refOrTextOrOpts, textOrOpts, opts));
        },
        paste(refOrTextOrOpts, textOrOpts, opts) {
          return callTool("computer", buildTextInputArgs("paste", appId, refOrTextOrOpts, textOrOpts, opts));
        },
        press(refOrKeyOrOpts, keyOrOpts, maybeOpts) {
          return callTool("computer", buildPressArgs(appId, refOrKeyOrOpts, keyOrOpts, maybeOpts));
        },
        select(refOrOpts, value, opts) {
          return callTool("computer", buildSimpleRefArgs("select", appId, refOrOpts, "value", value, opts));
        },
        selectText(refOrOpts, text, opts) {
          return callTool("computer", buildSelectTextArgs(appId, refOrOpts, text, opts));
        },
        setFrame(bounds, opts) {
          return callTool("computer", buildSetFrameArgs(appId, bounds, opts));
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
          return callTool("computer", mergeOpts({ action: "wait", app: appId }, valueOrMs));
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
      listApps() {
        return callTool("computer", { action: "apps" });
      },
      getApp(appId) {
        return makeAppHandle(appId);
      },
      open(appId, opts) {
        return callTool("computer", mergeOpts({ action: "open", app: appId }, opts));
      },
      listWindows(appId, opts) {
        return callTool("computer", mergeOpts({ action: "windows", app: appId }, opts));
      },
      read(appId, surfaceOrOpts, extraOpts) {
        return callTool("computer", buildReadArgs(appId, surfaceOrOpts, extraOpts));
      },
      readNodes(appId, surfaceOrOpts, extraOpts) {
        return readStructured(buildReadArgs(appId, surfaceOrOpts, extraOpts));
      },
      async find(appId, matcher, surfaceOrOpts, extraOpts) {
        const data = await readStructured(buildReadArgs(appId, surfaceOrOpts, extraOpts));
        return data.nodes.filter((n) => matchNode(n, matcher));
      },
      parseNodes,
      click(refOrAppOrOpts, opts, maybeOpts) {
        return callTool("computer", buildPointerArgs("click", null, refOrAppOrOpts, opts, maybeOpts));
      },
      hover(refOrAppOrOpts, opts, maybeOpts) {
        return callTool("computer", buildPointerArgs("hover", null, refOrAppOrOpts, opts, maybeOpts));
      },
      drag(from, toRefOrPoint, opts) {
        return callTool("computer", buildDragArgs(null, from, toRefOrPoint, opts));
      },
      type(refOrAppOrOpts, text, opts, maybeOpts) {
        return callTool("computer", buildTextInputArgs("type", null, refOrAppOrOpts, text, opts, maybeOpts));
      },
      paste(refOrAppOrOpts, text, opts, maybeOpts) {
        return callTool("computer", buildTextInputArgs("paste", null, refOrAppOrOpts, text, opts, maybeOpts));
      },
      press(refOrKeyOrOpts, keyOrOpts, maybeOpts, fourthOpts) {
        return callTool("computer", buildPressArgs(null, refOrKeyOrOpts, keyOrOpts, maybeOpts, fourthOpts));
      },
      select(refOrOpts, value, opts, maybeOpts) {
        return callTool("computer", buildSimpleRefArgs("select", null, refOrOpts, "value", value, opts, maybeOpts));
      },
      selectText(refOrAppOrOpts, textOrOpts, opts, fourthOpts) {
        return callTool("computer", buildSelectTextArgs(null, refOrAppOrOpts, textOrOpts, opts, fourthOpts));
      },
      setFrame(appOrBounds, boundsOrOpts, opts) {
        return callTool("computer", buildSetFrameArgs(null, appOrBounds, boundsOrOpts, opts));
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
        return callTool("computer", mergeOpts({ action: "screenshot", app: appId }, opts));
      },
      foreground(appId, opts) {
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

  return Object.freeze({ browser, web, machine, computer });
})(tools);
