// SPDX-License-Identifier: Apache-2.0
// Position draft rectangles on the same slide renderer used by the Author canvas.
// The model is changed only once, by the caller, after Apply.
import { StageRenderer } from "../../player/src/stage.ts";
import type { Backend } from "./backend.ts";
import type { AvatarPosition, Model } from "./model.ts";
import { alignedX, dimensions, frameOf, inside, maxHeight, moveFrame, resizeFrame, sameFrame, sizes,
  type Alignment, type Frame } from "./avatar-place.ts";

function make<K extends keyof HTMLElementTagNameMap>(name: K, cls = "", text = "") {
  const node = document.createElement(name);
  if (cls) node.className = cls;
  if (text) node.textContent = text;
  return node;
}
function button(text: string, run: () => void) {
  const b = make("button", "", text);
  b.type = "button";
  b.addEventListener("click", run);
  return b;
}
function label(text: string, input: HTMLElement) {
  const l = make("label", "ap-field", text);
  l.append(input);
  return l;
}
function numeric() {
  const n = make("input");
  n.type = "number";
  n.min = "0";
  n.step = "1";
  return n;
}
function position(el: HTMLElement, box: Frame) {
  Object.assign(el.style, {left: box.x+"px", top: box.y+"px", width: box.width+"px", height: box.height+"px"});
}

export function placeAvatars(m: Model, rows: AvatarPosition[], api: Pick<Backend,"assetUrl"|"mediaUrl">,
                             added = false): Promise<boolean> {
  if (!rows.length) return Promise.resolve(false);
  const dialog = make("dialog", "dialog avatar-place");
  const title = rows.length === 1 ? "Place avatar" : "Place avatars";
  dialog.setAttribute("aria-label", title);
  const stage = m.project.stage;
  const scene = make("div","os-stage os-editing");
  scene.style.width = stage.width+"px";
  scene.style.height = stage.height+"px";
  const renderer = new StageRenderer(document, scene, {editing:true, characters:()=>m.characters, variables:()=>m.variables}, m.theme);
  const surface = make("div","ap-surface");
  const view = make("div","ap-view");
  const handle = make("div","ap-handle");
  handle.tabIndex = 0;
  handle.setAttribute("role","group");
  handle.setAttribute("aria-label","Move avatar with arrow keys. Hold Shift for larger steps.");
  const grip = make("span","ap-grip");
  grip.title = "Drag to resize";
  handle.append(grip);
  surface.append(scene,handle);
  view.append(surface);
  const pane = make("div","ap-left");
  const header = make("div","ap-header");
  const slideTitle = make("strong","ap-slide");
  const slideName = (r: AvatarPosition) => {
    const name = "Slide "+r.number;
    return r.title && r.title !== name ? name+" · "+r.title : name;
  };
  const choose = make("select","ap-list");
  choose.setAttribute("aria-label","Choose avatar");
  const prev = button("Previous",()=>go(index-1));
  const next = button("Next",()=>go(index+1));
  if (rows.length > 1) {
    rows.forEach((r,i)=>choose.add(new Option((i+1)+" of "+rows.length+"   ·   "+slideName(r),i.toString())));
    choose.onchange = () => go(choose.selectedIndex);
    header.append(prev,choose,next);
  } else header.append(slideTitle);
  const playback = button("Play preview",()=>{
    if (!video) return;
    if (video.paused) void video.play().catch(()=>{ warning.textContent = "Preview could not play. Check the video file."; });
    else video.pause();
  });
  const warning = make("span","ap-warning");
  warning.setAttribute("role","status");
  const foot = make("div","ap-playback");
  const hints = make("span","ap-help","Drag to move or pull the corner handle to resize.");
  foot.append(playback,hints);
  pane.append(header,view,foot,warning);

  const panel = make("div","ap-panel");
  const presetList = make("div","ap-presets");
  const aligns = make("div","ap-align");
  const sides: Alignment[] = ["Left","Center","Right"];
  const sizeKeys = Object.keys(sizes) as (keyof typeof sizes)[];
  const presets = sizeKeys.map(key=>{
    const btn = button(key,()=>{
      const box = resizeFrame(stage, current().frame, stage.height*sizes[key]/100, alignment);
      update({...box,y:stage.height-box.height});
    });
    const percent = make("span","",sizes[key]+"%");
    btn.append(percent);
    presetList.append(btn);
    return btn;
  });
  const alignButtons = sides.map(side=>{
    const btn = button(side,()=>{
      const f = current().frame;
      alignment = side;
      update(moveFrame(stage,f,alignedX(stage,f.width,side),f.y));
    });
    aligns.append(btn);
    return btn;
  });
  const slider = make("input","ap-slider");
  slider.type = "range";
  slider.min = String(Math.min(24,maxHeight(stage)));
  slider.max = String(maxHeight(stage));
  slider.step = "1";
  slider.setAttribute("aria-label","Avatar height in pixels");
  const readout = make("strong","ap-percent");
  const sizeLabel = make("div","ap-label","Custom size");
  sizeLabel.append(readout);
  const height = numeric(), left = numeric(), top = numeric();
  height.min = slider.min;
  height.max = slider.max;
  const fields = make("div","ap-fields");
  fields.append(label("Height",height),label("X (left)",left),label("Y (top)",top));
  const baseline = button("Align to bottom",()=>{
    const f = current().frame;
    update(moveFrame(stage,f,f.x,stage.height-f.height));
  });
  const info = make("div","ap-info");
  info.setAttribute("aria-live","polite");
  const tip = make("div","ap-help","All measurements are in slide pixels. Size changes keep the original proportions.");
  panel.append(make("div","ap-label","Size presets"),presetList, sizeLabel,slider, make("div","ap-label","Horizontal position"),aligns,baseline,fields,info,tip);
  const layout = make("div","ap-layout");
  layout.append(pane,panel);
  const actions = make("div","dialog-actions");
  const reset = button("Reset",()=>{
    current().frame = frameOf(current().obj.geometry);
    alignment = sideOf(current().frame);
    paint();
  });
  const apply = button("Apply placement",()=>dialog.close("apply"));
  apply.className = "primary";
  const cancel = button(added ? "Keep initial placement" : "Cancel",()=>dialog.close());
  const status = make("span","ap-status");
  status.setAttribute("role","status");
  reset.className = "ap-reset";
  actions.append(reset);
  const copy = button("Copy to all "+rows.length,()=>{
    const box = current().frame;
    for (const r of rows) r.frame = frameOf(box);
    paint();
    status.textContent = "Copied to all "+rows.length+". Review before applying.";
  });
  copy.className = "ap-copy";
  const separate = new Set(rows.map(r=>r.slide)).size === rows.length;
  if (rows.length>1 && separate) actions.append(copy);
  actions.append(status,cancel,apply);
  dialog.append(make("h2","",title),layout,actions);

  let index = 0;
  let video: HTMLVideoElement | null = null;
  let target: HTMLElement | null = null;
  let alignment: Alignment | undefined;
  let scale = 1;
  const current = () => rows[index]!;
  const sideOf = (f: Frame) => sides.find(side=>Math.abs(f.x-alignedX(stage,f.width,side))<0.51);
  const urls = new Set<string>();
  const fit = () => {
    scale = Math.min(Math.max(1,view.clientWidth-28)/stage.width,Math.max(1,view.clientHeight-28)/stage.height);
    if (!scale) return;
    surface.style.width = stage.width*scale+"px";
    surface.style.height = stage.height*scale+"px";
    scene.style.transform = "scale("+scale+")";
    drawBox();
  };
  const observer = new ResizeObserver(fit);

  function drawBox() {
    const f = current().frame;
    if (!drag) grip.classList.toggle("ap-grip-left", f.x > (stage.width-f.width)/2);
    if (target) position(target,f);
    position(handle,{x:f.x*scale,y:f.y*scale,width:f.width*scale,height:f.height*scale});
  }
  function paint() {
    const f = current().frame;
    drawBox();
    height.value = String(f.height);
    left.value = String(f.x);
    top.value = String(f.y);
    left.max = String(stage.width-f.width);
    top.max = String(stage.height-f.height);
    slider.value = String(f.height);
    const pct = Math.round(100*f.height/stage.height);
    readout.textContent = pct+"%";
    slider.setAttribute("aria-valuetext",f.height+" pixels, "+pct+"% of slide height");
    info.textContent = f.width+" × "+f.height+" px on a "+stage.width+" × "+stage.height+" slide";
    const bottom = Math.abs(f.y+f.height-stage.height)<0.01;
    baseline.disabled = bottom;
    const matched = sizeKeys.find(key=>bottom && f.height===Math.round(stage.height*sizes[key]/100)
      && f.width===dimensions(stage,f.height).width);
    presets.forEach((btn,i)=>btn.setAttribute("aria-pressed",String(sizeKeys[i]===matched)));
    alignButtons.forEach((btn,i)=>btn.setAttribute("aria-pressed",String(sides[i]===alignment)));
    const changed = rows.filter(r=>!sameFrame(r.frame,r.obj.geometry));
    reset.disabled = sameFrame(f,current().obj.geometry);
    copy.disabled = !inside(f,stage);
    apply.disabled = changed.some(r=>!inside(r.frame,stage));
    status.textContent = changed.length ? (rows.length>1 ? changed.length+" of "+rows.length+" changed" : "Placement changed") :
      (added ? "Video added" : "No changes");
  }
  function update(frame: Frame) {
    current().frame = frame;
    paint();
  }
  function resize(n: number) {
    update(resizeFrame(stage,current().frame,Math.max(+height.min, Math.min(+height.max,n)),alignment));
  }
  slider.oninput = () => resize(slider.valueAsNumber);
  for (const field of [height,left,top]) {
    field.onchange = () => {
      const value = field.valueAsNumber;
      if (!Number.isFinite(value)) return paint();
      if (field===height) resize(value);
      else {
        const f = current().frame;
        const moved = moveFrame(stage,f,field===left?value:f.x,field===top?value:f.y);
        if (field===left) alignment = sideOf(moved);
        update(moved);
      }
    };
    field.onkeydown = e=>{if(e.key==="Enter") {e.preventDefault(); field.blur(); field.focus();}};
  }
  let drag: { id:number; x:number; y:number; initial:Frame; resize:boolean } | undefined;
  handle.onpointerdown = e => {
    if (e.button !== 0 || drag) return;
    handle.focus({preventScroll:true});
    handle.setPointerCapture(e.pointerId);
    drag = {id:e.pointerId,x:e.clientX,y:e.clientY,initial:frameOf(current().frame),resize:e.target===grip};
    e.preventDefault();
  };
  handle.onpointermove = e => {
    if (!drag || drag.id!==e.pointerId || !scale) return;
    const f = drag.initial;
    const dx = (e.clientX-drag.x)/scale, dy = (e.clientY-drag.y)/scale;
    let moved: Frame;
    if (drag.resize) {
      const fromLeft = grip.classList.contains("ap-grip-left");
      const room = Math.min(f.y+f.height,(fromLeft ? f.x+f.width : stage.width-f.x)*1192/960);
      const delta = Math.abs(dx)>Math.abs(dy) ? (fromLeft ? -dx : dx)*1192/960 : -dy;
      const size = dimensions(stage,Math.min(room,Math.max(+height.min,f.height+delta)));
      moved = moveFrame(stage,{...f,...size},fromLeft ? f.x+f.width-size.width : f.x,f.y+f.height-size.height);
    } else moved = moveFrame(stage,f,f.x+dx,f.y+dy);
    alignment = sideOf(moved);
    update(moved);
  };
  handle.onlostpointercapture = () => { drag = undefined; drawBox(); };
  handle.onkeydown = e=>{
    const delta = {ArrowLeft:[-1,0],ArrowRight:[1,0],ArrowDown:[0,1],ArrowUp:[0,-1]}[e.key];
    if (!delta) return;
    e.preventDefault();
    const f = current().frame;
    const step = e.shiftKey ? 10 : 1;
    const moved = moveFrame(stage,f,f.x+delta[0]!*step,f.y+delta[1]!*step);
    alignment = sideOf(moved);
    update(moved);
  };

  function unload() {
    video = null;
    drag = undefined;
    for (const node of scene.querySelectorAll<HTMLMediaElement>("video, audio")) {
      node.pause();
      node.removeAttribute("src");
      node.load();
    }
    for (const url of urls) URL.revokeObjectURL(url);
    urls.clear();
  }
  async function load(node: HTMLVideoElement | HTMLImageElement, raw:string) {
    const movie = node.tagName === "VIDEO";
    try {
      const url = movie ? await api.mediaUrl(m.dir,raw).catch(()=>api.assetUrl(m.dir,raw)) : await api.assetUrl(m.dir,raw);
      if (!dialog.open || !scene.contains(node)) {
        if (url.startsWith("blob:")) URL.revokeObjectURL(url);
        return;
      }
      if (url.startsWith("blob:")) urls.add(url);
      node.onerror = () => {
        if (scene.contains(node)) warning.textContent = node===video ? "Video unavailable. Check the project media." : "Some slide media could not load.";
      };
      node.src = url;
    } catch {
      if (scene.contains(node)) warning.textContent = "Some slide media could not load. Check the project files.";
    }
  }
  function go(i:number) {
    if (!rows[i]) return;
    unload();
    index = i;
    const row = current();
    alignment = sideOf(row.frame);
    prev.disabled = !i;
    next.disabled = i===rows.length-1;
    choose.selectedIndex = i;
    slideTitle.textContent = slideName(row);
    playback.disabled = true;
    playback.textContent = "Play preview";
    handle.classList.remove("ap-playing");
    warning.textContent = "";
    const section = renderer.render(row.slide,new Set([row.layer.id]));
    section.inert = true;
    scene.setAttribute("aria-hidden","true");
    for (const other of rows) if (other.slide===row.slide) {
      const node = renderer.elementFor(other.obj.id);
      if (node) position(node,other.frame);
    }
    target = renderer.elementFor(row.obj.id) ?? null;
    const clip = video = target instanceof HTMLVideoElement ? target : target?.querySelector("video") ?? null;
    if (clip) {
      clip.controls = false;
      clip.removeAttribute("autoplay");
      clip.preload = "auto";
      clip.playsInline = true;
      clip.onloadeddata = () => { if (clip===video) playback.disabled = false; };
      const sync = () => {
        if (video!==clip) return;
        playback.textContent = clip.paused ? "Play preview" : "Pause preview";
        handle.classList.toggle("ap-playing", !clip.paused);
      };
      clip.onplay = clip.onpause = sync;
    }
    for (const node of scene.querySelectorAll<HTMLVideoElement|HTMLImageElement>("video[src], img[src]")) {
      const src = node.getAttribute("src") ?? "";
      if (src.startsWith("assets/") && !node.closest("[hidden]")) void load(node,src);
    }
    fit();
    paint();
  }
  return new Promise<boolean>((resolve,reject)=>{
    const finish = () => {
      observer.disconnect();
      unload();
      dialog.remove();
    };
    dialog.onclose = () => { finish(); resolve(dialog.returnValue==="apply"); };
    dialog.onkeydown = e => {
      e.stopPropagation();
      if ((e.ctrlKey || e.metaKey) && ["s","p","o","n"].includes(e.key.toLowerCase())) e.preventDefault();
    };
    document.body.append(dialog);
    try {
      dialog.showModal();
      observer.observe(view);
      const at = rows.findIndex(r=>r.obj===m.object);
      go(Math.max(0,at));
      presets[0]!.focus({preventScroll:true});
    } catch (err) { finish(); reject(err); }
  });
}
