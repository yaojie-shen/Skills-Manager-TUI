/** Generate the GitHub wiki from the user guide. The wiki is a one-way copy:
 * every run rewrites the pages from site/src/content/docs.
 * Usage: node scripts/build-wiki.mjs OUTPUT_DIRECTORY
 *
 * Wiki pages live in one flat namespace and take their title from the file
 * name, so each guide page is named after its frontmatter title. Content that
 * only Starlight understands is converted to GitHub Markdown; anything the
 * converter does not know about fails the build instead of being published.
 */
import { mkdirSync, readFileSync, readdirSync, writeFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const site = fileURLToPath(new URL('../', import.meta.url));
const repository = 'https://github.com/yaojie-shen/Skills-Manager-TUI';
const docsSite = 'https://yaojie-shen.github.io/Skills-Manager-TUI/';
const captures = JSON.parse(readFileSync(resolve(site, 'src/generated/tui-captures.json'), 'utf8'));

/** Groups and page order of the docs sidebar in astro.config.mjs; a test keeps the two in step. */
export const sidebar = [
  { label: { en: 'Start here', 'zh-cn': '从这里开始' }, slugs: ['index', 'installation', 'quickstart'] },
  { label: { en: 'Your workflow', 'zh-cn': '日常工作流' }, slugs: ['library', 'deployment', 'tags-presets', 'updates', 'health', 'sync'] },
  { label: { en: 'Reference', 'zh-cn': '参考手册' }, slugs: ['configuration', 'reference', 'troubleshooting'] },
];

export const locales = {
  en: {
    dir: 'guide',
    path: '/guide/',
    name: 'English',
    intro: 'Skills Manager keeps Agent Skills in one local Library and links them to configured agent directories from the terminal.',
    site: 'The same guide is published with color screen captures on the [documentation site](URL).',
    capture: ' ([Color version on the documentation site](URL))',
    footer: 'This wiki is generated from [`site/src/content/docs`](SOURCE) in the main repository, and edits made here are overwritten. Read the guide on the [documentation site](URL).',
  },
  'zh-cn': {
    dir: 'zh-cn/guide',
    path: '/zh-cn/guide/',
    name: '简体中文',
    intro: 'Skills Manager 将 Agent Skills 保存在一个本地 Library 中，并通过终端链接到已配置的 Agent 目录。',
    site: '同一份指南也发布在[文档站点](URL)，其中的终端截图为彩色。',
    capture: '（[文档站点上的彩色版本](URL)）',
    footer: '本 Wiki 由主仓库中的 [`site/src/content/docs`](SOURCE) 生成，在此处所做的修改会被覆盖。请在[文档站点](URL)阅读指南。',
  },
};
const guideUrl = (locale) => new URL(locales[locale].path.slice(1), docsSite).href;
const fill = (text, url) => text.replace('URL', url).replace('SOURCE', `${repository}/tree/main/site/src/content/docs`);
const italic = (text) => `*${text.replace(/[\\*_]/g, '\\$&')}*`;

// Starlight aside types and the GitHub alerts that carry the same weight.
const alerts = { note: 'NOTE', tip: 'TIP', caution: 'WARNING', danger: 'CAUTION' };

// Nerd Font glyphs in the captures, each replaced by one plain cell so the grid
// stays aligned. Badge caps use the outlines the TUI itself draws for dimmed
// badges (src/tui/widgets.rs). Icons become blank: the TUI's text icon mode
// drops the scope and local-folder icons and spells the Git icon as a word,
// which would not fit in its single cell.
const glyphs = {
  '\u{e0b6}': '(', '\u{e0b4}': ')', '\u{e0ba}': '/', '\u{e0bc}': '/',
  '\u{f024b}': ' ', '\u{f02a2}': ' ', '\u{f02dc}': ' ',
};
const privateUse = /[\u{e000}-\u{f8ff}\u{f0000}-\u{ffffd}\u{100000}-\u{10fffd}]/u;

/** One capture frame as plain text rows. */
export function captureText(name) {
  const frame = captures.frames[name];
  if (!frame) throw new Error(`Unknown TUI capture "${name}"`);
  return frame.rows.map((row) => {
    const text = [...row.map((run) => run.text).join('')].map((char) => glyphs[char] ?? char).join('');
    const unknown = text.match(privateUse);
    if (unknown) {
      throw new Error(`Capture "${name}" uses U+${unknown[0].codePointAt(0).toString(16).toUpperCase()}; add a plain replacement`);
    }
    return text.trimEnd();
  });
}

/** Wiki page name for a title: the wiki shows hyphens in file names as spaces. */
function pageName(title, file) {
  if (/[\\/:*?"<>|()[\]#%-]/.test(title) || title.startsWith('_') || /^home$/i.test(title)) {
    throw new Error(`${file}: title "${title}" cannot be used as a wiki page name`);
  }
  return title.replaceAll(' ', '-');
}

function frontmatter(text, file) {
  const match = /^---\r?\n([\s\S]*?)\r?\n---\r?\n/.exec(text);
  if (!match) throw new Error(`${file}: missing frontmatter`);
  const data = {};
  for (const line of match[1].split(/\r?\n/)) {
    const field = /^(\w+):\s*(.*)$/.exec(line);
    if (field) data[field[1]] = field[2].startsWith('"') ? JSON.parse(field[2]) : field[2].replace(/^'(.*)'$/, '$1');
  }
  if (!data.title) throw new Error(`${file}: frontmatter has no title`);
  return { data, body: text.slice(match[0].length), offset: match[0].split('\n').length - 1 };
}

/** Rewrite a link target relative to the docs-site page at `from`. */
function rewriteLink(href, from, pages, where) {
  if (href.startsWith('#') || /^[a-z][a-z0-9+.-]*:|^\/\//i.test(href)) return href;
  const url = new URL(href, `https://docs.invalid${from}`);
  const path = url.pathname.endsWith('/') ? url.pathname : `${url.pathname}/`;
  const hash = href.includes('#') ? href.slice(href.indexOf('#')) : ''; // as written, not percent-encoded
  if (pages.has(path)) return pages.get(path) + hash;
  if (path === '/' || path === '/zh-cn/') return new URL(path.slice(1), docsSite).href + hash;
  throw new Error(`${where}: link "${href}" does not point to a guide page`);
}

/** Convert one guide page's Markdown/MDX to GitHub wiki Markdown. */
export function convertPage(text, { file, path, locale, pages }) {
  const { data, body, offset } = frontmatter(text, file);
  const out = data.description ? [italic(data.description), ''] : [];
  let fence = null;
  let aside = false;
  for (const [index, line] of body.split(/\r?\n/).entries()) {
    const where = `${file}:${offset + index + 1}`;
    const emit = (...lines) => out.push(...lines.map((item) => (aside ? (item ? `> ${item}` : '>') : item)));
    if (fence) {
      if (line.trim().startsWith(fence) && !line.trim().slice(fence.length).replaceAll(fence[0], '')) fence = null;
      emit(line);
      continue;
    }
    const opening = /^\s*(`{3,}|~{3,})/.exec(line);
    if (opening) {
      fence = opening[1];
      emit(line);
      continue;
    }
    if (/^import DocsTuiCapture from '[./]+components\/DocsTuiCapture\.astro';$/.test(line)) continue;
    if (/^\s*<DocsTuiCapture/.test(line)) {
      const capture = /^<DocsTuiCapture((?:\s+\w+="[^"]*")+)\s*\/>\s*$/.exec(line);
      const attrs = Object.fromEntries([...(capture?.[1] ?? '').matchAll(/(\w+)="([^"]*)"/g)].map((m) => [m[1], m[2]]));
      if (!Object.hasOwn(captures.frames, attrs.frame) || !attrs.caption) {
        throw new Error(`${where}: DocsTuiCapture must be unindented on one line with a known frame and a caption`);
      }
      const color = new URL(path.slice(1), docsSite).href;
      emit('```text', ...captureText(attrs.frame), '```', '', `${italic(attrs.caption)}${fill(locales[locale].capture, color)}`, '');
      continue;
    }
    const open = /^:::(\w+)(?:\[(.*)\])?\s*$/.exec(line);
    if (open) {
      if (aside || !alerts[open[1]]) throw new Error(`${where}: unsupported aside "${line}"`);
      out.push(`> [!${alerts[open[1]]}]`);
      aside = true;
      if (open[2]) emit(`**${open[2]}**`);
      continue;
    }
    if (/^:::\s*$/.test(line) && aside) {
      aside = false;
      out.push(''); // end the alert, so the next paragraph is not pulled into it
      continue;
    }
    const prose = line.replace(/`+[^`]*`+/g, '');
    if (/^(import|export)\s|^:::|<[A-Z]|\{\/\*/.test(prose.trim()) || (file.endsWith('.mdx') && prose.includes('{'))) {
      throw new Error(`${where}: "${line.trim()}" is not GitHub Markdown; teach build-wiki.mjs how to convert it`);
    }
    if (/^(\s*(>|[-*+]\s|\d+[.)]\s))*\s*\[[^\]]*\]:/.test(prose)) throw new Error(`${where}: use an inline link instead of a reference definition`);
    if (!line.trim() && (out.at(-1) === '' || !out.length)) continue;
    const linked = line.split(/(`+[^`]*`+)/).map((part, i) => (i % 2 ? part : part.replace(/\]\(([^)]*\)?)/g, (_, target) => {
      const link = /^(\S+)(\s+"[^"]*")?\)$/.exec(target);
      if (!link) throw new Error(`${where}: link "(${target}" must be a target with an optional "title" on one line`);
      return `](${rewriteLink(link[1], path, pages, where)}${link[2] ?? ''})`;
    }))).join('');
    emit(linked);
  }
  if (fence || aside) throw new Error(`${file}: unclosed ${fence ? 'code fence' : 'aside'}`);
  while (out.at(-1) === '') out.pop();
  return `${out.join('\n')}\n`;
}

/** All wiki files as a Map of file name to content. */
export function buildWiki() {
  const pages = new Map(); // docs-site path -> wiki page name
  const sources = [];
  const names = new Set();
  for (const [locale, { dir, path }] of Object.entries(locales)) {
    const files = readdirSync(resolve(site, 'src/content/docs', dir)).filter((file) => /\.mdx?$/.test(file));
    const slugs = sidebar.flatMap((group) => group.slugs);
    const found = files.map((file) => file.replace(/\.mdx?$/, ''));
    if (found.length !== slugs.length || !slugs.every((slug) => found.includes(slug))) {
      throw new Error(`${dir}: pages [${found.sort()}] do not match the sidebar [${[...slugs].sort()}]`);
    }
    for (const file of files) {
      const slug = file.replace(/\.mdx?$/, '');
      const source = `src/content/docs/${dir}/${file}`;
      const text = readFileSync(resolve(site, source), 'utf8');
      const name = pageName(frontmatter(text, source).data.title, source);
      if (names.has(name.toLowerCase())) throw new Error(`${source}: wiki page name "${name}" is already used`);
      names.add(name.toLowerCase());
      const pagePath = slug === 'index' ? path : `${path}${slug}/`;
      pages.set(pagePath, name);
      sources.push({ text, file: source, path: pagePath, locale });
    }
  }

  const wiki = new Map();
  for (const source of sources) {
    wiki.set(`${pages.get(source.path)}.md`, convertPage(source.text, { ...source, pages }));
  }
  const link = (locale, slug) => {
    const name = pages.get(slug === 'index' ? locales[locale].path : `${locales[locale].path}${slug}/`);
    return `[${name.replaceAll('-', ' ')}](${name})`;
  };

  const home = [];
  const nav = ['**[Home](Home)**'];
  for (const [locale, text] of Object.entries(locales)) {
    home.push(`## ${text.name}`, '', text.intro, '', ...sidebar[0].slugs.map((slug) => `- ${link(locale, slug)}`), '', fill(text.site, guideUrl(locale)), '');
    nav.push('', `### ${text.name}`);
    for (const group of sidebar) nav.push('', `**${group.label[locale]}**`, '', ...group.slugs.map((slug) => `- ${link(locale, slug)}`));
  }
  wiki.set('Home.md', `${home.join('\n').trimEnd()}\n`);
  wiki.set('_Sidebar.md', `${nav.join('\n')}\n`);
  wiki.set('_Footer.md', `${Object.entries(locales).map(([locale, text]) => fill(text.footer, guideUrl(locale))).join('\n\n')}\n`);
  return wiki;
}

if (process.argv[1] === fileURLToPath(import.meta.url)) {
  const target = process.argv[2];
  if (!target) {
    console.error('Usage: node scripts/build-wiki.mjs OUTPUT_DIRECTORY');
    process.exit(2);
  }
  mkdirSync(target, { recursive: true });
  for (const [file, content] of buildWiki()) writeFileSync(resolve(target, file), content);
}
