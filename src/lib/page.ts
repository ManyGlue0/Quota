// The page's half of unloading (src-tauri/src/page.rs): hidden for a while, the
// page is unloaded and starts over the next time it's shown. The same file in
// every Holster app.
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";

/** Busy: the page stays. Otherwise it goes, and `state` (plain JSON) comes
 *  back to `restore` when it's loaded again. */
export type Rest = { busy: true } | { busy?: false; state?: unknown };

/** The backend may still be starting: ask again for a moment. */
async function sure<T>(fn: () => Promise<T>): Promise<T> {
  for (let i = 0; ; i++) {
    try {
      return await fn();
    } catch (e) {
      if (i >= 50) throw e;
      await new Promise((r) => setTimeout(r, 60 + i * 20));
    }
  }
}

const registering: Promise<unknown>[] = [];

/** Wraps Tauri's `listen`: `startPage` waits until every listener is there. */
export function registered<T>(listener: Promise<T>): Promise<T> {
  registering.push(listener);
  return listener;
}

/** Starts the page: `start` loads what it shows, with what the last page
 *  kept (null when there's nothing), then the events that waited come
 *  through. `rest` answers whether the page can go. Never rejects. */
export async function startPage(page: { rest: () => Rest | Promise<Rest>; start: (kept: unknown) => unknown }): Promise<void> {
  try {
    await registered(
      listen<number>("page-rest", async ({ payload: id }) => {
        let answer: Rest;
        try {
          answer = await page.rest();
        } catch {
          answer = { busy: true };
        }
        const state = "state" in answer ? (answer.state ?? null) : null;
        await invoke("page_answer", { id, busy: answer.busy === true, state });
      }),
    );
    await Promise.allSettled(registering);
    const kept = await sure(() => invoke<unknown>("page_state")).catch(() => null);
    try {
      await page.start(kept);
    } catch (e) {
      console.error("page: couldn't start", e);
    }
    await sure(() => invoke("page_ready"));
  } catch (e) {
    console.error("page: the backend doesn't answer", e);
  }
}

/** Something on the page is playing. */
export const playing = () => [...document.querySelectorAll<HTMLMediaElement>("audio, video")].some((m) => !m.paused && !m.ended);
