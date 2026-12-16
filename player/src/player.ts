// The published player: course chrome (navigation, narration controls) around the shared
// StageRenderer, wired to the course runtime. The editing stage uses the same StageRenderer.

import { Runtime, type Host, type Snapshot } from "./runtime.ts";
import { AvatarControls } from "./avatar-controls.ts";
import { NarrationBar, itemNarrationKey } from "./narration.ts";
import { hasAnimation, hasSlideTransition, reducedMotion, type Phase } from "./animation.ts";
import { Timeline, itemSentence } from "./timeline.ts";
import { layerTiming } from "./layertiming.ts";
import { partOf } from "./paragraphs.ts";
import { timerContentOf } from "./timer.ts";
import { applyDraws, drawBanks, drawsFit, newSeed } from "./bank.ts";
import { MediaFollower } from "./follow.ts";
import { attachTracker, courseResults } from "./scorm.ts";
import { attachScorm2004 } from "./scorm2004.ts";
import { attachXapi, readLaunch } from "./xapi.ts";
import { attachCmi5, exitCourse, isCmi5Launch, readCmi5Launch } from "./cmi5.ts";
import { narrationToPlay } from "./presenter.ts";
import { creditParts } from "./credits.ts";
import { shouldReflow } from "./reflow.ts";
import { needsReflow, pageSettings, type A11ySettings } from "./a11y.ts";
import { AccessibilityPanel } from "./a11ypanel.ts";
import { StageRenderer, button, el, readingOrder, type StageBehavior } from "./stage.ts";
import { setPlayerText, t } from "./playertext.ts";
import type { CoursePackage, Effect, ObjectAnimation, Slide } from "./types.ts";

export { readingOrder } from "./stage.ts";

/** The kinds of object whose words can be read aloud when they have no recorded voice. Pictures, shapes, media and buttons have nothing to read. */
const READ_ALOUD_TYPES = new Set(["text", "scrollingText", "table", "quizQuestion", "interaction", "results", "certificate", "download"]);

export class Player implements Host {
  readonly runtime: Runtime;
  private readonly stage: StageRenderer;
  private readonly stageEl: HTMLElement;
  private readonly labelEl: HTMLElement;
  private readonly backBtn: HTMLButtonElement;
  private readonly nextBtn: HTMLButtonElement;
  private readonly announcer: HTMLElement;
  private readonly avatars: AvatarControls;
  private readonly narration: NarrationBar;
  private readonly timeline: Timeline;
  /** Watches the video or audio clips that objects on the slide are timed to. */
  private readonly follower: MediaFollower;
  private readonly timingBar: HTMLElement;
  private readonly pauseBtn: HTMLButtonElement;
  private readonly showAllBtn: HTMLButtonElement;
  /** Shows what a slide holds back until the learner asks for it, one step at a time. */
  private readonly itemBtn: HTMLButtonElement;
  private readonly animateBtn: HTMLButtonElement;
  /** The animation of each object on the slide that has a timing or an entrance to play, by object id. */
  private readonly animations = new Map<string, ObjectAnimation>();
  /** The learner turned animation off with the button, whatever their device says. */
  private animationOff = false;
  private started = false;
  /** The slide that was showing, so its way out can play when the next one is shown. */
  private shownSlide: Slide | null = null;
  /** The learner's own accessibility choices (a11y.ts): a button in the navigation bar opens a panel of them. */
  private a11y!: AccessibilityPanel;
  private viewportEl!: HTMLElement;
  private readonly navEl: HTMLElement;
  /** The Exit button, once a learning system has asked for one (see addExit). */
  private exitBtn: HTMLButtonElement | null = null;
  /** The learner made the text bigger or more spaced, so the slide is shown in one column whatever the window's width. */
  private forceReflow = false;

  private readonly root: HTMLElement;
  readonly pkg: CoursePackage;

  constructor(root: HTMLElement, pkg: CoursePackage) {
    this.root = root;
    this.pkg = pkg;
    setPlayerText(pkg.project.playerText);
    this.runtime = new Runtime(pkg, this);

    const doc = root.ownerDocument;
    doc.documentElement.lang = pkg.project.meta.language;
    doc.title = pkg.project.meta.title;

    root.classList.add("os-player");
    root.innerHTML = "";
    const main = el(doc, "main", "os-main");
    const viewport = el(doc, "div", "os-viewport");
    this.stageEl = el(doc, "div", "os-stage");
    this.stageEl.style.width = `${pkg.project.stage.width}px`;
    this.stageEl.style.height = `${pkg.project.stage.height}px`;
    viewport.appendChild(this.stageEl);
    main.appendChild(viewport);

    const nav = el(doc, "nav", "os-nav");
    this.navEl = nav;
    nav.setAttribute("aria-label", t("nav.label"));
    this.backBtn = button(doc, t("nav.back"), "os-nav-btn");
    this.nextBtn = button(doc, t("nav.next"), "os-nav-btn");
    this.labelEl = el(doc, "span", "os-nav-label");
    // Show next item is a way to move on like Next, so it sits beside it: the learner shows the items of a slide, then goes to the next slide. (Pause timing, Show everything now and Turn off animation stay in the Timing controls, early in the page.)
    this.itemBtn = button(doc, t("nav.showNextItem"), "os-nav-btn");
    this.itemBtn.hidden = true;
    nav.append(this.backBtn, this.labelEl, this.itemBtn, this.nextBtn);
    if (pkg.project.credits && pkg.credits && pkg.credits.length > 0) nav.appendChild(this.creditsButton(doc, pkg.credits));
    this.backBtn.addEventListener("click", () => this.step(-1));
    this.nextBtn.addEventListener("click", () => this.step(1));

    this.announcer = el(doc, "div", "os-sr-only");
    this.announcer.setAttribute("role", "status");

    // Timing: things that appear, disappear or move on by themselves. A learner can always pause it and can always show
    // everything at once (WCAG 2.2.1 and 2.2.2), so these controls come early in the page, with the narration controls.
    this.timeline = new Timeline({
      show: (id, instant) => this.stage.setObjectTimed(id, true, instant ? undefined : this.motion(id, "enter")),
      hide: (id, wasShowing) => this.stage.setObjectTimed(id, false, wasShowing ? this.motion(id, "exit") : undefined),
      advance: () => this.step(1),
      // An object that waits for the learner to answer, such as a question in a video, holds the clip where it came in.
      pauseClip: (id) => this.stage.pauseMedia(id),
      // Items that come by themselves are said in the same words as a press, so a learner who cannot see them still knows each came.
      stepShown: (ids, pressed, total, left) => this.say(this.itemSaid(ids, pressed, total, left)),
      changed: () => this.syncTimingBar(),
      timerChanged: (id, reading) => this.stage.setTimer(id, reading),
      // The rules on the timer itself run when its time is up.
      timerEnd: (id) => { this.runtime.fire(id, "timerEnd"); },
    });
    this.follower = new MediaFollower({
      time: (id, ms) => this.timeline.clipTime(id, ms),
      failed: (id) => this.timeline.clipFailed(id),
    });
    this.timingBar = el(doc, "section", "os-timing");
    this.timingBar.setAttribute("aria-label", t("timing.label"));
    this.timingBar.hidden = true;
    this.pauseBtn = button(doc, t("timing.pause"), "os-nav-btn");
    this.showAllBtn = button(doc, t("timing.showAll"), "os-nav-btn");
    this.animateBtn = button(doc, t("timing.animationOff"), "os-nav-btn");
    this.animateBtn.setAttribute("aria-pressed", "false");
    this.timingBar.append(this.pauseBtn, this.showAllBtn, this.animateBtn);
    this.itemBtn.addEventListener("click", () => {
      // aria-disabled, not disabled, once nothing is left, so the button the learner is on does not vanish from under them.
      if (this.itemBtn.getAttribute("aria-disabled") === "true") return;
      const { shown, left } = this.timeline.showNextDetail();
      if (shown.length === 0 && left.length === 0) return;
      const { total, pressed } = this.timeline.steps;
      this.say(this.itemSaid(shown, pressed, total, left));
    });
    this.animateBtn.addEventListener("click", () => {
      this.animationOff = !this.animationOff;
      if (this.animationOff) this.stage.endAnimations();
      this.syncTimingBar();
      this.say(this.animationOff ? t("said.animationOff") : t("said.animationOn"));
    });
    this.pauseBtn.addEventListener("click", () => {
      // Pausing the timing also pauses a clip that is playing, so everything holds still; resuming plays it again.
      if (this.timeline.paused) {
        this.timeline.resume();
        const played = this.follower.release();
        this.say(played > 0 ? t("said.timingResumedMedia") : t("said.timingResumed"));
      } else {
        this.timeline.pause();
        const stopped = this.follower.hold();
        this.say(stopped > 0 ? t("said.timingPausedMedia") : t("said.timingPaused"));
      }
    });
    this.showAllBtn.addEventListener("click", () => {
      this.timeline.showEverything();
      this.say(t("said.everythingShowing"));
    });

    // The stage draws; the runtime decides what objects do. This is where they meet.
    const behavior: StageBehavior = {
      onActivate: (obj, via) => this.runtime.fire(obj.id, via),
      onQuizSubmit: (obj, choice, via) => this.runtime.submitQuiz(obj.id, choice, via),
      quizStatus: (id) => this.runtime.quiz.get(id),
      onInput: (obj, c) => this.runtime.setInput(obj.id, c.rowId, c.variable, c.value, c.type, c.response, c.live === true),
      variableValue: (id) => this.runtime.variables.get(id),
      variables: () => pkg.project.variables,
      results: () => courseResults(this.runtime),
      course: () => ({ title: pkg.project.meta.title, language: pkg.project.meta.language }),
      fileSize: (path) => pkg.fileSizes?.[path],
      itemAudio: (objectId, itemId) => Boolean(pkg.narration[itemNarrationKey(objectId, itemId)]?.audio),
      descriptionAudio: (objectId, cueId) => pkg.narration[itemNarrationKey(objectId, cueId)]?.audio ?? null,
      playItem: (objectId, itemId) => {
        const key = itemNarrationKey(objectId, itemId);
        const asset = pkg.narration[key];
        if (asset) this.narration.playNow([{ id: key, asset }]);
      },
      playItems: (objectId, itemIds) => {
        const items = itemIds.flatMap((itemId) => {
          const key = itemNarrationKey(objectId, itemId);
          const asset = pkg.narration[key];
          return asset ? [{ id: key, asset }] : [];
        });
        this.narration.playNow(items);
      },
      characters: () => pkg.project.characters ?? [],
      scenarioPath: (objectId) => this.runtime.scenarioPath(objectId),
      onScenarioMove: (obj, move) => this.runtime.scenarioMove(obj.id, move),
      sessionSeed: () => (this.runtime.session.seed === 0 ? undefined : String(this.runtime.session.seed)),
      onTimerAddTime: (obj) => this.timeline.addTime(obj.id, timerContentOf(obj).extendBy),
      onTimerOff: () => {
        this.timeline.turnOffTimers();
        this.say(t("said.timersOff"));
      },
      announce: (msg) => {
        this.announcer.textContent = "";
        requestAnimationFrame(() => (this.announcer.textContent = msg));
      },
      onMediaEnded: (id) => this.runtime.fire(id, "mediaComplete"),
    };
    this.stage = new StageRenderer(doc, this.stageEl, behavior, pkg.theme);
    // A variable changed (a rule, a choice in a scenario, a choice of character): a scenario on screen shows it.
    this.runtime.onEvent((e) => {
      if (e.type === "state") this.stage.refreshScenarios();
      // A value written in a text (`{{Score}}`) follows its variable, and the points follow every answer.
      if (e.type === "state" || e.type === "quiz") this.stage.refreshValues();
    });

    // Narration controls come first in the page so the pause control is easy to reach (WCAG 1.4.2).
    this.narration = new NarrationBar(doc, {
      // A voice reading words aloud never carries on over the course's narration.
      onStart: (id) => { this.a11y?.stopSpeaking(); this.timeline.narrationStarted(id); },
      onBlocked: () => this.timeline.narrationBlocked(),
    });
    this.a11y = new AccessibilityPanel(doc, {
      pkg,
      say: (m) => this.say(m),
      apply: (s) => this.applyA11y(s),
      unvoicedText: () => this.unvoicedText(),
      narrationPlaying: () => this.narration.playing,
    });
    nav.appendChild(this.a11y.button);
    this.avatars = new AvatarControls(doc, pkg.avatarCaptions);
    root.append(this.narration.el, this.timingBar, main, this.avatars.element, nav, this.a11y.panel, this.a11y.transcriptDialog, this.a11y.readingLine, this.announcer);
    this.viewportEl = viewport;
    this.applyA11y(this.a11y.settings());
    new ResizeObserver(() => this.fitStage(viewport)).observe(root);
  }

  /** A button that opens the credits for the images and media in the course. It is a native dialog, so focus is kept inside it and Escape closes it. */
  /**
   * An Exit button at the end of the navigation bar, for a course that a learning system launched with somewhere to send the learner afterwards
   * (cmi5 asks the course to take the learner's window there when the course ends). Pressing it ends the session first.
   */
  addExit(onExit: () => void): void {
    if (this.exitBtn) return;
    this.exitBtn = button(this.root.ownerDocument, t("nav.exit"), "os-nav-btn");
    this.exitBtn.addEventListener("click", onExit);
    this.navEl.appendChild(this.exitBtn);
  }

  private creditsButton(doc: Document, credits: NonNullable<CoursePackage["credits"]>): HTMLElement {
    const open = button(doc, t("credits.title"), "os-nav-btn");
    const dialog = el(doc, "dialog", "os-credits") as HTMLDialogElement;
    dialog.setAttribute("aria-labelledby", "os-credits-title");
    const h = el(doc, "h2", "");
    h.id = "os-credits-title";
    h.textContent = t("credits.title");
    const list = el(doc, "ul", "os-credits-list");
    for (const c of credits) {
      const li = el(doc, "li", "");
      for (const part of creditParts(c)) {
        if (!("href" in part)) { li.append(doc.createTextNode(part.text)); continue; }
        const a = el(doc, "a", "") as HTMLAnchorElement;
        a.href = part.href;
        a.textContent = part.text;
        a.target = "_blank";
        a.rel = "noopener noreferrer";
        li.append(a);
      }
      list.appendChild(li);
    }
    const close = button(doc, t("common.close"), "os-nav-btn");
    close.addEventListener("click", () => dialog.close());
    dialog.append(h, list, close);
    open.addEventListener("click", () => dialog.showModal());
    const wrap = el(doc, "span", "os-credits-wrap");
    wrap.append(open, dialog);
    return wrap;
  }

  /** Open the course, at the start or where a saved snapshot says the learner left off. */
  start(resume: Snapshot | null = null): void {
    this.beginSession(resume);
    if (resume && this.runtime.restore(resume)) return;
    const first = this.pkg.slides[0];
    if (first) this.runtime.goTo(first.id);
  }

  /**
   * The learner's random choices for this visit: the number that shuffles their answers, and which slides each question bank shows.
   * A returning learner gets the ones they had, if they still fit the course; anyone else gets new ones.
   */
  private beginSession(resume: Snapshot | null): void {
    const banks = this.pkg.project.banks ?? [];
    const courseOrder = this.pkg.slides.map((s) => s.id);
    const seed = resume?.seed !== undefined && Number.isFinite(resume.seed) && resume.seed !== 0 ? resume.seed : newSeed();
    const draws = banks.length === 0 ? {} : drawsFit(banks, resume?.draws, courseOrder) ? resume!.draws! : drawBanks(banks, courseOrder, seed);
    this.runtime.session = { seed, draws };
    if (banks.length > 0) this.runtime.useSlides(applyDraws([...this.pkg.slides], banks, draws));
  }

  // ---- Host: what the runtime asks for

  showSlide(slide: Slide): void {
    // Taken first: drawing the new slide takes the old one off the page, and its way out plays over the new one.
    const leaving = this.stage.currentSection;
    const before = this.shownSlide;
    // Layers already showing (a resumed slide with its feedback layer open) are built visible.
    const section = this.stage.render(slide, this.runtime.visibleLayers);
    this.avatars.load(section);
    this.shownSlide = slide;
    if (!this.animationOff && !reducedMotion() && (before === null || before.id !== slide.id)) {
      this.stage.slideChange(before ? leaving : null, before?.transition?.exit, section, slide.transition?.enter);
    }

    this.a11y.stopSpeaking();
    // Set up the timing before the narration starts, so the first object's narration is heard by it.
    this.timeline.reset();
    this.animations.clear();
    // Objects timed to a video or audio clip follow that clip's own time. A clip that is not on the slide counts as one that cannot play.
    this.follower.detach();
    const followed = new Set<string>();
    for (const o of [slide.baseLayer, ...slide.layers].flatMap((l) => l.objects)) {
      if (o.timing.appear === "media" && o.timing.media) followed.add(o.timing.media);
    }
    for (const clipId of followed) this.follower.attach(clipId, this.stage.mediaElement(clipId));
    for (const layer of [slide.baseLayer, ...slide.layers]) {
      if (layer === slide.baseLayer || this.runtime.visibleLayers.has(layer.id)) this.timeLayer(layer);
    }
    this.timeline.setAdvance(slide.duration);
    // Set after the layers are timed, so a first step due at once is said with the others. Steps that come by themselves still have the Show next item button.
    this.timeline.setAutoSteps(slide.autoSteps ?? null);

    this.narration.load(
      narrationToPlay(readingOrder(slide.baseLayer.objects), this.pkg.narration),
    );

    const idx = this.runtime.slideIndex;
    const total = this.pkg.slides.length;
    this.labelEl.textContent = t("nav.slideOf", { n: idx + 1, total });
    this.backBtn.disabled = idx <= 0;
    this.nextBtn.disabled = idx >= total - 1;
    // A game slide leaves Back and Next out: the way on is the game's own (a tile, an answer, a Continue button). Hidden, not dimmed, so there is nothing to find and press.
    this.backBtn.hidden = slide.hideNavigation === true;
    this.nextBtn.hidden = slide.hideNavigation === true;
    this.root.ownerDocument.title = `${slide.name} - ${this.pkg.project.meta.title}`;

    // Move focus to the new slide so a screen reader announces it, and keyboard users
    // continue from its start. Not on first load, which must not steal focus.
    if (this.started) section.focus({ preventScroll: true });
    this.started = true;
  }

  /** Start timing the timed objects of a layer that is now showing. */
  private timeLayer(layer: Slide["baseLayer"]): void {
    const { entries, animations, timers } = layerTiming(layer, {
      hasAudio: (id) => Boolean(this.pkg.narration[id]?.audio),
      paragraphCount: (id) => this.stage.paragraphCount(id),
    });
    for (const [id, animation] of animations) this.animations.set(id, animation);
    // A timer starts counting when its layer is shown.
    for (const timer of timers) this.timeline.addTimer(layer.id, timer.id, timer.seconds);
    if (entries.length > 0) this.timeline.addLayer(layer.id, entries);
  }

  /** "Item 2 of 7 is showing: the alt text or name." for the objects of the step that came, and "A went away." for those that left with it. */
  private itemSaid(ids: string[], pressed: number, total: number, left: string[] = []): string {
    const names = ids.map((id) => this.nameOf(id)).filter((n) => n !== "");
    const gone = left.map((id) => this.nameOf(id)).filter((n) => n !== "");
    return itemSentence(names, gone, pressed, total);
  }

  /** What a learner would call an object on the slide that is showing: its alt text, or its name. Nothing for something that is only decoration. */
  private nameOf(id: string): string {
    // A paragraph of a text is named by what it says.
    const part = partOf(id);
    if (part) return this.stage.paragraphWords(part.objectId, part.index);
    const slide = this.runtime.currentSlide;
    const found = slide && [slide.baseLayer, ...slide.layers].flatMap((l) => l.objects).find((o) => o.id === id);
    if (!found || found.accessibility.decorative) return "";
    return found.accessibility.altText.trim() || found.name;
  }

  /** Say something to a screen reader. Emptying the region first makes it read the same words twice in a row; a short wait, not a frame, so it also works when the page is not being drawn. */
  private say(message: string): void {
    this.announcer.textContent = "";
    setTimeout(() => (this.announcer.textContent = message), 50);
  }

  /** The effect to play for an object arriving or leaving, or nothing if animation is off or the learner's device asks for less motion. */
  private motion(id: string, phase: Phase): Effect | undefined {
    if (this.animationOff || reducedMotion()) return undefined;
    const effect = this.animations.get(id)?.[phase];
    return effect && effect.effect !== "none" ? effect : undefined;
  }

  /** The timing controls show only on a slide that has timing, and the animation button only where something animates. */
  private syncTimingBar(): void {
    const timed = this.timeline.active;
    const animated = !reducedMotion() && ([...this.animations.values()].some(hasAnimation) || hasSlideTransition(this.shownSlide?.transition));
    this.timingBar.hidden = !timed && !animated;
    const { total, pressed } = this.timeline.steps;
    this.itemBtn.hidden = total === 0;
    this.itemBtn.textContent = pressed >= total ? t("nav.allItemsShowing") : t("nav.showNextItemCount", { n: pressed + 1, total });
    if (pressed >= total) this.itemBtn.setAttribute("aria-disabled", "true"); else this.itemBtn.removeAttribute("aria-disabled");
    this.pauseBtn.hidden = !timed;
    this.showAllBtn.hidden = !timed;
    this.animateBtn.hidden = !animated;
    this.animateBtn.textContent = this.animationOff ? t("timing.animationOn") : t("timing.animationOff");
    this.animateBtn.setAttribute("aria-pressed", String(this.animationOff));
    this.pauseBtn.textContent = this.timeline.paused ? t("timing.resume") : t("timing.pause");
    this.pauseBtn.setAttribute("aria-pressed", String(this.timeline.paused));
    this.showAllBtn.toggleAttribute("disabled", this.timeline.allShown);
  }

  setLayerVisible(layerId: string, visible: boolean, narrate = true): void {
    this.stage.setLayerVisible(layerId, visible);
    const layer = this.runtime.currentSlide && [this.runtime.currentSlide.baseLayer, ...this.runtime.currentSlide.layers].find((l) => l.id === layerId);
    if (layer) {
      if (visible) this.timeLayer(layer); else this.timeline.removeLayer(layerId);
    }
    if (visible && narrate) {
      const slide = this.runtime.currentSlide;
      const layer = slide && [slide.baseLayer, ...slide.layers].find((l) => l.id === layerId);
      this.narration.playNow(narrationToPlay(layer ? readingOrder(layer.objects) : [], this.pkg.narration));
    }
  }

  playMedia(objectId: string): void {
    this.stage.playMedia(objectId);
  }

  pauseMedia(objectId: string): void {
    this.stage.pauseMedia(objectId);
  }

  seekMedia(objectId: string, ms: number): void {
    this.stage.seekMedia(objectId, ms);
  }

  stopTimer(objectId: string): void {
    this.timeline.stopTimer(objectId);
  }

  setObjectState(objectId: string, state: string, quiet = false): void {
    const said = this.stage.setObjectState(objectId, state);
    if (said && !quiet) this.say(said);
  }

  private step(delta: number): void {
    const next = this.pkg.slides[this.runtime.slideIndex + delta];
    if (next) this.runtime.goTo(next.id);
  }

  /** Draw the course with the learner's choices: attributes and variables the stylesheet reads, and one column if the text is bigger or more spaced. */
  private applyA11y(s: A11ySettings): void {
    const page = pageSettings(s);
    const targets = [this.root, this.root.ownerDocument.documentElement];
    for (const name of ["data-os-scale", "data-os-lh", "data-os-ls", "data-os-colors"]) {
      const value = page.attributes[name];
      for (const t of targets) {
        if (value !== undefined) t.setAttribute(name, value);
        else t.removeAttribute(name);
      }
    }
    for (const name of ["--os-a11y-scale", "--os-a11y-lh", "--os-a11y-ls", "--os-a11y-ws"]) {
      const value = page.variables[name];
      if (value !== undefined) this.root.style.setProperty(name, value);
      else this.root.style.removeProperty(name);
    }
    this.forceReflow = needsReflow(s);
    this.fitStage(this.viewportEl);
  }

  /** The words on this slide that have no recorded voice, as the learner sees them (so a score or a name typed in is what is read), for reading aloud. */
  private unvoicedText(): string[] {
    const slide = this.runtime.currentSlide;
    if (!slide) return [];
    const out: string[] = [];
    for (const layer of [slide.baseLayer, ...slide.layers]) {
      if (layer !== slide.baseLayer && !this.runtime.visibleLayers.has(layer.id)) continue;
      for (const o of readingOrder(layer.objects)) {
        if (!READ_ALOUD_TYPES.has(o.type) || o.accessibility.decorative || this.pkg.narration[o.id]?.audio) continue;
        const node = this.stage.elementFor(o.id);
        if (!node || node.closest("[hidden], .os-timed-out")) continue;
        const words = (node.innerText ?? node.textContent ?? "").replace(/[ \t]+/g, " ").replace(/\s*\n\s*/g, "\n").trim();
        if (words !== "") out.push(words);
      }
    }
    return out;
  }

  private fitStage(viewport: HTMLElement): void {
    const { width, height } = this.pkg.project.stage;
    // Subtract the 12px of padding on each side of the player.
    const room = (this.root.clientWidth || width + 24) - 24;
    // On a narrow window, or a page zoomed in, a shrunken stage cannot be read and a full-size one needs scrolling sideways, so
    // the objects are shown in one column instead (WCAG 1.4.10).
    const reflow = this.forceReflow || shouldReflow(room, width);
    viewport.classList.toggle("os-reflow", reflow);
    viewport.parentElement?.classList.toggle("os-reflow", reflow);
    this.stage.setReflow(reflow);
    if (reflow) {
      this.stageEl.style.width = "";
      this.stageEl.style.height = "";
      this.stageEl.style.transform = "";
      viewport.style.width = "";
      viewport.style.height = "";
      return;
    }
    this.stageEl.style.width = `${width}px`;
    this.stageEl.style.height = `${height}px`;
    const scale = Math.min(1, room / width);
    this.stageEl.style.transform = `scale(${scale})`;
    viewport.style.width = `${width * scale}px`;
    viewport.style.height = `${height * scale}px`;
  }
}

/** Entry point used by the published page. */
export function mount(): void {
  const data = document.getElementById("openstage-project");
  const root = document.getElementById("openstage");
  if (!data || !root) return;
  const pkg = JSON.parse(data.textContent ?? "") as CoursePackage;
  const player = new Player(root, pkg);
  // If an LMS is there, report to it and pick up where the learner left off: SCORM 2004 if it offers that, else SCORM 1.2.
  // The same published files serve every kind of package; only the manifest around them differs.
  const lms = attachScorm2004(window, player.runtime) ?? attachTracker(window, player.runtime);
  if (lms) {
    player.start(lms.resume);
    return;
  }
  // A cmi5 launch: the LMS gave the address of a learning record store and of a place to ask for a token. The token, the launch data and the
  // learner's saved place are fetched first, so the course opens a moment later; if the LMS does not answer it opens at the start, untracked.
  if (isCmi5Launch(window.location.search)) {
    const cmi5 = readCmi5Launch(window.location.search, pkg.lrsHosts);
    if (!cmi5) {
      player.start(null);
      return;
    }
    root.setAttribute("aria-busy", "true");
    void attachCmi5(window, player.runtime, cmi5)
      .then((attached) => {
        if (attached?.tracker.returnUrl) player.addExit(() => exitCourse(window, attached.tracker));
        return attached?.resume ?? null;
      }, () => null)
      .then((resume) => {
        root.removeAttribute("aria-busy");
        player.start(resume);
      });
    return;
  }
  // No LMS, but the course may have been launched with the address of a learning record store (xAPI). The learner's saved place is
  // fetched from it first, so the course opens a moment later; if the store does not answer it opens at the start.
  const launch = readLaunch(window.location.search, pkg.project, pkg.lrsHosts);
  if (!launch) {
    // A preview opened straight from disk: the course just runs.
    player.start(null);
    return;
  }
  root.setAttribute("aria-busy", "true");
  void attachXapi(window, player.runtime, launch)
    .then((attached) => attached.resume, () => null)
    .then((resume) => {
      root.removeAttribute("aria-busy");
      player.start(resume);
    });
}

if (typeof document !== "undefined") {
  if (document.readyState === "loading") document.addEventListener("DOMContentLoaded", mount);
  else mount();
}
