// SPDX-License-Identifier: Apache-2.0
// Local rehearsal for a three-slide avatar fixture (full height, half, corner).
// node tools/avatar-rehearsal.mjs <published folder> [chrome|msedge] [screenshot dir]
// Set PLAYWRIGHT_DIR to a local playwright or playwright-core installation.
// Serve each zip's own bytes, using only the stand-in LMS page from outside it.
import assert from "node:assert/strict";
import { pathToFileURL } from "node:url";
import { createRequire } from "node:module";
import { createServer } from "node:http";
import { readFileSync, mkdirSync } from "node:fs";
import { resolve, extname } from "node:path";
import { unzipSync } from "fflate";
const require = createRequire(import.meta.url);
const { chromium } = require(process.env.PLAYWRIGHT_DIR || "playwright");
const [folder, channel = "chrome", screenshots] = process.argv.slice(2);
if (!folder) throw new Error("Provide the published test course folder.");
if (screenshots) mkdirSync(screenshots, {recursive:true});
const web = name => readFileSync(resolve(folder, name));
const html = web("index.html").toString();
const course = JSON.parse(html.split('id="openstage-project">')[1].split("</script>")[0]);
const videos = course.slides.map(s => s.baseLayer.objects.find(o => o.type === "video"));
assert.equal(videos.length, 3);
const files = videos.flatMap(({content}) => [content.src, content.captions]).sort();
assert.deepEqual(Object.keys(course.avatarCaptions).sort(),videos.map(o=>o.content.captions).sort());
for (const o of videos) assert.equal(course.avatarCaptions[o.content.captions],web(o.content.captions).toString());
const packages = {};
for (const kind of ["scorm12","scorm2004"]) {
  const zip = packages[kind] = unzipSync(readFileSync(folder + "-" + kind + ".zip"));
  const names = Object.keys(zip);
  const manifest = Buffer.from(zip["imsmanifest.xml"]).toString();
  assert.match(manifest, kind === "scorm12" ? /<schemaversion>1\.2</ : /<schemaversion>2004/);
  assert.match(manifest, /<resource [^>]*href="index.html"/);
  assert.deepEqual(names.filter(n => /\.(webm|vtt|mp4)$/i.test(n)).sort(), files);
  assert.ok(names.every(n => !/avatar-sources|\.osavatar$|\.rgba$|\.draft$|\.wav$|^_scorm-test/i.test(n)));
  for (const name of [...files, "index.html", "player.js", "player.css"]) {
    assert.ok(manifest.includes('href="' + name + '"'), name);
    assert.ok(web(name).equals(zip[name]), name);
  }
}
const server = createServer((req,res) => {
  const [,kind,...parts] = new URL(req.url, "http://127.0.0.1").pathname.split("/");
  const file = parts.join("/");
  if (!["web","scorm12","scorm2004"].includes(kind) || !/^[\w.-]+(?:\/[\w.-]+)*$/.test(file) || file.includes(".."))
    return res.writeHead(404).end();
  try {
    const data = kind === "web" || /^_scorm-test\.(html|js)$/.test(file) ? web(file) : packages[kind][file];
    if (!data) return res.writeHead(404).end();
    const type = {".css":"text/css",".html":"text/html",".js":"text/javascript",".vtt":"text/vtt",".webm":"video/webm"}[extname(file)];
    const range = /^bytes=(\d+)-(\d*)$/.exec(req.headers.range || "");
    const from = range ? Number(range[1]) : 0;
    const to = range?.[2] ? Math.min(Number(range[2]),data.length-1) : data.length-1;
    if (from > to) return res.writeHead(416).end();
    if (range) res.setHeader("Content-Range","bytes "+from+"-"+to+"/"+data.length);
    res.writeHead(range ? 206 : 200, {"Content-Type":type || "application/octet-stream","Content-Length":to-from+1,"Accept-Ranges":"bytes"});
    res.end(data.subarray(from,to+1));
  } catch { res.writeHead(404).end(); }
});
// An isolated Edge process is needed on Windows installations that exit on
// Playwright's pipe launch. DevToolsActivePort comes from this new profile only.
async function launch() {
  if (channel !== "msedge" || process.platform !== "win32") {
    const instance = await chromium.launch({channel,headless:true,args:["--mute-audio","--disable-background-networking"]});
    return {browser:instance, close:()=>instance.close()};
  }
  const {spawn} = await import("node:child_process");
  const {mkdtempSync,rmSync} = await import("node:fs");
  const {tmpdir} = await import("node:os");
  const profile = mkdtempSync(resolve(tmpdir(),"avatar-rehearsal-"));
  const exe = process.env.EDGE_EXE ?? "C:/Program Files (x86)/Microsoft/Edge/Application/msedge.exe";
  const runner = spawn(exe,["--headless=new","--no-first-run","--disable-sync","--disable-background-networking","--mute-audio",
    "--user-data-dir="+profile,"--remote-debugging-address=127.0.0.1","--remote-debugging-port=0","about:blank"],{windowsHide:true,stdio:"ignore"});
  const closed = new Promise(done=>runner.once("close",done));
  const cleanup = async () => {
    if (runner.exitCode === null) runner.kill();
    await closed;
    rmSync(profile,{recursive:true,force:true,maxRetries:5,retryDelay:150});
  };
  try {
    const port = await new Promise((ok,fail)=>{
      const timer = setTimeout(()=>fail(Error("Edge startup timed out")),15000);
      const check = setInterval(()=>{
        try {
          const first = readFileSync(resolve(profile,"DevToolsActivePort"),"utf8").split(/\r?\n/)[0];
          if (/^\d+$/.test(first)) { stop(); ok(first); }
        } catch { /* Waiting for the profile to initialize. */ }
      },100);
      const stop = () => {clearTimeout(timer); clearInterval(check);};
      runner.once("error",fail);
      runner.once("close",()=>{stop(); fail(Error("Edge closed during startup"));});
    });
    const instance = await chromium.connectOverCDP("http://127.0.0.1:"+port);
    return {browser:instance, close:async()=>{
      try {
        await (await instance.newBrowserCDPSession()).send("Browser.close");
        await instance.close();
        await Promise.race([closed,new Promise(r=>setTimeout(r,3000).unref())]);
      } finally { await cleanup(); }
    }};
  } catch (e) { await cleanup(); throw e; }
}
const {browser,close} = await launch();
try {
  await new Promise(r => server.listen(0,"127.0.0.1",r));
  const origin = "http://127.0.0.1:"+server.address().port;
  for (const kind of ["web","scorm12","scorm2004"]) {
    const page = await browser.newPage({viewport:{width:kind==="web"?1180:1840,height:1080}});
    const errors = [];
    page.on("pageerror",e => errors.push(e.message));
    page.on("response",r => { if (r.status() >= 400) errors.push(r.url()); });
    await page.route("**/*",r => new URL(r.request().url()).origin === origin ? r.continue() : r.abort());
    page.setDefaultTimeout(6000);
    const lms = kind !== "web";
    const target = origin+"/"+kind+"/"+(lms ? "_scorm-test.html"+(kind==="scorm2004"?"?lms=2004":"") : "index.html");
    await page.goto(target);
    const frame = lms ? page.frameLocator("#course") : page;
    const group = frame.locator(".os-avatar-group:visible");
    const video = frame.locator("video.os-avatar-cutout:visible");
    const play = group.locator(".os-avatar-play");
    const cue = group.locator(".os-avatar-cue");
    const cc = group.locator(".os-avatar-cc");
    const transcript = group.locator("summary");
    const next = frame.getByRole("button",{name:"Next",exact:true});
    const ready = async i => {
      await frame.locator('video[src="'+videos[i].content.src+'"]').waitFor();
      await play.waitFor();
      await video.evaluate(async v => {
        if (v.readyState<2) await new Promise((ok,fail) => {
          v.addEventListener("loadeddata",ok,{once:true});
          setTimeout(()=>fail(new Error("No first frame")),5000);
        });
      });
    };
    for (let i=0;i<3;i++) {
      await ready(i);
      const obj = videos[i];
      const spoken = obj.content.transcript.replace(/<\/?p>/g,"").trim();
      const bounds = await video.boundingBox();
      const stage = await frame.locator(".os-stage").boundingBox();
      const scale = stage.width/course.project.stage.width;
      for (const key of ["width","height","x","y"]) {
        const start = ["x","y"].includes(key) ? stage[key] : 0;
        assert.ok(Math.abs(bounds[key]-start-obj.geometry[key]*scale)<1,kind+" "+key+" slide "+(i+1));
      }
      assert.equal(await group.getAttribute("aria-label"),obj.accessibility.altText);
      if (screenshots && i===0 && !lms) {
        await video.evaluate(async v=>{
          await Promise.race([new Promise(r=>v.requestVideoFrameCallback(r)),new Promise(r=>setTimeout(r,400))]);
        });
        await page.screenshot({path:resolve(screenshots,channel+"-title.png")});
      }
      await transcript.press("Enter");
      assert.equal((await group.locator(".os-transcript-body").innerText()).trim(),spoken);
      assert.deepEqual(await video.boundingBox(),bounds);
      await transcript.press("Enter");
      if (await cc.getAttribute("aria-pressed") !== "true") await cc.click();
      if (!lms && !i && await group.locator(".os-avatar-full").count()) {
        await group.locator(".os-avatar-full").click();
        await frame.locator("video:fullscreen[controls]").waitFor();
        await page.evaluate(()=>document.exitFullscreen());
        await frame.locator("video:not([controls])").waitFor();
      }
      await play.press("Space");
      await frame.getByText(spoken,{exact:true}).and(cue).waitFor();
      await play.click();
      assert.equal(await video.evaluate(v=>v.paused),true);
      if (screenshots && !lms) await page.screenshot({path:resolve(screenshots,channel+"-slide-"+(i+1)+".png"),fullPage:true});
      const pixels = await video.evaluate(v=>{
        const c=document.createElement("canvas"); c.width=120;c.height=149;
        const ctx=c.getContext("2d"); ctx.drawImage(v,0,0,120,149);
        const alpha=(x,y)=>ctx.getImageData(x,y,1,1).data[3];
        return [alpha(0,70),alpha(119,80),alpha(60,74),v.webkitAudioDecodedByteCount,v.currentTime];
      });
      assert.ok(pixels[0]<10 && pixels[1]<10 && pixels[2]>240 && pixels[3]>0 && pixels[4]>0,JSON.stringify(pixels));
      await group.locator(".os-avatar-mute").click();
      assert.equal(await video.evaluate(v=>v.muted),true);
      await group.locator(".os-avatar-mute").click();
      await group.locator("select").selectOption("1.5");
      assert.equal(await video.evaluate(v=>v.playbackRate),1.5);
      const seek = group.locator(".os-avatar-seek");
      await seek.press("Home");
      await seek.press("ArrowRight");
      assert.ok(Math.abs(await video.evaluate(v=>v.currentTime)-0.1)<0.06);
      await seek.press("End");
      await play.click();
      await video.evaluate(async v => {
        if (v.ended) return;
        await new Promise((ok,fail) => {
          v.addEventListener("ended",ok,{once:true});
          setTimeout(()=>fail(new Error("Clip never ended")),5000);
        });
      });
      await group.getByRole("button",{name:"Replay narration"}).waitFor();
      await play.click();
      await video.evaluate(async v => {
        if (v.paused || v.ended) throw new Error("No replay");
      });
      if (i < 2) {
        const previous = await video.elementHandle();
        await next.click();
        await ready(i+1);
        assert.ok(await previous.evaluate(v=>v.paused));
        await previous.dispose();
        if (i === 0 && lms) {
          const loaded = page.waitForEvent("framenavigated",f=>f.url().endsWith("/index.html"));
          await page.locator("#relaunch").click();
          await loaded;
          await ready(1);
        }
      } else await play.click();
    }
    if (lms) {
      await page.locator("#data").getByText("completed",{exact:true}).first().waitFor();
    }
    {
      await page.setViewportSize({width:lms?1060:375,height:810});
      await frame.locator(".os-stage.os-reflow").waitFor();
      const portrait = await video.boundingBox();
      assert.ok(Math.abs(portrait.width/portrait.height-960/1192)<.01, JSON.stringify(portrait));
      assert.ok(await video.evaluate(v=>v.ownerDocument.documentElement.scrollWidth<=v.ownerDocument.defaultView.innerWidth));
      if (!lms && screenshots) await page.screenshot({path:resolve(screenshots,channel+"-phone.png"),fullPage:true});
    }
    assert.deepEqual(errors,[]);
    await page.close();
    console.log(channel,kind,"passed",lms?"including LMS resume and completion":"including mobile reflow");
  }
  // Simulate a web server that cannot serve VTT. Only the caption request fails.
  const unavailable = await browser.newPage();
  unavailable.setDefaultTimeout(6000);
  await unavailable.route("**/*.vtt", route=>route.abort());
  await unavailable.goto(origin+"/web/index.html");
  await unavailable.locator(".os-avatar-cc").click();
  await unavailable.locator(".os-avatar-play").click();
  await unavailable.locator(".os-avatar-cue").and(unavailable.getByText(videos[0].content.transcript.replace(/<\/?p>/g,"").trim(),{exact:true})).waitFor();
  await unavailable.close();
  console.log(channel,"blocked VTT fallback passed");
  const disk = await browser.newPage();
  disk.setDefaultTimeout(5000);
  await disk.context().setOffline(true);
  await disk.goto(pathToFileURL(resolve(folder,"index.html")).href);
  await disk.locator(".os-avatar-cc").click();
  await disk.locator(".os-avatar-play").click();
  await disk.locator(".os-avatar-cue:not(:empty)").waitFor();
  assert.equal(await disk.locator(".os-avatar-cue").textContent(),videos[0].content.transcript.replace(/<\/?p>/g,"").trim());
  await disk.close();
  console.log(channel,"offline captions passed");
} finally { server.close(); await close(); }
