// The two questions the editor asks about an explainer video: what to do with the things tied to its time when a new take has other times, and what to do
// when the editable lesson behind it is missing. Native <dialog>s like the others: focus moves in, Tab stays inside, and Escape takes the choice that
// changes the least.

import type { Move, SceneTimes } from "./explainermoments.ts";
import { formatTime, timeInWords } from "./interactivevideo.ts";

type Attrs = Record<string, string>;
function h<K extends keyof HTMLElementTagNameMap>(tag: K, attrs: Attrs = {}, ...kids: Node[]): HTMLElementTagNameMap[K] {
  const e = document.createElement(tag);
  for (const [k, v] of Object.entries(attrs)) {
    if (k === "class") e.className = v;
    else if (k === "text") e.textContent = v;
    else e.setAttribute(k, v);
  }
  e.append(...kids);
  return e;
}

/** Show a dialog with one button for each answer. Escape gives `escape`. */
function ask<T>(id: string, title: string, body: HTMLElement[], answers: [label: string, value: T][], escape: T): Promise<T> {
  return new Promise((resolve) => {
    const dialog = h("dialog", { class: "dialog wide", id, "aria-labelledby": `${id}-title`, "aria-describedby": `${id}-about` });
    const finish = (value: T) => { dialog.close(); dialog.remove(); resolve(value); };
    dialog.addEventListener("cancel", (e) => { e.preventDefault(); finish(escape); });
    dialog.append(h("h2", { id: `${id}-title`, text: title }), ...body, h("div", { class: "dialog-actions" }, ...answers.map(([label, value]) => {
      const b = h("button", { type: "button", text: label });
      b.addEventListener("click", () => finish(value));
      return b;
    })));
    document.body.append(dialog);
    dialog.showModal();
    dialog.querySelector("button")?.focus();
  });
}

/** The video plays without its lesson, so nothing here is urgent and Escape leaves everything alone. */
export function askAboutMissingLesson(): Promise<"find" | "afresh" | null> {
  return ask<"find" | "afresh" | null>("explainer-missing", "The editable lesson is missing", [
    h("p", { id: "explainer-missing-about", text: "The video still plays, but the lesson it was made from is not in this project's explainer-sources folder. Find a copy of it (a file ending in .osexplain), or make a new lesson in its place starting from the transcript." }),
  ], [["Find the lesson...", "find"], ["Make a new lesson", "afresh"], ["Cancel", null]], null);
}

const exact = (ms: number): string => `${formatTime(ms)}.${Math.floor((ms % 1000) / 100)}`;

export function moveLine(m: Move, canMove: boolean): string {
  const now = canMove && m.to !== m.from ? `from ${exact(m.from)} to ${exact(m.to)}` : `stays at ${exact(m.from)}`;
  const notes = [m.sceneGone ? "Its scene was deleted, so check whether it still belongs." : "", m.pastEnd && (!canMove || m.to === m.from) ? "This is after the new video ends, so learners will not reach it." : ""];
  return [`${m.label}, ${now}.`, ...notes].filter(Boolean).join(" ");
}

/** True to move each thing with its scene, false to leave the times. The new video goes on the slide either way. */
export function askAboutMoves(moves: readonly Move[], before: SceneTimes | null, after: SceneTimes): Promise<boolean> {
  const canMove = moves.some((m) => m.to !== m.from);
  const length = before && before.durationMs !== after.durationMs
    ? `The video was ${timeInWords(before.durationMs)} and is now ${timeInWords(after.durationMs)}.`
    : `The video is ${timeInWords(after.durationMs)}.`;
  const about = canMove
    ? "These things are tied to moments in the video. They can move to the same place in the same scene. Undo brings back the old video and the old times together."
    : before
      ? "Some things tied to the video need a look. Their times are left as they are."
      : "The scene times of the old video were not kept, so nothing can be moved for you. Check these times on the slide.";
  return ask("explainer-moves", "Times in the new video", [
    h("p", { text: length }),
    h("p", { id: "explainer-moves-about", text: about }),
    h("ul", {}, ...moves.filter((m) => canMove || !before || m.sceneGone || m.pastEnd).map((m) => h("li", { text: moveLine(m, canMove) }))),
  ], canMove ? [["Move with their scenes", true], ["Leave their times", false]] : [["Continue", false]], false);
}
