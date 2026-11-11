const assert = require("node:assert/strict");
const fs = require("node:fs/promises");
const path = require("node:path");
const {chromium} = require(process.env.MUROS_TEST_PLAYWRIGHT);

async function main() {
  const base = process.env.MUROS_FORGE_URL;
  const output = process.env.MUROS_FORGE_OUTPUT || path.resolve("../target/forge-captures");
  await fs.mkdir(output, {recursive: true});
  const browser = await chromium.launch({channel: "chromium"});
  const results = [];
  try {
    const page = await browser.newPage({viewport: {width: 560, height: 470}});
    for (const mode of ["light", "dark"]) {
      const background = mode === "light" ? "#ffffff" : "#0d1117";
      const color = mode === "light" ? "#24292f" : "#f0f6fc";
      await page.setContent(`<body style="margin:32px;background:${background};color:${color};font:14px sans-serif"><h1>Muros build badges</h1><main></main></body>`);
      for (const [branch, label] of [["queued", "queued"], ["evaluating", "evaluating"], ["building", "building"], ["succeeded", "passing"], ["failed", "failing"], ["cancelled", "cancelled"], ["absent", "unknown"]]) {
        const url = `${base}/badge/alias/local-name.svg?branch=${branch}`;
        const response = await page.request.get(url);
        assert.equal(response.status(), 200);
        assert.equal(response.headers()["content-type"], "image/svg+xml");
        assert((await response.text()).includes(`muros: ${label}`));
        await page.evaluate(async ({url, label}) => {
          const row = document.createElement("div");
          row.style.cssText = "display:flex;align-items:center;gap:24px;margin:20px 0";
          const image = new Image();
          image.src = url;
          image.alt = `muros: ${label}`;
          row.append(image, document.createTextNode(label));
          document.querySelector("main").append(row);
          await image.decode();
        }, {url, label});
      }
      const dimensions = await page.locator("img").evaluateAll((images) => images.map((img) => ({width: img.naturalWidth, height: img.naturalHeight, visible: img.getBoundingClientRect().width > 0})));
      assert.equal(dimensions.length, 7);
      assert(dimensions.every((size) => size.width === 146 && size.height === 22 && size.visible));
      await page.screenshot({path: path.join(output, `badges-${mode}.png`)});
      results.push({mode, dimensions});
    }
    await fs.writeFile(path.join(output, "acceptance.json"), JSON.stringify(results, null, 2));
    console.log("MUROS_FORGE_BADGES_OK");
  } finally {
    await browser.close();
  }
}

main().catch((error) => { console.error(error); process.exitCode = 1; });
