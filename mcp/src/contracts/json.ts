export type Json = null | boolean | number | string | Json[] | { [key: string]: Json };
/** A value an op takes or an event carries: JSON as it crosses the wire, read-only, with absent fields allowed. */
export type WireValue =
  | null
  | boolean
  | number
  | string
  | readonly WireValue[]
  | { readonly [key: string]: WireValue | undefined };
export interface JsonSchema {
  readonly [key: string]: Json;
}

interface MutableSchema {
  [key: string]: Json;
}

export const isJsonObject = (value: Json | undefined): value is MutableSchema =>
  typeof value === 'object' && value !== null && !Array.isArray(value);

function dedupeSchemas(list: readonly Json[]): Json[] {
  const seen = new Set<string>();
  const out: Json[] = [];
  for (const item of list) {
    const key = JSON.stringify(item);
    if (!seen.has(key)) {
      seen.add(key);
      out.push(item);
    }
  }
  return out;
}

function mergePropertySchemas(a: Json, b: Json): Json {
  if (JSON.stringify(a) === JSON.stringify(b)) return a;
  if (isJsonObject(a) && isJsonObject(b) && a.type === 'string' && b.type === 'string') {
    const aEnum = Array.isArray(a.enum) ? a.enum : typeof a.const === 'string' ? [a.const] : null;
    const bEnum = Array.isArray(b.enum) ? b.enum : typeof b.const === 'string' ? [b.const] : null;
    if (aEnum && bEnum) {
      const merged = dedupeSchemas([...aEnum, ...bEnum]);
      return {
        type: 'string',
        enum: merged,
        ...(typeof a.description === 'string'
          ? { description: a.description }
          : typeof b.description === 'string'
            ? { description: b.description }
            : {}),
      };
    }
  }
  const branches = dedupeSchemas([
    ...(isJsonObject(a) && Array.isArray(a.anyOf) ? a.anyOf : [a]),
    ...(isJsonObject(b) && Array.isArray(b.anyOf) ? b.anyOf : [b]),
  ]);
  return branches.length === 1 ? branches[0]! : { anyOf: branches };
}

function normalizeNode(node: Json): Json {
  if (Array.isArray(node)) return node.map(normalizeNode);
  if (!isJsonObject(node)) return node;

  const out: MutableSchema = {};
  for (const [k, v] of Object.entries(node)) {
    if (k === 'prefixItems') continue;
    out[k] = normalizeNode(v);
  }

  // JSON Schema 2020-12 `prefixItems` (emitted by Effect Schema.Tuple / NonEmptyArray) is rejected by
  // OpenAPI-3.0-based providers like Gemini unless `items` is present and `prefixItems` is removed.
  if (Array.isArray(node.prefixItems) && node.prefixItems.length > 0) {
    const existingItems = isJsonObject(out.items) ? out.items : undefined;
    const normalizedPrefix = node.prefixItems.map(normalizeNode);
    const mergedPrefix = normalizedPrefix.reduce((acc, cur) => mergePropertySchemas(acc, cur));
    out.items = existingItems ? mergePropertySchemas(existingItems, mergedPrefix) : mergedPrefix;
  }

  if (out.type === 'array' && !isJsonObject(out.items)) {
    out.items = { type: 'string' };
  }

  if (Array.isArray(out.anyOf)) {
    const unique = dedupeSchemas(out.anyOf);
    if (unique.length === 1 && isJsonObject(unique[0])) {
      delete out.anyOf;
      Object.assign(out, unique[0]);
    } else {
      out.anyOf = unique;
    }
  }

  return out;
}

/**
 * Normalizes a tool's parameter schema to a provider-portable JSON Schema subset accepted by
 * Anthropic, OpenAI, and Gemini (`type: "object"` root with `properties`, no top-level `not` or
 * `anyOf`, no `prefixItems`, and `items` on every array).
 */
export function normalizeToolSchema(schema: JsonSchema | undefined): JsonSchema {
  if (!isJsonObject(schema)) return { type: 'object', properties: {} };
  // Empty `Schema.Struct({})` or `Schema.Unknown` may emit `{"not":{"type":"null"}}`.
  if ('not' in schema && !('type' in schema) && !('properties' in schema) && !('anyOf' in schema)) {
    return { type: 'object', properties: {} };
  }

  const normalized = normalizeNode(schema);
  if (!isJsonObject(normalized)) return { type: 'object', properties: {} };

  if (normalized.type !== 'object' && Array.isArray(normalized.anyOf)) {
    const branches = normalized.anyOf.filter(
      (b): b is MutableSchema => isJsonObject(b) && (b.type === 'object' || isJsonObject(b.properties)),
    );
    if (branches.length > 0) {
      const properties: MutableSchema = {};
      let commonRequired: string[] | undefined;
      for (const branch of branches) {
        const props = isJsonObject(branch.properties) ? branch.properties : {};
        for (const [k, v] of Object.entries(props)) {
          properties[k] = k in properties ? mergePropertySchemas(properties[k]!, v) : v;
        }
        const req = Array.isArray(branch.required)
          ? branch.required.filter((r): r is string => typeof r === 'string')
          : [];
        commonRequired = commonRequired === undefined ? req : commonRequired.filter((r) => req.includes(r));
      }
      return {
        type: 'object',
        properties,
        ...(commonRequired && commonRequired.length > 0 ? { required: commonRequired } : {}),
        ...(typeof normalized.description === 'string' ? { description: normalized.description } : {}),
      };
    }
  }

  const root: MutableSchema = { ...normalized, type: 'object' };
  delete root.not;
  if (!isJsonObject(root.properties)) root.properties = {};
  return root;
}
