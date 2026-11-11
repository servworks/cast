const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const os = require('node:os');
const {spawn} = require('node:child_process');
const {once} = require('node:events');
const {chromium} = require(process.env.MUROS_TEST_PLAYWRIGHT);
const {PNG} = require(path.join(process.env.MUROS_TEST_PLAYWRIGHT, 'lib/utilsBundle.js'));

const root = path.resolve(__dirname, '..');
const temp = fs.mkdtempSync(path.join(os.tmpdir(), 'muros-hive-ui-'));
const output = path.join(root, 'target/hive-parity');
fs.mkdirSync(output, {recursive: true});
for (const name of ['secrets', 'bin', 'state']) fs.mkdirSync(path.join(temp, name));
const hostKey = 'ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA';
fs.writeFileSync(path.join(temp, 'secrets/attic-token'), 'original-attic', {mode: 0o600});
fs.writeFileSync(path.join(temp, 'secrets/pin-token'), 'original-pin', {mode: 0o600});
const shell = process.env.MUROS_TEST_SHELL;
const executable = (name, text) => fs.writeFileSync(path.join(temp, 'bin', name), `#!${shell}\n${text}\n`, {mode: 0o700});
executable('systemctl', 'echo active');
executable('ssh-keyscan', `echo 'fixture ${hostKey}'`);
executable('nix', `printf '%s\\n' "$@" >> '${temp}/nix-args'; if [[ " $* " == *" build "* ]]; then printf '8\\n' > '${temp}/cpus'; echo '${temp}/cpus'; fi`);
const env = {...process.env, CI_ORIGIN: 'http://127.0.0.1:18091', CI_PORT: '18091',
  CI_STYLE: path.join(root, 'nixos/hive-ui/ui.css'), CI_LOGO: path.join(root, 'nixos/hive-ui/logo.svg'),
  CI_UI_STATE: path.join(temp, 'state'), CI_SECRETS: path.join(temp, 'secrets'),
  PATH: path.join(temp, 'bin') + ':' + process.env.PATH, PYTHONDONTWRITEBYTECODE: '1'};
const children = [];
const start = (script, overrides = {}) => {
  const child = spawn(process.env.MUROS_TEST_PYTHON, [script], {cwd: root, env: {...env, ...overrides}, stdio: 'inherit'});
  children.push(child); return child;
};
const wait = ms => new Promise(resolve => setTimeout(resolve, ms));
async function ready(url) {
  for (let i = 0; i < 100; i++) {
    try { if ((await fetch(url)).ok) return; } catch {}
    await wait(100);
  }
  throw Error('frontend did not start: ' + url);
}
const headers = {'X-Forwarded-Preferred-Username': 'alice', 'X-Forwarded-Groups': 'admin'};
const api = async route => {
  const response = await fetch(process.env.CI_API + '/api/v1/' + route, {headers: {Host: '127.0.0.1'}});
  assert.equal(response.status, 200); return response.json();
};

(async () => {
  let browser;
  try {
    const frontend = start('nixos/hive-ui/ui.py');
    await ready(env.CI_ORIGIN);
    start('tests/hive-reference.py', {CI_STYLE: path.join(root, 'tests/fixtures/hive-ui-original.css')});
    await ready('http://127.0.0.1:18092');
    assert.equal(fs.readFileSync(env.CI_STYLE, 'utf8').replace(/^\.repo-rules[^\n]*\n/gm, ''), fs.readFileSync(path.join(root, 'tests/fixtures/hive-ui-original.css'), 'utf8'));
    browser = await chromium.launch({channel: 'chromium'});
    const ctx = await browser.newContext({extraHTTPHeaders: headers});
    const page = await ctx.newPage();
    const navigate = async route => { const r = await page.goto(env.CI_ORIGIN + route); assert.equal(r.status(), 200); };
    const submit = async (action, values = {}) => {
      const form = page.locator(`form[action="${action}"]`).last();
      for (const [name, value] of Object.entries(values)) {
        const field = form.locator(`[name="${name}"]`);
        await field.evaluate(el=>{for(let p=el.parentElement;p;p=p.parentElement)if(p.tagName==='DETAILS')p.open=true;});
        if (typeof value === 'boolean') await field.setChecked(value);
        else if (await field.evaluate(el => el.tagName === 'SELECT')) await field.selectOption(value);
        else await field.fill(value);
      }
      await Promise.all([page.waitForURL(url => url.searchParams.has('m')), form.locator('button').click()]);
      assert(!(await page.locator('.flash').innerText()).startsWith('failed:'), await page.locator('.flash').innerText());
    };
    await navigate('/-/builders');
    await submit('/-/builders/machine', {name:'fixture', address:'127.0.0.1', features:'kvm,big-parallel'});
    assert.equal((await api('builders'))[0].enabled, false, 'unpinned draft must not build');
    assert(await page.locator('input[type=checkbox][name=enabled]').isChecked());
    await submit('/-/builders/hostkey');
    assert.equal((await api('builders'))[0].host_key, hostKey);
    assert.equal((await api('builders'))[0].enabled, true);
    await navigate('/-/builders');
    await submit('/-/builders/system', {system:'x86_64-linux', machine:'fixture'});
    assert.equal((await api('systems'))[0].builder_name, 'fixture');
    await navigate('/-/builders');
    await submit('/-/builders/check');
    await wait(100); await navigate('/-/builders');
    assert((await page.locator('body').innerText()).includes('reachable'));
    await submit('/-/builders/test');
    await wait(100); await navigate('/-/builders');
    assert((await page.locator('body').innerText()).includes('built on a 8-cpu machine'));
    const args = fs.readFileSync(path.join(temp, 'nix-args'), 'utf8');
    assert(args.includes('--max-jobs\n0\n--builders\nssh-ng://'));
    assert(args.includes(Buffer.from(hostKey).toString('base64')));
    frontend.kill('SIGTERM');
    await once(frontend, 'exit');
    start('nixos/hive-ui/ui.py');
    await ready(env.CI_ORIGIN);

    const captures = [];
    for (const role of ['anonymous', 'viewer', 'admin']) {
      for (const colorScheme of ['light', 'dark']) {
        for (const width of [1280, 390]) {
          const context = await browser.newContext({colorScheme, viewport:{width,height:900},
            extraHTTPHeaders: role === 'anonymous' ? {} : {...headers, 'X-Forwarded-Groups': role === 'admin' ? 'admin' : 'user'}});
          await context.addInitScript(() => { localStorage.setItem('accent-hue', '137'); Math.random = () => 137 / 360; });
          const actual = await context.newPage(), reference = await context.newPage();
          const routes = ['/', '/-/repo/pull_based/team/project', '/-/repo/pull_based/team/project/1', '/-/repo/pull_based/team/project/1/log/checks.example'];
          if (role === 'admin') routes.push('/-/builders', '/-/settings');
          for (const [i, route] of routes.entries()) {
            assert.equal((await actual.goto(env.CI_ORIGIN + route)).status(), 200);
            assert.equal((await reference.goto('http://127.0.0.1:18092' + route)).status(), 200);
            await actual.locator('header svg').waitFor();
            const normalize = () => {
              document.querySelectorAll('input[name=csrf]').forEach(e => e.remove());
            };
            await actual.evaluate(normalize); await reference.evaluate(normalize);
            assert.equal(await actual.locator('header').evaluate(el => el.outerHTML), await reference.locator('header').evaluate(el => el.outerHTML));
            assert.equal(await actual.locator('main').evaluate(el => el.outerHTML), await reference.locator('main').evaluate(el => el.outerHTML));
            assert.equal(await actual.locator('link[rel=icon]').getAttribute('href'), await reference.locator('link[rel=icon]').getAttribute('href'));
            const stem = `${role}-${colorScheme}-${width}-${i}`;
            const a = await actual.screenshot({path:path.join(output, stem+'-actual.png'), fullPage:true});
            const b = await reference.screenshot({path:path.join(output, stem+'-reference.png'), fullPage:true});
            assert(PNG.sync.read(a).data.equals(PNG.sync.read(b).data), 'pixel mismatch: '+stem);
            captures.push(stem);
          }
          await context.close();
        }
      }
    }
    await navigate('/');
    const trigger = '/-/repo/pull_based/team/project/trigger';
    assert.equal(await page.locator(`form[action="${trigger}"] button`).innerText(), 'Build now');
    const beforeTrigger = await api('repos/team/project/runs');
    assert.equal((await ctx.request.post(env.CI_ORIGIN+trigger, {form:{},headers:{Origin:env.CI_ORIGIN}})).status(),403);
    assert.equal((await api('repos/team/project/runs')).length,beforeTrigger.length);
    await submit(trigger);
    let triggered = (await api('repos/team/project/runs')).find(r=>r.commit===process.env.CI_TRIGGER_HEAD);
    assert(triggered && triggered.status==='queued');
    await navigate('/-/repo/pull_based/team/project');
    await submit(trigger);
    assert((await page.locator('.flash').innerText()).includes('already active'));
    assert.equal((await api('repos/team/project/runs')).length,beforeTrigger.length+1);
    const number = new URL(page.url()).pathname.split('/').pop();
    page.once('dialog', dialog=>dialog.accept());
    await submit(`/-/repo/pull_based/team/project/${number}/cancel`);
    await navigate('/');
    await submit(trigger);
    assert((await page.locator('.flash').innerText()).includes('restarted'));
    const retriggered=(await api('repos/team/project/runs')).find(r=>r.id===triggered.id);
    assert.equal(retriggered.status,'queued');
    console.log('HIVE_MANUAL_TRIGGER_OK real Git head; active reuse, terminal retry and CSRF passed');
    await navigate('/-/repo/pull_based/team/project');
    const originalHeader = await page.locator('header').screenshot();
    await page.getByRole('link', {name:'Rules', exact:true}).click();
    assert.equal(await page.locator('h1').innerText(), 'Repository rules');
    const settingsAction = '/-/repo/pull_based/team/project/settings';
    const refusedRules = await page.request.post(env.CI_ORIGIN + settingsAction, {headers:{Origin:env.CI_ORIGIN}, form:{mode:'tag'}});
    assert.equal(refusedRules.status(), 403);
    await submit(settingsAction, {mode:'tag', branches:'main', tags:'v*', tags_ignore:'*-rc*',
      paths:'src/**\nCargo.*', paths_ignore:'docs/**', pin:true, pin_name:'{name}-{system}', manual:true});
    assert.equal(await page.locator('[name=mode]').inputValue(), 'tag');
    assert.equal(await page.locator('[name=tags_ignore]').inputValue(), '*-rc*');
    assert(await page.locator('[name=pin]').isChecked());
    assert((await page.locator('header').screenshot()).equals(originalHeader), 'repository rules changed the header');
    for (const width of [1280,390]) {
      await page.setViewportSize({width,height:900});
      await page.locator('.repo-rules details').evaluateAll(list=>list.forEach(el=>el.open=false));
      await page.screenshot({path:path.join(output,`repository-rules-${width}.png`),fullPage:true});
      assert(await page.locator('.repo-rules').evaluate(form=>[...form.querySelectorAll('input,select,textarea,button')].every(el=>{
        const box=el.getBoundingClientRect(); return !box.width || (box.left>=0 && box.right<=innerWidth);
      })), 'rules form overflows');
      if(width===1280) assert(await page.locator('.repo-rules button').evaluate(el=>el.getBoundingClientRect().bottom<950), 'common controls require excessive scrolling');
      await page.emulateMedia({colorScheme:'dark'});
      await page.screenshot({path:path.join(output,`repository-rules-dark-${width}.png`),fullPage:true});
      await page.locator('.repo-rules details').evaluateAll(list=>list.forEach(el=>el.open=true));
      assert(await page.locator('.repo-rules').evaluate(form=>[...form.querySelectorAll('input,select,textarea')].every(el=>{
        const box=el.getBoundingClientRect(); return !box.width || (box.left>=0 && box.right<=innerWidth);
      })), 'expanded rule controls overflow');
      await page.emulateMedia({colorScheme:'light'});
    }
    await page.setViewportSize({width:1280,height:900});
    await submit(settingsAction, {mode:'push', paths:'', paths_ignore:'', manual:false});
    await navigate('/-/repo/pull_based/team/project');
    await page.locator('form[action="/-/repo/pull_based/team/project/trigger"] button').click();
    await page.waitForURL(url=>url.searchParams.has('m'));
    assert((await page.locator('.flash').innerText()).includes('manual builds are disabled'));
    await navigate(settingsAction);
    await submit(settingsAction, {manual:true});
    console.log('HIVE_REPOSITORY_RULES_OK persisted forms, CSRF, manual policy and unchanged header');
    await navigate('/-/settings');
    assert.equal(await page.locator('input[name=attic-token]').inputValue(), '');
    await submit('/-/settings', {'attic-token':'replacement-attic'});
    assert.equal(fs.readFileSync(path.join(temp, 'secrets/attic-token'), 'utf8'), 'replacement-attic');
    assert.equal(fs.readFileSync(path.join(temp, 'secrets/pin-token'), 'utf8'), 'original-pin');
    assert.equal(fs.statSync(path.join(temp, 'secrets/attic-token')).mode & 0o777, 0o600);
    assert(fs.existsSync(path.join(temp, 'secrets/saved')));
    assert(!(await page.content()).includes('replacement-attic'));
    const forged = await ctx.request.post(env.CI_ORIGIN+'/-/settings', {form:{'pin-token':'forged'}, headers:{Origin:env.CI_ORIGIN}});
    assert.equal(forged.status(), 403);
    const csrf = await page.locator('[name=csrf]').first().inputValue();
    const cross = await ctx.request.post(env.CI_ORIGIN+'/-/settings', {form:{csrf,'pin-token':'forged'}, headers:{Origin:'https://evil.invalid'}});
    assert.equal(cross.status(), 403);
    await navigate('/');
    await submit('/-/repos/add', {url:'git@example.org:other/project.git', branch:'main', interval:'60'});
    assert.equal((await api('repos')).length, 2);
    await navigate('/');
    await submit('/-/repo/pull_based/other/project/toggle');
    assert.equal((await api('repos/other/project')).enabled, false);
    await navigate('/');
    page.on('dialog', dialog => dialog.accept());
    await submit('/-/repo/pull_based/other/project/remove');
    assert.equal((await api('repos')).length, 1);
    await navigate('/-/repo/pull_based/team/project/1');
    await submit('/-/repo/pull_based/team/project/1/attr/checks.example/restart');
    assert.equal((await api('runs/run')).status, 'queued');
    await navigate('/-/repo/pull_based/team/project/1');
    await submit('/-/repo/pull_based/team/project/1/cancel');
    assert.equal((await api('runs/run')).status, 'cancelled');
    await navigate('/-/repo/pull_based/team/project/1');
    await submit('/-/repo/pull_based/team/project/1/restart');
    assert.equal((await api('runs/run')).status, 'queued');
    await navigate('/-/builders');
    await submit('/-/builders/system', {system:'x86_64-linux', machine:''});
    assert.deepEqual(await api('systems'), []);
    await navigate('/-/builders');
    await submit('/-/builders/remove');
    assert.deepEqual(await api('builders'), []);
    fs.writeFileSync(path.join(output,'report.json'), JSON.stringify({equalPixelPairs:captures.length,captures,controls:'passed',csrf:'passed'},null,2));
    console.log(`HIVE_ORIGINAL_PARITY_OK ${captures.length} identical pixel pairs; controls and CSRF passed`);
  } finally {
    if (browser) await browser.close();
    for (const child of children) child.kill('SIGTERM');
    fs.rmSync(temp, {recursive:true,force:true});
  }
})().catch(error => { console.error(error); process.exitCode=1; });
