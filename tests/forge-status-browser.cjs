const assert = require("node:assert/strict");
const fs = require("node:fs/promises");
const path = require("node:path");
const {chromium} = require(process.env.MUROS_TEST_PLAYWRIGHT);

async function main() {
  const url = process.env.MUROS_FORGE_STATUS_URL;
  const output = process.env.MUROS_FORGE_STATUS_OUTPUT || path.resolve("../target/forge-status-captures");
  await fs.mkdir(output, {recursive: true});
  const browser = await chromium.launch({channel: "chromium"});
  try {
    const page = await browser.newPage({viewport: {width: 1280, height: 900}});
    for (const colorScheme of ["light", "dark"]) {
      await page.emulateMedia({colorScheme});
      assert.equal((await page.goto(url)).status(), 200);
      await page.getByRole("heading", {name: "Forge status", exact: true}).waitFor();
      assert.equal(await page.getByRole("cell", {name: "failure", exact: true}).count(), 1);
      assert.equal(await page.getByRole("cell", {name: "muros/test", exact: true}).count(), 1);
      await page.getByText("Delivery error", {exact: true}).click();
      await page.getByText("forge returned HTTP 503", {exact: true}).waitFor();
      assert.equal(await page.locator("form").count(), 0);
      assert.equal(await page.evaluate(() => document.documentElement.scrollWidth > innerWidth), false);
      await page.screenshot({path: path.join(output, `pending-${colorScheme}.png`), fullPage: true});
    }
    await page.setViewportSize({width: 390, height: 844});
    assert.equal(await page.evaluate(() => document.documentElement.scrollWidth > innerWidth), false);
    assert.equal(await page.locator(".forge-status-table").evaluate((node) => node.scrollWidth > node.clientWidth), false);
    assert((await page.locator(".forge-status-table pre").boundingBox()).width > 180);
    await page.screenshot({path: path.join(output, "pending-narrow.png"), fullPage: true});
    assert.equal((await page.request.post(new URL("/fixture/deliver", url).href)).status(), 204);
    await page.reload();
    await fs.writeFile(path.join(output, "delivered-aria.txt"), await page.locator(".forge-status-table").ariaSnapshot());
    await page.getByRole("cell").filter({hasText: /^delivered$/}).waitFor();
    assert.equal(await page.getByRole("cell").filter({hasText: /^failure$/}).count(), 1);
    assert.equal(await page.getByText("Delivery error", {exact: true}).count(), 0);
    await page.screenshot({path: path.join(output, "delivered-narrow.png"), fullPage: true});
    console.log("MUROS_FORGE_STATUS_BROWSER_OK");
  } finally {
    await browser.close();
  }
}

main().catch((error) => { console.error(error); process.exitCode = 1; });
