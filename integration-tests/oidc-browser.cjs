const assert = require("node:assert/strict");
const {execFileSync} = require("node:child_process");
const {chromium} = require(process.env.MUROS_TEST_PLAYWRIGHT);
const fs = require("node:fs/promises");

const base = "https://build.muros.test";
const idp = "https://id.muros.test";
const output = "/tmp/kanidm-captures";
const password = process.env.MUROS_TEST_USER_PASSWORD;
const redirects = [];

async function signIn(page, user, consent = true) {
  await page.goto(base + "/auth/login");
  if (user) {
    await page.getByLabel("Username", {exact: true}).fill(user);
    await page.getByRole("button", {name: "Begin", exact: true}).click();
    await page.getByLabel("Password", {exact: true}).fill(password);
    await page.getByRole("button", {name: "Submit", exact: true}).click();
  }
  if (consent) await page.getByRole("button", {name: "Proceed", exact: true}).click();
  await page.waitForURL(base + "/");
}

async function main() {
  const browser = await chromium.launch({channel: "chromium"});
  let active;
  try {
    const context = await browser.newContext({viewport: {width: 1280, height: 900}, colorScheme: "dark"});
    const wrongHost = await context.newPage();
    await assert.rejects(wrongHost.goto("https://wrong.muros.test/"), /ERR_CERT_COMMON_NAME_INVALID/);
    await wrongHost.close();
    const page = active = await context.newPage();
    page.on("request", (request) => {
      const url = new URL(request.url());
      if (url.pathname === "/auth/callback") redirects.push(request.url());
    });
    const landing = await page.goto(base);
    assert.equal((await landing.securityDetails()).issuer, "Muros Fixture CA");
    assert.equal(await page.getByRole("link", {name: "Sign in", exact: true}).count(), 1);
    const request = page.waitForRequest((request) => request.url().startsWith(idp + "/ui/oauth2"));
    const [, authorizationRequest] = await Promise.all([signIn(page, "alice"), request]);
    const authorize = new URL(authorizationRequest.url());
    assert.equal(authorize.searchParams.get("code_challenge_method"), "S256");
    assert.equal(authorize.searchParams.get("client_id"), "muros");
    assert.equal(authorize.searchParams.get("redirect_uri"), base + "/auth/callback");
    assert(authorize.searchParams.get("nonce"));
    const me = await (await page.request.get(base + "/auth/me")).json();
    assert.equal(me.name, "alice");
    assert.equal(me.admin, true);
    assert(me.subject && me.subject !== "alice");
    const first = (await context.cookies()).find((cookie) => cookie.name === "__Host-muros");
    assert(first && first.secure && first.httpOnly && first.sameSite === "Lax" && first.path === "/");
    assert.equal(first.domain, "build.muros.test");
    assert(!(await context.cookies()).some((cookie) => cookie.name === "__Host-muros_login"));
    await page.screenshot({path: output + "/admin.png", fullPage: true});

    assert.equal((await page.request.get(redirects.at(-1))).status(), 400);
    await page.getByText("Add repository", {exact: true}).first().click();
    await page.getByLabel("Repository URL").fill("https://example.org/oidc/project.git");
    await page.getByLabel("Owner", {exact: true}).fill("oidc");
    await page.getByLabel("Name", {exact: true}).fill("project");
    await page.getByRole("button", {name: "Add repository", exact: true}).click();
    await page.waitForURL(base + "/repos/oidc/project");
    await page.getByRole("button", {name: "Disable repository"}).click();
    await page.getByRole("button", {name: "Enable repository"}).waitFor();
    assert.equal((await page.request.post(base + "/actions/repos/oidc/project/toggle", {form: {csrf: me.csrf, enabled: "true"}, headers: {origin: "https://evil.example"}})).status(), 403);

    execFileSync("systemctl", ["kill", "--kill-whom=main", "--signal=SIGKILL", "murosd"]);
    execFileSync("sh", ["-c", "for i in $(seq 1 60); do curl -fsS https://build.muros.test/health >/dev/null 2>&1 && exit 0; sleep 1; done; exit 1"]);
    const restored = await (await page.request.get(base + "/auth/me")).json();
    assert.equal(restored.subject, me.subject);
    assert.equal(restored.csrf, me.csrf);
    assert.equal(restored.admin, true);
    await signIn(page, null, false);
    const rotated = (await context.cookies()).find((cookie) => cookie.name === "__Host-muros");
    assert.notEqual(rotated.value, first.value);
    assert.equal((await (await page.request.get(base + "/auth/me", {headers: {cookie: `__Host-muros=${first.value}`}})).json()).subject, "");

    execFileSync("kanidm", ["group", "remove-members", "muros_admins", "alice", "--name", "idm_admin"]);
    assert.equal((await (await page.request.get(base + "/auth/me")).json()).admin, true);
    await signIn(page, null, false);
    assert.equal((await (await page.request.get(base + "/auth/me")).json()).admin, false);
    assert.equal(await page.getByRole("button", {name: "Add repository", exact: true}).count(), 0);
    await page.screenshot({path: output + "/downgraded.png", fullPage: true});
    const beforeLogout = (await context.cookies()).find((cookie) => cookie.name === "__Host-muros");
    await page.getByRole("button", {name: "Sign out", exact: true}).click();
    await page.getByRole("link", {name: "Sign in", exact: true}).waitFor();
    assert(!(await context.cookies()).some((cookie) => cookie.name === "__Host-muros"));
    assert.equal((await (await page.request.get(base + "/auth/me", {headers: {cookie: `__Host-muros=${beforeLogout.value}`}})).json()).subject, "");
    await context.close();

    const reader = await browser.newContext({viewport: {width: 390, height: 844}});
    const readerPage = active = await reader.newPage();
    await signIn(readerPage, "bob");
    const who = await (await readerPage.request.get(base + "/auth/me")).json();
    assert.equal(who.name, "bob");
    assert.equal(who.admin, false);
    assert.equal((await readerPage.request.post(base + "/actions/repos/oidc/project/toggle", {form: {csrf: who.csrf, enabled: "true"}, headers: {origin: base}})).status(), 403);
    await readerPage.screenshot({path: output + "/reader.png", fullPage: true});
    await readerPage.getByRole("button", {name: "Sign out", exact: true}).click();
    await readerPage.getByRole("link", {name: "Sign in", exact: true}).waitFor();
    await reader.close();

    const denied = await browser.newContext();
    const deniedPage = active = await denied.newPage();
    await deniedPage.goto(base + "/auth/login");
    await deniedPage.getByLabel("Username", {exact: true}).fill("denied");
    await deniedPage.getByRole("button", {name: "Begin", exact: true}).click();
    await deniedPage.getByLabel("Password", {exact: true}).fill(password);
    await deniedPage.getByRole("button", {name: "Submit", exact: true}).click();
    await deniedPage.getByRole("heading", {name: "Access Denied", exact: true}).waitFor();
    assert(!(await denied.cookies()).some((cookie) => cookie.name === "__Host-muros"));
    await deniedPage.screenshot({path: output + "/access-denied.png", fullPage: true});
    await denied.close();
    await fs.writeFile(output + "/acceptance.json", JSON.stringify({provider: "Kanidm 1.9.2", tlsVerified: true, pkce: "S256", admin: true, reader: true, denied: true, restart: true, rotation: true, replayRejected: true, roleRefresh: true, logout: true}, null, 2));
    console.log("MUROS_KANIDM_BROWSER_OK");
  } catch (error) {
    if (active && !active.isClosed()) {
      console.error("Failure on", new URL(active.url()).origin + new URL(active.url()).pathname);
      await active.screenshot({path: output + "/failure.png", fullPage: true});
      console.error(await active.locator("body").innerText());
    }
    throw error;
  } finally { await browser.close(); }
}
main().catch((error) => { console.error(error); process.exitCode = 1; });
