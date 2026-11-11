const assert = require("node:assert/strict");
const fs = require("node:fs/promises");
const path = require("node:path");
const {execFileSync} = require("node:child_process");
const {chromium} = require(process.env.MUROS_TEST_PLAYWRIGHT);

const base = process.env.MUROS_UI_URL;
const output = process.env.MUROS_UI_OUTPUT || path.resolve("../target/ui-captures");
const measurements = [];
const errors = [];

async function capture(page, name) {
  await page.screenshot({path: path.join(output, `${name}.png`), fullPage: true});
  const dimensions = await page.evaluate(() => {
    const box = (selector) => {
      const node = document.querySelector(selector);
      if (!node) return null;
      const rect = node.getBoundingClientRect();
      const style = getComputedStyle(node);
      return {x: rect.x, y: rect.y, width: rect.width, height: rect.height, font: style.font, color: style.color, background: style.backgroundColor};
    };
    return {header: box("header"), main: box("main"), heading: box("h1"), card: box(".card"), overflow: document.documentElement.scrollWidth > innerWidth};
  });
  assert.equal(dimensions.overflow, false, `${name}: horizontal page overflow`);
  measurements.push({name, ...dimensions});
}

async function go(page, route) {
  const response = await page.goto(base + route);
  assert.equal(response.status(), 200, route);
}

async function main() {
  await fs.mkdir(output, {recursive: true});
  const browser = await chromium.launch({channel: "chromium"});
  try {
    for (const colorScheme of ["light", "dark"]) {
      const context = await browser.newContext({viewport: {width: 1280, height: 900}, colorScheme});
      const page = await context.newPage();
      page.on("pageerror", (error) => errors.push(error.message));
      page.on("console", (message) => { if (message.type() === "error") errors.push(message.text()); });
      await go(page, "/");
      assert.equal(await page.locator("form").count(), 0);
      assert.equal(await page.getByRole("link", {name: "Sign in", exact: true}).count(), 1);
      await capture(page, `repositories-${colorScheme}`);
      for (const [route, name] of [["/repos/team/project", "repo"], ["/runs/run", "run"], ["/builders", "builders-empty"], ["/settings", "settings-public"]]) {
        await go(page, route);
        await capture(page, `${name}-${colorScheme}`);
      }
      await page.setViewportSize({width: 390, height: 844});
      await go(page, "/runs/run");
      await capture(page, `run-narrow-${colorScheme}`);
      assert.equal(await page.locator("main img").count(), 0);
      await context.close();
    }

    const context = await browser.newContext({viewport: {width: 1280, height: 900}, colorScheme: "dark", extraHTTPHeaders: {"x-user": "alice", "x-groups": "admin"}});
    const page = await context.newPage();
    page.on("pageerror", (error) => errors.push(error.message));
    await go(page, "/");
    const cookies = await context.cookies();
    assert(cookies.some((cookie) => cookie.name === "muros_session" && cookie.httpOnly && cookie.sameSite === "Lax"));
    await go(page, "/repos/team/project");
    await page.evaluate(() => {
      const policy = document.createElement("meta");
      policy.name = "referrer";
      policy.content = "no-referrer";
      document.head.append(policy);
    });
    const invalidOrigin = page.waitForResponse((response) => response.url().includes("/actions/repos/team/project/toggle"));
    await page.getByRole("button", {name: "Disable repository"}).click();
    const rejected = await invalidOrigin;
    assert.equal(rejected.status(), 403);
    assert.equal((await rejected.request().allHeaders()).origin, "null");
    await go(page, "/");
    await page.getByText("Add repository", {exact: true}).first().click();
    await page.getByLabel("Repository URL").fill("https://example.org/team/browser.git");
    await page.getByLabel("Owner", {exact: true}).fill("team");
    await page.getByLabel("Name", {exact: true}).fill("browser");
    await page.getByRole("button", {name: "Add repository", exact: true}).click();
    await page.waitForURL(base + "/repos/team/browser");
    await page.getByRole("button", {name: "Disable repository"}).click();
    await page.getByRole("button", {name: "Enable repository"}).waitFor();
    await page.getByText("Remove repository", {exact: true}).first().click();
    await page.getByLabel("Confirmation").fill("team/browser");
    await page.getByRole("button", {name: "Remove repository", exact: true}).click();
    await page.waitForURL(base + "/");
    await capture(page, "repositories-admin");

    await go(page, "/builders");
    await page.getByText("Add builder", {exact: true}).click();
    await page.getByLabel("Name", {exact: true}).fill("remote");
    await page.getByLabel("Address", {exact: true}).fill("localhost:22");
    await page.getByLabel("Systems (space-separated)").fill("x86_64-linux aarch64-linux");
    await page.getByRole("button", {name: "Save builder", exact: true}).click();
    await page.getByRole("heading", {name: "remote · disabled"}).waitFor();
    await page.getByText("Edit builder", {exact: true}).click();
    await page.getByLabel("Slots", {exact: true}).first().fill("3");
    await page.getByRole("button", {name: "Save builder", exact: true}).first().click();
    await page.getByText(/3 slots/).waitFor();
    await capture(page, "builders-admin");
    await page.setViewportSize({width: 390, height: 844});
    await page.getByText("Edit builder", {exact: true}).click();
    await capture(page, "builders-admin-narrow");
    await page.setViewportSize({width: 1280, height: 900});

    await go(page, "/jobs/job/log");
    await page.waitForFunction(() => document.querySelector("#log").textContent.includes("building step"));
    const before = await page.locator("#log").textContent();
    await page.waitForFunction((before) => document.querySelector("#log").textContent !== before, before);
    assert.equal(await page.locator("#log script").count(), 0);
    assert((await page.locator("#log").textContent()).includes("<script>"));
    await page.getByLabel("Follow output").uncheck();
    await capture(page, "live-log");
    await page.request.post(base + "/fixture/finish");
    await page.getByRole("status").filter({hasText: "Finished"}).waitFor();
    assert((await page.locator("#log").textContent()).includes("€"));
    await page.reload();
    await page.getByRole("status").filter({hasText: "Finished"}).waitFor();
    assert.equal((await page.locator("#log").textContent()).split("building checks.example").length, 2);
    await capture(page, "closed-log");

    await go(page, "/settings");
    await page.getByText("Create token", {exact: true}).first().click();
    await page.getByLabel("Name", {exact: true}).fill("browser token");
    await page.getByLabel("Subject", {exact: true}).fill("automation");
    await page.getByLabel("Permission").selectOption("control");
    await page.getByRole("button", {name: "Create token", exact: true}).click();
    await page.getByRole("heading", {name: "Token created"}).waitFor();
    const token = (await page.locator("pre").textContent()).trim().split("\n").at(-1);
    assert.equal(token.split(".").length, 3);
    const me = await page.request.get(base + "/auth/me", {headers: {authorization: `Bearer ${token}`}});
    assert.equal(me.status(), 200);
    assert.equal((await me.json()).subject, "automation");
    await go(page, "/settings");
    await capture(page, "settings-admin");
    await page.getByRole("button", {name: "Revoke", exact: true}).click();
    await page.getByRole("cell", {name: "Revoked", exact: true}).waitFor();
    assert.equal((await page.request.get(base + "/auth/me", {headers: {authorization: `Bearer ${token}`}})).status(), 401);

    await go(page, "/runs/run");
    await page.getByRole("button", {name: "Restart job", exact: true}).click();
    await page.getByRole("button", {name: "Cancel run", exact: true}).waitFor();
    await page.getByRole("button", {name: "Cancel run", exact: true}).click();
    await page.getByRole("button", {name: "Restart run", exact: true}).waitFor();
    await capture(page, "run-admin-cancelled");
    await context.setExtraHTTPHeaders({"x-user": "alice", "x-groups": "users"});
    await go(page, "/settings");
    assert.equal(await page.getByRole("button", {name: "Create token", exact: true}).count(), 0);
    await capture(page, "settings-nonadmin");
    await page.getByRole("button", {name: "Sign out", exact: true}).click();
    await page.waitForURL(base + "/oauth2/sign_out");
    assert(!(await context.cookies()).some((cookie) => cookie.name === "muros_session"));
    await context.close();

    const nojs = await browser.newContext({javaScriptEnabled: false});
    const nojsPage = await nojs.newPage();
    await go(nojsPage, "/jobs/job/log");
    assert.equal(await nojsPage.locator("noscript").isVisible(), true);
    assert.equal(await nojsPage.locator("#live-log").isVisible(), false);
    assert((await nojsPage.locator("noscript").innerText()).includes("Live output requires JavaScript."));
    assert.equal((await nojsPage.request.get(base + await nojsPage.locator("noscript a").getAttribute("href"))).status(), 200);
    await capture(nojsPage, "log-no-javascript");
    await nojs.close();

    if (process.env.MUROS_UI_REFERENCE) {
      const source = execFileSync("git", ["-C", process.env.MUROS_UI_REFERENCE, "show", "53a704a75e49e4b17eb5c3c8419609872f31da59:shared/services/server/cache/ui.py"], {encoding: "utf8"});
      const css = source.match(/STYLE = """([\s\S]*?)"""/)[1];
      const ref = await browser.newContext({viewport: {width: 1280, height: 900}, colorScheme: "dark"});
      const page = await ref.newPage();
      await page.setContent(`<html><head><style>${css}</style></head><body><header><svg viewBox="0 0 24 24"><rect x="3" y="3" width="18" height="18" fill="currentColor"/></svg><a href="/">cache</a><nav><a class="on" href="/">Caches</a></nav><div class="who"><a class="item">Sign in</a></div></header><main><div class="pagehead"><h1>Caches</h1><span class="summary">Public binary caches</span></div><a class="card cachecard"><div class="top"><b>bresilla</b><span class="pill">public</span></div><div class="summary">Packages and build outputs</div></a></main></body></html>`);
      await capture(page, "reference-layout-dark");
      const target = measurements.find((row) => row.name === "repositories-dark");
      const reference = measurements.at(-1);
      for (const field of ["x", "y", "width"]) assert.equal(target.main[field], reference.main[field]);
      assert.equal(target.heading.font, reference.heading.font);
      assert.equal(target.header.background, reference.header.background);
      assert.equal(target.card.background, reference.card.background);
      assert.equal(target.card.height, reference.card.height);
      await ref.close();
    }
    assert.deepEqual(errors, []);
    await fs.writeFile(path.join(output, "measurements.json"), JSON.stringify(measurements, null, 2));
    console.log(`MUROS_UI_BROWSER_OK ${output}`);
  } finally { await browser.close(); }
}
main().catch((error) => { console.error(error); process.exitCode = 1; });
