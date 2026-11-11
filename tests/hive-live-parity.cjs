const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const {execFileSync} = require('node:child_process');
const {chromium} = require(process.env.MUROS_TEST_PLAYWRIGHT);
const {PNG} = require(path.join(process.env.MUROS_TEST_PLAYWRIGHT, 'lib/utilsBundle.js'));
const output = path.resolve(__dirname,'../target/hive-live-parity');
fs.mkdirSync(output,{recursive:true});
const quote = s => "'" + s.replaceAll("'", "'\\''") + "'";
const html = (route, port, admin) => {
  const args = ['sudo','nixos-container','run','ci','--','curl','-fsS','-H','Host: build.bresilla.com'];
  if (admin) args.push('-H','X-Forwarded-Preferred-Username: bresilla','-H','X-Forwarded-Groups: admin');
  args.push(`http://127.0.0.1:${port}${route}`);
  return execFileSync('ssh',['-o','BatchMode=yes','-o','StrictHostKeyChecking=yes','hive.netbird',args.map(quote).join(' ')],{encoding:'utf8',maxBuffer:16*1024*1024});
};
(async () => {
  const browser = await chromium.launch({channel:'chromium'});
  const captures = [];
  try {
    const publicHTML = await (await fetch('https://build.bresilla.com/')).text();
    assert(publicHTML.includes('<a href="/">build</a>'));
    assert(publicHTML.includes('/-/repo/pull_based/'));
    for (const admin of [false,true]) {
      const routes = ['/','/-/repo/pull_based/bresilla/nixos','/-/repo/pull_based/bresilla/nixbuildtest/1','/-/repo/pull_based/bresilla/nixbuildtest/1/log/checks.x86_64-linux.hello'];
      if (admin) routes.push('/-/builders','/-/settings');
      for (const [i, route] of routes.entries()) {
        const targetHTML = html(route,8091,admin), referenceHTML = html(route,8092,admin);
        for (const colorScheme of ['light','dark']) for (const width of [1280,390]) {
          const context = await browser.newContext({colorScheme,viewport:{width,height:900}});
          await context.addInitScript(() => {localStorage.setItem('accent-hue','137'); Math.random=()=>137/360;});
          const actual = await context.newPage(), reference = await context.newPage();
          await actual.route('https://build.bresilla.com/**', r=>r.fulfill({status:200,contentType:'text/html',body:targetHTML}));
          await reference.route('https://build.bresilla.com/**', r=>r.fulfill({status:200,contentType:'text/html',body:referenceHTML}));
          await actual.goto('https://build.bresilla.com'+route); await reference.goto('https://build.bresilla.com'+route);
          await actual.evaluate(()=>document.querySelectorAll('input[name=csrf]').forEach(e=>e.remove()));
          assert.equal(await actual.locator('header').evaluate(e=>e.outerHTML),await reference.locator('header').evaluate(e=>e.outerHTML));
          assert.equal(await actual.locator('main').evaluate(e=>e.outerHTML),await reference.locator('main').evaluate(e=>e.outerHTML));
          const stem = `${admin?'admin':'public'}-${i}-${colorScheme}-${width}`;
          const a = PNG.sync.read(await actual.screenshot({path:path.join(output,stem+'-actual.png'),fullPage:true}));
          const b = PNG.sync.read(await reference.screenshot({path:path.join(output,stem+'-reference.png'),fullPage:true}));
          assert.equal(a.width,b.width); assert.equal(a.height,b.height); assert(a.data.equals(b.data),stem);
          captures.push(stem); await context.close();
        }
      }
    }
    fs.writeFileSync(path.join(output,'report.json'),JSON.stringify({liveEqualPixelPairs:captures.length,captures},null,2));
    console.log(`HIVE_LIVE_ORIGINAL_PARITY_OK ${captures.length} identical pixel pairs`);
  } finally { await browser.close(); }
})().catch(e=>{console.error(e);process.exitCode=1;});
