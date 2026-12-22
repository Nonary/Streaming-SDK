import { NodeTypes, parse } from "@vue/compiler-dom";

// Keep the layout limits and key grammar aligned with the SDK's settings::Schema.
const MAX_FIELDS = 64;
const MAX_COMPONENTS = 128;
const MAX_LEVELS = 8;
const MAX_SCHEMA_BYTES = 64 * 1024;
const KEY = /^[a-z][a-z0-9_]{0,63}$/;
const WHITESPACE = /^[ \t\r\n\f]*$/;

export function compileSettingsVue(source, { keys, filename = "Settings.vue" }) {
  function fail(node, message) {
    const start = node?.loc?.start;
    const location = start ? `${filename}:${start.line}:${start.column}` : filename;
    throw new Error(`${location}: ${message}`);
  }

  if (!Array.isArray(keys) || keys.length === 0 || keys.length > MAX_FIELDS) {
    fail(null, `Provide 1 to ${MAX_FIELDS} declared setting keys`);
  }
  const unbound = new Set(keys);
  for (const key of keys) {
    if (typeof key !== "string" || !KEY.test(key) || key === "constructor" || key === "prototype") {
      fail(null, `Invalid declared setting key ${JSON.stringify(key)}`);
    }
  }
  if (unbound.size !== keys.length) {
    fail(null, "Declared setting keys must be unique");
  }

  // The Vue parser preserves all top-level blocks in SFC mode. Inspect the
  // syntax tree directly and emit data for the host-owned settings controls.
  const root = parse(source, {
    parseMode: "sfc",
    comments: true,
    whitespace: "preserve",
    onError: (error) => fail(error, error.message),
  });
  let componentCount = 0;

  function content(node, start, end) {
    const children = [];
    let cursor = start;
    for (const child of node.children) {
      if (!WHITESPACE.test(source.slice(cursor, child.loc.start.offset))) {
        fail(child, "Unsupported markup in settings template");
      }
      cursor = child.loc.end.offset;
      if (child.type === NodeTypes.COMMENT && child.loc.source.startsWith("<!--")) {
        continue;
      }
      if (child.type === NodeTypes.TEXT && child.loc.source.includes("<")) {
        fail(child, "Use &lt; for a literal less-than sign");
      }
      children.push(child);
    }
    if (!WHITESPACE.test(source.slice(cursor, end))) {
      fail(node, "Unsupported markup in settings template");
    }
    return children;
  }

  function body(node) {
    let cursor = node.loc.start.offset + node.tag.length + 1;
    for (const prop of node.props) {
      const gap = source.slice(cursor, prop.loc.start.offset);
      if (!gap || !WHITESPACE.test(gap)) {
        fail(node, `Unsupported attribute on <${node.tag}>`);
      }
      cursor = prop.loc.end.offset;
    }
    // Vue handles v-pre internally and elides it from props. Check the
    // opening tag spans so syntax omitted by the parser is rejected.
    const openingEnd = /^[ \t\r\n\f]*(\/?>)/.exec(source.slice(cursor, node.loc.end.offset));
    if (!openingEnd) {
      fail(node, `Unsupported attribute on <${node.tag}>`);
    }
    if (openingEnd[1] === "/>") {
      return [];
    }
    const end = source.lastIndexOf("</", node.loc.end.offset - 1);
    return content(node, cursor + openingEnd[0].length, end);
  }

  function meaningful(children) {
    return children.filter((child) => child.type !== NodeTypes.TEXT || !WHITESPACE.test(child.loc.source));
  }

  function literal(node, value, label, max, controls) {
    if (value === undefined || !value.trim() || [...value].length > max || controls.test(value)) {
      fail(node, `${label} must be literal text with 1 to ${max} characters`);
    }
    return value;
  }

  function compileChildren(parent, children, level) {
    const elements = meaningful(children);
    if (elements.length === 0) {
      fail(parent, `<${parent.tag}> requires at least one settings component`);
    }
    if (level > MAX_LEVELS) {
      fail(parent, `Settings layouts support up to ${MAX_LEVELS} component levels`);
    }
    return elements.map((node) => {
      if (++componentCount > MAX_COMPONENTS) {
        fail(node, `Settings layouts support up to ${MAX_COMPONENTS} components`);
      }
      if (node.type !== NodeTypes.ELEMENT) {
        fail(node, "Expected a SettingsSection, SettingsText or SettingsField component");
      }
      const [prop] = node.props;
      switch (node.tag) {
        case "SettingsSection": {
          if (node.props.length > 1 || (prop && (prop.type !== NodeTypes.ATTRIBUTE || prop.name !== "title"))) {
            fail(node, "SettingsSection accepts only an optional literal title attribute");
          }
          const section = { kind: "group" };
          if (prop) {
            section.title = literal(prop, prop.value?.content, "Section title", 128, /[\x00-\x1f\x7f-\x9f]/);
          }
          section.children = compileChildren(node, body(node), level + 1);
          return section;
        }
        case "SettingsText": {
          const children = body(node);
          if (prop || children.some((child) => child.type !== NodeTypes.TEXT)) {
            fail(node, "SettingsText accepts only literal text");
          }
          const value = children.map((child) => child.content).join("").trim();
          const text = literal(node, value, "SettingsText", 1024, /[\x00-\x08\x0b-\x1f\x7f-\x9f]/);
          return { kind: "text", text };
        }
        case "SettingsField": {
          const model = prop?.exp?.content.trim();
          if (node.props.length !== 1 || prop.rawName !== "v-model"
            || !model?.startsWith("settings.") || !KEY.test(model.slice("settings.".length))
            || meaningful(body(node)).length) {
            fail(node, 'SettingsField requires v-model="settings.key" and an empty body');
          }
          const key = model.slice("settings.".length);
          if (!unbound.delete(key)) {
            fail(prop, `Setting "${key}" is undeclared or already bound`);
          }
          return { kind: "field", key };
        }
        default:
          fail(node, `Unsupported component <${node.tag}>`);
      }
    });
  }

  const blocks = meaningful(content(root, 0, source.length));
  const [template] = blocks;
  if (blocks.length !== 1 || template.type !== NodeTypes.ELEMENT || template.tag !== "template") {
    fail(template, "A settings SFC must contain exactly one <template> block");
  }
  if (template.props.length) {
    fail(template, "The <template> block accepts no attributes");
  }
  const components = compileChildren(template, body(template), 1);
  if (unbound.size) {
    fail(template, `Missing SettingsField for ${[...unbound].join(", ")}`);
  }
  if (Buffer.byteLength(JSON.stringify(components)) > MAX_SCHEMA_BYTES) {
    fail(template, "Settings layout exceeds the 64 KiB schema size limit");
  }
  return components;
}
