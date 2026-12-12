// Run against the local dev server with playwright-core and Chromium available.
const assert = require("node:assert/strict");
const {test} = require("node:test");
const {chromium} = require("playwright-core");

test("gateway errors preserve the queue and clear on 304 or fresh data", async t => {
  const browser = await chromium.launch({executablePath: process.env.CHROMIUM});
  t.after(() => browser.close());
  const page = await browser.newPage();
  page.setDefaultTimeout(9000);
  const job = {id: "one", input: "/sample.mp4", status: "running", progress: 75,
    settings: {mode: "video", codec: "hevc", container: "source"}};
  let posts = 0;
  let first = true;
  let reply = {json: [job], headers: {ETag: '"one"'}};
  await page.route("**/api/config", route => {
    if (!first) return route.continue();
    first = false;
    return route.fulfill({status: 401, body: "invalid token"});
  });
  await page.route("**/api/jobs", route => route.fulfill(reply));
  await page.route("**/api/jobs/pause", route => {
    posts++;
    return route.fulfill({status: 403, json: {error: "没有暂停权限"}});
  });
  await page.goto(`http://127.0.0.1:${process.env.PORT || 19160}/app/video-transcode/`);
  const warning = page.locator("#connection-notice");
  await warning.filter({hasText: "登录状态已失效"}).waitFor();
  await page.locator(".job .status", {hasText: "75%"}).waitFor();
  assert.ok(await warning.isHidden());

  reply = {status: 200, body: "invalid token\n"};
  await warning.filter({hasText: "登录状态已失效"}).waitFor();
  assert.match(await warning.innerText(), /自动重试.*进度可能不是最新/);
  assert.match(await page.innerText(".job .status"), /75%/);
  await page.click("#pause-all");
  await page.locator("#notice", {hasText: "没有暂停权限"}).waitFor();
  reply = {status: 304};
  await warning.waitFor({state: "hidden"});
  assert.equal(await page.innerText("#notice"), "没有暂停权限");

  reply = {status: 502, contentType: "text/html", body: "<h1>Bad gateway</h1>"};
  await warning.filter({hasText: "HTTP 502"}).waitFor();
  reply = {json: [{...job, progress: 80}]};
  await page.locator(".job .status", {hasText: "80%"}).waitFor();
  assert.ok(await warning.isHidden());
  assert.equal(posts, 1);
});
