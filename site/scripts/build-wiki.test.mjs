import assert from 'node:assert/strict';
import test from 'node:test';
import { mkdtempSync, readFileSync, readdirSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { spawnSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';
import { captureText, convertPage, locales, sidebar } from './build-wiki.mjs';

const site = fileURLToPath(new URL('../', import.meta.url));
const captures = JSON.parse(readFileSync(resolve(site, 'src/generated/tui-captures.json'), 'utf8'));

function generate() {
  const out = mkdtempSync(join(tmpdir(), 'skills-wiki-'));
  try {
    const result = spawnSync(process.execPath, [fileURLToPath(new URL('./build-wiki.mjs', import.meta.url)), out], { encoding: 'utf8' });
    assert.equal(result.status, 0, result.stderr);
    return new Map(readdirSync(out).map((file) => [file, readFileSync(join(out, file), 'utf8')]));
  } finally {
    rmSync(out, { recursive: true, force: true });
  }
}

/** Lines outside fenced code blocks, with inline code removed. */
function prose(markdown) {
  let fence = null;
  return markdown.split('\n').filter((line) => {
    const marker = /^\s*>?\s*(`{3,}|~{3,})/.exec(line)?.[1];
    if (marker && (!fence || marker.startsWith(fence))) fence = fence ? null : marker;
    else if (!fence) return true;
    return false;
  }).map((line) => line.replace(/`+[^`]*`+/g, ''));
}

/** GitHub's heading anchors: lower case, punctuation removed, spaces to hyphens. */
function anchors(markdown) {
  const seen = new Map();
  return new Set(prose(markdown.replace(/`/g, '')).flatMap((line) => {
    const heading = /^#{1,6}\s+(.*)$/.exec(line);
    if (!heading) return [];
    const slug = heading[1].trim().toLowerCase().replace(/[^\p{L}\p{M}\p{N}\p{Pc} -]/gu, '').replaceAll(' ', '-');
    const count = seen.get(slug) ?? 0;
    seen.set(slug, count + 1);
    return [count ? `${slug}-${count}` : slug];
  }));
}

test('wiki sidebar follows the docs sidebar in astro.config.mjs', () => {
  const config = readFileSync(resolve(site, 'astro.config.mjs'), 'utf8');
  const groups = [...config.matchAll(/label: '([^']+)', translations: \{ 'zh-CN': '([^']+)' \},\s*items: \[(.*)\],/g)];
  assert.deepEqual(groups.map((group) => ({
    label: { en: group[1], 'zh-cn': group[2] },
    slugs: [...group[3].matchAll(/page\('[^']*', '([^']+)', '[^']*'\)/g)].map((page) => page[1]),
  })), sidebar, 'keep the sidebar in build-wiki.mjs in step with astro.config.mjs');
});

test('generated wiki is plain GitHub Markdown with working page links', () => {
  const wiki = generate();
  for (const file of ['Home.md', '_Sidebar.md', '_Footer.md']) assert.ok(wiki.has(file), `missing ${file}`);
  const pages = [...wiki.keys()].filter((file) => !file.startsWith('_') && file !== 'Home.md');
  assert.equal(pages.length, 24, 'twelve guide pages in each locale');
  const sections = wiki.get('_Sidebar.md').split(/^### /m).slice(1);
  assert.deepEqual(sections.map((section) => section.split('\n')[0]), Object.values(locales).map((locale) => locale.name));
  for (const section of sections) {
    const targets = [...section.matchAll(/^- \[[^\]]+\]\(([^)]+)\)$/gm)].map((match) => match[1]);
    assert.equal(new Set(targets).size, 12, `${section.split('\n')[0]}: sidebar lists twelve pages`);
    for (const target of targets) assert.ok(pages.includes(`${target}.md`), `sidebar: ${target}`);
  }
  assert.match(wiki.get('_Footer.md'), /generated from \[`site\/src\/content\/docs`\]\(https:\/\/github\.com\/yaojie-shen\/Skills-Manager-TUI\/tree\/main\/site\/src\/content\/docs\)/);
  assert.match(wiki.get('_Footer.md'), /edits made here are overwritten/);
  assert.match(wiki.get('_Footer.md'), /https:\/\/yaojie-shen\.github\.io\/Skills-Manager-TUI\//);

  let links = 0;
  let anchored = 0;
  for (const [file, markdown] of wiki) {
    assert.doesNotMatch(markdown, /[\u{e000}-\u{f8ff}\u{f0000}-\u{10fffd}]/u, `${file}: Nerd Font glyph`);
    for (const line of prose(markdown)) {
      assert.doesNotMatch(line, /^(import|export)\s/, `${file}: ${line}`);
      assert.doesNotMatch(line, /<[A-Z]|\{\/\*/, `${file}: ${line}`);
      assert.doesNotMatch(line, /^\s*:::/, `${file}: ${line}`);
      assert.doesNotMatch(line, /^# /, `${file}: the wiki shows the page name as its title`);
      for (const [, target] of line.matchAll(/\]\(([^)\s]+)\)/g)) {
        if (/^https:\/\//.test(target)) continue;
        const [name, anchor] = target.split('#');
        const page = name ? `${name}.md` : file;
        assert.ok(wiki.has(page), `${file}: link to missing page ${target}`);
        if (anchor) {
          assert.ok(anchors(wiki.get(page)).has(anchor), `${file}: missing anchor ${target}`);
          anchored++;
        }
        links++;
      }
    }
  }
  assert.ok(links && anchored, `checked ${links} wiki links, ${anchored} with anchors`);
});

test('every guide page is converted, including TUI captures', () => {
  const wiki = generate();
  for (const locale of Object.values(locales)) {
    for (const slug of sidebar.flatMap((group) => group.slugs)) {
      const dir = resolve(site, 'src/content/docs', locale.dir);
      const file = readdirSync(dir).find((name) => name.replace(/\.mdx?$/, '') === slug);
      const text = readFileSync(resolve(dir, file), 'utf8');
      const title = /^title: "(.*)"$/m.exec(text)[1];
      const page = wiki.get(`${title.replaceAll(' ', '-')}.md`);
      assert.ok(page, `${locale.dir}/${file}: no wiki page named after "${title}"`);
      const description = JSON.parse(/^description: (".*")$/m.exec(text)[1]).replace(/[\\*_]/g, '\\$&');
      assert.ok(page.startsWith(`*${description}*\n`), `${locale.dir}/${file}: description lead`);
      for (const [, frame] of text.matchAll(/<DocsTuiCapture frame="(\w+)"/g)) {
        assert.ok(page.includes(`\`\`\`text\n${captureText(frame).join('\n')}\n\`\`\``), `${locale.dir}/${file}: ${frame} capture`);
      }
    }
  }
});

test('captures keep their grid with plain characters', () => {
  for (const name of captures.order) {
    const rows = captureText(name);
    assert.equal(rows.length, captures.height);
    for (const row of rows) assert.ok([...row].length <= captures.width, `${name}: ${row}`);
    assert.ok(rows.some((row) => [...row].length === captures.width), `${name}: full-width border rows remain`);
  }
  assert.ok(captureText('library')[9].startsWith('│    local ( enginee… ) / Backend … /  │'), 'badges and icons use plain cells');
  assert.throws(() => captureText('missing'), /Unknown TUI capture/);
});

/** Convert a test page whose body starts on line 5. */
const page = (body) => convertPage(`---\ntitle: "Test"\n---\n\n${body}\n`, {
  file: 'test.mdx', path: '/guide/test/', locale: 'en', pages: new Map([['/guide/sync/', 'Root-backup-and-sync']]),
});

test('asides become GitHub alerts and unknown MDX fails the build', () => {
  assert.equal(page(':::caution[Back up first]\nSee [sync](../sync/).\n\n```sh\nskills sync\n```\n:::'),
    '> [!WARNING]\n> **Back up first**\n> See [sync](Root-backup-and-sync).\n>\n> ```sh\n> skills sync\n> ```\n');
  assert.equal(page(':::tip\nShort.\n:::'), '> [!TIP]\n> Short.\n');
  assert.equal(page('```sh\nexport A=1\n:::\n```'), '```sh\nexport A=1\n:::\n```\n');
  assert.throws(() => page("import Other from '../Other.astro';"), /not GitHub Markdown/);
  assert.throws(() => page('<Other />'), /not GitHub Markdown/);
  assert.throws(() => page('{/* comment */}'), /not GitHub Markdown/);
  assert.throws(() => page(':::'), /not GitHub Markdown/);
  assert.throws(() => page(':::note\nopen'), /unclosed aside/);
  assert.throws(() => page('[x](../missing/)'), /does not point to a guide page/);
  assert.throws(() => page('Value {props.x} here.'), /^Error: test\.mdx:5: .*not GitHub Markdown/);
});

test('an alert ends where its aside closes', () => {
  assert.equal(page(':::note\nInside.\n:::\nOutside.'), '> [!NOTE]\n> Inside.\n\nOutside.\n');
});

test('links keep their title, and other link forms fail the build', () => {
  assert.equal(page('See [sync](../sync/#remote "Sync").'), 'See [sync](Root-backup-and-sync#remote "Sync").\n');
  assert.throws(() => page("See [sync](../sync/ 'Sync')."), /^Error: test\.mdx:5: link/);
  assert.throws(() => page('See [sync](../sync/ "Sync (root)").'), /^Error: test\.mdx:5: link/);
  assert.throws(() => page('See [sync](\n../sync/).'), /^Error: test\.mdx:5: link/);
  assert.throws(() => page('See [sync][s].\n\n[s]: ../sync/'), /^Error: test\.mdx:7: .*reference definition/);
  assert.throws(() => page('- [s]: ../sync/ "Sync"'), /^Error: test\.mdx:5: .*reference definition/);
});

test('a capture needs a frame and a caption on its own unindented line', () => {
  assert.match(page('<DocsTuiCapture frame="library" caption="The *Library* view" />'), /^```text\n[\s\S]*\n```\n\n\*The \\\*Library\\\* view\* \(\[Color version/);
  assert.match(page('<DocsTuiCapture frame="library" caption="L" />\nAfter.'), /\)\n\nAfter\.\n$/);
  assert.throws(() => page('<DocsTuiCapture caption="Library" />'), /^Error: test\.mdx:5: DocsTuiCapture/);
  assert.throws(() => page('<DocsTuiCapture frame="library" />'), /^Error: test\.mdx:5: DocsTuiCapture/);
  assert.throws(() => page('<DocsTuiCapture frame="missing" caption="Library" />'), /^Error: test\.mdx:5: DocsTuiCapture/);
  assert.throws(() => page('- Item\n\n  <DocsTuiCapture frame="library" caption="Library" />'), /^Error: test\.mdx:7: DocsTuiCapture/);
});

test('the description line escapes emphasis characters', () => {
  const text = '---\ntitle: "Test"\ndescription: "Use *stars*, snake_case and C:\\\\path."\n---\n\nBody.\n';
  assert.equal(convertPage(text, { file: 'test.md', path: '/guide/test/', locale: 'en', pages: new Map() }),
    '*Use \\*stars\\*, snake\\_case and C:\\\\path.*\n\nBody.\n');
});
