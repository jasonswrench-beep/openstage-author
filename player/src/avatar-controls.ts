// SPDX-License-Identifier: Apache-2.0
// Keep controls out of the transparent part of the picture. The stage owns the
// media element, so timeline triggers, descriptions and seek events still use it.
import { button, el } from "./stage.ts";
import { t } from "./playertext.ts";

function clock(seconds: number): string {
  const n = Number.isFinite(seconds) ? Math.max(0, Math.floor(seconds)) : 0;
  return Math.floor(n / 60) + ":" + String(n % 60).padStart(2, "0");
}

export class AvatarControls {
  readonly element: HTMLElement;
  private observer?: MutationObserver;
  private captions = false;
  private volume = 1;
  private muted = false;
  private speed = 1;

  private readonly tracks: Record<string, string>;
  private urls: string[] = [];
  private previous: HTMLVideoElement[] = [];

  constructor(doc: Document, tracks: Record<string, string> = {}) {
    this.tracks = tracks;
    this.element = el(doc, "div", "os-avatar-tools");
    this.element.hidden = true;
  }

  load(section: HTMLElement): void {
    this.observer?.disconnect();
    for (const video of this.previous) video.pause();
    for (const url of this.urls) URL.revokeObjectURL(url);
    this.urls = [];
    this.element.replaceChildren();
    this.element.hidden = true;
    const videos = Array.from(section.querySelectorAll<HTMLVideoElement>("video.os-avatar-cutout"));
    this.previous = videos;
    if (!videos.length) return;
    const groups = videos.map((video) => this.build(video, videos.length > 1));
    const update = () => {
      for (const { video, group } of groups) {
        group.hidden = !!video.closest("[hidden], .os-timed-out, [aria-hidden=true]");
        if (group.hidden && !video.paused) video.pause();
      }
      this.element.hidden = groups.every(({ group }) => group.hidden);
    };
    this.observer = new MutationObserver(update);
    this.observer.observe(section, { subtree: true, attributes: true, attributeFilter: ["hidden", "class", "aria-hidden"] });
    update();
  }

  private build(video: HTMLVideoElement, multiple: boolean) {
    const doc = video.ownerDocument;
    const group = el(doc, "div", "os-avatar-group");
    group.setAttribute("role", "group");
    const title = video.getAttribute("aria-label") || t("narration.label");
    group.setAttribute("aria-label", title);
    if (multiple) {
      const name = el(doc, "strong", "os-avatar-name");
      name.textContent = title;
      group.append(name);
    }
    const bar = el(doc, "div", "os-avatar-bar");
    const play = button(doc, t("narration.play"), "os-nav-btn os-avatar-play");
    const range = (name: string, max: number, step: number) => {
      const r = doc.createElement("input");
      r.type = "range";
      r.setAttribute("aria-label", name);
      r.min = "0";
      r.max = String(max);
      r.step = String(step);
      return r;
    };
    const seek = range(t("avatar.position"), 0, 0.1);
    seek.className = "os-avatar-seek";
    const time = el(doc, "span", "os-avatar-time");
    const sync = () => {
      const duration = Number.isFinite(video.duration) ? video.duration : 0;
      seek.disabled = !duration;
      seek.max = String(duration);
      seek.value = String(video.currentTime);
      time.textContent = clock(video.currentTime) + " / " + clock(duration);
      seek.setAttribute("aria-valuetext", time.textContent);
      play.textContent = video.ended ? t("narration.replay") : video.paused ? t("narration.play") : t("narration.pause");
    };
    const error = el(doc, "div", "os-avatar-error");
    error.setAttribute("role", "status");
    const failed = () => { error.textContent = t("avatar.failed"); };
    const toggle = () => {
      if (!video.paused) video.pause();
      else void video.play().catch((e) => { if (e.name !== "AbortError") failed(); });
    };
    play.addEventListener("click", toggle);
    video.addEventListener("click", () => { if (!video.controls) toggle(); });
    video.addEventListener("error", failed);
    if (video.error) failed();
    video.addEventListener("playing", () => { error.textContent = ""; });
    for (const event of ["play", "pause", "ended", "durationchange", "timeupdate", "seeked"]) video.addEventListener(event, sync);
    seek.addEventListener("input", () => { video.currentTime = seek.valueAsNumber; });
    sync();

    const mute = button(doc, t("avatar.mute"), "os-nav-btn os-avatar-mute");
    const volume = range(t("avatar.volume"), 1, 0.05);
    volume.className = "os-avatar-volume";
    const setVolume = () => {
      mute.setAttribute("aria-pressed", String(video.muted));
      volume.value = String(video.volume);
      volume.setAttribute("aria-valuetext", Math.round(video.volume * 100) + "%");
    };
    video.muted = this.muted;
    video.volume = this.volume;
    setVolume();
    video.addEventListener("volumechange", setVolume);
    mute.addEventListener("click", () => { this.muted = video.muted = !video.muted; });
    volume.addEventListener("input", () => {
      this.volume = video.volume = volume.valueAsNumber;
      this.muted = video.muted = false;
    });
    const speed = doc.createElement("select");
    speed.setAttribute("aria-label", t("avatar.speed"));
    for (const n of [0.5, 0.75, 1, 1.25, 1.5, 2]) {
      const option = doc.createElement("option");
      option.value = String(n);
      option.textContent = n + "\u00d7";
      speed.append(option);
    }
    speed.value = String(this.speed);
    video.playbackRate = this.speed;
    speed.addEventListener("change", () => { this.speed = video.playbackRate = Number(speed.value); });
    bar.append(play, seek, time, mute, volume, speed);
    group.append(bar, error);
    const track = video.querySelector("track[kind=captions]") as HTMLTrackElement | null;
    if (track) {
      const cc = button(doc, t("narration.captions"), "os-nav-btn os-avatar-cc");
      const line = el(doc, "div", "os-avatar-cue");
      // Stay legible even on a corner video. Never interpret cue text as page markup.
      const render = () => {
        line.hidden = cc.getAttribute("aria-pressed") !== "true";
        const cues = Array.from(track.track.activeCues ?? []) as VTTCue[];
        line.textContent = line.hidden ? "" : track.readyState === 3 ? t("avatar.noCaptions") :
          cues.map((cue) => cue.getCueAsHTML().textContent).join("\n");
      };
      cc.setAttribute("aria-pressed", String(this.captions || track.track.mode === "showing"));
      const name = track.getAttribute("src") ?? "";
      const fallback = this.tracks[name];
      if (typeof fallback === "string") {
        const useCopy = () => {
          if (!video.isConnected) return;
          const url = URL.createObjectURL(new Blob([fallback], {type: "text/vtt"}));
          this.urls.push(url);
          track.src = url;
        };
        if (doc.location.protocol === "file:" || track.readyState === 3) useCopy();
        else track.addEventListener("error", useCopy, {once:true});
      }
      track.track.mode = "hidden";
      track.track.addEventListener("cuechange", render);
      track.addEventListener("error", render);
      track.addEventListener("load", render);
      cc.addEventListener("click", () => {
        this.captions = cc.getAttribute("aria-pressed") !== "true";
        cc.setAttribute("aria-pressed", String(this.captions));
        render();
      });
      render();
      bar.append(cc);
      group.append(line);
    }
    // The browser owns the controls and captions while the video is full screen.
    if (doc.fullscreenEnabled && typeof video.requestFullscreen === "function") {
      const full = button(doc, t("avatar.fullscreen"), "os-nav-btn os-avatar-full");
      full.addEventListener("click", () => {
        void video.requestFullscreen().catch(() => { full.hidden = true; });
      });
      video.addEventListener("fullscreenchange", () => {
        video.controls = doc.fullscreenElement === video;
        if (track) {
          const cc = bar.querySelector(".os-avatar-cc");
          if (video.controls) track.track.mode = cc?.getAttribute("aria-pressed") === "true" ? "showing" : "hidden";
          else {
            this.captions = track.track.mode === "showing";
            track.track.mode = "hidden";
            cc?.setAttribute("aria-pressed", String(this.captions));
            track.track.dispatchEvent(new Event("cuechange"));
          }
        }
        if (!video.controls) full.focus({preventScroll:true});
      });
      bar.append(full);
    }
    // Move the original sanitized transcript and any audio description controls
    // without cloning event handlers or changing the author's object bounds.
    const box = video.parentElement;
    if (box?.classList.contains("os-mediabox")) {
      box.classList.add("os-avatar-frame");
      for (const child of box.querySelectorAll(":scope > .os-ad, :scope > .os-transcript")) group.append(child);
    }
    video.playsInline = true;
    video.controls = false;
    this.element.append(group);
    return { video, group };
  }
}
