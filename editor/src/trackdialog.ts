// The Test in Track dialog: saves the project, makes one package of it and opens that package in OpenStage Track, a separate free program
// that plays a course the way an LMS would and shows what it reports. The same checks as Publish apply. A native <dialog>, so focus moves in,
// Tab stays inside, Escape closes it (or, while it is working, cancels the work) and focus returns to where it came from.

import { errorText, type Backend } from "./backend.ts";
import { failureText, narrationLine, problemLine, type PackageKind, type PublishResult } from "./publishing.ts";

/** Where Track is downloaded from. */
export const TRACK_PAGE = "https://github.com/jasonswrench-beep/openstage_track/releases/latest";

export const TRACK_PACKAGES: readonly [PackageKind, string][] = [["scorm12", "SCORM 1.2"], ["scorm2004", "SCORM 2004"], ["xapi", "xAPI"], ["cmi5", "cmi5"]];

/** Shown and said when the dialog opens on a computer without Track. */
export const MISSING_NOTE = "OpenStage Track is not installed on this computer. It is a free program with its own installer. Choose Get OpenStage Track, install it, then choose Test here again. You do not need to restart Author.";
/** Said when Test is chosen and Track is still not there. */
export const NOT_FOUND = "OpenStage Track was not found, so nothing was tested. Choose Get OpenStage Track to download it, then choose Test again.";

type Attrs = Record<string, string | boolean>;
function h<K extends keyof HTMLElementTagNameMap>(tag: K, attrs: Attrs = {}, ...kids: Node[]): HTMLElementTagNameMap[K] {
  const e = document.createElement(tag);
  for (const [k, v] of Object.entries(attrs)) {
    if (v === false) continue;
    if (k === "class") e.className = String(v);
    else if (k === "text") e.textContent = String(v);
    else e.setAttribute(k, v === true ? "" : String(v));
  }
  e.append(...kids);
  return e;
}

/** What is said once Track has been started. */
export function openedLine(r: PublishResult): string {
  const noAudio = narrationLine(r.narration);
  return `Your course is opening in OpenStage Track, in its own window.${noAudio ? ` ${noAudio[0]!.toUpperCase()}${noAudio.slice(1)}` : ""}`;
}

/** Why there is nothing to test. */
export function notTestedText(r: PublishResult): string {
  return r.cancelled ? "The test was cancelled." : failureText(r).replace("publish again", "test again");
}

export interface TrackOptions {
  backend: Pick<Backend, "trackAvailable" | "testInTrack" | "cancelJob" | "openUrl">;
  /** The project folder. */
  dir: string;
  /** The package chosen last time. */
  package: PackageKind;
  /** Writes what has changed. Resolves false if it could not, after telling the author why. */
  save: () => Promise<boolean>;
}

/** Resolves once the dialog is closed, with the package that was chosen and what to announce. */
export function openTrackTest(opts: TrackOptions): Promise<{ package: PackageKind; said: string }> {
  const b = opts.backend;
  return new Promise((resolve) => {
    let running = false;
    const dialog = h("dialog", { class: "dialog wide", id: "track-dialog", "aria-labelledby": "tk-title", "aria-describedby": "tk-about" });
    const select = h("select", { id: "tk-package" }, ...TRACK_PACKAGES.map(([value, text]) => h("option", { value, text, selected: value === opts.package })));
    const status = h("p", { class: "as-status", role: "status" });
    const failure = h("p", { class: "dialog-error", role: "alert" });
    const problems = h("ul", { class: "pb-problems", "aria-label": "Errors that stopped the test" });
    const get = h("button", { type: "button", text: "Get OpenStage Track" });
    // The note goes into a live region that is already there, so a screen reader says it when it appears: focus is on Test, past it.
    const missingNote = h("div", { role: "status" });
    const missing = h("div", { id: "tk-missing" }, missingNote);
    const getRow = h("div", { class: "btn-row" }, get);
    const go = h("button", { type: "button", text: "Test" });
    const closeBtn = h("button", { type: "button", text: "Close" });

    const refresh = () => {
      if (running) go.setAttribute("aria-disabled", "true");
      else go.removeAttribute("aria-disabled");
      select.disabled = running;
      closeBtn.textContent = running ? "Cancel the test" : "Close";
    };
    const finish = (said: string) => {
      dialog.close();
      dialog.remove();
      resolve({ package: select.value as PackageKind, said });
    };
    /** Whether Track is there. The note about getting it shows only while it is not. */
    const look = async (): Promise<boolean> => {
      const there = await b.trackAvailable().catch(() => false);
      if (there) {
        missingNote.replaceChildren();
        getRow.remove();
      } else if (!getRow.isConnected) {
        missingNote.replaceChildren(h("p", { text: MISSING_NOTE }));
        missing.append(getRow);
      }
      return there;
    };

    const run = async () => {
      if (running) return;
      running = true;
      failure.textContent = "";
      problems.replaceChildren();
      refresh();
      try {
        if (!(await look())) {
          failure.textContent = NOT_FOUND;
          return;
        }
        status.textContent = "Saving your project first.";
        if (!(await opts.save())) {
          failure.textContent = "Your project could not be saved, so nothing was tested.";
          return;
        }
        status.textContent = "Making the package. If narration audio is being made for the first time this can take several minutes. You can cancel.";
        const result = await b.testInTrack(opts.dir, select.value as PackageKind);
        if (result.ok) {
          finish(openedLine(result));
          return;
        }
        problems.replaceChildren(...result.findings.filter((f) => f.severity === "error").map((f) => h("li", { text: problemLine(f) })));
        failure.textContent = notTestedText(result);
      } catch (err) {
        failure.textContent = errorText(err);
      } finally {
        running = false;
        status.textContent = "";
        refresh();
      }
    };

    const leave = async () => {
      if (!running) {
        finish("Test in Track closed.");
        return;
      }
      status.textContent = "Cancelling.";
      await b.cancelJob().catch(() => false);
    };

    go.addEventListener("click", () => void run());
    closeBtn.addEventListener("click", () => void leave());
    dialog.addEventListener("cancel", (e) => { e.preventDefault(); void leave(); });
    get.addEventListener("click", () => void b.openUrl(TRACK_PAGE).catch((err) => { failure.textContent = errorText(err); }));

    dialog.append(
      h("h2", { id: "tk-title", text: "Test in Track" }),
      h("p", { id: "tk-about", class: "note", text: "OpenStage Track plays your course on this computer the way an LMS would, and shows what the course reports. This saves your project, checks it for problems and opens one package of it in Track. Your published files are not changed." }),
      missing,
      h("div", { class: "field" }, h("label", { for: "tk-package", text: "Package to test" }), select),
      status, failure, problems,
      h("div", { class: "dialog-actions" }, go, closeBtn),
    );
    document.body.append(dialog);
    dialog.showModal();
    go.focus();
    void look();
  });
}
