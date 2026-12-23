const STANDALONE_IMG_RE = /<p>\s*<img\b((?:"[^"]*"|'[^']*'|[^>"'])*?)\s*\/?>\s*<\/p>/g;
const SVG_OPEN_TAG_RE = /<svg\b((?:"[^"]*"|'[^']*'|[^>"'])*)>/;
const SRC_ATTR_RE = /\bsrc="\/assets\/([a-z0-9][a-z0-9-]*\.svg)"/;
const ALT_ATTR_RE = /\balt="([^"]*)"/;

function escapeAttr(value) {
  return value.replaceAll("<", "&lt;").replaceAll(">", "&gt;");
}

function prepareInlineSvg(svgSource, escapedAlt) {
  let svg = svgSource
    .replace(/^\uFEFF/, "")
    .replace(/<\?xml[\s\S]*?\?>/g, "")
    .replace(/<!--[\s\S]*?-->/g, "")
    .replace(/<style\b[^>]*>[\s\S]*?<\/style>/gi, "")
    .trim();

  svg = svg.replace(SVG_OPEN_TAG_RE, (fullMatch, attrs) => {
    let nextAttrs = attrs;
    if (!/\brole=/.test(nextAttrs)) {
      nextAttrs += ' role="img"';
    }
    if (escapedAlt) {
      nextAttrs = nextAttrs
        .replace(/\s*\baria-label="[^"]*"/, "")
        .replace(/\s*\baria-labelledby="[^"]*"/, "");
      nextAttrs += ` aria-label="${escapeAttr(escapedAlt)}"`;
    }
    if (/\bclass="/.test(nextAttrs)) {
      nextAttrs = nextAttrs.replace(/\bclass="([^"]*)"/, (_, cls) =>
        cls.split(/\s+/).includes("kleya-svg") ? `class="${cls}"` : `class="${cls} kleya-svg"`,
      );
    } else {
      nextAttrs += ' class="kleya-svg"';
    }
    return `<svg${nextAttrs}>`;
  });

  return `<figure class="kleya-diagram not-content">${svg}</figure>`;
}

/**
 * Replace standalone `<p><img src="/assets/<name>.svg" alt="..."></p>` paragraphs in
 * rendered Starlight HTML with frameless inline `<figure class="kleya-diagram"><svg>`
 * elements so diagrams inherit dark/light theme tokens directly while canonical docs
 * and raw `.md` endpoints remain clean Markdown.
 *
 * `svgSources` maps each SVG file name to its source text. The caller supplies it because
 * this module is bundled during `astro build`, where paths relative to it do not resolve.
 */
export function inlineDiagramSvgs(html, svgSources) {
  return html.replace(STANDALONE_IMG_RE, (fullMatch, attrs) => {
    const srcMatch = attrs.match(SRC_ATTR_RE);
    if (!srcMatch) {
      return fullMatch;
    }
    const fileName = srcMatch[1];
    const altMatch = attrs.match(ALT_ATTR_RE);
    const escapedAlt = altMatch ? altMatch[1].trim() : "";
    if (!Object.hasOwn(svgSources, fileName)) {
      throw new Error(`inline-diagrams: no SVG source for "/assets/${fileName}"`);
    }
    return prepareInlineSvg(svgSources[fileName], escapedAlt);
  });
}
