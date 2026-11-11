const assert = require("node:assert/strict");
const fs = require("node:fs/promises");
const path = require("node:path");
const {chromium} = require(process.env.MUROS_TEST_PLAYWRIGHT);

async function main() {
  const base = process.env.MUROS_HIVE_URL || "https://build.bresilla.com";
  const output = path.resolve("target/hive-captures");
  await fs.mkdir(output, {recursive: true});
  const browser = await chromium.launch({channel: "chromium"});
  const errors = [];
  try {
    const context = await browser.newContext({viewport: {width: 1280, height: 900}});
    const page = await context.newPage();
    page.on("pageerror", error => errors.push(error.message));
    const response = await page.request.get(base + "/api/v1/runs");
    assert.equal(response.status(), 200);
    const runs = await response.json();
    assert(runs.length >= 2);
    const routes = [
      ["/", "repositories"],
      ["/-/repo/pull_based/bresilla/nixbuildtest", "test-repository"],
      ["/-/repo/pull_based/bresilla/nixos", "nixos-repository"],
      ["/-/repo/pull_based/bresilla/nixbuildtest/1", "run"],
      ["/-/repo/pull_based/bresilla/nixbuildtest/1/log/checks.x86_64-linux.hello", "log"],
    ];
    for (const route of ["/-/builders", "/-/settings"]) {
      const denied = await page.request.get(base + route, {maxRedirects: 0});
      assert.equal(denied.status(), 303);
      assert(denied.headers().location.startsWith("/oauth2/start?rd="));
    }
    for (const colorScheme of ["light", "dark"]) {
      await page.emulateMedia({colorScheme});
      for (const [route, name] of routes) {
        assert.equal((await page.goto(base + route)).status(), 200, route);
        assert.equal(await page.locator("form").count(), 0, route);
        assert.equal(await page.getByRole("link", {name: "Sign in", exact: true}).count(), 1);
        assert.equal(await page.locator("header > a").innerText(), "build");
        assert.equal(await page.locator("header nav a").count(), 1);
        assert((await page.locator('link[rel="icon"]').getAttribute("href")).startsWith("data:image/svg+xml,"));
        await page.screenshot({path: path.join(output, `${name}-${colorScheme}.png`), fullPage: true});
      }
    }
    await page.setViewportSize({width: 390, height: 844});
    for (const [route, name] of routes) {
      assert.equal((await page.goto(base + route)).status(), 200, route);
      await page.screenshot({path: path.join(output, `${name}-narrow.png`), fullPage: true});
    }
    assert.deepEqual(errors, []);
    await fs.writeFile(path.join(output, "report.json"), JSON.stringify({base, routes, errors}, null, 2));
    console.log("MUROS_HIVE_ORIGINAL_BROWSER_OK");
  } finally {
    await browser.close();
  }
}

main().catch(error => { console.error(error); process.exitCode = 1; });
