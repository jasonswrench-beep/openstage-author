import { invoke, isTauri } from "@tauri-apps/api/core";
import { App } from "./app.ts";
import { backend } from "./backend.ts";
import { dressDialogsWhenShown } from "./dialogchrome.ts";
import { describeDialogsBriefly } from "./dialogdesc.ts";

describeDialogsBriefly();
dressDialogsWhenShown();

const root = document.getElementById("app");
if (root) {
  // The Presenter add-on is a separate download. Asked once, before the menus are made, so Insert > Presenter is there only when it is.
  // A slow or failing answer never keeps the editor from opening: no add-on is the same as none.
  void (async () => {
    const timeout = new Promise<null>((done) => setTimeout(() => done(null), 1500));
    const [presenter, avatar, explainer] = await Promise.all([
      Promise.race([backend.presenterAddon().catch(() => null), timeout]),
      Promise.race([isTauri() ? invoke<boolean>("avatar_available").catch(() => false) : false, timeout]),
      Promise.race([isTauri() ? invoke<boolean>("explainer_available").catch(() => false) : false, timeout]),
    ]);
    const app = new App(root, { presenter, avatar: avatar === true, explainer: explainer === true });
    app.wire();
  })();
}
