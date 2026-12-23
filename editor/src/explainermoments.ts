// What on a slide follows the time of an explainer video, and where each thing belongs when a new take of the video has other times.
//
// OpenStage Explainer says when each of its scenes starts, and a scene keeps its id when the lesson is edited. So a question that came in part way through
// a scene can be offered the same place in the same scene of the new take. Nothing here changes a slide: the author is shown the times first
// (explainermovesdialog.ts), and the Model moves what they agreed to in the same undo step as the video (Model.applyExplainer).

import type { Layer, OSObject } from "../../player/src/types.ts";
import { formatTime } from "./interactivevideo.ts";

export interface SceneTimes {
  durationMs: number;
  scenes: { id: string; start: number; title: string }[];
}

/** One thing tied to a moment in a video. `set` moves it, with the words that say its time. */
export interface VideoTime {
  key: string;
  label: string;
  at: number;
  set(ms: number): void;
}

export interface Move {
  key: string;
  label: string;
  from: number;
  to: number;
  /** The scene it was in is not in the new take. */
  sceneGone: boolean;
  /** Left where it is, it would come after the video has ended. */
  pastEnd: boolean;
}

/** The last moment something can come in and still be seen before the video ends. */
const LAST_MS = 500;

type SlideParts = { baseLayer: Layer; layers: Layer[] };

/** The time in the names the editor gave ("Question at 0:12", "Chapter: 0:12 Title") follows a move. Words the author wrote are left alone. */
function renamed(text: string, from: number, to: number): string {
  const was = formatTime(from), now = formatTime(to);
  if (/^(Question|Answers|Choice) at [\d:]+$/.test(text) && text.endsWith(` ${was}`)) return text.slice(0, -was.length) + now;
  const chapter = /^(?:Chapter: )?/.exec(text)![0];
  return text.startsWith(`${chapter}${was} `) ? chapter + now + text.slice(chapter.length + was.length) : text;
}

export function videoTimes(slide: SlideParts, videoId: string): VideoTime[] {
  const found = new Map<string, { label: string; at: number; sets: ((ms: number) => void)[] }>();
  const add = (key: string, label: string, at: number, set: (ms: number) => void) => {
    const had = found.get(key);
    if (had) had.sets.push(set);
    else found.set(key, { label, at, sets: [set] });
  };
  const everything = [slide.baseLayer, ...slide.layers].flatMap((l) => l.objects);
  const names = new Map<string, string>();
  // A question is a panel, a prompt and its answers. The author knows it by the prompt.
  for (const o of everything) if (o.group && !names.has(o.group) && !o.accessibility.decorative) names.set(o.group, o.name);
  const rename = (o: OSObject, from: number, to: number) => {
    o.name = renamed(o.name, from, to);
    if (typeof o.accessibility.altText === "string") o.accessibility.altText = renamed(o.accessibility.altText, from, to);
    if (o.type === "button" && typeof o.content["label"] === "string") o.content = { ...o.content, label: renamed(o.content["label"], from, to) };
  };
  for (const o of everything) {
    if (o.timing.appear === "media" && o.timing.media === videoId) {
      const at = o.timing.start;
      const moment = o.group?.startsWith("vm-") ? o.group : null;
      add(`${moment ?? o.id}@${at}`, (moment && names.get(moment)) || o.name, at, (ms) => { o.timing = { ...o.timing, start: ms }; rename(o, at, ms); });
    }
    for (const t of o.triggers) {
      const at = t.value;
      if (t.action !== "seekMedia" || t.target !== videoId || typeof at !== "number") continue;
      add(`${o.id}>${at}`, o.name, at, (ms) => { t.value = ms; rename(o, at, ms); });
    }
    if (o.id !== videoId) continue;
    const description = o.content["description"] as { cues?: { id: string; time: number; text: string }[] } | undefined;
    for (const cue of description?.cues ?? []) {
      add(`${o.id}/${cue.id}`, `Audio description: ${cue.text.length > 60 ? `${cue.text.slice(0, 59).trimEnd()}…` : cue.text}`, cue.time, (ms) => {
        const now = o.content["description"] as { cues: { id: string; time: number }[] };
        o.content = { ...o.content, description: { ...now, cues: now.cues.map((c) => (c.id === cue.id ? { ...c, time: ms } : c)).sort((a, b) => a.time - b.time) } };
      });
    }
  }
  return [...found].map(([key, f]) => ({ key, label: f.label, at: f.at, set: (ms: number) => f.sets.forEach((set) => set(ms)) })).sort((a, b) => a.at - b.at);
}

/** The same place in the same scene. A scene that is gone gives its place to the next one that is still there. */
export function movedTime(at: number, before: SceneTimes, after: SceneTimes): { to: number; sceneGone: boolean } {
  const end = (t: SceneTimes, i: number) => t.scenes[i + 1]?.start ?? t.durationMs;
  let i = 0;
  while (i + 1 < before.scenes.length && before.scenes[i + 1]!.start <= at) i++;
  const old = before.scenes[i]!;
  const same = after.scenes.findIndex((s) => s.id === old.id);
  const latest = Math.max(0, after.durationMs - LAST_MS);
  if (same >= 0) {
    const was = end(before, i) - old.start, now = end(after, same) - after.scenes[same]!.start;
    const into = Math.min(at - old.start, was);
    const place = was === now || was <= 0 ? Math.min(into, now) : Math.round((into / was) * now);
    // Something that already came in during the last moment of an unchanged ending stays there.
    const to = after.scenes[same]!.start + place;
    return { to: to > latest && to !== at ? latest : Math.min(to, after.durationMs), sceneGone: false };
  }
  const next = before.scenes.slice(i + 1).map((s) => after.scenes.find((n) => n.id === s.id)).find(Boolean);
  return { to: Math.min(next?.start ?? latest, latest), sceneGone: true };
}

/** What to offer for a new take. Without the old scene times nothing can be offered, only named when it no longer fits. */
export function proposeMoves(times: readonly VideoTime[], before: SceneTimes | null, after: SceneTimes): Move[] {
  return times.map(({ key, label, at }) => {
    const { to, sceneGone } = before ? movedTime(at, before, after) : { to: at, sceneGone: false };
    return { key, label, from: at, to, sceneGone, pastEnd: at > after.durationMs };
  });
}

/** Whether the author has something to look at before the new take goes on the slide. */
export const needsReview = (moves: readonly Move[]): boolean => moves.some((m) => m.to !== m.from || m.sceneGone || m.pastEnd);
