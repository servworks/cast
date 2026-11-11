const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');

const root = path.resolve(process.argv[2]);
const pages = fs.readdirSync(root, { recursive: true })
  .filter(file => file.endsWith('.html'));
assert(pages.includes('migration.html') && pages.includes('configuration.html'));
const ids = new Map();
for (const page of pages) {
  const html = fs.readFileSync(path.join(root, page), 'utf8');
  assert(!html.includes('{{#include'), 'unexpanded include in ' + page);
  ids.set(path.join(root, page), new Set([...html.matchAll(/\bid="([^"]*)"/g)].map(match => match[1])));
}
let checked = 0;
for (const page of pages) {
  const source = path.join(root, page);
  const html = fs.readFileSync(source, 'utf8');
  for (const [, raw] of html.matchAll(/\b(?:href|src)="([^"]*)"/g)) {
    const link = raw.replaceAll('&amp;', '&');
    if (/^(https?:|mailto:|data:|\/\/)/.test(link)) continue;
    assert(!/^[a-z][a-z0-9+.-]*:/i.test(link), 'unexpected link scheme: ' + link);
    const url = new URL(link, 'https://book.invalid/' + page);
    let destination = path.join(root, decodeURIComponent(url.pathname));
    assert(fs.existsSync(destination), page + ': missing ' + link);
    if (fs.statSync(destination).isDirectory()) destination = path.join(destination, 'index.html');
    if (url.hash && ids.has(destination)) {
      assert(ids.get(destination).has(decodeURIComponent(url.hash.slice(1))), page + ': missing anchor ' + link);
    }
    checked++;
  }
}
assert(checked > 100);
console.log('MUROS_DOCS_OK ' + pages.length + ' pages, ' + checked + ' local links/assets');
